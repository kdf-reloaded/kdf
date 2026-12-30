//! # Purpose
//!
//! The room of the wallet's chain of unconfirmed transactions (maintainer decisions of 2026-12-14 and 2026-12-15,
//! Reloaded-original). Nodes derived from Bitcoin Core refuse a transaction that has too many unconfirmed ancestors
//! in their mempool, the transaction itself included. A swap whose send would be refused that way must not start,
//! and a withdraw must not be sent. A coin has room for a swap when `A + U + N <= L - M`:
//!
//! - `L`, the node's limit: the coin's `unconfirmed_chain_limit` key, [`DEFAULT_UNCONFIRMED_CHAIN_LIMIT`] when it is
//!   absent; `0` means no limit, and then nothing is measured or checked.
//! - `M`, the margin, [`CHAIN_ROOM_MARGIN`].
//! - `A`, the unconfirmed ancestors the send would get from the outputs it spends: `0` when confirmed outputs cover
//!   the amount; otherwise asked from the backend ([`measure_ancestors`]). When the backend cannot tell, only what the
//!   node's own spent-output record shows is counted.
//! - `U`, the places running swaps of the coin have reserved ([`ChainPlaces`]), and those of the swaps found
//!   unfinished at start-up ([`PendingChainPlaces`]).
//! - `N`, the sends the swap will make from the coin (`1` for a withdraw).
//!
//! # Public exports
//!
//! - [`ChainRoomRequest`], [`ChainRoomRefusal`] — the request of a swap's check and its refusal.
//! - [`ChainPlaces`] — the per-coin ledger of the places reserved by running swaps, keyed by swap UUID.
//! - [`chain_room_verdict`] — the rule.
//! - [`judge`] — the rule for several swaps at once, for the pause of a maker's orders.
//!
//! # Invariants
//!
//! - The comparison and the reservation of a swap's check are one step under the ledger's lock, taken while the
//!   guard of the coin's recently-spent record is held, so no send of the coin and no other check of the coin runs
//!   between the measurement and the reservation.
//! - No request is sent from the unspent listing: its shortest-chain order uses only the counts the record holds.

use super::rpc_clients::{is_not_in_mempool_error, ElectrumClient, NativeClient, UnspentConfirmation, UnspentInfo,
                         UtxoRpcClientEnum};
use super::utxo_common::read_utxo_tx;
use super::{active_utxo_sender_address, electrum_p2pk_lookup, electrum_script_hash, sat_from_big_decimal,
            CachedUnspentInfo, GetUtxoListOps, RecentlySpentOutPoints, UtxoCoinFields, UtxoCommonOps};
use crate::CoinsContext;
use bigdecimal::BigDecimal;
use chain::OutPoint;
use common::log::warn;
use futures::compat::Future01CompatExt;
use keys::{Address, Type as ScriptType};
use mm2_core::mm_ctx::MmArc;
use primitives::hash::H256;
use rpc::v1::types::H256 as H256Json;
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[path = "chain_room_judge.rs"] pub mod judge;

/// The key of a swap in the ledger of places: the 16 bytes of the swap's UUID.
pub type SwapKey = [u8; 16];

/// The coins-file key of the node's limit of unconfirmed transactions in one chain.
pub const UNCONFIRMED_CHAIN_LIMIT_KEY: &str = "unconfirmed_chain_limit";
/// The limit of a coin without [`UNCONFIRMED_CHAIN_LIMIT_KEY`]: the default of Bitcoin Core and its derivatives.
pub const DEFAULT_UNCONFIRMED_CHAIN_LIMIT: u32 = 25;
/// The margin `M` kept below the node's limit.
pub const CHAIN_ROOM_MARGIN: u32 = 2;
/// The most serialized transactions the record keeps for the Electrum measurement; the whole store is dropped when it
/// is full. They never change, so they are kept across blocks.
const RAW_TX_CACHE_CAP: usize = 512;

/// Reads [`UNCONFIRMED_CHAIN_LIMIT_KEY`] of a coin entry: [`DEFAULT_UNCONFIRMED_CHAIN_LIMIT`] when the key is absent
/// (or JSON `null`), the value when it is a non-negative integer that fits 32 bits.
///
/// # Errors
///
/// The JSON text of any other value.
pub(crate) fn unconfirmed_chain_limit_from_conf(conf: &Json) -> Result<u32, String> {
    let value = &conf[UNCONFIRMED_CHAIN_LIMIT_KEY];
    if value.is_null() {
        return Ok(DEFAULT_UNCONFIRMED_CHAIN_LIMIT);
    }
    value
        .as_u64()
        .and_then(|limit| u32::try_from(limit).ok())
        .ok_or_else(|| value.to_string())
}

/// Why a swap or a withdraw has no room.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChainRoomCause {
    /// The wallet's chain of unconfirmed transactions is too long; `count` and `limit` of the refusal tell by how much.
    #[default]
    ChainLength,
    /// A shielded coin whose spendable notes cannot fund the send while the change of the node's own transaction is not
    /// confirmed yet (maintainer decision of 2026-12-30, Reloaded-original); `count` and `limit` are `0`.
    ChangeUnconfirmed,
}

/// The refusal of a swap or a withdraw whose coin's chain of unconfirmed transactions has no room for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChainRoomRefusal {
    pub ticker: String,
    /// `A + U + N`.
    pub count: u64,
    /// `L - M`.
    pub limit: u64,
    pub cause: ChainRoomCause,
}

