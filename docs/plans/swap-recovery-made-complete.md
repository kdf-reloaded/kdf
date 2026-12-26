# Plan: recovery made complete (0.6.0)

**Status:** in progress (parts 1, 2, 4, 5 and 10 to 17 built in PRs #616 to #659; open: part 3, the EVM steps of swap protocol v2, with the v2 counterpart of part 4, and parts 6 to 9) — **Last reviewed:** 2026-12-26

> **Context.** 0.5.2 gave legacy swaps a recovery record, a recovery preview and the `my_swap_recovery_status`
> RPC for the UTXO coins of the common swap path and for shielded coins (CRD ch.51 §51.6J). 0.5.3 made a
> legacy swap follow its EVM payment after a broadcast that no node accepted (CRD ch.35, status note of
> 2026-12-11 after R35.1.12; ch.51, status note of 2026-12-11 after R29). This plan carries both to the other
> sends and the other coin families, and puts the nonce reads of an EVM coin under one rule. Every part is a
> KDF Reloaded addition from the maintainer's order of 2026-12-12 and takes no reference input. Each part
> states in its CRD text what a peer or a client can see of it.

## Parts

The parts are built in this order, each as its own PR into `dev` with its CRD text, tests and changelog entry.

### EVM: the coin's own transaction after a send

1. **The look after an accepted send.** After a broadcast that a node accepted, the coin asks its nodes for
   the transaction at 15, 45 and 105 seconds and sends the same signed bytes again while nodes of fewer than
   two hosts return it. The send itself and the swap step go on unchanged. CRD ch.35, status note of
   2026-12-12 after R35.1.12. *Built in PR #616.*
2. **The fee, the claims and the refunds of a legacy swap after a failed send.** The five sends that are not
   the swap's payment follow a kept transaction as the payment stages do: the same bytes are sent again within
   a bound, a transaction a node holds counts as sent, and the taker's claim that failed in a running swap is
   sent again as after a restart, on every coin family. CRD ch.51 §51.6M (R140 to R146). *Built in PR #625.*
3. **The EVM steps of swap protocol v2 after a failed send.** After the shape of the v2 events and abort
   reasons is set (plan [`swap-v2-state-and-abort-reason-naming`](swap-v2-state-and-abort-reason-naming.md)).
13. **The look for a kept transaction that a node holds.** A transaction of a failed send that a node holds
    (part 2) gets the look of part 1, once per transaction: at a second broadcast that a node takes or already
    has, and at a read that shows it returned by a node and not mined. CRD ch.35, status note of 2026-12-14
    after R35.1.12. *Built in PR #629.*

### Recovery status, stage 2

4. **The transaction of a failed send in the swap events.** The six send-failure events of a legacy swap carry
   the id and the bytes of the transaction whose send failed. The stored record keeps both; every redacted
   copy (status answers, event stream, published report) keeps the id only; `my_swap_recovery_status` lists
   them in full. The v2 counterpart follows part 3. CRD ch.51, status notes of 2026-12-14 after R50A, after R105
   and in §51.6I; ch.44, status note of 2026-12-14 after R44.8A.2. *Built for legacy swaps in PR #627.*
5. **EVM and ERC20 in the recovery record.** The recovery entry before the broadcast, its outcome and the
   repeated recovery with the recorded transaction, as §51.6J has them for UTXO coins. CRD ch.51 §51.6J, status
   note of 2026-12-14. *Built in PR #630.*
6. **QRC20 and SLP.**
7. **Tendermint and Sia**, each with its own statement of what a refused broadcast is.
8. **The recovery preview for swap protocol v2.**
9. **Solana and Lightning**, covered in full.

### The taker's claim

14. **The taker claims until the claim is in.** Once the maker has spent the taker payment, a legacy taker tries to
    claim the maker payment, and watches a claim it has sent, until the claim is confirmed or the maker's refund is.
    No number of tries and no deadline ends the swap before. The saved swap shows the state of the tries. CRD
    ch.51, status note of 2026-12-17 at the end of §51.6M. Added by the maintainer's decision of 2026-12-15. *Built
    in PR #649.*
15. **The recovery call for a swap that is still claiming.** `recover_funds_of_swap` starts a try in the running swap
    and answers with its result. CRD ch.51, second status note of 2026-12-17 at the end of §51.6M. *Built in PR #654.*
16. **Swaps opened again that ended while the taker could not claim.** When the node starts, it looks again at such a
    swap and claims the maker payment when it is still unspent. The answers of a failed swap that got its funds later
    carry `recovered_later`. CRD ch.51, status note of 2026-12-18 at the end of §51.6M. Added by the maintainer's
    decision of 2026-12-15. *Built in PR #658.*
17. **The taker's own missing refund.** When the maker's refund is confirmed and the taker payment is still unspent,
    the swap refunds the taker payment; finished swaps of older versions too. CRD ch.51, second status note of
    2026-12-18 at the end of §51.6M. Added by the maintainer's decisions of 2026-12-18. *Built in PR #659.*

### EVM nonce handling

10. **One rule for every nonce read.** `withdraw` and the other signing sites use the guarded read and the
    record of accepted nonces that the swap send uses (CRD ch.35 R35.1.12A). The nonce of a send comes from
    the agreement of the nodes; a node whose answer stands alone is logged and left out of that read. The lock
    of a send is held per chain and address. The wait for the pending nonce after an accepted send gets a
    bound and a pause after a failed read (CRD ch.35 D35.9). Built after part 5. CRD ch.35, status note of
    2026-12-14 after T35.41. *Built in PR #633.*

### EVM: the search for a claim or a refund

11. **The log search of a node asked on its own.** For a payment the swap contract shows as claimed or refunded,
    each node's search takes its windows in turn from the tip and from the payment, keeps the blocks it has
    scanned for the session, and goes on without the payment's receipt. The error of the recovery's time limit
    says how far each node got. CRD ch.17, status note of 2026-12-13 after R17.8.3a; ch.39, status note of
    2026-12-13 after R39.5.5. Added by the maintainer's order of 2026-12-13. *Built in PR #624.*
12. **A log window per node.** A node that is asked on its own keeps the range it answers as its own window; the
    limit of one node no longer shrinks the window of the coin's other nodes. A coin's `logs_block_range` can
    then be set to what its widest node serves. CRD ch.17, status note of 2026-12-14 after R17.8.2. Added by the
    maintainer's decision of 2026-12-14. *Built in PR #631.*

## Non-goals

- No automatic retry of a failed recovery: that is the decision of plan
  [`swap-recovery-retry-switch`](swap-recovery-retry-switch.md).
- No change to what a peer validates in a swap.

## Related

- [`swap-transaction-path-hardening`](swap-transaction-path-hardening.md), areas 2 and 3.
- [`swap-v2-state-and-abort-reason-naming`](swap-v2-state-and-abort-reason-naming.md).
- CRD ch.51 §51.6J and §51.6L; CRD ch.35 R35.1.12, R35.1.12A and D35.9.
