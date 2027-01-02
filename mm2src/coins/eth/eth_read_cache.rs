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
//! - [`ReadCacheTimes`] — the lifetime of a coin's entries and its settle time after a broadcast, read once at the
//!   activation, which validates `balance_cache_secs` with them.
//! - [`balance_cache_secs_from`] — the `balance_cache_secs` of a coin's entries.
//! - [`node_balance_cache_settings`] — the node-wide lifetimes, checked at the start, and [`balance_lifetime_secs`],
//!   the lifetime of a coin in seconds or blocks (CRD ch.35, status note of 2027-01-01 after T35.78, item 8).
//! - `EvmReadCache::balance_wakes` — the wakes of a platform's maker balance watch after a changed fresh read (item 9).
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
//! - For the settle time after a broadcast drop, a read sends its own request, joins and starts no shared request,
//!   and stores nothing, also when its answer comes after the settle time (item 3). A drop by a disable, a
//!   registration or `make_passive` starts no settle time.
//! - A coin never uses an entry read within its own settle time after the latest broadcast drop, also when a coin
//!   with a shorter settle time (a shorter lifetime) stored it (item 3).
//! - The lock is never held across an `.await`, and a request is never sent under it.

use super::eth_multicall::{read_group, CodeCheck, GroupPlan};
use super::{error, u256_to_big_decimal, BigDecimal, Bytes, EthCoin, EthCoinType, Future01CompatExt, MmArc,
            Web3RpcResult, U256};
use super::{BalanceError, CoinBalance, CoinsContext, ReadMode};
use common::now_ms;
use ethereum_types::Address;
use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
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
/// The shortest settle time after a broadcast, in milliseconds (item 3).
const MIN_SETTLE_MS: u64 = 15_000;
/// The settle time is this many times the platform's `avg_blocktime` (item 3).
const SETTLE_BLOCKS: f64 = 3.0;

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

/// The settle time after a broadcast, in milliseconds (item 3): three times the `avg_blocktime` of `platform_entry`,
/// the platform coin's coins-file entry, at least 15 seconds and at most `lifetime_secs`. An `avg_blocktime` that is
/// absent or not a positive number gives 15 seconds; the key has other uses, so it fails no activation here.
pub(crate) fn settle_ms_from(platform_entry: &Json, lifetime_secs: u64) -> u64 {
    let from_blocks = platform_entry
        .get("avg_blocktime")
        .and_then(Json::as_f64)
        .filter(|secs| secs.is_finite() && *secs > 0.)
        // A float-to-integer cast saturates, so a huge value gives the largest settle time, which the lifetime bounds.
        .map_or(0, |secs| (secs * SETTLE_BLOCKS * 1000.) as u64);
    from_blocks.max(MIN_SETTLE_MS).min(lifetime_secs.saturating_mul(1000))
}

/// The coins-file key of the lifetime of an entry in blocks (CRD ch.35, status note of 2027-01-01 after T35.78, item
/// 8); a token's own value wins over its platform's.
pub(crate) const BALANCE_CACHE_BLOCKS_KEY: &str = "balance_cache_blocks";
/// The `MM2.json` key of the lifetime in seconds of every EVM coin whose entries give no `balance_cache_secs` (item 8).
pub const NODE_BALANCE_CACHE_SECS_KEY: &str = "evm_balance_cache_secs";
/// The `MM2.json` key of the lifetime in blocks of every EVM coin whose entries give no `balance_cache_blocks` (item 8).
pub const NODE_BALANCE_CACHE_BLOCKS_KEY: &str = "evm_balance_cache_blocks";
/// The shortest lifetime that a number of blocks gives, in seconds (item 8).
pub(crate) const MIN_BLOCKS_LIFETIME_SECS: u64 = 60;
/// The longest lifetime that a number of blocks gives, in seconds (item 8).
pub(crate) const MAX_BLOCKS_LIFETIME_SECS: u64 = 900;

/// A lifetime in seconds under `key`: an integer from 0 to 3600. The error names the key and not the value.
fn secs_value(key: &str, value: &Json) -> Result<u64, String> {
    match value.as_u64() {
        Some(secs) if secs <= MAX_BALANCE_CACHE_SECS => Ok(secs),
        _ => Err(format!(
            "{key} must be an integer from 0 to {MAX_BALANCE_CACHE_SECS}, a number of seconds"
        )),
    }
}

/// A lifetime in blocks under `key`: a positive integer. The error names the key and not the value.
fn blocks_value(key: &str, value: &Json) -> Result<u64, String> {
    match value.as_u64() {
        Some(blocks) if blocks > 0 => Ok(blocks),
        _ => Err(format!("{key} must be a positive integer number of blocks")),
    }
}

/// The node-wide lifetimes of `MM2.json` (CRD ch.35, status note of 2027-01-01 after T35.78, item 8):
/// `evm_balance_cache_secs` and `evm_balance_cache_blocks`, each `None` when not set. Checked when the node starts.
///
/// # Errors
///
/// A value of the wrong form, naming its key; the node does not start.
pub fn node_balance_cache_settings(conf: &Json) -> Result<(Option<u64>, Option<u64>), String> {
    let secs = conf
        .get(NODE_BALANCE_CACHE_SECS_KEY)
        .map(|value| secs_value(NODE_BALANCE_CACHE_SECS_KEY, value))
        .transpose()?;
    let blocks = conf
        .get(NODE_BALANCE_CACHE_BLOCKS_KEY)
        .map(|value| blocks_value(NODE_BALANCE_CACHE_BLOCKS_KEY, value))
        .transpose()?;
    Ok((secs, blocks))
}

/// The seconds of `blocks` blocks of the platform whose coins-file entry is `platform_entry`: `blocks` times its
/// `avg_blocktime`, at least [`MIN_BLOCKS_LIFETIME_SECS`] and at most [`MAX_BLOCKS_LIFETIME_SECS`]. An `avg_blocktime`
/// that is absent or not a positive number gives the floor (item 8).
pub(crate) fn blocks_lifetime_secs(platform_entry: &Json, blocks: u64) -> u64 {
    platform_entry
        .get("avg_blocktime")
        .and_then(Json::as_f64)
        .filter(|secs| secs.is_finite() && *secs > 0.)
        // A float-to-integer cast saturates, so a huge product gives the ceiling.
        .map_or(MIN_BLOCKS_LIFETIME_SECS, |secs| (secs * blocks as f64) as u64)
        .clamp(MIN_BLOCKS_LIFETIME_SECS, MAX_BLOCKS_LIFETIME_SECS)
}