impl ChainRoomRefusal {
    /// The refusal of a shielded coin whose own change is not confirmed yet.
    pub fn change_unconfirmed(ticker: &str) -> ChainRoomRefusal {
        ChainRoomRefusal {
            ticker: ticker.to_owned(),
            count: 0,
            limit: 0,
            cause: ChainRoomCause::ChangeUnconfirmed,
        }
    }
}

impl fmt::Display for ChainRoomRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.cause {
            ChainRoomCause::ChainLength => write!(
                f,
                "{}: too many of this wallet's transactions are waiting for a block ({} of {}); wait for the next \
                 block and try again",
                self.ticker, self.count, self.limit
            ),
            ChainRoomCause::ChangeUnconfirmed => write!(
                f,
                "{}: the change of an own transaction is not confirmed yet",
                self.ticker
            ),
        }
    }
}

/// The rule `A + U + N <= L - M` for the coin `ticker` with the limit `limit` (`L`, not `0`).
///
/// # Errors
///
/// The refusal naming `A + U + N` and `L - M` when the sum is larger.
pub fn chain_room_verdict(
    ticker: &str,
    limit: u32,
    ancestors: u64,
    reserved: u64,
    places: u32,
) -> Result<(), ChainRoomRefusal> {
    let limit = u64::from(limit.saturating_sub(CHAIN_ROOM_MARGIN));
    let count = ancestors.saturating_add(reserved).saturating_add(u64::from(places));
    if count <= limit {
        Ok(())
    } else {
        Err(ChainRoomRefusal {
            ticker: ticker.to_owned(),
            count,
            limit,
            cause: ChainRoomCause::ChainLength,
        })
    }
}

/// The check of a swap on one coin.
#[derive(Clone, Debug)]
pub struct ChainRoomRequest {
    /// `N`: the sends the swap will make from this coin.
    pub places: u32,
    /// The amount the swap pays from this coin, in the coin's units.
    pub amount: BigDecimal,
    /// What the running swaps still have to pay from this coin (their locked amounts).
    pub locked: BigDecimal,
    /// The swap the places are reserved for in the step of the check; `None` checks only.
    pub reserve_for: Option<SwapKey>,
}

/// The places reserved by running swaps in the chain of one address, keyed by swap UUID and the ticker of the coin
/// the swap reserved them through. Coins that share a chain share one ledger: QTUM and its QRC20 tokens on one
/// address, BCH and its SLP tokens. A swap of two such coins holds one entry for each.
#[derive(Debug, Default)]
pub struct ChainPlaces {
    places: Mutex<HashMap<(SwapKey, String), u32>>,
    /// The node's places of the swaps found unfinished at start-up, which a check takes into this ledger; `None`
    /// for a ledger built outside a node's coins context (tests).
    pending: Option<Arc<PendingChainPlaces>>,
}

