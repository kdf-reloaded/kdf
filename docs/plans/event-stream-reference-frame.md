# Plan: event streams in the reference frame

**Status:** planning (maintainer decision of 2027-01-02) — **Last reviewed:** 2027-01-02

> **Context.** The node pushes events to a client over `GET /event-stream` (CRD ch.10). Each event
> is a JSON object. This repository's frame is `{"origin", "payload", "error"}` (ch.10 R17). The
> reference sends `{"_type", "message"}` instead, with the prefix `ERROR:` in `_type` for an error
> event. A client written for the reference reads neither member of this repository's frame, so it
> cannot use any of the streams, and several payloads differ as well. Clients that parse only the
> reference frame are in use, a published software development kit among them.
>
> On 2027-01-02 the maintainer decided that every event streamer switches to the reference frame and
> the reference payloads now. No frontend that works with this repository today reads the streams,
> so the switch breaks no current client. A client written for the old frame breaks and needs the
> new one; the release notes list the change under breaking changes.
>
> The CRD rules come first: ch.10 §10.19A (R52 to R68, tests T10.19A.1 to T10.19A.18), with status
> notes in ch.31, ch.51 and ch.55. Their source is two reference readings of 2027-01-02, at the rows
> `v3.0.0-beta` and `v2.6.0-beta`, which agree on everything here. The balance stream's payload is
> decided separately and comes with the HD balance work, which brings its own CRD status note; this
> plan carries the frame for it too.

## Decided (maintainer, 2027-01-02)

- Every streamer takes the reference frame (ch.10 R52) and the reference payloads.
- The direction is the reference wherever a difference affects whether a client written for the
  reference can read the streams.
- The thirteen questions below are answered as recommended.

## What changes

| # | Subject | Reference | This repository today | CRD |
| --- | --- | --- | --- | --- |
| 1 | Frame | `{"_type", "message"}`, one space before the blank line | `{"origin", "payload", "error"}` | R52 |
| 2 | Error events | `_type` is `ERROR:<identifier>` | `error: true` with the plain identifier | R52 |
| 3 | Order-book identifier | `ORDERBOOK_UPDATE:<topic>` | `ORDERBOOK:<topic>` | R53, R61 |
| 4 | Enable for a client that is not connected | refused, `EnableError`, HTTP 400 | succeeds and starts the streamer (only the shutdown-signal streamer refuses) | R55 |
| 5 | Enable when already subscribed | refused, `EnableError`, HTTP 400 | succeeds, no change (only the shutdown-signal streamer refuses) | R55 |
| 6 | Enable error names | `EnableError` 400; `CoinNotFound` 404, `CoinNotSupported` 501, `Internal` 500 | `InitFailed` 500 for four streamers; other names elsewhere | R55 |
| 7 | `stream::disable` errors | `DisableError` 400 | `UnknownClient`, `StreamerNotActive`, `InvalidStreamerId` 400 | R56 |
| 8 | Identifiers `stream::disable` accepts | all eleven forms | nine; not `ORDERBOOK_UPDATE:`, `TASK:`, `DATA_NEEDED:` | R56 |
| 9 | Second connection with a connected id | HTTP 500, first connection kept | replaces the first; its subscriptions are lost | R54 |
| 10 | Configuration | `event_streaming_configuration`; endpoint off without it; CORS default `*` (not taken) | endpoint always on; CORS from `event_stream_access_control`, else `rpccors`, else `http://localhost:3000` | R54 |
| 11 | Disconnect | client and its subscriptions removed | not removed in the code (see Facts) | R54 |
| 12 | Queue per client | 1024 | 256 | R54 |
| 13 | Heartbeat | `config.stream_interval_seconds`, default 5, message `{}`, first event at once | `interval_secs`, default 30, floor 5, message with `status` and `timestamp`, first event after one interval | R57 |
| 14 | Network | first snapshot at once | first snapshot after one interval | R58 |
| 15 | Swap status, legacy swap | `event` is `{"timestamp", "event": {"type", "data"}}` | `event` is `{"type", "data"}` | R59 |
| 16 | Fee estimation, failed estimate | the serialized error object | `{"error": <text>}` | R62 |
| 17 | Shutdown signal | other request members ignored | other request members refused | R64 |
| 18 | Task status events | sent to the `client_id` of every `task::<name>::init` | not sent | R65 |
| 19 | Data request event | sent to every connected client | reaches no client (see Facts) | R66 |
| 20 | Browser build | events posted to a shared worker | no delivery | R67 |

Unchanged in payload: order status (R60), order book apart from its identifier (R61), transaction
history (R63). What stays this repository's own is listed in ch.10 §10.19A.6.

## Facts

- The reference readings also read this repository's code beside the chapter and noted three gaps.
  They are to be checked before acting: a client is never removed when its connection ends,
  although ch.10 R18 requires it (row 11); an enable for a client id with no connection starts a
  streamer that `stream::disable` cannot stop (row 4); the data-request event is published only to
  subscribed clients, and no client can subscribe to it (row 19).
- ch.10 R1 says "five names" and lists six. The count is fixed when that rule is next amended.

## Answered questions (maintainer, 2027-01-02)

The maintainer accepted every recommendation below on 2027-01-02. Each question names the CRD rule
that binds the answer.

1. **Heartbeat request, default and floor (R57).** Recommended: accept
   `config.stream_interval_seconds` with default 5, as the reference; also accept a missing `config`
   and keep `interval_secs` as an alias, which costs a reference client nothing; raise an interval
   below 1 second to 1 second, instead of the present floor of 5, so that a zero value cannot make
   the node send without pause. Message `{}`.
2. **Error names and statuses (R55, R56).** Recommended: the reference names and statuses everywhere,
   HTTP 400 where this repository answers 500 today. The texts in `error_data` stay this
   repository's own.
