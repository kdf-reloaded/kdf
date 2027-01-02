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
the last pass is new to the writer: it gets a walk back in time, while the forward reads cover all addresses at
once. Addresses and tokens that became known in the same pass share one walk back. No hook in the HD wallet is
needed.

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

What this takes in the code, as read on 2027-01-02:

- the history has a window state of its own beside the one of the swap reads. A node can then have two reads
  through a filter and two cut requests running in the background at a time, one per state;
- the node layer judges every request today, whoever sends it. Requests under the caller tag `history` get a mode
  of their own: they are counted and answered as any other, and they change neither a node's health, nor the
  order of the nodes, nor the record of what a node is able to do. The history still follows the order that
  other requests produced;
- a filter with more contracts or addresses than a fixed number goes out in several requests, and a node's
  refusal of a filter's size halves the set. It never lowers a block window.

### 3.4 Transfers of the platform coin: the hard part

A plain transfer of the platform coin leaves no log. A node has no standard request that lists the transactions
of an address. The sources that exist:

| Source | Finds | Needs | Cost |
|---|---|---|---|
| A. `trace_filter` | every transfer, also one made inside a contract call (a swap payment that is claimed or refunded arrives this way) | a node with the trace module (Erigon, Nethermind, Reth). Geth has none, and most public nodes refuse it | 2 requests per window for all own addresses |
| B. An explorer's account listing (the `account` module that Etherscan and Blockscout serve) | every transfer, inside calls too; it can list token transfers as well | a second service per chain, for most of them an API key; its terms and limits are its own | about 2 requests per address and pass, as the TRON history |
| C. Balance change, then a block scan | a plain transfer to or from an own address, from the activation on. A transfer inside a contract call is seen only as a change of the balance | nothing beyond the coin's nodes. With `multicall3_address` set, the balances of all own addresses are one request | 1 grouped balance read per pass; 1 block read per block of the span in which a balance changed |
| D. The node's own sends | what this node broadcast itself | nothing | none |

Decided (D1): the writer asks each node once whether it serves `trace_filter` and uses source A where it
does. Where no node does, it uses C and D. Source B is a later step with its own decision,
because it adds a service and settings for each chain.

**Source C in detail.** It is the common case: 2 of 31 measured public endpoints serve `trace_filter`
(section 8).

- *What is kept.* With the rows, the writer keeps for each own address the balance of the platform coin it last
  saw and the block it saw it at. This survives a restart. The history of the platform coin starts at the first
  pass after the first activation with `tx_history` in this data directory, not at each activation; after a
  restart the time the node was down is one span like any other.
- *A change.* When the balance of an address differs from the kept one and the rows stored since do not explain
  it, the writer looks for the blocks in which it changed. It does not read every block of the span. It halves
  the span with balance reads at older blocks, which costs about the base-2 logarithm of the span in requests,
  and then reads each block in which the balance changed. A plain transfer to or from the address in such a block
  becomes a row.
- *The bound.* A pass spends at most 40 requests on this, and resolves at most 4 changed blocks per
  address. A node answers a balance at an older block only to some depth: 100 blocks below the tip on 30 of 31
  measured endpoints, 1,000 blocks on 21 (section 8). What the bound or the node's depth leaves unresolved
  becomes one row of its own kind, "balance change without a listed transaction", with the amount and the block
  span.
- *The fee of an own send.* It is read from the receipt: the gas used times the effective price, plus the
  separate data fee on a chain whose receipts carry one (a rollup such as Base). The EVM code reads no such
  member today; step 2 adds it. A remainder in a block whose only transaction of the address is an own send is
  booked to the fee of that send, so it starts no search and gives no row of its own.
- *What the rows add up to.* For each address, the rows of the platform coin sum to the change of its balance
  since the start of its history, not to the balance.
- *What C cannot show.* The sender of a transfer made inside a contract call, and anything before the start.
  The answer says where the history starts (section 3.8).

### 3.5 What a row holds

