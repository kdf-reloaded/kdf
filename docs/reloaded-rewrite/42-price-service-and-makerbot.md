# Chapter 42 -- Price Service & Makerbot

**Status:** driving-spec (as-built baseline **plus** implemented divergence
corrections). Mixed treatment -- see §42.0.

> **One-sentence claim:** the project shall provide an automated market-making
> ("makerbot") loop that periodically fetches reference prices from a configured
> price-aggregator endpoint and (re)places maker orders for a registry of trading
> pairs according to per-pair spread, volume, confirmation, and price-floor
> settings -- with the price endpoint treated as re-pointable configuration and
> the price-provider set kept current.

## 42.0 Treatment & scope split

- **§42.1--§42.4 (T-DOC, as-built):** verified present -- the
  `start_simple_market_maker_bot` / `stop_simple_market_maker_bot` RPC pair, the
  per-pair maker configuration registry, the periodic price-fetch-and-refresh
  loop, and the price-aggregator response shape consumed.
- **§42.5 (divergence corrections):** provider-set refresh and endpoint failover
  are implemented in reloaded.
- **§42.6 (T-PORT):** fiat price-at-completion snapshot persistence is
  implemented in reloaded.

> **Binding scope (R36).** Requirements bind observable behaviour, the public RPC
> method strings and request/response field names, configuration keys, and the
> externally *dictated* price-aggregator JSON response shape. The set of upstream
> price providers (CoinGecko, CoinMarketCap, etc.) and their APIs are external
> dictated interop. Private types and helper structure are informative.

> **Price side moved to chapter 62 (added 2026-11-07; chapter 62 passed the
> KDF Dirty Gate on 2026-11-07).** The endpoint lists, the request,
> the fallback and rotation rules, the full response contract, the recognized
> provider set, the pair-rate derivation, the staleness rule, the completion
> snapshot's fetch moment and failure rule, and the watcher-reward price are
> bound by [Chapter 62](62-price-service.md). Where this chapter's §42.4–§42.6
> and chapter 62 differ, chapter 62 governs; in
> particular the provider statements of §42.5 are superseded by chapter 62
> R62.5.2 and D62.4 (see chapter 62 §62.9, finding F3). This note takes no
> forbidden-class input itself; it only points.

---

## Part A -- As-built baseline (T-DOC)

## 42.1 Start / stop RPC

R42.1.1 The public RPC `start_simple_market_maker_bot` shall start the
market-making loop. Its request shall carry:
- `price_url` (optional) -- the price-aggregator endpoint to fetch from; when
  omitted it defaults to the project's public price-aggregator endpoint (a
  re-pointable value, see §42.5);
- `bot_refresh_rate` (optional) -- the loop period in seconds; and
- a registry mapping each trading-pair key to its per-pair configuration.

R42.1.2 The public RPC `stop_simple_market_maker_bot` shall stop the loop. The
bot shall expose an observable lifecycle of at least *stopped*, *running*, and
*stopping* states; starting an already-running bot or stopping an already-stopped
bot shall be reported as such rather than silently ignored.

## 42.2 Per-pair maker configuration

R42.2.1 Each registry entry shall be a per-pair configuration carrying at least
the following request fields (names are part of the contract):
- `base`, `rel` -- the pair;
- `spread` -- the multiplier applied to the reference price to set the maker
  price;
- `min_volume`, `max_volume` -- each expressed as either a `percentage` of
  balance or a `usd` amount;
- `max` -- use the maximum available volume;
- `base_confs`, `base_nota`, `rel_confs`, `rel_nota` -- per-order confirmation /
  notarization requirements;
- `enable` -- whether the pair is actively quoted;
- `price_elapsed_validity` -- maximum age (seconds) of a reference price before
  it is considered stale;
- `check_last_bidirectional_trade_thresh_hold` -- gate quoting on recent
  bidirectional trade activity;
- `min_base_price`, `min_rel_price`, `min_pair_price` -- price floors below which
  the pair is not quoted.

## 42.3 Refresh loop & price calculation

