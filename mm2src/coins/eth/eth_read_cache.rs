//! The short-lived cache of the balance and allowance reads of the order-time checks (CRD ch.35, status note of
//! 2026-12-27 after T35.69).
//!
//! # Purpose
//!
//! A client repeats the same order-time requests (`my_balance`, `setprice`, `update_maker_order`, `trade_preimage`,
//! `max_maker_vol`, `max_taker_vol`, the balance watch and the order loop). Their balance and allowance reads are
//! answered from this cache for up to `balance_cache_secs` seconds (items 2 to 5). The plain reads of the coin layer
//! never come here: they keep sending their request (item 1).
//!
//! # Crate exports
//!
//! - [`EvmReadCache`] — the node's cache, one map per platform, kept in the `CoinsContext`.
//! - [`balance_cache_secs_from`] — the `balance_cache_secs` of a coin's entries, as the activation validates it.
//! - The cached reads of an [`EthCoin`]: `balance_units_by_mode`, `platform_balance_units_by_mode`,
//!   `allowance_by_mode`, `refreshed_balance` (also public, for `my_balance` with `fresh: true`) and
//!   `drop_cached_reads`.
//!
//! # Invariants
//!
//! - An error is never stored (item 2).
//! - Every drop raises the platform's generation. A read records the generation when it starts and stores its answer
//!   only while the generation is unchanged, so the cache never holds an amount read before the latest drop (item 3).
//! - Reads of one entry that miss at the same time share one request, and every joiner gets its answer or its error
//!   (item 5). A drop ends the sharing: a read after it starts a request of its own.
//! - The lock is never held across an `.await`, and a request is never sent under it.

use super::{error, u256_to_big_decimal, BigDecimal, EthCoin, EthCoinType, Future01CompatExt, MmArc, Web3RpcResult,
            U256};
use super::{BalanceError, CoinBalance, CoinsContext, ReadMode};
use common::now_ms;
use ethereum_types::Address;
use futures::future::{BoxFuture, FutureExt, Shared, WeakShared};
use mm2_err_handle::prelude::*;
use parking_lot::Mutex;
use serde_json::Value as Json;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The coins-file key of the lifetime of an entry (item 3).
pub(crate) const BALANCE_CACHE_KEY: &str = "balance_cache_secs";
/// The lifetime of an entry when no entry of the coin gives one, in seconds (decision D1).
pub(crate) const DEFAULT_BALANCE_CACHE_SECS: u64 = 60;
/// The largest lifetime, in seconds (item 3).
pub(crate) const MAX_BALANCE_CACHE_SECS: u64 = 3600;

/// The `balance_cache_secs` of the first of `entries` that carries the key, else [`DEFAULT_BALANCE_CACHE_SECS`].
/// Pass the coin's own coins-file entry first and, for a token, its platform coin's entry second: a token's own value
/// wins over its platform's (item 3).
///
/// # Errors
///
/// A value that is not an integer from 0 to 3600 is an error naming the key; the coin's activation fails with it.
pub(crate) fn balance_cache_secs_from(entries: &[&Json]) -> Result<u64, String> {
    match entries.iter().find_map(|entry| entry.get(BALANCE_CACHE_KEY)) {
        None => Ok(DEFAULT_BALANCE_CACHE_SECS),
        Some(value) => match value.as_u64() {
            Some(secs) if secs <= MAX_BALANCE_CACHE_SECS => Ok(secs),
            _ => Err(format!(
                "{BALANCE_CACHE_KEY} must be an integer from 0 to {MAX_BALANCE_CACHE_SECS}, got {value}"
            )),
        },
    }
}

/// The key of an entry within its platform's map (item 2).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ReadKey {
    /// The balance of `owner` in the platform coin (`token` is `None`) or in the token whose contract is `token`.
    Balance { owner: Address, token: Option<Address> },
    /// The allowance that `owner` gave `spender` in the token whose contract is `token`.
    Allowance {
        owner: Address,
        token: Address,
        spender: Address,
    },
}

impl ReadKey {
    /// The token contract the entry belongs to; `None` for the platform coin's balance.
    fn token(&self) -> Option<Address> {
        match self {
            ReadKey::Balance { token, .. } => *token,
            ReadKey::Allowance { token, .. } => Some(*token),
        }
    }
}

/// One request shared by the reads that joined it.
type FlightFuture<E> = BoxFuture<'static, Result<U256, E>>;