/// The lifetime of a coin's balance and allowance entries (CRD ch.35, status note of 2027-01-01 after T35.78, item 8;
/// maintainer decision of 2027-01-01). `entries` are the coin's own coins-file entry and, for a token, its platform
/// coin's; `platform_entry` is the platform coin's entry, whose `avg_blocktime` counts the blocks; `node_conf` is the
/// node's configuration.
///
/// For each of `balance_cache_secs` and `balance_cache_blocks` the first of `entries` that carries it gives the value,
/// else the node's `evm_balance_cache_secs` or `evm_balance_cache_blocks`. When both resolve to a value, the shorter
/// lifetime wins; when one does, it is the lifetime; when none does, [`DEFAULT_BALANCE_CACHE_SECS`]. 0 seconds is no
/// cache.
///
/// # Errors
///
/// A value of the wrong form, naming its key.
pub(crate) fn balance_lifetime_secs(entries: &[&Json], platform_entry: &Json, node_conf: &Json) -> Result<u64, String> {
    let (node_secs, node_blocks) = node_balance_cache_settings(node_conf)?;
    let secs = match entries.iter().any(|entry| entry.get(BALANCE_CACHE_KEY).is_some()) {
        true => Some(balance_cache_secs_from(entries)?),
        false => node_secs,
    };
    let blocks = match entries.iter().find_map(|entry| entry.get(BALANCE_CACHE_BLOCKS_KEY)) {
        Some(value) => Some(blocks_value(BALANCE_CACHE_BLOCKS_KEY, value)?),
        None => node_blocks,
    };
    let from_blocks = blocks.map(|blocks| blocks_lifetime_secs(platform_entry, blocks));
    Ok(match (secs, from_blocks) {
        (Some(secs), Some(from_blocks)) => secs.min(from_blocks),
        (Some(secs), None) => secs,
        (None, Some(from_blocks)) => from_blocks,
        (None, None) => DEFAULT_BALANCE_CACHE_SECS,
    })
}

/// The lifetime of a coin's entries and its settle time after a broadcast (item 3), read once at the activation of
/// the coin and kept on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReadCacheTimes {
    /// The lifetime of an entry the coin reads, in seconds; 0 switches the cache off for the coin.
    pub(crate) lifetime_secs: u64,
    /// The settle time after a broadcast drop for the reads of the coin, in milliseconds; at most the lifetime.
    pub(crate) settle_ms: u64,
}

impl ReadCacheTimes {
    /// The times of a coin from its own coins-file entry `own` and, for a token, its platform coin's entry
    /// `platform`, on a node without lifetime keys: [`Self::from_confs_on_node`] with an empty node configuration.
    ///
    /// # Errors
    ///
    /// As [`Self::from_confs_on_node`].
    #[cfg(test)]
    pub(crate) fn from_confs(own: &Json, platform: Option<&Json>) -> Result<Self, String> {
        Self::from_confs_on_node(own, platform, &Json::Null)
    }

    /// The times of a coin from its own coins-file entry `own` and, for a token, its platform coin's entry
    /// `platform`, on a node whose configuration is `node_conf`. The lifetime is [`balance_lifetime_secs`] over the
    /// coin's entries and `node_conf` (CRD ch.35, status note of 2027-01-01 after T35.78, item 8): with no key set
    /// anywhere, the coin's own `balance_cache_secs`, else the platform's, else 60. The settle time follows the
    /// platform coin's `avg_blocktime` (`own` for a platform coin) and is capped at the lifetime.
    ///
    /// # Errors
    ///
    /// A value of the wrong form of one of the lifetime keys, naming the key.
    pub(crate) fn from_confs_on_node(own: &Json, platform: Option<&Json>, node_conf: &Json) -> Result<Self, String> {
        let platform_entry = platform.unwrap_or(own);
        let lifetime_secs = balance_lifetime_secs(&[own, platform.unwrap_or(&Json::Null)], platform_entry, node_conf)?;
        Ok(ReadCacheTimes {
            lifetime_secs,
            settle_ms: settle_ms_from(platform_entry, lifetime_secs),
        })
    }

    /// The times of the order-time gas estimates of the coin (CRD ch.57, status note of 2027-01-01 after R57.5.3b;
    /// maintainer decision of 2027-01-01): the lifetime [`ORDER_TIME_ESTIMATE_SECS`] in place of the balance lifetime,
    /// with the coin's settle time after a broadcast.
    pub(crate) fn for_order_time_estimates(self) -> Self {
        ReadCacheTimes {
            lifetime_secs: ORDER_TIME_ESTIMATE_SECS,
            settle_ms: self.settle_ms,
        }
    }
}

/// The lifetime of an order-time gas estimate in the cache, in seconds (CRD ch.57, status note of 2027-01-01 after
/// R57.5.3b): the `approve` of an order-time sender fee and the taker-fee send of an order-time quote. Such an estimate
/// follows the contract's code and the token's state rather than the balance, and an own broadcast still drops it.
pub(crate) const ORDER_TIME_ESTIMATE_SECS: u64 = 600;

impl Default for ReadCacheTimes {
    /// The times of a coin with no coins-file entry: a lifetime of 60 seconds and a settle time of 15 seconds.
    fn default() -> Self {
        ReadCacheTimes {
            lifetime_secs: DEFAULT_BALANCE_CACHE_SECS,
            settle_ms: MIN_SETTLE_MS,
        }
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
    /// The raw gas estimate of an ERC-20 `approve` that `owner` sends to the token whose contract is `token`, for
    /// `spender` (CRD ch.57, status note of 2026-12-31 after R57.5.3b): the approve part of an order-time sender fee.
    ApproveEstimate {
        owner: Address,
        token: Address,
        spender: Address,
    },
    /// The raw gas estimate of the transfer that `owner` sends to `to`: of the token whose contract is `token`, or of
    /// the platform coin when `token` is `None` (CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6): the
    /// order-time fee of the taker-fee send.
    SendEstimate {
        owner: Address,
        token: Option<Address>,
        to: Address,
    },
}

impl ReadKey {
    /// The token contract the entry belongs to; `None` for the platform coin's balance.
    fn token(&self) -> Option<Address> {
        match self {
            ReadKey::Balance { token, .. } => *token,
            ReadKey::Allowance { token, .. } | ReadKey::ApproveEstimate { token, .. } => Some(*token),
            ReadKey::SendEstimate { token, .. } => *token,
        }
    }
}

/// One request shared by the reads that joined it.
type FlightFuture<E> = BoxFuture<'static, Result<U256, E>>;

/// The answers of one grouped read, by entry (CRD ch.35, status note of 2027-01-01 after T35.78, item 4); `None` when
/// the group as a whole failed.
pub(crate) type GroupAnswer = Option<Arc<HashMap<ReadKey, U256>>>;

/// One grouped read shared by the reads that joined it.
type GroupFuture = BoxFuture<'static, GroupAnswer>;

/// A stored answer: the amount and the time it was read, in milliseconds of the cache's clock.
#[derive(Clone, Copy, Debug)]
struct Entry {
    amount: U256,
    read_ms: u64,
}

/// What a platform's session knows of its grouped reads (CRD ch.35, status note of 2027-01-01 after T35.78, items 1
/// and 2). A broadcast drop keeps it; the platform's disable and registration end it.
#[derive(Default)]
struct PlatformSession {
    /// The Multicall3 address of the platform's coins-file entry, once read.
    multicall3: Option<Option<Address>>,
    code: CodeCheck,
    /// When a grouped read as a whole failed last, in milliseconds of the cache's clock: for one lifetime after it the
    /// entries are read one by one (item 5), so that a node that fails the group is not asked for it by every read.
    group_failed_ms: Option<u64>,
    /// The entries whose inner call failed in the last grouped read that answered, with the time of that read: for one
    /// lifetime after it such an entry is read alone and starts no grouped read of its own (item 5).
    inner_failed: HashMap<ReadKey, u64>,
}

/// The entries of one platform, the requests in flight, and the generation.
#[derive(Default)]
struct PlatformReads {
    /// Raised by every drop (item 3).
    generation: u64,
    /// The time of the latest broadcast drop, in milliseconds of the cache's clock; the settle time runs from it.
    broadcast_ms: Option<u64>,
    entries: HashMap<ReadKey, Entry>,
    /// The request in flight for an entry: its number and a weak handle of the shared request, as a
    /// `WeakShared<FlightFuture<E>>` of the error type of the entry's kind.
    flights: HashMap<ReadKey, (u64, Box<dyn Any + Send + Sync>)>,
    /// The grouped read in flight: its number, the entries it answers and a weak handle of it. One at a time per
    /// platform (CRD ch.35, status note of 2027-01-01 after T35.78, item 4).
    group: Option<(u64, Vec<ReadKey>, WeakShared<GroupFuture>)>,
    session: PlatformSession,
}

impl PlatformReads {
    /// Drops every entry and every request in flight, and raises the generation (item 3).
    fn drop_all(&mut self) {
        self.generation += 1;
        self.entries.clear();
        self.flights.clear();
        self.group = None;
    }

