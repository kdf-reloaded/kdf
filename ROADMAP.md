# Roadmap

This page gives the direction of KDF Reloaded in short: what the releases so far brought, and what comes
next. It commits to no dates, and items may be reordered, deferred or dropped. What each release contains in
detail is in [`CHANGELOG.md`](CHANGELOG.md), the tests run before a release are in
[`docs/release-tests/`](docs/release-tests/), and the plans for single pieces of work are in
[`docs/plans/`](docs/plans/).

## Released so far

Versions below 1.0.0 are pre-releases: APIs, on-disk formats and behavior may still change between them.

### 0.1 series

The GPLv2-only continuation of the Komodo DeFi Framework from its 2022 baseline, with atomic swaps on
netids 8762 and 6133.

- A stable Rust toolchain, the project's own CI, and signed releases.
- 0.1.0-beta.1 (2026-07-05), the first published pre-release; 0.1.0-beta.2 (2026-07-07) fixed HD-wallet
  use with the Komodo wallet apps.

### 0.2.0-beta.1 (2026-08-05)

- Shielded coins (ARRR): activation in the same request and answer form as the public API reference, a
  key derived from an HD seed, control of where the sync starts, and support code for browser builds.
- Live swap and order events for graphical clients.
- Corrections to the version-two swap wire format so that it matches other KDF nodes.

### 0.3.0-beta.1 (2026-11-01)

- Lighter and faster peer-to-peer networking and order posting.
- ARRR swaps on the Ironwood transaction format, with dependable refunds and recovery.
- Swaps that cope better with failing nodes, and many swap and refund fixes.

### 0.4.0-beta.1 (2026-11-14)

- More coins: Siacoin (SC) swaps and Bitcoin II (BC2).
- HD wallets: each coin trades and withdraws with its own key and address.
- A more robust network: detection of Electrum servers that fall behind or disagree, a sturdier order book
  and two price sources that check each other.
- Builds for more platforms, among them Linux ARM and the mobile libraries.

### 0.5.0-beta.2 (2026-11-29)

0.5.0-beta.1 was tagged but not published; 0.5.0-beta.2 is the first published 0.5.0 release.

- Safer swaps: the chain reads that a refund or the use of a swap's secret rests on must agree between two
  nodes, or come from a node you trust; a swap starts only when that is possible; a step waits instead of
  acting on an unclear answer; and swap and order records survive a crash.
- Version-two swaps that were saved by an earlier run resume with the same care. New version-two swaps
  cannot be started yet.
- TRON and Solana are back as wallet-only coins, with transaction history; TRON also has gasless TRC20
  withdrawals through GasFree. Neither can be traded yet.
- ZEC can be sent again, in the version-5 transaction format.
- Tendermint coins gain a transaction history, watch-only activation and WalletConnect signing.
- Most RPC methods that had only the older request form also accept `mmrpc: "2.0"` requests.
- A quickstart for operators: from download to a running node, see
  [`docs/OPERATOR_QUICKSTART.md`](docs/OPERATOR_QUICKSTART.md).
- Many fixes for QTUM and QRC20 tokens, WalletConnect, HD wallets, transaction history and browser builds.

Read the breaking changes in the [`CHANGELOG`](CHANGELOG.md) before you upgrade.

### 0.5.1-beta.1 (2026-12-06)

- Temporary Electrum server errors no longer stop a coin from trading until it is enabled again.
- A transaction refused for a fee below the network's minimum is sent once more with a higher fee.
- Fixes for coin activation and the detection of chain reorganizations, seen on VRSC.
- A warning that names an Electrum server whose certificate is refused.
- Two EVM transactions sent one right after the other no longer get the same nonce.

### 0.5.2-beta.1 (2026-12-11)

- A legacy swap confirms its own claim, sends a failed or unconfirmed one again, and can recover it.
- A swap recovery is recorded; a new method shows the record and what a recovery would do.
- The answers about a node's own swaps no longer carry the swap's secret and per-swap keys.
- Swaps with `BTC-segwit` use the same lock time as `BTC`.
- A shielded coin send waits for its wallet database instead of failing with "database is locked".