/// A stored answer: the amount and the time it was read, in milliseconds of the cache's clock.
#[derive(Clone, Copy, Debug)]
struct Entry {
    amount: U256,
    read_ms: u64,
}

/// The entries of one platform, the requests in flight, and the generation.
#[derive(Default)]
struct PlatformReads {
    /// Raised by every drop (item 3).
    generation: u64,
    entries: HashMap<ReadKey, Entry>,
    /// The request in flight for an entry: its number and a weak handle of the shared request, as a
    /// `WeakShared<FlightFuture<E>>` of the error type of the entry's kind.
    flights: HashMap<ReadKey, (u64, Box<dyn Any + Send + Sync>)>,
}

/// The cache of the node: one map per platform, keyed by the platform's ticker, shared by the platform coin and its
/// tokens (item 2). It lives in the `CoinsContext` and holds nothing but memory.
pub(crate) struct EvmReadCache {
    /// The time in milliseconds; a test puts its own clock here.
    clock: parking_lot::RwLock<Arc<dyn Fn() -> u64 + Send + Sync>>,
    next_flight: AtomicU64,
    platforms: Mutex<HashMap<String, PlatformReads>>,
}

impl Default for EvmReadCache {
    fn default() -> Self {
        EvmReadCache {
            clock: parking_lot::RwLock::new(Arc::new(now_ms)),
            next_flight: AtomicU64::new(0),
            platforms: Mutex::new(HashMap::new()),
        }
    }
}

impl EvmReadCache {
    /// Puts the cache on the given clock, in milliseconds. A clock that steps back makes an entry older than any
    /// lifetime.
    #[cfg(test)]
    pub(crate) fn use_test_clock(&self, clock: impl Fn() -> u64 + Send + Sync + 'static) {
        *self.clock.write() = Arc::new(clock);
    }

    fn now(&self) -> u64 { (self.clock.read())() }

    /// A cached read (items 2, 3 and 5): the entry `key` of `platform` if it is younger than `lifetime_secs`, else the
    /// answer of `fetch`, shared with the reads of the entry that miss meanwhile. An answer is stored when the
    /// platform's generation did not change since the request started; an error is returned and never stored. With
    /// `lifetime_secs` 0 the cache is off for the asking coin: `fetch` is sent, and nothing is read or stored.
    pub(crate) async fn read<E, F>(
        self: &Arc<Self>,
        platform: &str,
        key: ReadKey,
        lifetime_secs: u64,
        fetch: F,
    ) -> Result<U256, E>
    where
        E: Clone + Send + Sync + 'static,
        F: Future<Output = Result<U256, E>> + Send + 'static,
    {
        if lifetime_secs == 0 {
            return fetch.await;
        }
        let flight = {
            let mut platforms = self.platforms.lock();
            let reads = platforms.entry(platform.to_owned()).or_default();
            let now = self.now();
            if let Some(entry) = reads.entries.get(&key) {
                let young = now
                    .checked_sub(entry.read_ms)
                    .is_some_and(|age| age < lifetime_secs.saturating_mul(1000));
                if young {
                    return Ok(entry.amount);
                }
            }
            let joined = reads
                .flights
                .get(&key)
                .and_then(|(_, weak)| weak.downcast_ref::<WeakShared<FlightFuture<E>>>())
                .and_then(WeakShared::upgrade);
            match joined {
                Some(flight) => flight,
                None => self.start_flight(reads, platform, key, fetch),
            }
        };
        flight.await
    }

    /// A read that sends its request whatever the cache holds and stores its answer as a new entry (item 6,
    /// `my_balance` with `fresh: true`), under the same generation rule as [`Self::read`]. With `lifetime_secs` 0
    /// nothing is stored.
    pub(crate) async fn refresh<E, F>(
        &self,
        platform: &str,
        key: ReadKey,
        lifetime_secs: u64,
        fetch: F,
    ) -> Result<U256, E>
    where
        F: Future<Output = Result<U256, E>>,
    {
        let generation = self.platforms.lock().entry(platform.to_owned()).or_default().generation;
        let outcome = fetch.await;
        if let (Ok(amount), true) = (&outcome, lifetime_secs > 0) {
            self.store(platform, key, generation, *amount);
        }
        outcome
    }

