# Plan: the care of an own claim ends by chain time, and no swap starts on a stalled coin

**Status:** planning — **Last reviewed:** 2026-12-29

**CRD:** Reloaded-original, clean side, dated status notes only (no cleared sentence is edited): ch.51 §51.6M
(legacy claim care, R133, R138 and the fee raise notes) and the R100 item 9 note; ch.52 R19 and R33 (v2 own-claim
confirmation); ch.18 (the Tendermint refund gate); ch.60 (the start refusal). No reference input is needed: no
message, record or RPC answer that other implementations read changes.

> **Context.** A swap node cares for the claim it sent: it reads the claim's confirmation, sends it again and,
> where the coin allows, raises its fee. For a legacy maker and for both roles of a v2 swap this care ends at a
> wall-clock deadline, the node's own payment lock plus 3,700 seconds. That deadline is not tied to the moment the
> counterparty can take the claimed payment back, which the claimed coin's chain time and the counterparty's lock
> decide; on a slow or stalled chain the two drift apart. Separately, nothing stops a swap from starting on a coin
> whose chain has produced no block for a long time. The changes below are the maintainer's decisions of
> 2026-12-29, for 0.7.0, for every coin family.

## Decided (maintainer's decisions of 2026-12-29)

1. Part A first, then Part B.
2. v2 cares for its own claim as v1 does: every v2 claim is sent again like a v1 claim, and its fee is raised
   wherever the transaction allows it: EVM in both roles, and the UTXO v2 taker claim, built replaceable like v1's
   `claim_replaceable`. The UTXO v2 maker claim is only sent again, because the taker's signature fixes its fee.
3. No end by the wall clock, as in v1's taker claim care and refund gates: the care goes on until a chain fact ends
   it, or the user stops the swap. Which chain fact gives up the care is open (see *Open*).
4. The block time used by Part B is measured for every family, as EVM already measures it: the time of the newest
   block minus the time of the block K below it, divided by K. Fixed defaults apply only where the measurement fails:
   TRON 3 s, Solana 0.4 s, Sia and UTXO over a native daemon 600 s. A per-coin override wins over both.
5. A claim fee is raised only after a new block: a raise needs the chain height to have moved since the previous
   raise (v1 and v2).
6. The v1 watcher is not changed in this plan.
7. A Tendermint coin gets a refund gate of its own, by the HTLC's expiry height read from the module, in step A1;
   A2 uses it as well. Today the family has the default wall-clock gate (lp_coins_traits.rs:727).
8. The stalled-coin check of Part B is made when an order is placed, by the maker and by the taker, and when a swap
   starts. A maker order whose coin stalls after it was placed is paused and its matching refused, through the
   existing pause of a coin that is not ready.

## Open

- **The give-up end of Part A** waits for a maintainer decision. The decision follows an analysis of all swap and
  watcher waits, so that v1 and v2 share one set of principles and every exception has a reason. On a healthy chain
  the end as written comes earlier than today's: the counterparty's lock of a v1 maker claim is about the start plus
  L, while today's end is the start plus 2L plus 3,700 s. The options under review:
  - (a) the later of today's end and the chain-time end;
  - (b) as the v1 taker does: no give-up; the care goes on until the claim is confirmed or the counterparty's refund
    is seen confirmed;
  - (c) the end as written in Part A.
- **The fee raise schedule under the new end** follows the decision above. Today the schedule's half point lies
  halfway between the send of the first variant and `refund_at`, the counterparty's refund time by the wall clock
  (claim_fee_raise.rs:17-18, :102), and raising ends at the stage deadline (`end_at`). Under (a) and (c), `refund_at`
  stays the counterparty's lock time, and raising ends at the give-up end. Under (b) there is no `end_at`, and the
  half point keeps `refund_at`. Raising goes on at the late pace until the care ends.

## Part A — own-claim care ends by chain time

**Rule.** The node cares for one transaction: its own claim of the counterparty's payment, on the claimed coin. That
coin is the taker coin for a maker and the maker coin for a taker, in v1 and in v2. The care starts when the claim is
first sent; after a restart it resumes at the recorded claim. It ends in one of two ways.

