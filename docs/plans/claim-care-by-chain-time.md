# Plan: the care of an own claim ends by chain time, and no swap starts on a stalled coin

**Status:** planning — **Last reviewed:** 2026-12-29

**CRD:** Reloaded-original, clean side, dated status notes only (no cleared sentence is edited): ch.51 §51.6M
(legacy claim care, R133, R138 and the fee raise notes) and the R100 item 9 note; ch.52 R19 and R33 (v2 own-claim
confirmation); ch.60 (the start refusal). No reference input is needed: no message, record or RPC answer that other
implementations read changes.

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
3. No end by the wall clock, as in v1's taker claim care and refund gates: the care goes on until the chain time is
   read and the counterparty's refund is possible, or the user stops the swap.
4. The block time used by Part B is measured for every family, as EVM already measures it: the time of the newest
   block minus the time of the block K below it, divided by K. Fixed defaults apply only where the measurement fails:
   TRON 3 s, Solana 0.4 s, Sia and UTXO over a native daemon 600 s. A per-coin override wins over both.
5. A claim fee is raised only after a new block: a raise needs the chain height to have moved since the previous
   raise (v1 and v2).
6. The v1 watcher is not changed in this plan.

## Part A — own-claim care ends by chain time

**Rule.** The care of the node's own claim ends when the counterparty's refund of the claimed payment is possible on
the claimed coin by that coin's chain time, and the claim has not been confirmed for the required confirmations
after that: the claimed coin's refund gate (`SwapOps::can_refund_htlc` with the counterparty's lock) answers "can
refund now". Until then the recorded claim is sent again and, where allowed, its fee raised, once per new block at
most. A gate that cannot be read keeps the care going. A restart reaches the same end, because the end is a chain
fact.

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
chain-time gate; Tendermint: the HTLC's expiry height, read from the module (the chain refunds by itself, CRD ch.18).
A family whose gate is the default wall-clock one is listed in the PR and not changed here.

**The UTXO v2 taker claim** is built with a replaceable sequence where the coin sets `claim_replaceable`, as the v1
claim is; it is the taker's own transaction, so the peer is not involved.

## Part B — no swap starts on a stalled coin

**Rule.** Tip age is the current time minus the timestamp of the coin's newest block, read from the coin's hosts with
the policy of the chain-time readiness check (`chain_time_ready_at`, swap_evidence/readiness.rs:1007). The newest
timestamp among the hosts that answer counts. A coin is stalled when its tip age is above
`max(15 × block time, 600 s)`, or above the coin's own override. Both nodes check both coins when the swap starts (the
gates `maker_swap_start` and `taker_swap_start`, ordermatch_trading.rs:1088 and :1267), and the taker also when it
places the order. A stalled coin does not cancel an order. The user sees `COIN: no new block for N min`.

**Block time (decision 4).** EVM keeps its measurement (eth_node_capability.rs:975-999, `measured_block_time` :280).
Every other family gets the same measurement from two block-time reads, the newest block and the block K below it.
Each family's PR checks first that its API returns an old block's time: UTXO over Electrum (block headers by
height), UTXO native (`get_block_timestamp`), TRON (block by number), Solana (block time of a slot), Sia (block by
height), ZHTLC (`block_time`), Tendermint (`block_time`). Where the read fails, the default of decision 4 applies;
where a family has none, the coin's `avg_blocktime`.

**Override.** A per-coin `stalled_tip_secs` (name settled in the PR), read like `fee_estimate_cache_secs`: the coin's
own value, then its platform's entry. An invalid value fails activation.

## Steps (one PR each)

1. A1: v1 maker — the chain-time end (stage, fee raise end, refund-step cap) and the new-block condition of the fee
   raise for both v1 roles.
2. A2: v2, both roles — the chain-time end and v1's resend of the recorded claim.
3. A3: v2 fee raise — EVM in both roles and the UTXO v2 taker claim built replaceable, with the new-block condition.
4. B1: the block-time measurement and the tip-age read per family, with the override.
5. B2: the start refusal at both gates and at the taker's order placement, with the user text.

## Tests and lab

- A: a scripted chain whose time stops short of the counterparty's lock keeps the care going past the old
  wall-clock deadline; chain time past the lock plus confirmations ends it with the existing end events; a restart
  in between resumes the care; an unreadable gate does not end it; no fee raise without a new block; the UTXO v2
  maker claim is sent again with its bytes unchanged.
- B: a tip older than the threshold refuses the start on either node and for either coin, with the text; the
  override moves the threshold; a fresh tip starts the swap; one host with a fresh tip is enough; a failed
  measurement falls back to the family default.
- Lab: a claim during a stall on a UTXO test chain with the fee raise on, one raise per new block (after A1); a v2
  swap whose claim is sent again (after A2); a stalled-coin start refusal (after B2).
