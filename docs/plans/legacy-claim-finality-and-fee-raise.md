# Plan: a legacy swap's claim is final, survives a reorganization and is mined in time

**Status:** in progress (all four parts built: PRs #665, #676, #683 and #688, with the replacement at the cap in PR #707; open: the replaceable KMD claim after its regtest check, and no lab row of "Tests and lab" is recorded here) — **Last reviewed:** 2026-12-31

**CRD:** ch.51, new Reloaded-original status notes at the end of §51.6M, one per part, with their test rows. They
change R75 item 1, R82 item 1, R130 (item 1, the trigger of a resend, and item 5, no event), R133, R135 item 3 and
R138 (the bytes it broadcasts) by note only; no cleared sentence is edited. Clean side.

> **Context.** A legacy (V1) swap ends when its own claim of the counterparty's payment is confirmed: the taker's
> claim of the maker payment (R128) and the maker's claim of the taker payment (R133). Three things are missing.
> The maker counts its claim as confirmed after one confirmation, whatever the swap's setting for the taker coin.
> A finished swap whose confirmed claim a chain reorganization later removed cannot be recovered: the recovery
> refuses such a record before it looks at a chain (R75 item 1 for the maker, R135 item 3 for the taker). And a
> claim that waits unmined on a low fee is never sent with a higher one: R130 resends only a claim that was mined
> and failed, and R138 broadcasts the same bytes again. Found in lab runs of 2026-12-18; the maintainer's decisions
> of 2026-12-18 put all three into 0.6.0.

## Parts

Each part is its own PR into `dev`, with its CRD note, tests, changelog entry and plan line. The order is the order
below: part 1 first, because parts 2 and 3 read "confirmed" as part 1 defines it.

1. **The claim is confirmed at the swap's own count (both roles).**
   - The maker's `STAGE-CONFIRM-SPEND` reads its claim for the swap's taker-coin confirmation setting instead of
     at most one (`maker_swap.rs`, `confirm_taker_payment_spend`). A setting of zero still needs no read. The
     taker's stage already uses the swap's maker-coin setting (R128 item 1); the part adds the test that pins it.
   - Every place that writes `TakerPaymentSpendConfirmed` (maker) or `MakerPaymentSpendConfirmed` (taker) uses
     the same count. That includes R82 item 1 (the maker's refund look that finds its own claim): a claim with
     fewer confirmations than the setting is held there as "found but not confirmed" (R82 item 3) and is not
     recorded as confirmed.
   - The looks that only decide whether a refund may go ahead (R31a, R82, R83, R84) keep their one-confirmation
     rule. They record nothing as confirmed.
   - No notarization is required, as today (R128 item 1).
   - The count is read on the claim that the stage holds as its current claim, which is the claim a look adopted
     when a look found another spend with the swap's secret (R130 item 2). A reorganization that takes the claim
     below the count sends the stage back to waiting for it, not into a failure.
   - The taker's check of finished swaps at start-up (PR #658) takes a found claim as final only at the same
     count; with a setting of one it reads as before.
   - Impact: every swap end waits for as many confirmations of the claim as the swap waits for the payment it
     claims. On coins with a setting above one the swap shows as running for longer.
   - Known limit: a maker that reaches its refund deadline while its claim is mined but below the count ends
     with a failed refund, and the record is not corrected later. *Built in PR #665.*
2. **The recovery of a finished swap looks at its claim again (both roles).** `recover_funds_of_swap` on a
   finished swap whose record holds the confirmed claim (`TakerPaymentSpendConfirmed` for the maker,
   `MakerPaymentSpendConfirmed` for the taker) no longer refuses before a look. It searches the payment the claim
   spends, with the agreed read of R100 and R134, and answers:
   - *spent by the swap's claim* (a spend that carries the swap's secret), confirmed at the count of part 1:
     refuses as today;
   - *spent by the swap's claim, not yet at that count*: refuses with a text that the claim is found and not
     confirmed yet; nothing is built;
   - *unspent, agreed*: sends the claim again (`SpentOtherPayment`). On a coin whose claim is a UTXO-based
     transaction the recorded bytes are broadcast first. A new claim is built when a node does not take them for
     any other reason than a spent input, such as their fee or their bytes. A refusal that says the input is spent
     or in conflict means that another spend exists: the call refuses, builds nothing, and a later call looks
     again. On an EVM coin a new claim is built
     and signed through the coin's ordinary send, as R139 does. R114 to R118 apply to the send;
   - *the counterparty's refund, confirmed*: the swap's own payment may be refunded. The maker refunds the maker
     payment under the rules of R83 item 1. The taker refunds the taker payment when it is unspent, under the
     rules of the status note of 2026-12-18 about the taker's own refund (PR #659);
   - *the counterparty's refund found, not yet confirmed*: refuses, nothing is built;
   - *undetermined, failed or past its bound*: refuses, nothing is built.

   The look and the send run under the mark of a running recovery (R104), which the start-up check of finished
   swaps (PR #658) also takes, so they do not race that check or a second call. The recovery preview (R116) answers the
   same. No event is written and the run is unchanged. The flag
   `recoverable` stays false for such a record: the look needs a chain, and the flag is computed from the
   record. Impact: a node whose confirmed claim a reorganization removed can get it back with one call.
   *Built in PR #676.*
3. **The fee of a pending claim is raised, EVM (both roles).** In the claim wait (`legacy_claim_wait.rs`, and the
   taker's confirm stage in `taker_claim.rs`), a claim that no agreed read shows mined gets a replacement with a
   higher fee:
   - *When.* Raising starts when the claim is still unmined a set time after its send, and repeats at a set
     interval. It stops as soon as any variant of the claim is mined, and for good at the stage's end. The
     deadline it works against is the counterparty's refund time: the taker payment's lock time for the maker,
     the maker payment's lock time for the taker. The first raise comes 10 minutes after the send while more
     than half of that time is left, then every 10 minutes; in the last half, every 3 minutes.
   - *How.* The same claim (same secret, same key, same contract, same gas limit) is signed again with the
     nonce of the pending claim and a higher fee: at least the minimum step that nodes require for a replacement
     (commonly 10 % on both the fee cap and the tip of a type-2 transaction, or on the gas price of a legacy
     one), and at least the coin's current fee. A new coin call signs with a given nonce under the nonce lock
     of the address; the ordinary send path stays as it is.
   - *The nonce.* Under the nonce lock, before each replacement, the stage reads the variants it holds by hash.
     The nonce N of the pending claim is used again only when a variant of this claim is still known to a node
     at N and not mined. Otherwise the address's pending nonce count decides, which includes the transactions in
     the nodes' mempools: when it has moved past N, another transaction of the address may hold N, so a fresh
     claim is sent with a new nonce through the ordinary send; when it has not moved past N, the send at N is a
     plain send. A test covers another pending, not mined, transaction of the address holding N.
   - *Cap.* The fee of a replacement never exceeds 10 % of the claimed value; for a token, the cap of its coin
     setting. At the cap, the claim is left as it is and one warning names the swap and the coin.
   - *The look first.* Before each replacement the stage looks at the counterparty's payment as R130 item 2
     does. A spend with the swap's secret is adopted, a refund ends the stage as today, and an undetermined look
     sends nothing.
   - *Which transaction counts (interaction with part 1).* Every variant spends the same payment, so at most
     one can be mined. The stage keeps every variant it sent in this run. It counts confirmations only for the
     transaction that the agreed spend search finds spending the payment, never simply for the last one sent.
     Today one read of an EVM claim may wait until the stage deadline; with this part every read ends at the
     next raise or look time, as R138 already does on UTXO coins. Each look adopts the variant the agreed spend
     search finds, and the reads go on with that one. This also covers a restart that starts from the newest
     variant while an older one was mined. A reorganization that removes the mined variant before the count of
     part 1 sends the stage back to waiting, and raising may resume.
   - *Trace.* A replacement writes no event (as R130 item 5). Each one is written to the swap's recovery record
     as an entry of origin `swap`, so a restart, `my_swap_recovery_status` and part 2 see every variant. After a
     restart the stage starts from the newest variant of the record.
   - *Families.* EVM coins and their tokens only in this part. A coin without a replaceable pending transaction
     keeps the behavior of today.

   *Built in PR #683.* A token's cap is four times the fee of the claim's first variant (maintainer's decision of
   2026-12-21); the coin setting `claim_fee_raise_cap` replaces it, and 0 means no raise.
   At the cap one replacement at exactly the cap is sent where that is still a step above the pending fee, and
   raising goes on, as in part 4 (maintainer's decision of 2026-12-23; built in PR #707).
4. **The fee of a pending claim is raised, UTXO (both roles).** The same rules on UTXO-based coins whose nodes
   accept a replacement:
   - A claim on such a coin is built with an input sequence that signals replaceability (BIP 125). The claim
     branch of the HTLC script has no time lock, so the sequence does not change what the counterparty sees or
     validates. Coins not marked keep the final sequence and the broadcasts of R138.
   - *Lock time.* With the final sequence the claim's lock time is not enforced; with a replaceable sequence it
     is. A lock time taken from a server whose chain time is ahead of the node the claim reaches would make the
     claim not final there. A replaceable claim therefore carries the lock time 0, and every replacement the
     same. KMD, whose claim carries a lock time for its interest, is never marked, and neither is any other
     coin whose transactions need a lock time.
   - Which coins are marked: a coin setting, off by default, set in the coins file only for coins whose daemon
     relays replacements. No coin is enabled in this part.
   - A replacement pays its higher fee out of the claimed amount: the claim's output is lower, never below the
     coin's dust limit plus the cap of part 3.
   - Which transaction counts, the trace and the look are as in part 3. R138 broadcasts the newest variant.

   *Built in PR #688.* The setting is `claim_replaceable`; `true` refuses the activation of KMD and of a coin of
   the BCH protocol type. On such a coin the look also sees a claim that is not mined: it is kept as a variant and
   the raise goes on until a variant has a confirmation. At the cap one replacement at exactly 10 % is sent where that
   is enough, and raising goes on (maintainer's decision of 2026-12-21).

## Decisions

The maintainer's decisions of 2026-12-19:

- **Both roles.** Parts 3 and 4 raise the fee of the maker's claim before the taker's refund time and of the
  taker's claim before the maker's refund time, with the same code.
- **Timing.** The first raise comes 10 minutes after the send while more than half of the time to the
  counterparty's refund time is left, then every 10 minutes; in the last half, every 3 minutes.
- **Cap.** The fee of a replacement is at most 10 % of the claimed value. For a token, whose value the node cannot
  compare with the fee coin, the cap comes from a coin setting. The two sides are not equal: a raise costs at most
  its fee, while a claim that is not mined before the counterparty's refund time can cost far more.
- **UTXO coins.** Part 4 enables its setting for no coin. The coins file change follows per coin after a lab check
  of its daemon.

The maintainer's decisions of 2026-12-31, which replace the last item above:

- **UTXO claims are always replaceable.** Every legacy claim that the node sends itself on a standard UTXO coin and
  on QTUM signals replaceability, and its fee is raised by the schedule of part 4. The claim that a node prepares for
  a swap watcher to send stays final. The coin setting `claim_replaceable` is removed,
  with no opt-out, and no coins file entry is changed. A coin entry that still carries the key activates as before;
  the key is ignored, with one debug line. A daemon that refuses replacements, with or without an option that is
  off by default, ends the raises of that claim for the run with one info line. Nothing is persisted, so after a
  restart the node tries once more and stops again.
- **Scope.** SLP tokens, QRC20 tokens and shielded coins are not changed. A coin of the BCH protocol type keeps a
  final claim and no raise: its nodes relay no replacement.
- **KMD.** For now the KMD claim stays as today: final, with today's lock time, and no raise. Today that lock time
  is the HTLC's refund lock time, which lies in the future; a claim that signals replaceability with it would not be
  final until then. A follow-up makes the KMD claim replaceable with only a recent lock time, built fresh for every
  claim and every replacement, if a regtest check passes: a KMD claim with such a lock time that is sent again, as
  the same bytes, more than an hour after it was built.

## Tests and lab

- Unit tests with the scripted coin and clock for every answer above. For part 3: an older variant mined after a
  newer one was sent, a reorganization before the count, the cap, and a restart with replacements in the
  recovery record. Each part's breaking mutations must fail a test.
- Lab, EVM: a private chain with a reorganization by rewinding the head (part 2), and a node with a high minimum
  gas price that keeps the claim pending until the replacement (part 3).
- Lab, UTXO: needs a regtest daemon that relays replacements. Without it, part 4 is covered by unit tests only,
  and no coin is enabled.
- Lab, UTXO, after the decisions of 2026-12-31: a regtest check per daemon that a raise is taken, or that a refusal
  ends the raises with one info line; for KMD, the check of the follow-up above.

## Non-goals

- Raising the fee of a payment, a refund or the taker fee. Only the claim is covered.
- Families other than EVM and UTXO (Tendermint, Solana, Sia, shielded coins, TRON): their claims keep today's
  behavior.
- A start-up check of finished swaps for a removed claim, as PR #658 does for the taker's failed claim: part 2
  covers it on request only.
- Swap protocol v2: its own wait (`swap_v2_common.rs`) is not changed here.

## Related

- [`swap-recovery-made-complete`](swap-recovery-made-complete.md), parts 14 to 17.
- CRD ch.51 R75, R82 to R84, R128 to R139.
