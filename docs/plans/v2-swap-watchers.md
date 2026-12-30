# Plan: watchers for version-two swaps

**Status:** planning — **Last reviewed:** 2026-12-26

**CRD:** ch.09 §9.10A and §9.10B (the v1 watcher and what Reloaded binds of it), ch.15 (the version-two UTXO
scripts), ch.17 (the version-two EVM contracts), ch.52 (the version-two state machines). The reference facts this
plan rests on are the status notes of 2026-12-26 after ch.52 R51 and R56 and after ch.17 §17.2.2 (PR #734), and
ch.09 §9.10C item G1 (PR #735). Forwarding is ch.28 R11a; storage outside `MM2.db` is ch.44 R44.9.5. The binding
rules of this design are written with the first build PR, as a section next to ch.09 §9.10B. Target: 0.7.0, next
to the start path of plan [`v2-swap-start`](v2-swap-start.md) (its step 6).

> **Context:** a watcher is a node that finishes a swap for a party that went offline. Since 0.6.0 a watcher
> helps the taker of a legacy (v1) swap (plan [`v1-taker-watchers`](v1-taker-watchers.md)). A version-two (v2)
> swap has no watcher, in the reference or here (ch.52 R56). This plan adds one for both parties of a v2 swap.
> It is Reloaded's own design: the reference has nothing to be compatible with, and nothing that a swap peer
> validates changes. No swap message, swap transaction or stored swap event is touched. The transactions that a
> party signs in advance are kept in a store of their own (section 7).

## 1. Frame

- **A watcher is unpaid and untrusted.** It takes only steps that help a party and cost the watcher nothing. The
  worst it can do is not act, and any other watcher can act instead. Paying or choosing a watcher belongs to a
  later protocol version and is not part of this plan.
- **No secret is given to a watcher.** It holds transactions that a party signed in advance and that pay only
  that party. A secret enters such a transaction only after it is public on the chain.
- **A watcher acts honestly for both parties.** It does not send a transaction that takes from one party what the
  swap already gave it. One case is bounded instead of excluded, to protect the taker: the refund of the taker
  payment from the refund deadline on (section 6, decision 14).
- **UTXO legs only.** On EVM, every release method of the v2 contracts accepts only the party it serves as caller
  and pays only that caller (ch.17, the status note after §17.2.2). No third account can claim or refund there.
  A v2 swap with an EVM coin on either side therefore does not start until new contracts change that
  (decision 23).
- **The swaps there are to watch in 0.7.0.** A v2 swap is experimental and opt-in, and it runs between two
  standard UTXO coins, coins with segwit addresses included, on a native build. The watcher jobs of this plan
  cover exactly these swaps (decisions 24, 25 and 27; section 10).

## 2. What goes wrong for an offline party

The lock times are the start time plus 3 × the lock duration for the taker funding, 2 × for the maker payment
and 1 × for the taker payment (ch.52).

| # | Situation | Result without a watcher | Kind |
|---|---|---|---|
| L1 | The taker is offline after it converted the funding into the taker payment; the maker claims the taker payment | at 2 × the maker payment can be refunded too; the taker has nothing | loss for the taker |
| L2 | The taker stays offline past 2 × and the taker payment is not refunded | the maker payment is refunded at 2 ×, and the taker payment can still be claimed | loss for the taker |
| L3 | The maker's claim of the taker payment is still unconfirmed at 1 × | the taker payment can be refunded while the maker's secret is public | loss for the maker |
| C1 | The taker never converts the funding and stays offline | the funding waits for the taker | funds locked |
| C2 | The maker is offline after its payment | the maker payment waits for the maker | funds locked |

C1 and C2 cost time. When the device is lost, they also cost the swap data needed for the refund.

## 3. Jobs

| Job | For | Transactions signed in advance | Answers |
|---|---|---|---|
| Taker payment | taker | the claim of the maker payment, with the place of the maker's secret left open; the refund of the taker payment by lock time | L1, L2 |
| Taker funding | taker | the refund of the funding by lock time | C1 |
| Maker refund | maker | the refund of the maker payment by lock time; the refund with the taker's secret, with its place left open | C2 |
| Resend | maker | none: the maker's own claim of the taker payment, as the watcher saw it on the network | L3 |

Never given to a watcher:

- the taker's refund of the funding with its own secret, because it reveals that secret;
- the maker's claim of the taker payment, because it needs the maker's secret;
- the conversion of the funding, because the taker signs it only after it has checked the maker payment.

The taker jobs and the maker job are built together in the first version (decision 1).

## 4. The message

- **Where.** A new variant of the watcher message, on the existing watcher topic of each coin. The v2 machines
  keep using only their own per-swap topic (ch.52 R56).
- **Older watchers.** A reference watcher and a 0.6.0 Reloaded watcher cannot decode the variant. Such a node
  starts nothing, and its watcher code does not pass the message on (ch.09 §9.10A item 20.3, §9.10B B4, §9.10C
  item G1.2). The only forwarding left is a relay's forwarding on receipt (ch.28 R11a). It happens before the
  message is decoded, at every relay, watcher or not, of any version. A node that is not a relay forwards
  nothing in any case.
- **Reach.** Older watchers therefore do not block the message. It crosses the relays as every watcher message
  does; an older watcher that is a relay sends it on once where it sends a v1 message twice. What is missing is
  nodes that act on it. Only a watcher of 0.7.0 or later starts a job. While most watchers are reference or
  0.6.0 nodes, a v2 swap may have few watchers or none, and its party cannot tell (section 11).
- **Content.** A format version, the swap identifier, the stage, both tickers, the four HTLC keys, both secret
  hashes, the three lock times, the start time, the transaction identifiers, the amounts, the required
  confirmations, the start blocks, and each transaction signed in advance.
- **Sizes (decision 19).** Every field of the message has a length bound, and so has the whole message. The
  bounds come from the sizes of the transactions that the v2 builders produce, with a small allowance, and are
  set in the CRD section of phase 1. A message over a bound is dropped when it is decoded, before any other
  work, and nothing of it is kept. The network layer already refuses any message of about 1 MiB or more (the
  transmit limit of the gossip protocol, 1 MiB less 100 bytes); that limit is one for all kinds of messages
  and far above a job message, so the job message gets its own.
- **Signer.** A taker job is signed with the taker's HTLC key on the taker coin. That key is part of the funding
  script, so the watcher rebuilds the script from the message and checks that the funding output pays it. A maker
  job is signed with the maker's HTLC key on the maker coin and is tied to the maker payment's script the same
  way. No check of who signed a transaction's inputs is needed, so the v1 limit for HD wallets (ch.09 §9.10A
  item 6) does not apply.
- **Admission.** A job counts against the watcher's limits only after its output is found on the chain, so a job
  costs its sender locked coins. The output must be worth at least what the watcher's own node asks of that
  coin to start a swap (decision 21), so a place cannot be taken with dust; the watcher reads the value from
  the chain, not from the message. Jobs are kept in the stored-job table of v1 (ch.09 §9.10B
  B12), keyed by the funding identifier, the signer's key and the kind of job (decision 22), with a protocol
  field. Each job of a swap is admitted and counted on its own, so one swap takes up to three places of a
  watcher's limits. A second message for a key that the watcher already holds starts nothing; where its bytes
  differ from the first, the first stays.
- **The least value (decision 21).** A node does not start a swap below its minimum for the coin, but that rule binds
  only a node that follows it: a job message can come from any node, for any output. So the watcher applies the rule
  again, the same one and by the same coin functions as the start of a swap: the coin's minimum trading volume, the
  amount of the pre-trade check, and the limit of the plan
  [swap-minimum-for-claim-fee](swap-minimum-for-claim-fee.md), 40 times the claim fee where the fee is read from the
  network, each under the node's own settings. No second rule is written for the watcher. The fee reading is the one
  the node keeps per coin and reads again when it is 30 minutes old. Today the node's check round reads it only for
  the coins of the node's own maker orders, so a watcher without such orders would have none. A message that passed
  the checks of its sizes and its signature therefore notes the coin of its output for that round, and the round reads
  a noted coin as it reads the others: in its next turn, every 30 seconds, and again only when the reading is 30
  minutes old. The round runs on a node without maker orders too, and the phase that builds the watcher side makes it
  read the noted coins there. A message sends no fee request itself; what the messages can cause is one reading per
  coin in 30 minutes, for no more coins than are enabled on the node. While a coin with this limit has no reading, the
  message waits in the waiting room of decision 20, and its 10 minutes cover the first reading. A coin that has no
  reading 30 minutes after it was first noted is judged by its other two minimums until its first reading, as the
  node's own open maker orders of that coin are (plan [swap-minimum-for-claim-fee](swap-minimum-for-claim-fee.md),
  part 2); a reading once known is kept when a later one fails.