A row is stored without a view of who "I" am: the transaction hash, the block, the time, the sender, the
receiver, the amount and the fee. `spent_by_me`, `received_by_me` and `my_balance_change` are derived from
these for the whole wallet: "me" is every known address of the wallet, whatever the target of the request
(section 3.7), and they are derived again when a row names an address that became known later. An EVM transfer
has one sender and one receiver, so this needs no second read.

- A transfer of the platform coin: the row's identifier is the transaction hash, or for a transfer inside a call
  a hash of the transaction hash and the call's position.
- A token transfer: a hash of the transaction hash and the log's position. Two transfers of one transaction are
  two rows.
- A token transfer that an own address paid the fee for also gives a row in the platform coin's history, of the
  kind the TRON history uses for the fee of a token transfer (decision D5).
- A token transfer of value zero gives no row, in either history method.
- The fee and the time need the receipt and the block header, and a row keeps the bytes of its transaction as
  the rows of the legacy history do: at most three more requests per new transaction (the transaction, the
  receipt, the block header), the header once per block.

### 3.6 The pass, new blocks and reorganizations

Reading the logs at every pass would cost more than everything else the node asks of a platform (section 4). So
a pass first asks only whether anything changed. There are two paths, by the platform's configuration:

- **Without `multicall3_address` (the default today).** No platform of the default coins file sets this key, so
  this is the path a default installation runs. Every 5 minutes (decision D6) the writer reads the block number and
  the logs, and with source A the traces. With source C it also reads the platform coin's balance of each own
  address, one request per address.
- **With `multicall3_address`.** Every 60 seconds (decision D6) one grouped call reads the balance of the platform
  coin and of every enabled token for every own address, and the block number with them. It is the writer's own
  read: the platform's balance watch follows the activated address only. The two log reads, and with source A
  the two trace reads, run when a balance changed. They also run after a longest interval without a change
  (10 minutes), which finds a transfer in and a transfer out that left the balance as it was, and
  brings reorganizations to light.

A balance that another part of the node already read, such as the balance watch of a single-key login, may serve
as the trigger of a pass. It is never the data of a row, and the history never reads the cache of the order-time
reads for anything else.

A read of the logs covers the blocks from the last block that a log read covered up to the tip of the node that
answers it, which can be lower than the block number of the balance read. A row is stored as soon as its block
is seen. Each read starts a margin of blocks below the last block covered, and a stored row of that span that
the chain no longer has is removed. Below the margin a row is final. The margin is the one the log-window helper
already uses for its scans (12 blocks), unless the coin's required confirmations are higher.

### 3.7 The target

The request gets the member `target`, in the same tagged form for every coin family: `{"type":"iguana"}`,
`{"type":"account_id","account_id":N}`, and `{"type":"address_id","account_id":N,"chain":"External",
"address_id":M}`. The type and its rules come from the UTXO families (plan `hd-key-unification`, item H6; CRD
ch.05 §5.9B R35), which another lane builds at the same time. This plan does not set them a second time. As
decided there on 2027-01-02:

- under an HD login an absent target means the account of the activated address;
- `InvalidTarget` answers an explicit `iguana` target under an HD login, an account or address target under a
  single-key login, an account the wallet does not hold, and an address at or beyond the number the account
  knows;
- the target selects rows. It does not change the amounts of a row, which are those of the whole wallet
  (section 3.5);
- the answer echoes the target that was served, for an absent target under an HD login the account of the
  activated address.

What is particular to an EVM coin: an account has external addresses only, so an address target on the internal
chain names no known address and is answered with `InvalidTarget`. The account target covers the known addresses
of the account, as `account_balance` lists them.

### 3.8 Where the history starts

The walk back in time is bounded (decision D2). The sync state of the answer names the first block the history
covers for the coin, so a wallet can say "history since …". A walk that a node's lookback limit stops ends there
and says so in the same way.

The depth is the member `tx_history_days`: a number of days, or `"all"` for the whole chain. The platform's entry
in the coins file gives the default for its chain, 90 when it has none. The activation request can carry the same
member beside `tx_history`, and then it wins.

