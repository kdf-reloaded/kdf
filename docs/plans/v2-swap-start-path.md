# Plan: the start path of version-two swaps

**Status:** planning — **Last reviewed:** 2026-12-27

**CRD:** ch.13 §13.7B (tags on orders, the choice at swap start, the order-message members), ch.52 (the status
note of 2026-12-26 after R5 on the fresh start, the pointer after R20, R51, R52, R59), ch.59 (the pointer after
R59.4.3), ch.51 §51.6G R100 and §51.6K. Step 6 of the umbrella plan [`v2-swap-start`](v2-swap-start.md); it
closes step 4 of [`swap-v2-chain-read-agreement`](swap-v2-chain-read-agreement.md). Target: 0.7.0.

> **Context:** written on 2026-12-26 from the Spec Reader answers of that date, which passed the Dirty Gate. A
> node of this project resumes a saved version-two swap but starts no new one. This plan adds the start: the tag
> a new order carries, the choice between the legacy and the version-two machines when a swap starts, and the
> fresh start of the version-two machines for the UTXO and EVM families.

> **Status note (2026-12-30).** Maintainer's decisions of 2026-12-30, recorded in plan
> [`v2-swap-watchers`](v2-swap-watchers.md), change the scope of this plan for 0.7.0. No version-two swap starts
> with an EVM coin on either side until new version-two contracts exist, which are planned after 0.7.0
> (decision 23): step 2, "The EVM start", and the EVM family of section 3 items 1 and 2 are deferred until then,
> and the families of a version-two start in 0.7.0 are the standard UTXO coins, coins with segwit addresses
> included. The setting stays opt-in (decision 24). No version-two swap starts in the browser build
> (decision 25). The text below is not rewritten yet.

## 1. Starting point (dev at 0.7.0-alpha.1)

- **Tags.** Every new maker order, taker order and taker request carries the legacy tag `1`
  (`lp_ordermatch/ordermatch_types.rs`). The setting `use_trading_proto_v2` only makes an EVM platform ask for
  its version-two contracts at activation; a TRON platform never asks.
- **Wire form, already as the reference.** `TakerRequest` and `MakerReserved` carry both protocol-information
  members, always set by this node, and then the tag as a one-element array, left out when it is `1`. The
  reservation carries the maker order's own tag. A taker order turned into a maker order keeps its tag. Saved
  orders keep their tag.
- **Swap start.** `maker_swap_start` and `taker_swap_start` (`lp_ordermatch/ordermatch_trading.rs`) always start
  the legacy machines. Before that they refuse a start, with nothing moved, on a swap key that is not the paying
  key, on Electrum servers that disagree about the chain, on a coin without two nodes for swap evidence (R100
  item 4), and on a clock that is off. These refusals are this project's own and apply to both protocols.
- **Version-two machines.** Their first state, `Initialize`, exists, but no code creates a machine for a fresh
  swap; machines are only rebuilt from storage, for UTXO and EVM pairs. The confirmation-order policy is fixed in
  the rebuild: the maker proceeds on the visibility of the taker funding, the taker waits for the maker payment's
  confirmations, and both wait for the confirmation of their own claim.
- **Pair rule in code.** `SwapVersion::negotiate` takes the lower of the two tags (ch.13 R11).

## 2. What the reference does

In short, from ch.13 §13.7B and the ch.52 note after R5 (the rows `v2.6.0-beta` and `v3.0.0-beta`):

- A new order gets the tag `2` when `use_trading_proto_v2` is the JSON value `true`, and `1` otherwise. The tag
  does not depend on the coins. A published maker order carries no tag; a taker learns the maker's tag from the
  reservation.
- Nothing is decided at match time. Each side decides when it starts the swap, on its own: legacy if either of
  the two tags is exactly `1`; otherwise version two if each coin is a standard UTXO coin or an EVM coin;
  otherwise legacy. A pair falls back to legacy and is never refused.
- The setting is read only when an order is made. A version-two start is never refused because the setting
  changed, and a failed version-two swap is not started again as a legacy one.
