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
2. **The fit rule.** `needed` = the order's maximum volume + a fee reserve of 10 × the fee of the maker
   payment, so that partial fills can pay their fees from the same note (answer of 2027-01-02 to the
   review's finding 1, option (b) with 10 fees). An existing free note is reserved only when its value
   is at most `needed + max(1 % of the order's volume, 10 × the fee)`. A reserved note is blocked for
   everything else, so a much larger note is not reserved. Otherwise one self-send makes a note of
   exactly `needed`, and the rest goes back as change.
3. **Fragmentation.** When no single free note is large enough but several free notes together are,
   one self-send merges them into a note of exactly `needed`, with the rest as change. This is
   preferred to reserving several notes. A merge with more inputs than one transaction can carry is
   made in batches (see "Merges" below).
4. **Preparing.** The order is saved as "preparing" and announced to the order book only when its
   reserved note is spendable. The delay is documented, also for a taker order that turns into a
   maker order.
5. **One swap at a time per order.** A partial fill spends the order's note and pays one fee from the
   reserve. The change of that payment, the remaining volume plus the rest of the reserve, is
   reserved again for the same order, and the order is paused until the change is spendable, through
   the per-order pause of 0.6.2.
6. **Persisted.** The reservation (order identifier and note) is stored by the node and survives a
   restart. A reserved note is excluded from `withdraw` (a `max` withdrawal sends only the
   unreserved part), from taker swaps and from other orders.
   - An update that raises the order's volume makes a new reservation.
   - An update that lowers it keeps the note. When the excess over the new `needed` is larger than
     the fit margin, the note is split again.
   - A cancel releases the note, with no transaction.
7. **`my_balance`** gains a field with the amount reserved by orders, and `spendable` no longer counts
   the reserved notes (answer of 2027-01-02 to open question 2: both). A wallet that reads only
   `spendable` sees what is available; a reserved note is never shown twice.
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
  preparation) passes the reserved notes in the exclusion list. Native mode is refused today
  (R39.11.1a); the planned native mode feeds the same wallet database (plan
  [`arrr-native-and-ironwood-pool`](arrr-native-and-ironwood-pool.md)), so the same exclusion holds
  there.
- **The order's own payment.** The maker payment of the order's own swap spends exactly its reserved
  note: its selection passes every other spendable note in the exclusion list, so the reserved note
  is the only candidate. When the reserved note is not spendable at payment time, the payment waits
  or fails as a payment with too little spendable funds does today. It never falls back to other
  notes.
- **Balance.** `my_balance` of a shielded coin gains `reserved_by_orders` (working name): the value of
  the reserved notes that are spendable. `spendable` is lowered by that amount, and `unspendable`
  stays as today, so the total is `spendable` + `reserved_by_orders` + `unspendable`. A note or change
  that is not spendable yet, reserved or not, stays in `unspendable` until it is. This is a visible
  change for wallets: `spendable` drops by the reserved amount while a shielded maker order is open,
  and so does a total shown as `spendable` + `unspendable`. The total is now the sum of the three
  fields. The CHANGELOG entry of step 1 says so under "Breaking changes and upgrade notes".
- **Checks for a new send or a new order.** What is available for a new send or a new order is the
  lowered `spendable`, and these checks read it:
  - the order-time volume checks (`max_maker_vol`, `setprice`, `update_maker_order`). An order of
    volume V needs V + 10 fees, plus the fee of its self-send when it needs a split or a merge (one
    fee per transaction, so a merge in rounds needs one fee per transaction of every round).
    `max_maker_vol` of a shielded coin leaves all of them out, so that an order at the maximum does
    not fall short after it is prepared;
  - the taker side: the balance check of `buy` and `sell`, `max_taker_vol`, and `trade_preimage`;
  - `withdraw` with `max`.