    /// Starts the shared request of `key` and records it in `reads`. Called with the lock held; nothing is sent yet.
    fn start_flight<E, F>(
        self: &Arc<Self>,
        reads: &mut PlatformReads,
        platform: &str,
        key: ReadKey,
        fetch: F,
    ) -> Shared<FlightFuture<E>>
    where
        E: Clone + Send + Sync + 'static,
        F: Future<Output = Result<U256, E>> + Send + 'static,
    {
        let id = self.next_flight.fetch_add(1, Ordering::Relaxed);
        let generation = reads.generation;
        let slot = FlightSlot {
            cache: self.clone(),
            platform: platform.to_owned(),
            key,
            id,
        };
        let future: FlightFuture<E> = async move {
            // Taken out of the map when the request ends, or when no read waits for it any longer.
            let slot = slot;
            let outcome = fetch.await;
            if let Ok(amount) = &outcome {
                slot.cache.store(&slot.platform, key, generation, *amount);
            }
            outcome
        }
        .boxed();
        let flight = future.shared();
        if let Some(weak) = flight.downgrade() {
            reads.flights.insert(key, (id, Box::new(weak)));
        }
        flight
    }

    /// Stores `amount` as the entry `key` of `platform`, unless a drop raised the generation since `generation`.
    fn store(&self, platform: &str, key: ReadKey, generation: u64, amount: U256) {
        let now = self.now();
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        if reads.generation == generation {
            reads.entries.insert(key, Entry { amount, read_ms: now });
        }
    }

    /// Drops every entry of `platform`, all addresses and assets, and raises its generation (item 3): every broadcast
    /// of the platform and its tokens, and the platform's disable.
    pub(crate) fn drop_platform(&self, platform: &str) {
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        reads.generation += 1;
        reads.entries.clear();
        reads.flights.clear();
    }

    /// Drops the entries of the token whose contract is `token` on `platform`, and raises the platform's generation
    /// (item 3): the token's disable.
    pub(crate) fn drop_token(&self, platform: &str, token: Address) {
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        reads.generation += 1;
        reads.entries.retain(|key, _| key.token() != Some(token));
        reads.flights.retain(|key, _| key.token() != Some(token));
    }

    /// The stored amount of the entry `key` of `platform`, whatever its age. Meant for tests.
    #[cfg(test)]
    pub(crate) fn stored(&self, platform: &str, key: &ReadKey) -> Option<U256> {
        self.platforms
            .lock()
            .get(platform)
            .and_then(|reads| reads.entries.get(key))
            .map(|entry| entry.amount)
    }
}

impl EthCoin {
    /// The node's cache and the lifetime of this coin's entries, in seconds (item 3): the coin's own
    /// `balance_cache_secs`, else its platform's, else 60. `None` for the TRON family, which keeps no cached read, and
    /// when the node's context is gone.
    fn read_cache(&self) -> Option<(Arc<EvmReadCache>, u64)> {
        if self.is_tron_family() {
            return None;
        }
        let ctx = MmArc::from_weak(&self.ctx)?;
        let cache = CoinsContext::from_ctx(&ctx).ok()?.evm_read_cache.clone();
        let own = crate::coin_conf(&ctx, &self.ticker);
        let platform = crate::coin_conf(&ctx, &self.gas_price_chain());
        // The activation refused an invalid value, so this is not reached with one; if it ever is, the coin reads
        // without the cache.
        let secs = balance_cache_secs_from(&[&own, &platform]).unwrap_or_else(|e| {
            error!("{}: no balance cache lifetime, reading afresh: {e}", self.ticker);
            0
        });
        Some((cache, secs))
    }

    /// The key of the coin's own balance: the platform coin's, or the token's.
    fn own_balance_key(&self) -> ReadKey {
        let token = match &self.coin_type {
            EthCoinType::Erc20 { token_addr, .. } => Some(*token_addr),
            EthCoinType::Eth | EthCoinType::Tron | EthCoinType::Trc20 { .. } => None,
        };
        ReadKey::Balance {
            owner: self.my_address,
            token,
        }
    }

    /// The coin's balance in its smallest units, read in `mode` (items 1 and 4). A fresh read is the plain read.
    pub(crate) async fn balance_units_by_mode(&self, mode: ReadMode) -> Result<U256, MmError<BalanceError>> {
        let fetch = EthCoin::my_balance(self).compat();
        match (mode, self.read_cache()) {
            (ReadMode::Cached, Some((cache, secs))) => {
                cache
                    .read(&self.gas_price_chain(), self.own_balance_key(), secs, fetch)
                    .await
            },
            _ => fetch.await,
        }
    }