- The fresh start takes its inputs from the match and the node (ch.52 note after R5, item 2), runs the start
  sequence of R5, and checks balances only in the first state. The topic is per swap.
- The confirmation-order policy of R20 and R30 cannot be selected; the alternatives exist only unused.

## 3. Design

1. **The tag of a new order** is `2` only when the setting allows version two and this node can run a
   version-two swap for the order's pair: both coins belong to a family of item 2, and an EVM coin was activated
   with its version-two contracts. Otherwise it is `1`. The tag is never `3`. Whether the setting stays opt-in or
   becomes on by default is question 3 of the umbrella plan. This per-pair tag is a divergence from the
   reference, whose tag follows the setting alone; it is compatible, because a reference peer runs a legacy swap
   when either tag is `1`.
2. **The choice at swap start** is one function, used by both roles. A missing tag or `1` is legacy, and `2` is
   version two. Any other value is refused before anything moves (item 3). The pair runs the lower of the two
   tags: legacy if either is legacy, version two if both are `2`. The families of version two are the standard
   UTXO coins and the EVM coins (ETH platform and its ERC20 tokens), the set the reference starts version-two
   swaps for. Every other family is legacy: QTUM and QRC20 coins, BCH and SLP tokens, shielded coins, Solana and
   SPL tokens, Tendermint coins and tokens, Lightning and Sia; a family is added only with its own check under
   R100. TRON coins are legacy too, as this project has no version-two swap for them; the reference refuses
   every TRON swap (ch.21), so a TRON pair never starts a version-two swap with it either way.
3. **Refusals at start.** The refusals of section 1 stay, for both protocols. Two are new, both before anything
   moves: a tag value other than a missing tag, `1` or `2`, which no reference peer sends, so this is a recorded
   divergence that no reference peer triggers; and a version-two swap that this node cannot carry out when it
   starts, for example an EVM coin activated since without its version-two contracts. A changed setting alone
   does not refuse a start. A failed version-two swap is never restarted as a legacy one.
4. **The fresh start.** Each role builds its machine from the inputs of the ch.52 note after R5, item 2: the
   start time from the node's clock, the lock duration from the legacy rule (§51.6K, orderbook tickers, both
   sides' confirmation settings), the confirmation settings chosen as for a legacy swap, the volumes of the
   reservation, a premium of zero, 32 fresh random bytes as its secret, the secret-hash algorithm from the two
   coins, the node key as its message key (ch.05 R45), the signer of the connect message as the counterparty's
   key, and its own tag as `swap_version`. It then runs the start sequence of R5 and enters `Initialize`.
5. **Release on every exit.** The topic, the inbox, the active-swap entry and the reservations are released
   however the run ends, a runtime error included (R59). Tests pin this for the fresh start.
6. **The confirmation-order policy** stays fixed, at the same values for a fresh start and a resume. The unused
   alternatives stay in the code as fixed internal values, and a test pins the defaults.
7. **The protocol-information members.** A message whose tag is not `1` carries both protocol-information
   members before the tag. This node already sets both on every request and reservation; a test pins that, and a
   guard sends the tag `1` when a member is missing.
8. **Faster repeats.** The taker's payment-spend preimage and the taker funding information are repeated every
   30 seconds during the maker's receive budget of 180 seconds (R51), and every 600 seconds after that (R52), so
   that one lost message no longer uses up the maker's whole budget. The wire does not change; only the timing
   does.
9. **The order messages.** The start path adds no member to any order message. The order-update message does
   not tolerate an appended member, which matters for the order-book mark of plan
   [`forced-single-host-evidence`](forced-single-host-evidence.md) section 3, whose discussion decides how the
   mark travels.
10. **Only between nodes of this project** (decision of 2026-12-28). A version-two swap starts only when the other
    side declares the capability key `swap_v2_1` for both coins in its protocol information (ch.59 §59.4A); with any
    other peer, the other implementation or an older release of this project, the match runs the legacy swap. A
    request carries `2` only when every order it can match declares the key for both coins, a reservation carries
    `2` only for such a request, and a taker that sent `2` does not connect a reservation with `2` without the key.
    The key is not a security boundary. The order messages gain no member, so item 9 stands. Built for standard
    UTXO coins in PR #758; an EVM coin declares the key with step 2.
