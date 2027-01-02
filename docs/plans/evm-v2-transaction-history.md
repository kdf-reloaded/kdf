# Plan: v2 transaction history for EVM coins

**Status:** planning — **Last reviewed:** 2027-01-02

**CRD:** ch.05 §5.9B R35 (the reference serves no EVM coin through the v2 history method); ch.21 §21.10C (the
TRON history, the model for this plan); ch.35 (EVM activation, the `tx_history` member). Target: 0.7.0.

> **Context:** written on 2027-01-02. The v2 method `my_tx_history` answers `NotSupportedFor` for every EVM coin
> and every ERC-20 token. The legacy method has a history for them, but it covers one address, finds incoming
> payments of the platform coin only on a node that serves `trace_filter`, and starts no history for the tokens of
> a platform activated through `enable_eth_with_tokens`. A wallet therefore cannot show the history of an EVM coin
> from this node, and under an HD login it cannot show the other addresses at all. This plan adds the v2 history
> for EVM coins, with the account and address targets under HD. The reference has no such history, so all of it is
> an addition of this project.

## 1. Scope

In:

- `my_tx_history` (mmrpc 2.0) for an EVM platform coin and for each ERC-20 token enabled on it, when the platform
  was activated with `tx_history: true`.
- A single-key login: one address, the plain form of the request.
- An HD login: the `target` of the request names an account or an address. An account covers every known address
  of that account.
- The legacy `my_tx_history` keeps working for EVM coins (section 6, decision D4).

Out:

- NFT transfers. They have their own module and their own history.
- A browser build. The v2 method answers `NotSupportedInWasm` there today, for every coin; this plan does not
  change that.
- TRON. Its history is built (CRD ch.21 §21.10C) and stays as it is.
- Pending transactions. A row is stored when its transaction is in a block (section 3.6).

## 2. Starting point

What `dev` has at `607454973`:

| Piece | State |
|---|---|
| v2 method | `my_tx_history_v2_rpc` serves TRON, Solana, UTXO, QTUM and Sia from the coin's history store and pages in memory. Every other EVM coin gets `NotSupportedFor`. The request has no `target` member yet |
| Legacy loop, platform coin | two `trace_filter` requests per window of 1,000 blocks (from the address, to the address), walking back from the tip to block 0, then forward. Three more requests per found call (transaction, receipt, block). Only nodes with the trace module answer; on the others the loop keeps retrying |
| Legacy loop, token | two `eth_getLogs` requests per window of 10,000 blocks (the `Transfer` event with the address as sender, then as receiver), the same walk, three more requests per found event. It reads the node directly and does not use the log-window helper that learns each node's limits |
| Addresses | the loop covers the activated address only. Under HD that is the address at `path_to_address`; every other address is left out without an error |
| Tokens on the v2 route | `enable_eth_with_tokens` starts the loop for the platform only. A token built from the platform has its history state fixed at "not enabled" |
| Store | one list per ticker and activated address (a file in native builds), read by both history methods. Under an HD login the name of that list differs by coin family, and for a UTXO coin it has no address part |
| TRON model | one writer per platform for the platform and its tokens; every known address of the wallet, read again at every pass; rows recomputed when a new address becomes known; confirmed rows only |
| HD wallet | an EVM account has addresses on the external chain only. `known_wallet_addresses` lists them for every account without asking a node. Tokens share the platform's wallet. Nothing announces a new address |
| Request counting | every node request carries a caller tag; the tag `history` exists and already wraps the legacy loop |
| Log reads | the log-window helper serves the swap paths. It takes one event signature and one contract address; it has no filter on the indexed members of an event |

The gated text of the reference says only this about EVM history: it is not served by the v2 method, and the
legacy history covers the activated address (CRD ch.05 §5.9B R35). No CRD chapter describes how the reference's
legacy EVM history reads the chain.

## 3. Design

### 3.1 One writer per platform

