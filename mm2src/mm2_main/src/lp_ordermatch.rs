/******************************************************************************
 * Copyright © 2014-2019 The SuperNET Developers.                             *
 *                                                                            *
 * See the AUTHORS, DEVELOPER-AGREEMENT and LICENSE files at                  *
 * the top-level directory of this distribution for the individual copyright  *
 * holder information and the developer policies on copyright and licensing.  *
 *                                                                            *
 * Unless otherwise agreed in a custom licensing agreement, no part of the    *
 * SuperNET software, including this file may be copied, modified, propagated *
 * or distributed except according to the terms contained in the LICENSE file *
 *                                                                            *
 * Removal or modification of this copyright notice is prohibited.            *
 *                                                                            *
 ******************************************************************************/

//
//  lp_ordermatch.rs
//  marketmaker
//

use async_trait::async_trait;
use best_orders::BestOrdersAction;
use blake2::digest::{Update, VariableOutput};
use blake2::Blake2bVar;
use coins::utxo::UtxoAddressFormat;
use coins::{coin_conf, find_pair, lp_coinfind, BalanceTradeFeeUpdatedHandler, CoinProtocol, FeeApproxStage,
            MmCoinEnum, ReadMode};
use common::executor::{spawn, Timer};
use common::log::{error, LogOnError};
use common::mm_number::{BigDecimal, BigRational, Fraction, MmNumber, MmNumberMultiRepr, RenderedDecimal};
use common::time_cache::TimeCache;
use common::{bits256, log, new_uuid, now_ms, HttpStatusCode};
use crypto::privkey::SerializableSecp256k1Keypair;
use crypto::CryptoCtx;
use derive_more::Display;
use futures::channel::mpsc::{unbounded, TryRecvError, UnboundedReceiver, UnboundedSender};
#[cfg(test)] use futures::channel::oneshot;
use futures::{compat::Future01CompatExt, lock::Mutex as AsyncMutex, StreamExt, TryFutureExt};
use hash256_std_hasher::Hash256StdHasher;
use hash_db::Hasher;
use http::{Response, StatusCode};
use keys::{AddressFormat, KeyPair};
use mm2_core::mm_ctx::{from_ctx, MmArc, MmWeak};
use mm2_err_handle::prelude::*;
use mm2_event_stream::StreamerId;
use mm2_metrics::MetricsWeak;
use mm2_p2p::{decode_signed, encode_and_sign, encode_message, pub_sub_topic, TopicPrefix, TOPIC_SEPARATOR};
#[cfg(test)] use mocktopus::macros::*;
use num_traits::identities::Zero;
use parking_lot::{Mutex as PaMutex, RwLock as PaRwLock};
use rpc::v1::types::H256 as H256Json;
use serde_json::{self as json, Value as Json};
use sp_trie::{delta_trie_root, MemoryDB, Trie, TrieConfiguration, TrieDB, TrieDBMut, TrieHash, TrieMut};
use std::collections::hash_map::{Entry, HashMap};
use std::collections::{BTreeSet, HashSet};
use std::convert::TryInto;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use timed_map::TimedMap;
use trie_db::NodeCodec as NodeCodecT;
use uuid::Uuid;

use crate::mm2::lp_network::{broadcast_p2p_msg_with_priority, connected_relays, relay_queue_signal,
                             relay_queue_signal_count, request_any_relay, request_one_peer, subscribe_to_topic,
                             Libp2pPeerId, P2PRequest};
use crate::mm2::lp_swap::{calc_max_maker_vol, check_balance_for_maker_swap, check_balance_for_taker_swap,
                          check_other_coin_balance_for_swap, insert_new_swap_to_db, is_pubkey_banned,
                          lp_atomic_locktime, run_maker_swap, run_taker_swap,
                          swap_versioning::{SwapVersion, TPU_SWAP_VERSION},
                          AtomicLocktimeVersion, MakerSwap, RunMakerSwapInput, RunTakerSwapInput,
                          SwapConfirmationsSettings, TakerSwap};

pub use best_orders::{best_orders_rpc, best_orders_rpc_v2};
use maker_balance_watch::{start_maker_balance_watch, BalanceWatches};
use my_orders_storage::{complete_conversion_in_history, delete_active_taker_order_with_retry, delete_my_maker_order,
                        delete_my_taker_order, maker_restore_skips_cancelled, removal_recorded_in_history,
                        replace_taker_record_by_maker_record, retry_leftover_deletions, save_conversion_in_history,
                        save_my_new_maker_order, save_my_new_taker_order, ActiveRecord, MyActiveOrders,
                        MyOrdersFilteringHistory, MyOrdersHistory, MyOrdersStorage, TakerConversions};
