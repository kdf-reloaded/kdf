# Plan: a UTXO coin read through its own daemon works with a descriptor wallet

**Status:** planning — **Last reviewed:** 2026-12-31

**CRD:** Reloaded-original, clean side. One dated status note in ch.38 (the native daemon client, next to
R38.6.9b); no cleared sentence is edited.

> **Context.** A UTXO coin enabled in native mode (the `enable` method, or `"mode": {"rpc": "Native"}` of
> `task::enable_utxo::init`) reads its balance, its unspent outputs and its history through the wallet of the coin's
> own daemon. The node imports the address of each swap payment with `importaddress`, and two of its reads pass the
> `include_watchonly` argument. Bitcoin Core 30.0 can no longer create or load a legacy wallet, and it removed
> `importaddress`, the `include_watchonly` argument of every call that had it, and the `iswatchonly` field of every
> answer that had it (Bitcoin Core 30.0 release notes, "Wallet"). A native BTC node therefore needs Bitcoin Core 29 or
> earlier today. This plan makes the native mode work with a descriptor wallet and keeps the legacy path for the
> daemons that still use one.

## Decided (maintainer's decisions of 2026-12-30)

1. **Descriptor wallets are supported in 0.7.0.** A native coin works with Bitcoin Core 30 and later.
2. **The wallet the node uses.** The node uses a wallet of its own, named from a fixed prefix and a short id of the
   node, so that several nodes can use one daemon:
   - the name is `kdf-` followed by the first 8 hex digits of the node's `rmd160` (the hash the node's databases are
     named by; stable for one seed), for example `kdf-1a2b3c4d`;
   - the node loads the wallet if the daemon has it and it is not loaded, and creates it at step 3 of decision 4, as a
     watch-only descriptor wallet with no keys (`disable_private_keys` and `blank` true): an `addr()` descriptor
     cannot be imported into a wallet with private keys;
   - every request of the coin goes to the wallet's address on the daemon (`/wallet/<name>`);
   - the node logs the name once when the coin is activated.
3. **The wallet's own address.** When the node's address of the coin is not in that wallet, the activation fails
   with a text that names the import command for that exact wallet name. The node imports nothing for its own
   address and starts no scan of the chain: on a main chain such a scan can take hours, and only the operator knows
   from when the address was used. A wallet the node has just created is empty, so the first activation on a daemon
   fails with that text, and the next one, after the import, succeeds. This is by design.
4. **Which wallet, in order.** Some daemons cannot create a named wallet at all, or have no descriptor wallets (for
   example daemons built on Bitcoin Core 0.14 code). At activation the node takes:
   1. the wallet of decision 2, when the daemon has it loaded or can load it;
   2. otherwise, when the daemon's default wallet is a legacy wallet (`getwalletinfo` without `descriptors`, or with
      `descriptors` false), that wallet as today, with `importaddress` and `include_watchonly`;
   3. otherwise (a descriptor default wallet, or no wallet loaded), the wallet of decision 2, which it creates.
5. **Decision 3 applies on every path.** On the legacy path its text names `importaddress`. This changes the
   behavior for a node that uses a legacy wallet today: a missing own address now fails the activation with the
   import command, where the coin used to show an empty balance. The CHANGELOG names it as a breaking change.

## Decided (maintainer's decisions of 2026-12-31)

