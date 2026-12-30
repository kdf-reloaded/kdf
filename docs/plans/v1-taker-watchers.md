# Plan: v1 taker watchers that work, and watcher jobs that survive a restart

**Status:** in progress (PR 0 to PR 6 merged: PRs #691, #698, #703, #706, #712, #713 and #715; left: step 0 item 4, the operator step for the watcher seed nodes after the release) — **Last reviewed:** 2026-12-26

> **Context:** a watcher is a node that finishes a legacy (v1) swap for a taker that went offline. It claims the
> maker payment with the taker's pre-signed claim once the secret is on chain, or it refunds the taker payment with
> the taker's pre-signed refund after the lock time. The code for this exists on dev, but no watcher has ever helped
> a Reloaded swap (issue #56). The taker sends the wrong data, no UTXO coin has the coin methods, and the node never
> reads `is_watcher` or `use_watchers`.
>
> This plan makes the v1 taker watcher work for the UTXO-standard, BCH and QTUM families, as the reference designed
> it. Then it keeps watcher jobs over a restart. Neither step changes a swap transaction or a swap message.
> The reference behavior is CRD ch.09 §9.10A (items 1–21) with ch.09 R6a, R6b, R10b, R22–R24. This plan names
> items of §9.10A as "item N".
>
> **Note (2026-12-26).** The other coin families and the maker-side job, left out here, are taken up in plan
> [`v1-watchers-more-families`](v1-watchers-more-families.md), together with the watcher follow-ups.

## Scope

| In | Out (later plans) |
|---|---|
| Step 0: this plan, CRD notes, the lab rows, watcher seed nodes | a v1 maker job |
| Step 1: v1 taker watchers for UTXO-standard, BCH, QTUM | other families: ARRR, Siacoin, EVM, QRC20, SLP, TRON |
| Step 2: watcher jobs kept in the database and run again after a restart | v2 watchers; a watcher announcement; choosing or paying a watcher (protocol v3) |
| | extra trailing fields in the taker's message beyond the maker's taker-coin key of PR 3 (item 20 allows them; each needs a lab check against a reference watcher first) |

In v1 every watcher that receives a taker's message acts on its own. Nobody chooses a watcher and nobody
acknowledges. A taker cannot know whether anyone watches its swap.

## What dev does today (12ea457d1)

| Point | Reference | dev |
|---|---|---|
| `is_watcher`, `use_watchers` (R22) | read from `MM2.json` | not read; every node decodes watcher messages and starts a watcher for a pair that opts in |
| `watcher_conf` (item 8) | four numbers in `MM2.json` | not read; `WatcherConf` has three members and always takes the defaults |
| Opt-in (R16, R17) | UTXO-standard (with a private key), BCH, QTUM | only Siacoin opts in. A message needs both coins, so in practice nothing is ever sent |
| Coin methods | fee check, payment check, both templates, spend search | none for UTXO, BCH or QTUM |
| Templates (item 3) | the claim is built on the maker coin, the refund on the taker coin | `taker_swap.rs` asks the **taker** coin for both templates |
| Hash fields (R6a, R6b) | 32-byte identifiers | the fee field and both payment fields carry whole transactions |
| Signer (item 6) | the taker's taker-coin HTLC key | the swap's P2P key, or the node key |
| When published (item 18) | once after the payment broadcast, then every 600 s while the taker waits for the spend | every 10 s from the start of the spend wait until that wait ends |
| `WatcherMessageSent` (item 7.1) | recorded with both templates; reused after a restart | variant without data; never recorded |
| Claim (item 4) | the secret is put into the claim template, then broadcast | the template is broadcast as received, without the secret |
| Wait for the taker's own claim (item 2.4) | until the taker lock time | absent; the watcher claims at once |
| Admission (item 16) | lock duration in {7,800, 31,200, 78,000}; not an own swap; 32-byte fee field | none of the three |
| Subscription (item 12) | only for coins activated with `enable` | only for coins activated with `enable`, without asking `is_watcher` |
| Transaction-helper topic (item 19) | the watcher publishes its claim and its refund | not published |
| Outcomes (item 2.5) | four successful, one error | three successful; "refunded by the taker" counts as completed normally |
| Taker sees a watcher's claim | only at start-up | while the swap runs (`SecretOfSpend::ClaimedByWatcher`) |
| Taker sees a watcher's refund | only at start-up | never (`TakerPaymentRefundedByWatcher` is never written) |
| Jobs over a restart (item 14) | none | none |

Already in place:

- the secret is checked against the swap's hash before use;
- the refund starts only after a search that answered "not spent";
- an unreadable secret is read again for up to 30 days after the taker lock;
- the UTXO families save the signed taker payment before the broadcast, so a restart sends the same transaction.

The parked branch `fix/watcher-payload-hash-fields` (2026-11-02) fixes the hash fields on an old base. It is
replaced by PR 3 and can be deleted after PR 3 merges.

## Decisions

Answered on 2026-12-22: every decision as proposed. D2 carries one condition, written into PR 2 and ch.09
§9.10B B7: a watcher keeps a job whose taker payment is not yet on the chain and looks for it again.

| # | Question | Options | Answer |
|---|---|---|---|
| D1 | When the taker publishes | (a) reference: once, then every 600 s; (b) once, then every 60 s until step 2 is merged, then every 600 s; (c) every 10 s, as dev does | **(b).** A restarted watcher without stored jobs picks a swap up at the next repeat, so a short interval helps until step 2. One message a minute per swap is small |
| D2 | Before or after the taker payment broadcast. The parity plan's item B-3 says before. Item 18 says the reference publishes right after | (a) right after the broadcast returns, as item 18 records; (b) after the signed payment is saved, before its broadcast; (c) both: once before the broadcast and once right after it returns | **(c)**, and a swap that resumes in the spend wait publishes at once instead of after the first interval. The UTXO families save the signed payment before the broadcast, so the templates can be built first. (a) alone leaves open a taker that stops while its broadcast call runs and never returns: the payment may be on the network, and no watcher knows the swap. (b) alone fails with a slow broadcast: a reference watcher waits 60 s and then fetches the payment once, with no retry (item 1.1). With (c), a reference watcher drops the second copy while its job runs. If its fetch missed a slow broadcast, its job has ended, and the second copy starts a new one. `WatcherMessageSent` is still recorded after `TakerPaymentSent`. B-3 is then done by PR 3 |
| D3 | The watcher's wait for the taker's own claim (item 2.4). When the claim of the taker payment is found before the taker lock time, the reference fetches the maker payment by the payload's identifier (item 9) and waits, at the search interval, for any spend of it until start + `wait_maker_payment_spend_factor` × lock duration (1.0 by default). A spend ends the job as "claimed by the taker". Only then, or when the claim is found at or after the taker lock time, does it read the secret and claim | (a) reference, with its failure rule: a failed fetch of the maker payment ends the job with an error; (b) the same wait, but a failed fetch is tried again at the search interval until the end of the wait, and then the watcher claims; (c) claim at once, as dev does | **(b).** The taker claims for itself when it is online, and the watcher stays a fallback. A server that does not return the maker payment for a while should not cost the taker its claim |
| D4 | `success_events` with watchers. ch.51 R32A binds 12 entries, or 14 with watchers, and 17 error entries. dev has one list of 17 success and 14 error entries for every swap. The list is a persisted surface (ch.44 R44.8A) | (a) leave the lists as they are, separate parity item; (b) change them in PR 3 | **(a).** The lists do not depend on the watcher work, and a change to them is visible to every client |
| D5 | Siacoin's opt-in. It cannot finish a job (no claim template) | (a) withdraw it in PR 2 until a Siacoin analysis; (b) keep it | **(a)**, in PR 2, so that no coin opts in while PR 1 to PR 3 land |
| D6 | Admission limits. The reference has none (item 16 finding) | (a) fixed values; (b) the same, with `MM2.json` keys; (c) none | **(a)**. A job counts against the limits only after its fee check passed, because only that check ties the publishing key to a real fee; a limit on a key that proved nothing is evaded with a new key per payload. Limits: 64 jobs per publishing key and 512 in total, both counted after the fee check; at most 64 fee checks in flight, up to 256 more payloads queued, the rest dropped. A payload over a limit is dropped with one log line per minute. The publishing key is the taker's HTLC key of one coin, so the per-key value bounds the open swaps of one taker on one coin that get watchers; 64 leaves room for a busy bot taker. Keys can follow if an operator needs them |
| D7 | A claim or refund the backend refuses. The reference sends once, then publishes it on the transaction-helper topic and stops | (a) reference; (b) after that, send the same bytes again at each search interval until the transaction is in the chain, someone else spent the output, or the job ends (PR 2, "The job's end") | **(b).** No peer can tell the difference; it helps when one server refused for a passing reason |
| D8 | A watcher in the browser build | (a) allowed in step 1 like on native; step 2 stores jobs only on native; (b) refuse `is_watcher` in the browser | **(a)** |
| D9 | How the taker records a watcher's action (item 7.2). The reference looks only while a saved swap loads at start-up, only when the record holds `WatcherMessageSent` and both coins opt in, and in release builds only after the taker lock time (1.5 × the lock duration for the refund stages). A claim or refund whose output 0 pays the taker counts, whoever broadcast it. A found transaction that pays elsewhere, a claimed taker payment in the refund stages, or a refunded maker payment makes the swap fail to load. These events show in `my_swap_status`, so clients see the choice | (a) item 7.2 as written; (b) item 7.2's look at start-up with its conditions and resume stages, without the time bound, plus a look while the swap runs: dev already records a watcher's claim, and the refund is added. Where the reference fails to load, the swap logs a warning and resumes as recorded | **(b).** The running look gives the user the outcome without a restart. A swap that cannot load disappears from the user's view, while resuming leaves it to the swap's own handling, which already copes with a lost race |

The other differences from the reference are invisible to peers and are part of the design. They are listed under
"Reloaded behavior" below.

## Step 0: preparation

1. **This plan.** Reviewed, then merged as PR 0.
2. **CRD notes.** PR 0 also adds ch.09 §9.10B, a dated status note that states what Reloaded binds for steps 1 and 2: the
   items of §9.10A that become Reloaded's rules, the answers to D1–D9, and the Reloaded behavior listed below. It
   also replaces the 10-second publication interval of R13 and R20 with the answer to D1, so that the chapter does
   not bind two intervals. The Coder briefs for PR 1–5 point to that note and to §9.10A. Earlier text stays as
   written.
3. **Lab rows.** Three nodes on netid 8762 with RIN/LTC (or RIN/DOGE), described under "Lab". They run on the build
   of PR 4 before PR 4 is marked ready, and again on the build of PR 5.
4. **Watcher seed nodes.** After the release that contains PR 4, the project's seed nodes set `is_watcher: true` and
   activate the coins they watch. Until a release reads `is_watcher`, setting it changes nothing. This is an
   operator step, not code. A watcher needs both coins of a pair activated, so the list of coins the seed nodes
   activate is a decision of its own at release time.

## Step 1: v1 taker watchers

Four pull requests. Until PR 4, no UTXO coin opts in, and PR 2 withdraws Siacoin's opt-in (D5), so PR 1 to PR 3
change nothing a peer can see. ch.09 R17 forbids an opt-in before the methods exist.

### PR 1: coin methods for UTXO-standard, BCH, QTUM (no opt-in)

In `WatcherOps`, implemented once in `utxo_common` and wired into the three families:

- **Fee check** (R10b): fetch the fee by its identifier; every input signed by the publishing key; not confirmed
  before the taker-coin start block; lock time not older than the lock duration; the output at the standard fee
  position pays the coin's DEX fee address. No amount check.
- **Payment check** (item 1): one fetch by identifier; confirmations min(payload, 1); notarization only when the
  payload asks; every input signed by the publishing key; output 0 pays the HTLC built from the taker lock time, the
  secret hash, the publishing key (refunding side) and the maker key (claiming side); the last push of the refund
  template's first scriptSig is that redeem script; an SPV proof where the coin reads Electrum with SPV set and the
  count is not zero. No amount check.
- **Templates** (item 3): one input, one output to the taker's activated address on that coin; fee = the coin's
  HTLC-spend fee for 496 bytes, with the fee-volatility raise for a dynamic rate and never below the minimum relay
  fee; no template when the fee is not below the output value. Claim template: on the maker coin, lock time = the
  maker lock, final sequence, scriptSig = signature and redeem script only. Refund template: on the taker coin,
  lock time = the taker lock exactly (not moved to the median time past), sequence = final − 1, complete scriptSig.
  `SIGHASH_ALL` under the coin's own signature-version and fork-id rules.
- **Secret insertion** (item 4): a new method that rebuilds the claim template's first scriptSig as signature,
  secret, `OP_0`, redeem script, and changes nothing else.
- **Spend search** (item 2.2): the search the node's own swaps use through Electrum. On a native node it does not use
  the node's wallet and needs no transaction index (item 2 finding): it asks `gettxout` first, and an unspent
  output answers "not spent", and only it does; otherwise it reads the blocks from the taker-coin start block on,
  decoded by the node (`getblock` at verbosity 2, or the block's transaction identifiers and `getrawtransaction` with
  the block hash), on later searches only the new blocks, and the mempool when the blocks hold no spend. The same search serves the wait for a spend of
  the maker payment (D3). A failed lookup is an error or undetermined, never "not spent". A spend is the claim or
  the refund by the branch its script takes (CRD ch.51, status note of 2026-12-30 at the end of §51.6E).

Tests: template bytes pinned (lock time, sequence, scriptSig shape, the single output) for each family and both
fee kinds; the fee rule at the edges; secret insertion against a pinned transaction; the fee check and the payment
check with each refusal; the spend search on a scripted Electrum client and a scripted native client, including a claim mined before the
job started, found on native.

### PR 2: the watcher side (still inert)

In `swap_watcher.rs`, `lp_network.rs` and the activation code:

- `is_watcher` (default false). Without it the node decodes no watcher message and starts no job. A Reloaded relay
  forwards a watcher message as R23 says, whether it is subscribed to the topic or not (ch.28 R11a). With
  `is_watcher`, a message that does not decode is not passed on by the consumer, while a relay's forwarding on
  receipt still happens, so the relay forwards it once (item 20.3). Later message variants (a maker job, ARRR, v2)
  will pass through nodes that run this release with `is_watcher` set.
- Siacoin's opt-in is withdrawn (D5).
- Subscription to `swpwtchr/<TICKER>` when `is_watcher` is set and the coin opts in, on **every** activation route,
  not only `enable`.
- `watcher_conf` (item 8): four members with their defaults; a member of the wrong type replaces the whole object
  with the defaults; unknown members are ignored; read when a job starts.
- Admission (item 16), in this order, before the job's entry is taken: the fee field is 32 bytes; the lock
  duration is 7,800, 31,200 or 78,000 s in a release build (any value in a test build); the swap start is not more
  than 10 minutes in the future (ch.09 §9.10B, status note of 2026-12-23); the swap is not one of the
  node's own swaps; both coins are enabled and opt in; a coin read through its own daemon keeps a transaction index
  (ch.09 §9.10B, status note of 2026-12-22; detected by a coin method of PR 1); the limits of D6; no running job for the same fee identifier,
  publishing key and taker-payment identifier. The reference keys its entry by the fee identifier alone. With the
  key added, a payload that someone else publishes first with the real fee identifier and invented templates cannot
  block the taker's own payload; such a job fails the fee check on the input signatures. With the payment
  identifier added, a copy sent before the broadcast (D2 (c)) whose payment the coin then replaced (a send refused
  for a fee below the node's minimum is signed again at a raised rate, with a new identifier) does not block the
  corrected copy sent after the broadcast. The job of the replaced payment ends when its payment check gives up.
- The job (items 1, 2, 4, 5): the fee check with its retry budget; the payment check after `wait_taker_payment`,
  where a failed fetch, or a payment not yet on the chain, is tried again (the reference stops) and the confirmation wait polls every 15 s, both until
  start + 4/5 of the lock duration; the spend search every
  `search_interval` until start + `refund_start_factor` × lock duration; the wait for the taker's own claim (D3):
  for a claim found before the taker lock time, the fetch of the maker payment by the payload's identifier and the
  wait for its spend until start + `wait_maker_payment_spend_factor` × lock duration, with D3's rule for a failed
  fetch; the secret put into the claim template; the refund after the coin's refundability check.
- A payment not yet on the chain (D2's condition). The copy sent before the broadcast can reach a watcher before
  the taker payment is on the chain. The watcher neither refuses nor drops that job: admission does not look at the
  payment, and the payment check looks again at its poll interval within the job's bounds (its own limit of start +
  4/5 of the lock duration, and the job's end below).
- The refund does not end the job. After the refund is sent, the job follows the taker payment's output until one
  spend of it is final at the swap's confirmation count. If that spend is the maker's claim (a late claim, or a
  refund whose fee was too low to confirm in time), the job reads the secret and claims the maker payment for the
  taker, also after start + `refund_start_factor` × lock duration. The factor sets when the refund starts, not when
  the job ends. The outcome "refunded by the watcher" is given when the refund is final.
- **The job's end.** A job ends when it is settled (a final spend of the taker payment, and after a claim the final
  claim of the maker payment) or at the secret-read limit the job already uses (the taker lock time plus 30 days),
  whichever comes first. A job that reaches the limit unsettled ends with an error outcome. The same end bounds
  D7's resend, PR 5's stored end time and the start of PR 5's deletion clock. The claim stays possible until then:
  the claim template has a final sequence, so the maker lock time does not gate it; only a refund by the maker
  takes the chance away.
- Outcomes (item 2.5): claimed by the watcher, refunded by the watcher, claimed by the taker, refunded by the taker,
  error.
- The watcher's claim and refund are published on the transaction-helper topic of their coin, signed with the node
  key (item 19, R24).
- D7's resend, and the same resend whenever a later round finds the output determined not spent (ch.09 §9.10B,
  status note of 2026-12-23).

Tests: each admission refusal; the configuration rules; each outcome on a scripted coin and clock; the wait for the
taker's own claim on both sides of the taker lock time, with a spend of the maker payment, without one, and with
a failed fetch of it; the factor from `watcher_conf`; secret insertion before the broadcast; the
transaction-helper publications; `is_watcher` off means no job and no subscription, while the relay still
forwards, subscribed or not; a message with an unknown variant index is forwarded once by a relay with
`is_watcher` and started as no job; a refund followed by a final claim of the maker leads to the watcher's claim of
the maker payment; two payloads with the same fee identifier and different publishing keys run as two jobs; a payload whose
payment identifier differs from a running job's (a replaced payment) starts its own job; a job unsettled at the
limit ends with an error; a job received before its taker payment exists, whose payment appears later, runs to
its outcome.

### PR 3: the taker side (still inert)

In `taker_swap.rs`, with the hook below in the coin's save step:

- `use_watchers` (default true). With it off, the taker builds no template and publishes nothing.
- The templates are asked of the right coins: the claim of the maker coin, the refund of the taker coin.
- The payload carries 32-byte identifiers in the fee and both payment fields (R6a, R6b), and the maker's maker-coin
  HTLC key. A no-fee swap carries an empty fee field (R10a).
- The payload appends a 17th position, the maker's taker-coin HTLC key (ch.09 §9.10B, the second status note of
  2026-12-23). A Reloaded watcher uses it for the taker-coin HTLC; without it, the maker-coin key serves both coins
  (item 6.3).
- The envelope is signed with the taker's taker-coin HTLC key (item 6.1).
- `WatcherMessageSent` is recorded in the payment step, right after `TakerPaymentSent`. Its data holds both
  templates as arrays of byte values (item 7.1). The event is recorded only when `use_watchers` is on, both coins
  opt in and both templates were built. A resumed swap takes the templates from the event and does not build them
  again. A record without data (written by an older Reloaded) resumes as today and publishes nothing.
- Publication per D1 and D2. It ends when the spend wait ends. Nothing is published in later stages.
- D2 (c)'s copy before the broadcast needs the signed payment, which exists only inside the coin's save step
  (`payment_retry.rs` and the UTXO send that saves before it broadcasts). PR 3 adds a hook from that step back to
  the taker, called for each saved version of the payment, so that the templates are built and the copy is
  published before each broadcast. So PR 3 also touches `payment_retry.rs`, not only `taker_swap.rs`. `coins` needs
  no change: on each UTXO family the save already runs before the broadcast. A failed build is tried again at the
  next copy (once before and once after each version's broadcast) and warns once per run. A swap whose builds all
  fail records no data and has no watchers.
- When the maker's two HTLC keys differ, the taker logs one INFO line per run that only watchers that read the 17th
  position can accept this swap (see Risks). It is not a warning: the taker cannot do anything about it.
- The taker records a watcher's action per D9. At start-up, when the record holds `WatcherMessageSent` and both
  coins opt in, it looks by the resume stage as item 7.2 says:
  - at the spend wait, a claim of its payment gives `TakerPaymentSpent` with the secret. Then a claim of the maker
    payment paying the taker gives `MakerPaymentSpentByWatcher`, and the swap resumes at the claim confirmation. An
    unclaimed maker payment resumes at the claim. A refund of its payment paying the taker gives
    `TakerPaymentRefundedByWatcher`, and the swap finishes;
  - at the claim stage, the same look at the maker payment. The claim stage after a failed send of the taker's own
    claim gets no look: a swap never resumes there at start-up, only the refund stages hand over to it;
  - at the refund stages, a refund paying the taker gives `TakerPaymentRefundedByWatcher`. A claim of its payment
    found there whose id equals the recorded `TakerPaymentSpent` is no fail case.

  As in item 7.2, a transaction that pays the taker counts whoever broadcast it. So the taker's own claim or refund
  from an earlier run whose event was not saved is recorded as a watcher's; only the label differs.

  Where item 7.2 fails the load, the swap logs a warning and resumes as recorded (D9 (b)). While the swap runs, the
  claim stays recorded as dev records it today, and a refund of its payment that pays the taker and that the taker
  did not send is recorded as `TakerPaymentRefundedByWatcher`.

Tests: payload bytes pinned against item 20's 16 positions; the 32-byte fields; the signer; `use_watchers` off;
the event's data and its reuse after a restart; an old record without data; the publication times; each start-up
case of item 7.2 by resume stage, including the cases where the reference fails the load; the conditions (no
`WatcherMessageSent`, a coin that does not opt in); the detection of a watcher's refund while running.

### PR 4: switch on

- `is_supported_by_watchers` is true for UTXO-standard, BCH and QTUM when the coin holds its private key (a single
  key or a software HD key; not a hardware or external signer); maintainer's decision of 2026-12-23. The same flag
  decides the watcher's subscription and admission.
- CHANGELOG, `docs/GLEEC_COMPATIBILITY.md` (watchers now work between both implementations; Reloaded differences),
  the operator documentation of `is_watcher`, `use_watchers` and `watcher_conf`, including that a watcher on a coin's
  own daemon needs that daemon to keep a transaction index.
- The lab rows run on this build before the PR is marked ready.

Built in PR #712.

## Step 2: jobs that survive a restart

### PR 5: stored jobs

- Each job is stored once its fee check has passed, in a Reloaded-own file next to the node's swap database (ch.44
  R44.9.5 allows no Reloaded table in `MM2.db`; ch.09 §9.10B, status note of 2026-12-24). A job that fails
  before that leaves no row. The row holds the job's end (PR 2, "The job's end") and the furthest check the job
  has passed: the fee check, or the payment check.
- At start-up, after the coins of a stored job are enabled, each stored job resumes after the furthest check it
  passed. A check that passed is not run again, because its bounds may have passed: the payment check ends at
  start + 4/5 of the lock duration, and a watcher restarted later would otherwise stop with an error and never
  refund. The states after the checks find their answers again from the chain.
- The stored row, keyed by fee identifier, publishing key and taker-payment identifier, takes over from the six-hour in-memory entry as the
  "one job per swap" rule. Deadlines count from the swap's start time, not from the restart. A stored job
  is not refused by the fee age check of R10b at a restart.
- A job is kept for 7 days after it ended, then deleted.
- Templates are stored, never a secret. A job's claim, once found, is shown by its hash only.
- D1's interval moves to 600 s.
- The browser build keeps jobs in memory only (D8).
- An RPC `watcher::jobs` (mmrpc 2.0) lists the stored jobs: swap id, coins, state, end time, outcome. It shows no
  transaction bytes. It is a separate PR 6.
- A stored job refuses the same payload until its row is deleted, 7 days after the job's end (maintainer's decision
  of 2026-12-24).