One background task per activated platform writes the rows of the platform coin and of every token enabled on it
whose history is on, as the TRON history does. It is started by both activation routes when `tx_history` is
`true`, and it ends when the platform is disabled or the node stops. A token enabled later joins at the next
pass. The task replaces the two legacy loops for the coins it serves (decision D4).

### 3.2 The addresses

At every pass the writer reads the wallet's known addresses: the one address of a single-key login, or every
known external address of every account of an HD login. An address that `get_new_address` or a scan added since
the last pass is new to the writer: it gets its own walk back in time, while the forward walk covers all
addresses at once. No hook in the HD wallet is needed.

### 3.3 Token transfers: the node's logs

Every EVM node serves `eth_getLogs`. One filter can name several token contracts and, in an indexed member of
the `Transfer` event, several addresses. So one request per window finds the transfers that any own address
sent in any enabled token, and a second one finds those that any own address received. The number of addresses
and tokens does not change the number of requests, within the limits a node puts on a filter. A filter always
names the token contracts: some public nodes refuse a log filter without a contract address (section 8).

These reads go through the log-window helper, which gets a filter on the indexed members. The helper's rules for
a node's window size, its refusals and its lookback limit apply. The history keeps its own window state:

- it may start from the window sizes that the swap reads have learned for a node, which it only reads;
- it never writes the window state of the swap reads, a node's health, or the record of what a node is able to
  do. A history read that fails must not make a node less fit for a swap;
- a swap read is never answered from anything the history stored.

### 3.4 Transfers of the platform coin: the hard part

A plain transfer of the platform coin leaves no log. A node has no standard request that lists the transactions
of an address. The sources that exist:

| Source | Finds | Needs | Cost |
|---|---|---|---|
| A. `trace_filter` | every transfer, also one made inside a contract call (a swap payment that is claimed or refunded arrives this way) | a node with the trace module (Erigon, Nethermind, Reth). Geth has none, and most public nodes refuse it | 2 requests per window for all own addresses |
| B. An explorer's account listing (the `account` module that Etherscan and Blockscout serve) | every transfer, inside calls too; it can list token transfers as well | a second service per chain, for most of them an API key; its terms and limits are its own | about 2 requests per address and pass, as the TRON history |
| C. Balance change, then a block scan | a plain transfer to or from an own address, from the activation on. A transfer inside a contract call is seen only as a change of the balance | nothing beyond the coin's nodes. With `multicall3_address` set, the balances of all own addresses are one request | 1 grouped balance read per pass; 1 block read per block of the span in which a balance changed |
| D. The node's own sends | what this node broadcast itself | nothing | none |

The plan's proposal (decision D1): the writer asks each node once whether it serves `trace_filter` and uses
source A where it does. Where no node does, it uses C and D: when the balance of an own address changed in a way
the stored rows do not explain (section 3.6 has the balance read), it reads the blocks since the last pass and
stores the plain transfers it finds. A change that no transaction of those blocks explains is stored as one row
of its own kind, "balance change without a listed transaction", with the amount and the block span, so that the
sum of the rows still equals the balance. Source B is a later step with its own decision, because it adds a
service and settings for each chain.

With C the history of the platform coin starts at the activation. The answer says so (section 3.8).

### 3.5 What a row holds

A row is stored without a view of who "I" am: the transaction hash, the block, the time, the sender, the
receiver, the amount and the fee. `spent_by_me`, `received_by_me` and `my_balance_change` are computed when a
request is answered, from the addresses of the request's target (section 3.7). An EVM transfer has one sender and
one receiver, so this needs no second read.

- A transfer of the platform coin: the row's identifier is the transaction hash, or for a transfer inside a call
  a hash of the transaction hash and the call's position.
- A token transfer: a hash of the transaction hash and the log's position. Two transfers of one transaction are
  two rows.
- A token transfer that an own address paid the fee for also gives a row in the platform coin's history, of the
  kind the TRON history uses for the fee of a token transfer (decision D5).
