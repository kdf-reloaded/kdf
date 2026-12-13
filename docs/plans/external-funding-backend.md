# Plan: external funding backend (a host wallet funds the swap payments of a coin)

**Status:** planning (design input and open questions; no code, no CRD chapter yet) — **Last reviewed:** 2026-12-13

> **Context:** the Pirate team asked (2026-12-12) for an optional mode in which a host wallet that
> has already synced a shielded coin serves as that coin's wallet for the node, so that a user does
> not wait for two syncs. As the request describes it, the wallet and the node it embeds each
> download, cache and scan the chain for the same funds today.
>
> **Shape decided by the maintainer on 2026-12-13.** If this is built, it is a narrow, coin-neutral
> *funding backend*, not a general wallet backend:
>
> - the host reports balance and status, reserves and releases inputs, and builds and signs the
>   transactions by which a swap funds something (the fee payment and the swap payment);
> - the node states the outputs, validates what the host built, and broadcasts it; HTLC construction
>   and validation, HTLC spend and refund, swap state and recovery stay in the node;
> - the interface uses neutral names (no coin or pool name), so that other families (UTXO wallets,
>   hardware wallets behind a host) can implement it later;
> - a reference backend runs in CI without any third-party wallet.
>
> This document is input to a design pass. Nothing here is scheduled for a release.

## What exists today

Read at `dev` 5839c1ab2. Paths are under `mm2src/`.

- **The coin call funds and broadcasts; the swap engine does not.** `SwapOps::send_taker_fee`,
  `send_maker_payment` and `send_taker_payment` (`coins/lp_coins_traits.rs`), and the version-2
  `send_maker_payment_v2` and `send_taker_funding`, return a transaction that the coin has already
  broadcast. The seam of this plan is therefore inside a coin, below these methods. The swap engine
  itself does not change.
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
| Chain view for swaps (tip, confirmations, HTLC detection) | yes, its own servers | no |
| Height authority for a funding transaction (target and expiry) | yes | follows the request |
| Balance of the coin | asks the host | yes |
| Input selection, reservation, build, proof, signature | no | yes |
| Validation of the built transaction, broadcast | yes | no |
| HTLC keys, HTLC spend and refund, swap state, recovery | yes | no |
| Receiving address for proceeds and refunds | stores the host's address | provides it |

The host is the user's own wallet and holds the user's funds, so it is trusted with them. It is not
trusted to follow the swap protocol: the node checks everything a counterparty would check, so a
faulty host can fail a swap step but cannot make the node send, or announce, something the node did
not ask for.

### Operations (protocol version 1)

Names are placeholders until the protocol document is written.

1. **describe** — protocol version, the chain the host is on (a chain identifier the node compares
   with its own), the output kinds and options the host can build, and an identifier of the wallet
   that answers (opaque to the node, stable for that wallet).
2. **status** — the height and block hash the host's wallet is complete through, and one of the
   host states below.
