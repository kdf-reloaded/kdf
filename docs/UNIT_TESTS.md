# Unit Tests

This document describes the unit tests added to improve coverage across the codebase.
All tests listed here are fully offline — they require no network, no running binary,
and no external services.

## Running Tests

```bash
# All unit tests (whole workspace)
cargo test --bins --lib

# Per-crate (faster iteration)
cargo test -p coins_activation --lib
cargo test -p mm2_main --lib ordermatch_tests
cargo test -p coins --lib -- eth::eth_tests::test_addr
cargo test -p coins --lib -- eth::eth_tests::test_gas_station_data
cargo test -p coins --lib -- eth::eth_tests::test_u256
cargo test -p coins --lib -- eth::eth_tests::test_wei
cargo test -p coins --lib -- rpc_response_tests coin_protocol_capability::

# The withdraw, QTUM, BCH and SLP tests of `coins`, offline (the CI row `withdraw-family`)
cargo test -p coins --lib -- withdraw qtum bch slp

# The Electrum client, pool and measurement tests and the QRC20 tests of `coins`, offline
# (the CI row `electrum-qrc20`)
cargo test -p coins --lib -- utxo::rpc_clients::electrum qrc20::

# Bounds on a value received from a peer (CRD ch.28 R16a, T4a)
cargo test -p common --lib msgpack_bounds::
cargo test -p mm2_p2p --features application --lib t4a_
cargo test -p coins --lib t4a_
cargo test -p mm2_main --lib t4a_

# The legacy taker-swap unit tests of `mm2_main`, offline with mocked coins (they run in the CI row
# `maker-outbox`)
cargo test -p mm2_main --lib -- lp_swap::taker_swap::

# The node tests of `mm2_main` that need no public server (the CI row `node-tests`)
cargo test -p mm2_main --lib --features regtest-netid -- mm2::mm2_tests::

# Every other lib test of `mm2_main`: all that the rows `ordermatch`, `maker-outbox` and `node-tests` do not
# select (the CI row `mm2_main-other`; its `--skip` list is in `.github/workflows/test.yml`)
cargo test -p mm2_main --lib -- --skip ordermatch_tests --skip maker_outbox:: --skip t_mp8_harness \
  --skip lp_swap::maker_swap:: --skip lp_clock_check:: --skip rpc::server_tests:: --skip lp_swap::taker_swap:: \
  --skip mm2::mm2_tests::

# All lib tests of the peer-to-peer crate (the CI row `p2p`)
cargo test -p mm2_p2p --features application --lib

# Every other lib test of `coins`: all that no other row or job selects by name (the CI row `coins-other`;
# its `--skip` list is in `.github/workflows/test.yml`)
cargo test -p coins --lib -- --skip eth::eth_tests::test_addr_from_pubkey_str \
  --skip eth::eth_tests::test_gas_station_data --skip eth::eth_tests::test_u256 \
  --skip eth::eth_tests::test_wei_from --skip eth::eth_tests::test_wei_to --skip rpc_response_tests \
  --skip coin_protocol_capability:: --skip z_coin:: --skip utxo::data_dir_tests \
  --skip eth::eth_tests::scripted_node_ports:: \
  --skip eth::eth_tests::search_for_swap_tx_spend_scripted::bounded_windows:: --skip t4a_ --skip withdraw \
  --skip qtum --skip bch --skip slp --skip siacoin:: --skip tendermint:: \
  --skip lp_coins_ops::postponed_family_switch_tests --skip utxo::rpc_clients::electrum --skip qrc20:: \
  --skip eth::eth_swap_dev_tests::

# The lib and integration tests of every other workspace crate (the CI row `other-crates`)
cargo test --workspace --lib --tests --exclude coins --exclude coins_activation --exclude mm2_main \
  --exclude mm2_p2p --exclude mm2_bin_lib --exclude lightning --exclude lightning-invoice \
  --exclude lightning-net-tokio --exclude testcontainers
```

## Tests that need public servers (`live-network-tests`)

Some tests connect to public servers: the DOC and MARTY Electrum servers of cipig, the Bitcoin, Bitcoin
Cash, Firo, Verus, Dogecoin and other Electrum servers, the Qtum testnet server (see below), the public
Ethereum dev node, a BCHD node, the Solana test networks, the public price service and `httpbin.org`. Such a test fails whenever a
server is down, slow or has changed, and that says nothing about the code. So these tests are off by
default. Each one carries this attribute right after `#[test]`:

```rust
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
```

A plain `cargo test` lists them as ignored. To run them, build with the cargo feature of the crate that
holds the test. The feature exists in `coins`, `mm2_main` and `mm2_net`, and does nothing else:

```bash
# Unit tests of the coins crate (UTXO, QRC20, BCH and SLP, Solana)
cargo test -p coins --lib --features live-network-tests utxo::utxo_tests::
cargo test -p coins --lib --features live-network-tests qrc20::

# The integration tests of mm2_main, which start a node and use public servers
cargo test -p mm2_main --lib --features regtest-netid,live-network-tests -- mm2::mm2_tests::test_my_balance

# The one test of mm2_net
cargo test -p mm2_net --lib --features live-network-tests test_slurp_req
```