- The fee and the time need the receipt and the block header: at most two more requests per new transaction, the
  header once per block.

### 3.6 The pass, new blocks and reorganizations

Reading the logs at every pass would cost more than everything else the node asks of a platform (section 4). So
a pass first asks only whether anything changed:

- **The balance read.** One grouped call through Multicall3 reads the balance of the platform coin and of every
  enabled token for every own address, and the block number with them. It is the writer's own read: the
  platform's balance watch follows the activated address only. A pass runs every 60 seconds (proposed, as the
  TRON history).
- **When the logs are read.** The two log reads, and with source A the two trace reads, run over the blocks since
  the last pass when a balance changed. They also run after a longest interval without a change (proposed: 10
  minutes), which finds a transfer in and a transfer out that left the balance as it was, and brings
  reorganizations to light.
- **A platform without `multicall3_address`** has no grouped read. There the log reads run at a fixed interval
  (proposed: 5 minutes), and source C reads the platform coin's balance of each own address one by one.

A row is stored as soon as its block is seen. Each read of the logs starts a margin of blocks below the last
block it covered, and a stored row of that span that the chain no longer has is removed. Below the margin a row
is final. The margin is the one the log-window helper already uses for its scans (12 blocks), unless the coin's
required confirmations are higher.

### 3.7 The target

The request gets the member `target`, in the same tagged form for every coin family: `{"type":"iguana"}`,
`{"type":"account_id","account_id":N}`, and `{"type":"address_id","account_id":N,"chain":"External",
"address_id":M}`. The rules are those of the UTXO families (plan `hd-key-unification`, item H6; CRD ch.05 §5.9B
R35), which another lane builds at the same time: what an absent target means, which targets each login refuses
with `InvalidTarget`, what the amounts of a row are for a target, and how paging counts. This plan does not set
them a second time. The answers on the reference's rules are with the Spec Reader; the EVM step that adds the
target starts after they passed the Dirty Gate.

What is particular to an EVM coin: an account has external addresses only. An address target on the internal
chain is answered as a target that names an address the wallet does not know; the UTXO lane proposes
`InvalidTarget` for that, and the EVM answer follows what is settled there. The account target covers the known
addresses of the account, as `account_balance` lists them.

### 3.8 Where the history starts

The walk back in time is bounded (decision D2). The sync state of the answer names the first block the history
covers for the coin, so a wallet can say "history since …". A walk that a node's lookback limit stops ends there
and says so in the same way.

### 3.9 The store

The rows go into the coin's history store, the one the v2 method already reads for TRON, Solana, UTXO, QTUM and
Sia, and the target filter and the paging work in memory on the loaded list (decision D3). Under an HD login the
list is kept for the coin's wallet, not for the activated address, so that a login with another
`path_to_address` finds the same history. The UTXO lane makes the same change; both use one helper and one
naming rule, which that lane defines. Older lists of the legacy loops are not converted; the history is read
again (plan `hd-key-unification`, item H6: "rebuilt, not migrated").

## 4. Cost in node requests

The figures are for one platform with all its tokens and all its addresses. W is the node's log window in blocks
(1,000 by default, `logs_block_range`).

| Work | Requests |
|---|---|
| A pass with no balance change | 1: the grouped balance read, which also gives the block number |
| A pass after a balance change, or after the longest interval | 2 log reads more; with source A 2 trace reads more |
| A new transaction | at most 2 (receipt, block header) |
| Source C after a change of the platform coin's balance | 1 per block since the last pass |
| The walk back, tokens | 2 per window: the depth in blocks, divided by W, times 2 |
| The walk back, platform coin, source A | the same again |

For comparison: in a simulated hour on one platform with a token and maker orders, a node sent 72 requests at
the default balance lifetime of 60 seconds (plan `evm-call-grouping-and-caching`, note of 2027-01-02). Log reads
at every 60-second pass would add 180 to 300 per hour, and the same note found that polling for logs costs more
than a grouped balance read. With the pass of section 3.6 the history adds about 60 per hour while nothing
happens, and 12 to 24 more for the reads at the longest interval. The brief of step 1 settles whether a
single-key login can take the balances that the platform's balance watch already read, which would remove the
60.