### 3.9 The store

The rows go into the coin's history store, the one the v2 method already reads for TRON, Solana, UTXO, QTUM and
Sia, and the target filter and the paging work in memory on the loaded list (decision D3). Under an HD login the
list is kept for the coin's wallet, not for the activated address, so that a login with another
`path_to_address` finds the same history. The UTXO lane makes the same change; both use one helper and one
naming rule, which that lane defines. Older lists of the legacy loops are not converted; the history is read
again (plan `hd-key-unification`, item H6: "rebuilt, not migrated"). A list that a legacy loop wrote is moved
aside under another name: it is not read again and not deleted. With the default depth, rows older than 90 days
are therefore no longer in the answers after the change, until a larger depth is set.

The legacy method reads the same list (decision D4). It answers what the v2 method answers for an absent target,
as decided for the UTXO families: under an HD login the rows of the activated address's account, with the
amounts of the whole wallet. That is more than the reference's legacy history covers, which is the activated
address only (CRD ch.05 §5.9B R35).

## 4. Cost in node requests

The figures are for one platform with all its tokens. W is the node's log window in blocks (1,000 by default,
`logs_block_range`).

What a single piece of work costs:

| Work | Requests |
|---|---|
| The block number and the log reads | 3; with source A 2 trace reads more |
| The grouped balance read (with `multicall3_address`) | 1 for every address and token, with the block number |
| The platform coin's balance without a grouped read (source C) | 1 per own address |
| A new transaction | at most 3 (transaction, receipt, block header) |
| Source C, one change | about the base-2 logarithm of the span in balance reads, 1 block read per changed block, 1 receipt per own send; at most 40 per pass |
| The walk back, tokens | 2 per window: the depth in blocks, divided by W, times 2 |
| The walk back, platform coin, source A | the same again |
| A new address, or a token enabled later | one walk back of the same depth again, shared by all that became known in one pass |

What the history adds per hour while nothing happens, with the decided intervals:

| Setup | Balance reads | Logs and block number | Per hour |
|---|---|---|---|
| Default (no `multicall3_address`), single key, source C | 12 | 36 | 48 |
| Default, HD login with 20 addresses, source C | 240 | 36 | 276 |
| Default, a node with `trace_filter` (source A), any number of addresses | none | 60 | 60 |
| With `multicall3_address`, any number of addresses, source C | 60 | 12 | 72 |
| With `multicall3_address`, source A | 60 | 24 | 84 |

What the table shows:

- For a single key the default path is the cheaper one, 48 against 72, because it looks every 5 minutes and the
  grouped path every minute. The grouped path at a 5-minute pass would cost 24. The price of the lower figure is
  that a new transfer is seen after up to 5 minutes instead of 1 (decision D6).
- For an HD login the default path grows with the addresses, 12 per address and hour, and the grouped path does
  not. A wallet with many addresses needs `multicall3_address`.
- For comparison: in a simulated hour on one platform with a token and maker orders, a node sent 72 requests at
  the default balance lifetime of 60 seconds (plan `evm-call-grouping-and-caching`, note of 2027-01-02). The
  block number and the log reads at every 60-second pass, 3 to 5 requests each time, would add 180 to 300 per
  hour, and the same note found that polling for logs costs more than a grouped balance read.

Examples for the walk back with W = 1,000, tokens only: 90 days of a chain with 12-second blocks are 648,000
blocks, about 1,300 requests. 90 days of a chain with 2-second blocks are about 3.9 million blocks, about 7,800
requests. The whole of a chain with 25 million blocks is 50,000 requests. A node that allows a window of 10,000
blocks divides each figure by ten.

Rules that hold for every step:

- every request of the writer carries the caller tag `history`, so `node_status` shows what the history costs;
- the history never feeds a swap or watcher read. Those stay single and fresh (plan
  `evm-call-grouping-and-caching`, rule 1);
