# Plan: shielded broadcast watch (two servers, visibility checks, resend until mined)

**Status:** planning — **Last reviewed:** 2026-12-31

> **Context:** on 2026-12-30, two shielded transactions sent in light mode (a swap payment and a
> withdrawal, both ARRR) were accepted by a lightwalletd server. The server answered success with the
> matching transaction identifier. Neither transaction was mined, and both expired. The node then
> released their notes as designed, and the funds came back. The cause was not found. Three things
> were checked afterwards and found sound: the chain had no reorganization near either send, the
> server was not behind the chain, and the path to the server's node was intact.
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

## What a server answers to a resend

Measured on 2026-12-31 (ARRR mainnet, three servers):
- A transaction still in the server node's mempool: success (code 0) with the identifier.
- A fully shielded transaction after it was mined: a refusal, `-26` with a duplicate-nullifier
  reason.

Read from the Pirate node's source (`sendrawtransaction` in `src/rpc/rawtransaction.cpp`, and the
mempool checks), not measured:
- On a resend of a transaction already in its mempool, the node announces it to its peers again.
- A real conflicting spend gets the same duplicate-nullifier refusal as a mined transaction.

So a server's answer cannot tell "already known" from "first accepted", or "mined" from "in
conflict". Whether a server has the transaction is decided only by asking it for the transaction
(`GetTransaction`): height 0 means it is in that server's mempool, a higher height means it is in a
block.

## Decisions (maintainer, 2026-12-31)

1. **Always two servers at once.** Every own shielded send goes to two admitted servers at the same
   moment, chosen in the order of R39.11.31. *Privacy cost: today one server learns which
   transaction the node's IP address sent. With this plan every admitted server learns it.* In detail:
   - two servers get the transaction itself at the send;
   - every other admitted server gets its identifier in the visibility checks of decision 2;
   - a third server gets the transaction at +60 s if no other server shows it;
   - every admitted server gets it with each 5-block resend.

   The section "Privacy" below says what a user who cares about this can do. RELOADED_VS_GLEEC and
   the changelog state the same cost.
2. **Visibility checks:** `GetTransaction` on the admitted servers the transaction was **not** sent
   to, at +15 s, at +60 s, and then once per block.
3. **Not seen elsewhere by +60 s:** the node also sends the transaction to the next admitted server,
   and sends it again to the first two.
4. **Resend every 5 blocks:** from the block of the send on, every 5 blocks the node sends the
   transaction to every admitted server, until it is mined or the tip passes its expiry height. With
   the 40-block expiry this means at most 8 resends.
5. **The server that answered is named** in the broadcast log line, in host-only form (R39.11.29).
6. **One watch per own send**, for swap sends (payments, fees, HTLC spends and refunds) and for
   withdrawals. A restart resumes the watch from the own-send record, and withdrawals are kept in
   that record too.
7. **"Known" is decided only by `GetTransaction`**, never by an answer's code or text.
8. **No deeper anchor now.** The anchor stays at the wallet's highest scanned block, with one
   confirmation for a spent note. This is revisited if a loss recurs and its cause points there.

## Design

**What is watched.** The node's own shielded transactions are watched: those it built, and those
given to `send_raw_transaction` that spend the wallet's notes (the ones the wallet database records
today). Other bytes given to `send_raw_transaction` are sent as today, to one server, with no watch.
There is one watch per transaction identifier. A swap recovery's resend of recorded bytes (CRD ch.51
R117) is sent through the same send. If a watch exists for that identifier, the resend joins it; if
not, it starts one. So two watches never resend the same transaction.

**Send (replaces the single send of R39.11.4 for own shielded transactions).**
- The bytes go to the first two admitted servers in the order of R39.11.31, in parallel.
- The first acceptance returns success at once; the send does not wait for the slower answer. The log
  line names the server that accepted.
- If the slower answer is a refusal, a warning names that server and its answer, scrubbed as in
  R39.11.30. The send stays a success, and the watch runs.
- Both refuse → the broadcast fails as today. The error carries the refusal of the server that comes
  first in R39.11.31 order (R39.11.4), the failure log line names both refusals, and no watch starts.
- A transport failure on one of the two → the next admitted server takes its place (R39.11.3).
- With only one admitted server, the send goes to that one.

**Watch (after a successful send).**
- Visibility: decisions 2 and 3. If no admitted server is left that the transaction was not sent to,
  visibility cannot be shown. That counts as "not seen", so the +60 s resend to the same servers
  still happens, and decision 4 follows.