Tests: a stored job survives a restart in each state and ends with the same outcome; a restart after start + 4/5 of
the lock duration, while the job searches for the spend, still refunds at start + 1.5 ×; a duplicate after a restart is
refused; the deletion after 7 days; an existing file is opened as it is, and a newer layout is refused.

Built in PR #713.

### PR 6: listing the stored jobs

- The RPC `watcher::jobs` (mmrpc 2.0, native builds only) lists the stored jobs one page at a time: swap id,
  coins, state, end time, when and how the job ended, and the id of the watcher's own claim or refund. It shows no
  payload, no transaction bytes and no key.
- It opens the file read-only and never creates it, so a node that is not a watcher creates no file; without a
  file the list is empty.
- `limit` (default 50, at most 500, 0 for the count only), `page_number`, `include_ended` (default `true`). The
  jobs not ended come first, then the ended ones, latest first. A stored row this build cannot show is skipped with
  one warning per call, and `total` still counts it.
- Errors: a `limit` above 500 (400); a file of a newer layout, and a file that cannot be read (500).

Tests: every field and outcome; the order and the filter; paging, `total` and the request defaults; the limit; a
missing file, which is not created; the rows of an earlier run on a node without `is_watcher`; a newer layout; a file
that cannot be read; a row this build cannot show; no payload, key, fee or payment identifier in the answer.

