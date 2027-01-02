# Chapter 64 — Node Health: When a Coin's Node Is Put on Hold and How It Comes Back (Reloaded-original)

**Status:** driving-spec.

> **One-sentence claim:** the project shall keep, for every configured node of
> a coin, one record of its health with the same rules for every coin family:
> a node that fails is put on hold for a time that grows up to one hour and
> comes back by itself, no node is dropped for good, a node that has not
> passed its family's check is never asked by a request, and enabling a coin
> waits a short bounded time for a first node before it fails with an error
> that names the nodes.

## 64.0 Executive Summary and Scope

> **Reloaded-original (maintainer decisions of 2026-12-15).** This chapter
> records no claim about the reference implementation. It governs which of the
> operator's own nodes a client asks, and when. No message and no transaction
> that a peer validates changes.

Before this chapter every coin family had its own rule for a node that fails.
Electrum servers and lightwalletd endpoints were suspended for a growing time,
Solana nodes were set aside on a copy of that schedule, an EVM node that failed
its one check at activation was left out until the coin was enabled again, and
an Electrum server that rejected the protocol version was removed for the
coin's lifetime. An operator could not tell from one family what another would
do, and a node that was being restarted at the wrong moment was lost for days.

This chapter binds one model. The families adopt it one after the other:

| Family | Adopts this chapter | Where its own rules are |
|---|---|---|
| Electrum | with the first change | [chapter 38](38-utxo-coin-maintenance-and-features.md), status note of 2026-12-15 before R38.6.4g |
| lightwalletd | with the first change | [chapter 39](39-zcash---z_coin-shielded-coin.md), status note of 2026-12-15 after R39.11.31 |
| EVM | with the second change | [chapter 35](35-evm-v2-activation-rpcs.md), status note of 2026-12-16 after T35.47; [chapter 51](51-legacy-v1-swap-state-machine.md) R100, status note of 2026-12-16 |
| TRON, Tendermint, Solana, Sia, native daemon | later, one change each (D64.1) | their chapters |

Until a family has adopted this chapter, its present rules stand. A rule of a
family chapter that departs from this chapter on purpose names the rule here
that it departs from; otherwise this chapter holds.

*Words.* A *node* is one entry of the coin's configured node list: a server, an
endpoint, an RPC URL. A *failure* is one of the reasons of R64.3. A *request*
is anything the client asks a node for its own purpose. The *check* is the
family's own test that a node is usable (R64.6).

## 64.1 States and the Left-Out Mark

**R64.1.** *States.* A node is either *active* or *on hold*. A hold has an end,
a reason (R64.3) and a place in a row of failures (R64.4). No failure and no
answer removes a node from the coin's list. A configured entry that the client
cannot use at all, because its address, its transport or one of its settings
cannot be used, is refused before any connection as the family's chapter
binds, and is not a node in the sense of this chapter.

1. *Order.* A request asks the active nodes first, in the family's own order;
   then the nodes whose hold has ended and that nothing has brought back yet
   (R64.6); then the nodes still on hold, the one whose hold ends first before
   the others.
2. *A hold alone never makes a coin unusable.* A request that no other node has
   answered asks the nodes on hold as well before it fails. A family chapter
   may except a `slow_down` hold from this sentence (Electrum does).
3. The order is judged for the list the caller gives. A token that keeps an
   order of its own, or a read that may ask only the node the operator trusts,
   gives its own list and gets that list back in the order of item 1.
4. *Set aside by the client.* A family may put a node on hold for the length
   *start* for a reason of its own that is no failure, when its chapter says so
   (Electrum: a demotion). Such a hold is the first place of a new row.

**R64.2.** *The left-out mark.* Beside its state a node can be *left out*. A
left-out node is never asked by a request, also when every other node is on
hold. It takes no part in an agreed read (chapter 51 R100), is not asked for a
nonce, gets no broadcast, and does not count as answering for the readiness
check before a swap. Only the family's check asks it.

1. The mark is set
   - from the start, for every node that has not yet passed the family's check
     since the coin was enabled, whatever the reason was;
   - by a failure `wrong_chain` or `wrong_kind`.
