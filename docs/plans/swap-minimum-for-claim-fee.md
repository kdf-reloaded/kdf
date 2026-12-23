# Plan: a swap is large enough for its claim fee

**Status:** in progress (scheduled for 0.6.0; the setting, the effective minimum and part 2 built in PR #689, part 1 in PR #696) — **Last reviewed:** 2026-12-22

**CRD:** ch.60 R60.6.7 and R60.6.8 (Reloaded-original rules), by dated notes only; no cleared sentence is edited.
Clean side.

> **Context.** On UTXO coins the fee of a swap's claim is paid out of the claimed amount. When the network's fee rises
> during a swap, a raise of the claim's fee stops at 10 % of that amount
> ([legacy-claim-finality-and-fee-raise](legacy-claim-finality-and-fee-raise.md), part 4). A swap that is too small for
> its claim fee can therefore end with a claim no node takes. The remedy is not to start such a swap.

## What exists

- A coin with a fixed `txfee` has a minimum trading volume of at least 10 times the fee of a claim (R38.6.6e). A coin
  with `txfee` 0, whose fee is read from the network (BTC and 15 more entries of the coins file), has 10 times its dust
  limit only.
- The pre-trade check (R60.6.7, setting `pre_trade_spend_check`) wants the smallest trade of an order to cover the
  current claim fee plus the dust limit, once. It runs for new and updated own orders and for `trade_preimage`.
- A maker order without its own minimum gets 10 times that amount (R60.6.8, setting `spend_safe_min_volume`).
- An order that stays open is not checked again (R60.6.7 item 5).

## Decided (2026-12-21)

1. The limit is a multiple of the coin's current claim fee: **40 times**, for UTXO coins whose fee is read from the
   network. The fee rate can then rise about 6.5 times before a replacement reaches the 10 % cap (the claim is priced
   at 496 bytes and is about 304 bytes long). In Bitcoin's median block fee rates of three years, in steps of 12
   hours, fewer than 0.4 % of the steps rose more. The smallest BTC amount is about 0.0004 BTC at 2 sat/vB and 0.005
   BTC at 25 sat/vB.
2. Coins with a fixed `txfee` do not change.
3. Orders that stay open are part of the plan (part 2).
4. The multiple is a setting, `min_volume_claim_fee_multiple`, a whole number, 40 when absent. 0 turns this limit off
   and leaves today's check (claim fee plus dust). It can stand in MM2.json for all coins of decision 1 and in a coin
   entry for that coin; the coin entry wins. An order carries no fee field, so an exception per order is not part of
   the plan.
5. An open order whose whole available volume is below the limit leaves the order book until fees have fallen (part 2).
6. *Added later on 2026-12-21.* A `min_volume` below the limit is not refused, in a new order or in an update: it stays
   the order's own minimum and the effective minimum is published. The desktop wallet's automatic price update sends a
   minimum of 10 % of the order with each new price, and the market-making bot can be set to a percentage; refusing them
   would leave old prices in the order book or make the bot cancel its order.
7. *Added later on 2026-12-21.* For a taker order (`buy`, `sell` and the taker preview) the whole volume is compared with
   the limit, not the smallest trade: a taker's request is matched for its whole amount, and a taker order without its
   own minimum has the plain coin default (0.0001 BTC), which is below the limit at any fee rate above about 0.5 sat/vB.
8. *Added later on 2026-12-21.* For a coin with this limit, the check of R60.6.7 item 3 (claim fee plus dust) compares the
   whole volume of a taker order and the effective minimum of a maker order, for the same reason. From about 19 sat/vB
   it would otherwise refuse every BTC `buy` without a minimum. Coins without the limit keep that check as it is.

## The setting

- MM2.json: read at the start of the node. A value that is not a whole number of 0 or more gives the default and one
  warning.
- Coin entry: read at activation; such a value refuses the activation with an error that names the key, as other coin
  settings do. On a coin with a fixed `txfee` the limit applies only when its own entry carries the key.
- A value from 1 to 9 is accepted with one warning: the claim of the smallest swap then costs more than 10 % of it from
  the start.
- The coins file of the project carries no value: a published one would override what a user set in MM2.json.
- `pre_trade_spend_check: false` turns the whole check off, this limit and part 2 included. `spend_safe_min_volume:
  false` does not: it only takes back the raised default of R60.6.8.
- It is described next to the two existing settings and in `docs/GLEEC_COMPATIBILITY.md`, as `docs/COMPAT_SWITCHES.md`
  asks. With part 2 `pre_trade_spend_check` changes what peers see (the published minimum, and whether an order is
  published), so its description, its row in that document and R60.6.7 item 7 (by note) say so.

## The limit of a coin and the minimum of an order

- **One effective limit per coin.** It rises at once with the claim fee and falls only when the computed limit has
  dropped to half of it. The published minimum and the hiding of part 2 both use it, so an order near the limit does
  not flip.
- **Two minimums per order.** The order's *own minimum* (given by the user, or the default) is stored and never changed
  by this plan. The *effective minimum* is the larger of the own minimum and the limit; it is published and used for
  matching. The places that cancel an order whose available volume is below its minimum (the balance checks and the
  restart) keep using the own minimum: a raised limit must not cancel an order.
- **Per leg.** The limit applies to each leg; the one of the rel coin is divided by the order's price. A new price
  computes the effective minimum again.

## Part 1: new and updated orders

*Order of the work:* the setting, the effective minimum and part 2 come first, in one PR; part 1 follows in a second.
Decisions 6 to 8 replace the first bullet below and the sentence on an update with a too small `min_volume`; they are
kept for the record.

*Built in PR #696* (CRD ch.60 R60.6.10, with dated notes under R60.6.7, R60.6.8 and R60.6.9).

- For a coin of decision 1 the safe amount of R60.6.7 item 2 becomes the larger of today's value and the effective
  limit. The refusal, its error type and its threshold field stay; the fee reading is the one the request already
  makes. *(Replaced by decisions 7 and 8: a new order is refused when its whole volume is below the limit on either
  leg.)*
- The default minimum of R60.6.8 is the larger of today's value and the limit. The factor 10 is not applied on top of
  the multiple. *(As built: the effective minimum of part 2 already is the larger of the default and the limit and is
  published, so the stored default is not changed; storing the limit would keep the fee of the creation.)*
- An update without `min_volume` (a new price, for example from the market-making bot) is not refused for this limit:
  it publishes the effective minimum, or hides the order as in part 2. Otherwise each small rise of the fee would
  refuse such updates, and the bot would cancel its order and create a new one. An update with a `min_volume` below
  the limit is refused, as a new order is. *(Replaced by decision 6: it is accepted, and the effective minimum is
  published.)* A note at R60.6.7 items 3 and 4 records this.
- Because of that rule the effective minimum and the hiding come with part 1 or before it; part 1 does not ship without
  them.
- `min_trading_vol` keeps its answer: it does not depend on the network's state. `trade_preimage` shows the refusal
  with the threshold before an order is placed.
- Nothing is checked on a received order or request beyond the order's published minimum, and no started swap is
  stopped.

## Part 2: orders that stay open

*Built in PR #689* (CRD ch.60 R60.6.9), with the setting and the effective minimum, where the build is more exact than
this text:

- The node reads a coin's limit when none is known or the last reading is 30 minutes old, in its 30-second round of
  maker-order checks; `setprice` and `update_maker_order` note the reading of their own request.
- A server without an estimate keeps a known limit. Without a known limit, and two hours after the last real estimate,
  the limit of the default rate (1000 base units per kB) is used.
- The 30 minutes per order hold back only a change that a moved limit causes. A change of the order itself (an update,
  a released reservation, a lower balance) takes effect at once or in the next round.
- A hidden order that is published again is announced by the node's step for missing own orders, after its balance
  read, not by the round itself.
- The own-order answers keep `min_base_vol` and gain `published_min_base_vol` when the published minimum differs.

- The node compares its own open maker orders with the limit when it has a newer fee reading, at most every 30 minutes.
  An order with ongoing matches is skipped until they end.
- A changed effective minimum is published once. This also raises the published minimum of an order whose minimum the
  user gave; R60.6.8 item 2 says that such a minimum is not changed, so a note there says that the stored one is not.
- **Hiding.** When the available volume (without what is reserved or traded) is below the limit, the order leaves the
  order book:
  - Not by a cancel message. Peers remember a canceled order for a time and ignore it when it is published again. The
    order is taken out of the node's own index and trie, so that peers drop it when they next synchronize the changed
    root of the pair. This is the intended mechanism; a test with two nodes has to prove it, and measures how long a
    peer still shows the order.
  - A hidden order matches no request, because a peer may hold an old copy.
  - The announcement of the node's missing own orders skips it.
  - The node keeps the order, writes one log line, and gives the reason in the `paused_reason` of its own-order
    answers. The user can cancel it at any time. It is published again when the limit is no longer above its volume.
- **No fee estimate.** A pass without one keeps the last limit and changes nothing. After a restart an order of such a
  coin waits for the first estimate, for 30 minutes at most; then it is published with its own minimum and one warning
  is written.
- A taker order that becomes a maker order is judged when it becomes one, not at the next pass.
- With the multiple 0 part 2 does nothing.
- R60.6.8 left new announcements on fee changes out of scope because of the traffic. Here it is at most one message per
  order in 30 minutes, and none while the limit falls by less than half.

## Tests

- Setting: absent; 0; 1 to 9 with a warning; the coin entry over MM2.json; malformed values in both places; a fixed-fee
  coin with and without its own value; the two existing switches off.
- Part 1: the limit on each leg; a fixed-fee coin unchanged; the default minimum without the double factor; no fee
  estimate → refused as today; after a rise of the fee, a price-only update and a bot update go through with the
  effective minimum; an update with a too small `min_volume` is refused (replaced by decision 6: accepted, and the
  effective minimum is published).
- Part 2: raised at once, no change for small moves, lowered after a fall to half, never below the own minimum; no
  flipping near the limit; the interval; an order with ongoing matches skipped; a raised order that is partly filled
  is hidden, not canceled; a request for a hidden order is not matched; canceled while hidden; hidden over a restart;
  a restart without an estimate; a converted taker order; a running swap untouched.
- Two nodes: an order is hidden and shown again with the same uuid within an hour, and the peer follows both.