Examples for the walk back with W = 1,000, tokens only: 90 days of a chain with 12-second blocks are 648,000
blocks, about 1,300 requests. 90 days of a chain with 2-second blocks are about 3.9 million blocks, about 7,800
requests. The whole of a chain with 25 million blocks is 50,000 requests. A node that allows a window of 10,000
blocks divides each figure by ten.

Rules that hold for every step:

- every request of the writer carries the caller tag `history`, so `node_status` shows what the history costs;
- the history never uses the cache of the order-time reads and never feeds a swap or watcher read. Those stay
  single and fresh (plan `evm-call-grouping-and-caching`, rule 1);
- Multicall3 serves the balance reads (the trigger of a pass and source C). Logs, receipts and blocks cannot be
  grouped by it;
- the walk back yields to swaps: it keeps to a rate limit and pauses while a swap of the platform is running.

## 5. Steps

| Step | What | Depends on |
|---|---|---|
| 0 | Measure on the nodes of the coins file which serve `trace_filter`, the log window and lookback each allows, and whether a filter with several contracts and several addresses is taken. **Done on 2027-01-02 for six chains; section 8 has the figures** | none |
| 1 | CRD text (a new section of ch.35, written on the clean side) for sections 3.1 to 3.6, 3.8 and 3.9. Code: the writer for token transfers from logs with the pass of section 3.6 and the rules of section 4, the log-window helper's filter on indexed members with its own window state, the store, the v2 method for a single-key login, history on for tokens of the v2 activation route | decisions D2 to D5 |
| 2 | The platform coin: source A where a node serves it; sources C and D elsewhere | decision D1; step 1 |
| 3 | The `target` for an HD login: every known address in the writer, the filter and the amounts per target in the answer | the gated answer on the target rules; the UTXO lane's shape of `target` and its naming rule for the store |
| 4 | Optional, with its own decision: source B, an explorer's account listing, per chain | decision D1 |
| 5 | Lab rows on a test network and on one main network with public nodes; rows in `RELOADED_VS_GLEEC.md` and `docs/GLEEC_COMPATIBILITY.md`; the API reference | steps 1 to 3 |

Each code step is one PR with its CRD note, built by the coder from a brief, and reviewed before it merges.

Tests, with each step: unit tests against a mocked node for the walk, the window shrinking, a node without
`trace_filter`, a pass with and without a balance change, a platform without Multicall3, a reorganization inside
the margin, a new address and a new token joining, the row identifiers, the fee row, each target and its amounts,
paging, and that a failed history read leaves the swap reads' node state as it was; the existing Geth container
for logs end to end. Assert
messages are fixed texts. The browser build is checked to compile and to answer as before.

## 6. Decisions

Open, for the maintainer:

- **D1. The source for the platform coin.** (a) `trace_filter` where served, else balance change with a block
  scan and the node's own sends; an explorer listing later as its own step. *Proposed.* It needs no second
  service and no key, and works with every node of the coins file. (b) `trace_filter` only, as the legacy
  history; on other nodes the platform coin has no v2 history. (c) An explorer listing first. It gives the whole
  history at the lowest request cost, at the price of a service and a key per chain, as the TRON history has.
- **D2. How far back the history goes.** (a) 90 days by default, with a setting of the coin for another depth or
  for the whole chain. *Proposed.* (b) The whole chain always. Section 4 has the cost. (c) From the activation
  on only.
- **D3. The store.** (a) The coin's history store with the filter and paging in memory, as for the other
  families. *Proposed.* One path for every family, shared with the UTXO target work. (b) The SQL history store
  with its address index, as Tendermint. It pages and filters in the database, and would need a filter on a set
  of addresses. Worth it only if lists grow past what memory paging serves well.