2. The mark is cleared only when the node passes the family's check. A later
   failure with another reason does not clear it. An answer to a request does
   not clear it, also not a late answer to a request sent before the mark was
   set.
3. The mark keeps its cause: not checked yet, wrong chain, or wrong kind. A
   cause wrong chain or wrong kind replaces not checked yet; of these two the
   first one stays. The cause of the mark does not change when the reason of
   the hold does.
4. A request that finds every node of its list left out has the nodes whose
   check is due (R64.6 item 2) checked first. When none passes, it fails with
   an error that names each node as R64.8 item 3 says.

## 64.2 Reasons

**R64.3.** *Reasons.* A failure has one of these reasons:

| Reason | What gives it |
|---|---|
| `unreachable` | name resolution fails, the connection is refused or dropped, the TLS handshake fails, the certificate is refused |
| `timeout` | the bound of the request passed without an answer |
| `server_error` | HTTP 5xx (500: see item 2) or 408; an answer that the server is busy where the family treats it as a failure; an answer that cannot be decoded (item 3) |
| `slow_down` | HTTP 429; any HTTP failure answer that carries `Retry-After`; a JSON-RPC error with code 429 or with a clear rate phrase (item 4); the resource-limit answer of the family's protocol |
| `refused` | HTTP 401 or 403 |
| `not_found` | HTTP 404 |
| `wrong_kind` | the family's check got an answer of the wrong kind: a body of the wrong shape, another protocol, a needed method missing, the offered protocol versions rejected |
| `wrong_chain` | the node's chain identity is not the coin's |
| `lagging` | the node's newest block is behind the others where three or more nodes can be compared, or the node itself reports that it is not synced |

1. *What is no failure.* An answer about the request itself gives no hold: a
   reverted call, a refused broadcast, "already known", "not found" for a
   transaction. The release of a connection that did not fail is none either.
2. *The request, not the node.* An error that a method is missing gives no hold
   on an ordinary request; the request goes to the next node. The same holds
   for HTTP 400, 413 and every other 4xx code that the table does not name. A
   4xx answer whose body is a JSON-RPC answer is judged by that answer, except
   the codes the table names. HTTP 500 with a JSON-RPC error in its body is
   judged by that error in the same way, because a node can send an ordinary
   error, such as a reverted call, with that status. A 500 without one, and
   every other 5xx whatever its body, is `server_error`. `Retry-After` goes
   first in each case. The body of a failure answer is read up to a bound and
   never logged.
3. *An answer that cannot be decoded* is `server_error` on an ordinary request
   and `wrong_kind` when the family's check gets it. An HTTP status below 200
   and a redirect that is not followed are such answers.
4. *Rate phrases* are "too many requests", "rate limit" and phrases that name
   requests per unit of time. The words "limit" and "exceed" alone are none,
   and neither is the code -32005: nodes also use it to refuse a range that is
   too large, which is about the request.
5. *A failed check always gives a hold.* A status that gives none on an
   ordinary request then has the reason `wrong_kind`. A check fails only as a
   whole: when it can pass without one of its requests, the failure of that
   request alone is no failure of the node.
6. *An old newest block is a warning, never a hold.* A quiet chain looks the
   same as a stuck node when only one or two nodes can be compared.

## 64.3 The Length of a Hold

**R64.4.** *Length.* With *start* and *cap* from R64.5 and *n* the place of the
failure in the node's row, a hold lasts

`min(cap, start × 2^(n − 1))`

for every reason alike. The reason is kept for the log lines, for status
answers, for what ends the hold (R64.6) and for the mark of R64.2.

1. *The row* counts the node's failures in a row, whatever their reasons. It
   starts over when an answer ends the hold (R64.6 item 1).
2. *Failures at the same time are one failure.* A failure starts a new hold and
   takes the next place in the row only when its exchange with the node began
   after the node's latest hold began. The failure of an exchange that began
   earlier changes neither the row nor the hold, with two exceptions: it sets
   the mark of R64.2 when its reason does, and `slow_down` can make the running
   hold longer (item 4), its time counted from the moment of that answer. When
   no hold runs any more, such an answer starts none.
