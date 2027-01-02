# Plan: fewer EVM node calls (grouping, caching and change signals)

**Status:** in progress — **Last reviewed:** 2027-01-02

**CRD:** none yet. The work will bind its behavior in ch.35 (EVM node capability), ch.57
(EVM fee inputs) and ch.64 (node health) as dated status notes. The swap-critical reads it
must leave alone are the agreed reads of ch.51 §51.6G R100 and the EVM swap paths of ch.17.
Reloaded-original, clean side.

> **Context:** written on 2026-12-23. A market-making user reported about 42,000 EVM node
> calls in about two hours, which comes to roughly 10–15 million calls a month. At the
> large providers' public prices that costs about $50–190 a month. A lab run of a bot loop
> against the current `dev` was then measured (below). This plan covers the work only. The
> code comes after the 0.6.0 release.

## Goal

Cut the number of EVM JSON-RPC calls a busy market-making node sends in steady state by
**at least 80 %**, measured on the bot loop described under *Current state*. Do this
without changing any swap protocol, wire format or netid `8762`/`6133` behavior, and without
weakening any read a swap decision depends on.

Hard rules that hold in every stage:

1. **Swap-critical reads are never served from a cache.** That covers:
   - the agreed reads (ch.51 R100) and everything under them;
   - payment state, spend and refund searches, and confirmation waits;
   - the nonce;
   - the allowance and fee readings taken right before a broadcast;
   - the balance checks at swap start.

   Only the paths listed under *What may be cached* use the new caches. The split must
   come from the types, not from a convention (see *Design*, item 1). Kept data may
   still point a swap read to where to look first, under the conditions of *Hints in
   swap reads*. It never stands in for the read's answer.
2. **A signal never decides anything.** A change signal (a new block, a log, a feed
   message) only makes the node read again from a trusted node through the normal path.
   A missed or forged signal can delay noticing a change by at most the fallback
   maximum age. It cannot make the node believe something false.
3. **Everything works behind an outbound SOCKS5 proxy**, the planned node-wide Tor/Arti
   mode, where names are resolved by the proxy, nothing falls back to a direct connection,
   and proxy credentials isolate streams. That means TCP only: no UDP, so no devp2p or
   discv4/discv5 discovery and no QUIC. HTTP polling stays the fallback for every signal
   source.

## Current state

### Measured load

A lab run on `dev` at f569b58b1 used BNB and five BEP-20 tokens, five nodes and 20 maker
orders. A 30 s loop ran for 60 minutes; each pass called `my_balance` ×6, `orderbook` ×3,
`update_maker_order` ×20 and `trade_preimage` ×2.

| Measure | Value |
|---|---|
| Calls | 2,023 in 60 min = 33.7 per minute (about 16.9 per 30 s pass) |
| `eth_call` | 20.1 per minute |
| `eth_getBalance` | 12.0 per minute |
| Log family (`eth_getLogs`, filters) | 0.6 % of calls |
| Background (no client request) | 12.7 %; `eth_blockNumber` 40 calls, all on one node |
| Share sent to one node | 96 % |
| Attributed to the `my_balance` passes | about 8.2 `eth_call` + 3.8 `eth_getBalance` per pass |
| `orderbook`, `update_maker_order`, `trade_preimage` | 0.5 calls or fewer per client request |

The user's report had a different mix: `eth_call` 46 %, `eth_getBalance` 25 % and
`eth_feeHistory` 23 %. Their bot also asks fee and trade-preview questions, which the lab
loop asked only twice a pass.

### Where the calls come from (code read at 237aacadb)

There is **no timed poller for EVM balances, tips or fees**. Steady-state traffic comes from
client requests and two background loops.

- **A balance read** is one call: `eth_getBalance` for the platform coin, or an `eth_call`
  of `balanceOf` for a token. Nothing caches it.
- **A token's swap-side balance check costs three reads**:
  - its `balanceOf`;
  - an `allowance` `eth_call` on the swap contract, because the token's sender-fee path
    reads the allowance on every call;
  - an `eth_getBalance` of the platform coin, because the fee is paid in BNB.

  Nothing shares the platform read across tokens or orders. This applies to the balance
  checks of `setprice`/`trade_preimage`, to `update_maker_order` with `max` or
  `volume_delta`, and to the maximum-volume calculation.
- **The maker balance watch** runs one task per base coin with maker orders. Every 30 s it
  reads that coin's balance. When the balance changed, it runs the maximum-volume
  calculation once per coin, which is the three-read pattern above.
- **The capability probe** (ch.35) sends a handful of requests per platform node per hour.
  **The readiness probe before pauses** (ch.51 R100) sends an occasional `eth_blockNumber`.
  Both are small; together with the probe they are most of the 12.7 % background.