use order_write_gate::{OrderWriteGate, PublishedState, RemovedMakerOrder};
pub use orderbook_depth::{orderbook_depth_core, orderbook_depth_rpc};
pub use orderbook_rpc::{orderbook_rpc, orderbook_rpc_v2};

cfg_wasm32! {
    use mm2_db::indexed_db::{ConstructibleDb, DbLocked};
    use ordermatch_wasm_db::{InitDbResult, OrdermatchDb};

    pub type OrdermatchDbLocked<'a> = DbLocked<'a, OrdermatchDb>;
}

#[path = "lp_ordermatch/best_orders.rs"] mod best_orders;
#[path = "lp_ordermatch/capability_presentation.rs"]
mod capability_presentation;
#[path = "lp_ordermatch/lp_bot.rs"] mod lp_bot;
#[path = "lp_ordermatch/maker_balance_watch.rs"]
mod maker_balance_watch;
pub use lp_bot::{price_service, start_simple_market_maker_bot, stop_simple_market_maker_bot, TradingBotEvent};
#[cfg(test)]
pub use lp_bot::{process_price_request, StartSimpleMakerBotRequest};

#[path = "lp_ordermatch/my_orders_storage.rs"]
mod my_orders_storage;
#[path = "lp_ordermatch/new_protocol.rs"] mod new_protocol;
#[path = "lp_ordermatch/order_events.rs"]
pub(crate) mod order_events;
#[path = "lp_ordermatch/order_requests_tracker.rs"]
mod order_requests_tracker;
#[path = "lp_ordermatch/order_rpc_errors.rs"]
mod order_rpc_errors;
pub use order_rpc_errors::*;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_ordermatch/order_rpc_tests.rs"]
pub(crate) mod order_rpc_tests;
#[path = "lp_ordermatch/order_write_gate.rs"]
mod order_write_gate;
#[path = "lp_ordermatch/orderbook_depth.rs"] mod orderbook_depth;
#[path = "lp_ordermatch/orderbook_events.rs"]
pub(crate) mod orderbook_events;
#[path = "lp_ordermatch/orderbook_rpc.rs"] mod orderbook_rpc;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "ordermatch_tests.rs"]
pub mod ordermatch_tests;

#[cfg(target_arch = "wasm32")]
#[path = "lp_ordermatch/ordermatch_wasm_db.rs"]
mod ordermatch_wasm_db;

#[path = "lp_ordermatch/ordermatch_types.rs"]
mod ordermatch_types;
pub use ordermatch_types::*;

#[path = "lp_ordermatch/maker_outbox.rs"] mod maker_outbox;
pub(crate) use maker_outbox::*;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_ordermatch/maker_outbox_lab_tests.rs"]
mod maker_outbox_lab_tests;

#[path = "lp_ordermatch/ordermatch_orderbook.rs"]
mod ordermatch_orderbook;
pub use ordermatch_orderbook::*;

#[path = "lp_ordermatch/sync_answer_deferral.rs"]
mod sync_answer_deferral;
pub(crate) use sync_answer_deferral::{answer_orderbook_request, answer_sync_request, register_keep_alive_handling,
                                      sync_answer_deferral_ms, sync_request_alternate_relay, sync_request_retry_ms,
                                      wait_until_applied, SyncAnswerDeferral, SyncAnswerReply, SyncInFlight};

#[path = "lp_ordermatch/mismatch_watch.rs"] mod mismatch_watch;
pub(crate) use mismatch_watch::{MismatchWatch, SkipCounts, WatchGuard};

#[path = "lp_ordermatch/sync_log.rs"] mod sync_log;
pub(crate) use sync_log::{classify_sync_request, debug_enabled, pairs_label, AltEvent, AltReason, AnswerClass,
                          AnswerEvent, AnswerPath, AtOnce, Attempt, RequestEvent, SyncLog};

#[path = "lp_ordermatch/ordermatch_trading.rs"]
mod ordermatch_trading;
pub use ordermatch_trading::*;

#[path = "lp_ordermatch/claim_fee_minimum.rs"]
mod claim_fee_minimum;
pub(crate) use claim_fee_minimum::{maker_min_for_check, order_claim_fee_limit, ClaimFeeMinimum};

