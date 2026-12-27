# Plan: one file per UTXO header layout

**Status:** in progress (L1 to L3 built in PRs #669, #681 and #684; open: L4, the coins file, after the v0.6.0 release, and L5, v0.7.0 or later) — **Last reviewed:** 2026-12-26

> **Context:** UTXO chains use many block header layouts. Today their readers sit in one file, and adding a layout means
> editing about six `match` blocks in three crates. This plan moves every layout into its own file behind one interface,
> gives each layout a name that a coin entry can select, and later makes the plain 80-byte header the only default.
>
> It replaces [utxo-header-family-selection.md](utxo-header-family-selection.md) and takes over its open steps: the rest of
> H4 (exclusive families) and H5 (identity and stored bytes). The governing rules are CRD ch.37 §37.5.

## Decided (2026-12-17)

1. **Structure:** one trait, one file per layout, one fixed table. `mm2_net_config` already works this way.
2. **All layouts move,** also the ones that work today.
3. **Two steps:** v0.6.0 brings the new code while the default keeps today's detection. From v0.7.0 the default reads only
   the plain 80-byte header.
4. **Two keys, one meaning:** `chain_variant` and `header_layout` are synonyms. An existing `chain_variant` stays as it is.
   A coin without it gets `header_layout`. If both are present, `header_layout` wins.
5. **Height:** every reader gets the block height. Each reader decides whether and how to use it.
6. **Activation check:** built in v0.6.0, not later.
7. **Transactions:** a separate later phase.
8. **No key is mandatory.** From v0.7.0 a coin without a key is expected to have plain 80-byte headers. A missing or wrong
   value is found at activation, not later in a swap.
9. **Same header structure, same file.** Coins share a layout when their headers follow the same rules. Coins with
   different rules are not put under one name.
10. **The default changes late on purpose:** "v0.7.0 or later" leaves time to publish the coins-file changes gradually.

## What the coins look like

Measured on 2026-12-17 from the public Electrum servers of the coins file: 144 coins asked, 122 answered. Each coin gave
its latest 11 headers and 31 single headers spread over its history. 49 coins do not serve plain 80-byte headers.

| Layout | Coins | Key today |
|---|---|---|
| Equihash form (Verus included) | ARRR, BCZERO, BTCZ, CHIPS, CLC, DOC, GLEEC-OLD, KMD, MARTY, MCL, MDX, RAPH, VRSC, ZEC, ZER, vARRR, vDEX | none |
| Merged mining (AuxPoW) | CDN, DINGO, DOGE, DOI, FLOP, LCN, MYDOGE, NMC, NYC, PEP, SHIC, SYS, TRC, TRMP, XMY | none |
| Firo | FIRO, KIIRO | none |
| Flux | FLUX | none |
| Primecoin | XPM (wallet only) | none |
| KawPoW | EVR, RVN, XNA, SHC | `RVN` |
| Qtum | QTUM, RUNES | `QTUM` |
| PIVX | PIVX, DOGEC | `PIVX` |
| LBRY | LBC | `LBC` |
| Kerrigan | KRGN | `KRGN` |
| Riecoin, Meowcoin, Bitcoin Atom | RIC, MEWC, BCA | `BTC` |

The first five rows are the 36 coins without a key. Their `-segwit` entries need the same key.

**Not measured, because no server answered:** ABY, AURE, BOLI, BTGS, CLAM, CRNC, CY, MWC, DP, EMC2, GBX, HTH, JKC, KMDCL,
LC2, PINK, PRCY, THC, TKL, VIA, VRM, UFO. They must be checked before L5.

### What tells the layout of a header

21 of the 122 chains use more than one layout after their first block. In the sample, the header's own version is enough
for all but four:

| Chain | Same version value, two layouts | What decides |
|---|---|---|
| RVN, MEWC | `0x30000000` with 80 and 120 bytes | the header's own time |
| FIRO | `0x20001000` with 180 and 120 bytes | the header's own time |
| BCA | `0x20000000` with 80 and 84 bytes | height (fork at 505888) |

YTN and BC2 changed other rules, not the header: both serve 80 bytes at every sampled height. The sample can miss a short
exception, so each reader is checked against the chain's public source when it is written.

## Design

```rust
// kdf_chain/src/header/layout.rs
pub struct HeaderContext {
    pub height: u64,
    /// Some servers strip the merged-mining proof in a list but not from a single header.
    pub in_list: bool,
}

pub trait HeaderLayout: Sync {
    /// Every name a coin entry may use, the preferred one first.
    fn names(&self) -> &'static [&'static str];
    fn read(&self, reader: &mut Reader<&[u8]>, ctx: &HeaderContext) -> Result<HeaderFields, Error>;
    fn identity(&self) -> HeaderIdentity;
}

// kdf_chain/src/header/layouts/mod.rs
mod flux;
pub static LAYOUTS: &[&dyn HeaderLayout] = &[/* ... */ &flux::Flux];
```

- **A new layout** is one file, its `mod` line, its table line, a test fixture and the coin entry. A layout missing from
  the table is never constructed, so the compiler's unused-code warning reports it.
- **One driver** reads single headers and lists. It passes `start height + position`, records the bytes of each header and
  requires that the list ends exactly at the end of the served bytes. A layout never repeats this code.
- **No guessing.** A reader picks its form by version, then the header's own time, then height. It does not try one form
  after another: some byte counts fit two forms, for example 560 bytes as five headers.
- **One retry stays (R37.5.6).** If a form chosen by version does not fit and the served bytes are exactly 80 per header,
  the headers are read as plain 80-byte ones. A normal header can carry a special version value by chance, and a server can
  strip the merged-mining proof.
- **The header becomes small.** Nothing outside `kdf_chain` uses the layout-specific fields. `BlockHeader` keeps the
  served bytes, version, previous hash, Merkle root, time, bits and nonce. Writing a header returns the served bytes, so
  no layout needs a writer.
- **The coin hint leaves the codec.** `CoinVariant` is removed from `kdf_codec`.

### Identity hash

`identity()` says which bytes are hashed: the whole header, the first 80 bytes (merged mining), or "not known". The survey
confirms the 80-byte rule for the merged-mined coins: each header links to the one before it.

The layout alone does not give the hash function. 15 coins with plain 80-byte headers, such as DASH and RIN, do not link
by double SHA-256. A linkage check for lists therefore needs its own per-coin setting; see *Carried over*.

### Rejected alternatives

| Alternative | Why not |
|---|---|
| Layouts that register themselves (`inventory`, `linkme`) | Rust still needs the `mod` line, and a missing layout shows only at runtime |
| One crate per layout, or loadable plugins | Too heavy for about 30 lines each; loadable code is a risk in software that handles funds |
| New `chain_variant` values for the 36 coins | Released GLEEC KDF versions refuse a coin with an unknown value |
| One key for header and transaction format | The two are independent: the 122 coins already form 23 combinations |
| A table of fork heights per coin | Cannot describe chains that mix layouts (KRGN, MEWC, XMY) |

## Work packages

### L1. Interface, table and all existing layouts (v0.6.0)

No change for any coin. Starts after the FLUX median-time fix (branch `fix/flux-median-time`) and takes its layout over.

> **Built (2026-12-19), in PR #669.** The old and the new readers agreed on the survey headers of all 122 coins before
> the old reader was removed. One change is visible, as intended: a header read with a merged-mining proof is hashed
> over its first 80 bytes, and the SPV checks of a header and of a list use the same hash as the header, which also
> fixes them for FLUX version-100 headers. CRD ch.37 §37.5.13. Differences from the design above: `identity()` takes the
> served bytes, the interface has one more method for the retry as 80-byte headers, and a header keeps the identity
> its layout named when it read it.

- Split `kdf_chain/src/header.rs` into the driver, the trait and `layouts/`. Files: `bitcoin`, `auxpow`, `equihash`,
  `firo`, `flux`, `kawpow`, `kerrigan`, `lbry`, `pivx`, `qtum`, `riecoin`, `kawpow_auxpow_mixed`, and `detect`.
- **`detect`** is today's default as it is: recognition by version, and the retry as 80-byte headers. It stays the default.
- Pass the height on every read path: median time, header sync, SPV reads, the anchor check, block timestamp, both header
  stores and the WalletConnect first-block read. All of them know it.
- Reduce `BlockHeader` as described. Adapt `ElectrumBlockHeaderV12`, which builds one by hand.
- `HeaderReadPolicy` keeps the fallback for `RIC` and `MEWC` and the time-only read, and refers to table entries.
- Stored rows need no migration. They hold height and header bytes, and the hash is computed on each lookup. For
  merged-mined coins the lookup result changes to the chain's real hash.

### L2. Names and keys (v0.6.0)

> **Built (2026-12-20), in PR #681.** CRD ch.37 §37.5.14. On the survey headers of the 22 entries whose `chain_variant` is `BTC`,
> `PPC` or `RVN`, the old and the new policy read the same headers with the same fields, bytes and hash; only the
> reason of a refusal changed where both refuse (BCA and SHC, which need their new values, the EVR genesis and two
> old XNA headers). The new names read every complete survey header of the coins assigned to them, except those EVR
> and XNA headers under `RVN`. The identity of `bitcoin_atom` is the first 80 bytes and that of `primecoin` the
> whole header (10 of 10 links each); a Bitcoin Atom proof-of-stake header has the identity "not known", since no
> such header was available to check. The missing-key line names only the values of R37.5.14d; the default does not
> read the windows of XPM and SHC, so XPM, which has no key, gets no line, and neither would SHC without its key.
> The LCN identity stays in *Carried over*.

- Both keys accept every name in the table; the comparison stays exact and case-sensitive. An unknown value still refuses
  the coin, also in `chain_variant` when `header_layout` is present.
- Existing names stay: the nine `chain_variant` values, `riecoin` and `kawpow_auxpow_mixed`. New names: `auxpow`,
  `equihash`, `firo`, `flux`, `kawpow`, `bitcoin_atom`, `primecoin`, `detect`. `RICK` and `MORTY` select `equihash`.
- New readers: `bitcoin_atom`, `primecoin` and `kawpow`.
- **`kawpow` and `RVN` are two layouts.** `RVN` has the 120-byte form only with version `0x30000000`. SHC has it in every
  header and with other versions, so `RVN` cannot read it. Today only the time-only read gives SHC its median time, which
  is enough for swaps. SHC gets `kawpow`. EVR and XNA keep `RVN`, which reads their current headers.
- `BTC` and `PPC` read only 80-byte headers. `RIC` and `MEWC` keep their fallback until L5.
- **Missing-key message:** when `detect` reads another layout than plain 80 bytes, one log line per activation names the
  coin and the exact `header_layout` value to add.

### L3. Activation check (v0.6.0)

> **Built (2026-12-21), in PR #684.** CRD ch.37 §37.5.15. Every connected Electrum server of a UTXO, BCH or QTUM
> coin is asked once at activation; one read activates the coin, and only headers that no step reads, with no read
> from another server, refuse it. The check of the release gate, run over the 174 such entries of the coins file:
> 156 read the time, none was refused, and the other 18 have no server that could be connected. BCA reads only by the
> time-only split and XPM only header by header, as expected before L4. The SPV refusal covers `KRGN` and
> `bitcoin_atom`, chosen by a method of the layout. Tokens, own daemons and lightwalletd are not checked.

At activation over Electrum, the node reads the current median time with the same function the swaps use.

| Result | What happens |
|---|---|
| Median time read | the coin is activated |
| Headers served, but no time can be read | activation is refused; the message names the coin, the header size and the key |
| No usable server answer | not a verdict: activation goes on as today |

- In v0.6.0 the time-only read counts as a success, so that outdated coins files keep working. L5 makes the check strict.
- **Unfinished swaps:** a swap whose coin is refused is not lost. It waits and goes on once the coin is activated, but its
  lock times run on. No special handling is built for this. The upgrade notes ask operators to finish their swaps first.
- **Release gate:** before a release with L3 or L5, the new build activates every UTXO coin of the current coins file that
  has an answering server. No coin may be refused.
- The refusal uses the error class of an invalid `chain_variant` (`CoinCreationError`).
- The readiness check before a swap starts is built with the FLUX fix. Both checks share one function.
- SPV settings are refused for every layout whose identity is "not known", also when only some of its headers have that
  identity (`bitcoin_atom`). Today only Kerrigan has this rule. No entry of the coins file sets them.
- Native daemon connections are not checked: they do not parse headers.

### L4. Coins file (separate repository, gradually after v0.6.0)

- Add `header_layout` to the 36 coins and their `-segwit` entries.
- Add it also to RIC, MEWC, BCA and SHC, whose `chain_variant` does not describe their headers. `chain_variant` stays.

> **Order matters.** Every Reloaded release from v0.3.0-beta.1 to v0.5.3-beta.1 refuses a coin whose `header_layout` value
> it does not know. If the tags are published too early, those nodes lose KMD, DOGE, ZEC and 35 more coins. Only the
> values for RIC and MEWC are already known to them. GLEEC KDF ignores the key and is not affected.

### L5. Plain 80-byte default (v0.7.0 or later)

Conditions: L4 is published completely, operators had time to update, and the 22 unmeasured coins are checked.

- A coin without either key reads only 80-byte headers. `header_layout: "detect"` brings the old behavior back for one coin.
- **The activation check becomes strict:** the selected layout itself must read the headers. If it cannot, activation is
  refused. This covers a manually added coin with a missing or wrong key.
- When the even split of the time-only read (step 2) gives times outside the range check, step 3 is not tried today,
  and since L3 that refuses the coin. Before the check becomes strict, decide whether such a list goes on to step 3.
- The time-only read stays for running swaps, for the case that a chain changes its headers while the node runs.
- A `QTUM` or `QRC20` entry without a key is no longer read as Qtum. Every such entry of the coins file has the key. This
  replaces the decision of 2026-10-25 to keep that exception.
- The fallback for `RIC` and `MEWC` ends. `header_layout_fallback_families` stays accepted, has no effect and logs that.
- Without the check of L3, an outdated coins file would break claims and refunds of the Equihash coins: their time is at
  byte 100, and the time-only read looks at byte 68.

### T1. Transactions (later phase, own plan)

Recorded here so that it is not lost:

- The general transaction reader does not know the coin and tries three formats in turn.
- Unsigned transactions are built by hand in five places, and signed ones in three. Each new field has to be added to all.
  They already differ: the NavCoin trailer is missing in the version 2 swap builders.
- Direction: one builder for unsigned transactions, and a reader that is told the format from the existing keys (`isPoS`,
  `isPoSV`, `overwintered`). No new umbrella key.

## Carried over from the earlier plan

Still open there, and not solved by L1 to L5:

| Item | State |
|---|---|
| Linkage check of header lists (R37.5.6, R37.5.7) | required by the CRD, not built. It compares the headers of a list that is read anyway: no extra download, no reindexing. Needs the block hash rule per coin. Blocks no swap; needed before SPV is used for more coins |
| Block hash rules of KawPoW, Firo, Verus and Riecoin | not specified. Until then their linkage check is skipped |
| Header lists of Electrum protocol 1.6 | servers return each header separately, so a list needs no splitting. Worth adding to the driver later |
| Header read of the Lightning code | always plain 80 bytes. Correct for Bitcoin; to be changed only if Lightning supports a coin with another layout |
| Live BCA swap in the lab | one swap finished; the remaining cases wait since the chain stood still on 2026-11-05 |
| LCN block hash | every block is merged-mined, and its headers link neither by the first-80-bytes hash nor by the whole-header hash. Wallet-only, so no check depends on it. Stays open (decided 2026-12-20): it gets no layout name of its own for now, so it keeps the `auxpow` identity |
| Electrum 1.2 headers (JSON form) | defect: the hashes taken from the JSON are not reversed, so the bytes made from such a header, which go into the header stores, carry the previous hash and the Merkle root in the wrong byte order, and its hash is wrong. A Merkle proof or a linkage check against such a stored header would fail. The tests pin today's value and say so |
| Electrum 1.4 header hash | defect: the hash of a header in the 1.4 form is the first 32 served bytes, not a double SHA-256. It reaches the best-block hash used by Lightning |
| Server agreement on a block | the comparison of two servers' answers for one block uses the first 80 bytes. For Equihash and proof-of-node headers two blocks that differ only after byte 80 would look the same; comparing the identity hash would be exact |
| Header fields | the six fields of a header are public. Setting one changes neither its bytes nor its hash (a test pins this); private fields with getters would make that impossible to miss |
| SPV work check of merged-mined headers | with `difficulty_check` the SPV list check compares a merged-mined header's own hash with its target, but the work of such a block is in its parent block, so the check fails, before L1 as after it. Refuse `difficulty_check` for these coins or check the parent header |

## Tests

- **Same result before and after (L1):** the old and the new reader run over the same captured headers of all 122 coins
  and must agree on every field and on the bytes. The old reader is deleted only then.
- **Fixtures:** per layout one 11-header list, one single header, and one list across each layout change (FIRO, RVN, MEWC,
  BCA, PIVX, FLUX), with source and height.
- **Height:** a BCA list across block 505888 reads 80 and 84 bytes correctly.
- **Special versions on plain headers:** 80-byte headers with the versions `0x30000000`, `0x20001000`, `0x00010004` and
  with the merged-mining bit are read as plain ones.
- **Median-time network tests** that exist today (`rvn_mtp`, `qtum_mtp`) give the same results.
- **Names:** both keys accept every name; `header_layout` wins; unknown values are refused; names are unique.
- **Activation check:** each row of the L3 table against the stub Electrum server.
- **Targets:** also `wasm32-unknown-unknown` for `coins` and `mm2_main`, because the browser header store changes.
- **Lab:** one claim and one refund over Electrum for an Equihash, a merged-mined and a KawPoW coin.

## Documentation

- **CRD ch.37:** a new clean-room-original subsection for the table, the names, the height and the activation check.
  Text that has passed the clean-room gate stays unchanged; dated notes follow it. Two rules need a note: the closed value
  sets, and the statement that `header_layout` is not expected in the shared coins file (R37.5.1, R37.5.9).
- **`GLEEC_COMPATIBILITY.md`:** the activation refusal (L3) and the plain default with its way back (L5).
- **`CHANGELOG.md`:** the new names, the log message and the refusal in v0.6.0; the default as a breaking change in L5.
- **Upgrade advice, strongly worded:** finish all running swaps and update the coins file before the upgrade. It goes into
  the upgrade notes of v0.6.0 and of the L5 release, into *Before you upgrade* in `README.md`, and into
  `OPERATOR_QUICKSTART.md` §9, which today also allows to only note the running swaps.

## Order and size

| Step | Needs | Size | Release |
|---|---|---|---|
| L1 | FLUX fix | large, mostly moved code | v0.6.0 |
| L2 | L1 | medium | v0.6.0 |
| L3 | L1 and the readiness check of the FLUX fix | small to medium | v0.6.0 |
| L4 | release of v0.6.0 | small, in several steps | coins file |
| L5 | L4 | small | v0.7.0 or later |
| T1 | own plan | medium to large | not scheduled |

Each of L1, L2, L3 and L5 is one pull request.
