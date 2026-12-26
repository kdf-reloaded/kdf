# Plan: watchers for version-two swaps

**Status:** planning — **Last reviewed:** 2026-12-26

**CRD:** ch.09 §9.10A and §9.10B (the v1 watcher and what Reloaded binds of it), ch.15 (the version-two UTXO
scripts), ch.17 (the version-two EVM contracts), ch.52 (the version-two state machines). The reference facts this
plan rests on are the status notes of 2026-12-26 after ch.52 R51 and R56 and after ch.17 §17.2.2 (PR #734). The
binding rules of this design are written with the first build PR, as a section next to ch.09 §9.10B. Target: 0.7.0,
next to the start path of plan [`v2-swap-start`](v2-swap-start.md) (its step 6).

> **Context:** a watcher is a node that finishes a swap for a party that went offline. Since 0.6.0 a watcher
> helps the taker of a legacy (v1) swap (plan [`v1-taker-watchers`](v1-taker-watchers.md)). A version-two (v2)
> swap has no watcher, in the reference or here (ch.52 R56). This plan adds one for both parties of a v2 swap.
> It is Reloaded's own design: the reference has nothing to be compatible with, and nothing that a swap peer
> validates changes. No swap message, swap transaction or stored swap event is touched.

## 1. Frame

- **A watcher is unpaid and untrusted.** It takes only steps that help a party and cost the watcher nothing. The
  worst it can do is not act, and any other watcher can act instead. Paying or choosing a watcher belongs to a
  later protocol version and is not part of this plan.
- **No secret is given to a watcher.** It holds transactions that a party signed in advance and that pay only
  that party. A secret enters such a transaction only after it is public on the chain.
- **A watcher acts honestly for both parties.** It never sends a transaction that takes from one party what the
  swap already gave it (section 6, last point).
- **UTXO legs only.** On EVM, every release method of the v2 contracts accepts only the party it serves as caller
  and pays only that caller (ch.17, the status note after §17.2.2). No third account can claim or refund there.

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

- **Where.** A new variant of the watcher message, on the existing watcher topic of each coin. A reference
  watcher and a 0.6.0 Reloaded watcher cannot decode it; both forward it once and start nothing (ch.09 §9.10A
  item 20, §9.10B B4). The v2 machines keep using only their own per-swap topic (ch.52 R56).
- **Content.** A format version, the swap identifier, the stage, both tickers, the four HTLC keys, both secret
  hashes, the three lock times, the start time, the transaction identifiers, the amounts, the required
  confirmations, the start blocks, and each transaction signed in advance.
- **Signer.** A taker job is signed with the taker's HTLC key on the taker coin. That key is part of the funding
  script, so the watcher rebuilds the script from the message and checks that the funding output pays it. A maker
  job is signed with the maker's HTLC key on the maker coin and is tied to the maker payment's script the same
  way. No check of who signed a transaction's inputs is needed, so the v1 limit for HD wallets (ch.09 §9.10A
  item 6) does not apply.
- **Admission.** A job counts against the watcher's limits only after its output is found on the chain, so a job
  costs its sender locked coins. Jobs are kept in the stored-job table of v1 (ch.09 §9.10B B12), keyed by the
  funding identifier and the signer's key, with a protocol field.
- **Settings.** `is_watcher`, `use_watchers` and `watcher_conf` as in v1. No new key.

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
- Unspent at the funding lock time plus a margin: the watcher sends the funding refund and follows it until it is
  final.

**Taker payment job.** The watcher follows the taker payment's output.

- Claimed by the maker: the watcher reads the secret and checks it against the hash. It resends the maker's claim
  while that claim is unconfirmed. After the wait of decision 2 it completes the taker's claim of the maker
  payment with the secret, sends it, and follows it until it is final.
- Refunded by the taker: the job ends.
- Unspent at the start time plus `refund_start_factor` × the lock duration (1.5 by default, always before 2 ×):
  the watcher sends the refund and follows it. If the maker's claim is mined instead, the watcher goes to the
  claim.

**Maker refund job.** The watcher follows the maker payment's output, and through the funding output also the
taker payment.

- Claimed by the taker, or refunded by the maker: the job ends.
- The taker refunded its funding with its secret: the watcher completes the maker's refund with that secret and
  sends it.
- Unspent at the maker payment's lock time plus a margin: the watcher sends the refund by lock time.

**The end of a job.** A job ends when every output it follows has a final spend.

**What a watcher never sends.** Once the maker's secret is public, the maker payment belongs to the taker. From
then on a watcher sends neither the taker's refund of the taker payment nor the maker's refund of the maker
payment, whichever job it holds.