3. *Short lists.* A hold doubles only when at least three nodes of the coin are
   free at the moment it starts. A node is free when no hold of it is running
   and it is not left out for a wrong chain or a wrong kind; the failing node
   itself counts as free when its last hold has ended. With fewer than three
   free nodes the hold has the length *start*, however often the node failed
   before; its failures are counted on. So a node that is asked during a long
   hold, because no other is left, and fails again gets the short hold in its
   place, unless item 5 forbids it.
4. *Slow down.* A hold for `slow_down` lasts at least the time the node names,
   and at least 300 s when it names none, up to *cap*:
   `min(cap, max(start × 2^(n − 1), named time or 300 s))`.
   The cap always wins, at its default of one hour and at any other value: it
   shortens a longer named time, and a cap below 300 s shortens the 300 s as
   well. With the defaults, refusals in a row without a named time give 300,
   300, 300, 300, 320 and 640 s. The named time is the HTTP header
   `Retry-After`, in seconds or as a date; a value that cannot be read counts
   as none.
5. *A `slow_down` hold is never cut short.* While it runs, a failure with
   another reason can take the next place in the row and can move the end of
   the hold later, never earlier, and the reason stays `slow_down` until the
   time of item 4 has passed. A check that passes meanwhile clears the mark of
   R64.2 and leaves the hold as it is.
6. *One exchange is at most one failure.* A family that moves a request on to
   the next node while it keeps listening to the first may report `timeout` at
   that moment. An answer that arrives later is an answer at the time it
   arrives; the end of that exchange without one is not a second failure.

**R64.5.** *Settings.* Two top-level `MM2.json` keys hold for all coins:

| Key | Meaning | Default |
|---|---|---|
| `node_hold_start_s` | the first hold of a node, in seconds | 20 |
| `node_hold_cap_s` | the longest hold of a node, in seconds | 3600 |

Each is a positive integer, and the start is not above the cap (an absent or
`null` key takes part with its default). Any other value refuses the launch with a clean
configuration error that names the key and the value (chapter 45 R45.7.1). For
a start above the cap that is the key that was set, and the start when both
were. There is no key in the coins file and no field in an activation request. The
300 s of R64.4 item 4 is a constant.

## 64.4 What Ends a Hold

**R64.6.** *Coming back.*

1. For a node that is not left out, these end its hold and start its row over:

| Reason | Ended by |
|---|---|
| `unreachable`, `timeout`, `server_error` | any answer of the node, also an error about the request |
| `slow_down` | an answer that comes after the hold has ended; an answer during the hold does not shorten it |
| `refused`, `not_found` | a result of a request of the kind that failed, or a passed check; a family that does not tell its requests apart has one kind |
| `lagging` | the node's newest block is within the family's tolerance again, or the node reports itself synced; a passed check only after the hold has ended |

   A left-out node becomes active only when it passes the family's check,
   whatever the reason of its hold.
2. *When a node is checked again.* The check of a node is due when its hold has
   ended. A family with a maintenance loop makes it in that loop. Another
   family makes it with the first request after the hold has ended, whatever
   the reason was: the node gets the check first, within the bound of the
   request, and then the request when it passed. No timer runs per node. Where
   every connection to a node begins with the check, as for Electrum, a request
   that connects the node makes the check by itself.
3. *The readiness check before a swap* (chapter 51 R100) reports what its
   probes found to the node's record: an answer as item 1 says, a failure as
   R64.4 says. A left-out node gets the family's check in place of the
   readiness probe, so a quiet coin gets its node back without a request.
4. *Heard from.* For the readiness check a node counts as heard from by a
   result. Whether an error about the request counts as well is the family's
   present rule and does not change here. A left-out node never counts.

**R64.7.** *What the model does not change.* The readiness check keeps its
window, its bounds and its count of hosts. The policy of chapter 51 R100 is
judged from the configured list, never from the nodes that happen to be active.

## 64.5 Enabling a Coin When No Node Answers

