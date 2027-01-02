# Plan: starting new version-two swaps

**Status:** planning — **Last reviewed:** 2026-12-26

**CRD:** ch.13 (version negotiation), ch.14 (state machine runtime), ch.15 to ch.17 (the version-two coin paths),
ch.51 §51.6G R100 and §51.6H, ch.52 (the version-two state machines, the status note after R18 on the family
switch). Umbrella plan: it orders the plans below and lists the questions for the Spec Reader. Each step keeps
its own plan, PR and CRD text. Target: 0.7.0.

> **Context:** written on 2026-12-26, at the start of 0.7.0. Since 0.5.0 a node resumes a version-two swap that
> an earlier run saved, but it starts no new one: every order and every taker request carries the legacy version,
> and every match starts a legacy swap. A resumed version-two swap follows the agreement of chain reads (R100).
> The 0.6.0 release lists version-two swaps as not ready, with four endings that `recover_funds_of_swap` cannot
> recover yet. This plan is the way from there to a node that starts version-two swaps.

> **Status note (2026-12-30).** Maintainer's decisions of 2026-12-30, recorded in plan
> [`v2-swap-watchers`](v2-swap-watchers.md), change step 6 and answer question 3. Step 6 covers the standard UTXO
> coins in 0.7.0; the EVM family is deferred until new version-two contracts exist, which are planned after 0.7.0
> (decision 23). Question 3 is answered: version two stays opt-in, behind `use_trading_proto_v2`, and is not the
> default (decision 24). No version-two swap starts in the browser build (decision 25). The text below is not
> rewritten yet.

## 1. Starting point (dev at 0.7.0-alpha.1)

- **Resumed swaps only.** Orders and taker requests are built with the legacy version, and a match starts a
  legacy swap. The version-two state machines run only for a swap resumed from storage.