11. **One dex-fee rule for both versions** (decision of 2027-01-01). A version-two swap pays the dex fee of a
    legacy swap of the same pair. The version-two no-fee ticker set of CRD ch.16 R12B, `KMD` on netid 8762 in the
    reference, is empty on both netids, and its network accessor stays for a later network. The waiver key of R7
    still gives no fee on both versions. No capability key changes, since no released version declares
    `swap_v2_1`. Built in PR #807 (CRD ch.16, status note of 2027-01-01 after R12B).
12. **The taker pays the spend of its funding** (decisions of 2027-01-01). The premium of item 4 is no longer zero:
    the taker reads its own fee of the funding spend at its first state, under its own fee policy and at least its
    node's minimum relay fee over the spend's 496 bytes (for a ZIP 317 coin, the conventional fee of the spend's
    shape), and adds it to the funding. No message carries it. The maker checks that the funding holds the taker
    payment (the volume and the dex fee) and a premium of at least its minimum, the node's minimum relay fee over the
    spend's 496 bytes (for a ZIP 317 coin, the same fee as the taker's), and refuses a premium of zero. The funding
    spend pays the taker payment exactly, and the taker checks that value exactly. The maker reads the relay fee
    again every 5 seconds for up to 60 seconds after the funding arrived while the read cannot be made, asks another
    connected Electrum server after an error answer, and refuses at once after a native daemon's error answer. It
    pays only within 150 seconds after the arrival, which it records; a saved payment sent again is not bound by
    that. The rule applies to resumed swaps too, with no branch for older records. The balance checks, the preview
    and the status show the premium. Built in PR #811 (CRD ch.15, status note of 2027-01-01 after R22; CRD ch.52,
    status notes of 2027-01-01 after R12 and R17).

## 4. Steps

1. **The choice and the UTXO start.** The tag of item 1 for pairs of two standard UTXO coins; the choice and the
   refusals of items 2 and 3; the fresh start of both machines for such pairs; the release of item 5; the fixed
   policy of item 6; the members of item 7. Every other pair keeps the tag `1`, so this step can be released on
   its own.
   *Progress 2026-12-28:* in PR #748. Before the start, the taker checks and reserves its chain places as the
   legacy taker does at its fee step. For a version-two taker the funding is the first send, so this is the same
   check moved before the start and needs no separate decision (CRD ch.52, status note of 2026-12-28 after R5,
   item 1).
   *Progress 2026-12-28, the balance check:* the balance check at the first state of both roles did not hold
   ch.52 R12: it did not leave out other swaps' reservations, the maker did not count the receiver-side estimate,
   and a token's send fee was not checked in its platform coin. Until PR #755 is merged, a version-two swap can
   start against balance that other swaps hold. PR #755 corrects it, before the tag `2` of step 2 (CRD ch.52,
   status note of 2026-12-28 after R12).
   *Added 2026-12-30:* two steps follow this one, each its own PR, before step 2:
   - **Saved before broadcast.** The taker funding and the maker payment are signed once and saved before their
     broadcast, and a step that runs again broadcasts the saved transaction (CRD ch.52 R4 and T2; status note of
     2026-12-30 after R44). Standard UTXO coins only; the EVM part waits for step 2. In PR #773.
   - **On the chain.** The maker checks that the taker funding is on the chain before it pays, and the taker
     checks the maker payment the same way (CRD ch.52 R20 and R29).
     *Progress 2026-12-30:* both checks ask whether the transaction is seen on the network, as R20 states for the
     default policy. The maker waits for no confirmation; the taker's wait for confirmations (R30) follows as
     before (CRD ch.52, status note of 2026-12-30 after R20). In PR #781.