Built in PR #715.

## Reloaded behavior (invisible to peers)

- Subscription on every activation route (item 12 has only `enable`).
- A spend search on native nodes that does not depend on the node's wallet or a transaction index: `gettxout`,
  then a scan of node-decoded blocks from the start block plus the mempool (item 2 finding).
- Admission limits (D6), counted after the fee check.
- A coin read through its own daemon takes watcher jobs only when that daemon keeps a transaction index (ch.09
  §9.10B, status note of 2026-12-22).
- The job entry keyed by fee identifier, publishing key and taker-payment identifier (item 16 keys by fee identifier).
- The job follows the taker payment after its refund and claims the maker payment if the maker's claim wins.
- A job ends when settled or at the taker lock time plus 30 days, whichever comes first (the reference ends at
  the refund or at one failed broadcast).
- Resending a refused claim or refund (D7), and resending an accepted one whenever its output is later found not
  spent (ch.09 §9.10B, status note of 2026-12-23).
- A payload whose swap start lies more than 10 minutes in the future is refused at admission (ch.09 §9.10B,
  status note of 2026-12-23).
- A failed fetch of the taker payment is tried again until start + 4/5 of the lock duration (item 1.1 stops).
- A failed fetch of the maker payment in the wait for the taker's own claim is tried again (D3; item 2.4 stops).
- The taker's record of a watcher's action (D9): also while the swap runs, no time bound at start-up, and a warning
  instead of a failed load.