- **Fees**: a legacy gas price read inside a request goes through the request fee scope.
  That scope caches across requests per platform with an adaptive lifetime (ch.57). Not
  cached:
  - the EIP-1559 estimate;
  - the "fresh" estimate used before every gas estimate;
  - fee reads made outside a request scope.

  Each legacy fee reading sends `eth_gasPrice` and `eth_feeHistory` together, which
  explains a large `eth_feeHistory` share for any client that asks for fee previews often.
- **A price-only `update_maker_order` sends nothing**, and `orderbook` sends nothing. This
  agrees with the measured 0.5 calls or fewer per request.
- **Possible hot spot (from the code, not measured):** the order loop reconciles own maker
  orders missing from the local orderbook. It reads balances and fees about every 0.8 s
  for as long as an order stays missing, outside any fee scope.
- **No grouping exists**:
  - no Multicall;
  - no JSON-RPC batch sender (the transport can carry a batch, but nothing builds one);
  - no WebSocket transport (`ws://` and `wss://` node URLs are refused at activation);
  - no `eth_subscribe`.

**Open in the attribution.** By the code paths above, six `my_balance` calls cost 5
`eth_call` + 1 `eth_getBalance`, not the 8.2 + 3.8 attributed to them. The excess per pass
is about 3.2 `eth_call` and 2.8 `eth_getBalance`, and it is unexplained.

- The balance watch and the balance-changed recalculation cannot explain it alone. The
  recalculation sends two `eth_call` for each `eth_getBalance`, and the watch adds at most
  one `eth_getBalance` per 30 s.
- So some source that reads only `eth_getBalance` also takes part. One candidate from the
  code, not measured, is the platform-balance read in the token balance checks.
- It is also not recorded whether the measured "background" share counts the balance
  watch or the per-pass attribution does.

Stage 0 decides with counters by caller.

## Design

Stage 0 measures. Stage 1 is the main work: caching and grouping with changes noticed from
signals, plus a fallback maximum age. Stage 2 (a local index) is assessed and not
recommended. The alternatives that replace or supplement the provider follow at the end.

### Stage 0 — counters by method and caller

- Count every outgoing EVM request by platform, node, method and **caller tag**, where a
  tag is a short static name set where the read starts (`my_balance`, `balance_watch`,
  `max_maker_vol`, `trade_preimage`, `fee`, `probe`, `readiness`, `swap`). Show the
  counters in `node_status`, or as a periodic INFO line (decision D7).
- Turn the bot loop above into a repeatable test: a mock transport counting calls in
  process, plus the lab run on a real chain. Its result is the baseline for the 80 % target.

> **Progress (2026-12-26).** Stage 0 is built in PR #727, bound in CRD ch.35 (status note of 2026-12-26 after
> T35.67, test rows T35.68 and T35.69) and ch.64 (status note of 2026-12-26). Decision D7 was taken as both: the
> counts are in `node_status`, and one INFO line per platform sums up each hour in which requests were sent. The
> caller words are those of the ch.35 note, not the draft list above; work spawned as a task of its own counts as
> `other` unless it is tagged. The bot-loop test is T35.69, a node on a local geth chain run in the CI job
> `evm-geth-tests`, which prints the counts as the baseline. Per pass of that loop, `my_balance` sends one request
> per coin (`eth_getBalance` for the platform, `eth_call` for the token), `trade_preimage` three, and `orderbook` and
> a price-only `update_maker_order` none. Stage 1 is next.

### Stage 1 — caching and grouping, with changes noticed from signals

**1. Two kinds of read in the types.** Reads that may be cached go through a new
`CachedReads` handle per platform. Everything else reads fresh.

Today the order-time checks and the swap-start checks share their functions:

- `check_balance_for_maker_swap` serves `setprice` and `update_maker_order`, and also the
  maker swap start.
- `check_balance_for_taker_swap` serves `buy`/`sell`, and also the taker swap start.
- Under both sit the same coin methods: `my_balance`, `base_coin_balance` and
  `get_sender_trade_fee` with its allowance read.

So the split cannot stay at the primitives. The shared checks must take the way they read
as an input: a reads handle passed down, either fresh or cached, with the swap-start
callers always passing fresh. Two separate entry points per check would also work.

A test lists the swap-critical entry points and asserts that none of them reaches
`CachedReads`. A later edit that routes one through the cache then fails a test, not a
review. The list includes:

- the maker and taker v1 swap-start balance checks;
- the v2 `StartSwap` fee and balance reads of the maker and taker state machines;
- the agreed reads and the other paths named under hard rule 1.

The order-placement check of `buy`/`sell` is open (decision D9). The taker check runs
right before matching, so a cached answer saves little there.

**2. Balance cache, invalidated by events, with a fallback maximum age.** This is the core
of stage 1.