- The height that drives the 5-block cadence and the expiry end is the wallet database's target
  height (its scanned height plus one). Today's release of expired notes uses the same read, so the
  watch ends exactly when the notes are released.
- Mined: the watch ends when the wallet's own scan finds the transaction in a block, which is the
  confirmation logic of today. A server that reports a height above 0 is logged, but does not by
  itself end the watch.
- Expiry: the watch ends when that height passes the transaction's expiry height. Nothing is sent
  after that, and the existing expiry handling releases the notes.
- Answers to resends: code 0 counts as taken. A refusal is logged at info level, because `-26` is
  expected after mining, and it does not end the watch.
- Restart: the watch resumes for every own-send record whose expiry height has not passed and that
  the wallet has no mined record of.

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
   - no server left to ask, and a check that times out (both count as "not seen");
   - resends every 5 blocks;
   - mined;
   - expired;
   - a restart in the middle;
   - a recovery resend that joins an existing watch;
   - foreign bytes given to `send_raw_transaction`, which are not watched.
5. **Lab rows:** one ARRR withdrawal and one ARRR swap with three admitted servers. The log must show
   two servers at the send, the visibility lines, and the end of the watch at mining. One forced case,
   in which no other server shows the transaction, must show the +60 s step and the 5-block resends.
6. **Documents:** a status note in CRD ch.39 §39.11 (the send rule and the watch, Reloaded-original),
   the RELOADED_VS_GLEEC entry, and the changelog.

Size: step 1 about half a day; steps 2–4 three to five days with tests; step 5 one lab day.

## Privacy

**What the servers learn.** Decision 1 lists it: with this plan, every admitted server can link the
node's IP address to each of its shielded transactions.
- In a withdrawal between shielded addresses, the amounts, addresses and memos stay shielded.
- A swap payment, spend or refund has a transparent HTLC side whose address and amount are public on
  chain, so the servers can link those to the node's IP address.
- Fees and transaction sizes are public.

**How a user can hide the IP address today.**
- **A system-wide VPN** carries every connection of the node, including its DNS queries when the VPN
  carries DNS. The servers then see the VPN's address. The VPN provider sees which servers the node
  connects to; the content of a TLS connection stays hidden from it.
- **Tor at the system level** covers the node in the same way. Examples are a Tor app in VPN mode on
  a phone, or a gateway that sends all traffic through Tor. The public lightwalletd servers are then
  reached through a Tor exit, and TLS stays end to end in the node. This was not tested against the
  ARRR servers, and a server that refuses Tor exits cannot be reached that way.
- **A wallet application with its own Tor client** covers its own connections only, not the
  connections of the node it embeds. The node has no proxy setting today. The planned node-wide
  outbound proxy (PR #766, not merged, nothing built) proposes one: a SOCKS5 proxy for every outbound
  connection, the lightwalletd connections included, with names sent to the proxy and no DNS query
  of the node's own. Until that work lands, only a system-wide VPN or Tor covers the node.
- **Onion servers:** the coins file lists no `.onion` lightwalletd server for ARRR, and none was found
  published on 2026-12-31.
- **One exit for all servers:** through a single Tor circuit, every server sees the same exit
  address. The servers could then link the node's sends to each other, but not to the node's IP
  address. Separate circuits per server are a question for the proxy work (its open question O1).

**Latency through Tor or a VPN.** A connection through Tor typically takes longer to build, and each
request takes longer than a direct one (not measured for this plan). The +15 s and +60 s checks are
expected to leave room for that. A check that fails or
times out counts as "not seen", like the case without a server to ask. The worst case is therefore one
early send to a further server, never a missed resend. Longer connect timeouts in proxy mode are an
open question of the proxy work (O3).

## Not in this plan

- Native mode: activation is refused in this release.
- The browser build: it has no own-send record.
- A deeper anchor (decision 8).

## Parity

GLEEC KDF in light mode broadcasts a shielded transaction over its Electrum servers, not over
lightwalletd. It sends to one server at a time, and the first reply ends the broadcast, whether that
reply is an acceptance or a refusal. Only when every connection has failed at the transport level
does it send to all servers in parallel. It never sends the transaction again, and it does not
recognize an "already known" answer. After a broadcast it looks the transaction up with
`GetTransaction` a few times, but only to make later shielded builds wait for it.
Everything in this plan is therefore a Reloaded addition. Nothing changes for peers, and no
compatibility switch is needed.