- A watcher's transaction counts as done only at the swap's confirmation count.
- The secret is checked against the hash; the refund needs a determined "not spent"; an unreadable secret is read
  again for 30 days (all already on dev).
- Publication interval D1, and the immediate publication when a swap resumes (D2).
- The maker's taker-coin key as a 17th position of the payload, used by Reloaded watchers (ch.09 §9.10B, the second
  status note of 2026-12-23); invisible to reference watchers, which ignore trailing positions.
- Stored jobs (step 2).

## Lab

Three nodes on netid 8762, RIN/LTC first:

1. Reloaded taker, Reloaded maker, Reloaded watcher. The taker stops after its payment. The maker claims. The watcher
   claims the maker payment for the taker after the taker lock time.
2. The same, but the maker does not claim. The watcher refunds the taker payment at start + 1.5 × lock duration
   (about 3 h 15 min with the release lock duration).
3. As row 2, with the watcher restarted while the taker is offline, after start + 4/5 of the lock duration
   (PR 5 only). The watcher still refunds.
4. A reference watcher (release binary, black box) with a Reloaded taker, and a Reloaded watcher with a reference
   taker. The reference watcher subscribes only for coins activated with `enable`. With the Reloaded taker the payload
   has the 17th position, so this row also shows that a reference watcher ignores it.