impl ChainPlaces {
    /// A ledger that takes the places of the swaps found unfinished at start-up from `pending`.
    pub(crate) fn with_pending(pending: Arc<PendingChainPlaces>) -> ChainPlaces {
        ChainPlaces {
            places: Mutex::default(),
            pending: Some(pending),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<(SwapKey, String), u32>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `U` for a check of `scope`: moves into `ledger` the entries of [`PendingChainPlaces`] that `scope` takes, and
    /// sums the places of `ledger` and of the entries that `scope` only counts, which stay pending. An entry whose
    /// swap holds places through the entry's coin already adds nothing.
    fn enter_pending(&self, ledger: &mut HashMap<(SwapKey, String), u32>, scope: &LedgerScope) -> u64 {
        let mut only_counted = 0u64;
        if let Some(pending) = &self.pending {
            let (taken, counted) = pending.take(scope);
            for entry in taken {
                if entry.places > 0 {
                    ledger.entry((entry.uuid, entry.ticker)).or_insert(entry.places);
                }
            }
            only_counted = counted
                .into_iter()
                .filter(|entry| !ledger.contains_key(&(entry.uuid, entry.ticker.clone())))
                .map(|entry| u64::from(entry.places))
                .sum();
        }
        ledger.values().map(|places| u64::from(*places)).sum::<u64>() + only_counted
    }

    /// `U` with the places of the swaps found unfinished at start-up that `scope` takes or counts.
    pub(crate) fn reserved_with_pending(&self, scope: &LedgerScope) -> u64 {
        let mut ledger = self.lock();
        self.enter_pending(&mut ledger, scope)
    }

    /// `U`: the places reserved now.
    pub fn reserved(&self) -> u64 { self.lock().values().map(|places| u64::from(*places)).sum() }

    /// Whether the swap `uuid` holds places through the coin `ticker`.
    pub fn holds(&self, uuid: &SwapKey, ticker: &str) -> bool { self.lock().contains_key(&(*uuid, ticker.to_owned())) }

    /// Reserves `places` for the swap `uuid` through the coin `ticker` without a check (a swap taking its places back
    /// after a restart, a version-two swap at its start). A swap that holds places already keeps them.
    pub fn reserve(&self, uuid: SwapKey, ticker: &str, places: u32) {
        if places > 0 {
            self.lock().entry((uuid, ticker.to_owned())).or_insert(places);
        }
    }

    /// Releases one place of the swap `uuid` through the coin `ticker`: its send was accepted, and from now on it
    /// counts in `A`.
    pub fn release_one(&self, uuid: &SwapKey, ticker: &str) {
        let key = (*uuid, ticker.to_owned());
        let mut ledger = self.lock();
        if let Some(places) = ledger.get_mut(&key) {
            *places = places.saturating_sub(1);
            if *places == 0 {
                ledger.remove(&key);
            }
        }
    }

    /// Releases every place of the swap `uuid` through the coin `ticker`.
    pub fn release_all(&self, uuid: &SwapKey, ticker: &str) { self.lock().remove(&(*uuid, ticker.to_owned())); }

    /// Enters the places of the swaps found unfinished at start-up that `scope` takes, judges `U`, which includes the
    /// ones that `scope` only counts, with `judge` and, when it allows, reserves `reserve` (swap, coin, places), all in
    /// one step under the ledger's lock.
    pub(crate) fn judge_and_reserve(
        &self,
        scope: &LedgerScope,
        judge: impl FnOnce(u64) -> Result<(), ChainRoomRefusal>,
        reserve: Option<(SwapKey, &str, u32)>,
    ) -> Result<(), ChainRoomRefusal> {
        let mut ledger = self.lock();
        let reserved = self.enter_pending(&mut ledger, scope);
        judge(reserved)?;
        if let Some((uuid, ticker, places)) = reserve {
            if places > 0 {
                ledger.entry((uuid, ticker.to_owned())).or_insert(places);
            }
        }
        Ok(())
    }
}

/// The coins whose places one ledger of [`ChainPlaces`] holds, as a check through the coin [`Self::ticker`] sees them:
/// which entries of [`PendingChainPlaces`] the check takes into the ledger, and which it counts and leaves pending.
#[derive(Clone, Debug, PartialEq)]
pub struct LedgerScope {
    /// The coin the check is made through; a refusal names it.
    pub ticker: String,
    /// The platform whose outputs the coin's sends spend: the coin itself, or a token's platform.
    pub chain: String,
    /// Whether the platform coin [`Self::chain`] itself is known to use this ledger. When it is not, the platform
    /// coin's own start-up entries are counted and left pending: the platform coin's own check takes them into its
    /// ledger, which may be this one or another.
    pub platform_shares: bool,
    /// Whether the tokens of [`Self::chain`] use this ledger.
    pub tokens_share: bool,
}

impl LedgerScope {
    /// A coin that has no tokens and shares its ledger with no other coin.
    pub fn coin(ticker: &str) -> LedgerScope { LedgerScope::platform(ticker, false) }

    /// A platform coin; `tokens_share` tells whether its tokens use its ledger (the SLP tokens of BCH always do, the
    /// QRC20 tokens of QTUM when QTUM's address is theirs).
    pub fn platform(ticker: &str, tokens_share: bool) -> LedgerScope {
        LedgerScope {
            ticker: ticker.to_owned(),
            chain: ticker.to_owned(),
            platform_shares: true,
            tokens_share,
        }
    }

    /// A token of `platform`; every token of the platform uses the same ledger, and `platform_shares` tells whether
    /// the platform coin is known to use it too.
    pub fn token(ticker: &str, platform: &str, platform_shares: bool) -> LedgerScope {
        LedgerScope {
            ticker: ticker.to_owned(),
            chain: platform.to_owned(),
            platform_shares,
            tokens_share: true,
        }
    }

    /// Whether the ledger holds the places of the start-up entry `entry`.
    fn takes(&self, entry: &PendingPlaces) -> bool {
        if entry.ticker == self.ticker {
            return true;
        }
        if entry.chain != self.chain {
            return false;
        }
        if entry.ticker == self.chain {
            self.platform_shares
        } else {
            self.tokens_share
        }
    }

    /// Whether a check counts the start-up entry `entry` and leaves it pending: an entry of the platform coin itself,
    /// when the platform coin is not known to use this ledger.
    fn only_counts(&self, entry: &PendingPlaces) -> bool {
        !self.platform_shares && entry.chain == self.chain && entry.ticker == self.chain
    }
}

/// The places a swap found unfinished at start-up keeps through the coin `ticker` until it resumes.
#[derive(Clone, Debug, PartialEq)]
struct PendingPlaces {
    uuid: SwapKey,
    ticker: String,
    /// The platform whose outputs the coin's sends spend: the coin itself, or a token's platform.
    chain: String,
    places: u32,
}

/// The places of the swaps found unfinished at start-up that have not resumed yet, by coin. They are kept in the
/// node's coins context (`CoinsContext::pending_chain_places`), not in a coin, because the coin may not be active
/// yet. Every swap check and every withdraw check of a coin first moves the entries its ledger holds into the ledger
/// ([`ChainPlaces::judge_and_reserve`], [`ChainPlaces::reserved_with_pending`]), without a check of their own. A check
/// of a QRC20 token counts QTUM's own entries too, but leaves them here. A swap that resumes drops its entries and
/// takes what it still needs.
#[derive(Debug, Default)]
pub struct PendingChainPlaces {
    entries: Mutex<Vec<PendingPlaces>>,
}

impl PendingChainPlaces {
    fn lock(&self) -> MutexGuard<'_, Vec<PendingPlaces>> { self.entries.lock().unwrap_or_else(PoisonError::into_inner) }

    /// Notes `places` of the swap `uuid` through the coin `ticker`, whose sends spend the outputs of `chain`.
    pub(crate) fn note(&self, uuid: SwapKey, ticker: &str, chain: &str, places: u32) {
        if places == 0 {
            return;
        }
        let mut entries = self.lock();
        if !entries.iter().any(|entry| entry.uuid == uuid && entry.ticker == ticker) {
            entries.push(PendingPlaces {
                uuid,
                ticker: ticker.to_owned(),
                chain: chain.to_owned(),
                places,
            });
        }
    }

    /// Drops the entries of the swap `uuid`.
    pub(crate) fn forget(&self, uuid: &SwapKey) { self.lock().retain(|entry| &entry.uuid != uuid) }

    /// The entries noted through the coin `ticker`, as (swap, places).
    pub(crate) fn of(&self, ticker: &str) -> Vec<(SwapKey, u32)> {
        self.lock()
            .iter()
            .filter(|entry| entry.ticker == ticker)
            .map(|entry| (entry.uuid, entry.places))
            .collect()
    }

    /// Removes and returns the entries that `scope` takes, and returns a copy of those it only counts.
    fn take(&self, scope: &LedgerScope) -> (Vec<PendingPlaces>, Vec<PendingPlaces>) {
        let mut entries = self.lock();
        let (taken, kept) = std::mem::take(&mut *entries)
            .into_iter()
            .partition(|entry| scope.takes(entry));
        *entries = kept;
        let counted = entries
            .iter()
            .filter(|entry| scope.only_counts(entry))
            .cloned()
            .collect();
        (taken, counted)
    }
}

/// The platform whose outputs the sends of the coin `ticker` spend, by the coins file: the `platform` of a QRC20 or
/// SLP token, the coin itself otherwise.
fn chain_of(ctx: &MmArc, ticker: &str) -> String {
    let protocol = &crate::coin_conf(ctx, ticker)["protocol"];
    match protocol["type"].as_str() {
        Some("QRC20") | Some("SLPTOKEN") => protocol["protocol_data"]["platform"]
            .as_str()
            .unwrap_or(ticker)
            .to_owned(),
        _ => ticker.to_owned(),
    }
}

/// Notes the places a swap found unfinished at start-up keeps through the coin `ticker` until it resumes: every
/// check of a coin whose ledger holds them enters them first, and a check of a QRC20 token counts those of QTUM (see
/// [`PendingChainPlaces`]).
pub fn note_unfinished_swap_places(ctx: &MmArc, uuid: SwapKey, ticker: &str, places: u32) {
    match CoinsContext::from_ctx(ctx) {
        Ok(coins_ctx) => coins_ctx
            .pending_chain_places
            .note(uuid, ticker, &chain_of(ctx, ticker), places),
        Err(e) => warn!("The places of an unfinished swap could not be noted: {}", e),
    }
}

/// Drops the start-up entries of the swap `uuid` that no check has entered yet: the swap resumed, or its run ended.
pub fn forget_unfinished_swap_places(ctx: &MmArc, uuid: &SwapKey) {
    if let Ok(coins_ctx) = CoinsContext::from_ctx(ctx) {
        coins_ctx.pending_chain_places.forget(uuid);
    }
}

/// The start-up entries noted through the coin `ticker` that no check has entered yet, as (swap, places).
pub fn unfinished_swap_places(ctx: &MmArc, ticker: &str) -> Vec<(SwapKey, u32)> {
    CoinsContext::from_ctx(ctx)
        .map(|coins_ctx| coins_ctx.pending_chain_places.of(ticker))
        .unwrap_or_default()
}

/// What is known about the unconfirmed ancestors of one transaction.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Ancestry {
    /// The transaction is in a block.
    Confirmed,
    /// The unconfirmed transactions the transaction depends on, itself included (Electrum, own record).
    Set(HashSet<H256>),
    /// The number of those transactions, itself included (native `getmempoolentry`).
    Count(u64),
    /// The backend cannot tell.
    Unknown,
}

/// The knowledge of the wallet's chain of unconfirmed transactions that the recently-spent record keeps.
#[derive(Debug, Default)]
pub(crate) struct ChainKnowledge {
    /// The outpoints the backend listed at the last listing, with their state; the outputs the record supplied are
    /// not among them.
    listed: HashMap<OutPoint, UnspentConfirmation>,
    /// The number of this node's sends the record entered.
    own_sends: u64,
    /// The block height and [`Self::own_sends`] at which [`Self::answers`] were given.
    answers_tag: Option<(u64, u64)>,
    /// The backend's answers by transaction id, valid until a new block or an own send.
    answers: HashMap<H256, Ancestry>,
    /// The serialized transactions read for the Electrum measurement, by id, as the inputs they spend.
    raw_txs: HashMap<H256, Vec<OutPoint>>,
}

/// The chain of own transactions that leads to an output the record supplied.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct OwnChain {
    /// The own transactions of the chain that the backend does not list yet, the output's own transaction included.
    pub(crate) txs: HashSet<H256>,
    /// The outpoints the backend listed that the chain spends, with their state.
    pub(crate) roots: Vec<(OutPoint, UnspentConfirmation)>,
}

