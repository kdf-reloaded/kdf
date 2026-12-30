# Plan: expire a withdraw's recorded spend by the chain's real block time

**Status:** in progress (item 1 built in PR #674, merged 2026-12-20; the three points carried over from its review built in PR #728, merged 2026-12-27; item 2, one record per address script, not started) — **Last reviewed:** 2026-12-27

> **Context.** Field test of 2026-10-30: two `withdraw` + `send_raw_transaction`
> pairs for DOGE, three seconds apart, from one address. The second withdraw
> spent the same input as the first and the Electrum server refused its broadcast
> as a mempool conflict. A withdraw 46 seconds later succeeded. The cause is that
> a UTXO coin remembers the outputs it spent only for its own swap sends, not for
> withdraws, so the next withdraw relies on the Electrum server having indexed the
> broadcast (CRD ch.38 §38.5B R38.5B.2, R38.5B.3). Maintainer Decision BE
> (2026-10-30) fixed this in 0.3.0-beta.1 (PR #181): a withdraw's spend is recorded
> when its broadcast is accepted (R38.5B.9), with no expiry of recorded entries, as
> in the reference (D38.5B.2). This plan holds the two ideas left for after
> 0.3.0-beta.1; neither is in 0.4.0 (CHANGELOG, Known limitations).

## 1. Expire a recorded withdraw entry after a multiple of the real block time

**The problem it solves.** An entry in the record never leaves it (R38.5B.8). A
withdraw whose transaction later drops out of the mempool (replaced, evicted, too
low a fee) keeps its inputs hidden and its change offered until the coin is
deactivated or the node restarts. A user withdraw is more likely to hit this than a
swap send, because the user can choose the fee.

**The idea (maintainer, 2026-10-30).** Drop a withdraw's recorded entry once a
period has passed that scales with how fast the chain really produces blocks:
take the timestamps of the last ten blocks or so, average the gaps, and expire the
entry after three times that average. A DOGE entry then lives a few minutes, a
Bitcoin entry about half an hour, and neither needs a number picked by hand per
coin.

**Is it feasible for KDF to get the timestamps cheaply? Yes.** The code already
reads recent block times for the median time past (`get_median_time_past`,
`mm2src/coins/utxo/rpc_clients.rs:420`). With an Electrum server this is one
`blockchain.block.headers` request for the last ten heights (the tip height is
already known from the header subscription), parsed with the coin's header layout
policy of ch.37 R37.5.1a, so AuxPoW and other non-standard headers are handled the
same way as there. With a native daemon the existing path needs one block-hash
call and one block call per height, about twenty calls, so it should be cached
per tip height and not asked per withdraw; the median time past field the daemon
returns does not help, because only the gaps matter. In both cases the result
changes only when a new block arrives, so one refresh per block is enough and no
extra call is made on the withdraw path itself. Points to design: block
timestamps are set by miners and are not strictly increasing, so the average
should be (newest − oldest) / (n − 1) over the sorted times, not a sum of signed
gaps; a chain with very bursty block times (after a hash-rate drop) can make three
times the average too short, so a floor (and a ceiling) is needed; and the chain
rule of D38.5B.2 applies: a linked chain of entries (a withdraw spending the
change of an earlier one) must be dropped as a unit, so that no input a later link
still spends comes back.

**Status.** Not started. The maintainer decides whether and when; if yes, it needs
a CRD addendum under ch.38 §38.5B (a Reloaded-original rule) and a switch-free
implementation like R38.5B.9.

### 1a. Design (2026-12-19, for review)

> **Built (2026-12-20), in PR #674**, as CRD ch.38 R38.5B.10 with the tests T38.5B.11 to
> T38.5B.19.

The maintainer decided on 2026-12-19 to build item 1 for 0.6.0, after step L1 of
[utxo-header-layouts.md](utxo-header-layouts.md), whose header reader it uses.

**What expires.** Only an entry that a withdraw put into the record (R38.5B.9,
promotion). An entry of a swap send keeps the lifetime of R38.5B.8. The pending
entries of R38.5B.9 keep their own ten minutes and 64 entries.

**The period.** `3 × gap`, bounded below by 5 minutes and above by 24 hours. The gap
is the larger of two values:

- the mean gap `(newest − oldest) / (n − 1)` over the sorted times of the last
  `n = 11` blocks (the window the median time already reads);
- the time since the newest of these blocks, `now − newest`, by the wall clock.

The second value makes a stalled chain, or a stalled server, stretch the period on its
own: while no new block arrives, the period grows three times as fast as the time that
passes, so an entry recorded during the stall does not expire until blocks come again
or the 24 hours are reached. When a block has just arrived, the second value is near
zero and the mean gap applies. The period is computed at each check from the cached
window and the current time, so a later measurement also applies to entries recorded
before it.

An entry expires when `age ≥ period`. The age is measured from `recorded_at` on a
monotonic clock, not the wall clock, so a step of the system clock does not age an
entry. The wall clock enters only through `now − newest`: a forward step makes the
period longer, and a backward step can at most bring it back to `3 ×` the mean gap. The
pending entries of R38.5B.9 use the same monotonic clock.

**Where the times come from.** The same window read as the median time past:

- Electrum: one `blockchain.block.headers` request for the eleven heights up to the tip,
  read with the coin's header read policy (CRD ch.37 R37.5.10a step 1, then steps 2 to 4
  as for the median time). The median-time function and the gap share one function that
  returns the window's times.
- Native: the block times of the same eleven heights, as the median-time read collects
  them when the node gives no `mediantime`.
- The cached result is the newest block time and the mean gap, per coin and tip height.
  The withdraw path makes no request: the
  check uses the cached value and starts one refresh in the background, which the next
  check uses, when none is running and none started in the last 60 seconds (so the
  first check starts one at once, and failing reads cost one tip request per minute).
  The refresh asks the tip height and reads the window only at a new tip. Only one
  refresh runs at a time, aborted when the coin's record is dropped (the record holds its abort handle, the refresh only a weak reference to the window state the record owns), and
  it is never awaited under the record's lock. At most one window read is made per tip
  height, a failed one included. No refresh starts while the record holds no withdraw
  entry. A cached window older than the tip only lengthens a period, because the time
  since its newest block is larger.
- When no window is known yet, or the read failed, the period is the ceiling of
  24 hours.

**When the check runs.** When the listing is built (`list_unspent_ordered` and
`get_all_unspent_ordered_map`), under the record's lock, before
`replace_spent_outputs_with_cache`. No timer and no background task removes entries.

**Chain rule (D38.5B.2), leaf first.** The record keeps each promoted or swap entry
with its transaction hash, kind (withdraw or swap), time recorded, inputs and
own-script outputs. An expired withdraw entry is removed only when no kept entry, and no
pending entry by its inputs, spends
one of its own-script outputs; this is repeated until nothing changes. So no input that
a later link still spends comes back, a parent goes only after its children, a withdraw
that spends the change of a swap send can expire, and a withdraw whose change a swap
send spent stays as long as that swap entry. After a removal the two maps of the record
and its spender map are rebuilt from the kept entries in the order they were recorded,
through the map update of `add_spent`, split from its count of own sends so that a
rebuild does not raise that count. No kept entry spends an output of a removed one, so
the rebuilt record is the one the kept entries alone would have made.

**Why a time limit is safe, and what is left.** The record only bridges the time
until the backend lists the transaction. After `3 × gap` the backend the listing comes
from has, in practice, indexed a transaction it still holds, so its inputs are gone from
its listing and its change is there; for that backend, dropping the entry changes
nothing. A transaction that left the mempool is not listed, so its inputs come back and
its change disappears, which is what the problem needs. **Accepted residual:** after a
switch to another server, with a server that lists no unconfirmed transactions, or for a transaction that some nodes do not relay (low fee,
local policy), the transaction can still confirm after its entry is gone, and a new
send may spend the same inputs. Then one of the two own sends confirms, or the new
broadcast is refused. No coins go anywhere the user did not sign for, but a withdraw
reported as sent can end up not confirming. The same holds when a swap send under a
removed withdraw is not yet listed by the backend.

**Interaction with `chain_room`.** The count of own sends that `chain_room` keeps is not
lowered by a removal. Its ancestor count for an output the record no longer supplies
falls back to what the backend lists.

**Not changed.** Swap entries, the pending entries, the single-script keying (item 2),
SLP, shielded, EVM and other coin families, and every wire shape.

**CRD.** A Reloaded-original rule R38.5B.10 under ch.38 §38.5B, with a status note
after D38.5B.2 and its test row; no cleared sentence is changed.

**Tests.**

- mean gap from unsorted and equal times;
- floor (5 minutes) and ceiling (24 hours);
- ceiling when no window is known;
- the time since the newest block stretches the period: an entry recorded during a
  stall is kept while no block arrives, and the mean gap applies again after one does;
- a newest block time ahead of the wall clock leaves the mean gap in force;
- an expired withdraw entry is dropped and its input listed again;
- a fresh one is kept;
- a swap entry never expires;
- a chain of two withdraws: the child goes first, the parent only after it;
- a withdraw under a swap parent expires; a swap under a withdraw parent keeps it;
- the count of own sends of `chain_room` is unchanged by a removal;
- a step of the wall clock does not age an entry, and a backward step does not bring the
  period below `3 ×` the mean gap;
- no refresh while the record holds no withdraw entry, and one attempt per tip height
  when the read fails;
- a kept chain's replacement is unchanged after another chain was removed;
- no request on the withdraw path (scripted Electrum server);
- one refresh per tip height;
- the native read from block times.

**Decisions (2026-12-19).**

1. Bounds of the period: floor 5 minutes, ceiling 24 hours; the ceiling also applies
   while no window is known. The ceiling is long because slow chains with
   difficulty-adjustment trouble have gone hours between blocks, and an Electrum server
   can stall for a long time while it waits for a fix. With the floor, a DOGE entry lives
   5 minutes rather than 3; Bitcoin's 30 minutes are inside both bounds. The time since
   the newest block counts in the gap, as described under *The period*.
2. A swap entry does not expire; the swap path stays as it is (parity, R38.5B.8).
3. The time recorded is the promotion time.
4. Removal is leaf first, as described under *Chain rule*.

**Carried over (code review of 2026-12-20).**

- On a native node the window read asks the full block of each of the eleven heights,
  with its transaction list, as the median-time read does; a header-only request would
  be lighter. **Built (2026-12-26):** the window read has its own light path: the block
  hash and then the block header (verbose `getblockheader`) of each height, the full
  blocks only when the node fails the header read. The median-time read is not
  changed, so no swap path is touched.
- The record now also keeps a list of its spends, so a swap send's entry takes about
  twice the memory it took before; swap entries still live as long as the coin, as
  before. **Built (2026-12-26):** the list keeps each spend's inputs and own-script
  outputs as plain slices instead of hash sets. For a send with one input and one
  change output on a 64-bit build, the list's part falls from about 570 bytes (144 in
  the list, two hash-set tables of about 212 each) to about 180 (80 in the list, 48 for
  each element), against about 690 bytes that the three maps take for the same send.
  The maps and every answer of the record are unchanged; swap entries still never
  expire.