6. **A switch for the daemon at activation.** A native coin's activation takes the boolean `require_local_daemon`,
   default `true`:
   - `true`: the activation must reach the daemon. It takes the wallet by decision 4 and checks the node's own address
     by decision 3. When the daemon cannot be asked, the activation fails with a text that says so for the coin.
   - `false`: the activation asks the daemon nothing. The wallet is taken and the own address
     checked at the first request that reaches the daemon. A failure there is not kept: each later request tries
     again, so the coin works as soon as the daemon answers. Until then each request fails with a text that says the
     daemon could not be used, and a missing own address gives the text of decision 3. The node does not fall back to
     Electrum servers (decision of 2026-12-31 on the meaning of `false`).
   - The response to an activation with `false` (maintainer's decision of 2027-01-01): the usual shape, with
     placeholders where the daemon would be read. `enable` gives `balance` and `unspendable_balance` as `"0"`; the
     task methods give `current_block` `0` and a `wallet_balance` with zero balances (a single-address key: its own
     address; an HD wallet: its account, created without a scan when it is missing, with the activated address;
     maintainer's decision of 2027-01-01 on the review of step 2); `enable_bch_with_tokens` gives `current_block`
     `0` and, when balances are asked for, zero balances for BCH and each SLP token. All add
     `"daemon_read_deferred": true`, absent in every other case. The coin stays enabled. Wallets read the key and
     then the balance with `my_balance`.
   - No other daemon read at activation with `false` (maintainer's decision of 2027-01-01 on the review of step 2):
     a coin entry with `txfee` `0` has its fee method found by the first fee estimate and kept, and a QRC20 token entry without
     `decimals` is refused with a text that names the key. The decimals are a fixed value of the built coin, so they
     cannot wait for a first read.
   The CHANGELOG names the switch and its default in the breaking change of decision 5.
7. **Native mode with a Trezor.** The Trezor path has no address of its own when the coin is built, so decision 3
   cannot apply to it. It is not changed in step 2 and keeps the legacy form: native mode with a Trezor needs a
   daemon with a legacy wallet. NETWORK_CONFIG names this as a known limit. Proper support is step 4.
8. **`listsinceblock`.** Its `include_watchonly` argument is handled as site 2: it is not sent on a descriptor
   wallet. See site 2.

## Choices of this plan

- **The id.** `rmd160` is chosen over the P2P peer id. The daemon's wallet holds the node's addresses anyway, and
  on a node without HD derivation `rmd160` is the hash in its address, so the name tells the daemon nothing new. The
  peer id is seen by the network, and a name made from it would tie the daemon's wallet to the node's P2P identity.
- **No override.** The activation request names no wallet; decision 4 covers the daemons that cannot use the name.

## Sites

1. The imports of a swap payment's address (`utxo_common_swap.rs`): the send of a payment (three sites; an error fails
   the send) and the validation of a v2 taker funding (one site; the error is logged).
2. The two reads with `include_watchonly`: the history (`listtransactions`, through `list_transactions` and
   `list_all_transactions`) and the check at a restart whether the node's payment was already sent
   (`listreceivedbyaddress` in `check_if_my_payment_sent`). Added on 2026-12-31 (decision 8): `listsinceblock`
   (through `list_since_block`, read by the search for a payment's spend and by the read of the wallet's transactions
   mined since a block) passes the same argument and is handled the same way.
3. The check whether an address is in the wallet (`is_address_imported`: `validateaddress`, then `getaddressinfo`).
   A current daemon's `validateaddress` has no `ismine`, so the `getaddressinfo` fallback is always taken, and its
   answer is read into a type whose `iswatchonly` is required. Bitcoin Core 30.0 no longer sends that field, so the
   read fails, and with it the check at a restart of site 2 and the check of decision 3.
4. The balance and the unspent outputs (`listunspent`, three sites): no argument changes; the lab confirms that the
   outputs of an `addr()` descriptor are listed.
5. The wait for a transaction's confirmations (`wait_for_confirmations` of the native client, `rpc_clients.rs`) reads
   the transaction with `getrawtransaction`. Without a transaction index a daemon answers a mined transaction it does
   not hold in its memory pool with its code for an unknown transaction, so a swap stage that waits for its own
   transaction cannot see it confirmed. The lab row without a transaction index below shows what happens. Then
   either NETWORK_CONFIG names `txindex=1` as required for a coin read through its own daemon, or the wait reads the
   wallet's own transactions through the wallet (`gettransaction`). The choice is made from that row.
6. The same wait counts the daemon's answer for an unknown transaction, sent with an HTTP error status, as a failed
   read: its timeout text says that the read failed, and every round writes an error line. It is read as the answer
   it is, as the claim fee raise reads it (PR #788).
7. Not changed: the shielded coins' native calls (their daemons keep legacy wallets). They call the same shared
   functions (`is_address_imported`, `list_received_by_address`, `import_address`), which keep the legacy form for
   them.

## The change

- *Step 1 of decision 4.* The node asks `listwallets`. When the wallet of decision 2 is listed, it is loaded; when
  it is not, `loadwallet` is asked for it, and an answer that the wallet does not exist means step 1 does not apply.
  A daemon without named wallets answers `listwallets` or `loadwallet` with the code -32601 (no such method): it
  cannot use the name, and step 2 follows.
- *Step 2 of decision 4.* `getwalletinfo` is asked at the daemon's root address. The codes -18 (no wallet is loaded)
  and -19 (no wallet named, while two or more are loaded) both mean that there is no default wallet: step 3
  follows. The case -19 is the one of several nodes on one daemon.
- *The address of the requests.* The client keeps its address as it is for its name in texts and for the match of
  the nodes of swap evidence (`node_matches` with the client's address in the coin builder). Only the requests go
  to `/wallet/<name>`, added when the request is built, once a wallet of decision 2 is in use; on the legacy path
  they go to the root address as today.
- *Site 3.* `iswatchonly` is read as optional. On a descriptor wallet `ismine` alone says that the address is in
  the wallet; on a legacy wallet `ismine` or `iswatchonly`, as today.
- The kind of the wallet is read once per coin from `getwalletinfo` (`descriptors`); an answer that cannot be read
  fails the activation with a text that quotes no server text (R38.6.9b).
- On a descriptor wallet an import is `importdescriptors` with one request: the descriptor `addr(<address>)` with its
  BIP 380 checksum, computed by the node, the time stamp `now` (as `importaddress` without a scan today) and the
  address as its label. An answer with `success` false is an error.
- On a descriptor wallet the two reads of site 2 send no `include_watchonly` argument. On a legacy wallet nothing
  changes.
- The import command that the text of decision 3 names carries the full descriptor with its checksum and the wallet
  name; the operator chooses the time stamp.

## Steps

1. This plan.
2. The change of the sites above with its unit tests, one PR, with the switch of decision 6. The NETWORK_CONFIG
   section "A UTXO coin read through its own daemon" is updated in the same PR.
3. The lab rows below, then site 5's choice and the NETWORK_CONFIG section updated from them.
4. Native mode with a Trezor (decision 7): the wallet of decision 2 and a check of the address once the device has
   given it. Planned later.

## Tests and lab

- Unit tests: the kind of the wallet (`descriptors` true, false, absent, an unreadable answer); the order of the
  legacy path; the wallet name from a given `rmd160`; the load, the creation and the URL of the wallet; each import
  site on each kind, with its exact parameters; the BIP 380 checksum against the vectors of the BIP; an answer with
  `success` false; site 2 with and without `include_watchonly`; `is_address_imported` on a descriptor wallet's answer;
  the text of decision 3 on both paths.
- Lab, Bitcoin Core 30.x regtest with `txindex=1`, descriptor wallet: the first activation creates the wallet and
  fails with the text of decision 3; after the import the activation, the balance and the history; one legacy (v1)
  swap as maker and one as taker; one refund; a restart during a swap (site 2).
- Lab, Bitcoin Core 30.x regtest, descriptor wallet, no transaction index: one legacy swap, for site 5.
- Lab, Bitcoin Core 30.x regtest: two nodes on one daemon that also has a loaded wallet of its own, so that the
  second node meets the case -19 of step 2; each node ends with its own wallet.
- Lab, Bitcoin Core 27 regtest: a wallet of decision 2, a descriptor wallet, beside a legacy default wallet (step 1
  wins).
- Lab, a legacy wallet (Bitcoin Core 27): the activation without the own address fails with the text of decision 3
  naming `importaddress`; after the import, one legacy swap, to show the legacy path is otherwise unchanged.
- Unit test for site 6: the answer for an unknown transaction with an HTTP error status is not a failed read.
- Unit tests for decision 6: `require_local_daemon` absent, `true` and `false`; a daemon that cannot be asked at an
  activation with `true`; `false` with the daemon down at the activation and up later; `false` with the own address
  missing at the first request and imported after it; a value that is not a boolean; two first requests at once take
  one wallet; `enable` and `enable_utxo` with `false` and the daemon down succeed with the placeholder zeros and
  `"daemon_read_deferred": true`, and with `true` carry no such key.
- What the lab rows above must also show, because no unit test can (step 2 chose these from the daemon's documented
  answers):
  - on Bitcoin Core 30, `getaddressinfo` answers `ismine` true for an address imported with an `addr()` descriptor
    into the wallet of decision 2, so the check of decision 3 can pass;
  - `createwallet` with `disable_private_keys` and `blank` true, `descriptors` true and `load_on_startup` true is
    accepted on Bitcoin Core 27 and 30;
  - `importdescriptors` with the time stamp `now` is accepted on that blank wallet, and the label is kept;
  - `listunspent`, `listtransactions` and `listsinceblock` list the outputs of an `addr()` descriptor, and the search
    for a payment's spend finds the spend through `listsinceblock` without `include_watchonly`;
  - `loadwallet` answers -18 for a wallet the daemon does not have, on Bitcoin Core 27 and 30;
  - a daemon built on Bitcoin Core 0.14 code answers `getwalletinfo` without `descriptors` (step 2 of decision 4).

## Non-goals

- An automatic import of the node's own address, or a scan of the chain.
- Wallets of the shielded coins' daemons.
- A wallet name chosen by the operator.
- A fallback from the daemon to Electrum servers.