#[path = "lp_ordermatch/failed_read_keep.rs"]
mod failed_read_keep;
pub(crate) use failed_read_keep::FailedReadKeep;

#[path = "lp_ordermatch/evidence_pause.rs"] mod evidence_pause;
#[cfg(test)]
pub(crate) use evidence_pause::PAUSE_JUDGE_TIMEOUT_SECS;
pub(crate) use evidence_pause::{converted_maker_order_starts_paused, new_maker_order_starts_paused, order_pair,
                                pair_not_ready, refresh_maker_pauses, taker_refusal_text, EvidencePause, OwnOrder};
#[path = "lp_ordermatch/chain_pause.rs"] mod chain_pause;
#[cfg(test)] pub(crate) use chain_pause::locked_of;
pub(crate) use chain_pause::{add_new_maker_order, pair_is_paused, paused_reason, refresh_chain_pause, ChainPause};

pub const ORDERBOOK_PREFIX: TopicPrefix = "orbk";
#[cfg(not(test))]
pub const MIN_ORDER_KEEP_ALIVE_INTERVAL: u64 = 30;
#[cfg(test)]
pub const MIN_ORDER_KEEP_ALIVE_INTERVAL: u64 = 5;
const MAKER_ORDER_TIMEOUT: u64 = MIN_ORDER_KEEP_ALIVE_INTERVAL * 3;
const TAKER_ORDER_TIMEOUT: u64 = 30;
const ORDER_MATCH_TIMEOUT: u64 = 30;
const ORDERBOOK_REQUESTING_TIMEOUT: u64 = MIN_ORDER_KEEP_ALIVE_INTERVAL * 2;
const MAX_ORDERS_NUMBER_IN_ORDERBOOK_RESPONSE: usize = 1000;
#[cfg(not(test))]
const TRIE_STATE_HISTORY_TIMEOUT: u64 = 14400;
#[cfg(test)]
const TRIE_STATE_HISTORY_TIMEOUT: u64 = 3;
#[cfg(not(test))]
const TRIE_ORDER_HISTORY_TIMEOUT: u64 = 300;
#[cfg(test)]
const TRIE_ORDER_HISTORY_TIMEOUT: u64 = 3;

/// Alphabetically ordered orderbook pair
type AlbOrderedOrderbookPair = String;
type PubkeyOrders = Vec<(Uuid, OrderbookP2PItem)>;

pub type OrdermatchInitResult<T> = Result<T, MmError<OrdermatchInitError>>;