**R64.8.** *The bounded wait.* Enabling a coin makes the family's check on
every node at the same time.

1. When a node passes, the coin is enabled. The other nodes are active or on
   hold by what they answered.
2. When none passes, the round is made again: at most three rounds, 2 s after
   the end of the one before. A round ends when every check in it has ended,
   and after 5 s at the latest. A round asks every node, on hold or not, with
   the exception the family's chapter makes for `slow_down`. A family chapter
   may let a check that is running at the end of a round go on up to the bound
   it has outside this rule; a later round starts no second check of that node
   beside it, and the first node that passes ends the wait whichever round its
   check began in.
3. When the last round is over, no check runs any more and no node has passed,
   the enable fails with one error. It names every node by its host and port
   with its last reason, never a scheme, a path, a query or a credential.
4. The whole wait is at most one place in the row of a node (R64.4 item 2 with
   the start of the wait as the beginning of every exchange in it).
5. Lag never counts toward the failure: a node that is behind the others has
   passed the check.

## 64.6 Where It Lives

**R64.9.** *One record.* The rules of R64.1 to R64.6 have one implementation
that knows no coin family. It is a pure function of what it was told and of the
times it was given, so it can be tested with timestamps alone. A platform coin
has one record, which its tokens share, with an entry for every configured
node, also for one that never answered. The mapping of HTTP and JSON-RPC
answers to reasons (R64.3) is shared in the same way. What only one family
needs, such as a property learned from a node, stays with that family.

## 64.7 Tests

**T64.1** *Length.* With the defaults and three free nodes, failures in a row
give 20, 40, 80, ... up to 3600 s and never more; an answer starts the row
over. With two nodes every hold is 20 s. With the two keys set, the figures
follow them. (R64.4, R64.5)

**T64.2** *Failures at the same time.* Nine failures of exchanges that began
before the first hold give one hold of 20 s and one place in the row. A tenth
failure of an exchange that began after that hold gives the second place.
(R64.4 item 2)

**T64.3** *Slow down.* Without a named time the holds of a row are 300, 300,
300, 300, 320 and 640 s; a named time of 30 s gives 30 s for the first, of
900 s gives 900 s, of 7200 s gives 3600 s; a date is read like seconds; an
unreadable value gives 300 s. With `node_hold_cap_s` 60 a hold without a named
time, and one with a named time of 900 s, is 60 s. An answer during the hold
does not end it. A `timeout` during the hold does not move its end earlier.
(R64.4 items 4 and 5)

**T64.4** *The mark.* (R64.2)
- A node that was never checked is in no request's order; an answer does not
  change that; a passed check does.
- A node marked for a wrong chain whose next check times out stays left out,
  with the hold reason `timeout` and the cause wrong chain. A late answer to an
  earlier request does not clear the mark.
- The order is empty when every node is left out, and the checks that are due
  name those nodes.

**T64.5** *Order.* Active nodes keep the order of the list given; then come
nodes whose hold ended, then held nodes by the end of their holds; two lists in
different orders over one record each keep their own. (R64.1)

**T64.6** *Mapping.* One table-driven test of R64.3 with every code and phrase
it names, the unnamed 4xx codes, a 4xx with a JSON-RPC body, a 500 and a 503
with a JSON-RPC error and a 500 without one, -32005 alone and with a rate
phrase, and `Retry-After` on a 503 and on a 500 with a JSON-RPC error. The check variant: a 400 and a
body that cannot be decoded give `wrong_kind`. (R64.3)

**T64.7** *Settings.* Each of 0, a negative number, a fraction, a string, and a
start above the cap refuses the launch with an error that names the key. (R64.5)

**T64.8** *Enable wait.* The family tests of chapters 35, 38 and 39 cover R64.8.

**T64.9** *`node_status`.* For an EVM platform with three scripted nodes in
different states, the answer lists them in configured order with the fields of
item 2 of the status note of 2026-12-19 after D64.3. A token answers its
platform's record. No answer holds the path or query of a node URL that
carries a key. A UTXO coin answers `FamilyNotSupported`, and an unknown ticker
answers `NoSuchCoin`.