2. **The EVM start.** The tag `2` and the fresh start for EVM pairs and mixed UTXO and EVM pairs, when every EVM
   coin of the pair has its version-two contracts.
   With it, at the latest: a failure to read a start height or a fee estimate at the first state ends the swap
   with its own abort reason of ch.52 R22 (and the taker's list) instead of an internal error; and the taker's
   send-fee estimate is asked for the whole amount the funding moves (the volume, the premium and the dex
   fee), which for an ERC20 taker coin decides whether the estimate includes an approve.
   The EVM coins declare the key `swap_v2_1` of section 3 item 10 with it.
   *Held 2026-12-30:* not in 0.7.0 (see Decisions). Until new version-two contracts are planned and built, no
   version-two swap starts with an EVM coin on either side. The design work of this step goes into that plan. The
   two items "at the latest" above also concern UTXO pairs; where they go is open.
   *Progress 2026-12-31:* the first of the two items, the own abort reasons of the start reads, is built for every
   pair, in PR #800 (CRD ch.52, status note of 2026-12-31 after R12). The second stays open: for a UTXO taker
   coin the send-fee estimate is asked for the taker volume only, while the funding also moves the premium and the
   dex fee.
   *Progress 2026-12-31, second item:* built in PR #801. The taker's send-fee estimate is asked for the whole
   funding amount: the volume, the dex fee and the premium (CRD ch.52, second status note of 2026-12-31 after
   R12). It is tested for UTXO taker coins. Whether the estimate of an ERC20 taker coin includes an approve stays
   with this held step.
   *Progress 2027-01-01:* the balance check of `buy` and `sell` and `trade_preimage` ask the same estimate before
   the swap when this node would put the tag `2` on the order, in PR #805 (CRD ch.52, status note of 2027-01-01
   after R12).
3. **The faster repeats** of section 3 item 8.
   *Progress 2026-12-31:* built in PR #802, as section 3 item 8 states, for the two taker messages only; the
   180 seconds count from the first broadcast of each repeat (CRD ch.52, status note of 2026-12-31 after R52).
4. **Lab rows** of step 7 of the umbrella plan: a version-two swap started by the other implementation and taken
   by this project, as maker and as taker, for UTXO and EVM pairs; and the reverse, recorded as a divergence if
   it fails.
   *Changed 2026-12-28:* by section 3 item 10, a match with the other implementation runs the legacy swap. These
   rows check that it does, in both roles; the version-two rows run between two nodes of this project.
5. **Documents.** The CRD notes for the decisions below and the divergences of section 3 items 1 and 3, the
   CHANGELOG, `RELOADED_VS_GLEEC.md` and `docs/GLEEC_COMPATIBILITY.md`. The known limitation "Version-two swaps
   are not ready in this release" is replaced at the release (step 8 of the umbrella plan).

The watchers of version-two swaps have their own plan; their hooks in the machines come after the capped-endings
step.

## 5. Questions for the maintainer

Questions 1, 2, 3, 5 and 6 are decided (see Decisions). Question 4 is left to the discussion of plan
[`forced-single-host-evidence`](forced-single-host-evidence.md), where the options are to carry the order-book mark
only in the order-creation message and announce the order again to change it, to give it a message of its own, or to
put no mark on the wire.

## Decisions

- 2026-12-26, maintainer:
  - Tag values: a missing tag or `1` is legacy, `2` is version two, and any other value is refused; the pair
    runs the lower version that both sides support. This matches the reference for every value it sends and
    ch.13 R11 for `1` and `2`; the refusal of other values is a divergence that no reference peer triggers.
  - A node of this project never negotiates a version it cannot carry out. It puts the tag `2` only when it can
    run version two for the order's pair, so not for an EVM coin without its version-two contracts, and a
    version it cannot carry out at the start is refused before anything moves. The per-pair tag is a divergence
    from the reference's setting-only tag, and it is compatible.
  - Faster repeats: the taker's payment-spend preimage and the taker funding information.
  - The unused alternatives of the confirmation-order policy (R20, R30) stay in the code as fixed internal values,
    with a test that pins the defaults.
  - A tag other than `1` needs both protocol-information members: a test pins them, and a guard at runtime sends
    the tag `1` when a member is missing.