- Key: platform, own address, and asset (native, or token contract).
- Value: amount, time read, and the tip it was read at when known.
- An entry is dropped:
  - **on own sends**: any transaction this node broadcasts from the address drops every
    entry of that address on that platform. A token send also spends native gas. Swap steps
    are sends, so they are covered;
  - **on a change signal** (item 7): a log naming the address, or a new block when the
    signal source can say nothing finer;
  - **at the maximum age**, so a missed signal is noticed late, never not at all. The
    default and the per-coin key are decision D1.
- Served to:
  - `my_balance`;
  - the balance watch;
  - the maximum-volume calculation;
  - the balance checks of `setprice`, `update_maker_order` and `trade_preimage`;
  - `max_maker_vol` and `max_taker_vol`.

  Not served to the swap-start balance checks, which stay fresh (hard rule 1). The
  `buy`/`sell` order-placement check waits on decision D9.
- A swap still starts only after its own fresh check, so a cached balance can at worst
  let an order be placed with a volume the swap start then refuses. That is the same
  outcome as a balance spent between placing and matching today.
- `my_balance` gains an optional `fresh: true` parameter that skips the cache (decision D8).

**3. Allowance cache.** An allowance changes only through an own `approve` or through the
swap contract spending it during an own payment. Both are own sends, which drop the entry.
It gets a long maximum age (minutes). The allowance read right before a payment
broadcast stays uncached.

**4. Shared platform balance.** The platform-coin balance that every token check reads
for gas comes from the same balance cache, so it is read once per platform, not once per
token per order.

**5. Fee cache across all ordinary callers.**

- Extend the existing per-platform fee cache (ch.57) to the EIP-1559 estimate and to
  ordinary reads outside a request scope. One reading serves every coin and token of the
  platform.
- The readings at swap start and before a broadcast stay fresh, as do the paths that
  already discard a reading after a fee-cap rejection.
- Bound the order loop's reconciliation reads (item 9).

**6. Single-flight.** Identical concurrent cache misses (same key) share one request in
flight instead of sending one each.

**7. Change signals: the indicator model.** An untrusted signal source tells the node that
something *may* have changed. The node then reads from its trusted nodes through the
normal path. A slow reconciliation poll (the maximum age) covers anything the signal
missed. Signal sources, in the order to build them:

- **a. A tip tracker per platform.** One task notes the tip from `eth_blockNumber` answers
  the node already gets, and polls at a low rate only when nothing else is reading.
  It feeds block-based invalidation and gives ordinary callers a shared "current block".
  Swap callers keep reading their own tip. On fast chains (BSC, Arbitrum, Base) a cache
  keyed purely by block number would expire almost at once, so the tip only marks entries
  "possibly stale". It never forces a read per block.
- **b. HTTP log filter for tokens.** `eth_newFilter` on the `Transfer` topic with the own
  address as the indexed recipient (and a second filter for the sender), then
  `eth_getFilterChanges` at a low rate. One call per poll covers every token of the
  platform. The capability probe already exercises the filter route.
  - Risks: filters live on one backend and expire after a few minutes idle; behind a load
    balancer the filter can vanish. On a "filter not found" answer, create it again and
    read the gap with `eth_getLogs` from the last seen block.
  - Native-coin receipts emit no log. They are seen through own-send invalidation and the
    maximum age, or through item c.
- **c. WebSocket `eth_subscribe`.**
  - What it needs:
    - a WebSocket transport, which does not exist yet;
    - `newHeads`, plus `logs` filtered to the `Transfer` topic with the own address;
    - reconnect with back-off, resubscribe, and **fill the gap** from the last seen block
      over HTTP (`eth_getLogs` over a bounded window; native balances by a fresh read).
  - Over SOCKS5, WebSocket is plain TCP+TLS and works, but circuits drop, so
    reconnecting is normal operation, not an error path. On reorgs, logs come again with
    `removed: true`; with this model that simply triggers another read.
  - Some providers close idle sockets after about an hour (reported for one provider).
    A node that falls behind may be cut off by the server (geth closes at a buffer of
    10,000 notifications).
- **d. Chain-specific sources** are compared below, and none is recommended for stage 1.

**What a block scan would catch.** A source that delivers whole blocks with their
transactions (the Arbitrum feed, gossip) allows a calldata scan. That scan catches:

- own transactions;
- plain native transfers to the address;
- swap-contract calls that name the address.

It misses token transfers made through other contracts (routers, aggregators, batch
senders) and native value sent by internal calls. For tokens, a log filter catches every
`Transfer` regardless of the caller, so logs are the better signal and a block scan adds
little.

**8. Grouping.**

