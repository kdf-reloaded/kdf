# Plan: v1 watchers for more coin families, maker-side jobs and watcher follow-ups

**Status:** planning (family order proposed; Spec Reader questions open) — **Last reviewed:** 2026-12-28

> **Context:** plan [`v1-taker-watchers`](v1-taker-watchers.md) made the v1 taker watcher work for the
> UTXO-standard, BCH and QTUM families and kept watcher jobs over a restart (PRs #691, #698, #703, #706, #712, #713
> and #715). It left out the other coin families and any job for the maker. This plan takes those up, with the
> watcher follow-ups found since, and the parity item B-7 of plan
> [`0.6.0-crd-parity-gaps`](0.6.0-crd-parity-gaps.md).
>
> The reference behavior is CRD ch.09 §9.10A (items 1–21). What Reloaded already binds is ch.09 §9.10B (B1–B13)
> and its status notes. This plan names items of §9.10A as "item N".

## Scope

| In | Out (later plans) |
|---|---|
| Watcher follow-ups for the families that already take part, first the resend of the maker's claim | v2 watchers |
| v1 taker jobs for ARRR, SLP, Siacoin, QRC20, EVM and ERC-20 tokens, TRON | a watcher announcement, choosing or paying a watcher, a watcher's acknowledgment to the taker |
| v1 maker-side jobs | hardware-wallet and external-signer coins |
| B-7: SHA3 transaction ids for KCN and LCN, after a coins-side check | Lightning, Tendermint, Solana, NFT kinds |

One PR per step, each branched from dev. A step that needs reference answers starts only after its CRD chapter or
status note has passed the Dirty Gate. A step that is Reloaded-original starts from a clean-side status note.

## What every family needs

A watcher job needs four things from both coins of a swap: a check of the taker's fee, a check of the payment, a
spend search, and the transactions it sends. On the UTXO families the transactions are the taker's pre-signed
templates (item 3); the watcher adds the secret to the claim template's input script, which the signature does not
cover (item 4).

| Family | Claim template with the secret added | Refund template | Constraint | Reference position |
|---|---|---|---|---|
| ARRR | expected to work: the transparent HTLC input's script is outside the shielded signature hash, as on UTXO | expected to work | a template must not expire: expiry height 0, or a check of how Reloaded builds HTLC spends. A shielded output needs no anchor (only a shielded spend does), so a template depends only on its expiry height and its transparent input | opts out (item 11) |
| SLP | expected to work: a BCH transaction | expected to work | the spend carries the token outputs; who pays the fee when the HTLC output holds only dust | opts out (item 11) |
| Siacoin | expected to work: ch.20 §20.10 D7 records that the V2 signature hash excludes each input's satisfied policy, and PR 2 of `v1-taker-watchers` (PR #703) added the secret insertion D7 missed | built in Reloaded (ch.20 D7) | Sia V2 transaction rules | opts out (item 11) |
| QRC20 | not possible as a template: the secret is in the contract call, which the taker's signature covers | possible as a QTUM transaction from the taker's address, if the input it spends stays unspent | the contract sees the address of the spent input as the caller, so the kept input fixes the caller and pays the fee; gas price and gas limit are fixed at signing (QTUM's minimum gas price is stable) | opts out (item 11) |
| EVM, ERC-20 | not possible: the v1 claim takes the receiver from the caller, so only the receiver can make it, and its call data holds the secret | not workable for a node with more than one swap: a pre-signed call owns one account nonce (see X2) | a watcher can act only through the contract's reward form, with the watcher paying gas | reward form only, behind a run-time variable; at `v3.0.0-beta` not usable (item 10) |
| TRON | not possible, as EVM; the reward form is no route, since the reference has no TRON swap | plausible: a TRON transaction has no account nonce but a reference block and an expiration, so other transactions of the account do not void a signed refund | the expiration limit and the age limit of the reference block, still to check in the TRON protocol documentation, against the taker lock time; the fee limit is fixed at signing | refuses TRON swaps (ch.21 §21.11B, F21.B1 and F21.B3) |

The EVM row rests on the v1 contract interface that Reloaded uses, checked on 2026-12-26 in this repository:
`receiverSpend` takes the payment id, amount, secret, token address and sender, and `senderRefund` the payment id,
amount, payment hash, token address and receiver. Neither takes the acting party, so the claim takes the receiver,
and the refund the sender, from the caller. A call from any other address cannot match the payment and fails; it
does not pay the third party. This is inferred from the interface; the Step 7 brief confirms it with a local test
chain, where a third address calls the claim and the call reverts.

## Proposed order

1. **Step 1: follow-ups for the families that take part now.** No reference input. First the resend of the
   maker's claim (maintainer's decision of 2026-12-26, see Step 1). Small, and it improves every job that runs
   today.
2. **Step 2: ARRR taker jobs.** UTXO-like templates; no reference input. The first family with a large own value
   for Reloaded users.
3. **Step 3: SLP taker jobs.** UTXO-like; the fee question is Reloaded-own.
4. **Step 4: Siacoin taker jobs.** Most coin methods exist (ch.20 D7); the claim template becomes possible with
   PR 2's secret insertion.
5. **Step 5: maker-side jobs** for every family that has taker jobs by then. Reloaded-original. It needs one
   reference answer (G2) before its payload is chosen.
6. **Step 6: QRC20 and TRON refund-only taker jobs** (X3, X7). One PR per family. QRC20 jobs are published by
   a Reloaded taker and taken by Reloaded watchers only.
7. **Step 7: EVM and ERC-20** through the contract's reward form, between Reloaded nodes only (X2).
8. **B-7** is independent of the watcher work. It runs when its coins-side check (below) is answered and the
   maintainer decides it, as one small PR.

ARRR, SLP and Siacoin come before the maker side, because the maker side then covers them in the same step. EVM
comes last, because it depends most on reference answers and on a decision about the contract's reward form.

## Spec Reader questions

> **Answered (2026-12-26).** The answers to G1–G3 and E1–E9, and to a queued question on a taker that pays no
> DEX fee, are in ch.09 §9.10C (PR #735); they passed the Dirty Gate. G2: the watcher message has only variant 0,
> so new variants collide with nothing. The questions stay below as asked.

For dispatch through the orchestrator, against the rows `v2.6.0-beta` and `v3.0.0-beta` of ch.02 §2.15A, as one
watcher round. The answers go into a dated reference record in ch.09, after §9.10B, and pass the Dirty Gate before
any step uses them. Steps 1 to 4 need none of them: item 16 (both coins enabled and opting in) and item 20 already
say that a reference watcher drops an ARRR, SLP or Siacoin payload.

**General (G):**

- **G1.** Item 16 says that a reference watcher does not admit a payload whose coins do not both opt in, and item
  20.3 says how a message that fails to decode is propagated. How does the consumer propagate a payload that
  decodes but is not admitted (an SLP token, ARRR, Siacoin, QRC20, a TRON coin, or an EVM coin on a node without the
  variable of item 10.4), for a relay and for a non-relay?
- **G2.** Item 20.2 says the decoder refuses any variant index other than 0 at both rows. Is any index above 0
  defined, reserved or read anywhere else in the node, so that a Reloaded-only variant with that index could
  collide?

The transaction-helper topic needs no question: ch.51 R50B's receiver note (gated on 2026-11-04) already says what
a reference receiver does with a message for a coin it did not enable with `enable` in native mode.

**EVM and ERC-20 (E), for Step 7; E7 also for Step 6:**

- **E1.** In a v1 legacy swap, when does a reference taker or maker pay with the reward form of the swap contract
  (item 10.1 names the reward-form payment calls)? Which conditions decide it, which side decides, and which
  negotiation message, if any, carries the choice? How are the reward arguments of the payment set (amount,
  recipient, any flag)?
- **E2.** Does a reference maker accept a taker payment made with the reward form, and does a reference taker
  accept such a maker payment, at each row? What does the validation check in the reward arguments? At
  `v3.0.0-beta`, whose bundled interface has no reward-form method (item 10.5), what happens when the counterparty
  pays with the reward form? What does the validation do with a reward-form payment when the run-time variable of
  item 10.4 is off?
- **E3.** When a reference node claims or refunds a reward-form payment for itself, which contract method does it
  call, and does the reward go to anyone in that case?
- **E4.** Does the reference expect the reward-form methods on the same contract address as the plain v1 methods,
  or does it read a separate contract address or coin setting for them?
- **E5.** For a swap where one coin is EVM or an ERC-20 token, what does a reference taker put in the claim
  template and refund template positions of the payload (items 3 and 20)? Does it publish at all when the EVM coin
  does not opt in?
- **E6.** How does the reference EVM watcher find a spend of the taker payment or of the maker payment (an event
  query, the `payments` view, or another lookup), and which confirmation rule does it use before it treats its own
  call as done?
- **E7.** Does a reference QRC20 swap ever use the reward form of its contract (as payer, or by accepting a
  counterparty payment made with it)? Item 11 records that QRC20 opts out of watching; this asks only about the
  payments.
- **E8.** Does a reward-form payment use the same `payments` storage (state, payment hash, lock time) and the same
  payment, claim and refund events as a plain v1 payment, with the id not indexed? Reloaded's payment reads, its
  search for its own payment and its spend scans read exactly these.
- **E9.** How is the reward amount set against the gas price at the time of the watcher's call? Does a reference
  watcher skip a job whose reward is below its expected gas cost?

**Families without questions.** ARRR, SLP and Siacoin opt out at the reference (item 11), and TRON swaps are refused
there (ch.21 §21.11B). Their jobs are Reloaded-only and invisible to a reference peer: a reference watcher does not
admit their payloads (item 16; G1 asks only about propagation), and the transactions are the ones the swap already
defines. The maker side is Reloaded-original: the reference maker publishes nothing on a watcher topic and has no
handler for watcher messages (item 15). G2 settles its payload index.

## Decisions

For the maintainer, through the orchestrator. The reference answers to G1–G3 and E1–E9 are in ch.09 §9.10C
(PR #735).

| # | Question | Options | Proposal |
|---|---|---|---|
| X1 | The order of the steps | (a) as proposed above; (b) the maker side before the new families; (c) EVM first, once the answers are in | **(a)**. Decided 2026-12-26: (a) |
| X2 | EVM and ERC-20 | (a) watcher jobs through the contract's reward form, if E1–E4 and E8 show a form that Reloaded and reference peers both accept. A Reloaded taker that pays with the reward form to a reference maker that cannot validate it breaks the swap toward the reference, so either the reward form is used only toward peers known to accept it, or the break is a decision of its own; (b) refund-only jobs from a pre-signed refund call. Practically not workable: the call owns nonce n, so any other transaction of the taker's address at n (another swap's payment, a withdraw, an approval, a replacement of a stuck transaction) voids it, and skipping n holds every later transaction until n is mined; the address can then send nothing else until the swap ends, which rules out parallel swaps. The fee is fixed at signing: on an EIP-1559 chain the account must hold the maximum fee times the gas limit at broadcast, and on a legacy-price chain a high price is paid in full and a low one may not be mined hours later; (c) no v1 watcher for these families, leaving them to v2 watchers. Considered and not proposed: a fresh HD address per swap, so the refund owns its nonce, at the cost of an extra funding transaction per swap and a new payment-address model | **(c)**, unless E1–E4 and E8 show a reward form that both sides accept. Decided 2026-12-26: (a), between Reloaded nodes only; §9.10C E2 shows that no reward form is accepted by both a Reloaded and a reference node, so a swap with a reference node keeps the plain form and has no v1 watcher (Step 7) |
| X3 | QRC20 | (a) refund-only jobs from a pre-signed QTUM transaction, the taker keeping one input aside for it; (b) no v1 watcher for QRC20; (c) as X2 (a), if E7 shows the reward form | **(a)**; (c) is gone, since §9.10C E7 says a reference QRC20 swap never uses the reward form. Decided 2026-12-26: (a). The jobs expect Reloaded nodes only: only Reloaded watchers take them, because a reference watcher drops a QRC20 payload (§9.10C G1), and a reference taker never publishes one. A reference node in the watcher role or as the taker gets no v1 watcher help, and there is no workaround |
| X4 | What a maker-side job does | (a) two payloads: a *claim payload*, published right after the maker has broadcast its own claim of the taker payment, so that watchers send that claim again until it is final (as in Step 1); and a *refund payload*, published when the maker's wait for the taker payment ends without one, so that a watcher refunds the maker payment after the maker lock time; (b) the claim payload only; (c) as (a), but the refund payload is published right after the maker payment and carries what a watcher needs to find the taker payment by its script, and the watcher refunds only when no taker payment exists or its refund is final | **(a)**, with the rule that a watcher never refunds the maker payment once the taker payment was claimed with the secret. "Claimed with the secret" includes a claim seen but not yet confirmed and the watcher's own broadcast of the maker's claim, because the secret is public from the broadcast on. Decided 2026-12-26: (a) |
| X5 | How the maker's payloads travel | (a) new variants of the existing watcher message, one per payload kind of X4, which reference watchers drop (item 20.2; G2 checks the indices); (b) a Reloaded-only topic | **(a)**, if G2 shows the indices are free. Decided 2026-12-26: (a) |
| X6 | B-7 | (a) the coin key of the parity plan; (b) a ticker rule; (c) not done | **(a)**, proposed on 2026-12-26 and not decided: the check whether LCN creates version-8 transactions comes first (B-7 below) |
| X7 | TRON | (a) refund-only jobs from a pre-signed refund, if the expiration limit and the reference-block age limit of the TRON network leave the refund valid at the taker lock time with a margin; (b) no v1 watcher for TRON | **(a)**, if the check of the limits holds. Decided 2026-12-26: (a), if the limits hold |
| X8 | A maker's claim that competes with the watcher's own refund of the taker payment (after the refund, B8). Today the watcher keeps sending its refund until the claim is final. If the refund wins, the secret is public through the claim, so the taker gets its payment back and can also claim the maker payment | (a) as today; (b) once the maker's claim is seen, the watcher stops sending its refund, sends the maker's claim again instead (as in Step 1) and claims the maker payment for the taker once the claim is final; (c) as (b), but it sends its refund again if the maker's claim disappears from the backend | **(b)**, as a small PR in Step 1; Step 1's first PR leaves that state as it is. Open point for that PR's status note: (b) needs a time bound. If the maker's claim becomes final too close to the maker lock time, the maker can refund its payment and the taker loses both, so (b) applies only while the maker lock time minus a margin is ahead, and after that the watcher acts as in (a). Decided 2026-12-26: (b), with that time bound |

## Time limits (all steps)

Decided on 2026-12-27, the same for v1 and v2 watchers:

- **Deadlines and waits.**
  - A *deadline* comes from the protocol. It is the earliest moment the other party can take the funds that an
    action protects, read from the lock time in the payment's script itself (not computed from the swap start
    and the lock duration), less the margin of the action's coin.
  - A *wait* is the watcher's own choice: how long a party is left to act alone, the intervals and pauses, and
    the job's end.
- **The margin of a coin:** 3 times the average block time of its coins-file entry, at least 60 seconds; 600
  seconds when the entry gives no block time.
- **Deadlines:**
  - the claim of the maker payment for the taker: by the maker payment's lock time less the maker coin's margin
    (the *claim deadline*);
  - the watcher's refund of the taker payment: by the claim deadline less the taker coin's margin. The refund can
    be raced by the maker's claim, and the claim of the maker payment must still make its own deadline after that;
  - a maker-side claim payload (Step 5): published by the taker lock time less the taker coin's margin; watchers
    may still send it again after that;
  - TRON (Step 6): a job is admitted only if its refund template stays valid until the refund deadline plus the
    TRON coin's margin.
- **Waits get a random delay, and deadlines win.**
  - Each job draws one share of 0 to 10 percent, keeps it over a restart, and stretches each wait by it from
    where that wait begins: the refund start is the taker lock time plus (`refund_start_factor` − 1) times the
    lock duration, stretched (by default 1.5 to 1.55 times the lock duration after the swap start); a factor below
    1 gives no wait after the taker lock time, so a refund is never scheduled before its lock time; the wait for
    the taker's own claim and the end of the taker-payment check begin at the swap start; intervals and pauses are
    stretched by their own length. The delay never shortens a wait, and it never moves a deadline.
  - Every action that guards a deadline is started by that deadline at the latest, whatever the delay or the
    configuration says. A configured factor past its deadline is cut to it, with a warning when the job starts.
    A refund deadline at or before the taker lock time also gives a warning when the job starts: the job is still
    admitted, and its refund waits for the taker lock time, as the coin's refundability check requires.
  - The job's end gets no delay. A taker job ends when it is settled, or 30 days after the maker payment's lock
    time, the last lock time of the swap, as a maker job does (decided on 2026-12-28).
  - A look runs exactly at the refund deadline and at the claim deadline: a pause of the waits that follow the taker
    payment ends at the next of these two deadlines still ahead, so the first round after a deadline comes at that
    deadline, not up to one search interval after it.
  - From the refund deadline on, the waits that follow the taker payment, before and after a claim or refund,
    look at least every third of the smaller of the two coins' margins (at least 1 second), so that one
    undetermined answer does not push an action past its deadline.
- **The claim of the maker payment after the taker lock time** (decided on 2026-12-28). Before the taker payment's
  lock time (the swap start plus the lock duration), once the wait for the taker's own claim (below) has ended, the
  watcher claims the maker payment at once on the maker's claim of the taker payment. From that lock time on, a
  refund of the taker payment can replace the maker's claim, so the watcher waits for that claim to become final
  before it claims the maker payment, whether a refund is seen or not, and never past the claim deadline: from the
  claim deadline on, it claims the maker payment while the maker's claim is still seen.
- **A maker's claim that is seen and not final** (decided on 2026-12-28, the same for v1 and v2 watchers; X8 with
  its time bound). Once the maker's claim of the taker payment is seen and is not final, the watcher holds its
  refund of the taker payment back and sends that claim again until the refund deadline. From the refund deadline
  on, it may send its refund again or start one, each time only after a look in that round that found the maker
  payment not claimed, or found it refunded. From the claim deadline on, it claims the maker payment while that
  claim is still seen (above). The refund is not given up for good: a seen claim may never confirm, and the claim of
  the maker payment may miss the maker lock time, so the taker keeps the refund of its own payment as a second
  chance.
- **The taker's own chance.** The watcher waits for the taker's own claim until the swap start plus
  `wait_maker_payment_spend_factor` times the lock duration (default 1.0), delayed, never past the claim
  deadline.
- **Maker side (Step 5).** The refund of the maker payment starts at the maker payment's lock time plus
  (`refund_start_factor` − 1) times the lock duration (none for a factor below 1), that wait stretched by the
  share. A maker job ends when it is settled, or 30 days after the last lock time.

## Step 1: follow-ups for the families that take part now

PR 1a, Reloaded-original, no reference input:

- **The watcher sends the maker's claim again** (maintainer's decision of 2026-12-26). The watcher already fetches
  the maker's claim of the taker payment to read the secret. It keeps those bytes and, while that claim is not
  final at the swap's confirmation count, broadcasts the same bytes again at each search interval. A refusal
  because the transaction is already known is the normal answer, not an error. The transaction is the maker's own,
  so it can pay nobody but the maker. The resend runs while the watcher waits for the taker's own claim and while
  it waits for the claim of the maker payment to become final, and stops when the maker's claim is final or the job
  ends. It does not run after the watcher's own refund, where the maker's claim competes with that refund (X8).
- Tests: an unconfirmed maker claim is sent again; a final one is not; a watcher that holds a secret from that claim
  still never sends its refund template.

> **Progress (2026-12-26).** PR 1a is PR #730, merged. PR 1b follows decision X8 (b): after a refund, while it
> follows the taker payment, the watcher sends the maker's claim again instead of its own refund, until the swap
> start plus 1.75 times the lock duration. Its clean-side status note goes into ch.09 §9.10B with that PR.

> **Progress (2026-12-27).** PR 1b is PR #739, merged. PR 1c is PR #742, merged. PR 1d follows. Each has its
> clean-side status note in ch.09 §9.10B:
>
> - **PR 1c:** a maker's claim of the taker payment that is not final no longer leads to the claim of the maker
>   payment at once.
>   - Before the help end, the watcher waits for that claim to become final, and sends it again meanwhile.
>   - From the help end on, it claims the maker payment while the maker's claim is still seen.
>   - It refunds the taker payment only when the maker payment is known not to be claimed, or is refunded.
>   - After a refund of the maker payment, only a watcher that has already claimed or refunded for the swap
>     refunds at once; the others wait for the refund start.
>
>   PR 1c keeps the help end of PR 1b (the swap start plus 1.75 times the lock duration) as it was reviewed.
> - **PR 1d** brings the time limits above to the Step 1 jobs:
>   - the two deadlines, taken from the lock time in the maker payment's script;
>   - the random delay of the watcher's own waits, cut at the deadlines;
>   - the help end, replaced by the refund deadline where a refund is held back and by the claim deadline where
>     the claim of the maker payment is held back.

> **Progress (2026-12-28).** PR 1d is PR #757. Besides the time limits above, it builds three decisions of
> 2026-12-28: the maker payment's lock time read from the claim template is accepted only from the taker lock time
> up to the swap start plus twice the lock duration plus the admission's start-skew allowance, and outside that
> range the job stops with the error outcome; in the waits after a refund, a refund after a seen maker's claim is
> sent or started only after a look at the maker payment; and the job ends 30 days after the maker payment's lock
> time, which a resumed older row also gets stored. PR 1d is the last PR of Step 1 decided so far.

PR 1e, Reloaded-original, no reference input (maintainer decisions of 2026-12-29):

- **The wait for the refund keeps searching the taker payment.** A job that decided to refund waited only for the
  taker coin to let the refund go, and slept a pause that the coin's answer gave in full. When the taker coin's
  chain stalls, a maker's claim of the taker payment can wait in its mempool with the secret public, while the job
  does not see it and so does not claim the maker payment before the maker payment's lock time. Now each round of
  that wait searches the taker payment first, except the first, which uses the answer that led to the wait:
  - a determined "not spent" goes on to the refundability check, and the refund is sent when the coin lets it go;
  - a round whose search has no determined answer sends no refund, also when the coin would let it go;
  - a maker's claim found leads where the wait for the spend would lead: from the taker lock time on, a final claim
    to the claim of the maker payment and a claim that is not final to the wait after a claim, which applies the
    rule of 2026-12-28;
  - a refund found leads to the wait after a refund that the watcher did not send;
  - a job that came to the refund wait because the maker payment was refunded has nothing to claim: a claim that is
    not final does not hold its refund.
- The pauses of that wait are cut like those of the waits that follow the taker payment: never longer than the
  search interval, shorter from the refund deadline on, and a round at each deadline.
- Tests: the stalled taker coin with the maker's claim found while the job waits, entered from the wait for the
  spend and after a refund the watcher did not send; a final claim; an undetermined search while the coin lets the
  refund go; the entry with the maker payment refunded; a refund found; the rounds at both deadlines.

Planned follow-ups, Reloaded-original, no reference input (maintainer decisions of 2026-12-29 and 2026-12-30;
plan [v2-swap-watchers](v2-swap-watchers.md), decisions 16 to 18, which hold for v1 and v2 jobs alike):

- **The shorter pause ends at the maker payment's lock time.** Today a job keeps the shorter pause from the
  refund deadline until its end. From the maker payment's lock time on it pauses at the search interval with the
  spread.
- **Long waits back off.** From then on each further round that changes nothing doubles the pause, up to one
  hour with the spread, but only while no spend of either payment is seen that is not yet final. A round that
  finds a change goes back to the interval.
- **An unclear look from the refund deadline on.** From the refund deadline on, an unclear look at the taker
  payment no longer holds the refund of the taker payment. Each such refund needs, in the same round, a clear
  look that found the maker payment not claimed, or refunded. For that look one host's answer is taken when the
  other is silent; that is a deliberate exception to the agreement of two hosts (ch.51 R100), and the PR records
  it in a CRD status note. Between two attempts the watcher changes the pair of hosts it asks, and leaves out a
  host that disagreed or was silent in the attempt before.

Progress note of 2026-12-30: PR #772 builds the first two follow-ups (CRD ch.09 §9.10B, status note of
2026-12-30). Before the maker payment's lock time, the read of the secret of the maker's claim and the wait for a
claim of the maker payment to be final now keep the shorter pause and a look at each deadline too. The third
follow-up is not built yet.