- **Before the output is on the chain (decision 20).** A party publishes a job before it broadcasts the transaction
  that creates the output, so a message can arrive first. Such a message waits in a waiting room with bounds, and so
  does a message whose coin has no fee reading yet (decision 21): at most 256 messages in all, one per key, each for
  at most 10 minutes, which is one repeat of the party's publication. A message is kept there only after its sizes and
  its signature are checked. It gets no stored row. Its output is looked for no more often than every 15 seconds. The
  looks of the whole room have a total rate as well, set in the CRD section of phase 1, so a full room does not take
  the coin requests that the admitted jobs need; a message whose look has to wait for that rate waits within its 10
  minutes. After 10 minutes it is dropped, and the next publication can bring it back. A full waiting room drops
  further messages.
- **Settings.** `is_watcher`, `use_watchers` and `watcher_conf` as in v1, with the v1 members and defaults. No
  new key. A watcher sends a refund by lock time at that lock time plus the refund margin. The refund margin is
  (`refund_start_factor` − 1) × the lock duration and at least 0, half a lock duration by default. The watcher
  leaves the taker's claim to the taker until the start time plus `wait_maker_payment_spend_factor` × the lock
  duration, which is the taker payment's lock time by default (decision 9). It looks at the outputs every
  `search_interval`.
- **Spread (decision 7).** Watchers that hold the same job should not all act in the same moment. When a watcher
  admits a job, it draws one random factor between 0 and 0.10 and keeps it in the job's row, so it is the same
  after a restart. Every wait of that job is made longer by that factor and never shorter: the wait of
  decision 9, the refund margin after a lock time or after the first sight of a spend (decision 4), and the
  intervals at which the watcher looks and resends. A wait is counted from where it starts today: the swap
  start, a lock time, or the first sight of a spend.