    /// The amount of `key` when its entry is young for the lifetime of `times`, was read after the settle time of
    /// `times` after the latest broadcast drop.
    fn usable(&self, key: &ReadKey, now: u64, times: ReadCacheTimes) -> Option<U256> {
        let broadcast_ms = self.broadcast_ms;
        self.entries.get(key).and_then(|entry| {
            let young = now
                .checked_sub(entry.read_ms)
                .is_some_and(|age| age < times.lifetime_secs.saturating_mul(1000));
            // An entry that a coin with a shorter settle time stored within this coin's settle time after the
            // latest broadcast drop is a miss for this coin (item 3).
            let settled = broadcast_ms.is_none_or(|at| entry.read_ms >= at.saturating_add(times.settle_ms));
            (young && settled).then_some(entry.amount)
        })
    }

    /// Whether `now` is within the settle time `settle_ms` after the latest broadcast drop (item 3).
    fn settling(&self, now: u64, settle_ms: u64) -> bool {
        self.broadcast_ms.is_some_and(|at| now.saturating_sub(at) < settle_ms)
    }
}

/// What a cached read found under the lock.
enum Lookup<E, F> {
    /// A young entry.
    Stored(U256),
    /// The shared request of the entry, joined or started.
    Flight(Shared<FlightFuture<E>>),
    /// Within the settle time: `fetch` is sent on its own, and its answer is not stored.
    Alone(F),
}

/// The cache of the node: one map per platform, keyed by the platform's ticker, shared by the platform coin and its
/// tokens (item 2). It lives in the `CoinsContext` and holds nothing but memory.
pub(crate) struct EvmReadCache {
    /// The time in milliseconds; a test puts its own clock here.
    clock: parking_lot::RwLock<Arc<dyn Fn() -> u64 + Send + Sync>>,
    next_flight: AtomicU64,
    platforms: Mutex<HashMap<String, PlatformReads>>,
    /// The wake of the maker balance watch of each platform (CRD ch.35, status note of 2027-01-01 after T35.78, item
    /// 9). No drop touches it.
    wakes: Mutex<HashMap<String, BalanceWake>>,
}

/// The shortest time between two wakes of the balance watch of one platform, in milliseconds (item 9).
pub(crate) const MIN_WAKE_GAP_MS: u64 = 5_000;

/// The wake of the balance watch of one platform: the channel of the running watch and the time of the last wake.
#[derive(Default)]
struct BalanceWake {
    watch: Option<UnboundedSender<()>>,
    last_ms: Option<u64>,
}

impl Default for EvmReadCache {
    fn default() -> Self {
        EvmReadCache {
            clock: parking_lot::RwLock::new(Arc::new(now_ms)),
            next_flight: AtomicU64::new(0),
            platforms: Mutex::new(HashMap::new()),
            wakes: Mutex::new(HashMap::new()),
        }
    }
}

impl EvmReadCache {
    /// Puts the cache on the given clock, in milliseconds. A clock that steps back makes an entry older than any
    /// lifetime.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn use_test_clock(&self, clock: impl Fn() -> u64 + Send + Sync + 'static) {
        *self.clock.write() = Arc::new(clock);
    }

    fn now(&self) -> u64 { (self.clock.read())() }

    /// A cached read (items 2, 3 and 5): the entry `key` of `platform` if it is younger than the lifetime of `times`,
    /// else the answer of `fetch`, shared with the reads of the entry that miss meanwhile. An answer is stored when the
    /// platform's generation did not change since the request started; an error is returned and never stored. With a
    /// lifetime of 0 the cache is off for the asking coin: `fetch` is sent, and nothing is read or stored. A read that
    /// starts within the settle time of `times` after a broadcast drop sends `fetch` on its own and stores nothing. An
    /// entry read within the settle time of `times` after the latest broadcast drop, which a coin with a shorter one
    /// stored, is not used.
    pub(crate) async fn read<E, F>(
        self: &Arc<Self>,
        platform: &str,
        key: ReadKey,
        times: ReadCacheTimes,
        fetch: F,
    ) -> Result<U256, E>
    where
        E: Clone + Send + Sync + 'static,
        F: Future<Output = Result<U256, E>> + Send + 'static,
    {
        if times.lifetime_secs == 0 {
            return fetch.await;
        }
        let lookup = {
            let mut platforms = self.platforms.lock();
            let reads = platforms.entry(platform.to_owned()).or_default();
            let now = self.now();
            if reads.settling(now, times.settle_ms) {
                Lookup::Alone(fetch)
            } else if let Some(amount) = reads.usable(&key, now, times) {
                Lookup::Stored(amount)
            } else {
                let joined = reads
                    .flights
                    .get(&key)
                    .and_then(|(_, weak)| weak.downcast_ref::<WeakShared<FlightFuture<E>>>())
                    .and_then(WeakShared::upgrade);
                Lookup::Flight(match joined {
                    Some(flight) => flight,
                    None => self.start_flight(reads, platform, key, fetch),
                })
            }
        };
        match lookup {
            Lookup::Stored(amount) => Ok(amount),
            Lookup::Flight(flight) => flight.await,
            Lookup::Alone(fetch) => fetch.await,
        }
    }

    /// The amount of the entry `key` of `platform` when [`Self::read`] would use it now, without waiting and without
    /// a request.
    pub(crate) fn young(&self, platform: &str, key: &ReadKey, times: ReadCacheTimes) -> Option<U256> {
        let now = self.now();
        let platforms = self.platforms.lock();
        let reads = platforms.get(platform)?;
        if reads.settling(now, times.settle_ms) {
            return None;
        }
        reads.usable(key, now, times)
    }