Progress note of 2027-01-01 (maintainer decision of 2027-01-01): since the fee of a pending claim is raised, the
maker's claim of the taker payment can be replaced by a variant with another transaction id. The wait for the
taker's own claim, the read of the secret and the wait for the claim of the maker payment to be final judged the
claim's finality by the claim first seen, which a replaced claim never answers. They now search the taker payment
once per round while the claim is not known final and use the claim found, as the waits that follow the taker
payment already do (CRD ch.09 §9.10B, status note of 2027-01-01). Tests: a replaced claim that becomes final ends the
job as claimed, the pauses follow the back-off, and a claim that is not replaced is read as before.

Later follow-ups go into this step as separate PRs when they are decided, for example an indication in
`watcher::jobs` of whether the job store is open. Resending the taker's payment is not decided and not part of
this plan.

## Steps 2 to 4: ARRR, SLP and Siacoin taker jobs

Each step is one PR with the coin methods (fee check, payment check, both templates, secret insertion, spend
search) and the opt-in, after a clean-side status note in ch.09 §9.10B that states the family's rules. Each brief
first checks the open point of the family's row in the table above:

- ARRR: a template that does not expire; the shielded output of a claim; the transparent fee check.
- SLP: the token outputs of the spend and who pays its fee; the payment check of the token amount position.
- Siacoin: the claim template with the secret added under the V2 rules, and the fee check's missing binding to the
  swap (ch.20 D7).

