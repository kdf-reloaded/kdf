# Plan: the start path of version-two swaps

**Status:** planning — **Last reviewed:** 2026-12-26

**CRD:** ch.13 §13.7B (tags on orders, the choice at swap start, the order-message members), ch.52 (the status
note of 2026-12-26 after R5 on the fresh start, the pointer after R20, R51, R52, R59), ch.59 (the pointer after
R59.4.3), ch.51 §51.6G R100 and §51.6K. Step 6 of the umbrella plan [`v2-swap-start`](v2-swap-start.md); it
closes step 4 of [`swap-v2-chain-read-agreement`](swap-v2-chain-read-agreement.md). Target: 0.7.0.

> **Context:** written on 2026-12-26 from the Spec Reader answers of that date, which passed the Dirty Gate. A
> node of this project resumes a saved version-two swap but starts no new one. This plan adds the start: the tag
> a new order carries, the choice between the legacy and the version-two machines when a swap starts, and the
> fresh start of the version-two machines for the UTXO and EVM families.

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

1. **The tag of a new order** follows the setting, as at the reference: `2` with `use_trading_proto_v2` on, `1`
   otherwise. Whether the setting stays opt-in or becomes on by default is question 3 of the umbrella plan.
   The tag is never `3`.
2. **The choice at swap start** is one function, used by both roles: legacy if either tag is legacy; otherwise
   the version-two machines if both coins belong to a family this project starts version-two swaps for;
   otherwise legacy. Which tag values count as legacy is question 1 below. The families are the standard UTXO
   coins and the EVM coins (ETH platform and its tokens). TRON coins stay legacy: this project has no
   version-two swap for them. Every other family stays legacy until it has its own check under R100.
3. **No new refusal at start.** The refusals of section 1 stay, for both protocols. A changed setting does not
   refuse a start, and a failed version-two swap is never restarted as a legacy one.
4. **The fresh start.** Each role builds its machine from the inputs of the ch.52 note after R5, item 2: the
   start time from the node's clock, the lock duration from the legacy rule (§51.6K, orderbook tickers, both
   sides' confirmation settings), the confirmation settings chosen as for a legacy swap, the volumes of the
   reservation, a premium of zero, 32 fresh random bytes as its secret, the secret-hash algorithm from the two
   coins, the node key as its message key (ch.05 R45), the signer of the connect message as the counterparty's
   key, and its own tag as `swap_version`. It then runs the start sequence of R5 and enters `Initialize`.
5. **Release on every exit.** The topic, the inbox, the active-swap entry and the reservations are released
   however the run ends, a runtime error included (R59). Tests pin this for the fresh start.
6. **The confirmation-order policy** stays fixed, at the same values for a fresh start and a resume. Whether the
   unused alternatives stay in the code is question 2.
7. **The protocol-information members.** A message whose tag is not `1` carries both protocol-information
   members before the tag; this node already sets both on every request and reservation. Question 3.
8. **The taker's payment-spend preimage** is repeated every 30 seconds during the maker's receive budget of
   180 seconds (R51), and every 600 seconds after that (R52), so that one lost message no longer uses up the
   maker's whole budget. The wire does not change; only the timing does.
   Question 6 asks whether the taker funding information, also repeated every 600 seconds, gets the same
   schedule.
9. **An EVM coin without version-two contracts** can still be picked by the choice of item 2, as at the
   reference, where the swap fails at the first step that needs the contract. Question 5.
10. **The order messages.** The start path adds no member to any order message. The order-update message does
    not tolerate an appended member, which matters for the order-book mark of plan
    [`forced-single-host-evidence`](forced-single-host-evidence.md) section 3. Question 4.

## 4. Steps

1. **The choice and the UTXO start.** The tag from the setting; the choice function of section 3 item 2; the fresh
   start of both machines for a pair of two standard UTXO coins; the release of item 5; the fixed policy of
   item 6; the members of item 7. A pair with one EVM coin stays legacy until step 2, so this step is not
   released alone.
2. **The EVM start.** EVM pairs and mixed UTXO and EVM pairs, with the answer to question 5.
3. **The faster preimage repeat** of section 3 item 8, with the answer to question 6.
4. **Lab rows** of step 7 of the umbrella plan: a version-two swap started by the other implementation and taken
   by this project, as maker and as taker, for UTXO and EVM pairs; and the reverse, recorded as a divergence if
   it fails.
5. **Documents.** The CRD notes for the decisions below, the CHANGELOG, `RELOADED_VS_GLEEC.md` and
   `docs/GLEEC_COMPATIBILITY.md`. The known limitation "Version-two swaps are not ready in this release" is
   replaced at the release (step 8 of the umbrella plan).

The watchers of version-two swaps have their own plan; their hooks in the machines come after the capped-endings
step.

## 5. Questions for the maintainer

1. *Tag values other than `1` and `2`.* (a) Follow the reference: only exactly `1` is legacy; `0` and values
   above `2` count as "not legacy". (b) Keep ch.13 R11: the pair takes the lower tag, so `0` means legacy.
   Recommended: (a). Both sides must choose alike; under (b) a peer that sent `0` would start a version-two swap
   while this node starts a legacy one, and both would end at the negotiation budget with nothing committed.
2. *The unused policy alternatives of R20 and R30.* (a) Keep them in the code as fixed internal values, with a
   test that pins the defaults. (b) Remove them and their branches. Recommended: (a), the smaller change; a
   removal can follow in the engine hardening.
3. *A tag other than `1` needs both protocol-information members.* (a) A test that pins both members on every
   request and reservation. (b) The test, plus a guard that sends the tag `1` when a member is missing.
   Recommended: (a); this node always sets both.
4. *The order-update message.* No change in this plan. For the order-book mark of the forced single-host
   discussion: (a) carry the mark only in the order-creation message, where an appended member is ignored, and
   announce the order again to change it; (b) a message of its own; (c) no mark on the wire. Decided in that
   discussion, not here.
5. *An EVM coin without version-two contracts.* (a) As the reference: the swap starts and fails at the first
   step that needs the contract; this can be after the counterparty has paid, which then takes its refund path.
   (b) This node refuses the start before anything moves; the other side ends at its negotiation budget with
   nothing committed. Recommended: (b).
6. *The taker funding information.* (a) The faster schedule of section 3 item 8 for the preimage only. (b) Also
   for the taker funding information. Recommended: (b); both are single messages that the maker waits 180
   seconds for.

## Decisions

None yet.
