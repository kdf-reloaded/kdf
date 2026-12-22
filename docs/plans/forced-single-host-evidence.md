# Plan: forced single-host evidence for swaps

**Status:** in progress (the refund part of section 6 is built for legacy and version-two swaps; the flag and the order-book mark are to be discussed, and no code for them may start before that discussion ends) — **Last reviewed:** 2026-12-20

> **To be discussed.** This plan is a design proposal for discussion with wallet
> maintainers, market makers and the maintainer. The refund part of section 6
> was decided on 2026-12-19. Every other part of it, including whether to do
> it at all, is open. It changes the safety rule of CRD ch.51 R100, so it
> goes through a design review before any code.

## Summary

**The idea.** A swap step that refunds or that uses the swap's secret acts only
on chain reads that two nodes on two distinct hosts agree on (CRD ch.51 R100).
When a coin is activated with two or more hosts and fewer than two of them
answer, Reloaded refuses to start a swap with it, pauses its maker orders, and
lets a running swap wait. This plan
adds an explicit, per-order and per-swap opt-out, `force_single_host_evidence`:
for a swap that sets it, a read that gets an answer from only one host is
taken on that answer.

**Why.** One case blocks swaps today although the chain itself is healthy: an
outage, where one of two listed servers refuses connections for hours.

A coin whose server list names only one host is not such a case under the
default settings. The node setting `swap_evidence_allow_single_host` is on
unless it is set to `false`, and it makes that one host the trusted node (R100,
status note of 2026-11-24). In the coins repository, 16 of 145 Electrum server
lists name one host (commit `d100d76a`, checked on 2026-12-18). These coins are
blocked only on a node that turned the setting off.

The existing ways out are:

- the per-coin activation field `swap_evidence_node`, or a native daemon (R100
  items 2 and 6);
- activating the coin with a list that names only the answering host, which the
  setting above then trusts.

All of them act at the coin's activation and hold for every swap of the coin.
The user of a wallet application usually cannot change them, and no way exists
to decide for one order or one swap. A wallet can, however, offer a checkbox.

**The scenario.**

1. A maker whose coin has only one answering host places an order with
   `force_single_host_evidence`. The order is published with a mark that says
   so for that coin.
2. A taker's wallet shows the mark. A taker that sees two hosts for the coin
   takes the order with its normal rule. A taker that sees only one host can
   join by setting the same flag on its own request; it announces nothing.
3. Each side applies the flag only to its own reads, and only where fewer than
   two hosts answer. Everything else in the swap stays as today.

**Division of responsibility.** Reloaded provides the mechanism and accurate
information. The wallet decides how the choice is offered (wallet-wide, per
coin or per swap), which warnings are shown, and whether limits such as amount
caps apply.

**The first part.** Refunds through one host (section 6) need no flag. They
were decided on 2026-12-19 and are built first.

## 1. Background: what one side can and cannot change

R100 decides only which chain answers a node acts on. No message between the
nodes and no transaction that a peer validates changes. So each side can set
the flag for itself, without the counterparty's consent.

Both sides read both chains, though:

| Read | Taker | Maker |
|---|---|---|
| The counterparty's payment state | maker payment, before the taker pays | taker payment, before the maker claims it |
| A claim | none: the secret proves itself by its hash | covered by the row above |
| The own refund (not spent, chain time at the lock) | on the taker's own coin | on the maker's own coin |
| The check at the swap start | both coins | both coins (and maker orders pause) |

Consequences:

- When both sides use the same server list, as wallet users usually do, a flag
  set by one side alone does not make the swap possible. The other side refuses
  at the swap start, before any payment. It fails early and harmlessly.
- One side's flag helps on its own only when the shortage exists in that
  side's view alone: the counterparty runs a full node of its own, has extra
  servers, or the outage affects only the forcing node's network.
- Hence the flag works best as an **offer** that the counterparty can join or
  pass, which is what the order-book mark in section 3 provides.
- A swap whose counterparty loses a host while the swap runs waits and may end
  in refunds after the lock times. That exists today, with or without the flag.

## 2. Meaning of the flag (the Reloaded part)