impl RecentlySpentOutPoints {
    /// Notes an own send entered into the record: the backend's answers about the chain are asked again.
    pub(crate) fn note_own_send(&mut self) { self.chain.own_sends = self.chain.own_sends.wrapping_add(1); }

    /// The number of own sends entered, for tests of the record's expiry (CRD ch.38 R38.5B.10 item 9).
    #[cfg(test)]
    pub(crate) fn own_send_count(&self) -> u64 { self.chain.own_sends }

    /// Notes the outputs the backend listed, before the record replaces the spent ones.
    pub(crate) fn note_listed<'a>(&mut self, listed: impl IntoIterator<Item = &'a UnspentInfo>) {
        self.chain.listed = listed
            .into_iter()
            .map(|unspent| (unspent.outpoint, unspent.confirmation))
            .collect();
    }

    /// The chain of own transactions that leads to `unspent`, `None` when the record did not supply it.
    ///
    /// The record keeps, for each output it supplies, every outpoint spent on the way from an output the backend
    /// listed. The own transactions after the last such listed outpoint are those the backend does not list yet; the
    /// ones before it are known to the backend and are not counted from the record.
    pub(crate) fn own_chain(&self, unspent: &UnspentInfo) -> Option<OwnChain> {
        let key: CachedUnspentInfo = unspent.clone().into();
        let spent_on_the_way = self.output_to_input_map.get(&key)?;
        let root_keys: Vec<&CachedUnspentInfo> = spent_on_the_way
            .iter()
            .filter(|spent| self.chain.listed.contains_key(&spent.outpoint))
            .collect();
        let roots: Vec<(OutPoint, UnspentConfirmation)> = root_keys
            .iter()
            .filter_map(|root| {
                self.chain
                    .listed
                    .get(&root.outpoint)
                    .map(|state| (root.outpoint, *state))
            })
            .collect();
        let mut txs = HashSet::from([unspent.outpoint.hash]);
        if !roots.is_empty() {
            // The outpoints the backend knows of: the listed roots and everything spent before them (the record keeps
            // that whole list for each output it holds).
            let mut known: HashSet<OutPoint> = root_keys.iter().map(|root| root.outpoint).collect();
            for root in &root_keys {
                if let Some(before) = self.output_to_input_map.get(*root) {
                    known.extend(before.iter().map(|earlier| earlier.outpoint));
                }
            }
            txs.extend(
                spent_on_the_way
                    .iter()
                    .filter(|spent| self.output_to_input_map.contains_key(*spent) && !known.contains(&spent.outpoint))
                    .map(|spent| spent.outpoint.hash),
            );
        }
        Some(OwnChain { txs, roots })
    }

    /// The own transactions before the transaction `txid` on its chain, as far as the record shows them.
    fn own_ancestors_of(&self, txid: &H256) -> HashSet<H256> {
        self.output_to_input_map
            .iter()
            .filter(|(output, _)| output.outpoint.hash == *txid)
            .flat_map(|(_, spent)| spent.iter())
            .filter(|spent| self.output_to_input_map.contains_key(*spent))
            .map(|spent| spent.outpoint.hash)
            .collect()
    }

    /// Whether the transactions `txids` all lie on one chain of own transactions, by the record.
    pub(crate) fn on_one_own_chain(&self, txids: &[H256]) -> bool {
        let ancestors: Vec<HashSet<H256>> = txids.iter().map(|txid| self.own_ancestors_of(txid)).collect();
        txids.iter().enumerate().all(|(i, a)| {
            txids
                .iter()
                .enumerate()
                .skip(i + 1)
                .all(|(j, b)| ancestors[j].contains(a) || ancestors[i].contains(b))
        })
    }

    /// The number of unconfirmed ancestors of `unspent` that the coin already holds (the answers of the last check,
    /// else the own record), `None` when it holds none. It sends no request.
    pub(crate) fn known_ancestor_count(&self, unspent: &UnspentInfo) -> Option<u64> {
        match self.chain.answers.get(&unspent.outpoint.hash) {
            Some(Ancestry::Count(count)) => return Some(*count),
            Some(Ancestry::Set(set)) => return Some(set.len() as u64),
            Some(Ancestry::Confirmed) => return Some(0),
            Some(Ancestry::Unknown) | None => (),
        }
        self.own_chain(unspent).map(|chain| chain.txs.len() as u64)
    }
}

