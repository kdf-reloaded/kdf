# Network Configuration

KDF-Reloaded supports multiple network identifiers (netids). Each netid has its own
fee parameters, discount rules, and (optionally) seed nodes compiled into the binary.
Production networks are always available. Test-only networks are compiled in only when
the `regtest-netid` Cargo feature is enabled.

The `"netid"` field in MM2.json is **required**. If omitted or set to an unsupported
value for the active build, the application will refuse to start and print the list of
supported networks.

## Supported Networks

Both production networks are supported side by side in one binary, and each uses its own
fee rules. Netid 8762 stays usable in KDF Reloaded: the upstream v3.0 releases name it a
retired identifier and refuse to start on it, and KDF Reloaded does not. Netid 6133 is the
GLEEC network, upstream's default since v3.0, with a 2% trading fee (1% with GLEEC on one
side of the pair). See the README for why the project keeps both.

### netid 8762 — AtomicDEX (Komodo)

The original AtomicDEX network.

| Parameter | Value |
|---|---|
| Base DEX fee rate | 1/777 (~0.129%) |
| Discounted tickers | KMD |
| Discounted fee rate | 9/7770 (~0.116%, 10% discount) |
| Minimum fee | Taker coin's minimum transaction amount (no additional network floor) |
| Burn | KMD taker only — three ranges on the dust-floored total: at or below dust, a single fee output for exactly dust; above dust with a 75% share at or above dust, a 75%/25% fee/OP_RETURN split; otherwise a fee output of exactly dust and an OP_RETURN burn of the remainder |
| No-fee waiver key | `0369aa10c061cd9e085f4adb7399375ba001b54136145cb748eb4c48657be13153` — a taker whose taker-coin swap public key equals this value pays no DEX fee, on both swap protocols, independently of the burn setting above |
| Version-two no-fee tickers | None — a version-two swap pays the same dex fee as a legacy swap of the same pair, also with KMD |
| Hardcoded seed nodes | None — provide `"seednodes"` in MM2.json |