- **Multicall3 `aggregate3`.** One `eth_call` carries `getEthBalance` plus `balanceOf` and
  `allowance` for each token of the platform, with `allowFailure = true`.
  - Providers bill one `eth_call` flat however many inner calls it carries, so this cuts
    billed units, not only round trips.
  - Each platform checks the canonical address `0xcA11bde05977b3631167028862bE2a173976CA11`
    with `eth_getCode` once per session. The contract was present with identical bytecode
    on Ethereum, BSC, Polygon, Arbitrum One, Base, Optimism and Avalanche C-Chain when
    checked on 2026-12-23.
  - A coin's config may give another address or switch it off (decision D2).
  - Any failure, or a missing contract, falls back to single calls. The answer comes from
    the same node a single call would have used, so trust is unchanged.
  - Grouping points are explicit, not timer windows: the balance watch reads all watched
    assets of a platform in one call, and a cache miss for one token fills the whole
    platform group.
  - Multicall3 is MIT-licensed. Its deployer key is publicly reported as compromised.
    Existing deployments are unaffected, but a new chain needs its bytecode checked, not
    only its presence.
- **JSON-RPC batch** saves round trips only. Every provider checked bills each inner call
  (one adds one unit per batch), and public endpoints cap batch size (10 on one, 100 on
  another) or count each item against a per-second limit. Not in stage 1 (decision D3).

**9. Block-driven order loops.**

- Replace the per-base-coin 30 s balance watch with one watch per platform. It reads every
  watched asset in one grouped call, either when a signal says something changed or when
  the maximum age ends.
- Bound the order loop's reconciliation of missing own orders: once per coin per
  maximum-age window, inside a fee scope.