- 2026-12-28, maintainer:
  - Version-two swaps run only between nodes of this project. With the other implementation, or an older release
    of this project, the match runs the legacy swap. What is worth taking from the reference's version-two swap is
    taken, but compatibility with it is not a goal.
  - The signal is the capability key `swap_v2_1` in each coin's protocol information, an EVM coin with a nil first
    value. An appended member of the order messages, considered first, was dropped for it: it reaches neither the
    order-update message nor the synchronization answers.
  - A request carries `2` only when every order it can match declares the key for both coins; a reservation with
    `2` that lacks the key is not connected (by this project's reading, only when the request sent `2`).
- 2026-12-30, maintainer:
  - The taker funding and the maker payment are saved before their broadcast, in a PR of its own before step 2.
  - The maker checks that the taker funding is on the chain before it pays, in a PR of its own after that one.
  - New version-two EVM contracts, so that a watcher can act on an EVM leg, are to be planned, not for 0.7.0.
    Until then no version-two swap starts with an EVM coin on either side, and step 2 is held.
  - Version two is not the default in 0.7.0. It stays opt-in and experimental.
  - Scope of version two in 0.7.0: standard UTXO coins, segwit included, experimental and opt-in. BCH and QTUM
    come after 0.7.0 unless time is left. QRC20, SLP, ARRR, Sia, Solana and TRON are named exceptions; Lightning
    and Tendermint are not applicable; EVM waits for the new contracts. Before any lab row of version two, five
    items are done: the two sends saved before their broadcast, the check that the funding is on the chain, the
    start reads ending with their own reasons, the refusal of a coin whose swap transactions the node cannot sign
    by itself, and the readers of version-two spends.
- 2027-01-01, maintainer:
  - The version-two KMD exemption of CRD ch.16 R12B is dropped now: on netid 8762 a version-two swap with KMD pays
    the same dex fee as a legacy swap (the discounted rate; with KMD as the taker coin part of it is burned, as in
    a legacy swap). The hook for a no-fee ticker set stays. No new capability word.
  - The version-two taker pays the fee of the spend of its funding, as a premium it picks itself; no message member
    is added. The maker's minimum is its node's minimum relay fee for the spend, and only a premium of zero is
    refused on top of that, so with a relay fee of zero any premium above zero passes. A ZIP 317 coin uses the
    conventional fee of the spend's shape on both sides.
  - The rule applies to every swap, resumed ones included. A record whose funding has no premium fails and is
    refunded; there is no branch for the older rule and no marker.
  - A relay-fee read that cannot be made is made again every 5 seconds for at most 60 seconds after the funding
    arrived, logged as a warning only the first time. An Electrum server's error or unreadable answer moves the read
    to another connected server in the same 60 seconds; the read refuses when no server gives a usable answer, or at
    once with a single server. A native daemon's error answer refuses at once.
  - The maker does not send its payment when more than 150 seconds have passed since the funding arrived; the arrival
    time is kept in the swap's event, and a record without it is refused. A saved payment sent again is not bound by
    this.
  - After the review: the taker's premium is at least its own node's minimum relay fee for the spend, whether or not
    the coin forces that fee, and a record without an arrival time is refused before the relay-fee read.
- 2027-01-02, maintainer: the taker's room check before the start counts the premium. The premium is read once,
  before that check, and the first state takes the same value (PR #819; CRD ch.52, status note of 2027-01-02
  after R5).
- 2027-01-02, maintainer: the taker pays the maker at the taker-coin address the maker sent in its negotiation, and
  checks that address when the negotiation arrives, before anything is sent; the preimage step maps it again for
  records from before the change. The legacy (0.6.x) line gets no port (PR #820; CRD ch.52, status note of
  2027-01-02 after R25).
- 2027-01-02, maintainer: the maker keeps in its record the taker-coin address it sent, and checks and spends the
  taker's payment with that address, mapped as the taker maps it; a record without it, or with a value the coin
  refuses, uses the current address as before (PR #XXX; CRD ch.52, status note of 2027-01-02 after §52.10A).