Tests per family: template bytes pinned; the secret insertion; the checks with each refusal; the spend search. Lab:
rows 1 and 2 of the `v1-taker-watchers` lab for the family, against a Reloaded maker.

## Step 5: maker-side jobs

Reloaded-original, shaped by X4 and X5. The status note in ch.09 §9.10B binds:

- what each payload holds (the swap id, the secret hash, the payment identifiers, the lock times, and the maker's
  claim of the taker payment or its refund of the maker payment), signed by the maker's HTLC key, as new variants
  (X5);
- for the claim payload, which is public on the topic, so that every node, the taker included, learns the secret
  when it is published:
  1. it is never published before the maker has broadcast the same claim itself;
  2. it is never published at or after the taker lock time, because the taker could then claim the maker payment
     and also refund its own payment while the pre-signed claim, with its fixed fee, is still unconfirmed;
  3. watchers send that claim again until it is final, as in Step 1;
- that "broadcast" in rule 1 means found again on the network: the maker publishes the payload only after a read
  has shown its claim, not after its own send alone returned. A send that failed without notice would otherwise
  make the secret public with no claim on the chain;
- what the watcher checks before it acts, and the rule of X4. Before a watcher sends a claim again it ties the
  payload to the chain: the claim spends a taker payment that exists and pays the swap script built from the
  payload's keys, hash and lock time; the payload's signer is that script's maker key; and the secret in the claim
  hashes to the secret hash. A payload that fails one of these starts no job. Maker-side jobs count against the
  limits of the taker jobs, and their fields have length bounds;
