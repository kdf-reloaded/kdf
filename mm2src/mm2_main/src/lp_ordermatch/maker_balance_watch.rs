//! The balance watch for the node's own maker orders (CRD ch.60 R60.4.5, R60.4.6).
//!
//! A coin's balance is polled only while the node has at least one maker order with that coin as base,
//! and only to keep those orders' maximum volume honest. The registry of running watches lives in
//! [`MakerOrdersContext`], next to the per-base-coin order counts that start and stop it: the last order
//! of a base coin leaving the store (cancelled, matched away, expired, or removed by disabling the coin)
//! ends that coin's watch in the same lock scope, and the watch task, which wakes only every
//! [`MAKER_BALANCE_WATCH_INTERVAL_SECS`], then finds its registration gone and ends without reading.
//! A new watch for the same coin gets a new generation, so an old task can never poll for it.
//!
//! The base coins of one EVM platform, the platform coin and its ERC-20 tokens, share one watch of the platform (CRD
//! ch.35, status note of 2027-01-01 after T35.78, item 8). It lives while one of them has a maker order and reads each
//! watched base coin through the cache in every poll, so a platform with a Multicall3 group reads all of them in one
//! grouped call. The other coins keep a watch each. A fresh `my_balance` that stored a changed amount of the platform,
//! or one where none was stored, wakes its watch for one poll at once, at most once per 5 seconds (item 9).
use super::*;
use coins::{CoinsContext, ReadMode};
use common::request_caller::{with_caller, RequestCaller};
use futures::channel::mpsc::UnboundedReceiver;
use futures::future::{select, Either};
use std::future::Future;

/// The fixed pause between two polls of one watch (R60.4.6 item 1). The sleep comes first. It is not read from
/// the daemon configuration and there is no operator override.
pub(crate) const MAKER_BALANCE_WATCH_INTERVAL_SECS: f64 = 30.;

/// The registry of the running watches, one per base coin at most, and one per EVM platform for the EVM base coins
/// (CRD ch.35, status note of 2027-01-01 after T35.78, item 8).
#[derive(Default)]
pub(crate) struct BalanceWatches {
    next_generation: u64,
    watches: HashMap<String, BalanceWatch>,
    platforms: HashMap<String, PlatformWatch>,
}

/// The watch of one EVM platform: the base coins of the platform that have maker orders, each with the last balance
/// seen.
struct PlatformWatch {
    generation: u64,
    /// By ticker: the seed given at order creation, else the last successful read; `None` until the first.
    members: HashMap<String, Option<BigDecimal>>,
}

struct BalanceWatch {
    generation: u64,
    /// The last balance seen: the seed given at order creation, else the last successful poll. `None` until
    /// the first successful poll of an unseeded watch, so that poll counts as a change (R60.4.6 item 4).
    last_seen: Option<BigDecimal>,
}

/// What a poll that read `balance` has to do next.
#[derive(Debug, PartialEq)]
pub(crate) enum BalanceObservation {
    /// The watch is gone or superseded, or no maker order with the base coin is left: end the task.
    Stale,
    /// The balance equals the last value seen: nothing to recompute.
    Unchanged,
    /// The balance differs from the last value seen (or none was seen yet): recompute once.
    Changed,
}