/// The outputs a send of `needed` satoshis takes from the listing `unspents` (in spending order) that are not
/// confirmed: the builder takes the listed outputs in order until the amount is covered.
fn unconfirmed_outputs_spent(unspents: &[UnspentInfo], needed: u64) -> Vec<UnspentInfo> {
    let mut covered = 0u64;
    let mut spent = Vec::new();
    for unspent in unspents {
        if covered >= needed {
            break;
        }
        covered = covered.saturating_add(unspent.value);
        if unspent.confirmation != UnspentConfirmation::Confirmed {
            spent.push(unspent.clone());
        }
    }
    spent
}

/// How `A` was found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MeasureSource {
    /// No output to spend is unconfirmed; nothing was asked.
    AllConfirmed,
    /// The backend's answers (or the answers kept from the last check).
    Backend,
    /// The backend could not tell; only the own record was counted.
    OwnRecord,
}

/// `A` and how it was found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Measured {
    pub(crate) ancestors: u64,
    pub(crate) source: MeasureSource,
}

/// `A` for the outputs `inputs` a send of the coin would spend, from the address `address`. Only the ones that are
/// not confirmed are measured; when there are none, nothing is asked. `record` is the coin's recently-spent record,
/// whose guard the caller holds.
///
/// The distinct unconfirmed transactions in the union of the ancestor sets of the spent outputs are counted where the
/// backend names them (Electrum). A native daemon gives counts only: their sum is a safe upper bound, and it is used,
/// unless the outputs lie on one chain of own transactions, where the largest count is exact.
pub(crate) async fn measure_ancestors(
    coin: &UtxoCoinFields,
    record: &mut RecentlySpentOutPoints,
    address: &Address,
    inputs: &[UnspentInfo],
) -> Measured {
    let pending: Vec<&UnspentInfo> = inputs
        .iter()
        .filter(|unspent| unspent.confirmation != UnspentConfirmation::Confirmed)
        .collect();
    if pending.is_empty() {
        return Measured {
            ancestors: 0,
            source: MeasureSource::AllConfirmed,
        };
    }
    let height = date_answers(coin, record).await;
    let measured = count_ancestors(coin, record, address, &pending, true).await;
    if height.is_none() {
        // Answers that no block height dates are not kept.
        record.chain.answers.clear();
    }
    measured
}