- the maker's record of a watcher's action, as D9 of `v1-taker-watchers` does for the taker;
- that reference peers see nothing new: the transactions are the maker's own.

Lab: the maker stops right after its own claim, and a watcher sends that claim again until it is final; and the
taker never pays, the maker stops after the end of its wait, and a watcher refunds the maker payment after the maker
lock time.

## Steps 6 and 7: QRC20, TRON, EVM and ERC-20

Step 6 is shaped by decisions X3 and X7; its TRON PR first checks the expiration and reference-block limits in the
TRON protocol documentation. The QRC20 jobs expect Reloaded nodes only (X3); the PR's documentation says that only
Reloaded watchers take them and only a Reloaded taker publishes one, with no workaround.

Step 7 follows decision X2: the contract's reward form, between Reloaded nodes only. The reference behavior it
builds on is ch.09 §9.10C, items E1 to E9. The step opens with a clean-side status note and, where a reference
answer is still needed, a Spec Reader question. It needs:

- **Knowing that the peer is a Reloaded node.** A swap uses the reward form only when both sides know, before
  either payment, that the other side is a Reloaded node that has agreed to the reward form. Otherwise the swap
  keeps the plain form and has no v1 watcher. How this is signaled is the step's first design point; the signal
  must be one that a reference node ignores without failing the swap, which needs a Spec Reader answer for the
  message chosen. Each side decides the form once, at the swap's start, and saves it with the swap (§9.10C E3 shows
  what goes wrong when the choice is kept in memory only).
  The reference already has one reward-carrying message: the second form of `TakerFee`, which carries the reward
  amount (§9.10C E1.2), while Reloaded sends only the bare form (E2.4). The signal must not be that second form,
  and Reloaded sends that form only to a peer already known to be a Reloaded node that agreed. Whether a swap
  between two Reloaded nodes uses the taker's announced amount, as the reference does (E1.2 and E1.5), or has each
  side compute its own is decided in the step's status note.