**T64.10** *The filter route in `node_status`.* A serving node shows
`logs_via` `"get_logs"`. A refused node shows `"filter"`, `"unknown"` or
`"none"` with its filter state works, unknown or not usable, and
`filter_logs` with the same state and, when not usable, its time.

## 64.8 Deferred Work

**D64.1** *Families still to adopt this chapter:* TRON, Tendermint, Solana, Sia
and the native daemon. Until then each keeps its present rules.

**D64.2** *Chain identity.* `wrong_chain` needs a value to compare with. The
EVM chain id is in the coins file; the values of those coins are to be audited
before the check is made. TRON and Solana have no such value in the coins file;
where it comes from is open with the maintainer.

**D64.3** *Status answers.* Only `electrum_servers` shows the reason of a hold
(chapter 38). A status answer for the other families is not part of this work.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer
> decision of 2026-12-19).** *`node_status`.* D64.3 is lifted for the EVM
> family. Electrum keeps `electrum_servers`; adding it to this method is left
> for later. No existing sentence is changed.
>
> 1. *Request.* `node_status`, mmrpc 2.0, with the param `coin` (a ticker).
>    It is read-only and changes nothing.
> 2. *Answer.* `family` (`"evm"`), `coin`, `platform` (the platform's ticker;
>    for a platform, its own), `swap_depth_blocks` (*D* of chapter 35, status
>    note of 2026-12-19 after T35.56, or `null` while unknown), `able_hosts`
>    (the count of chapter 51, status note of 2026-12-19 on hosts that can read
>    the swap history), and `nodes`, a list in the order of the configured
>    list. Each element of `nodes` holds:
>    - *Identity:* `name`, the host-only label of R35.1.14: scheme, host and
>      port, never a path, a query or a key; and `position`, counted from 1.
>    - *Health:* `hold` (`null`, or `{reason, until}` with the failure reason
>      of R64.3, or `"set_aside"` for a node set aside without one, and a Unix
>      time in seconds).
>    - *Logs:* `logs` (`"serving"` or `"refused"`), `logs_refused_at` (a Unix
>      time, or `null`) and `window` (the node's window in blocks, or `null`
>      while it has none).
>    - *Reads:* `lookback` (`{"state": "unknown"}`,
>      `{"state": "reaches", "depth": d}` or `{"state": "short", "depth": d}`),
>      `contract_call` (`"unknown"`, `"works"` or `"failed"`) and `fee_calls`
>      (an object from method name to the same three values).
>    - *Summary:* `last_probe` (a Unix time, or `null`) and `able` (a boolean).
> 3. *Errors.* A ticker that is not active answers `NoSuchCoin`. An active
>    coin of another family answers `FamilyNotSupported`, with the coin's
>    ticker. Both use the mmrpc 2.0 error envelope (`error_type`,
>    `error_data`), as `electrum_servers` does.
> 4. *Tokens.* A token answers its platform's record, with its own `coin` and
>    its platform's `platform`.
>
> No answer holds a URL, a key or a node's own error text. Test row T64.9.

> **Status note (2026-12-21, Reloaded-original, clean side).** *The filter
> route in `node_status`.* Chapter 17, status note of 2026-12-21 after
> R17.8.2, adds a second way to read logs from a node that refuses
> `eth_getLogs`. Each element of `nodes` of the note above gains two fields.
> No existing sentence is changed.
>
> - `filter_logs`: `{"state": "unknown"}`, `{"state": "works"}` or
>   `{"state": "not_usable", "since": t}`, with a Unix time in seconds.
> - `logs_via`: how the node's log reads go now. `"get_logs"` while `logs` is
>   `"serving"`; otherwise `"filter"` when the filter state is works,
>   `"unknown"` when it is unknown, and `"none"` when it is not usable.
>
> Test row T64.10.