- **Checks of an existing order or swap.** Two readers judge orders and swaps that already exist. They
  judge a reserved order by its own funds, not by the lowered figure:
  - **The balance watch** (`balance_updated_impl`, `lp_ordermatch/ordermatch_trading.rs`). On each
    balance change it shrinks or cancels the maker orders of the coin whose volume is above the
    coin's maximum. A reserved order is judged by its reserved note, a preparing order by the note
    or change it waits for, and only unreserved orders by the lowered `spendable`. A reservation
    therefore never shrinks or cancels its own order.
  - **The swap's start check** (`check_my_coin_balance_for_swap`, `lp_swap/check_balance.rs`). The
    maker swap of a reserved order checks that its reserved note holds the volume plus one fee, not
    `spendable`. The amounts locked by running swaps that pay from reserved notes are not subtracted
    from `spendable` again, since their notes are already out of it.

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
4. **Own change in flight counts as pending funds.** When the free spendable notes are short, but the
   unreserved change of the node's own unmined transactions makes up the difference, the order is not
   refused. It stays "preparing" and waits until that change is spendable, then takes the fit rule
   again. This is the case of several orders placed in quick succession from one note: the first
   order's split leaves its change in flight, and the next orders prepare from that change once it
   is mined. Only a true shortfall (free spendable notes plus unreserved own change in flight below
   `needed`) refuses the order at creation, as today.
   - When several waiting orders count on the same change in flight, it is allocated to them in the
     order of their creation.
   - An order that the mined change does not cover takes the fit rule again with the funds that are
     free then. This does not count toward the three tries of section "Failures", which count only
     self-sends that are refused or dropped. When the funds are then truly short, the order is
     cancelled with that reason, as the balance watch cancels an order without funds today.
5. **Orders that prepare together share one self-send.** When several orders of the coin are waiting
   to split at the same time, the node makes one self-send with one output of exactly `needed` per
   order and one change output, instead of one self-send per order. This costs one fee and one block
   for all of them. A new order that arrives while such a self-send is in flight waits for its
   change, as in item 4.

#### Finding the reserved output

The outputs of a Sapling transaction are in no fixed order, so after a split or a merge the node
finds the reserved output when the self-send is scanned: an output of the self-send to the node's own
address whose value equals the order's `needed`. When several outputs of the self-send have that
value (a batch of orders with equal `needed`, or a change of the same value), they are assigned by
ascending output index to the waiting orders in the order of their creation. An equal-valued change
output is then an ordinary free note. The outputs are interchangeable, since every one is an own note
of the same value.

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
- **Payment.** The maker payment spends the reserved note and pays the filled amount and one fee from
  the reserve of decision 2. The change, the remaining volume plus the rest of the reserve, is
  reserved again for the same order, in the state "in a swap", and the order is paused with its own
  reason until the change is spendable (the pause of 0.6.2, per order). Example: an order of 10 ARRR
  has a note of 10.001 (10 fees of 0.0001). A fill of 4 pays 4.0001, and the change of 6.0009 carries
  the remaining 6 and nine fees.
- **A used-up reserve.** The reserve lasts for ten payments of one note. When the reserve left in the
  change is below one fee, the order prepares again while it is paused: the change and free notes are
  merged into a note of the remaining volume plus 10 fees. When the free notes are short of that, the
  volume on the book becomes the change minus one fee.
- **End of the swap.** When the swap ends, the order resumes with the remaining volume on its new
  note. When the remaining volume is below the order's minimum, the order ends as today, and the note
  is released.

### Updates and cancels

- **A higher volume** (`update_maker_order`): the order prepares again, with a new reservation for the
  new `needed`.
  - When the free notes alone cover the new `needed`, the old note stays reserved while the new note
    is prepared, and the order keeps its old volume on the book. The old note is released when the
    new one is reserved.
  - When only the free notes together with the old note cover it, the preparation merges the old
    note with free notes into the new note. The old note is then spent, so the order is paused, with
    its own reason, until the new note is spendable, and it resumes with the new volume.
  - When even that is short, the update is refused, and the order keeps its old volume and note.
- **A lower volume:** the note is kept. When the note exceeds the new `needed` by more than the fit
  margin, it is split again, and the order stays on the book with the lower volume while the split is
  mined.
- **A cancel** releases the note with no transaction, and so does an order that ends for any other
  reason.

### Failures

- **The split or merge is refused at broadcast:** the reservation is dropped, the notes are free
  again, and the order stays "preparing" with the refusal as its reason. The preparation is tried
  again at the next block, up to three times. After the third failure the order is cancelled
  automatically (answer of 2027-01-02 to open question 1). The reason is logged and given in the
  order's final status and in its cancel event, and the note or notes are free again.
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
  start would not be in the rebuilt wallet, so a change of the sync start is deferred while any order
  of the coin holds a reservation, as it is for an unfinished swap (R39.8.0be), and the node says so
  (answer of 2027-01-02 to open question 3). The change applies at the first activation with no
  reservation.