    /// The platform coin's balance in wei for the fee of a token (or of the platform coin itself), read in `mode`. A
    /// cached read uses the platform coin's own balance entry, so a platform and its tokens read it once (item 4).
    pub(crate) async fn platform_balance_units_by_mode(&self, mode: ReadMode) -> Result<U256, MmError<BalanceError>> {
        let fetch = self.eth_balance().compat();
        match (mode, self.read_cache()) {
            (ReadMode::Cached, Some((cache, secs))) => {
                let key = ReadKey::Balance {
                    owner: self.my_address,
                    token: None,
                };
                cache.read(&self.gas_price_chain(), key, secs, fetch).await
            },
            _ => fetch.await,
        }
    }

    /// The token's allowance for `spender`, read in `mode` (items 1, 4 and 6). A fresh read is the plain
    /// [`EthCoin::allowance`] and stores nothing.
    pub(crate) async fn allowance_by_mode(&self, spender: Address, mode: ReadMode) -> Web3RpcResult<U256> {
        let fetch = self.allowance(spender).compat();
        let token = match &self.coin_type {
            EthCoinType::Erc20 { token_addr, .. } => *token_addr,
            // The plain read answers what it answers for a coin that has no allowance.
            EthCoinType::Eth | EthCoinType::Tron | EthCoinType::Trc20 { .. } => return fetch.await,
        };
        match (mode, self.read_cache()) {
            (ReadMode::Cached, Some((cache, secs))) => {
                let key = ReadKey::Allowance {
                    owner: self.my_address,
                    token,
                    spender,
                };
                cache.read(&self.gas_price_chain(), key, secs, fetch).await
            },
            _ => fetch.await,
        }
    }

    /// The balance that `my_balance` with `fresh: true` answers (item 6): read with a request whatever the cache holds,
    /// and stored as the coin's new entry.
    pub async fn refreshed_balance(&self) -> Result<CoinBalance, MmError<BalanceError>> {
        let fetch = EthCoin::my_balance(self).compat();
        let units = match self.read_cache() {
            Some((cache, secs)) => {
                cache
                    .refresh(&self.gas_price_chain(), self.own_balance_key(), secs, fetch)
                    .await?
            },
            None => fetch.await?,
        };
        let spendable = u256_to_big_decimal(units, self.decimals).mm_err(BalanceError::from)?;
        Ok(CoinBalance {
            spendable,
            unspendable: BigDecimal::from(0),
        })
    }

    /// Drops every cached read of the coin's platform (item 3). Called after every broadcast attempt of the platform
    /// and its tokens, whatever its outcome.
    pub(crate) fn drop_cached_reads(&self) {
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return;
        };
        match CoinsContext::from_ctx(&ctx) {
            Ok(coins_ctx) => coins_ctx.evm_read_cache.drop_platform(&self.gas_price_chain()),
            Err(e) => error!("{}: the cached reads could not be dropped: {e}", self.ticker),
        }
    }
}

/// The record of a request in flight; dropped with the request, it takes the record out of the map unless a later
/// request of the entry replaced it.
struct FlightSlot {
    cache: Arc<EvmReadCache>,
    platform: String,
    key: ReadKey,
    id: u64,
}