5. As row 1, but the taker and the watcher are connected only through a Reloaded relay without `is_watcher`. The
   watcher still receives the message.
6. As row 1, with an HD maker whose two HTLC keys differ. A Reloaded watcher claims for the taker; a reference
   watcher on the same network does not act.

Row 4's results reach a pull request only through the orchestrator and the Dirty Gate.

## Risks

| Risk | Mitigation |
|---|---|
| No watcher runs on the networks | the seed nodes set `is_watcher` (step 0) |
| Relays without `is_watcher` do not carry watcher messages. Item 12 relies on ch.28 R11a, which ch.51 R50B's reference note contradicts for the transaction-helper topic | lab row 5. If it fails, the watcher seed nodes must be reachable by every taker, since they then carry all delivery |
| A reference watcher refuses a Reloaded HD taker | item 6.4's conditions; lab row 4 with an HD taker |
| A reference watcher refuses Reloaded's lock durations | ch.51 §51.6K uses the same three values; tested in PR 2 |
| Someone floods a watcher with invented payloads | D6 limits, counted after the fee check; fee checks in flight bounded. The cost is bounded, but invented payloads under fresh keys can fill the fee-check slots and the queue, and a real taker's copy is then dropped until a later repeat (D1). Accepted for step 1 |
| Someone publishes the real fee identifier first, with invented templates | the job entry is keyed by fee identifier, publishing key and taker-payment identifier (PR 2); a job is stored only after its fee check (PR 5) |
| An HD maker whose two HTLC keys differ: the payload carries only the maker-coin key, and the watcher uses it for the taker-coin HTLC too (item 6.3 finding), so before PR 3 every watcher refuses the swap | under ch.51 R74 this is the normal case under HD. Decided on 2026-12-23: PR 3 appends the maker's taker-coin key as a 17th position, which Reloaded watchers use (ch.09 §9.10B, the second status note of 2026-12-23); reference watchers still refuse such swaps. A lab check against a reference watcher (lab rows 4 and 6) runs on a lab-only build before PR 3 is marked ready |
| The claim template's fee is fixed when it is built, and it may be broadcast hours later. Sending the same bytes again does not help a fee that is too low | accepted, as at the reference; further fee levels as trailing fields are a later change |
| The taker stops in the gap between the broadcast and the publication | D2 (c): published before the broadcast too; immediate publication on resume |
| PR 3 conflicts with other work in `taker_swap.rs` | PR 3 merges current dev before review |

## Order and size

| PR | Content | Depends on | Size (rough) |
|---|---|---|---|
| 0 | this plan, the ch.09 status note | D1–D9 answered | docs |
| 1 | UTXO coin methods | PR 0 | L, about 900–1,300 lines with tests |
| 2 | watcher side | PR 0; can run beside PR 1 | M–L, about 600–900 lines |
| 3 | taker side | PR 1 | M, about 400–600 lines |
| 4 | switch on, docs, lab | PR 1–3 | S code, lab rows 1, 2, 4, 5, 6 |
| 5 (6) | stored jobs, job view | PR 4 | M, about 500–800 lines; lab row 3 |