3. **Refusing an enable for a client that is not connected, or a repeated enable (R55 item 3).**
   Recommended: refuse both, as the reference. It also closes the gap of row 4. A client that
   enables before it connects has to connect first; no known client does that.
4. **A second connection with an id that is already connected (R54 item 2).** Recommended: refuse
   it with HTTP 500 and keep the first, as the reference. Replacing the first connection, as today,
   loses its subscriptions without notice, which is worse for every client. A client whose old
   connection has not been noticed as closed yet is refused until it is; it can connect with another
   id.
5. **Configuration key and CORS default (R54 item 1).** Recommended: read
   `event_streaming_configuration`. When it is present, its `access_control_allow_origin` applies,
   `*` when that member is absent, exactly as at the reference. When the key is absent, keep the
   endpoint on and keep this repository's present CORS order. A node configured for the reference
   then behaves as the reference, and an existing configuration keeps working.
   *Changed by the maintainer later on 2027-01-02:* when `access_control_allow_origin` is absent,
   this repository's present CORS order applies even with the key present, and `*` only when the
   operator sets it (R54 item 1). A native client is not affected; a browser client served from
   another origin needs the origin set.
6. **Legacy swap event wrapper (R59).** Recommended: send `{"timestamp", "event"}`, the saved-event
   object, as the reference. The redaction of ch.51 §51.6I stays and applies to the inner event.
7. **Task status events (R65).** Recommended: build them, as their own step after the frame (step 5
   below). Without them, a client that follows an activation or a withdrawal through events, and does
   not poll `task::<name>::status`, waits forever.
8. **Browser worker (R67).** Recommended: defer, as ch.10 D1 is today. No browser client of this
   repository reads streams, and the browser build has larger gaps first (plan
   [`browser-build-gaps`](browser-build-gaps.md)).
9. **First event at once for the heartbeat and the network stream (R57, R58).** Recommended: yes, as
   the reference. The first heartbeat goes out after the starting client's subscription is recorded,
   so that this client receives it.

Smaller points; they affect no client that reads correctly:

10. **Queue of 1024 events per client (R54 item 4).** Recommended: take 1024.
11. **Failed fee estimate as the serialized error object (R62).** Recommended: take it. A client that
    reads `message.error` as a text still finds one.
12. **Shutdown-signal request with other members (R64).** Recommended: ignore them, as the reference.
13. **`Connection: keep-alive` header (R54 item 5).** Recommended: keep it; no client sees it.

## Steps

Step 0 is documentation. The streaming code is then implemented anew from the CRD text (maintainer
decision of 2027-01-02): steps 1 to 3 are one new implementation of the event-stream substrate and its
streamers, and steps 4 and 5 follow on it.

0. **CRD and plan.** ch.10 §10.19A with its three pointer notes, status notes in ch.31, ch.51 and
   ch.55, this plan; a Dirty Gate pass on the CRD text.
1. **Frame, identifiers and errors** (rows 1 to 3, 6 to 8). One change for every streamer: the wire
   frame, the `ERROR:` prefix, the order-book identifier, the error names and statuses of enable and
   disable, and the identifiers `stream::disable` accepts. Breaking for a client of the old frame;
   first entry under breaking changes in the release notes. The balance streamer takes the frame in
   the same step; its payload is the HD balance work's.
2. **Connections** (rows 4, 5, 9 to 12). Enable refusals, the second connection, removal at
   disconnect, the configuration key, the queue.
3. **Payloads** (rows 13 to 17). Heartbeat request and message, first events at once, the legacy
   swap wrapper, the failed-estimate error event, the shutdown-signal request.
4. **Data request delivery** (row 19).
5. **Task status events** (row 18). Closes ch.55 D55.1.
6. **Documents outside the CRD.** `docs/GLEEC_COMPATIBILITY.md` (a row for the stream frame and the
   points that stay this repository's own), `docs/API_REFERENCE_DEVIATIONS.md`,
   `docs/reloaded-rewrite/UPSTREAM-PARITY-GAPS.md`, `docs/reloaded-rewrite/rpc-method-census.md`, and
   `docs/OPERATOR_QUICKSTART.md` (set `access_control_allow_origin` to the integrator's own origin).
   Each code step updates the rows it changes.

## Tests

ch.10 T10.19A.1 to T10.19A.18. T10.19A.1 replaces T5. Every existing streaming test that reads
`origin`, `payload`, `error`, `ORDERBOOK:` or an old error name is moved to the new form in the step
that changes it.

## Effort

| Step | Days |
| --- | --- |
| 1–3 New implementation: frame, identifiers, errors, connections, payloads | 7–10 |
| 4 Data request | 0.5 |
| 5 Task status events | 2–3 |
| 6 Documents | 0.5–1 |

About 11–15 days of work, plus reviews.

## Risks

- **A client of the old frame.** It stops reading events after step 1. None is known; the release
  notes name the change.
- **The balance stream.** Its payload is being reworked in the HD balance work. Both touch the same
  streamer; step 1 is coordinated with that work so that one of the two merges first and the other
  follows on it.
- **Refusals (question 3).** A client that relied on enabling before connecting breaks. None is
  known.
- **Who can connect.** The endpoint has no authentication (ch.10 D3), and the CORS value is `*` only
  when the operator sets it (question 5). An integrator whose client runs in a browser sets
  `access_control_allow_origin` to its own origin; the documents of step 6 say so.
- **Task events to client 0 (R65).** A client connected with id 0 receives the events of every task
  started without a `client_id`, as at the reference.

## Not in this plan

- The browser delivery (row 20), deferred by the answer to question 8.
- Replay of earlier events to a client that reconnects (ch.10 D4).
- Authentication per client and rate limits (ch.10 D3).