/// Asks the block height, which it returns, and drops the kept answers of the backend that were given at another height
/// or before an own send.
async fn date_answers(coin: &UtxoCoinFields, record: &mut RecentlySpentOutPoints) -> Option<u64> {
    let height = coin.rpc_client.get_block_count().compat().await.ok();
    let tag = height.map(|height| (height, record.chain.own_sends));
    if tag.is_none() || tag != record.chain.answers_tag {
        record.chain.answers.clear();
        record.chain.answers_tag = tag;
    }
    height
}

/// `A` for the unconfirmed outputs `pending`, from the kept answers and, with `ask`, from the backend where they are
/// missing (see [`measure_ancestors`]).
async fn count_ancestors(
    coin: &UtxoCoinFields,
    record: &mut RecentlySpentOutPoints,
    address: &Address,
    pending: &[&UnspentInfo],
    ask: bool,
) -> Measured {
    let known = match &coin.rpc_client {
        // A daemon's error is kept as an answer, so nothing is missing once it was asked.
        UtxoRpcClientEnum::Native(native) => native_ancestors(native, record, pending).await,
        UtxoRpcClientEnum::Electrum(electrum) => {
            electrum_ancestors(coin, electrum, record, address, pending, ask).await
        },
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => None,
    };
    match known {
        Some(ancestors) => Measured {
            ancestors,
            source: MeasureSource::Backend,
        },
        None => {
            let own: HashSet<H256> = pending
                .iter()
                .filter_map(|unspent| record.own_chain(unspent))
                .flat_map(|chain| chain.txs)
                .collect();
            Measured {
                ancestors: own.len() as u64,
                source: MeasureSource::OwnRecord,
            }
        },
    }
}

/// `A` from a native daemon's `getmempoolentry` counts, `None` when one of them is not known.
async fn native_ancestors(
    native: &NativeClient,
    record: &mut RecentlySpentOutPoints,
    pending: &[&UnspentInfo],
) -> Option<u64> {
    let mut txids: Vec<H256> = Vec::new();
    for unspent in pending {
        if !txids.contains(&unspent.outpoint.hash) {
            txids.push(unspent.outpoint.hash);
        }
    }
    let to_ask: Vec<H256> = txids
        .iter()
        .filter(|txid| !record.chain.answers.contains_key(*txid))
        .copied()
        .collect();
    let answers = futures::future::join_all(to_ask.iter().map(|txid| {
        let txid_json: H256Json = txid.reversed().into();
        async move { native.get_mempool_entry(&txid_json).compat().await }
    }))
    .await;
    for (txid, answer) in to_ask.into_iter().zip(answers) {
        let ancestry = match answer {
            Ok(entry) => entry.ancestorcount.map_or(Ancestry::Unknown, Ancestry::Count),
            Err(e) if is_not_in_mempool_error(&e) => Ancestry::Confirmed,
            Err(_) => Ancestry::Unknown,
        };
        record.chain.answers.insert(txid, ancestry);
    }
    let mut counted = Vec::new();
    let mut counts = Vec::new();
    for txid in &txids {
        match record.chain.answers.get(txid)? {
            Ancestry::Count(count) => {
                counted.push(*txid);
                counts.push(*count);
            },
            Ancestry::Confirmed => (),
            Ancestry::Set(set) => {
                counted.push(*txid);
                counts.push(set.len() as u64);
            },
            Ancestry::Unknown => return None,
        }
    }
    if counts.len() <= 1 || record.on_one_own_chain(&counted) {
        Some(counts.into_iter().max().unwrap_or(0))
    } else {
        Some(counts.into_iter().fold(0u64, u64::saturating_add))
    }
}