Read the breaking changes in the [`CHANGELOG`](CHANGELOG.md) before you upgrade.

### 0.5.3-beta.1 (2026-12-12)

- A swap payment on an EVM chain whose send failed is sent again while there is still time.
- A maker no longer sends its payment after the taker has stopped waiting for it.
- A node that refuses every `eth_getLogs` request no longer slows the log searches of a coin for the whole session.

### 0.6.0-beta.1 (2026-12-26)

- Swap watchers work for UTXO coins, BCH and QTUM: a watcher can finish or refund a taker's legacy swap while the
  taker's node is offline. A watcher keeps its jobs over a restart, and the new method `watcher::jobs` lists them.
- TRON coins can trade: TRX and TRC20 tokens have legacy (version-1) swaps through the existing public TRON swap
  contract. The counterparty must run KDF Reloaded 0.6.0 or later.
- A taker keeps claiming the maker payment until the claim is in or the maker's refund is confirmed, swaps that
  ended while the taker could not claim are opened again, and a pending claim gets a higher fee on EVM coins and on
  UTXO coins marked for it.
- On BTC and the other UTXO coins whose fee is read from the network, orders that are small for the current fee
  leave the order book. A UTXO swap starts only when the wallet's chain of unconfirmed transactions has room for it.
- EVM nodes: an API key can be sent in a request header, the node checks what each EVM node can do for a swap, and
  an EVM coin pauses its orders while fewer than two of its hosts can read the swap history.
- Version-two swaps that a GLEEC or Komodo node saved load and finish, and a refund of the node's own payment goes
  out on one host's answer when fewer than two hosts answer, in legacy swaps and in version-two swaps that have
  reached a refund step.
- From this release on, the data a node stores is not guaranteed to stay readable by other implementations of the
  Komodo DeFi Framework, and name lookups go to the computer's own resolver by default.

Read the breaking changes in the [`CHANGELOG`](CHANGELOG.md) before you upgrade.

### 0.6.1-beta.1 (2026-12-28)

- ZEC: transactions in the new version 6 and version 7 formats (Zcash network upgrade NU8) are read, so the history, a
  coinbase payment and a spend lookup that meet one no longer fail, and ZEC pays the ZIP 317 fee again with the
  current coins entry.

### 0.6.2-beta.1 (2026-12-30)

- A new node no longer logs a false error about its empty swap database at its first start.
- Maker orders of a shielded coin (ARRR) are no longer cancelled or shrunk while the change of the node's own
  transaction waits for a block.
- When a node refuses a swap transaction because of its signature type, the swap now says so and points to the coins
  file.

## Next

These are the next larger pieces of work. No version or date is assigned to them here.

- **Starting new version-two swaps.** The node can resume a saved version-two swap, but it cannot start a
  new one. The work is the whole path that starts one. Read more: the order of work in
  [`v2-swap-start`](docs/plans/v2-swap-start.md); CRD [ch.52](docs/reloaded-rewrite/52-swap-v2-state-machine.md).
- **Solana swaps.** SOL and SPL tokens can be held and sent, not traded. See
  [`solana-support`](docs/plans/solana-support.md).
- **SLP tokens.** Finishing the support for SLP tokens and testing it on a live network; parts of the SLP
  changes so far rest on unit tests only.

## Stable (v1.0.0)

Goal: long-term maintenance baseline.

- Public security disclosure process battle-tested through at least one full cycle.
- Reproducible signed builds for all release platforms.
- Deprecation policy for RPC methods documented and applied.
- Documented LTS branch policy.

## Out of scope (currently)

- New atomic-swap protocol designs (e.g. submarine swaps, taproot-based variants) are tracked as research, not committed work.
- A first-party GUI is not in scope for this repository; existing third-party GUIs continue to consume the JSON-RPC surface.

## How to influence the roadmap

Open a discussion or an issue describing the use case. Concrete pull requests against documented gaps move things faster than open-ended feature requests.
