# Plan: own-claim care ends on a chain fact, swap waits share one rule, and no swap starts on a stalled coin

**Status:** planning — **Last reviewed:** 2026-12-30

**CRD:** Reloaded-original, clean side, dated status notes only (no cleared sentence is edited). The notes go to:

- ch.51: §51.6M (legacy claim care, R133, R138 and the fee raise notes), the R18 and R31 notes (the 30-day
  limit), R79 to R81 (the stale-tip warning) and the R100 item 9 note;
- ch.52: R18 and R31 (the searches that lead to a claim), R19 and R33 (own-claim care), R21 and R34 (refund waits);
- ch.18: the Tendermint refund gate and the end of the taker's search for a claim read from the HTLC record;
- ch.60: the start refusal.

No reference input is needed: no message, record or RPC answer that other implementations read changes.

Line references are to dev b15da221a, everywhere in this plan, unless another commit is named.

> **Context.** A swap node cares for the claim it sent: it reads the claim's confirmation, sends it again and,
> where the coin allows, raises its fee. For a legacy maker and for both roles of a v2 swap this care ends at a
> wall-clock deadline, the node's own payment lock plus 3,700 seconds. For a legacy taker it ends only on a chain
> fact. An analysis of all swap and watcher waits found further differences between v1 and v2: when a wait ends, how
> its pauses grow, and where a stalled chain is warned about. Separately, nothing stops a swap from starting on a
> coin whose chain has produced no block for a long time. The changes below are the maintainer's decisions of
> 2026-12-29 and 2026-12-30, for 0.7.0, for every coin family. The watcher side of the same rules belongs to the
> watcher plans.

## Decided (maintainer's decisions of 2026-12-29 and 2026-12-30)

1. Part A first, then Part B, then Part C.
2. v2 cares for its own claim as v1 does: every v2 claim is sent again like a v1 claim, and its fee is raised
   wherever the transaction allows it: EVM in both roles, and the UTXO v2 taker claim, built replaceable like v1's
   `claim_replaceable`. The UTXO v2 maker claim is only sent again, because the taker's signature fixes its fee.
3. No end by the wall clock, as in v1's taker claim care and refund gates. The only exception is the 30-day limit
   of decision 9. In every role the care of the node's own claim ends only when the claim is confirmed, or when the
   counterparty's refund of the claimed payment is confirmed. The moment the counterparty's refund becomes possible
   by chain time makes the care urgent and is the target of the fee raise schedule; it ends nothing.
4. The block time used by Part B is measured for every family, as EVM already measures it: the time of the newest
   block minus the time of the block K below it, divided by K. Fixed defaults apply only where the measurement fails:
   TRON 3 s, Solana 0.4 s, Sia and UTXO over a native daemon 600 s. A per-coin override wins over both.
5. A claim fee is raised only after a new block: a raise needs the chain height to have moved since the previous
   raise (v1 and v2).
6. The v1 watcher is not changed in this plan.
7. A Tendermint coin gets a refund gate of its own, by the HTLC's state and expiry height read from the module, in
   step A1; A2 uses it as well. Today the family has the default wall-clock gate (lp_coins_traits.rs:727).
8. The stalled-coin check of Part B is made when an order is announced or matched, by the maker and by the taker,
   and when a swap starts. A maker order whose coin stalls after it was placed is paused and its matching refused,
   through the existing pause of a coin that is not ready.
9. A party's waits get the 30-day limit the watcher already has. 30 days after the swap's last lock time, by the
   wall clock, the swap ends with its existing failed event and stays recoverable by `recover_funds_of_swap`. This
   applies to the care of an own claim, to the taker's read of the secret and to a refund wait whose gate answers a
   clear "not yet".
10. The v2 searches that lead to a claim (the maker's search for the spend of the taker funding, the taker's search
    for the maker's spend of the taker payment) read on with growing pauses, as the v1 taker's secret read does.
    They lose the cap of about an hour that ends them `Aborted`; the 30-day limit applies.
11. The stale-tip warning goes into every wait whose outcome depends on a chain's time, built with the tip-age read
    of step B1.
12. One back-off rule for every party wait, the built ones included (Part C).
13. While a race is open, the pause of a wait that cares for a sent claim does not grow (Part C).
14. The Tendermint taker's search for a claim read from the HTLC record (CRD ch.18, status note of 2026-12-29,
    item 2) ends only on a final refund of the maker payment, as the v1 taker's read of the secret does. The end by
    the maker coin's refund gate goes. Built in step A4.