### The integrating wallet

An integrating wallet that holds the same spending key sees the reserved notes as its own and can
spend them. It needs three things from the node:

1. **A list of the reserved notes.** A new RPC, `shielded_reserved_notes` (working name), takes a coin
   and answers one entry per reservation: the order identifier, the pool, the transaction identifier
   in display byte order, the output index, the value in atomic units as a string, and the state
   (preparing, reserved, in a swap). The wallet matches the notes by transaction and output index,
   which every Sapling wallet stores for its own notes. No nullifier or key-derived value is sent.
2. **The reserved amount** in `my_balance` (`reserved_by_orders`). `spendable` already leaves the
   reserved notes out, so it is the wallet's "available" figure as it stands.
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
1. **The store and the exclusion.** The reservation store, the exclusion in every note selection, the
   order's own payment spending only its note, a fit reservation (no transaction) with the fee
   reserve, `reserved_by_orders` and the lowered `spendable` in `my_balance` with the CHANGELOG upgrade
   note for wallets, every check for a new send or order reading the lowered figure (maker and taker
   side, `trade_preimage`, `withdraw` with `max`), the balance watch and the swap's start check judging
   a reserved order by its own note, the release on cancel, the deferred sync-start change, and the
   reservations surviving a restart and a wallet rebuild. Orders whose note does not fit keep today's
   behavior in this step. Tests against the real wallet database, as the note-lock harness does,
   include two rows for the existing readers: a reservation does not shrink or cancel its order, and
   a reserved order's swap starts when the free balance is zero.
   Three things have a simpler form in this step, until the later steps replace them:
   - the reservation ends at the first attempt to broadcast the order's own payment, and the order
     goes on without one (step 3 reserves the change again);
   - an update that changes the volume releases the reservation, runs today's checks and tries the
     fit again for the new volume (step 3 brings the rules for a higher and a lower volume);
   - a reserved note that the scanned wallet no longer holds as unspent releases its reservation,
     and the order goes on without one (step 4 pauses the order and prepares it again).
2. **Split and merge.** The preparing state, the split, the merge with its batch cap, own change in
   flight counted as pending funds, one self-send for the orders that prepare together, finding the
   reserved output, the announcement when the note is spendable, the conversion of a taker order, the
   failures with the cancel after three tries, and the restart while preparing. The proving time of a
   100-input merge is measured here.
3. **Fills and updates.** One swap at a time per order, the change reserved again, the per-order
   pause, the used-up reserve, the higher volume (with the merge of the old note) and the lower
   volume. A test row makes two partial fills of one order and checks that the second payment is
   paid from the change of the first, with eight fees left.
4. **The integrating wallet.** The RPC, the event, the detection of a reserved note spent elsewhere,
   the operator documentation and the compatibility documents.
5. **Lab rows** on ARRR mainnet: three orders placed in quick succession from one note; a partial fill
   with the other orders still on the book; two partial fills of one order; a merge of many small
   notes; a restart while preparing; a reserved note spent by a second instance on the same keys.

## Effort

About 12–17 working days for steps 0–4, plus the lab rows: step 0 1 day, step 1 3–4, step 2 4–6,
step 3 2–3, step 4 2–3.

## Answered questions (maintainer, 2027-01-02)

1. **Tries of a failed preparation.** After three failed tries the order is cancelled automatically,
   with the reason logged and in its final status and event (section "Failures").
2. **`spendable` with reservations.** Both: `spendable` is lowered by the reserved amount, and
   `reserved_by_orders` is added, so the total is `spendable` + `reserved_by_orders` + `unspendable`.
   The CHANGELOG states it as a visible change for wallets (section "The reservation").
3. **A later sync start with reserved notes.** The start change is deferred while an order holds a
   reservation, as for an unfinished swap (section "Failures").
4. **The merge cap.** 100 inputs per transaction, until step 2 measures the proving time.
5. **The fee of the next payment after a partial fill** (the review's finding 1). `needed` carries a
   reserve of 10 fees, and the fit rule counts it (decisions 2 and 5, section "Partial fills").

## Not in this plan

- Splitting the balance into notes before any order exists.
- Reservations for taker swaps and withdrawals.
- A change of the swap protocol or of the order messages.