    /// A read that sends its request whatever the cache holds and stores its answer as a new entry (item 6,
    /// `my_balance` with `fresh: true`), under the same generation rule as [`Self::read`]. With a lifetime of 0, and
    /// for a read that starts within the settle time after a broadcast drop (item 3), nothing is stored. A stored
    /// answer that differs from the amount stored before, or that no entry held before (as after a broadcast drop),
    /// wakes the platform's balance watch (CRD ch.35, status note of 2027-01-01 after T35.78, item 9).
    pub(crate) async fn refresh<E, F>(
        &self,
        platform: &str,
        key: ReadKey,
        times: ReadCacheTimes,
        fetch: F,
    ) -> Result<U256, E>
    where
        F: Future<Output = Result<U256, E>>,
    {
        let (generation, settling) = {
            let now = self.now();
            let mut platforms = self.platforms.lock();
            let reads = platforms.entry(platform.to_owned()).or_default();
            (reads.generation, reads.settling(now, times.settle_ms))
        };
        let outcome = fetch.await;
        if let (Ok(amount), true) = (&outcome, times.lifetime_secs > 0 && !settling) {
            if self.store(platform, key, generation, *amount) {
                self.wake_balance_watch(platform);
            }
        }
        outcome
    }

    /// The refresh of `key` by one grouped read of the whole group `plan` (CRD ch.35, status note of 2027-01-01 after
    /// T35.78, item 9; maintainer decision of 2027-01-01): `my_balance` with `fresh: true` on a platform with a group.
    /// Every answer of the group is stored as a new entry under the generation rule, and a stored answer that differs
    /// from the amount stored before, or that no entry held before, wakes the platform's balance watch. As [`Self::refresh`], `single` alone is read
    /// with a lifetime of 0, within the settle time after a broadcast drop (nothing is stored), and for an entry the
    /// group does not answer. As [`Self::read_grouped`], `single` alone is read for one lifetime after the group as a
    /// whole failed, or after the inner call of `key` did; a group that fails now, or whose inner call of `key` fails,
    /// falls back to `single` (item 5).
    pub(crate) async fn refresh_grouped<E, F>(
        &self,
        platform: &str,
        key: ReadKey,
        times: ReadCacheTimes,
        plan: GroupPlan,
        single: F,
    ) -> Result<U256, E>
    where
        F: Future<Output = Result<U256, E>>,
    {
        let (generation, grouped) = {
            let now = self.now();
            let mut platforms = self.platforms.lock();
            let reads = platforms.entry(platform.to_owned()).or_default();
            let backing_off = [
                reads.session.group_failed_ms,
                reads.session.inner_failed.get(&key).copied(),
            ]
            .into_iter()
            .flatten()
            .any(|at| now.saturating_sub(at) < times.lifetime_secs.saturating_mul(1000));
            let grouped = times.lifetime_secs > 0
                && !reads.settling(now, times.settle_ms)
                && !backing_off
                && plan.keys().contains(&key);
            (reads.generation, grouped)
        };
        if !grouped {
            return self.refresh(platform, key, times, single).await;
        }
        let keys = plan.keys();
        let Some(answers) = read_group(plan).await else {
            self.note_group_failed(platform);
            return self.refresh(platform, key, times, single).await;
        };
        let failed: Vec<ReadKey> = keys.iter().filter(|key| !answers.contains_key(key)).copied().collect();
        self.note_inner_failed(platform, &failed);
        let mut changed = false;
        for (entry, amount) in &answers {
            changed |= self.store(platform, *entry, generation, *amount);
        }
        if changed {
            self.wake_balance_watch(platform);
        }
        match answers.get(&key) {
            Some(amount) => Ok(*amount),
            None => self.refresh(platform, key, times, single).await,
        }
    }

    /// The wakes of the maker balance watch of `platform` (item 9): one message per wake. A later call replaces the
    /// channel, so the watch of an older generation gets no more wakes.
    pub(crate) fn balance_wakes(&self, platform: &str) -> UnboundedReceiver<()> {
        let (sender, receiver) = unbounded();
        self.wakes.lock().entry(platform.to_owned()).or_default().watch = Some(sender);
        receiver
    }