1. **Off unless asked.** Without the parameter every swap behaves exactly as
   today. Wallets that do not know the parameter change nothing.
2. **Missing answers only.** The flag applies to a read only when fewer than two
   hosts answer it. When two hosts answer and disagree, the read stays
   undetermined, as R100 items 3 and 8 say. The flag never settles a
   contradiction.
3. **Only where needed.** The flag applies per coin of the swap: a coin with two
   answering hosts keeps the two-host agreement even in a forced swap.
4. **Unchanged checks.** A secret is still proven by its hash, and the chain still
   refuses an early refund or a spend of a spent output.
5. **Where it is set.** `buy`, `sell`, `setprice` and `update_maker_order` get an
   optional boolean `force_single_host_evidence`. A maker order passes it to every
   swap started from it. An activation-level default per coin is optional and
   only a convenience. This one parameter covers all three wallet choices:
   per swap, per coin, wallet-wide.
6. **Persistence.** The swap's saved record keeps the flag. A restart and the
   recovery status follow the same rule as the running swap. Refunds have
   their own rule, in section 6.
7. **Traceability.** Each forced read logs one WARN line naming the coin and
   the host. The swap status shows whether the swap ran forced and on which
   host.

## 3. The order-book mark (the offer)

- A maker order that sets the flag carries a mark for the affected coin. The
  natural carrier is a capability word in the coin's protocol information (CRD
  ch.59 §59.4A), which relays pass on unchanged and readers that do not know
  the key ignore.
- §59.4A.4 limits capability words to coins whose chapter binds one, because
  not every coin family's counterparts tolerate the extra bytes. The mark
  therefore starts with the UTXO family. Every further family needs its own
  compatibility check first.
- A capability word normally declares something the counterparty must have.
  This mark declares weaker checking instead, so its rule text needs its own
  wording and must not change what a node requires of its counterparts.
- Today a coin builds its protocol information once per coin, not per order.
  A mark for single orders needs the order to add to those bytes, or the mark
  holds for every order of the coin on that node. This is open.
- Ch.59 D5 records two decisions that this section would revisit: the
  capability word is regarded as temporary and is not meant to grow into a
  general flag, and the order-book answer carries no capability flag.
- The taker side announces nothing. A taker's choice to force stays on its own
  node and never appears in a message.
- `orderbook` and `best_orders` answers show the mark as a per-order field, so a
  wallet can label forced orders, hide them, or offer to join.
- An optional node or order setting can refuse to match forced orders. Because
  the mark cannot be verified, the setting means "no counterpart that announces
  forcing", nothing more.

## 4. What stays in the wallet

- Whether to offer the choice, and at which level (wallet-wide, per coin, per
  swap).
- Warnings and their wording. The minimum guidance in the API documentation:
  never turn the flag on silently, and show the risk at the moment of the
  choice.
- Limits such as an amount cap for forced swaps.
- Whether forced orders are shown, labeled or hidden.

Reloaded supports these choices with information: which coins have fewer than
two answering hosts now, which orders carry the mark, and whether a swap ran
forced. A node's own refusal at the swap start already names the coin and the
cause. The counterparty's cause is not visible: a maker whose coin is not ready
does not answer a request, and no message says why. Showing the user that
forcing on the own side is not enough would need new information between the
nodes, which is open.

## 5. Risks

- **Who carries the risk.** The forcing side takes a single host's answers
  without a cross-check. It can lose funds if that host answers wrongly, in
  the cases R100 was written for. The counterparty's own reads keep their
  rule; the most it suffers from the other side's flag is a delay until its
  refund.
- **The mark is public.** An announced offer tells every reader of the order
  book how that node reads a coin. The design keeps the taker side silent for
  this reason, leaves amount caps to the wallet, and keeps contradictions
  undetermined.
- **Silent wallet defaults.** A wallet could turn the flag on for every swap
  without telling its users. Reloaded cannot tell this from an informed choice,
  since the same wallet controls the node's configuration. The narrow meaning
  of section 2 and the traceability of item 7 limit and expose this; the rest
  is the wallet's responsibility.
