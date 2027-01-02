# Plan: a node-wide outbound proxy (every connection of the node through one SOCKS5 proxy)

**Status:** planning (design input; no code, no CRD chapter yet) — **Last reviewed:** 2027-01-02

> **Context.** A wallet that embeds the node and has its own Tor client asked that, when its user
> connects through Tor, every connection the node makes go through that client as well, with no
> direct connection when the client is unavailable. The request came with the design of an external
> funding backend (plan `external-funding-backend.md`). The maintainer
> decided on 2026-12-30 that the proxy is a plan of its own and comes first: it is a node-wide
> feature that any wallet or operator can use, it can be built and tested without any funding
> backend, and with it the funding plan no longer needs a relay of the node's chain connection.
>
> **Shape.** One optional setting at start names a SOCKS5 proxy. With it set, every outbound
> connection of the node goes through the proxy, names are passed to the proxy unresolved, and a
> connection that cannot go through the proxy is not made. The node itself chooses no destination
> and filters none: it passes to the proxy the hosts it already has (from its configuration, from
> activation requests and from peer exchange), and the proxy, which belongs to the embedding
> program, decides what it forwards.
>
> **Confirmed by the requesting wallet on 2027-01-02:** the proxy is built apart from the funding
> backend, and the relay is dropped; the wallet filters destinations in its own proxy; TLS and the
> rule that no connection is made outside the proxy stay in the node; an estimate of the clock skew
> from the embedding program is deferred. For a server without TLS, rule 7 keeps today's
> acceptance; the wallet is asked to confirm that this is what it meant.
>
> Nothing here is scheduled for a release.

## What it is for, and what it is not

- **For:** hiding the device's network address from peers and coin servers, and keeping the node's
  traffic on the transport the user chose in the embedding program (Tor through Arti in the first
  case, any SOCKS5 front in general).
- **Not for:** hiding what the node publishes. Orders, swap messages and transactions still carry
  public keys and addresses. The proxy changes the path of a connection, not its content.
- **Not a filter.** Which destinations a proxy forwards (local and private addresses, a full node on
  the same machine) and whether it accepts servers without TLS are the decisions of whoever runs the
  proxy. The node keeps its current rules for both (see "Rules" items 6 and 7).

## What exists today

Read at `dev` 6f970678b. Paths are under `mm2src/`.

- **No proxy support of any kind.** No SOCKS or HTTP proxy setting exists.
- **One resolver for most connections by name** (`common/dns_resolver.rs`, CRD ch.45 §45.6B, R45.6B.9).
  It serves five dial points:
  1. the peer-to-peer transport (`mm2_p2p/src/resolving_transport.rs`, TCP and WebSocket);
  2. the names of peer exchange. Peer exchange looks a received name up itself, keeps only the IPv4
     answers, looks the name up again at most every 30 minutes, and then drops every address that is
     not globally routable unless `p2p_allow_private_addresses` is set (`mm2_p2p/src/peers_exchange.rs`;
     CRD ch.28 R8c items 7 and 8);
  3. the shared HTTP client (`common/wio.rs`, `http_connector`, `https_connector`), which carries EVM,
     TRON, Solana, NFT providers, UTXO native node RPC, the coins-configuration fetch and the price
     sources, and the Tendermint RPC client;
  4. Electrum over TCP and TLS (`connect_tcp`);
  5. lightwalletd (through the shared HTTP connector).

  These are the points where "resolve, then open a TCP connection" is replaced by "ask the proxy".
  TLS stays end to end in the node. It is not a swap of the resolver alone: the HTTP connector of
  the shared client resolves and then dials the address itself, so proxy mode needs a connector of
  its own under the TLS layer and the gRPC client, and the peer-to-peer transport needs an inner
  transport that dials through the proxy in place of its TCP dial.
- **Outside the resolver** (R45.6B.9, last paragraph): Sia, the WalletConnect relay, Lightning peer
  addresses and the address conversion of the statistics method still use the system resolver.
  Lightning dials peers by socket address through its own networking crate
  (`coins/lightning/ln_p2p.rs`). The statistics method converts a node's address with a system
  lookup (`mm2_main/src/lp_stats.rs`, `lp_network.rs`).
- **Local device transports** (the hardware wallet over USB, and its emulator over UDP on the same
  machine) are not network connections and are outside this plan.
- **UDP:** the clock check sends NTP over UDP (`mm2_main/src/lp_clock_check.rs`, §45.6C), and the
  resolver's own DNS queries use UDP with a TCP retry (`common/dns_resolver/wire.rs`). A SOCKS5 proxy
  in front of Tor carries neither.