    /// Wakes the balance watch of `platform` for one poll now, unless it was woken within the last
    /// [`MIN_WAKE_GAP_MS`] or no watch listens (item 9). A change within the gap is seen by that wake's poll or by the
    /// next regular one.
    fn wake_balance_watch(&self, platform: &str) {
        let now = self.now();
        let mut wakes = self.wakes.lock();
        let Some(wake) = wakes.get_mut(platform) else {
            return;
        };
        if wake.last_ms.is_some_and(|at| now.saturating_sub(at) < MIN_WAKE_GAP_MS) {
            return;
        }
        if wake
            .watch
            .as_ref()
            .is_some_and(|watch| watch.unbounded_send(()).is_ok())
        {
            wake.last_ms = Some(now);
        }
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
    /// `true` when it was stored in place of an entry of another amount, whatever that entry's age, or where no entry
    /// was held, as after a broadcast drop (item 9).
    fn store(&self, platform: &str, key: ReadKey, generation: u64, amount: U256) -> bool {
        let now = self.now();
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        if reads.generation != generation {
            return false;
        }
        reads
            .entries
            .insert(key, Entry { amount, read_ms: now })
            .is_none_or(|before| before.amount != amount)
    }

    /// A cached read of `key` that, on a miss, fills the group `plan` of the platform in one grouped read (CRD ch.35,
    /// status note of 2027-01-01 after T35.78, item 4). The rules of [`Self::read`] hold: a young entry is used, within
    /// the settle time `single` is sent alone and stores nothing, and a lifetime of 0 sends `single`. A miss joins the
    /// grouped read in flight when it answers `key`, else the request of `key` in flight, else starts a grouped read of
    /// the whole group; there is one grouped read in flight per platform. Each answer of the group is stored as an entry
    /// when the platform's generation did not change since the grouped read started. When the group as a whole failed,
    /// or its inner call of `key` did, `single` is read as [`Self::read`] reads it (item 5).
    pub(crate) async fn read_grouped<E, F>(
        self: &Arc<Self>,
        platform: &str,
        key: ReadKey,
        times: ReadCacheTimes,
        plan: GroupPlan,
        single: F,
    ) -> Result<U256, E>
    where
        E: Clone + Send + Sync + 'static,
        F: Future<Output = Result<U256, E>> + Send + 'static,
    {
        if times.lifetime_secs == 0 {
            return single.await;
        }
        enum Step {
            Stored(U256),
            Group(Shared<GroupFuture>),
            Single,
        }
        let step = {
            let mut platforms = self.platforms.lock();
            let reads = platforms.entry(platform.to_owned()).or_default();
            let now = self.now();
            if reads.settling(now, times.settle_ms) {
                Step::Single
            } else if let Some(amount) = reads.usable(&key, now, times) {
                Step::Stored(amount)
            } else if let Some(group) = reads
                .group
                .as_ref()
                .filter(|(_, keys, _)| keys.contains(&key))
                .and_then(|(_, _, weak)| weak.upgrade())
            {
                Step::Group(group)
            } else if reads.flights.contains_key(&key)
                || !plan.keys().contains(&key)
                || [
                    reads.session.group_failed_ms,
                    reads.session.inner_failed.get(&key).copied(),
                ]
                .into_iter()
                .flatten()
                .any(|at| now.saturating_sub(at) < times.lifetime_secs.saturating_mul(1000))
            {
                Step::Single
            } else {
                Step::Group(self.start_group(reads, platform, plan))
            }
        };
        match step {
            Step::Stored(amount) => Ok(amount),
            Step::Group(group) => match group.await.and_then(|answers| answers.get(&key).copied()) {
                Some(amount) => Ok(amount),
                None => self.read(platform, key, times, single).await,
            },
            Step::Single => self.read(platform, key, times, single).await,
        }
    }

    /// Starts the grouped read of `plan` and records it in `reads`. Called with the lock held; nothing is sent yet.
    fn start_group(
        self: &Arc<Self>,
        reads: &mut PlatformReads,
        platform: &str,
        plan: GroupPlan,
    ) -> Shared<GroupFuture> {
        let id = self.next_flight.fetch_add(1, Ordering::Relaxed);
        let generation = reads.generation;
        let keys = plan.keys();
        let recorded = keys.clone();
        let slot = GroupSlot {
            cache: self.clone(),
            platform: platform.to_owned(),
            id,
        };
        let future: GroupFuture = async move {
            // Taken out of the record when the grouped read ends, or when no read waits for it any longer.
            let slot = slot;
            let Some(answers) = read_group(plan).await else {
                slot.cache.note_group_failed(&slot.platform);
                return None;
            };
            let failed: Vec<ReadKey> = keys.iter().filter(|key| !answers.contains_key(key)).copied().collect();
            slot.cache.note_inner_failed(&slot.platform, &failed);
            for (key, amount) in &answers {
                slot.cache.store(&slot.platform, *key, generation, *amount);
            }
            Some(Arc::new(answers))
        }
        .boxed();
        let group = future.shared();
        if let Some(weak) = group.downgrade() {
            reads.group = Some((id, recorded, weak));
        }
        group
    }

    /// Remembers that a grouped read of `platform` failed as a whole now (item 5).
    fn note_group_failed(&self, platform: &str) {
        let now = self.now();
        let mut platforms = self.platforms.lock();
        platforms
            .entry(platform.to_owned())
            .or_default()
            .session
            .group_failed_ms = Some(now);
    }

    /// Remembers the entries of `platform` whose inner call failed in a grouped read that answered now (item 5).
    fn note_inner_failed(&self, platform: &str, failed: &[ReadKey]) {
        let now = self.now();
        let mut platforms = self.platforms.lock();
        let session = &mut platforms.entry(platform.to_owned()).or_default().session;
        session.inner_failed.clear();
        session.inner_failed.extend(failed.iter().map(|key| (*key, now)));
    }

    /// The Multicall3 address of `platform` for this session; `read` gives it the first time (CRD ch.35, status note
    /// of 2027-01-01 after T35.78, item 1).
    pub(crate) fn multicall3_address(&self, platform: &str, read: impl FnOnce() -> Option<Address>) -> Option<Address> {
        if let Some(known) = self
            .platforms
            .lock()
            .get(platform)
            .and_then(|reads| reads.session.multicall3)
        {
            return known;
        }
        // Read without the lock: the coins file is not read under it.
        let address = read();
        let mut platforms = self.platforms.lock();
        *platforms
            .entry(platform.to_owned())
            .or_default()
            .session
            .multicall3
            .get_or_insert(address)
    }

    /// What the session knows of the code at the Multicall3 address of `platform` (item 2).
    pub(crate) fn code_check(&self, platform: &str) -> CodeCheck {
        self.platforms
            .lock()
            .get(platform)
            .map_or(CodeCheck::Unknown, |reads| reads.session.code)
    }

    /// Remembers for the session whether `platform` has code at its Multicall3 address (item 2); `true` when this is
    /// the first result of the session.
    pub(crate) fn note_code_check(&self, platform: &str, present: bool) -> bool {
        let mut platforms = self.platforms.lock();
        let session = &mut platforms.entry(platform.to_owned()).or_default().session;
        let first = session.code == CodeCheck::Unknown;
        session.code = if present { CodeCheck::Present } else { CodeCheck::Absent };
        first
    }

    /// Drops every entry of `platform` and starts its settle time (item 3): every broadcast of the platform and its
    /// tokens, after the attempt.
    pub(crate) fn drop_after_broadcast(&self, platform: &str) {
        let now = self.now();
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        // Under the same lock as the drop, so that no read sees the new generation without the settle time.
        reads.drop_all();
        reads.broadcast_ms = Some(now);
    }

    /// Drops every entry of `platform`, all addresses and assets, and raises its generation (item 3): the platform's
    /// disable, registration and `make_passive`. It starts no settle time and leaves a running one as it is.
    pub(crate) fn drop_platform(&self, platform: &str) {
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        reads.drop_all();
        // The session of the grouped reads ends with the platform (CRD ch.35, status note of 2027-01-01 after T35.78,
        // item 2).
        reads.session = PlatformSession::default();
    }

    /// Drops the entries of the token whose contract is `token` on `platform`, and raises the platform's generation
    /// (item 3): the token's disable.
    pub(crate) fn drop_token(&self, platform: &str, token: Address) {
        let mut platforms = self.platforms.lock();
        let reads = platforms.entry(platform.to_owned()).or_default();
        reads.generation += 1;
        reads.entries.retain(|key, _| key.token() != Some(token));
        reads.flights.retain(|key, _| key.token() != Some(token));
        // A grouped read in flight asks for the token too; a read after the drop starts one of its own.
        reads.group = None;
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
    /// The node's cache and this coin's times (item 3), as its activation read them. `None` for the TRON family,
    /// which keeps no cached read, and when the node's context is gone.
    fn read_cache(&self) -> Option<(Arc<EvmReadCache>, ReadCacheTimes)> {
        if self.is_tron_family() {
            return None;
        }
        let ctx = MmArc::from_weak(&self.ctx)?;
        let cache = CoinsContext::from_ctx(&ctx).ok()?.evm_read_cache.clone();
        Some((cache, self.read_cache_times))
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

    /// A cached read of the entry `key`, with `fetch` as its single read. On a miss of a platform with a group that
    /// answers `key`, the whole group is read in one grouped read (CRD ch.35, status note of 2027-01-01 after T35.78,
    /// item 4); otherwise, and for every part the group did not answer, `fetch` is read as before (item 5).
    async fn cached_entry<E, F>(
        &self,
        cache: Arc<EvmReadCache>,
        times: ReadCacheTimes,
        key: ReadKey,
        fetch: F,
    ) -> Result<U256, E>
    where
        E: Clone + Send + Sync + 'static,
        F: Future<Output = Result<U256, E>> + Send + 'static,
    {
        let platform = self.gas_price_chain();
        if times.lifetime_secs == 0 || cache.young(&platform, &key, times).is_some() {
            return cache.read(&platform, key, times, fetch).await;
        }
        match self.group_plan().await {
            Some(plan) => cache.read_grouped(&platform, key, times, plan, fetch).await,
            None => cache.read(&platform, key, times, fetch).await,
        }
    }

    /// The coin's balance in its smallest units, read in `mode` (items 1 and 4). A fresh read is the plain read.
    pub(crate) async fn balance_units_by_mode(&self, mode: ReadMode) -> Result<U256, MmError<BalanceError>> {
        let fetch = EthCoin::my_balance(self).compat();
        match (mode, self.read_cache()) {
            (ReadMode::Cached, Some((cache, times))) => {
                self.cached_entry(cache, times, self.own_balance_key(), fetch).await
            },
            _ => fetch.await,
        }
    }

    /// The platform coin's balance in wei for the fee of a token (or of the platform coin itself), read in `mode`. A
    /// cached read uses the platform coin's own balance entry, so a platform and its tokens read it once (item 4).
    pub(crate) async fn platform_balance_units_by_mode(&self, mode: ReadMode) -> Result<U256, MmError<BalanceError>> {
        let fetch = self.eth_balance().compat();
        match (mode, self.read_cache()) {
            (ReadMode::Cached, Some((cache, times))) => {
                let key = ReadKey::Balance {
                    owner: self.my_address,
                    token: None,
                };
                self.cached_entry(cache, times, key, fetch).await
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
            (ReadMode::Cached, Some((cache, times))) => {
                let key = ReadKey::Allowance {
                    owner: self.my_address,
                    token,
                    spender,
                };
                self.cached_entry(cache, times, key, fetch).await
            },
            _ => fetch.await,
        }
    }

    /// The gas of the ERC-20 `approve` that the sender fee of the token whose contract is `token` adds when the
    /// allowance is short, read in `mode` (CRD ch.57, status note of 2026-12-31 after R57.5.3b). `approve_data` is the
    /// encoded call for `spender`.
    ///
    /// A fresh read, which is that of a swap start, is the raw estimate of the node, priced as before. A cached read,
    /// at order time, of a coin whose cache is off (`balance_cache_secs` 0, or a TRON coin) sends the order-time
    /// estimate ([`EthCoin::order_time_approve_estimate`]) each time. Otherwise the order-time estimate comes through
    /// the cache as an entry of its own, which lives [`ORDER_TIME_ESTIMATE_SECS`] (CRD ch.57, status note of
    /// 2027-01-01 after R57.5.3b) and is dropped by every broadcast of the platform: a young entry sends nothing to the node, and a failed estimate is not stored. No configured gas
    /// limit replaces it (a maintainer decision). The estimate is never scaled by `estimate_gas_mult` here (R57.5.3b
    /// item 6).
    ///
    /// # Errors
    ///
    /// The estimate's error.
    pub(crate) async fn approve_gas_by_mode(
        &self,
        token: Address,
        spender: Address,
        approve_data: Bytes,
        mode: ReadMode,
    ) -> Web3RpcResult<U256> {
        if mode == ReadMode::Fresh {
            return self.approve_gas_estimate(token, approve_data).compat().await;
        }
        let coin = self.clone();
        let fetch = async move { coin.order_time_approve_estimate(token, approve_data).await };
        let (cache, times) = match self.read_cache() {
            Some((cache, times)) if times.lifetime_secs > 0 => (cache, times),
            _ => return fetch.await,
        };
        let key = ReadKey::ApproveEstimate {
            owner: self.my_address,
            token,
            spender,
        };
        cache
            .read(&self.gas_price_chain(), key, times.for_order_time_estimates(), fetch)
            .await
    }

    /// The gas of the taker-fee send that `request` describes, a transfer to `to`, at order time (CRD ch.57, status
    /// note of 2026-12-31 after R57.5.3b, item 6).
    ///
    /// The coin's explicitly configured send limit (`gas_limit.eth_send_erc20` of a token, `gas_limit.eth_send_coins`
    /// of a platform coin, from the coin's own entry, else for a token its platform coin's) is the gas when the coin's
    /// cache is on. Without one the order-time estimate ([`EthCoin::order_time_estimate`]) comes through the cache as
    /// an entry of its own, which lives [`ORDER_TIME_ESTIMATE_SECS`] (CRD ch.57, status note of 2027-01-01 after
    /// R57.5.3b) and is dropped by every broadcast of the platform:
    /// a configured value or a young entry sends nothing to the node. A coin whose cache is off (`balance_cache_secs`
    /// 0, or a TRON coin) sends the order-time estimate each time.
    ///
    /// # Errors
    ///
    /// As [`EthCoin::order_time_estimate`]: the error, and whether fetching the fee failed (`true`) rather than the
    /// estimate. An unusable `gas_limit` block, which the activation refused already, is reported as a failed estimate.
    pub(crate) async fn order_time_send_gas(
        &self,
        request: super::CallRequest,
        to: Address,
    ) -> Result<U256, (MmError<super::Web3RpcError>, bool)> {
        let token = match &self.coin_type {
            EthCoinType::Erc20 { token_addr, .. } => Some(*token_addr),
            EthCoinType::Eth | EthCoinType::Tron | EthCoinType::Trc20 { .. } => None,
        };
        let coin = self.clone();
        let fetch = async move { coin.order_time_estimate(request).await };
        let (cache, times) = match self.read_cache() {
            Some((cache, times)) if times.lifetime_secs > 0 => (cache, times),
            _ => return fetch.await,
        };
        let limit_name = if token.is_some() {
            "eth_send_erc20"
        } else {
            "eth_send_coins"
        };
        if let Some(configured) = self.explicit_gas_limit(limit_name).map_err(|e| (e, false))? {
            return Ok(U256::from(configured));
        }
        let key = ReadKey::SendEstimate {
            owner: self.my_address,
            token,
            to,
        };
        cache
            .read(&self.gas_price_chain(), key, times.for_order_time_estimates(), fetch)
            .await
    }

    /// The member `name` of the `gas_limit` block that the coin's own coins-file entry, else (for a token) its platform
    /// coin's, sets explicitly; `None` when the block in effect leaves it at its default, and when the node's context
    /// is gone.
    fn explicit_gas_limit(&self, name: &str) -> Web3RpcResult<Option<u64>> {
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return Ok(None);
        };
        let own = crate::coin_conf(&ctx, &self.ticker);
        let platform = match &self.coin_type {
            EthCoinType::Erc20 { platform, .. } => crate::coin_conf(&ctx, platform),
            EthCoinType::Eth | EthCoinType::Tron | EthCoinType::Trc20 { .. } => Json::Null,
        };
        super::eth_gas_limit::explicit_gas_limit_from_confs(&[&own, &platform], name)
            .map_to_mm(|e| super::Web3RpcError::Internal(e.to_string()))
    }

    /// The balance that `my_balance` with `fresh: true` answers (item 6): read with a request whatever the cache holds,
    /// and stored as the coin's new entry. On a platform with a group the request is one grouped read of the whole
    /// group, whose answers are all stored, and a changed or newly stored amount wakes the platform's balance watch
    /// (CRD ch.35, status note of 2027-01-01 after T35.78, item 9).
    pub async fn refreshed_balance(&self) -> Result<CoinBalance, MmError<BalanceError>> {
        let fetch = EthCoin::my_balance(self).compat();
        let units = match self.read_cache() {
            Some((cache, times)) => {
                let platform = self.gas_price_chain();
                let key = self.own_balance_key();
                let plan = match times.lifetime_secs {
                    0 => None,
                    _ => self.group_plan().await,
                };
                match plan {
                    Some(plan) => cache.refresh_grouped(&platform, key, times, plan, fetch).await?,
                    None => cache.refresh(&platform, key, times, fetch).await?,
                }
            },
            None => fetch.await?,
        };
        let spendable = u256_to_big_decimal(units, self.decimals).mm_err(BalanceError::from)?;
        Ok(CoinBalance {
            spendable,
            unspendable: BigDecimal::from(0),
        })
    }

    /// Drops every cached read of the coin's platform and starts its settle time (item 3). Called after every
    /// broadcast attempt of the platform and its tokens, whatever its outcome.
    pub(crate) fn drop_cached_reads(&self) {
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return;
        };
        match CoinsContext::from_ctx(&ctx) {
            Ok(coins_ctx) => coins_ctx.evm_read_cache.drop_after_broadcast(&self.gas_price_chain()),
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

/// The record of a grouped read in flight; dropped with the read, it takes the record out unless a later grouped read
/// replaced it.
struct GroupSlot {
    cache: Arc<EvmReadCache>,
    platform: String,
    id: u64,
}

impl Drop for GroupSlot {
    fn drop(&mut self) {
        let mut platforms = self.cache.platforms.lock();
        if let Some(reads) = platforms.get_mut(&self.platform) {
            if reads.group.as_ref().is_some_and(|(id, _, _)| *id == self.id) {
                reads.group = None;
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

    /// The times of a coin with the lifetime `lifetime_secs` and no `avg_blocktime`.
    fn times(lifetime_secs: u64) -> ReadCacheTimes {
        ReadCacheTimes {
            lifetime_secs,
            settle_ms: settle_ms_from(&Json::Null, lifetime_secs),
        }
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
    fn t35_90_blocks_are_counted_in_the_block_time_within_60_and_900_seconds() {
        let secs = |platform: Json, blocks| blocks_lifetime_secs(&platform, blocks);
        assert_eq!(secs(json!({ "avg_blocktime": 3 }), 100), 300);
        assert_eq!(secs(json!({ "avg_blocktime": 0.45 }), 400), 180, "the worked example");
        assert_eq!(secs(json!({ "avg_blocktime": 0.45 }), 100), 60, "the floor");
        assert_eq!(secs(json!({ "avg_blocktime": 15 }), 100), 900, "the ceiling");
        assert_eq!(secs(json!({ "avg_blocktime": 1e300 }), u64::MAX), 900, "a huge product");
        for platform in [
            json!({}),
            json!({ "avg_blocktime": 0 }),
            json!({ "avg_blocktime": "3" }),
        ] {
            assert_eq!(secs(platform, 100), 60, "no usable block time gives the floor");
        }
    }

    /// The lifetime of `own` (and `platform`, for a token) on a node with `node`.
    fn lifetime(own: Json, platform: Option<Json>, node: Json) -> u64 {
        ReadCacheTimes::from_confs_on_node(&own, platform.as_ref(), &node)
            .unwrap()
            .lifetime_secs
    }

    /// T35.90: nothing set anywhere is the 60 seconds of today, and the times equal those of a node without keys.
    #[test]
    fn t35_90_nothing_set_is_today() {
        let platform = json!({ "avg_blocktime": 3 });
        assert_eq!(lifetime(platform.clone(), None, json!({})), 60);
        assert_eq!(
            ReadCacheTimes::from_confs_on_node(&platform, None, &json!({})).unwrap(),
            ReadCacheTimes::from_confs(&platform, None).unwrap()
        );
        assert_eq!(lifetime(json!({}), Some(platform), json!({})), 60, "a token");
    }

    /// T35.90: the node's value of each key applies when no entry carries the key.
    #[test]
    fn t35_90_the_node_keys_apply_without_an_entry_key() {
        let platform = json!({ "avg_blocktime": 3 });
        let node_secs = json!({ NODE_BALANCE_CACHE_SECS_KEY: 100 });
        let node_blocks = json!({ NODE_BALANCE_CACHE_BLOCKS_KEY: 100 });
        assert_eq!(lifetime(platform.clone(), None, node_secs), 100, "node seconds");
        assert_eq!(lifetime(platform, None, node_blocks), 300, "node blocks");
    }

    /// T35.90: for each key the coin's entry wins over the node's configuration.
    #[test]
    fn t35_90_the_coin_wins_over_the_node_for_each_key() {
        let node_secs = json!({ NODE_BALANCE_CACHE_SECS_KEY: 100 });
        let node_blocks = json!({ NODE_BALANCE_CACHE_BLOCKS_KEY: 100 });
        let own_secs = json!({ "avg_blocktime": 3, "balance_cache_secs": 200 });
        assert_eq!(lifetime(own_secs, None, node_secs), 200, "the coin's seconds");
        let own_blocks = json!({ "avg_blocktime": 3, BALANCE_CACHE_BLOCKS_KEY: 150 });
        assert_eq!(lifetime(own_blocks, None, node_blocks), 450, "the coin's blocks");
    }

    /// T35.90: a token's own entry wins over its platform's, for each key; the blocks count in the platform's block
    /// time.
    #[test]
    fn t35_90_a_token_entry_wins_over_its_platform() {
        let platform_blocks = json!({ "avg_blocktime": 3, BALANCE_CACHE_BLOCKS_KEY: 100 });
        let token_blocks = json!({ BALANCE_CACHE_BLOCKS_KEY: 50, "avg_blocktime": 600 });
        assert_eq!(
            lifetime(token_blocks, Some(platform_blocks.clone()), json!({})),
            150,
            "the token's blocks"
        );
        assert_eq!(
            lifetime(json!({}), Some(platform_blocks), json!({})),
            300,
            "the platform's blocks"
        );
        let platform_secs = json!({ "balance_cache_secs": 30 });
        let token_secs = json!({ "balance_cache_secs": 40 });
        assert_eq!(
            lifetime(token_secs, Some(platform_secs), json!({})),
            40,
            "the token's seconds"
        );
    }

    /// T35.90: when both keys resolve, the shorter lifetime wins, in both directions and across the levels; only set
    /// values count, so the default does not cap a number of blocks; 0 seconds is no cache whatever the blocks say.
    #[test]
    fn t35_90_the_shorter_of_two_set_values_wins() {
        let both = |secs: u64, blocks: u64| json!({ "avg_blocktime": 3, "balance_cache_secs": secs, BALANCE_CACHE_BLOCKS_KEY: blocks });
        assert_eq!(lifetime(both(100, 50), None, json!({})), 100, "the seconds are shorter");
        assert_eq!(lifetime(both(300, 50), None, json!({})), 150, "the blocks are shorter");
        let own_blocks = json!({ "avg_blocktime": 3, BALANCE_CACHE_BLOCKS_KEY: 50 });
        let node_secs = json!({ NODE_BALANCE_CACHE_SECS_KEY: 100 });
        assert_eq!(
            lifetime(own_blocks, None, node_secs),
            100,
            "a node value counts once set"
        );
        let bnb = json!({ "avg_blocktime": 0.45, BALANCE_CACHE_BLOCKS_KEY: 1000 });
        assert_eq!(
            lifetime(bnb, None, json!({})),
            450,
            "the default does not cap the blocks"
        );
        assert_eq!(lifetime(both(0, 100), None, json!({})), 0, "0 seconds is no cache");
        let node_off = json!({ NODE_BALANCE_CACHE_SECS_KEY: 0, NODE_BALANCE_CACHE_BLOCKS_KEY: 100 });
        assert_eq!(
            lifetime(json!({}), None, node_off),
            0,
            "0 seconds of the node is no cache"
        );
    }

    /// T35.90: the settle time is capped at the resolved lifetime.
    #[test]
    fn t35_90_the_settle_time_is_capped_at_the_resolved_lifetime() {
        let platform = json!({ "avg_blocktime": 30, BALANCE_CACHE_BLOCKS_KEY: 1 });
        let times = ReadCacheTimes::from_confs_on_node(&platform, None, &json!({})).unwrap();
        assert_eq!(times.lifetime_secs, 60);
        assert_eq!(
            times.settle_ms, 60_000,
            "three blocks of 30 seconds, capped at 60 seconds"
        );
    }

    /// T35.90: a value of the wrong form names its key and not the value, at the coin and at the node.
    #[test]
    fn t35_90_a_bad_value_names_its_key() {
        const LABELS: [&str; 5] = ["zero", "negative", "fraction", "string", "null"];
        let bad_blocks = [json!(0), json!(-1), json!(2.5), json!("40"), json!(null)];
        for (label, value) in LABELS.iter().zip(bad_blocks) {
            let own = json!({ BALANCE_CACHE_BLOCKS_KEY: value.clone() });
            let error = ReadCacheTimes::from_confs_on_node(&own, None, &json!({})).unwrap_err();
            assert!(
                error.contains(BALANCE_CACHE_BLOCKS_KEY) && !error.contains("got"),
                "{label}"
            );
            let node = json!({ NODE_BALANCE_CACHE_BLOCKS_KEY: value });
            let error = ReadCacheTimes::from_confs_on_node(&json!({}), None, &node).unwrap_err();
            assert!(
                error.contains(NODE_BALANCE_CACHE_BLOCKS_KEY) && !error.contains("got"),
                "{label}"
            );
        }
        const SECS_LABELS: [&str; 5] = ["above 3600", "negative", "fraction", "string", "null"];
        let bad_secs = [json!(3601), json!(-1), json!(2.5), json!("40"), json!(null)];
        for (label, value) in SECS_LABELS.iter().zip(bad_secs) {
            let node = json!({ NODE_BALANCE_CACHE_SECS_KEY: value });
            let error = ReadCacheTimes::from_confs_on_node(&json!({}), None, &node).unwrap_err();
            assert!(
                error.contains(NODE_BALANCE_CACHE_SECS_KEY) && !error.contains("got"),
                "{label}"
            );
        }
    }

    #[test]
    fn the_settle_time_is_three_blocks_at_least_15_seconds_and_at_most_the_lifetime() {
        let settle = |platform: Json, lifetime_secs| settle_ms_from(&platform, lifetime_secs);
        assert_eq!(settle(json!({ "avg_blocktime": 12 }), 60), 36_000);
        assert_eq!(settle(json!({ "avg_blocktime": 2 }), 60), 15_000);
        assert_eq!(settle(json!({}), 60), 15_000);
        assert_eq!(settle(Json::Null, 60), 15_000);
        assert_eq!(settle(json!({ "avg_blocktime": 12 }), 10), 10_000);
        assert_eq!(settle(json!({}), 10), 10_000);
        assert_eq!(settle(json!({ "avg_blocktime": 0.25 }), 60), 15_000);
        assert_eq!(settle(json!({ "avg_blocktime": 7.5 }), 60), 22_500);
        for not_positive in [json!(0), json!(-12), json!("12"), Json::Null] {
            assert_eq!(settle(json!({ "avg_blocktime": not_positive }), 60), 15_000);
        }
        // A token's settle time follows its platform coin's `avg_blocktime`, a platform coin's its own.
        let platform = json!({ "avg_blocktime": 12 });
        let token = json!({ "avg_blocktime": 600 });
        assert_eq!(
            ReadCacheTimes::from_confs(&token, Some(&platform)).unwrap().settle_ms,
            36_000
        );
        assert_eq!(ReadCacheTimes::from_confs(&platform, None).unwrap().settle_ms, 36_000);
        assert_eq!(
            ReadCacheTimes::default(),
            ReadCacheTimes::from_confs(&Json::Null, None).unwrap()
        );
    }

    #[test]
    fn within_the_settle_time_a_read_goes_alone_and_stores_nothing() {
        let (cache, now) = on_clock();
        let sent = Arc::new(AtomicUsize::new(0));
        cache.drop_after_broadcast(PLATFORM);
        now.fetch_add(1_000, Ordering::SeqCst);
        // Two reads that miss together each send their own request.
        let (open, gate) = oneshot::channel();
        let gate = gate.shared();
        let mut reads: Vec<_> = (0..2)
            .map(|_| Box::pin(cache.read(PLATFORM, key(1), times(60), gated(&sent, &gate))))
            .collect();
        block_on(async {
            for read in reads.iter_mut() {
                assert!(futures::poll!(read.as_mut()).is_pending());
            }
        });
        // The answer comes after the settle time, and is still not stored.
        now.fetch_add(15_000, Ordering::SeqCst);
        open.send(Ok(3)).unwrap();
        assert!(block_on(join_all(reads)).iter().all(|got| *got == Ok(U256::from(3))));
        assert_eq!(sent.load(Ordering::SeqCst), 2);
        assert_eq!(cache.stored(PLATFORM, &key(1)), None);
        // After the settle time a read stores again.
        block_on(cache.read(PLATFORM, key(1), times(60), counted(&sent, 4))).unwrap();
        assert_eq!(cache.stored(PLATFORM, &key(1)), Some(U256::from(4)));
    }

    #[test]
    fn a_drop_by_a_disable_starts_no_settle_time() {
        let (cache, _) = on_clock();
        let sent = Arc::new(AtomicUsize::new(0));
        cache.drop_platform(PLATFORM);
        cache.drop_token(PLATFORM, Address::from_low_u64_be(77));
        block_on(cache.read(PLATFORM, key(1), times(60), counted(&sent, 1))).unwrap();
        block_on(cache.read(PLATFORM, key(1), times(60), counted(&sent, 2))).unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_entry_lives_for_its_lifetime() {
        let (cache, now) = on_clock();
        let sent = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            block_on(cache.read(PLATFORM, key(1), times(10), counted(&sent, 5))),
            Ok(U256::from(5))
        );
        assert_eq!(
            block_on(cache.read(PLATFORM, key(1), times(10), counted(&sent, 6))),
            Ok(U256::from(5))
        );
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        now.fetch_add(10_000, Ordering::SeqCst);
        assert_eq!(
            block_on(cache.read(PLATFORM, key(1), times(10), counted(&sent, 6))),
            Ok(U256::from(6))
        );
        assert_eq!(sent.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_read_started_before_a_drop_does_not_store() {
        let (cache, _) = on_clock();
        let (answer, answered) = oneshot::channel::<u64>();
        let fetch = async move { Ok::<_, String>(U256::from(answered.await.unwrap())) };
        let mut read = Box::pin(cache.read(PLATFORM, key(1), times(10), fetch));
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
                .map(|_| Box::pin(cache.read(PLATFORM, key(1), times(10), gated(&sent, &gate))))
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
        block_on(cache.read(PLATFORM, key(1), times(10), counted(&sent, 1))).unwrap();
        block_on(cache.read(PLATFORM, token_key, times(10), counted(&sent, 2))).unwrap();
        cache.drop_token(PLATFORM, token);
        assert_eq!(cache.stored(PLATFORM, &key(1)), Some(U256::from(1)));
        assert_eq!(cache.stored(PLATFORM, &token_key), None);
    }
}
