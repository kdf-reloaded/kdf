# Plan: ARRR native mode and the Ironwood pool

**Status:** planning (the v0.4.0 items shipped in PRs #227 to #288; native mode and the rest of the Ironwood pool are not designed yet) — **Last reviewed:** 2027-01-02

> **Context:** decided by the maintainer on 2026-10-28 (Decision X). Release 0.3.0-beta stays
> Sapling-only. It builds version-6 transactions that carry a Sapling bundle and an empty Ironwood
> bundle (CRD ch.39 R39.6.4), and it refuses native-mode activation of a shielded coin
> (ch.39 R39.11.1a). This plan collects what has to exist before native mode and the Ironwood pool
> can ship. The v0.4.0 part (the next section, and the capability word of §4) is merged; the rest
> targets a later release and is not settled design yet. Each item needs its own analysis pass, and
> the CRD rules come first.
>
> **Scope decided on 2026-11-04.** The ARRR wallet and ARRR swaps stay Sapling-only. v0.4.0 takes
> two items from the Ironwood pool: receiving payments that come from Ironwood wallets, and paying
> Pirate1 addresses (next section). Native mode, Ironwood scanning and spending, and Pirate1
> receiving addresses move to a later release. Ironwood swaps are reconsidered only if the reference
> gains that capability.
>
> **Note (maintainer, 2026-12-30):** native mode (§1 below; moved to a later release on 2026-11-04,
> set aside by the maintainer on 2026-11-08) and the Ironwood pool and Pirate1 receiving addresses
> (§2 and §3 below) are unparked with raised priority. The reason is the direction the Pirate Chain
> project has told this project's maintainer: HTLC support in the Ironwood pool, and an earlier
> deprecation of the Sapling pool. The Ironwood wallet core comes first: keys from the seed for
> iguana and HD wallets, scanning, balance and history, and a Pirate1 receiving address, with the CRD
> rules before the code. Native mode follows.
> Both aim at 0.7.0, but not at any cost, and neither may wait for the planned move of the Zcash
> libraries. The swap question of §2 is open again; the Status line above is unchanged.

## In v0.4.0

Pirate Chain's own wallets hand out Pirate1 (Ironwood) addresses by default, and pay from
Ironwood notes. A Sapling-only wallet therefore needs these two items to keep working next to them.

| Work package | What it does | CRD | Code | Evidence | State |
|---|---|---|---|---|---|
| Ironwood deposits | A Sapling output inside a transaction that also carries Ironwood actions is found, counted (pending, then spendable) and spent like any other. | ch.39 R39.8.0bb, T39.8.0i | tests only: the compact conversion already drops the Ironwood actions | mainnet deposit from an Ironwood wallet to a lab wallet, then spent | tests in PR #242; live deposit passed 2026-11-06 (release tests, rows ARRR-L3 and ARRR-L4); the missing pending display before mining is fixed in PR #263 |
| Pirate1 withdrawals | `validateaddress` accepts a Pirate1 address; `withdraw` pays it from Sapling notes with one Ironwood output in an output-only bundle anchored at the empty tree, a fixed 0.0001 ARRR fee and Sapling change; the submitted transaction is recorded like any withdrawal. | ch.39 §39.6.5 (R39.6.5a–R39.6.5i, T39.6.5a–T39.6.5e) | address type and network prefix; a withdraw-only Ironwood output; a spends-disabled option in the vendored builder; fee; broadcast record. No new dependency: the pinned builder already carries the Ironwood output and the prover | mainnet withdrawal from a lab wallet to an Ironwood wallet, seen by that wallet; first proving-key build timed | code in PR #246; live round trip passed 2026-11-06 (release tests, rows ARRR-L2 to ARRR-L6); the history row names the Pirate1 recipient since PR #268 (ch.39 R39.8.9d2) |

- **First step:** T39.6.5a. Parse a mainnet transaction with Ironwood actions, and verify its proof
  with this project's own verifying key. It shows that the pinned libraries match the chain before
  any building code is written.
  *Done 2026-11-05 (PR #242):* the Ironwood bundles of two mainnet transactions verify with
  this project's own verifying key.
- **Reference answer (gated 2026-11-04):** the reference refuses a Pirate1 address (ch.39 §39.5A).
  Reloaded's acceptance is a local, additive divergence without a switch back (maintainer
  decision, 2026-11-04), recorded in the compatibility row.

## Scope (a later release, except the items above)

### 1. Native mode (a shielded coin served by its own full node)

**Decided (maintainer, 2027-01-02).** Native mode keeps the shielded wallet in the same local wallet
database as Light mode. The node is only the source of blocks and transactions and the broadcast
path. The swap questions reuse the block walk of CRD ch.39 §39.11.5B (PR #813), with the node in the
place of the `lightwalletd` endpoints: blocks come from `getblock` and single transactions from
`getrawtransaction`. No daemon wallet and no address index are used, for the wallet or for swaps.
Reading blocks whole turned out to make the node's transaction index unnecessary too (section "The
transaction index is not needed" below).

**Design principle (maintainer, 2027-01-02): a trusted source's state is believed alone.** When the
node uses a full node, it believes that node's state alone. A question that Light mode answers only
with two agreeing servers (R39.11.5B.5(c)) is answered from the node. The same holds in Light mode
for a server that the user marks as trusted: that one server's state is enough. In native mode the
Merkle-root check of each block stays: it guards against a broken read, not against the node. The
Light-mode half, a trusted mark per server and its use in R39.11.5B.5(c) and (d), belongs to the
block-walk plan ([`arrr-htlc-lightwalletd-txwalk`](arrr-htlc-lightwalletd-txwalk.md)).

#### How the reference does it (Spec Reader at `v2.6.0-beta` and `v3.0.0-beta`, gated 2027-01-01)

- **The wallet.** The reference's native mode also feeds a local wallet database from the node. It
  reads each block with its transactions, turns it into the compact form, and scans that with the
  same scanner and files as Light mode. It imports no key and reads no shielded value from the node.
  So the model above is the reference's model for the wallet.
- **The swaps.** They do use the node's wallet. The HTLC address is imported as watch-only before the
  payment, and the already-sent and spend questions read the node wallet's lists of its own
  transactions. That path depends on the node wallet's import history, and it cannot see a spend of
  the counterparty's HTLC, which this node never imported. Reloaded does not take it over.
- **Version 6.** The reference's pinned parser reads transactions up to version 4. Its native sync
  stops at the first block that holds a version-6 (Ironwood) transaction, and Ironwood transactions
  are on ARRR mainnet since the activation at 4,161,185.
- **Other gaps that Reloaded does not repeat:**
  - no request timeout and no retry limit on a node that hangs or is down;
  - no sync-start control: it always starts at the coin's checkpoint, more than two million blocks
    back for ARRR;
  - history confirmations follow the node's tip while the balance follows the scanned height.

Four ch.39 statements described a native mode built on the node's wallet. Status notes of 2027-01-02
correct them (after R39.8.0ao and R39.8.0ag, in §39.8.0.3 and at the end of the §39.8.0.7 tests).

#### Facts about the node (public Pirate node source, commit `b14db80bfc1a`)

- **Transaction index.** It is always on: the node sets it and its `-txindex` switch is disabled. So
  `getrawtransaction` answers for any mined transaction on every Pirate node. Native mode does not
  rely on it (below).
- **Mempool first.** `getrawtransaction` looks a transaction up in the mempool before it asks the
  index, so a mempool transaction is served with or without the index.
- **Blocks.** `getblock` with verbosity 0 returns the whole serialized block, every transaction
  included, in one request.
- **Tree state.** `z_gettreestate` returns, for a given height, the Sapling and Ironwood tree roots
  and frontiers, with a pointer to an earlier block when they did not change. That is what a wallet
  needs to start at a height other than the Sapling activation.

#### Design

- **The block source.** Each height is read with `getblockhash` and `getblock` (verbosity 0).
  - The block is decoded with the Zcash reader (R39.11.16a), which reads every version the chain
    carries, version 6 included.
  - The block's transaction identifiers must give the Merkle root of its header, and the header must
    hash to the block hash asked for. So the identifiers of the block's transactions are bound to its
    hash, which a compact block from a `lightwalletd` server is not (R39.11.5B.5(c)).
  - For transactions of version 5 and later, the identifier commits to the effecting data only (inputs
    with their previous outputs, outputs, shielded effects), not to the authorizing data such as the
    input scripts. That covers what the walk matches: the previous outputs a transaction spends and
    its output scripts. The secret read from an input script is checked against the secret hash on its
    own (R39.11.5B.4).
  - Step 0 confirms Pirate's identifier rule for version 6, and the Merkle check on blocks with
    version-6 transactions, before any rule relies on it.
  - A block that fails to decode or to match stops the round with an error status. The next round
    tries it again. Nothing is skipped, and the sync never stops for good.
- **The compact-block cache.** Each block is turned into the compact form by the listing rule of
  Pirate's `lightwalletd` (a transaction with a Sapling spend or output, or Ironwood actions) and
  stored in the same cache as Light mode's. The scanner, the wallet database, the rewinds and the
  checks of R39.8.0n do not change.
- **The walk rows for free.** The same pass writes the walk-cache rows of R39.11.5B.9 for every
  transaction of the block, the transparent-only ones included, from the bytes it already holds. The
  block walk then needs no transaction read inside the synced range to decide "not spent". A row
  holds the previous outputs and the scripts, not the bytes. When a row shows a spend, the walk reads
  the row's block again with `getblock` at the row's height and takes the spending transaction from
  it, for the secret and for the answer.
- **The start.** The sync start works as in Light mode (a date or a height, R39.8.0h). The start's
  tree state comes from the node's `z_gettreestate`. The reference has no such control, so this is a
  local, additive divergence.
- **One height authority.** The node's tip (`getblockcount`) is the tip for confirmations, expiry and
  the builder's target height, with a fresh read where R39.11.10a asks for one in Light mode.
  Balance and history follow the scanned height, as in Light mode.
- **Sends.** They are built locally from the wallet database and broadcast with `sendrawtransaction`.
  The in-flight exclusion of §39.8.0.7 applies unchanged.
- **Pending receipts.** The mempool poll of R39.8.0ai reads the node's `getrawmempool`, then each new
  transaction once with `getrawtransaction`. A pending receipt is reported as in Light mode
  (R39.8.0ag). The reference reports none, so this is a local divergence, and the compatibility notes
  say so.
- **Swaps.** The block walk of §39.11.5B runs with the node as its only endpoint.
  - A recovery's "not spent" and the spend watch's final check (R39.11.5B.5(c) and (d)) are answered
    from the node alone, by the design principle above, when every block of the window passed the
    Merkle check and the node reports that it is synced.
  - **Already sent.** After the own-send record, the wallet source of R39.11.5B.8 reads the node's
    mempool. The node returns whole transactions with every nullifier, so its mempool condition is
    evidence in native mode, and the check of the block-walk plan's step 2 that a `lightwalletd`
    server delivers its mempool does not apply to the node.
  - **The next source for already sent.** Native mode has no address index and no Electrum, the later
    sources of R39.11.5B.1. When R39.11.5B.8 gives no answer (for example, a wallet start above the
    window), the next source is the funding match of R39.11.5B.4 over the blocks from the swap's start
    block to the tip, read whole, plus the node's mempool. It answers "sent" on a match. It answers
    "not sent" when every block of that range was read and checked and the mempool read completed
    with no match.
  - The spend watch polls the node.
  - The transaction-index probe of R39.11.5B.6 is not needed.
- **The transaction index is not needed.** Every question finds its transactions in whole blocks or
  in the mempool:
  - **The walk.** Inside the synced range, the rows written from the raw blocks answer it, and a spend
    they show is taken from its block, read again whole. Outside the synced range (a recovery of a
    swap older than the wallet), the window's blocks are read whole with `getblock`.
  - **The window's start.** It is the funding transaction's mined height when the walk rows or the
    swap record know it. Otherwise it is the swap's start block, which the swap record keeps
    (R39.11.5B.8 uses it too). A funding transaction is then found in the blocks it reads.
  - **Already sent.** A "sent" answer takes the payment's bytes from the wallet database or from its
    mined block, read whole.
  - **Confirmations and the counterparty's payment.** The height of a transaction the swap waits for
    comes from the blocks the sync reads.
  - **The mempool.** `getrawmempool` and `getrawtransaction` for a mempool transaction, which the node
    serves from its mempool.
  - **History.** Its rows come from the wallet database and the node's own records, as in Light mode.
    Nothing is fetched.
  - **The scope.** This covers the wallet and the swap paths. An RPC that takes an arbitrary mined
    transaction that is not the wallet's would still use `getrawtransaction`, and with it the index.
    Pirate's node keeps the index on.
- **Ironwood activation from the node** (drafted on 2026-10-26, never built):
  1. A configured `ironwood_activation_height` is used as is.
  2. Otherwise, before a transaction is built, the node's `getblockchaininfo` is read. An Ironwood
     entry among its network upgrades that carries an activation height is recorded as the
     discovered height.
  3. Otherwise, the node's consensus branch for the next block decides, as the Light-mode server
     branch does (ch.39 R39.6.4(c)). Ironwood's branch means active from the tip; another known
     branch means not yet active.
  4. Anything unreadable or not understood refuses the build with
     `BuilderHeightError::IronwoodActivation`. Native mode never guesses, and never builds version 4
     once the node reports Ironwood's branch.
- **The node connection** (maintainer, 2027-01-02).
  - **Local node.** The credentials and the port come from the node's configuration file, as today.
  - **A node on another host** (another machine of the LAN, a container or a virtual machine): the
    activation request names the host, the port and the credentials, because the configuration file
    is not on this machine. A plain-HTTP connection to a host other than this machine is allowed. It
    logs one warning per activation saying that the credentials travel unencrypted, and is never
    refused.
  - Every request has a timeout. A node that is down or hangs shows a `TemporaryError` status
  with its reason during activation and a log line after it. A send that waits for a sync round has a
  bound.
- **What is dropped.** The node-wallet calls of the old native client (`z_getbalance`,
  `z_listunspent`, `z_sendmany`, `z_importkey`) and the old commitment-tree loop are not used by the
  new native mode, and are removed with it.
- **The end of the refusal.** R39.11.1a is lifted only after a live activation, a send, a swap in
  each role and a recovery on mainnet.

#### Steps

Each step is its own pull request, stays green on its own, and keeps R39.11.1a in force until step 4.
The Ironwood wallet core comes first (the note of 2026-12-30 above), and step 3 needs the walk of the
block-walk plan's step 3 ([`arrr-htlc-lightwalletd-txwalk`](arrr-htlc-lightwalletd-txwalk.md)).

0. **Measurements and CRD rules.** On a local Pirate node: `getblock` at verbosity 0 per second and in
   bytes, over a mainnet range with version-6 blocks; Pirate's version-6 identifier rule and the Merkle
   check on version-4 and version-6 blocks; `z_gettreestate` with its pointer to an earlier block; the
   shape of `getblockchaininfo`'s upgrades and the field that says the node is synced; `getrawmempool`.
   Then the native rules as a Reloaded-original section of ch.39.
1. **The block source and the wallet.** The node client with timeouts and a configured host, the block
   read and its checks, the compact form and the walk rows, the start from a tree state, the statuses,
   and the height authority. Balance and history. Tests against scripted node answers and recorded
   mainnet blocks.
2. **Sends.** Withdraw, the in-flight exclusion with the §39.8.0.7 harness, the pending receipts from
   the node's mempool, and the Ironwood activation from the node.
3. **Swaps.** The block walk with the node as the source and its answers from the node alone, the
   window's start, the already-sent read, the spend watch, recovery, and the taker's start check.
4. **The lift.** R39.11.1a lifted, the compatibility and operator documents, and the lab rows on
   mainnet: an activation from a recent start; a withdrawal; a swap as maker and as taker; a
   recovery; a node stopped during the sync; a block with version-6 transactions.

#### Size and risks

- **Effort:** about 14–19 working days for steps 0–4, plus the lab rows: step 0 2 days, step 1 4–6,
  step 2 3–4, step 3 3–5, step 4 2.
- **Sync cost.** A start far back reads every block once. The step-0 measurement decides whether a
  fresh wallet needs a recent start by default.
- **Decoding.** Every transaction of every block is decoded, not only the shielded ones, so any
  version the reader cannot read stops the sync at that block. The step-0 range and the recorded
  blocks of step 1 cover the versions on mainnet.
- **The node must be synced.** A node that is still catching up serves an old tip. The node's sync
  state is read before a swap question is answered, and a node that is not synced gives no answer.
  Step 0 confirms which field of `getblockchaininfo` says so.

#### Answered questions (maintainer, 2027-01-02)

1. **A recovery's "not spent" from one node.** The own synced node is enough, as the general design
   principle above says. The Merkle-root check stays.
2. **A node without a transaction index.** Dropped: native mode needs no index (section "The
   transaction index is not needed"). ARRR is the only coin of the family in the coins file, and its
   node keeps the index anyway.
3. **One wallet database for both modes.** Shared, as in the reference. A change of mode is handled
   like a change of the sync start (R39.8.0h).
4. **The node's host.** A configured host is allowed, plain HTTP included, with a warning in the log
   (section "The node connection").

### 2. The Ironwood pool

Today the project builds no Ironwood bundle and does not scan for Ironwood-pool notes. v0.4.0
adds only the withdrawal output and the deposits of the section above. The rest is to be specified
from public Pirate Chain documentation and the dictated transaction format:

- **Scanning:** detecting and decrypting notes this wallet receives in the Ironwood pool, and
  keeping their witnesses. Balance and history then include them.
- **Spending:** building Ironwood spends and outputs, including change, fees, and moving funds
  between the Sapling and Ironwood pools.
- **Key derivation:** the Ironwood spending and viewing keys from the wallet seed, for both
  iguana and HD wallets.
- **Swaps:** whether HTLC payments, fees and refunds stay transparent P2SH funded from Sapling
  (as today), or may be funded from the Ironwood pool.

### 3. Pirate1 addresses

The address form that goes with the new pool. Parsing, validation and use as a withdraw
destination are in v0.4.0 (ch.39 R39.6.5a–R39.6.5c). Use as the wallet's own receiving address,
which needs Ironwood keys and scanning, stays for a later release.

*Facts established 2026-11-04 (KDF Spec Reader; passed the KDF Dirty Gate on
2026-11-04, measure 0.00; recorded in chapter 39 §39.5A and R39.5.14, whose
provenance footer carries the clearance):* the reference answers an
Ironwood (`pirate1…`) address with `is_valid: false` on `validateaddress` and
with the `InvalidAddress` error on the task withdraw route, decoding under the
Zcash main-network Sapling prefix, and has no legacy `withdraw` for a shielded
coin at all; a shielded coin's per-coin protocol information at the reference
is the transparent address-format descriptor, and a reference counterparty
accepts a value that extends that descriptor with trailing bytes and matches as
before, so a version-6 capability word must be enforced on the Reloaded side in
both roles.

### 4. Counterparty version-6 capability (decided 2026-11-04)

An ARRR swap must never start with a node that cannot build version-6 transactions. GLEEC KDF
cannot build for the post-Ironwood chain at all (CRD ch.39), and users cannot tell such a node
apart from a Reloaded one. The maintainer decided:

- **Decision BM:** ARRR's protocol information carries a capability word saying the node builds
  version-6 transactions. Reloaded requires the word from the counterparty, with a switch that
  is on by default.
- **Decision BN:** Reloaded 0.3.0-beta.1 nodes, which build version 6 but send no word, are
  declined for ARRR swaps too.
- **Decision BO:** the order-book answer shows no capability flag.
  *Revised on 2026-11-20:* the answer still shows no flag, but it no longer lists an order that
  lacks a capability the node requires (the "Order book" row below).

| Part | What | CRD | State |
|---|---|---|---|
| Capability word | A generic word after a coin's first value in its protocol information, sent only by coins that opt in. The reader fails closed. The order-match layer carries the bytes unchanged and logs declines. | ch.59 §59.4A (R59.4A.1–R59.4A.7, T14) | CRD PR #227, code PR #235 (generic part), both merged 2026-11-05 |
| ARRR requirement | ARRR sends `tx_v6` always. Inside the Ironwood window it declines a counterparty without it, on the taker and the maker path, with the per-coin switch `require_v6_counterparty` (default on). One debug line per decline, and at most one warning per coin per hour with the count. | ch.39 R39.6.4f, T39.6.4f | CRD PR #230, merged 2026-11-05 |
| ARRR predicate code | The shielded coin's protocol information and acceptance check, the switch, and the logs. Stacked on the capability-word code. | — | code PR #241, merged 2026-11-05 |
| Order book | The `orderbook` and `best_orders` answers, the order-book event stream and the node's own `orderbook_depth` counts leave out an order that lacks a capability the node requires (ARRR `tx_v6`, BC2 `sighash_suffix`). `best_orders` is refilled from the pair's full book, and `buy`/`sell` naming only such orders are refused at once. The requirement's switch is the opt-back. Relay answers are unchanged. | ch.59 §59.4C (R59.4C.1–R59.4C.8, T16) | CRD PR #446, code PR #447, for the 0.4.1 patch release |

### 5. Transparent addresses in the shielded history (done for the node's own swap transactions)

`z_coin_tx_history` lists no transparent address. That covers the transparent inputs of
CRD ch.39 R39.8.9c and the transparent outputs of R39.8.9d: an ARRR swap's payment to its
script address, the spend or refund from it, and fee outputs. The shielded fee address that
a swap's fee payment pays is not listed either. Those rows show an empty or wallet-only `from`
and `to`, so a user reconciling a swap sees funds leave or arrive with no counterpart address.
The status note under ch.39 R39.8.9e records the gap, which was found by reading the code. For the
node's own swap transactions, the lab row "ARRR swap history", Part B, passed on 2026-11-07 with the
change of PR #277 (release tests 0.4.0-beta.1).

**Decided** on 2026-11-07 as a separate change, after the fix that lists the wallet's own address
in one form and names a withdrawal's recipient (ch.39 R39.8.9d1, R39.8.9d2; PR #268). Done in
PR #277 (see below). Size: S–M.

What it needs:

- the addresses, recorded at broadcast from the transaction this node built: the outputs of a
  swap payment and a fee payment, the script address a spend or refund spends (it follows
  from the redeem script the input carries), and the shielded fee address. They go into the
  store of ch.39 R39.8.9d2, with several addresses per transaction, each on its `from` or `to`
  side. Nothing is fetched from the light endpoint;
- an as-built note and tests in ch.39 (the rules exist);
- one live swap in the lab, to see the payment, spend or refund rows: done 2026-11-07 (release
  tests 0.4.0-beta.1, row "ARRR swap history", Part B).

Rows from before the change keep their empty sets.

**Done** (2026-11-07) for the transactions the node builds for a swap: ch.39 R39.8.9d3 and
T39.8.9d3, PR #277. The transparent addresses of a transaction another wallet built (a payment
from a transparent address, for example) stay unlisted, because nothing is fetched.

Later, if it matters: each scan pass checks every kept entry of a mined transaction against the
wallet database, and each history page reads the whole record. Both grow by one entry per
transaction the node builds, which is cheap at today's sizes. Marking an entry once its
transaction is mined, or joining the record into the wallet-database query, would make both
cost only the new entries.

### 6. Fee of a shielded history row (done for the node's own sends)

`z_coin_tx_history` reported `transaction_fee` 0 on every row, although a withdrawal's answer
names its fee. A live withdrawal in the release tests showed it on 2026-11-07. CRD ch.39 R39.8.9e
computes the fee from the full transaction, which a Light-mode wallet does not have.

**Done** (decided 2026-11-07) in PR #288, ch.39 R39.8.9e1: an own send (a withdrawal, a swap
payment, a swap fee payment) reports the fee the node recorded at broadcast. A transaction
another wallet built, a swap spend or refund, and an own send found again after a rebuild of the
wallet database report 0.

Later, if it matters: a swap spend or refund could record its fee when it is built, as item 5
records its address. The fee of a transaction another wallet built would need the full
transaction from the light endpoint.

## Open questions

- Which reference behavior, if any, applies? The reference builds no version-6 transactions.
  Native-mode parity questions go to the Spec Reader before any CRD rule is written.
- Do the light-mode backend (lightwalletd) and its compact format already carry Ironwood-pool
  outputs, or does scanning that pool need a backend change? *Answered 2026-11-04 from Pirate's
  published lightwalletd source:* they do. Ironwood actions travel in `CompactTx` field 6, and the
  Ironwood tree in `TreeState.ironwoodTree`. Scanning the pool needs an adapter on this side, not a
  backend change.
- Can native mode and light mode share one wallet database for the same seed, or must they stay
  separate? *Now open question 3 of §1.*
- Is the capability word of section 4 temporary, as the maintainer expects (Decision BO)? If
  capabilities keep being needed, a far more universal flag, for every coin and visible to users,
  needs its own analysis (CRD ch.59 D5).

## Not in this plan

- Detecting a second instance on the same seed, and showing that instance's change while it is
  unmined. That stays with the two-daemon item of
  [`shielded-in-flight-note-locking`](shielded-in-flight-note-locking.md).