- **Chain reads.** Plan [`swap-v2-chain-read-agreement`](swap-v2-chain-read-agreement.md): steps 1 to 3 are
  built (PRs #532, #533, #548, #549). Step 4, the family switch that lets a fresh version-two swap start, is the
  start path of section 3, step 6.
- **Refunds on one host's answer.** Built for version-two swaps from inside their refund steps (PR #692).
- **Capped endings.** Four endings outside a refund step (E1 to E4) leave funds on chain that no call recovers
  (plan [`v2-recovery-of-capped-endings`](v2-recovery-of-capped-endings.md)).
- **Swap records of the other implementation** load (PRs #697, #704); the send fee and the dex fee of a
  version-two swap are held back (PR #701); the UTXO scripts use the secret hash as it is (PR #710).

## 2. Plans checked for this work

Three older swap plans were checked against what 0.5 and 0.6 built. Their Status lines are the maintainer's;
the proposals below are questions for the maintainer.

- [`swap-chain-reading-correctness`](swap-chain-reading-correctness.md): steps 1 to 4 are built (PRs #481, #488,
  #490, #496, all in 0.5.0). Nothing is open. Proposal: done.
- [`swap-confirmation-wait-failover`](swap-confirmation-wait-failover.md): steps 1 and 2 are built (PR #461,
  0.5.0), and so is step 4 (PR #634, 0.6.0). Open: step 3, the lab row. Proposal: done once the lab row has run
  or is dropped.
- [`swap-recovery-retry-switch`](swap-recovery-retry-switch.md): nothing is built; its step 0 decision was not
  taken. Proposal: section 4, question 2.

The automatic one-host refund of plan [`forced-single-host-evidence`](forced-single-host-evidence.md) section 6
(a refund sent on one host's answer after the normal wait, checked and sent again every 15 minutes) already covers
part of what the retry switch was meant to cover: a refund whose reads stay undetermined while at least one host
answers. It does not cover a refund that no host answers, nor the other endings that need a manual recovery.

## 3. Order of work

Each step is one PR or more, with its CRD text, tests and lab rows. A step that needs a Spec Reader answer starts
after that answer has passed the Dirty Gate.

1. **Recovery of the capped endings** (plan [`v2-recovery-of-capped-endings`](v2-recovery-of-capped-endings.md),
   option A). `recover_funds_of_swap` accepts E1 to E4 and runs one attempt of the refund step that holds the
   funds; the abort texts of the four endings stop sending the user to a second host. First, because a resumed
   swap can end this way today, and a started one could too. Clean side; no Spec Reader answer is needed.
   Question 11 only feeds the compatibility documents.
2. **Names of the version-two states and abort reasons** (plan
   [`swap-v2-state-and-abort-reason-naming`](swap-v2-state-and-abort-reason-naming.md)), step 0, the decision.
   Before the start path, because a rename after nodes start such swaps needs a migration of stored rows. With
   question 7. If the decision is "no change", the plan closes without code.
3. **`recover_funds_of_swap` on the version-two RPC surface** (plan
   [`mmrpc-v2-completion`](mmrpc-v2-completion.md), group C). After step 1, so that the set of accepted endings
   is final. With question 6.
4. **Engine hardening T8 and T11 to T13** (plan [`v2-swap-engine-hardening`](v2-swap-engine-hardening.md):
   T8 is P1.4, the derived deserializer of the legacy swap events; T11 to T13 are P3.1 to P3.3, the
   consolidation of the legacy drivers). These change legacy swaps, not version-two swaps, so they need not hold
   up step 6; they can run next to it. T8 needs question 8.
5. **Forced single-host evidence: the flag and the order-book mark** (plan
   [`forced-single-host-evidence`](forced-single-host-evidence.md), sections 2 and 3). The discussion of its
   section 8 comes first; no code starts before it ends. Next to the other steps; the flag would apply to
   version-two swaps too. With question 9.
6. **The start path.** The node advertises version two on its orders and taker requests when the setting and
   both coins allow it, starts the version-two state machines after a match whose negotiated version is two,
   and starts nothing new for a coin family whose chain reads do not follow R100. Families: UTXO and EVM first,
   one family per PR; every other family stays legacy until it has its own check. This step closes step 4 of
   plan [`swap-v2-chain-read-agreement`](swap-v2-chain-read-agreement.md). With questions 1 to 5. Its own plan
   is written once the answers have passed the Dirty Gate: [`v2-swap-start-path`](v2-swap-start-path.md). The watchers of version-two swaps are designed next to
   it, in a plan of their own.
7. **Lab rows across implementations.** A version-two swap started by the other implementation and taken by
   KDF Reloaded must work, both as maker and as taker. A swap started by KDF Reloaded with the other
   implementation as counterpart is tested and documented too, but a failure there is recorded as a divergence
   and does not block the release.
8. **Release.** The known limitation "Version-two swaps are not ready in this release" is replaced by what the
   release supports, with the setting that turns version two on and its default (section 4, question 3).

## 4. Questions for the maintainer

1. The Status proposals of section 2 for `swap-chain-reading-correctness` and `swap-confirmation-wait-failover`.
2. `swap-recovery-retry-switch`: take its step 0 decision now, narrow it to what the automatic one-host refund
   does not cover (refunds that no host answers, and the other endings that need a manual recovery), or close it
   as superseded by that refund.
3. The default of the start path: version two only on a node whose setting `use_trading_proto_v2` is on (today
   the setting only makes an EVM platform ask for its version-two contracts), or on by default once the start
   path is released.
4. Whether steps 4 and 5 may run next to step 6, as proposed, or must be done first.

## 5. Questions for the Spec Reader

Each answer is about the reference, at the anchor and in the current release where they differ. The answers go
into CRD chapters through the Dirty Gate before any code of the step that needs them.

**The start path (step 6).**

1. *Version on orders and requests.* Which swap version does a node put on its taker request and on its maker
   reservation (ch.13), and under which conditions: the node setting `use_trading_proto_v2`, what each coin
   must have (version-two support of its family, version-two contracts of an EVM platform at activation), the
   NFT variant? What is the default when the setting is absent? Does a maker order published in the order book
   say which versions its node supports?
2. *Fresh start.* After a match whose negotiated version is two: which inputs does each role's state machine get
   at a fresh start (lock duration, confirmation and notarization settings, dex fee, volumes, start time, keys
   of the swap's messages), and from where (the order, the match, the coin's configuration)? Which checks run
   before the first state (balances and reserved funds, the coins' activation, the record and the lock of
   ch.52 R5)? What happens when one of them fails: the order kept, matched again, or a legacy swap?
3. *Messages.* When does a node subscribe to the topic of version-two swap messages for a fresh swap, and when
   does it leave it? Is the topic per swap? Does the taker wait for anything from the maker before its first
   state?
4. *Mixed pairs.* When one side advertises version two and the other the legacy version, or one coin of the pair
   has no version-two support, what runs: the lower version by the pair minimum, or a refusal? Is the coin pair
   checked for version-two support at match time, and on which side?
5. *Refusals and restarts.* Does the reference refuse to start a fresh version-two swap in any situation that a
   legacy swap would start in (for example the setting changed between the order and the match)? Does an order
   keep its version across a restart?

**The other steps.**

6. *`recover_funds_of_swap` on the version-two RPC surface (step 3).* Does the current reference offer it there?
   If so: its request members, its success body, its errors with their tokens and HTTP statuses. Does it accept a
   version-two swap, and what does it answer for each ending of one?
7. *States and abort reasons (step 2).* Does the current reference rename, add or drop a version-two state, event
   or abort reason against ch.52 R10, R22, R23 and R36? Does it add members to the swap status answers for a
   version-two swap?
8. *Legacy swap events (step 4, T8).* For each event of a legacy maker and taker swap, as the reference has
   written them in its released versions: is it written with or without a `data` member, and did the shape of a
   payload change between releases? The answer must let a derived deserializer keep the tolerance of today's
   hand-written one.
9. *Per-order fields (step 5).* Does the reference carry a per-order member in its order messages (a new order,
   an update, the keep-alive, the taker request) apart from the coin's protocol information? How does a reader
   treat a member it does not know in those messages: ignored or refused? Does the reference have any option
   that changes, per order or per swap, how a swap reads the chain?
10. *Watchers.* The questions on watchers of version-two swaps come with their own plan.
11. *Capped endings (step 1, compatibility only).* When the reference's version-two taker cannot read whether the
    maker spent the taker payment after its lock time, and when its maker cannot read whether the taker funding
    was spent: does the swap move to its refund state, try again, or abort? The answer goes only into the
    compatibility documents of step 1.

## Decisions

None yet.