- Multicall3 serves the balance reads (the trigger of a pass and source C). Logs, receipts and blocks cannot be
  grouped by it;
- the walk back yields to swaps: it keeps to a rate limit and lowers its rate while a swap of the platform is
  running. It does not stop, so that a maker with a swap running at all times still gets its history.

## 5. Steps

| Step | What | Depends on |
|---|---|---|
| 0 | Measure on the nodes of the coins file which serve `trace_filter`, the log window and lookback each allows, and whether a filter with several contracts and several addresses is taken. **Done on 2027-01-02 for six chains; section 8 has the figures** | none |
| 1 | CRD text (a new section of ch.35, written on the clean side) for sections 3.1 to 3.6, 3.8 and 3.9. Code: the writer for token transfers from logs with the pass of section 3.6 and the rules of section 4, the log-window helper's filter on indexed members with its own window state, the store, the v2 method for a single-key login, history on for tokens of the v2 activation route. The platform coin has no history yet after this step | the Spec Reader round of decision D4 |
| 2 | The platform coin: source A where a node serves it; sources C and D elsewhere, with the data fee of a rollup's receipt; the fee row for a token transfer | step 1 |
| 3 | The `target` for an HD login: every known address in the writer, and the row filter by account and by address in the answer | the UTXO lane's `target` type and its naming rule for the store |
| 4 | Optional, with its own decision: source B, an explorer's account listing, per chain | its own decision |
| 5 | Lab rows on a test network and on one main network with public nodes; rows in `RELOADED_VS_GLEEC.md` and `docs/GLEEC_COMPATIBILITY.md`; the API reference | steps 1 to 3 |

Each code step is one PR with its CRD note, built by the coder from a brief, and reviewed before it merges.

Tests, with each step: unit tests against a mocked node for the walk, the window shrinking, a node without
`trace_filter`, a pass with and without a balance change, a platform without Multicall3, a reorganization inside the
margin, a new address and a new token joining, the row identifiers, the fee row, each target and each refused
target, the amounts after a new address became known, paging, and that a failed history read leaves the swap reads'
node state as it was; the existing Geth container for logs end to end. For source C: a change found by halving the
span, a span past the node's depth and a pass past its bound each ending in the row without a transaction, the state
kept over a restart, an own send whose receipt carries a data fee, a remainder booked to the only own send of a
block, and the sum of the rows against the change of the balance. Assert messages are fixed texts. The browser build
is checked to compile and to answer as before.

## 6. Decisions

Decided on 2027-01-02:

- **D1. The source for the platform coin.** `trace_filter` where a node serves it, else the balance change with
  the block search and the node's own sends (sources A, C and D of section 3.4). It needs no second service and
  no key, and works with every node of the coins file. An explorer listing (source B) is a later step with its
  own decision. Not chosen: `trace_filter` only, which leaves the platform coin without v2 history on most
  public nodes; an explorer listing first, which needs a service and a key per chain.
- **D2. How far back the history goes.** 90 days by default, with a setting of the coin for another depth or for
  the whole chain. Not chosen: the whole chain always (section 4 has the cost); from the activation on only.
- **D3. The store.** The coin's history store with the filter and paging in memory, as for the other families:
  one path for every family, shared with the UTXO target work. Not chosen: the SQL history store with its
  address index, as Tendermint. It is worth another look only if lists grow past what memory paging serves well.
- **D4. The legacy loops.** The new writer replaces them, and the legacy `my_tx_history` reads the new rows. Row
  identifiers change, and a token transfer becomes one row per transfer instead of one per transaction. Under an
  HD login the legacy method answers the rows of the activated address's account with the amounts of the whole
  wallet (section 3.9). A Spec Reader round on the reference's legacy EVM history comes before step 1, so that
  each visible difference is known and listed. Not chosen: the legacy loops kept beside the new writer, with two
  writers and twice the requests when both are used.
- **D5. A fee row in the platform coin for a token transfer.** Yes, as TRON, built with the platform coin's
  history in step 2.