> **Status note (2026-12-23, Reloaded-original, clean side).** *A failed log
> probe in `node_status`.* Chapter 35, status note of 2026-12-23 after T35.62,
> adds the mark *log probe failed* to the record of a node. Each element of
> `nodes` of the note of 2026-12-19 above gains one field. No existing
> sentence is changed.
>
> - `log_probe_failed`: `null`, or `{"reason": r, "since": t}` with `r` one
>   of `"slow_down"` and `"http_status"` and `t` a Unix time in seconds. While
>   it is not `null`, `able` is `false`.
>
> Test row T35.67 of chapter 35. The expected answer of test row T64.9 now
> carries `"log_probe_failed": null` for each of its nodes.

> **Status note (2026-12-26, Reloaded-original, clean side).** *Request
> counts in `node_status`.* Chapter 35, status note of 2026-12-26 after
> T35.67, counts the requests sent to each EVM node by method and caller.
> The `node_status` answer for an EVM coin gains `calls_since` and
> `calls_by_caller`, and each element of `nodes` gains `calls`, with the
> shapes given there. No existing sentence is changed.
>
> Test row T35.68 of chapter 35. The tests that compare a whole `node_status`
> answer, such as T64.9, now expect the new fields.

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer
> decision of 2027-01-01).** *Which node the grouped reads use.* Chapter 35,
> status note of 2027-01-01 after T35.78, adds a grouped balance read through
> Multicall3 for an EVM platform. No existing sentence is changed. The
> grouped read and its code check (`eth_getCode`) go through the platform
> coin's node set, in the order and under the holds of this chapter, as a
> single read of the platform coin does.
>
> Test rows T35.80 and T35.81 of chapter 35.

## 64.9 Baseline Verifications

**V64.1** This chapter replaces behavior that is this repository's own: the
suspension schedule shared by chapters 38 and 39 and its figures. Which
sentences of those chapters it amends is listed in their status notes.

## 64.10 External References

- RFC 9110, *HTTP Semantics*, sections 10.2.3 (`Retry-After`) and 15 (status
  codes).
- JSON-RPC 2.0 Specification, section 5.1 (error object).

## 64.11 Provenance Footer

- *Inputs:* the maintainer decisions of 2026-12-15 on node health; this
  repository's own tree and chapters 35, 38, 39, 45 and 51; the public
  specifications of §64.10.
- *Permitted-input classes used:* R1/R2 (the project's own tree); R4 (public
  specifications).
- *Sibling-allowlist consultations:* none.
- *Forbidden corpus:* not consulted.
- *Clean-side addition of 2026-12-19 (PR #677):* the status note after D64.3
  (`node_status` for the EVM family) and the test row T64.9.
  Reloaded-original; it records the maintainer's decision of 2026-12-19 and
  rests on chapters 35 and 51 and on this repository's code. The forbidden
  corpus was not consulted, and no sentence of the chapter was changed.
- *Clean-side addition of 2026-12-21 (PR #687):* the status note after the
  note of 2026-12-19 after D64.3 (the filter route in `node_status`) and the
  test row T64.10. Reloaded-original; it rests on chapters 17 and 35 and on this
  repository's code. The forbidden corpus was not consulted, and no
  sentence of the chapter was changed.
- *Clean-side addition of 2026-12-23:* the status note after the note of
  2026-12-21 after D64.3 (a failed log probe in `node_status`). Reloaded-original;
  it rests on chapter 35 (status note of 2026-12-23 after T35.62) and on this
  repository's code. The forbidden corpus was not consulted, and no sentence
  of the chapter was changed.
- *Clean-side addition of 2026-12-26:* the status note after the note of
  2026-12-23 after D64.3 (request counts in `node_status`). Reloaded-original;
  it rests on chapter 35 (status note of 2026-12-26 after T35.67) and on this
  repository's code. The forbidden corpus was not consulted, and no sentence
  of the chapter was changed.
- *Clean-side addition of 2027-01-01 (a maintainer decision of 2027-01-01):*
  the status note after the note of 2026-12-26 after D64.3 (which node the
  grouped reads use). Reloaded-original; it rests on chapter 35 (status
  note of 2027-01-01 after T35.78) and on this repository's code. The
  forbidden corpus was not consulted, and no sentence of the chapter was
  changed.