- On a host that sleeps, the monotonic clock may stop during the sleep, so an entry
  lives longer by that time; this errs on the side of keeping it. **Left as it is
  (2026-12-26):** no clock that counts during sleep is available on every supported
  target (native and wasm) through what the code base already uses, and taking the
  wall clock into the age would let a step of the system clock age an entry, which
  R38.5B.10 item 2 excludes. The limit is stated in the CRD status note of 2026-12-26
  under R38.5B.10.

## 2. Key the record by address script (HD coins)

The record is keyed to the coin's single address (R38.5B.8). For a hierarchical
wallet with several addresses, the spent inputs of any address are excluded from
the listing, but a change output to another address of the coin is never offered
as a replacement until the Electrum server shows it. The code-quality finding of
§38.5B proposes one record per address script. Decision BE deferred it past the
beta (D38.5B.4): the field defect was a single address, and the change touches
both coin builders, the hardware-wallet address re-establishment hook and the
tests. Same decision path as item 1.

## 3. What this plan does not cover

The pending entries of R38.5B.9 (ten minutes, 64 entries) only bound memory and
hide nothing; they stay as decided. The legacy error body for a refused broadcast
(HTTP 500 with the server's text) stays as it is: R38.5B.6 is parity with the
reference, and a typed error would be a new legacy wire shape.