/// `A` from the Electrum server's mempool lists of the address, `None` when the server cannot tell, or when an answer
/// is missing and `ask` is not set.
async fn electrum_ancestors(
    coin: &UtxoCoinFields,
    electrum: &ElectrumClient,
    record: &mut RecentlySpentOutPoints,
    address: &Address,
    pending: &[&UnspentInfo],
    ask: bool,
) -> Option<u64> {
    // The transactions whose ancestry is asked: those of the spent outputs the server lists, and for an output the
    // record supplied, the transactions of the chain's listed roots that are not confirmed.
    let mut wanted: Vec<H256> = Vec::new();
    let mut own: HashSet<H256> = HashSet::new();
    for unspent in pending {
        match record.own_chain(unspent) {
            Some(chain) => {
                own.extend(chain.txs.iter().copied());
                for (root, state) in chain.roots {
                    if state != UnspentConfirmation::Confirmed {
                        wanted.push(root.hash);
                    }
                }
            },
            None => wanted.push(unspent.outpoint.hash),
        }
    }
    let mut union: HashSet<H256> = own;
    let missing: Vec<H256> = wanted
        .iter()
        .filter(|txid| !record.chain.answers.contains_key(*txid))
        .copied()
        .collect();
    if !missing.is_empty() {
        if !ask {
            return None;
        }
        let mut hashes = vec![hex::encode(electrum_script_hash(&super::output_script(
            address,
            ScriptType::P2PKH,
        )))];
        if let Some((_, p2pk_script)) = electrum_p2pk_lookup(coin, address) {
            hashes.push(hex::encode(electrum_script_hash(&p2pk_script)));
        }
        let mempool: HashMap<H256, i64> = match electrum.scripthash_get_mempool_batch(hashes).compat().await {
            Ok(lists) => lists
                .into_iter()
                .flatten()
                .map(|entry| (entry.tx_hash.reversed().into(), entry.height))
                .collect(),
            Err(e) => {
                warn!(
                    "{}: the waiting transactions of the address could not be read: {}",
                    coin.conf.ticker, e
                );
                return None;
            },
        };
        read_raw_txs(electrum, record, &mempool, &missing).await;
        let mut memo: HashMap<H256, Ancestry> = HashMap::new();
        for txid in &missing {
            let ancestry = server_ancestry(txid, &mempool, &record.chain.raw_txs, &mut memo, 0);
            record.chain.answers.insert(*txid, ancestry);
        }
    }
    for txid in &wanted {
        match record.chain.answers.get(txid)? {
            Ancestry::Set(set) => union.extend(set.iter().copied()),
            Ancestry::Count(_) | Ancestry::Unknown => return None,
            Ancestry::Confirmed => (),
        }
    }
    Some(union.len() as u64)
}

/// Reads the serialized transactions the ancestry of `txids` needs: those of the mempool list with height `-1`,
/// reached through their inputs, in one batch per step. Kept by id, as they never change.
async fn read_raw_txs(
    electrum: &ElectrumClient,
    record: &mut RecentlySpentOutPoints,
    mempool: &HashMap<H256, i64>,
    txids: &[H256],
) {
    let mut frontier: Vec<H256> = txids.to_vec();
    let mut seen: HashSet<H256> = HashSet::new();
    while !frontier.is_empty() {
        let to_read: Vec<H256> = frontier
            .iter()
            .filter(|txid| mempool.get(*txid) == Some(&-1) && seen.insert(**txid))
            .copied()
            .collect();
        let unread: Vec<H256> = to_read
            .iter()
            .filter(|txid| !record.chain.raw_txs.contains_key(*txid))
            .copied()
            .collect();
        if !unread.is_empty() {
            let ids: Vec<H256Json> = unread.iter().map(|txid| txid.reversed().into()).collect();
            if let Ok(raw) = electrum.blockchain_transaction_get_batch(ids).compat().await {
                if record.chain.raw_txs.len() + raw.len() > RAW_TX_CACHE_CAP {
                    record.chain.raw_txs.clear();
                }
                for (txid, bytes) in unread.iter().zip(raw) {
                    if let Ok(tx) = read_utxo_tx(&bytes.0) {
                        let spent = tx.inputs.iter().map(|input| input.previous_output).collect();
                        record.chain.raw_txs.insert(*txid, spent);
                    }
                }
            }
        }
        frontier = to_read
            .iter()
            .filter_map(|txid| record.chain.raw_txs.get(txid))
            .flatten()
            .map(|spent| spent.hash)
            .filter(|parent| mempool.contains_key(parent))
            .collect();
    }
}

/// The ancestry of `txid` by the server's mempool list `mempool` of the address and the inputs `raw_txs` of its
/// transactions: a transaction of height `0` is its own only ancestor; one of height `-1` adds the ancestors of its
/// parents that the list holds.
///
/// A transaction of height `-1` that spends an output of a listed parent is a send of this wallet, and its parents
/// that the list does not hold are confirmed: every unconfirmed transaction that pays this address is in the
/// address's list, so an unlisted parent of an own send is either confirmed or not ours, and an own send spends only
/// our outputs. A transaction of height `-1` with no listed parent (a payment to us from someone else whose own
/// inputs wait for a block) is unknown: its unconfirmed parents are not on the list.
fn server_ancestry(
    txid: &H256,
    mempool: &HashMap<H256, i64>,
    raw_txs: &HashMap<H256, Vec<OutPoint>>,
    memo: &mut HashMap<H256, Ancestry>,
    depth: usize,
) -> Ancestry {
    if let Some(known) = memo.get(txid) {
        return known.clone();
    }
    // A chain longer than any node accepts is not followed further.
    const MAX_DEPTH: usize = 1_000;
    let ancestry = match mempool.get(txid) {
        None => Ancestry::Unknown,
        Some(0) => Ancestry::Set(HashSet::from([*txid])),
        Some(_) if depth >= MAX_DEPTH => Ancestry::Unknown,
        Some(_) => match raw_txs.get(txid) {
            None => Ancestry::Unknown,
            Some(spent) => {
                let mut set = HashSet::from([*txid]);
                let mut known = true;
                let mut has_listed_parent = false;
                // The parents the list does not hold add nothing (see above).
                for parent in spent
                    .iter()
                    .map(|outpoint| outpoint.hash)
                    .filter(|parent| mempool.contains_key(parent))
                {
                    has_listed_parent = true;
                    if set.contains(&parent) {
                        continue;
                    }
                    match server_ancestry(&parent, mempool, raw_txs, memo, depth + 1) {
                        Ancestry::Set(parent_set) => set.extend(parent_set),
                        _ => {
                            known = false;
                            break;
                        },
                    }
                }
                if known && has_listed_parent {
                    Ancestry::Set(set)
                } else {
                    Ancestry::Unknown
                }
            },
        },
    };
    memo.insert(*txid, ancestry.clone());
    ancestry
}

