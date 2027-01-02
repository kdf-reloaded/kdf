# Swap watchers: architecture for v1 and v2 swaps

A watcher is a third node that finishes or refunds a swap for a party whose own node went offline. This document
describes how watchers work in KDF Reloaded for legacy (v1) swaps and for version-two (v2) swaps, in the form
planned for release 0.7.0: who takes part, what a watcher holds, what it checks, when it acts and what it stores.
Every section says what is built and what is planned, and ends with the plan or CRD item its rules come from.

**Status:** 2027-01-01. Built on `dev`: v1 taker jobs for the UTXO-standard, BCH and QTUM families, kept over a
restart (released in 0.6.0-beta.1), and, not released yet, the follow-ups of those jobs, the time rules of
section 7 for them, and the reading of a spend by the branch its script takes. For v2, the swap itself starts
between two standard UTXO coins, and the coin reads that the v2 jobs build on are there. Planned: more v1 coin
families, v1 maker-side jobs and every v2 job. Section 12 has the detail.

## Contents

1. [Terms](#1-terms)
2. [Principles](#2-principles)
3. [Roles and settings](#3-roles-and-settings)
4. [Jobs](#4-jobs)
5. [The message](#5-the-message)
6. [What a watcher checks before it acts](#6-what-a-watcher-checks-before-it-acts)
7. [Time rules](#7-time-rules)
8. [What the party's own node does](#8-what-the-partys-own-node-does)
9. [Restarts and storage](#9-restarts-and-storage)
10. [Compatibility](#10-compatibility)
11. [What is not covered, and what comes later](#11-what-is-not-covered-and-what-comes-later)
12. [Status](#12-status)

## 1. Terms

- **Party.** The taker or the maker of a swap. A party that wants help publishes a message.
- **Watcher.** A node that has `is_watcher` set and takes jobs.
- **Job.** What one watcher holds for one party of one swap: the data of one message, the outputs it follows and
  the transactions it may send.
- **Pre-signed transaction.** A transaction that a party signed in advance and put into its message. The v1 texts
  call it a template.
- **Claim, refund.** A claim spends a payment with the swap's secret. A refund returns a payment to its sender: by
  lock time or, in v2, with the other party's secret.
- **Seen, final.** A spend is seen when the watcher's coin backend shows it, mined or not. It is final when it has
  the confirmations that the swap requires.
- **Lock duration, lock time, refund margin, coin's margin, deadline, wait, spread.** Defined in section 7. The
  refund margin and the coin's margin are two different things and are never used for each other.
- **The reference.** The implementation whose observable behavior KDF Reloaded stays compatible with. The user
  documents name it GLEEC KDF. A reference watcher is a watcher node that runs it.
- **Built, planned.** Built means merged on the `dev` branch on the status date. Planned means described in a plan
  and not built. Section 12 lists both.

## 2. Principles

These hold for v1 and v2 alike, unless a line says otherwise.

1. **A watcher is unpaid and untrusted.** Nobody chooses a watcher, and it confirms nothing. Every watcher that
   receives a message acts on its own. The worst a watcher can do is not act, and any other watcher can act
   instead. On a UTXO leg its steps cost it nothing, because a pre-signed transaction pays its own fee from the
   output it spends. The planned v1 jobs on EVM are the one case where a watcher pays for its own call
   (section 4.2).
2. **A watcher gets no secret and no key.** It holds transactions that a party signed in advance. A secret enters
   such a transaction only after it is public on the chain. A watcher cannot derive a key of either party.
3. **A watcher sends only what it was given or what it can complete from public chain data.** It builds and signs
   nothing new for a party.
4. **A pre-signed transaction pays the address its signer chose.** The party's signature covers every output, so
   a watcher cannot change where the coins go. It changes nothing but the open place for the secret.
5. **A watcher acts honestly for both parties.** It does not send a transaction that takes from one party what
   the swap already gave it. Once the maker's secret is public, the maker payment is meant for the taker, and
   the watcher helps the maker's own claim confirm. One case is bounded instead of excluded: a taker never ends
   with neither payment because of a watcher's rule, and it can end with both only when the maker's claim is
   still not final at the refund deadline (section 7.7).
6. **A watcher is a fallback.** The defaults leave a party time to act itself before a watcher acts for it.

| A watcher can | A watcher cannot |
|---|---|
| send a pre-signed refund exactly as it received it | send it before the chain accepts it: its lock time is the payment's lock time |
| put the secret into the open place of a pre-signed claim, once the secret is public on the chain, and send the claim | learn a secret before it is public, or change the claim's outputs |
| send the maker's own claim of the taker payment again, as the bytes it saw on the network | change that claim: it is the maker's transaction and pays only the maker |
| not act, act late, or stop | move a party's coins anywhere but to the address that party signed for |
| act on a UTXO leg | claim or refund on an EVM leg of a v2 swap (section 4.4) |

What a party does not risk by using watchers: its keys, its secret, and the destination of its coins. No swap
message and no swap transaction changes; the planned v1 jobs on EVM are the one exception (section 10).

What a party has to accept:

- **No watcher may be there.** A party cannot know whether any watcher holds its job. It should keep its node
  running where it can.
- **The message is public.** Every node on the topic sees the pre-signed transactions and can send them. They
  still pay only their signer, and the chain still enforces their lock times. A rule in this document that says
  a watcher holds a transaction back describes a watcher that follows this document; it does not bind another
  holder of the message. The times a party can rely on are therefore the lock times, as without watchers.
- **The fee is fixed at signing.** A pre-signed transaction may be sent hours later, when its fee may be too low.
  A watcher cannot raise it, and sending the same bytes again does not help. The party's own node can still build
  a new transaction when it returns, and it raises the fee of its own pending v1 claim (section 8.3).
- **A deadline counts the sending, not the confirmation.** On a slow or full chain a transaction sent at its
  deadline may still be unconfirmed at the lock time. By default a watcher acts well before its deadlines.

Sources: [plan `v2-swap-watchers`][p-v2], sections 1, 5, 7 and 11; [plan `v1-taker-watchers`][p-v1t], Scope and
Risks; [plan `v1-watchers-more-families`][p-v1f], step 1 and step 7; [CRD ch.09][ch09], §9.0, R10, §9.10A items 4
and 21, §9.10B status note of 2026-12-26 ("the maker's claim is sent again").

## 3. Roles and settings

| Role | What it does | Status |
|---|---|---|
| Taker of a v1 swap | builds two pre-signed transactions and publishes the v1 taker message | built |
| Maker of a v1 swap | publishes a claim message or a refund message | planned |
| Taker and maker of a v2 swap | each builds, stores and publishes its jobs | planned for 0.7.0 |
| Watcher | takes jobs for coin pairs it has activated, follows the outputs, sends transactions | built for v1 taker jobs |
| Relay | forwards watcher messages to other nodes | built |

- **A watcher** needs both coins of a swap activated, and each coin must take part in watching (section 4.4). It
  subscribes to the watcher topic of each such coin on every activation route. For a coin that it reads through
  the coin's own daemon, that daemon must keep a transaction index. A coin read through Electrum needs nothing. A
  watcher also runs in the browser build.
- **A relay** forwards a watcher message when it receives it, before the message is decoded. It does so whether
  it is subscribed to the topic or not, and whether it is a watcher or not. A node that is not a relay forwards
  nothing; it sends only what it publishes itself.
- **The transaction-helper topic.** A v1 watcher publishes its own claim and its own refund once on the topic
  `txhlp/<TICKER>` of the transaction's coin, signed with the node's key, so that another node may send them too.

All settings are optional top-level members of `MM2.json`. The v2 design uses the same keys with the same members
and defaults, and adds no key.

| Setting | Default | Meaning |
|---|---|---|
| `is_watcher` | `false` | `true` makes the node a watcher. Without it the node decodes no watcher message and starts no job. |
| `use_watchers` | `true` | The node builds pre-signed transactions for its own swaps and publishes them: as a v1 taker today, as a v2 party in the planned form. `false` builds and publishes nothing. |
| `watcher_conf` | see below | The watcher's timing. It is read when a job starts and applies to that job. |

| Member of `watcher_conf` | Default | Meaning |
|---|---|---|
| `wait_taker_payment` | `60` | Seconds a v1 job waits before it first looks for the taker payment (at least 0). |
| `wait_maker_payment_spend_factor` | `1.0` | How long the watcher leaves the taker's claim to the taker, as a factor of the lock duration, counted from the swap start. |
| `refund_start_factor` | `1.5` | Sets the refund margin: (factor − 1) × the lock duration (section 7.2). For the taker payment the refund then starts at that payment's lock time plus the refund margin, made longer by the job's spread (section 7.4), and never after the refund deadline (section 7.3). |
| `search_interval` | `300` | Seconds between two looks at the outputs, and between two resends (at least 1). |

A missing member takes its default. Unknown members are ignored. A member of the wrong type makes the node use
the defaults for the whole object.

Sources: [CRD ch.09][ch09], R22 to R24, §9.10A item 8, §9.10B B4 and B5 and the status note of 2026-12-22;
[CRD ch.28][ch28], R11a; [plan `v2-swap-watchers`][p-v2], section 4 ("Settings") and decision 5;
[Swap watchers][netconf] in the network configuration document.

## 4. Jobs

### 4.1 v1: the taker job (built)

The taker hands over a claim of the maker payment, without the secret, and a refund of its own payment. The
watcher then works in this order:

1. **Fee check.** It checks the transaction that paid the swap's trading fee (section 6). Only after this check
   does the job count against the watcher's limits, and only then is it stored.
2. **Payment check.** After `wait_taker_payment` it looks for the taker payment and checks it. A payment that is
   not yet on the chain, or a read that fails, is tried again every 15 seconds until the swap start plus 4/5 of
   the lock duration. The job's spread makes both a little longer (section 7.4).
3. **Search.** At each `search_interval` it searches for a spend of the taker payment's output.
   - *Refunded by the taker:* the job ends.
   - *Claimed by the maker:* the watcher reads the secret from the claim and checks it against the swap's hash.
     While the claim is not final, it sends the claim again at each interval. It leaves the taker its own chance
     (section 7.4): if the maker payment is spent meanwhile, the job ends as claimed by the taker. Otherwise it
     puts the secret into the pre-signed claim and sends it under the rule of section 7.7, then follows that
     claim until it is final.
   - *Not spent at the refund start:* after the coin's own check that the payment can be refunded, the watcher
     sends the pre-signed refund as it received it. While that check answers "not yet", the search goes on in
     every round, and a claim or refund found then is handled as above (section 7.6).
4. **After a refund the job goes on.** It follows the taker payment's output until one spend of it is final. If
   that spend is the maker's claim, the watcher claims the maker payment for the taker. While the maker's claim
   is seen and not final, the watcher sends that claim again in place of its own refund, until the refund
   deadline (section 7.7).
5. **If the maker payment is refunded,** the taker cannot claim it, so the watcher refunds the taker payment: at
   once when it has already claimed or refunded for this swap, otherwise once the refund may start. If the
   maker's claim of the taker payment is final by then, nothing is left to do, and the job ends with the error
   outcome.
6. **Sending again.** A claim or refund that the backend refuses is sent again, as the same bytes, at each search
   interval until it is in the chain, someone else spent the output, or the job ends. The same holds when a later
   look finds the output not spent after an accepted send.

**How a spend is read (built, PR #768).** Whether a spend of a payment is a claim or a refund is read from the
branch that its script took: the watcher reads the item that the script's branch test reads, by its value and in
any push form. Every spend found is therefore a claim or a refund. The secret of a claim is the 32-byte item whose
hash matches the swap's secret hash, at any place of the spending input. The same rule serves the party's own node
and `recover_funds_of_swap`. The released versions read both from one fixed place of the input (section 10).

A watcher refunds only after an answer that the taker payment is not spent. A read that fails or stays unclear is
never taken as "not spent". The job ends with one of five outcomes: claimed by the watcher, refunded by the
watcher, claimed by the taker, refunded by the taker, or error. A watcher's transaction counts as done only when
it is final. Section 7.8 says when a job ends.

Sources: [CRD ch.09][ch09], §9.10A items 1, 2, 4 and 5, §9.10B B3, B7, B8 and B9 and the status notes of
2026-12-23, 2026-12-26 (both) and 2026-12-27; [CRD ch.51][ch51], the status note of 2026-12-30 at the end of
§51.6E; [plan `v1-taker-watchers`][p-v1t], PR 2.

### 4.2 v1: jobs that are planned

- **Taker jobs for ARRR, SLP and Siacoin** (steps 2 to 4 of plan `v1-watchers-more-families`). They work as the
  taker job above. Each family first settles its open point (section 4.4).
- **Maker-side jobs** (step 5), in two messages:
  - a *claim message*, published right after the maker has sent its own claim of the taker payment. Watchers send
    that claim again until it is final. The message is public, so every node learns the secret from it. It is
    therefore never published before the maker's own broadcast of the same claim, and never later than the taker
    payment's lock time minus the taker coin's margin, so that the maker does not lose its coins;
  - a *refund message*, published when the maker's wait for the taker payment ends without one. A watcher sends
    the maker's refund of the maker payment after the maker payment's lock time plus the refund margin.

  A watcher never refunds the maker payment once the taker payment was claimed with the secret. A claim that is
  seen but not yet confirmed counts, and so does the watcher's own resend of it.
- **Refund-only taker jobs for QRC20 and TRON** (step 6). The watcher holds a pre-signed refund and no claim.
- **EVM and ERC-20** (step 7): through the reward form of the v1 swap contract, between KDF Reloaded nodes only.
  Here the watcher sends its own contract call and pays its gas. The step's design is open.

Sources: [plan `v1-watchers-more-families`][p-v1f], "Proposed order", decisions X2, X3, X4, X5 and X7, "Time
limits (all steps)" and steps 2 to 7.

### 4.3 v2: four jobs (planned for 0.7.0)

A v2 swap has three outputs: the taker funding, the taker payment that the funding is converted into, and the
maker payment. A watcher acts on UTXO legs only. The jobs of this section are planned. Two coin reads that they
build on, and the amounts of the three outputs, are built, and are named where they apply.

| Job | For | Pre-signed transactions | Follows | Sends |
|---|---|---|---|---|
| Taker funding | taker | the refund of the funding by lock time | the funding output | the funding refund, if the output is unspent at the funding lock time plus the refund margin |
| Taker payment | taker | the claim of the maker payment, with the place of the maker's secret left open; the refund of the taker payment by lock time | the taker payment's output | the maker's claim again while it is unconfirmed; the taker's claim, completed with the secret (sections 7.4 and 7.7); the refund, if the output is unspent at its lock time plus the refund margin, at the refund deadline at the latest |
| Maker refund | maker | the refund of the maker payment by lock time; the refund with the taker's secret, with its place left open | the maker payment's output and, through the funding output, the taker payment | the refund with the taker's secret, if the taker refunded its funding with its secret; the refund by lock time, if the output is unspent at its lock time plus the refund margin and no claim of the maker was seen |
| Resend | maker | none | the maker's claim of the taker payment, as the watcher saw it on the network | that claim again until it is final |

A watcher follows each transaction it sent until it is final. A job ends when every output it follows has a final
spend, or at its time limit (section 7.8). The plan names these ends: the taker refunded the funding; the funding
was converted, and the taker payment job takes over; the taker refunded the taker payment; the taker claimed the
maker payment, or the maker refunded it. The message of a taker payment job may arrive before or after the
conversion. If the maker's claim is mined instead of the watcher's refund of the taker payment, the watcher goes
on to the taker's claim.

Three transactions are never given to a watcher: the taker's refund of the funding with its own secret, because
it reveals that secret; the maker's claim of the taker payment, because it needs the maker's secret; and the
conversion of the funding, because the taker signs it only after it has checked the maker payment.

**What a v2 watcher holds back once the maker's secret is public.** The maker's secret is public once the
maker's claim of the taker payment is seen, mined or not. From then on the watcher sends the last claim it saw
again, and a claim that disappears from its backend changes nothing. It does not send the maker's refund of the
maker payment again, whichever job it holds, except by the one return below. Before each send of that refund it
looks at the taker payment in the same round (section 7.6). It holds the taker's refund of the taker payment back
until the refund deadline, and from then on follows the rule of section 7.7. A watcher that
stops costs a party time; a refund sent next to a claim that confirms later can cost a party its coins.

**The one return to the maker's refund.** The taker-payment script has two branches: the refund by lock time,
which reveals no secret, and the spend with the maker's secret. The watcher judges a spend of the taker payment
by the branch it takes, not by its transaction identifier. The coin read for this is built (PR #783): a v2 node
reads a spend of the funding, of the taker payment and of the maker payment by the items that the script's
branch tests read, and a secret as the 32-byte item whose hash matches, in any input of the spend. A watcher
that holds the maker's job sends the maker's refund by lock time again only when all of these hold:

- the taker payment has a spend on the refund branch with the confirmations that the swap requires;
- the refund margin has passed since the watcher first saw that spend with those confirmations;
- the maker payment is unspent, and its lock time plus the refund margin has passed.

A final spend that reveals the maker's secret is the maker's claim, whatever its identifier. After it the watcher
never sends the maker's refund.

**The refund of the funding by lock time (built as a coin method, PR #791).** The funding script has three
branches: the refund by lock time, the conversion into the taker payment, and the refund with the taker's secret.
The taker's refund by lock time now selects the lock-time branch, as the lock-time refunds of the two payments
do. This is the transaction that a taker funding job holds, so the job depends on this correction.

**The amounts of the three outputs (built in the swap, PR #811).** A watcher reads amounts from the chain and
compares them with its message.

- *What the swap does.* The funding holds the taker's volume, the dex fee and a premium. The premium is the
  taker's own fee for the conversion. For a coin whose fee is per size, the taker reads it under its own fee
  policy, and it is at least its node's minimum relay fee for that transaction; for a coin under the ZIP 317 rule
  it is the conventional fee of that transaction. No swap message carries it. The maker checks that the funding
  holds at least the volume, the dex fee and a premium that is no less than the maker's own minimum for that fee
  and more than zero; a larger premium passes. The maker builds the conversion so that the taker payment is
  exactly the volume plus the dex fee, and the taker checks that amount exactly. The premium is the conversion's
  fee.
- *The maker's send window.* The maker sends its payment only within 150 seconds after the taker's funding
  information arrived. A saved maker payment that is sent again is not bound by that.
- *A funding that the maker does not answer with its payment.* The maker refuses, before it pays, a funding with
  no premium or with a premium below its minimum. The swap also ends before the maker pays when the maker cannot
  read its minimum or when the send window has passed. The funding then stays unconverted, and the taker refunds
  it. A funding with no premium comes from a build of `dev` before PR #811, or from a swap resumed from a record
  of such a build; no released version declares the capability key `swap_v2_1`.
- *What a v2 watcher sees.* The funding output is larger than the taker payment by the premium. A taker
  funding job follows that larger output, and the pre-signed refund of the funding returns all of it, less the
  refund's own fee. The taker payment has an amount that both parties and the watcher can compute, so the
  transactions of a taker payment job spend an output of exactly the volume plus the dex fee.
- *What a v2 watcher checks (planned).* The check of the taker payment (section 6) can compare the output's amount
  with the volume and the dex fee of the message. The rule is written with phase 1 of the plan. The least value
  at admission (section 5.3) is read from the chain; for a funding job that value includes the premium.
- *The maker's send window* adds no check: a watcher cannot know when a message reached the maker. An unconverted
  funding ends the taker funding job as the table above says: by the taker's own refund, or by the watcher's
  refund at the funding lock time plus the refund margin.

Sources: [plan `v2-swap-watchers`][p-v2], sections 2, 3, 5 and 6 and decisions 1, 4 and 21; [CRD ch.15][ch15], R8
to R10, R18 and R21, the two status notes of 2026-12-30 and the status note of 2027-01-01 after R22;
[plan `v2-swap-start-path`][p-v2sp], section 3 items 4 and 12 and step 2; [CRD ch.52][ch52], the second status
note of 2026-12-31 after R12 and the status note of 2027-01-01 after R17.

### 4.4 Coin families

A job needs both coins of the swap to take part. "Step" means a step of plan `v1-watchers-more-families`; that
plan names no release for its steps.

| Family | v1 | v2 |
|---|---|---|
| UTXO-standard, where the coin holds its private key (a single key or a software HD key); coins with segwit addresses included | taker jobs built, in 0.6.0; maker-side jobs planned (step 5) | jobs planned for 0.7.0, for swaps between two such coins. The v2 swap itself starts on `dev` for such pairs; it is experimental and opt-in (section 8.2) |
| BCH, QTUM, with the same key rule | taker jobs built, in 0.6.0; maker-side jobs planned (step 5) | no v2 swap in 0.7.0 unless time is left; planned after it. The locks are the same UTXO scripts |
| The same families with a hardware wallet or an external signer | do not take part in watcher jobs, on a party's node or on a watcher. A swap with a coin signed by a hardware wallet is refused when the order is placed, and is not started (named exception, section 11.1; built in PR #775, not released yet) | no v2 swap: the same refusal |
| ARRR | planned (step 2). Open point: a pre-signed transaction must not expire | no v2 swap in 0.7.0 (named exception) |
| SLP | planned (step 3). Open point: the token outputs of the spend and who pays its fee | no v2 swap in 0.7.0 (named exception) |
| Siacoin | planned (step 4). It took part before 0.6.0 and was withdrawn, because it had no pre-signed claim | no v2 swap in 0.7.0 (named exception) |
| QRC20 | planned (step 6), refund only. A pre-signed claim is not possible: the secret is in the contract call, which the taker's signature covers. Between KDF Reloaded nodes only | no v2 swap in 0.7.0 (named exception) |
| TRON (TRX, TRC20) | planned (step 6), refund only, if the network's limits leave the pre-signed refund valid long enough. A pre-signed claim is not possible, as on EVM | no v2 swap in 0.7.0 (named exception) |
| EVM, ERC-20 | a pre-signed claim is not possible: the contract takes the receiver from the caller, and the call holds the secret. A pre-signed refund is not workable: it owns one account nonce. Planned (step 7) through the contract's reward form, between KDF Reloaded nodes only | no v2 swap with an EVM coin on either side: every release method of the present v2 contracts accepts only the party it serves as caller and pays only that caller, so no watcher can act. New contracts are planned after 0.7.0 (section 11) |
| Tendermint | no watcher, as at the reference | a v2 swap does not apply |
| Solana | no watcher in 0.7.0 (named exception) | no v2 swap in 0.7.0 (named exception) |
| Lightning | no swap in 0.7.0, so no watcher (named exception) | the same |
| NFT kinds | out of the watcher plans | no v2 swap in 0.7.0: an NFT swap runs on the v2 EVM contracts (named exception) |

A v2 watcher job exists only for a v2 swap that starts, so the v2 column follows the scope of the v2 swap. A swap
that pays no trading fee gets no v1 watcher: its message carries an empty fee field, and admission refuses it. The
reference does the same. A v2 swap that pays no trading fee gets watcher jobs like any other, because the v2
checks read no fee transaction. A v2 swap pays the dex fee of a v1 swap of the same pair, also with KMD on netid
8762, where it paid none before (built in PR #807, `dev` at `1bdbd08ce`). Its funding and its taker payment hold
that fee, as for every other pair, and no check of a watcher changes. A taker whose key is the network's waiver
key still pays no dex fee.

Sources: [plan `v1-watchers-more-families`][p-v1f], Scope, "What every family needs" and decisions X2, X3 and X7;
[plan `v1-taker-watchers`][p-v1t], PR 4 and decision D5; [plan `v2-swap-watchers`][p-v2], sections 1 and 10 and
decisions 23 to 28; [CRD ch.09][ch09], R10a, §9.10B B1 and the third status note of 2026-12-23; [CRD ch.17][ch17],
the status note of 2026-12-26 after §17.2.2; [CRD ch.05][ch05], the status note of 2026-12-30 after R56;
[plan `v2-swap-start-path`][p-v2sp], section 3 item 11; [CRD ch.16][ch16], the status note of 2027-01-01 after
R12B; section 11.1 for the named exceptions.

## 5. The message

### 5.1 Topic, envelope and variants

A watcher message travels on the gossip topic `swpwtchr/<TICKER>`. The v1 taker message uses the topic of the
taker coin. The planned messages are new variants on the existing watcher topics; a v2 swap's own messages stay
on the swap's own topic. The message is encoded with MessagePack. A signed wrapper holds the signer's public key,
the signature and the payload bytes. The payload is a message with variants: a variant index and that variant's
data.

| Variant | Carries | Signed with | Status |
|---|---|---|---|
| index 0: v1 taker message | the 17 positions below | the taker's HTLC key on the taker coin | built |
| new: v1 maker claim message | swap identifier, secret hash, payment identifiers, lock times, the maker's claim of the taker payment | the maker's HTLC key | planned |
| new: v1 maker refund message | the same, with the maker's refund of the maker payment | the maker's HTLC key | planned |
| new: v2 job message | a format version, the swap identifier, the stage, both tickers, the four HTLC keys, both secret hashes, the three lock times, the start time, the transaction identifiers, the amounts, the required confirmations, the start blocks, and each pre-signed transaction | a taker job: the taker's HTLC key on the taker coin; a maker job: the maker's HTLC key on the maker coin | planned for 0.7.0 |

The v1 taker message is a record by position: (1) swap identifier, (2) secret hash, (3) pre-signed claim, (4)
pre-signed refund, (5) swap start time, (6) lock duration, (7) taker-coin ticker, (8) fee identifier, (9)
taker-payment identifier, (10) taker-coin start block, (11) taker-payment confirmations, (12) taker-payment
notarization flag, (13) maker-coin ticker, (14) the maker's HTLC key on the maker coin, (15) maker-payment
identifier, (16) maker-coin start block, (17) the maker's HTLC key on the taker coin. Positions 1 to 16 are the
reference's record. Position 17 is KDF Reloaded's own; without it a watcher uses the key of position 14 on both
coins. The three identifiers are 32 bytes each. The record carries no amount and no lock time; a v1 watcher
computes the taker payment's lock time as the start time plus the lock duration.

The v1 pre-signed transactions each have one input and one output. The output pays the taker's own address on
that coin. The claim is built on the maker coin: its lock time is the maker payment's lock time, its sequence is
final, and its input script holds the signature and the redeem script only. The refund is built on the taker
coin: its lock time is exactly the taker payment's lock time, its sequence is final minus one, and its input
script is complete. The fee of each is fixed when it is built. The pre-signed claim stays final: the rule that
makes a node's own v1 claims replaceable (section 8.3) covers only the claims that the node sends itself.

Sources: [CRD ch.09][ch09], R1, R2, R6a, R6b, §9.10A items 3 and 20, §9.10B B2 and the second status note of
2026-12-23; [CRD ch.51][ch51], the second status note of 2026-12-31 at the end of §51.6M;
[plan `v2-swap-watchers`][p-v2], section 4 ("Where", "Content", "Signer");
[plan `v1-watchers-more-families`][p-v1f], decision X5 and step 5.

### 5.2 How a watcher ties a message to its sender

- **v1 taker message (built).** The wrapper's signature must verify. The signing key must also have signed every
  input of the fee transaction and of the taker payment, and it is the refunding side of the taker payment's
  script. Under an HD wallet that key is the key of the coin's activated address.
- **v2 job message (planned).** The signer's HTLC key is part of the script of the output the job follows: the
  funding script for a taker job, the maker payment's script for a maker job. The watcher rebuilds the script
  from the message and checks that the output on the chain pays it. No check of who signed a transaction's inputs
  is needed, so the v1 limit for HD wallets does not apply.
- **v1 maker messages (planned).** They are signed with the maker's HTLC key. Their checks are written with
  step 5.

Sources: [CRD ch.09][ch09], R10b, §9.10A items 1 and 6; [plan `v2-swap-watchers`][p-v2], section 4 ("Signer");
[plan `v1-watchers-more-families`][p-v1f], step 5.

### 5.3 Admission and limits

Admission decides whether a message starts a job. A job counts against the limits only once something on the
chain ties it to its sender: a paid trading fee in v1, locked coins in v2.

**v1 taker message (built).** A message is refused unless all of these hold, checked in this order:

1. the fee field is 32 bytes;
2. in a release build, the lock duration is 7,800, 31,200 or 78,000 seconds;
3. the swap start time is not more than 10 minutes ahead of the node's clock;
4. the swap is not one of the node's own;
5. both coins are activated and take part in watching;
6. no coin of the pair is read through a daemon without a transaction index;
7. the limits below are not reached;
8. no job exists for the same fee identifier, signing key and taker-payment identifier.

Admission does not look at the taker payment: a message sent before the payment is on the chain starts a job,
and the payment check looks for the payment later. The job counts once its fee check has passed.

| Limit (v1, built) | Value |
|---|---|
| Jobs per signing key, counted after the fee check | 64 |
| Jobs in total, counted after the fee check | 512 |
| Fee checks running at once | 64 |
| Messages waiting for a fee check | 256; further messages are dropped |

**v2 job message (planned).** A job counts against the watcher's limits only after its output is found on the
chain. The limits of v1 apply to each verified job. Each job of a swap is admitted and counted on its own, so one
swap takes up to three places. A job is keyed by the funding identifier, the signer's key and the kind of job.
The output, as read from the chain, must be worth at least what the watcher's own node asks of that coin to
start a swap; it is the same rule, with the node's own settings. Every field of the message has a length
bound, and so has the whole message; a message over a bound is dropped when it is decoded. A message whose
output is not on the chain yet, or whose coin has no fee reading yet, waits in a waiting room with bounds: at
most 256 messages, one per key, each for at most 10 minutes.

Sources: [CRD ch.09][ch09], §9.10B B6 and B7 and the status notes of 2026-12-22 and 2026-12-23;
[plan `v1-taker-watchers`][p-v1t], decision D6 and PR 2; [plan `v2-swap-watchers`][p-v2], section 4
("Admission"), section 11 and decision 6.

## 6. What a watcher checks before it acts

Every check is a read of the chain or of the message and costs the watcher nothing.

| | v1 taker job (built) | v2 jobs (planned) |
|---|---|---|
| The sender's stake | the fee transaction: every input signed by the signing key, not confirmed before the taker-coin start block, a lock time not older than the lock duration, and its fee output pays the coin's fee address | the funding output: script and amount |
| The taker payment | every input signed by the signing key; output 0 pays the swap script built from the taker payment's lock time, the secret hash and both keys; the pre-signed refund carries that script; confirmations as the message asks, at most one | it spends the funding as the two parties agreed, and its output pays the taker-payment script. Its amount: section 4.3, "The amounts of the three outputs" |
| The maker payment | fetched by its identifier when the watcher waits for the taker's own claim; from the refund deadline on, before a refund after a seen maker's claim, a look that it is not claimed, or is refunded | script and amount |
| The pre-signed transactions | the script carried by the refund, as above | each spends the expected output, its lock time and sequence fit its use, and its signature verifies against the signer's key. Where it pays is the signer's choice |
| A spend that is found | a claim or a refund, by the branch its script took (section 4.1; built) | the same, for the three v2 scripts (section 4.3; the coin read is built) |
| The secret | the 32-byte item of the maker's claim whose hash matches the swap's hash, at any place of the input | the 32-byte item whose hash matches, in any input of the spend |
| Before a refund | an answer that the output is not spent, and the coin's own check that the lock time has passed on the chain | the output is unspent at its lock time plus the refund margin, by clear looks of the same round (section 7.6) |

The v1 checks include no amount, because the v1 message carries none.

Sources: [CRD ch.09][ch09], R10b, §9.10A items 1, 5 and 21, §9.10B B3 and the status note of 2026-12-27;
[CRD ch.51][ch51], the status note of 2026-12-30 at the end of §51.6E; [CRD ch.15][ch15], the status note of
2026-12-30 at the end of §15.5; [plan `v1-taker-watchers`][p-v1t], PR 1 and "Already in place";
[plan `v2-swap-watchers`][p-v2], sections 5 and 6.

## 7. Time rules

The rules of sections 7.1 to 7.8 are the same for v1 and v2 watchers. They are built for the v1 taker job and planned
for the v1 maker-side jobs and for the v2 jobs. Two parts of section 7.6 are built for the v1 taker job too: the end
of the shorter pause at the maker payment's lock time and the back-off of long waits. The rule for an unclear look
from the refund deadline on is planned for it. Section 7.9 adds what is particular to the built v1 taker job. A v1/v2
split is marked where the two differ.

### 7.1 Lock times

Each payment's script carries a lock time. From that time on, the payment's sender can refund it by lock time.
The lock times follow from the swap's start time and its lock duration. A v1 watcher in a release build admits
lock durations of 7,800, 31,200 or 78,000 seconds.

| Output | v1 | v2 |
|---|---|---|
| Taker payment | start + 1 × lock duration | start + 1 × lock duration |
| Maker payment | start + 2 × lock duration | start + 2 × lock duration |
| Taker funding | none | start + 3 × lock duration |

A deadline uses the real lock time, not this arithmetic. In v1 the watcher reads it, when the job starts and
again when it resumes, from the script of the maker payment that the pre-signed claim spends. It accepts a lock
time from the taker payment's lock time up to the swap start plus twice the lock duration plus 10 minutes. A job
whose lock time lies outside that range, or cannot be read, ends at once with the error outcome. In v2 the
message gives the lock time and the script confirms it.

Sources: [plan `v2-swap-watchers`][p-v2], sections 2 and 4 ("Deadlines"); [plan `v1-watchers-more-families`][p-v1f],
"Time limits (all steps)" and the progress note of 2026-12-28; [CRD ch.51][ch51], R24; [CRD ch.09][ch09], §9.10A
items 1 and 16 and the §9.10B status note of 2026-12-27 ("each watcher job keeps two deadlines").

### 7.2 Two margins

- **The refund margin** is a setting of the watcher: (`refund_start_factor` − 1) × the lock duration, and at
  least 0. By default it is half a lock duration. A watcher sends a refund by lock time at that lock time plus
  the refund margin, so that the party has time to refund itself first.
- **The coin's margin** belongs to a coin: 3 × the coin's average block time, and at least 60 seconds. Where the
  coin's entry in the coins file gives no average block time, it is 600 seconds. It leaves three average blocks
  before a lock time. It is not the refund margin of the settings.

Sources: [plan `v2-swap-watchers`][p-v2], section 4 ("Settings", "Deadlines") and the notes of 2026-12-28 under
decisions 5 and 12; [plan `v1-watchers-more-families`][p-v1f], "Time limits (all steps)".

### 7.3 Deadlines

A deadline is a time by which a transaction must be sent so that a party does not lose coins. It comes from the
protocol: it is the real lock time after which the other party can take the coins, minus the coin's margin.

| Deadline | Formula | Which transaction |
|---|---|---|
| Claim deadline | the maker payment's lock time − the maker coin's margin | the taker's claim of the maker payment |
| Refund deadline | the claim deadline − the taker coin's margin | the watcher's refund of the taker payment |

The refund deadline lies before the claim deadline because the maker's claim can still win against the refund.
The taker's claim of the maker payment then has the taker coin's margin left before its own deadline.

No other transaction of a taker job or of a v2 job has a deadline. The refunds by lock time of the maker payment
and of the funding, and the return to the maker's refund, come after the maker payment's lock time and protect
nothing of this kind. Two more v1 rules are tied to a deadline: a maker's claim message (step 5) is published by
the taker payment's lock time minus the taker coin's margin, and a TRON job (step 6) is admitted only if its
pre-signed refund stays valid until the refund deadline plus the TRON coin's margin.

Sources: [plan `v2-swap-watchers`][p-v2], section 4 ("Deadlines") and decision 8;
[plan `v1-watchers-more-families`][p-v1f], "Time limits (all steps)".

### 7.4 Waits and the spread

A wait is the watcher's own choice: how long it leaves a party to act alone, its intervals and pauses, and the
job's end.

Watchers that hold the same job should not all act in the same moment. When a watcher admits a job, it draws one
random factor between 0 and 0.10, the spread, and keeps it with the stored job, so it is the same after a
restart. Every wait of the job becomes longer by that factor and never shorter. A wait is counted from where it
begins, so its end is: begin + length × (1 + spread).

| Wait | Counted from | Length before the spread | Default | Bound |
|---|---|---|---|---|
| The taker's own chance: the watcher leaves the taker's claim of the maker payment to the taker | the swap start | `wait_maker_payment_spend_factor` × the lock duration | 1.0 × the lock duration, which is the taker payment's lock time | the claim deadline |
| The refund of the taker payment | the taker payment's lock time | the refund margin | 0.5 × the lock duration | the refund deadline |
| The refund of the maker payment (v2 maker job; v1 maker job) | the maker payment's lock time | the refund margin | 0.5 × the lock duration | none: the spread in full |
| The refund of the funding (v2) | the funding lock time | the refund margin | 0.5 × the lock duration | none: the spread in full |
| The return to the maker's refund (v2) | the first sight of the refund-branch spend with the required confirmations | the refund margin | 0.5 × the lock duration | none: the spread in full |
| The end of the taker-payment check (v1) | the swap start | 4/5 × the lock duration | fixed, not a setting | none stated |
| Looks and resends | the look before | `search_interval` | 300 s | section 7.6 |

A maker's claim that the watcher first sees after the taker's own chance has ended is answered without a further
wait, under the rule of section 7.7. The end of a job (section 7.8) gets no spread.

Sources: [plan `v2-swap-watchers`][p-v2], section 4 ("Settings", "Spread") and decisions 7 and 9;
[plan `v1-watchers-more-families`][p-v1f], "Time limits (all steps)".

### 7.5 A deadline wins

- A deadline wins over the spread and over the settings. A time that the spread or a setting puts past a deadline
  is cut to the deadline.
- When a watcher admits a job with a setting that is cut this way, it logs a warning.
- A deadline that has already passed when the watcher gets to it means: act at once.
- The spread never moves a deadline.

Sources: [plan `v2-swap-watchers`][p-v2], section 4 ("Deadlines") and decisions 7 and 8;
[plan `v1-watchers-more-families`][p-v1f], "Time limits (all steps)".

### 7.6 Looks: in every wait, and near the deadlines

**No wait stops the looks.** In each round of every wait the watcher first looks at every output it follows in
that wait and acts on what it finds; only then does it send anything. This holds also while a refund is due and
the chain does not accept it yet. In the v1 taker job that wait follows the taker payment.

- The coin's own answer never makes a pause longer: where it names a longer wait, the pause is still
  `search_interval` with the spread. The only longer pauses are those of a wait that backs off (below).
- A refund is sent only in a round whose looks gave clear answers. The first round of a wait may use the clear
  answer of the round that led to it. A look that fails or stays unclear holds the refund for that round. It is
  never taken as "not spent" or as "no claim seen".
- No wait is open-ended. Each ends at the job's end at the latest (section 7.8). A chain that stands still, or a
  backend that gives no clear answer, keeps a job waiting until then and no longer.

**Long waits back off.** This part is built for the v1 taker job and planned for the other jobs (section 12). The
shorter pause near the deadlines (below) ends at the maker payment's lock time, in every wait. From then on no
deadline is ahead, and each further round that changes nothing doubles the pause, from `search_interval` with the
spread up to one hour with the spread, as the reads of the secret do. A round that finds a change goes back to the
interval. Two conditions keep a wait from backing off too early:

- a wait backs off only while no spend of either payment, or of the v2 funding, is seen that is not yet final.
  While such a spend is seen, a look can still win or lose something, and the pause stays `search_interval`
  with the spread;
- a held v2 refund of the funding or of the maker payment backs off only once it has been held for as long as
  the refund margin. A refund is held while it is due and the chain does not accept it yet, or while a look
  stays unclear.

The v1 taker job holds no such refund. The second condition concerns the v2 jobs; for the refund of the maker payment
by a v1 maker-side job it is decided with step 5 of [plan `v1-watchers-more-families`][p-v1f]. Section 7.9 adds what
is particular to the v1 taker job.

**An unclear look from the refund deadline on.** This part is planned, for the v1 taker job as well
(section 12). Before the refund deadline an unclear look holds a refund, as above. From the refund deadline on,
an unclear look at the taker payment no longer holds the watcher's refund of the taker payment:

- a refund that the chain cannot take is refused and costs nothing, while a refund that is never sent can cost
  the taker its payment, and a watcher has no operator who could repair its backend in time;
- the condition on the maker payment stays, and here it does not depend on whether a maker's claim was seen:
  each refund sent on an unclear look at the taker payment needs, in the same round, a clear look that found
  the maker payment not claimed, or refunded (section 7.7);
- for that look the answer of one host is taken when the other is silent. That is a deliberate exception to
  the agreement of two hosts that the looks of a swap otherwise need, for this one look;
- between two attempts the watcher changes the pair of hosts it asks, and leaves out a host that disagreed or
  was silent in the attempt before;
- the v2 refunds of the funding and of the maker payment have no deadline and keep the hold.

The operator of a watcher does best with the coin's own daemon or with `swap_evidence_node`, or at least with
three hosts of different operators in the coin's node list. Until this part is built, an unclear look at the
taker payment holds a v1 taker job's refund at every time.

**Near the deadlines.** A coin's margin can be shorter than one `search_interval`, so one failed read at a
deadline could push the next try past the lock time. Therefore:

- the watcher looks exactly at the refund deadline and exactly at the claim deadline, whatever its interval;
- from the refund deadline until the maker payment's lock time, the pause between two looks is
  `min(search_interval with the spread, the smaller of the two coins' margins / 3)`, and at least 1 second. With
  two margins of 180 s and the default interval that is 60 s;
- this holds for every wait that follows the taker payment, before and after a claim or refund is seen, and for
  the wait in which a refund of the taker payment is due and not yet accepted;
- the deadlines do not move;
- the watcher logs a warning when it admits a job whose refund deadline is at or before the taker payment's lock
  time. Only the short lock durations of a test lab reach that.

Sources: [plan `v2-swap-watchers`][p-v2], section 4 ("Looks around the deadlines", "Every wait looks", "Every
wait has an end", "Long waits back off", "An unclear look from the refund deadline on") and decisions 12 and
15 to 18;
[plan `v1-watchers-more-families`][p-v1f], "Time limits (all steps)".

### 7.7 A claim that races a refund

When the maker has claimed the taker payment, the watcher may claim the maker payment for the taker. From the
taker payment's lock time on, the refund branch of that payment is open too, so a maker's claim that is not final
can still lose to a refund. The rule has two parts, and both are the same for v1 and v2.

**The claim of the maker payment.**

| When | What the watcher does |
|---|---|
| Before the taker payment's lock time (the swap start plus the lock duration), once the taker's own chance has ended | it claims the maker payment at once on the maker's claim of the taker payment |
| From the taker payment's lock time on | it waits until the maker's claim is final, whether a refund of the taker payment is seen or not, and never past the claim deadline |
| From the claim deadline on | it claims the maker payment at once while the maker's claim is still seen |

While it waits, the watcher sends the maker's claim again, which helps that claim confirm. With the default
factor of 1.0 the taker's own chance ends at the taker payment's lock time or later, so the first row needs a
`wait_maker_payment_spend_factor` below 1.0.

**The refund of the taker payment, while the maker's claim is seen and not final.**

| When | What the watcher does |
|---|---|
| Until the refund deadline | it holds its refund back and sends the maker's claim again |
| From the refund deadline on | it may send its refund, each time only after a look that found the maker payment not claimed, or found it refunded |

A refund is held back, and not given up, because a maker's claim that never becomes final must not block the
taker's refund for good: the claim of the maker payment has a fixed fee and can miss the maker payment's lock
time, and the taker would then have neither payment.

What this means for the two parties:

- The taker never ends with neither payment because of a watcher's rule.
- With watchers that follow these rules, the taker can end with both payments in one case only: the maker's
  claim is still not final at the refund deadline, the refund is mined, and the claim of the maker payment sent
  at the claim deadline is mined too.
- With such watchers a maker has from its own broadcast until the refund deadline to get its claim of the taker
  payment mined. With the defaults that deadline is close to the maker payment's lock time (section 7.10). The
  maker's own node works for the same end while it runs (section 8.3).
- A maker should not count on that time. The pre-signed refund is public (section 2), and from the taker
  payment's lock time on the chain accepts it from anyone. A maker's claim should be mined before that lock
  time, as without watchers. In the same way a taker's claim of the maker payment should be mined before the
  maker payment's lock time.

This rule concerns the taker's refund of the taker payment only. In v2 the maker's refund of the maker payment
keeps its own rule and its one return (section 4.3).

Sources: [plan `v2-swap-watchers`][p-v2], section 6 and decisions 9, 13 and 14;
[plan `v1-watchers-more-families`][p-v1f], "Time limits (all steps)", decision X8 and the progress note of
2026-12-27; [CRD ch.09][ch09], §9.10B status notes of 2026-12-26 ("after a refund") and 2026-12-27.

### 7.8 When a job ends

| Job | Ends |
|---|---|
| v1 taker job | when it is settled, or 30 days after the maker payment's lock time, which is the last lock time of a v1 swap. A job that reaches the limit unsettled ends with the error outcome |
| v1 maker job (planned) | when it is settled, or 30 days after the last lock time |
| v2 job (planned) | when every output it follows has a final spend, or 30 days after the last lock time in its message |

"Settled" for a v1 taker job means a final spend of the taker payment and, after a claim, the final claim of the
maker payment. The earlier of the two ends counts in every row. The end gets no spread. The released versions
0.6.0-beta.1 to 0.6.2-beta.1 end a v1 taker job 30 days after the taker payment's lock time; a job stored by
such a version gets the new end when it resumes.

Sources: [CRD ch.09][ch09], §9.10B B9 and the status note of 2026-12-27 ("each watcher job keeps two deadlines");
[plan `v2-swap-watchers`][p-v2], section 6 and decision 11; [plan `v1-watchers-more-families`][p-v1f], "Time
limits (all steps)" and the progress note of 2026-12-28.

### 7.9 The v1 taker job as built

The v1 taker jobs on `dev` follow sections 7.1 to 7.8 since PR #757, and the back-off of section 7.6 since PR #772.
These changes are not in a release yet. Six details are particular to these jobs:

- **Rounds by phase.** In every wait that follows the taker payment after a claim or a refund, a round works by
  the phase it falls into: before the refund deadline, from the refund deadline on, or from the claim deadline on
  (section 7.7). A round sends the maker's claim again or a refund, never both. A wait that begins in a later
  phase applies that phase from its first round.
- **The back-off** (section 7.6). A round that finds a change, or that sees a spend of either payment that is not
  final yet, pauses `search_interval` with the spread and starts the doubling again; a round with no clear answer is
  no change. A job that enters a new wait starts a new run. The coin's own answer that a refund can go in some
  seconds only shortens a pause. A long pause is slept in steps of at most `search_interval`, so that a stop takes
  effect within one `search_interval`. Before the maker payment's lock time, the read of the secret of the maker's
  claim and the wait for a claim of the maker payment to be final keep the shorter pause from the refund deadline on
  and a look at each deadline still ahead.
- **The look before a refund** (section 7.7) has four answers. The maker payment is not spent, or is refunded:
  the refund may go. It is claimed: the job goes on to wait for that claim to be final. No clear answer: the
  refund is held for that round. The maker coin refuses the look: the job ends with the error outcome.
- **The other pauses.** The spread also stretches the poll of the taker-payment check, the wait for the taker
  payment to appear, and the pauses between two fee checks, after a failed check that the payment can be
  refunded, and between two reads of the secret. A pause in a wait that follows the taker payment, and a pause
  between two reads of the secret, never runs past the bound it waits for.
- **Jobs stored by an earlier version** resume with a spread of 0 and with the job end of section 7.8.
- **A maker's claim that changes (PR #809).** A maker's node may replace its pending claim of the taker payment by
  one with a higher fee (section 8.3), so the claim that spends the taker payment can change its identifier before
  it is mined. Every wait of the job works with the current claim. In the wait that follows the taker payment,
  each round takes the claim that its search finds. In the wait for the taker's own claim, in the read of the
  secret and in the wait for a claim of the maker payment to be final, a round that needs the finality of the
  maker's claim, while that claim is not known final, searches the taker payment once. A claim found there is the
  current claim: its finality is asked, and it takes the place of the claim held so far in that wait and in the
  waits that follow, so the watcher also sends the current claim again and passes it on. Any other answer (the
  taker payment not spent, a refund of it, an answer that is not clear, or a failed search) leaves the claim not
  known final for that round, and the claim held so far stays. A claim that answered final is kept and not asked
  again, and a claim that is not replaced reads as before. The read of the secret keeps reading the claim it was
  given, because the secret is the same in every variant of the claim. The cost is at most one search of the taker
  payment per round of these three waits. A search that keeps failing, or keeps finding no claim, leaves the claim
  not known final; the wait for a claim of the maker payment to be final then runs to the job's end
  (section 7.8), unless a final refund of the maker payment takes the job to the wait that follows the taker
  payment.

A deadline says by when an action starts at the latest. It never stops an action that is still possible after it,
such as a refund of the taker payment after the maker payment was refunded, or a resend of a transaction already
sent.

Sources: [CRD ch.09][ch09], §9.10B B8 and the status notes of 2026-12-26 ("the maker's claim is sent again" and
"after a refund"), 2026-12-27 (both), 2026-12-30 and 2027-01-01 ("the finality of the maker's claim is read from the
current spend of the taker payment"); [plan `v1-watchers-more-families`][p-v1f], the progress notes of 2026-12-26,
2026-12-27, 2026-12-28 and 2027-01-01.

### 7.10 A worked timeline

Assumptions: all settings at their defaults; a lock duration of 7,800 s; the swap starts at t = 0; the scripts
carry exactly the lock times of section 7.1; the taker coin has an average block time of 60 s and the maker coin
of 150 s. Times are seconds after the swap start.

- Refund margin: (1.5 − 1) × 7,800 = 3,900 s.
- Taker coin's margin: 3 × 60 = 180 s. Maker coin's margin: 3 × 150 = 450 s.
- Lock times: taker payment 7,800; maker payment 15,600; taker funding (v2) 23,400.
- Claim deadline: 15,600 − 450 = 15,150. Refund deadline: 15,150 − 180 = 14,970.

| Event | Formula | Spread 0 | Spread 0.05 | Spread 0.10 |
|---|---|---|---|---|
| The taker-payment check ends (v1) | 6,240 × (1 + spread) | 6,240 (1 h 44 min) | 6,552 | 6,864 |
| The taker's own chance ends | 7,800 × (1 + spread) | 7,800 (2 h 10 min) | 8,190 | 8,580 |
| The refund of the taker payment starts | 7,800 + 3,900 × (1 + spread) | 11,700 (3 h 15 min) | 11,895 | 12,090 |
| Refund deadline | fixed | 14,970 (4 h 9 min 30 s) | 14,970 | 14,970 |
| Claim deadline | fixed | 15,150 (4 h 12 min 30 s) | 15,150 | 15,150 |
| The maker payment's lock time | fixed | 15,600 (4 h 20 min) | 15,600 | 15,600 |
| The refund of the maker payment starts | 15,600 + 3,900 × (1 + spread) | 19,500 (5 h 25 min) | 19,695 | 19,890 |
| The refund of the funding starts (v2) | 23,400 + 3,900 × (1 + spread) | 27,300 (7 h 35 min) | 27,495 | 27,690 |
| The pause between two looks, before the refund deadline | 300 × (1 + spread) | 300 | 315 | 330 |

Reading the table:

- The refund of the taker payment starts between 1.5 and 1.55 lock durations after the swap start, about 48
  minutes before the refund deadline at the largest spread (14,970 − 12,090 = 2,880 s). By default the deadlines
  cut nothing.
- From 14,970 on, the pause between two looks is min(300 × (1 + spread), min(180, 450) / 3) = 60 s, and the
  watcher looks exactly at 14,970 and at 15,150.
- A setting that is cut: with `refund_start_factor` 2.0 the refund margin is 7,800 s, and the refund of the taker
  payment would start at 15,600 or later. That is past the refund deadline, so it starts at 14,970, and the
  watcher logs a warning when it admits the job.
- A claim that races a refund (section 7.7): the watcher first sees the maker's claim of the taker payment at
  9,000, not final. That is after the taker payment's lock time and after the taker's own chance, so the watcher
  waits for the claim to be final and sends it again meanwhile. If the claim is final at 9,600, the watcher
  claims the maker payment then. If it is still not final at 15,150 and still seen, the watcher claims then.
- A refund that the chain does not accept yet (section 7.6): with a spread of 0 the refund of the taker payment
  is due at 11,700, and the chain answers "not yet". The watcher looks again every 300 s, from 14,970 every
  60 s, and exactly at 14,970 and at 15,150. A maker's claim that appears meanwhile is found in the next round.
  From the first round at or after 15,600 on, rounds that change nothing double the pause while no spend is seen
  that is not final: 300, 600, 1,200, 2,400, then 3,600 s. A v1 taker job does so since PR #772.
- The job's end: 30 days are 2,592,000 s. A v1 taker job ends at the latest at 15,600 + 2,592,000 = 2,607,600.
  A v2 job ends at the latest at 23,400 + 2,592,000 = 2,615,400.

Sources: the rules of sections 7.1 to 7.9; the numbers are this document's own arithmetic.

## 8. What the party's own node does

### 8.1 v1 taker (built)

- **Builds and signs.** With `use_watchers` on and both coins taking part, the taker builds the pre-signed claim
  on the maker coin and the pre-signed refund on the taker coin. A build that fails is tried again at the next
  publication. A swap whose builds all fail has no watchers.
- **Stores.** The swap record gets the event `WatcherMessageSent` right after `TakerPaymentSent`, with both
  transactions. A swap that resumes reuses them and does not build them again.
- **Publishes.** Once after the signed taker payment is saved and before it is broadcast, once right after the
  broadcast returns, then every 600 seconds while the taker waits for the spend of its payment, and at once when
  a swap resumes in that wait. Publication ends when that wait ends.
- **When it comes back.** The taker claims and refunds for itself when it is online; the watcher stays a
  fallback. At start-up, and also while the swap runs, it looks for a claim of the maker payment or a refund of its
  own payment that pays its address, and records it as `MakerPaymentSpentByWatcher` or
  `TakerPaymentRefundedByWatcher`. Such a transaction counts whoever sent it. Where a found transaction does not
  fit, the swap logs a warning and resumes as recorded.
- **Its own claim is another transaction.** The claim that the taker's node sends itself is built anew and is not
  the pre-signed one. Since PR #797 it is replaceable on the coins that section 8.3 names, and its fee is raised
  while it waits. The pre-signed claim stays final, at its one fee. Both spend the maker payment and pay the taker's
  own address, so whichever is mined gives the taker its coins.

Sources: [CRD ch.09][ch09], §9.10A item 7, §9.10B B10 and B11 and the status note of 2026-12-24;
[plan `v1-taker-watchers`][p-v1t], PR 3 and decisions D1, D2 and D9; [CRD ch.51][ch51], the second status note of
2026-12-31 at the end of §51.6M.

### 8.2 v2 taker and maker (planned for 0.7.0)

**What is built of the v2 swap itself.** The watcher side of a v2 party is planned; the swap it attaches to runs
on `dev`, not in a release yet:

- **The start.** With `use_trading_proto_v2` set, a pair of two standard UTXO coins starts a v2 swap, and only
  when both sides are KDF Reloaded nodes that declare the capability key `swap_v2_1` for both coins. Every other
  match runs a v1 swap (PR #748, PR #758).
- **Saved before broadcast.** The taker funding and the maker payment are signed once and saved in the swap's own
  file `SWAPS/V2_SIGNED/<uuid>.json` before their broadcast; a step that runs again sends the saved transaction
  (PR #773). This file holds the two transactions that create outputs. It is not the store of pre-signed claims
  and refunds of section 9.2, which is planned.
- **Seen first.** The maker checks that the funding is seen on the network before it pays, and the taker checks
  the maker payment the same way before it converts its funding (PR #781).
- **Repeats.** The taker repeats its funding information and its claim data every 30 seconds for the first 180
  seconds, then every 600 seconds (PR #802). These are messages of the swap. The publication of a watcher job
  keeps the plan's rule below.
- **The taker pays the conversion.** The funding holds a premium that is the conversion's fee, the taker payment
  is exactly the volume plus the dex fee, and the maker pays only within 150 seconds after the funding information
  arrived (PR #811; section 4.3).
- **A send the node already has counts as sent.** A claim, a refund or the conversion that a node answers with
  "already known", or that is found on the node after another error, counts as sent (PR #745). The planned rule
  "The same transaction" below needed this change first.

**What is planned for the watcher side:**

- **Builds once.** The taker builds three transactions (the funding refund, the claim of the maker payment, the
  refund of the taker payment). The maker builds two (its two refunds). Each is signed at one fee.
- **Order.** Sign, store, publish, and only then broadcast the transaction that creates the output. A job whose
  stored row could not be written is not published, and the swap goes on without a watcher for it.
- **When.** The taker publishes the funding job when the funding is signed and the payment job when the
  conversion is signed. The maker publishes its job when its payment is signed. Each is published before the
  broadcast, again right after it, then on the repeat interval of v1, and at once when a swap resumes.
- **The same transaction.** When the party claims or refunds itself, it sends the stored transaction first. A
  watcher's broadcast and the party's own are then the same transaction, so a race between them has no loser. An
  answer that the transaction is already known or already mined counts as sent.
- **When it comes back.** The taker's own chance (section 7.4) leaves the taker time to act alone. If the stored
  transaction's fee has become too low, the party's own node can still build a new one; a watcher cannot.
- **The swap record.** It gets no watcher event, no new state and no new abort reason. No swap message, swap
  transaction or stored swap event changes.

Sources: [plan `v2-swap-watchers`][p-v2], Context, sections 6 ("Publication"), 7 and 11 and decision 3;
[plan `v2-swap-start-path`][p-v2sp], section 3 items 8, 10 and 12 and steps 1 and 3; [CRD ch.52][ch52], the status
notes of 2026-12-28 after R44, of 2026-12-30 after R20 and after R44, of 2026-12-31 after R52 and of 2027-01-01
after R17.

### 8.3 How a party's own node cares for its claim (built)

A watcher works next to a party's own node. While that node runs, it does the following for the claim it sent
itself. None of it is a watcher's rule, and none of it is in a release yet.

- **Until the chain decides (v1: PR #782; v2: PR #794).** A node no longer gives up its claim about an hour after
  a lock time. The care ends when the claim is confirmed, when the other party's refund of the claimed payment is
  confirmed, 30 days after the swap's last lock time, or for a v1 maker when its resends of a mined and failed
  claim are used up. The 30 days are the limit of a watcher job too (section 7.8).
- **A maker whose claim is lost to the taker's refund** refunds its own payment, in v1 and in v2. For a maker
  that is offline, the planned v2 maker refund job covers the same case by its one return (section 4.3).
- **Sending again.** While its claim is not confirmed, a v1 maker sends the same claim again every 600 seconds;
  a v2 party looks at the claimed payment every 600 seconds and sends its claim's bytes again. A watcher's resend
  of the maker's claim (sections 4.1 and 4.3) does the same for a maker that is offline.
- **A replaceable claim with a rising fee (v1, PR #797).** Every v1 claim that a node sends itself on a standard
  UTXO coin or on QTUM is replaceable. While it is pending, its fee is raised out of the claimed amount, at most
  10 % of the claimed value, and only after a new block. KMD and coins of the BCH protocol type keep a final claim
  with no raise; shielded coins, SLP tokens and QRC20 tokens are not changed. A daemon that takes no replacements
  ends the raises of that claim (PR #793). The setting `claim_replaceable` is gone.
- **What this means for a watcher.** The maker's claim of the taker payment can change its identifier before it
  is mined. A watcher reads a spend by its branch and its secret, not by an identifier (section 4.1), so a
  replaced claim gives it the same secret. A v1 taker job works with the current claim in every wait: it is the
  claim sent again and the claim whose finality is asked (section 7.9).
  The claim that a taker prepares for a watcher stays final (section 5.1).

Sources: [plan `claim-care-by-chain-time`][p-cc], steps A1 and A2; [plan
`legacy-claim-finality-and-fee-raise`][p-lcf], the decisions of 2026-12-31; [CRD ch.51][ch51] §51.6M, the status
notes of 2026-12-30 (step A1) and 2026-12-31 (both); [CRD ch.52][ch52], the status note of 2026-12-31 after R19.

## 9. Restarts and storage

### 9.1 The watcher's stored jobs (built for v1, native builds)

| Item | Value |
|---|---|
| File | `RELOADED_WATCHER_JOBS.db`, a SQLite file of KDF Reloaded's own, in the wallet's database directory next to `MM2.db` |
| Table | `reloaded_watcher_jobs` |
| Layout version | 2, kept in SQLite's `user_version`. A file with layout 1 is brought to layout 2 when the watcher opens it. A file with a newer layout is refused and left untouched, so a version that knows only layout 1 does not resume the jobs of a layout 2 file |
| Key of a row | fee identifier, signing key and taker-payment identifier |
| A row holds | the swap identifier, both tickers, the message with its pre-signed transactions, the furthest check the job passed (the fee check or the payment check), the job's spread (section 7.4), the job's end and, once known, when the job ended, its outcome and the identifier of the watcher's own claim or refund |
| A row never holds | a secret. A watcher has no private key of a party to store |

- A job is stored once its fee check has passed. A job that fails before leaves no row.
- A node that is not a watcher never creates the file. If the file cannot be opened, the node still starts and
  keeps its jobs in memory only. The browser build always keeps jobs in memory only.
- **After a restart** each stored job resumes once both of its coins are activated. It resumes after the
  furthest check it passed; that check is not run again. Its time limits do not start again: its waits keep
  their beginnings and the stored spread, and its deadlines are read again from the pre-signed claim and the
  coins' entries. The later steps find their answers again from the chain. A resumed job counts toward the
  limits but is not refused by them, and the transaction-index condition applies at every resume. A job that ends
  because the node stops does not store an end, so it resumes. A row that cannot be read is ended with the error
  outcome.
- **Deletion.** A row is deleted 7 days after its job ended. Until then the same message starts no new job.
- **Listing.** The method `watcher::jobs` (mmrpc 2.0, native builds) lists the stored jobs one page at a time. It
  shows no message, no transaction bytes and no key. It opens the file read-only and never creates it.

Planned: the row also keeps a protocol field, and v2 jobs are kept in the same table and listed by the same
method.

Sources: [CRD ch.09][ch09], §9.10B B12, the two status notes of 2026-12-24 and the status note of 2026-12-27
("each watcher job keeps two deadlines"); [CRD ch.44][ch44], R44.9.5 and its status update of 2026-12-24;
[plan `v1-taker-watchers`][p-v1t], PR 5 and PR 6; [plan `v2-swap-watchers`][p-v2], sections 4 and 8.

### 9.2 The party-side store of pre-signed transactions (planned for v2)

A v2 party keeps its pre-signed transactions in a store of its own, apart from the swap record.

- **Where.** On a native build: a table in a SQLite file of KDF Reloaded's own in the wallet's database
  directory, next to `MM2.db` and apart from the watcher's job file. In the browser build: a database of its own,
  so the swap database and its version stay as they are.
- **A row** is keyed by the swap identifier and the job. It holds the output that the transaction spends and the
  signed transaction. It holds nothing that the party does not publish, and never a secret.
- **After a restart** a resumed swap reads its rows. A row whose output is the one named in the swap record is
  published again at once. Its transaction is the stored one, byte for byte: it is never built or signed again,
  so its fee stays the one fixed at signing. A row for any other output is deleted and never published. A swap
  without rows publishes nothing and claims or refunds as a v2 swap does today.
- **Deletion.** The rows of a swap are deleted 7 days after the swap ends.

In v1 the taker's pre-signed transactions are in the swap record itself (section 8.1). A v1 record without them
resumes and publishes nothing.

The built file `SWAPS/V2_SIGNED/<uuid>.json` (section 8.2) is a different thing: it keeps the signed funding and
the signed maker payment of a swap until they are broadcast, and holds no pre-signed claim or refund.

Sources: [plan `v2-swap-watchers`][p-v2], sections 7 and 8; [CRD ch.44][ch44], R44.9.5; [CRD ch.51][ch51],
§51.6H; [CRD ch.09][ch09], §9.10B B11.

## 10. Compatibility

- **Nothing a swap peer validates changes.** The transactions are the ones the swap already defines. The watcher
  work changes no swap message and no swap transaction. The one exception is planned: v1 jobs on EVM need the
  reward form of the payment, which two KDF Reloaded nodes use only when both agreed to it before the swap.
- **v1 taker jobs work in both directions with the reference.** A reference watcher can finish the swap of a KDF
  Reloaded taker, and the other way round, for the UTXO-standard, BCH and QTUM families. A reference watcher
  listens only for coins that were activated with the `enable` method, keeps no job over a restart and has no job
  limits.
- **How a spend is read differs between versions.** The released versions 0.6.0-beta.1 to 0.6.2-beta.1 decide
  whether a spend is a claim or a refund, and find the secret, at one fixed place of the spending input. `dev`
  reads both as the script does (section 4.1). Every node that runs as a watcher, or whose swaps use watchers,
  should run a version with this change before watchers are switched on; the changelog carries the same note.
- **Position 17.** A reference watcher ignores positions after the 16th. When a maker under an HD wallet holds
  different HTLC keys on its two coins, only KDF Reloaded watchers can finish that swap. The taker's node logs
  one line about it.
- **A variant an older watcher does not know.** The reference's watcher message has only variant 0, and no other
  index is defined or reserved there, so a new variant collides with nothing. A reference watcher and a KDF
  Reloaded 0.6.0 watcher cannot decode a new variant. Such a node starts nothing, the sender gets no penalty, and
  the node's watcher code does not pass the message on.
- **Relaying still works.** The only forwarding left for such a message is a relay's forwarding on receipt, which
  happens before the message is decoded, at every relay, watcher or not, of any version. An older watcher that is
  a relay sends such a message on once where it sends a v1 message twice. So older watchers do not block a new
  message. What is missing is nodes that act on it.
- **A message for a family the receiver does not watch** (for example ARRR or SLP at a reference watcher)
  decodes, is refused at admission and is still forwarded by a relay like any other.
- **Mixed networks.** Only a watcher of 0.7.0 or later starts a v2 job, and only a watcher that knows a new v1
  variant acts on it. While most watchers on a network are reference or 0.6.0 nodes, such a swap may have few
  watchers or none.
- **What a party cannot know.** No watcher announces itself or confirms a job, in v1 or v2. A party cannot tell
  whether any watcher holds its job.
- **v2 has no reference counterpart.** The reference has no watcher for v2 swaps, so the v2 design has nothing
  to be compatible with. A v2 swap itself starts only between two KDF Reloaded nodes (section 8.2).
- **EVM in v1.** No reward form of the v1 swap contract is accepted by both a KDF Reloaded node and a reference
  node. A v1 swap with a reference node therefore keeps the plain form and has no watcher on an EVM coin.

Sources: [CRD ch.09][ch09], §9.10A items 12, 14, 16 and 20, §9.10B B4 and the second status note of 2026-12-23,
§9.10C items G1, G2 and E2; [CRD ch.28][ch28], R11a; [CRD ch.52][ch52], the status note of 2026-12-26 after R56;
[plan `v2-swap-watchers`][p-v2], Context, sections 4 and 11; [plan `v1-watchers-more-families`][p-v1f],
decisions X2 and X3; [CRD ch.51][ch51], the status note of 2026-12-30 at the end of §51.6E; the changelog,
"Unreleased", "Breaking changes and upgrade notes"; [GLEEC compatibility][compat], the row "Swap watchers".

## 11. What is not covered, and what comes later

Later, as the plans list it:

- **v2 swaps with an EVM coin, and their watchers.** No v2 swap starts with an EVM coin on either side until new
  v2 contracts exist. A watcher for a v2 EVM leg needs contracts with a release path that accepts another caller
  and still pays the named party, and so a new deployment on every chain. Those contracts are planned after
  0.7.0. The half jobs for a pair with one EVM leg, where a watcher would act only on the UTXO leg, are dropped.
- **Several fee levels.** Signing each transaction at several fees would let a watcher raise the fee. The highest
  level is what the party may end up paying, so it is a deliberate option: off by default, switched on in the
  node's configuration and per swap.
- **Coordination between many watchers.** The spread is enough for a handful of watchers per job. A way for more
  than about ten watchers to share the work comes after 0.7.0.
- **Carrying the taker's signature to the maker.** A watcher could repeat one v2 swap message for a taker that
  went offline right after it sent its payment. It is kept as a candidate.
- **Other coin families for v2.** BCH and QTUM follow after 0.7.0, or in it if time is left. A family gets its
  v2 watcher jobs when it gets its v2 swap.

Not covered by any plan named here:

- a watcher announcement, choosing or paying a watcher, and a watcher's acknowledgment to a party;
- resending the taker's own payment, which is not decided.

One operator step of the v1 work is still open: the project's seed nodes set `is_watcher` and activate the coins
they watch. Which coins is a decision of its own.

### 11.1 Named exceptions for 0.7.0

This table lists what is decided out of release 0.7.0 for v1 and v2 swaps and their watchers. It does not list
what a plan names no release for: the steps of plan `v1-watchers-more-families` have none (section 4.4).

| What is not done in 0.7.0 | Where it is decided | Why |
|---|---|---|
| A v2 swap as the default | plan `v2-swap-watchers`, decision 24 | the v2 swap is experimental; a node opts in |
| A v2 swap with a reference node or with a KDF Reloaded node of 0.6.x | plan `v2-swap-start-path`, decision of 2026-12-28 | compatibility with the reference's v2 swap is not a goal; such a match runs a v1 swap |
| A v2 swap for BCH and QTUM | plan `v2-swap-watchers`, decision 24 | after 0.7.0, or in it if time is left |
| A v2 swap for QRC20, SLP, ARRR, Siacoin, Solana and TRON | the same decision | each needs a design or contracts of its own |
| A v2 swap for Lightning and Tendermint | the same decision; for Tendermint also plan `tendermint-activation-features`, "Tendermint swaps on" | the v2 swap does not apply to these families |
| A v2 swap with an EVM coin on either side, and a watcher on a v2 EVM leg | plan `v2-swap-watchers`, decision 23; CRD ch.17, the status note of 2026-12-26 after §17.2.2 | the present v2 contracts pay only their caller, so no watcher can act; new contracts are planned after 0.7.0 |
| A v2 swap in the browser build | plan `v2-swap-watchers`, decision 25 | the browser build does not keep the state of a v2 swap yet (CRD ch.52, D7) |
| A swap with a coin signed by a hardware wallet, v1 or v2 | plan `v2-swap-watchers`, decision 27; CRD ch.05, the status note of 2026-12-30 after R56 | a swap's claims and refunds are due at times nobody chooses, so the node must sign them alone. Such a coin is refused when an order is placed, and a new swap with it is not started (built in PR #775) |
| Hardware wallets and external signers in v1 watcher jobs | plan `v1-taker-watchers`, PR 4, decision of 2026-12-23 | a coin opts in only when it holds its private key, as at the reference |
| Lightning swaps, and so their watchers | plan `v2-swap-watchers`, decision 28 | a Lightning coin cannot trade: an order with one is refused |
| NFT swaps, and so their watchers | the same plan, decisions 28 and 23 | an NFT swap is a v2 swap on EVM contracts (CRD ch.17), and no v2 swap starts with an EVM coin |
| Watchers for Solana | plan `v2-swap-watchers`, decision 28 | Solana swaps have no published program on mainnet yet |
| Solana swaps on mainnet | plan `solana-support`, decision recorded on 2026-12-26 | no mainnet program is deployed, so no coins entry names one |
| Watchers for Tendermint | plan `tendermint-activation-features`, "Tendermint swaps on", Decided item 3 | as at the reference |
| Tendermint swaps of a Ledger-backed session or of the public-key form | CRD ch.18, D18.11.10 | a coin without a local key is refused at order time |
| A v1 watcher for an EVM swap with a reference node | plan `v1-watchers-more-families`, X2 | no reward form of the v1 contract is accepted by both implementations |
| The claim half of a QRC20 job, and QRC20 jobs with reference nodes | the same plan, X3 | the secret is in the contract call, which the taker's signature covers; a reference watcher drops the message |
| TRON: swaps with reference nodes, and the claim half of a job | CRD ch.21, D21.B3; plan `v1-watchers-more-families`, X7 | the reference refuses every TRON swap; a pre-signed claim is not possible, as on EVM |
| Reference watchers for ARRR, SLP and Siacoin jobs | CRD ch.09, §9.10A item 11 | the reference opts these families out, so only KDF Reloaded watchers take such a job |
| A v1 watcher for a swap that pays no trading fee | CRD ch.09, R10a | the fee transaction is what shows a watcher that the sender is the taker of a swap that began; without one, admission refuses the message, as at the reference. v2 has no such exception |
| A watcher announcement, choosing or paying a watcher, an acknowledgment to the party | both watcher plans, scope and section 1 | left to a later protocol version |

Sources: [plan `v2-swap-watchers`][p-v2], sections 1 and 10 and decisions 23 to 28; [plan
`v1-watchers-more-families`][p-v1f], Scope, step 1 and decisions X2, X3 and X7; [plan `v1-taker-watchers`][p-v1t],
the status line, Scope, step 0 and PR 4; [CRD ch.09][ch09], R10a, §9.10A item 11 and §9.12 D5; [CRD ch.17][ch17],
the status note of 2026-12-26 after §17.2.2.

## 12. Status

Built on `dev`:

| What | Where it is described | Release |
|---|---|---|
| v1 taker jobs for UTXO-standard, BCH and QTUM: both sides, the settings, admission and limits | plan [`v1-taker-watchers`][p-v1t], step 1; [CRD ch.09][ch09] §9.10B | 0.6.0-beta.1 |
| Watcher jobs kept over a restart, and the method `watcher::jobs` | the same plan, step 2 | 0.6.0-beta.1 |
| The watcher sends the maker's claim again | plan [`v1-watchers-more-families`][p-v1f], step 1 | not released yet |
| After a refund, the watcher helps the maker's claim until the refund deadline | the same step | not released yet |
| A claim that is not final does not lead to the claim of the maker payment at once | the same step | not released yet |
| The time rules of section 7 for the v1 taker jobs: the two deadlines, the spread, the looks at the deadlines, the look before a refund after a seen claim, and the job end 30 days after the maker payment's lock time | the same step (its fourth part) and "Time limits (all steps)"; [CRD ch.09][ch09] §9.10B, status note of 2026-12-27 ("each watcher job keeps two deadlines") | not released yet |
| The looks go on while a refund of the taker payment is due and not yet accepted (section 7.6) | the same step | not released yet |
| For the v1 taker jobs: the shorter pause ends at the maker payment's lock time, and long waits back off (section 7.6) | the same step, planned follow-ups; [CRD ch.09][ch09] §9.10B, status note of 2026-12-30 | not released yet |
| A spend of a UTXO swap payment is read by the branch its script takes, and the secret by its hash; the watcher's searches use it (section 4.1) | [CRD ch.51][ch51], status note of 2026-12-30 at the end of §51.6E; PR #768 | not released yet |
| A party's own node cares for its claim until the chain decides, in v1 and v2 (section 8.3) | plan [`claim-care-by-chain-time`][p-cc], steps A1 and A2; PR #782, PR #794 | not released yet |
| A node's own v1 claim is replaceable and its fee rises; the claim prepared for a watcher stays final (sections 5.1 and 8.3) | plan [`legacy-claim-finality-and-fee-raise`][p-lcf]; PR #793, PR #797 | not released yet |
| For the v1 taker jobs: the finality of the maker's claim is read from the current spend of the taker payment, so a claim replaced by a fee raise is found final (section 7.9) | plan [`v1-watchers-more-families`][p-v1f], step 1, progress note of 2027-01-01; [CRD ch.09][ch09] §9.10B, status note of 2027-01-01; PR #809 | not released yet |
| A coin signed by a hardware wallet is refused for swaps (section 4.4) | [CRD ch.05][ch05], status note of 2026-12-30 after R56; PR #775 | not released yet |
| What the v2 jobs build on: the v2 swap starts between two standard UTXO coins of KDF Reloaded nodes; a send the node already has counts as sent; the funding and the maker payment are saved before their broadcast; each side checks that the other's transaction is seen (section 8.2) | plan [`v2-swap-start-path`][p-v2sp], step 1; PR #745, PR #748, PR #758, PR #773, PR #781 | not released yet |
| Coin reads for the v2 jobs: a v2 spend is read by the branches its script takes, and the taker's refund of its funding by lock time takes the lock-time branch (section 4.3) | [CRD ch.15][ch15], the two status notes of 2026-12-30; PR #783, PR #791 | not released yet |
| A v2 swap pays the dex fee of a v1 swap of the same pair, also with KMD on netid 8762 (section 4.4) | plan [`v2-swap-start-path`][p-v2sp], section 3 item 11; PR #807, `dev` at `1bdbd08ce` | not released yet |
| The v2 amounts: the taker's funding holds a premium that is the fee of the conversion, the taker payment is exactly the volume plus the dex fee, and the maker pays only within 150 seconds of the funding information (section 4.3) | plan [`v2-swap-start-path`][p-v2sp], section 3 item 12; [CRD ch.15][ch15], status note of 2027-01-01 after R22; [CRD ch.52][ch52], status note of 2027-01-01 after R17; PR #811, `dev` at `ec0cd5ea1` | not released yet |

Planned:

| What | Plan |
|---|---|
| For the v1 taker jobs: from the refund deadline on an unclear look at the taker payment does not hold the refund, and the pairs of hosts change between attempts (section 7.6) | [`v1-watchers-more-families`][p-v1f], Step 1, planned follow-ups; [`v2-swap-watchers`][p-v2], decision 18 |
| v1 taker jobs for ARRR, SLP and Siacoin | [`v1-watchers-more-families`][p-v1f], steps 2 to 4 |
| v1 maker-side jobs | the same plan, step 5 |
| v1 refund-only jobs for QRC20 and TRON; EVM and ERC-20 through the reward form | the same plan, steps 6 and 7 |
| v2 jobs: coin methods and the watcher side (phase 1), the party side (phase 2), lab tests (phase 3) | [`v2-swap-watchers`][p-v2], target 0.7.0, next to plan [`v2-swap-start`][p-v2s] |
| New v2 contracts that let a watcher act on an EVM leg, and v2 swaps with an EVM coin | after 0.7.0; [`v2-swap-watchers`][p-v2], section 10 and decision 23 |

The binding rules of the v2 design are written into the CRD with its first build step, as a section next to
ch.09 §9.10B. Until then the plan is where the v2 design is described.

Sources: [plan `v1-taker-watchers`][p-v1t], the status line; [plan `v1-watchers-more-families`][p-v1f], the
status line and progress notes; [plan `v2-swap-watchers`][p-v2], the header and section 9; [plan
`v2-swap-start-path`][p-v2sp], section 4; the changelog, sections "Unreleased", "0.6.2-beta.1" and "0.6.0-beta.1".

[p-v1t]: plans/v1-taker-watchers.md
[p-v1f]: plans/v1-watchers-more-families.md
[p-v2]: plans/v2-swap-watchers.md
[p-v2s]: plans/v2-swap-start.md
[p-v2sp]: plans/v2-swap-start-path.md
[p-cc]: plans/claim-care-by-chain-time.md
[p-lcf]: plans/legacy-claim-finality-and-fee-raise.md
[ch05]: reloaded-rewrite/05-hd-wallet-support.md
[ch09]: reloaded-rewrite/09-watcher-reward-infrastructure.md
[ch15]: reloaded-rewrite/15-swap-v2-utxo-path.md
[ch16]: reloaded-rewrite/16-swap-v2-pre-burn-output.md
[ch17]: reloaded-rewrite/17-swap-v2-evm-path.md
[ch28]: reloaded-rewrite/28-libp2p-modernization.md
[ch44]: reloaded-rewrite/44-database-persistence-and-migrations.md
[ch51]: reloaded-rewrite/51-legacy-v1-swap-state-machine.md
[ch52]: reloaded-rewrite/52-swap-v2-state-machine.md
[netconf]: NETWORK_CONFIG.md#swap-watchers
[compat]: GLEEC_COMPATIBILITY.md