impl Drop for FlightSlot {
    fn drop(&mut self) {
        let mut platforms = self.cache.platforms.lock();
        if let Some(reads) = platforms.get_mut(&self.platform) {
            if reads.flights.get(&self.key).is_some_and(|(id, _)| *id == self.id) {
                reads.flights.remove(&self.key);
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use common::block_on;
    use futures::channel::oneshot;
    use futures::future::join_all;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    const PLATFORM: &str = "ETH";

    fn key(owner: u64) -> ReadKey {
        ReadKey::Balance {
            owner: Address::from_low_u64_be(owner),
            token: None,
        }
    }

    fn on_clock() -> (Arc<EvmReadCache>, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(1_000_000));
        let clock = now.clone();
        let cache = Arc::new(EvmReadCache::default());
        cache.use_test_clock(move || clock.load(Ordering::SeqCst));
        (cache, now)
    }

    fn counted(sent: &Arc<AtomicUsize>, amount: u64) -> impl Future<Output = Result<U256, String>> + Send + 'static {
        let sent = sent.clone();
        async move {
            sent.fetch_add(1, Ordering::SeqCst);
            Ok(U256::from(amount))
        }
    }

    #[test]
    fn the_key_is_read_from_the_token_entry_first() {
        assert_eq!(balance_cache_secs_from(&[&Json::Null, &Json::Null]), Ok(60));
        let token = json!({ "balance_cache_secs": 5 });
        let platform = json!({ "balance_cache_secs": 7 });
        assert_eq!(balance_cache_secs_from(&[&token, &platform]), Ok(5));
        assert_eq!(balance_cache_secs_from(&[&Json::Null, &platform]), Ok(7));
        assert_eq!(balance_cache_secs_from(&[&json!({ "balance_cache_secs": 0 })]), Ok(0));
        assert_eq!(
            balance_cache_secs_from(&[&json!({ "balance_cache_secs": 3600 })]),
            Ok(3600)
        );
        for bad in [json!(3601), json!(-1), json!("5"), json!(1.5), Json::Null] {
            let error = balance_cache_secs_from(&[&json!({ "balance_cache_secs": bad })]).unwrap_err();
            assert!(error.contains("balance_cache_secs"), "{error}");
        }
    }

    #[test]
    fn an_entry_lives_for_its_lifetime() {
        let (cache, now) = on_clock();
        let sent = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            block_on(cache.read(PLATFORM, key(1), 10, counted(&sent, 5))),
            Ok(U256::from(5))
        );
        assert_eq!(
            block_on(cache.read(PLATFORM, key(1), 10, counted(&sent, 6))),
            Ok(U256::from(5))
        );
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        now.fetch_add(10_000, Ordering::SeqCst);
        assert_eq!(
            block_on(cache.read(PLATFORM, key(1), 10, counted(&sent, 6))),
            Ok(U256::from(6))
        );
        assert_eq!(sent.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_read_started_before_a_drop_does_not_store() {
        let (cache, _) = on_clock();
        let (answer, answered) = oneshot::channel::<u64>();
        let fetch = async move { Ok::<_, String>(U256::from(answered.await.unwrap())) };
        let mut read = Box::pin(cache.read(PLATFORM, key(1), 10, fetch));
        block_on(async { assert!(futures::poll!(read.as_mut()).is_pending()) });
        cache.drop_platform(PLATFORM);
        answer.send(9).unwrap();
        assert_eq!(block_on(read), Ok(U256::from(9)));
        assert_eq!(cache.stored(PLATFORM, &key(1)), None);
    }

    /// Reads whose request is answered only when the test opens `gate`, counted in `sent`.
    fn gated(
        sent: &Arc<AtomicUsize>,
        gate: &Shared<oneshot::Receiver<Result<u64, String>>>,
    ) -> impl Future<Output = Result<U256, String>> + Send + 'static {
        let (sent, gate) = (sent.clone(), gate.clone());
        async move {
            sent.fetch_add(1, Ordering::SeqCst);
            gate.await.unwrap().map(U256::from)
        }
    }

    #[test]
    fn concurrent_misses_share_one_request() {
        for answer in [Ok(3), Err("down".to_owned())] {
            let (cache, _) = on_clock();
            let sent = Arc::new(AtomicUsize::new(0));
            let (open, gate) = oneshot::channel();
            let gate = gate.shared();
            let mut reads: Vec<_> = (0..10)
                .map(|_| Box::pin(cache.read(PLATFORM, key(1), 10, gated(&sent, &gate))))
                .collect();
            block_on(async {
                for read in reads.iter_mut() {
                    assert!(futures::poll!(read.as_mut()).is_pending());
                }
            });
            open.send(answer.clone()).unwrap();
            let answers = block_on(join_all(reads));
            assert!(
                answers.iter().all(|got| *got == answer.clone().map(U256::from)),
                "{answers:?}"
            );
            assert_eq!(sent.load(Ordering::SeqCst), 1);
            assert_eq!(cache.stored(PLATFORM, &key(1)), answer.ok().map(U256::from));
        }
    }

    #[test]
    fn a_token_drop_keeps_the_platform_balance() {
        let (cache, _) = on_clock();
        let token = Address::from_low_u64_be(77);
        let token_key = ReadKey::Balance {
            owner: Address::from_low_u64_be(1),
            token: Some(token),
        };
        let sent = Arc::new(AtomicUsize::new(0));
        block_on(cache.read(PLATFORM, key(1), 10, counted(&sent, 1))).unwrap();
        block_on(cache.read(PLATFORM, token_key, 10, counted(&sent, 2))).unwrap();
        cache.drop_token(PLATFORM, token);
        assert_eq!(cache.stored(PLATFORM, &key(1)), Some(U256::from(1)));
        assert_eq!(cache.stored(PLATFORM, &token_key), None);
    }
}