#[derive(Debug, Deserialize, Display, Serialize)]
pub enum OrdermatchInitError {
    #[display(fmt = "Error deserializing '{}' config field: {}", field, error)]
    ErrorDeserializingConfig {
        field: String,
        error: String,
    },
    Internal(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CancelAllOrdersResponse {
    cancelled: Vec<Uuid>,
    currently_matching: Vec<Uuid>,
}

/// The request of `cancel_all_orders`: the members the legacy form takes inline, `{"cancel_by": ...}`.
#[derive(Deserialize)]
pub struct CancelAllOrdersReq {
    pub cancel_by: CancelBy,
}

/// The failures of `cancel_all_orders`. The cancellation of any `cancel_by` (all orders, one pair, one coin) cannot
/// fail once the node's order-matching context is had, and an unknown pair or coin cancels nothing and is no failure.
#[derive(Debug, Deserialize, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum CancelAllOrdersError {
    /// The order-matching context of the node could not be obtained. The payload is the whole text.
    #[display(fmt = "{}", _0)]
    InternalError(String),
}

impl HttpStatusCode for CancelAllOrdersError {
    fn status_code(&self) -> StatusCode {
        match self {
            CancelAllOrdersError::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Wrapper around `TimedMap` that enriches the flat maker-order store with:
///
///  * **Per-order TTL** via `TimedMap::insert_expirable_unchecked` — orders with
///    `timeout_in_minutes` are evicted automatically.
///  * **Ticker tracking** (`order_tickers`, `count_by_tickers`) — enables
///    fast "does this coin have active maker orders?" queries without iterating
///    all orders.
///
/// Call [`MakerOrdersContext::drop_expired`] periodically (e.g. in
/// `lp_ordermatch_loop`) to collect and cancel orders whose TTL has elapsed.
pub struct MakerOrdersContext {
    orders: TimedMap<Uuid, Arc<AsyncMutex<MakerOrder>>>,
    /// uuid → base ticker, for reverse lookup on removal.
    order_tickers: HashMap<Uuid, String>,
    /// base ticker → count of active orders for that ticker.
    count_by_tickers: HashMap<String, usize>,
    /// The balance watches of the base coins that have active orders (CRD ch.60 R60.4.5).
    balance_watches: BalanceWatches,
    /// The write gate of each order (CRD ch.12 R7b). The entry of a removed order stays while a writer still
    /// holds its gate, so the mark of the removal is not lost to a late writer.
    write_gates: HashMap<Uuid, Arc<OrderWriteGate>>,
    /// The orders whose gate was marked removed and is not dropped from `write_gates` yet.
    removed_gates: Vec<Uuid>,
}

impl MakerOrdersContext {
    fn new() -> Self {
        MakerOrdersContext {
            orders: TimedMap::new(),
            order_tickers: HashMap::new(),
            count_by_tickers: HashMap::new(),
            balance_watches: BalanceWatches::default(),
            write_gates: HashMap::new(),
            removed_gates: Vec::new(),
        }
    }

    /// Drops the gates of removed orders that no writer holds any more. Only the recorded removals are looked at,
    /// so the cost does not grow with the number of orders.
    fn sweep_write_gates(&mut self) {
        let write_gates = &mut self.write_gates;
        self.removed_gates.retain(|uuid| {
            let released = match write_gates.get(uuid) {
                // A new order may have taken the uuid since: its gate is live and stays.
                Some(gate) if gate.is_removed() => Arc::strong_count(gate) == 1,
                Some(_) => true,
                None => true,
            };
            if released {
                if write_gates.get(uuid).is_some_and(|gate| gate.is_removed()) {
                    write_gates.remove(uuid);
                }
                return false;
            }
            true
        });
    }

    /// The write gate of an order that leaves the container, marked as removed in the same step: no writer
    /// publishes a state of the order from now on.
    fn retire_write_gate(&mut self, uuid: Uuid) -> Arc<OrderWriteGate> {
        let gate = self.write_gates.entry(uuid).or_default().clone();
        gate.mark_removed();
        self.removed_gates.push(uuid);
        gate
    }

    /// Gives `uuid` a new write gate.
    fn new_write_gate(&mut self, uuid: Uuid) {
        self.sweep_write_gates();
        self.write_gates.insert(uuid, Arc::new(OrderWriteGate::default()));
    }

    /// The write gate of an order that is in the container, `None` for one that is not.
    pub(crate) fn live_write_gate(&self, uuid: &Uuid) -> Option<Arc<OrderWriteGate>> {
        if !self.orders.contains_key(uuid) {
            return None;
        }
        self.write_gates.get(uuid).cloned()
    }

    /// Counts one order less for `ticker`; the last order of a base coin ends that coin's balance watch.
    fn decrement_ticker_count(&mut self, ticker: &str) {
        if let Some(count) = self.count_by_tickers.get_mut(ticker) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.balance_watches.stop(ticker);
            }
        }
    }

    /// Insert a maker order.  If `timeout_in_minutes` is set the entry will
    /// expire after that many minutes; otherwise it lives until explicitly
    /// removed.
    pub fn add_order(&mut self, order: &MakerOrder, order_arc: Arc<AsyncMutex<MakerOrder>>) {
        let uuid = order.uuid;
        let ticker = order.base.clone();

        if let Some(t) = order.timeout_in_minutes {
            self.orders
                .insert_expirable_unchecked(uuid, order_arc, Duration::from_secs(u64::from(t) * 60));
        } else {
            self.orders.insert_constant_unchecked(uuid, order_arc);
        }

        self.order_tickers.insert(uuid, ticker.clone());
        *self.count_by_tickers.entry(ticker).or_insert(0) += 1;
        self.new_write_gate(uuid);
    }

    /// Remove an order by UUID.  Returns the `Arc<AsyncMutex<MakerOrder>>` if it
    /// was present, whether its own timeout has elapsed or not: an expired order
    /// stays in the container until it is removed here or collected by
    /// [`MakerOrdersContext::drop_expired`], whichever comes first.
    pub fn remove_order(&mut self, uuid: &Uuid) -> Option<Arc<AsyncMutex<MakerOrder>>> {
        self.remove_order_with_gate(uuid).map(|(order, _)| order)
    }

    /// Like [`MakerOrdersContext::remove_order`], and also returns the order's write gate, which is marked as
    /// removed in the same step (see [`RemovedMakerOrder::take_out`]). An expired order that is still in the container
    /// is returned like any other: the lookups no longer find it, but the caller may have found it before, and once it
    /// has left the container nothing else would cancel it.
    pub(crate) fn remove_order_with_gate(
        &mut self,
        uuid: &Uuid,
    ) -> Option<(Arc<AsyncMutex<MakerOrder>>, Arc<OrderWriteGate>)> {
        self.sweep_write_gates();
        let removed = self.orders.remove_unchecked(uuid)?;
        if let Some(ticker) = self.order_tickers.remove(uuid) {
            self.decrement_ticker_count(&ticker);
        }
        let gate = self.retire_write_gate(*uuid);
        Some((removed, gate))
    }

    /// Get an order by UUID (returns a clone of the `Arc`).
    pub fn get_order(&self, uuid: &Uuid) -> Option<Arc<AsyncMutex<MakerOrder>>> { self.orders.get(uuid).cloned() }

    /// Check whether an order is present.
    pub fn contains_key(&self, uuid: &Uuid) -> bool { self.orders.contains_key(uuid) }

    /// Returns true if there is at least one active maker order for `ticker`.
    pub fn coin_has_active_maker_orders(&self, ticker: &str) -> bool {
        self.count_by_tickers.get(ticker).copied() > Some(0)
    }

    /// Clone the entire order map (snapshot for iteration without holding the
    /// lock).
    pub fn clone_orders(&self) -> HashMap<Uuid, Arc<AsyncMutex<MakerOrder>>> {
        self.orders.clone().into_iter().collect()
    }

    /// Insert a pre-wrapped order directly (used for taker→maker conversion and
    /// kick-start where we already have the Arc).
    pub fn insert_raw(
        &mut self,
        uuid: Uuid,
        ticker: String,
        order_arc: Arc<AsyncMutex<MakerOrder>>,
        timeout_in_minutes: Option<u16>,
    ) {
        if let Some(t) = timeout_in_minutes {
            self.orders
                .insert_expirable_unchecked(uuid, order_arc, Duration::from_secs(u64::from(t) * 60));
        } else {
            self.orders.insert_constant_unchecked(uuid, order_arc);
        }
        self.order_tickers.insert(uuid, ticker.clone());
        *self.count_by_tickers.entry(ticker).or_insert(0) += 1;
        self.new_write_gate(uuid);
    }

    /// Collect all expired orders (those whose TTL has elapsed) and clean up
    /// ticker tracking.  Returns the expired entries for the caller to handle
    /// cancellation / P2P notification. The write gate of each is returned with it, marked as removed in the same
    /// step (see [`RemovedMakerOrder::already_dropped`]).
    pub(crate) fn drop_expired(&mut self) -> Vec<(Uuid, Arc<AsyncMutex<MakerOrder>>, Arc<OrderWriteGate>)> {
        let expired = self.orders.drop_expired_entries();
        let mut dropped = Vec::with_capacity(expired.len());
        for (uuid, order) in expired {
            if let Some(ticker) = self.order_tickers.remove(&uuid) {
                self.decrement_ticker_count(&ticker);
            }
            let gate = self.retire_write_gate(uuid);
            dropped.push((uuid, order, gate));
        }
        dropped
    }

    /// Iterate over all order UUIDs.
    pub fn keys(&self) -> Vec<Uuid> { self.orders.keys() }

    /// Number of active orders.
    pub fn len(&self) -> usize { self.orders.len() }

    /// Whether there are no active orders.
    pub fn is_empty(&self) -> bool { self.orders.is_empty() }

    /// Iterate over all (uuid, order_arc) pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&Uuid, &Arc<AsyncMutex<MakerOrder>>)> { self.orders.iter() }
}

impl Default for MakerOrdersContext {
    fn default() -> Self { Self::new() }
}

pub(crate) struct OrdermatchContext {
    pub maker_orders_ctx: PaMutex<MakerOrdersContext>,
    pub my_taker_orders: AsyncMutex<HashMap<Uuid, TakerOrder>>,
    pub orderbook: PaMutex<Orderbook>,
    /// Trie data store extracted from `Orderbook` to reduce contention.
    pub trie_store: Arc<PaMutex<TrieStore>>,
    /// The liveness instants of the pairs of other makers (CRD ch.32 R-GH14), shared with the trie store.
    pub pair_liveness: Arc<PairLiveness>,
    /// The watch behind the DEBUG tail of the trigger (b) line of CRD ch.32 R-Q5d (logging is left to the
    /// implementation, R36), shared with the trie store.
    pub mismatch_watch: Arc<MismatchWatch>,
    /// Sender to enqueue trie mutations for background application.
    pub trie_ops_tx: UnboundedSender<Vec<TrieOp>>,
    /// Tracks which orderbook topics we are subscribed to, separate from the order index.
    pub orderbook_subscriptions: PaRwLock<HashMap<String, OrderbookRequestingState>>,
    /// Own synchronization requests in flight and the peers' requests parked behind them (CRD ch.32 R-Q5b).
    pub sync_answer_deferral: SyncAnswerDeferral,
    /// The counters behind the summary line of the order-book synchronization logging (logging is left to the
    /// implementation, CRD ch.32 R36).
    pub sync_log: SyncLog,
    /// The map from coin original ticker to the orderbook ticker
    /// It is used to share the same orderbooks for concurrently activated coins with different protocols
    /// E.g. BTC and BTC-Segwit
    pub orderbook_tickers: HashMap<String, String>,
    /// The map from orderbook ticker to original tickers having it in the config
    pub original_tickers: HashMap<String, HashSet<String>>,
    /// Pending MakerReserved messages for a specific TakerOrder UUID
    /// Used to select a trade with the best price upon matching
    pending_maker_reserved: AsyncMutex<HashMap<Uuid, Vec<MakerReserved>>>,
    /// The outbox of the maker-order messages of this node (CRD ch.32 §32.9B R-MP1).
    pub maker_outbox: MakerOutbox,
    /// The own orders of coins this build cannot trade: kept, never announced or matched (CRD ch.60 R60.6.5).
    pub(crate) untradable_orders: PaMutex<UntradableOrders>,
    /// The saved maker orders restored at startup whose coins' minimum trading volume has not been applied to them
    /// yet; the check waits until both coins of the order are active (the coins are not active at the restore).
    pub(crate) saved_floor_pending: PaMutex<HashSet<Uuid>>,
    /// The taker orders whose conversion to a maker order waits for another attempt, and the records that such a
    /// conversion or the end of a taker order has left behind. See [`TakerConversions`] for the rules.
    pub(crate) taker_conversions: PaMutex<TakerConversions>,
    /// The coins whose swap evidence is not available now and the pairs of the own maker orders that are paused for
    /// them (maintainer decision of 2026-11-25/26 under CRD ch.51 R100).
    pub(crate) evidence_pause: PaMutex<EvidencePause>,
    /// The last judgement of the room the own maker orders have in the wallet's chains of unconfirmed transactions, and
    /// the pairs that are paused because none of their orders has room (maintainer decisions of 2026-12-14 and
    /// 2026-12-15).
    pub(crate) chain_pause: PaMutex<ChainPause>,
    /// The least amounts of the coins of the own maker orders for the claim fee, and what was last published for each
    /// of these orders (plan `swap-minimum-for-claim-fee`).
    pub(crate) claim_fee_minimum: PaMutex<ClaimFeeMinimum>,
    /// The own maker orders that the step for the missing own orders keeps although their volume could not be read
    /// (CRD ch.60 R60.4.6 item 5, switch `keep_order_on_failed_read`).
    pub(crate) failed_read_keep: PaMutex<FailedReadKeep>,
    /// When the order loop's re-check last read each own maker order that stays missing from the local order book
    /// (CRD ch.35, status note of 2026-12-31 after T35.75).
    pub(crate) missing_order_reads: PaMutex<MissingOrderReads>,
    #[cfg(target_arch = "wasm32")]
    ordermatch_db: ConstructibleDb<OrdermatchDb>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl Default for OrdermatchContext {
    /// Creates a test `OrdermatchContext` with a live trie-ops channel+worker.
    /// The receiver side is spawned as a local future (requires an active async
    /// runtime or the `common::executor` threadpool).
    fn default() -> Self {
        let trie_store = TrieStore::default();
        let pair_liveness = trie_store.pair_liveness.clone();
        let mismatch_watch = trie_store.mismatch_watch.clone();
        let trie_store = Arc::new(PaMutex::new(trie_store));
        let (trie_ops_tx, trie_ops_rx) = unbounded::<Vec<TrieOp>>();
        // Drive the worker on the common executor so trie ops are applied even in
        // unit-test contexts that don't have a full MmCtx runtime.
        common::executor::spawn(run_trie_store_worker(
            trie_ops_rx,
            trie_store.clone(),
            MetricsWeak::default(),
        ));
        OrdermatchContext {
            maker_orders_ctx: Default::default(),
            my_taker_orders: Default::default(),
            orderbook: Default::default(),
            trie_store,
            pair_liveness,
            mismatch_watch,
            trie_ops_tx,
            orderbook_subscriptions: PaRwLock::new(HashMap::default()),
            sync_answer_deferral: Default::default(),
            sync_log: Default::default(),
            pending_maker_reserved: Default::default(),
            maker_outbox: Default::default(),
            untradable_orders: Default::default(),
            saved_floor_pending: Default::default(),
            taker_conversions: Default::default(),
            evidence_pause: Default::default(),
            chain_pause: Default::default(),
            claim_fee_minimum: Default::default(),
            failed_read_keep: Default::default(),
            missing_order_reads: Default::default(),
            orderbook_tickers: Default::default(),
            original_tickers: Default::default(),
        }
    }
}

pub fn init_ordermatch_context(ctx: &MmArc) -> OrdermatchInitResult<()> {
    // Helper
    #[derive(Deserialize)]
    struct CoinConf {
        coin: String,
        orderbook_ticker: Option<String>,
    }

    let coins: Vec<CoinConf> =
        json::from_value(ctx.conf["coins"].clone()).map_to_mm(|e| OrdermatchInitError::ErrorDeserializingConfig {
            field: "coins".to_owned(),
            error: e.to_string(),
        })?;
    let mut orderbook_tickers = HashMap::new();
    let mut original_tickers = HashMap::new();
    for coin in coins {
        if let Some(orderbook_ticker) = coin.orderbook_ticker {
            orderbook_tickers.insert(coin.coin.clone(), orderbook_ticker.clone());
            original_tickers
                .entry(orderbook_ticker)
                .or_insert_with(HashSet::new)
                .insert(coin.coin);
        }
    }

    let trie_store = TrieStore::for_ctx(ctx);
    let pair_liveness = trie_store.pair_liveness.clone();
    let mismatch_watch = trie_store.mismatch_watch.clone();
    let trie_store = Arc::new(PaMutex::new(trie_store));
    let trie_ops_tx = spawn_trie_store_worker(ctx, trie_store.clone());

    let ordermatch_context = OrdermatchContext {
        maker_orders_ctx: Default::default(),
        my_taker_orders: Default::default(),
        orderbook: PaMutex::new(Orderbook::for_ctx(ctx)),
        trie_store,
        pair_liveness,
        mismatch_watch,
        trie_ops_tx,
        orderbook_subscriptions: PaRwLock::new(HashMap::default()),
        sync_answer_deferral: Default::default(),
        sync_log: Default::default(),
        pending_maker_reserved: Default::default(),
        maker_outbox: Default::default(),
        untradable_orders: Default::default(),
        saved_floor_pending: Default::default(),
        taker_conversions: Default::default(),
        evidence_pause: Default::default(),
        chain_pause: Default::default(),
        claim_fee_minimum: Default::default(),
        failed_read_keep: Default::default(),
        missing_order_reads: Default::default(),
        orderbook_tickers,
        original_tickers,
        #[cfg(target_arch = "wasm32")]
        ordermatch_db: ConstructibleDb::new(ctx),
    };

    from_ctx(&ctx.ordermatch_ctx, move || Ok(ordermatch_context))
        .map(|_| ())
        .map_to_mm(OrdermatchInitError::Internal)
}

#[cfg_attr(all(test, not(target_arch = "wasm32")), mockable)]
impl OrdermatchContext {
    /// Obtains a reference to this crate context, creating it if necessary.
    #[cfg(not(target_arch = "wasm32"))]
    fn from_ctx(ctx: &MmArc) -> Result<Arc<OrdermatchContext>, String> {
        let ctx2 = ctx.clone();
        Ok(try_s!(from_ctx(&ctx.ordermatch_ctx, move || {
            let trie_store = TrieStore::for_ctx(&ctx2);
            let pair_liveness = trie_store.pair_liveness.clone();
            let mismatch_watch = trie_store.mismatch_watch.clone();
            let trie_store = Arc::new(PaMutex::new(trie_store));
            let trie_ops_tx = spawn_trie_store_worker(&ctx2, trie_store.clone());
            Ok(OrdermatchContext {
                maker_orders_ctx: Default::default(),
                my_taker_orders: Default::default(),
                orderbook: PaMutex::new(Orderbook::for_ctx(&ctx2)),
                trie_store,
                pair_liveness,
                mismatch_watch,
                trie_ops_tx,
                orderbook_subscriptions: PaRwLock::new(HashMap::default()),
                sync_answer_deferral: Default::default(),
                sync_log: Default::default(),
                pending_maker_reserved: Default::default(),
                maker_outbox: Default::default(),
                untradable_orders: Default::default(),
                saved_floor_pending: Default::default(),
                taker_conversions: Default::default(),
                evidence_pause: Default::default(),
                chain_pause: Default::default(),
                claim_fee_minimum: Default::default(),
                failed_read_keep: Default::default(),
                missing_order_reads: Default::default(),
                orderbook_tickers: Default::default(),
                original_tickers: Default::default(),
            })
        })))
    }