impl BalanceWatches {
    /// Registers a watch unless one runs already; returns its generation when it was registered.
    fn start(&mut self, ticker: &str, seed: Option<BigDecimal>) -> Option<u64> {
        if self.watches.contains_key(ticker) {
            return None;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        self.watches.insert(ticker.to_owned(), BalanceWatch {
            generation,
            last_seen: seed,
        });
        Some(generation)
    }

    /// Ends the watch of `ticker`, if any, and takes `ticker` out of the watch of its platform; a platform watch
    /// without a member ends.
    pub(super) fn stop(&mut self, ticker: &str) {
        self.watches.remove(ticker);
        self.platforms.retain(|_, watch| {
            watch.members.remove(ticker);
            !watch.members.is_empty()
        });
    }

    /// Adds `ticker` to the watch of `platform`, with `seed` as its last balance seen when it is new there, and
    /// registers the watch unless one runs already; returns the generation when it was registered.
    fn start_platform(&mut self, platform: &str, ticker: &str, seed: Option<BigDecimal>) -> Option<u64> {
        if let Some(watch) = self.platforms.get_mut(platform) {
            watch.members.entry(ticker.to_owned()).or_insert(seed);
            return None;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        self.platforms.insert(platform.to_owned(), PlatformWatch {
            generation,
            members: [(ticker.to_owned(), seed)].into_iter().collect(),
        });
        Some(generation)
    }

    /// Ends the watch of `ticker` only if it is the given generation.
    fn stop_generation(&mut self, ticker: &str, generation: u64) {
        if self.is_current(ticker, generation) {
            self.stop(ticker);
        }
    }

    fn is_current(&self, ticker: &str, generation: u64) -> bool {
        self.watches.get(ticker).map(|w| w.generation) == Some(generation)
    }

    /// The platform watch `generation` of `platform`, if it is still the registered one.
    fn platform_watch(&mut self, platform: &str, generation: u64) -> Option<&mut PlatformWatch> {
        self.platforms
            .get_mut(platform)
            .filter(|watch| watch.generation == generation)
    }
}

impl MakerOrdersContext {
    /// Registers the watch of `ticker` if a maker order with that base coin exists and no watch runs for it.
    /// `seed` is the balance the order creation read, `None` for restored and converted orders (R60.4.6 items
    /// 3 and 4). Returns the generation of the new watch, whose task the caller has to spawn.
    pub(crate) fn begin_balance_watch(&mut self, ticker: &str, seed: Option<BigDecimal>) -> Option<u64> {
        if !self.coin_has_active_maker_orders(ticker) {
            return None;
        }
        self.balance_watches.start(ticker, seed)
    }

    /// Records `balance` as the last one seen by the watch `generation` of `ticker` and tells what to do.
    pub(crate) fn observe_balance(
        &mut self,
        ticker: &str,
        generation: u64,
        balance: &BigDecimal,
    ) -> BalanceObservation {
        if !self.coin_has_active_maker_orders(ticker) {
            self.balance_watches.stop_generation(ticker, generation);
            return BalanceObservation::Stale;
        }
        match self.balance_watches.watches.get_mut(ticker) {
            Some(watch) if watch.generation == generation => {
                if watch.last_seen.as_ref() == Some(balance) {
                    BalanceObservation::Unchanged
                } else {
                    watch.last_seen = Some(balance.clone());
                    BalanceObservation::Changed
                }
            },
            _ => BalanceObservation::Stale,
        }
    }

    /// Whether the watch `generation` of `ticker` is still the registered one and a maker order with that
    /// base coin exists.
    pub(crate) fn balance_watch_is_live(&self, ticker: &str, generation: u64) -> bool {
        self.balance_watches.is_current(ticker, generation) && self.coin_has_active_maker_orders(ticker)
    }

    /// Adds `ticker`, a base coin of the EVM platform `platform`, to the watch of the platform if a maker order with
    /// that base coin exists, and registers the platform's watch unless one runs already. `seed` is as for
    /// [`MakerOrdersContext::begin_balance_watch`]. Returns the generation of a new platform watch, whose task the
    /// caller has to spawn.
    pub(crate) fn begin_platform_balance_watch(
        &mut self,
        platform: &str,
        ticker: &str,
        seed: Option<BigDecimal>,
    ) -> Option<u64> {
        if !self.coin_has_active_maker_orders(ticker) {
            return None;
        }
        self.balance_watches.start_platform(platform, ticker, seed)
    }

    /// The base coins the platform watch `generation` of `platform` still watches: those with a maker order. A member
    /// without one leaves the watch, and a watch without a member ends. `None` when the watch is gone or superseded.
    pub(crate) fn platform_watch_members(&mut self, platform: &str, generation: u64) -> Option<Vec<String>> {
        let live: Vec<String> = {
            let watch = self.balance_watches.platform_watch(platform, generation)?;
            watch.members.keys().cloned().collect()
        };
        let (kept, gone): (Vec<String>, Vec<String>) = live
            .into_iter()
            .partition(|ticker| self.coin_has_active_maker_orders(ticker));
        let watch = self.balance_watches.platform_watch(platform, generation)?;
        for ticker in &gone {
            watch.members.remove(ticker);
        }
        if kept.is_empty() {
            self.balance_watches.platforms.remove(platform);
            return None;
        }
        let mut kept = kept;
        kept.sort();
        Some(kept)
    }

    /// Records `balance` of `ticker` as the last one seen by the platform watch `generation` of `platform` and tells
    /// what to do: [`BalanceObservation::Stale`] when the watch is gone or `ticker` has left it.
    pub(crate) fn observe_platform_balance(
        &mut self,
        platform: &str,
        generation: u64,
        ticker: &str,
        balance: &BigDecimal,
    ) -> BalanceObservation {
        if !self.coin_has_active_maker_orders(ticker) {
            return BalanceObservation::Stale;
        }
        let Some(watch) = self.balance_watches.platform_watch(platform, generation) else {
            return BalanceObservation::Stale;
        };
        match watch.members.get_mut(ticker) {
            Some(last_seen) if last_seen.as_ref() == Some(balance) => BalanceObservation::Unchanged,
            Some(last_seen) => {
                *last_seen = Some(balance.clone());
                BalanceObservation::Changed
            },
            None => BalanceObservation::Stale,
        }
    }

    /// Whether a platform watch is registered for `platform`.
    #[cfg(test)]
    pub(crate) fn has_platform_balance_watch(&self, platform: &str) -> bool {
        self.balance_watches.platforms.contains_key(platform)
    }

    /// The generation of the watch registered for `platform`.
    #[cfg(test)]
    pub(crate) fn platform_balance_watch_generation(&self, platform: &str) -> Option<u64> {
        self.balance_watches
            .platforms
            .get(platform)
            .map(|watch| watch.generation)
    }

    /// The last balance of `ticker` seen by the watch of `platform`.
    #[cfg(test)]
    pub(crate) fn platform_watch_last_seen(&self, platform: &str, ticker: &str) -> Option<BigDecimal> {
        self.balance_watches
            .platforms
            .get(platform)
            .and_then(|watch| watch.members.get(ticker).cloned().flatten())
    }

    /// Whether a watch is registered for `ticker`.
    #[cfg(test)]
    pub(crate) fn has_balance_watch(&self, ticker: &str) -> bool { self.balance_watches.watches.contains_key(ticker) }

    /// The generation of the watch registered for `ticker`.
    #[cfg(test)]
    pub(crate) fn balance_watch_generation(&self, ticker: &str) -> Option<u64> {
        self.balance_watches.watches.get(ticker).map(|watch| watch.generation)
    }

    /// The last balance seen by the watch of `ticker`.
    #[cfg(test)]
    pub(crate) fn balance_watch_last_seen(&self, ticker: &str) -> Option<BigDecimal> {
        self.balance_watches
            .watches
            .get(ticker)
            .and_then(|watch| watch.last_seen.clone())
    }
}

/// Starts the watch of `ticker` and its task if a maker order with that base coin exists and no watch runs
/// for it. Call it after adding an own maker order to the store. `seed` is the balance the creation read,
/// `None` for restored and converted orders.
#[cfg_attr(test, mockable)]
pub(crate) fn start_maker_balance_watch(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    ticker: &str,
    seed: Option<BigDecimal>,
) {
    // CRD ch.35, status note of 2027-01-01 after T35.78, item 8: the base coins of one EVM platform share one watch.
    if let Some(platform) = evm_platform_of(ctx, ticker) {
        let started = ordermatch_ctx
            .maker_orders_ctx
            .lock()
            .begin_platform_balance_watch(&platform, ticker, seed);
        if let Some(generation) = started {
            // The watch listens for the wakes of its platform from its start (item 9).
            let wakes = CoinsContext::from_ctx(ctx)
                .ok()
                .map(|coins_ctx| coins_ctx.evm_balance_wakes(&platform));
            spawn(with_caller(
                RequestCaller::BalanceWatch,
                run_platform_balance_watch(ctx.weak(), platform, generation, Timer::sleep, wakes),
            ));
        }
        return;
    }
    let generation = match ordermatch_ctx.maker_orders_ctx.lock().begin_balance_watch(ticker, seed) {
        Some(generation) => generation,
        None => return,
    };
    // The task is spawned, so the caller of the start does not reach it: the watch names itself (CRD ch.35).
    spawn(with_caller(
        RequestCaller::BalanceWatch,
        run_maker_balance_watch(ctx.weak(), ticker.to_owned(), generation, Timer::sleep),
    ));
}

/// The EVM platform of `ticker` by its coins-file entry: the ticker itself for a platform coin (protocol `ETH`), the
/// entry's platform for a token (protocol `ERC20`). `None` for every other coin, which keeps a watch of its own.
pub(crate) fn evm_platform_of(ctx: &MmArc, ticker: &str) -> Option<String> {
    let conf = coins::coin_conf(ctx, ticker);
    match conf["protocol"]["type"].as_str()? {
        "ETH" => Some(ticker.to_owned()),
        "ERC20" => conf["protocol"]["protocol_data"]["platform"]
            .as_str()
            .map(str::to_owned),
        _ => None,
    }
}

/// The task of the watch of one EVM platform: sleep, poll, repeat, as [`run_maker_balance_watch`] does. A message of
/// `wakes` ends the pause at once (CRD ch.35, status note of 2027-01-01 after T35.78, item 9); the next pause starts
/// after that poll. When the channel closes, because a newer watch of the platform took it, the pauses run in full.
pub(crate) async fn run_platform_balance_watch<S, F>(
    ctx: MmWeak,
    platform: String,
    generation: u64,
    sleep: S,
    mut wakes: Option<UnboundedReceiver<()>>,
) where
    S: Fn(f64) -> F,
    F: Future<Output = ()>,
{
    loop {
        let pause = Box::pin(sleep(MAKER_BALANCE_WATCH_INTERVAL_SECS));
        match wakes.as_mut() {
            Some(channel) => match select(pause, channel.next()).await {
                Either::Left(_) => (),
                Either::Right((Some(()), _)) => {
                    // Wakes that came meanwhile are answered by this one poll.
                    while channel.try_recv().is_ok() {}
                },
                Either::Right((None, pause)) => {
                    wakes = None;
                    pause.await;
                },
            },
            None => pause.await,
        }
        let ctx = match MmArc::from_weak(&ctx) {
            Some(ctx) => ctx,
            None => return,
        };
        if !poll_platform_balances(&ctx, &platform, generation).await {
            return;
        }
    }
}

/// One poll of the watch of an EVM platform (CRD ch.35, status note of 2027-01-01 after T35.78, item 8): the cached
/// balance read of every watched base coin of the platform. The first read that misses fills the platform's group when the platform has one (item 4), so the
/// others find their entries. A member whose balance moved runs the balance handlers once, as the watch of one coin
/// does. Returns `false` when the watch has ended.
pub(crate) async fn poll_platform_balances(ctx: &MmArc, platform: &str, generation: u64) -> bool {
    let ordermatch_ctx = match OrdermatchContext::from_ctx(ctx) {
        Ok(ordermatch_ctx) => ordermatch_ctx,
        Err(e) => {
            log::error!("Balance watch of {}: no ordermatch context: {}", platform, e);
            return true;
        },
    };
    let members = ordermatch_ctx
        .maker_orders_ctx
        .lock()
        .platform_watch_members(platform, generation);
    let Some(members) = members else {
        return false;
    };
    // A platform coin that is not active (yet) costs no read; its tokens cannot be active either.
    match lp_coinfind(ctx, platform).await {
        Ok(Some(MmCoinEnum::EthCoin(_))) => (),
        Ok(_) => return true,
        Err(e) => {
            log::warn!("Balance watch of {}: !lp_coinfind: {}", platform, e);
            return true;
        },
    }
    for ticker in members {
        let coin = match lp_coinfind(ctx, &ticker).await {
            Ok(Some(coin)) => coin,
            Ok(None) => continue,
            Err(e) => {
                log::warn!("Balance watch of {}: !lp_coinfind: {}", ticker, e);
                continue;
            },
        };
        let balance = match coin.my_spendable_balance_by_mode(ReadMode::Cached).compat().await {
            Ok(balance) => balance,
            Err(e) => {
                log::warn!("Balance watch of {}: !my_spendable_balance: {}", ticker, e);
                continue;
            },
        };
        let observation = ordermatch_ctx
            .maker_orders_ctx
            .lock()
            .observe_platform_balance(platform, generation, &ticker, &balance);
        if observation == BalanceObservation::Changed {
            match CoinsContext::from_ctx(ctx) {
                Ok(coins_ctx) => coins_ctx.balance_updated(&coin, &balance).await,
                Err(e) => log::error!("Balance watch of {}: no coins context: {}", ticker, e),
            }
        }
    }
    true
}

/// The task of one watch: sleep, poll, repeat, until the watch is stale or the context is gone. `sleep` is the
/// pause between polls; production passes [`Timer::sleep`], tests pass a clock they drive.
pub(crate) async fn run_maker_balance_watch<S, F>(ctx: MmWeak, ticker: String, generation: u64, sleep: S)
where
    S: Fn(f64) -> F,
    F: Future<Output = ()>,
{
    loop {
        sleep(MAKER_BALANCE_WATCH_INTERVAL_SECS).await;
        let ctx = match MmArc::from_weak(&ctx) {
            Some(ctx) => ctx,
            None => return,
        };
        if !poll_maker_balance(&ctx, &ticker, generation).await {
            return;
        }
    }
}

/// One poll: reads the balance of `ticker` and, only if it moved and a maker order with that base coin still
/// exists, runs the balance handlers once (R60.4.5 item 3). A failed read changes nothing (R60.4.6 item 2).
/// Returns `false` when the watch has ended.
pub(crate) async fn poll_maker_balance(ctx: &MmArc, ticker: &str, generation: u64) -> bool {
    let ordermatch_ctx = match OrdermatchContext::from_ctx(ctx) {
        Ok(ordermatch_ctx) => ordermatch_ctx,
        Err(e) => {
            log::error!("Balance watch of {}: no ordermatch context: {}", ticker, e);
            return true;
        },
    };
    if !ordermatch_ctx
        .maker_orders_ctx
        .lock()
        .balance_watch_is_live(ticker, generation)
    {
        ordermatch_ctx
            .maker_orders_ctx
            .lock()
            .balance_watches
            .stop_generation(ticker, generation);
        return false;
    }
    // A coin that is not active (yet), such as the base coin of an order restored at start, costs no read; the
    // watch waits for its activation.
    let coin = match lp_coinfind(ctx, ticker).await {
        Ok(Some(coin)) => coin,
        Ok(None) => return true,
        Err(e) => {
            log::warn!("Balance watch of {}: !lp_coinfind: {}", ticker, e);
            return true;
        },
    };
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: the balance watch reads through the cache.
    let balance = match coin.my_spendable_balance_by_mode(ReadMode::Cached).compat().await {
        Ok(balance) => balance,
        Err(e) => {
            log::warn!("Balance watch of {}: !my_spendable_balance: {}", ticker, e);
            return true;
        },
    };
    let observation = ordermatch_ctx
        .maker_orders_ctx
        .lock()
        .observe_balance(ticker, generation, &balance);
    match observation {
        BalanceObservation::Stale => false,
        BalanceObservation::Unchanged => true,
        BalanceObservation::Changed => {
            match CoinsContext::from_ctx(ctx) {
                Ok(coins_ctx) => coins_ctx.balance_updated(&coin, &balance).await,
                Err(e) => log::error!("Balance watch of {}: no coins context: {}", ticker, e),
            }
            true
        },
    }
}