R42.3.1 The bot shall, every `bot_refresh_rate` seconds, fetch the reference
prices once from `price_url`, then for each enabled pair compute the maker price
as the reference price scaled by `spread`, enforce the price floors and staleness
check, compute the order volume from the volume settings, and create/update the
corresponding maker order (cancelling/replacing prior bot orders as needed).

R42.3.2 A reference price older than `price_elapsed_validity`, or missing for a
pair, shall cause that pair to be skipped for that cycle rather than quoting on
stale data.

> **Status note (2026-12-31, Reloaded-original, clean side; maintainer
> decision).** *An update that finds its order changed.* An update of a
> maker order checks the order, reads balances and fees, and then writes. If
> the order changed between the checks and the write, the update fails with
> "Order state has changed after price/volume/balance checks". The
> order loop's re-check of a missing own order is one path that changes an
> order there: it lowers the order's volume to what the wallet holds. The bot
> runs beside the order loop. Before this note, the bot cancelled an order
> whose update failed for any reason, and a later refresh placed a new order
> for the pair, with a new uuid. Now:
> 1. *Once more.* When the bot's update fails because the order changed, the
>    bot makes the same update again at once, against the order as it is
>    now: the same price, volume settings and confirmations, which do not
>    depend on the order's state.
> 2. *Then leave it.* If that second update finds the order changed again,
>    the bot leaves the order as it is, logs a warning, and updates it in the
>    next refresh. It does not cancel it.
> 3. *Every other failure* of the update cancels the order, as before.
>
> The re-check and the update are unchanged; the other path keeps its
> change, and the bot's update applies over it.
>
> T42.3.3 *An update that finds its order changed.* A loopback node; the
> bot's order of a token offers 10 and the wallet holds 5; the order is out
> of the order book. The re-check runs inside the bot's update, after its
> checks and before its write, by a test step of the update, not by timing.
> It lowers the order's volume. The bot's refresh pass then leaves one order
> of the pair, with the same uuid, the bot's price and a volume of at most
> 5.

## 42.4 Price-aggregator response shape (R31 externally dictated)

R42.4.1 The price-fetch shall consume the aggregator's per-ticker JSON, whose
fields include at least: `ticker`, `last_price`, `last_updated`,
`last_updated_timestamp`, `volume24h`, `change_24h`, an optional `sparkline_7d`,
and a per-metric provider attribution (`price_provider`, `volume_provider`,
`sparkline_provider`, `change_24h_provider`). This shape is dictated by the
aggregator API, not by this project.

---

## Part B -- Divergence corrections (§42.5) & required port (§42.6)

## 42.5 Price-provider set & endpoint configurability

> **Status update (reloaded).** *Superseded by chapter 62 (2026-11-07).* The
> statement of this paragraph that the provider-set divergence was corrected and
> the set kept current was not accurate: the recognized `price_provider` names
> are bound by [Chapter 62](62-price-service.md) R62.5.2 and Decision DR
> (`binance`, `coingecko`, `coinpaprika`, `forex`, `livecoinwatch`; unknown
> names, including the feed's literal `unknown`, stay unrecognized and are
> tolerated by the parser; the set can be replaced by the `MM2.json` key
> `price_providers`).
>
> **Port result (reloaded):** see chapter 62 §62.9 for what is implemented.

> **Configurability requirement.** R42.5.1 The price endpoint shall remain fully
> re-pointable via `price_url`; no hostname shall be hard-required in normative
> behaviour. A deployment may point the bot at its own aggregator that serves the
> §42.4 response shape. The shipped default value is a convenience, not a
> contract.

> **Status update (reloaded):** `price_url` accepts a comma-separated endpoint
> list and the fetch logic falls back across endpoints on transport failures.

> **Status update (reloaded, 2026-11-07).** *Reloaded-original; maintainer
> Decisions DO to DU, 2026-11-07.* The former default host no longer exists (its
> name does not resolve). The default price sources, their combination and
> cross-check, the fallback inside a source, the `MM2.json` keys `price_urls`
> and `price_providers`, the request keys `price_url` and `price_urls`, the
> warn-once log rule, the 10 s cap per attempt (native builds) and the host-only naming of an
> endpoint in log lines are bound by [Chapter 62](62-price-service.md)
> (§62.10, the paragraphs "Decided 2026-11-07"); they are not repeated here. The
> wire shape of §42.4, the bot's quoting and staleness checks, its refresh rate
> and the stats-store schema are unchanged.