- **A light node never listens.** Only the relay node types call `listen_on`; a node embedded in a
  wallet dials out only. Inbound connections over the proxy are therefore not needed.
- **The clock check can already be off:** `ntp_servers` set to `[]` turns it off (R45.6C.9), as in
  the browser build. With it off, the peers' check of each other's clocks still applies (CRD ch.28
  RP2: a peer whose clock differs by more than the limit is disconnected).

## Rules (proposal; the CRD chapter will bind)

1. **The setting.** A start-configuration key (name set in the chapter, for example
   `outbound_proxy`) with the proxy's address and, optionally, a user name and a password
   (RFC 1928, RFC 1929). Absent means no proxy and no change of behavior. An invalid value stops the
   node at start with a configuration error, like `dns_resolver` (R45.6B.2).
   - The credentials arrive with the start configuration, through the same channel that already
     carries the configuration and the seed. They are never written to the log, and an RPC answer
     never shows them.
   - The setting is fixed for the node's lifetime. To change it, the embedding program stops the
     node and starts it again (with the stop modes of the funding plan, item E10,
     if it wants to wait for running swaps first).
2. **Every outbound connection through the proxy.** The five dial points above, plus every path that
   today uses the system resolver or dials by socket address, are routed through the proxy. A path
   that is not routed yet is refused in proxy mode with an error that names the mode: in the first
   delivery this is expected for Lightning and for the statistics method's address conversion, and
   possibly for Sia and the WalletConnect relay (decided in P1 after a closer look at each).
3. **Names go to the proxy.** A connection by name sends the name to the proxy (SOCKS5 domain-name
   address type), `.onion` names included. The node makes no DNS query of its own in proxy mode:
   the resolver of §45.6B is not used for any connection, and the `dns_resolver` setting has no
   effect (the start log says so once). IP literals, for example from peer exchange, are passed to
   the proxy as addresses.
   - *Peer exchange* in proxy mode does not look a received name up. It keeps the name, within the
     bounds of R8c item 7 (the number of queued names and of name records), and dials it as a name
     through the proxy. The check of R8c item 8 (globally routable, unless
     `p2p_allow_private_addresses`) applies to IP literals only, as today; a name is not checked,
     since only the proxy resolves it. CRD ch.28 gets a status note at R8c.
   - With `p2p_resolve_peer_hostnames` set to `false` (R8c item 10) the node skips every received
     name in proxy mode as well, and dials none.
4. **Fail closed.** When the proxy is unavailable, or refuses a connection, the connection fails.
   There is no direct connection and no fallback to another transport. This stays the node's rule,
   since only the node opens its connections. The node's existing health tracking and failover
   between a coin's servers work as today, within the proxy; when every server of a coin fails
   through the proxy, the operation fails.
5. **No UDP.** The clock check is off in proxy mode (as with `ntp_servers` `[]`). An explicit
   non-empty `ntp_servers` together with the proxy setting is a configuration error at start, so
   that an operator does not believe the check runs. The peers' clock check of ch.28 RP2 still
   applies. A later version may take a clock-skew estimate from the embedding program; that is not
   part of this plan.
6. **Destinations are not filtered.** The node passes to the proxy every host it would connect to
   today: from the start configuration, from activation requests, from the coins file and from peer
   exchange, loopback and private addresses included. Whether the proxy forwards them is the
   proxy's decision. The node's existing rules on received peer addresses stay as they are for IP
   literals (rule 3).
7. **TLS rules unchanged.** A server that the node accepts without TLS today (for example a plain
   `http://` lightwalletd server, or an `.onion` server whose service already encrypts the stream)
   is accepted in proxy mode as well; a server that needs TLS today still needs it. TLS, its
   server-name indication and its certificate check stay in the node, end to end. The node adds no
   refusal of its own for servers without TLS in proxy mode; an embedding program that wants only
   TLS servers gives the node only such servers.
8. **Light nodes only.** A relay node type with the proxy setting is a configuration error at start,
   since a relay listens and a SOCKS5 proxy carries outbound connections only.
9. **Visible.** The node's status answer (the RPC is chosen in P1) says that proxy mode is on, with
   the proxy's address and without the credentials, so that a user can see which transport the node
   uses.
10. **Native builds only.** The browser build opens no sockets of its own; its traffic is the
    browser's matter.

## Open points for the design pass

