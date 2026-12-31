# Operator quickstart

This guide takes a clean Linux host to a running KDF Reloaded node from the signed `v0.6.1-beta.1` release:
download and check the binary, write a minimal configuration, start the node, activate one UTXO coin and one EVM
coin, and place and cancel an order. It names the settings that are new in 0.5.0 and says where the node keeps its
logs and data.

It does not replace the API reference. For the full request and answer shapes of every method, see the
[Komodo DeFi Framework documentation](https://komodoplatform.com/en/docs/komodo-defi-framework/); the differences
are listed in [`RELOADED_VS_GLEEC.md`](../RELOADED_VS_GLEEC.md) and
[`API_REFERENCE_DEVIATIONS.md`](API_REFERENCE_DEVIATIONS.md).

> **Beta software.** This is a beta release. Start with small amounts, and read the
> [breaking changes and upgrade notes](../CHANGELOG.md#breaking-changes-and-upgrade-notes) before you use it with
> an existing wallet.

## 1. Requirements

- 64-bit Linux with glibc 2.31 or newer (Debian 11 or newer, Ubuntu 20.04 or newer, RHEL or Rocky 9). ARM boards
  and other systems: see [`RELEASE_ARTIFACTS.md`](RELEASE_ARTIFACTS.md).
- `curl`, `gpg` and `sha256sum`.
- A clock that is kept right, for example with `systemd-timesyncd` or `chrony`. The node checks the clock at
  start and refuses to start when it is more than 10 seconds off (see [the table in step 3](#3-configuration)).
- Outgoing UDP port 123 for that clock check, and outgoing TCP to the coins' servers and to the network's seed
  nodes.
- A user account of its own for the node. Do not run it as root.

## 2. Download and check the release

All commands run in one directory, for example `~/kdf`.

```sh
mkdir -p ~/kdf && cd ~/kdf
TAG=v0.6.1-beta.1
BASE=https://github.com/kdf-reloaded/kdf/releases/download/$TAG
curl -fLO "$BASE/kdf-$TAG-x86_64-unknown-linux-gnu"
curl -fLO "$BASE/SHA256SUMS"
curl -fLO "$BASE/SHA256SUMS.asc"
curl -fL -o takologi.asc "https://raw.githubusercontent.com/kdf-reloaded/kdf/$TAG/docs/keys/takologi.asc"
```

Check the signature of the checksum list, then the checksum of the binary:

```sh
gpg --import takologi.asc
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS
```

`gpg --verify` must report a good signature from the key with the fingerprint
`FEE1 ACA5 2C65 FF3E BF31 818C B559 5E17 52BC 2A82`. `gpg` may add that the key is not certified with a trusted
signature; compare the fingerprint it prints with the one above. `sha256sum` must print `OK` for the binary. Stop
if either check fails.

```sh
mv "kdf-$TAG-x86_64-unknown-linux-gnu" kdf
chmod +x kdf
```

On a 64-bit ARM host take `kdf-$TAG-aarch64-unknown-linux-gnu` instead; every file name is listed in
[`RELEASE_ARTIFACTS.md`](RELEASE_ARTIFACTS.md).

## 3. Configuration

The node reads two files from the directory it starts in: `MM2.json`, its own settings, and `coins`, the
definitions of the coins it may activate. The environment variables `MM_CONF_PATH` and `MM_COINS_PATH` point to
other paths.

### The coins file

Take the community-maintained coins file from the [coins repository](https://github.com/netid8762/coins):

```sh
curl -fL -o coins https://raw.githubusercontent.com/netid8762/coins/nogeo/coins
```

The node activates a coin only if `coins` has an entry for its ticker. RIN and BNB, the examples below, are in the
file; a coin that is not needs an entry first (see [Adding a coin entry](#adding-a-coin-entry)). Keep the file
current: an old file can lack settings that swaps need, such as gas limits.

The same repository also holds the public server lists of the coins (the `electrums` and `ethereum` folders) and
the seed nodes of the network (`seed-nodes.json`, see [Seed nodes](#seed-nodes)).

### Adding a coin entry

A coin whose ticker is not in `coins` cannot be activated: the activation answers with an error that ends in
"assuming that coin is not supported". Add an entry for it to the array in `coins` before you
start the node; the file is read at start.

An entry carries the coin's chain parameters. As a worked example, this is the entry of a UTXO coin, RIN, from the
coins file, shortened to its main members:

```json
{
  "coin": "RIN",
  "name": "rincoin",
  "fname": "Rincoin",
  "rpcport": 9556,
  "pubtype": 60,
  "p2shtype": 122,
  "wiftype": 188,
  "txfee": 10000,
  "dust": 5460,
  "segwit": true,
  "bech32_hrp": "rin",
  "sign_message_prefix": "rincoin Signed Message:\n",
  "mm2": 1,
  "required_confirmations": 2,
  "avg_blocktime": 60,
  "protocol": { "type": "UTXO" },
  "derivation_path": "m/44'/9555'"
}
```

| Field | Meaning |
|---|---|
| `coin` | The ticker used in every request. |
| `name`, `fname` | The coin's short and full name. |
| `pubtype`, `p2shtype`, `wiftype` | The version bytes of its addresses, script addresses and private keys. |
| `segwit`, `bech32_hrp` | Whether the coin has SegWit, and the prefix of its SegWit addresses. |
| `taproot_send` | Whether a withdraw may pay to a Taproot address. Set it only for a chain on which Taproot is active; it needs `segwit` and `bech32_hrp`, and absent means off. |
| `txfee` | The fee rate in the smallest unit per kilobyte; absent means 1,000, and `0` asks the servers for an estimate. |
| `dust` | The smallest output the network relays, in the smallest unit. |
| `sign_message_prefix` | The prefix of the coin's signed messages. |
| `mm2` | `1` lets the coin trade. |
| `required_confirmations` | How many confirmations a swap payment of this coin needs by default. |
| `avg_blocktime` | The average time between blocks, in seconds. |
| `protocol` | The coin family; `UTXO` here. |
| `derivation_path` | The start of the coin's HD wallet path. |
| `rpcport` | The RPC port of the coin's full node, used in native mode. |

Take the values from the coin's own project and check each one: a wrong value can produce addresses or
transactions the network does not accept, and a coin's values can change with its network upgrades. The coin is
then activated as in [step 5](#5-activate-coins), with its own Electrum servers on at least two hosts.

### A minimal `MM2.json`

```json
{
  "gui": "kdf-reloaded-quickstart",
  "netid": 8762,
  "passphrase": "<your 12 or 24 word seed phrase>",
  "rpc_password": "<8 to 32 characters>",
  "dbdir": "/home/kdf/kdf-db",
  "seednodes": ["seed01.netid8762.fans", "seed02.netid8762.fans", "seed02.swapscope.net",
                "mm2seed.shorelinecrypto.com", "peer1.rincoin.online"]
}
```

- **`passphrase`** is the wallet seed: everything the node controls is derived from it. Use a new seed phrase
  for the node, generated by a wallet or tool you trust, and keep a copy offline. Never reuse a seed phrase that
  appears in examples. Protect the file: `chmod 600 MM2.json`.
- **`rpc_password`** protects the RPC interface. It must be 8 to 32 characters long, contain a digit, a lowercase
  and an uppercase letter and a character that is neither, must not contain the word "password", and must not
  repeat one character three times in a row; the node does not start otherwise.
- **`netid`** selects the trading network: 8762 (AtomicDEX) or 6133 (GLEEC DEX). The fees of each network are in
  [`NETWORK_CONFIG.md`](NETWORK_CONFIG.md#supported-networks).
- **`dbdir`** is where the node keeps its databases (see [step 8](#8-logs-and-data)). The default is `DB` in the
  start directory. Use an absolute path on a disk that is backed up.
- **`seednodes`** lists the seed nodes of the network. Neither network has seed nodes built in; without this list
  the node starts but finds no peers until another node connects to it. See [Seed nodes](#seed-nodes) below for
  the hosts of each network.

The RPC interface listens on `127.0.0.1:7783` and accepts requests only from this host. Keep it that way, or
put an authenticated proxy in front of it.

### Seed nodes

A node joins one network, the one its `netid` names, and reaches it through that network's seed nodes. The seed
nodes of one network do not serve the other, so the `seednodes` list must match the `netid`.

The seed nodes of a network are published in the file `seed-nodes.json` of a coins repository, one entry per host
with its `netid`. Print the hosts of netid 8762:

```sh
curl -fsL https://raw.githubusercontent.com/netid8762/coins/nogeo/seed-nodes.json | grep '"host"'
```

The lists below are as of 2026-11-28. Seed nodes are run by volunteers and change; check the source for the
current hosts.

| `netid` | Seed nodes | Source |
|---|---|---|
| 8762 (AtomicDEX) | `seed01.netid8762.fans`, `seed02.netid8762.fans`, `seed02.swapscope.net`, `mm2seed.shorelinecrypto.com`, `peer1.rincoin.online` | [`seed-nodes.json`](https://github.com/netid8762/coins/blob/nogeo/seed-nodes.json) of the coins repository above |
| 6133 (GLEEC DEX) | `seed01.cipig.net`, `seed02.cipig.net`, `kdfseed1.decker.im`, `staking1.gleec.com`, `staking2.gleec.com`, `seed01.swapscope.net` | The entries with `"netid": 6133` in [`seed-nodes.json`](https://github.com/GLEECBTC/coins/blob/master/seed-nodes.json) of that network's coins repository |

After the start, check that the node reached its seed nodes ([step 4](#4-start-the-node-and-check-its-version)).
More about seed nodes and redials: [Seed Nodes](NETWORK_CONFIG.md#seed-nodes).

### Settings new in 0.5.0

All of them are optional top-level members of `MM2.json`; leave them out to get the default.

| Setting | Default | Change it when |
|---|---|---|
| `swap_evidence_allow_single_host` | `true` | Set `false` to require two hosts, or a trusted node, for every coin. With `true`, a coin whose configured server list names one host trusts that host (see [step 5](#5-activate-coins)). |
| `swap_evidence_node` (activation field, per coin) | not set | You want a swap of that coin to act on one node of its list alone, for example your own server. When that node does not answer, the swap waits. |
| `swap_evidence_probe_attempts` | `3` | The check before a swap starts gives up on a host after this many questions in a row; raise it on a slow link. |
| `swap_evidence_probe_timeout_s` | `5` | The time limit of one such question, in seconds; raise it for servers far away. |
| `swap_evidence_host_log_interval_s` | `3600` | How often the log repeats the line about a silent host while nothing changes, in seconds. |
| `setprice_replace_after_checks` | `false` | Set `true` so that `setprice` with `cancel_previous` cancels your previous orders on the pair only after the new order passed all its checks. A failed re-pricing then leaves the old orders live at their old price. |
| `ntp_servers` | `0.pool.ntp.org` to `3.pool.ntp.org` | Your network blocks the public NTP pool, or you run your own time servers: list up to 8 servers. `[]` turns the clock check off. |
| `ntp_required` | `false` | Set `true` so that the node does not start, and refuses new orders and swaps, while no time server answers. |

The clock check runs at start, every hour, and after the computer slept or its clock was set. A clock more than
10 seconds off stops the start with an error that says by how much it is off; while the node runs, it refuses new
orders and swaps until the clock is right, and running swaps go on.

An invalid value of any of these settings stops the start with an error that names it. Read more:
[Clock Check](NETWORK_CONFIG.md#clock-check), [Swap evidence from one host](NETWORK_CONFIG.md#swap-evidence-from-one-host),
[Swap evidence readiness](NETWORK_CONFIG.md#swap-evidence-readiness).

## 4. Start the node and check its version

```sh
cd ~/kdf
MM_LOG=$HOME/kdf/kdf.log ./kdf
```

The node keeps running in the foreground. With `MM_LOG` set it writes its log to that file and prints nothing; the
first line of the log names the version, and the next lines name the configuration file, the coins file and the log
file in use. For a long-running node, run it under a service manager such as systemd with `WorkingDirectory` set to
`~/kdf`.

In a second terminal, keep the RPC password in a shell variable and ask for the version:

```sh
RPC=http://127.0.0.1:7783
PASS='<your rpc_password>'
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"version\"}"
```

The answer looks like `{"result":"R0.6.1-beta.1-<hash>","datetime":"<build time>"}`: `R` marks KDF Reloaded,
`0.6.1-beta.1` is the version and `<hash>` the source revision it was built from. Mention the whole `result` when
you report a problem.

Check that the node reached the network:

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"get_directly_connected_peers\"}"
```

The answer lists the connected peers with their addresses. The node dials several seed nodes at start and
closes connections it does not need, so two or more peers are the normal state; with fewer than two the node logs
the warning "P2P relays below low watermark" and dials more. An empty list together with that warning means that
no seed node was reached: check `seednodes` and `netid`. Without peers the node
still activates coins, but its orders reach nobody.

To stop the node, send `{"userpass":"...","method":"stop"}` or press Ctrl-C in its terminal.

## 5. Activate coins

### The two-node rule

Before a swap refunds a payment, or uses the swap's secret, the chain reads it acts on must agree between two
nodes of the coin on different hosts, or come from one node you named as trusted with `swap_evidence_node`. Two
ports of one host count as one node. So:

- list servers on at least two hosts for every coin you trade;
- a coin whose list names exactly one host trusts that host while `swap_evidence_allow_single_host` is `true` (the
  default); its activation answer then carries `"swap_evidence_single_host": true`, and the node logs one warning;
- a coin in native mode, served by your own full node, needs nothing more.

When the reads of a running swap do not agree, the swap waits and logs how to fix it; it never refunds or claims on
such a read. Read more: [the breaking change about two nodes](../CHANGELOG.md#breaking-changes-and-upgrade-notes)
and CRD [chapter 51 §51.6G](reloaded-rewrite/51-legacy-v1-swap-state-machine.md).

### A UTXO coin over Electrum (RIN)

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"electrum\",\"coin\":\"RIN\",
  \"servers\":[{\"url\":\"peer1.rincoin.online:50002\",\"protocol\":\"SSL\"},
               {\"url\":\"peer2.rincoin.online:50002\",\"protocol\":\"SSL\"},
               {\"url\":\"peer3.rincoin.online:50002\",\"protocol\":\"SSL\"}]}"
```

The answer has `"result":"success"`, the address and the balance. List at least three servers: with fewer, the node
cannot always tell a stale server from one that follows another chain, and it warns at activation (see
[Electrum server lists](NETWORK_CONFIG.md#electrum-server-lists)). The published server lists of the coins are in
the `electrums` folder of the coins repository.

### An EVM coin with two hosts (BNB)

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"mmrpc\":\"2.0\",\"method\":\"enable_eth_with_tokens\",
  \"params\":{\"ticker\":\"BNB\",
    \"nodes\":[{\"url\":\"https://bsc-dataseed3.bnbchain.org\"},{\"url\":\"https://bsc-rpc.publicnode.com\"}],
    \"swap_contract_address\":\"0xeDc5b89Fe1f0382F9E4316069971D90a0951DB31\",
    \"fallback_swap_contract\":\"0xeDc5b89Fe1f0382F9E4316069971D90a0951DB31\",
    \"erc20_tokens_requests\":[]}}"
```

The two nodes are on two hosts, so swap reads of BNB are agreed between them. The swap contract addresses and
further public nodes of each EVM coin are in the `ethereum` folder of the coins repository; take the addresses from
there for your coin. To trust one node alone, add `"swap_evidence_node":"<one url of nodes>"` to `params`.

### A TRON coin that can trade (TRX)

TRX and USDT-TRC20 in the netid 8762 coins file can trade: their entries do not say `"wallet_only": true`. The
activation of such a coin needs the swap contract, here the public TRON swap contract on mainnet. The address and
public nodes are in the `ethereum/TRX` file of the coins repository:

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"mmrpc\":\"2.0\",\"method\":\"enable_eth_with_tokens\",
  \"params\":{\"ticker\":\"TRX\",
    \"nodes\":[{\"url\":\"https://api.trongrid.io\"},{\"url\":\"https://tron-rpc.publicnode.com\"}],
    \"swap_contract_address\":\"TGXVt3xLM4771cZii7uGMyWkhogSiykTUw\",
    \"required_confirmations\":1,
    \"erc20_tokens_requests\":[{\"ticker\":\"USDT-TRC20\"}]}}"
```

- **Nodes.** List nodes of two different providers, or your own full node and one public node. Two endpoints of
  one provider under different host names count as two hosts, but they are one operator. An API key does not change
  that. Set `tron_api_key` for
  TronGrid (see [TRON node list and API key](NETWORK_CONFIG.md#tron-node-list-and-api-key)); keyless public
  endpoints refuse requests when they are busy.
- **The contract.** On the Nile testnet the contract is `TTTzsLDg81qoUkiEbeHsKbXZ4rWi1uFpo3`. At activation the node
  reads the contract's code from the nodes and trades only when it is the reviewed build. While the nodes cannot
  confirm it, the coin's new orders wait.
- **Confirmations.** One confirmation of a TRON transaction means its block is solidified, which takes about a
  minute.
- **Fees.** A contract call burns TRX for its energy unless the address has staked energy. Keep a TRX reserve for
  the payment and for a later claim or refund, also when you trade a TRC20 token.
- **TRX to receive a TRON coin.** The side that only receives TRX or a TRC20 token needs TRX too, because it pays for
  the claim. Before a swap starts, the node asks for at least 6.5 free TRX to receive TRX, or 15 free TRX to receive a
  TRC20 token. TRX set aside for other running swaps does not count as free. With less, the order or the swap is
  refused, for example with `Not enough TRX for swap: available 4.000003, required at least 6.5`. The figure is made
  of:
  - a fixed energy estimate for the claim, 65,000 energy for TRX and 150,000 for a TRC20 token, at the network's
    energy price (6.5 and 15 TRX at 100 SUN per energy);
  - less the energy that your staked TRX covers;
  - plus a small bandwidth fee when the address's free or staked bandwidth does not cover the transaction.

  The estimate is higher than the usual cost, because the claim cannot be simulated before the counterparty has paid.
  A TRX claim on mainnet in December 2026 used 15,252 energy and cost 1.53 TRX. Only the actual cost is spent.
- **Counterparties.** A TRON swap needs a KDF Reloaded node of version 0.6.0 or later on the other side. GLEEC KDF
  has no TRON swap.

To keep a TRON coin as a wallet only, add `"wallet_only": true` to its entry in your `coins` file; the activation
then needs no swap contract.

`get_enabled_coins` lists what is active:

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"get_enabled_coins\"}"
```

## 6. Place and cancel an order

A maker order offers one coin for another at a price. It needs a balance of the coin you offer:

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"setprice\",
  \"base\":\"RIN\",\"rel\":\"BNB\",\"price\":\"0.00002\",\"volume\":\"100\"}"
```

The answer carries the order and its `uuid`. By default `setprice` cancels your previous orders on the same pair
(`cancel_previous`); see `setprice_replace_after_checks` in [step 3](#settings-new-in-050) for how that cancel can
wait until the new order has passed its checks.

**A paused order.** When a coin of the pair cannot give the agreed chain reads right now (for example, fewer than
two of its hosts answer), the order is still accepted and saved, but it is not announced to the network. The
`setprice` answer then carries `"paused": true` and `"paused_reason"`, for example
`"RIN: swap evidence not available (fewer than two hosts answering)"`. `my_orders` and `order_status` show the same
two members while the order is paused, and the log has one warning per order that starts paused. The order is
announced again by the next order refresh once the coin's servers answer; nothing needs to be done. When an order
is not paused, these members are absent.

An order is also paused when too many of your wallet's transactions of a UTXO coin are waiting for a block. The
reason is then, for example, `"RIN: too many of this wallet's transactions are waiting for a block (24 of 23); wait
for the next block and try again"`. All orders of a pair are hidden only when none of them can be served. A large
order can therefore be shown as paused in `my_orders` while a smaller one of the same pair is still served. Once an
order of the pair can be served again, usually after the next block, the orders are announced again without your
help. See [Unconfirmed chain limit](NETWORK_CONFIG.md#unconfirmed-chain-limit).

The orders of a shielded coin such as ARRR are paused in the same way while the change of one of your own
transactions waits for a block and the notes you can spend now cannot pay an order's minimum volume. This happens
when several orders are backed by one note and one of them is partly filled. The reason is then, for example,
`"ARRR: the change of an own transaction is not confirmed yet"`. The orders keep their volume and are announced
again once the change is mined.

A taker's `buy` or `sell` on such a coin is refused with the `error_type` `SwapEvidenceNotReady` and a text that
names the coin and the reason; try again when its servers answer. When a server does not answer, the log names it:
`swap evidence: host <host:port> of <COIN> is not answering`. An Electrum server that is refused for its
certificate also gets a warning that says why, for example `its certificate was refused (it has expired)`.

List and cancel your orders:

```sh
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"my_orders\"}"
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"cancel_order\",\"uuid\":\"<uuid>\"}"
curl -s $RPC --data "{\"userpass\":\"$PASS\",\"method\":\"cancel_all_orders\",\"cancel_by\":{\"type\":\"All\"}}"
```

Cancelling an order works at any time, also while new orders are refused.

## 7. While a swap runs

Keep the node running until its swaps have finished: a swap needs the node for its claim or refund.
`my_recent_swaps` lists the swaps and `my_swap_status` shows one. A swap whose chain reads stay undetermined ends
as refund failed after a bounded wait, with a text that names the fix; after fixing the server list, run
`recover_funds_of_swap` for it. `my_swap_recovery_status` shows, for one swap, what earlier recovery calls did:
whether a transaction was sent, which one, or why not. It reads the node's own files only, so it also answers
after a restart and before the coins are activated. It always gives the id of a claim transaction; the bytes of a
claim are in the answer only when the request sets `"include_claim_bytes": true`. With
`"include_recovery_preview": true` and both coins activated it also looks at the chain and tells what a recovery
of a legacy swap would do now (`would_send` or `would_refuse`), and sends nothing. When an earlier recovery call
may already have sent its transaction and you did not get the answer, call `recover_funds_of_swap` with
`"use_recorded_tx": true`: where it can, the node answers or broadcasts again the transaction it recorded, in
place of building a new one.

When the claim of a taker cannot be sent, the node keeps trying until the claim is in or the maker's refund is
confirmed, also after a restart. Leave the node running. From the third failed try on, the member `claim_retry` in the
answers of `my_swap_status`, `my_recent_swaps` and `my_swap_recovery_status` shows how many tries failed, the kind of
the last error and the time of the next try. To try at once, for example after you have fixed the server list, call
`recover_funds_of_swap` for the swap: it starts a try and answers with its result.

A taker swap that an older version ended without its claim is looked at again when the node starts and both coins are
enabled; the log names each such swap. When the maker payment is still unspent, the swap goes on and claims it.

When the maker took its own payment back and your taker payment is still unspent, the swap refunds your payment by
itself; swaps that older versions ended this way are refunded when the node starts and both coins are enabled.

As a taker, the node hands the data of a legacy swap of UTXO coins, BCH or QTUM to swap watchers: other nodes that
claim or refund for you if your node is offline (`use_watchers`, default `true`). Nobody confirms that a watcher took
the swap, so keep your node running anyway. To run a watcher yourself, set `is_watcher` to `true`. Read more:
[Swap watchers](NETWORK_CONFIG.md#swap-watchers).

## 8. Logs and data

- **Log.** The node logs to its standard output. With `MM_LOG` set to a path that ends in `.log`, it writes the log
  to that file instead; the start lines say which file is used.
- **Data.** Everything else lives under `dbdir` (default `DB` in the start directory):
  - `<dbdir>/<identity>/`: one folder per wallet identity, named by a hexadecimal identifier. It holds `MM2.db`, the
    swap and order database, the swap files under `SWAPS/` (`SWAPS/MY` for your swaps, `SWAPS/STATS` for
    statistics), the saved orders under `ORDERS/`, the transaction history under `TRANSACTIONS/` and, on a watcher,
    `RELOADED_WATCHER_JOBS.db` with its stored watcher jobs;
  - `<dbdir>/` itself holds wallet files that do not belong to one identity.

Back up the whole `dbdir` while the node is stopped. The seed phrase alone restores the funds, but not the record of
running swaps: a swap that was in progress needs its files to claim or refund. The answers of `my_swap_status`,
`my_recent_swaps` and `active_swaps` carry a swap's record with some fields blanked, so a copy taken from them does
not replace the files under `SWAPS/MY`, and `import_swaps` skips such a copy.

## 9. Upgrade and downgrade

1. Let all running swaps finish (check `my_recent_swaps`); then stop the node. Do not upgrade with swaps still
   running: a release can refuse a coin at activation that the old version accepted (for example one whose chain
   time it cannot read), and a swap of a refused coin cannot be claimed or refunded until the coin is activated
   again, while its lock times run on.
2. Back up `dbdir` and `MM2.json`, and keep the old binary.
3. Read [Breaking changes and upgrade notes](../CHANGELOG.md#breaking-changes-and-upgrade-notes) of every release
   between your version and the new one. Some changes cannot be undone by going back, for example a database that
   is migrated on the first start, and some need a step from you before the upgrade.
4. Replace the binary, checked as in [step 2](#2-download-and-check-the-release), and start the node.

To go back, stop the node, restore the backed-up `dbdir` if the upgrade notes say that the new version changed it,
and start the old binary. The upgrade notes say for each such change what an older version can still read.