The integration tests in `mm2_tests` need the `regtest-netid` feature (they start nodes on the test netid) and run
as library tests of `mm2_main`, with no Docker. The `docker_tests` binary is only for the tests that need the
local Docker chains: it pulls images and starts containers unless `_MM2_TEST_CONF` is set. The tests of
`mm2_tests` that need no public server run in CI; see [Node tests of `mm2_main`](#node-tests-of-mm2_main).

The QRC20 and SLP docker tests run in the CI job `docker-tests`. The command below runs them locally. It takes about
eight minutes without the build, and needs the host ports 7000, 8000, 9000 and 10000. At the start the runner removes
every running container of its two images.

```bash
scripts/with-test-passphrases.sh cargo test -p mm2_main --bin docker_tests --features regtest-netid -- \
  --test-threads=1 docker_tests::qrc20_tests docker_tests::slp_tests
```

What carries the attribute:

- `coins`: the tests of `utxo/utxo_tests.rs` that build an Electrum client or activate a coin on a public
  server (`electrum_client_for_test` waits for a first connection, so even a test that only checks a
  signature needs the server), the tests of `qrc20/qrc20_tests.rs`, `qrc20/history.rs`, `utxo/bch.rs` and
  `utxo/slp.rs` (all through the testnet coin helpers), the BCHD tests of `utxo/bchd_grpc.rs`, and the
  Solana tests that read a balance or send a transaction.
- `mm2_main`: the tests of `mm2_tests.rs` and its `mm2_tests/` modules that enable a coin on a public
  server, `test_process_price_request` (it fetches the public price service), and three tests of `docker_tests.rs` that need a public server besides the Docker nodes
  (`test_get_max_taker_vol_with_kmd`, `test_match_utxo_with_eth_taker_sell`,
  `test_match_utxo_with_eth_taker_buy`).
- `mm2_net`: `test_slurp_req`.

What does not, and why:

- Tests that use a local stub, a mock or the Docker nodes only.
- The `wasm32` tests, which run in a browser.
- The tests behind `zhtlc-native-tests`, which has its own feature and set-up.
- `test_withdraw_and_send`, `test_withdraw_legacy` and the few other tests with a plain `#[ignore]`: they
  stay ignored with or without the feature. The first two run in the `external-network-tests` CI job with
  `--include-ignored`; see [DISABLED_TESTS.md](DISABLED_TESTS.md).
- `polygon_check_if_my_payment_sent`, which skips itself when `POLYGON_RPC_URL` is not set.

No CI job runs a gated test unless it passes the feature on purpose. Most jobs that run unit tests select
their tests by name; four rows are catch-alls instead, so that a new test runs in CI without a change to the
workflow: `mm2_main-other` (every `mm2_main` lib test the named rows skip), `coins-other` (every `coins` lib test
the named rows and the `evm-geth-tests` job skip), `p2p` (all of `mm2_p2p`) and `other-crates` (every other
workspace crate). Of the rows that select by name, only the filters of the `withdraw-family` row
(`withdraw qtum bch slp`, added in batch 4), of the `electrum-qrc20` row (`utxo::rpc_clients::electrum qrc20::`)
and of the `node-tests` row (`mm2::mm2_tests::`) also match gated tests; a catch-all row takes every gated test
its `--skip` list leaves in. All these rows run without the feature, so the gated tests are ignored there and
the offline tests run. The `docker-tests` job selects three gated tests by name
(`test_withdraw_segwit`, `test_withdraw_cashaddresses` and
`test_withdraw_to_different_cashaddress_network_should_fail`), so it passes the feature. A new test that needs
a public server should carry the attribute, and it joins a CI job only if someone adds the feature to that
job on purpose. If a gated test fails, look at the server before you look at the code.

## Node tests of `mm2_main`

Location: `mm2src/mm2_main/src/mm2_tests.rs` and its `mm2_tests/` modules. CI cell: `node-tests`
(`cargo test -p mm2_main --lib --features regtest-netid -- mm2::mm2_tests::`).

Most of these tests start one or more real nodes: the test binary runs itself again as a child process
with the node configuration, on its own loopback address (`127.0.0.x`) and a test netid, and the test
talks to the node over its RPC port. The test netids exist only with the `regtest-netid` feature and have
no seed nodes. The test helper turns the start-up clock check off (`"ntp_servers": []`) unless the test's
own configuration sets that key, so a node start asks no time server.

Without `live-network-tests` the cell runs the tests that need no public server, no passphrase variable
and no Docker. It lists every other test of the module as ignored: those carry the `live-network-tests`
attribute above or a plain `#[ignore]` with its reason.

| Test | What is tested |
|------|----------------|
| `test_rpc` | A started node answers malformed and unknown requests with an error and the configured CORS origin, and answers `version` and `help` |
| `test_rpc_password_from_json` | An empty or non-string `rpc_password` stops the start; a configured one is required by a protected call |
| `test_rpc_password_from_json_no_userpass` | A protected call without `userpass` is refused |
| `test_mmrpc_v2` | The mmrpc 2.0 errors for a missing `userpass`, a wrong `userpass` and an unknown `mmrpc` version |
| `test_batch_requests` | A batch of a legacy call, an mmrpc 2.0 call and a call with a wrong `userpass` is answered item by item |
| `test_startup_passphrase` | A seed phrase, a WIF key and a `0x` hex key as the passphrase give the same public key |
| `test_get_public_key`, `test_get_public_key_hash` | The public key and its hash for a fixed passphrase |
| `test_swap_status` | `my_swap_status` and `stats_swap_status` answer an unknown swap with an error |
| `test_get_orderbook_with_same_orderbook_ticker` | An order book of two coins that share an order book ticker is refused for two UTXO entries of the same asset and answered for a UTXO coin and a token |
| `test_mm2_db_migration` | A node starts on a database folder that holds a swap file of the old layout |
| `test_start_and_stop_simple_market_maker_bot`, `test_start_and_stop_simple_market_maker_bot_from_ctx` | The bot starts once, refuses a second start, stops once and refuses a second stop; its price source is a closed loopback port |
| `log_test_status`, `log_test_printed_dashboard` | The log status line and the dashboard |

`test_mm_start` is also listed as passed. It is not a test: it is the entry point of the child processes
and does nothing unless the node configuration is passed to it.

## tQTUM tests and their Electrum server

Most of the tests that activate the Qtum testnet coin (`tQTUM`, and `QRC20` on it) read the
live testnet chain, so they are the exception to "fully offline" above: they need network access
to one server. The tests are in `mm2src/coins/utxo/utxo_tests.rs` (the `test_qtum_*` ones),
`mm2src/coins/qrc20/qrc20_tests.rs` and `mm2src/mm2_main/src/mm2_tests.rs`.

- **Server.** All of them list only `s6.electrum.qtum.site:51001` (plain TCP). It is the one
  public Qtum *testnet* Electrum server. The `qtum.info` hosts used earlier serve Qtum mainnet,
  so on them the test wallets were empty and no delegation or staker existed. Its TLS port
  presents an X.509 version 1 certificate, which this project refuses in every mode (CRD ch.38
  R38.6.4m item 5), so only the plain port is listed.
- **Slow answers.** The server can be slow to answer for a busy address. A request over an open
  connection gets a fixed 20 seconds (CRD ch.38 R38.6.4e item 2), which a test cannot raise; the
  `timeout_sec` of a server entry bounds only the connection set-up. If a test fails on a
  timeout, run it again before suspecting the code.
- **No broadcast.** The delegation tests (`add_delegation`, `remove_delegation`) only build and
  sign a transaction; none of these tests changes chain state.
- **Gated.** These tests carry the `live-network-tests` attribute above. The `r72a_qrc20_*` tests
  in `qrc20_tests.rs` are not among them: `r72a_qrc20_coin()` builds the token against a local
  stub Electrum server, so all of them run offline.
- **Offline QRC20 tests over a stub server.** `qrc20/qrc20_electrum_stub_tests.rs` (`t38_6_4q_*`)
  activates tokens and runs the history collector against `StubServer`
  (`utxo/rpc_clients/electrum_stub_server.rs`). The stub answers the QRC20 methods with results
  keyed by parameters (`set_params_result`, `set_params_prefix_result`), full JSON-RPC error
  objects (`set_error_object`, `set_params_error`) and unknown-method errors, and it records
  every request (`request_log`). These tests run in the `electrum-qrc20` CI row.
- **The docker-tests job** passes the feature for its three gated withdraw tests, and those tests
  set `electrum_tip_checks` to `false` in their node configuration. Public testnet servers can
  briefly answer different headers at the same height, for example during a reorganization, and
  an activation that finds such a difference fails by design (CRD ch.38 R38.6.4o item 12). The
  tests check withdrawals, not server agreement.
- The list lives in one place per test crate: `tqtum_test_servers()` in `utxo_tests.rs` (used by
  `qrc20_tests.rs` too) and `TQTUM_TEST_SERVERS` in `mm2_tests/electrums.rs`. Add a second testnet
  server there if one appears.

## coins_activation (35 tests)

Location: `mm2src/coins_activation/src/tests.rs`

These tests cover error types, From impls, HttpStatusCode mappings,
Display formatting, and serde round-trips for every public request/error type
in the crate.

| Category | Count | What is tested |
|----------|-------|----------------|
| EnableTokenError | 7 | Display, HttpStatusCode, From (CoinConfWithProtocolError, BalanceError, UtxoRpcError), JSON serialization |
| EnableTokenRequest | 3 | Valid deser, missing ticker, missing params |
| EnableL2Error | 4 | Display, HttpStatusCode, From, JSON tag |
| EnableL2Request | 2 | Valid deser, missing ticker |
| EnablePlatformCoinWithTokensError | 5 | Display, HttpStatusCode, From (2), JSON tag |
| EnablePlatformCoinWithTokensReq | 2 | Valid deser, missing ticker |
| TokenActivationRequest | 1 | Serde |
| InitTokensAsMmCoinsError | 1 | From TokenProtocolParseError |
| InitStandaloneCoinError | 6 | Display, HttpStatusCode, From (2), JSON tag (2) |
| DerivationMethod | 2 | Serialize Iguana/HDWallet |
| CoinAddressInfo | 2 | Serialize with balances |

## ordermatch (17 new tests, 65 total)

Location: `mm2src/mm2_main/src/ordermatch_tests.rs` (appended to existing file)

Pure-logic tests for order matching functions, builder validation, and serde.

| Category | Count | What is tested |
|----------|-------|----------------|
| alb_ordered_pair | 3 | Reversed order, same coin, case sensitivity |
| parse_orderbook_pair_from_topic | 6 | Empty, wrong prefix, no colon, only prefix, trailing colon, valid round-trip |
| OrderConfirmationsSettings | 4 | reversed(), double reverse identity, serde round-trip, Default |
| TakerOrderBuilder validation | 4 | base==rel, zero pubkey, no conf settings, success |
| MakerOrderBuilder validation | 4 | base==rel, no conf settings, price too low, success |
| Error Display | 2 | TakerOrderBuildError, MakerOrderBuildError |
| TakerRequest serde | 1 | Round-trip serialization |
| MatchBy serde | 3 | Any, Orders, Pubkeys variants |

Helpers added: `make_test_coin_pair()`, `default_conf_settings()`, `nonzero_pubkey()`.

## ETH utility tests (12 new tests)

Location: `mm2src/coins/eth/eth_tests.rs` (appended to existing file)

Pure tests for ETH utility functions that don't need a node connection.

| Category | Count | What is tested |
|----------|-------|----------------|
| addr_from_pubkey_str | 3 | Valid compressed key, invalid hex, wrong length |
| wei_from_gwei_decimal | 3 | 1 gwei, fractional gwei, large value |
| GasStationData serde | 3 | Standard format, Matic format (alias), missing field |
| u256_to_big_decimal | 2 | Round-trip, zero |
| wei_to_gwei_decimal | 1 | Round-trip |

## Capability words in protocol information

Location: `mm2src/coins/coin_protocol_capability.rs` (module `tests`) and the module
`t14_capability_word_tests` of `mm2src/mm2_main/src/ordermatch_tests.rs`. The coins tests run in the
`rpc-response` cell of `.github/workflows/test.yml`; the order-match tests run with `ordermatch_tests`.
They cover CRD chapter 59 §59.4A, test T14.

| Category | What is tested |
|----------|----------------|
| T14 (a) writer | Fixed bytes for one and two keys, ascending order, no duplicates, no empty map, first value kept unchanged |
| T14 (b) reader | Every input of the chapter, plus the nesting bound, over-long declared lengths and counts, the reserved marker, every marker family as a first value |
| T14 (c) first value | Both readers of a UTXO address format give the same result with the word appended |
| T14 (d) opt-in | A UTXO coin's protocol information is exactly its encoded address format; a coin of another family sends nothing |
| T14 (e) carriage | The three order-match messages and the synchronization answers carry the bytes unchanged; the trie root is equal with and without the word |
| T14 (f) decisions | A test coin that requires `tx_v6`: reservations and requests without it are neither connected nor reserved, with it both go ahead, and no swap or penalty record appears |

## Orders that lack a required capability are not listed

Location: the module `t16_capability_presentation_tests` of `mm2src/mm2_main/src/ordermatch_tests.rs`
(order book; runs with `ordermatch_tests`), and in the `coins` crate `mm2src/coins/coin_protocol_capability.rs`
(module `tests`), the module `sighash_suffix_gate_tests` of `mm2src/coins/utxo/utxo_tests.rs`, the module
`ironwood_v6_counterparty_tests` of `mm2src/coins/z_coin.rs` and `mm2src/coins/z_coin/z_note_lock_tests.rs`.
They cover CRD chapter 59 §59.4C, test T16. The order-book tests use a UTXO coin whose configuration entry sets
a sighash suffix, a second node whose own request handler answers as the relay, and no network.

Every T16 (g) test that expects a refusal checks three surfaces for the same request: the shared path with the
text error, the typed core of the method (`buy_core`, `sell_core`), which must fail with
`OrderNotMatchableMissingCapability` naming the coin, the capability and the named orders in ascending order
(HTTP 400, the refusal text as its `Display`), and the legacy handler, which must answer the refusal text. No
taker order, active record, request or subscription exists after any of them. Every test that expects the
request to proceed places it through the shared path and then through the typed core as well. The wire form
of the typed error is pinned in `mm2src/mm2_main/src/lp_ordermatch/order_rpc_tests.rs` (runs with
`order_rpc_tests`).

| Test | CRD | What is tested |
|------|-----|----------------|
| `t16_a_configuration_entry_of_a_coin_with_a_sighash_suffix`, `t16_a_configuration_entry_of_a_shielded_coin`, `t16_a_a_coin_of_another_family_and_an_unknown_coin_require_nothing` (coins) | T16 (a), R59.4C.1 | The required set read from a configuration entry: `sighash_suffix` for a UTXO, QTUM, BCH or QRC20 entry with a non-zero suffix, nothing with its switch off, with a zero suffix or with keys that do not parse; `tx_v6` for a shielded entry inside the window (built-in time, configured time or height), nothing before it, with its switch off or without an Ironwood upgrade; nothing for a coin of another family, a plain UTXO coin, an entry without a protocol and a coin without an entry |
| `t16_a_the_set_is_read_from_the_activated_coin_first_and_from_the_configuration_otherwise` (coins) | T16 (a), R59.4C.1 | The entry point reads the activated coin when the coin is activated and the configuration entry otherwise, with and without waiting; without waiting, while the registry of activated coins is in use, it reads the configuration entry |
| `ch59_t16_a_a_coin_with_a_suffix_requires_the_word_and_nothing_with_its_switch_off`, `ch59_t16_a_the_activated_coin_and_its_configuration_entry_give_the_same_set` (coins, UTXO) | T16 (a), R59.4C.1 | An activated UTXO coin with a suffix requires `sighash_suffix`, and nothing with its switch off or without a suffix; a coin built from a configuration entry and that entry give the same set |
| `ch59_t16_a_a_shielded_coin_requires_tx_v6_inside_the_window_only`, `ch59_t16_a_the_activated_coin_and_its_configuration_entry_give_the_same_set` (coins, shielded) | T16 (a), R59.4C.1 | The shielded coin's required set is the predicate of its acceptance check at every instant; for a configured or built-in Ironwood time or height the activated coin and its configuration entry agree, and a height discovered at run time is known to the activated coin only |
| `t16_b_missing_capabilities_reads_as_the_reader_does` (coins), `t16_b_an_order_is_presentable_exactly_when_it_declares_what_its_coins_require`, `t16_b_the_missing_capability_names_the_coin_and_judges_the_base_coin_first` | T16 (b), R59.4C.2 | The first value followed by the word is presentable; the first value alone, empty information and a malformed word are not, for the coin as base and as rel; all four are presentable for a pair that requires nothing; an order of the node's own is presentable with empty information |
| `ch59_t16_c_an_order_is_not_presentable_exactly_when_the_acceptance_check_declines_for_a_capability` (coins), `ch59_t16_the_coin_methods_give_the_required_set_the_acceptance_check_applies` (coins; needs the Sapling parameter files, else skipped) | T16 (c) | Over one table of UTXO coins (plain, with a suffix, switch off, segwit) and shielded coins (inside and before the window, switch off, no upgrade, configured and discovered height) and fourteen protocol-information values: a required key is missing exactly when the capability rule of the coin's acceptance check declines the value, and the acceptance check of a UTXO coin is its first-value test and that rule |
| `t16_d_orderbook_lists_one_ask_and_one_bid_with_the_totals_of_the_listed_orders` | T16 (d), R59.4C.3 | With one presentable and two unpresentable orders on each side, the legacy and the mmrpc-2.0 `orderbook` list one ask and one bid; counts, totals and running sums equal those of a book that holds the presentable orders alone; the stored book keeps all six |
| `t16_d_best_orders_of_both_generations_list_the_presentable_order_only` | T16 (d), R59.4C.3 | The legacy and the mmrpc-2.0 `best_orders`, buying and selling, by volume and by number, from either coin of the pair, list the presentable order only |
| `t16_d_the_event_stream_emits_nothing_for_an_unpresentable_order` | T16 (d), R59.4C.3 | The stream of a pair emits the arrival, the update and the removal of the presentable ask and bid, and nothing for the four others |
| `t16_d_an_order_filed_under_the_own_ticker_of_an_aliased_coin_is_listed_only_with_the_capability` | T16 (d), R59.4C.1, R59.4C.3 | On a node that trades the requiring coin under an order-book ticker, orders filed under the coin's own ticker are judged like any other: the event stream emits the presentable ask and bid only, and `best_orders` of both generations asked from the other coin of the pair lists the presentable order only |
| `t16_d_orderbook_depth_counts_presentable_orders_of_a_pair_the_node_holds` | T16 (d), R59.4C.3 | `orderbook_depth` counts one ask and one bid for a pair the node holds |
| `t16_e_the_answers_to_a_peer_contain_every_order`, `t16_e_the_answers_and_the_trie_root_are_those_of_a_node_without_the_requirement` | T16 (e), R59.4C.4 | The answers to a peer's full-order-book, best-orders (by volume and by number) and depth requests contain every order, in the same selection as before; the answers and the pair's trie root equal those of a node without the requirement, and the root differs from that of the presentable orders alone |
| `t16_f_a_thinned_answer_is_refilled_from_the_fetched_book_by_number`, `t16_f_a_thinned_answer_is_refilled_from_the_fetched_book_by_volume`, `t16_f_an_answer_that_loses_nothing_triggers_no_fetch`, `t16_f_a_failed_fetch_yields_the_relay_answer_without_the_unpresentable_orders`, `t16_f_a_fetch_that_no_relay_answers_yields_the_relay_answer_without_the_unpresentable_orders` | T16 (f), R59.4C.5 | A relay answer that holds only unpresentable orders yields the presentable order at a worse price after one fetch of the pair's book, by number and by volume; an answer that loses nothing fetches nothing and subscribes to nothing; a failed fetch, and a fetch that no relay answers, yield the relay's answer without the unpresentable orders |
| `t16_g_match_by_naming_one_held_unpresentable_order_is_refused`, `t16_g_a_named_order_that_is_not_held_proceeds`, `t16_g_one_presentable_order_of_two_named_proceeds`, `t16_g_match_by_public_key_and_no_match_by_proceed` | T16 (g), R59.4C.6 | `buy` and `sell` with `match_by` naming held, unpresentable orders are refused with the error text, and no taker order, active record, request or subscription exists afterwards; a named order that is not held, one presentable order of two (for `buy` and for `sell`), `match_by` by public key, `match_by` of kind any, no `match_by` and an empty list of orders proceed |
| `t16_g_a_named_order_of_another_pair_proceeds` | T16 (g), R59.4C.6 | For `buy` and `sell`, a named, held order of another pair proceeds although one of its coins requires a capability the order does not declare: a pair with no coin of the request, with the coin that requires nothing, and with the coin that requires the capability as base or as rel |
| `t16_g_a_named_order_on_the_side_the_request_cannot_match_proceeds`, `t16_g_one_named_order_the_request_cannot_match_is_enough_to_proceed` | T16 (g), R59.4C.6 | On the request's pair, an unpresentable order on the side the request takes is refused (`buy`: base and rel as the request names them; `sell`: swapped), and the same order on the other side proceeds; one held order the request cannot match among the named ones lets the request proceed, like an order the node does not hold |
| `t16_g_the_pair_and_the_side_are_compared_with_order_book_tickers` | R59.4C.6 | With a coin that trades under an order-book ticker, an order naming either ticker of the coin is judged on the matchable side (refused without the capability, with the coin named by its own ticker; proceeds with it) and is not judged on the other side or on another pair |
| `t16_g_a_named_order_of_the_nodes_own_proceeds` | T16 (g), R59.4C.6 | A named order of the node's own with empty protocol information proceeds, under a per-order key and under the node's persistent key; the same order of a peer is refused; one own order among the named ones is enough |
| `t16_g_the_refusal_names_the_coin_and_the_capability_of_the_named_order_with_the_lowest_identifier` | R59.4C.6 | With two held, unpresentable named orders that lack different capabilities of different coins, the refusal names those of the order with the lowest identifier, whichever the request lists first; within an order its base coin is judged before its rel coin, for `buy` and for `sell` |
| `taker_order_error_wire_forms` (case `OrderNotMatchableMissingCapability`), `order_not_matchable_missing_capability_wire_form` (`order_rpc_tests`) | R59.4C.6 | The typed error of the early refusal serializes with the `error_type` `OrderNotMatchableMissingCapability` and an `error_data` object with exactly the members `coin`, `capability` and `orders` (the identifiers as strings), has the HTTP status 400, and its `Display` text is the refusal text |
| `buy_and_sell_refuse_named_orders_that_lack_a_required_capability` (`order_rpc_tests`) | T16 (g), R59.4C.6 | For `buy` and `sell`, with two held orders of a peer on the matchable side that declare nothing: the typed core fails with `OrderNotMatchableMissingCapability` (the coin, the capability, the named orders in ascending order although the request lists them in descending order; HTTP 400), the legacy handler answers one location token and the refusal text, and no taker order is placed; once no coin requires anything, the same requests are placed on both surfaces |
| `t16_h_with_the_switch_off_orderbook_lists_every_order`, `t16_h_with_the_switch_off_orderbook_depth_counts_every_order`, `t16_h_with_the_switch_off_the_event_stream_emits_every_order`, `t16_h_with_the_switch_off_best_orders_lists_the_relay_answer_and_fetches_nothing`, `t16_h_with_the_switch_off_match_by_naming_an_unpresentable_order_proceeds` | T16 (h), R59.4C.7 | With the requirement's switch off, `orderbook`, `orderbook_depth`, the event stream, `best_orders` (no fetch) and `match_by` give the results of a node without the requirement |

## ARRR requires the version-6 capability word

Location: `mm2src/coins/z_coin.rs` (module `ironwood_v6_counterparty_tests`), `mm2src/coins/z_coin/z_note_lock_tests.rs`
and `mm2src/coins/coin_protocol_capability.rs` (module `tests`). The z_coin tests run in the `shielded`
cell (`cargo test -p coins --lib z_coin::`); the classifier test runs in the `rpc-response` cell. They
cover CRD chapter 39 R39.6.4f, test T39.6.4f. The pure functions take the clock as an argument.

| Test | What is tested |
|------|----------------|
| T39.6.4f (a) `t39_6_4f_a_protocol_info_is_the_address_format_then_the_word` | ARRR sends its address-format bytes followed by {`tx_v6`: `true`}; a configured time or height, or a discovered height, counts as an upgrade; a coin without one, and a build without version 6, send the bytes unchanged |
| T39.6.4f (b) `t39_6_4f_b_inside_the_window_a_counterparty_without_the_word_is_declined` | Absent, empty, first-value-only, malformed, truncated, `false` and empty-map information is declined with its cause; the word is accepted, with extra keys and trailing bytes ignored |
| T39.6.4f (c) `t39_6_4f_c_before_the_window_nothing_is_required_and_a_configured_height_opens_it` | Nothing is required one second before the window and with an activation time far ahead; a configured or discovered height alone opens it; a coin without an upgrade requires nothing; a time near the epoch does not wrap |
| T39.6.4f (d) `t39_6_4f_d_the_switch_and_the_gate_switch` | `require_v6_counterparty` defaults to `true`, `false` admits a counterparty without the word and still sends its own, and `ironwood_gate_disabled` changes no outcome |
| T39.6.4f (e) `t39_6_4f_e_logs_one_debug_per_decline_and_one_warning_per_hour`, `t39_6_4f_e_the_log_lines_do_not_carry_the_protocol_information` | One debug line per decline naming coin and cause; the first warning at once, then at most one per hour with the count since the previous one; state per coin instance; a clock stepping back does not warn; no protocol bytes in the lines |
| T39.6.4f (f) `t39_6_4f_f_the_freeze_still_declines_everything_for_a_build_without_v6` | The freeze predicate, consulted first and without the counterparty's bytes, declines throughout the window for a build without version 6 |
| T39.6.4f (a)-(c) `t39_6_4f_the_coin_methods_send_decline_and_accept` | On a real light-mode coin (needs the Sapling parameter files, else skipped): unchanged bytes and nothing required without an upgrade; after a height is discovered the word is sent, and `is_coin_protocol_supported` declines the first value alone and accepts the word |
| `t14_classifier_tells_the_three_causes_apart` | `classify_capability_word` separates no word, a malformed word (and a truncated first value) and a well-formed word, and agrees with the reader |

## Bounds on a value received from a peer (CRD ch.28 R16a, T4a)

Locations: `mm2src/common/msgpack_bounds.rs`, `mm2src/mm2_p2p/src/lib.rs`,
`mm2src/mm2_p2p/src/atomicdex_behaviour.rs`, `mm2src/coins/utxo/utxo_tests.rs`,
`mm2src/mm2_main/src/ordermatch_tests.rs`, `mm2src/mm2_main/src/lp_network.rs`,
`mm2src/mm2_main/src/lp_swap/swap_msg.rs` and `mm2src/mm2_main/src/lp_swap/swap_watcher.rs`.

The tests are named `t4a_<bullet>_...` after the bullets of T4a. All of them run in the `peer-decoding`
cell of the CI unit tests; the `ordermatch_tests` ones also run in the `ordermatch` cell.

| Bullet | Where | What is tested |
|--------|-------|----------------|
| (a) | `mm2_p2p`, `mm2_main` | Every message type the node sends passes the check and nests at most 32 levels |
| (b) | `common` | Nesting of exactly 64 levels passes; 65 and 10,000 are dropped (positional values, maps, nested maps, mixed, empty containers) |
| (c) | `common` | bin, str and ext headers declaring 0xFFFFFFF0 bytes, array and map headers declaring 0xFFFFFFFF elements, the reserved marker, every prefix of a valid value, every marker family walked to its exact end |
| (d) | `mm2_p2p` | An envelope beyond the bounds is dropped before its signature is examined and counted; a normal envelope and the peers-topic addresses still decode |
| (e) | `common` | Bytes after the first value are ignored |
| (f) | `mm2_main`, `coins` | The order record, the address format of a protocol-information value and the coin's own check drop or fall back beyond the bounds and are unchanged for the real formats |

## Pre-existing test compilation fix

The `EthCoinImpl` struct gained a `derivation_method` field that was not present
in 9 existing test constructors, causing the entire `eth_tests` module to fail
to compile. All 9 sites now set
`derivation_method: DerivationMethod::Iguana(my_addr)`.

## ARRR Ironwood transactions: reading and deposits (11 tests)

Locations: `mm2src/coins/z_coin/z_ironwood_read_tests.rs` (fixtures and the full-byte readers),
`mm2src/coins/z_coin/z_lightwalletd/tests.rs`, `mm2src/coins/z_coin/z_lightwalletd/htlc_index/tests.rs`,
`mm2src/coins/z_coin/z_coin_wallet_db.rs` (`tests` module). CI cell: `shielded`
(`cargo test -p coins --lib z_coin::`). CRD: chapter 39, T39.6.5a, R39.8.0bb and T39.8.0i.

The fixtures are two mainnet ARRR transactions fetched once with `GetTransaction` and stored as the
raw bytes the endpoint returned (`mm2src/coins/z_coin/test-fixtures/arrr-ironwood-*.hex`): a
withdrawal from an Ironwood wallet (height 4198585, one Sapling spend, two Sapling outputs, two
Ironwood actions) and a deposit into a Sapling address (height 4198378, no Sapling spend, two
Sapling outputs, two Ironwood actions). Building the Ironwood verifying key takes roughly a minute (54 to 80 seconds measured)
in a debug build and happens once per test binary; each bundle then verifies in about 0.3 seconds.
The Sapling parameter files are needed only by the spend test, which skips with a message when they
are absent (the same arrangement as the version-6 construction tests).

| Test | CRD | What is tested |
|------|-----|----------------|
| `t39_6_5a_the_fixtures_are_the_recorded_bytes` | T39.6.5a | SHA-256 of each fixture, version-6 header and version-group id |
| `t39_6_5a_the_project_reader_round_trips_and_names_each_mainnet_ironwood_transaction` | T39.6.5a | `z_tx_read::read_tx`: version, branch, shape, byte-identical re-serialization, display and internal identifier |
| `t39_6_5a_every_other_reader_of_full_bytes_accepts_the_mainnet_transactions` | T39.6.5a | The direct `Transaction::read` of `tx_enum_from_bytes`, `gen_tx` and the commitment-tree loop under two branch arguments; the resulting `TransactionEnum`; the Sapling commitments |
| `t39_6_5a_the_broadcast_record_reads_the_mainnet_transactions` | T39.6.5a, D39.8.0e, R39.6.5g | The broadcast record: a deposit has nothing to record; the withdrawal's fee is derived from the bytes (Sapling and Ironwood value balances: 10,000 base units), so the record goes on to the wallet database (unavailable here) |
| `t39_6_5a_send_raw_transaction_names_a_mainnet_ironwood_transaction_by_the_chain_identifier` | T39.6.5a | `send_raw_transaction` over the scripted transport: the identifier it returns is the chain's; the bytes reach the transport unchanged |
| `t39_6_5a_the_history_reader_accepts_a_mainnet_transaction_with_ironwood_actions` | T39.6.5a | The HTLC history reader accepts both transactions and names them |
| `t39_6_5a_the_ironwood_bundle_of_each_mainnet_transaction_verifies` | T39.6.5a | Halo2 proof, spend-authorization and binding signatures verify with the project's verifying key for the post-NU6.3 circuit; a signature hash off by one bit does not verify |
| `t39_6_5a_a_changed_proof_byte_does_not_verify` | T39.6.5a | One changed proof byte, with valid signatures, does not verify |
| `t39_8_0i_a_deposit_with_ironwood_actions_scans_to_the_note_the_tree_and_the_balance` | T39.8.0i, R39.8.0bb | A compact block built as wire bytes with field 6 and decoded as production does: the note is found, the Sapling tree holds exactly one commitment, the balance counts the note once |
| `t39_8_0i_a_following_build_spends_the_note_deposited_with_ironwood_actions` | T39.8.0i, R39.8.0bb | A build after that scan selects and spends the deposited note; the wallet records it as spent |
| `t39_8_0i_the_same_transaction_in_the_mempool_counts_as_pending` | T39.8.0i, R39.8.0bb | The same transaction as a `GetMempoolTx` compact transaction: a pending receipt with the right value, none for another key, and not counted again once its block is scanned |

## ARRR background sync: every pass refreshes the pending view (6 tests)

Locations: `mm2src/coins/z_coin.rs` (module `shielded_sync_pass_tests`, steps scripted, no network, no
wallet database) and `mm2src/coins/z_coin/z_note_lock_tests.rs` (a real Light-mode coin over a wallet
database; it needs the Sapling parameter files and says SKIPPED where they are absent). CI cell:
`shielded` (`cargo test -p coins --lib z_coin::`). CRD: chapter 39, R39.8.0aj1 and T39.8.0g1. The
mempool poll itself is a gRPC stream and stays covered by T39.8.0g.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t39_8_0g1_a_pass_with_no_new_block_refreshes_once_with_the_tip` | T39.8.0g1, R39.8.0aj1 | Tip equal to the scanned height: no download, no scan, one refresh with the tip as its height |
| `t39_8_0g1_a_pass_whose_download_fails_still_refreshes` | T39.8.0g1, R39.8.0aj1 | New block, download fails: no scan, the failure recorded, one refresh |
| `t39_8_0g1_a_pass_whose_scan_fails_still_refreshes_after_the_attempt` | T39.8.0g1, R39.8.0aj1 | New block, scan fails: one refresh, after the scan attempt |
| `t39_8_0g1_a_pass_that_scans_refreshes_after_the_scan` | T39.8.0g1, R39.8.0aj1, R39.8.0ah | New block, scan succeeds: the refresh comes after the scan, once |
| `t39_8_0g1_a_pass_that_cannot_read_the_tip_refreshes_with_the_scanned_height` | T39.8.0g1, R39.8.0aj1 | Tip unreadable: the failure recorded, one refresh with the wallet's scanned height |
| `t39_8_0g1_a_mempool_output_with_the_tip_unchanged_reaches_the_unspendable_balance` | T39.8.0g1, R39.8.0aj1 | A wallet-owned output enters the (scripted) mempool while the tip stays put: unknown to the balance before the next pass, non-spendable balance after it; the spendable figure is untouched |

## ARRR withdrawals to a Pirate1 address (21 tests)

Locations: `mm2src/coins/z_coin/z_pirate1_tests.rs` (no coin needed),
`mm2src/coins/z_coin/z_note_lock_tests/pirate1_withdraw.rs` (a real Light-mode coin over a wallet
database and the scripted lightwalletd transport of the note-lock harness). CI cell: `shielded`
(`cargo test -p coins --lib z_coin::`). CRD: chapter 39, §39.6.5 (R39.6.5a to R39.6.5h, T39.6.5b to
T39.6.5e) and T39.5A.a.

The tests of the second and third file make real Sapling proofs and a real Halo2 Ironwood proof; they need
the Sapling parameter files and skip with a message where those are absent (the same arrangement as
the other wallet-database tests). The first Ironwood build of a test binary derives the Ironwood
proving key (once per binary, inside the builder) and takes about 100 seconds in a debug build when it
runs alone (96.5 s measured, 120 s with the other tests of this section, 321 s inside the whole
`z_coin::` cell, where the tests share the cores); the verifying key takes another 34 to 66 seconds,
also once per binary. Once the keys exist a built Ironwood bundle verifies in about 0.15 seconds. The test vectors are generated from a real
Orchard-type address (key `[7; 32]`); the Ironwood anchor of the mainnet withdrawal fixture is the
root of the empty tree and the bundle is output-only (spends disabled), which `t39_6_5d_the_mainnet_payment_into_ironwood_is_output_only_at_the_empty_tree_root` records.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t39_6_5b_the_vectors_are_the_bech32_encoding_of_a_real_address` | T39.6.5b | The three pinned strings are the classic Bech32 encoding of a real address |
| `t39_6_5b_a_valid_address_is_accepted_on_a_coin_of_its_own_network` | T39.6.5b | Main, test and regtest address accepted on a coin of that network (also in upper case) |
| `t39_6_5b_each_address_is_refused_on_a_coin_of_another_network` | T39.6.5b | The six cross-network pairs are refused, with the reason naming both prefixes |
| `t39_6_5b_each_defect_is_refused_with_its_reason` | T39.6.5b | Bad checksum, Bech32m checksum, 42 and 44-byte data parts, 43 bytes that are no Orchard-type address, non-zero padding, mixed case |
| `t39_6_5b_a_configured_prefix_replaces_the_builtin_one` | T39.6.5b | `hrp_ironwood_payment_address` replaces the built-in prefix; the built-in one is then another network's |
| `t39_6_5b_a_coin_without_an_ironwood_pool_refuses_every_pirate1_address` | T39.6.5b | No pool: every address refused. A pool is a configured height or time, the built-in time of the real chain, or a discovered height; `ironwood_gate_disabled` changes nothing |
| `t39_6_5b_sapling_strings_keep_their_answers` | T39.6.5b | Sapling addresses and Sapling defects keep their answers; the withdrawal reason names both accepted forms on a coin with a pool |
| `t39_5a_a_the_divergence_from_the_reference_is_documented_where_it_is_tested` | T39.5A.a | Parity record (in the doc comment, not asserted): the reference answers `is_valid: false` and `InvalidAddress` for the same strings |
| `t39_6_5f_the_fee_is_fixed_for_an_ironwood_output_and_configured_otherwise` | R39.6.5f | 10,000 base units with an Ironwood output whatever `txfee` says; the configured fee otherwise |
| `t39_6_5d_the_mainnet_payment_into_ironwood_is_output_only_at_the_empty_tree_root` | T39.6.5d | The mainnet fixture that pays from Sapling into Ironwood: empty-tree anchor, spends disabled, outputs enabled. The mainnet deposit (spends an Ironwood note) is the other form: spends enabled, a real anchor |
| `t39_6_5c_a_target_height_below_the_activation_height_is_refused_before_note_selection` | T39.6.5c, R39.6.5d | The gate: activation height, unknown height, native mode, with the coin and the reason named |
| `t39_6_5g_the_fee_is_read_from_the_value_balances_of_the_bytes` | R39.6.5g | The mainnet withdrawal: Sapling plus Ironwood value balance, less transparent outputs |
| `t39_6_5g_a_transaction_with_transparent_inputs_has_no_derivable_fee` | R39.6.5g | The recorded HTLC refund (transparent input) has no derivable fee |
| `t39_6_5c_a_withdrawal_to_a_pirate1_address_builds_the_version_6_transaction` | T39.6.5c | Shape, fee, value balances, empty-tree anchor with spends off and outputs on, recipient output and memo, Sapling change to the wallet, byte-identical read-back, Ironwood proof verifies |
| `t39_6_5c_a_withdrawal_to_a_sapling_address_is_unchanged` | T39.6.5c, R39.6.5f | The configured fee, no Ironwood bundle, no tree-state read; `max` with the configured fee |
| `t39_6_5c_max_sends_the_spendable_balance_less_the_fixed_fee` | T39.6.5c | `max: true` sends the balance less 10,000 base units, no change |
| `t39_6_5c_a_target_height_below_the_activation_height_is_refused` | T39.6.5c | Refused before a note is selected, naming the coin and the reason; no tree-state read |
| `t39_6_5b_validateaddress_and_withdraw_answer_alike_on_a_coin` | T39.6.5b, R39.6.5c | `validateaddress` and the withdrawal on a real coin: accepted, refused, no pool |
| `t39_6_5d_the_built_anchor_and_flags_match_the_chain_wallets_form` | T39.6.5d | Built withdrawals, with and without change: empty-tree anchor, spends off and outputs on, exactly the fixture's form; two actions; everything entering Ironwood is the one payment (the change never does); no tree-state read |
| `t39_6_5e_a_submitted_pirate1_withdrawal_is_recorded` | T39.6.5e, R39.6.5g | Through `send_raw_tx`: the fee read from the bytes (10,000), the note excluded from the next selection, the unmined history row with the final amounts that survives the scan, the change as non-spendable balance, then spendable after the scan. Needs the vendored `zcash_client_sqlite`, which skips the Orchard and Ironwood nullifier marking instead of panicking |
| `t39_6_5a_the_recorder_stores_the_mainnet_withdrawal_with_its_derived_fee` | T39.6.5a, R39.6.5g | The recorded mainnet withdrawal (Sapling spend, two Ironwood actions) goes through the recorder into a real wallet database: stored with the derived fee 10,000; none of the wallet's notes are marked spent |

## ARRR history rows: the wallet's own address in one form, a withdrawal's recipient, and a swap's addresses (14 tests)

Locations: `mm2src/coins/z_coin/z_coin_wallet_db.rs` (module `tests`, the snapshot fixtures of the
history tests: a wallet database filled by hand, no proofs, no network) and
`mm2src/coins/z_coin/z_note_lock_tests/withdraw_recipient.rs` and `.../swap_addresses.rs` (a real
Light-mode coin over a wallet database and the scripted lightwalletd transport of the note-lock
harness). CI cell: `shielded` (`cargo test -p coins --lib z_coin::`). CRD: chapter 39, R39.8.9d1,
R39.8.9d2, R39.8.9d3, T39.8.9d1, T39.8.9d2, T39.8.9d3; the swap tests also cover the fee cases of
R39.8.9e1 and T39.8.9e1.

The recipient and a swap's addresses come from a small file of the node's own,
`<TICKER>_RELOADED_TX_ADDRESSES.db`, beside the wallet database. The tests of the second and third
file make real Sapling proofs (the Pirate1 one also
a real Halo2 proof, with the one-time key derivation described under the Pirate1 withdrawals) and skip
with a message where the Sapling parameter files are absent. The snapshot transaction used for the
withdrawal gets a transaction id that is not the same read forwards and backwards, so a missing byte
reversal between the wallet database's order and the displayed one would fail the test.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t39_8_9d1_the_own_address_is_listed_only_in_the_form_my_balance_reports` | T39.8.9d1, R39.8.9d1 | Deposit rows and a withdrawal row with change: every entry of `from` and `to` is the address the caller passes (the `my_balance` form), and none is a string from the wallet-database crate's `addresses` table, which is checked to be present |
| `t39_8_9d2_the_recipient_is_listed_unmined_mined_and_after_a_restart` | T39.8.9d2 (a), (b) | A Sapling and a Pirate1 destination: the withdrawal's row lists it exactly as given, beside the own address for the change, unmined, after a restart, mined, and after another restart; no other row lists it; the row's hash is in display order |
| `t39_8_9d2_an_entry_without_a_row_adds_none_and_a_row_without_an_entry_lists_no_recipient` | T39.8.9d2 (b), (d) | An entry for a transaction the wallet database does not hold adds no row and no address; with no store file, and with a store file that cannot be read, a row lists no recipient and raises no error |
| `t39_8_9d2_an_expired_entry_is_removed_unless_its_transaction_is_mined` | T39.8.9d2 (c) | Expired and unmined: removed. Expired and mined, expiry not yet passed by the scan, and no expiry height (0): kept. A second pass removes nothing |
| `t39_8_9d3_entries_on_both_sides_join_the_row_and_survive_a_reopen` | T39.8.9d3, R39.8.9d2 (b) | Snapshot rows: two `to` entries beside the own address on a row that spends and receives; a `from` entry on a row that spends no wallet note, with the wallet as receiver; an entry of another transaction does not leak; the same after the store is reopened. Needs no proofs |
| `t39_8_9d2_a_completed_scan_pass_prunes_the_address_record` | T39.8.9d2 (c) | The prune point: after a completed scan pass the entry whose expiry the scanned height has passed is gone and the others stay |
| `t39_8_9d2_the_address_record_survives_a_wallet_database_rebuild` | T39.8.9d2 (a) | The file is named `<TICKER>_RELOADED_TX_ADDRESSES.db` beside the wallet database, and a rebuild of the wallet database leaves its entries |
| `t39_8_9d2_a_sapling_withdrawal_names_its_recipient_in_every_row` | T39.8.9d1, T39.8.9d2 | A real `withdraw` to a Sapling address, submitted through `send_raw_tx`, scanned into its block, and the coin rebuilt over the same directory: the recipient is in the unmined row, the mined row and after each restart; the deposit row lists the own address only; amounts unchanged |
| `t39_8_9d2_a_pirate1_withdrawal_names_its_recipient_in_every_row` | T39.8.9d2 | The same for a Pirate1 destination, which the wallet's Sapling keys cannot open: the recipient is the request's string |
| `t39_8_9d2_an_unsubmitted_withdrawal_adds_no_row_and_its_entry_goes_after_expiry` | T39.8.9d2 (b), (c) | A withdrawal that is built and never submitted adds no row and does not appear on the row of another withdrawal; once the scan passes the expiry height its entry is removed while the mined withdrawal's entry stays |
| `t39_8_9d3_a_payment_lists_the_script_address_and_nothing_for_the_data_carrier` | T39.8.9d3 (a) | A real `z_send_htlc` payment (two transparent outputs: the script and the data carrier): the row lists the script's pay-to-script-hash address in `to`, which parses as such with the coin's prefix and the script's hash, beside the own address for the change, and nothing else; unmined, after a restart, mined, and after another restart. T39.8.9e1: the row also reports the fee the build paid (read from the transaction: the value leaving the Sapling pool less the transparent outputs), in all four states |
| `t39_8_9d3_a_fee_payment_lists_the_fee_address_in_the_sapling_form` | T39.8.9d3 (b) | A real `z_send_dex_fee` payment: the row lists the fee address in `to`, encoded with the coin's Sapling prefix and different from the own address, beside the own address for the change; unmined, mined, and after each restart. T39.8.9e1: the row also reports the fee the build paid (read from the transaction), in all four states |
| `t39_8_9d3_a_spend_and_a_refund_list_the_script_address_as_the_sender` | T39.8.9d3 (c) | A real spend (with the secret) and a real refund of the same payment built by `z_p2sh_spend`: neither has a row before it is mined (R39.8.9i); each mined row lists the script address in `from` and the own address in `to`; the same after a restart. T39.8.9e1 (b): both rows report a fee of `0`, because neither spends a wallet note and neither is recorded at broadcast |
| `t39_8_9d3_a_failing_record_leaves_the_swap_step_whole_and_the_row_without_the_address` | T39.8.9d3, R39.8.9d2 (d) | The record file is replaced by a directory so every write fails: the payment and the spend are still built, broadcast and returned, and their rows list the own address only. T39.8.9e1: the payment row still reports its fee (held by the wallet database, not by the record) and the spend row reports `0` |

## ARRR history rows: the fee of an own send (8 tests)

Locations: `mm2src/coins/z_coin/z_coin_wallet_db.rs` (module `tests`, the snapshot fixtures of the
history tests: a wallet database filled by hand, no proofs, no network) and
`mm2src/coins/z_coin/z_note_lock_tests/history_fee.rs` (a real Light-mode coin over a wallet database
and the scripted lightwalletd transport of the note-lock harness). CI cell: `shielded`
(`cargo test -p coins --lib z_coin::`). CRD: chapter 39, R39.8.9e1, T39.8.9e1.

In Light mode `transaction_fee` is the fee the wallet database holds for the transaction, `0` when it
holds none. The tests of the second file make real Sapling spend proofs (the Pirate1 one also a real
Halo2 proof, with the one-time key derivation described under the Pirate1 withdrawals) and skip with a
message where the Sapling parameter files are absent. The swap payment, swap fee payment, swap spend
and refund cases of T39.8.9e1 are checked by the swap-address tests (the section on the wallet's own
address and a withdrawal's recipient), not here: there each of those tests also asserts the fee.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t39_8_9e1_a_row_with_no_recorded_fee_reports_zero` | T39.8.9e1 (b), (c) | Snapshot with no fee stored (checked to be NULL, not a stored zero): the four deposits and the unmined own send all report `0` |
| `t39_8_9e1_a_recorded_fee_is_reported_unmined_mined_and_after_a_restart` | T39.8.9e1 (a) | A fee stored for the unmined own send is reported in the coin's decimals, after a restart, once the row is mined and after another restart; no other row reports a fee |
| `t39_8_9e1_a_fee_belongs_to_its_own_row_only` | T39.8.9e1 (a), (b) | Fees stored for an own send and for another row are each reported by that row alone; the other three rows report `0` |
| `t39_8_9e1_a_negative_stored_fee_refuses_the_page` | R39.8.9e1 | A negative stored fee is an unreadable row, like a negative amount: the page is refused, not served with a `0` |
| `t39_8_9e1_an_own_send_reports_its_fee_unmined_mined_and_after_a_restart` | T39.8.9e1 (a), (b) | A real `send_outputs` (the swap-payment path) with fee `F`: the row reports `F` unmined, after a restart, after the block that mines it is scanned and after another restart; the receipt of the funding note, a deposit, reports `0` throughout |
| `t39_8_9e1_a_sapling_withdrawal_reports_its_fee_in_every_state` | T39.8.9e1 (a) | A real `withdraw` to a Sapling address, submitted through `send_raw_tx`: the fee of the response is the fee of the row in all four states; before submission there is no row |
| `t39_8_9e1_a_pirate1_withdrawal_reports_its_fee_in_every_state` | T39.8.9e1 (a) | The same for a Pirate1 destination, whose fee is the fixed 10,000 base units whatever the configured fee is |
| `t39_8_9e1_a_rescanned_own_send_reports_zero_after_a_wallet_database_rebuild` | T39.8.9e1 (c) | After a real send is mined, the wallet database is rebuilt and the funding block and the mining block are scanned again: the own send is found (`spent_by_me` is the note) and reports `0`, the deposit too |

## ARRR withdraw response: `my_balance_change` is received minus spent (2 tests)

Location: `mm2src/coins/z_coin/z_note_lock_tests/withdraw_balance_change.rs` (a real Light-mode coin over
a wallet database and the scripted lightwalletd transport of the note-lock harness). CI cell: `shielded`
(`cargo test -p coins --lib z_coin::`). CRD: chapter 39, R39.5A.3, R39.6.5c, T39.5A.c.

The tests make real Sapling spend proofs (the Pirate1 one also a real Halo2 proof, with the one-time key
derivation described under the Pirate1 withdrawals) and skip with a message where the Sapling parameter
files are absent.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t39_5a_c_a_sapling_withdrawal_reports_received_minus_spent` | T39.5A.c, R39.5A.3 | A real `withdraw` of `V` with fee `F` and change `C` from one note `N = V + F + C`: `spent_by_me = N`, `received_by_me = C`, `my_balance_change = -(V + F)` (negative, equal to received minus spent), `total_amount = N`, the tagged `Utxo` fee with the coin's ticker and `F`, block height and timestamp 0, no `kmd_rewards`. After `send_raw_tx` the history row of the same transaction carries the same `my_balance_change`, `spent_by_me` and `received_by_me`, unmined and after the block that mines it |
| `t39_5a_c_a_pirate1_withdrawal_reports_received_minus_spent` | T39.5A.c, R39.6.5c | The same for a Pirate1 destination, whose fee is the fixed 10,000 base units whatever the configured fee is |

## ARRR withdrawal refuses `fee` and `from` (2 tests)

Location: `mm2src/coins/z_coin/z_note_lock_tests/withdraw_unsupported.rs` (a real Light-mode coin over a
wallet database and the scripted lightwalletd transport of the note-lock harness). CI cell: `shielded`
(`cargo test -p coins --lib z_coin::`). CRD: chapter 49, R49.27, R49.27a (b) and (c), T49.27a (shielded
rows).

No refusal reads the backend, decodes the destination or selects a note, so the tests make no proof and
need no network. They need the Sapling parameter files only because the harness loads them, and skip with
a message where those are absent (the same arrangement as the other wallet-database tests). Every
assertion compares the discriminant, the HTTP status and the JSON type of `error_data`, never the text.
The requests carry a destination that decodes as no address, so a refusal that wins over the decoder was
decided before it ran.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t49_27a_direct_withdraw_refuses_fee_then_from_with_the_shared_arm` | T49.27a, R49.27a (b), (c) | The direct `withdraw` with `fee`, then with `from`: HTTP 400, `error_type` `UnsupportedError`, string `error_data`. With both, the answer is the one for `fee` (the text is that of the `fee` refusal and differs from the `from` one). The backend is not asked anything; nothing is broadcast, locked or spent |
| `t49_27a_task_route_refuses_fee_and_from_with_the_shared_arm` | T49.27a, R49.27a | `task::withdraw::init` with `fee`, and another with `from`, over a registered coin: the task reaches `status: "Error"` with `details.error_type == "UnsupportedError"` and a string `details.error_data` |

## BC2 requires a counterparty that signs with the suffix

Location: the module `sighash_suffix_gate_tests` of `mm2src/coins/utxo/utxo_tests.rs` (writer, check,
config and logs) and the module `t14_capability_word_tests` of `mm2src/mm2_main/src/ordermatch_tests.rs`
(both roles). They cover CRD chapter 61 §61.5A, tests T10-T13.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t10_a_coin_with_a_suffix_sends_the_first_value_then_the_word_as_fixed_bytes`, `t10_a_zero_suffix_sends_the_bytes_of_the_address_format_alone`, `t10_the_word_is_sent_whatever_the_switch_says`, `t10_the_bc2_and_bc2_segwit_entries_both_send_the_word` | T10, R61.5A.1 | A coin with a non-zero suffix sends its address-format bytes followed by the fixed bytes of {`sighash_suffix`: `true`} for the standard, segwit and cashaddress forms; the first value still decodes to the same format; a zero suffix sends today's bytes; the `BC2` and `BC2-segwit` entries both send the word |
| `t10_orderbook_address_format_is_the_same_with_the_suffix_word` (ordermatch) | T10, R59.4A.3 | The order book reports the same address format with and without the word |
| `t11_with_the_switch_on_the_word_is_accepted`, `t11_with_the_switch_on_everything_without_the_word_is_declined`, `t11_the_decline_names_the_cause`, `t11_with_the_switch_off_the_coin_judges_as_before`, `t11_with_a_zero_suffix_every_input_is_judged_as_before`, `t11_the_first_value_is_tested_before_the_word` | T11, R61.5A.2 | With the switch on, absent, empty, first-value-only, malformed and `false` information is declined and the word is accepted; with the switch off, or with a zero own suffix, every input is judged as before; the first-value test runs first |
| `t12_maker_*`, `t12_taker_*`, `t12_the_declining_coin_is_named_for_the_log_lines_of_the_order_match_layer` (ordermatch) | T12, R61.5A.3 | A maker declines a request and a taker declines a reservation whose information for the requiring coin lacks the word, and accepts one that carries it; the other coin of the pair does not trigger the decline; the declining coin is named |
| `t13_the_switch_is_true_when_absent_and_accepts_both_booleans`, `t13_a_switch_that_is_not_a_boolean_fails_activation_naming_the_key`, `t13_each_decline_writes_a_debug_line_that_names_the_coin_and_the_cause`, `t13_the_warning_comes_at_most_once_an_hour_with_the_count_since_the_previous_one`, `t13_the_warning_is_kept_per_coin_and_a_clock_that_goes_back_does_not_panic` | T13, R61.5A.4, R61.5A.5 | `require_suffix_counterparty` defaults to `true`, a non-boolean fails activation naming the key; one debug line per decline, one warning per hour with the count (injected clock) |

## Recovery of a maker swap with a sent spend of the taker payment (5 tests)

Location: the module `tests` of `mm2src/mm2_main/src/lp_swap/maker_swap.rs`, beside the other
`recover_funds` tests (a `TestCoin` pair with mocked chain searches). CRD: chapter 51, §51.6A, R75 item 2,
R76, T32 items 7-11. All five use one finished record that holds `TakerPaymentSpent` and not
`TakerPaymentSpendConfirmed`. Items 1-6 are covered by existing tests (see the chapter).
Run on 2026-11-07: `cargo test -p mm2_main --lib test_recover_funds` passed (42 tests, these five included).

| Test | CRD | What is tested |
|------|-----|----------------|
| `test_recover_funds_sent_spend_unspent_maker_payment_after_the_lock_is_not_refunded` | T32 item 7, R75 item 2, R76 | The maker payment is unspent and the refund time has passed: the call refuses with the text that the spend was sent and the maker payment belongs to the taker; the refund gate is not asked, no refund is built, and the record is as it was |
| `test_recover_funds_sent_spend_unspent_maker_payment_before_the_lock_gets_the_same_refusal` | T32 item 8, R75 item 2 | The refund time has not passed: the same refusal, not "Too early to refund"; no gate, no refund |
| `test_recover_funds_sent_spend_spent_maker_payment_still_spends_the_unspent_taker_payment` | T32 item 9, R75 item 2 | The maker payment is spent and the taker payment is not: the spend of the taker payment is built (`SpentOtherPayment`), no refund |
| `test_recover_funds_sent_spend_spent_maker_payment_and_spent_taker_payment_builds_nothing` | T32 item 10, R75 item 2 | Both payments spent: the call refuses ("Taker payment was already spent"); no spend and no refund is built |
| `test_recover_funds_sent_spend_refunded_maker_payment_is_refused_as_already_refunded` | T32 item 11, R75 item 2 | The maker payment is refunded on the chain: the call refuses ("Maker payment was already refunded"), not with the sent-spend text; nothing is built |

## EVM swap contract value derived from a 32-byte secret hash (14 tests)

Location: `mm2src/coins/eth/eth_secret_hash_tests.rs` (coin fixtures from
`eth_gas_limit_call_site_tests.rs`; payment building runs against a mock that captures the calldata, so no
node is needed). CRD: chapter 51 R72A, R72B, §51.9.1. The vectors are literals computed outside the code:
SHA-256 of 32 bytes of `0x42`, the RIPEMD-160 of that hash, and the swap id over the time lock and that hash.
Run on 2026-11-08: `cargo test -p coins --lib -- eth::` passed (425 tests, these 14 included).

| Test | CRD | What is tested |
|------|-----|----------------|
| `r72a_helper_keeps_a_20_byte_value_unchanged` | R72A | A 20-byte value comes back as it was |
| `r72a_helper_derives_ripemd160_of_a_32_byte_value` | R72A | A 32-byte value gives the literal RIPEMD-160 value |
| `r72a_helper_32_byte_derivation_equals_the_20_byte_default_of_the_same_secret` | R72A | For one secret, deriving from the 32-byte value equals the 20-byte default |
| `r72a_helper_rejects_other_widths_with_the_shared_text` | R65, R72A | 0, 19, 21 and 33 bytes give the same error text as the UTXO comparator |
| `r72a_eth_payment_embeds_the_derived_value_for_a_32_byte_secret_hash`, `r72a_erc20_payment_embeds_the_derived_value_for_a_32_byte_secret_hash` | R72A | The `ethPayment` and `erc20Payment` calldata carries exactly the derived 20 bytes in the `bytes20` slot |
| `r72a_eth_payment_keeps_a_20_byte_secret_hash_unchanged`, `r72a_erc20_payment_keeps_a_20_byte_secret_hash_unchanged` | R72A | A 20-byte secret hash is embedded as before |
| `r72a_payment_with_a_wrongly_sized_secret_hash_is_not_built` | R72A | A 33-byte value fails before any transaction is sent, for ETH and a token |
| `r72a_swap_id_is_computed_over_the_shared_value` | R72A | The swap id is still SHA-256 over the time lock and the shared value (literal) |
| `r72a_validation_accepts_the_derived_value_for_a_32_byte_secret_hash` | R72A | A slot holding the derived value is accepted |
| `r72a_validation_refuses_the_raw_leading_bytes_and_names_the_derived_value` | R72A | A slot holding the leading 20 bytes of the shared value is refused; the error says "is invalid" and names the derived value as expected |
| `r72a_validation_of_a_20_byte_secret_hash_is_unchanged` | R72A | The 20-byte comparison and error text are as before |
| `r72a_validation_of_a_wrongly_sized_secret_hash_is_an_error` | R72A | A 21-byte shared value is an error naming its width |

## QRC20 swap contract value derived from a 32-byte secret hash (9 tests)

Location: the end of `mm2src/coins/qrc20/qrc20_tests.rs`, using the coin fixture of that file (no node is
needed for these). CRD: chapter 51 R72A, R72B, §51.9.1. The vectors are the literals of the EVM tests above, plus
the SHA-256 of the secret of `test_extract_secret`. QRC20 is covered by unit tests only. The slot comparison of
`validate_payment` is tested through the helper it calls, because the validation itself needs a node. Run on
2026-11-08: `cargo test -p coins --lib -- r72a_qrc20` passed (9 tests).

| Test | CRD | What is tested |
|------|-----|----------------|
| `r72a_qrc20_payment_embeds_the_derived_value_for_a_32_byte_secret_hash` | R72A | The `erc20Payment` call bytes carry exactly the literal derived 20 bytes in the `bytes20` slot |
| `r72a_qrc20_payment_keeps_a_20_byte_secret_hash_unchanged` | R72A | A 20-byte value gives call bytes identical to encoding the raw value |
| `r72a_qrc20_payment_with_a_wrongly_sized_secret_hash_is_not_built` | R72A | 0, 19, 21 and 33 bytes give an invalid-params error naming the width, and no call bytes |
| `r72a_qrc20_swap_id_is_computed_over_the_shared_value` | R72A | The swap id is still SHA-256 over the time lock and the shared value (literal) |
| `r72a_qrc20_validation_accepts_the_derived_value_for_a_32_byte_secret_hash` | R72A | A slot holding the derived value is accepted |
| `r72a_qrc20_validation_refuses_the_raw_leading_bytes_and_names_the_derived_value` | R72A | The leading 20 bytes of the shared value are refused; the error says "is invalid" and names the derived value as expected |
| `r72a_qrc20_validation_of_a_20_byte_secret_hash_is_unchanged` | R72A | The 20-byte comparison is as before |
| `r72a_qrc20_extract_secret_accepts_a_32_byte_secret_hash` | R72A | The secret of a real spend transaction is found when the shared value is the SHA-256 of the secret |
| `r72a_qrc20_extract_secret_refuses_a_wrongly_sized_secret_hash` | R72A | A 33-byte value is an error naming its width |

## Stale-tip warning during a refund wait (15 tests)

Location: the module `tests` of `mm2src/mm2_main/src/lp_swap/stale_tip_watch.rs`. CRD: chapter 51, §51.6B, R79-R81, T33.
Time is faked: the clock moves only when a fake sleep ends, a sleep takes a few polls, and a fake read answers at
once, after one poll, or never, so no test waits. Run on 2026-11-08: all 15 passed.

| Test | CRD | What is tested |
|------|-----|----------------|
| `t33_no_warning_at_59_minutes_one_at_60_naming_60` | T33 item 1, R80 | 59 minutes of the same height give no warning; at 60 minutes one, naming the height and 60 minutes |
| `t33_no_second_warning_before_120_minutes_second_at_120` | T33 item 2, R80 | No second warning before 120 minutes; at 120 minutes a second one naming 120 minutes |
| `t33_height_change_ends_the_stall_and_starts_a_new_clock` | T33 item 3, R80 | A change of height gives no warning; 59 minutes after it none, 60 minutes after it one |
| `t33_height_change_before_the_first_warning_resets_the_clock` | T33 item 3, R80 | A change at 50 minutes means no warning at 109 minutes |
| `t33_first_observation_only_records_the_height` | T33 item 5, R80 | The first observation is a baseline; the stall counts from it |
| `t33_failed_reads_are_skipped_and_do_not_reset_the_clock` | T33 item 4, R79 | Failed reads give no warning and do not reset the clock; the warning still comes at 60 minutes |
| `t33_a_wait_with_only_failed_reads_gives_no_warning` | T33 item 4, R79 | A wait whose reads all fail writes no warning |
| `t33_a_read_that_does_not_finish_before_the_sleep_ends_is_skipped` | T33 item 4, R79 | Reads that never finish are dropped when their sleep ends: no warning from them, the clock is not reset (the warning still comes at 60 minutes), the sleeps add up to the wait |
| `t33_pending_reads_do_not_extend_the_wait` | T33 item 7, R79 | With every read pending, no warning, slices of at most 300 s, and the slices add up to the wait exactly |
| `t33_a_read_that_finishes_during_the_sleep_is_used` | T33 item 4, R79 | A read that answers before its sleep ends is observed (warning at 60 minutes) and the sleep is still awaited to its end |
| `t33_warning_text_has_the_ticker_and_no_address` | T33 item 6, R80 | The text contains the ticker, the height and the minutes, and no `http` or `://` |
| `t33_fixed_height_over_two_hours_warns_exactly_twice_in_slices_of_five_minutes` | T33 item 7, R79, R80 | A wait of 7500 s with a height that never changes: slices of at most 300 s that add up to 7500 s, exactly two warnings (60 and 120 minutes) |
| `t33_a_height_that_moves_every_half_hour_never_warns` | T33 items 3 and 7 | A height that moves every 30 minutes never warns; the sleeps add up to 7200 s |
| `t33_sleep_total_is_kept_for_waits_that_are_not_multiples_of_a_slice` | T33 item 7, R79 | Waits of 1000 s, 120 s and 0 s sleep exactly that long (a zero wait still sleeps once) |
| `t33_short_steps_read_the_height_once_per_sample_period` | T33 item 7, R79 | A wait that the caller cuts into steps of 5 s reads the coin once per 5 minutes, not at each step |

## Tendermint swap flow (50 tests)

Location: the module `tendermint_swap_flow_tests` of `mm2src/coins/tendermint/tendermint_swap_flow_tests.rs`
(native builds only). CRD: chapter 18, §18.3, §18.5 and §18.11. Run with
`cargo test -p coins --lib tendermint::tendermint_swap_flow_tests`.

Run on 2026-11-08: `cargo test -p coins --lib tendermint::` passed (67 tests, the 50 of this module included);
the swap-machine tests `cargo test -p mm2_main --lib -- lp_swap::maker_swap lp_swap::taker_swap` passed (138 tests).

The tests drive a `TendermintCoin` (an Iris coin with the `iaa` prefix, and a Nucleus coin with the `nuc`
prefix where the dialect matters) against a throwaway server on a loopback port. The server answers the
JSON-RPC requests the code under test makes (`health`, `abci_info`, `abci_query`, `tx_search`) and records them,
so the tests also assert what was asked. The keys are fixed throwaway keys.

Tendermint swaps stay off (`TENDERMINT_SWAPS_AVAILABLE` is `false`); the corrections tested here make the code
correct for when they are turned on (CRD ch.18 §18.11).

A test named `*_today_*` records a behavior that differs from the chapter and waits for a maintainer decision.
It carries a comment `// CRD ch.18: ... (gap G<n>)`, and the later fix flips that one assertion. The open gaps:

| Gap | What differs from the chapter today |
|-----|-------------------------------------|
| G1 | The payment check does not compare the time lock of the HTLC with the negotiated one (R18.11.5, D18.11.1 and D18.11.2 open) |
| G3 | A refunded HTLC is reported with an empty transaction, and the two refund methods answer a plain error, instead of an outcome the swap state machine recognizes as "the chain refunds by itself" (R18.11.17, D18.11.3 open) |

Two gaps of the first version of this table are closed. G5 (`check_if_my_payment_sent` matched by hash lock
only) was fixed by R18.11.22: the lookup is by the HTLC id, which covers the receiver and the amount. G6
(`wait_for_confirmations` ignores the confirmation count) was never a gap: R18.11.18 says a Tendermint coin
requires zero confirmations and ignores the count.

| Test | CRD | What is tested |
|------|-----|----------------|
| `tm_flow_coin_account_is_the_hash160_of_the_public_key` | §18.2.2 | The account of the test coin is the bech32 of the hash160 of the public key, with the dialect's prefix (checks the fixture) |
| `tm_flow_create_htlc_message_fields_iris`, `tm_flow_create_htlc_message_fields_nucleus` | §18.3.2 | The create message carries the sender, the receiver, one coin of the amount, the hash lock as the lower-case hex of the 32-byte secret hash, timestamp 0 and the time lock given; the Iris extras are empty and `transfer` is false; the type URL is the dialect's; the id returned with it is the HTLC id |
| `tm_flow_time_lock_blocks_follow_the_duration_within_the_chain_bounds` | §18.3.2 | The time lock in blocks is the duration divided by the block time, clamped to 50 .. 34560 |
| `tm_flow_claim_htlc_message_fields_iris`, `tm_flow_claim_htlc_message_fields_nucleus` | §18.3.2 | The claim message carries the HTLC id, the claimer and the secret as hex; the type URL is the dialect's |
| `tm_flow_htlc_id_is_the_upper_case_sha256_of_hash_from_to_and_amount` | §18.3.1 | The id is the upper-case SHA-256 of the secret hash, the sender, the receiver and `<amount><denom>`, computed independently in the test; another amount or receiver gives another id |
| `tm_flow_validate_payment_accepts_a_matching_payment` | §18.5 | A matching payment is accepted as a maker payment and as a taker payment, on both dialects, whatever the letter case of the hash lock |
| `tm_flow_validate_payment_rejects_a_wrong_hash_lock`, `..._a_wrong_sender`, `..._a_wrong_receiver`, `..._a_wrong_amount_or_denom` | §18.5 | A payment with another hash lock, sender, receiver, amount or denom is refused, with the matching reason |
| `tm_flow_validate_payment_today_accepts_any_time_lock` | §18.5, gap G1 | A payment with a time lock of 1 block, of the chain maximum or beyond it is accepted |
| `tm_flow_check_if_my_payment_sent_finds_the_payment_by_its_id` | R18.11.22 | Open, completed and refunded HTLCs, on both dialects: the module is asked for the id, then `create_htlc.id='<id>'` is searched (newest first, one result) and the create transaction is returned |
| `tm_flow_check_if_my_payment_sent_is_none_when_the_module_has_no_htlc` | R18.11.22 | No HTLC under the id gives `None` and no transaction search |
| `tm_flow_check_if_my_payment_sent_does_not_match_another_receiver_or_amount` | R18.11.22 | A payment with the same hash lock to another receiver, or of another amount, is not found (its id differs); the payment sent is found by its receiver and amount |
| `tm_flow_check_if_my_payment_sent_fails_on_a_non_zero_result_code` | R18.11.22 | A create transaction with a non-zero result code is an error naming the id |
| `tm_flow_check_if_my_payment_sent_fails_when_the_module_has_the_htlc_and_the_search_finds_nothing` | R18.11.22 | The module has the HTLC and the search finds nothing: an error naming the id |
| `tm_flow_check_if_my_payment_sent_compares_the_hash_lock_without_regard_to_the_letter_case` | R18.11.3, R18.11.22 | The recorded and the message hash locks are compared case-insensitively, in either direction |
| `tm_flow_check_if_my_payment_sent_refuses_a_create_transaction_with_another_hash_lock` | R18.11.22 | A create transaction whose hash lock differs from the recorded one is an error |
| `tm_flow_check_if_my_payment_sent_of_a_token_uses_the_token_denom_and_decimals` | R18.11.22, R18.11.11 | A token's payment is looked up with the token's denom and decimals, the platform's account and node |
| `tm_flow_check_if_my_payment_sent_without_the_amount_is_an_error` | R18.11.22 | The old method (no amount) answers an error on the coin and the token and asks the node nothing |
| `tm_flow_search_for_swap_tx_spend_of_an_open_htlc_is_none` | §18.3.3, §18.5 | An open HTLC gives `None` for both the "my" and the "other" search; the chain is asked for the HTLC under its id on the Iris query path |
| `tm_flow_search_for_swap_tx_spend_of_a_completed_htlc_is_the_claim` | §18.3.3, §18.5 | A completed HTLC gives `Spent` with the claim transaction, found by `claim_htlc.id='<id>'` (oldest first); the secret read from it is the one claimed |
| `tm_flow_search_for_swap_tx_spend_today_gives_an_empty_tx_for_a_refunded_htlc` | §18.3.1, gap G3 | A refunded HTLC gives `Refunded` with an empty transaction |
| `tm_flow_search_for_swap_tx_spend_of_a_nucleus_htlc_uses_the_nucleus_query` | §18.3.3 | A Nucleus coin asks the Nucleus query path and reports the open, completed and refunded states the same way |
| `tm_flow_refund_methods_today_answer_the_auto_refund_error` | §18.3.1, gap G3 | Both refund methods answer the plain error "Tendermint HTLCs auto-refund on chain; no broadcast required." and ask the node nothing |
| `tm_flow_extract_secret_returns_the_secret_of_a_claim_message` | §18.5 | The secret is read from the claim message of both dialects; bytes that are not a transaction give an error |
| `tm_flow_extract_secret_requires_exactly_32_bytes` | R18.11.14 | A secret of 1, 31, 33 or 64 bytes is an error naming the length, for the coin and the token; 32 bytes give the secret |
| `tm_flow_wait_for_confirmations_passes_on_an_ok_status_whatever_the_count` | R18.11.18 | A transaction with an OK status passes at once with 100 confirmations asked for (zero are required); the node is asked for it by the upper-case SHA-256 hex of its bytes |
| `tm_flow_wait_for_confirmations_fails_on_an_error_status` | R18.11.18 | A transaction with an error status fails the wait, naming the code |
| `tm_flow_validate_fee_accepts_the_standard_fee` | R18.11.21 | One `MsgSend` from the taker to the fee address with exactly the fee coin, the uuid memo and an equal node copy is accepted on both dialects; the node is asked by the upper-case SHA-256 hex of the bytes |
| `tm_flow_validate_fee_refuses_a_wrong_recipient`, `..._a_wrong_sender`, `..._two_coins_a_wrong_amount_and_a_wrong_denom`, `..._two_messages`, `..._a_wrong_memo` | R18.11.21 | Each wrong standard fee is refused with its reason, before the node is asked for a copy |
| `tm_flow_validate_fee_refuses_a_message_of_the_other_form` | R18.11.21 | A `MsgMultiSend` for a standard descriptor, and a `MsgSend` for a burn descriptor, are refused |
| `tm_flow_validate_fee_refuses_no_fee_descriptor` | R18.11.21 | `DexFee::NoFee` is refused on the validating side |
| `tm_flow_validate_fee_accepts_the_burn_fee` | R18.11.21 | One `MsgMultiSend` with one input of the taker and the fee output then the burn output, each with exactly its coin, is accepted on both dialects |
| `tm_flow_validate_fee_refuses_a_wrong_burn_fee` | R18.11.21 | A wrong burn amount, burn address, number of outputs or inputs, fee output (amount, coins, address, order) or sender is refused with its reason |
| `tm_flow_validate_fee_refuses_a_node_copy_that_differs`, `..._a_transaction_the_node_does_not_have` | R18.11.21 | A node copy that differs from the supplied bytes, and a missing copy, are validation errors naming the hash |
| `tm_flow_token_validate_fee_uses_the_token_denom` | R18.11.21, R18.11.11 | A token's fee is checked in the token's denom (standard and burn form) |
| `tm_flow_activation_refuses_an_avg_blocktime_of_zero`, `tm_flow_conf_refuses_an_avg_blocktime_of_zero_and_names_the_key` | R18.11.1 | `avg_blocktime` 0 is refused at activation with an error naming the key; positive values are accepted, the earlier refusals stay |
| `tm_flow_token_trade_fees_carry_the_platform_ticker_and_decimals` | R18.11.10, R18.11.11 | A token's sender-side trade fee and fee to send the dex fee carry the platform ticker and the platform-decimals amount; the receiver-side fee and the platform coin's own fee are the same |
| `tm_flow_a_chain_without_an_htlc_module_is_wallet_only` | R18.11.23 | A prefix other than `iaa` and `nuc` is wallet-only with the build switch on, whatever the coins file says; `iaa` and `nuc` follow the flag |
| `tm_flow_the_wallet_only_answer_of_the_coin_and_token_follows_the_prefix` | R18.11.23 | The coin and the token answer through the predicate (wallet-only while the build switch is off) |
| `tm_flow_ibc_routing_is_never_advertised_or_accepted` | R18.11.25 | The coin and the token advertise no protocol information and decline a match whose counterparty information is not empty |

Not covered, because they need the node to answer the account, simulation and broadcast requests: the
broadcast of the create, claim and fee transactions (`send_maker_payment`, `send_taker_payment`, the two
spend methods, `send_taker_fee`), and `wait_for_tx_spend`.

## Tendermint activation: custom tokens, HD key, key-less policy (21 tests)

Location: eight tests in the module `tendermint_swap_flow_tests` of
`mm2src/coins/tendermint/tendermint_swap_flow_tests.rs` (names start with `tm_act_`; native builds only), and
thirteen in `mm2src/coins_activation/src/tendermint_with_tokens_activation/wire_tests.rs`. CRD: chapter 36,
R36.1.2, R36.1.4 steps 3 and 4, R36.1.6, R36.2.1, R36.2.4 and T36.16, T36.17. Run with
`cargo test -p coins --lib tendermint::tendermint_swap_flow_tests::tm_act_` and
`cargo test -p coins_activation --lib tendermint_with_tokens_activation::wire_tests`.

Result on 2026-11-09: all pass (`coins` `tendermint::` 75 of 75, `coins_activation` `tendermint` 45 of 45).

The `coins` tests drive a `TendermintCoin` against the throwaway loopback server of the swap-flow tests. The HD
tests log in with the standard test mnemonic (`abandon ... about`) and compute the expected key with the BIP-39 and
BIP-32 crates directly, not through the wallet code. The `coins_activation` tests build the coin through the real
activation routine (`enable_platform_coin`, which contacts no node) and activate tokens against a loopback node
that answers the health check and a balance query. The build switch `TENDERMINT_SWAPS_AVAILABLE` is `false`, so the
wallet-only tests evaluate the coin and the token with the switch on through `wallet_only_with_switch`.

| Test | CRD | What is tested |
|------|-----|----------------|
| `tm_act_the_predicate_is_true_for_each_reason_alone` | R36.1.2, R18.11.23 | `tendermint_wallet_only` is false only for swaps on, an HTLC dialect, no coins-file flag, a local key and no custom token; each of the five other inputs alone makes it true |
| `tm_act_a_coin_and_token_without_a_local_key_are_wallet_only` | R36.1.2 | A coin whose policy is `PrivKeyPolicy::Trezor` (built in the test) has no local key and no HTLC key pair and is wallet-only, and so is a token of it; a coin with a key and its token are not; with the build switch off all answer wallet-only |
| `tm_act_a_custom_token_is_wallet_only_and_a_configured_token_is_not` | R36.1.2 | A token built with the custom flag is wallet-only; a configured token is not; the constructors without the flag build a configured token |
| `tm_act_iguana_login_address_is_unchanged` | R36.1.2 | The single-key coin keeps the address of its key |
| `tm_act_hd_login_activates_the_standard_address_at_the_default_path` | R36.1.2, R36.1.4 step 3 | Under an HD login the address, the activated key, the public key of the policy, the HTLC key and `get_public_key` are those of `m/44'/118'/0'/0/0` of the test mnemonic |
| `tm_act_hd_login_activates_the_address_at_the_given_path_to_address` | R36.1.2 | Three other `path_to_address` values (account 1, the internal chain, account 2 internal address 7) give the matching path's key and a different address from the default |
| `tm_act_hd_login_without_a_derivation_path_fails_activation` | R36.1.4 step 3 | A configuration without `derivation_path` fails with the missing-derivation-path error |
| `tm_act_hd_withdrawal_is_signed_with_the_key_at_the_path` | §36.7 finding, T36.17 | A withdrawal of a coin activated at `m/44'/118'/1'/0/4` is signed with that key: the signature verifies against its public key and against neither the default path's key nor the wallet root key |
| `an_inline_token_is_enabled_beside_the_platform_and_is_wallet_only` | R36.1.2, R36.1.4 step 4 | An inline-protocol token and a configured token are enabled in one call; the first is custom and wallet-only, the second is not; both are recorded on the platform |
| `an_inline_protocol_for_a_configured_ticker_is_a_custom_token_error` | R36.1.6, T36.6 | `CustomTokenError` with `{"DuplicateTickerInConfig": {"ticker_in_config": ...}}`, HTTP 500; nothing registered |
| `an_inline_token_of_another_platform_is_platform_coin_mismatch` | R36.1.4 step 4 | A custom token that names another platform is the unit `PlatformCoinMismatch`, HTTP 400 |
| `an_inline_protocol_of_another_type_is_unexpected_token_protocol` | R36.1.6 | An inline `TENDERMINT` protocol is `UnexpectedTokenProtocol` with the canonical protocol form |
| `a_custom_token_is_activated_on_its_own_and_is_wallet_only` | R36.2.1 | `enable_tendermint_token` with a `protocol` activates the token, reports the balance map and the platform, marks it custom and wallet-only, and refuses a second activation |
| `a_configured_token_is_activated_as_before_and_is_not_custom` | R36.2.2 | The configured token activates as before and is not custom |
| `a_custom_token_for_a_configured_ticker_on_its_own_is_a_custom_token_error` | R36.2.4, T36.6 | The same duplicate on the single-token method is HTTP 400 |
| `a_custom_token_on_its_own_follows_the_platform_and_balance_errors` | R36.2.4 | A custom token before its platform is active is `PlatformCoinIsNotActivated`; with refusing nodes it is `CouldNotFetchBalance` and leaves the platform's token set unchanged; an inline protocol of another type is `UnexpectedTokenProtocol` |
| `an_iguana_login_activates_the_address_of_the_passphrase_key_whatever_path_to_address_holds` | R36.1.2 | Under an iguana login every `path_to_address` value, valid or not, and a configuration without `derivation_path`, give the address of the passphrase key |
| `an_hd_login_activates_the_address_at_the_default_path` | R36.1.4 step 3 | The platform activation under an HD login builds the address at `m/44'/118'/0'/0/0`, which is not the address of the passphrase key |
| `an_hd_login_honors_path_to_address` | R36.1.2 | A full object, a partial object (defaults fill the rest) and an object with the account only select the matching path |
| `an_hd_login_without_a_derivation_path_is_a_platform_coin_creation_error` | R36.1.4 step 3, R36.1.6 | A configuration without `derivation_path` fails with `PlatformCoinCreationError` naming the key |
| `an_hd_login_with_an_invalid_path_to_address_is_a_platform_coin_creation_error` | R36.1.4 step 3, R36.1.6 | A string, a wrong-typed member, an unknown chain and a hardened index at 2^31 each fail with `PlatformCoinCreationError` |

One existing test changed: `tm_flow_a_chain_without_an_htlc_module_is_wallet_only` passes the two new arguments of the
predicate. The token helpers of the wire tests (`token_failure`) now call `enable_tendermint_token`.

## Tendermint priority gas prices (23 tests, plus two cases in an existing test)

Locations: the module `priority_fee_tests` of `mm2src/coins/tendermint/tendermint_swap_flow_tests/priority_fee_tests.rs`
(native builds only, a child of the swap-flow module above; 13 tests), `coins/lp_coins_context.rs` (5 tests of the
protocol descriptor), `coins_activation/src/tendermint_with_tokens_activation/wire_tests.rs` (3 tests) and one
cross-family test each in `coins/eth/eth_tests.rs` and `coins/utxo/slp.rs`; the Siacoin test
`other_fee_variants_are_rejected_naming_the_accepted_type` gained two cases. CRD: chapter 36 §36.3.1A, chapter 18
§18.6B, chapter 49 §49.2A and chapter 35 §35.6.1. Run with
`cargo test -p coins --lib tendermint::tendermint_swap_flow_tests::priority_fee_tests`,
`cargo test -p coins --lib tendermint_priority_gas_prices` (four of the five descriptor tests),
`cargo test -p coins --lib tendermint_token_protocol_ignores_a_priority_gas_prices_member`,
`cargo test -p coins --lib other_fee_variants_are_rejected_naming_the_accepted_type` (Siacoin),
`cargo test -p coins_activation --lib priority_gas_price` and
`cargo test -p coins --lib -- cosmos_fee`.

Last run (2026-11-09, on dev with the activation features): `tendermint::` 88 passed, 0 failed;
`tendermint_priority_gas_prices` 4 passed; `cosmos_fee` 3 passed; `swap_gas_fee_policy` 16 passed;
the three cross-family tests 3 passed; `cargo test -p coins_activation --lib tendermint` 48 passed (its
`priority_gas_price` subset 3 passed). `cargo check -p mm2_main --tests`, `cargo clippy ... -D warnings` and the
`wasm32-unknown-unknown` check of `coins`, `coins_activation` and `mm2_main` are clean.

The coin tests use the scripted node of the swap-flow module (`script_fee_estimation`, which now also answers the
balance query): every transaction simulates 61,234 gas units, the test chain has 6 decimals, and the coin has
`priority_gas_prices: [0.015, 0.025, 0.04]` and `gas_price` 0.03. The fee is `ceil(61,234 x 1.5 x price)` base
units: 3,675 at the high price, 2,297 at the average, 1,378 at the low and 2,756 at the default price.

| Test | CRD | What is tested |
|------|-----|----------------|
| `tendermint_priority_gas_prices_parses_three_numbers_in_any_order` | T36.16, R36.3.5 | Three numbers (integers included, any order, a zero) parse |
| `tendermint_priority_gas_prices_null_and_absent_are_the_same` | T36.16 | `null` and an absent member are no array |
| `tendermint_priority_gas_prices_of_another_shape_fails_parsing` | T36.16 | Two or four elements, none, a string or `null` element, an object and a scalar fail parsing |
| `tendermint_priority_gas_prices_is_not_serialized_when_absent` | R36.3.5 | The protocol shown in an error carries the member only when the entry has it |
| `tendermint_token_protocol_ignores_a_priority_gas_prices_member` | T36.16, R36.3.6 | A token entry with the member parses, the member ignored |
| `priority_gas_prices_of_another_shape_is_a_coin_protocol_parse_error` | T36.16 | End to end: `CoinProtocolParseError`, HTTP 500, no coin registered |
| `a_non_positive_priority_gas_price_is_a_platform_coin_creation_error` | T36.17 | `[0, ...]`, `[..., 0]` and a negative figure: `PlatformCoinCreationError` naming the member, no coin |
| `a_valid_or_null_priority_gas_prices_is_not_refused` | T36.16 | The array in any order and `null` pass; the error is the node failure |
| `activation_accepts_the_priority_gas_prices_shapes_and_any_order` | T36.16 | The coin builder accepts absent, `null`, the array in either order, integers and equal figures |
| `activation_refuses_a_non_positive_priority_gas_price` | T36.17 | Zero and negative figures are refused, the text names the member and the coin |
| `activation_refuses_a_malformed_priority_gas_prices_value_too` | T36.16 | A wrong shape never builds a coin even if it reached the builder |
| `the_cosmos_fee_forms_parse_with_exact_spellings` | R49.28, R49.29, T49.29 | Both forms and the four level strings parse; a missing member, `"high"`, `"HIGH"`, `"Medium"` and an empty string fail, on a withdraw and on a staking request |
| `a_withdraw_is_priced_with_the_selected_gas_price` | T18.6B.1, T49.28, T49.29 | Levels High, Average, Low and Default, the explicit 0.05 and no descriptor give 0.003675, 0.002297, 0.001378, 0.002756, 0.004593 and 0.002756, in `fee_details` and in the signed transaction |
| `every_level_selects_the_default_price_without_the_array` | T18.6B.1, T49.29 | Without the array every level gives 0.002756 and nothing fails; the explicit form still applies |
| `the_swap_policy_prices_swap_simulations_and_never_a_withdraw` | T18.6B.1, R18.6B.4 | Policy High, Medium, Low and Legacy price the dex-fee send and create-HTLC simulations at the matching figure; a withdraw keeps its own price |
| `a_token_is_priced_with_its_platform_coin_in_the_platform_denom` | T49.28, R36.3.6 | A token withdraw selects from the platform's array and pays in the platform denom; its simulations follow the platform's policy |
| `the_gas_limit_is_independent_of_the_price` | T18.6B.2 | The signed gas limit is the descriptor's, the amount does not depend on it |
| `the_operations_default_gas_limits` | T18.6B.2 | Defaults 125,000, 187,500, 250,000 and 150,000; a descriptor's limit replaces them; the swap policy never prices a request |
| `a_foreign_fee_form_is_ignored_on_every_cosmos_request` | T49.30 | `EthGas`, `UtxoFixed`, `UtxoPerKbyte` and `Qrc20Gas` on a withdraw, a token withdraw and a staking fee computation give the default price and limit, no error |
| `the_tendermint_swap_fee_policy_round_trip` | T35.38 | Starts at `Legacy`, `set` echoes, `get` returns; a token ticker is `NotSupported`, an unknown coin `NoSuchCoin`, an outside value fails parsing |
| `a_policy_without_the_array_is_stored_with_one_warning_and_priced_at_the_default` | T35.38, R35.6.9 | `Medium` without the array: stored, returned, one warning, default price; `Legacy` logs its own warning too |
| `test_withdraw_impl_refuses_the_cosmos_fee_forms` (EVM), `test_slp_withdraw_cosmos_fee_descriptors_are_invalid_fee_policy` (SLP) | R49.28, R49.29 | The two forms are `InvalidFeePolicy` for another family |

Not covered: the staking requests themselves (the delegation, undelegation and reward-claim flows need a node that
also answers the broadcast), so their default gas limits are tested at the fee computation they call; the
task-route withdraw (it calls the same `withdraw`); an IBC transfer (the request is not implemented yet, so only
its default limit is tested); the swap sends themselves (create-HTLC, claim, DEX-fee send) under a policy other
than `Legacy`, and the receiver trade-fee estimate: covered through the fee computation they share; and the fixed
50,000 gas units of a coin with no local key (the activated coin always has one). The warning-count assertions run
only when the test owns the process logger.

## Radiant signature hash: fail early on malformed output scripts (9 tests, one inverted)

Location: eight tests in `mm2src/kdf_script/src/sign.rs` (names start with `rxd_d5_`) and one in
`mm2src/coins/utxo_signer/src/with_key_pair.rs`. CRD: chapter 58, R58.3.3 (the four fatal cases), R58.3.2, T6 and D5.
Run with `cargo test -p kdf_script --lib rxd_d5_` and `cargo test -p utxo_signer --lib rxd_d5_`. The truncation clause
of `t6_reference_extraction` (same module) was removed: a truncated output script is now an error, asserted by the
first test below; the positive cases of T6 are unchanged.

| Test | CRD | What is tested |
|---|---|---|
| `rxd_d5_truncated_output_script_is_undecodable` | R58.3.3 case 1 | An operand that runs past the end, a cut-off push length and a reference opcode with fewer than 36 bytes behind it each give the undecodable error with the output index |
| `rxd_d5_disallowed_reference_that_is_also_pushed_is_fatal` | R58.3.3 case 2 | A reference named by the disallow opcode and pushed by either push opcode gives the error, in either order |
| `rxd_d5_more_than_one_state_separator_is_fatal` | R58.3.3 case 3 | Two state separators give the error |
| `rxd_d5_return_before_state_separator_is_fatal` | R58.3.3 case 4 | A return before a state separator gives the error |
| `rxd_d5_valid_scripts_near_the_fatal_cases_are_accepted` | R58.3.3 | One separator, a return after the separator, and a disallowed reference with a different pushed reference are not errors |
| `rxd_d5_first_case_in_byte_order_and_first_output_are_reported` | R58.3.3 | With several faults the lowest output index is reported, and within one script the case met first in byte order |
| `rxd_d5_outputs_out_of_scope_of_the_base_type_are_never_walked` | R58.3.2 | Base type none, base type single with an out-of-range input index, and the outputs other than the one at the input's index under single are never walked and never fail |
| `rxd_d5_other_dialects_hash_malformed_output_scripts_as_before` | R58.2.3 | The fork-id, the legacy and the witness version-0 dialects return their ordinary digest for a malformed output script |
| `rxd_d5_signing_a_malformed_radiant_output_returns_the_plain_error` | R58.3.3 | Signing a transaction with a malformed Radiant output returns the error with its plain text (output index and case, no script bytes); the plain fork-id dialect still signs the same transaction |

Not covered: the raw-transaction signing request end to end (a lab row on the wire covers the text); the four swap
functions that pass the error on (it cannot occur for the outputs they build).

## EVM HD balance maps of a platform ticker (9 tests, plus one emulator test)

Location: `mm2src/coins_activation/src/evm_hd_p2_tests.rs` (names start with `evm_hd_p2_`) and one emulator test in
`mm2src/coins/eth/eth_trezor_emulator_tests.rs`. CRD: chapter 49, R49.32 items 1 to 3, R49.33, T49.31; chapter 35,
R35.1.3(b). Run with `cargo test -p coins_activation --lib evm_hd_p2_`. A platform with two ERC-20 tokens is activated
through the public routines against a scripted EVM node that answers per address and per token contract and records
every balance query. The tokens' `balanceOf` queries are recorded by contract.

| Test | CRD | What is tested |
|---|---|---|
| `evm_hd_p2_get_new_address_for_the_platform_answers_the_platform_and_every_token` | R49.32 item 1, R49.33 | The map holds exactly the platform and both tokens, zero balances included; the address is the EIP-55 form |
| `evm_hd_p2_account_balance_and_its_task_form_list_every_ticker_at_every_address` | R49.32 item 1 | `account_balance` and `task::account_balance::init` list the three tickers at every address; the task total sums each ticker |
| `evm_hd_p2_the_scan_lists_intervening_addresses_with_an_empty_map_and_finds_a_token_only_address` | R49.32 items 2, 3 | From a known count of 1 the scan finds address 2 that holds only a token, lists address 1 with `{}` and address 2 with all tickers |
| `evm_hd_p2_the_scan_counts_an_address_used_by_its_nonce_or_platform_balance_with_the_full_map` | R49.32 item 3 | A used address found by its nonce carries the full map |
| `evm_hd_p2_a_token_removed_by_disable_coin_leaves_the_maps` | R49.32 item 1 | After `disable_coin` of one token, each address lists two tickers |
| `evm_hd_p2_a_token_ticker_answers_that_token_only_and_the_platform_counts_the_new_address` | R49.32 | `get_new_address` for a token answers that token only, asks no other token, and the platform then lists the address |
| `evm_hd_p2_a_failing_token_balance_fails_the_platform_ticker_request_as_a_whole` | R49.32 item 1 | One failing token query fails the four methods of the platform ticker; no partial map |
| `evm_hd_p2_a_token_ticker_asks_no_other_tokens_balance` | R49.32 | With another token's `balanceOf` failing, a token ticker's `account_balance`, its task form and its scan still answer, and no other token is asked |
| `evm_hd_p2_the_activation_report_keeps_the_platform_and_every_token_and_asks_each_token_once_per_address` | R35.1.3(b) | The activation report's maps and total hold the platform and every token, and each token's `balanceOf` is asked once per address |

The Trezor policy: `emulator_trezor_account_balance_of_a_platform_ticker_lists_the_platform_and_its_tokens` checks
the maps and the total of `task::account_balance::init` of a Trezor HD platform with one token in the emulator job.
In that job (`TREZOR_EMULATOR_UDP` set) an unreachable emulator fails the test; without the variable the test prints
a skip line when no emulator is reachable. The scan under the Trezor policy is not covered by an emulator test; for
`get_new_address` under that policy see "`task::get_new_address` by the coin's key policy" below. The unchanged
answers of a TRON platform and of a TRC20 ticker are pinned by
`a_trc20_ticker_answers_its_own_ticker_only_and_its_scan_finds_a_token_only_address` and
`an_address_is_used_when_the_chain_has_its_account_or_an_enabled_token_balance_is_not_zero` in
`mm2src/coins/eth/tron/hd_tests.rs`.

## EVM HD per-ticker totals, the scan at activation, and a failing `get_new_address` (14 tests, plus 3 UTXO tests)

Location: `mm2src/coins_activation/src/evm_hd_p3_tests.rs` (names start with `evm_hd_p3_`; the scripted node is the one of
`evm_hd_p2_tests.rs`) and, for the UTXO family, `mm2src/coins/src/utxo/utxo_tests.rs`. CRD: chapter 49, R49.35 to R49.37,
T49.33 to T49.35; chapter 38 R38.8.5; chapter 05 R35a. Run with `cargo test -p coins_activation --lib evm_hd_p3_` and
`cargo test -p coins --lib t14a_`.

| Test | CRD | What is tested |
|---|---|---|
| `evm_hd_p3_t4933_the_page_total_sums_each_ticker_over_the_returned_page` | R49.35 item 1, T49.33 | `limit: 2` answers a `page_balance` with exactly the two tickers, each summed over the two listed addresses; the second page sums the third address alone |
| `evm_hd_p3_t4933_a_page_past_the_known_range_holds_the_requested_ticker_at_zero` | R49.35 item 1, R38.8.5 | A page past the known range answers `addresses: []` and a one-entry `page_balance` of the requested ticker at zero (the recorded divergence from `{}`), for the platform and for a token |
| `evm_hd_p3_t4933_the_account_total_sums_each_ticker_over_every_address` | R49.35 item 2 | `task::account_balance::init` answers `total_balance` with both tickers summed over all three addresses |
| `evm_hd_p3_t4933_a_token_ticker_answers_a_total_with_the_token_alone` | R49.35 | Asked for the token ticker, both methods answer a total with the token's key alone |
| `evm_hd_p3_t4933_an_account_with_no_known_address_totals_the_requested_ticker_at_zero` | R49.35 item 2, R38.8.5 | An account with no known address answers the requested ticker at zero, for the platform and for a token |
| `evm_hd_p3_t4934_the_activation_scan_finds_a_token_only_address_and_lists_the_passed_over_ones_empty` | R49.36, T49.34 | A token-only address 2 is found at activation; addresses 0 and 1 carry `{}`; the total carries both tickers; `account_balance` then counts three addresses with zero values; the token is asked once at the found address |
| `evm_hd_p3_t4934_the_task_route_runs_the_same_scan` | R49.36, T49.34 | The same assertions through `task::enable_eth::init` |
| `evm_hd_p3_t4934_do_not_scan_on_fresh_storage_lists_address_zero_only` | R49.36 item 1 | `do_not_scan` lists address 0 only and probes no other address |
| `evm_hd_p3_t4934_a_failing_token_query_fails_the_activation_and_records_no_address` | R49.36 item 7 | A failing token query fails the activation with `Transport`; the next activation scans the account from its start and finds all three addresses |
| `evm_hd_p3_t4934_each_token_is_asked_once_per_listed_queried_address` | R49.36 item 4 | With `min_addresses_number` 4, each token's `balanceOf` is asked once at the address the scan found by its nonce, the one it passed over, and the generated minimum-count addresses |
| `evm_hd_p3_a_stored_account_with_no_known_address_is_scanned_under_the_default_policy` | R49.36 item 7, ch.05 R35a | A stored account with no known address is scanned under `scan_if_new_wallet` and finds the used address |
| `evm_hd_p3_an_account_with_known_addresses_is_not_rescanned_under_the_default_policy` | R49.36 item 1 | An account that knows an address is not scanned under the default policy; `do_not_scan` never scans; `scan` does |
| `evm_hd_p3_t4935_a_failing_token_query_fails_get_new_address_and_the_address_stays_known` | R49.37, T49.35 | HTTP 500 with `Transport`, no `new_address`; `account_balance` then reports `total: 2` and the next `get_new_address` answers index 2 |
| `evm_hd_p3_t4935_a_failing_platform_query_fails_get_new_address_and_the_address_stays_known` | R49.37, T49.35 | The same when the platform balance query is the one that fails |

The UTXO tests, module `hd_accounts_at_index_tests` of `utxo_tests.rs`:

| Test | CRD | What is tested |
|---|---|---|
| `t14a_a_stored_account_with_no_known_address_is_scanned_under_the_default_policy` | R49.36 item 7, ch.05 R35a | The rescan of an account with no known address; the page total of `account_balance` is a one-entry map keyed by the coin's ticker |
| `t14a_an_account_with_a_known_address_is_not_rescanned_under_the_default_policy` | ch.05 R35a | The default policy leaves an account that knows an address alone; `scan` still scans it |
| `t14a_do_not_scan_leaves_a_stored_account_with_no_known_address_alone` | ch.05 R35a | `do_not_scan` never scans |

`test_account_balance_rpc` (`utxo_tests.rs`) pins the page total of a UTXO HD coin over several pages as a map keyed by
the coin's ticker, including the pages that list no address. QTUM and Sia answer `account_balance` through the same
shared routine and have no test of their own.

## `task::get_new_address` by the coin's key policy (30 tests, plus 7 emulator tests)

Location: `mm2src/coins/rpc_command/init_get_new_address.rs` (module `tests`, 6 tests: the request, the wire forms
of the states and of the new errors, the mapping of the task framework's errors and of the device's answers),
`mm2src/coins/utxo/utxo_tests.rs` (module `hd_accounts_at_index_tests`, names start with `leb_`, 14 tests),
`mm2src/coins_activation/src/evm_hd_p4_tests.rs` (8 tests), one test each in
`mm2src/coins_activation/src/eth_with_tokens_activation/tron/tests.rs` and
`mm2src/coins_activation/src/sia_activation.rs`, and seven emulator tests (one `#[ignore]`d) in
`mm2src/coins/eth/eth_trezor_emulator_tests.rs`. CRD: chapter 49 R49.38 to R49.43 and T49.36 to T49.38 (as the status
notes of 2026-11-22 in §49.2.3 record), chapter 05 R54 and R58a. Run with
`cargo test -p coins --lib -- leb_ init_get_new_address` and
`cargo test -p coins_activation --lib -- evm_hd_p4 get_new_address_task`. The UTXO tests drive the steps of the task
directly (the node mocks of that module are thread-local, the task runs on the executor); the tests that start the
task through its entry points need no mock.

| Test | Rule | What it checks |
|------|------|----------------|
| `leb_t4936_the_software_steps_complete_for_a_utxo_coin`, `leb_t4936_the_software_steps_complete_for_qtum` | T49.36 (rewritten), R54 | Under the software policy the steps plan, record and query without a device; the answer has the shape of `get_new_address` with no wrapper, the status callback runs once after the recording, and the storage holds one known address |
| `leb_the_internal_chain_is_accepted_for_a_utxo_coin` | R49.41 item 2, decision 2 | UTXO accepts the `Internal` chain (path `.../1/0`) |
| `leb_an_unknown_account_is_refused_before_anything_is_recorded` | R49.41 item 1 | `UnknownAccount` with the index; nothing is recorded |
| `leb_the_gap_check_refuses_a_run_of_unused_addresses` | R49.41 item 1, decision 5 | `EmptyAddressesLimitReached` with the wallet's limit (3) and with the request's (2); only the last `gap_limit` addresses count; nothing is recorded |
| `leb_fewer_known_addresses_than_the_limit_are_not_checked` | R49.41 item 1 | Fewer known addresses than the limit never ask the node |
| `leb_a_failure_during_the_gap_check_records_nothing` | R49.37 item 1 | A failing node during the gap check ends the task before an address exists |
| `leb_a_failing_balance_query_leaves_the_address_known` | R49.40 item 3, decision 6 | The count stays in the storage and in the loaded wallet; the status callback ran |
| `leb_r4942_the_device_request_of_a_utxo_coin` | R49.42, R49.41 item 3 | The device name and the script type that matches the address format (legacy: pay-to-public-key-hash, SegWit: native SegWit); a coin with no `trezor_coin` answers `Internal` |
| `leb_a_trezor_policy_coin_with_an_empty_slot_ends_with_hw_context_not_initialized` | R54, T35 | The task of a Trezor-policy coin with an empty hardware slot ends with `HwContextNotInitialized`; the count is unchanged |
| `leb_a_replaced_device_ends_the_trezor_policy_task_with_found_unexpected_device` | R58a | Another device than the coin's ends the task with `HwError` `FoundUnexpectedDevice` before the device is asked |
| `leb_an_unsupported_coin_kind_ends_with_coin_is_activated_not_with_hd_wallet` | R49.38 item 4 | Init answers a task id, the task ends with the error |
| `leb_a_ticker_that_is_not_activated_answers_no_such_coin_from_init` | R49.38 item 3 | `NoSuchCoin` from init, HTTP 400 |
| `leb_a_software_coin_ignores_the_hardware_context_and_reports_an_unknown_account` | R54 | A software coin on a node with a hardware context ends with `UnknownAccount` and never asks the device |
| `evm_hd_p4_t4936_the_software_task_completes_for_a_platform_and_a_token` | T49.36 (rewritten), R49.39 item 5 | The task for an EVM platform and an ERC-20 token reaches `Ok`, shows only `Preparing` and `RequestingAccountBalance`, answers the EIP-55 address and the balance map of R49.32 (platform and token; the token alone for a token ticker), and the `total` of `account_balance` rises by one each time |
| `evm_hd_p4_t4936_a_ticker_that_is_not_activated_answers_no_such_coin_from_init` | T49.36 | `NoSuchCoin` from init |
| `evm_hd_p4_t4936_a_hardware_context_beside_a_software_login_is_not_touched` | R54 | A hardware context with no transport beside a software login does not stop the task |
| `evm_hd_p4_the_internal_chain_is_refused_for_an_evm_platform_and_token` | decision 2 | `InvalidBip44Chain` with the chain, for the platform and the token; nothing is recorded |
| `evm_hd_p4_an_unknown_account_is_an_error_status` | R49.41 | `UnknownAccount` |
| `evm_hd_p4_the_gap_check_refuses_a_run_of_unused_addresses`, `evm_hd_p4_the_gap_check_of_a_token_counts_its_balance` | decision 5 | The gap check for the platform (nonce) and for a token ticker (the token's balance) |
| `evm_hd_p4_a_failing_balance_query_leaves_the_address_known` | R49.40 item 3 | `Transport` in the `Error` status, the count raised, the next task derives the following address |
| `the_get_new_address_task_completes_for_a_tron_coin_on_the_software_path` | R49.38 item 4, decision 2 | TRX and a TRC20 ticker complete with base58check addresses; the internal chain is refused |
| `the_get_new_address_task_is_served_for_a_siacoin_on_the_software_path` | R49.43 item 5, decision 3 | A Siacoin completes on the software path against a mock walletd; the internal chain is refused |
| `the_request_has_the_members_of_the_contract`, `the_in_progress_values_have_the_wire_form_of_the_contract` | R49.38 item 1, R49.39 items 1 and 2 | The request defaults and the wire form of `ConfirmAddress` |
| `a_device_address_mismatch_is_a_typed_request_error_naming_both_addresses`, `the_gap_check_refusal_carries_the_limit` | R49.39 item 3, decision 4 | The wire form and HTTP 400 of `DeviceAddressMismatch` and `EmptyAddressesLimitReached` |
| `the_awaiting_errors_of_the_task_framework_have_their_own_error_types`, `the_device_answers_map_to_the_hardware_vocabulary` | R49.39 item 4, R49.41 item 4 | `UnexpectedUserAction` with `expected`, `Timeout` with `{secs, nanos}`, and `HwError` `UserCancelled`, `InvalidPin`, `NoTrezorDeviceAvailable` |

The seven emulator tests run in the emulator job (`cargo test -p coins --features trezor-emulator-tests
eth_trezor_emulator`). In that job (`TREZOR_EMULATOR_UDP` set) an unreachable emulator fails them; without the
variable they print a skip line. Their node is an in-process JSON-RPC stub on a local port (the task runs on the
executor, so the thread-local mocks cannot serve it): an EVM node, a Bitcoin-style node that answers an empty
`listunspent`, and a node that answers every request with an error.

| Emulator test | Run | What it checks |
|---|---|---|
| `emulator_trezor_get_new_address_shows_the_address_and_records_it_after_the_button` | T49.37, EVM platform | `ConfirmAddress` carries the EIP-55 address of the later result; the count is unchanged until the press and raised by one after it |
| `emulator_trezor_get_new_address_utxo_shows_the_address_and_records_it_after_the_button` | T49.37, UTXO (`KMD`) | The same for a Komodo address; the device request (`trezor_coin`, script type) is right because the address the device shows is the one the daemon derived; the balance map is `KMD` with zeros |
| `emulator_trezor_get_new_address_cancel_while_the_address_is_shown_records_nothing` | T49.37 (cancel), EVM | The cancel answers success, the task is gone, the count is unchanged and the next task offers the same address |
| `emulator_trezor_get_new_address_refused_on_the_device_is_user_cancelled` (`#[ignore]`) | T49.38 (rejection), EVM | Ignored: the address screen of the pinned T2T1 emulator has no cancel; the controller's "no" opens an "Address mismatch?" screen whose "Quit" ends the emulator; open, to be checked by hand on a Trezor |
| `emulator_trezor_get_new_address_another_seed_is_found_unexpected_device` | T49.38 (other seed), EVM | The emulator is wiped and loaded with another seed: `HwError` `FoundUnexpectedDevice` (R58a) before the address is shown, count unchanged; needs `TREZOR_EMULATOR_UDP` |
| `emulator_trezor_get_new_address_another_passphrase_is_a_device_address_mismatch` | T49.38 (mismatch), EVM | Passphrase protection on; the first passphrase request (the identity check) is answered with the activation's passphrase, the second (the address request) with another one: `DeviceAddressMismatch` naming both addresses, count unchanged |
| `emulator_trezor_get_new_address_a_failing_balance_query_leaves_the_address_known` | T49.38 (failing balance), EVM | The node fails the balance read after the press: `Transport`, count raised by one |

Coverage map of the runs of T49.37 and T49.38 (emulator test, unit test with mocks, or open):

| Run | Emulator test | Unit test with mocks | Open (by hand on a Trezor) |
|---|---|---|---|
| T49.37 status and press, EVM platform | `..._shows_the_address_and_records_it_after_the_button` | the wire form of `ConfirmAddress` (`the_in_progress_values_have_the_wire_form_of_the_contract`) | the address in full on the device's screen |
| T49.37 status and press, UTXO | `..._utxo_shows_the_address_and_records_it_after_the_button` | `leb_r4942_the_device_request_of_a_utxo_coin` (device name, script type) | the same screen check |
| T49.37 cancel while shown | `..._cancel_while_the_address_is_shown_records_nothing` (EVM) | none | none |
| T49.38 rejection on the device | none (`..._refused_on_the_device_is_user_cancelled` is `#[ignore]`d, see above) | `the_device_answers_map_to_the_hardware_vocabulary` (the mapping) | open: the refusal on the model's own buttons, to be checked by hand on a Trezor |
| T49.38 another seed | `..._another_seed_is_found_unexpected_device` (EVM) | `leb_a_replaced_device_ends_the_trezor_policy_task_with_found_unexpected_device` (UTXO) | none |
| T49.38 another passphrase (mismatch) | `..._another_passphrase_is_a_device_address_mismatch` (EVM) | `a_device_address_mismatch_is_a_typed_request_error_naming_both_addresses` (the wire form) | none |
| T49.38 failing balance after the confirmation | `..._a_failing_balance_query_leaves_the_address_known` (EVM) | `leb_a_failing_balance_query_leaves_the_address_known`, `evm_hd_p4_a_failing_balance_query_leaves_the_address_known` | none |

The emulator tests share the prefix `emulator_trezor_get_new_address` (shown as `...` above).

## EVM HD address methods and ERC-20 `from` (10 tests)

Location: `mm2src/coins_activation/src/evm_hd_p1_tests.rs` (names start with `evm_hd_p1_`). CRD: chapter 49, R49.32 (last
paragraph), R49.33, R49.34, T49.31 and T49.32; chapter 05, R54. Run with `cargo test -p coins_activation --lib evm_hd_p1_`.
The platform and the token are activated through the public routines against a scripted EVM node that answers per
address and records every balance and nonce query.

| Test | CRD | What is tested |
|---|---|---|
| `evm_hd_p1_get_new_address_answers_the_full_checksummed_address` | R49.33, R35.1.3 | `get_new_address` on an EVM HD platform answers the full 42-character EIP-55 address and the platform and its token |
| `evm_hd_p1_the_scan_task_for_an_evm_hd_platform_reaches_the_evm_scan` | ch.05 R54 | `task::scan_for_new_addresses::init` on an EVM HD platform runs the EVM scan, finds a used address and answers it in the full form |
| `evm_hd_p1_get_new_address_with_a_token_ticker_answers_the_token_only_and_the_platform_lists_it` | R49.32, T49.31 | A token ticker answers a map with that token only; the platform's `account_balance` then lists the new address |
| `evm_hd_p1_account_balance_with_a_token_ticker_answers_token_only_maps` | R49.32 | `account_balance` and the account balance of the task route answer token-only maps and token-only totals |
| `evm_hd_p1_the_scan_with_a_token_ticker_finds_an_address_that_holds_only_that_token` | R49.32 | The token scan finds an address with nonce 0 and only the token, which the platform's wallet then knows |
| `evm_hd_p1_a_token_on_a_single_key_platform_keeps_its_current_answer` | R49.32 | A token on a single-key platform answers `CoinIsActivatedNotWithHDWallet` on the three methods |
| `evm_hd_p1_a_token_withdraw_with_from_is_sent_from_the_selected_address_on_both_routes` | R49.34, T49.32 | Both selector forms on `withdraw` and `task::withdraw::init`: the selected address supplies balance and nonce, its key signs, `from` is that address |
| `evm_hd_p1_a_token_withdraw_without_from_is_sent_from_the_activated_address` | R49.34 item 4 | Without `from` both routes send from the activated address |
| `evm_hd_p1_a_token_selector_that_does_not_resolve_is_refused_before_any_query` | R49.34 item 3 | Address id at the known count, an unknown account and a path of another coin type are refused (HTTP 400 on the direct route) with no balance or nonce query, and the known count is unchanged |
| `evm_hd_p1_a_token_on_a_single_key_platform_refuses_from_with_the_existing_text` | R49.3 | A token on a single-key platform refuses `from` with `UnexpectedFromAddress` on both routes |

Not covered: the Trezor routes need a device emulator; `emulator_trezor_withdraw_erc20_with_from_path` (T49.9) now builds
the token through its platform coin and runs only with the `trezor-emulator-tests` feature and a reachable emulator.