> **Progress (2026-12-27).** Items 1 to 6 and the order loop's part of item 9 are built in PR #750, bound in CRD
> ch.35 (status note of 2026-12-27 after T35.69, test rows T35.70 to T35.75) and ch.57 (status note of 2026-12-27
> after R57.2.7, test rows T16 and T17). The two kinds of read are a read mode that the shared checks take; a swap
> start reads fresh whatever mode it is given, and `buy`/`sell` read fresh (decision D9). The cache is one map per
> platform, kept in memory by the node, keyed by the own address and the asset, and for an allowance also by the
> spender. An entry lives up to `balance_cache_secs` seconds, 0 to 3600 in the coins file, 60 if absent (decision D1),
> for balances and allowances alike. Every own broadcast of the platform drops all its entries, also one that fails,
> and a read in flight across a drop does not store its answer; for a settle time after a broadcast nothing is
> stored. `my_balance` takes `fresh` (decision D8);
> `get_token_allowance` reads fresh by default and takes `cached: true`. Concurrent misses of one entry share one
> request. `get_trade_fee` and `get_eth_estimated_fee_per_gas` take their fee readings through a request scope, the
> EIP-1559 estimate only on the path of that request; each pass of the order loop's re-check reads its fees in one
> scope and its balances through the cache, so twenty passes within one lifetime read each input once. The loop keeps
> its pace; no time bound was added. The change signals (item 7), Multicall (item 8) and the balance watch of a whole
> platform with one grouped call (the rest of item 9) are not built; the last moves to the Multicall step.
>
> **Progress (maintainer decision of 2026-12-31).** One hour of a BNB maker's counts showed that the order loop's
> re-check, reading in every pass, still sent one gas-price resolution, one fee history and one `approve` estimate per
> pass. The bound of the second bullet is now built, with a window of 15 s rather than the balance lifetime: an own
> order that stays missing is read once per 15 s, and at once when it has just gone missing. The bot's refresh pass
> runs in one fee scope. Fee lifetimes from `avg_blocktime` start at 15 s or more. An order-time gas-price resolution
> leaves out the fee history on a legacy-only chain or one without a base fee, and the order-time `approve` estimate
> is cached like an allowance, as is the gas estimate of the DEX-fee send in a taker quote. A gas price within a band
> of 2 % (at least 0.001 gwei) of the last one counts as unchanged for its lifetime, and requests that miss one
> cached reading at the same time share one fetch. CRD ch.35 (status note of 2026-12-31 after T35.75, rows T35.76
> to T35.78), ch.38 (after R38.6.6k) and ch.57 (after R57.2.1 and after R57.5.3b, rows T18 and T19). The
> per-platform balance watch of the first bullet is still not built.
>
> **Progress (maintainer decision of 2027-01-01).** Item 8 and the rest of item 9 are built in one pull request,
> bound in CRD ch.35 (status note of 2027-01-01 after T35.78, rows T35.79 to T35.89) and ch.64 (status note of
> 2027-01-01). Multicall3 is opt-in: the platform coin's entry names the contract in `multicall3_address`,
> with no built-in default; a token uses its platform's key, and a value that is not an address fails the
> activation. The node checks only that code is at the address, once per session, not the bytecode, so the Risks
> bullet on Multicall3 below is answered by the operator guidance in `docs/NETWORK_CONFIG.md` rather than by a check.
> A cached read that misses fills the platform's group in one `aggregate3` call; every failure reads the entries
> asked for one by one, a failed inner call only its own entry. The EVM coins of one platform with maker orders share
> one balance watch. The tip tracker and the HTTP log filter (7a, 7b) are left for a later change: with Multicall3 a
> refresh of the platform is one grouped read, so a signal saves little, and the native balance, which emits no log,
> sets the refresh in any case. JSON-RPC batching stays out and the WebSocket source (7c) is not built.
> The same pull request lets the balance lifetime be set in blocks, `balance_cache_blocks` of a coin entry (60 to
> 900 s), and for the whole node, `evm_balance_cache_secs` and `evm_balance_cache_blocks` of `MM2.json`, and lets
> `my_balance` with `fresh: true` read the whole group and wake the platform's balance watch when a balance changed
> (CRD ch.35, same note, items 8 and 9, rows T35.90 and T35.91).
> The same pull request lets the two order-time gas estimates, the `approve` of a sender fee and the taker-fee send,
> live 600 s in the cache and, under the legacy policy, take the shared gas price instead of one fetched for them (CRD
> ch.56, status note of 2027-01-01 after R6; ch.57, status note of 2027-01-01 after the note of 2026-12-31 after
> R57.5.3b).
>
> **Parked (maintainer decision of 2027-01-02).** The change signals of items 7a and 7b were built on top of the
> Multicall3 step and measured in a simulated hour on one platform with a token and maker orders. They are parked,
> not merged, because they cost more requests than they save:
>
> | Setup | Requests per hour | One token change, seen after | One native change, seen after |
> |---|---|---|---|
> | Lifetime 60 s (the default), no signals | 72 | 58 s | 28 s |
> | Lifetime 300 s, no signals | 24 | 178 s | 16 s |
> | Lifetime 300 s, signals with a stable HTTP log filter | 92 | 90 s | 192 s |
> | Lifetime 300 s, signals in the other measured setups | 113 to 139 | 90 s | 16 to 192 s |
>
> The other setups are: no Multicall3 address, a node that refuses filters, a full filter pool, a filter lost at every
> poll, and `eth_getLogs` only. The two right-hand columns each show one measured change. How soon it is seen depends on
> where it falls between two reads, so the order of these figures between rows says little. With Multicall3, a refresh
> of the whole platform is one grouped call, so at a 300 s lifetime the node sends about 24 requests an hour. Polling
> for logs at the shortest interval, 120 s, with two reads per poll, costs about 60 requests an hour on its own, before
> the refreshes it triggers. The default 60 s lifetime without signals is cheaper than every setup with signals.
>
> Signals can pay off only where the platform has no Multicall3 address: the same hour without an address sends 302
> requests at the 60 s default, against 139 with signals at 300 s. An hour without an address at 300 s and without
> signals was not measured.
>
> The way forward is a WebSocket subscription (item 7c), which delivers changes without polling and so has no
> polling cost. The parked build keeps the order of signal sources, with the fallback from one source to the next,
> in a small crate of its own that depends on no coin code. A WebSocket source can be added there as one more
> source and reuse the EVM parts of the parked build. The build is kept, unmerged, for that work.

### Expected effect on the measured loop

Rough estimate, to be replaced by stage 0 counters:

| Stage | Calls per 30 s pass | Share of baseline |
|---|---|---|
| Baseline | ~16.9 | 100 % |
| Background (probes, readiness) | ~2.1 | unchanged |
| Balance cache, 60 s maximum age + one grouped call per platform per window | ~0.5 | |
| Fee cache across callers (from `trade_preimage` ×2) | ≤ 0.5 | |
| **Total** | **≈ 3** | **≈ 18 % (about 82 % fewer)** |

With a working signal source, the maximum age can grow (for example to 5 minutes) without
delaying deposits, and the total falls toward the background floor. Without a signal source
and with a 30 s maximum age, the estimate is about 79 % fewer (≈ 3.6 per pass), so the 80 % target assumes
either a signal or a maximum age above the bot's loop period.

### Stage 2 — local 30-day index of own addresses and swap contracts

**Not recommended.** On the measured loop the log family is 0.6 % of calls, so an index
could save at most that share in steady state. In swaps, the spend and refund searches are
swap-critical and must read the chain anyway. An index could only make them start from a
hint, not skip them. The cost includes:

- a backfill of 30 days of logs per platform (hundreds of thousands to millions of blocks
  on the fast chains);
- storage;
- reorg handling;
- another kind of state to keep correct.

Keep the item recorded here. Revisit it only if stage 0 shows the log family above a few
percent, or if another reason appears, such as fast history for wallets (decision D6).