- **O1. Isolation by credentials.** A proxy in front of Tor can give different circuits to different
  credentials. The node could use one credential for everything (simplest; the embedding program
  already separates the node's traffic from its own), or derive variants of the user name per
  purpose (peer-to-peer apart from each coin's servers), so that one exit cannot link them. The
  first delivery uses one credential; per-purpose variants are decided after the first lab rows.
- **O2. Sia and the WalletConnect relay.** Routed in the first delivery, or refused in proxy mode
  until they are (rule 2). Decided in P1 from the size of each change.
- **O3. Timeouts.** A connection through Tor takes longer than a direct one. Whether the connect
  timeouts of the clients (Electrum, lightwalletd, peer-to-peer, HTTP) need a longer value in proxy
  mode is measured in the lab rows, not guessed.
- **O4. The SOCKS5 client.** A small implementation of our own (RFC 1928 with the domain-name
  address type and RFC 1929) or a maintained crate, after a license check. Decided in P2.
- **O5. Peer-exchange names.** Rule 3 dials them as names through the proxy. That has a cost: R8c
  checks the addresses a received name resolves to, because a received name can resolve to an
  address that is not globally routable, and in proxy mode the node cannot check it: only the proxy
  resolves the name. Whether such an address is reached is then the proxy's decision (rule 6). The
  alternative is to drop received names in proxy mode and keep only IP literals; it loses the peers
  that announce only a name. Confirmed or changed in P1.

## Work packages

Sizes are estimates in working days of implementation and tests, without review, gate and lab time.

| # | Work package | Size |
|---|---|---|
| P1 | CRD chapter (independent work of this project, next free number when written) with the rules above, a status note at ch.45 §45.6B and §45.6C, the list of every outbound path and its routing, the answers to O2 | 3 to 4 |
| P2 | SOCKS5 client with credentials and the domain-name address type; tests against a stub proxy (accepted, refused, authentication failed, proxy gone) | 2 to 3 |
| P3 | The five dial points through the proxy: a connector of its own for the shared HTTP client, the Tendermint client and lightwalletd (under the TLS layer and the gRPC client; the return type of `http_connector` changes for its users in the Tendermint client, the shielded coin's wallet database and `wio`); an inner transport for peer-to-peer (TCP and WebSocket) that dials through the proxy; peer exchange by name (rule 3); Electrum | 6 to 9 |
| P4 | Start rules: the setting, the clock check off, no resolver, relay types and unrouted features (Lightning, the statistics method's lookup) refused, the status answer | 2 to 3 |
| P5 | A test that runs the node in proxy mode with a stub proxy and stub servers on the loopback address, and fails if any client reaches a stub server directly | 2 to 4 |
| P6 | User and integrator document; lab rows with a real Tor client (Electrum, lightwalletd with `.onion` and TLS servers, peer-to-peer, one swap) | 1 to 2, lab not sized |

Total P1 to P6: about 16 to 25 days. P1 comes first.

## Conditions of the first delivery

- Without the setting, nothing changes.
- With the setting, no connection of the node leaves except through the proxy, and the P5 test shows
  it for every routed client.
- No DNS query and no NTP query leaves the node in proxy mode.
- Swap wire formats do not change; a counterparty cannot tell that the node uses a proxy.

## Alternatives considered

- **A transport provided by the embedding program** (the program opens every stream for the node,
  through callbacks across the library boundary). Not chosen: asynchronous byte streams across the C
  boundary, with back-pressure and cancellation, would be a second way to connect for every client
  in the node, kept for one host. A SOCKS5 front gives the same result, works for every wallet and
  for operators, and Arti can serve it inside the wallet's own process on every platform.
- **A relay of the node's chain calls in the host** (way B of the first draft of the funding plan).
  Dropped with this plan: with a proxy, the node keeps its own servers, and its rule of agreement
  between two servers (CRD ch.51 R100) stays as it is.
- **System-level Tor or VPN, nothing in the node.** Possible today and unchanged, but the node cannot
  tell whether it is in place: a full-tunnel VPN carries NTP and DNS, a SOCKS-only system proxy
  carries neither, and on mobile the app cannot require either.
- **Filtering destinations in the node** (refusing local and private addresses, or plaintext servers,
  in proxy mode). Not chosen: the proxy belongs to the embedding program, which can enforce such a
  policy itself and knows which local services its user trusts.

## Risks

- A path added later that opens a connection without the proxy would break the promise silently.
  The P5 test and the list of outbound paths in the chapter are what keep this in view; a new client
  must be added to both.
- Public servers that block or challenge Tor exits make a coin unusable in proxy mode; the server
  lists are the embedding program's and the operator's choice.
- With the clock check off, a wrong device clock is found only by the peers' check, which
  disconnects peers but does not tell the user that the fault is on the device.
- A proxy that goes down after the node's payment of a swap is sent leaves the swap waiting for the
  chain, as any lost connection does (the stage table of the funding plan). The remedy is the proxy
  coming back, or watchers, never a direct connection.