- **The deployed contract.** The reward-form methods must exist at the swap contract that the swap uses on that
  chain; the interface alone does not say so (§9.10C E3 and E8). The step checks each chain's deployed contract
  (on a local test chain first, then per chain in the coins data) and keeps the plain form, with no watcher, on a
  chain whose contract lacks them.
- **The reward-form calls in Reloaded's v1 contract interface:** payment, claim and refund in the reward form, and
  the check of a counterparty payment made with it (§9.10C E1 to E3).
- **The watcher side:** the check of the taker payment, the spend search and the watcher's own call (§9.10C E4 to
  E6 and E9), and how the reward amount is set (E1.3).
- **Out of the first Step 7 PR:** the reward that the reference adds to a UTXO-standard or BCH taker payment when
  the maker coin is EVM (§9.10C E1.6). The UTXO side's watcher spends are templates that pay their fee from the
  output. If a later PR needs it, it is a decision of its own.
- **Limits on the watcher's own call.** Here a watcher spends its own coins on gas, so a job must not be able
  to waste them. The step's status note sets: a trial run of the call before it is sent; a cap on the gas price
  and on the gas limit of one job; a gas budget per day; contracts and tokens from the coins file only; a reward
  that covers the gas; and the spread between watchers, since only one of several watchers can earn one reward.