/// The check of a swap of the coin `scope.ticker`, whose sends spend the outputs of `coin` (the coin itself, or the
/// platform of an SLP token): `A` for the outputs a send of the swap's amount together with the locked amounts would
/// spend, `U` from the ledger (with the places of the swaps found unfinished at start-up that `scope` takes or counts)
/// and `N` from the request. When it allows and `request.reserve_for` is given, the places are reserved in the same
/// step. A swap that holds places through the coin already passes without a check, and a coin with the limit `0` is not
/// checked.
///
/// # Errors
///
/// The refusal when the coin's chain has no room.
pub(crate) async fn swap_chain_room<T>(
    coin: &T,
    scope: &LedgerScope,
    request: &ChainRoomRequest,
) -> Result<(), ChainRoomRefusal>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let ticker = scope.ticker.as_str();
    let fields = coin.as_ref();
    let limit = fields.conf.unconfirmed_chain_limit;
    if limit == 0 {
        return Ok(());
    }
    if let Some(uuid) = &request.reserve_for {
        if fields.chain_places.holds(uuid, ticker) {
            return Ok(());
        }
    }
    let reserve = request.reserve_for.map(|uuid| (uuid, ticker, request.places));
    let judge =
        |ancestors: u64| move |reserved: u64| chain_room_verdict(ticker, limit, ancestors, reserved, request.places);
    let listed = match active_utxo_sender_address(fields, "chain room check").await {
        Ok(sender) => match coin.get_unspent_ordered_list(&sender.address).await {
            Ok((unspents, guard)) => Some((sender.address, unspents, guard)),
            Err(e) => {
                warn!(
                    "{}: the unspent outputs could not be listed for the chain check: {}",
                    ticker, e
                );
                None
            },
        },
        Err(e) => {
            warn!("{}: no sender address for the chain check: {}", ticker, e);
            None
        },
    };
    match listed {
        Some((address, unspents, mut guard)) => {
            // An amount that has no satoshi value measures every listed output.
            let needed = sat_from_big_decimal(&(&request.amount + &request.locked), fields.decimals)
                .unwrap_or(u64::MAX)
                .max(1);
            let spent = unconfirmed_outputs_spent(&unspents, needed);
            let measured = measure_ancestors(fields, &mut guard, &address, &spent).await;
            fields
                .chain_places
                .judge_and_reserve(scope, judge(measured.ancestors), reserve)
        },
        // Nothing is known of the outputs to spend, and the record shows none of them: `A` is 0.
        None => {
            let _guard = fields.recently_spent_outpoints.lock().await;
            fields.chain_places.judge_and_reserve(scope, judge(0), reserve)
        },
    }
}

/// The check of a withdraw of the coin `scope.ticker` whose transaction spends `inputs` of `fields` (the coin
/// itself, or the platform of an SLP token) from `address`: `A` for those inputs, `U` the places of running swaps and
/// of the swaps found unfinished at start-up that `scope` takes (they are entered into the ledger first) or counts, and
/// `N` 1. Nothing is reserved. `record` is the recently-spent record of `fields`, whose guard the caller holds.
///
/// # Errors
///
/// The refusal when the coin's chain has no room.
pub(crate) async fn withdraw_chain_room(
    fields: &UtxoCoinFields,
    scope: &LedgerScope,
    record: &mut RecentlySpentOutPoints,
    address: &Address,
    inputs: &[UnspentInfo],
) -> Result<(), ChainRoomRefusal> {
    let limit = fields.conf.unconfirmed_chain_limit;
    if limit == 0 {
        return Ok(());
    }
    let reserved = fields.chain_places.reserved_with_pending(scope);
    let measured = measure_ancestors(fields, record, address, inputs).await;
    chain_room_verdict(&scope.ticker, limit, measured.ancestors, reserved, 1)
}

/// [`crate::MmCoin::reserve_chain_places`] of the coin `ticker` whose sends spend the outputs of `fields`.
pub(crate) fn reserve_chain_places(fields: &UtxoCoinFields, ticker: &str, uuid: SwapKey, places: u32) {
    if fields.conf.unconfirmed_chain_limit != 0 {
        fields.chain_places.reserve(uuid, ticker, places);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "chain_room_tests.rs"]
mod chain_room_tests;