15. The v1 maker keeps today's end after a claim that was mined and failed with no resend attempt left in the run
    (CRD ch.51 R133 item 2). The refund step of the maker payment follows as today, and no claim is sent after it.
    It is a fourth end of the v1 maker's claim care, beside the three of decision 3 (maintainer's decision of
    2026-12-30).
16. While a race is open, the v1 taker's resend of a claim that was mined and failed comes at most 600 s apart, as
    the sending again of R138. Before the race it stays hourly (maintainer's decision of 2026-12-30).
17. The v2 taker sees the maker's refund of the maker payment through a new read of the v2 maker coin: the spend of
    the maker payment, and whether that spend is the maker's refund. Its default answers "cannot tell", so a family
    without it has no *Lost* end and ends on *Done* or after 30 days. Step A2 builds it for UTXO coins only;
    version-two swaps with EVM coins are not part of release 0.7.0, and their read comes with the new contracts
    (maintainer's decision of 2026-12-30).
18. `recover_funds_of_swap` recovers a v2 swap that ended at the 30-day limit of its claim care, in the way it
    recovers a v1 swap there, and step A2 builds it (maintainer's decision of 2026-12-30). It looks once at the
    claimed payment, and sends nothing after a look that cannot tell:
    - the claim is on chain: nothing is sent;
    - the counterparty's refund is final: the maker makes one attempt to refund its own payment; the taker has
      nothing left;
    - nothing is found: the recorded claim is broadcast once.

    A v2 taker swap that ended because the maker refunded has nothing left. Two calls in a row send at most once.

## Part A — own-claim care ends on a chain fact

**Rule.** The node cares for one transaction: its own claim of the counterparty's payment, on the claimed coin. That
coin is the taker coin for a maker and the maker coin for a taker, in v1 and in v2. The care starts when the claim is
first sent; after a restart it resumes at the recorded claim. Each round reads the counterparty's payment and the
claim, and the care ends in one of three ways.

- **Done.** The claim, or a variant of it, has the claimed coin's required confirmations: the confirmations the swap
  set for that coin. The existing success event follows.
- **Lost.** The counterparty's refund of the claimed payment has the claimed coin's required confirmations. The
  role's path after a lost claim follows (below).
- **30 days** after the swap's last lock time (decision 9): the existing failed event of the stage. No claim, refund
  or other send follows automatically; `recover_funds_of_swap` stays available.

For the v1 maker only, a fourth end (decision 15):

- **Attempts used up.** The claim was mined and failed, and the run has no resend attempt left (R133 item 2). The
  stage ends at once, the refund step of the maker payment follows as today, and no claim is sent after it.

Until one of them, the recorded claim is sent again each round. Where the coin allows it, its fee is raised, at most
once per new block of the claimed coin. A read that cannot be trusted ends nothing; the round is read again. A
restart reaches the same end, because the first two ends are chain facts and the third counts from a recorded lock
time.

**Urgency.** Each round also asks the claimed coin's refund gate about the counterparty's payment (`SwapOps::
can_refund_htlc` with that payment's lock time, or the new form of the Tendermint gate). The gate counts the claimed
coin's chain time against that lock, not the time since the claim. Its answer "can refund now" marks the race
between the claim and the refund. From then on the race is open (Part C): the pauses do not grow, the fee raise
keeps its own schedule, and the log says once that the counterparty can now refund. A gate that cannot be read
counts as "not yet".

**The fee raise schedule.** The schedule keeps its form (claim_fee_raise.rs:16-21): the first look and raise after
`raise_first_secs`, then one every `raise_every_secs` until the half point, then one every `raise_late_secs`. The
half point stays halfway between the send of the first variant and `refund_at`, the counterparty's lock time
(claim_fee_raise.rs:102). There is no `end_at` any more: raising goes on at the late pace until the care ends.
Every raise also needs a new block since the previous raise (decision 5). The cap of the coin still does not end
the raise. The raise keeps its own timer, as built: the stage sleeps until the earlier of the next sending again
(R138) and the next raise time (`read_until`, legacy_claim_wait.rs:377). A raise that is due runs at its own time,
as a round with its look before it. A due raise at an unmoved height sends nothing, and the next raise time
follows the schedule.

**The path after a lost claim**, per role:

| Role | Path |
|---|---|
| v1 maker | today's refund chain of its own payment, which reads the taker payment first (R82, R83) |
| v1 taker | today's failed event of the claim stage, as now (the maker refunded the maker payment) |
| v2 maker | the refund of its own payment, through the existing refund state, which reads the payment first (ch.52 R21) |
| v2 taker | the failed state of the claim, naming the maker's refund; nothing of the taker is left to refund, because the maker's spend of the taker payment gave the secret |

The PR of each role names the event or state it uses.

**The v2 status of a later recovery (step A2).** With decision 18, a v2 maker's manual recovery can send its claim,
and, after the taker's final refund, a refund of its own payment. The status of a later recovery of a v2 maker
(`recovered_later`) therefore takes a confirmed claim first. A claim that is not confirmed yet is left out, so a
later refund shows. The status of a v2 taker does not change.

**Known limit after A2.** The node's follow-up of a recovered swap confirms a claim only within 30 days after the
maker payment's lock time, the swap's last lock time in a usual swap. A claim that `recover_funds_of_swap` broadcasts
at the 30-day end of the claim care comes after that window. The follow-up then never marks the claim confirmed, and
the status of the later recovery does not show it, even when the chain has confirmed it. The claim itself is not
affected. A2 does not change the window.

**Open after A2.** Two points wait for the step that brings version-two swaps with EVM coins:

- the read of decision 17 for the EVM family; until then an EVM maker coin answers "cannot tell";
- a look at the claimed payment while a read answers "mined and failed": A2 makes none in that time, so the *Lost*
  end is not reached there on a coin whose mined transactions can fail (EVM, TRON, QRC20).

A later change may start the follow-up window of a claim that `recover_funds_of_swap` sends at its send, which
removes the known limit above.

**Where (dev b15da221a):**

| Site | Today | Change |
|---|---|---|
| v1 maker, `confirm_taker_payment_spend` (maker_swap.rs:1940, `ClaimWait.deadline` :1949) | `maker_payment_lock + 3700` by the wall clock (:591) | the rule: a look at the taker payment that sees a confirmed refund, the urgency with `taker_payment_lock`, the 30-day limit |
| v1 maker, the fee raise's `end_at` (claim_fee_raise.rs:101) | the stage deadline | none |
| v1 maker, refund step's "claim found, not confirmed" cap (maker_swap.rs:2511) | `wait_refund_until()` | the refund step is entered only after a lost claim; the 30-day limit finishes the swap without a refund attempt; the PR states which of the step's checks still apply |
| v1, both roles, the fee raise schedule (claim_fee_raise.rs:16-21) | by the clock only | also needs a height above the one at the previous raise |
| v2 maker, `TakerPaymentSpent` (maker_swap_v2.rs:2403) | `max(own lock, entered) + 3700` (swap_v2_common.rs:237); resend only after a failed mined claim, EVM only | the rule with the taker payment; v1's resend; EVM fee raise |
| v2 taker, `MakerPaymentSpent` (taker_swap_v2.rs:2866) | the same, with the taker's own lock | the rule with the maker payment; v1's resend; fee raise for EVM and for UTXO with a replaceable claim |
| v1 taker, `confirm_maker_payment_spend` (taker_claim.rs:988) | ends on the claim or the maker's confirmed refund | the new-block condition of the fee raise and the 30-day limit |

**Per family, the chain time the urgency reads** (the existing refund gates): UTXO, BCH, QTUM, QRC20, SLP: agreed
median time past; ZHTLC: its refund gate; EVM and TRON: the newest block's time; Sia: the median timestamp; Solana:
its chain-time gate; Tendermint: the new gate of decision 7. A family whose gate is the default wall-clock one is
listed in the PR and not changed here.

**The Tendermint refund gate (decision 7).** The chain refunds an expired HTLC by itself (CRD ch.18). The module
knows three states: Open, Completed and Refunded (htlc/mod.rs:81). The gate reads the counterparty's HTLC from the
module and answers:

- Refunded: "can refund now". This is also the confirmed refund of the *Lost* end: the chain made it.
- Completed: never "can refund now"; the HTLC is claimed.
- Open: "can refund now" when the current height plus one is at least the expiry height, the threshold that
  `refuse_claim_at_expiry` uses (tendermint_swap_ops.rs, on dev since PR #761). Below it: "not yet".
- A record that cannot be read: "not yet".

The gate's ask today carries only a lock time. The shape is a new `SwapOps` method that gets the payment's bytes,
the secret hash and the lock time. Its default calls `can_refund_htlc(lock time)`, so the other families and the
other callers of `can_refund_htlc` do not change. The callers of Part A, and the bound of the taker's search for a
claim read from the HTLC record (ch.18, status note of 2026-12-29), move to the new method. The PR lists the callers
that move and those that stay. Each moved caller gets a dated status note.

**The UTXO v2 taker claim** is built with a replaceable sequence where the coin sets `claim_replaceable`, as the v1
claim is; it is the taker's own transaction, so the peer is not involved.

**The 30-day limit (decision 9) in the other waits.** Besides the claim care, the limit ends:

- the v1 taker's read of the secret (CRD ch.51, note of 2026-12-20);
- a refund wait whose gate answers a clear "not yet": the v1 maker and taker (ch.51 R18, R31) and v2 (ch.52 R21,
  R34);
- the v2 searches of decision 10.

Each ends with its existing failed event or state and stays recoverable by `recover_funds_of_swap`. "The swap's
last lock time" is the latest lock time the swap recorded, which is the maker payment's lock in a usual swap.

**The v2 searches that lead to a claim (decision 10).** The maker's search for the spend of the taker funding
(ch.52 R18) and the taker's search for the maker's spend of the taker payment (ch.52 R31) lose the end at about an
hour of undetermined reads (`Aborted`). An undetermined read is read again with the pauses of Part C. The deadline
that leads to the refund state stays.

**The v2 refund steps keep their end for undetermined reads.** The v2 reads before a refund
(`UndeterminedWait`, its end at about 3,700 s after the first unanswered read) keep that end. It is the same end as
the v1 refund steps of R82 and R31a: the end that leaves an untrusted read to the operator, with the funds
recoverable. Decision 10 removes the end only from the two searches that lead to a claim.

**The Tendermint taker's search for a claim read from the HTLC record (decision 14).** The search was added by
PR #761 (dev 6f970678b, `taker_swap.rs`). It is aligned with the v1 taker's read of the secret (ch.51, note of
2026-12-20):

- *The end by the gate goes.* The search no longer ends when the maker coin's refund gate answers "can refund now".
  It ends on the maker payment's refund only from the maker lock time on, and only when that refund is final. A
  look that is undetermined keeps the wait (item 3 of that note, whole).
- *A claim found ends it.* A claim of the maker payment that the look finds (`ClaimLook::Spent`) is no longer
  ignored. The secret is read from that claim, and the claim is confirmed as the claim stage confirms one (item 2
  of that note).
- *The 30-day end* of decision 9 is built with it, because without the gate's end nothing else ends a search whose
  maker never refunds. It ends with the event of an unread secret and the manual recovery text.
- *Pacing.* The fixed pause between rounds (`NON_FINAL_REFUND_RETRY_SECS`, 30 s) gives way to the back-off of
  Part C. Over 30 days a fixed 30 s would be about 86,000 rounds.
- *Text.* After a final refund nothing is left to recover. The event of that end says the maker payment was
  refunded, without the words "has reached its refund time; manual recovery applies" of `claimed_secret_unread_text`.
  The 30-day end keeps the recovery text.
- *CRD.* A dated status note under the ch.18 note of 2026-12-29: item 2, its "As built" and test 2 ("refunded or can
  be").

With a Tendermint maker coin the new end and the old one meet, because the chain refunds at the expiry height and
the module's Refunded state is a final refund.

## Part B — no swap starts on a stalled coin, and a stalled chain is warned about

**Rule.** Tip age is the current time minus the timestamp of the coin's newest block, read from the coin's hosts with
the policy of the chain-time readiness check (`chain_time_ready_at`, swap_evidence/readiness.rs:1007). The newest
timestamp among the hosts that answer counts. A coin is stalled when its tip age is above
`max(15 × block time, 600 s)`, or above the coin's own override.

**The read is cached.** `pair_not_ready` runs on every request a maker gets, so the tip age is computed from a
cached newest-block time. The cache holds one read per coin, refreshed at most once every 60 s; asks that come
while a read runs share it. A read that fails keeps the last cached time, so the tip only looks older. The cache's
60 s are small against the 600 s floor of the threshold.

**Text.** The stall is a new kind of the not-ready answer (`NotReadyKind`, swap_evidence/readiness.rs:228), with the
fixed phrase `no new block for too long`. It renders in the existing form `COIN: swap evidence not available (no new
block for too long)`, which the pause log and the taker text match by their suffix (lp_ordermatch/evidence_pause.rs).
The number of minutes goes into the log line only. The taker's refusal text (`taker_refusal_text`) gets its own
advice for the kind: `; try again when the coin's chain moves`.

**Where it is checked (decision 8).** Eight families override both readiness answers, `swap_evidence_ready` and
`swap_evidence_ready_for_pause`: eth, qrc20, sia, bch, qtum, slp, utxo_standard and z_coin. The others use the
default (lp_coins_traits.rs:1324). Both answers of every family carry the stall kind, through one wrapper. The
wrapper asks the coin's answer first and the stall check only when the coin is ready. That way a coin whose hosts are
silent shows its own kind, not "no new block for too long". With an empty cache, the first ask waits for the tip
read. The wrapper bounds that read itself on every path, by `PAUSE_JUDGE_TIMEOUT_SECS` (10 s). That covers
`pair_not_ready` on the request and `buy`/`sell` paths too, which have no outer timeout today. A first read that
fails or does not finish within the bound leaves the stall unjudged: the coin's answer stands, and the next ask
reads again. The wrapper is used by `pair_not_ready`, `new_maker_order_starts_paused` and `refresh_maker_pauses`.
As a result:

- the maker's new order starts paused (ordermatch_trading.rs:4171) and is not announced;
- the maker's orders on a coin that stalls later are paused by the round of the check loop: no keep-alive, and
  they are announced again once the coin moves. They are never cancelled;
- the maker declines a taker's request for such an order without an answer (ordermatch_trading.rs:2728);
- the taker's `buy`/`sell` is refused (ordermatch_trading.rs:3401);
- a taker swap stops before its fee (taker_swap.rs:2587).

The swap-start gates of both nodes (`maker_swap_start` and `taker_swap_start`, ordermatch_trading.rs:1088 and
:1267) check both coins as well. The v2 starts are covered by the same gates, or the PR lists the v2 place that
needs its own check.

**Block time (decision 4).** EVM keeps its measurement (eth_node_capability.rs:975-999, `measured_block_time` :280),
with K = 1,000 (`BLOCK_TIME_SPAN`, :73). Every other family gets the same measurement with the same K from two
block-time reads: the newest block and the block K below it. Each family's PR first checks that its API returns an
old block's time:

- UTXO over Electrum: block headers by height;
- UTXO native: `get_block_timestamp`;
- TRON: block by number;
- Solana: block time of a slot; a slot without a block time is a failed read;
- Sia: block by height;
- ZHTLC: `block_time`;
- Tendermint: `block_time`.

The measurement fails when any of these holds:

- the chain is lower than K blocks;
- a read fails;
- the result is not a positive finite number;
- the result is above 10 times the family default of decision 4 (for a family without one, the coin's
  `avg_blocktime`).

A failed measurement uses the family default, or `avg_blocktime` where the family has none. Where neither exists
(an EVM coin without `avg_blocktime`, for example), the threshold is the 600 s floor or the override. The 10 times
bound applies to Part B's use only: EVM's existing measurement and the depth *D* it feeds do not change. A
measurement uses only block times up to the newest block, so a stall after that block does not change it. The
600 s floor of the threshold covers a result that is too small.

**Override.** A per-coin `stalled_tip_secs` (name settled in the PR), read like `fee_estimate_cache_secs`: the coin's
own value, then its platform's entry. An invalid value fails activation.

**The stale-tip warning (decision 11).** Today the warning of ch.51 R79 to R81 exists only in the v1 refund waits.
It is added, with the same rule (a height read every 5 minutes beside the wait, one warning after 60 minutes
without a new height, at most hourly, no host or response text), to:

- the care of an own claim, in every role, on the claimed coin;
- the v1 taker's read of the secret, on the maker coin;
- the v2 refund waits, on the refunded coin;
- the v2 searches of decision 10, on the coin searched.

Where B1's cached tip-age read exists for the coin, the warning also gives the newest block's age in whole minutes.
The warning changes nothing in the wait.

## Part C — one back-off rule for party waits (decision 12)

**Rule.** Every party wait paces its rounds by what is ahead of it.

- *A deadline ahead:* short pauses, and a round exactly at the deadline. The deadline is the next lock time that
  changes what the wait may do: the counterparty's lock for the care of an own claim, the own lock for a refund
  wait.
- *Nothing ahead and nothing changes:* the pause doubles from the wait's own interval up to one hour. A change sets
  it back to the wait's own interval. A change is a new answer about the transactions the wait is about: a
  transaction seen, mined, confirmed or dropped, or a read whose answer differs from the last. A new block alone
  is not a change.
- *A race is open (decision 13):* for a wait that cares for a sent claim, the claimed coin's gate answers "can
  refund now" and the claim is not confirmed. The pause stays at the wait's own interval, with no doubling, until
  Done, Lost or the 30-day limit. The fee raise keeps its own schedule. The race does not apply to the read of a
  secret or to a search: no claim of the node has been sent yet, and those back off as above.
- *Always:* no wait stops its rounds. A coin's answer "wait N seconds" never replaces a round and never makes a
  pause longer than one hour.

**The interval each claim wait keeps while a race is open:**

- v1 taker, claim tries (`claim_retry.rs`): 5 minutes (`SHORT_PAUSE_SECS`), the pause the tries have around the
  maker lock today. The quick tries after a failed try stay.
- v1 maker and taker, the sending again of the claim (R138): 600 s.
- v1 taker, the look at an unconfirmed refund in the claim stage: 5 minutes, as today.
- v2 claim care, both roles: the pacing of the v1 stage it adopts in A2 (`ClaimWaitPacing`).
- v1 taker, the resend of a claim that was mined and failed: 600 s; hourly before the race (decision 16).
- The fee raise in every role: its own schedule, `raise_late_secs` after the half point.

**The built party waits it rewrites.** The values below come from the analysis of the waits and the CRD. Each PR
first checks them against the code and lists the old and the new pauses.

| Wait | Today | Under the rule |
|---|---|---|
| v1 taker, read of the secret (ch.51 note of 2026-12-20) | doubles from 10 s to 600 s | doubles from 10 s to one hour; set back on a change |
| v1 taker, claim tries (`claim_retry.rs`) | 15 s three times, then 1, 2, 5, 10 and 15 min, the last repeating; at most 5 min from 30 min before the maker lock to 1 h after it; at most 15 min from then to 24 h after it; 60 min from 24 h after it | before the maker lock: as today, with a round at the lock; while the race is open: at most 5 min, without the 15-minute and the hourly steps, until Done, Lost or the 30-day limit |
| v1 maker and taker, the sending again of a claim (R138) | every 600 s | every 600 s before and during the race; no doubling while the care lasts |
| v1 refund waits with a clear "not yet" (R18, R31) | the coin's answer, at most 1 h at a time, in 5-minute slices | unchanged in form; the coin's answer is capped at one hour and does not replace a round |
| v1 one-host "not yet" attempt | doubles to 1 h | already the rule; no change |
| v1 refund steps with undetermined reads (R82, R31a) | short pauses, end at about an hour | no change: a deadline is ahead, and the end of about an hour stays (the operator's end of an untrusted read) |
| v2 refund waits (ch.52 R21, R34) | sleeps what the coin reports; 30 s after a transient error | the coin's answer capped at one hour; a transient error doubles from 30 s up to one hour, set back on a change |
| v2 claim care and the v2 searches | read every 10 s or 30 s | the rule, built in A2 and A4 |

## Steps (one PR each)

1. A1: v1 maker, and the parts both v1 roles share. It covers:
   - the chain-fact ends with the look at the taker payment, and the urgency;
   - the fee raise without `end_at`, with the new-block condition for both v1 roles;
   - the 30-day limit of the claim care in both v1 roles;
   - the race-open pacing of decision 13 in both v1 roles;
   - the Tendermint refund gate of decision 7 with its new method.
2. A2: v2, both roles: the chain-fact ends, the paths after a lost claim, v1's resend of the recorded claim, the
   urgency and the 30-day limit; the read of decision 17 for UTXO coins and the recovery of decision 18.
3. A3: the v2 fee raise: EVM in both roles and the UTXO v2 taker claim built replaceable, with the new-block
   condition.
4. A4: the v2 searches of decision 10; the 30-day limit of the v1 taker's secret read and of the refund waits
   with a clear "not yet" (v1 and v2); and the Tendermint taker's search of decision 14, with its back-off.
5. B1: the block-time measurement and the cached tip-age read per family, with the override, and the stale-tip
   warning in the waits of decision 11.
6. B2: the stall kind in both readiness answers through the wrapper, with the user texts.
7. C1: the back-off rule in the built party waits of Part C.

## Tests and lab

- A:
  - a scripted chain whose time passes the counterparty's lock without a confirmed refund keeps the care going past
    the old wall-clock deadline;
  - a confirmed claim ends it with the success event, and a confirmed refund of the counterparty ends it on the
    role's path after a lost claim, in each of the four roles;
  - the 30-day limit ends it with the failed event and nothing sent;
  - a restart in between resumes the care, and an unreadable gate or read does not end it;
  - no fee raise without a new block, and none stops at the old `end_at`;
  - the UTXO v2 maker claim is sent again with its bytes unchanged;
  - the Tendermint gate answers by each module state and the height threshold, and an unreadable record counts as
    "not yet";
  - a v2 search with undetermined reads goes on past an hour with growing pauses, and a v2 refund step with
    undetermined reads still ends at about an hour;
  - while a race is open, the pauses of claim care stay at their interval past one hour and past 24 h after the
    lock;
  - `recover_funds_of_swap`, v1 and v2, run on a swap in each 30-day end state, does what that state needs: it
    claims, refunds or reports that nothing is left, and sends nothing twice;
  - the Tendermint taker's search: it does not end at the gate's answer; it ends on a final refund only from the
    maker lock time on, with the new text; an undetermined look keeps it; a claim found gives the secret and is
    confirmed; the 30-day end keeps the recovery text; the pauses grow.
- B:
  - a tip older than the threshold refuses the start on either node and for either coin, with the text;
  - a new maker order on a stalled coin starts paused; a maker order whose coin stalls later is paused, not
    cancelled, its requests are declined, and it is announced again once the coin moves;
  - a taker order on a stalled coin is refused with the advice of the kind;
  - the override moves the threshold; a fresh tip starts the swap, and one host with a fresh tip is enough;
  - a failed or implausible measurement uses the family default, and a coin with neither uses the floor;
  - many requests within 60 s cause one tip read per coin;
  - a coin with silent hosts shows its own kind, not the stall kind; a first ask with an empty cache waits for
    the read, and a failed first read leaves the coin's answer standing;
  - the stale-tip warning appears in each wait of decision 11 and changes nothing in it.
- C: each rewritten wait doubles to one hour with nothing ahead, is set back by a change, keeps a round at its
  deadline, and caps a coin's answer at one hour; a claim wait does not double while a race is open.
- Lab:
  - after A1: a claim during a stall on a UTXO test chain with the fee raise on, one raise per new block;
  - after A2: a v2 swap whose claim is sent again;
  - after B2: a stalled-coin start refusal.