- **A lab row** between two Reloaded nodes, and one with a reference counterparty that shows the swap keeps the
  plain form and completes.

## B-7: SHA3 transaction ids for KCN and LCN

As described in plan [`0.6.0-crd-parity-gaps`](0.6.0-crd-parity-gaps.md), B-7. The coins-side check comes first:
whether KCN and LCN are still live and with which servers, whether LCN creates version-8 transactions in practice,
and whether a Reloaded-only key in the shared coins file is acceptable. Then decision X6, then one PR.

Checked on 2026-12-26: both coins are in the coins file as wallet-only, each with five Electrum servers, and one
server of each answered. Whether LCN creates version-8 transactions in practice is still open and comes before the
decision.

## Risks

| Risk | Mitigation |
|---|---|
| A Reloaded-only payload or variant reaches reference watchers | items 16 and 20 already say that a reference watcher does not admit such a payload and drops an unknown variant without a penalty; G2 before Step 5 |
| A template that expires or loses its input before the watcher needs it | the family's status note binds expiry and input rules; tests pin them |
| The reward form changes the on-chain payments | the reward form only between Reloaded nodes that both agreed to it (X2), saved with the swap; a lab row with a reference counterparty shows the plain form, and the swap completes, before Step 7 is marked ready |
| A deployed contract lacks the reward-form methods | Step 7 checks each chain's deployed contract and keeps the plain form, with no watcher, where they are missing |
| A maker job helps the maker against the taker | X4's rule; the status note binds it and a test covers it |
| The claim payload is public, so every node, the taker included, learns the secret when it is published | Step 5's three rules: never before the maker's own broadcast of the same claim, never at or after the taker lock time, and watchers send the claim again until it is final |