- **D6. How often the writer looks.** Every 60 seconds with `multicall3_address` and every 5 minutes without it
  (section 4 has the figures). A wallet that turns the history on wants a new transfer soon, and the history is
  off unless `tx_history` asks for it. Not chosen: every 5 minutes on both paths; a setting of the coin.
  What the interval means for source C: a pass spans the blocks of its interval, and source C can resolve a span
  only as deep as the node answers a balance at an older block (section 8: 100 blocks on 30 of 31 endpoints,
  1,000 blocks on 21). A 5-minute pass is 25 blocks at 12-second blocks and 150 at 2-second blocks. On a chain
  with sub-second blocks it is more than 1,000, so there source C on the default path ends mostly in the row
  without a transaction, and a shorter interval for such a chain costs more balance reads.
- The reference serves no EVM coin through the v2 history method (CRD ch.05 §5.9B R35), so every rule of this
  plan is this project's own and is marked so in the CRD, in `RELOADED_VS_GLEEC.md` and in
  `docs/GLEEC_COMPATIBILITY.md`.
- The `target` has one form and one meaning for every coin family (section 3.7).
- For step 1: a token transfer of value zero gives no row; a row keeps the bytes of its transaction
  (section 3.5); a list of a legacy loop is moved aside, not deleted (section 3.9); the depth is set in the
  coins file and can be overridden in the activation request (section 3.8).

## 7. Risks

- **Public nodes and logs.** Some nodes allow only a short window or only recent blocks (section 8). The walk back
  then takes long, has to move to another node, or stops early. Section 3.8 makes the answer say where the
  history starts.
- **The platform coin without traces.** Source C cannot name the sender of a transfer made inside a contract
  call, it has no history before its start, and on a chain with short blocks or after a long stop it more often
  ends in the row without a transaction. That row keeps the sums right; it does not replace the missing detail.
- **A token whose balance changes without a transfer.** Some tokens change every holder's balance without a
  `Transfer` event. Such a token would trigger the log reads at every pass. Rule: after three triggered reads in
  a row that found no transfer of a token, that token's balance stops triggering, until a read at the longest
  interval finds a transfer of it again.
- **What a node learns.** One filter or one grouped call shows a node all addresses of the wallet together,
  where the legacy history showed it one. Source B would show them to a second service.
- **Request load.** A walk back on several platforms at once can use up the allowance of a public node that
  swaps also need. The rate limit and the lower rate during a swap (section 4) address this.
- **A change the balance does not show.** With source C, a transfer in and a transfer out of the platform coin
  that leave the balance as it was between two passes are not found. Sources A and B find them.
- **A large wallet.** Many addresses in one filter can pass a node's limit on a filter, and the grouped balance
  read grows with the addresses times the tokens. The writer then splits either one over several requests, which
  multiplies them.
- **Two lanes, one request member.** The `target` is added by the UTXO lane; this plan's step 3 builds on it. If
  that lane's order changes, step 3 adds the member itself in the decided form.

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

A second run on the same endpoints asked for the balance of one address at older blocks:

| Block | Answered |
|---|---|
| 10 below the tip | 31 of 31 |
| 100 below the tip | 30 of 31 |
| 1,000 below the tip | 21 of 31; on AVAX 1 of 5 |
| 100,000 below the tip | 12 of 31; none on AVAX and Arbitrum |

No platform of the default coins file sets `multicall3_address`.

What follows for the plan:

- Source A is the exception on public nodes, so sources C and D carry the platform coin for most users under
  decision D1.
- Source C can halve a span of about 100 blocks on nearly every endpoint, and a longer one only on some; the
  writer learns the depth per node, as it learns the log window.
- The path without a grouped balance read is the default, so section 4 gives its cost first.
- Token history from logs works on every platform measured, with the filter form of section 3.3.
- The walk back depends on which node answers: on each platform only some endpoints serve older blocks. The
  history's own window state has to remember per node how far back it answers, and the walk has to prefer those
  nodes.