- **Done.** The claim, or a variant of it, has the claimed coin's required confirmations: the confirmations the swap
  set for that coin. The existing success event follows.
- **Given up** (the end itself is open, see *Open*; the text below is option (c)). Each round, the claimed coin's
  refund gate is asked about the counterparty's payment: `SwapOps::can_refund_htlc` with that payment's lock time.
  The gate counts the claimed coin's chain time against that lock, not the time since the claim. The care is given
  up at the first answer "can refund now" while the claim does not yet have its required confirmations. The
  existing end events follow.

Until either end, the recorded claim is sent again each round. Where the coin allows it, its fee is raised, at most
once per new block of the claimed coin. A gate that cannot be read counts as "not yet". A restart reaches the same
end, because both ends are chain facts.

**Where (dev b15da221a):**

| Site | Today | Change |
|---|---|---|
| v1 maker, `confirm_taker_payment_spend` (maker_swap.rs:1940, `ClaimWait.deadline` :1949) | `maker_payment_lock + 3700` by the wall clock (:591) | the rule, on the taker coin with `taker_payment_lock` |
| v1 maker, the fee raise's `end_at` (claim_fee_raise.rs:101) | the stage deadline | the same end |
| v1 maker, refund step's "claim found, not confirmed" cap (maker_swap.rs:2511) | `wait_refund_until()` | the same end |
| v1, both roles, the fee raise schedule (claim_fee_raise.rs:16-21) | by the clock only | also needs a height above the one at the previous raise |
| v2 maker, `TakerPaymentSpent` (maker_swap_v2.rs:2403) | `max(own lock, entered) + 3700` (swap_v2_common.rs:237); resend only after a failed mined claim, EVM only | the rule with the taker payment's lock; v1's resend; EVM fee raise |
| v2 taker, `MakerPaymentSpent` (taker_swap_v2.rs:2866) | the same, with the taker's own lock | the rule with the maker payment's lock; v1's resend; fee raise for EVM and for UTXO with a replaceable claim |
| v1 taker, `confirm_maker_payment_spend` (taker_claim.rs:988) | no deadline | the new-block condition of the fee raise only |

**Per family, the chain time the rule reads** (the existing refund gates): UTXO, BCH, QTUM, QRC20, SLP: agreed median
time past; ZHTLC: its refund gate; EVM and TRON: the newest block's time; Sia: the median timestamp; Solana: its
chain-time gate; Tendermint: the new gate of decision 7. A family whose gate is the default wall-clock one is listed
in the PR and not changed here.

**The Tendermint refund gate (decision 7).** The chain refunds an expired HTLC by itself (CRD ch.18). The gate reads
the counterparty's HTLC from the module. It answers "can refund now" when the HTLC is expired or refunded, or when
the current height has reached its expiry height. It answers "not yet" below that height. A record that cannot be
read counts as "not yet". The gate's ask carries only a lock time, so the PR settles how the ask names the HTLC.
Every existing caller of the gate for a Tendermint coin follows the new answer, and the PR lists those callers.
Among them is the bound of the taker's search for a claim read from the HTLC record (ch.18, status note of
2026-12-29). Each of them gets a dated status note.

**The UTXO v2 taker claim** is built with a replaceable sequence where the coin sets `claim_replaceable`, as the v1
claim is; it is the taker's own transaction, so the peer is not involved.

## Part B — no swap starts on a stalled coin

**Rule.** Tip age is the current time minus the timestamp of the coin's newest block, read from the coin's hosts with
the policy of the chain-time readiness check (`chain_time_ready_at`, swap_evidence/readiness.rs:1007). The newest
timestamp among the hosts that answer counts. A coin is stalled when its tip age is above
`max(15 × block time, 600 s)`, or above the coin's own override. The user sees `COIN: no new block for N min`.

**Where it is checked (decision 8).** A stalled coin becomes one more reason why the coin is not ready. It is a new
kind of the not-ready answer (`NotReadyKind`, swap_evidence/readiness.rs:228), with the user text above. For a
family whose `swap_evidence_ready` is the default (lp_coins_traits.rs:1324), the check is added next to that call,
in the same functions, so every family follows it. Because the existing pause of a coin that is not ready already
uses that answer (lp_ordermatch/evidence_pause.rs), each of these places follows it:

- the maker's new order starts paused (`new_maker_order_starts_paused`, ordermatch_trading.rs:4171);
- the maker's orders on a coin that stalls later are paused by the round of the check loop
  (`refresh_maker_pauses`): no keep-alive, and they are announced again once the coin moves. They are never
  cancelled;
- the maker declines a taker's request for such an order without an answer (`pair_not_ready`,
  ordermatch_trading.rs:2728);
- the taker's `buy`/`sell` is refused (ordermatch_trading.rs:3401);
- a taker swap stops before its fee (taker_swap.rs:2587).

The swap-start gates of both nodes (`maker_swap_start` and `taker_swap_start`, ordermatch_trading.rs:1088 and
:1267) check both coins as well. The v2 starts are covered by the same gates, or the PR lists the v2 place that
needs its own check.

**Block time (decision 4).** EVM keeps its measurement (eth_node_capability.rs:975-999, `measured_block_time` :280),
with K = 1,000 (`BLOCK_TIME_SPAN`, :73). Every other family gets the same measurement with the same K from two
block-time reads: the newest block and the block K below it. A chain lower than K blocks has no measurement. Each
family's PR first checks that its API returns an old block's time:

- UTXO over Electrum: block headers by height;
- UTXO native: `get_block_timestamp`;
- TRON: block by number;
- Solana: block time of a slot; a slot without a block time is a failed read;
- Sia: block by height;
- ZHTLC: `block_time`;
- Tendermint: `block_time`.

A result is a failed measurement, for every family, EVM included, when either of these holds:

- it is not a positive finite number;
- it is above 10 times the family default of decision 4 (for a family without one, the coin's `avg_blocktime`).

A failed measurement uses the family default of decision 4, or `avg_blocktime` where the family has none. A
measurement uses only block times up to the newest block, so a stall after that block does not change it. The
600 s floor of the threshold covers a result that is too small.

**Override.** A per-coin `stalled_tip_secs` (name settled in the PR), read like `fee_estimate_cache_secs`: the coin's
own value, then its platform's entry. An invalid value fails activation.

## Steps (one PR each)

1. A1: v1 maker and the Tendermint gate. It covers:
   - the chain-time end of the stage, of the fee raise and of the refund-step cap, once *Open* is decided;
   - the new-block condition of the fee raise for both v1 roles;
   - the Tendermint refund gate of decision 7.
2. A2: v2, both roles: the chain-time end and v1's resend of the recorded claim.
3. A3: the v2 fee raise: EVM in both roles and the UTXO v2 taker claim built replaceable, with the new-block
   condition.
4. B1: the block-time measurement and the tip-age read per family, with the override.
5. B2: the stalled-coin reason in the readiness answer, followed by the order placement of both roles, the maker's
   pause, the matching and both start gates, with the user text.

## Tests and lab

- A: a scripted chain whose time stops short of the counterparty's lock keeps the care going past the old
  wall-clock deadline; the give-up end decided under *Open* ends it with the existing end events; a restart
  in between resumes the care; an unreadable gate does not end it; no fee raise without a new block; the UTXO v2
  maker claim is sent again with its bytes unchanged; the Tendermint gate answers "not yet" below the expiry height
  and "can refund now" at it, and an unreadable record counts as "not yet".
- B: a tip older than the threshold refuses the start on either node and for either coin, with the text. A new
  maker order on a stalled coin starts paused. A maker order whose coin stalls later is paused, not cancelled, its
  requests are declined, and it is announced again once the coin moves. A taker order on a stalled coin is refused.
  The override moves the threshold. A fresh tip starts the swap, and one host with a fresh tip is enough. A
  non-positive or implausible measurement falls back to the family default.
- Lab: a claim during a stall on a UTXO test chain with the fee raise on, one raise per new block (after A1); a v2
  swap whose claim is sent again (after A2); a stalled-coin start refusal (after B2).
