# Plan: a shielded note for each maker order

**Status:** planning (target 0.7.0, maintainer decision of 2027-01-02) — **Last reviewed:** 2027-01-02

> **Context.** A shielded coin spends whole notes, and a note spent by a transaction that is not mined
> yet leaves its change unspendable until the transaction is mined and scanned (a Sapling note needs
> a Merkle path to a mined anchor). A wallet whose ARRR sits in one note can therefore run one spend
> at a time: the first swap of any maker order spends the note, and every other order of the coin has
> no spendable funds until the change of that payment is spendable. In 0.6.0 those orders left the
> order book. Since 0.6.2 they are paused until the change is spendable (PRs #778 and #780), which
> keeps them but still takes them off the order book for a block or more.
>
> This plan gives each maker order that sells a shielded coin a note of its own, reserved when the
> order is created, so that one order's swap never takes the funds of another. The design was decided
> by the maintainer on 2027-01-02. It applies to ARRR first and to every coin of the ZHTLC family. It
> is local to the node: nothing on the wire changes, and a counterparty of any version sees an
> ordinary order.

## Facts

- **Note selection.** A shielded send selects its notes through the wallet library's
  `select_spendable_notes` (`mm2src/coins/z_coin/z_coin_ops.rs`, in `gen_tx`'s selection step). The
  call takes a list of notes to exclude, empty today, and a lock filter that is unfiltered today.
  Reserved notes can be kept out of every other spend through that list.
- **In-flight spends.** A note spent by an own unmined transaction is kept out of later selections by
  the wallet database record and by the in-memory `in_flight_spends` map until the transaction is
  mined or expired (plan [`shielded-in-flight-note-locking`](shielded-in-flight-note-locking.md), CRD
  ch.39 R39.8.0ap, D39.8.0e). A transaction expires 40 blocks after it is built
  (`BUILDER_EXPIRY_DELTA`, `mm2src/coins/z_coin/z_lightwalletd.rs`).
- **Spendable.** A note counts as spendable from one confirmation on (`ConfirmationsPolicy::MIN`).
  ARRR's block time averaged 60.8 s over the 30 days to 2027-01-01 (plan
  [`arrr-htlc-lightwalletd-txwalk`](arrr-htlc-lightwalletd-txwalk.md), step 0).
- **The fee.** ARRR has one fixed fee per transaction, 10,000 zatoshi (0.0001 ARRR), whatever its
  size (CRD ch.08).
- **Size limits of the Pirate node.** The consensus limit for a transaction after Sapling is 200,000
  bytes. The mempool's minimum relay fee is 100 zatoshi per 1,000 bytes, so the fixed fee of 10,000
  covers at most 100,000 bytes: a larger transaction is refused with "insufficient fee". A Sapling
  spend takes 384 bytes and a Sapling output 948 bytes (Zcash protocol specification), so a relayable
  merge has at most about 250 inputs. Each input also needs its own zero-knowledge proof, which is
  the real cost of a large merge on a slow device.
- **The pause of 0.6.2.** `mm2src/mm2_main/src/lp_ordermatch/chain_pause.rs` already judges each own
  maker order, gives a paused order its own reason, skips its pair's keep-alives while no order of
  the pair has room, and announces the orders again when they resume.
- **A second wallet on the same keys.** A wallet application that holds the same spending key and
  scans the same notes can spend a note the node has selected. Both then build transactions with the
  same nullifier, and the later one is refused. Today the CHANGELOG lists "one instance per seed" as a
  known limitation (plan `shielded-in-flight-note-locking`).

## Decisions (maintainer, 2027-01-02)

1. **When a note is reserved.** When a maker order whose sell coin is shielded is created: directly
   by `setprice`, or when a taker order times out and turns into a maker order. Not at swap start,
   which leaves too little time, and not by splitting the balance ahead of any order. Taker swaps and
   withdrawals need no reservation: each is a single spend.
2. **The fit rule.** `needed` = the order's maximum volume + the fee of the maker payment. An existing
   free note is reserved only when its value is at most `needed + max(1 % of the order's volume,
   10 × the fee)`. A reserved note is blocked for everything else, so a much larger note is not
   reserved. Otherwise one self-send makes a note of exactly `needed`, and the rest goes back as
   change.
3. **Fragmentation.** When no single free note is large enough but several free notes together are,
   one self-send merges them into a note of exactly `needed`, with the rest as change. This is
   preferred to reserving several notes. A merge with more inputs than one transaction can carry is
   made in batches (see "Merges" below).
4. **Preparing.** The order is saved as "preparing" and announced to the order book only when its
   reserved note is spendable. The delay is documented, also for a taker order that turns into a
   maker order.
5. **One swap at a time per order.** A partial fill spends the order's note. The change of that
   payment is reserved again for the same order, and the order is paused until the change is
   spendable, through the per-order pause of 0.6.2.
6. **Persisted.** The reservation (order identifier and note) is stored by the node and survives a
   restart. A reserved note is excluded from `withdraw` (a `max` withdrawal sends only the
   unreserved part), from taker swaps and from other orders.
   - An update that raises the order's volume makes a new reservation.
   - An update that lowers it keeps the note. When the excess over the new `needed` is larger than
     the fit margin, the note is split again.
   - A cancel releases the note, with no transaction.
7. **`my_balance`** gains an additive field with the amount reserved by orders, so that a wallet can
   show what is available.
8. **An interface for an integrating wallet** that holds the same keys, so that it does not spend
   reserved notes (section "The integrating wallet").

## Design

### The reservation

- **Identity.** A reservation names its note by pool, transaction identifier and output index. That
  identity does not depend on the wallet database's row numbers, so it survives a rebuild of that
  database (R39.8.0h), and an integrating wallet can match it.
- **Store.** The reservations live in the node's own side store next to the wallet database, the one
  that already keeps the own-send record and the address records and survives a wallet rebuild.
  Each entry holds the order identifier, the note, its value, the state (preparing, reserved, in a
  swap) and, while preparing, the identifier of the preparing transaction.
- **Use.** Every selection of notes (`withdraw`, the taker's payment and fee, another order's
  preparation) passes the reserved notes in the exclusion list. The maker payment of the order's own
  swap selects exactly its reserved note.
- **Balance.** `my_balance` of a shielded coin gains `reserved_by_orders` (working name). `spendable`
  is unchanged and still includes the reserved notes, so a wallet that does not read the new field
  sees the same figure as today. What is available for a new send or a new order is `spendable`
  minus `reserved_by_orders`. The order-time volume checks (`max_maker_vol`, `setprice`, the taker's
  check) and `withdraw` with `max` use that figure.

### Preparing an order

1. The order is stored with the state "preparing" and returned to the caller at once, with the state
   in the answer. It is not announced.
2. The fit rule of decision 2 chooses one of three ways:
   - **Fit:** a free spendable note within the margin is reserved. The order is announced at once.
   - **Split:** a free note larger than the margin is spent to a self-send with one output of exactly
     `needed` and the change. The new output is reserved when the self-send is scanned.
   - **Merge:** free notes that are each too small but together large enough are spent to a self-send
     with one output of exactly `needed` and the change (decision 3).
3. The order is announced once its reserved note is spendable: one confirmation and the scan of that
   block, about one to two minutes on ARRR.
4. When neither a split nor a merge is possible, because the available amount is short, the order is
   refused at creation, as today.

For a taker order that turns into a maker order, the preparation starts at the conversion. The
order is then off the book for the same one to two minutes. The answer of `buy` and `sell` and the
order's status say so.

### Merges

- The fixed fee covers a transaction of at most 100,000 bytes, so a merge has at most about 250
  inputs. A merge takes at most 100 inputs per transaction, which keeps the proving time bounded. Step
  2 measures that time and may change the cap.
- A merge that needs more inputs is made in rounds. The first round merges disjoint batches in
  parallel. A later round merges their outputs once they are spendable. Each round costs one fee per
  transaction and one block of waiting.
- A merge picks the largest free notes first, so the fewest inputs reach `needed`.

### Partial fills

- **Matching.** An order with a running swap takes no second match: a second taker is answered as by
  an order without room, and the order stays on the book with the volume that is left.
- **Payment.** The maker payment spends the reserved note and pays the filled amount and the fee. The
  change is reserved again for the same order, in the state "in a swap", and the order is paused with
  its own reason until the change is spendable (the pause of 0.6.2, per order).
- **End of the swap.** When the swap ends, the order resumes with the remaining volume on its new
  note. When the remaining volume is below the order's minimum, the order ends as today, and the note
  is released.

### Updates and cancels

- **A higher volume** (`update_maker_order`): the order prepares again, with a new reservation for the
  new `needed`. The old note is released when the new one is reserved. The order keeps its old volume
  on the book until then.
- **A lower volume:** the note is kept. When the note exceeds the new `needed` by more than the fit
  margin, it is split again, and the order stays on the book with the lower volume while the split is
  mined.
- **A cancel** releases the note with no transaction, and so does an order that ends for any other
  reason.

### Failures

- **The split or merge is refused at broadcast:** the reservation is dropped, the notes are free
  again, and the order stays "preparing" with the refusal as its reason. The preparation is tried
  again at the next block, up to three times. After that the order is marked "preparation failed",
  is never announced, and waits for the user to cancel it.
- **The split or merge is dropped:** a self-send that is not mined by its expiry height (40 blocks)
  frees its notes through the in-flight rules. The order prepares again from the fit rule, with the
  same limit of three tries.
- **A restart while preparing:** the stored preparing transaction is looked up.
  - If it is mined, its output is reserved.
  - If it is pending, the order waits for it until it is mined or expires.
  - If it is not known to the wallet (a crash before the broadcast was recorded), the preparation
    starts again.
  Only an order whose note is reserved and spendable is announced after a restart.
- **A reserved note is spent elsewhere** (by an integrating wallet, see below): the node finds the
  note's nullifier in a mempool transaction or a scanned block that it did not send. The order is
  paused with that reason and prepares again from the fit rule.
- **A rebuild of the wallet database** (a changed sync start, R39.8.0h) keeps the reservations by
  their identity and finds their notes again after the rescan. A reserved note below a new, later
  start is not in the rebuilt wallet. Open question 3 covers that case.

### The integrating wallet

An integrating wallet that holds the same spending key sees the reserved notes as its own and can
spend them. It needs three things from the node:

1. **A list of the reserved notes.** A new RPC, `shielded_reserved_notes` (working name), takes a coin
   and answers one entry per reservation: the order identifier, the pool, the transaction identifier
   in display byte order, the output index, the value in atomic units as a string, and the state
   (preparing, reserved, in a swap). The wallet matches the notes by transaction and output index,
   which every Sapling wallet stores for its own notes. No nullifier or key-derived value is sent.
2. **The reserved amount** in `my_balance` (`reserved_by_orders`), for the wallet's "available"
   figure.
3. **A change signal.** An event on the node's event stream when the list changes, so that the wallet
   does not have to poll. Polling the RPC is enough for a first version.

The wallet then keeps the listed notes out of its own sends, sweeps and consolidations, and a "max"
send in the wallet leaves them. The operator documentation describes this, and says that a wallet
that does not do it can still spend a reserved note. The node then pauses the order and prepares it
again (section "Failures"), so a collision costs a delay, not funds.

A wallet on a different seed needs nothing.

The draft plan `external-funding-backend` (PR #620), where the wallet funds the node's swaps, would
move the notes to the wallet's side. In that design the wallet keeps its own persistent reservations
for orders, and this interface is not needed. Both can coexist: this plan covers a wallet that runs the
node on the same keys today.

### Ironwood

A reservation names its pool. When the Ironwood wallet core lands (plan
[`arrr-native-and-ironwood-pool`](arrr-native-and-ironwood-pool.md)), an Ironwood note is reserved the
same way, named by its transaction and action index. Splits and merges are then made in the pool the
order's payment spends from, and a merge never mixes pools. Until then, only Sapling notes are
reserved.

## Steps

Each step is its own pull request, stays green on its own and ships in 0.7.0. The CRD text comes
first, as a Reloaded-original section of ch.39, and each code step cites it.

0. **CRD rules** for the reservation, the preparation, the fills, the failures and the interface.
   Docs only.
1. **The store and the exclusion.** The reservation store, the exclusion in every note selection, a
   fit reservation (no transaction), `reserved_by_orders` in `my_balance`, the reduced figure for the
   order checks and `withdraw` with `max`, the release on cancel, and the reservations surviving a
   restart and a wallet rebuild. Orders whose note does not fit keep today's behavior in this step.
   Tests against the real wallet database, as the note-lock harness does.
2. **Split and merge.** The preparing state, the split, the merge with its batch cap, the announcement
   when the note is spendable, the conversion of a taker order, the failures and the restart while
   preparing. The proving time of a 100-input merge is measured here.
3. **Fills and updates.** One swap at a time per order, the change reserved again, the per-order
   pause, the higher and the lower volume.
4. **The integrating wallet.** The RPC, the event, the detection of a reserved note spent elsewhere,
   the operator documentation and the compatibility documents.
5. **Lab rows** on ARRR mainnet: three orders from one note; a partial fill with the other orders
   still on the book; a merge of many small notes; a restart while preparing; a reserved note spent by
   a second instance on the same keys.

## Effort

About 12–17 working days for steps 0–4, plus the lab rows: step 0 1 day, step 1 3–4, step 2 4–6,
step 3 2–3, step 4 2–3.

## Open questions (for the maintainer)

1. **Tries of a failed preparation.** Three tries, then "preparation failed" and no announcement
   until the user cancels, as above. The alternative is to cancel the order after the third try.
2. **`spendable` with reservations.** The design keeps `spendable` unchanged and adds
   `reserved_by_orders`, so that today's readers see today's figure. The alternative is to lower
   `spendable` by the reserved amount, which shows "available" to every wallet without a change, but
   changes the figure under existing readers.
3. **A later sync start with reserved notes.** A changed sync start whose new start lies above a
   reserved note would drop that note from the rebuilt wallet. Options: defer the start change while
   an order holds a reservation, as for an unfinished swap (R39.8.0be); or apply it, cancel the
   affected orders and say so.
4. **The merge cap.** 100 inputs per transaction, until step 2 measures the proving time.

## Not in this plan

- Splitting the balance into notes before any order exists.
- Reservations for taker swaps and withdrawals.
- A change of the swap protocol or of the order messages.