**Operator note:** a node on netid 8762 has no default seed nodes. Without `"seednodes"` in
MM2.json (or `"i_am_seed": true`) it starts but finds no peers (found in swaplab testing,
2026-10-26). See [Seed Nodes](#seed-nodes).

Swap fee behavior on this network is pinned to the `v2.6.0-beta` compatibility
reference. Non-KMD takers keep the standard single-output fee transaction. For
a KMD taker, the exact split is dust-aware, not a flat 75/25: a 0.01 KMD trade
converts to a 1,000-base-unit fee output and a 158-base-unit OP_RETURN output,
matching a `v2.6.0-beta` node on the wire (issue #11) — not the 868/289 an
earlier revision of this project produced.

A version-two swap with `KMD` on either side pays the same dex fee as a
legacy swap of the same pair: the discounted rate, with the split above.
The `v2.6.0-beta` reference carries no dex fee for such a version-two swap.
This project does not follow it, since version-two swaps run only between
KDF Reloaded nodes and one fee rule serves both versions (CRD
ch.16, status note of 2027-01-01 after R12B). A taker whose key is the
waiver key still pays no dex fee.

### netid 6133 — GLEEC DEX

The GLEEC decentralized exchange network.

| Parameter | Value |
|---|---|
| Base DEX fee rate | 2/100 (2%) |
| Discounted tickers | GLEEC |
| Discounted fee rate | 1/100 (1%, 50% discount) |
| Minimum fee | Taker coin's minimum transaction amount (no additional network floor) |
| Burn | Disabled — all takers use a single standard fee output |
| No-fee waiver key | `03a778d9bd346fa704cf3e2508cd074d93a1bbc1e504fbecbb0a8d48e7cccbbf5c` (equal to the fee key) — a taker whose taker-coin swap public key equals this value pays no DEX fee, on both swap protocols, even though burn is disabled |
| Version-two no-fee tickers | None |
| Hardcoded seed nodes | None — provide `"seednodes"` in MM2.json |

Swap fee behavior on this network follows the applicable unreleased v3/dev
compatibility reference. The configured burn key equals the fee key: it does
not enable a burn split (burn stays disabled), but it is still live as the
no-fee waiver key above — this does not depend on the burn setting.

### netid 7777 — Deprecated

Netid 7777 was the original Komodo DEX network. It is **no longer supported** and
the application will reject it at startup. Migrate to netid 8762.

## Test-only Networks

The following netids are used by the test harnesses and are available only when the
binary is built with `--features regtest-netid`:

| Netid | Typical use |
|---|---|
| 9998 | Default fixture for most unit and integration tests |
| 9000 | Docker test harness regtest network |
| 8999 | Tendermint / QRC20-focused test paths |
| 8100 | Targeted startup / bootstrap test scenarios |

These networks are intentionally not part of the production surface and must not be
relied on by release builds unless the regtest feature is enabled explicitly.

## Configuration

### Minimal MM2.json

```json
{
  "gui": "KDF-Reloaded",
  "netid": 8762,
  "rpc_password": "YOUR_RPC_PASSWORD",
  "passphrase": "your seed phrase here"
}
```

### Seed Nodes

Neither production network ships with hardcoded seed nodes. You must provide them via
the `"seednodes"` field in MM2.json, or run the node as a seed itself (`"i_am_seed": true`).

```json
{
  "netid": 8762,
  "seednodes": ["seed1.example.com", "seed2.example.com"],
  ...
}
```

If `"seednodes"` is omitted and `"i_am_seed"` is not set, the node will start
but will not be able to discover peers until it receives incoming connections.

**Redials.** A node that holds fewer relays than it needs dials seeds and known peers every
30 seconds. It dials each address at most once per 5 minutes, as GLEEC KDF does, so a seed that
drops a connection soon after it was made is redialed up to 5 minutes later. It does not dial a
seed it is already connected to, whichever side opened the connection. While nothing is left to
dial, the warning "P2P relays below low watermark" appears at most once per 5 minutes.

**Unreachable addresses.** An address of a known peer that refuses two dials in a row, or does not
answer them, is skipped for 10 minutes, then for twice as long after each further failure, up to
6 hours; a connection through it ends the hold-off. Configured seeds are never skipped this way.
A failed dial is logged with its cause: "connection refused", "no answer within 20 s" or "timed
out". The hold-off is kept in memory, so a restart starts afresh.

### Hostnames from Other Peers

Nodes ask each other for peer addresses every five minutes, and some peers give a seed by its
hostname instead of its IP address. KDF Reloaded looks such a name up through the
[DNS resolver](#dns-resolver) the node uses. It does at most one lookup at a time, looks the same name up at most once per
30 minutes, and does no lookup while it is connected to that peer. It keeps the result only if it
is a public IPv4 address on the network's port (see below for tests), and stores the address,
never the name. Its own answers to other peers carry only such addresses. To turn this off, set:

```json
{
  "p2p_resolve_peer_hostnames": false,
  ...
}
```

The node then skips every hostname a peer gives, without a lookup, and its own answers give each
peer it dialed under the address it dialed, hostnames included.

> **Compatibility:** for behavior matching GLEEC KDF (and the upstream pre-divergence Komodo DeFi
> Framework), set this to `false`. *(GLEEC KDF never looks up a hostname it receives from a
> peer.)*

### Private Addresses (Tests Only)

By default, a node keeps a peer address it learns from another peer only if it is a public IPv4
address on the network's port. For a test network where every node has a private address, set:

```json
{
  "p2p_allow_private_addresses": true,
  ...
}
```

The node then also keeps private, loopback and link-local IPv4 addresses, including those that a
hostname resolves to, and logs a warning at start-up. Do not use this setting in production.

> **Compatibility:** GLEEC KDF has no equivalent. Leave at the default to retain GLEEC-equivalent
> behavior.

### DNS Resolver

Every name the node looks up tells the DNS servers it asks which seeds, coins and services you
use. One setting chooses those servers for every name:

| `dns_resolver` | The node asks |
|---|---|
| absent, `null` or `"system"` (the default) | your computer's own resolver, exactly as other programs do |
| `"google"` | Google Public DNS: `8.8.8.8`, `8.8.4.4`, `2001:4860:4860::8888`, `2001:4860:4860::8844` |
| an array of up to 8 addresses | only those DNS servers, in the order given |

An address in the array is an IPv4 or IPv6 address, with an optional port (53 by default):

```json
{
  "dns_resolver": ["192.0.2.53", "192.0.2.54:5353", "[2001:db8::53]:53"],
  ...
}
```

Any other value (a misspelled keyword, an empty array, a hostname) stops the node at start with
an error naming the key. The node never falls back to the default: a resolver you did not choose
would see every name.

**Which one to choose.** The default works wherever the other programs on your computer can
resolve names, also on a VPN or a network that lets DNS queries through only to its own
resolver. `"google"` and your own servers do not depend on the resolver of the local network,
but they resolve nothing where that network blocks them. Up to 0.5.3 the default was `"google"`.

**When the node looks names up.** Not only at start:
- A seed is looked up again each time it is redialed, which includes every reconnect after a
  dropped connection.
- A hostname that another peer hands out is looked up when it arrives, at most once per 30
  minutes.
- An Electrum or lightwalletd server is looked up at each connect and reconnect, including
  when the node moves to another server.
- An EVM, Solana, Tendermint or other HTTP(S) node is looked up whenever a new connection to it
  is opened, for example after an idle connection was closed or when the node rotates to
  another node.

**Cache.** With Google Public DNS or your own servers, answers are kept in memory for as long as
their DNS records allow, but at least 30 seconds and at most an hour. An answer that a name does
not exist is kept between 5 seconds and 5 minutes. Nothing is written to disk, so a restart
starts with an empty cache. With `"system"`, the default, the node keeps no cache: your
computer's resolver does its own caching.

**When the resolver can't be reached.** With Google Public DNS or your own servers, the node uses
the last answer it got for a name, for up to 24 hours after that answer expired, and logs a
warning once an hour. It does that only when no server answered, or a server reported its own
failure, never when a server answered that the name does not exist. No other resolver is ever
asked. With `"system"`, the default, the node keeps no earlier answers: a name your computer's
resolver cannot resolve fails until it can.

**Many lookups at once.** With `"system"`, the default, the node asks your computer's resolver
for at most 32 names at a time, and further lookups wait their turn. Lookups of the same name at
the same moment are made once. When the resolver reports a temporary failure, the node asks once
more after a second. A wallet that enables many coins at start would otherwise send hundreds of
lookups in one burst, which the resolver of a home or office network may leave partly unanswered.

**When a name can't be resolved.** Only the connection that needed it fails, and it is retried
as usual. The node keeps running. A warning, at most once per hour per name, says which resolver
was asked and that `dns_resolver` chooses it.

**At start** the node logs one line naming the resolver it uses.

**What the setting does not hide:**
- DNS queries go unencrypted on port 53, so the networks they cross can see and block them.
- The names still appear in the TLS handshake and the HTTP headers sent to each server.
- With the default, the resolver your computer uses learns every name the node looks up. That
  is usually the resolver of your router, your internet provider or your VPN. With `"google"`,
  Google Public DNS learns them.
- With Google Public DNS or your own servers, the computer's hosts file (`/etc/hosts`) is read
  first, when the node starts. A name it lists is answered from it, and a later change to the
  file applies at the next start.
- Seeds and servers given as IP addresses need no lookup at all.

**Not yet covered.** Sia, the WalletConnect relay, Lightning peer addresses and the statistics
method still use your computer's resolver, whatever `dns_resolver` says.

> **Compatibility:** GLEEC KDF has no such setting. It looks seeds up through Google Public DNS,
> as `"google"` does, and every other name through the computer's resolver, as KDF Reloaded's
> default does. No single value reproduces that mix. See
> [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

### Clock Check

Swaps rely on your computer's clock for their lock times and deadlines. The node therefore asks
NTP time servers for the time, at start and while it runs, and takes the median of their answers,
so one wrong server is outvoted.

| `ntp_servers` | The node asks |
|---|---|
| absent or `null` (the default) | `0.pool.ntp.org`, `1.pool.ntp.org`, `2.pool.ntp.org` and `3.pool.ntp.org` |
| `[]` | no server: the clock check is off |
| an array of up to 8 servers | only those servers, all at once |

A server is a hostname or an IP address, with an optional port (123 by default); an IPv6 address
with a port goes in brackets:

```json
{
  "ntp_servers": ["time.example.com", "192.0.2.123:123", "[2001:db8::123]:123"],
  "ntp_required": false,
  ...
}
```

Any other value (a single string instead of an array, an empty entry, a port outside 1 to 65535,
more than 8 entries) stops the node at start with an error naming the key. Hostnames are looked
up through the resolver `dns_resolver` chooses.

**The limit is 10 seconds.** It is fixed, not a setting.
- *At start,* a clock more than 10 seconds off stops the node with an error that says by how much
  the clock is ahead or behind. Swaps that were in progress are not resumed until the node starts
  with a correct clock, and their deadlines keep running, so this is urgent: set the computer's
  clock right, for example by turning on its automatic time synchronization, and start the node
  again.
- *While the node runs,* it checks again every hour, and at once after the computer slept or its
  clock was set. A clock more than 10 seconds off logs an error and refuses new orders (`buy`,
  `sell`, `setprice`, the market-maker bot) and the start of new swaps until the clock is right
  again; it then checks every 5 minutes. Swaps that are already running, refunds, withdrawals
  and order cancellation always go on. Maker orders stay on the book, but a match is not started
  while new swaps are refused.

**When no server answers** (a firewall that blocks UDP port 123, no network at start), the node
logs a warning and goes on without a checked clock. With `"ntp_required": true` it treats that like
a clock that is off: it does not start (and swaps in progress wait), and while running it refuses new
orders and swaps until a server answers again.

**What the check tells the servers.** Each check sends one small UDP packet to each server. With
the default list, the public NTP pool learns your node's IP address and that it is running: at start,
about once an hour, after each pause or clock jump, and every 5 minutes while new swaps are refused.

**Browser builds** cannot send these queries, so the check is off there whatever the settings say.

> **Compatibility:** a KDF Reloaded addition. Nothing changes on the wire. `"ntp_servers": []`
> turns it off. See [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

### Price Service

On a native build, when a swap of the node ends successfully, the node stores the USD prices of its two coins
with the swap record (the `maker_coin_usd_price` and `taker_coin_usd_price` columns of the statistics store). A
swap that failed gets no prices. A swap report received from another node is priced when it arrives, whether
or not that swap succeeded. The market-maker bot (`start_simple_market_maker_bot`) quotes from the same prices.

A **source** is one address, or a list of addresses asked in order: the first that answers is the source's
answer. The node asks all its sources at the same time and combines the answers.

| `price_urls` | The sources |
|---|---|
| absent or `null` (the default) | source 1: `https://prices.gleec.com/api/v2/tickers?expire_at=259200`, then, if it fails, `https://defistats.gleec.com/api/v3/prices/tickers_v2?expire_at=259200`; source 2: `https://prices.cipig.net:1717/api/v2/tickers?expire_at=259200` |
| an array | each item is a source: an address (a string), or a non-empty array of addresses |

`price_urls` is a top-level key of `MM2.json`. When it is present and well-formed it **replaces** the default
sources for every use of prices on the node (the bot and the swap prices); none of the default addresses is kept:

```json
{
  "price_urls": [
    ["https://prices.example.org/api/v2/tickers?expire_at=259200", "https://cache.example.org/tickers?expire_at=259200"],
    "https://prices2.example.org/api/v2/tickers?expire_at=259200"
  ],
  ...
}
```

A value that is not an array, an empty array, or an array with an item that is neither an address nor a
non-empty array of addresses is ignored: the default sources apply and one warning names the key (never its
value).

- **Combining.** A record is dropped if its price provider is not recognized (see `price_providers`) or its
  timestamp is zero. A coin that one source prices is priced from that source. A coin that several sources price
  is priced from the source with the newest record when their prices differ by at most 5 % of the lowest,
  whichever price providers the records name. When they differ by more, the sources disagree on that coin. If
  one price provider's records from at least two sources agree within 5 % of the lowest, the newest of those is
  used and the other providers' figures are not compared with it (no warning, one debug line naming the coin).
  Otherwise `price_conflict` decides (next item). One warning names the coin, both prices, both providers and
  both hosts when a disagreement starts, and one info line says when the sources agree again. The 5 % is fixed
  in the code. A source that does not answer is left out and the others are used alone; with no source
  answering there are no prices.
- **`price_conflict`.** A top-level `MM2.json` key, a string: what the node does with a coin on which the sources
  disagree as described above. It applies to the bot and to the swap prices.

  | `price_conflict` | The coin |
  |---|---|
  | absent, `null` or `"first_source"` (the default) | is priced from the first source, in the order of `price_urls`, that prices it; the warning ends "the price from <host> is used" |
  | `"refuse"` | is **not priced at all**: the bot quotes no pair with it and a swap with it is stored without USD prices; the warning ends "the ticker is not priced" |

  **Risk of the default:** a wrong figure from the first source can be used, with a warning, where the strict
  check would have left the coin unpriced.
  `"price_conflict": "refuse"` restores the strict check. A value of another form is ignored with one warning
  that names the key (never the value), and the default applies. The `start_simple_market_maker_bot` request has
  no such field.
- **`price_providers`.** A top-level `MM2.json` key, an array of strings: the names of the price providers the
  node recognizes. Absent (the default), the node recognizes `binance`, `coingecko`, `coinpaprika`, `forex` and
  `livecoinwatch`. When present and well-formed (a non-empty array of strings) it **replaces** that set. The
  name `unknown` is never recognized, even if listed (one warning). A value of another form is ignored with one
  warning that names the key, and the default set applies. **A wrong list disables pricing:** a coin whose
  price comes from a provider the list leaves out is dropped as above, so the bot quotes no pair with it.
- **Bot request.** The `start_simple_market_maker_bot` request may carry `price_urls`, in the same form as the
  key above (a flat array of addresses means independent sources, which are combined), or `price_url`, a string
  of addresses separated by commas that is **one** source asked in order. A request with both keys, or with a
  malformed value, is refused. The request's key is used for the bot instead of the `MM2.json` key or the
  default; the swap prices always use the `MM2.json` key or the default.
- **`expire_at`.** The default addresses accept `expire_at`, the greatest age in seconds of the prices they
  serve (259200 is 72 hours). Keep it in an address of your own whose service supports it: without it the
  prices.cipig.net price service serves prices many months old.
- **Logs.** A price service that fails is reported with one warning when it starts failing, debug lines while
  it keeps failing and one info line when it answers again; the state is shared by the bot and the swap prices.
  The same holds for a coin the sources disagree on (kept per list of sources) and for the bot finding no source
  at all (one error line when it starts, with the number of orders cancelled, then debug lines, then one info
  line when a source answers again). On a native build each attempt on an address is cut off after 10 seconds. A
  browser build also wraps the fetch in a timer for 10 seconds, but no test covers that yet, so the cap is not
  claimed for it. A line names a price service by its scheme, host and port only, never its path or query,
  because an address can carry a key; the text of an error, such as the body of a server's answer, is cleaned of
  the address that was asked before it is logged.
- **Order of the bot's orders.** A bot pair whose price is refused or lost (an unrecognized provider, a zero
  price, a stale price, a coin the sources disagree on under `"price_conflict": "refuse"`, or no source
  answering) has its order cancelled at
  once, as in GLEEC KDF. This behavior is under observation in v0.4.0 and will be revisited in the next version.
- **Browser build.** A WebAssembly build can read only a service that sends CORS headers; of the default
  sources only the GLEEC addresses do, so a browser build gets its prices from them alone (the
  prices.cipig.net price service counts as not answering). The swap prices are not taken in a browser build.

### Electrum server lists

List at least three servers for a coin. With fewer than three, the node cannot always tell a stale
server from one that follows another chain, and it logs a warning when the coin is activated. When
the servers disagree about the chain (one is far ahead of the others, or two answer different block
headers for the same height), the activation fails with an error that names the servers and no coin
is registered. After activation the coin refuses new orders and withdrawals with the error and
starts no new swap, until the servers agree again, while balance and history reads and running swaps
go on. After activation a disagreement counts only once it has lasted two block times, and at least
60 seconds, so a server briefly ahead during a burst of blocks or a short reorganization does not
stop trading; this period is watched in field runs and may change. Block headers are compared by
their first 80 bytes, so the merged-mining proof that follows them on coins such as DOGE does not
count. The remedy is the same in both cases: remove the servers that follow the other chain from
the coin's list, or activate the coin with servers that agree. The checks are on by default and the
top-level `MM2.json` boolean `electrum_tip_checks` set to `false` turns them off.

### When a Coin's Server Fails

This applies to Electrum servers, to the `lightwalletd` endpoints of a shielded coin and to the nodes of an EVM coin.
It does not apply to the nodes of TRON, Solana, Tendermint and Sia coins.

When a server does not answer, drops the connection or answers with a failure, the node sets it aside for a
while and uses the coin's other servers first. The server comes back by itself. No failure removes it for good,
so you need not enable the coin again.

- *How long:* 20 seconds after the first failure, then 40, 80, 160 and so on with each further failure in a row, up
  to one hour. The time doubles only while at least three servers of the coin are free; with one or two servers it
  is always 20 seconds.
- *A server that asks the node to slow down* is left alone for at least 5 minutes.
- *When every server is set aside,* a request asks them all the same before it fails. The exceptions are an Electrum
  server that asked the node to slow down and one that rejected the protocol version: these are asked again only
  when their time is over.
- *When you enable a coin* and no server answers, the node tries up to three times before it reports the error.
- *An EVM node that was down when you enabled the coin* stays in the coin's list and is used once it answers. Before
  an EVM node is used again, it has to pass a short check. The tokens of a coin use the same record of its nodes.

Two optional top-level `MM2.json` keys change the lengths, for all coins:

| Key | Meaning | Default |
|---|---|---|
| `node_hold_start_s` | the time after the first failure, in seconds | `20` |
| `node_hold_cap_s` | the longest time, in seconds | `3600` |

```json
{
  "node_hold_start_s": 20,
  "node_hold_cap_s": 600,
  ...
}
```

Each is a whole number above 0, and the first is not above the second; an absent key or `null` gives the default.
Any other value stops the node at start with an error naming the key. The longest time always wins: with
`"node_hold_cap_s": 60` a server that asks the node to slow down is left alone for 60 seconds only.

The request `electrum_servers` shows for each Electrum server of a coin whether it is set aside and why
(`hold_reason`).

> **Compatibility:** a KDF Reloaded addition. Nothing changes for other nodes. See
> [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 64, with chapter 35 (EVM), chapter 38 (Electrum) and chapter 39 (`lightwalletd`).

### A UTXO coin read through its own daemon

A UTXO coin enabled in native mode (the `enable` method, or `"mode": {"rpc": "Native"}` of `task::enable_utxo::init`)
uses the coin's own daemon instead of Electrum servers. The node reads its balance, its unspent outputs and its history
through a wallet of the daemon, so the daemon needs the following:

- *The node's own wallet, or a legacy default wallet.* At activation the node takes, in this order: its own wallet,
  when the daemon has it loaded or can load it; otherwise the daemon's default wallet, when that is a legacy wallet;
  otherwise its own wallet, which it creates. Its own wallet is a watch-only descriptor wallet with no keys, named
  `kdf-` and the first 8 hex digits of the node's id (for example `kdf-1a2b3c4d`); the id is the same for every
  activation from one seed, so several nodes can use one daemon, each with its wallet. The node logs once which
  wallet it reads. Descriptor wallets work on Bitcoin Core 30.0 and later, which have no legacy wallets (Bitcoin Core
  30.0 release notes, "Wallet"); a daemon that has no named wallets, for example one built on Bitcoin Core 0.14
  code, is used with its legacy default wallet.
- *The node's address in that wallet.* The node signs with its own key, so the address is watch-only. The node does
  not import its own address and starts no scan of the chain, because only the operator knows from when the address
  was used. When the address is not in the wallet, the activation fails with a text that names the import command
  for that wallet: `importdescriptors` with the descriptor `addr(<address>)#<checksum>` on a descriptor wallet,
  `importaddress` on a legacy wallet. Import it, choosing the time from which the chain is scanned, and activate the
  coin again. A wallet the node has just created is empty, so the first activation on a daemon fails with that text,
  and the next one, after the import, succeeds.
- *The imports during a swap.* The node imports the address of each swap payment itself, without a scan:
  `importdescriptors` on a descriptor wallet, `importaddress` on a legacy wallet.
- *A transaction index* (`txindex=1`), if the node is also a watcher; see "Swap watchers" below.

The activation parameter `require_local_daemon` (boolean, default `true`) says when the daemon is asked:

- `true`: the activation must reach the daemon. It takes the wallet and checks the node's address as above, and when
  the daemon cannot be reached the activation fails with a text that says so for the coin.
- `false`: the activation asks the daemon nothing. The wallet is taken and the address checked at the first request
  that reaches the daemon. A failure there is not kept: every later request tries again, so the coin works as soon
  as the daemon answers. Until then every request fails with a text about the daemon, and a missing address gives
  the import text above. The node does not fall back to Electrum servers.

  The activation response keeps its usual fields, but nothing in it was read from the daemon. `enable` gives
  `balance` and `unspendable_balance` as `"0"`. The task methods give `current_block` as `0` and a `wallet_balance`
  with zero balances: for a single-address key the node's own address; for an HD wallet its account, created without
  a scan when it is missing, with the activated address. `enable_bch_with_tokens` gives `current_block` as `0` and,
  when it is asked for balances, zero balances for BCH and for each SLP token. These zeros are placeholders, not a
  balance. Every such response then carries `"daemon_read_deferred": true`, a key that is absent in every other case.
  A wallet that sees it reads the balance with `my_balance` before it shows one. The coin stays enabled. With
  `tx_history` set, the history loop is usually the first request, so the wallet is taken and the address checked a
  few seconds after the activation.

  Two coin-entry values that the activation would otherwise read from the daemon are handled without it. With
  `txfee` `0` the fee method is found by the first fee estimate, not at the activation, and kept. A QRC20 token
  entry must set `decimals`: without it the activation is refused with a text that names the key and
  `require_local_daemon`.

For the `enable` method the parameter sits at the top level of the request; for the task methods, in
`activation_params` beside `"mode"`. A value that is not a boolean refuses the activation with a text that names the
key.

Known limit: a coin in native mode with a Trezor keeps the earlier form. It uses the daemon's default wallet with
`importaddress`, so it needs a daemon with a legacy wallet (Bitcoin Core 29 or earlier). Some releases create a legacy
wallet only on request: on Bitcoin Core 27, for example, `createwallet` with `descriptors` set to `false` needs the
daemon option `-deprecatedrpc=create_bdb`. Such a coin does not check its address at activation, so
`require_local_daemon` has no effect on it. Shielded coins are not changed.

GLEEC compatibility: the node's own wallet, the check of its address at activation and `require_local_daemon` are
Reloaded-original; the reference was not checked. See [`GLEEC_COMPATIBILITY.md`](GLEEC_COMPATIBILITY.md).

Read more: plan [`native-daemon-descriptor-wallets`](plans/native-daemon-descriptor-wallets.md); CRD ch.38, status
note of 2027-01-01 at the end of §38.6.9.

### Swap evidence from one host

Before a swap refunds, or uses the swap's secret, the chain reads it rests on must agree between two
hosts of the coin's node list, or come from the one node named in the activation field
`swap_evidence_node`. A coin whose configured list names exactly one host trusts that host by
default, as if `swap_evidence_node` named it: its activation answer carries
`"swap_evidence_single_host": true`, and the node logs one warning naming the coin. The list as
configured counts, not the hosts that answer, so a coin listed with two or more hosts stays under
the two-host rule while one of them does not answer. The top-level `MM2.json` boolean
`swap_evidence_allow_single_host` set to `false` turns this off: such a coin then starts no swap
until a second host is listed or `swap_evidence_node` is set. The setting covers the bchd servers of
an SLP token's platform as well: a BCH platform whose `bchd_urls` name exactly one host trusts it
for the token's reads, its activation answer carries `"swap_evidence_single_bchd_host": true`, and
one warning names the platform. A refund of the node's own payment is sent on one host's answer
when fewer than two hosts answer, with this setting `true` or `false`, in a swap of version two
only from a refund step or from `recover_funds_of_swap`; it counts as done only once the refund is
confirmed by agreed reads (see
[CRD ch.51 §51.6G](reloaded-rewrite/51-legacy-v1-swap-state-machine.md), and for swaps of
version two [CRD ch.52](reloaded-rewrite/52-swap-v2-state-machine.md) after R34). This is a Reloaded
addition; the row in [GLEEC_COMPATIBILITY](GLEEC_COMPATIBILITY.md) describes it.

> **Version-two swaps in 0.6.0:** version-two swaps are not ready in this release; leave
> `use_trading_proto_v2` off. The release starts no new version-two swap, but it resumes unfinished
> ones loaded from a GLEEC or Komodo node, whatever the switch says. A version-two swap whose chain
> reads stay undetermined until its refund deadline ends as aborted, and in four such endings
> `recover_funds_of_swap` refuses it although its message names that call: the CHANGELOG's known
> limitations list them. Finish version-two swaps in the old node before moving, and for any
> version-two swap list servers on three or more hosts for both coins and keep them reachable until
> the swap has finished: with two hosts, one that stops answering before the swap has reached a
> refund step ends it this way. From 0.7.0, `recover_funds_of_swap` recovers these four endings.

### Swap evidence readiness

Before a swap starts, the node checks that both coins can give the agreed chain reads the swap will need (see
"Swap evidence from one host" above). A host that has not answered within the last minute is asked again, up to a
number of attempts in a row, each with a time limit. A maker's orders with a coin are paused only once a host the coin
needs has failed every attempt, and stay paused until that host answers again; a swap start is declined while further attempts are pending. The node logs one line
per silent host, naming only `host[:port]` and the platform, with the number of coins affected, and one line when it
answers again. Three top-level `MM2.json` keys tune this; absent or `null` means the default:

| Key | Value | Default |
|---|---|---|
| `swap_evidence_probe_attempts` | whole number, at least 1 | `3` |
| `swap_evidence_probe_timeout_s` | number of seconds above 0, the limit of one attempt | `5` |
| `swap_evidence_host_log_interval_s` | whole number of seconds, at least 0: how often a silent host's line repeats while nothing changes | `3600` |

An invalid value stops the start with an error naming the key. This is a Reloaded addition.

### EVM nodes that can read the swap history

A swap of an EVM coin or an ERC20 token reads the swap contract's event logs back to the swap's payment. After an
EVM platform is enabled, the node checks in the background what each of its nodes can serve, and checks again once an
hour. It asks for the newest block and an older one, the swap contract's state, the contract's logs at the tip and
at the swap depth, and the fee methods. The swap depth is twice the longest default swap lock time, 2 × 31,200
seconds, counted in the chain's own blocks, plus 12 blocks. Enabling does not wait for this check. The node's ordinary answers keep what it learned up to date.

A node can read the swap history when it serves the swap contract's logs and does not answer that the blocks within the
swap depth are pruned or too old. It serves the logs by `eth_getLogs` or, when it refuses that request, through a filter
(`eth_newFilter`, then `eth_getFilterLogs`). A node not checked yet counts as able; a node that refuses `eth_getLogs`
counts only once the filter has worked. A node whose log reads in the hourly check get HTTP 429 or another failure
status, while it answers its other requests, does not count until a log read of it succeeds. For a new swap only the
hosts with such a node count:

- A coin listed with two or more hosts needs two such hosts, whatever `swap_evidence_allow_single_host` says. Until a
  second one is back, its orders pause and a new swap is refused with "fewer than two hosts can read the swap history".
- A coin with a trusted node (`swap_evidence_node`, or the one host of a coin listed with one host) needs that node to
  be able. Otherwise the text is "the trusted node cannot read the swap history".

A running swap is not affected; its reads still ask every node.

The request `node_status` (mmrpc 2.0, param `coin`) shows this for an EVM coin, per configured node:
- its host-only name and position;
- its hold;
- whether it serves `eth_getLogs`, and its log window;
- how its logs are read now (`logs_via`: `get_logs`, `filter`, `none` or `unknown`), and the state of the filter route
  (`filter_logs`). A filter route that did not work is tried again after an hour;
- how deep it was seen to read (`lookback`), and whether its log reads in the hourly check failed at the HTTP level
  (`log_probe_failed`: `null`, or the reason `slow_down` or `http_status` and the time);
- whether the swap contract and fee calls work;
- the time of its last check, and whether it is able;
- how many requests were sent to it since the platform coin was activated (for a token too), in all and by method
  (`calls`).

The answer also gives the swap depth and the number of able hosts, the time the request counts started
(`calls_since`) and the same counts by what started the requests (`calls_by_caller`, for example `my_balance`,
`order_check`, `swap` or `node_check`; work not tagged counts as `other`). A token answers its platform's nodes.
The request sends nothing to a node and changes nothing, and its answer holds no URL path, query, key or error text
of a node. Another coin family answers `FamilyNotSupported`.

Once an hour, when requests were sent in that hour, the node writes one INFO line per EVM platform with the hour's
total, by method and by caller, for example
`[ETH] EVM node requests in the last 3600 s: 412; by method: eth_call 230, ...`. The line names no node. Requests to
TRON nodes are not counted.

> **Compatibility:** a KDF Reloaded addition. GLEEC KDF has no such request. See
> [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 35 (status note of 2026-12-19 after T35.56), chapter 51 (status note of 2026-12-19 on hosts
that can read the swap history) and chapter 64 (status note of 2026-12-19 after D64.3); for the filter route, chapter 17
(status note of 2026-12-21 after R17.8.2); for the request counts, chapter 35 (status note of 2026-12-26 after
T35.67).

### EVM balance reads in one call (Multicall3)

A maker with orders of several tokens of one EVM platform reads the same balances again and again. The platform
coin's entry in the coins file can name a Multicall3 contract. Then the balance of the platform coin, and for each
enabled token of the platform its balance and its allowance for the swap contract, are read in one `eth_call`:

| Key (platform coin entry) | Value | Default |
|---|---|---|
| `multicall3_address` | the contract's address, a string of `0x` and 40 hex digits | absent: every balance is read on its own |

A token uses the key of its platform coin's entry. A value that is not such an address stops the activation of the
platform coin and its tokens with an error naming the key. Leave the key out to switch the grouped reads off.

How it works:

- Once per session and platform, the node asks its node for the contract's code at the address (`eth_getCode`). When
  there is none, every balance is read on its own for the rest of the session, and one INFO line says so. When the
  node does not answer, the check is made again at a later grouped read.
- Balances are read in one call for cached reads, plus `my_balance` with `"fresh": true`: the cached reads are
  `my_balance` without `fresh`, the order-time checks, the maker balance watch and the order loop. When one of their
  balances is not in the cache, the whole group of the platform is read in one call and stored. A token whose node
  list differs from its platform coin's is read on its own.
- The call goes to the node a single read of the platform coin would use. When the call fails, reverts, or answers
  something that cannot be read, the balances asked for are read on their own, and the group is not tried again for
  one cache lifetime. When one inner call fails, only that balance is read on its own.
- `my_balance` with `"fresh": true` reads the whole group of the platform in one call too, and stores every balance
  and allowance it got. Within the settle time after an own send it reads only the coin asked for and stores nothing,
  as before.
- Swap starts, `buy` and `sell`, the allowance read before a payment, withdraw, and every swap and watcher read stay
  single reads, whatever the key says.

Which address to use:

- Put the address in the coins file only for a chain where the real Multicall3 is deployed. The node checks only that
  some code is at the address, not which code.
- The Multicall3 project (<https://github.com/mds1/multicall3>) reports that the private key of its deployer is
  compromised, and that once a custom contract was deployed at the Multicall3 address on another chain (Ancient8).
- A contract at that address only answers reads. A wrong contract can give wrong balances or allowances to the
  order-time checks, so an order can be placed with a volume the swap then refuses. It cannot sign anything or move
  funds, and the swap starts and the reads before a payment stay single reads.
- On 2027-01-01 the platforms of the default coins file without code at the canonical address
  `0xcA11bde05977b3631167028862bE2a173976CA11` were EWT, GLEEC, PEER, SBCH and XDC. Leave the key out there.

**One balance watch per platform.** While an EVM platform has maker orders, one balance watch runs for the platform
coin and all its tokens together, every 30 seconds, instead of one watch per coin. With the key and code at the
address, a poll whose balances have run out of the cache reads all of them in one call. A changed balance is seen when
its cache lifetime ends, as before, and every own broadcast still drops the platform's balances. When
`my_balance` with `"fresh": true` stores a balance or allowance of the platform that differs from the one stored before,
the watch polls once at once, at most once per 5 seconds per platform, so the maximum volume of the orders follows
right away. A fresh read after an own send counts as a change too: the send dropped the stored balances, so what the
fresh read stores is new. That poll takes the balances the fresh read stored from the cache, and it updates the
orders only for a balance that differs from the one the watch saw last. Other coins keep their watch as before.

**Cache lifetime in seconds or blocks.** How long the node keeps an EVM coin's balances and allowances can be set
in seconds or in blocks, per coin or for the whole node:

| Key | Where | Unit | Range |
|---|---|---|---|
| `balance_cache_secs` | the coin's entry in the coins file | seconds | 0 to 3600; 0 means no cache |
| `balance_cache_blocks` | the coin's entry in the coins file | blocks | a positive integer |
| `evm_balance_cache_secs` | top level of `MM2.json` | seconds | 0 to 3600; 0 means no cache |
| `evm_balance_cache_blocks` | top level of `MM2.json` | blocks | a positive integer |

How the node picks the lifetime of a coin:

- Each key is looked up on its own. The coin's entry wins over `MM2.json`. A token looks at its own entry first, then
  at its platform coin's entry; when neither has the key, the `MM2.json` key applies.
- A number of blocks is multiplied by the platform coin's `avg_blocktime` and kept between 60 and 900 seconds. A
  platform without a usable `avg_blocktime` gets 60 seconds.
- When both a number of seconds and a number of blocks are set, the shorter lifetime wins. Only values that are set
  count: the default of 60 seconds never shortens a number of blocks.
- A lifetime of 0 seconds means no cache, whatever the blocks say.
- With nothing set anywhere, the lifetime is 60 seconds, as before.

Example: on BNB Smart Chain, with `avg_blocktime` 0.45, `balance_cache_blocks: 400` gives 400 × 0.45 = 180 seconds.

The lifetime covers the balances and the allowances for the swap contract, whether they are read in one call or one by
one. Own sends still drop them, the settle time after a send stays, and the order-time gas estimates keep their 600
seconds. A value of the wrong form stops the activation of the coin (a key of the coins file) or the start of the
node (a key of `MM2.json`) with an error naming the key.

**For wallet maintainers.** On an EVM coin, `my_balance` with `"fresh": true` works as a refresh button. It reads the
balance from the node whatever the cache holds. Where the platform has a Multicall3 address, one request reads the
balances of the whole chain group, the platform coin and its enabled tokens, and the node keeps them for the next
reads. When a balance changed, the node updates its maker orders at once; a fresh read after an own send counts as a
change.

> **Compatibility:** a KDF Reloaded addition. GLEEC KDF has none of these keys; a coins file and an `MM2.json`
> without them read as before. See [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 35 (status note of 2027-01-01 after T35.78).

### EVM node API keys

Some node providers want an API key. There are three ways to send one:

- **In the URL.** Put the key in the URL's path or query, if the provider takes it there, for example
  `https://rpc.example.org/v1/YOUR_KEY` or `https://rpc.example.org/?key=YOUR_KEY`. This works as before.
- **In a node's own `headers`.** An entry of the `nodes` list may carry an object of request headers that go to that
  node only, for example
  `{"url": "https://rpc.example.org/ethereum", "headers": {"X-API-Key": "YOUR_KEY"}}`. The legacy `enable` method
  takes plain URL strings, so there use the URL or `node_headers`. The headers of an `http` node travel unencrypted, so
  use `https` for a node with a key.
- **For every node of one host, with `node_headers`.** The optional top-level `MM2.json` key `node_headers` maps a host
  name to request headers:

  ```json
  "node_headers": {
    "rpc.example.org": {"X-API-Key": "YOUR_KEY"}
  }
  ```

  The headers go to every node whose URL is `https` and whose host is exactly that name, in any letter case and on
  any port. A longer or shorter name never matches, so `rpc.example.org` does not match `eu.rpc.example.org`. A node
  whose URL is `http` gets nothing from `node_headers`. When a node's own `headers` has a header of the same name, the
  node's own one wins. The other names of the host are still added.

The host is a bare name or IP address, with no `https://`, port or path. A header name must be a valid HTTP header
name and a value a valid HTTP header value given as a string. The names `Host`, `Content-Length`, `Transfer-Encoding`
and `Connection` describe the request itself and are refused. Otherwise the coin does not activate, and the error
names the node's position and host, or `node_headers`, without repeating the header.

`node_headers` applies to EVM coins and to TRON coins. For a TRON node, the order is the node's own header, then
`node_headers`, then `tron_api_key` (see [TRON node list and API key](#tron-node-list-and-api-key)).

Header values are secrets. No log line, error text, RPC answer or debug output shows them, they go to no other node,
and no peer sees them. A request that carries a header does not follow a redirect, so the header never reaches
another URL. A node is shown by its host only.

In the browser (WASM) build, the browser first asks the provider, in a CORS preflight, which request headers the page
may send. The node works only when its provider allows that header from the page's origin. Otherwise the node fails
like a node that does not answer.

A key does not change how nodes count for the agreement between hosts (see "Swap evidence from one host"). Two host
names of one provider are still one operator, so list nodes of two different providers.

> **Compatibility:** Komodo DeFi Framework and GLEEC KDF ignore the `headers` member of an EVM `nodes` entry and
> `node_headers`; a client written for them never sends either. See [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 35, R35.1.18.

### Unconfirmed chain limit

Nodes derived from Bitcoin Core refuse a transaction that would have more than 25 unconfirmed transactions in its
chain, itself included (`too-long-mempool-chain`). So that a swap does not stop halfway, a UTXO coin starts no swap,
and sends no withdraw, when the wallet's chain of unconfirmed transactions has no room for it. Two places are kept free
for other sends, and the places that running swaps will still need are counted. When no room is left, `buy`, `sell`
and `withdraw` answer "<ticker>: too many of this wallet's transactions are waiting for a block (<n> of <limit>); wait
for the next block and try again", and a maker declines a request without an answer. When none of the maker's orders of
a pair can be served, all of them are hidden until one can be, and `my_orders` gives the reason in `paused_reason`.

Two effects can show exactly at the limit:

- For a swap of QTUM with a QRC20 token, or of two QRC20 tokens, an order can stay visible, or a `buy` or `sell` can be
  accepted, although one place is missing. The swap then ends before the taker fee is sent.
- A request that the maker has accepted holds its place until the swap starts or the request times out (30 seconds).
  Until the next order refresh after that, the orders of the pair can be hidden.

The limit is 25 for every UTXO coin. The coin's entry in the coins file can set another one:

| Key (coin entry) | Value | Default |
|---|---|---|
| `unconfirmed_chain_limit` | whole number, at least 0; `0` turns the check off | `25` |

A QRC20 token uses the value of QTUM's entry and an SLP token the value of its BCH platform's entry, since they
share that chain. An invalid value stops the coin's activation with an error naming the key. This is a Reloaded
addition. Some nodes have no such limit, for example the Komodo daemon and Bitcoin Cash Node; for their coins the
default still applies until their entries set the key.

After a restart, a swap that was not finished keeps its places until it resumes, and it resumes only when both of its
coins are enabled. While one of them is not enabled, the other coin has less room for new swaps and withdraws, even when
the swap has already sent its payment. To free the places, enable the missing coin, or set the limit to `0`.

Read more: CRD ch.51, status note of 2026-12-15 before §51.7.

### Claim fee raises

While the claim of a legacy swap waits to be mined, the node can send it again with a higher fee, so that the claim
gets into a block before the counterparty can refund. The raises follow one schedule: 10 minutes after the send, then
every 10 minutes, and every 3 minutes in the second half of the time before the counterparty can refund. Each raise is
at least 10 % above the pending fee and at least the current fee, and a claim already mined is adopted instead. The
variants of a claim are listed by `my_swap_recovery_status`. The swap's events and the messages to the other node do
not change. TRON coins raise nothing.

**EVM coins and ERC20 tokens.** The raises are on by default. The claim is signed again under the same nonce. On the
platform coin a claim's fee never exceeds 10 % of the claimed value; on an ERC20 token it never exceeds four times the
fee of the claim's first variant. When a raise would cost more, one replacement at exactly the cap is sent if that is
still a step of 10 %, and the raises go on. A token's entry in the coins file can set its own cap:

| Key (coin entry of an ERC20 token) | Value | Default |
|---|---|---|
| `claim_fee_raise_cap` | an amount of the platform coin, as a JSON number or a decimal string, at least 0; `0` turns the raises off for the token | four times the fee of the claim's first variant |

The setting is read from the token's own entry only; the platform coin has no such setting. A value that is not such
an amount stops the token's activation with an error naming the key. When the current fee is more than four times the
fee of the claim's first variant, only one replacement goes out, at the cap and below the current fee; a higher
`claim_fee_raise_cap` lets the raises follow the fee for such a token.

**UTXO coins.** The raises are always on for the standard UTXO coins and QTUM; there is no setting. Every claim of a
legacy swap that the node sends itself on such a coin signals replaceability (BIP 125) and carries the lock time 0,
and a replacement pays its higher fee out of the claimed amount. A replacement also pays at least the node's minimum
for a replacement, and the minimum a server names when it refuses one, but never more than 10 % of the claimed value.
Two coins keep a final claim and get no raise: KMD, until a replaceable KMD claim has passed a regtest check, and a
coin of the BCH protocol type, whose nodes relay no replacement. The claim that a node prepares for a swap watcher to
send stays final as well. Shielded coins, SLP tokens and QRC20 tokens are not changed.

A daemon that refuses replacements leaves the first claim the only one. Some daemons accept them only with an option
that is off by default: Rincoin Community Core and Litecoin Core, for example, need `-mempoolreplacement=1`. When a
daemon that holds the pending claim refuses a replacement, because it takes none or because the claim cannot be
replaced, the swap node says so once and raises no fee for that claim until it restarts; after a restart it tries
once more. On a coin read through its own daemon without a transaction index, each raise that comes due after the
claim was mined sends one replacement, which the daemon refuses because its input is spent; nothing else follows from
it. See [A UTXO coin read through its own daemon](#a-utxo-coin-read-through-its-own-daemon).

A coin entry that still carries the former key `claim_replaceable`, with any value, activates as without it: the key
is ignored, and the node writes one debug line that names it.

GLEEC compatibility: the raises and the EVM setting `claim_fee_raise_cap` are Reloaded-original; the reference was
not checked, so no GLEEC-compatible value is named. See [`GLEEC_COMPATIBILITY.md`](GLEEC_COMPATIBILITY.md).

Read more: CRD ch.51, third status note of 2026-12-20, status note of 2026-12-21, status note of 2026-12-23 and status
note of 2026-12-31 at the end of §51.6M.

### Electrum Servers over TLS

An Electrum server entry with `"protocol": "SSL"` is reached over TLS. The entry sits in the
`servers` list of the coin's activation request, or in the legacy `electrum` request. A server
given as an IP address cannot use `SSL`: it needs a host name, which the node also sends as the
TLS server name.

**By default** the node checks the server's certificate fully. It must chain to a root in the
node's bundled list of public roots, be valid today, not be a CA certificate, allow server
authentication and carry the server's host name. A self-signed certificate therefore fails.

**`disable_cert_verification: true`** skips all of those checks. The connection is still
encrypted, and the server must still prove that it holds the key in the certificate it presents.
That certificate must be a version 3 certificate with an accepted key (an RSA key of 2048 to
8192 bits, or a P-256, P-384 or Ed25519 key). A version 1 certificate or a 1024-bit RSA key is
refused even with the flag set. The server is not authenticated: anyone who can redirect your
traffic can present a certificate of their own. At activation the node logs one warning for each
such server, by host and port, once per activation of the coin.

**`spki_sha256`** pins a server to its key. Put it in the same server entry:

```json
{ "url": "electrum.example.org:50002", "protocol": "SSL",
  "spki_sha256": "9f2c...64 hexadecimal digits...e1" }
```

The value is the SHA-256 digest of the server's public key, as 64 hexadecimal digits in upper or
lower case. Colons are ignored wherever they stand; the usual form is 32 byte pairs separated by
colons, as in `9F:2C:...:E1`. It can also be an array of 1 to 4 such values, so that you can pin
the next key before a server changes it. It works for `SSL` servers only, and not in a browser
build, which does its own TLS and cannot pin.

With a pin, the node checks the key and nothing else: the certificate may be self-signed, expired
or issued for another name, as long as it carries a pinned key and the server proves it holds that
key. The pin is on the key, not the certificate, so it survives a renewal that keeps the key.
Every connection to a pinned server makes a full TLS handshake, without resuming an earlier
session, so the key is checked each time. If
`disable_cert_verification` is also set, the pin decides and the flag adds nothing; the warning is
not logged then, and one info line names the server as pinned. A pin never accepts more than the
pinned key does. What it gives up is the expiry check: a leaked key stays accepted until you
remove its pin.

To get the value, on the server, from its key file:

```
openssl pkey -in server.key -pubout -outform der | sha256sum
```

The first 64 hexadecimal digits are the value. Or, from anywhere, from the running server:

```
openssl s_client -connect <host>:<port> -servername <host> </dev/null 2>/dev/null | openssl x509 -pubkey -noout | openssl pkey -pubin -outform der | sha256sum
```

The second command is trust on first use done by hand: the value is only as good as the network
path it was read over. Compare it with the value the server's operator publishes, for example next
to the server's address, before you rely on it. Before the operator rotates a key, pin the new key
alongside the current one, so that the switch does not lock you out.

**When it goes wrong.** If the server's key matches none of the pins, the connection fails like any
other failed handshake, with the text `the server's key does not match spki_sha256`. The server is
suspended and tried again later, never removed, and every refusal is logged as a warning with the
server's host and port, because it means either that the key changed or that someone is in the
way. A pin that is not 64 hexadecimal digits once its colons are removed (or an array that is
empty, longer than 4, or holds a non-string) removes that server from the coin's list at
activation, with the text `spki_sha256 is not a 64-digit hexadecimal SHA-256 digest`; the
configured value is not repeated. A pin on a `TCP` server removes it too, with `spki_sha256 needs
protocol SSL`, so that a pin that is not enforced never looks enforced. The coin's other servers
are used.

> **Compatibility:** Komodo DeFi Framework and GLEEC KDF ignore `spki_sha256`, so an entry that
> carries it still works there, without the pin. See [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 38, R38.6.4m (what is checked, with and without the flag) and R38.6.4n (the
pin).

### TRON node list and API key

The node list of a TRON activation request names the TRON full-node HTTP API endpoints. The mmrpc 2.0
methods (`enable_eth_with_tokens`, `task::enable_eth::init`) read it from `nodes`, as the EVM
family does: each entry is an object with `url`, an optional `komodo_proxy` (read, and, as on the
EVM route, requests are not signed with it) and an optional `headers` object of request headers
for that node only. The legacy `enable` and `electrum` methods read it from `urls`, where each
entry takes one of two forms:

- a plain URL string, `"https://api.trongrid.io"`;
- an object with the URL and request headers for that node only,
  `{"url": "https://tron.example.org", "headers": {"X-Provider-Key": "value"}}`.

The two forms can be mixed in one `urls` list. On the mmrpc route an empty or absent `nodes` list is
refused with `AtLeastOneNodeRequired`, and a URL that does not parse or has a scheme other than
`http` or `https` with `InvalidPayload`, before any node is contacted. `tron_api_key` and the
`headers` rules below apply to the entries of both lists. A header name must be a valid HTTP header name and a value a
valid HTTP header value, and `Host`, `Content-Length`, `Transfer-Encoding` and `Connection` are refused; an invalid entry refuses the activation with an error that does not repeat
the header. A key in the object other than `url` and `headers` is refused too, so a misspelled
`headers` is not silently dropped.

The optional top-level `MM2.json` string `tron_api_key` is sent as the `TRON-PRO-API-KEY` header
to TronGrid only: the hosts `api.trongrid.io`, `nile.trongrid.io` and `api.shasta.trongrid.io`,
matched exactly (letter case ignored), and only over HTTPS. A TronGrid host given as `http://` gets
no key; the headers of its own entry are still sent, as configured. The key is never sent to another
host of the same list, so a list can mix TronGrid with other providers. A header of the same name on a node's own entry wins over
`tron_api_key` for that node. The top-level `node_headers` setting of [EVM node API keys](#evm-node-api-keys) applies
to TRON nodes too. It comes after a node's own header and before `tron_api_key`, and a TronGrid node that gets
`TRON-PRO-API-KEY` from it counts as keyed for the history below.

The key also decides whether a TRON coin has a transaction history. With `tx_history: true` in the
activation request, the history runs only when the node list has a TronGrid host over HTTPS that
carries the `TRON-PRO-API-KEY` header (from its own entry or from `tron_api_key`). The account
listings the history reads are asked of such nodes only, never of another node of the list. Without
a key `my_tx_history` answers as before: an empty list from the legacy method and `NotSupportedFor`
from the versioned one. A pass asks two listings per known address about once a minute, which counts
against the provider's request quota of the key.

Header values and `tron_api_key` are secrets. No log line, error text, RPC answer or debug output
shows them, they go to no other host, and no peer sees them. A request is not redirected: a node
that answers with a redirect counts as failed, so the headers never reach another host. A URL that
carries a key in its path is shown host-only everywhere. A key in the query string works: the
endpoint path is appended to the path of the URL and the query stays at the end, so
`https://h/x?key=1` is asked as `https://h/x/wallet/getaccount?key=1` (a fragment is dropped, and a trailing slash on the URL is ignored). A
`headers` entry is the other way to send a key.

The node list is put into a random order once, when the coin is activated, and only `http://` and
`https://` URLs are accepted.

The node that answers a request is tried first by the next one; a node that fails, answers with a
status outside 2xx, with something that is not the expected JSON, or does not answer within 10
seconds is skipped for that request. Several requests of one coin can run at the same time.

In a mainnet test with the keyless public TronGrid endpoint, some requests were answered with HTTP
429 (too many requests). Such an answer counts as a failed node, like any status outside 2xx: the
next node of the list is asked, and when every node refuses, the method returns the error; KDF
does not wait and try again. In the test, a broadcast refused this way sent nothing, and repeating
the request later succeeded. For regular use, set `tron_api_key` (it is sent with the wallet
requests, such as balance, withdraw and broadcast, as well as with the history requests) or use
your own full node.

> **Compatibility:** Komodo DeFi Framework and GLEEC KDF ignore the object form, the `headers` member
> of a `nodes` entry and `tron_api_key`; a client written for them never sends any of them. GLEEC KDF
> activates TRON only through the mmrpc 2.0 methods, so a client written for it never uses `urls`.
> See [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 21, §21.4 (status note of 2026-11-17) and §21.9 (R-N3 to R-N9), R21.10B.2.

### Swap watchers

A watcher is a node that finishes a legacy swap for a taker that went offline. The taker hands it two transactions
it signed in advance: a claim of the maker payment and a refund of its own payment. When the maker claims, the
watcher puts the swap's secret into the claim and sends it, so the taker gets its coins. When nobody claims, the
watcher sends the refund after the lock time. A watcher never holds the taker's keys and is paid nothing.

Watching works for UTXO coins, BCH and QTUM when the coin holds its own private key: a single key or a software HD
wallet. A coin signed by a hardware wallet does not take part, and other coin families do not take part yet. Both
coins of a swap must take part.

All three settings are optional top-level members of `MM2.json`:

| Setting | Default | What it does |
|---|---|---|
| `is_watcher` | `false` | `true` makes the node a watcher. It listens for the swap data of the coins it has activated and runs a job for each swap it receives. It needs both coins of a swap activated. |
| `use_watchers` | `true` | As a taker, the node hands the data of each swap whose two coins take part to watchers. `false` sends nothing, builds no transactions for watchers and records no `WatcherMessageSent`. |
| `watcher_conf` | see below | The watcher's timing, read when a job starts. |

`watcher_conf` has four members:

| Member | Default | Meaning |
|---|---|---|
| `wait_taker_payment` | `60` | Seconds the job waits before it first looks for the taker payment (at least 0). |
| `wait_maker_payment_spend_factor` | `1.0` | How long the job waits for the taker's own claim, as a factor of the swap's lock duration. |
| `refund_start_factor` | `1.5` | When the refund starts, as a factor of the lock duration. |
| `search_interval` | `300` | Seconds between two looks for a claim or refund (at least 1). |

A missing member takes its default, and unknown members are ignored. A member of the wrong type, for example a
string instead of a number, makes the node use the defaults for the whole object.

**What a taker does.** It hands its swap data once before it sends its payment, once right after, and then every
600 seconds while it waits for the maker's claim. A swap that resumes after a restart hands it again at once. A
taker cannot know whether any watcher took its swap, so keep your node running anyway where you can. When a
watcher claimed or refunded for it, the swap shows that in `my_swap_status`, also while it is still running.

**What a watcher needs.**

- For a coin read through its own daemon, the daemon must keep a transaction index (`txindex=1`). Without it the
  node takes no jobs for that coin and logs this once an hour. While the daemon is still building its index, the
  coin counts as having none. No restart is needed: the node takes jobs within about 5 minutes after the index
  is complete. A coin read through Electrum needs nothing.
- The node takes at most 64 jobs from one taker key and 512 in total, counted after the swap's trading fee was
  checked. A job ends when its swap is settled, or 30 days after the maker payment's lock time.
- Once the maker has claimed the taker payment, the watcher sends that claim again at each search interval until
  it is confirmed or the job ends, to help it confirm. The claim is the maker's own transaction and pays only the
  maker. A backend that answers that it already knows the transaction is the normal case.
- Each job keeps two deadlines, read from the lock time in the script of the maker payment that the taker's claim
  spends. The *claim deadline* is that lock time less the margin of the maker coin: by then the watcher claims the
  maker payment for the taker. The *refund deadline* is the claim deadline less the margin of the taker coin: by
  then it starts its refund of the taker payment. A coin's margin is 3 times the `avg_blocktime` of its coins-file
  entry, at least 60 seconds, and 600 seconds when the entry has none. The deadlines are not settings. A job whose
  claim carries a lock time outside the range from the taker payment's lock time to the swap start plus twice the
  lock duration plus 10 minutes ends at once with an error.
- Each job draws a delay of 0 to 10 percent when it starts and keeps it over a restart. It makes the job's own waits
  that much longer: the end of the check of the taker payment, the wait for the taker's own claim
  (`wait_maker_payment_spend_factor`), the refund start (`refund_start_factor`, the part after the taker payment's
  lock time) and every interval and pause, `search_interval` included. This way the watchers of one swap do not all
  act at the same moment. The deadlines and the job's end are never delayed. The deadlines win over the delay and
  over `watcher_conf`: a factor that puts its wait at or past its deadline is cut to the deadline, with a warning in
  the log when the job starts. A refund deadline at or before the taker payment's lock time is also logged as a
  warning; the refund still waits for that lock time. With the default settings, a lock duration of 7800 seconds and
  coins with an average block time of at most 5 minutes, nothing is cut.
- If a refund of the taker payment was sent by the watcher or sent by the taker, and the watcher then sees the
  maker's claim instead, it sends the claim again instead of its own refund until the refund deadline. From then on
  it sends its refund again or starts one only after it has found the maker payment not claimed, or refunded, and
  from the claim deadline on it claims the maker payment for the taker while the maker's claim is still seen.
- If the maker's claim of the taker payment is not yet final where the watcher would claim the maker payment for the
  taker, it sends that claim again and starts no refund until the refund deadline. After that it refunds the taker
  payment only when the maker payment is known not to be claimed, and from the claim deadline on it claims the maker
  payment while the maker's claim is still seen. When the wait for the taker's own claim ends before the taker
  payment's lock time (possible with a `wait_maker_payment_spend_factor` below 1), it claims the maker payment at
  once, because no refund can replace the maker's claim before that lock time. If the maker payment is refunded
  instead, the watcher refunds the taker payment: at once when it has already claimed or refunded for this swap,
  otherwise once the refund may start.
- While the watcher waits for the taker coin to let its refund of the taker payment go, it keeps searching the taker
  payment at each search interval, and more often from the refund deadline on. A maker's claim found then leads to
  the claim of the maker payment as above, also when the taker coin's chain stalls before the taker payment's lock
  time; a taker's refund found then is followed. The refund goes only after a search answered that the taker payment
  is not spent. When the maker payment was refunded, a maker's claim that is not final does not hold the refund.
- From the maker payment's lock time on, a job that only waits backs off. No deadline of the job is left then. Each
  round that changes nothing doubles the pause, from `search_interval` up to one hour, both with the job's delay; a
  round that sees a change goes back to `search_interval`. A job does not back off while it sees a spend of either
  payment that is not final yet. Before that lock time the pauses stay short, with a look at each deadline; this
  holds for the read of the secret of the maker's claim and for the wait for a claim of the maker payment to become
  final too. The coin's own answer that the refund can go in some seconds only shortens a pause.
- Jobs are kept over a restart. A job is stored once the swap's trading fee was checked, in the file
  `RELOADED_WATCHER_JOBS.db` next to `MM2.db` in the wallet's folder under `dbdir`. After a restart each stored job
  continues once both of its coins are activated, with the same deadlines and the same delay (a job stored by an
  earlier version runs with no delay), so a swap whose taker went offline is still claimed or refunded. The file
  belongs to the wallet that took the jobs: a node started with another wallet does not continue them. Back the file
  up with the rest of `dbdir`.
- A job's record is kept for 7 days after the job ended. Until then the same swap data starts no new job, even when
  the taker hands it again.
- A watcher does not watch a coin it activated with a hardware wallet, although a watcher signs nothing.
- A watcher also runs in the browser build. There it keeps its jobs in memory only, so they are not kept over a
  restart.

**Listing a watcher's jobs.** The method `watcher::jobs` (mmrpc 2.0, native builds only) lists the stored jobs
of the wallet's folder, one page at a time. It reads the file without changing it, and never creates it. A node
that never was a watcher has no file and gets an empty list. A node that was a watcher in an earlier run still
lists its jobs while `is_watcher` is off. Every member of `params` is optional:

| Member | Default | Meaning |
|---|---|---|
| `limit` | `50` | Jobs per page, at most 500. `0` gives only `total`. |
| `page_number` | `1` | The page, counted from 1. |
| `include_ended` | `true` | `false` lists only the jobs that have not ended. |

```json
{"userpass": "...", "mmrpc": "2.0", "method": "watcher::jobs", "params": {"limit": 10, "include_ended": true}}
```

```json
{"mmrpc": "2.0", "result": {"total": 2, "limit": 10, "page_number": 1, "jobs": [
  {"uuid": "5b0d3c84-9a43-4a6c-9f53-2d1e7c4b8a10", "taker_coin": "RIN", "maker_coin": "LTC",
   "state": "payment_checked", "job_end": 1801234567, "ended_at": null, "outcome": null, "own_tx_hash": null},
  {"uuid": "0f6e2a1b-7c3d-4e5f-8a9b-1c2d3e4f5a6b", "taker_coin": "LTC", "maker_coin": "RIN",
   "state": "ended", "job_end": 1800000000, "ended_at": 1797500000, "outcome": "refunded_by_watcher",
   "own_tx_hash": "<transaction id>"}]}}
```

- Jobs that have not ended come first, the latest `job_end` first, then the ended jobs, the latest `ended_at`
  first.
- `state` is how far a job got: `fee_checked`, `payment_checked` or `ended`.
- `job_end` is the time limit of the job and `ended_at` the time it ended, both in seconds since the epoch.
- `outcome` is one of `claimed_by_watcher`, `refunded_by_watcher`, `claimed_by_taker`, `refunded_by_taker` or
  `stopped_on_error`, or `null` while the job runs.
- `own_tx_hash` is the id of the watcher's own claim or refund, or `null` when it sent none.
- The list shows no swap data, no signed transaction and no key.
- `total` counts the stored jobs that pass `include_ended`, on every page alike. It also counts a job that this
  build cannot show: such a job is left out of the page, so a page can be shorter than `limit`, and the node logs
  one warning for each call whose page leaves such a job out.

Errors:

| `error_type` | HTTP status | When |
|---|---|---|
| `InvalidLimit` | 400 | `limit` is above 500. |
| `NewerLayout` | 500 | The file was written by a newer version with a layout this build does not read. The file is left as it is. |
| `StoreReadError` | 500 | The file exists but cannot be read, or a write of the watcher kept it locked for more than a second. |

A `page_number` of 0, or a member of the wrong type, is refused like any malformed request, before the method
runs. The method opens the file read-only. If a watcher run was cut off during a write, a node that is not a
watcher can get `StoreReadError` until it runs as a watcher once, which finishes the cut-off write.

**Mixed setups.** A KDF Reloaded taker works with GLEEC KDF watchers and the other way round. A GLEEC KDF watcher
listens only for coins activated with the `enable` method. When the maker of a swap holds different keys on its two
coins, which is the usual case under an HD wallet, only KDF Reloaded watchers can finish that swap.

> **Compatibility:** the settings mean the same as in GLEEC KDF. KDF Reloaded adds the per-key and total job
> limits, the transaction-index rule, the copies before the payment and on resume, jobs kept over a restart, the
> method `watcher::jobs` and the extra key for HD makers. See [GLEEC compatibility](GLEEC_COMPATIBILITY.md).

Read more: CRD chapter 09, §9.10A and §9.10B with its status notes; the plan
[`v1-taker-watchers`](plans/v1-taker-watchers.md).

## Adding a New Network

1. Create `mm2src/mm2_net_config/src/netid_XXXX.rs`
2. Implement a unit struct and the `NetConfig` trait
3. Register it in `net_config_for()` in `mm2src/mm2_net_config/src/lib.rs`
4. Add the netid to `SUPPORTED_NETIDS`
5. Update this document