    /// Obtains a reference to this crate context, creating it if necessary.
    #[cfg(target_arch = "wasm32")]
    fn from_ctx(ctx: &MmArc) -> Result<Arc<OrdermatchContext>, String> {
        let ctx2 = ctx.clone();
        Ok(try_s!(from_ctx(&ctx.ordermatch_ctx, move || {
            let trie_store = TrieStore::for_ctx(&ctx2);
            let pair_liveness = trie_store.pair_liveness.clone();
            let mismatch_watch = trie_store.mismatch_watch.clone();
            let trie_store = Arc::new(PaMutex::new(trie_store));
            let trie_ops_tx = spawn_trie_store_worker(&ctx2, trie_store.clone());
            Ok(OrdermatchContext {
                maker_orders_ctx: Default::default(),
                my_taker_orders: Default::default(),
                orderbook: PaMutex::new(Orderbook::for_ctx(&ctx2)),
                trie_store,
                pair_liveness,
                mismatch_watch,
                trie_ops_tx,
                orderbook_subscriptions: PaRwLock::new(HashMap::default()),
                sync_answer_deferral: Default::default(),
                sync_log: Default::default(),
                pending_maker_reserved: Default::default(),
                maker_outbox: Default::default(),
                untradable_orders: Default::default(),
                saved_floor_pending: Default::default(),
                taker_conversions: Default::default(),
                evidence_pause: Default::default(),
                chain_pause: Default::default(),
                claim_fee_minimum: Default::default(),
                failed_read_keep: Default::default(),
                missing_order_reads: Default::default(),
                orderbook_tickers: Default::default(),
                original_tickers: Default::default(),
                ordermatch_db: ConstructibleDb::new(&ctx2),
            })
        })))
    }