**Publication.** The taker publishes the funding job when the funding is signed and the payment job when the
conversion is signed. The maker publishes its job when its payment is signed. Each is published before the
broadcast, again right after it, then on the repeat interval of v1, and at once when a swap resumes.

## 7. The party's own node sends the same transactions

- A party builds the transactions of its jobs once, stores them with the swap, and publishes them. When it claims
  or refunds itself, it sends the stored transaction first.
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
| `watcher::jobs` | a protocol field; v2 jobs listed |
| `taker_swap_v2.rs` | build and store the three transactions; publish; send the stored transaction at claim and refund |
| `maker_swap_v2.rs` | build and store the two refunds; publish; send the stored transaction at refund |
| CRD | a section next to ch.09 §9.10B with the binding rules; a dated note after ch.52 R56 that points to it |
| User documents | `docs/NETWORK_CONFIG.md` (watchers), the compatibility documents, the release-tests rows |

## 9. Phases

| Phase | Content | Depends on |
|---|---|---|
| 0 | this plan; the cleared reference facts (PR #734) | review |
| 1 | coin methods and the watcher side for all four jobs, with the CRD section. Inert: nothing publishes a job yet | phase 0 |
| 2 | the taker and maker side: build, store, publish, send the stored transaction. Switched on together with the start path | step 1 and step 6 of plan `v2-swap-start`; the change of section 7 |
| 3 | lab: three nodes, UTXO to UTXO; L1, L2, L3, C1 and C2; a restart of the watcher in the middle of a job | phase 2 |
| 4 | pairs with one EVM leg (section 10) | phase 3 |

Each phase is one PR or more, with its CRD text, tests and lab rows.

## 10. Later, and not in the first version

- **Pairs with one EVM leg.** A watcher can still act on the UTXO leg. With an EVM taker coin it can read the
  maker's secret from the maker's claim, which costs nothing (the call data and the `TakerPaymentSpent` event
  carry it), and complete the taker's claim of a UTXO maker payment. With an EVM maker coin it can refund a UTXO
  taker payment, but it cannot claim for the taker. Each half job needs its own rule for what the watcher may
  still send, so it comes after the lab rows of phase 3.
- **A watcher for a v2 EVM leg** needs contracts with a release path that accepts another caller and still pays
  the named party, and so a redeployment (ch.17 §17.11 and the pointer after it). Not planned here.
- **Carrying the taker's signature to the maker.** The reference maker accepts an identical signed copy of the
  taker's payment-spend preimage message from any node while it runs the swap (ch.52, the status note after R51).
  A watcher could repeat that message for a taker that went offline right after it sent its payment. The swap
  would then complete where it refunds today. The gain is small while the taker itself repeats the message; it is
  kept as a candidate.
- **Several fee levels.** Signing each transaction at several fees would let a watcher raise the fee when the
  first does not confirm. Every level is a valid transaction that anyone who sees the message can send, so the
  highest level is what the party may end up paying. It is therefore a deliberate option: off by default,
  switched on in the node's configuration and per swap.
- **Other coin families** follow the families that the start path enables, one at a time.

## 11. Risks

- **A watcher claims while the taker is on its way back.** The wait of decision 2 leaves the taker time to act
  alone. Because both send the same transaction, a race has no loser.
- **A fee that is too low when the transaction is needed.** With one fee, a transaction signed at the start may
  wait when fees rise. The party's own node can still build a new one when it returns; a watcher cannot. The fee
  levels of section 10 are the answer if the lab or the field shows this.
- **Load on a watcher.** A v2 swap gives a watcher up to three jobs and five transactions. The admission limits
  of v1 apply per verified job.
- **An older watcher.** A reference watcher or a 0.6.0 Reloaded watcher ignores the new variant. A party cannot
  know whether any watcher holds its job, as in v1.

## Decisions

Maintainer, 2026-12-26:

1. The taker jobs and the maker job are built together in the first version.
2. A watcher waits before it sends the taker's claim, so that a taker that is only slow can act alone. The wait
   is `min(max(10 × the maker coin's average block time, 600 s), lock duration / 2)`, counted from the moment the
   watcher first saw the maker's claim. Where the coin's entry gives no average block time, it is half of the
   lock duration. The claim is sent no later than the start time plus 1.5 × the lock duration, and at once when
   the maker claimed after the taker payment's lock time.
3. Each transaction is signed at one fee. Several fee levels are a later, deliberate option, switched on in the
   node's configuration and per swap (section 10).

## Open points for review

- Section 6, "What a watcher never sends": whether a watcher that holds only the maker's job should also stop
  sending the refund by lock time once it sees the maker's claim of the taker payment, as proposed.
- The margins after a lock time, and whether they are the v1 values or their own members of `watcher_conf`.
- Whether the three jobs of one swap count as one or as three against the admission limits.