3. **balance** — `fundable` (can be an input of a funding request now), `pending`, `reserved`, and
   `other` (held by the wallet, not usable for a funding request under the chain's rules).
4. **receive address** — an address of the host for swap proceeds and refunds.
5. **build funding** — the request carries an identifier chosen by the node (one per swap and step),
   the purpose (fee or payment), the outputs in order, the validity fields and the fee rule. The
   host selects inputs, reserves them atomically and durably, builds, proves and signs, and returns
   the raw transaction without broadcasting. A repeated request with the same identifier returns
   the same transaction and reserves nothing new.
6. **look up** — the state of a request by its identifier: unknown, built (with the bytes), sent,
   released. Never builds.
7. **release** — ends a reservation that will not be broadcast.
8. **sent** — the node tells the host that the network accepted the transaction, so that the host
   records it as its own send.

No sync-progress event stream is part of version 1; it is added only if a host asks for it.

### Host states

A host that runs is not always a host that may serve. The wallet read for this plan can be locked
as a whole, have signing locked for one wallet, be switched to another of its wallets, run in a
decoy mode that hides the real wallet, or be syncing again after a reset. **status** therefore
answers with one of four states:

| State | Meaning | Balance | Build funding | Look up, release, sent, receive address |
|---|---|---|---|---|
| ready | synced and unlocked | answered | answered | answered |
| catching up | syncing or rebuilding; height and hash say how far | answered, may be behind | refused | answered |
| signing locked | the wallet can be read, not spent from | answered | refused | answered |
| not available | the host does not serve now, and gives no reason | refused | refused | refused |

- **"Not available" carries no reason on purpose.** A locked app, another wallet in front and a
  decoy mode look the same to the node, so the answer does not tell which of them it is.
- **"Release" and "sent" are kept by the node** while the host does not answer them, and repeated
  until the host is ready again.
- **The node is bound to one wallet.** The identifier of **describe** is stored at the first
  activation in this mode. A host that answers with another identifier is treated as not available:
  its balance, address and transactions are never taken for the bound wallet's. In its RPC answers
  and its log the node reports this case with the same error as any other "not available".
- **No remembered balance.** While the host is not available the node shows no balance for the coin
  (an error that names the mode, not the last figure it saw), so that the node does not show what
  the host withholds.
- **A swap in flight goes on.** In every state the coin stays active for chain reads and for the
  spend and refund of an HTLC, and proceeds go to the stored address of the bound wallet. Only
  funding waits for the ready state.

### Outputs, validity and fee, in neutral terms

- An output is one of: **script** (locking script bytes and amount), **data** (a data-carrier
  output, amount zero), **address** (an address string, amount, and the options the family defines,
  for example a memo and a disclosure key).
- Validity fields are optional and family-defined: target height, expiry height, lock time.
- The fee rule is a fixed amount, a rate, or "host decides, at most N"; the response states the fee.
- A **family profile** in the protocol document says which output kinds, options and validity
  fields a family uses, and what `fundable` means for it. The shielded profile is the first: the
  swap payment is `script` then `data` with no other transparent output; the fee payment is one
  `address` output with memo and disclosure key, in the pool that key belongs to (Sapling, as the
  counterparty's check decrypts a Sapling output); target and expiry heights are required;
  `fundable` counts only the funds that the chain accepts as inputs of a script output.

### Trust boundary: what the node checks before it broadcasts

- the transaction parses, with the version and consensus branch for the target height, the requested
  expiry height and lock time;
- every output the node asked for is present, in the requested position, with the exact script,
  data or amount; for the shielded profile no other transparent output exists, and the fee output
  decrypts with the fixed disclosure key to the requested address, amount and memo, as the
  counterparty will check it;
- the fee is within the rule.

A transaction that fails a check is dropped and its reservation released; the swap step fails as a
failed send does today. Checks that only the network can make (proofs, input validity) fail at the
broadcast with the same result.

### Order of a funding step, and restart

1. The node asks the host to build (identifier, outputs, validity, fee rule).
2. The node validates the answer.
3. The node saves the identifier and the raw transaction in its own storage, marked as built.
4. The node broadcasts through its own servers. When the network accepts the transaction, or
   answers that it already has it, the saved request is marked as accepted. When the network refuses
   it and the chain does not show it, the saved request is removed and the reservation released.
   With no clear answer the request stays as it is and the question is undetermined.
5. The node tells the host "sent" and returns the transaction to the swap engine.

A saved request answers "sent" only once it is marked as accepted, or when the chain shows the
transaction. One that is only marked as built never counts as sent by itself, and it is never
removed while the chain may still show its transaction.

After a restart the node reads its own saved request first, then the chain:

- accepted, neither mined nor expired: the answer is "sent", and the transaction is broadcast again;
- built only: the chain is asked for the transaction first, since the broadcast may have gone
  through before the stop; if the chain shows it, the request is marked as accepted. Otherwise the
  transaction is broadcast again and step 4 decides;
- expired without being mined: the saved request is removed and the reservation released;
- no saved request: the host is asked by the identifier, which covers a stop between steps 1 and 3.
  While the host is not ready, or answers as another wallet, the question is undetermined.

While a question is undetermined nothing new is built.

The already-sent answer no longer depends on a wallet database.

### Reservation

- The host is the authority. A reservation is made at build time, survives a restart of the host,
  and is shared with the host wallet's own sends, so that neither picks the other's inputs.
- It ends when the transaction is mined, at the expiry the request states (an expiry height where
  the chain has one, otherwise a lease time), or on release.
- The node keeps its own ledger of amounts locked by swaps that have not built their payment yet,
  as today.

### Availability

- **Funding steps need the host.** If it is absent then, nothing is sent and the step fails; a taker
  whose fee is already paid loses the fee, as with any failed taker payment.
- **Spend, refund and recovery of an HTLC must not need the host.** The receiving address is stored
  by the node. Activation in this mode succeeds without a host that is reachable and ready once an
  address is stored; the coin is then active for chain reads, HTLC spend and refund, and refuses to
  fund.
- **What this rule is for.** Where the node runs in the app's process or is stopped with the app, a
  closed app stops both, and the rule changes nothing. It is for a host that runs and does not
  serve: the host states above, which can last as long as the user leaves them.
- **No swap of the coin starts when the host cannot fund**, and the node's orders for the coin
  follow the host's balance.

### Transport

The node is the client; no listener is added to the node.

- **Local socket binding** (the node as a separate process, as on desktop): a socket on the same
  machine with a shared secret. The wire format (protocol buffers over gRPC, as the request prefers,
  or JSON) is open.
- **Callback binding** (the node linked into the app, as on Android and iOS): functions the
  embedding program registers at start, with the same operations and semantics. The calls are
  asynchronous: the node hands over a request and a completion function, and the host answers later
  from any thread, since a proof can take minutes. Both bindings are needed for the first host.

### Activation and the node's other RPCs in this mode

- The mode is an activation option of a coin, off by default. Chain servers are still required. The
  node keeps no wallet database and no spending key for the coin; start-height parameters do not
  apply.
- `my_balance` answers from the host. Withdrawals, raw sends and the wallet history of the coin
  belong to the host wallet in this mode; whether the node refuses them or forwards them is an open
  decision.
- Native builds only at first; the browser build refuses shielded swaps today.

## Work packages

Sizes are estimates in working days of implementation and tests, without review, gate and lab time,
and without a design pass behind them.

| # | Work package | Size |
|---|---|---|
| E1 | Protocol document: operations, data model, shielded profile, failure rules, versioning; CRD chapter (independent work of this project, next free number 64, with the chapter lists of ch.00 and ch.30 updated) and the status notes in ch.39 listed below | 6 to 9 |
| E2 | Seam in the shielded coin: a funding source held by the coin in place of the wallet database, spending key, spend prover and send lock; today's engine as the first implementation; about ten call sites | 8 to 12 |
| E3 | Protocol client with both bindings, local authentication, version check | 5 to 8 |
| E4 | Validator of a host-built transaction, with tests against wrong answers | 4 to 6 |
| E5 | Saved requests, restart, repeated broadcast, release, activation without a reachable host | 5 to 7 |
| E6 | Reference backend (today's engine behind the protocol, as a small program) with a CI job | 6 to 10 |
| E7 | Activation option, behavior of the node's other RPCs, compatibility row, user and integrator documents | 3 to 5 |
| E8 | Lab rows with the reference backend; rows with a real host wallet when one exists | not sized |

Total E1 to E7: about 37 to 57 days. E1 comes first and is agreed with the first host before E2
starts. E6 is part of the first delivery, not a follow-up.

### Rules of CRD ch.39 that the mode sets aside

The design changes what these binding rules of ch.39 say, for a coin activated in this mode only. E1
names them in chapter 64 and adds a dated status note at each rule that points there; the rules
themselves stay as they are for every other activation.

| Rule | What it binds today | In this mode |
|---|---|---|
| R39.8.0g, R39.8.0h | the sync start point, and the reset on a changed start | do not apply: the node scans nothing |
| R39.8.0m | activation returns only after its own scan reached the tip | activation returns without a scan, and without a reachable host once a receiving address is stored |
| R39.8.0at | selection, construction, broadcast and recording in one critical section per wallet | selection and construction are under the host's lock; the node keeps the order of the funding step above |
| R39.11.26 | the wallet database's record of an accepted broadcast answers "sent" first | the node's saved request answers, under the rule above that only an accepted one counts |
| R39.8.0ao to R39.8.0as | notes of an own unmined send are excluded from selection: established after a successful broadcast, released by the block scan, with a bounded release, durable | the host's reservation takes their place: made at build time, ended when mined, at the stated expiry, or on release |
| the other rules of §39.8.0 on the node's own scanner, background sync, pending receipts and wallet database files | the node's wallet database and how it is kept | do not apply: the node keeps no wallet database for the coin |

### Conditions of the first delivery

- Swap wire formats and HTLC rules do not change; a counterparty cannot tell the mode.
- The mode is off unless activated; a node without it behaves as before.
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
- **A full node's own wallet as the backend** (for a user whose wallet is the node's wallet): a
  possible second implementation of the same protocol. Decided after the answer to question 4
  below. Using a full node as the block source for the node's own scan is a different item, in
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
- **A dedicated account for the node** (the host activates the coin with an account number it does
  not use itself and a start height at first use, and keeps funding the node's address on chain).
  Needs no change in the node. Not pursued (maintainer, 2026-12-13).
- **The start at the host's oldest unspent note** in place of the birthday. Shortens the scan and
  keeps one note set shared by two engines with no shared lock. Not pursued.

## Risks

- Two release cadences and a protocol to keep compatible.
- The test matrix of swaps of the coin doubles.
- A failure can now happen across a process boundary in the middle of a swap step, where a local
  call cannot be absent today.
- The host's handling of chain reorganizations is internal; the node judges readiness by the
  host's height and block hash and by its own chain view.
- The "not available" state has no reason and no end time; orders and funding steps of the coin
  wait on it for as long as it lasts.
- A mode used by one wallet is a standing cost if that wallet stops using it. The reference backend
  and the neutral interface are what limit this.

## Open questions

### For the Pirate team

1. How does the node run inside the wallet on mobile: as a process, as a linked library, or not
   yet? *Answered 2026-12-13 from the wallet's public build scripts:* as the static library, linked
   into the app, on Android and iOS; as a separate process on desktop. The callback binding is
   therefore part of the first delivery.
2. Would the wallet's core add what a host needs: a reservation made at build time that survives a
   restart; one lock around spends, shared with the wallet's own sends; a funding call that takes
   the outputs as given and returns signed bytes without broadcasting; a block hash in the sync
   status?
3. Is a shielded-funded send to a script output known to work through the wallet's existing
   script-funding call? From reading the public source it is not clear where that call loads the
   witnesses its builder needs.
4. For a full node's wallet as a backend: does `pirated` have, or would it get, an RPC that returns
   a shielded note's witness or builds a transaction with given transparent outputs from shielded
   inputs, and a lock for shielded notes?
5. Wire format of the local socket binding: is JSON acceptable, or is protocol buffers over gRPC
   required on the wallet's side?

### For the design pass

- Which of the node's RPCs for the coin are refused in this mode, and which are forwarded to the
  host (withdrawal, raw send, history).
- What happens to the node's open orders for the coin while the host is not ready: canceled at
  once, or kept for a grace period while no new swap starts. A canceled order is seen by others; a
  kept one offers funds the node cannot see. In a decoy mode neither may show what the host
  withholds.
- What the wallet identifier of **describe** is made from, so that it is stable and says nothing
  about the wallet.
- What "the network accepts" and "the network refuses" mean with several servers, when one refuses
  and another accepts.
- Whether the wait for one confirmation that today follows every shielded send stays in this mode,
  where the change is the host's.
- The chain identifier of **describe**, and how far the host's height may lag the node's tip.
- Whether the UTXO family is designed before or after the first delivery.
- The release this targets.

## Not in this plan

- Native mode (a full node as the block source) and the Ironwood pool:
  [`arrr-native-and-ironwood-pool`](arrr-native-and-ironwood-pool.md).
- Reuse of the block cache on a changed start:
  [`shielded-sync-cache-reuse`](shielded-sync-cache-reuse.md).
- Detection of a second instance on the same seed:
  [`shielded-in-flight-note-locking`](shielded-in-flight-note-locking.md).
- Any reference-behavior question. None arose: the mode has no reference counterpart and changes
  nothing a counterparty sees. The UTXO fee-check point above would be the first.