- **Deadlines (decision 8).** A deadline is a time by which a transaction must be sent so that a party does not
  lose coins. It is the real lock time, as the message gives it and the script confirms it, minus the coin's
  margin. The coin's margin is 3 × the coin's average block time and at least 60 s; where the coin's entry
  gives no average block time, it is 600 s. It is not the refund margin of the settings. A v2 job has two
  deadlines:
  - the claim deadline, for the taker's claim of the maker payment: the maker payment's lock time minus the
    maker coin's margin;
  - the refund deadline, for the watcher's refund of the taker payment: the claim deadline minus the taker
    coin's margin. If the maker's claim wins against the refund, that much time is still left before the claim
    deadline.

  A deadline wins over the spread and over the settings. A time that the spread or a setting puts past a
  deadline is cut to the deadline, and the watcher logs a warning when it admits a job with a setting cut this
  way. A deadline that has passed when the watcher gets to it means at once. The limits after the maker
  payment's lock time guard nothing of this kind and keep their spread in full: the refunds by lock time of
  the maker payment and of the funding, and the return of decision 4.
- **Looks around the deadlines (decision 12).** A coin's margin can be shorter than one `search_interval`, so a
  single failed read at a deadline could push the next try past the lock time. The watcher therefore looks
  exactly at the refund deadline and exactly at the claim deadline, whatever its interval. From the refund
  deadline until the maker payment's lock time it looks more often (decision 17). Between two looks it pauses
  `min(interval with the spread, the smaller of the two coins' margins / 3)`, and at least 1 s. Where both
  coins' margins are 180 s and the interval is the default, that is 60 s. This holds for every wait that
  follows the taker payment, before and after a claim or refund is seen. The deadlines do not move. The watcher
  logs a warning when it admits a job whose refund deadline is at or before the taker payment's lock time; only
  the short lock durations of a lab reach that.
- **Every wait looks (decision 15).** No wait of a job stops the looks. In each round of every wait the watcher
  first looks at every output it follows in that wait, acts on what it finds as section 6 says, and only then
  sends anything. This holds also while a refund is due and the chain does not accept it yet. The coin's own answer
  never makes a pause longer: where it names a longer wait, the pause is still the interval with the spread,
  and from the refund deadline until the maker payment's lock time the pause of decision 12. The only longer
  pauses are those of a wait that backs off (decisions 16 and 17). A round runs at each deadline. A refund is
  sent only in a round whose looks gave clear answers; the first round of a wait may use the clear answer of
  the round that led to it. A look that fails or stays unclear holds the refund for that round, and is never
  taken as "unspent" or as "no claim seen".
- **An unclear look from the refund deadline on (decision 18).** Before the refund deadline an unclear look holds
  a refund, as above. From the refund deadline on, an unclear look at the taker payment no longer holds the
  watcher's refund of the taker payment. A refund that the chain cannot take is refused and costs nothing; a
  refund that is never sent can cost the taker its payment, and a watcher has no operator who could repair its
  backend in time. The condition on the maker payment stays, and here it does not depend on whether a maker's
  claim was seen: each refund sent on an unclear look at the taker payment needs, in the same round, a clear
  look that found the maker payment not claimed, or refunded. For that look the answer of one host is taken
  when the other is silent. That is a deliberate exception to the agreement of two hosts (ch.51 R100), for this
  one look, and the PR that builds it records it in a CRD status note. Between two attempts the watcher changes
  the pair of hosts it asks, and leaves out a host that disagreed or was silent in the attempt before. The
  refunds of the funding and of the maker payment have no deadline and keep the hold. The operator of a watcher
  does best with the coin's own daemon or with `swap_evidence_node`, or at least with three hosts of different
  operators in the coin's node list.
- **Every wait has an end (decision 15).** No wait is open-ended: each ends at the job's end at the latest
  (decision 11). A chain that stands still, or a backend that gives no clear answer, keeps a job waiting until
  then and no longer.
- **Long waits back off (decisions 16 and 17).** The shorter pause of decision 12 serves the two deadlines and
  ends at the maker payment's lock time, in every wait. From then on no deadline is ahead, and a wait backs
  off: each further round that changes nothing doubles the pause, from the interval with the spread up to one
  hour with the spread, as the reads of the secret do in v1. A round that finds a change goes back to the
  interval. Two conditions keep a wait from backing off too early:
  - a wait backs off only while no spend of either payment, or of the funding, is seen that is not yet final.
    While such a spend is seen, something can still be won or lost by a look, and the pause stays the interval
    with the spread;
  - a held refund of the funding or of the maker payment backs off only once it has been held for as long as
    the refund margin, so that a chain which is only a little behind its lock time gets the refund as soon as
    it accepts it. A refund is held while it is due and the chain does not accept it yet, or while a look stays
    unclear.

  Before the maker payment's lock time a deadline is ahead, and the pauses stay as above.