- **Header checks.** Reloaded validates block headers (CRD ch.37) only for a
  coin whose entry turns that on, and no entry of the coins repository does
  (commit `d100d76a`). So header validation protects no forced swap today. It
  could become a condition for the flag once coins use it.

## 6. Manual refunds always go out through one host

**Decided on 2026-12-19 (maintainer).** This section is decided and is the
first work of the plan. The other sections stay open.

1. *Scope of the first work.* Manual refunds through one host, as described
   below, and automatic refunds through one host, but only after their normal
   wait has run out.
2. *Swap kinds.* Legacy swaps first. Swaps of version two follow in a second
   PR.
3. *Which reads.* A read on the way to the refund of the node's own payment
   is taken on one answer only when fewer than two hosts answer. Hosts that
   disagree, and tips that differ too much, leave the read undetermined. A
   step that claims with the secret keeps two agreeing hosts.
4. *The record.* No swap event is added, and the answer of
   `recover_funds_of_swap` is unchanged. The entry of the recovery record
   gains one optional member that says the refund was sent on one host's
   answer. The entry gets `confirmed_at` only under the normal rule.
5. *The follow-up.* While the node runs, a background check looks for the
   refund every 15 minutes under the normal rule and sends it again when it
   is not found. It is taken up again after a restart and ends 30 days after
   the lock time.
6. *Families.* Every coin family that follows R100, EVM included.
7. *The node setting.* `swap_evidence_allow_single_host: false` does not keep
   a coin out of this route. The documentation of the setting says so in one
   sentence.
8. *How an automatic refund ends the run.* The run ends with its
   refund-failed event as today, and the event names the refund that was
   sent. `recovered_later` shows the refund once it is confirmed under the
   normal rule, and not before.
9. *Status.* The PR that builds this part changes the status line of this
   plan.

**The case.** A swap ran with the normal rule. During the swap a coin lost its
second host, the refund reads stayed undetermined, and the swap ended with its
refund-failed event at its refund deadline (R100 item 9 and its status notes).
Today `recover_funds_of_swap` makes one attempt of the refund with fresh reads
under R100, and an undetermined read builds no refund. The fix is to add a
node on a second host or to set `swap_evidence_node` first. A wallet user can
do neither.

**The rule.** A refund started by `recover_funds_of_swap`, on a swap that ran
without the flag, is built and sent on the answer of one host when fewer than
two answer. This is fixed behavior: no parameter turns it on, and none turns
it off. A coin with a trusted node or the operator's own daemon reads as
today.

**Why no parameter is needed.** A wrong answer of a single host before the
send leads only to a refund that the chain itself refuses: the chain accepts
no refund of an output that is already spent, and none before the lock time.
The counterparty is not affected. On an EVM chain such a refused refund is
still mined and still costs its fee, for example one sent before the lock
time has passed on the chain. That fee is spent by the person's own call.

**Three built-in limits.** They are part of the behavior, not options.

1. *Refunds only.* A step that reveals or uses the swap's secret keeps two
   agreeing hosts, also in a manual call. For the maker that is the claim of
   the taker payment.
2. *Too few answers only.* Two hosts that answer differently leave the read
   undetermined, as in section 2.
3. *Only toward the send, and only for the node's own payment.* One answer is
   taken only where it lets the refund be built and sent. One answer that
   would end the attempt with a conclusion about the payment (not sent,
   already spent, already refunded) leaves the read undetermined, as today.
   The maker's look at the taker payment before its refund (ch.51 §51.6A)
   keeps two agreeing hosts, because it reads the counterparty's payment.

**Sending, not concluding.** The relaxed read covers building and sending the
refund. It does not cover the conclusion that the payment is refunded.

- The refund is sent through any answering host.
- A manual recovery writes no event to the saved swap. Its outcome is an
  entry in the swap's recovery record (ch.51 §51.6H), which
  `my_swap_recovery_status` answers. An entry of a refund sent this way says
  so.
- The entry counts as confirmed only when the refund transaction is seen
  confirmed under the normal rule: two agreeing hosts, the trusted node, or
  the operator's own daemon.
- Until then the recovery status shows a state such as "refund sent, not yet
  independently confirmed", and the swap stays recoverable.
