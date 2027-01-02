# Plan: external funding backend (a host wallet funds the swap payments of a coin)

**Status:** planning (second round, with the first host's answers; no code, no CRD chapter yet) — **Last reviewed:** 2027-01-02

> **Context:** the Pirate team asked (2026-12-12) for an optional mode in which a host wallet that
> has already synced a shielded coin serves as that coin's wallet for the node, so that a user does
> not wait for two syncs. As the request describes it, the wallet and the node it embeds each
> download, cache and scan the chain for the same funds today.
>
> **Shape decided by the maintainer on 2026-12-13.** If this is built, it is a narrow, coin-neutral
> *funding backend*, not a general wallet backend:
>
> - the host reports balance and status, holds an amount for each swap, and builds and signs the
>   transactions by which a swap funds something (the fee payment and the swap payment);
> - the node states the outputs and the swap parameters they come from, validates what the host
>   built, and broadcasts it; HTLC construction and validation, HTLC spend and refund, swap state and
>   recovery stay in the node;
> - the interface uses neutral names (no coin or pool name), so that other families (UTXO wallets,
>   hardware wallets behind a host) can implement it later;
> - a reference backend runs in CI without any third-party wallet.
>
> **Two rounds of answers from the first host** (2026-12-15 and 2026-12-26) and the maintainer's
> decisions on them (2026-12-21 and 2026-12-30) are worked into this version. The main changes:
> a hold per swap before either party pays; the host recomputes the outputs from the swap
> parameters; three reservation states; three modes of a stop; a recovery document for every step
> after the first irreversible payment; and the node's chain connection stays its own, optionally
> through a node-wide proxy that is now a plan of its own
> ([`node-outbound-proxy`](node-outbound-proxy.md)). The relay of the first draft is dropped.
>
> **A third round of answers** (2027-01-02) confirmed this shape and answered the four questions that
> were open with the first host (the authentication of the socket, the finality values, the stop
> modes, the template). They are worked in below and listed under "Decided in the third round".
>
> This document is input to a design pass. Nothing here is scheduled for a release, and no work
> package starts implementation until the maintainer says so (see "Order of work").
>
> **For a reader on the host wallet's side.** What a host has to provide is in "Operations", "Host
> states", "The hold" and "Reservation"; what a host that stops serving costs a running swap is in
> "What a host that stops serving costs" and "Recovery after the first irreversible payment"; the
> points still open with the wallet's developers are under "Open questions".

## Management summary

**What it is.** An optional mode for one coin of the node. The user's wallet (the host; the Pirate
team's wallet would be the first) has already synced the coin, so the node does not sync it a second
time. The host funds the two transactions a swap pays with; everything that makes a swap safe stays
in the node. A counterparty sees no difference.

```
 the user's device
+----------------------------------------------------------------------+
|  Host wallet                            Node (KDF Reloaded)           |
|  seed and spending keys                 orders and matching           |
|  sync, notes, balance       funding     swap state, saved requests    |
|  hold per swap,            interface    HTLC keys, spend, refund      |
|  input selection          <---------    validation of what was built  |
|  recompute, build, sign   --------->    broadcast                     |
|                                                                      |
|  mobile: the node is linked into the app, the interface is callbacks |
|  desktop: the node is a separate process, the interface is a socket  |
|                                                                      |
|  optional: a SOCKS5 proxy of the host (for example Tor)  <---------- |
+------------------------------------------+---------------------------+
                                           |  the node's own servers,
                                           |  directly or through the
                                           v  proxy
                                   lightwalletd servers
```

- The node is the client of the funding interface; the host never calls the node's swap logic.
- **The node broadcasts, always.** The host returns signed bytes and does not send them.
- **The node's chain connection is its own** servers, as today. With the node-wide proxy
  ([`node-outbound-proxy`](node-outbound-proxy.md)) every connection of the node goes through the
  host's proxy, with no direct fallback; the funding interface does not change with it.
- **Three capabilities, kept apart:** chain access (the node's own, through the proxy where one is
  set), authorizing new payments (the host's hold and build), and recovering existing swaps (the node
  alone, with no host and no session).

**Who does what.**

| Group | Node (KDF Reloaded) | Host wallet | Why |
|---|---|---|---|
| Sync and chain view | no wallet scan; its own chain view for swaps (tip, confirmations, HTLC detection) | syncs the wallet once | one sync instead of two is the purpose; the node still has to judge the chain itself |
| Notes, balance, pools | asks the host; its orders follow the answer; answers "funding backend not ready", never zero, while the host is not ready | holds the notes; reports spendable, reserved and available funds | only the wallet knows its notes, and which of them can fund a swap payment |
| Hold per swap | asks for a hold before either party pays; declines the match if refused | holds an amount for the swap, against its own sends and other swaps; may reserve notes internally | a refusal after the counterparty paid its fee costs the counterparty that fee |
| Input selection and reservation | none; keeps its ledger of amounts that swaps will need | selects and reserves at build time, durably, shared with its own sends; disjoint inputs for fee and payment | one authority, so that two engines never pick the same input |
| Building, proving and signing the fee payment and the swap payment | states the outputs and the swap parameters they come from, the heights and the fee rule | recomputes the outputs from the parameters and refuses a mismatch; builds, proves, signs, returns the bytes | the spending key stays in one place; both sides check each other |
| Validation before broadcast | checks every output, the heights and the fee, as the counterparty will | none | a faulty host can fail a swap step, but cannot make the node send what it did not ask for |
| Broadcast and chain connection | broadcasts over its own servers, through the proxy where one is set | may provide the proxy | the node needs the server's answer unchanged to tell accepted, already known and refused apart |
| HTLC keys, construction, spend and refund | all of it | provides the receiving address, once | spend and refund must work before their deadlines without the host |
| Swap state, saved requests, recovery | all of it; a request is saved before it is sent to the host | answers a look-up by the request's identifier | a restart must not fund twice |
| Orderbook and matching | all of it; no swap of the coin starts while the host cannot fund | none | the trading protocol is unchanged |
| Seed and keys | no spending key and no wallet database for the coin; the keys of the HTLCs | seed and spending keys | the keys of the funds are not copied |
| Host states: lock, wallet switch, decoy | reads one of four states; funds only when the host is ready; a stop can be refused, wait for running swaps, or be immediate | decides which of its modes maps to which state, and what it shows | these are the host's product decisions; the node only needs the chain before the deadlines |
| Watchers (a separate work) | hands a swap's spend and refund to watchers, once watchers cover the coin | nothing | once a watcher has acknowledged, a running swap no longer depends on the node reaching the chain |

**Decided in the second round** (2026-12-21 and 2026-12-30):

- the node-wide proxy is its own plan and comes first; the relay (way B) and its work package E9 are
  dropped;
- a hold per swap, refused before either party pays when the host cannot fund both transactions from
  disjoint inputs;
- the host recomputes the outputs from the swap parameters and refuses a mismatch; the node still
  validates;
- JSON-RPC 2.0 messages, length-prefixed on the socket; amounts as integer strings in atomic units;
  versions and capabilities negotiated in **describe**;
- idempotent requests with a hash of canonical parameters, persisted on both sides;
- three reservation states; signed bytes cannot be released;
- three modes of a stop when the node is busy (refuse, wait for running swaps, stop now);
- the finality rule of the first version uses block counts only; a rule based on notarization may
  follow later;
- the risk of a mobile app closed during a swap is stated and the deadline is shown to the user;
  watchers for the coin are an independent work, not a prerequisite;
- order of work: the proxy plan, E1 with the recovery document, and E10 are planned now; E2 to E7
  wait.

**Decided in the third round** (2027-01-02, with the first host's answers):

- the node starts no wallet scan of its own in this mode, and answers "funding backend not ready"
  with a reason, never zero, while the host is not ready;
- the socket binding is authenticated by a Noise handshake with a pre-shared key (the `NNpsk0`
  pattern): 32 random bytes, new for every start of the node, handed over the inherited channel; no
  request travels inside the handshake;
- the first finality values of the shielded profile: final at 2 confirmations, expired when the
  wallet has scanned one block past the expiry height and found the inputs unspent; the expiry stays
  40 blocks after the target height;
- the host alone decides when the inputs of a built transaction are spendable again; the node's own
  rule closes only its saved requests;
- the node learns of funds that are free again from **status** alone;
- the three stop modes are enough; no call that cancels a waiting stop is added;
- the recomputation by template is accepted, and templates are versioned, so that a changed contract
  output is a new template and not a change of this protocol;
- the funding interface names no pool;
- an own order that the host's available funds no longer cover is paused while the host's pending
  funds would cover it, and resumes from the **status** answer, by the per-order pause the node
  already has; otherwise it is shrunk or canceled as today ("Host states");
- the node reports, for every running swap, the deadline of the next step it has to be online for,
  so that a host can show it ("The deadline the node reports", work package E11).

**Still open** (see "Open questions"): what a consensus upgrade of the chain changes outside the
funding interface (H5), the later finality rule, and the design-pass points D1 to D10.

## What exists today

Read at `dev` 5839c1ab2, and the points marked *(2026-12-30)* checked again at `dev` 6f970678b.
Paths are under `mm2src/`.

- **The coin call funds and broadcasts; the swap engine does not.** `SwapOps::send_taker_fee`,
  `send_maker_payment` and `send_taker_payment` (`coins/lp_coins_traits.rs`), and the version-2
  `send_maker_payment_v2` and `send_taker_funding`, return a transaction that the coin has already
  broadcast. The seam of this plan is therefore inside a coin, below these methods. The swap engine
  itself does not change. *(2026-12-30)* The shielded coin swaps in the legacy protocol only; it
  implements none of the version-2 swap traits.
- **The shielded coin owns its whole wallet.** A wallet database with a linear scan from the start
  height, note selection, proving and signing with its own spending key, one critical section around
  selection, build, broadcast and recording, and a record of its own sent transactions that also
  answers the already-sent question after a restart (`coins/z_coin/z_coin_ops.rs`,
  `z_coin_wallet_db.rs`, `z_tx_read.rs`; CRD ch.39 R39.8.0at, R39.11.26). No spend is possible
  before the scan is complete.
- **A build boundary already exists.** `build_from_wallet_db_waiting` takes "a database path plus
  keys" (`WalletDbBuild`) and the outputs, and returns a transaction without recording anything.
  The swap payment is a transaction with exactly two transparent outputs (the script output at
  position 0, a data output that carries the redeem script) and shielded inputs; the fee payment is
  one shielded output with a fixed outgoing viewing key and the swap's identifier as memo
  (`coins/z_coin/z_htlc.rs`; ch.39 §39.5).
- **HTLC spend and refund need no wallet.** They use the per-swap HTLC key, the output prover and a
  receiving address, and no note and no scan state (`z_p2sh_spend`). Chain reads for swaps go to the
  servers by transaction id or address.
- **No validator exists for a transaction the node did not build before it is broadcast.** The
  checks of a counterparty's payment and fee need the transaction to be served by the chain backend
  already, and they do not look at the version, the expiry height or the data output.
- **No notarization count for the shielded coin** *(2026-12-30)*. A shielded coin has no notarized
  confirmation count; `requires_notarization` has no effect on it and only logs a warning
  (`coins/z_coin.rs`). The node cannot apply a rule of "one notarized block" to this coin today.
- **No watcher covers the coin** *(2026-12-30)*. The shielded coin's watcher operations are empty and
  it is not admitted to watchers. Watcher jobs for it are step 2 of
  [`v1-watchers-more-families`](v1-watchers-more-families.md).
- **Electrum is optional for the coin** *(2026-12-30)*. In light mode the Electrum list serves only
  the fallback of three swap questions (ch.39 R39.11.25); an empty list means no fallback and is
  accepted.
- **Two `.onion` lightwalletd servers are two hosts** *(2026-12-30)* for the rule of agreement
  between servers (ch.51 R100, counted by host name), so a coin with two such servers starts swaps
  without a trusted single server.
- **A paused maker order exists** *(2027-01-02, at `dev` d4895899f)*. An own maker order that the
  wallet cannot serve for the moment is paused, not canceled: it is not announced, keeps its own
  reason in the node's answers, and is announced again when it resumes
  (`mm2_main/src/lp_ordermatch/chain_pause.rs`). The shielded coin uses it while a swap's change is
  not spendable yet (CRD ch.39 §39.8.0.8). This is not at the two read points above.
- **A Noise implementation is already in the dependency tree** *(2026-12-30)*, through the
  peer-to-peer stack (`snow` in `Cargo.lock`).
- **Nearest existing patterns of an outside signer:** a hardware wallet signs a UTXO funding
  transaction that the node selected and built (`coins/utxo.rs`, `sign_generated_tx_with_trezor`);
  a WalletConnect wallet signs a Tendermint withdrawal. In both the node selects the inputs and
  builds the transaction. No coin family lets an outside party select inputs or build.
- **The node as a linked library** has a C entry with a log callback
  (`mm2_main/src/mm2_lib/mm2_native_lib.rs`), the pattern a callback transport can follow.
- **The requesting wallet** (public source, read at commit 7d05683) is a light wallet with a
  single-process core and no listener. It derives its shielded key on the path the node uses
  (`m/32'/141'/account'`), hands the node the seed, activates the coin on the node from the
  wallet's birthday, and moves the swap amount to the node's address on chain before a swap.
- **How that wallet runs the node** (its build scripts at the same commit). It pins this project's
  release artifacts: the executable on Windows, Linux and macOS, started as a separate process and
  stopped with the app, and the static library on Android and iOS, linked into the app and run in
  its process. On every platform the node stops when the app does.
- **One note set, two engines.** Where the wallet and the node hold the same key, both select from
  the same notes with no shared lock, so a send by one can make a payment the other built fail.
  That is a property of the current integration until one engine does the selecting.

## Design

### Roles

| | Node | Host (funding backend) |
|---|---|---|
| Sync of the wallet, notes, balance | asks the host | yes |
| Hold per swap | asks, before either party pays | grants or refuses |
| Input selection, reservation, build, proof, signature | no | yes |
| Recomputation of the outputs from the swap parameters | no (it states both) | yes, refuses a mismatch |
| Validation of the built transaction | yes | no |
| Saved requests, written before a request is sent | yes | its own record of each request |
| Broadcast | yes, over its chain connection | no |
| Chain connection for swaps (tip, confirmations, HTLC detection) | its own servers, through the node-wide proxy where one is set | may provide the proxy |
| Height authority for a funding transaction (target and expiry) | yes | follows the request, checks the expiry in what it signs |
| HTLC keys, secrets, swap state, HTLC spend and refund, recovery | yes | no |
| Receiving address for proceeds and refunds | stores the host's address | provides it |

The host is the user's own wallet and holds the user's funds, so it is trusted with them. It is not
trusted to follow the swap protocol: the node checks everything a counterparty would check, so a
faulty host can fail a swap step but cannot make the node send, or announce, something the node did
not ask for. In the other direction the node is not a general signing oracle for the host: every
request carries the swap's context, and the host checks it against what its user approved.

### Operations (protocol version 1)

The first draft of the protocol document,
[`FUNDING_BACKEND_PROTOCOL.md`](../FUNDING_BACKEND_PROTOCOL.md), defines **status**, **hold** and **build
funding** (there `funding.status`, `funding.hold`, `funding.build`) with their members, errors, states
and the templates of the recomputation. The other names here are placeholders until its next draft.

1. **describe** — the protocol versions the host speaks and its optional capabilities (negotiated
   apart from the base version); the chain the host is on (a chain identifier the node compares
   with its own); the family profile and its parameters (see "Outputs, validity and fee"); an
   identifier of the wallet that answers (opaque to the node, stable for that wallet). The node
   uses the highest version both sides know, or refuses the mode with an error that names both
   sides' versions.
2. **status** — one consistent snapshot: the host state below and the signing capabilities, the
   chain identifier, the height and block hash the wallet has scanned through, the chain tip it
   knows (apart from the scanned height), its sync and recovery status, the spendable, reserved and
   available balance, and whether its transport is ready. Polled in version 1; a notification may
   be added later.
3. **balance** — the balance part of **status**, for the node's balance answers.
4. **receive address** — an address of the host for swap proceeds and refunds.
5. **hold** — sets an amount aside for one swap (see "The hold"). The answer is yes, with a hold
   identifier, or a typed refusal.
6. **release hold** — ends the steps of a hold that are not built, when the swap ended before its
   last funding transaction was built; named by the hold identifier or by the identifier of the hold
   request.
7. **build funding** — the request carries an identifier chosen by the node (one per swap and step),
   the hold identifier, the purpose (fee or payment), the outputs in order, the swap parameters they
   come from, the validity fields, the fee rule and the swap's context. The host checks the request
   against its user's approval, recomputes the outputs, selects inputs, reserves them, builds,
   proves and signs, persists the signed bytes with the reservation atomically, and returns the raw
   transaction without broadcasting. A repeated request with the same identifier and the same
   parameters returns the same transaction and reserves nothing new; the same identifier with other
   parameters is refused with a typed error.
8. **look up** — the state of a request by its identifier: unknown, built (with the bytes), sent,
   resolved. Never builds.
9. **sent** — the node tells the host that the network accepted the transaction, so that the host
   records it as its own send.

There is no release of signed bytes (see "Reservation").

### Messages and data

- **Framing on the socket:** a four-byte unsigned big-endian length, then UTF-8 JSON. A maximum
  message size is set in the protocol document; a malformed frame or one over the size is refused.
  JSON-RPC 2.0 conventions; concurrent requests, answered in any order and matched by id.
- **Callbacks** (the linked library) carry the same JSON, so that there is one codec and one test
  suite for both bindings.
- **Amounts** are integer decimal strings in atomic units. No floating point for an amount. A price is
  the exact ratio of two atomic amounts and is never sent as a number, so nothing is rounded.
- **Idempotency.** Before it sends a request that can lead to an irreversible step, the node persists
  the request identifier and a hash of its parameters in a canonical form (set in the protocol
  document, for example a JSON canonicalization scheme), so that the order of fields cannot change
  a request's identity. The host persists the same before it signs. Both records survive crashes,
  restarts and a new authenticated session. A timeout never authorizes a second transaction for the
  same step.

### The swap's context in a request

Every **hold** and **build funding** request carries what the host needs to check it against the
order its user approved. Fields can arrive progressively as the swap advances; the protocol document
says which are required at which operation.

- the wallet and chain identity (from **describe**);
- the order identifier (the one the node returned when the host placed the order) and the swap
  identifier; the request identifier of the funding step;
- the role (maker or taker) and the direction of the trade;
- both coins and their exact atomic amounts, which give the exact exchange ratio;
- the counterparty's public key for the swap;
- the expected payment script and the swap parameters it is built from (both public keys, the
  secret hash, the lock time);
- the protocol fee amount and its destination; the transaction fee limits;
- the lock times and the refund deadline of the swap; the transaction's expiry height;
- the swap protocol version;
- the hold identifier.

The node keeps no approval state and never asks the user. The approval revision of an order is the
host's own record, keyed by the order identifier. Partial fills: the node sends the order identifier
and each swap's amounts, and the host keeps its own sum of completed fills, active holds and the
remaining approved amount. A repeated request consumes nothing new; concurrent holds against one
order are checked atomically; canceling an order stops new holds and leaves existing swaps as they
are.

### The hold

- **When.** A maker asks for the hold when a match arrives, before it answers the match; a taker asks
  at the start of its swap, before it pays the fee. A refused hold makes the node decline the match
  or end the swap before either party has paid anything.
- **What.** The amount of the swap's payment, the protocol fee, and the transaction fees. The host may
  reserve specific notes inside, so that it can build every transaction the swap will need; the
  protocol speaks only of the amount.
- **Disjoint inputs.** Where the fee and the payment are separate transactions (the taker in the
  legacy protocol), the host grants the hold only when it can fund both from independent spendable
  inputs, so that the payment never waits for the fee's change. Otherwise it refuses with a typed
  error that says the funds are sufficient but more spendable notes are needed. Splitting notes
  ahead of a swap is a preparation a host may offer its user, outside this protocol.
- **Answer time.** A local operation of a few seconds: approval checks, spendability, selection and a
  durable record. No proof, no broadcast, no network round trip. A host that cannot answer within the
  matching timeout refuses.
- **What a yes means.** The host has checked the funding plan against its current spendable state and
  its user's approved policy, has set the amount aside against its own sends, sweeps, consolidation
  and other swaps, and will build this swap's funding transactions when asked. It is not a guarantee
  against reorganizations, device failure or other events outside the wallet's control; a build that
  then fails is a failed funding step.
- **End.** A hold becomes a reservation when the swap's last funding transaction is built; it is
  released when the swap ends before that, or when its authorization ends. Releasing a hold is always
  safe, since no bytes exist for it.
- **A time limit and a release by request.** A hold ends step by step: a release ends the steps that
  are not built, and never a built one. The request names a time from which the host may itself end
  the steps that are still not built; the node sets it no earlier than the latest time at which the
  swap can still ask for its last step. When a hold request gets no answer in time, the node declines
  the match and releases by the request's identifier, since the hold may have been granted without
  the node seeing the answer.

### Host states

A host that runs is not always a host that may serve. The wallet read for this plan can be locked
as a whole, have signing locked for one wallet, be switched to another of its wallets, run in a
decoy mode that hides the real wallet, or be syncing again after a reset. **status** therefore
answers with one of four states. Which of its modes a host maps to which state is its own choice.

| State | Meaning | Balance (the host's answer) | Hold, build funding | Look up, sent, receive address |
|---|---|---|---|---|
| ready | synced and unlocked | answered | answered | answered |
| catching up | syncing or rebuilding; height and hash say how far | answered, may be behind | a new one refused; a repeat answered from the record | answered |
| signing locked | the wallet can be read, not spent from | answered | a new one refused; a repeat answered from the record | answered |
| not available | the host does not serve now, and gives no reason | refused | refused, a repeat included | refused |

The table is what the host answers to the node. What the node's own RPC answers in each state is
the "Not ready" item below.

- **"Not available" carries no reason on purpose.** A locked app, another wallet in front and a
  decoy mode look the same to the node, so the answer does not tell which of them it is.
- **"Sent" is kept by the node** while the host does not answer it, and repeated until the host is
  ready again.
- **The node is bound to one wallet.** The identifier of **describe** is stored at the first
  activation in this mode. A host that answers with another identifier is treated as not available:
  its balance, address and transactions are never taken for the bound wallet's. In its RPC answers
  and its log the node reports this case with the same error as any other "not available".
- **"Not ready" is an error, never a zero.** While the host is in any state other than ready, the
  node's `my_balance` for the coin and its checks of available funds answer with one typed error,
  "funding backend not ready", that carries a reason: `syncing` (catching up), `locked` (signing
  locked) or `unavailable` (not available, not reachable, or another wallet answers). The node never
  reports a balance of zero for a host that is not ready, and never the last figure it saw, so that
  it does not show what the host withholds.
  - The checks are those of `setprice`, `update_maker_order`, `buy`, `sell`, `max_maker_vol`,
    `max_taker_vol` and `trade_preimage`. They refuse with the error; none of them computes with
    zero.
  - The watch that shrinks or cancels maker orders after a balance change takes "not ready" as no
    answer, not as an empty wallet. What happens to open orders while the host is not ready is
    design point D2.
  - The reason `unavailable` says nothing more, for the reason given above.
  - The error and its reasons are part of the node's RPC, named in E7; the host's own states and
    refusals are in the protocol document.
- **A swap in flight goes on.** In every state the coin stays active for chain reads and for the
  spend and refund of an HTLC, and proceeds go to the stored address of the bound wallet. Only holds
  and funding wait for the ready state. The chain connection does not depend on the host state.
- **Orders resume from the status answer.** While the host is ready and its available funds are
  below what an own maker order needs (after a fill, for example, until the change is spendable),
  the node looks at the pending figure of **status**: the funds the host expects to become spendable
  without any action, its own change above all.
  - When available and pending funds together cover the order, the order is paused with its own
    reason and is not announced; when a later **status** shows the funds as available, it resumes.
  - When they do not cover it, the order is shrunk or canceled, as an order of any coin is today
    when its funds are gone.
  - This is the per-order pause the node already has (see "What exists today"), with the rule it
    applies to its own wallet's change, fed by the host's figures in place of the node's wallet. The
    node applies no other rule to find out when funds are back.

### Outputs, validity and fee, in neutral terms

- An output is one of: **script** (locking script bytes and amount), **data** (a data-carrier
  output, amount zero), **address** (an address string, amount, and the options the family defines,
  for example a memo and a disclosure key).
- Validity fields are optional and family-defined: target height, expiry height, lock time.
- The fee rule is a fixed amount, a rate, or "host decides, at most N"; the response states the fee.
- A **family profile** in the protocol document says which output kinds, options and validity
  fields a family uses, how the host recomputes each output from the swap parameters (the script
  template), what "spendable" means for it, and its parameters (the expiry delta and the finality
  rule of "Reservation").
- **The interface names no pool.** It has no member for a pool, a note, a nullifier, an anchor or a
  witness. The node says what has to be paid; which of its funds the host spends, and how it proves
  and returns the change, is the host's matter under the chain's current rules. Where an output pays
  an address, the address's own encoding says where the value goes.
- **Templates are versioned.** A template has a name with a version, the node names it in the
  request, and **describe** lists the templates a host knows. An output that has to change (for
  example with a consensus upgrade of the chain) gets a new template; the protocol and the other
  templates stay as they are. A swap keeps the template it started with.
- **The shielded profile is the first.** The swap payment is `script` then `data` with no other
  transparent output; the fee payment is one `address` output with memo and disclosure key, to the
  address the node states (today the network's fee address is a Sapling address, and the
  counterparty's check decrypts a Sapling output); target and expiry heights are required, with an
  expiry 40 blocks after the target height; "spendable" counts only the funds that the chain accepts
  as inputs of a script output.

### Trust boundary: what each side checks

**The host, before it signs:**

- the request matches the order its user approved, within the cumulative limits of that order;
- the script output and the fee output it recomputes from the swap parameters by the profile's
  template are exactly the outputs the request states; a mismatch is refused;
- the expiry height in what it signs is the requested one.

**The node, before it broadcasts:**

- the transaction parses, with the version and consensus branch for the target height, the requested
  expiry height and lock time;
- every output the node asked for is present, in the requested position, with the exact script,
  data or amount; for the shielded profile no other transparent output exists, and the fee output
  decrypts with the fixed disclosure key to the requested address, amount and memo, as the
  counterparty will check it;
- the fee is within the rule.

A transaction that fails a node check is dropped and the swap step fails as a failed send does
today. Its reservation on the host's side stays until it is resolved, since signed bytes exist.
Checks that only the network can make (proofs, input validity) fail at the broadcast with the same
result.

### Order of a funding step, and restart

1. The node saves the request (identifier and parameter hash), marked as asked.
2. The node asks the host to build (identifier, hold, outputs, swap parameters, validity, fee rule,
   context).
3. The node validates the answer.
4. The node saves the raw transaction with the request, marked as built.
5. The node broadcasts through its own servers. When the network accepts the transaction, or
   answers that it already has it, the saved request is marked as accepted. When the network refuses
   it, the saved request stays until the chain shows the transaction or its expiry height has passed
   unmined (a refusal is not proof that it can never be mined). With no clear answer the request
   stays as it is and the question is undetermined.
6. The node tells the host "sent" and returns the transaction to the swap engine.

A saved request answers "sent" only once it is marked as accepted, or when the chain shows the
transaction. One that is only marked as built never counts as sent by itself, and it is never
removed while the chain may still show its transaction.

After a restart the node reads its own saved request first, then the chain:

- accepted, neither mined nor expired: the answer is "sent", and the transaction is broadcast again;
- built only: the chain is asked for the transaction first, since the broadcast may have gone
  through before the stop; if the chain shows it, the request is marked as accepted. Otherwise the
  transaction is broadcast again and step 5 decides;
- expired without being mined: the saved request is closed;
- asked only: the host is asked by the identifier (look up), which covers a stop between steps 2 and
  4. While the host is not ready, or answers as another wallet, the question is undetermined.

While a question is undetermined nothing new is built.

The already-sent answer no longer depends on a wallet database.

### Reservation

- **The host is the authority.** A reservation is made at build time, survives a restart of the host,
  and is shared with the host wallet's own sends, so that neither picks the other's inputs.
- **Three states.**
  1. *Hold* (no bytes): released when the swap ends before its funding is built, or when its
     authorization ends.
  2. *Signed:* once signed bytes have been returned, the inputs stay reserved whatever happens:
     cancellation, disconnection, a node check that failed, or no "sent" from the node.
  3. *Resolved:* when the transaction is final by the profile's rule, or when the wallet has scanned
     past the expiry height plus the profile's margin without seeing the spend.
- **The finality rule of the first version uses block counts only:** final at N confirmations,
  expired when the chain has passed the expiry height by M blocks with the transaction unmined, N and
  M in the profile. The shielded profile starts with N = 2 and M = 1. A transaction whose expiry
  height is 140 can still be mined in block 140, so it counts as expired only when block 141 has been
  scanned without it and its inputs have been checked to be unspent. A rule based on notarization
  may follow in a later version of the profile, or as independent work, once the node can read
  notarizations for the coin.
- **When inputs are spendable again is the host's decision alone.** The host reconciles the signed
  transaction and its inputs in its own scan before it makes any of them available. The node applies
  the same counts to its own saved requests, and that closes only the node's record: the node never
  tells the host that inputs are free, and no call exists for it. The node can be some blocks ahead
  of the host, or on the other side of a reorganization, and one wallet must not get two answers.
  The node learns of free funds from **status** alone.
- **A reorganization** makes the host re-evaluate the affected reservations, and the node its saved
  requests.
- The transaction's expiry (40 blocks in the shielded profile) is a property of the funding
  transaction and is separate from the swap's lock times and refund deadline.
- The node keeps its own ledger of amounts locked by swaps that have not built their payment yet,
  as today.

### Availability

- **Funding steps need the host.** If it is absent then, nothing is sent and the step fails; a taker
  whose fee is already paid loses the fee, as with any failed taker payment. The hold makes this rare:
  the host has already said yes for both transactions before the fee is paid.
- **Spend, refund and recovery of an HTLC must not need the host.** The receiving address is stored
  by the node. Activation in this mode succeeds without a host that is reachable and ready once an
  address is stored; the coin is then active for chain reads, HTLC spend and refund, and refuses to
  hold or fund.
- **What this rule is for.** Where the node runs in the app's process or is stopped with the app, a
  closed app stops both, and the rule changes nothing. It is for a host that runs and does not
  serve: the host states above, which can last as long as the user leaves them.
- **No swap of the coin starts when the host cannot fund**, and the node's orders for the coin
  follow the host's balance.

### Chain connection and broadcast

The node needs its own view of the chain for a swap: it watches the counterparty's payment, judges
confirmations and lock times, and broadcasts the funding transactions, the HTLC spend and the
refund. It keeps its own servers for this, as today:

- the lightwalletd servers named at activation, and Electrum servers as an optional fallback for three
  swap questions (CRD ch.39 R39.11.25); an empty Electrum list means no fallback;
- the rule of agreement between two servers on two hosts, or one server the operator names as
  trusted (CRD ch.51 R100), unchanged;
- with the node-wide proxy, every one of these connections goes through the host's proxy, names
  included, and none is made directly when the proxy is unavailable
  ([`node-outbound-proxy`](node-outbound-proxy.md)). Which servers the proxy reaches, and whether
  servers without TLS are used, is the host's decision; the node passes the servers it is given.

A relay of the node's chain calls through the host (way B of the first draft) is not needed with the
proxy and is dropped: it would have made one relay the trusted server and left no Electrum fallback.

### A consensus upgrade of the chain

A chain can change its rules at a height: a new pool, a retired one, a new transaction version or a
new consensus branch. The funding interface is built so that such a change stays on the host's side
where it can: no pool is named, and a changed output is a new template. Four things are outside the
funding interface and stay the node's own work, whatever the host does:

- **The node's own transactions.** The claim of the counterparty's payment and the refund of the own
  payment are built, proved and signed by the node and pay the stored receiving address. The node
  has to know the transaction format and the consensus branch that are valid at the height where
  they are mined, and it has to be able to pay the kind of address the host gives it. A swap that
  runs across the activation height is claimed or refunded under the new rules, so the node's
  release with them has to be in use before that height.
- **The fee payment's destination and its check.** The destination is one address for the whole
  network, and every counterparty checks the output by decrypting it with the fixed disclosure key.
  A host cannot move this output elsewhere by itself; a change is a change for every node of the
  network, with a compatibility rule of its own.
- **What counts as spendable.** The swap payment has a script output, and the chain decides which
  funds may be inputs of such a transaction. If an upgrade changes that, the host's "spendable"
  changes with it, and the profile says so.
- **Transactions built before the activation.** Where an upgrade changes the consensus branch, a
  transaction is signed for one branch, and a funding transaction built for a target height before
  the activation is refused after it. Near such an activation the node asks for an expiry height
  below the activation height, or waits, so that no hold is spent on a transaction that can no
  longer be mined.

For the shielded coin's own announced upgrade the node's side is plan
[`arrr-ironwood-compatibility`](arrr-ironwood-compatibility.md). The questions an upgrade raises for
a host are H5.

### What a host that stops serving costs, by stage of the swap

"Stops serving" means any host state other than ready. Where the node uses the proxy, a proxy that
is down cuts the chain connection as well; where the node runs in the app's process, a closed app
stops the node.

| Stage | What the node needs | When the host does not serve, or the node cannot reach the chain |
|---|---|---|
| Before the node's payment is sent | the host, to hold, build and sign; the chain, to broadcast | The swap ends cleanly. A taker whose fee is already paid loses the fee. |
| The node's payment is sent and the swap goes on | the chain only: watch the counterparty, and spend its payment with the secret before that payment's lock time | With a chain connection, nothing. Without one past the counterparty's lock time, the counterparty can take its payment back while the node's payment has already been spent: the swap amount is lost. This is the position of the side that claims second (the taker in the legacy protocol). For the side that claims first, a missed claim only moves the swap to the third row. |
| The node's payment is sent and the swap does not complete | the chain only: refund after the node's own lock time | With a chain connection, nothing. Without one, the refund waits until the connection is back. For the side that holds the secret the funds stay locked, not lost. For the other side, the counterparty can still claim the node's payment until it is refunded, which turns this into the second row. |
| With a watcher holding the swap's transactions, in the second and third stage | nothing from the node, once a watcher has acknowledged the swap | The watcher completes the claim with the secret before the counterparty's lock time and broadcasts the refund after the node's own lock time. The first stage is unchanged, and a swap that no watcher acknowledged keeps the limits of the rows above. No watcher covers this coin yet. |

What follows:

- Host states touch holds and funding only. The second and third stage need the chain, not the host.
- **A mobile app closed during a swap stops the node** where a host does not keep the node running
  in the background on mobile. For the side that claims second, an app closed past the
  counterparty's lock time loses the swap amount, and until watchers cover the coin nothing else can
  claim for it. The host shows the user the time until which the app has to stay open, or be opened
  again (see "Recovery" and "The deadline the node reports").
- A host may want to stop everything on purpose, for example in a decoy mode. That is possible only
  within these limits: at any time before the node's payment is sent; after that only for less time
  than is left before the deadlines. For the side that does not hold the secret, the deadline that
  counts in the third stage is the counterparty's lock time, since the second row can begin at any
  moment.
- Watchers for the coin are independent work (step 2 of
  [`v1-watchers-more-families`](v1-watchers-more-families.md)), not a prerequisite of this mode.
  Nothing in it needs the host: every transaction a watcher holds is an HTLC spend or refund that the
  node builds alone. The hand-off to watchers sits between steps 4 and 5 of a funding step.

### The deadline the node reports

Until watchers cover the coin, a host can only tell its user how long the node has to stay online.
The node therefore reports, for every running swap, the next step it has to be online for:

- what the step is (for example: spend the counterparty's payment, or refund the own payment);
- the time by which the step has to be done so that no funds are lost, or from which it becomes
  possible, by the swap's role and stage (the table above);
- whether a watcher has acknowledged the swap, in which case no deadline depends on the node.

The report is part of the node's own RPC (its swap status answers, and the list that a refused stop
returns), not a call of the funding protocol: the host asks the node, and the answer does not depend
on the funding mode. Its members are design point D10; the work is package E11.

### Recovery after the first irreversible payment

E1 includes a recovery document for every swap step after the first irreversible payment, in this
shape:

- **Which later transactions need the wallet's signature.** None. The claim of the counterparty's
  payment and the refund of the node's own payment are HTLC spends with the swap's HTLC key, built,
  proved and signed by the node, and paid to the stored receiving address. The host is needed only
  for the fee payment and the swap payment, and for the "sent" notice, which waits.
- **What can be prepared before funding.** The receiving address (stored once), the HTLC keys and the
  swap state (the node's, before its payment). A refund can be built as soon as the node's payment is
  known; whether the node builds and keeps it in advance is part of the watcher work.
- **The wallet locked right after the payment.** No effect on the swap: claim and refund go on. The
  host sees the proceeds or the refund in its own scan later.
- **The app closed for several hours.** On mobile the node stops with the app; on its next start it
  resumes the swap from its own state. The cost by stage is the table above: within the deadlines,
  nothing; past the counterparty's lock time, the loss of the side that claims second. The host shows
  the deadline that counts for the swap's role.
- **What each side keeps.** The node: the swap state, the HTLC keys and the secret, the saved requests
  and the stored receiving address. The host: its holds and reservations with the signed bytes, the
  request identifiers and parameter hashes, and its order approvals.
- **Recovery without the original session.** Yes. The node resumes at start with no host and no
  session. A saved request that was asked but not built needs a look-up by identifier, which works in
  any later session of the same wallet.

### Stopping the node, or switching the wallet, on purpose

The host stops the node when the app closes, and it has to stop or restart the node to bind another
wallet or to change the transport. Today `stop` takes no parameter and always answers with success,
whatever is open.

- **An optional parameter on `stop` that says what to do when the node is busy** (name set in E10).
  Busy means unfinished swaps or open maker orders. Three modes:
  1. *refuse:* the node closes matching and new swap starts, then checks. When busy, it opens them
     again and answers with a typed error that lists the unfinished swaps and the orders. When idle, it
     stops. No new match can start between the check and the stop.
  2. *after the running swaps:* the node stops announcing its orders, declines new matches and starts
     no new swap at once, answers with the list of what it waits for, and stops when the last running
     swap has finished, like a system shutdown that waits for its programs. The wait can last up to the
     swaps' lock times; a later stop in the third mode ends it.
  3. *now:* the node stops at once, as `stop` does today.
- **Without the parameter nothing changes**, so no existing program is affected.
- **No call cancels a waiting stop.** A stop in the second mode ends when the last swap has finished,
  or with a stop in the third mode. The first host asked for nothing more: it asks in the first mode
  everywhere, uses the second on desktop and on mobile while the app is open, and the third only on
  its user's explicit request.
- The host asks first and respects the answer: it waits, defers a change of transport until the node
  is idle, or tells its user what a stop would cost now (the table above). Whether a host changes its
  transport without asking its user is its own decision; the node never falls back to a direct
  connection by itself (proxy plan, rule 4).
- **A decoy or duress mode is the host's matter, not the node's.** A refusal the user can see would
  itself show that something runs behind the decoy. What the host does with the answer, and what it
  shows, is its decision. The node's behavior is not changed for such a mode.
- The parameter does not depend on the funding mode and can be delivered before it (E10).

### Transport

The node is the client; no listener is added to the node.

- **Local socket binding** (the node as a separate process, as on desktop): a Unix socket in a
  directory only the user can open, or a Windows named pipe whose access list admits only the user.
  A session token, random for each node start, is handed to the node through a private inherited
  channel (for example standard input or an inherited descriptor), never on the command line, in a
  log or in saved configuration. Both sides prove the token with a Noise handshake that uses it as
  the pre-shared key (the `NNpsk0` pattern; an implementation is already in the node's dependency
  tree): the token is 32 random bytes, the handshake carries no request, and the first request is
  sent only when the handshake has completed. Every message after it is encrypted and bound to the
  session, so a recorded message cannot be replayed into another one. The token authenticates the
  node to the host; it grants no spending authority. The cipher suite and the framing are in the
  protocol document.
- **Callback binding** (the node linked into the app, as on Android and iOS): functions the
  embedding program registers at start, with the same JSON messages and semantics. The calls are
  asynchronous: the node hands over a request and a completion function, and the host answers later
  from any thread, since a proof can take minutes. The protocol document defines who owns a
  callback, cancellation, shutdown and completion; the node never calls a callback after the host
  released it. The binding sits in the host's native backend, independent of its user interface.
- Both bindings are needed for the first host.

### Activation and the node's other RPCs in this mode

- The mode is an activation option of a coin, off by default. Chain servers are still required. The
  node keeps no wallet database and no spending key for the coin; start-height parameters do not
  apply.
- **The node starts no scan of its own for the coin.** In this mode it downloads no blocks for a
  wallet, keeps no block cache, runs no background sync and no poll for pending receipts, at
  activation or later. It does not fall back to a scan of its own when the host is not ready, and it
  does not start one "in the meantime" while the host catches up: two scans of one wallet are what
  the mode removes. The node's chain reads for swaps (tip, confirmations, HTLC detection) are not a
  wallet scan and stay.
- `my_balance` answers from the host when the host is ready, and with the "funding backend not
  ready" error of "Host states" otherwise. Withdrawals, raw sends and the wallet history of the coin
  belong to the host wallet in this mode; whether the node refuses them or forwards them is an open
  decision.
- Native builds only at first; the browser build refuses shielded swaps today.

## Work packages

Sizes are estimates in working days of implementation and tests, without review, gate and lab time,
and without a design pass behind them.

| # | Work package | Size |
|---|---|---|
| E1 | Protocol document: operations, messages, the hold, the swap's context, the shielded profile with its template and parameters, the three reservation states, failure rules, versioning, the authentication protocol, the callback contract; the recovery document of the section above; CRD chapter (independent work of this project, next free number when written) and the status notes in ch.39 listed below | 7 to 10 |
| E2 | Seam in the shielded coin: a funding source held by the coin in place of the wallet database, spending key, spend prover and send lock; today's engine as the first implementation; about ten call sites | 8 to 12 |
| E3 | Protocol client with both bindings, framing, the authentication protocol, version and capability negotiation | 5 to 8 |
| E4 | Validator of a host-built transaction, with tests against wrong answers | 4 to 6 |
| E5 | The hold at match and at swap start, saved requests with their hashes, restart, repeated broadcast, activation without a reachable host | 6 to 8 |
| E6 | Reference backend (today's engine behind the protocol, as a small program, with the hold, the recomputation and the three reservation states) with a CI job | 7 to 11 |
| E7 | Activation option, behavior of the node's other RPCs with the "funding backend not ready" error in `my_balance` and the checks of available funds, compatibility row, user and integrator documents | 3 to 5 |
| E8 | Lab rows with the reference backend; rows with a real host wallet when one exists | not sized |
| E9 | Dropped: the relay of the first draft is replaced by the node-wide proxy ([`node-outbound-proxy`](node-outbound-proxy.md)) | — |
| E10 | The three stop modes on `stop`, in both forms of the RPC: the closing of matching and new swaps, the typed error with the unfinished swaps and the maker orders, the wait for running swaps, tests, the RPC's documentation. Independent of E1 to E8 | 3 to 5 |
| E11 | The deadline report: the next step a running swap needs the node online for, with its time, in the node's swap status answers and in the list of a refused stop; tests, the RPC's documentation. Independent of E1 to E8 | 2 to 4 |

Total E1 to E7: about 40 to 60 days. E6 is part of the first delivery, not a follow-up.

### Order of work

1. Now, as plans: the node-wide proxy ([`node-outbound-proxy`](node-outbound-proxy.md)), E1 with the
   recovery document, E10 and E11. The first draft of the protocol document
   (status, hold, build) goes to the first host ahead of the rest of E1, so that its side can start.
   No implementation starts in the node until the maintainer says so.
2. E1 is agreed with the first host before E2 starts.
3. E2 to E7 start only when the host has a working build call against the agreed protocol.
4. Watchers for the coin go on independently ([`v1-watchers-more-families`](v1-watchers-more-families.md)).

### Rules of CRD ch.39 that the mode sets aside

The design changes what these binding rules of ch.39 say, for a coin activated in this mode only. E1
names them in its chapter and adds a dated status note at each rule that points there; the rules
themselves stay as they are for every other activation.

| Rule | What it binds today | In this mode |
|---|---|---|
| R39.8.0g, R39.8.0h | the sync start point, and the reset on a changed start | do not apply: the node scans nothing |
| R39.8.0m | activation returns only after its own scan reached the tip | activation returns without a scan, and without a reachable host once a receiving address is stored |
| R39.8.0at | selection, construction, broadcast and recording in one critical section per wallet | selection and construction are under the host's lock; the node keeps the order of the funding step above |
| R39.11.26 | the wallet database's record of an accepted broadcast answers "sent" first | the node's saved request answers, under the rule above that only an accepted one counts |
| R39.8.0ao to R39.8.0as | notes of an own unmined send are excluded from selection: established after a successful broadcast, released by the block scan, with a bounded release, durable | the host's hold and reservation take their place: held before either party pays, reserved at build time, resolved by the profile's rule |
| the other rules of §39.8.0 on the node's own scanner, background sync, pending receipts and wallet database files | the node's wallet database and how it is kept | do not apply: the node keeps no wallet database for the coin |

### Conditions of the first delivery

- Swap wire formats and HTLC rules do not change; a counterparty cannot tell the mode.
- The mode is off unless activated; a node without it behaves as before.
- No swap of the coin reaches a payment without a hold granted for it.
- The node starts no wallet scan for the coin, and answers "funding backend not ready" with a
  reason, never a zero balance, while the host is not ready.
- The node validates every transaction it did not build.
- The reference backend and its CI job ship with the mode.

## Other families (later, not sized)

- **UTXO wallets.** The data model above covers a UTXO swap payment (script output, data output)
  and fee payment (address outputs). Three points found in the code need a design answer first:
  - this project's own check of a counterparty's fee payment requires every input to be signed by
    the public key the sender announced for the swap (`check_all_inputs_signed_by_pub`), so in the
    legacy protocol a host can fund the fee only from that key's address; what a reference
    counterparty checks is a question for the Spec Reader before this is designed;
  - the legacy HTLC spend pays the HTLC key's own address, not a wallet address, so proceeds would
    need a destination from the host;
  - the version-2 protocol has no wallet-funded fee payment, which may make it the simpler first
    case.
- **Hardware wallets.** A device signs and does not select inputs or know balances. It fits as a
  signer behind a host program that holds the watch-only wallet, not as a backend by itself.
- **Account-based coins** (EVM, Tendermint) are out of scope: there is no input to reserve, and
  outside signing for them is the subject of the WalletConnect chapter (CRD ch.22).
- **A full node's own wallet as the backend** is not pursued in this plan. Using a full node as the
  block source for the node's own scan is a different item, in
  [`arrr-native-and-ironwood-pool`](arrr-native-and-ironwood-pool.md) §1.

## Alternatives considered

- **A one-time hand-off of notes at a height** (the host exports its unspent notes and tree state,
  the node imports them and continues itself). Not possible with the pinned libraries: a tree state
  can be imported at a height, a spendable note cannot. The library stores a decrypted note without
  a tree position, and only block scanning establishes positions. Writing the rows directly would
  rest the node's correctness on another wallet's export and on a private schema.
- **A general wallet backend** (balances, history and every send through the host), as first
  requested. Not chosen: the narrow shape needs less from a host, leaves less to validate, and
  keeps HTLC spend and refund independent of the host.
- **A refusal only at build time, with no hold.** Simpler, but a maker's first funding request comes
  after the taker has paid its fee, so a refusal then costs the counterparty that fee. Not chosen.
- **A fifth host state "approved orders only"** for a desktop wallet that keeps the node running with
  its interface locked. Not needed: every request carries the swap's context and the host checks it,
  so the host can keep granting holds for approved orders in its ready state.
- **Outputs only, no recomputation by the host,** or **parameters only, outputs derived by the host.**
  The first leaves the host unable to tell where its funds go beyond the amounts; the second leaves
  the node without its own statement of the script. Both sides stating and checking was chosen.
- **A relay of the node's chain calls in the host** (way B of the first draft). Dropped with the
  node-wide proxy.
- **A dedicated account for the node** (the host activates the coin with an account number it does
  not use itself and a start height at first use, and keeps funding the node's address on chain).
  Needs no change in the node. Offered to the first host as an optional interim until this mode
  exists (maintainer, 2026-12-13); a lab row tests it (an account other than 0 under an HD login,
  with a swap).
- **The start at the host's oldest unspent note** in place of the birthday. Shortens the scan and
  keeps one note set shared by two engines with no shared lock. Not pursued.

## Risks

- Two release cadences and a protocol to keep compatible.
- The test matrix of swaps of the coin doubles.
- A failure can now happen across a process boundary in the middle of a swap step, where a local
  call cannot be absent today.
- The host's handling of chain reorganizations is internal; the node judges readiness by the
  host's height and block hash and by its own chain view.
- On mobile, a closed app stops the node, and until watchers cover the coin the side that claims
  second can lose the swap amount when the app stays closed past the counterparty's lock time.
- A transaction that fails the node's checks keeps its inputs reserved on the host's side until it is
  resolved by the profile's rule (about the expiry of 40 blocks plus the margin).
- The "not available" state has no reason and no end time; orders and funding steps of the coin
  wait on it for as long as it lasts.
- A consensus upgrade of the chain during the life of this mode needs a release of the node before
  its activation height, whatever the host does ("A consensus upgrade of the chain"); a node that is
  not updated in time cannot claim or refund a running swap of the coin after it.
- A mode used by one wallet is a standing cost if that wallet stops using it. The reference backend
  and the neutral interface are what limit this.

## Open questions

### With the first host

The questions of the first draft (1 to 7) were answered on 2026-12-15, the follow-up questions on
2026-12-26, and H1 to H4 on 2027-01-02; the answers are worked into the sections above.

- **H1. Authentication protocol of the socket binding.** Answered: the `NNpsk0` handshake with a
  fresh 32-byte key for every start of the node ("Transport"). The cipher suite and the framing are
  proposed in the protocol document.
- **H2. Finality rule.** Answered for the first version: N = 2 and M = 1 ("Reservation"). Whether a
  rule based on notarization follows is not asked for now.
- **H3. Stop modes.** Answered: the three modes cover the host's needs ("Stopping the node").
- **H4. The template of the recomputation.** Answered in principle: the host's builder already makes
  the script payment from shielded inputs. The host confirms the exact bytes against the templates
  of the protocol document.

Still open:

- **H5. A consensus upgrade of the chain** (see the section of that name). For an upgrade the host
  plans for, the node's side needs to know, before it is active:
  1. the activation height, and the release of the chain's node software that carries it;
  2. whether outputs to today's addresses, and spends of today's funds, stay valid after it, and for
     how long;
  3. whether a transaction with a script output can still be funded after it, and from which funds
     (today the chain accepts only one kind of input for it);
  4. whether the consensus branch changes, so that transactions are signed differently from the
     activation height, and what happens to a swap whose payment was mined before it and whose claim
     or refund comes after it;
  5. which kind of address the host will give as the receiving address after it.
- **H6. The pending figure of status.** The node needs the funds the host expects to become
  spendable (its own change, mainly) to tell an order that waits from one that can no longer be
  funded ("Host states"). The host confirms that it can report the figure, and what it counts
  (protocol document, open points).

### For the design pass

- **D1.** Which of the node's RPCs for the coin are refused in this mode, and which are forwarded to
  the host (withdrawal, raw send, history).
- **D2.** What happens to the node's open orders for the coin while the host is not ready: canceled
  at once, or kept for a grace period while no new swap starts. A canceled order is seen by others;
  a kept one offers funds the node cannot see. In a decoy mode neither may show what the host
  withholds. (A ready host with too little available is not this point: those orders are paused and
  resume, see "Host states".)
- **D3.** What the wallet identifier of **describe** is made from, so that it is stable and says
  nothing about the wallet.
- **D4.** What "the network accepts" and "the network refuses" mean with several servers, when one
  refuses and another accepts.
- **D5.** Whether the wait for one confirmation that today follows every shielded send stays in this
  mode, where the change is the host's.
- **D6.** The chain identifier of **describe**, and how far the host's scanned height may lag the
  node's tip.
- **D7.** How a watcher's premium is paid when the paying coin is funded by the host: as a further
  funding purpose that the host builds, or as an extra output in the fee payment. The second needs a
  reference-behavior question first. Nothing is decided.
- **D8.** Whether the UTXO family is designed before or after the first delivery.
- **D9.** The release this targets.
- **D10.** The members of the deadline report ("The deadline the node reports"): which RPC answers
  carry it, how the step is named, and what is reported before the node's own payment is sent.

## Not in this plan

- The node-wide outbound proxy: [`node-outbound-proxy`](node-outbound-proxy.md).
- Watchers for the coin: [`v1-watchers-more-families`](v1-watchers-more-families.md), step 2.
- Native mode (a full node as the block source) and the Ironwood pool:
  [`arrr-native-and-ironwood-pool`](arrr-native-and-ironwood-pool.md).
- Reuse of the block cache on a changed start:
  [`shielded-sync-cache-reuse`](shielded-sync-cache-reuse.md).
- Detection of a second instance on the same seed:
  [`shielded-in-flight-note-locking`](shielded-in-flight-note-locking.md).
- A clock-skew estimate from the host: deferred; with the proxy the node's clock check is off, and the
  peers' check of each other's clocks remains (see the proxy plan).
- Any reference-behavior question. None arose: the mode has no reference counterpart and changes
  nothing a counterparty sees. The UTXO fee-check point above would be the first, and an extra
  output in the shielded fee payment for a watcher's premium the second.