## 42.6 Fiat price at swap completion (T-PORT, implemented)

R42.6.1 When a swap completes, the project shall record the fiat (e.g. USD)
reference price of the swapped coins **as of the moment of completion** so that
both per-wallet swap history and aggregate swap stats can expose the
contemporaneous price rather than the current one. On native SQLite, the
GLEEC-compatible storage location is the aggregate `stats_swaps` row; per-wallet
history may read the same values by swap `uuid`.

> **Status of §42.6:** implemented in reloaded. At swap completion, fiat-price
> snapshots are fetched, stored in the GLEEC-compatible aggregate stats columns,
> and exposed through per-wallet swap-history RPCs by `uuid`.

> **Status update (reloaded, 2026-11-07).** *Reloaded-original; maintainer
> Decisions DO to DU, 2026-11-07.* The snapshot uses the same price sources and
> the same combination as the bot, fetches once at the terminal event of a
> successful own swap (a failed own swap gets no prices) and prices a received
> report at receive time; see [Chapter 62](62-price-service.md) R62.7 and
> Decision DU. Before this update the snapshot fetched a single fixed address
> that no longer resolves, so no swap completed since then has USD prices
> stored. A failed fetch still stores the swap without prices; it never fails
> the swap record. The snapshot is taken on native builds only.

> **Cross-reference.** [Chapter 44](44-database-persistence-and-migrations.md)
> §44.6 and R44.8.6 own the binding on-disk schema this requirement writes
> through: the state `7 -> 8` `stats_swaps` migration adds the
> `maker_coin_usd_price` / `taker_coin_usd_price` columns this snapshot
> populates, and R44.8.6 binds that RELOADED does not add a parallel
> completion-fiat column set to `my_swaps` -- per-wallet history reads the
> `stats_swaps` price columns by `uuid` instead.

## 42.7 Acceptance criteria (chapter)

- `start_simple_market_maker_bot` starts the loop with a pair registry; the loop
  quotes per-pair using `spread`, volume settings, floors, and staleness checks;
  `stop_simple_market_maker_bot` stops it (Part A).
- The price sources are overridable via the request keys `price_url` and
  `price_urls` and the `MM2.json` key `price_urls`, and default to the shipped
  sources of chapter 62 (R42.5.1).
- Provider attribution stays current and deserialization remains tolerant to
  unknown future provider values.
- Price fetch supports fallback inside a source and combines independent
  sources with a cross-check (chapter 62 Decisions DO and DP).
- A completed swap records its moment-of-completion fiat price (R42.6.1), from
  the same price sources as the bot.

## 42.7 Provenance Footer

- *Inputs:* the project's own revision history and current tree (the
  shipped makerbot RPC pair, per-pair configuration registry, price-fetch
  loop, and price-provider set -- by public behaviour and config-key
  shape only, no code transcribed); the externally dictated
  price-aggregator JSON response shape and the current set of upstream
  price providers (CoinGecko, CoinMarketCap, etc.) and their public APIs
  (this chapter's own binding-scope source of truth); [Chapter 44](44-database-persistence-and-migrations.md)
  (the persistence contract §42.6's fiat-price-at-completion snapshot is
  built on).
- *Permitted-input classes used:* baseline/as-built source (the shipped
  makerbot and price-fetch loop); external public specification (the
  price-aggregator response shape and upstream provider APIs);
  cross-chapter contracts (Chapter 44).
- *Sibling-allowlist consultations:* [Chapter 44](44-database-persistence-and-migrations.md).
- *2026-11-07 status updates (§42.5, §42.6):* Reloaded-original (maintainer
  Decisions DO to DU); they only point to chapter 62. Inputs: this repository's
  code and tests; no reference fact is stated.
- *2026-12-31 status note after R42.3.2 (a maintainer decision), with the
  test row T42.3.3:* Reloaded-original. Inputs: this repository's code and
  tests and a drive of this repository's tests; no reference input and no
  forbidden-class input; no cleared sentence is changed.
- *Forbidden corpus:* not consulted.