- **D4. The legacy loops.** (a) The new writer replaces them, and the legacy `my_tx_history` reads the new rows.
  *Proposed.* Row identifiers change, and a token transfer becomes one row per transfer instead of one per
  transaction. If this is chosen, a Spec Reader round on the reference's legacy EVM history comes first, so that
  each visible difference is known and listed. (b) The legacy loops stay for the legacy method and the new writer
  serves the v2 method only. Two writers and twice the requests when both are used.
- **D5. A fee row in the platform coin for a token transfer.** (a) Yes, as TRON. *Proposed.* (b) No.

Decided:

- The reference serves no EVM coin through the v2 history method (CRD ch.05 §5.9B R35), so every rule of this
  plan is this project's own and is marked so in the CRD, in `RELOADED_VS_GLEEC.md` and in
  `docs/GLEEC_COMPATIBILITY.md`.
- The `target` has one form and one meaning for every coin family (section 3.7).

## 7. Risks

- **Public nodes and logs.** Some nodes allow only a short window or only recent blocks (section 8). The walk back
  then takes long, has to move to another node, or stops early. Section 3.8 makes the answer say where the
  history starts.
- **The platform coin without traces.** Source C cannot name the sender of a transfer made inside a contract
  call, and it has no history before the activation. The row of its own kind keeps the sums right; it does not
  replace the missing detail.
- **Request load.** A walk back on several platforms at once can use up the allowance of a public node that
  swaps also need. The rate limit and the pause during a swap (section 4) address this.
- **A change the balance does not show.** With source C, a transfer in and a transfer out of the platform coin
  that leave the balance as it was between two passes are not found. Sources A and B find them.
- **A large wallet.** Many addresses in one filter can pass a node's limit on a filter. The writer then splits
  the addresses over several filters, which multiplies the log reads.
- **Two lanes, one request member.** The `target` is added by the UTXO lane; this plan's step 3 builds on it. If
  that lane's order changes, step 3 adds the member itself in the agreed form.

## 8. Measurements of step 0 (2027-01-02)

Asked: the 31 public endpoints that the default coins file lists for six platforms (ETH, BNB, POL, AVAX,
Arbitrum, Base), each with seven read-only requests: the block number, one `trace_filter` over two blocks, and
`eth_getLogs` for the `Transfer` event with two addresses in an indexed member: 1,000 blocks at the tip with two
contract addresses and with none, 10,001 blocks at the tip, 1,000 blocks one million blocks below the tip, and
1,000 blocks at a quarter of the chain's height. One run; an endpoint's answer can differ at another time.

| Question | Answer |
|---|---|
| `trace_filter` | answered by 2 of 31 endpoints (one on ETH, one on Base). The others answered that the method does not exist, is not served on the public endpoint, or needs a paid plan |
| A log filter with several addresses in an indexed member and several contracts, 1,000 blocks at the tip | answered by 25 of 31. One endpoint allows at most 500 blocks. Five answered no log request in this run (rate limit, or every request after the block number refused) |
| The same filter without a contract address | refused by five endpoints of one provider, which ask for a contract address |
| The window | the limits that endpoints stated: 500, 1,000, 2,000, 5,000 and 10,000 blocks. 12 endpoints answered 10,001 blocks |
| Blocks one million below the tip | answered by 17 of 31. Seven endpoints state that they serve only the most recent 10,000 or 1,024 blocks |
| Blocks at a quarter of the chain | answered by 11 of 31, at least one on every platform, and only one each on BNB and AVAX |

What follows for the plan:

- Source A is the exception on public nodes, so sources C and D carry the platform coin for most users under
  the proposal of decision D1.
- Token history from logs works on every platform measured, with the filter form of section 3.3.
- The walk back depends on which node answers: on each platform only some endpoints serve older blocks. The
  history's own window state has to remember per node how far back it answers, and the walk has to prefer those
  nodes.