### Hints in swap reads

A swap decision never comes from a cache read. Where kept data can say where on the chain
an answer lies, the read may aim there first instead of searching blindly. Three conditions
hold for every hint:

- **(a)** A hint only chooses where to look first.
- **(b)** A miss falls back to the full search used today.
- **(c)** "Not spent" or "not found" is never concluded from a hint alone.

**The model already exists on the agreed path.**

- The agreed spend read first reads the payment state at the node's own tip.
- "Sent" or "uninitialized" answers "not spent" with no log request, so the conclusion
  comes from contract state, not from logs.
- Any other state is followed by a scan for the one named event over `[floor, tip]`.
  `floor` is the swap start block, raised to the payment's receipt block minus a reorg
  margin when that block is known.
- A scan that finds nothing is an error, not "not spent".
- The receipt blocks and scanned ranges are kept in memory only (capped, per coin), so a
  restart starts again from the swap start block.

No v1 or v2 swap-contract event has an indexed swap id. A log filter therefore cannot
narrow by swap, and hints have to narrow by block or by transaction hash.

The candidates, checked against the code at 4ccbc0128:

| | Candidate | Today | Safety under (a)–(c) | Assessment |
|---|---|---|---|---|
| A | Persist the block where the payment was first seen sent, and use it as the lower bound of later spend searches | Only the in-memory receipt block. Searches start at the persisted swap start block. | Lower bound only, minus the reorg margin. On the agreed path "not spent" still comes from the state read, and a miss falls back to the start block. | **Small gain:** the swap start block is close to the payment block, and the bulk of a search lies between the payment and the tip. Not safe on the non-agreed path, which today concludes "not spent" from logs alone. A higher floor there would narrow that conclusion. Only together with E (decision D10). |
| B | Bisect the historical payment state over the block range, then read logs of one block | Reads at any block exist, but are used only at the tip or the confirmed block. A state read reports a pruned-state error as an opaque string. | A miss or a pruned-state error falls back to the scan. | **Not planned.** It needs archive state, a new error class for pruned state and an archive flag per node. It costs about log2(range) `eth_call` per node, times the agreeing nodes, against one windowed log read. The log family is 0.6 % of measured calls. |
| C | After a failed send, read the kept transaction's receipt before scanning for the own payment | The own-payment search runs only when the swap record holds no payment transaction. A successful send records it, so then no search runs. A plain restart has no hash to read, because for EVM the hash is not saved before broadcast. The only case with a hash is the check after a failed send, which keeps the signed transaction. There, state "absent" already reads the kept transaction's fate by hash. State "present" (the send went through after all) runs a forward `PaymentSent` scan from the swap start block. | Positive evidence needs all of: receipt status success; a `PaymentSent` log emitted by the swap contract address with the swap id; and the same agreement policy as the failed-send fate (two nodes at their own tips, or the trusted node). A receipt from one node alone does not adopt the payment. A missing receipt stays undetermined, as today. Any miss falls back to the scan. | **Small gain; build only because it is cheap (decision D11).** It covers one narrow case: a failed send that went through after all. The plain restart path gains nothing unless the hash is saved before broadcast, which is a separate question outside this plan. |
| D | Read a spend's receipt directly when another party delivered its hash | No message carries an EVM spend hash: v1 and v2 swap messages carry none, EVM has no watchers, and received helper transactions are only rebroadcast. | The hash is untrusted: check the receipt, the event and the id. A mismatch falls back to the scan. Never used for "not spent". | **Not planned.** It needs a new swap message on both sides, and older peers do not send it. Recorded only. |
| E | State first on the non-agreed spend paths (own-daemon and not-adopted policies, TRON family) | These paths scan spend and refund logs and conclude "not spent" from logs alone. The payment state is not read, or read only for a WARN. | The conclusion moves from logs to contract state, as on the agreed path. A scan, when state says spent or refunded, looks for the one named event. | **Optional (decision D12).** It changes how those modes conclude "not spent", so it is a correctness choice as much as a saving. It may belong in the swap chain-reading plans instead. Low priority: those paths are less used. |

Each candidate that goes ahead gets a test where the hint is wrong or stale and the read
still reaches the correct result:

- **A:** a floor above the real spend block.
- **C:** each of these must fall back to the scan:
  - a kept transaction whose receipt is missing;
  - one replaced by another transaction with the same nonce;
  - a receipt whose status is failed (reverted);
  - a receipt whose `PaymentSent` log comes from another contract.

### Chain-specific signal sources (assessed, not planned)