- The node sends the refund again at intervals and keeps checking. A later
  call or a restart takes it up again.
- A wallet can show "refund sent, waiting for confirmation" instead of success.

The reason for the strict conclusion: a success that rests on one host's
answer could keep the user from trying again while the payment is still open
to the counterparty's claim. A taker payment stays claimable with the secret
after its lock time, until it is refunded.

**Feasibility: high.** The call already reaches the refund through the R100
reads, so the change is in the read that decides "agreed or undetermined" for
a manual refund. The recovery record already holds each attempt with its
transaction, and a repeated call can send a recorded transaction again
(ch.51 §51.6J). The new part is the state between sending and conclusion:
the mark on the entry, the follow-up until the confirmation, and the answer
of the call. Today the call answers `RefundedMyPayment` as soon as the refund
is broadcast.

**Automatic refunds: the same route, after the normal wait.** The refund
that a swap sends by itself keeps the normal rule for its normal wait. When
that wait has run out, it takes the one-host route in place of the
refund-failed ending at the refund deadline: sent on the answer of one host
when fewer than two answer, and concluded only under the normal rule.

- *Gain.* A refund whose reads cannot be agreed usually completes on its own,
  instead of ending with the refund-failed event and waiting for a manual
  call.
- *Cost.* On an EVM chain a refund that the contract rejects is still mined
  and still costs gas, for example a refund sent before the lock time has
  passed on the chain. A manual call spends that fee by a person's decision.
  An automatic path spends it unattended, and again at each repeat.
- *Why only after the wait.* During its normal wait the swap can still get a
  second answering host and refund under the normal rule, at no such cost.
- *How the run ends.* The run adds no event for this. When the one-host
  refund is accepted, the run still ends with its refund-failed event, whose
  text names the sent transaction and says that it waits for a confirmation.
  The entry of the recovery record and the follow-up carry the conclusion, as
  for a manual refund. The answer member `recovered_later` leaves out an
  entry that was sent on one host's answer and is not confirmed. A run that
  gets no answer at all at that point ends as today.

The manual call stays the fallback for swaps that are no longer running:

- swaps that ended without their funds back;
- swaps that the node does not take up at start: older than the start-up
  window, with a coin that is not active at start, or with a coin whose
  servers changed. The exact limits depend on the design of the automatic
  path;
- swaps imported from another device.

The manual call also serves a user who wants the refund now and not at the
next automatic repeat, and existing wallets keep calling it. A running swap
still refuses the call, as today.

**Open points for this part.**

- How wallets display the state between sending and conclusion.
- How the automatic route fits the swap-recovery-retry switch (plan
  `swap-recovery-retry-switch`), which also repeats a recovery without a
  manual call.

## 7. Proposed order of work

1. Refunds through one host (section 6, decided): manual refunds and
   automatic refunds after their normal wait, with the state between sending
   and conclusion. Legacy swaps in one PR, swaps of version two in a second.
   The legacy part is built (CRD ch.51, status note of 2026-12-19 at the end
   of §51.6G). The part for swaps of version two is built too (CRD ch.52,
   status note of 2026-12-22 after R34).
2. The flag on orders and swaps (section 2), with the saved record, the log
   line and the status fields: one PR.
3. The order-book mark, the refuse setting and the answer fields (section 3),
   for the UTXO family: one PR, after the family check.
4. Further families, each after its own compatibility check.

Each PR carries its CRD text (ch.51 R100 status note; ch.59 for the mark) and
lab rows.

## 8. Questions for the discussion

1. Should Reloaded offer the flag at all, or only the refund rule of
   section 6?
2. Is the parameter name `force_single_host_evidence` right?
3. Should a maker's mark be visible to everyone, or only to takers who ask for
   forced orders?
4. Should Reloaded ship a refuse setting, or leave all filtering to wallets?
5. Should header validation later become a condition for the flag? No coin of
   the coins repository uses it today.
6. Which wallets would offer it, and at which level?
7. Is the flag still needed next to the existing ways out named in the summary?
8. May the order-book answer show the mark, although ch.59 D5 decided against
   a capability flag there?
