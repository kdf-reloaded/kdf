# Plan: shielded broadcast watch (two servers, visibility checks, resend until mined)

**Status:** planning — **Last reviewed:** 2026-12-31

> **Context:** on 2026-12-30, two shielded transactions sent in light mode (a swap payment and a
> withdrawal, both ARRR) were accepted by a lightwalletd server. The server answered success with the
> matching transaction identifier. Neither transaction was mined, and both expired. The node then
> released their notes as designed, and the funds came back. The cause was not found. A chain
> reorganization, a server behind the chain, and a broken path to the server's node were ruled out.
> Nine further test sends on 2026-12-31 all spread to other servers within 3–31 s and were mined. This
> plan makes the node robust against such a loss whatever its cause: the node no longer relies on a
> single server's node to pass its own transaction on to the network.

## Goal

Every shielded transaction of the node's own reaches more than one server, and the node keeps
sending it until it is mined or can no longer be mined. The swap protocol, the wire format and the
transaction bytes do not change. Only the light-mode backend's broadcast and what the node does after
a send change.

## Current state (dev, 2026-12-31)

- `SendTransaction` is sent to the first admitted server; on a transport failure the next server is
  tried (CRD ch.39 R39.11.3). The first acceptance ends the broadcast, and a service-level refusal
  ends it at once (R39.11.4). The success log line does not name the server.
- After a send, nothing sends the transaction again. The exception is the recorded-bytes resend of an
  HTLC spend or refund in a swap recovery (CRD ch.51 R117).
- In light mode, the node keeps the bytes of its own swap sends in the own-send record until their
  expiry height (R39.11.26a). A withdrawal sent through `send_raw_transaction` is not kept there.
- A shielded transaction expires 40 blocks after its target height. When the tip passes that height,
  its notes are released (the wallet database's test and the in-flight map agree on the boundary).
- `send_raw_transaction` refuses bytes that the wallet database holds as mined. Bytes of an unmined
  transaction are sent as usual.

## What a server answers to a resend (measured 2026-12-31, ARRR mainnet, three servers)

- A transaction still in the server node's mempool: success (code 0) with the identifier. The node
  then announces it to its peers again.
- A fully shielded transaction after it was mined: a refusal, `-26` with a duplicate-nullifier
  reason. A real conflicting spend gets the same answer.

So a server's answer cannot tell "already known" from "first accepted", or "mined" from "in
conflict". Whether a server has the transaction is decided only by asking it for the transaction
(`GetTransaction`): height 0 means it is in that server's mempool, a higher height means it is in a
block.

## Decisions (maintainer, 2026-12-31)

1. **Always two servers at once.** Every own shielded send goes to two admitted servers at the same
   moment, chosen in the order of R39.11.31. *Privacy cost: the operators of two servers see the
   node's IP address with every send, instead of one.* RELOADED_VS_GLEEC states this.
2. **Visibility checks:** `GetTransaction` on the admitted servers the transaction was **not** sent
   to, at +15 s, at +60 s, and then once per block.
3. **Not seen elsewhere by +60 s:** the node also sends the transaction to the next admitted server,
   and sends it again to the first two.
4. **Resend every 5 blocks:** from the block of the send on, every 5 blocks the node sends the
   transaction to every admitted server, until it is mined or the tip passes its expiry height. With
   the 40-block expiry this means at most about 7 resends.
5. **The server that answered is named** in the broadcast log line, in host-only form (R39.11.29).
6. **One watch per own send**, for swap sends (payments, fees, HTLC spends and refunds) and for
   withdrawals. A restart resumes the watch from the own-send record, and withdrawals are kept in
   that record too.
7. **"Known" is decided only by `GetTransaction`**, never by an answer's code or text.
8. **No deeper anchor now.** The anchor stays at the wallet's highest scanned block, with one
   confirmation for a spent note. This is revisited if a loss recurs and its cause points there.

## Design

**Send (replaces the single send of R39.11.4 for own shielded transactions).**
- The bytes go to the first two admitted servers in parallel.
- At least one acceptance → success. The log line names each server that accepted.
- One acceptance and one refusal → success, plus a warning that names the refusing server and its
  answer, scrubbed as in R39.11.30.
- Both refuse → the broadcast fails as today, with the first server's refusal (R39.11.4), and no
  watch starts.
- A transport failure on one of the two → the next admitted server takes its place (R39.11.3).
- With only one admitted server, the send goes to that one.

**Watch (after a successful send).**
- Visibility: decisions 2 and 3. With no admitted server left that the transaction was not sent to,
  visibility cannot be shown, and the watch relies on decision 4.
- Mined: the watch ends when the wallet's own scan finds the transaction in a block, which is the
  confirmation logic of today. A server that reports a height above 0 is logged, but does not by
  itself end the watch.
- Expiry: the watch ends when the tip passes the transaction's expiry height. Nothing is sent after
  that, and the existing expiry handling releases the notes.
- Answers to resends: code 0 counts as taken. A refusal is logged at info level, because after mining
  `-26` is expected, and it does not end the watch.
- Restart: the watch resumes for every own-send record whose expiry height the tip has not passed,
  and for which the wallet has no mined record. The swap recovery's resend (R117) uses the same
  bytes, and both must not work against each other.

**Logs.**
- One info line per send and resend, with the servers' host names.
- One info line when a server first shows the transaction.
- A warning when no other server shows it at +60 s.

## Steps

1. **(b) Name the answering server.** "broadcast of <txid>: accepted by <host>". A mismatched
   identifier is printed only if it is 64 hexadecimal characters. Small and on its own; it can go
   first.
2. **Keep withdrawals in the own-send record**, from the `send_raw_transaction` path, light mode.
3. **Two servers at once** (the send rules above), with unit tests on the fake transport: both
   accept, one refuses, both refuse, one has a transport failure, only one server.
4. **The watch** (decisions 2–4, 6 and 7, and the stop rules), with unit tests on the fake transport:
   - seen elsewhere at once;
   - never seen elsewhere, which adds the next server at +60 s;
   - resends every 5 blocks;
   - mined;
   - expired;
   - a restart in the middle.
5. **Lab rows:** one ARRR withdrawal and one ARRR swap with three admitted servers. The log must show
   two servers at the send, the visibility lines, and the end of the watch at mining. One forced case,
   in which no other server shows the transaction, must show the +60 s step and the 5-block resends.
6. **Documents:** a status note in CRD ch.39 §39.11 (the send rule and the watch, Reloaded-original),
   the RELOADED_VS_GLEEC entry, and the changelog.

Size: step 1 about half a day; steps 2–4 three to five days with tests; step 5 one lab day.

## Not in this plan

- Native mode: activation is refused in this release.
- The browser build: it has no own-send record.
- A deeper anchor (decision 8).

## Parity

GLEEC KDF in light mode sends a shielded transaction to one server at a time, and the first reply
ends it. It never sends the transaction again, and it does not recognize an "already known" answer.
Everything in this plan is therefore a Reloaded addition. Nothing changes for peers, and no
compatibility switch is needed.