| Source | ETH L1 | BSC | Polygon PoS | Arbitrum One | Base | Behind SOCKS5 / Tor | Licence fit (GPL-2.0-only tree) | Assessment |
|---|---|---|---|---|---|---|---|---|
| Provider WebSocket `eth_subscribe` | yes | yes | yes | yes (no official public WS) | yes (no official public WS) | yes (TCP) | alloy, MIT OR Apache-2.0: fine | **Planned** (item 7c) |
| HTTP log filter | yes | yes | yes | yes | yes | yes | no new code needed | **Planned** (item 7b) |
| Arbitrum sequencer feed (`wss://arb1-feed.arbitrum.io/feed`) | n/a | n/a | n/a | yes, whole blocks | n/a | yes (TCP); Tor not checked | Reference reader is BUSL-1.1 (not usable); a third-party Rust reader shows inconsistent licence metadata | Later at most. The feed's operator advises relays, not direct fleets, and only a block scan is possible (sees no token logs) |
| OP Stack unsafe-block gossip | n/a | n/a | n/a | n/a | yes | static peers only: discovery is discv5 over UDP | rust-libp2p MIT: fine; discv5 crate Apache-2.0 only: **not** compatible | Not planned. Static peers may drop a gossip-only peer (not checked) |
| Beacon block gossip | yes, until the payload moves to its own topic (Gloas/ePBS) | n/a | n/a | n/a | n/a | static TCP peers only: discovery is UDP, QUIC preferred | as above; Lighthouse Apache-2.0 only | Not planned. Heavy, and its format changes with Glamsterdam |
| devp2p `NewBlock` | no (removed after the Merge) | yes | yes | n/a | n/a | static enodes only: discovery is UDP | reth network crates MIT OR Apache-2.0: fine; bsc/bor code LGPL/GPL-3: not usable | Not planned. Gossip-only peers are likely dropped |

Effort and bandwidth of the P2P sources are high: a libp2p or RLPx stack, peer management,
full-block bandwidth, and fork-specific formats. All of that buys a signal the provider
WebSocket already gives through the same proxy.

## Alternatives to cutting calls

| Alternative | Cost | Trust | Effort | Per chain |
|---|---|---|---|---|
| **a. Light clients** | still needs a provider | better: verifies answers | high | **Helios** (MIT, HTTP only, works through SOCKS5): Ethereum and OP Stack chains including Base. It needs an `eth_getProof`-capable provider, so it *adds* calls. Base mode depends on an HTTP server run by the Helios team. **Portal network**: UDP (discv5), main client unmaintained, spec preliminary. **LES**: removed from geth in 2023. BSC, Polygon, Arbitrum: no usable light client found. A trust improvement, not a cost cut. |
| **b. The operator's own full node** as the trusted node | hardware and bandwidth; terabyte-scale storage for Ethereum and BSC | best | low for the code (it is a node URL today) | Any chain. Call volume stops costing money. Caching stays harmless. Worth documenting as the recommended setup for heavy bots. |
| **c. Free WebSocket tiers** | free within limits | the provider's | low once item 7c exists | Keyless WSS for all five chains from one public provider worked on 2026-12-23, including an unfiltered log stream. One large provider's free tier has WS (100 connections, billed by bandwidth); another's free plan has WS; one has no WS below premium. Good as a signal source. |
| **d. Rotating free endpoints** | free | each node's; swap reads still use agreement | medium | Spreads load (96 % went to one node in the lab run) but meets per-endpoint limits (25 requests/s on one official endpoint, batch caps, keys disabled on another). It also shows the own address to more operators. Possible as an ordinary-read policy in the node set (decision D5). |

Indicative provider prices for 10–15 million calls a month, from public price pages on
2026-12-23: about $50–300 across six providers, about $100–225 at the three largest. An
80 % cut puts a typical bot within entry plans.

## Sequencing

1. Stage 0 counters and the repeatable bot-loop test. Small; can land alone.
2. Stage 1 items 1–6 and 9 (types, caches, single-flight, fee cache, loop bounds), with own
   sends and the maximum age as the only invalidation. HTTP only, so it works behind
   SOCKS5 unchanged.
3. Stage 1 item 8: Multicall3 with the per-chain check and fallback.
4. Stage 1 item 7a–b: tip tracker and HTTP log filter. Built and parked (note of 2027-01-02 under item 9).
5. Stage 1 item 7c: WebSocket transport with reconnect, resubscribe and gap fill. This is
   the largest piece. It also lifts the activation refusal of `ws://`/`wss://` node URLs,
   which is a user-visible change with its own CHANGELOG entry.