- **v1 jobs.** The same rules apply to v1 jobs; that part is built under plan `v1-watchers-more-families`
  (PR #724). Three parts are planned there, as the planned follow-ups of its Step 1: the end of the shorter
  pause at the maker payment's lock time, the back-off (decisions 16 and 17), and decision 18. Until they are
  built, a v1 job keeps the shorter pause until its end, and an unclear look at the taker payment holds its
  refund at every time.

## 5. What a watcher checks

Every check is a read and costs nothing:

- the funding output: script and amount;
- the taker payment: it spends the funding as the two parties agreed, and its output pays the taker-payment
  script;
- the maker payment: script and amount;
- each transaction signed in advance: it spends the expected output, its lock time and sequence fit its exit, and
  its signature verifies against the signer's key. Where it pays is the signer's choice.

## 6. What a watcher does

**Taker funding job.** The watcher follows the funding output.

- Converted into the taker payment: the taker payment job takes over. Its message may arrive before or after.
- Refunded by the taker: the job ends.
- Unspent at the funding lock time plus the refund margin of section 4: the watcher sends the funding refund and
  follows it until it is final. While the chain does not accept the refund yet, the watcher goes on looking for
  a conversion and for the taker's own refund in every round (decision 15).

**Taker payment job.** The watcher follows the taker payment's output.

- Claimed by the maker: the watcher reads the secret and checks it against the hash. It resends the maker's claim
  while that claim is unconfirmed. Until the wait of decision 9 ends, it leaves the taker's claim of the maker
  payment to the taker. After that, if the maker payment is still unspent, it completes the taker's claim with
  the secret, sends it as decision 13 says, and follows it until it is final:
  - before the taker payment's lock time, once the wait for the taker's own claim has ended: at once on the
    maker's claim of the taker payment;
  - from the taker payment's lock time on: once the maker's claim is final, whether a refund of the taker
    payment is seen or not, and never past the claim deadline. From that lock time the refund branch is open,
    so a claim that is not final can still lose to a refund;
  - from the claim deadline on: while the maker's claim is still seen.

  A maker's claim first seen after the wait is answered the same way.
- Refunded by the taker: the job ends.
- Unspent at the taker payment's lock time plus the refund margin of section 4, which the spread stretches from
  the lock time, and at the refund deadline at the latest: the watcher sends the refund and follows it. If the
  maker's claim is mined instead, the watcher goes to the claim. While the refund is due and the chain does not
  accept it yet, the watcher goes on looking in every round (decision 15): a maker's claim found then is
  answered as above, and a refund by the taker ends the job.
- The maker's claim is seen and not final when the refund is due (decision 14): the watcher holds the refund back
  and sends the maker's claim again until the refund deadline. From the refund deadline on it may send the
  refund, each time only after a look that found the maker payment not claimed, or found it refunded. From the
  claim deadline on it claims the maker payment at once while the maker's claim is still seen (decision 13).

**Maker refund job.** The watcher follows the maker payment's output, and through the funding output also the
taker payment.

- Claimed by the taker, or refunded by the maker: the job ends.
- The taker refunded its funding with its secret: the watcher completes the maker's refund with that secret and
  sends it.
- The maker's claim of the taker payment is seen, mined or not: the watcher stops sending the refund by lock
  time. It resends the last claim it saw until that claim is final (the Resend job). It returns to the refund
  only as "The one return" below says.
- Unspent at the maker payment's lock time plus the refund margin of section 4, and no claim of the maker seen:
  the watcher sends the refund by lock time. It looks at the taker payment in the same round as each send, also
  while the chain does not accept the refund yet (decision 15). A look that stays unclear holds the refund.

**The end of a job.** A job ends when every output it follows has a final spend, or 30 days after the last lock
time in its message, whichever comes first (decision 11).

**What a watcher holds back once the maker's secret is public.** The secret is public when the maker's claim of
the taker payment is seen, mined or not. From then on the maker payment is meant for the taker, and the watcher
resends the last claim it saw. A claim that disappears from the watcher's backend changes nothing.

- The maker's refund of the maker payment is not sent again, whichever job the watcher holds, except by the one
  return below.
- The taker's refund of the taker payment is held back until the refund deadline, and from then on follows
  decision 14. A maker's claim that never becomes final must not block that refund for good: the watcher's claim
  of the maker payment has a fixed fee and can miss the maker payment's lock time, and the taker would then have
  neither payment.

A watcher that stops costs a party time. A refund sent next to a claim that confirms later can cost a party its
coins. So the taker never ends with neither payment because of a watcher's rule, and it can end with both in one
case only: the maker's claim is still not final at the refund deadline (section 11).

**The one return to the maker's refund (decision 4).** The taker-payment script has two branches (ch.15 R9):
the refund by lock time, which reveals no secret, and the spend with the maker's secret. The watcher judges a
spend of the taker payment by the branch it takes, never by its identifier: the maker's claim may confirm under
another identifier than the one the watcher saw. Once a spend on the refund branch is final, no claim can
confirm. The taker then has its payment back, and the maker payment is the maker's again. A watcher that holds
the maker's job sends the maker's refund by lock time when all of these hold:

- the taker payment has a spend that takes the refund branch and reveals no secret, with the confirmations that
  the swap requires;
- the refund margin of section 4 has passed since the watcher first saw it with those confirmations, so that the
  state is settled and the maker has had time to act itself;
- the maker payment is unspent, and its lock time plus the refund margin has passed.

A final spend that reveals the maker's secret is the maker's claim, whatever its identifier. After it the
watcher never sends the maker's refund.

The taker's refund of the taker payment needs no such return: it is held back only until the refund deadline
(decision 14), and the watcher claims the maker payment for the taker as decisions 9 and 13 say.

**Publication.** The taker publishes the funding job when the funding is signed and the payment job when the
conversion is signed. The maker publishes its job when its payment is signed. Each is published before the
broadcast, again right after it, then on the repeat interval of v1, and at once when a swap resumes.

## 7. The party's own node sends the same transactions

- A party builds the transactions of its jobs once, stores them, and publishes them. When it claims or refunds
  itself, it sends the stored transaction first.
- **Where they are kept.** In a store of the party's own, apart from the swap record. On a native build it is a
  table in a Reloaded-own SQLite file in the wallet's database directory, next to `MM2.db` (ch.44 R44.9.5) and
  apart from the watcher's job file of ch.09 §9.10B B12. In the browser build it is a database of its own, as
  the recovery record has (ch.51 §51.6H), so the swap database and its version stay as they are. A row is keyed
  by the swap identifier and the job. It holds the output that the transaction spends and the signed
  transaction. It holds nothing that the party does not publish, and never a secret.
- **Order.** Sign, store, publish, and only then broadcast the transaction that creates the output. A job whose
  row could not be written is not published, and the swap goes on without a watcher for it.
- **Over a restart.** A resumed swap reads its rows. A row whose output is the one named in the swap record is
  published again at once. Its transaction is the stored one, byte for byte: it is never built or signed again,
  so its fee stays the one fixed at signing, and it is what the node sends first at its own claim or refund. A
  row for any other output is deleted and never published. A swap without rows publishes nothing and claims or
  refunds as a v2 swap does today; that is a swap from before this work, a restored record, or a failed write.
- **Deletion.** The rows of a swap are deleted 7 days after the swap ends, as a watcher's job rows are.
- A watcher's broadcast and the party's own are then the same transaction. An answer that the transaction is
  already known or already mined counts as sent. The v2 record therefore needs no watcher event, no new state
  and no new abort reason, and the persisted log of a v2 swap stays as ch.52 describes it.
- This needs one small change to the v2 machines, outside this plan and before phase 2: today a claim or a refund
  whose send is refused because the same transaction is already there ends the swap as aborted. The funds are
  safe, but the record would be wrong.
- **One fee.** Each transaction is signed at one fee (decision 3).

## 8. Changes by place

| Place | Change |
|---|---|
| UTXO v2 coin methods | builders for the forms signed in advance, the insertion of a secret, the signature check for the watcher |
| `swap_watcher.rs` | the new message variant, a second kind of job on the stored-job table, the checks of section 5, the steps of section 6 |
| `watcher::jobs` | a protocol field; v2 jobs listed; the stored-job row also keeps the job's spread factor (section 4) |
| Party-side store | new: the transactions signed in advance, in a Reloaded-own SQLite file on native builds and a database of its own in the browser build (section 7) |
| `taker_swap_v2.rs` | build and store the three transactions; publish; send the stored transaction at claim and refund |
| `maker_swap_v2.rs` | build and store the two refunds; publish; send the stored transaction at refund |
| CRD | a section next to ch.09 §9.10B with the binding rules; a dated note after ch.52 R56 that points to it; a dated note under ch.44 R44.9.5 for the new file |
| User documents | `docs/NETWORK_CONFIG.md` (watchers), the compatibility documents, the release-tests rows |

## 9. Phases

| Phase | Content | Depends on |
|---|---|---|
| 0 | this plan; the cleared reference facts (PR #734) | review |
| 1 | coin methods and the watcher side for all four jobs, with the CRD section. Inert: nothing publishes a job yet | phase 0 |
| 2 | the taker and maker side: build, store, publish, send the stored transaction. Switched on together with the start path | step 1 and step 6 of plan `v2-swap-start`; the change of section 7 |
| 3 | lab: three nodes, UTXO to UTXO; L1, L2, L3, C1 and C2; a restart of the watcher, and of each party, in the middle of a job; a 0.6.0 watcher that is the only relay between the party and the watcher; the return of decision 4; a maker's claim that confirms under another identifier than the one first seen, after which no refund is sent; a maker's claim seen after the taker payment's lock time, with and without a competing refund of the taker payment (decision 13); a maker's claim that stays not final up to the refund deadline, with the refund sent after it (decision 14); a setting cut by a deadline (decision 8); a failed coin read at each deadline, with the next look before the lock time (decision 12); a maker's claim that appears while a refund is due and the chain does not accept it yet, in the taker payment job and in the maker refund job: the watcher finds it in its next round, sends no refund after it and keeps both deadlines (decision 15); a chain that accepts no refund for a long time: the pauses double up to one hour after the maker payment's lock time, stay at the interval while a spend is seen and not final, and the job ends at its time limit (decisions 15 to 17); a taker coin whose hosts give no clear answer at the refund deadline: the refund of the taker payment is sent after the look at the maker payment, and the next attempt asks another pair of hosts (decision 18); a message over a size bound, a second message for a held key, a message past a full waiting room, and an output below the node's minimum, each without a job; a swap at the minimum seen by a watcher with a higher fee reading (decisions 19 to 22); a swap of a coin with segwit addresses (decision 24); a swap that pays no trading fee, whose jobs are admitted like any other (decision 26) | phase 2 |

Pairs with an EVM coin were phase 4 of this plan. They are not part of 0.7.0 (decision 23, section 10).

Each phase is one PR or more, with its CRD text, tests and lab rows.

## 10. Later, and not in the first version

- **Pairs with an EVM coin.** No v2 swap starts with an EVM coin on either side until new v2 contracts exist
  (decision 23). A watcher for a v2 EVM leg needs contracts with a release path that accepts another caller and
  still pays the named party, and so a new deployment on every chain (ch.17 §17.11 and the pointer after it).
  Those contracts are planned after 0.7.0. Until then there is no such swap to watch. The half jobs that this
  section described before, where a watcher acts only on the UTXO leg of a mixed pair, are dropped: with the new
  contracts a watcher can act on both legs.
- **Carrying the taker's signature to the maker.** The reference maker accepts an identical signed copy of the
  taker's payment-spend preimage message from any node while it runs the swap (ch.52, the status note after R51).
  A watcher could repeat that message for a taker that went offline right after it sent its payment. The swap
  would then complete where it refunds today. The gain is small while the taker itself repeats the message; it is
  kept as a candidate.
- **Several fee levels.** Signing each transaction at several fees would let a watcher raise the fee when the
  first does not confirm. Every level is a valid transaction that anyone who sees the message can send, so the
  highest level is what the party may end up paying. It is therefore a deliberate option: off by default,
  switched on in the node's configuration and per swap.
- **Limits per coin pair, and a choice by value.** A watcher's places are one pool for all pairs, and the
  first verified job takes a place. A share per coin pair, and a rule that prefers the job with the larger
  output when a watcher is full, would make it dearer to keep honest jobs out. Both need numbers from the lab.
- **Coordination between many watchers.** The spread of section 4 is enough for a handful of watchers per job.
  A way for more than about ten watchers to share out the work is a later item, after 0.7.0.
- **Other coin families** (decision 24). BCH and QTUM follow after 0.7.0, or in it if time is left; their
  locks are the UTXO scripts of this plan. QRC20, SLP, ARRR, Siacoin, Solana and TRON have no v2 swap in 0.7.0:
  each needs a design of its own or contracts of its own. For Lightning and Tendermint a v2 swap does not apply.
  A family gets its watcher jobs when it gets its v2 swap.
- **The browser build** (decision 25). No v2 swap starts in the browser build in 0.7.0, so no party there
  publishes a v2 job. Whether a watcher in the browser build takes v2 jobs is decided with phase 1.
- **Lightning, NFT and Solana** (decision 28). Lightning swaps and NFT swaps are not part of 0.7.0, and Solana
  swaps get no watcher in it.
- **Hardware wallets** (decision 27). A swap with a coin signed by a hardware wallet is to be refused, so such a
  party publishes no job. The refusal before anything moves is not built yet.

The exceptions named for 0.7.0, for v1 and v2 swaps and their watchers, are listed in one place:
[`docs/WATCHER_ARCHITECTURE.md`](../WATCHER_ARCHITECTURE.md), section 11.1.

## 11. Risks

- **A watcher claims while the taker is on its way back.** The wait of decision 9 leaves the taker time to act
  alone. Because both send the same transaction, a race has no loser.
- **A fee that is too low when the transaction is needed.** With one fee, a transaction signed at the start may
  wait when fees rise. The party's own node can still build a new one when it returns; a watcher cannot. This
  weighs most on the claim of the maker payment: the maker chooses when its claim of the taker payment appears,
  and so at which fee level of the maker coin the watcher's claim has to confirm before the maker payment's
  lock time. The fee levels of section 10 are the answer if the lab or the field shows this.
- **Load on a watcher.** A v2 swap gives a watcher up to three jobs and five transactions. The admission limits
  of v1 apply to each verified job (section 4). A place costs locked coins of at least the node's minimum for
  a swap (decision 21), a message has bounded sizes (decision 19), and a message without its output waits in
  a bounded room (decision 20). The minimum is low on a coin with low fees, so places are still cheap there;
  limits per coin pair, and a choice by value when a watcher is full, are left for later (section 10).
- **A swap near the minimum can be left without a watcher.** The watcher judges the output by its own fee
  reading and its own settings. A swap that started close to the minimum, under a lower fee reading or a
  lower multiple of its parties, can be below the watcher's minimum; that watcher then does not take the job,
  and the swap runs without it. The lab rows of phase 3 include a swap at the minimum.
- **A return to the maker's refund that rests on a spend that is later reorganized away.** The return of
  decision 4 counts only a spend on the refund branch, and waits for the confirmations that the swap requires
  and then for the refund margin of section 4. The lab rows of phase 3 cover this path.
- **The taker ends with both payments.** This can happen in one case: the maker's claim is still not final at the
  refund deadline, the watcher's refund is mined, and the claim of the maker payment sent at the claim deadline
  is mined too. With watchers that follow this plan, the maker has from its own broadcast until the refund
  deadline to get its claim mined. The other choice, never to refund, could leave the taker with neither payment
  (decision 14).
- **What a watcher holds back, another holder of the message can send.** The message is public, and a
  transaction signed in advance is valid for whoever sends it once the chain accepts it. The rules of section 6
  say what a watcher that follows this plan does; they do not bind anyone else. So the times a party can rely on
  are the lock times, as without watchers: a maker's claim of the taker payment should be mined before the taker
  payment's lock time, and a taker's claim of the maker payment before the maker payment's lock time. A refund
  sent by a stranger is the refund its signer could have sent itself at that time, and it pays only the signer.
- **A watcher that cannot read a chain holds its refunds.** A look that stays unclear holds a refund for as long
  as it stays unclear, until the job's end at the longest (decision 15), with pauses that grow up to one hour
  (decision 16). The taker's refund of the taker payment is the exception: from the refund deadline on an
  unclear look at the taker payment does not hold it (decision 18), and each such refund still needs a clear
  look at the maker payment in the same round. A refund sent without a look could be sent next to a claim that
  the watcher did not see. The party's own node and the other watchers of the job do not depend on that
  watcher's backend.
- **An older watcher.** A reference watcher or a 0.6.0 Reloaded watcher starts nothing for the new variant; as a
  relay it still forwards it on receipt (section 4). A party cannot know whether any watcher holds its job, as
  in v1.
- **A deadline counts the sending, not the confirmation.** The coin's margin of section 4 is three average blocks. On
  a slow or full chain a transaction sent at its deadline may still be unconfirmed at the lock time. By default
  the watcher acts well before its deadlines; they only bound the spread and the settings.

## Decisions

Maintainer, 2026-12-26:

1. The taker jobs and the maker job are built together in the first version.
2. A watcher waits before it sends the taker's claim, so that a taker that is only slow can act alone. The wait
   is `min(max(10 × the maker coin's average block time, 600 s), lock duration / 2)`, counted from the moment the
   watcher first saw the maker's claim. Where the coin's entry gives no average block time, it is half of the
   lock duration. The claim is sent no later than the start time plus 1.5 × the lock duration, and at once when
   the maker claimed after the taker payment's lock time.
   - *Replaced on 2026-12-27 by decision 9.*
3. Each transaction is signed at one fee. Several fee levels are a later, deliberate option, switched on in the
   node's configuration and per swap (section 10).
4. A watcher that holds the maker's job stops sending the maker's refund by lock time once it sees the maker's
   claim of the taker payment, and resends that claim. It returns to the refund only after another spend of the
   taker payment is final and a safe margin has passed after that, so that the state is clear and the maker has
   had time to act itself (section 6).
   - *Clarification of 2026-12-27:* "another spend" is a spend on the refund branch of the taker-payment script,
     which reveals no secret. A final spend that reveals the maker's secret is the maker's claim, whatever its
     identifier, and ends the refund for good (section 6).
5. The margins use the `watcher_conf` members and values of v1. No new key (section 4).
   - *Note of 2026-12-28:* the margins here are the refund margins of section 4.
6. The three jobs of one swap count as three against a watcher's limits (section 4).

Maintainer, 2026-12-27:

7. Each watcher adds a random delay of 0 to 10 % to every time limit of a job, bounds and intervals alike, and
   never acts earlier. The delay is drawn once per job and kept over a restart (section 4).
   - *Amended on 2026-12-27 by decision 8:* a deadline wins over the delay.
   - *Note of 2026-12-28:* the end of a job (decision 11) gets no delay.
8. A time by which a watcher must send a transaction so that a party does not lose coins is a deadline. It is
   the real lock time minus a margin of 3 × the coin's average block time, at least 60 s, and 600 s where the
   coin's entry gives no average block time. The taker's claim of the maker payment has the maker payment's lock
   time minus the maker coin's margin. The watcher's refund of the taker payment has that time minus the taker
   coin's margin as well. A deadline wins over the random delay of decision 7 and over the settings. The
   watcher's own waits, and the limits after the maker payment's lock time, keep the delay in full (section 4).
9. In place of decision 2: a watcher leaves the taker's claim to the taker until the start time plus
   `wait_maker_payment_spend_factor` × the lock duration (1.0 by default), with the delay of decision 7 and
   never past the claim deadline. A maker's claim first seen after that time is answered at once, subject to
   decision 10. The latest time of 1.5 × the lock duration and the wait by block time are gone.
   - *Note of 2026-12-28:* decision 13 stands where this names decision 10.
10. While a refund of the taker payment competes with the maker's claim and neither is final, the watcher sends
    the taker's claim of the maker payment only once the maker's claim is final, and at the claim deadline in
    any case.
    - *Replaced on 2026-12-28 by decision 13.*
11. A job ends when it is settled, or 30 days after its last lock time.
12. The watcher looks exactly at the refund deadline and at the claim deadline. From the refund deadline on it
    pauses `min(delayed interval, the smaller of the two margins / 3)`, at least 1 s, between two looks, in the
    waits that follow the taker payment, before and after a claim or refund. The deadlines do not move. It warns
    when it admits a job whose refund deadline is at or before the taker payment's lock time.
    - *Note of 2026-12-28:* the two margins here are the two coins' margins of decision 8.
    - *Amended on 2026-12-29 by decision 17:* the shorter pause ends at the maker payment's lock time.

Maintainer, 2026-12-28:

13. In place of decision 10. Before the taker payment's lock time, once the wait for the taker's own claim has
    ended, the watcher claims the maker payment at once on the maker's claim of the taker payment. From the taker
    payment's lock time on, it waits for the maker's claim to become final, refund seen or not, never past the
    claim deadline. From the claim deadline on, it claims while the maker's claim is still seen (section 6).
14. While the maker's claim of the taker payment is seen and not final, the watcher holds back the refund of the
    taker payment and sends the maker's claim again, until the refund deadline. From the refund deadline on it
    may send the refund, only after a look that found the maker payment not claimed, or found it refunded. From
    the claim deadline on it claims the maker payment at once while the maker's claim is seen (decision 13). This is
    the rule of the v1 jobs. It concerns the taker's refund of the taker payment only; the maker's refund and its
    one return keep decision 4.

Maintainer, 2026-12-29:

15. No wait of a job stops the looks. In each round of every wait, also while a refund is due and the chain does
    not accept it yet, the watcher first looks at every output it follows in that wait and acts on what it
    finds. A wait that the coin's own answer names never makes a pause longer than the delayed interval, nor
    than the pause of decision 12 from the refund deadline until the maker payment's lock time; the only longer
    pauses are those of decisions 16 and 17. A round runs at each deadline. A refund is sent only after looks in
    the same round that gave clear answers; an unclear look holds the refund for that round (changed in part by
    decision 18). No wait is open-ended: each ends at the job's end at the latest (decision 11). The rule is the
    same for v1 and v2 watchers (section 4).
16. A held refund backs off, as the other long waits of a watcher do. While a refund is due and held, because
    the chain does not accept it yet or a look stays unclear, and no deadline is ahead, each further round that
    changes nothing doubles the pause, from the delayed interval up to one hour with the delay. In the taker
    payment job that is from the maker payment's lock time on; in the funding job and the maker refund job, once
    the refund has been held for as long as the refund margin. It backs off only while no spend of either
    payment, or of the funding, is seen that is not yet final. A round that finds a change goes back to the
    delayed interval. Before the maker payment's lock time the pauses of decisions 7, 12 and 15 hold
    (section 4).
17. The shorter pause of decision 12 serves the two deadlines and ends at the maker payment's lock time, in
    every wait. From then on a wait pauses at the delayed interval and backs off as decision 16 says, under the
    same condition: only while no spend of either payment, or of the funding, is seen that is not yet final.
    The rule is the same for v1 and v2 watchers.

Maintainer, 2026-12-30:

18. In part in place of decision 15's hold. Before the refund deadline an unclear look holds a refund, as
    decision 15 says. From the refund deadline on, an unclear look at the taker payment no longer holds the
    watcher's refund of the taker payment. The condition on the maker payment stays, whether a maker's claim
    was seen or not: each refund sent on an unclear look at the taker payment needs, in the same round, a clear
    look that found the maker payment not claimed, or refunded. For that look one host's answer is taken when
    the other is silent, a deliberate exception to the agreement of two hosts (ch.51 R100) for this one look.
    Between two attempts the watcher changes the pair of hosts and leaves out a host that disagreed or was
    silent in the attempt before. The rule is the same for v1 and v2 watchers; the refunds of the funding and
    of the maker payment keep the hold (section 4).
19. Every field of the v2 job message has a length bound, and so has the whole message. A message over a bound
    is dropped when it is decoded. The bounds are set in the CRD section of phase 1 (section 4).
20. A message whose output is not on the chain yet, or whose coin has no fee reading yet (decision 21), waits in a
    waiting room with bounds: at most 256 messages, one per key, each for at most 10 minutes, with a look for its
    output no more often than every 15 seconds and a total rate for the looks of the whole room, set in the CRD
    section of phase 1. It is checked for its sizes and its signature before it is kept, and it gets no stored row
    (section 4).
21. A job is admitted only when its output, as read from the chain, is worth at least what the watcher's own node asks
    of that coin to start a swap: the same rule as at the start of a swap, by the same coin functions and under the
    node's own settings, with the fee reading the node keeps per coin. A checked message notes its coin for the node's
    round of fee readings, which reads it in its next turn and again only when the reading is 30 minutes old, also on
    a node without maker orders (section 4).
22. A job is keyed by the funding identifier, the signer's key and the kind of job. A second message for a held
    key starts nothing, and the first message stays (section 4).

Decisions 23 to 25, 27 and 28 are about the swap itself. They are recorded here for what they mean for watcher
jobs.

23. No v2 swap starts with an EVM coin on either side until new v2 contracts let a watcher act on an EVM leg.
    The new contracts are planned after 0.7.0. Phase 4 of this plan and the half jobs for a pair with one EVM
    leg are dropped (sections 1, 9 and 10).
24. In 0.7.0 a v2 swap is experimental, opt-in and not the default, and it runs for standard UTXO coins only,
    coins with segwit addresses included. BCH and QTUM follow after 0.7.0, or in it if time is left. QRC20, SLP,
    ARRR, Siacoin, Solana and TRON are named exceptions. For Lightning and Tendermint a v2 swap does not apply.
    The v2 watcher jobs cover exactly the swaps that start (sections 1 and 10).
25. No v2 swap starts in the browser build in 0.7.0; a named exception (section 10).
26. A v2 swap that pays no trading fee gets watcher jobs like any other. The v2 checks read no fee transaction
    (section 5); what a job costs its sender is the output on the chain. A test and a lab row pin it
    (section 9).
27. A swap with a coin signed by a hardware wallet is a named exception: it is to be refused before anything
    moves, in v1 and in v2; that refusal is not built yet. Such a party publishes no watcher job (section 10).
28. Lightning swaps and NFT swaps are named exceptions of 0.7.0, and so are watchers for Solana swaps. A
    Lightning coin cannot trade. An NFT swap is a v2 swap on EVM contracts, so decision 23 holds it. Solana
    swaps have no published program on mainnet yet (plan [`solana-support`](solana-support.md)). No watcher job
    exists for any of them (section 10).