    /// Obtains a reference to this crate context, creating it if necessary.
    #[allow(dead_code)]
    fn from_ctx_weak(ctx_weak: &MmWeak) -> Result<Arc<OrdermatchContext>, String> {
        let ctx = try_s!(MmArc::from_weak(ctx_weak).ok_or("Context expired"));
        Self::from_ctx(&ctx)
    }

    fn orderbook_ticker(&self, ticker: &str) -> Option<String> { self.orderbook_tickers.get(ticker).cloned() }

    /// Block until the background trie worker has applied all previously enqueued ops.
    #[cfg(test)]
    pub fn wait_trie_ops_flushed(&self) {
        let (tx, rx) = oneshot::channel::<()>();
        let _ = self.trie_ops_tx.unbounded_send(vec![TrieOp::Flush(tx)]);
        let _ = futures::executor::block_on(rx);
    }

    fn orderbook_ticker_bypass(&self, ticker: &str) -> String {
        self.orderbook_ticker(ticker).unwrap_or_else(|| ticker.to_owned())
    }

    fn orderbook_pair_bypass(&self, pair: &(String, String)) -> (String, String) {
        (
            self.orderbook_ticker(&pair.0).unwrap_or_else(|| pair.0.clone()),
            self.orderbook_ticker(&pair.1).unwrap_or_else(|| pair.1.clone()),
        )
    }

    #[cfg(target_arch = "wasm32")]
    pub async fn ordermatch_db(&self) -> InitDbResult<OrdermatchDbLocked<'_>> {
        Ok(self.ordermatch_db.get_or_initialize().await?)
    }
}