6. Hint C (after a failed send, the kept transaction's receipt first), if D11 says build. It is independent of the
   caches and can come at any point.
7. Measure after each step against the baseline. Stop once the target holds.

## Risks

- **Stale answers to clients.** `my_balance` may be up to one maximum age old for an
  incoming deposit when no signal exists. Document it, and keep `fresh: true` available.
- **A swap-critical read routed through the cache by a later edit.** Covered by the type
  split and the entry-point test (item 1).
- **Wrong invalidation after own sends** (a send from another wallet using the same key
  is not an own send). Covered by the maximum age, which is why it never goes away.
- **Allowance changes that are not own sends.** A signed permit (EIP-2612) used by
  someone else, or an `approve` sent from another wallet holding the same key, changes the
  allowance without this node sending anything. The maximum age covers it, as for
  balances, and the allowance read before a payment broadcast stays fresh.
- **Multicall on a chain where the address holds something else.** Covered by checking the
  bytecode, not only that code exists.
- **Filter or subscription loss** (load balancers, idle timeouts, Tor circuit changes).
  Treated as normal: re-create and fill the gap.
- **Privacy.** A log filter or subscription names the own address to the node, as balance
  reads already do. Spreading reads over more nodes (D5) widens who sees it.

## Testing

- Unit tests:
  - cache keys, invalidation on own send, maximum age, and the `fresh` bypass;
  - single-flight sharing;
  - fee-cache sharing across tokens of one platform;
  - Multicall3 encoding and decoding, partial failure, and the fallback to single calls;
  - the tip tracker's "possibly stale" marking.
- The entry-point test of item 1: no swap-critical path reaches the cache.
- The bot-loop test with a counting mock transport. It asserts the call count against the
  stage 0 baseline, at least 80 % fewer.
- A dev-chain test with a Multicall3 contract at a configured address, and one with it
  absent (fallback).
- A WebSocket test against a mock server: drop the connection mid-stream, resubscribe, fill
  the gap, and handle `removed: true`. A SOCKS5 run through a local proxy.
- A lab rerun of the same bot loop on a real chain with the counters on. Its numbers go
  into the pull request.

## Open decisions

- **D1 — balance maximum age.** Options: 30 s / 60 s / 120 s default, with a per-coin key.
  Recommended: 60 s default, per-coin key, longer automatically while a signal source is
  healthy.
- **D2 — Multicall3 default.** Options: on by default after the bytecode check / opt-in per
  coin. Recommended: on by default with the check, plus a per-coin off switch and address
  override.
- **D3 — JSON-RPC batch.** Options: leave out / add for round trips. Recommended: leave out
  of stage 1.
- **D4 — signal sources.** Options: HTTP log filter only / WebSocket only / both.
  Recommended: both, filter first.
- **D5 — spreading ordinary reads over nodes.** Options: keep the sticky last-good order /
  spread ordinary reads. Recommended: keep the current order. Revisit after stage 1.
- **D6 — stage 2 index.** Options: drop / keep parked. Recommended: keep it recorded here as
  not planned, and revisit only on new evidence.
- **D7 — where the counters show.** Options: `node_status` / periodic log line / both.
- **D8 — `fresh: true` on `my_balance`.** Options: add / leave out. Recommended: add.
- **D9 — the `buy`/`sell` order-placement balance check.** Options: cached like the maker
  order checks / always fresh. Recommended: always fresh, since it runs right before
  matching and is not part of the repeating bot load.
- **D10 — hint A (persisted "first seen sent" block).** Options: drop / build together with
  E. Recommended: drop unless E is taken; the gain is small.
- **D11 — hint C (after a failed send, the kept transaction's receipt first).** Options:
  build / leave out. Recommended: build. The gain is small, since it covers only a failed
  send that went through after all, but it is cheap and keeps the scan as fallback.
- **D12 — E (state first on the non-agreed spend paths).** Options: in this plan / in the
  swap chain-reading plans / leave out. Recommended: move it to the swap chain-reading
  plans, since it changes how "not spent" is concluded.

## References

- ch.35 — EVM node capability probe and log refusal.
- ch.57 — EVM fee inputs and the fee cache lifetime.
- ch.64 — node health, holds and node order.
- ch.51 §51.6G R100 — agreed reads before swap decisions.
- ch.17 — swap v2 EVM path.
- [`swap-v2-chain-read-agreement`](swap-v2-chain-read-agreement.md) — the agreement rules
  this plan must not touch.
- Multicall3: https://github.com/mds1/multicall3 (MIT; deployments list and source).
- geth pub/sub semantics: https://geth.ethereum.org/docs/interacting-with-geth/rpc/pubsub
- Helios: https://github.com/a16z/helios
- OP Stack p2p: https://specs.optimism.io/protocol/rollup-node-p2p.html
- Arbitrum feed: https://docs.arbitrum.io/run-arbitrum-node/sequencer/read-sequencer-feed
- Consensus p2p: https://github.com/ethereum/consensus-specs/blob/master/specs/phase0/p2p-interface.md
- EIP-3675 (devp2p block propagation removed): https://eips.ethereum.org/EIPS/eip-3675
