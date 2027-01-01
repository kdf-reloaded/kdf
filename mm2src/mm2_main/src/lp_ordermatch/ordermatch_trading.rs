use super::claim_fee_minimum::{admits_request, hide_order, hold_missing_order, is_held_back, judge_created,
                               judge_updated, note_coin, note_coins, note_request_readings, published_min_base_vol,
                               OrderFacts, UpdateVerdict};
use super::failed_read_keep::{self, keeps_after_failed_read};
use super::*;
use crate::mm2::lp_swap::chain_places::{check_swap_room, maker_places, release_swap_places, taker_places, SwapLeg};
use crate::mm2::lp_swap::swap_v2_common::FreshSwapV2;
use crate::mm2::lp_swap::swap_v2_start::{choose_swap_start, coin_lacking_swap_v2, declares_swap_v2, fresh_secret,
                                         new_order_swap_version, own_protocol_info, start_maker_swap_v2,
                                         start_taker_swap_v2, v2_secret_hash_algo, StartRefusal, SwapStart};
use crate::mm2::rpc::legacy_adapter::{legacy_bare, legacy_bare_body, legacy_error, legacy_error_body, legacy_result};
use coins::coin_protocol_capability::maker_lock_is_multiplied;
use coins::request_fee_scope::with_request_fee_scope;
use common::log::id_for_log;
use common::request_caller::{with_caller, RequestCaller};

/// CRD ch.18 R18.11.77, R18.11.81: the two protocol-information members the lock choice reads, both of the maker
/// coin. In a reservation the maker coin is the base of the maker's order, whichever way the request goes; in the
/// request it is the base member of a buy and the rel member of a sell.
pub(crate) fn lock_choice_members<'a>(
    request: &'a TakerRequest,
    reserved: &'a MakerReserved,
) -> (&'a Option<Vec<u8>>, &'a Option<Vec<u8>>) {
    (request.base_protocol_info_for_maker(), &reserved.base_protocol_info)
}

#[cfg(feature = "ibc-routing-for-swaps")]
fn tendermint_chain_id_from_conf(conf: &Json, platform_conf: Option<&Json>) -> Option<String> {
    let protocol: CoinProtocol = json::from_value(conf["protocol"].clone()).ok()?;

    match protocol {
        CoinProtocol::TENDERMINT { chain_id, .. } => Some(chain_id),
        CoinProtocol::TENDERMINTTOKEN { .. } => {
            let platform_protocol: CoinProtocol = json::from_value(platform_conf?["protocol"].clone()).ok()?;
            match platform_protocol {
                CoinProtocol::TENDERMINT { chain_id, .. } => Some(chain_id),
                _ => None,
            }
        },
        _ => None,
    }
}

#[cfg(feature = "ibc-routing-for-swaps")]
fn tendermint_chain_id(ctx: &MmArc, coin: &MmCoinEnum) -> Option<String> {
    let conf = coin_conf(ctx, coin.ticker());
    let platform_conf = match json::from_value::<CoinProtocol>(conf["protocol"].clone()).ok()? {
        CoinProtocol::TENDERMINTTOKEN { platform, .. } => Some(coin_conf(ctx, &platform)),
        _ => None,
    };

    tendermint_chain_id_from_conf(&conf, platform_conf.as_ref())
}

#[cfg(feature = "ibc-routing-for-swaps")]
fn min_balance_for_ibc_routing_from_conf(conf: &Json) -> MmNumber {
    if let Some(amount) = conf["min_balance_for_ibc_routing"].as_str() {
        if let Ok(parsed) = amount.parse::<BigDecimal>() {
            return MmNumber::from(parsed);
        }
    }
    if conf["min_balance_for_ibc_routing"].is_number() {
        let amount = conf["min_balance_for_ibc_routing"].to_string();
        if let Ok(parsed) = amount.parse::<BigDecimal>() {
            return MmNumber::from(parsed);
        }
    }

    MmNumber::from(2i32)
}

#[cfg(feature = "ibc-routing-for-swaps")]
fn min_balance_for_ibc_routing(ctx: &MmArc, coin: &MmCoinEnum) -> MmNumber {
    let conf = coin_conf(ctx, coin.ticker());
    min_balance_for_ibc_routing_from_conf(&conf)
}

#[cfg(feature = "ibc-routing-for-swaps")]
async fn ensure_ibc_routing_min_balance(
    ctx: &MmArc,
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
) -> Result<(), SetPriceError> {
    let Some(base_chain_id) = tendermint_chain_id(ctx, base_coin) else {
        return Ok(());
    };
    let Some(rel_chain_id) = tendermint_chain_id(ctx, rel_coin) else {
        return Ok(());
    };

    if base_chain_id == rel_chain_id {
        return Ok(());
    }

    let required_min_balance = min_balance_for_ibc_routing(ctx, base_coin);
    let current_balance: MmNumber = base_coin
        .my_spendable_balance()
        .compat()
        .await
        .map_err(|e| SetPriceError::from(e.into_inner()))?
        .into();
    if current_balance < required_min_balance {
        return Err(SetPriceError::IbcRoutingMinBalance {
            coin: base_coin.ticker().to_owned(),
            required: required_min_balance.to_decimal(),
            current: current_balance.to_decimal(),
        });
    }

    Ok(())
}

/// The per-order step of the periodic maintenance for an own maker order absent from the local
/// orderbook (CRD ch.59 R59.6.7 item 2): record the pair subscription (and subscribe on the mesh
/// only if there was no record), then re-broadcast the created notification. No orderbook request
/// is made.
pub(crate) fn reannounce_missing_own_order(
    ctx: &MmArc,
    order: &MakerOrder,
    base_protocol_info: Vec<u8>,
    rel_protocol_info: Vec<u8>,
) {
    if let Err(e) = record_topic_subscription_without_request(ctx, order.orderbook_topic()) {
        log::error!("Error {} on recording the subscription of order {}", e, order.uuid);
        return;
    }
    maker_order_created_p2p_notify(ctx.clone(), order, base_protocol_info, rel_protocol_info);
}

/// Announces our own order: puts it into the own order book and sends the created message, with the effective minimum
/// volume (`claim_fee_minimum`). An order that is hidden or waiting under the limits of its coins is taken out of the own
/// order book instead, and nothing is sent. Either way the order is no longer kept after a failed read
/// (`failed_read_keep`). Call it with the order's lock held, once the order's coins are noted ([`note_coins`]).
pub(crate) fn maker_order_created_p2p_notify(
    ctx: MmArc,
    order: &MakerOrder,
    base_protocol_info: Vec<u8>,
    rel_protocol_info: Vec<u8>,
) {
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).expect("from_ctx failed");
    failed_read_keep::release(&ordermatch_ctx, &order.uuid);
    let Some(min_volume) = judge_created(&ordermatch_ctx, order) else {
        hide_order(&ctx, &ordermatch_ctx, order);
        return;
    };
    let topic = order.orderbook_topic();
    let message = new_protocol::MakerOrderCreated {
        uuid: order.uuid.into(),
        base: order.base_orderbook_ticker().to_owned(),
        rel: order.rel_orderbook_ticker().to_owned(),
        price: order.price.to_ratio(),
        max_volume: order.available_amount().to_ratio(),
        min_volume: min_volume.to_ratio(),
        conf_settings: order.conf_settings.unwrap(),
        created_at: now_ms() / 1000,
        timestamp: now_ms() / 1000,
        pair_trie_root: H64::default(),
        base_protocol_info,
        rel_protocol_info,
    };

    let key_pair = match order.p2p_keypair() {
        Some(k) => k,
        None => ctx.secp256k1_key_pair(),
    };

    // The local state is updated at once; only the gossip message waits in the outbox (CRD ch.32 R-MP1 item 3).
    let orderbook_item: OrderbookItem = (message.clone(), hex::encode(key_pair.public_slice())).into();
    insert_or_update_my_order(&ctx, orderbook_item, order);
    publish_maker_order_message(
        &ctx,
        order.p2p_keypair(),
        order.uuid,
        topic,
        OutboxMessage::Created(message),
    );
}

#[cfg(all(test, feature = "ibc-routing-for-swaps"))]
mod tests {
    use super::*;

    #[test]
    fn test_tendermint_chain_id_from_conf_tendermint() {
        let conf = json::json!({
            "protocol": {
                "type": "TENDERMINT",
                "protocol_data": {
                    "account_prefix": "cosmos",
                    "chain_id": "cosmoshub-4"
                }
            }
        });

        let chain_id = tendermint_chain_id_from_conf(&conf, None);
        assert_eq!(chain_id.as_deref(), Some("cosmoshub-4"));
    }

    #[test]
    fn test_tendermint_chain_id_from_conf_tendermint_token_uses_platform() {
        let token_conf = json::json!({
            "protocol": {
                "type": "TENDERMINTTOKEN",
                "protocol_data": {
                    "platform": "ATOM",
                    "denom": "uatom",
                    "decimals": 6
                }
            }
        });
        let platform_conf = json::json!({
            "protocol": {
                "type": "TENDERMINT",
                "protocol_data": {
                    "account_prefix": "cosmos",
                    "chain_id": "cosmoshub-4"
                }
            }
        });

        let chain_id = tendermint_chain_id_from_conf(&token_conf, Some(&platform_conf));
        assert_eq!(chain_id.as_deref(), Some("cosmoshub-4"));
    }

    #[test]
    fn test_tendermint_chain_id_from_conf_tendermint_token_without_platform_conf_returns_none() {
        let token_conf = json::json!({
            "protocol": {
                "type": "TENDERMINTTOKEN",
                "protocol_data": {
                    "platform": "ATOM",
                    "denom": "uatom",
                    "decimals": 6
                }
            }
        });

        let chain_id = tendermint_chain_id_from_conf(&token_conf, None);
        assert!(chain_id.is_none());
    }

    #[test]
    fn test_min_balance_for_ibc_routing_from_conf_string() {
        let conf = json::json!({ "min_balance_for_ibc_routing": "2.75" });
        let min = min_balance_for_ibc_routing_from_conf(&conf);
        assert_eq!(min.to_decimal(), "2.75".parse::<BigDecimal>().unwrap());
    }

    #[test]
    fn test_min_balance_for_ibc_routing_from_conf_numeric() {
        let conf = json::json!({ "min_balance_for_ibc_routing": 3.5 });
        let min = min_balance_for_ibc_routing_from_conf(&conf);
        assert_eq!(min.to_decimal(), "3.5".parse::<BigDecimal>().unwrap());
    }

    #[test]
    fn test_min_balance_for_ibc_routing_from_conf_invalid_falls_back_to_default() {
        let conf = json::json!({ "min_balance_for_ibc_routing": "not-a-number" });
        let min = min_balance_for_ibc_routing_from_conf(&conf);
        assert_eq!(min.to_decimal(), BigDecimal::from(2));
    }

    #[test]
    fn test_min_balance_for_ibc_routing_from_conf_missing_falls_back_to_default() {
        let conf = json::json!({});
        let min = min_balance_for_ibc_routing_from_conf(&conf);
        assert_eq!(min.to_decimal(), BigDecimal::from(2));
    }
}

pub(crate) fn process_my_maker_order_updated(ctx: &MmArc, message: &new_protocol::MakerOrderUpdated) {
    let ordermatch_ctx = OrdermatchContext::from_ctx(ctx).expect("from_ctx failed");
    let mut orderbook = ordermatch_ctx.orderbook.lock();

    let uuid = message.uuid();
    if let Some(mut order) = orderbook.find_order_by_uuid(&uuid) {
        order.apply_updated(message);
        // Phase 1: index update under orderbook lock, collect trie ops
        let ops = orderbook.index_insert_or_update(order);
        // Phase 2: queue the trie ops before the guard is released (CRD ch.32 R-T3b item 1)
        orderbook.queue_trie_ops(&ordermatch_ctx.trie_ops_tx, ops);
    }
}

/// Announces a change of our own order. The minimum volume of `message` is always replaced by the effective one
/// (`claim_fee_minimum`); a message without one gets it when peers know another. An order that is hidden or waiting
/// under the limits of its coins is taken out of the own order book, and nothing is sent; one that was, and no longer is,
/// is announced by the step for the missing own orders. So is an order kept after a failed read (`failed_read_keep`): its
/// change is not sent, and its announcement carries it. Call it with the order's lock held and `order` the state the
/// message was made for.
pub(crate) fn maker_order_updated_p2p_notify(
    ctx: MmArc,
    order: &MakerOrder,
    mut message: new_protocol::MakerOrderUpdated,
) {
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).expect("from_ctx failed");
    match judge_updated(&ordermatch_ctx, order) {
        UpdateVerdict::Send { .. } if failed_read_keep::is_kept(&ordermatch_ctx, &order.uuid) => return,
        UpdateVerdict::Send { min, last_min } => {
            if message.new_min_volume().is_some() || min != last_min {
                message.with_new_min_volume(min.into());
            }
        },
        UpdateVerdict::Hide => return hide_order(&ctx, &ordermatch_ctx, order),
        UpdateVerdict::Skip => return,
    }
    process_my_maker_order_updated(&ctx, &message);
    publish_maker_order_message(
        &ctx,
        order.p2p_keypair(),
        order.uuid,
        order.orderbook_topic(),
        OutboxMessage::Updated(message),
    );
}

pub(crate) fn maker_order_cancelled_p2p_notify(ctx: MmArc, order: &MakerOrder) {
    let message = new_protocol::MakerOrderCancelled {
        uuid: order.uuid.into(),
        timestamp: now_ms() / 1000,
        pair_trie_root: H64::default(),
    };
    delete_my_order(&ctx, order.uuid, order.p2p_privkey.as_ref());
    log::debug!("maker_order_cancelled_p2p_notify called, message {:?}", message);
    publish_maker_order_message(
        &ctx,
        order.p2p_keypair(),
        order.uuid,
        order.orderbook_topic(),
        OutboxMessage::Cancelled(message),
    );
}

/// The pubkey, as hex, a maker-order message signed with `key_pair` is published under: the per-order key, or
/// the persistent key of the node.
pub(crate) fn maker_pubkey_hex(ctx: &MmArc, key_pair: Option<&KeyPair>) -> String {
    match key_pair {
        Some(key_pair) => hex::encode(key_pair.public_slice()),
        None => hex::encode(ctx.secp256k1_key_pair().public_slice()),
    }
}

/// Publishes what the outbox released. The cancellation leaves with priority, like every swap-negotiation
/// message, because `broadcast_ordermatch_message` marks the priority by message kind.
fn publish_released(ctx: &MmArc, releases: Vec<Release>) {
    for release in releases {
        let message = match release.message {
            OutboxMessage::Created(created) => new_protocol::OrdermatchMessage::MakerOrderCreated(created),
            OutboxMessage::Updated(updated) => new_protocol::OrdermatchMessage::MakerOrderUpdated(updated),
            OutboxMessage::Cancelled(cancelled) => new_protocol::OrdermatchMessage::MakerOrderCancelled(cancelled),
        };
        broadcast_ordermatch_message(ctx, [release.topic], message, release.key_pair.as_ref());
    }
}

/// Publishes what the outbox released, and remembers when it last released a created or updated message, which a
/// relay close needs (CRD ch.32 R-MP2 item 2).
///
/// The releases were counted as in flight under the outbox lock that released them (`count_in_flight`); they stop being
/// in flight here, once they are handed to the swarm, so that a keep-alive waits for them (CRD ch.32 R-MP3 items 2, 3).
fn publish_outbox_releases(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, releases: Vec<Release>) {
    let count = releases.len();
    if releases
        .iter()
        .any(|release| !matches!(release.message, OutboxMessage::Cancelled(_)))
    {
        ordermatch_ctx
            .maker_outbox
            .last_release_ms
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    }
    publish_released(ctx, releases);
    ordermatch_ctx
        .maker_outbox
        .in_flight
        .fetch_sub(count, std::sync::atomic::Ordering::SeqCst);
}

/// Counts `releases` as in flight. It is called while the outbox lock that released them is still held, so that no
/// reader sees them neither pending nor in flight.
fn count_in_flight(ordermatch_ctx: &OrdermatchContext, releases: &[Release]) {
    ordermatch_ctx
        .maker_outbox
        .in_flight
        .fetch_add(releases.len(), std::sync::atomic::Ordering::SeqCst);
}

/// The log line of a signal, a rate change or a change of the degraded mode (CRD ch.32 R-MP2 item 5). No order
/// content.
fn log_outbox_rate(line: RateLog) {
    let pubkey = &line.pubkey[..line.pubkey.len().min(16)];
    let signal = line
        .signal
        .map_or(String::new(), |kind| format!(" (a {} signal came)", kind.as_str()));
    if line.degraded {
        log::warn!(
            "Maker publication of pubkey {}{}: a relay is not keeping up, the update rate is {:.3} messages/s and \
             created and updated messages are not published; peers learn the changes through the keep-alive \
             synchronization",
            pubkey,
            signal,
            line.rate
        );
    } else {
        log::info!(
            "Maker publication of pubkey {}{}: the update rate is {:.3} messages/s",
            pubkey,
            signal,
            line.rate
        );
    }
}

/// Hands a maker-order message to the outbox of its pubkey (CRD ch.32 §32.9B R-MP1, R-MP2), and publishes at once
/// what the outbox lets go: a cancellation, and the oldest pending messages while the budget allows.
/// Unless `maker_update_coalescing` is set to `true`, the message is published at once, as without the outbox.
pub(crate) fn publish_maker_order_message(
    ctx: &MmArc,
    key_pair: Option<&KeyPair>,
    uuid: Uuid,
    topic: String,
    message: OutboxMessage,
) {
    let ordermatch_ctx = if maker_update_coalescing(ctx) {
        match OrdermatchContext::from_ctx(ctx) {
            Ok(ordermatch_ctx) => Some(ordermatch_ctx),
            Err(e) => {
                log::error!("No ordermatch context for the maker outbox, publishing at once: {}", e);
                None
            },
        }
    } else {
        None
    };
    let Some(ordermatch_ctx) = ordermatch_ctx else {
        let release = Release {
            topic,
            message,
            key_pair: key_pair.copied(),
        };
        publish_released(ctx, vec![release]);
        return;
    };

    let pubkey = maker_pubkey_hex(ctx, key_pair);
    let (releases, log_line) = {
        let mut outboxes = ordermatch_ctx.maker_outbox.outboxes.lock();
        let (releases, log_line) = outboxes.enqueue(
            now_ms(),
            relay_queue_signal(ctx),
            maker_update_rate_max(ctx),
            &pubkey,
            key_pair.copied(),
            uuid,
            topic,
            message,
        );
        count_in_flight(&ordermatch_ctx, &releases);
        (releases, log_line)
    };
    log_line.into_iter().for_each(log_outbox_rate);
    publish_outbox_releases(ctx, &ordermatch_ctx, releases);
}

/// The close of the last connection to a relay (CRD ch.32 §32.9B R-MP2 item 2, the close signal). It is a signal if
/// an outbox holds a pending created or updated message, or released one within the preceding 30 seconds; every
/// outbox then drops to the floor in degraded mode.
pub(crate) fn relay_connection_closed(ctx: &MmArc) {
    let Ok(ordermatch_ctx) = OrdermatchContext::from_ctx(ctx) else {
        return;
    };
    let now = now_ms();
    let last_release = ordermatch_ctx
        .maker_outbox
        .last_release_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    let mut outboxes = ordermatch_ctx.maker_outbox.outboxes.lock();
    if close_is_signal(outboxes.has_pending(), Some(last_release), now) {
        // The line that enters degraded mode is logged at once (R-MP2 item 5).
        outboxes
            .signal(now, SignalKind::Close)
            .into_iter()
            .for_each(log_outbox_rate);
        ordermatch_ctx
            .maker_outbox
            .close_signals
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// One step of the outbox: adapts the rate and releases what the budget allows. It also records the outbox
/// gauges (CRD ch.32 R-MP5).
pub(crate) fn pump_maker_outbox(ctx: &MmArc) {
    let Ok(ordermatch_ctx) = OrdermatchContext::from_ctx(ctx) else {
        return;
    };
    let ceiling = maker_update_rate_max(ctx);
    let queue_signal = relay_queue_signal(ctx);
    let (releases, log_lines, metrics) = {
        let mut outboxes = ordermatch_ctx.maker_outbox.outboxes.lock();
        let (releases, log_lines) = outboxes.tick(now_ms(), queue_signal, ceiling);
        count_in_flight(&ordermatch_ctx, &releases);
        (releases, log_lines, outboxes.metrics(ceiling))
    };
    log_lines.into_iter().for_each(log_outbox_rate);
    publish_outbox_releases(ctx, &ordermatch_ctx, releases);

    mm_gauge!(ctx.metrics, "p2p.outbox.pending", metrics.pending as i64);
    // Gauges hold integers: the rate is reported in thousandths of a message per second.
    mm_gauge!(ctx.metrics, "p2p.outbox.rate", (metrics.rate * 1000.0).round() as i64);
    mm_gauge!(ctx.metrics, "p2p.outbox.pressure", i64::from(queue_signal));
    mm_gauge!(ctx.metrics, "p2p.outbox.degraded", i64::from(metrics.degraded));
    mm_gauge!(
        ctx.metrics,
        "p2p.outbox.signals.queue.count",
        relay_queue_signal_count(ctx) as i64
    );
    mm_gauge!(
        ctx.metrics,
        "p2p.outbox.signals.close.count",
        ordermatch_ctx
            .maker_outbox
            .close_signals
            .load(std::sync::atomic::Ordering::Relaxed) as i64
    );
}

/// How often the outbox is stepped. A release is at most this late when the budget allows it.
const OUTBOX_PUMP_INTERVAL_SECS: f64 = 0.1;

pub async fn maker_outbox_loop(ctx: MmArc) {
    while !ctx.is_stopping() {
        pump_maker_outbox(&ctx);
        Timer::sleep(OUTBOX_PUMP_INTERVAL_SECS).await;
    }
}

/// How long after a relay joined the relay mesh the keep-alive round is published (CRD ch.32 R-MP4 asks for
/// within 5 seconds). The delay lets further relays that join at the same time share the one round.
const RECONNECT_ROUND_DELAY_SECS: f64 = 1.0;

/// Schedules the keep-alive round that follows a relay joining the relay mesh (CRD ch.32 R-MP4): one
/// keep-alive per pair per maker pubkey, each after the bounded wait of R-MP3 item 2. Joins within the delay share
/// one round.
pub(crate) fn schedule_reconnect_keep_alive_round(ctx: MmArc) {
    let Ok(ordermatch_ctx) = OrdermatchContext::from_ctx(&ctx) else {
        return;
    };
    if ordermatch_ctx
        .maker_outbox
        .reconnect_round_pending
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    spawn(async move {
        Timer::sleep(RECONNECT_ROUND_DELAY_SECS).await;
        ordermatch_ctx
            .maker_outbox
            .reconnect_round_pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if ctx.is_stopping() {
            return;
        }
        let Ok(crypto_ctx) = CryptoCtx::from_ctx(&ctx) else {
            return;
        };
        broadcast_keep_alives_for_own_pubkeys(&ctx, &ordermatch_ctx, &crypto_ctx.mm2_internal_pubkey_hex()).await;
    });
}

pub struct BalanceUpdateOrdermatchHandler {
    pub(crate) ctx: MmWeak,
}

impl BalanceUpdateOrdermatchHandler {
    pub fn new(ctx: MmArc) -> Self { BalanceUpdateOrdermatchHandler { ctx: ctx.weak() } }
}

#[async_trait]
impl BalanceTradeFeeUpdatedHandler for BalanceUpdateOrdermatchHandler {
    async fn balance_updated(&self, coin: &MmCoinEnum, new_balance: &BigDecimal) {
        // The scope belongs to the node; a node that is gone has nothing to update (as in the implementation).
        let Some(ctx) = MmArc::from_weak(&self.ctx) else { return };
        with_caller(
            RequestCaller::BalanceWatch,
            with_request_fee_scope(&ctx, self.balance_updated_impl(coin, new_balance)),
        )
        .await
    }
}

impl BalanceUpdateOrdermatchHandler {
    async fn balance_updated_impl(&self, coin: &MmCoinEnum, new_balance: &BigDecimal) {
        let ctx = match MmArc::from_weak(&self.ctx) {
            Some(ctx) => ctx,
            None => return,
        };
        if coin.wallet_only(&ctx) {
            log::warn!(
                "coin: {} is wallet only, skip BalanceTradeFeeUpdatedHandler",
                coin.ticker()
            );
            return;
        }
        // Get the max maker available volume to check if the wallet balances are sufficient for the issued maker orders.
        // Note although the maker orders are issued already, but they are not matched yet, so pass the `OrderIssue` stage.
        // The node's own unconfirmed change counts as owned here (maintainer decision of 2026-12-30, Reloaded-original):
        // a partly filled order's payment spends a whole note, and until the change is mined the spendable balance
        // misses it. Only a send that does not come back to the wallet cancels or shrinks the other orders.
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: the recalculation after a balance change reads
        // through the cache.
        let sizing_balance = new_balance + coin.own_unconfirmed_change().await;
        let new_volume = match calc_max_maker_vol(
            &ctx,
            coin,
            &sizing_balance,
            FeeApproxStage::OrderIssue,
            ReadMode::Cached,
        )
        .await
        {
            Ok(info) => info.volume,
            Err(e) if e.get_inner().not_sufficient_balance() => MmNumber::from(0),
            Err(e) => {
                log::warn!("Couldn't handle the 'balance_updated' event: {}", e);
                return;
            },
        };

        let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
        let my_maker_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();
        // The coin whose balance changed is noted here, before any order lock is taken: an update below may hide an
        // order of it (`claim_fee_minimum`). The rel coin of such an order is known since the order was announced.
        note_coin(&ctx, &ordermatch_ctx, coin);

        for (_, order_mutex) in my_maker_orders {
            // The order's lock is held for the in-memory work and the announcement only; the deletion from
            // storage runs after it is released (CRD ch.12 R7a).
            let cancelled = {
                let mut order = order_mutex.lock().await;
                if order.base != coin.ticker() {
                    continue;
                }
                // The order may have been removed while this waited for its lock: then nothing is said about it.
                if !ordermatch_ctx.maker_orders_ctx.lock().contains_key(&order.uuid) {
                    continue;
                }
                // CRD ch.60 R60.6.5: an order whose pair cannot trade, by the startup's mark or by the check on its
                // active coins, is neither resized nor cancelled here, so nothing about it is published.
                if ordermatch_ctx
                    .order_is_untradable_by_tickers(&ctx, "Maker", &order.uuid, &order.base, &order.rel)
                    .await
                {
                    continue;
                }

                // This checks that the order hasn't been removed by another process
                let cancelled = if new_volume < order.min_base_vol {
                    RemovedMakerOrder::take_out(&ordermatch_ctx, &order)
                } else {
                    None
                };
                if cancelled.is_some() {
                    maker_order_cancelled_p2p_notify(ctx.clone(), &order);
                } else if new_volume < order.available_amount() {
                    order.max_base_vol = &order.reserved_amount() + &new_volume;
                    let mut update_msg = new_protocol::MakerOrderUpdated::new(order.uuid);
                    update_msg.with_new_max_volume(order.available_amount().into());
                    maker_order_updated_p2p_notify(ctx.clone(), &order, update_msg);
                }
                cancelled
            };
            if let Some(cancelled) = cancelled {
                cancelled
                    .delete(&ctx, MakerOrderCancellationReason::InsufficientBalance)
                    .await;
            }
        }
    }
}

/// The trie roots a pubkey advertises (CRD ch.32 R-K2a): every pair root except the zero and the
/// empty-trie root.
pub(crate) fn advertisable_roots(
    all_roots: &HashMap<AlbOrderedOrderbookPair, H64>,
) -> HashMap<AlbOrderedOrderbookPair, H64> {
    all_roots
        .iter()
        .filter(|(_, root)| **root != H64::default() && **root != hashed_null_node::<Layout>())
        .map(|(alb_pair, root)| (alb_pair.clone(), *root))
        .collect()
}

/// The roots the keep-alives for `pubkey` would carry, taken from a snapshot in which the trie
/// store has applied every completed index operation (CRD ch.32 R-T3b item 2).
/// `Ok(None)` means the pubkey has no state; `Err` means the worker did not catch up within the
/// bound, so no root may be advertised this round.
pub(crate) async fn keep_alive_payload_for_pub(
    ordermatch_ctx: &OrdermatchContext,
    pubkey: &str,
    catch_up_bound_ms: u64,
) -> Result<Option<HashMap<AlbOrderedOrderbookPair, H64>>, TrieNotCaughtUp> {
    ordermatch_ctx
        .with_consistent_state(catch_up_bound_ms, |_orderbook, trie_store| {
            trie_store
                .pubkeys_state
                .get(pubkey)
                .map(|state| advertisable_roots(&state.trie_roots))
        })
        .await
}

/// The longest a maker pubkey's keep-alives wait for the pending messages of their pairs (CRD ch.32 §32.9B R-MP3
/// item 2).
const KEEP_ALIVE_MAX_WAIT_MS: u64 = 10_000;

/// Waits until the pending outbox messages of the pairs `topics` of `pubkey` have been released within the budget, for
/// at most `max_wait_ms`, or until the outbox is degraded (CRD ch.32 §32.9B R-MP3 item 2). The pump does the
/// releasing; the wait never releases anything itself.
pub(crate) async fn wait_for_pairs_to_drain(
    ordermatch_ctx: &OrdermatchContext,
    pubkey: &str,
    topics: &[String],
    max_wait_ms: u64,
) {
    let started = now_ms();
    loop {
        // A released message that is still being handed to the swarm counts as pending: the keep-alive must not
        // overtake it (R-MP3 item 3).
        let (pending, degraded) = {
            let outboxes = ordermatch_ctx.maker_outbox.outboxes.lock();
            let in_flight = ordermatch_ctx
                .maker_outbox
                .in_flight
                .load(std::sync::atomic::Ordering::SeqCst);
            (
                outboxes.pending_for_topics(pubkey, topics) + in_flight,
                outboxes.is_degraded(pubkey),
            )
        };
        if pending == 0 || degraded || now_ms().saturating_sub(started) >= max_wait_ms {
            return;
        }
        Timer::sleep(KEEP_ALIVE_WAIT_POLL_SECS).await;
    }
}

/// How often the wait of R-MP3 item 2 looks at the outbox.
const KEEP_ALIVE_WAIT_POLL_SECS: f64 = 0.1;

/// Publishes the keep-alives of `pubkey` (CRD ch.32 R-K2a): one message per advertisable pair,
/// carrying that pair's root alone, on that pair's topic only.
///
/// Before them, the node waits up to 10 seconds in total for the pending outbox messages of those pairs to be released
/// within the budget, and not at all in degraded mode (R-MP3 item 2).
pub(crate) async fn broadcast_keep_alive_for_pub(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    pubkey: &str,
    p2p_privkey: Option<&KeyPair>,
) {
    let mut trie_roots = match keep_alive_payload_for_pub(ordermatch_ctx, pubkey, TRIE_CATCH_UP_BOUND_MS).await {
        Ok(Some(roots)) => roots,
        Ok(None) => return,
        Err(TrieNotCaughtUp) => {
            log::warn!(
                "Trie store is behind the orderbook index, skipping the keep-alive of pubkey {} this round",
                pubkey
            );
            return;
        },
    };

    // CRD ch.32 R-MP3 item 2: the changes of the pairs leave before the keep-alives that account for them, where the
    // budget allows. The roots are read again after a wait, so that they are current.
    let topics: Vec<String> = trie_roots
        .keys()
        .map(|alb_pair| orderbook_topic_from_ordered_pair(alb_pair))
        .collect();
    let must_wait = {
        let outboxes = ordermatch_ctx.maker_outbox.outboxes.lock();
        let in_flight = ordermatch_ctx
            .maker_outbox
            .in_flight
            .load(std::sync::atomic::Ordering::SeqCst);
        outboxes.pending_for_topics(pubkey, &topics) + in_flight > 0 && !outboxes.is_degraded(pubkey)
    };
    if must_wait {
        wait_for_pairs_to_drain(ordermatch_ctx, pubkey, &topics, KEEP_ALIVE_MAX_WAIT_MS).await;
        trie_roots = match keep_alive_payload_for_pub(ordermatch_ctx, pubkey, TRIE_CATCH_UP_BOUND_MS).await {
            Ok(Some(roots)) => roots,
            Ok(None) => return,
            Err(TrieNotCaughtUp) => return,
        };
    }

    let timestamp = now_ms() / 1000;
    for (alb_pair, root) in trie_roots {
        // A pair of an own order whose coin has no swap evidence now, and a pair none of whose own orders has room in
        // the wallet's chains of unconfirmed transactions, is paused: no keep-alive, so peers drop its orders
        // (maintainer decisions of 2026-11-25/26 under CRD ch.51 R100 and of 2026-12-15).
        if pair_is_paused(ordermatch_ctx, &alb_pair) {
            continue;
        }
        let topic = orderbook_topic_from_ordered_pair(&alb_pair);
        let message = new_protocol::PubkeyKeepAlive {
            trie_roots: HashMap::from([(alb_pair, root)]),
            timestamp,
        };
        broadcast_ordermatch_message(ctx, [topic], message.into(), p2p_privkey);
    }
}

/// When a round of a loop that runs every `interval` seconds starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RoundSchedule {
    /// The round starts at `start`; the next one is due at `next_due`.
    Start { start: f64, next_due: f64 },
    /// The round is dropped; the next one is due at `next_due`.
    Skip { next_due: f64 },
}

/// The keep-alive round due at `due`, when the loop can start it at `now` (maintainer decision of 2026-12-18): it is
/// never skipped. A late round starts at once, the ticks missed meanwhile are not made up, and the next round is due
/// one interval after this one's start. So two keep-alives are never closer than one interval: with a skip, one
/// skipped round and one lost message would reach the three intervals after which peers drop an order.
pub(crate) fn keep_alive_round(due: f64, now: f64, interval: f64) -> RoundSchedule {
    let start = due.max(now);
    RoundSchedule::Start {
        start,
        next_due: start + interval,
    }
}

/// The check round due at `due`, when the loop can start it at `now`, that is after the previous round has ended
/// (maintainer decision of 2026-12-18). A round at most half an interval late starts at once, and the next one is due
/// one interval after its start; a round later than that is dropped, and the next one is due at the following tick.
/// So the hosts of a slow coin are not asked again right after a long round, and a pause or a resume moves by at most
/// one round.
pub(crate) fn check_round(due: f64, now: f64, interval: f64) -> RoundSchedule {
    if now - due > interval / 2. {
        return RoundSchedule::Skip {
            next_due: due + interval,
        };
    }
    let start = due.max(now);
    RoundSchedule::Start {
        start,
        next_due: start + interval,
    }
}

/// Sends the keep-alives of the own maker orders every [`MIN_ORDER_KEEP_ALIVE_INTERVAL`] on its own clock, with the
/// pause state the check loop ([`maker_pause_check_loop`]) last set; it never waits for a check. The first round is
/// one interval after the start; should the first check round not have ended by then, it goes out on the empty state.
pub async fn broadcast_maker_orders_keep_alive_loop(ctx: MmArc) {
    let crypto_ctx = match CryptoCtx::from_ctx(&ctx) {
        Ok(c) => c,
        Err(_) => {
            // No signing identity (e.g. no-login mode) — nothing to broadcast.
            return;
        },
    };
    let persistent_pubsecp = crypto_ctx.mm2_internal_pubkey_hex();

    let interval = MIN_ORDER_KEEP_ALIVE_INTERVAL as f64;
    let mut due = common::now_float() + interval;
    while !ctx.is_stopping() {
        Timer::till(due).await;
        match keep_alive_round(due, common::now_float(), interval) {
            RoundSchedule::Start { next_due, .. } => {
                let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).expect("from_ctx failed");
                broadcast_keep_alives_for_own_pubkeys(&ctx, &ordermatch_ctx, &persistent_pubsecp).await;
                due = next_due;
            },
            RoundSchedule::Skip { next_due } => due = next_due,
        }
    }
}

/// The check loop of the own maker orders (maintainer decision of 2026-12-18): every [`MIN_ORDER_KEEP_ALIVE_INTERVAL`]
/// a round of [`refresh_maker_pauses`] judges the coins of the own maker orders and the room of the orders and sets
/// the paused pairs the keep-alives read. The first round runs at once. The rounds run one after the other, never side
/// by side, by the schedule of [`check_round`].
pub async fn maker_pause_check_loop(ctx: MmArc) {
    maker_pause_check_loop_every(ctx, MIN_ORDER_KEEP_ALIVE_INTERVAL as f64).await
}

/// [`maker_pause_check_loop`] with its interval in seconds.
pub(crate) async fn maker_pause_check_loop_every(ctx: MmArc, interval: f64) {
    let Ok(ordermatch_ctx) = OrdermatchContext::from_ctx(&ctx) else {
        return;
    };
    let mut due = common::now_float();
    while !ctx.is_stopping() {
        Timer::till(due).await;
        match check_round(due, common::now_float(), interval) {
            RoundSchedule::Start { next_due, .. } => {
                refresh_maker_pauses(&ctx, &ordermatch_ctx).await;
                due = next_due;
            },
            RoundSchedule::Skip { next_due } => due = next_due,
        }
    }
}

/// The keep-alives of every pubkey of this node's maker orders: the per-order keys, then the persistent one, with the
/// pause state the check loop last set. It runs no check and serves the regular tick and the round after a relay
/// joined the relay mesh (CRD ch.32 R-MP4).
pub(crate) async fn broadcast_keep_alives_for_own_pubkeys(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    persistent_pubsecp: &str,
) {
    let my_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();
    for (_, order_mutex) in my_orders {
        let order = order_mutex.lock().await;
        if let Some(p2p_privkey) = order.p2p_privkey {
            // Artem Vitae
            // I tried if let Some(p2p_privkey) = order_mutex.lock().await.p2p_privkey
            // but it seems to keep holding the guard
            drop(order);
            let pubsecp = hex::encode(p2p_privkey.public_slice());
            broadcast_keep_alive_for_pub(ctx, ordermatch_ctx, &pubsecp, Some(p2p_privkey.key_pair())).await;
        }
    }

    broadcast_keep_alive_for_pub(ctx, ordermatch_ctx, persistent_pubsecp, None).await;
}

/// Runs the two coins' acceptance checks of a counterparty's protocol information and names the coin that
/// declines (CRD ch.59 R59.4A.5, R59.4A.6). The rel coin is checked only if the base coin accepted, as
/// before: some coins log from inside their check, so evaluating both would change the number of log lines.
pub(crate) fn declining_coin_ticker(
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
    base_protocol_info: &Option<Vec<u8>>,
    rel_protocol_info: &Option<Vec<u8>>,
) -> Option<String> {
    if !base_coin.is_coin_protocol_supported(base_protocol_info) {
        Some(base_coin.ticker().to_owned())
    } else if !rel_coin.is_coin_protocol_supported(rel_protocol_info) {
        Some(rel_coin.ticker().to_owned())
    } else {
        None
    }
}

/// The coin, of the taker's maker coin `base_coin` and taker coin `rel_coin`, whose protocol information in a
/// reservation with the tag `2` does not declare the key `swap_v2_1`, when this taker's request sent the tag `2`
/// (`own_tag`). `None` when the request sent another tag, for a reservation with another tag, and for one that
/// declares the key for both coins (the maintainer's decisions of 2026-12-28). A reservation with the tag `2` that
/// answers a request with the tag `1` is not declined: a peer of an older release or of another implementation may
/// answer so, and the swap then runs as the legacy swap, since the own tag is `1`.
pub(crate) fn v2_reservation_lacking_key(
    own_tag: SwapVersion,
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
    reserved: &MakerReserved,
) -> Option<String> {
    if own_tag.version != TPU_SWAP_VERSION || reserved.swap_version.version != TPU_SWAP_VERSION {
        return None;
    }
    coin_lacking_swap_v2(
        base_coin.ticker(),
        &reserved.base_protocol_info,
        rel_coin.ticker(),
        &reserved.rel_protocol_info,
    )
    .map(str::to_owned)
}

/// The info line for a taker's selection pass that ended without a connect while at least one reservation
/// was declined by a coin acceptance check or for a missing key `swap_v2_1` (CRD ch.59 R59.4A.6; see
/// `v2_reservation_lacking_key`). `None` when nothing was declined.
pub(crate) fn declined_reservations_summary(taker_order_uuid: &Uuid, declined: usize) -> Option<String> {
    (declined > 0).then(|| {
        format!(
            "Taker order {taker_order_uuid}: {declined} reservation(s) declined by a coin acceptance check or for a \
             missing swap_v2_1 key"
        )
    })
}

pub(crate) fn broadcast_ordermatch_message(
    ctx: &MmArc,
    topics: impl IntoIterator<Item = String>,
    msg: new_protocol::OrdermatchMessage,
    p2p_privkey: Option<&KeyPair>,
) {
    let (secret, peer_id) = match p2p_privkey {
        Some(k) => (k.private_bytes(), Some(k.libp2p_peer_id())),
        None => (ctx.secp256k1_key_pair().private_bytes(), None),
    };
    let encoded_msg = encode_and_sign(&msg, &secret).unwrap();
    // CRD ch.32 §32.9B R-MP1 item 2: the cancellation and the swap-negotiation messages leave with priority.
    broadcast_p2p_msg_with_priority(
        ctx,
        topics.into_iter().collect(),
        encoded_msg,
        peer_id,
        msg.is_priority(),
    );
}

/// The refusal text when either coin has fewer than two nodes for swap evidence and no `swap_evidence_node`
/// (CRD ch.51 R100 item 4), `None` when both may trade.
#[cfg_attr(test, mockable)]
pub(crate) fn swap_evidence_admission(first: &MmCoinEnum, second: &MmCoinEnum) -> Option<String> {
    first.swap_evidence_refusal().or_else(|| second.swap_evidence_refusal())
}

/// The error text while the Electrum servers of either coin disagree about the chain (CRD ch.38 R38.6.4o item 12).
#[cfg_attr(test, mockable)]
pub(crate) fn chain_disagreement(first: &MmCoinEnum, second: &MmCoinEnum) -> Option<String> {
    first.chain_disagreement().or_else(|| second.chain_disagreement())
}

/// The maker's choice at swap start (CRD ch.13 §13.7B item 3.1): its own tag is the one its reservation sent (see
/// `sent_swap_version`), the other tag is the request's, and version two needs the key `swap_v2_1` for both coins in
/// the request (the maintainer's decision of 2026-12-28). Answers the own tag too, which a version-two record stores.
pub(crate) fn maker_start_choice(
    maker_match: &MakerMatch,
    maker_coin: &MmCoinEnum,
    taker_coin: &MmCoinEnum,
) -> (SwapVersion, Result<SwapStart, StartRefusal>) {
    let reserved = &maker_match.reserved;
    let own_tag = sent_swap_version(
        reserved.swap_version,
        &reserved.base_protocol_info,
        &reserved.rel_protocol_info,
    );
    let request = &maker_match.request;
    let declared = declares_swap_v2(&request.base_protocol_info, &request.rel_protocol_info);
    let choice = choose_swap_start(own_tag, request.swap_version, declared, maker_coin, taker_coin);
    (own_tag, choice)
}

/// The taker's choice at swap start (CRD ch.13 §13.7B item 3.1): its own tag is the one its request sent (see
/// `TakerOrder::sent_swap_version`), the other tag is the reservation's, and version two needs the key `swap_v2_1`
/// for both coins in the reservation (the maintainer's decision of 2026-12-28). Answers the own tag too, which a
/// version-two record stores.
pub(crate) fn taker_start_choice(
    taker_order: &TakerOrder,
    taker_match: &TakerMatch,
    maker_coin: &MmCoinEnum,
    taker_coin: &MmCoinEnum,
) -> (SwapVersion, Result<SwapStart, StartRefusal>) {
    let own_tag = taker_order.sent_swap_version();
    let reserved = &taker_match.reserved;
    let declared = declares_swap_v2(&reserved.base_protocol_info, &reserved.rel_protocol_info);
    let choice = choose_swap_start(own_tag, reserved.swap_version, declared, maker_coin, taker_coin);
    (own_tag, choice)
}

/// A valid full key that tests pass as the signer of a connect message.
#[cfg(test)]
pub(crate) fn test_connect_signer() -> secp256k1::PublicKey {
    let secret = secp256k1::SecretKey::from_slice(&[1; 32]).expect("a valid secret key");
    secp256k1::PublicKey::from_secret_key(&secp256k1::Secp256k1::new(), &secret)
}

/// Spawns the maker's swap start. `counterparty` is the full key of the signer of the accepted `TakerConnect`.
#[cfg_attr(test, mockable)]
pub(crate) fn lp_connect_start_bob(
    ctx: MmArc,
    maker_match: MakerMatch,
    maker_order: MakerOrder,
    counterparty: secp256k1::PublicKey,
) {
    spawn(with_caller(
        RequestCaller::Swap,
        maker_swap_start(ctx, maker_match, maker_order, counterparty),
    ));
}

/// The names of the maker coin and the taker coin, in this order, that the maker gives the lock-duration rule
/// (CRD ch.51 §51.6K R124): the orderbook tickers of its order's base and rel, as the order holds them from the
/// node's own coin configuration; a coin without one is named by its own ticker.
pub(crate) fn maker_lock_duration_tickers(order: &MakerOrder) -> (&str, &str) {
    (order.base_orderbook_ticker(), order.rel_orderbook_ticker())
}

/// The names of the maker coin and the taker coin, in this order, that the taker gives the lock-duration rule
/// (CRD ch.51 §51.6K R124): the orderbook tickers of its own order, in the roles `TakerOrder::maker_coin_ticker`
/// and `TakerOrder::taker_coin_ticker` give the two coins, so that both sides pass the same coin in the same role;
/// a coin without an orderbook ticker is named by its own ticker.
pub(crate) fn taker_lock_duration_tickers(order: &TakerOrder) -> (&str, &str) {
    match order.request.action {
        TakerAction::Buy => (order.base_orderbook_ticker(), order.rel_orderbook_ticker()),
        TakerAction::Sell => (order.rel_orderbook_ticker(), order.base_orderbook_ticker()),
    }
}

/// The maker side of a matched order: finds the coins and starts the swap, unless a rule refuses it. The legacy or
/// the version-two swap is chosen from the two tags and the coins (CRD ch.13 §13.7B item 3); `counterparty` is the
/// full key of the signer of the accepted `TakerConnect`, the only sender a version-two swap accepts messages from.
pub(crate) async fn maker_swap_start(
    ctx: MmArc,
    maker_match: MakerMatch,
    maker_order: MakerOrder,
    counterparty: secp256k1::PublicKey,
) {
    // aka "maker_loop"
    // A swap not started releases the places its match reserved in the chains of unconfirmed transactions; a
    // started swap releases them when its run ends.
    let taker_coin = match lp_coinfind(&ctx, &maker_order.rel).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            log::error!("Coin {} is not found/enabled", maker_order.rel);
            release_swap_places(&ctx, &maker_match.request.uuid);
            return;
        },
        Err(e) => {
            log::error!("!lp_coinfind({}): {}", maker_order.rel, e);
            release_swap_places(&ctx, &maker_match.request.uuid);
            return;
        },
    };

    let maker_coin = match lp_coinfind(&ctx, &maker_order.base).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            log::error!("Coin {} is not found/enabled", maker_order.base);
            release_swap_places(&ctx, &maker_match.request.uuid);
            return;
        },
        Err(e) => {
            log::error!("!lp_coinfind({}): {}", maker_order.base, e);
            release_swap_places(&ctx, &maker_match.request.uuid);
            return;
        },
    };
    // CRD ch.05 R37: the swap is not started for a pair whose swap key is not the key it pays from.
    if let Some(mismatch) = swap_key_mismatch(&ctx, &maker_coin, &taker_coin) {
        log::warn!("Swap {} not started: {}", maker_match.request.uuid, mismatch);
        release_swap_places(&ctx, &maker_match.request.uuid);
        return;
    }
    // CRD ch.38 R38.6.4o item 12: no new swap while a coin's Electrum servers disagree about the chain; and CRD ch.51
    // R100 item 4: none with a coin that has fewer than two nodes for swap evidence and no `swap_evidence_node`.
    // Nothing has moved yet.
    if let Some(error) =
        chain_disagreement(&maker_coin, &taker_coin).or_else(|| swap_evidence_admission(&maker_coin, &taker_coin))
    {
        log::error!("Swap {} not started: {}", maker_match.request.uuid, error);
        release_swap_places(&ctx, &maker_match.request.uuid);
        return;
    }
    // CRD ch.45 R45.6C.8: no new swap while the computer's clock is off by more than the limit. Nothing has
    // moved yet.
    if let Some(error) = crate::mm2::lp_clock_check::clock_refusal(&ctx) {
        log::warn!("Swap {} not started: {}", maker_match.request.uuid, error);
        release_swap_places(&ctx, &maker_match.request.uuid);
        return;
    }
    let alice = bits256::from(maker_match.request.sender_pubkey.0);
    let maker_amount = maker_match.reserved.get_base_amount().to_decimal();
    let taker_amount = maker_match.reserved.get_rel_amount().to_decimal();
    // CRD ch.05 R45: a swap started now runs with the node key, whose public key is its persistent key.
    let node_key_pair = *ctx.secp256k1_key_pair();
    let uuid = maker_match.request.uuid;
    let my_conf_settings = choose_maker_confs_and_notas(
        maker_order.conf_settings,
        &maker_match.request,
        &maker_coin,
        &taker_coin,
    );
    // detect atomic lock time version implicitly by conf_settings existence in taker request
    let atomic_locktime_v = match maker_match.request.conf_settings {
        Some(_) => {
            let other_conf_settings =
                choose_taker_confs_and_notas(&maker_match.request, &maker_match.reserved, &maker_coin, &taker_coin);
            AtomicLocktimeVersion::V2 {
                my_conf_settings,
                other_conf_settings,
            }
        },
        None => AtomicLocktimeVersion::V1,
    };
    // CRD ch.51 §51.6K R124/R127: the rule takes the orderbook tickers of the order, not the coins' own tickers.
    let (maker_coin_name, taker_coin_name) = maker_lock_duration_tickers(&maker_order);
    let lock_time = lp_atomic_locktime(maker_coin_name, taker_coin_name, atomic_locktime_v);
    // CRD ch.13 §13.7B item 3: the protocol, from this node's tag (as its reservation sent it) and the request's tag;
    // plan `v2-swap-start-path` section 3 items 2 to 4. A refusal comes before anything moves.
    let reserved = &maker_match.reserved;
    let (own_tag, choice) = maker_start_choice(&maker_match, &maker_coin, &taker_coin);
    match choice {
        Ok(SwapStart::Legacy) => (),
        Ok(SwapStart::V2Utxo {
            maker_coin: v2_maker_coin,
            taker_coin: v2_taker_coin,
        }) => {
            log_tag!(
                ctx,
                "";
                fmt = "Entering the version-two maker swap {}/{} with uuid: {}",
                maker_coin.ticker(),
                taker_coin.ticker(),
                id_for_log(&uuid)
            );
            let start = FreshSwapV2 {
                ctx: ctx.clone(),
                uuid,
                maker_coin: v2_maker_coin,
                taker_coin: v2_taker_coin,
                maker_volume: reserved.get_base_amount().clone(),
                taker_volume: reserved.get_rel_amount().clone(),
                started_at: now_ms() / 1000,
                lock_duration: lock_time,
                conf_settings: my_conf_settings,
                secret: fresh_secret(),
                secret_hash_algo: v2_secret_hash_algo(&maker_coin, &taker_coin),
                counterparty_p2p_pub: counterparty,
                swap_version: own_tag.version,
            };
            // A failed version-two swap is never restarted as a legacy one.
            start_maker_swap_v2(start).await;
            return;
        },
        Err(refusal) => {
            log::warn!("Swap {} not started: {}", id_for_log(&uuid), refusal);
            release_swap_places(&ctx, &uuid);
            return;
        },
    }
    log_tag!(
        ctx,
        "";
        fmt = "Entering the maker_swap_loop {}/{} with uuid: {}",
        maker_coin.ticker(),
        taker_coin.ticker(),
        uuid
    );

    let now = now_ms() / 1000;
    if let Err(e) = insert_new_swap_to_db(ctx.clone(), maker_coin.ticker(), taker_coin.ticker(), uuid, now).await {
        error!("Error {} on new swap insertion", e);
    }
    // CRD ch.18 R18.11.81: the lock choice, from the maker coin's member of the request and of the reservation.
    let (request_info, reserved_info) = lock_choice_members(&maker_match.request, &maker_match.reserved);
    let lock_multiplied = maker_lock_is_multiplied(&maker_coin, request_info, reserved_info);
    let maker_swap = MakerSwap::new(
        ctx.clone(),
        alice,
        maker_amount,
        taker_amount,
        node_key_pair,
        uuid,
        Some(maker_order.uuid),
        my_conf_settings,
        maker_coin,
        taker_coin,
        lock_time,
        maker_order.p2p_privkey.map(SerializableSecp256k1Keypair::into_inner),
    )
    .with_lock_multiplied(lock_multiplied);
    run_maker_swap(RunMakerSwapInput::StartNew(maker_swap), ctx).await;
}

/// Spawns the taker's swap start. `counterparty` is the full key of the signer of the accepted `MakerConnected`.
pub(crate) fn lp_connected_alice(
    ctx: MmArc,
    taker_order: TakerOrder,
    taker_match: TakerMatch,
    counterparty: secp256k1::PublicKey,
) {
    spawn(with_caller(
        RequestCaller::Swap,
        taker_swap_start(ctx, taker_order, taker_match, counterparty),
    ));
}

/// The taker side of a matched order: checks the pair and starts the swap (aka "taker_loop"). The legacy or the
/// version-two swap is chosen from the two tags and the coins (CRD ch.13 §13.7B item 3); `counterparty` is the full
/// key of the signer of the accepted `MakerConnected`, the only sender a version-two swap accepts messages from.
pub(crate) async fn taker_swap_start(
    ctx: MmArc,
    taker_order: TakerOrder,
    taker_match: TakerMatch,
    counterparty: secp256k1::PublicKey,
) {
    let maker = bits256::from(taker_match.reserved.sender_pubkey.0);
    let taker_coin_ticker = taker_order.taker_coin_ticker();
    let taker_coin = match lp_coinfind(&ctx, taker_coin_ticker).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            log::error!("Coin {} is not found/enabled", taker_coin_ticker);
            return;
        },
        Err(e) => {
            log::error!("!lp_coinfind({}): {}", taker_coin_ticker, e);
            return;
        },
    };

    let maker_coin_ticker = taker_order.maker_coin_ticker();
    let maker_coin = match lp_coinfind(&ctx, maker_coin_ticker).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            log::error!("Coin {} is not found/enabled", maker_coin_ticker);
            return;
        },
        Err(e) => {
            log::error!("!lp_coinfind({}): {}", maker_coin_ticker, e);
            return;
        },
    };

    // CRD ch.05 R37: the swap is not started for a pair whose swap key is not the key it pays from.
    if let Some(mismatch) = swap_key_mismatch(&ctx, &maker_coin, &taker_coin) {
        log::warn!(
            "Swap {} not started: {}",
            taker_match.reserved.taker_order_uuid,
            mismatch
        );
        return;
    }
    // CRD ch.38 R38.6.4o item 12: no new swap while a coin's Electrum servers disagree about the chain; and CRD ch.51
    // R100 item 4: none with a coin that has fewer than two nodes for swap evidence and no `swap_evidence_node`.
    // Nothing has moved yet.
    if let Some(error) =
        chain_disagreement(&maker_coin, &taker_coin).or_else(|| swap_evidence_admission(&maker_coin, &taker_coin))
    {
        log::error!("Swap {} not started: {}", taker_match.reserved.taker_order_uuid, error);
        return;
    }
    // CRD ch.45 R45.6C.8: no new swap while the computer's clock is off by more than the limit. Nothing has
    // moved yet.
    if let Some(error) = crate::mm2::lp_clock_check::clock_refusal(&ctx) {
        log::warn!("Swap {} not started: {}", taker_match.reserved.taker_order_uuid, error);
        return;
    }
    // CRD ch.05 R45: a swap started now runs with the node key, whose public key is its persistent key.
    let node_key_pair = *ctx.secp256k1_key_pair();
    let maker_amount = taker_match.reserved.get_base_amount().clone();
    let taker_amount = taker_match.reserved.get_rel_amount().clone();
    let uuid = taker_match.reserved.taker_order_uuid;

    let my_conf_settings =
        choose_taker_confs_and_notas(&taker_order.request, &taker_match.reserved, &maker_coin, &taker_coin);
    // detect atomic lock time version implicitly by conf_settings existence in maker reserved
    let atomic_locktime_v = match taker_match.reserved.conf_settings {
        Some(_) => {
            let other_conf_settings = choose_maker_confs_and_notas(
                taker_match.reserved.conf_settings,
                &taker_order.request,
                &maker_coin,
                &taker_coin,
            );
            AtomicLocktimeVersion::V2 {
                my_conf_settings,
                other_conf_settings,
            }
        },
        None => AtomicLocktimeVersion::V1,
    };
    // CRD ch.51 §51.6K R124/R127: the rule takes the orderbook tickers of the order, not the coins' own tickers.
    let (maker_coin_name, taker_coin_name) = taker_lock_duration_tickers(&taker_order);
    let locktime = lp_atomic_locktime(maker_coin_name, taker_coin_name, atomic_locktime_v);
    // CRD ch.13 §13.7B item 3: the protocol, from this node's tag (as its request sent it) and the reservation's tag;
    // plan `v2-swap-start-path` section 3 items 2 to 4. A refusal comes before anything moves.
    let (own_tag, choice) = taker_start_choice(&taker_order, &taker_match, &maker_coin, &taker_coin);
    match choice {
        Ok(SwapStart::Legacy) => (),
        Ok(SwapStart::V2Utxo {
            maker_coin: v2_maker_coin,
            taker_coin: v2_taker_coin,
        }) => {
            log_tag!(
                ctx,
                "";
                fmt = "Entering the version-two taker swap {}/{} with uuid: {}",
                maker_coin.ticker(),
                taker_coin.ticker(),
                id_for_log(&uuid)
            );
            let start = FreshSwapV2 {
                ctx: ctx.clone(),
                uuid,
                maker_coin: v2_maker_coin,
                taker_coin: v2_taker_coin,
                maker_volume: maker_amount,
                taker_volume: taker_amount,
                started_at: now_ms() / 1000,
                lock_duration: locktime,
                conf_settings: my_conf_settings,
                secret: fresh_secret(),
                secret_hash_algo: v2_secret_hash_algo(&maker_coin, &taker_coin),
                counterparty_p2p_pub: counterparty,
                swap_version: own_tag.version,
            };
            // A failed version-two swap is never restarted as a legacy one.
            start_taker_swap_v2(start, (&maker_coin, &taker_coin)).await;
            return;
        },
        Err(refusal) => {
            log::warn!("Swap {} not started: {}", id_for_log(&uuid), refusal);
            return;
        },
    }
    log_tag!(
        ctx,
        "";
        fmt = "Entering the taker_swap_loop {}/{} with uuid: {}",
        maker_coin.ticker(),
        taker_coin.ticker(),
        uuid
    );
    let now = now_ms() / 1000;
    if let Err(e) = insert_new_swap_to_db(ctx.clone(), taker_coin.ticker(), maker_coin.ticker(), uuid, now).await {
        error!("Error {} on new swap insertion", e);
    }
    // CRD ch.18 R18.11.81: the lock choice, from the maker coin's member of the request and of the reservation.
    let (request_info, reserved_info) = lock_choice_members(&taker_order.request, &taker_match.reserved);
    let lock_multiplied = maker_lock_is_multiplied(&maker_coin, request_info, reserved_info);
    let taker_swap = TakerSwap::new(
        ctx.clone(),
        maker,
        maker_amount,
        taker_amount,
        node_key_pair,
        uuid,
        Some(uuid),
        my_conf_settings,
        maker_coin,
        taker_coin,
        locktime,
        taker_order.p2p_privkey.map(SerializableSecp256k1Keypair::into_inner),
    )
    .with_lock_multiplied(lock_multiplied);
    run_taker_swap(RunTakerSwapInput::StartNew(taker_swap), ctx).await
}

/// Selects the tracked public keys whose state the maintenance sweep must evict (CRD ch.59 R59.6.4),
/// together with the identifiers of the orders they own.
///
/// The node's own persistent public key and every per-order public key it makes orders under
/// (`my_p2p_pubkeys`) are never selected (R59.6.5): our own keep-alives are not delivered back to us,
/// so their liveness instant would otherwise age out.
pub(crate) fn stale_pubkeys(
    pubkeys_state: &HashMap<String, OrderbookPubkeyState>,
    my_persistent_pubkey: &str,
    my_p2p_pubkeys: &HashSet<String>,
    timeout_secs: u64,
    now_secs: u64,
) -> (Vec<Uuid>, Vec<String>) {
    let mut uuids_to_remove = vec![];
    let mut pubkeys_to_remove = vec![];
    for (pubkey, state) in pubkeys_state.iter() {
        let is_own = pubkey == my_persistent_pubkey || my_p2p_pubkeys.contains(pubkey);
        if !is_own && state.last_keep_alive + timeout_secs <= now_secs {
            uuids_to_remove.extend(state.orders_uuids.iter().map(|(uuid, _)| *uuid));
            pubkeys_to_remove.push(pubkey.clone());
        }
    }
    (uuids_to_remove, pubkeys_to_remove)
}

/// A pair of another maker that the maintenance sweep pruned (CRD ch.32 R-GH14 item 2).
#[derive(Debug, PartialEq)]
pub(crate) struct PrunedPair {
    pub(crate) pubkey: String,
    pub(crate) alb_pair: String,
    /// How many orders of the pubkey on the pair left the read index.
    pub(crate) removed_orders: usize,
}

/// Selects the (pubkey, pair) combinations whose liveness instant is past the window (CRD ch.32 R-GH14 item 2),
/// with the comparison the per-pubkey eviction makes ([`stale_pubkeys`]).
///
/// Three kinds of pubkey are left out: the node's own persistent key and every per-order key it makes orders
/// under (item 4), a pubkey that is itself past its window, which the per-pubkey eviction removes whole, and
/// one that has no record.
pub(crate) fn stale_pairs(
    pair_liveness: &PairLiveness,
    pubkeys_state: &HashMap<String, OrderbookPubkeyState>,
    my_persistent_pubkey: &str,
    my_p2p_pubkeys: &HashSet<String>,
    timeout_secs: u64,
    now_secs: u64,
) -> Vec<(String, String)> {
    pair_liveness.stale(timeout_secs, now_secs, |pubkey| {
        let is_own = pubkey == my_persistent_pubkey || my_p2p_pubkeys.contains(pubkey);
        !is_own
            && pubkeys_state
                .get(pubkey)
                .is_some_and(|state| state.last_keep_alive + timeout_secs > now_secs)
    })
}

/// The per-pair part of the maintenance sweep (CRD ch.32 R-GH14 item 2): every pair of another maker whose
/// liveness instant is past the window leaves the read index, with the trie events the per-pubkey eviction
/// queues for an order, and its held root and delta history are dropped by a `ClearPair` event. The maker's
/// record and its other pairs stay. Does nothing with `pair_liveness` off.
///
/// The order book lock is held from the decision to the queueing, so an order message that is being applied
/// either has its instant recorded before the decision or reaches the trie after the clear (lock order: order
/// book, trie store, then the instants, which are a leaf).
pub(crate) fn prune_stale_pairs(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    my_persistent_pubkey: &str,
    timeout_secs: u64,
    now_secs: u64,
) -> Vec<PrunedPair> {
    if !ordermatch_ctx.pair_liveness.is_on() {
        return vec![];
    }
    let mut orderbook = ordermatch_ctx.orderbook.lock();
    let stale = {
        let trie_store = ordermatch_ctx.trie_store.lock();
        stale_pairs(
            &ordermatch_ctx.pair_liveness,
            &trie_store.pubkeys_state,
            my_persistent_pubkey,
            &orderbook.my_p2p_pubkeys,
            timeout_secs,
            now_secs,
        )
    };
    if stale.is_empty() {
        return vec![];
    }

    let mut ops = Vec::new();
    let mut pruned = Vec::with_capacity(stale.len());
    for (pubkey, alb_pair) in stale {
        let mut removed_orders = 0;
        for uuid in orderbook.pubkey_pair_order_uuids(&pubkey, &alb_pair) {
            if let Some((_item, op)) = orderbook.index_remove(uuid) {
                ops.push(op);
                removed_orders += 1;
            }
        }
        ops.push(TrieOp::ClearPair {
            pubkey: pubkey.clone(),
            alb_pair: alb_pair.clone(),
        });
        // The worker forgets it too; doing it here keeps the next pass from selecting the pair again.
        ordermatch_ctx.pair_liveness.clear_pair(&pubkey, &alb_pair);
        pruned.push(PrunedPair {
            pubkey,
            alb_pair,
            removed_orders,
        });
    }
    orderbook.queue_trie_ops(&ordermatch_ctx.trie_ops_tx, ops);
    collect_orderbook_metrics(ctx, &orderbook);
    drop(orderbook);

    for pair in &pruned {
        log::debug!(
            "Pruned the pair {} of pubkey {}: no keep-alive, order message or answer for {} s, {} order(s) removed",
            pair.alb_pair,
            pair.pubkey,
            timeout_secs,
            pair.removed_orders
        );
    }
    log::info!(
        "Pruned {} pair(s) of makers that stopped advertising them ({} order(s) removed)",
        pruned.len(),
        pruned.iter().map(|pair| pair.removed_orders).sum::<usize>()
    );
    pruned
}

/// Cancels the maker orders whose own timeout has elapsed (CRD ch.12 §12.8). The order's lock is held for the
/// announcement only; the deletion from storage runs after it is released (R7a).
pub(crate) async fn cancel_expired_maker_orders(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext) {
    let expired = ordermatch_ctx.maker_orders_ctx.lock().drop_expired();
    for (uuid, order_mutex, gate) in expired {
        log::info!("Order '{}' is expired, cancelling", uuid);
        failed_read_keep::release(ordermatch_ctx, &uuid);
        let expired = {
            let order = order_mutex.lock().await;
            maker_order_cancelled_p2p_notify(ctx.clone(), &order);
            RemovedMakerOrder::already_dropped(gate, &order)
        };
        expired.delete(ctx, MakerOrderCancellationReason::Expired).await;
    }
}

pub async fn lp_ordermatch_loop(ctx: MmArc) {
    let crypto_ctx = match CryptoCtx::from_ctx(&ctx) {
        Ok(c) => c,
        Err(_) => {
            // No signing identity (e.g. no-login mode) — ordermatch loop inactive.
            return;
        },
    };
    let my_pubsecp = crypto_ctx.mm2_internal_pubkey_hex();

    let maker_order_timeout = ctx.conf["maker_order_timeout"].as_u64().unwrap_or(MAKER_ORDER_TIMEOUT);
    loop {
        if ctx.is_stopping() {
            break;
        }
        let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();

        handle_timed_out_taker_orders(ctx.clone(), &ordermatch_ctx).await;
        handle_timed_out_maker_matches(ctx.clone(), &ordermatch_ctx).await;
        enforce_floor_on_saved_orders(&ctx, &ordermatch_ctx).await;
        check_balance_for_maker_orders(ctx.clone(), &ordermatch_ctx).await;

        // Collect maker orders whose per-order timeout has elapsed (TimedMap TTL).
        cancel_expired_maker_orders(&ctx, &ordermatch_ctx).await;

        {
            // Remove "timed out" pubkeys states with their orders from orderbook.
            // Phase 1: identify stale pubkeys and their orders using trie_store,
            // then remove index entries under orderbook lock, collecting trie ops.
            // Lock order: `orderbook` first (cloned out and released), then `trie_store`,
            // matching `process_sync_pubkey_orderbook_state`; the two are never held together here.
            let my_p2p_pubkeys = ordermatch_ctx.orderbook.lock().my_p2p_pubkeys.clone();
            let (uuids_to_remove, pubkeys_to_remove) = {
                let trie_store = ordermatch_ctx.trie_store.lock();
                stale_pubkeys(
                    &trie_store.pubkeys_state,
                    &my_pubsecp,
                    &my_p2p_pubkeys,
                    maker_order_timeout,
                    now_ms() / 1000,
                )
            };

            {
                let mut ops = Vec::new();
                let mut orderbook = ordermatch_ctx.orderbook.lock();
                for uuid in uuids_to_remove {
                    if let Some((_item, op)) = orderbook.index_remove(uuid) {
                        ops.push(op);
                    }
                }
                for pubkey in &pubkeys_to_remove {
                    ops.push(TrieOp::RemovePubkey { pubkey: pubkey.clone() });
                }
                // Phase 2: queue the trie ops before the guard is released (CRD ch.32 R-T3b item 1)
                orderbook.queue_trie_ops(&ordermatch_ctx.trie_ops_tx, ops);
                collect_orderbook_metrics(&ctx, &orderbook);
            }
        }

        // CRD ch.32 R-GH14: the pairs a maker no longer advertises, in the same pass as the eviction above.
        prune_stale_pairs(&ctx, &ordermatch_ctx, &my_pubsecp, maker_order_timeout, now_ms() / 1000);

        reconcile_missing_own_maker_orders(&ctx, &ordermatch_ctx).await;

        // A node that sees no synchronization event for a while still reports the window that ended.
        ordermatch_ctx.sync_log.flush(now_ms());

        Timer::sleep(0.777).await;
    }
}

/// Period of the trie store maintenance. The diffs of a pair history live 300 s, so one that is past
/// its time to live is held at most a tenth longer than it has to.
const TRIE_MAINTENANCE_PERIOD_SECS: f64 = 30.;
/// The nodes no trie refers to any more are purged on every 20th tick, that is every 600 s.
const MEMORY_DB_PURGE_EVERY_TICKS: u64 = 20;

/// One round of the trie store maintenance (never awaits, so no lock is held across a suspension):
/// expire the histories, purge `memory_db` when `purge` is set, and report the gauges. The trie store
/// lock and the orderbook lock are taken one after the other, never together.
pub(crate) fn run_trie_store_maintenance(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, purge: bool) {
    let snapshot = {
        let mut trie_store = ordermatch_ctx.trie_store.lock();
        trie_store.expire_histories();
        if purge {
            trie_store.purge_memory_db();
        }
        // `memory_db` is measured on purge ticks only, right after the purge, where the table is small.
        trie_store.snapshot(purge)
    };
    // Read after `applied_batches` (see `collect_trie_store_metrics`).
    let enqueued_batches = ordermatch_ctx.orderbook.lock().trie_ops_enqueued;
    collect_trie_store_metrics(ctx, &snapshot, enqueued_batches);
    if purge {
        // Both locks are released here: `malloc_trim` can take milliseconds and must not delay the trie worker.
        release_freed_heap();
    }
}

/// Parses the resident set size in bytes out of the content of `/proc/self/statm` (the second field is the
/// number of resident pages).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn parse_statm_rss_bytes(statm: &str, page_size: u64) -> Option<u64> {
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    resident_pages.checked_mul(page_size)
}

/// The resident set size of this process in bytes, or `None` when it cannot be read.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn current_rss_bytes() -> Option<u64> {
    // SAFETY: `sysconf` has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size).ok().filter(|size| *size > 0)?;
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_statm_rss_bytes(&statm, page_size)
}

/// After the purge the freed memory of the trie store is still held in the glibc arenas and counted in the
/// resident set of the process: hand it back to the system. The line with the resident set before and after is
/// logged when the resident set can be read.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn release_freed_heap() {
    let rss_before = current_rss_bytes();
    // SAFETY: `malloc_trim` has no preconditions, it may be called at any time from any thread.
    unsafe {
        libc::malloc_trim(0);
    }
    if let (Some(before), Some(after)) = (rss_before, current_rss_bytes()) {
        log::debug!("malloc_trim after trie store purge: rss {} -> {} bytes", before, after);
    }
}

/// Only glibc has `malloc_trim`: nothing to do elsewhere.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn release_freed_heap() {}

/// Whether an own order of the coins `base` and `rel` in the order-book pair `alb_pair` is paused, for either cause: its
/// pair is paused, or one of its coins is, which the next check round turns into a pause of the pair. The locks of
/// the two pauses are taken one after the other and released at once; call it without the lock of the own maker orders,
/// which is taken after that of the chain pause elsewhere.
pub(crate) fn own_order_is_paused(ordermatch_ctx: &OrdermatchContext, alb_pair: &str, base: &str, rel: &str) -> bool {
    if pair_is_paused(ordermatch_ctx, alb_pair) {
        return true;
    }
    let pause = ordermatch_ctx.evidence_pause.lock();
    pause.is_paused(base) || pause.is_paused(rel)
}

/// The maintenance step for the own maker orders that are absent from the local orderbook (CRD ch.60 R60.4.6
/// item 5, ch.59 R59.6.7): reconcile each with a fresh balance read, then re-announce it or cancel it. An order with
/// a match that has not connected yet is neither, until the match connects or times out.
///
/// The reads (the pair lookup, the base coin's spendable balance and the maximum maker volume, which reads a
/// fee) take network round trips, so no order's lock is held across them: the lock is taken briefly to copy the
/// tickers, and again to apply the result. The balance of a base coin is read once per pass, however many missing
/// orders it has.
///
/// A pass takes its balance and allowance reads through the cache of the balances and allowances (CRD ch.35, status
/// note of 2026-12-27 after T35.69, item 4) and its fee readings through one request scope (CRD ch.57, status note of
/// 2026-12-27 after R57.2.7, items 1 and 3). It runs as often as before.
///
/// An order that stays missing is read at most once per [`MISSING_ORDER_READ_WINDOW_MS`] (CRD ch.35, status note of
/// 2026-12-31 after T35.75): see [`MissingOrderReads`].
pub(crate) async fn reconcile_missing_own_maker_orders(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext) {
    reconcile_missing_own_maker_orders_at(ctx, ordermatch_ctx, now_ms()).await
}

/// [`reconcile_missing_own_maker_orders`] at the time `now`, in milliseconds, by which the window of
/// [`MissingOrderReads`] is judged.
pub(crate) async fn reconcile_missing_own_maker_orders_at(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, now: u64) {
    with_request_fee_scope(ctx, reconcile_missing_own_maker_orders_pass(ctx, ordermatch_ctx, now)).await
}

/// The shortest time between two reads of an own maker order that stays missing from the local order book, in
/// milliseconds (CRD ch.35, status note of 2026-12-31 after T35.75, maintainer decision of 2026-12-31).
pub(crate) const MISSING_ORDER_READ_WINDOW_MS: u64 = 15_000;

/// When the order loop's re-check last read each own maker order that has been missing from the local order book
/// in every pass since (CRD ch.35, status note of 2026-12-31 after T35.75).
///
/// An order that was not missing in the previous pass, or that the re-check has not read yet, is read at once. An
/// order that stays missing is read again once [`MISSING_ORDER_READ_WINDOW_MS`] has passed since its last read; the
/// passes in between make no read for it and do not announce it, but still make every check that needs no read
/// (untradable, paused, hidden, waiting for the claim fee). An order that is no longer missing, or that such a check
/// holds back, is forgotten, so it is read at once when it is missing and not held back again. So is an order whose
/// read the pass does not apply: a pause or hold that started during the reads, a match that has not connected, or a
/// failed read after which the order is kept; the next pass reads it again, as before.
#[derive(Debug, Default)]
pub(crate) struct MissingOrderReads {
    last_read_ms: HashMap<Uuid, u64>,
}

impl MissingOrderReads {
    /// Forgets every order that is not in `missing`, the orders missing in this pass.
    fn keep_missing(&mut self, missing: &[Uuid]) {
        let missing: HashSet<&Uuid> = missing.iter().collect();
        self.last_read_ms.retain(|uuid, _| missing.contains(uuid));
    }

    /// Forgets the last read of `uuid`, so the next pass reads it at once if it is missing: a check that needs no read
    /// holds it back in this pass, the pass did not apply its read, or an event changed what a read would find (a match
    /// timed out or connected, the claim fee shows it again).
    pub(crate) fn forget(&mut self, uuid: &Uuid) { self.last_read_ms.remove(uuid); }

    /// Whether the missing order `uuid` is read in the pass at `now`; when it is, the read is recorded. A clock that
    /// stepped back counts as the window having passed.
    fn take_read(&mut self, uuid: Uuid, now: u64) -> bool {
        let due = self.last_read_ms.get(&uuid).is_none_or(|last| {
            now.checked_sub(*last)
                .is_none_or(|age| age >= MISSING_ORDER_READ_WINDOW_MS)
        });
        if due {
            self.last_read_ms.insert(uuid, now);
        }
        due
    }
}

/// One pass of [`reconcile_missing_own_maker_orders`], inside its request scope, at the time `now`.
async fn reconcile_missing_own_maker_orders_pass(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, now: u64) {
    let mut missing_uuids = Vec::new();
    let mut to_cancel = Vec::new();
    {
        let orderbook = ordermatch_ctx.orderbook.lock();
        for (uuid, _) in ordermatch_ctx.maker_orders_ctx.lock().iter() {
            if !orderbook.order_set.contains_key(uuid) {
                missing_uuids.push(*uuid);
            }
        }
    }
    ordermatch_ctx.missing_order_reads.lock().keep_missing(&missing_uuids);

    // What the reads need from each missing order, copied under its lock, which is released at once.
    let mut missing_orders = Vec::new();
    for uuid in missing_uuids {
        let order_mutex = match ordermatch_ctx.maker_orders_ctx.lock().get_order(&uuid) {
            Some(o) => o.clone(),
            None => continue,
        };
        let (base_ticker, rel_ticker, alb_pair, facts) = {
            let order = order_mutex.lock().await;
            // `setprice` adds a new order to the own orders before it announces it, and holds its lock until then: the
            // scan above can fall in between, so whether the order is missing is decided here.
            if ordermatch_ctx.orderbook.lock().order_set.contains_key(&uuid) {
                continue;
            }
            (
                order.base.clone(),
                order.rel.clone(),
                order_pair(&order),
                OrderFacts::from(&*order),
            )
        };
        missing_orders.push((uuid, order_mutex, base_ticker, rel_ticker, alb_pair, facts));
    }

    // The maximum maker volume of each base coin, or why it could not be had and whether that is a balance too small:
    // the balance and the fee are read once per base coin and pass, with no order lock held.
    let mut max_vols: HashMap<String, Result<MmNumber, (String, bool)>> = HashMap::new();
    let mut reads = Vec::new();
    // CRD ch.35, status note of 2026-12-31 after T35.75: an order that a check without a read holds back is read at
    // once when it is no longer held back.
    let no_read_due = |uuid: &Uuid| ordermatch_ctx.missing_order_reads.lock().forget(uuid);
    for (uuid, order_mutex, base_ticker, rel_ticker, alb_pair, facts) in missing_orders {
        // CRD ch.60 R60.6.5: an order the startup found untradable costs no lookup and no read.
        if ordermatch_ctx.is_kept_untradable(&uuid) {
            no_read_due(&uuid);
            continue;
        }
        let (base, rel) = match find_pair(ctx, &base_ticker, &rel_ticker).await {
            Ok(Some(pair)) => pair,
            _ => {
                no_read_due(&uuid);
                continue;
            },
        };
        // CRD ch.60 R60.6.5: the check of order creation, on the active coins, before any balance is read: an
        // order of a pair that cannot trade is not announced, and it is not cancelled either.
        if ordermatch_ctx.order_is_untradable(ctx, "Maker", &uuid, &base, &rel) {
            no_read_due(&uuid);
            continue;
        }
        // A paused order is announced by the check loop once its coins are ready and an order of its pair has room
        // (maintainer decisions of 2026-11-25/26 under CRD ch.51 R100 and of 2026-12-15).
        if own_order_is_paused(ordermatch_ctx, &alb_pair, base.ticker(), rel.ticker()) {
            no_read_due(&uuid);
            continue;
        }
        // An order that is hidden or waiting for the claim fee of its coins costs no read: this step runs in every
        // pass of the order loop. The claim fee explains why it is not announced, so it is no longer kept after a
        // failed read.
        note_coins(ctx, ordermatch_ctx, [&base, &rel]);
        if hold_missing_order(ordermatch_ctx, uuid, &facts) {
            failed_read_keep::release(ordermatch_ctx, &uuid);
            no_read_due(&uuid);
            continue;
        }
        // CRD ch.35, status note of 2026-12-31 after T35.75: an order that stays missing is read once per window.
        if !ordermatch_ctx.missing_order_reads.lock().take_read(uuid, now) {
            continue;
        }
        if !max_vols.contains_key(&base_ticker) {
            let max_vol = match base.my_spendable_balance_by_mode(ReadMode::Cached).compat().await {
                Ok(current_balance) => {
                    // Counts the own unconfirmed change as owned, as the balance watch does.
                    let current_balance = current_balance + base.own_unconfirmed_change().await;
                    match calc_max_maker_vol(
                        ctx,
                        &base,
                        &current_balance,
                        FeeApproxStage::OrderIssue,
                        ReadMode::Cached,
                    )
                    .await
                    {
                        Ok(info) => Ok(info.volume),
                        Err(e) => Err((e.to_string(), e.get_inner().not_sufficient_balance())),
                    }
                },
                Err(e) => Err((e.to_string(), false)),
            };
            max_vols.insert(base_ticker.clone(), max_vol);
        }
        reads.push((uuid, order_mutex, base_ticker, base, rel));
    }

    // Apply under the order's lock, to an order that is still there.
    for (uuid, order_mutex, base_ticker, base, rel) in reads {
        let mut order = order_mutex.lock().await;
        // The end of a pause may have announced the order during the reads: then it is not missing any more, and the
        // balance watch is responsible for its volume.
        if ordermatch_ctx.orderbook.lock().order_set.contains_key(&uuid) {
            continue;
        }
        // A pause may have started during the reads, or the order may have changed or its limit moved so that it is
        // hidden now: then the order is left as it is. CRD ch.35, status note of 2026-12-31 after T35.75, item 2: a
        // read whose result is not applied does not count for the window, so the next pass reads the order again.
        if own_order_is_paused(ordermatch_ctx, &order_pair(&order), &order.base, &order.rel) {
            no_read_due(&uuid);
            continue;
        }
        if hold_missing_order(ordermatch_ctx, uuid, &OrderFacts::from(&*order)) {
            failed_read_keep::release(ordermatch_ctx, &uuid);
            no_read_due(&uuid);
            continue;
        }
        // A match that has not connected may still time out and give its volume back
        // (`handle_timed_out_maker_matches`), so the order is left as it is, whatever the read gave: the first pass after
        // the match connects or is dropped judges it. Checked here, on the locked order, as a match can arrive during
        // the reads.
        if order.has_ongoing_matches() {
            no_read_due(&uuid);
            continue;
        }
        let max_vol = match max_vols.get(&base_ticker) {
            Some(Ok(max_vol)) => max_vol.clone(),
            Some(Err((e, too_small))) => {
                // An order whose volume could not be read for another cause than a balance too small is not cancelled
                // (switch `keep_order_on_failed_read`, or an order the claim fee left to this step): it stays
                // unannounced and the next pass reads again (`failed_read_keep`).
                if !too_small && keeps_after_failed_read(ctx, ordermatch_ctx, uuid) {
                    no_read_due(&uuid);
                    continue;
                }
                log::info!("Error {} on balance check to kickstart order {}, cancelling", e, uuid);
                to_cancel.push(uuid);
                continue;
            },
            None => continue,
        };

        let maker_orders = ordermatch_ctx.maker_orders_ctx.lock();
        // The order may have been cancelled or filled since it was read: then it is left alone and not announced.
        if !maker_orders.contains_key(&uuid) {
            continue;
        }

        if max_vol < order.available_amount() {
            order.max_base_vol = order.reserved_amount() + max_vol;
        }
        if order.available_amount() < order.min_base_vol {
            log::info!("Insufficient volume available for order {}, cancelling", uuid);
            to_cancel.push(uuid);
            continue;
        }

        // notify other nodes only if maker order is still there keeping maker_orders locked during the operation
        reannounce_missing_own_order(ctx, &order, own_protocol_info(ctx, &base), own_protocol_info(ctx, &rel));
    }

    for uuid in to_cancel {
        let maybe_order_mutex = ordermatch_ctx.maker_orders_ctx.lock().get_order(&uuid);
        if let Some(order_mutex) = maybe_order_mutex {
            let cancelled = {
                let order = order_mutex.lock().await;
                // An order that was announced since it was read is not missing any more: it stays, and the balance
                // checks of the announced orders are responsible for it.
                if ordermatch_ctx.orderbook.lock().order_set.contains_key(&uuid) {
                    continue;
                }
                // A paused or hidden order is never cancelled here, also when its pause started, or it was hidden, after
                // the decision above. Nor is an order with a match that has not connected, which may have arrived since.
                if own_order_is_paused(ordermatch_ctx, &order_pair(&order), &order.base, &order.rel)
                    || is_held_back(ordermatch_ctx, &uuid)
                    || order.has_ongoing_matches()
                {
                    continue;
                }
                // This checks that the order hasn't been removed by another process
                RemovedMakerOrder::take_out(ordermatch_ctx, &order)
            };
            if let Some(cancelled) = cancelled {
                cancelled
                    .delete(ctx, MakerOrderCancellationReason::InsufficientBalance)
                    .await;
            }
        }
    }
}

/// Keeps the memory of the trie store bounded independently of the traffic: histories expire on a
/// timer, not on the next update of their pair, and `memory_db` is purged and shrunk every 600 s.
pub async fn clean_memory_loop(ctx_weak: MmWeak) {
    let mut tick: u64 = 0;
    loop {
        {
            let ctx = match MmArc::from_weak(&ctx_weak) {
                Some(ctx) => ctx,
                None => return,
            };
            if ctx.is_stopping() {
                break;
            }

            let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
            run_trie_store_maintenance(&ctx, &ordermatch_ctx, tick.is_multiple_of(MEMORY_DB_PURGE_EVERY_TICKS));
        }
        tick += 1;
        Timer::sleep(TRIE_MAINTENANCE_PERIOD_SECS).await;
    }
}

/// Transforms the timed out and unmatched GTC taker orders to maker. An order becomes a live maker order only once its
/// maker record is written and its taker record is gone, so a stop at any point leaves at least one of the two records
/// (see [`orders_kick_start`] for both). Where storage refuses one of the steps, the order stays a taker order and
/// waits for another attempt ([`TakerConversions`]).
///
/// # Safety
///
/// The function locks the [`OrdermatchContext::maker_orders_ctx`] and [`OrdermatchContext::my_taker_orders`] mutexes.
pub(crate) async fn handle_timed_out_taker_orders(ctx: MmArc, ordermatch_ctx: &OrdermatchContext) {
    handle_timed_out_taker_orders_with(ctx, ordermatch_ctx, &shielded_coin_floor, now_ms()).await
}

/// [`handle_timed_out_taker_orders`] with the scope of the coin floor and the time given: `floor_of` names the minimum
/// trading volume that applies to a coin of a saved order, or `None` where none applies; `now` is the time of the step
/// in milliseconds, by which the orders time out and the waiting ones are tried again.
pub(crate) async fn handle_timed_out_taker_orders_with(
    ctx: MmArc,
    ordermatch_ctx: &OrdermatchContext,
    floor_of: &CoinFloorScope<'_>,
    now: u64,
) {
    let mut my_taker_orders = ordermatch_ctx.my_taker_orders.lock().await;

    // Before any conversion of this step, so a maker record written below is never taken for a leftover one.
    retry_leftover_deletions(&ctx, ordermatch_ctx, now).await;

    let storage = MyOrdersStorage::new(ctx.clone());
    let mut my_actual_taker_orders = HashMap::with_capacity(my_taker_orders.len());

    for (uuid, order) in my_taker_orders.drain() {
        if order.created_at + order.timeout * 1000 >= now {
            my_actual_taker_orders.insert(uuid, order);
            continue;
        }

        if !order.matches.is_empty() || order.order_type != OrderType::GoodTillCancelled {
            delete_my_taker_order(ctx.clone(), order, TakerOrderCancellationReason::TimedOut)
                .compat()
                .await
                .ok();
            continue;
        }

        // transform the timed out taker order to maker

        let mut maker_order: MakerOrder = order.clone().into();
        // The minimum trading volume of the coins applies to the order that is about to be created, also while it waits
        // for another attempt. Where a coin is not active the order is created and checked once both coins are.
        let mut raised_from = None;
        let mut floor_is_pending = false;
        match find_pair(&ctx, &maker_order.base, &maker_order.rel).await {
            Ok(Some((base, rel))) => {
                match saved_order_floor_decision(&maker_order, floor_of(&base).as_ref(), floor_of(&rel).as_ref()) {
                    SavedOrderFloor::Keep => {},
                    SavedOrderFloor::Cancel(reason) => {
                        log::info!(
                            "Taker order {} ({}/{}) is cancelled instead of becoming a maker order: {}",
                            maker_order.uuid,
                            maker_order.base,
                            maker_order.rel,
                            reason
                        );
                        delete_my_taker_order(ctx.clone(), order, TakerOrderCancellationReason::Cancelled)
                            .compat()
                            .await
                            .ok();
                        continue;
                    },
                    SavedOrderFloor::Raise(new_min) => {
                        raised_from = Some(std::mem::replace(&mut maker_order.min_base_vol, new_min));
                    },
                }
            },
            _ => floor_is_pending = true,
        }

        if !ordermatch_ctx.taker_conversions.lock().may_convert(&uuid, now) {
            my_actual_taker_orders.insert(uuid, order);
            continue;
        }
        // The stored order first: it becomes a live maker order only once the maker record is written and the taker
        // record is gone, so a stop in between loses nothing.
        if let Err(reason) = replace_taker_record_by_maker_record(&ctx, ordermatch_ctx, &order, &maker_order, now).await
        {
            log::warn!(
                "Taker order {} ({}/{}) stays a taker order and cannot be matched for now: {}. The next attempt to \
                 make it a maker order follows in 60 seconds",
                id_for_log(&uuid),
                order.request.base,
                order.request.rel,
                reason
            );
            ordermatch_ctx.taker_conversions.lock().wait(uuid, now);
            my_actual_taker_orders.insert(uuid, order);
            continue;
        }

        if let Some(old_min) = raised_from {
            log::info!(
                "Taker order {} ({}/{}) becomes a maker order with its minimum volume raised from {} to {}, \
                 the minimum trading volume of its coins",
                id_for_log(&maker_order.uuid),
                maker_order.base,
                maker_order.rel,
                old_min.to_decimal(),
                maker_order.min_base_vol.to_decimal()
            );
        }
        if floor_is_pending {
            ordermatch_ctx.saved_floor_pending.lock().insert(uuid);
        }
        // The lock of the order is held from before it is among the own orders until it is announced or left unannounced.
        // Every cancellation takes it, so a cancellation on another thread deletes the record, which is written already,
        // and writes its status to the history after the one written here, and is announced after the order. The lock is
        // new, so taking it does not wait. No task waits for the taker orders, which are locked here, while it holds the
        // lock of a maker order.
        let order_arc = Arc::new(AsyncMutex::new(maker_order));
        let maker_order = order_arc.lock().await;
        ordermatch_ctx
            .maker_orders_ctx
            .lock()
            .add_order(&maker_order, order_arc.clone());
        // CRD ch.60 R60.4.6 item 4: the watch of the base coin starts unseeded, no balance is read here.
        start_maker_balance_watch(&ctx, ordermatch_ctx, &maker_order.base, None);

        if maker_order.save_in_history {
            save_conversion_in_history(&storage, uuid).await;
        }

        // notify other peers, unless the pair cannot trade (CRD ch.60 R60.6.5)
        if let Ok(Some((base, rel))) = find_pair(&ctx, &maker_order.base, &maker_order.rel).await {
            if ordermatch_ctx.order_is_untradable(&ctx, "Maker", &maker_order.uuid, &base, &rel) {
                continue;
            }
            // A coin whose swap evidence is not available now: the order starts paused (maintainer decision of
            // 2026-11-25/26 under CRD ch.51 R100). Judged by the paused coins without a probe, since the taker orders
            // stay locked here; the next check round judges the coins with one. Likewise for a pair that is
            // paused now, for either cause (maintainer decision of 2026-12-15): the next round judges the order.
            if converted_maker_order_starts_paused(ordermatch_ctx, &maker_order)
                || pair_is_paused(ordermatch_ctx, &order_pair(&maker_order))
            {
                continue;
            }
            note_coins(&ctx, ordermatch_ctx, [&base, &rel]);
            maker_order_created_p2p_notify(
                ctx.clone(),
                &maker_order,
                own_protocol_info(&ctx, &base),
                own_protocol_info(&ctx, &rel),
            );
        }
    }

    *my_taker_orders = my_actual_taker_orders;
}

/// The minimum trading volume that applies to a coin of a saved order, or `None` where none applies.
pub(crate) type CoinFloorScope<'a> = dyn Fn(&MmCoinEnum) -> Option<MmNumber> + Sync + 'a;

/// The scope of the saved-order floor: a shielded (ZHTLC) coin carries its own minimum trading volume, derived from
/// its one fixed fee, and the orders saved before that figure rose are brought up to it. No other coin is touched
/// (CRD ch.39 R39.5.2, ch.60).
pub(crate) fn shielded_coin_floor(coin: &MmCoinEnum) -> Option<MmNumber> {
    matches!(coin, MmCoinEnum::ZCoin(_)).then(|| coin.min_trading_vol())
}

/// What the minimum trading volume of the coins does to a saved maker order.
#[derive(Debug, PartialEq)]
pub(crate) enum SavedOrderFloor {
    /// The order is left as it is.
    Keep,
    /// The order's whole available volume is below a floor; the text says which.
    Cancel(String),
    /// The order's minimum volume is raised to the figure.
    Raise(MmNumber),
}

/// The decision for `order` under the floors of its base and rel coins (`None`: no floor applies to that coin).
/// The order is cancelled when its whole available volume is below the base floor, or its available volume times its
/// price is below the rel floor. Otherwise its minimum base volume is raised to the larger of the base floor and the
/// rel floor over the price, when it is lower.
pub(crate) fn saved_order_floor_decision(
    order: &MakerOrder,
    base_floor: Option<&MmNumber>,
    rel_floor: Option<&MmNumber>,
) -> SavedOrderFloor {
    let available = order.available_amount();
    if let Some(floor) = base_floor {
        if available < *floor {
            return SavedOrderFloor::Cancel(format!(
                "volume {} below the {} minimum trading volume of {}",
                available.to_decimal(),
                order.base,
                floor.to_decimal()
            ));
        }
    }
    if let Some(floor) = rel_floor {
        let rel_volume = &available * &order.price;
        if rel_volume < *floor {
            return SavedOrderFloor::Cancel(format!(
                "volume {} below the {} minimum trading volume of {}",
                rel_volume.to_decimal(),
                order.rel,
                floor.to_decimal()
            ));
        }
    }
    let mut threshold = MmNumber::from(0);
    if let Some(floor) = base_floor {
        threshold = floor.clone();
    }
    if let Some(floor) = rel_floor {
        let by_rel = floor / &order.price;
        if by_rel > threshold {
            threshold = by_rel;
        }
    }
    if order.min_base_vol < threshold {
        SavedOrderFloor::Raise(threshold)
    } else {
        SavedOrderFloor::Keep
    }
}

/// Applies the minimum trading volume of the coins to the saved maker orders restored at startup, once both coins
/// of an order are active (the restore itself runs before any coin is). See [`enforce_floor_on_saved_orders_with`].
pub(crate) async fn enforce_floor_on_saved_orders(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext) -> Vec<String> {
    enforce_floor_on_saved_orders_with(ctx, ordermatch_ctx, &shielded_coin_floor).await
}

/// [`enforce_floor_on_saved_orders`] with the scope of the floor given. An order whose whole available volume is below
/// a floor is cancelled through the normal removal (announcement, storage, history); otherwise a minimum volume below
/// the floor is raised to it, stored and announced. One INFO line is logged per cancelled or raised order, and
/// returned. An order with ongoing matches waits for a later pass; an order whose coins are not both active waits too.
pub(crate) async fn enforce_floor_on_saved_orders_with(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    floor_of: &CoinFloorScope<'_>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let pending: Vec<Uuid> = ordermatch_ctx.saved_floor_pending.lock().iter().copied().collect();
    for uuid in pending {
        let order_mutex = match ordermatch_ctx.maker_orders_ctx.lock().get_order(&uuid) {
            Some(order) => order,
            None => {
                ordermatch_ctx.saved_floor_pending.lock().remove(&uuid);
                continue;
            },
        };
        let (base_ticker, rel_ticker) = {
            let order = order_mutex.lock().await;
            (order.base.clone(), order.rel.clone())
        };
        let (base, rel) = match find_pair(ctx, &base_ticker, &rel_ticker).await {
            Ok(Some(pair)) => pair,
            _ => continue,
        };
        let (base_floor, rel_floor) = (floor_of(&base), floor_of(&rel));

        enum Done {
            Cancelled(Box<RemovedMakerOrder>),
            Raised(PublishedState),
        }
        let done = {
            let mut order = order_mutex.lock().await;
            if order.has_ongoing_matches() {
                continue;
            }
            ordermatch_ctx.saved_floor_pending.lock().remove(&uuid);
            match saved_order_floor_decision(&order, base_floor.as_ref(), rel_floor.as_ref()) {
                SavedOrderFloor::Keep => None,
                SavedOrderFloor::Cancel(reason) => {
                    // This checks that the order hasn't been removed by another process
                    RemovedMakerOrder::take_out(ordermatch_ctx, &order).map(|removed| {
                        let line = format!(
                            "Saved maker order {} ({}/{}) is cancelled: {}",
                            order.uuid, order.base, order.rel, reason
                        );
                        log::info!("{}", line);
                        lines.push(line);
                        maker_order_cancelled_p2p_notify(ctx.clone(), &order);
                        Done::Cancelled(Box::new(removed))
                    })
                },
                SavedOrderFloor::Raise(new_min) => {
                    let line = format!(
                        "Saved maker order {} ({}/{}): minimum volume raised from {} to {}, the minimum trading \
                         volume of its coins",
                        order.uuid,
                        order.base,
                        order.rel,
                        order.min_base_vol.to_decimal(),
                        new_min.to_decimal()
                    );
                    // The order changes only where its state is published: `None` means the order has been removed
                    // meanwhile, so there is nothing to store, announce or retry.
                    let mut raised = order.clone();
                    raised.min_base_vol = new_min.clone();
                    raised.updated_at = Some(now_ms());
                    match PublishedState::publish(ordermatch_ctx, &raised, true) {
                        Some(published) => {
                            *order = raised;
                            log::info!("{}", line);
                            lines.push(line);
                            if !ordermatch_ctx.order_is_untradable(ctx, "Maker", &order.uuid, &base, &rel) {
                                note_coins(ctx, ordermatch_ctx, [&base, &rel]);
                                let mut update_msg = new_protocol::MakerOrderUpdated::new(order.uuid);
                                update_msg.with_new_min_volume(new_min.into());
                                update_msg.with_new_max_volume(order.available_amount().into());
                                maker_order_updated_p2p_notify(ctx.clone(), &order, update_msg);
                            }
                            Some(Done::Raised(published))
                        },
                        None => None,
                    }
                },
            }
        };
        match done {
            Some(Done::Cancelled(removed)) => removed.delete(ctx, MakerOrderCancellationReason::Cancelled).await,
            Some(Done::Raised(published)) => published
                .complete(ctx)
                .await
                .error_log_with_msg("!write the raised minimum volume of a saved order"),
            None => {},
        }
    }
    lines
}

/// # Safety
///
/// The function locks the [`OrdermatchContext::maker_orders_ctx`] mutex.
pub(crate) async fn check_balance_for_maker_orders(ctx: MmArc, ordermatch_ctx: &OrdermatchContext) {
    let my_maker_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();

    for (_, order) in my_maker_orders {
        let cancelled = {
            let order = order.lock().await;
            if order.available_amount() >= order.min_base_vol || order.has_ongoing_matches() {
                continue;
            }
            // CRD ch.60 R60.6.5: an order whose pair cannot trade, by the startup's mark or by the check on its
            // active coins, is not cancelled for its volume.
            if ordermatch_ctx
                .order_is_untradable_by_tickers(&ctx, "Maker", &order.uuid, &order.base, &order.rel)
                .await
            {
                continue;
            }

            let reason = if order.matches.is_empty() {
                MakerOrderCancellationReason::InsufficientBalance
            } else {
                MakerOrderCancellationReason::Fulfilled
            };
            // This checks that the order hasn't been removed by another process
            let cancelled = RemovedMakerOrder::take_out(ordermatch_ctx, &order);
            if cancelled.is_some() {
                maker_order_cancelled_p2p_notify(ctx.clone(), &order);
            }
            cancelled.map(|cancelled| (cancelled, reason))
        };
        if let Some((cancelled, reason)) = cancelled {
            cancelled.delete(&ctx, reason).await;
        }
    }
}

/// Removes timed out unfinished matches to unlock the reserved amount.
///
/// # Safety
///
/// The function locks the [`OrdermatchContext::maker_orders_ctx`] mutex.
pub(crate) async fn handle_timed_out_maker_matches(ctx: MmArc, ordermatch_ctx: &OrdermatchContext) {
    let now = now_ms();
    let my_maker_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();

    for order in my_maker_orders.values() {
        // The state is published under the order's lock and stored after it is released (CRD ch.12 R7a, R7b).
        let published = {
            let mut order = order.lock().await;
            let old_len = order.matches.len();
            let mut dropped = Vec::new();
            order.matches.retain(|match_uuid, order_match| {
                let kept =
                    order_match.last_updated + ORDER_MATCH_TIMEOUT * 1000 > now || order_match.connected.is_some();
                if !kept {
                    dropped.push(*match_uuid);
                }
                kept
            });
            // A dropped match started no swap: the places its answer reserved in the chains of unconfirmed
            // transactions are released.
            for match_uuid in &dropped {
                release_swap_places(&ctx, match_uuid);
            }
            // CRD ch.35, status note of 2026-12-31 after T35.75, item 2: the volume the match gave back is read by the
            // next pass of the step for the missing own orders, whatever its window.
            if !dropped.is_empty() {
                ordermatch_ctx.missing_order_reads.lock().forget(&order.uuid);
            }
            if old_len != order.matches.len() {
                PublishedState::publish(ordermatch_ctx, &order, false)
            } else {
                None
            }
        };
        if let Some(published) = published {
            published
                .complete(&ctx)
                .await
                .error_log_with_msg("!update_active_maker_order");
        }
    }
}

pub(crate) async fn process_maker_reserved(ctx: MmArc, from_pubkey: H256Json, reserved_msg: MakerReserved) {
    log::debug!("Processing MakerReserved {:?}", reserved_msg);
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
    {
        let my_taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
        if !my_taker_orders.contains_key(&reserved_msg.taker_order_uuid) {
            return;
        }
        // An order that waits to become a maker order takes no reservation: the next pass would end a matched one as
        // timed out, and only the maker would start the swap.
        if ordermatch_ctx
            .taker_conversions
            .lock()
            .is_waiting(&reserved_msg.taker_order_uuid)
        {
            return;
        }
    }
    // CRD ch.60 R60.6.5: a taker order kept although its pair cannot trade is not matched.
    if ordermatch_ctx.is_kept_untradable(&reserved_msg.taker_order_uuid) {
        return;
    }

    let our_public_id = ctx.public_id().unwrap();
    if our_public_id.bytes == from_pubkey.0 {
        log::warn!("Skip maker reserved from our pubkey");
        return;
    }

    let uuid = reserved_msg.taker_order_uuid;
    {
        let mut pending_map = ordermatch_ctx.pending_maker_reserved.lock().await;
        let pending_for_order = pending_map
            .entry(reserved_msg.taker_order_uuid)
            .or_insert_with(Vec::new);
        pending_for_order.push(reserved_msg);
        if pending_for_order.len() > 1 {
            // messages will be sorted by price and processed in the first called handler
            return;
        }
    }

    Timer::sleep(3.).await;

    let mut my_taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
    // CRD ch.59, status note after R59.3.2: the pass takes the reservations collected for the order before any way out,
    // so none is left behind and the next reservation starts a new pass. The lock of the orders is taken first.
    let collected = ordermatch_ctx.pending_maker_reserved.lock().await.remove(&uuid);
    let my_order = match my_taker_orders.entry(uuid) {
        Entry::Vacant(_) => return,
        Entry::Occupied(entry) => entry.into_mut(),
    };
    // The conversion may have been tried, and have failed, while this reservation waited: no connect message is sent.
    if ordermatch_ctx.taker_conversions.lock().is_waiting(&uuid) {
        return;
    }

    // our base and rel coins should match maker's side tickers for a proper is_coin_protocol_supported check
    let (base_coin, rel_coin) = match find_pair(&ctx, my_order.maker_coin_ticker(), my_order.taker_coin_ticker()).await
    {
        Ok(Some(c)) => c,
        _ => return, // attempt to match with deactivated coin
    };
    // CRD ch.60 R60.6.5: the check of order creation, on the active coins: no connect message is sent for a pair
    // that cannot trade.
    if ordermatch_ctx.order_is_untradable(&ctx, "Taker", &uuid, &base_coin, &rel_coin) {
        return;
    }
    if let Some(mut reserved_messages) = collected {
        reserved_messages.sort_unstable_by_key(|r| r.price());

        let mut declined = 0usize;
        for reserved_msg in reserved_messages {
            // send "connect" message if reserved message targets our pubkey AND
            // reserved amounts match our order AND order is NOT reserved by someone else (empty matches)
            // AND both coins accept the maker's protocol information
            let accepted = if my_order.match_reserved(&reserved_msg) == MatchReservedResult::Matched
                && my_order.matches.is_empty()
            {
                match declining_coin_ticker(
                    &base_coin,
                    &rel_coin,
                    &reserved_msg.base_protocol_info,
                    &reserved_msg.rel_protocol_info,
                ) {
                    Some(ticker) => {
                        declined += 1;
                        log::debug!(
                            "Declined reservation of maker order {} for taker order {}: the acceptance check of {} declined it",
                            reserved_msg.maker_order_uuid,
                            reserved_msg.taker_order_uuid,
                            ticker
                        );
                        false
                    },
                    // The maintainer's decisions of 2026-12-28: when the request sent the tag `2`, a reservation with
                    // the tag `2` that does not declare the key `swap_v2_1` for both coins is declined, as an
                    // acceptance check declines.
                    None => match v2_reservation_lacking_key(
                        my_order.sent_swap_version(),
                        &base_coin,
                        &rel_coin,
                        &reserved_msg,
                    ) {
                        Some(ticker) => {
                            declined += 1;
                            log::debug!(
                                "Declined reservation of maker order {} for taker order {}: it carries the swap \
                                 version tag 2 and its protocol information of {} does not declare swap_v2_1",
                                id_for_log(&reserved_msg.maker_order_uuid),
                                id_for_log(&reserved_msg.taker_order_uuid),
                                ticker
                            );
                            false
                        },
                        None => true,
                    },
                }
            } else {
                false
            };
            if accepted {
                // CRD ch.05 R37: no connect message is sent for a pair whose swap key is not the key it pays from.
                if let Some(mismatch) = swap_key_mismatch(&ctx, &base_coin, &rel_coin) {
                    log::warn!("Taker order {} sends no connect: {}", uuid, mismatch);
                    continue;
                }
                let connect = TakerConnect {
                    sender_pubkey: H256Json::from(our_public_id.bytes),
                    dest_pub_key: reserved_msg.sender_pubkey,
                    taker_order_uuid: reserved_msg.taker_order_uuid,
                    maker_order_uuid: reserved_msg.maker_order_uuid,
                };
                let topic = my_order.orderbook_topic();
                broadcast_ordermatch_message(&ctx, vec![topic], connect.clone().into(), my_order.p2p_keypair());
                let taker_match = TakerMatch {
                    reserved: reserved_msg,
                    connect,
                    connected: None,
                    last_updated: now_ms(),
                };
                my_order
                    .matches
                    .insert(taker_match.reserved.maker_order_uuid, taker_match.clone());
                let _ = ctx.event_stream_manager.send_fn(&StreamerId::OrderStatus, || {
                    order_events::OrderStatusEvent::TakerMatch(taker_match)
                });
                MyOrdersStorage::new(ctx)
                    .update_active_taker_order(my_order)
                    .await
                    .error_log_with_msg("!update_active_taker_order");
                return;
            }
        }
        if let Some(summary) = declined_reservations_summary(&uuid, declined) {
            log::info!("{summary}");
        }
    }
}

/// Handles a `MakerConnected`. `from_pubkey` is its signer's key without the prefix, `counterparty` the same key in
/// full, which a version-two swap pins its inbox to (CRD ch.52 R5).
pub(crate) async fn process_maker_connected(
    ctx: MmArc,
    from_pubkey: H256Json,
    counterparty: secp256k1::PublicKey,
    connected: MakerConnected,
) {
    log::debug!("Processing MakerConnected {:?}", connected);
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
    let our_public_id = ctx.public_id().unwrap();
    if our_public_id.bytes == from_pubkey.0 {
        log::warn!("Skip maker connected from our pubkey");
        return;
    }

    let mut my_taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
    let my_order_entry = match my_taker_orders.entry(connected.taker_order_uuid) {
        Entry::Occupied(e) => e,
        Entry::Vacant(_) => return,
    };
    // CRD ch.60 R60.6.5: a taker order whose pair cannot trade, by the startup's mark or by the check on its active
    // coins, starts no swap, whatever match it holds.
    let (maker_coin_ticker, taker_coin_ticker) = {
        let my_order = my_order_entry.get();
        (
            my_order.maker_coin_ticker().to_owned(),
            my_order.taker_coin_ticker().to_owned(),
        )
    };
    if ordermatch_ctx
        .order_is_untradable_by_tickers(
            &ctx,
            "Taker",
            &connected.taker_order_uuid,
            &maker_coin_ticker,
            &taker_coin_ticker,
        )
        .await
    {
        return;
    }
    let order_match = match my_order_entry.get().matches.get(&connected.maker_order_uuid) {
        Some(o) => o,
        None => {
            log::warn!(
                "Our node doesn't have the match with uuid {}",
                id_for_log(&connected.maker_order_uuid)
            );
            return;
        },
    };

    if order_match.reserved.sender_pubkey != from_pubkey {
        log::error!("Connected message sender pubkey != reserved message sender pubkey");
        return;
    }
    // alice
    let _ = ctx.event_stream_manager.send_fn(&StreamerId::OrderStatus, || {
        order_events::OrderStatusEvent::TakerConnected(order_match.clone())
    });
    lp_connected_alice(
        ctx.clone(),
        my_order_entry.get().clone(),
        order_match.clone(),
        counterparty,
    );
    // remove the matched order immediately
    let order = my_order_entry.remove();
    delete_my_taker_order(ctx, order, TakerOrderCancellationReason::Fulfilled)
        .compat()
        .await
        .ok();
}

/// The WARN line of an own maker order cancelled because its pair fails the swap-key agreement rule (CRD ch.05 R39).
pub(crate) fn swap_key_cancel_line(uuid: &Uuid, mismatch: &SwapKeyMismatch) -> String {
    format!("Maker order {uuid} cancelled: {mismatch}")
}

/// The maker's sends of a swap of `base_amount`: its payment from the maker coin `base_coin` and, for a QRC20 coin, one
/// place on QTUM.
pub(crate) fn maker_swap_legs<'a>(
    base_coin: &'a MmCoinEnum,
    rel_coin: &'a MmCoinEnum,
    base_amount: &MmNumber,
) -> [SwapLeg<'a>; 2] {
    use crate::mm2::lp_swap::chain_places::is_qrc20;
    let places = maker_places(is_qrc20(base_coin), is_qrc20(rel_coin));
    [
        SwapLeg {
            coin: base_coin,
            places: places.maker_coin,
            amount: base_amount.to_decimal(),
        },
        SwapLeg {
            coin: rel_coin,
            places: places.taker_coin,
            amount: 0.into(),
        },
    ]
}

/// The room of the maker's sends of a swap answering the request `uuid`, from the maker coin `base_coin` (its
/// payment of `base_amount`) and, for a QRC20 coin, on QTUM; the places are reserved under the request's uuid, which
/// is the swap's uuid.
async fn maker_answer_room(
    ctx: &MmArc,
    uuid: &Uuid,
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
    base_amount: &MmNumber,
) -> Result<(), coins::ChainRoomRefusal> {
    check_swap_room(ctx, Some(*uuid), &maker_swap_legs(base_coin, rel_coin, base_amount)).await
}

pub(crate) async fn process_taker_request(ctx: MmArc, from_pubkey: H256Json, taker_request: TakerRequest) {
    let our_public_id: H256Json = ctx.public_id().unwrap().bytes.into();
    if our_public_id == from_pubkey {
        log::warn!("Skip the request originating from our pubkey");
        return;
    }
    log::debug!("Processing request {:?}", taker_request);

    if !taker_request.can_match_with_maker_pubkey(&our_public_id) {
        return;
    }

    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
    let mut my_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();
    let filtered = my_orders
        .iter_mut()
        .filter(|(uuid, _)| taker_request.can_match_with_uuid(uuid));

    for (uuid, order) in filtered {
        let mut order = order.lock().await;
        // The order may have been removed while this waited for its lock: it is not answered for, and no place is
        // reserved, which neither its deletion nor the match timeout would release any more.
        if !ordermatch_ctx.maker_orders_ctx.lock().contains_key(uuid) {
            continue;
        }
        if let OrderMatchResult::Matched((base_amount, rel_amount)) = order.match_with_request(&taker_request) {
            let (base_coin, rel_coin) = match find_pair(&ctx, &order.base, &order.rel).await {
                Ok(Some(c)) => c,
                _ => return, // attempt to match with deactivated coin
            };

            // An order kept after a failed read is not announced: a peer may still hold a copy of it from before, and
            // its request gets no answer. Another order of ours may match.
            if failed_read_keep::is_kept(&ordermatch_ctx, uuid) {
                log::debug!(
                    "Request {} does not match maker order {}: the order is not announced yet, its volume could not be \
                     read",
                    id_for_log(&taker_request.uuid),
                    id_for_log(uuid)
                );
                continue;
            }
            // An order that is hidden or waiting for the claim fee of its coins, or whose effective minimum volume is
            // above the amount, does not match: another order of ours may.
            note_coins(&ctx, &ordermatch_ctx, [&base_coin, &rel_coin]);
            if !admits_request(&ordermatch_ctx, &order, &base_amount) {
                log::debug!(
                    "Request {} does not match maker order {}: its amount or the order is below the least volume for \
                     the claim fee",
                    id_for_log(&taker_request.uuid),
                    id_for_log(uuid)
                );
                continue;
            }

            // CRD ch.60 R60.6.5: the check of order creation, on the active coins: an order of ours whose pair
            // cannot trade gets no reservation. It is kept, not cancelled.
            if ordermatch_ctx.order_is_untradable(&ctx, "Maker", uuid, &base_coin, &rel_coin) {
                return;
            }

            // CRD ch.05 R37, R39: an order of ours whose swap key is not the key it pays from gets no
            // reservation; it is cancelled as any cancellation is, and peers see the cancellation.
            if let Some(mismatch) = swap_key_mismatch(&ctx, &base_coin, &rel_coin) {
                let cancelled = RemovedMakerOrder::take_out(&ordermatch_ctx, &order);
                if cancelled.is_some() {
                    log::warn!("{}", swap_key_cancel_line(&order.uuid, &mismatch));
                    maker_order_cancelled_p2p_notify(ctx.clone(), &order);
                }
                drop(order);
                if let Some(cancelled) = cancelled {
                    cancelled.delete(&ctx, MakerOrderCancellationReason::Cancelled).await;
                }
                return;
            }

            let accepted = if order.matches.contains_key(&taker_request.uuid) {
                false
            } else {
                match declining_coin_ticker(
                    &base_coin,
                    &rel_coin,
                    taker_request.base_protocol_info_for_maker(),
                    taker_request.rel_protocol_info_for_maker(),
                ) {
                    Some(ticker) => {
                        log::debug!(
                            "Declined request {} for maker order {}: the acceptance check of {} declined it",
                            taker_request.uuid,
                            uuid,
                            ticker
                        );
                        false
                    },
                    // A coin whose swap-evidence reads cannot be agreed now starts no swap: the request is declined
                    // without an answer, as by a maker that did not answer (maintainer decision of 2026-11-25/26
                    // under CRD ch.51 R100).
                    None => match pair_not_ready(&base_coin, &rel_coin).await {
                        Some(not_ready) => {
                            log::debug!(
                                "Declined request {} for maker order {}: {}",
                                taker_request.uuid,
                                uuid,
                                not_ready
                            );
                            false
                        },
                        // A wallet whose chain of unconfirmed transactions has no room for the maker's sends starts
                        // no swap: the request is declined without an answer. The places are reserved in the step
                        // of the check (maintainer decisions of 2026-12-14 and 2026-12-15).
                        None => match maker_answer_room(&ctx, &taker_request.uuid, &base_coin, &rel_coin, &base_amount)
                            .await
                        {
                            Err(refusal) => {
                                log::debug!(
                                    "Declined request {} for maker order {}: {}",
                                    id_for_log(&taker_request.uuid),
                                    id_for_log(uuid),
                                    refusal
                                );
                                false
                            },
                            Ok(()) => true,
                        },
                    },
                }
            };
            if accepted {
                let reserved = reservation_for(
                    &ctx,
                    &order,
                    &taker_request,
                    (&base_coin, &rel_coin),
                    (base_amount.clone(), rel_amount.clone()),
                    our_public_id,
                );
                let topic = order.orderbook_topic();
                log::debug!("Request matched sending reserved {:?}", reserved);
                broadcast_ordermatch_message(&ctx, vec![topic], reserved.clone().into(), order.p2p_keypair());
                let maker_match = MakerMatch {
                    request: taker_request,
                    reserved,
                    connect: None,
                    connected: None,
                    last_updated: now_ms(),
                };
                order.matches.insert(maker_match.request.uuid, maker_match.clone());
                let _ = ctx.event_stream_manager.send_fn(&StreamerId::OrderStatus, || {
                    order_events::OrderStatusEvent::MakerMatch(maker_match)
                });
                store_negotiated_maker_order(&ctx, &ordermatch_ctx, &order).await;
            }
            return;
        }
    }
}

/// The reservation the maker sends for an accepted request, always with both protocol-information members, so that a
/// tag other than `1` sits where the receiver reads it (CRD ch.13 §13.7B items 1.3 and 2; plan `v2-swap-start-path`
/// section 3 item 7). It carries the order's tag when the request carried the tag `2` and declared the key
/// `swap_v2_1` for both coins, and this node declares the key for both of its own coins in the reservation (see
/// `own_protocol_info`); otherwise the tag `1` (the maintainer's decisions of 2026-12-28). So a saved order with the
/// tag `2` answers with `1` once this node no longer runs version two with its coins, for instance after a restart
/// with `use_trading_proto_v2` off, and its swap runs as the legacy swap. `coins` are the order's base and rel coins,
/// `amounts` the reserved base and rel amounts.
pub(crate) fn reservation_for(
    ctx: &MmArc,
    order: &MakerOrder,
    taker_request: &TakerRequest,
    coins: (&MmCoinEnum, &MmCoinEnum),
    amounts: (MmNumber, MmNumber),
    our_public_id: H256Json,
) -> MakerReserved {
    let (base_coin, rel_coin) = coins;
    let (base_amount, rel_amount) = amounts;
    let base_protocol_info = Some(own_protocol_info(ctx, base_coin));
    let rel_protocol_info = Some(own_protocol_info(ctx, rel_coin));
    let offers_v2 = taker_request.swap_version.version == TPU_SWAP_VERSION
        && declares_swap_v2(&taker_request.base_protocol_info, &taker_request.rel_protocol_info)
        && declares_swap_v2(&base_protocol_info, &rel_protocol_info);
    let swap_version = if offers_v2 {
        order.swap_version
    } else {
        SwapVersion::default()
    };
    MakerReserved {
        dest_pub_key: taker_request.sender_pubkey,
        sender_pubkey: our_public_id,
        base: order.base_orderbook_ticker().to_owned(),
        base_amount,
        rel_amount,
        rel: order.rel_orderbook_ticker().to_owned(),
        taker_order_uuid: taker_request.uuid,
        maker_order_uuid: order.uuid,
        conf_settings: order.conf_settings.or_else(|| {
            Some(OrderConfirmationsSettings {
                base_confs: base_coin.required_confirmations(),
                base_nota: base_coin.requires_notarization(),
                rel_confs: rel_coin.required_confirmations(),
                rel_nota: rel_coin.requires_notarization(),
            })
        }),
        base_protocol_info,
        rel_protocol_info,
        swap_version,
    }
}

/// Handles a `TakerConnect`. `sender_pubkey` is its signer's key without the prefix, `counterparty` the same key in
/// full, which a version-two swap pins its inbox to (CRD ch.52 R5).
pub(crate) async fn process_taker_connect(
    ctx: MmArc,
    sender_pubkey: H256Json,
    counterparty: secp256k1::PublicKey,
    connect_msg: TakerConnect,
) {
    log::debug!("Processing TakerConnect {:?}", connect_msg);
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
    let our_public_id = ctx.public_id().unwrap();
    if our_public_id.bytes == sender_pubkey.0 {
        log::warn!("Skip taker connect from our pubkey");
        return;
    }

    let order_mutex = {
        match ordermatch_ctx
            .maker_orders_ctx
            .lock()
            .get_order(&connect_msg.maker_order_uuid)
        {
            Some(o) => o,
            None => return,
        }
    };
    let mut my_order = order_mutex.lock().await;
    // The order may have been removed, or replaced by `setprice`, while this waited for its lock: it starts no swap.
    if !ordermatch_ctx.maker_orders_ctx.lock().contains_key(&my_order.uuid) {
        log::debug!(
            "Ignoring the connect of taker order {}: maker order {} has been removed",
            id_for_log(&connect_msg.taker_order_uuid),
            id_for_log(&my_order.uuid)
        );
        return;
    }
    // CRD ch.60 R60.6.5: a maker order whose pair cannot trade, by the startup's mark or by the check on its active
    // coins, starts no swap, whatever match it holds.
    if ordermatch_ctx
        .order_is_untradable_by_tickers(&ctx, "Maker", &my_order.uuid, &my_order.base, &my_order.rel)
        .await
    {
        return;
    }
    let order_match = match my_order.matches.get_mut(&connect_msg.taker_order_uuid) {
        Some(o) => o,
        None => {
            log::warn!(
                "Our node doesn't have the match with uuid {}",
                id_for_log(&connect_msg.taker_order_uuid)
            );
            return;
        },
    };
    if order_match.request.sender_pubkey != sender_pubkey {
        log::warn!("Connect message sender pubkey != request message sender pubkey");
        return;
    }

    if order_match.connected.is_none() && order_match.connect.is_none() {
        let connected = MakerConnected {
            sender_pubkey: our_public_id.bytes.into(),
            dest_pub_key: connect_msg.sender_pubkey,
            taker_order_uuid: connect_msg.taker_order_uuid,
            maker_order_uuid: connect_msg.maker_order_uuid,
            method: "connected".into(),
        };
        order_match.connect = Some(connect_msg);
        order_match.connected = Some(connected.clone());
        let order_match = order_match.clone();
        let _ = ctx.event_stream_manager.send_fn(&StreamerId::OrderStatus, || {
            order_events::OrderStatusEvent::MakerConnected(order_match.clone())
        });
        my_order.started_swaps.push(order_match.request.uuid);
        // CRD ch.35, status note of 2026-12-31 after T35.75, item 2: the next pass of the step for the missing own
        // orders judges the order whose match connected, whatever its window.
        ordermatch_ctx.missing_order_reads.lock().forget(&my_order.uuid);
        lp_connect_start_bob(ctx.clone(), order_match, my_order.clone(), counterparty);
        let topic = my_order.orderbook_topic();
        broadcast_ordermatch_message(&ctx, vec![topic], connected.into(), my_order.p2p_keypair());

        // If volume is less order will be cancelled a bit later
        if my_order.available_amount() >= my_order.min_base_vol {
            let mut updated_msg = new_protocol::MakerOrderUpdated::new(my_order.uuid);
            updated_msg.with_new_max_volume(my_order.available_amount().into());
            // No coin is noted here, with the order's lock held: the coins of an order that was announced are known
            // since then, and one the state does not know is noted by the next round (`claim_fee_minimum`).
            maker_order_updated_p2p_notify(ctx.clone(), &my_order, updated_msg);
        }
        store_negotiated_maker_order(&ctx, &ordermatch_ctx, &my_order).await;
    }
}

/// Stores the state of an order that a negotiation message has changed, with the order's lock still held by the
/// caller (CRD ch.12 R7a: the negotiation paths are outside the rule). The write passes through the order's
/// gate like every other, so it takes its place in the order of the order's changes (R7b).
async fn store_negotiated_maker_order(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) {
    if let Some(published) = PublishedState::publish(ordermatch_ctx, order, false) {
        published
            .complete(ctx)
            .await
            .error_log_with_msg("!update_active_maker_order");
    }
}

#[derive(Deserialize, Debug)]
pub struct AutoBuyInput {
    pub(crate) base: String,
    pub(crate) rel: String,
    pub(crate) price: MmNumber,
    pub(crate) volume: MmNumber,
    pub(crate) timeout: Option<u64>,
    /// Not used. Deprecated.
    #[allow(dead_code)]
    pub(crate) duration: Option<u32>,
    // TODO: remove this field on API refactoring, method should be separated from params
    pub(crate) method: String,
    #[allow(dead_code)]
    pub(crate) gui: Option<String>,
    #[serde(rename = "destpubkey")]
    #[serde(default)]
    #[allow(dead_code)]
    pub(crate) dest_pub_key: H256Json,
    #[serde(default)]
    pub(crate) match_by: MatchBy,
    #[serde(default)]
    pub(crate) order_type: OrderType,
    pub(crate) base_confs: Option<u64>,
    pub(crate) base_nota: Option<bool>,
    pub(crate) rel_confs: Option<u64>,
    pub(crate) rel_nota: Option<bool>,
    pub(crate) min_volume: Option<MmNumber>,
    #[serde(default = "get_true")]
    pub(crate) save_in_history: bool,
}

/// The request of the typed cores of `buy` and `sell`: the members of [`AutoBuyInput`] that the order uses, without
/// `method` (the core names the action) and without the members the order never reads (`duration`, `gui`,
/// `destpubkey`). The legacy members keep their names, types and defaults; the versioned surface ignores a member this
/// type does not have.
#[derive(Debug, Deserialize)]
pub struct TakerOrderReq {
    pub(crate) base: String,
    pub(crate) rel: String,
    pub(crate) price: MmNumber,
    pub(crate) volume: MmNumber,
    pub(crate) timeout: Option<u64>,
    #[serde(default)]
    pub(crate) match_by: MatchBy,
    #[serde(default)]
    pub(crate) order_type: OrderType,
    pub(crate) base_confs: Option<u64>,
    pub(crate) base_nota: Option<bool>,
    pub(crate) rel_confs: Option<u64>,
    pub(crate) rel_nota: Option<bool>,
    pub(crate) min_volume: Option<MmNumber>,
    #[serde(default = "get_true")]
    pub(crate) save_in_history: bool,
}

impl From<AutoBuyInput> for TakerOrderReq {
    fn from(input: AutoBuyInput) -> TakerOrderReq {
        TakerOrderReq {
            base: input.base,
            rel: input.rel,
            price: input.price,
            volume: input.volume,
            timeout: input.timeout,
            match_by: input.match_by,
            order_type: input.order_type,
            base_confs: input.base_confs,
            base_nota: input.base_nota,
            rel_confs: input.rel_confs,
            rel_nota: input.rel_nota,
            min_volume: input.min_volume,
            save_in_history: input.save_in_history,
        }
    }
}

#[derive(Deserialize)]
pub struct StartSwapRequest {
    base: String,
    rel: String,
    base_coin_amount: MmNumber,
    rel_coin_amount: MmNumber,
    method: StartSwapMethod,
    #[serde(default)]
    dest_pubkey: Option<H256Json>,
    #[serde(default)]
    dest_pub_key: Option<H256Json>,
    #[serde(default)]
    match_by: MatchBy,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StartSwapMethod {
    SetPrice {},
    Buy {},
    Sell {},
}

#[derive(Serialize)]
pub struct StartSwapResponse {
    uuid: Uuid,
    status: &'static str,
    swap_type: &'static str,
}

#[derive(Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum StartSwapError {
    #[display(fmt = "Invalid start_swap request: {}", _0)]
    InvalidRequest(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

impl HttpStatusCode for StartSwapError {
    fn status_code(&self) -> StatusCode {
        match self {
            StartSwapError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            StartSwapError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

fn start_swap_price(base_amount: &MmNumber, rel_amount: &MmNumber) -> MmResult<MmNumber, StartSwapError> {
    if base_amount.is_zero() {
        return MmError::err(StartSwapError::InvalidRequest(
            "base_coin_amount must be greater than zero".to_owned(),
        ));
    }
    Ok(rel_amount / base_amount)
}

fn start_swap_dest_pubkey(req: &StartSwapRequest) -> H256Json {
    req.dest_pubkey.or(req.dest_pub_key).unwrap_or_default()
}

#[cfg(test)]
mod start_swap_tests {
    use super::*;

    #[test]
    fn test_start_swap_accepts_flutter_sell_payload() {
        let req: StartSwapRequest = json::from_value(json!({
            "base": "RIN",
            "rel": "KMD",
            "base_coin_amount": "0.001",
            "rel_coin_amount": "0.00454545",
            "method": {
                "sell": {}
            }
        }))
        .unwrap();

        assert!(matches!(req.method, StartSwapMethod::Sell {}));
        let price = match start_swap_price(&req.base_coin_amount, &req.rel_coin_amount) {
            Ok(price) => price,
            Err(e) => panic!("{}", e),
        };
        assert_eq!(price, MmNumber::from("4.54545"));
    }

    #[test]
    fn test_start_swap_rejects_zero_base_amount() {
        let err = start_swap_price(&MmNumber::from("0"), &MmNumber::from("0.00454545")).unwrap_err();
        assert!(matches!(err.into_inner(), StartSwapError::InvalidRequest(_)));
    }
}

pub async fn start_swap_rpc(ctx: MmArc, req: StartSwapRequest) -> MmResult<StartSwapResponse, StartSwapError> {
    let price = start_swap_price(&req.base_coin_amount, &req.rel_coin_amount)?;
    match req.method {
        StartSwapMethod::SetPrice {} => {
            let maker_order = create_maker_order(&ctx, SetPriceReq {
                base: req.base,
                rel: req.rel,
                price,
                max: false,
                volume: req.base_coin_amount,
                min_volume: None,
                cancel_previous: true,
                base_confs: None,
                base_nota: None,
                rel_confs: None,
                rel_nota: None,
                save_in_history: true,
                timeout_in_minutes: None,
            })
            .await
            .map_to_mm(StartSwapError::Internal)?;
            Ok(StartSwapResponse {
                uuid: maker_order.uuid,
                status: "Created",
                swap_type: "Maker",
            })
        },
        StartSwapMethod::Buy {} | StartSwapMethod::Sell {} => {
            let method = match req.method {
                StartSwapMethod::Buy {} => "buy",
                StartSwapMethod::Sell {} => "sell",
                StartSwapMethod::SetPrice {} => unreachable!(),
            };
            let response = match method {
                "buy" => {
                    buy(
                        ctx,
                        json!({
                            "base": req.base,
                            "rel": req.rel,
                            "price": price,
                            "volume": req.base_coin_amount,
                            "method": method,
                            "destpubkey": start_swap_dest_pubkey(&req),
                            "match_by": req.match_by,
                        }),
                    )
                    .await
                },
                "sell" => {
                    sell(
                        ctx,
                        json!({
                            "base": req.base,
                            "rel": req.rel,
                            "price": price,
                            "volume": req.base_coin_amount,
                            "method": method,
                            "destpubkey": start_swap_dest_pubkey(&req),
                            "match_by": req.match_by,
                        }),
                    )
                    .await
                },
                _ => unreachable!(),
            }
            .map_to_mm(StartSwapError::Internal)?;
            let body: Json =
                json::from_slice(response.body()).map_to_mm(|e| StartSwapError::Internal(e.to_string()))?;
            let uuid = json::from_value(body["result"]["uuid"].clone())
                .map_to_mm(|e| StartSwapError::Internal(e.to_string()))?;
            Ok(StartSwapResponse {
                uuid,
                status: "Created",
                swap_type: "Taker",
            })
        },
    }
}

/// The answer of `buy` and `sell`: the taker order that was placed, as the RPC renders its request. The legacy surface
/// answers it as `{"result": <order>}` ([`buy`], [`sell`]).
pub struct TakerOrderResponse(pub(crate) TakerOrder);

impl serde::Serialize for TakerOrderResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let order = &self.0;
        serde::Serialize::serialize(
            &LpautobuyResult {
                request: (&order.request).into(),
                order_type: &order.order_type,
                min_volume: order.min_volume.clone().into(),
                base_orderbook_ticker: &order.base_orderbook_ticker,
                rel_orderbook_ticker: &order.rel_orderbook_ticker,
            },
            serializer,
        )
    }
}

/// The typed core of `buy`: places a taker order that buys the base coin for the rel coin. The legacy surface renders
/// its answer as `{"result": <order>}` ([`buy`]).
///
/// # Errors
///
/// A [`TakerOrderError`]: the first check the request fails, or a node or storage failure.
pub async fn buy_core(ctx: MmArc, req: TakerOrderReq) -> Result<TakerOrderResponse, MmError<TakerOrderError>> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(&ctx, taker_order_impl(&ctx, req, TakerAction::Buy)),
    )
    .await
}

/// The typed core of `sell`: places a taker order that sells the base coin for the rel coin. The legacy surface
/// renders its answer as `{"result": <order>}` ([`sell`]).
///
/// # Errors
///
/// A [`TakerOrderError`]: the first check the request fails, or a node or storage failure.
pub async fn sell_core(ctx: MmArc, req: TakerOrderReq) -> Result<TakerOrderResponse, MmError<TakerOrderError>> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(&ctx, taker_order_impl(&ctx, req, TakerAction::Sell)),
    )
    .await
}

/// The legacy `buy`: decodes the inline body, calls [`buy_core`] and answers `{"result": <order>}`.
pub async fn buy(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let input: AutoBuyInput = try_s!(json::from_value(req));
    legacy_result(buy_core(ctx, input.into()).await)
}

/// The legacy `sell`: decodes the inline body, calls [`sell_core`] and answers `{"result": <order>}`.
pub async fn sell(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let input: AutoBuyInput = try_s!(json::from_value(req));
    legacy_result(sell_core(ctx, input.into()).await)
}

/// Looks the coin `ticker` up; `not_found` builds the refusal for a coin that is not activated.
async fn find_taker_order_coin(
    ctx: &MmArc,
    ticker: &str,
    not_found: fn(String) -> TakerOrderError,
) -> Result<MmCoinEnum, MmError<TakerOrderError>> {
    match lp_coinfind(ctx, ticker)
        .await
        .map_to_mm(TakerOrderError::InternalError)?
    {
        Some(coin) => Ok(coin),
        None => MmError::err(not_found(ticker.to_owned())),
    }
}

/// The checks of `buy` and `sell` that precede the order, then [`place_taker_order`]. `buy` looks the rel coin up
/// before the base coin and `sell` the base coin before the rel coin, so a request that names two unknown coins is
/// refused for the coin each method has always named first.
async fn taker_order_impl(
    ctx: &MmArc,
    req: TakerOrderReq,
    action: TakerAction,
) -> Result<TakerOrderResponse, MmError<TakerOrderError>> {
    if req.base == req.rel {
        return MmError::err(TakerOrderError::BaseEqualRel);
    }
    let (base_coin, rel_coin) = match action {
        TakerAction::Buy => {
            let rel_coin = find_taker_order_coin(ctx, &req.rel, |coin| TakerOrderError::NoSuchRelCoin { coin }).await?;
            let base_coin =
                find_taker_order_coin(ctx, &req.base, |coin| TakerOrderError::NoSuchBaseCoin { coin }).await?;
            (base_coin, rel_coin)
        },
        TakerAction::Sell => {
            let base_coin =
                find_taker_order_coin(ctx, &req.base, |coin| TakerOrderError::NoSuchBaseCoin { coin }).await?;
            let rel_coin = find_taker_order_coin(ctx, &req.rel, |coin| TakerOrderError::NoSuchRelCoin { coin }).await?;
            (base_coin, rel_coin)
        },
    };
    if let Some(coin) = untradable_coin_ticker(&base_coin, &rel_coin) {
        return MmError::err(TakerOrderError::TradingNotSupported { coin });
    }
    // CRD ch.05 R37: a pair whose swap key is not the key it pays from is refused before any balance check.
    if let Some(mismatch) = swap_key_mismatch(ctx, &base_coin, &rel_coin) {
        return MmError::err(TakerOrderError::from(mismatch));
    }
    // CRD ch.38 R38.6.4o item 12: no new order while a coin's Electrum servers disagree about the chain, before any
    // balance check.
    if let Some(error) = chain_disagreement(&base_coin, &rel_coin) {
        return MmError::err(TakerOrderError::ChainDisagreement(error));
    }
    // CRD ch.45 R45.6C.8: no new order while the computer's clock is off by more than the limit, before any
    // balance check.
    if let Some(error) = crate::mm2::lp_clock_check::clock_refusal(ctx) {
        return MmError::err(TakerOrderError::ClockOutOfRange(error));
    }
    if base_coin.wallet_only(ctx) {
        return MmError::err(TakerOrderError::BaseCoinIsWalletOnly { coin: req.base });
    }
    if rel_coin.wallet_only(ctx) {
        return MmError::err(TakerOrderError::RelCoinIsWalletOnly { coin: req.rel });
    }
    // CRD ch.51 R100 item 4: no new order with a coin that has too few nodes for swap evidence. A coin that cannot
    // trade at all is refused above, so it is never told to add a node.
    if let Some(error) = swap_evidence_admission(&base_coin, &rel_coin) {
        return MmError::err(TakerOrderError::SwapEvidenceInsufficient(error));
    }
    // The coin that pays is the rel coin for `buy` (the amount is the volume times the price) and the base coin for
    // `sell` (the amount is the volume).
    let (my_coin, other_coin, my_amount) = match action {
        TakerAction::Buy => (&rel_coin, &base_coin, &req.volume * &req.price),
        TakerAction::Sell => (&base_coin, &rel_coin, req.volume.clone()),
    };
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 4 (decision D9): the check of `buy` and `sell` reads
    // fresh.
    check_balance_for_taker_swap(
        ctx,
        my_coin,
        other_coin,
        my_amount,
        None,
        None,
        FeeApproxStage::OrderIssue,
        ReadMode::Fresh,
    )
    .await
    .mm_err(TakerOrderError::from)?;
    place_taker_order(ctx, &base_coin, &rel_coin, req, action).await
}

/// The room of the taker's sends of a swap of the order `req`, without a reservation: the fee and the payment from
/// the coin that pays (the rel coin for `buy`, the base coin for `sell`), and a QTUM place for a QRC20 coin. The
/// order is judged as a swap with a fee, which a swap without one never exceeds.
async fn taker_order_room(
    ctx: &MmArc,
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
    req: &TakerOrderReq,
    action: &TakerAction,
) -> Result<(), coins::ChainRoomRefusal> {
    use crate::mm2::lp_swap::chain_places::is_qrc20;
    let (my_coin, other_coin, my_amount) = match action {
        TakerAction::Buy => (rel_coin, base_coin, &req.volume * &req.price),
        TakerAction::Sell => (base_coin, rel_coin, req.volume.clone()),
    };
    let places = taker_places(true, is_qrc20(other_coin), is_qrc20(my_coin));
    let legs = [
        SwapLeg {
            coin: my_coin,
            places: places.taker_coin,
            amount: my_amount.to_decimal(),
        },
        SwapLeg {
            coin: other_coin,
            places: places.maker_coin,
            amount: 0.into(),
        },
    ];
    check_swap_room(ctx, None, &legs).await
}

/// The lowest price a taker order accepts, 0.00000001.
fn min_taker_order_price() -> MmNumber { MmNumber::from(BigRational::new(1.into(), 100_000_000.into())) }

/// Builds the taker order, saves it, subscribes to its orderbook topic, broadcasts the request and keeps the order
/// among the node's taker orders: the typed form of [`lp_auto_buy`].
#[allow(clippy::needless_borrow)]
async fn place_taker_order(
    ctx: &MmArc,
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
    req: TakerOrderReq,
    action: TakerAction,
) -> Result<TakerOrderResponse, MmError<TakerOrderError>> {
    let min_price = min_taker_order_price();
    if req.price < min_price {
        return MmError::err(TakerOrderError::PriceTooLow {
            price: req.price.to_decimal(),
            threshold: min_price.to_decimal(),
        });
    }
    // CRD ch.38 R38.6.4o item 12: no new order while a coin's Electrum servers disagree about the chain.
    if let Some(error) = chain_disagreement(base_coin, rel_coin) {
        return MmError::err(TakerOrderError::ChainDisagreement(error));
    }
    // CRD ch.51 R100 item 4.
    if let Some(error) = swap_evidence_admission(base_coin, rel_coin) {
        return MmError::err(TakerOrderError::SwapEvidenceInsufficient(error));
    }
    // A coin whose swap-evidence reads cannot be agreed now starts no swap: the request is not sent (maintainer
    // decision of 2026-11-25/26 under CRD ch.51 R100).
    if let Some(not_ready) = pair_not_ready(base_coin, rel_coin).await {
        return MmError::err(TakerOrderError::SwapEvidenceNotReady(taker_refusal_text(&not_ready)));
    }
    // A wallet whose chain of unconfirmed transactions has no room for the taker's sends starts no swap: the request
    // is not sent. Nothing is reserved here; the swap reserves its places right before its fee (maintainer
    // decisions of 2026-12-14 and 2026-12-15).
    if let Err(refusal) = taker_order_room(ctx, base_coin, rel_coin, &req, &action).await {
        return MmError::err(TakerOrderError::UnconfirmedChainFull(refusal.to_string()));
    }
    // CRD ch.45 R45.6C.8: no new order while the computer's clock is off by more than the limit, before any
    // balance check.
    if let Some(error) = crate::mm2::lp_clock_check::clock_refusal(ctx) {
        return MmError::err(TakerOrderError::ClockOutOfRange(error));
    }
    // CRD ch.59 R59.4C.6: orders named in `match_by` that the own book holds and that all lack a capability this
    // node requires cannot be matched, so the request is refused before a taker order exists.
    if let MatchBy::Orders(named) = &req.match_by {
        let refusal =
            capability_presentation::named_orders_refusal(ctx, &action, base_coin.ticker(), rel_coin.ticker(), named)
                .await;
        if let Some(refusal) = refusal {
            return MmError::err(TakerOrderError::from(refusal));
        }
    }
    // Plan `swap-minimum-for-claim-fee`, part 1: a taker request is matched for its whole volume, so the whole volume
    // is compared with the least one for the claim fee of the coins (the maintainer's decisions of 2026-12-21).
    let claim_fee_limit = order_claim_fee_limit(ctx, base_coin, rel_coin, &req.price)
        .await
        .map_to_mm(TakerOrderError::from)?;
    let min_volume_checked = match &claim_fee_limit {
        Some(limit) => {
            limit.check_volume(&req.volume).map_to_mm(TakerOrderError::from)?;
            Some(req.volume.clone())
        },
        None => req.min_volume.clone(),
    };
    // CRD ch.60 R60.6.7 item 3: the smallest trade the order can produce must be spendable on both legs. Where a limit
    // applies, that is the whole volume.
    check_pre_trade_spend_safety(ctx, base_coin, rel_coin, min_volume_checked, &req.price)
        .await
        .map_to_mm(TakerOrderError::from)?;
    let ordermatch_ctx = OrdermatchContext::from_ctx(ctx).map_to_mm(TakerOrderError::InternalError)?;
    let mut my_taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
    let our_public_id = ctx.public_id().map_to_mm(TakerOrderError::InternalError)?;
    let rel_volume = &req.volume * &req.price;
    let conf_settings = OrderConfirmationsSettings {
        base_confs: req.base_confs.unwrap_or_else(|| base_coin.required_confirmations()),
        base_nota: req.base_nota.unwrap_or_else(|| base_coin.requires_notarization()),
        rel_confs: req.rel_confs.unwrap_or_else(|| rel_coin.required_confirmations()),
        rel_nota: req.rel_nota.unwrap_or_else(|| rel_coin.requires_notarization()),
    };
    let mut order_builder = TakerOrderBuilder::new(base_coin, rel_coin)
        .with_base_amount(req.volume)
        .with_rel_amount(rel_volume)
        .with_action(action)
        .with_match_by(req.match_by)
        .with_min_volume(req.min_volume)
        .with_order_type(req.order_type)
        .with_conf_settings(conf_settings)
        .with_sender_pubkey(H256Json::from(our_public_id.bytes))
        .with_save_in_history(req.save_in_history)
        .with_base_orderbook_ticker(ordermatch_ctx.orderbook_ticker(base_coin.ticker()))
        .with_rel_orderbook_ticker(ordermatch_ctx.orderbook_ticker(rel_coin.ticker()))
        // CRD ch.13 §13.7B item 1; plan `v2-swap-start-path` section 3 item 1.
        .with_swap_version(new_order_swap_version(ctx, base_coin, rel_coin));
    if let Some(timeout) = req.timeout {
        order_builder = order_builder.with_timeout(timeout);
    }
    let mut order = order_builder.build().map_to_mm(|e| {
        TakerOrderError::from_taker_order_build_error(
            e,
            base_coin.ticker(),
            rel_coin.ticker(),
            base_coin.decimals(),
            rel_coin.decimals(),
        )
    })?;
    order.request.base_protocol_info = Some(own_protocol_info(ctx, base_coin));
    order.request.rel_protocol_info = Some(own_protocol_info(ctx, rel_coin));
    order.request_offers_swap_v2 = request_offers_v2(ctx, &order);

    // The save comes first (CRD ch.32 R-GH8a): a failed save returns its error with nothing subscribed and no
    // request sent.
    save_my_new_taker_order(ctx.clone(), &order)
        .await
        .mm_err(|e| TakerOrderError::DbError(e.to_string()))?;

    let request_orderbook = false;
    subscribe_to_orderbook_topic(
        ctx,
        order.base_orderbook_ticker(),
        order.rel_orderbook_ticker(),
        request_orderbook,
    )
    .await
    .map_to_mm(TakerOrderError::InternalError)?;
    broadcast_ordermatch_message(
        ctx,
        vec![order.orderbook_topic()],
        order.clone().into(),
        order.p2p_keypair(),
    );

    let response = TakerOrderResponse(order.clone());
    my_taker_orders.insert(order.request.uuid, order);
    Ok(response)
}

/// Whether a new taker request offers version two, that is goes out with the order's tag `2` rather than `1` (the
/// maintainer's decision of 2026-12-28). The request is one broadcast that any maker holding a matching order may
/// answer, so it offers version two only when the order's tag is `2` and every order of another node in this node's
/// book that the request can match by its coins and its `match_by` declares the key `swap_v2_1` for both coins, and
/// there is at least one. An order named in `match_by` that the book does not hold counts as one without the key.
pub(crate) fn request_offers_v2(ctx: &MmArc, order: &TakerOrder) -> bool {
    let request = &order.request;
    if request.swap_version.version != TPU_SWAP_VERSION {
        return false;
    }
    let (Ok(ordermatch_ctx), Ok(my_pub)) = (OrdermatchContext::from_ctx(ctx), mm2_internal_pubkey_hex(ctx)) else {
        return false;
    };
    let (base, rel) = match request.action {
        TakerAction::Buy => (order.base_orderbook_ticker(), order.rel_orderbook_ticker()),
        TakerAction::Sell => (order.rel_orderbook_ticker(), order.base_orderbook_ticker()),
    };
    let orderbook = ordermatch_ctx.orderbook.lock();
    let answerable = |order: &&OrderbookItem| {
        order.base == base && order.rel == rel && !is_my_order(&order.pubkey, &my_pub, &orderbook.my_p2p_pubkeys)
    };
    let declares = |order: &OrderbookItem| {
        declares_swap_v2(
            &Some(order.base_protocol_info.clone()),
            &Some(order.rel_protocol_info.clone()),
        )
    };
    match &request.match_by {
        MatchBy::Orders(named) => {
            let mut candidates = 0;
            for uuid in named {
                match orderbook.order_set.get(uuid) {
                    None => return false,
                    Some(order) if answerable(&order) => {
                        if !declares(order) {
                            return false;
                        }
                        candidates += 1;
                    },
                    Some(_) => (),
                }
            }
            candidates > 0
        },
        match_by => {
            let named_pubkey = |order: &OrderbookItem| match match_by {
                MatchBy::Pubkeys(pubkeys) => pubkeys
                    .iter()
                    .any(|pubkey| order.pubkey.get(2..) == Some(hex::encode(pubkey.0).as_str())),
                _ => true,
            };
            let mut candidates = orderbook
                .unordered
                .get(&(base.to_owned(), rel.to_owned()))
                .into_iter()
                .flatten()
                .filter_map(|uuid| orderbook.order_set.get(uuid))
                .filter(answerable)
                .filter(|order| named_pubkey(order))
                .peekable();
            candidates.peek().is_some() && candidates.all(declares)
        },
    }
}

/// Created when maker order is matched with taker request
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct MakerMatch {
    pub(crate) request: TakerRequest,
    pub(crate) reserved: MakerReserved,
    pub(crate) connect: Option<TakerConnect>,
    pub(crate) connected: Option<MakerConnected>,
    pub(crate) last_updated: u64,
}

/// Created upon taker request broadcast
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct TakerMatch {
    pub(crate) reserved: MakerReserved,
    pub(crate) connect: TakerConnect,
    pub(crate) connected: Option<MakerConnected>,
    pub(crate) last_updated: u64,
}

impl<'a> From<&'a TakerRequest> for TakerRequestForRpc<'a> {
    fn from(request: &'a TakerRequest) -> TakerRequestForRpc<'a> {
        TakerRequestForRpc {
            base: &request.base,
            rel: &request.rel,
            base_amount: request.base_amount.to_decimal(),
            base_amount_rat: request.base_amount.to_ratio(),
            rel_amount: request.rel_amount.to_decimal(),
            rel_amount_rat: request.rel_amount.to_ratio(),
            action: &request.action,
            uuid: &request.uuid,
            method: "request".to_string(),
            sender_pubkey: &request.sender_pubkey,
            dest_pub_key: &request.dest_pub_key,
            match_by: &request.match_by,
            conf_settings: &request.conf_settings,
        }
    }
}

construct_detailed!(DetailedMinVolume, min_volume);

#[derive(Serialize)]
pub(crate) struct LpautobuyResult<'a> {
    #[serde(flatten)]
    pub(crate) request: TakerRequestForRpc<'a>,
    pub(crate) order_type: &'a OrderType,
    #[serde(flatten)]
    pub(crate) min_volume: DetailedMinVolume,
    pub(crate) base_orderbook_ticker: &'a Option<String>,
    pub(crate) rel_orderbook_ticker: &'a Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TakerRequestForRpc<'a> {
    pub(crate) base: &'a str,
    pub(crate) rel: &'a str,
    pub(crate) base_amount: BigDecimal,
    pub(crate) base_amount_rat: BigRational,
    pub(crate) rel_amount: BigDecimal,
    pub(crate) rel_amount_rat: BigRational,
    pub(crate) action: &'a TakerAction,
    pub(crate) uuid: &'a Uuid,
    pub(crate) method: String,
    pub(crate) sender_pubkey: &'a H256Json,
    pub(crate) dest_pub_key: &'a H256Json,
    pub(crate) match_by: &'a MatchBy,
    pub(crate) conf_settings: &'a Option<OrderConfirmationsSettings>,
}

/// Places a taker order for the legacy callers and answers its `{"result": <order>}` body as text, failing with the
/// legacy text of the failure. The action is the one the `method` of the input names. Callers that need the class of
/// a failure use [`buy_core`] and [`sell_core`].
pub async fn lp_auto_buy(
    ctx: &MmArc,
    base_coin: &MmCoinEnum,
    rel_coin: &MmCoinEnum,
    input: AutoBuyInput,
) -> Result<String, String> {
    let action = match Some(input.method.as_ref()) {
        Some("buy") => TakerAction::Buy,
        Some("sell") => TakerAction::Sell,
        _ => return ERR!("Auto buy must be called only from buy/sell RPC methods"),
    };
    let response = place_taker_order(ctx, base_coin, rel_coin, input.into(), action)
        .await
        .map_err(|e| legacy_error(e))?;
    Ok(json!({ "result": response }).to_string())
}

#[derive(Deserialize)]
pub struct SetPriceReq {
    pub(crate) base: String,
    pub(crate) rel: String,
    pub(crate) price: MmNumber,
    #[serde(default)]
    pub(crate) max: bool,
    #[serde(default)]
    pub(crate) volume: MmNumber,
    pub(crate) min_volume: Option<MmNumber>,
    #[serde(default = "get_true")]
    pub(crate) cancel_previous: bool,
    pub(crate) base_confs: Option<u64>,
    pub(crate) base_nota: Option<bool>,
    pub(crate) rel_confs: Option<u64>,
    pub(crate) rel_nota: Option<bool>,
    #[serde(default = "get_true")]
    pub(crate) save_in_history: bool,
    /// Optional per-order timeout in minutes.  When set the order will be
    /// automatically cancelled once the TTL elapses.
    pub(crate) timeout_in_minutes: Option<u16>,
}

#[derive(Deserialize)]
pub struct MakerOrderUpdateReq {
    pub(crate) uuid: Uuid,
    pub(crate) new_price: Option<MmNumber>,
    pub(crate) max: Option<bool>,
    pub(crate) volume_delta: Option<MmNumber>,
    pub(crate) min_volume: Option<MmNumber>,
    pub(crate) base_confs: Option<u64>,
    pub(crate) base_nota: Option<bool>,
    pub(crate) rel_confs: Option<u64>,
    pub(crate) rel_nota: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct MakerReservedForRpc<'a> {
    pub(crate) base: &'a str,
    pub(crate) rel: &'a str,
    pub(crate) base_amount: BigDecimal,
    pub(crate) base_amount_rat: BigRational,
    pub(crate) rel_amount: BigDecimal,
    pub(crate) rel_amount_rat: BigRational,
    pub(crate) taker_order_uuid: &'a Uuid,
    pub(crate) maker_order_uuid: &'a Uuid,
    pub(crate) sender_pubkey: &'a H256Json,
    pub(crate) dest_pub_key: &'a H256Json,
    pub(crate) conf_settings: &'a Option<OrderConfirmationsSettings>,
    pub(crate) method: String,
}

#[derive(Debug, Serialize)]
pub struct TakerConnectForRpc<'a> {
    pub(crate) taker_order_uuid: &'a Uuid,
    pub(crate) maker_order_uuid: &'a Uuid,
    pub(crate) method: String,
    pub(crate) sender_pubkey: &'a H256Json,
    pub(crate) dest_pub_key: &'a H256Json,
}

impl<'a> From<&'a TakerConnect> for TakerConnectForRpc<'a> {
    fn from(connect: &'a TakerConnect) -> TakerConnectForRpc<'a> {
        TakerConnectForRpc {
            taker_order_uuid: &connect.taker_order_uuid,
            maker_order_uuid: &connect.maker_order_uuid,
            method: "connect".to_string(),
            sender_pubkey: &connect.sender_pubkey,
            dest_pub_key: &connect.dest_pub_key,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MakerConnectedForRpc<'a> {
    pub(crate) taker_order_uuid: &'a Uuid,
    pub(crate) maker_order_uuid: &'a Uuid,
    pub(crate) method: String,
    pub(crate) sender_pubkey: &'a H256Json,
    pub(crate) dest_pub_key: &'a H256Json,
}

impl<'a> From<&'a MakerConnected> for MakerConnectedForRpc<'a> {
    fn from(connected: &'a MakerConnected) -> MakerConnectedForRpc<'a> {
        MakerConnectedForRpc {
            taker_order_uuid: &connected.taker_order_uuid,
            maker_order_uuid: &connected.maker_order_uuid,
            method: "connected".to_string(),
            sender_pubkey: &connected.sender_pubkey,
            dest_pub_key: &connected.dest_pub_key,
        }
    }
}

impl<'a> From<&'a MakerReserved> for MakerReservedForRpc<'a> {
    fn from(reserved: &MakerReserved) -> MakerReservedForRpc<'_> {
        MakerReservedForRpc {
            base: &reserved.base,
            rel: &reserved.rel,
            base_amount: reserved.base_amount.to_decimal(),
            base_amount_rat: reserved.base_amount.to_ratio(),
            rel_amount: reserved.rel_amount.to_decimal(),
            rel_amount_rat: reserved.rel_amount.to_ratio(),
            taker_order_uuid: &reserved.taker_order_uuid,
            maker_order_uuid: &reserved.maker_order_uuid,
            sender_pubkey: &reserved.sender_pubkey,
            dest_pub_key: &reserved.dest_pub_key,
            conf_settings: &reserved.conf_settings,
            method: "reserved".to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct MakerMatchForRpc<'a> {
    pub(crate) request: TakerRequestForRpc<'a>,
    pub(crate) reserved: MakerReservedForRpc<'a>,
    pub(crate) connect: Option<TakerConnectForRpc<'a>>,
    pub(crate) connected: Option<MakerConnectedForRpc<'a>>,
    pub(crate) last_updated: u64,
}

#[allow(clippy::needless_borrow)]
impl<'a> From<&'a MakerMatch> for MakerMatchForRpc<'a> {
    fn from(maker_match: &'a MakerMatch) -> MakerMatchForRpc<'a> {
        MakerMatchForRpc {
            request: (&maker_match.request).into(),
            reserved: (&maker_match.reserved).into(),
            connect: maker_match.connect.as_ref().map(Into::into),
            connected: maker_match.connected.as_ref().map(Into::into),
            last_updated: maker_match.last_updated,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct MakerOrderForRpc<'a> {
    pub(crate) base: &'a str,
    pub(crate) rel: &'a str,
    pub(crate) price: RenderedDecimal,
    pub(crate) price_rat: &'a MmNumber,
    pub(crate) max_base_vol: RenderedDecimal,
    pub(crate) max_base_vol_rat: &'a MmNumber,
    pub(crate) min_base_vol: RenderedDecimal,
    pub(crate) min_base_vol_rat: &'a MmNumber,
    /// The minimum volume the order is published with, only when it is not `min_base_vol` (`claim_fee_minimum`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) published_min_base_vol: Option<RenderedDecimal>,
    pub(crate) created_at: u64,
    pub(crate) updated_at: Option<u64>,
    pub(crate) matches: HashMap<Uuid, MakerMatchForRpc<'a>>,
    pub(crate) started_swaps: &'a [Uuid],
    pub(crate) uuid: Uuid,
    pub(crate) conf_settings: &'a Option<OrderConfirmationsSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) changes_history: &'a Option<Vec<HistoricalOrder>>,
    pub(crate) base_orderbook_ticker: &'a Option<String>,
    pub(crate) rel_orderbook_ticker: &'a Option<String>,
}

impl<'a> From<&'a MakerOrder> for MakerOrderForRpc<'a> {
    fn from(order: &'a MakerOrder) -> MakerOrderForRpc<'a> {
        MakerOrderForRpc {
            base: &order.base,
            rel: &order.rel,
            price: order.price.to_rendered_decimal(),
            price_rat: &order.price,
            max_base_vol: order.max_base_vol.to_rendered_decimal(),
            max_base_vol_rat: &order.max_base_vol,
            min_base_vol: order.min_base_vol.to_rendered_decimal(),
            min_base_vol_rat: &order.min_base_vol,
            published_min_base_vol: None,
            created_at: order.created_at,
            updated_at: order.updated_at,
            matches: order
                .matches
                .iter()
                .map(|(uuid, order_match)| (*uuid, order_match.into()))
                .collect(),
            started_swaps: &order.started_swaps,
            uuid: order.uuid,
            conf_settings: &order.conf_settings,
            changes_history: &order.changes_history,
            base_orderbook_ticker: &order.base_orderbook_ticker,
            rel_orderbook_ticker: &order.rel_orderbook_ticker,
        }
    }
}

impl MakerOrderForRpc<'_> {
    fn with_published_min(mut self, published_min: Option<&MmNumber>) -> Self {
        self.published_min_base_vol = published_min.map(MmNumber::to_rendered_decimal);
        self
    }
}

/// The top-level MM2.json boolean `setprice_replace_after_checks` (CRD ch.32 R-GH8a item 5), default `false`;
/// only a JSON `true` turns it on, any other value is the default. On, `setprice` with `cancel_previous` replaces
/// the previous orders of the pair only after every check and the build of the new order have passed.
pub(crate) fn setprice_replace_after_checks(ctx: &MmArc) -> bool {
    ctx.conf["setprice_replace_after_checks"].as_bool() == Some(true)
}

/// Cancels the orders in case of error on different checks
/// https://github.com/KomodoPlatform/atomicDEX-API/issues/794
///
/// With `setprice_replace_after_checks` on (CRD ch.32 R-GH8a item 3) a failed check cancels nothing: the previous
/// orders stay and the error is returned.
pub(crate) async fn cancel_orders_on_error<T, E>(ctx: &MmArc, req: &SetPriceReq, error: E) -> Result<T, E> {
    if req.cancel_previous && !setprice_replace_after_checks(ctx) {
        let ordermatch_ctx = OrdermatchContext::from_ctx(ctx).unwrap();
        cancel_previous_maker_orders(ctx, &ordermatch_ctx, &req.base, &req.rel).await;
    }
    Err(error)
}

/// The maximum maker volume of `my_coin` for `other_coin`. `mode` says how the balances and the allowance are read (CRD
/// ch.35, status note of 2026-12-27 after T35.69, item 4).
pub(crate) async fn get_max_volume<E: MakerVolumeError>(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    other_coin: &MmCoinEnum,
    mode: ReadMode,
) -> Result<MmNumber, MmError<E>> {
    get_max_volume_and_balance::<E>(ctx, my_coin, other_coin, mode)
        .await
        .map(|(volume, _balance)| volume)
}

/// The maximum maker volume together with the spendable balance of `my_coin` that it was computed from.
async fn get_max_volume_and_balance<E: MakerVolumeError>(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    other_coin: &MmCoinEnum,
    mode: ReadMode,
) -> Result<(MmNumber, BigDecimal), MmError<E>> {
    let my_balance = my_coin
        .my_spendable_balance_by_mode(mode)
        .compat()
        .await
        .mm_err(E::from)?;
    // first check if `rel_coin` balance is sufficient
    let other_coin_trade_fee = other_coin
        .get_receiver_trade_fee(FeeApproxStage::OrderIssue)
        .compat()
        .await
        .mm_err(|e| E::from_receiver_fee_error(e, other_coin.ticker()))?;
    check_other_coin_balance_for_swap(ctx, other_coin, None, other_coin_trade_fee, mode)
        .await
        .mm_err(E::from)?;
    // calculate max maker volume
    // note the `calc_max_maker_vol` returns [`CheckBalanceError::NotSufficientBalance`] error if the balance of `base_coin` is not sufficient
    let info = calc_max_maker_vol(ctx, my_coin, &my_balance, FeeApproxStage::OrderIssue, mode)
        .await
        .mm_err(E::from)?;
    Ok((info.volume, my_balance))
}

/// Places a maker order, failing with the legacy text of the failure. Callers that need the class of a failure use
/// [`set_price_core`].
pub async fn create_maker_order(ctx: &MmArc, req: SetPriceReq) -> Result<MakerOrder, String> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(ctx, create_maker_order_impl(ctx, req)),
    )
    .await
    .map(|MakerOrderResponse(order, ..)| order)
    .map_err(|e| legacy_error(e))
}

/// A failure of [`create_maker_order_for_bot`]: the legacy text, and whether the volume was below the least one for the
/// claim fee.
pub(crate) struct BotCreationRefusal {
    pub(crate) text: String,
    pub(crate) below_claim_fee_limit: bool,
}

/// [`create_maker_order`] for the market-making bot, which tells a refusal for the least volume for the claim fee from
/// the other failures. The texts are those of [`create_maker_order`].
pub(crate) async fn create_maker_order_for_bot(
    ctx: &MmArc,
    req: SetPriceReq,
) -> Result<MakerOrder, BotCreationRefusal> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(ctx, create_maker_order_impl(ctx, req)),
    )
    .await
    .map(|MakerOrderResponse(order, ..)| order)
    .map_err(|e| BotCreationRefusal {
        below_claim_fee_limit: matches!(e.get_inner(), SetPriceError::ClaimFeeLimitVolume { .. }),
        text: legacy_error(e),
    })
}

/// The `result` of `setprice` and `update_maker_order`: the order as the RPC renders it.
///
/// The second member is the `paused_reason` of an order that starts paused, or that is announced but has no room itself
/// (`setprice` only), as `my_orders` gives it (`chain_pause::paused_reason`). The third is the minimum volume the order
/// is published with when it is not the order's own (`claim_fee_minimum`). Neither is part of the order, which is saved
/// as it is.
pub struct MakerOrderResponse(
    pub(crate) MakerOrder,
    pub(crate) Option<String>,
    pub(crate) Option<MmNumber>,
);

impl serde::Serialize for MakerOrderResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// The members of the order, then `paused` and `paused_reason` when the new order is paused.
        #[derive(Serialize)]
        struct WithPause<'a> {
            #[serde(flatten)]
            order: MakerOrderForRpc<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            paused: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            paused_reason: Option<&'a str>,
        }
        serde::Serialize::serialize(
            &WithPause {
                order: MakerOrderForRpc::from(&self.0).with_published_min(self.2.as_ref()),
                paused: self.1.as_ref().map(|_| true),
                paused_reason: self.1.as_deref(),
            },
            serializer,
        )
    }
}

/// The typed core of `setprice`: places a maker order for the pair and returns it. The legacy surface renders its
/// answer as `{"result": <order>}` ([`set_price`]).
///
/// # Errors
///
/// A [`SetPriceError`]: the first check the request fails, or a node or storage failure.
pub async fn set_price_core(ctx: MmArc, req: SetPriceReq) -> Result<MakerOrderResponse, MmError<SetPriceError>> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(&ctx, create_maker_order_impl(&ctx, req)),
    )
    .await
}

/// Places the order.
async fn create_maker_order_impl(ctx: &MmArc, req: SetPriceReq) -> Result<MakerOrderResponse, MmError<SetPriceError>> {
    let base_coin: MmCoinEnum = match lp_coinfind(ctx, &req.base)
        .await
        .map_to_mm(SetPriceError::InternalError)?
    {
        Some(coin) => coin,
        None => return MmError::err(SetPriceError::NoSuchBaseCoin { coin: req.base }),
    };

    let rel_coin: MmCoinEnum = match lp_coinfind(ctx, &req.rel)
        .await
        .map_to_mm(SetPriceError::InternalError)?
    {
        Some(coin) => coin,
        None => return MmError::err(SetPriceError::NoSuchRelCoin { coin: req.rel }),
    };

    if let Some(coin) = untradable_coin_ticker(&base_coin, &rel_coin) {
        return MmError::err(SetPriceError::TradingNotSupported { coin });
    }
    // CRD ch.05 R37: a pair whose swap key is not the key it pays from is refused before any balance check.
    if let Some(mismatch) = swap_key_mismatch(ctx, &base_coin, &rel_coin) {
        return MmError::err(SetPriceError::from(mismatch));
    }
    // CRD ch.38 R38.6.4o item 12: no new order while a coin's Electrum servers disagree about the chain.
    if let Some(error) = chain_disagreement(&base_coin, &rel_coin) {
        return MmError::err(SetPriceError::ChainDisagreement(error));
    }
    // CRD ch.45 R45.6C.8: no new order while the computer's clock is off by more than the limit, before any
    // balance check.
    if let Some(error) = crate::mm2::lp_clock_check::clock_refusal(ctx) {
        return MmError::err(SetPriceError::ClockOutOfRange(error));
    }
    if base_coin.wallet_only(ctx) {
        return MmError::err(SetPriceError::BaseCoinIsWalletOnly { coin: req.base });
    }
    if rel_coin.wallet_only(ctx) {
        return MmError::err(SetPriceError::RelCoinIsWalletOnly { coin: req.rel });
    }
    // CRD ch.51 R100 item 4: no new order with a coin that has too few nodes for swap evidence. A coin that cannot
    // trade at all is refused above, so it is never told to add a node.
    if let Some(error) = swap_evidence_admission(&base_coin, &rel_coin) {
        return MmError::err(SetPriceError::SwapEvidenceInsufficient(error));
    }
    // CRD ch.60 R60.6.8: an order with no operator-set minimum volume gets the raised default. The pre-trade check
    // below then sees that default, capped at the maximum volume where it is already known (`max` false), and a
    // `max` order is checked again once its volume is computed.
    let raised_default_term = if req.min_volume.is_none() {
        raised_default_min_volume_term(ctx, &base_coin, &rel_coin, &req.price).await?
    } else {
        None
    };
    let min_volume_checked = req.min_volume.clone().or_else(|| {
        raised_default_term.as_ref().and_then(|term| {
            raised_default_for_check(
                &base_coin,
                &rel_coin,
                &req.price,
                term,
                (!req.max).then_some(&req.volume),
            )
        })
    });
    // Plan `swap-minimum-for-claim-fee`, part 1: an order whose volume is below the least one for the claim fee of its
    // coins is refused; a `max` order once its volume is known. A minimum volume below it is not refused: it stays the
    // order's own, and the effective minimum is published.
    let claim_fee_limit = order_claim_fee_limit(ctx, &base_coin, &rel_coin, &req.price).await?;
    if let (false, Some(limit)) = (req.max, &claim_fee_limit) {
        limit.check_volume(&req.volume)?;
    }
    let min_volume_checked = maker_min_for_check(
        &base_coin,
        &rel_coin,
        &req.price,
        min_volume_checked,
        claim_fee_limit.as_ref(),
    );
    // CRD ch.60 R60.6.7 item 3: the smallest trade the order can produce must be spendable on both legs. Where a limit
    // applies, that is the effective minimum.
    check_pre_trade_spend_safety(ctx, &base_coin, &rel_coin, min_volume_checked, &req.price).await?;

    #[cfg(feature = "ibc-routing-for-swaps")]
    {
        ensure_ibc_routing_min_balance(ctx, &base_coin, &rel_coin)
            .or_else(|e| cancel_orders_on_error(ctx, &req, e))
            .await?;
    }

    // The spendable balance of the base coin that the checks above read seeds the balance watch (CRD ch.60
    // R60.4.6 item 3); it is the quantity the watch polls.
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: the checks of `setprice` read through the cache.
    let (volume, base_balance_read) = if req.max {
        get_max_volume_and_balance::<SetPriceError>(ctx, &base_coin, &rel_coin, ReadMode::Cached)
            .or_else(|e| cancel_orders_on_error(ctx, &req, e))
            .await?
    } else {
        let base_balance = check_balance_for_maker_swap(
            ctx,
            &base_coin,
            &rel_coin,
            req.volume.clone(),
            None,
            None,
            FeeApproxStage::OrderIssue,
            ReadMode::Cached,
        )
        .or_else(|e| cancel_orders_on_error(ctx, &req, e))
        .await
        .mm_err(SetPriceError::from)?;
        (req.volume.clone(), base_balance)
    };

    // CRD ch.60 R60.6.8 item 3 with R60.6.7: a `max` order's volume is known only now; the default it carries is
    // the raised one capped at that volume, and that is what must be spendable. Never stricter than the check
    // above for a plain default, which the capped default is not below.
    if let (true, Some(limit)) = (req.max, &claim_fee_limit) {
        limit.check_volume(&volume)?;
    }
    if let (true, Some(term)) = (req.max, raised_default_term.as_ref()) {
        let capped = raised_default_for_check(&base_coin, &rel_coin, &req.price, term, Some(&volume));
        let capped = maker_min_for_check(&base_coin, &rel_coin, &req.price, capped, claim_fee_limit.as_ref());
        check_pre_trade_spend_safety(ctx, &base_coin, &rel_coin, capped, &req.price).await?;
    }

    let ordermatch_ctx = OrdermatchContext::from_ctx(ctx).map_to_mm(SetPriceError::InternalError)?;
    // The least volume for the claim fee, read from the fees this request has read already. A volume below it was refused
    // above; one that a later reading leaves below it is hidden.
    note_request_readings(ctx, &ordermatch_ctx, [&base_coin, &rel_coin]).await;

    // CRD ch.32 R-GH8a: with `setprice_replace_after_checks` on, every check above has passed and the order is
    // built and saved below before the previous orders are cancelled; off (the default), they are cancelled here
    // (R-GH8).
    let replace_after_checks = req.cancel_previous && setprice_replace_after_checks(ctx);
    if req.cancel_previous && !replace_after_checks {
        cancel_previous_maker_orders(ctx, &ordermatch_ctx, &req.base, &req.rel).await;
    }

    let conf_settings = OrderConfirmationsSettings {
        base_confs: req.base_confs.unwrap_or_else(|| base_coin.required_confirmations()),
        base_nota: req.base_nota.unwrap_or_else(|| base_coin.requires_notarization()),
        rel_confs: req.rel_confs.unwrap_or_else(|| rel_coin.required_confirmations()),
        rel_nota: req.rel_nota.unwrap_or_else(|| rel_coin.requires_notarization()),
    };
    let builder = MakerOrderBuilder::new(&base_coin, &rel_coin)
        .with_max_base_vol(volume)
        .with_min_base_vol(req.min_volume)
        .with_raised_default_term(raised_default_term)
        .with_price(req.price)
        .with_conf_settings(conf_settings)
        .with_save_in_history(req.save_in_history)
        .with_base_orderbook_ticker(ordermatch_ctx.orderbook_ticker(base_coin.ticker()))
        .with_rel_orderbook_ticker(ordermatch_ctx.orderbook_ticker(rel_coin.ticker()))
        .with_timeout(req.timeout_in_minutes)
        // CRD ch.13 §13.7B item 1; plan `v2-swap-start-path` section 3 item 1.
        .with_swap_version(new_order_swap_version(ctx, &base_coin, &rel_coin));

    let new_order = builder.build().map_to_mm(|e| {
        SetPriceError::from_maker_order_build_error(e, &req.base, &req.rel, base_coin.decimals(), rel_coin.decimals())
    })?;

    // An order of a coin whose swap evidence is not available now is accepted and saved, and starts paused: it is
    // announced once the coin is ready (maintainer decision of 2026-11-25/26 under CRD ch.51 R100). Judged before the
    // previous orders may be cancelled below, so nothing but the local insert and the publication follows that.
    let not_ready = new_maker_order_starts_paused(&ordermatch_ctx, &new_order, &base_coin, &rel_coin).await;
    // The room of the order in the wallet's chains of unconfirmed transactions, judged here for the same reason
    // (maintainer decision of 2026-12-15); whether its pair is paused is decided below, once the orders it replaces
    // are gone.
    let no_room = check_swap_room(
        ctx,
        None,
        &maker_swap_legs(&base_coin, &rel_coin, &new_order.min_base_vol),
    )
    .await
    .err();

    let request_orderbook = false;
    subscribe_to_orderbook_topic(
        ctx,
        new_order.base_orderbook_ticker(),
        new_order.rel_orderbook_ticker(),
        request_orderbook,
    )
    .await
    .map_to_mm(SetPriceError::InternalError)?;
    // With `setprice_replace_after_checks` on, the steps that can fail all precede the cancel below: the checks, the
    // build, the subscription and this save (R-GH8a item 2). After the cancel only the local insert and the
    // publication remain, and neither returns an error. At the default, the previous orders went before the build.
    save_my_new_maker_order(ctx.clone(), &new_order)
        .await
        .mm_err(|e| SetPriceError::DbError(e.to_string()))?;
    if replace_after_checks {
        cancel_previous_maker_orders(ctx, &ordermatch_ctx, &req.base, &req.rel).await;
    }

    // The lock of the order is held from before it is among the own orders until it is announced. Every cancellation
    // takes it, so a cancellation on another thread is announced after the order and not before it. The lock is new,
    // so taking it does not wait.
    let order_arc = Arc::new(AsyncMutex::new(new_order.clone()));
    let locked_order = order_arc.lock().await;
    // From here on nothing waits and nothing fails. The order starts paused when its pair is paused, for either cause.
    add_new_maker_order(&ordermatch_ctx, &locked_order, order_arc.clone(), no_room);
    let starts_paused = !not_ready.is_empty() || pair_is_paused(&ordermatch_ctx, &order_pair(&locked_order));
    let paused_reason =
        paused_reason(&ordermatch_ctx, &locked_order).or_else(|| starts_paused.then(|| not_ready.join("; ")));
    let published_min = published_min_base_vol(&ordermatch_ctx, &locked_order);
    if !starts_paused {
        maker_order_created_p2p_notify(
            ctx.clone(),
            &locked_order,
            own_protocol_info(ctx, &base_coin),
            own_protocol_info(ctx, &rel_coin),
        );
    } else if let Some(reason) = &paused_reason {
        ordermatch_ctx.evidence_pause.lock().log_new_order_paused(format!(
            "{}/{}: new maker order {} is saved but paused, not announced until the cause is gone ({})",
            locked_order.base,
            locked_order.rel,
            id_for_log(&locked_order.uuid),
            reason
        ));
    }
    drop(locked_order);
    start_maker_balance_watch(ctx, &ordermatch_ctx, &new_order.base, Some(base_balance_read));
    Ok(MakerOrderResponse(new_order, paused_reason, published_min))
}

/// The legacy `setprice`: decodes the inline body, calls [`set_price_core`] and answers `{"result": <order>}`.
pub async fn set_price(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: SetPriceReq = try_s!(json::from_value(req));
    legacy_result(set_price_core(ctx, req).await)
}

/// Removes the previous orders if there're some to allow multiple setprice call per pair.
/// It's common use case now as `autoprice` doesn't work with new ordermatching and
/// MM2 users request the coins price from aggregators by their own scripts issuing
/// repetitive setprice calls with new price
///
/// # Safety
///
/// The function locks the [`OrdermatchContext::maker_orders_ctx`] mutex.
pub(crate) async fn cancel_previous_maker_orders(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    base_to_delete: &str,
    rel_to_delete: &str,
) {
    let my_maker_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();

    for (_, order) in my_maker_orders {
        let cancelled = {
            let order = order.lock().await;
            let to_delete = order.base == base_to_delete && order.rel == rel_to_delete;
            // This checks that the order hasn't been removed by another process
            let cancelled = if to_delete {
                RemovedMakerOrder::take_out(ordermatch_ctx, &order)
            } else {
                None
            };
            if cancelled.is_some() {
                maker_order_cancelled_p2p_notify(ctx.clone(), &order);
            }
            cancelled
        };
        if let Some(cancelled) = cancelled {
            cancelled.delete(ctx, MakerOrderCancellationReason::Cancelled).await;
        }
    }
}

/// Updates a maker order, failing with the legacy text of the failure. Callers that need the class of a failure use
/// [`update_maker_order_core`].
pub async fn update_maker_order(ctx: &MmArc, req: MakerOrderUpdateReq) -> Result<MakerOrder, String> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(ctx, update_maker_order_impl(ctx, req)),
    )
    .await
    .map(|MakerOrderResponse(order, ..)| order)
    .map_err(|e| legacy_error(e))
}

/// The typed core of `update_maker_order`: applies the update to the maker order and returns it as it is after the
/// update. The legacy surface renders its answer as `{"result": <order>}` ([`update_maker_order_rpc`]).
///
/// # Errors
///
/// An [`UpdateMakerOrderError`]: the first check the update fails, a node or storage failure, or a concurrent change
/// of the order.
pub async fn update_maker_order_core(
    ctx: MmArc,
    req: MakerOrderUpdateReq,
) -> Result<MakerOrderResponse, MmError<UpdateMakerOrderError>> {
    with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(&ctx, update_maker_order_impl(&ctx, req)),
    )
    .await
}

async fn update_maker_order_impl(
    ctx: &MmArc,
    req: MakerOrderUpdateReq,
) -> Result<MakerOrderResponse, MmError<UpdateMakerOrderError>> {
    let ordermatch_ctx = OrdermatchContext::from_ctx(ctx).map_to_mm(UpdateMakerOrderError::InternalError)?;
    let order_mutex = {
        match ordermatch_ctx.maker_orders_ctx.lock().get_order(&req.uuid) {
            Some(order) => order,
            None => return MmError::err(UpdateMakerOrderError::UUIDNotFound { uuid: req.uuid }),
        }
    };

    let order_before_update = order_mutex.lock().await.clone();
    if order_before_update.has_ongoing_matches() {
        return MmError::err(UpdateMakerOrderError::OrderBeingMatched { uuid: req.uuid });
    }

    let base = order_before_update.base.as_str();
    let rel = order_before_update.rel.as_str();
    // A failed lookup of the pair (the coins context is unavailable) gets the text of a coin that is not activated,
    // as before: the legacy text never carried the cause.
    let (base_coin, rel_coin) = match find_pair(ctx, base, rel).await {
        Ok(Some(c)) => c,
        _ => {
            return MmError::err(UpdateMakerOrderError::CoinsNotActivated {
                base: base.to_owned(),
                rel: rel.to_owned(),
            })
        },
    };
    // CRD ch.05 R37: an update of an order whose swap key is not the key it pays from is refused before any other check.
    if let Some(mismatch) = swap_key_mismatch(ctx, &base_coin, &rel_coin) {
        return MmError::err(UpdateMakerOrderError::from(mismatch));
    }
    // An order whose coin this node cannot sign the swap transactions of by itself (a hardware wallet or an external
    // signer) is not changed; `setprice` refuses such a coin as wallet-only. Other untradable orders keep the update
    // without an announcement (CRD ch.60 R60.6.5).
    if base_coin.no_local_swap_key() {
        return MmError::err(UpdateMakerOrderError::BaseCoinIsWalletOnly { coin: base.to_owned() });
    }
    if rel_coin.no_local_swap_key() {
        return MmError::err(UpdateMakerOrderError::RelCoinIsWalletOnly { coin: rel.to_owned() });
    }

    let original_conf_settings = order_before_update.conf_settings.unwrap();
    let updated_conf_settings = OrderConfirmationsSettings {
        base_confs: req.base_confs.unwrap_or(original_conf_settings.base_confs),
        base_nota: req.base_nota.unwrap_or(original_conf_settings.base_nota),
        rel_confs: req.rel_confs.unwrap_or(original_conf_settings.rel_confs),
        rel_nota: req.rel_nota.unwrap_or(original_conf_settings.rel_nota),
    };

    let original_volume = order_before_update.max_base_vol.clone();
    let reserved_amount = order_before_update.reserved_amount();

    let mut update_msg = new_protocol::MakerOrderUpdated::new(req.uuid);
    update_msg.with_new_conf_settings(updated_conf_settings);

    // Validate and Add new_price to update_msg if new_price is found in the request
    let new_price = match req.new_price {
        Some(new_price) => {
            validate_price(new_price.clone()).map_to_mm(|e| {
                UpdateMakerOrderError::from_maker_order_build_error(
                    e,
                    base,
                    rel,
                    base_coin.decimals(),
                    rel_coin.decimals(),
                )
            })?;
            update_msg.with_new_price(new_price.clone().into());
            new_price
        },
        None => order_before_update.price.clone(),
    };

    let min_base_amount = base_coin.min_trading_vol();
    let min_rel_amount = rel_coin.min_trading_vol();

    // Add min_volume to update_msg if min_volume is found in the request
    if let Some(min_volume) = req.min_volume.clone() {
        // Validate and Calculate Minimum Volume
        let actual_min_vol = validate_and_get_min_vol(
            min_base_amount.clone(),
            min_rel_amount.clone(),
            Some(min_volume),
            new_price.clone(),
        )
        .map_to_mm(|e| {
            UpdateMakerOrderError::from_maker_order_build_error(e, base, rel, base_coin.decimals(), rel_coin.decimals())
        })?;
        update_msg.with_new_min_volume(actual_min_vol.into());
    }

    // CRD ch.60 R60.6.7 item 3 and its Amendment (Decision AC): the order as updated must still be spendable on
    // both legs, whatever the update changes. The fee-rate input may come from the short cache (ch.38 R38.6.6j
    // item 2, R38.6.6k), so within its lifetime the check makes no node request. The minimum volume checked is
    // the requested one, else the one the order already carries.
    // Plan `swap-minimum-for-claim-fee`, part 1: an update is never refused for the least volume for the claim fee (the
    // order is hidden while its volume is below it), but the check sees the effective minimum after the update. A limit
    // that cannot be read refuses the update with the error of R60.6.7 item 6.
    let min_volume_after_update = req
        .min_volume
        .clone()
        .or_else(|| Some(order_before_update.min_base_vol.clone()));
    let claim_fee_limit = order_claim_fee_limit(ctx, &base_coin, &rel_coin, &new_price).await?;
    let min_volume_after_update = maker_min_for_check(
        &base_coin,
        &rel_coin,
        &new_price,
        min_volume_after_update,
        claim_fee_limit.as_ref(),
    );
    check_pre_trade_spend_safety(ctx, &base_coin, &rel_coin, min_volume_after_update, &new_price).await?;

    // Calculate order volume and add to update_msg if new_volume is found in the request
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: the checks of `update_maker_order` read through the
    // cache.
    let new_volume = if req.max.unwrap_or(false) {
        let max_volume = get_max_volume::<UpdateMakerOrderError>(ctx, &base_coin, &rel_coin, ReadMode::Cached).await?
            + reserved_amount.clone();
        update_msg.with_new_max_volume(max_volume.clone().into());
        max_volume
    } else if Option::is_some(&req.volume_delta) {
        let volume = original_volume + req.volume_delta.unwrap();
        if volume <= MmNumber::from("0") {
            return MmError::err(UpdateMakerOrderError::NewVolumeNotPositive {
                volume: volume.to_decimal(),
            });
        }
        check_balance_for_maker_swap(
            ctx,
            &base_coin,
            &rel_coin,
            volume.clone(),
            None,
            None,
            FeeApproxStage::OrderIssue,
            ReadMode::Cached,
        )
        .await
        .mm_err(UpdateMakerOrderError::from)?;
        update_msg.with_new_max_volume(volume.clone().into());
        volume
    } else {
        original_volume
    };

    if new_volume <= reserved_amount {
        return MmError::err(UpdateMakerOrderError::NewVolumeBelowReserved {
            volume: new_volume.to_decimal(),
            reserved: reserved_amount.to_decimal(),
        });
    }

    // Validate Order Volume
    validate_max_vol(
        min_base_amount.clone(),
        min_rel_amount.clone(),
        new_volume.clone() - reserved_amount.clone(),
        req.min_volume.clone(),
        new_price,
    )
    .map_to_mm(|e| {
        UpdateMakerOrderError::from_maker_order_build_error(e, base, rel, base_coin.decimals(), rel_coin.decimals())
    })?;

    // The least volume for the claim fee, as `setprice` reads it. An order the update leaves below it is hidden.
    note_request_readings(ctx, &ordermatch_ctx, [&base_coin, &rel_coin]).await;

    // A test's step between the checks and the write (CRD ch.42, status note of 2026-12-31 after R42.3.2).
    #[cfg(test)]
    update_hooks::after_checks(&req.uuid).await;

    let order_mutex = {
        match ordermatch_ctx.maker_orders_ctx.lock().get_order(&req.uuid) {
            Some(order) => order,
            None => return MmError::err(UpdateMakerOrderError::OrderDeleted { uuid: req.uuid }),
        }
    };

    // The order's lock is held for the in-memory work only: the update is applied and its state is published to the
    // order's write gate under the lock, and stored after the lock is released (CRD ch.12 R7a, R7b).
    let (applied, published, broadcast) = {
        let mut order = order_mutex.lock().await;
        if *order != order_before_update {
            return MmError::err(UpdateMakerOrderError::OrderStateChanged);
        }
        if !ordermatch_ctx.maker_orders_ctx.lock().contains_key(&req.uuid) {
            return MmError::err(UpdateMakerOrderError::OrderDeleted { uuid: req.uuid });
        }
        order.apply_updated(&update_msg);
        let broadcast =
            !suppress_unchanged_order_updates(ctx) || maker_order_update_changes_order(&order_before_update, &order);
        let published = match PublishedState::publish(&ordermatch_ctx, &order, true) {
            Some(published) => published,
            None => return MmError::err(UpdateMakerOrderError::OrderDeleted { uuid: req.uuid }),
        };
        (order.clone(), published, broadcast)
    };

    if let Err(e) = published.complete(ctx).await {
        // Back to the state before the update, unless the order has changed again, or been removed, since.
        let mut order = order_mutex.lock().await;
        if *order == applied && ordermatch_ctx.maker_orders_ctx.lock().contains_key(&req.uuid) {
            *order = order_before_update;
        }
        return MmError::err(UpdateMakerOrderError::DbError(format!(
            "Error on saving updated order state to database:{}",
            e
        )));
    }

    // Saved. The announcement goes out under the order's lock, so it takes its place among the announcements of
    // the order's other changes. An order that was cancelled in the meantime has announced its cancellation.
    let order = order_mutex.lock().await;
    // CRD ch.59 R59.4.6: an update that changes nothing peers see is not broadcast.
    // CRD ch.60 R60.6.5: an order of a pair that cannot trade was never announced, so its update is not either.
    let broadcast = broadcast && !ordermatch_ctx.order_is_untradable(ctx, "Maker", &req.uuid, &base_coin, &rel_coin);
    if broadcast && ordermatch_ctx.maker_orders_ctx.lock().contains_key(&req.uuid) {
        // CRD ch.12 R7a: every value the message carries is the order's state now, not the one the update was
        // computed from, because another path (the balance handler, a negotiation) may have changed the order
        // while the write was open. With no such change the values are the ones the update set.
        if update_msg.new_price().is_some() {
            update_msg.with_new_price(order.price.clone().into());
        }
        if update_msg.new_min_volume().is_some() {
            update_msg.with_new_min_volume(order.min_base_vol.clone().into());
        }
        if let Some(conf_settings) = order.conf_settings {
            update_msg.with_new_conf_settings(conf_settings);
        }
        update_msg.with_new_max_volume(order.available_amount().into());
        maker_order_updated_p2p_notify(ctx.clone(), &order, update_msg);
    }
    let published_min = published_min_base_vol(&ordermatch_ctx, &order);
    Ok(MakerOrderResponse(order.clone(), None, published_min))
}

/// The steps a test runs inside `update_maker_order` of one order, after its checks and before its write, so that
/// another path can change the order exactly there (CRD ch.42, status note of 2026-12-31 after R42.3.2).
#[cfg(test)]
pub(crate) mod update_hooks {
    use futures::future::BoxFuture;
    use std::sync::Mutex;
    use uuid::Uuid;

    type Hook = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

    /// One step per order, run once by the next update of that order.
    static HOOKS: Mutex<Vec<(Uuid, Hook)>> = Mutex::new(Vec::new());

    /// Runs `hook` inside the next update of the order `uuid`, after its checks and before its write.
    pub(crate) fn after_checks_of(uuid: Uuid, hook: Hook) { HOOKS.lock().unwrap().push((uuid, hook)); }

    pub(super) async fn after_checks(uuid: &Uuid) {
        let hook = {
            let mut hooks = HOOKS.lock().unwrap();
            hooks.iter().position(|(of, _)| of == uuid).map(|at| hooks.remove(at).1)
        };
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

/// Whether an update turned `before` into an order that differs in anything the order-updated
/// message carries: price, maximum volume, minimum volume or confirmation settings. Amounts are
/// compared as numbers (CRD ch.59 R59.4.6).
pub(crate) fn maker_order_update_changes_order(before: &MakerOrder, after: &MakerOrder) -> bool {
    before.price != after.price
        || before.max_base_vol != after.max_base_vol
        || before.min_base_vol != after.min_base_vol
        || before.conf_settings != after.conf_settings
}

/// The legacy `update_maker_order`: decodes the inline body, calls [`update_maker_order_core`] and answers
/// `{"result": <order>}`.
pub async fn update_maker_order_rpc(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: MakerOrderUpdateReq = try_s!(json::from_value(req));
    legacy_result(update_maker_order_core(ctx, req).await)
}

#[derive(Deserialize)]
pub struct OrderStatusReq {
    pub(crate) uuid: Uuid,
}

#[derive(Serialize)]
pub(crate) struct OrderForRpcWithCancellationReason<'a> {
    #[serde(flatten)]
    pub(crate) order: OrderForRpc<'a>,
    pub(crate) cancellation_reason: &'a str,
}

/// The answer of `order_status`: the order as the RPC renders it, with its `type`. The legacy surface answers it as a
/// bare object (`{"type": ..., "order": ...}`, and for a finished order also `"cancellation_reason"`).
pub enum OrderStatusResponse {
    /// An active maker order of this node, in the shape of a `my_orders` entry.
    /// The second member is why the order is paused now, `None` when it is not; the third the minimum volume it is
    /// published with when that is not its own.
    Maker(MakerOrder, Option<String>, Option<MmNumber>),
    /// An active taker order of this node.
    Taker(TakerOrder),
    /// An order that is not active any more, read from the order history, with the reason it left.
    History { order: Order, cancellation_reason: String },
}

impl serde::Serialize for OrderStatusResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// The bare object of an active order: its type, then the order. The member order is the wire order.
        #[derive(Serialize)]
        struct ActiveOrder<'a, T> {
            #[serde(rename = "type")]
            order_type: &'a str,
            order: T,
        }

        match self {
            OrderStatusResponse::Maker(order, paused_reason, published_min) => serde::Serialize::serialize(
                &ActiveOrder {
                    order_type: "Maker",
                    order: MakerOrderForMyOrdersRpc::from(order)
                        .with_paused(paused_reason.clone())
                        .with_published_min(published_min.as_ref()),
                },
                serializer,
            ),
            OrderStatusResponse::Taker(order) => serde::Serialize::serialize(
                &ActiveOrder {
                    order_type: "Taker",
                    order: TakerOrderForRpc::from(order),
                },
                serializer,
            ),
            OrderStatusResponse::History {
                order,
                cancellation_reason,
            } => serde::Serialize::serialize(
                &OrderForRpcWithCancellationReason {
                    order: OrderForRpc::from(order),
                    cancellation_reason,
                },
                serializer,
            ),
        }
    }
}

/// The typed core of `order_status`: looks the order up among the active maker orders, the active taker orders, the
/// active maker orders once more and the order history, in that order. The legacy surface renders its answer as the bare
/// object ([`order_status`]).
///
/// # Errors
///
/// An [`OrderStatusError`]: the UUID is unknown to all of them, or the history cannot be read.
pub async fn order_status_core(
    ctx: MmArc,
    req: OrderStatusReq,
) -> Result<OrderStatusResponse, MmError<OrderStatusError>> {
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).map_to_mm(OrderStatusError::InternalError)?;
    let storage = MyOrdersStorage::new(ctx.clone());

    if let Some(status) = own_maker_order_status(&ordermatch_ctx, &req.uuid).await {
        return Ok(status);
    }

    let taker_order = ordermatch_ctx.my_taker_orders.lock().await.get(&req.uuid).cloned();
    if let Some(order) = taker_order {
        return Ok(OrderStatusResponse::Taker(order));
    }

    // The order may have been converted from taker to maker between the two looks above: the conversion holds the taker
    // orders until the order is among the maker orders.
    if let Some(status) = own_maker_order_status(&ordermatch_ctx, &req.uuid).await {
        return Ok(status);
    }

    let order = storage
        .load_order_from_history(req.uuid)
        .await
        .mm_err(OrderStatusError::from)?;
    let cancellation_reason = storage
        .select_order_status(req.uuid)
        .await
        .mm_err(OrderStatusError::from)?;
    Ok(OrderStatusResponse::History {
        order,
        cancellation_reason,
    })
}

/// The part of [`order_status_core`] for the active maker orders: the answer, or `None` if the order is not among them.
async fn own_maker_order_status(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) -> Option<OrderStatusResponse> {
    let order_mutex = ordermatch_ctx.maker_orders_ctx.lock().get_order(uuid)?;
    let order = order_mutex.lock().await.clone();
    let paused_reason = paused_reason(ordermatch_ctx, &order);
    let published_min = published_min_base_vol(ordermatch_ctx, &order);
    Some(OrderStatusResponse::Maker(order, paused_reason, published_min))
}

/// The legacy `order_status`: decodes the inline body, calls [`order_status_core`] and answers the bare object.
pub async fn order_status(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: OrderStatusReq = try_s!(json::from_value(req));
    legacy_bare(order_status_core(ctx, req).await)
}

#[derive(Display)]
pub enum MakerOrderCancellationReason {
    Fulfilled,
    InsufficientBalance,
    Cancelled,
    Expired,
}

#[derive(Display)]
pub enum TakerOrderCancellationReason {
    Fulfilled,
    ToMaker,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Deserialize)]
pub struct MyOrdersFilter {
    pub order_type: Option<String>,
    pub initial_action: Option<String>,
    pub base: Option<String>,
    pub rel: Option<String>,
    pub from_price: Option<MmNumber>,
    pub to_price: Option<MmNumber>,
    pub from_volume: Option<MmNumber>,
    pub to_volume: Option<MmNumber>,
    pub from_timestamp: Option<u64>,
    pub to_timestamp: Option<u64>,
    pub was_taker: Option<bool>,
    pub status: Option<String>,
    #[serde(default)]
    pub include_details: bool,
}

#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "order")]
pub enum Order {
    Maker(MakerOrder),
    Taker(TakerOrder),
}

impl<'a> From<&'a Order> for OrderForRpc<'a> {
    fn from(order: &'a Order) -> OrderForRpc<'a> {
        match order {
            Order::Maker(o) => OrderForRpc::Maker(MakerOrderForRpc::from(o)),
            Order::Taker(o) => OrderForRpc::Taker(TakerOrderForRpc::from(o)),
        }
    }
}

impl Order {
    pub fn uuid(&self) -> Uuid {
        match self {
            Order::Maker(maker) => maker.uuid,
            Order::Taker(taker) => taker.request.uuid,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct UuidParseError {
    pub(crate) uuid: String,
    pub(crate) warning: String,
}

#[derive(Debug, Default)]
pub struct RecentOrdersSelectResult {
    /// Orders matching the query
    pub orders: Vec<FilteringOrder>,
    /// Total count of orders matching the query
    pub total_count: usize,
    /// The number of skipped orders
    pub skipped: usize,
}

#[derive(Debug, Serialize)]
pub struct FilteringOrder {
    pub uuid: String,
    pub order_type: String,
    pub initial_action: String,
    pub base: String,
    pub rel: String,
    pub price: f64,
    pub volume: f64,
    pub created_at: i64,
    pub last_updated: i64,
    pub was_taker: i8,
    pub status: String,
}

/// The answer of `orders_history_by_filter`: the orders that match the filter, their details (empty unless the filter
/// asked for them) and the number of matching records. The legacy surface answers it as `{"result": {"orders": ...,
/// "details": ..., "found_records": ..., "warnings": ...}}` ([`orders_history_by_filter`]).
pub struct OrdersHistoryResponse {
    pub(crate) orders: Vec<FilteringOrder>,
    pub(crate) details: Vec<Order>,
    pub(crate) found_records: usize,
    pub(crate) warnings: Vec<UuidParseError>,
}

impl serde::Serialize for OrdersHistoryResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// The members are in the wire order: `orders`, `details`, `found_records`, `warnings`.
        #[derive(Serialize)]
        struct OrdersHistory<'a> {
            orders: &'a Vec<FilteringOrder>,
            details: Vec<OrderForRpc<'a>>,
            found_records: usize,
            warnings: &'a Vec<UuidParseError>,
        }

        serde::Serialize::serialize(
            &OrdersHistory {
                orders: &self.orders,
                details: self.details.iter().map(OrderForRpc::from).collect(),
                found_records: self.found_records,
                warnings: &self.warnings,
            },
            serializer,
        )
    }
}

/// The typed core of `orders_history_by_filter`: the orders of the history that match the filter; every filter member
/// is optional. The legacy surface renders its answer under `result` ([`orders_history_by_filter`]).
///
/// # Errors
///
/// An [`OrdersHistoryError`] when the history cannot be read or the order-matching context of the node cannot be had.
pub async fn orders_history_by_filter_core(
    ctx: MmArc,
    filter: MyOrdersFilter,
) -> Result<OrdersHistoryResponse, MmError<OrdersHistoryError>> {
    let storage = MyOrdersStorage::new(ctx.clone());

    let db_result = storage
        .select_orders_by_filter(&filter, None)
        .await
        .mm_err(|e| OrdersHistoryError::DbError(e.to_string()))?;

    let mut warnings = vec![];
    let rpc_orders = if filter.include_details {
        let mut vec = Vec::with_capacity(db_result.orders.len());
        for order in db_result.orders.iter() {
            let uuid = match Uuid::parse_str(order.uuid.as_str()) {
                Ok(uuid) => uuid,
                Err(e) => {
                    let warning = format!(
                        "Order details for Uuid {} were skipped because uuid could not be parsed",
                        order.uuid
                    );
                    log::warn!("{}, error {}", warning, e);
                    warnings.push(UuidParseError {
                        uuid: order.uuid.clone(),
                        warning,
                    });
                    continue;
                },
            };

            if let Ok(order) = storage.load_order_from_history(uuid).await {
                vec.push(order);
                continue;
            }

            let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).map_to_mm(OrdersHistoryError::InternalError)?;
            if order.order_type == "Maker" {
                let maybe_order_mutex = ordermatch_ctx.maker_orders_ctx.lock().get_order(&uuid);
                if let Some(maker_order_mutex) = maybe_order_mutex {
                    let maker_order = maker_order_mutex.lock().await.clone();
                    vec.push(Order::Maker(maker_order));
                }
                continue;
            }

            let taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
            if let Some(taker_order) = taker_orders.get(&uuid) {
                vec.push(Order::Taker(taker_order.to_owned()));
            }
        }
        vec
    } else {
        vec![]
    };

    Ok(OrdersHistoryResponse {
        orders: db_result.orders,
        details: rpc_orders,
        found_records: db_result.total_count,
        warnings,
    })
}

/// The legacy `orders_history_by_filter`: decodes the inline body as the filter, calls
/// [`orders_history_by_filter_core`] and answers `{"result": {"orders": ..., "details": ..., "found_records": ...,
/// "warnings": ...}}`.
pub async fn orders_history_by_filter(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let filter: MyOrdersFilter = try_s!(json::from_value(req));
    legacy_result(orders_history_by_filter_core(ctx, filter).await)
}

#[derive(Deserialize)]
pub struct CancelOrderReq {
    pub(crate) uuid: Uuid,
}

/// The failures of `cancel_order`. The `Display` text of `UUIDNotFound` is the text the legacy surface answers
/// ([`cancel_order_rpc`]).
#[derive(Debug, Deserialize, Serialize, SerializeErrorType, Display)]
#[serde(tag = "error_type", content = "error_data")]
pub enum CancelOrderError {
    #[display(fmt = "Cannot retrieve order match context.")]
    CannotRetrieveOrderMatchContext,
    #[display(fmt = "Order {} is being matched now, can't cancel", uuid)]
    OrderBeingMatched { uuid: Uuid },
    #[display(fmt = "Order with uuid {} is not found", uuid)]
    UUIDNotFound { uuid: Uuid },
}

impl HttpStatusCode for CancelOrderError {
    fn status_code(&self) -> StatusCode {
        match self {
            CancelOrderError::CannotRetrieveOrderMatchContext => StatusCode::INTERNAL_SERVER_ERROR,
            CancelOrderError::OrderBeingMatched { .. } | CancelOrderError::UUIDNotFound { .. } => {
                StatusCode::BAD_REQUEST
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CancelOrderResponse {
    pub(crate) result: String,
}

pub async fn cancel_order(ctx: MmArc, req: CancelOrderReq) -> Result<CancelOrderResponse, MmError<CancelOrderError>> {
    let ordermatch_ctx = match OrdermatchContext::from_ctx(&ctx) {
        Ok(x) => x,
        Err(_) => return MmError::err(CancelOrderError::CannotRetrieveOrderMatchContext),
    };
    if let Some(answer) = cancel_own_maker_order(&ctx, &ordermatch_ctx, req.uuid).await {
        return answer;
    }

    let mut taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
    match taker_orders.entry(req.uuid) {
        Entry::Occupied(order) => {
            if !order.get().is_cancellable() {
                return MmError::err(CancelOrderError::OrderBeingMatched { uuid: req.uuid });
            }
            let order = order.remove();
            delete_my_taker_order(ctx, order, TakerOrderCancellationReason::Cancelled)
                .compat()
                .await
                .ok();
            return Ok(CancelOrderResponse {
                result: "success".to_string(),
            });
        },
        Entry::Vacant(_) => (),
    }
    drop(taker_orders);

    // The order may have been converted from taker to maker between the two looks above: the conversion holds the taker
    // orders until the order is among the maker orders.
    match cancel_own_maker_order(&ctx, &ordermatch_ctx, req.uuid).await {
        Some(answer) => answer,
        None => MmError::err(CancelOrderError::UUIDNotFound { uuid: req.uuid }),
    }
}

/// The part of [`cancel_order`] for the own maker orders: the answer of the request, or `None` if the order `uuid` is
/// not among them.
async fn cancel_own_maker_order(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    uuid: Uuid,
) -> Option<Result<CancelOrderResponse, MmError<CancelOrderError>>> {
    let order_mutex = ordermatch_ctx.maker_orders_ctx.lock().get_order(&uuid)?;
    let cancelled = {
        let order = order_mutex.lock().await;
        if !order.is_cancellable() {
            return Some(MmError::err(CancelOrderError::OrderBeingMatched { uuid }));
        }
        // This checks that the order hasn't been removed by another process
        let cancelled = RemovedMakerOrder::take_out(ordermatch_ctx, &order);
        if cancelled.is_some() {
            maker_order_cancelled_p2p_notify(ctx.clone(), &order);
        }
        cancelled
    };
    if let Some(cancelled) = cancelled {
        cancelled.delete(ctx, MakerOrderCancellationReason::Cancelled).await;
    }
    Some(Ok(CancelOrderResponse {
        result: "success".to_string(),
    }))
}

/// The typed core of `cancel_order` for the versioned surface: [`cancel_order`] with the success reduced to its content,
/// the string `"success"` (the legacy surface answers it as `{"result": "success"}` through [`CancelOrderResponse`]).
pub async fn cancel_order_core(ctx: MmArc, req: CancelOrderReq) -> Result<String, MmError<CancelOrderError>> {
    cancel_order(ctx, req).await.map(|response| response.result)
}

/// The legacy `cancel_order`: decodes the inline body, calls [`cancel_order`] and answers `{"result": "success"}`.
/// An unknown UUID answers HTTP 404 with the body `{"error": "Order with uuid <uuid> is not found"}`.
pub async fn cancel_order_rpc(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: CancelOrderReq = try_s!(json::from_value(req));
    match cancel_order(ctx, req).await {
        Ok(response) => legacy_bare_body(&response),
        Err(error) => match error.get_inner() {
            CancelOrderError::UUIDNotFound { .. } => legacy_error_body(404, error.get_inner()),
            CancelOrderError::CannotRetrieveOrderMatchContext | CancelOrderError::OrderBeingMatched { .. } => {
                Err(legacy_error(error))
            },
        },
    }
}

#[derive(Serialize)]
pub(crate) struct MakerOrderForMyOrdersRpc<'a> {
    #[serde(flatten)]
    pub(crate) order: MakerOrderForRpc<'a>,
    pub(crate) cancellable: bool,
    pub(crate) available_amount: RenderedDecimal,
    /// `true` for an own order that is paused now; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) paused: Option<bool>,
    /// Why the order is paused, by the last judgement; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) paused_reason: Option<String>,
}

impl MakerOrderForMyOrdersRpc<'_> {
    fn with_paused(mut self, reason: Option<String>) -> Self {
        self.paused = reason.as_ref().map(|_| true);
        self.paused_reason = reason;
        self
    }

    fn with_published_min(mut self, published_min: Option<&MmNumber>) -> Self {
        self.order = self.order.with_published_min(published_min);
        self
    }
}

impl<'a> From<&'a MakerOrder> for MakerOrderForMyOrdersRpc<'a> {
    fn from(order: &'a MakerOrder) -> MakerOrderForMyOrdersRpc<'a> {
        MakerOrderForMyOrdersRpc {
            order: order.into(),
            cancellable: order.is_cancellable(),
            available_amount: order.available_amount_rendered(),
            paused: None,
            paused_reason: None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TakerMatchForRpc<'a> {
    pub(crate) reserved: MakerReservedForRpc<'a>,
    pub(crate) connect: TakerConnectForRpc<'a>,
    pub(crate) connected: Option<MakerConnectedForRpc<'a>>,
    pub(crate) last_updated: u64,
}

#[allow(clippy::needless_borrow)]
impl<'a> From<&'a TakerMatch> for TakerMatchForRpc<'a> {
    fn from(taker_match: &'a TakerMatch) -> TakerMatchForRpc<'a> {
        TakerMatchForRpc {
            reserved: (&taker_match.reserved).into(),
            connect: (&taker_match.connect).into(),
            connected: taker_match.connected.as_ref().map(|connected| connected.into()),
            last_updated: 0,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TakerOrderForRpc<'a> {
    pub(crate) created_at: u64,
    pub(crate) request: TakerRequestForRpc<'a>,
    pub(crate) matches: HashMap<Uuid, TakerMatchForRpc<'a>>,
    pub(crate) order_type: &'a OrderType,
    pub(crate) cancellable: bool,
    pub(crate) base_orderbook_ticker: &'a Option<String>,
    pub(crate) rel_orderbook_ticker: &'a Option<String>,
}

#[allow(clippy::needless_borrow)]
impl<'a> From<&'a TakerOrder> for TakerOrderForRpc<'a> {
    fn from(order: &'a TakerOrder) -> TakerOrderForRpc<'a> {
        TakerOrderForRpc {
            created_at: order.created_at,
            request: (&order.request).into(),
            matches: order
                .matches
                .iter()
                .map(|(uuid, taker_match)| (*uuid, taker_match.into()))
                .collect(),
            cancellable: order.is_cancellable(),
            order_type: &order.order_type,
            base_orderbook_ticker: &order.base_orderbook_ticker,
            rel_orderbook_ticker: &order.rel_orderbook_ticker,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", content = "order")]
pub(crate) enum OrderForRpc<'a> {
    Maker(MakerOrderForRpc<'a>),
    Taker(TakerOrderForRpc<'a>),
}

/// The answer of `my_orders`: the active maker and taker orders of this node, by UUID. The legacy surface answers it
/// as `{"result": {"maker_orders": ..., "taker_orders": ...}}` ([`my_orders`]).
pub struct MyOrdersRpcResponse {
    pub(crate) maker_orders: HashMap<Uuid, MakerOrder>,
    pub(crate) taker_orders: HashMap<Uuid, TakerOrder>,
    /// The maker orders that are paused now, each with the reason.
    pub(crate) paused: HashMap<Uuid, String>,
    /// The minimum volumes of the maker orders that are published with another one than their own.
    pub(crate) published_mins: HashMap<Uuid, MmNumber>,
}

impl serde::Serialize for MyOrdersRpcResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// The members are in the wire order: `maker_orders`, then `taker_orders`.
        #[derive(Serialize)]
        struct MyOrders<'a> {
            maker_orders: HashMap<&'a Uuid, MakerOrderForMyOrdersRpc<'a>>,
            taker_orders: HashMap<&'a Uuid, TakerOrderForRpc<'a>>,
        }

        serde::Serialize::serialize(
            &MyOrders {
                maker_orders: self
                    .maker_orders
                    .iter()
                    .map(|(uuid, order)| {
                        (
                            uuid,
                            MakerOrderForMyOrdersRpc::from(order)
                                .with_paused(self.paused.get(uuid).cloned())
                                .with_published_min(self.published_mins.get(uuid)),
                        )
                    })
                    .collect(),
                taker_orders: self
                    .taker_orders
                    .iter()
                    .map(|(uuid, order)| (uuid, TakerOrderForRpc::from(order)))
                    .collect(),
            },
            serializer,
        )
    }
}

/// The request of `my_orders`: it takes no members. Any object (members are ignored) and, through the versioned
/// dispatcher, an absent or `null` `params` decode to it.
#[derive(Deserialize)]
pub struct MyOrdersRequest {}

/// The typed core of `my_orders`: the active maker and taker orders of this node. The request has no members.
///
/// # Errors
///
/// A [`MyOrdersRpcError`] when the node's order-matching context cannot be obtained.
pub async fn my_orders_core(
    ctx: MmArc,
    _req: MyOrdersRequest,
) -> Result<MyOrdersRpcResponse, MmError<MyOrdersRpcError>> {
    let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).map_to_mm(MyOrdersRpcError::InternalError)?;
    // Both lists are copied with the taker orders locked: an order that is being converted from taker to maker, which is
    // done under that lock, is in exactly one of them. The lock is released before the locks of the maker orders are
    // waited for, so a slow negotiation does not hold up the taker orders.
    let (taker_orders, my_maker_orders) = {
        let taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
        let maker_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();
        (taker_orders.clone(), maker_orders)
    };
    let mut maker_orders = HashMap::with_capacity(my_maker_orders.len());
    let mut paused = HashMap::new();
    let mut published_mins = HashMap::new();
    for (uuid, order_mutex) in my_maker_orders.iter() {
        let order = order_mutex.lock().await.clone();
        if let Some(reason) = paused_reason(&ordermatch_ctx, &order) {
            paused.insert(*uuid, reason);
        }
        if let Some(published_min) = published_min_base_vol(&ordermatch_ctx, &order) {
            published_mins.insert(*uuid, published_min);
        }
        maker_orders.insert(*uuid, order);
    }
    Ok(MyOrdersRpcResponse {
        maker_orders,
        taker_orders,
        paused,
        published_mins,
    })
}

/// The legacy `my_orders`: calls [`my_orders_core`] and answers `{"result": {"maker_orders": ..., "taker_orders":
/// ...}}`.
pub async fn my_orders(ctx: MmArc) -> Result<Response<Vec<u8>>, String> {
    legacy_result(my_orders_core(ctx, MyOrdersRequest {}).await)
}

pub fn my_maker_orders_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("ORDERS").join("MY").join("MAKER") }

pub(crate) fn my_taker_orders_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("ORDERS").join("MY").join("TAKER") }

pub(crate) fn my_orders_history_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("ORDERS").join("MY").join("HISTORY") }

pub fn my_maker_order_file_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf {
    my_maker_orders_dir(ctx).join(format!("{}.json", uuid))
}

pub(crate) fn my_taker_order_file_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf {
    my_taker_orders_dir(ctx).join(format!("{}.json", uuid))
}

pub(crate) fn my_order_history_file_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf {
    my_orders_history_dir(ctx).join(format!("{}.json", uuid))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HistoricalOrder {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_base_vol: Option<MmNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_base_vol: Option<MmNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) price: Option<MmNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conf_settings: Option<OrderConfirmationsSettings>,
}

/// Restores the saved active orders. An order of a pair this build cannot trade is restored like any other, so
/// `my_orders` lists it and `cancel_order` removes it, but it is marked so that it is never announced or matched,
/// and one INFO line names it (CRD ch.60 R60.6.5). No coin is active here, so the coins configuration decides
/// ([`untradable_pair_by_conf`]). The coins of such an order are among the coins the kick-start needs, as those of
/// any other restored order.
///
/// An order with both a maker and a taker record was being converted from taker to maker when the node stopped. The
/// maker record decides alone: it is restored or dropped like any other, the taker record is deleted, and the history
/// of a restored order is completed. Only a conversion gives a maker order the UUID of a taker order, and it writes
/// the maker record completely before it touches the taker record.
pub async fn orders_kick_start(ctx: &MmArc) -> Result<HashSet<String>, String> {
    let mut coins = HashSet::new();
    let ordermatch_ctx = try_s!(OrdermatchContext::from_ctx(ctx));

    let storage = MyOrdersStorage::new(ctx.clone());
    let saved_maker_orders = try_s!(storage.load_active_maker_orders().await);
    let saved_taker_orders = try_s!(storage.load_active_taker_orders().await);

    let maker_uuids: HashSet<Uuid> = saved_maker_orders.iter().map(|order| order.uuid).collect();
    let (converted_orders, saved_taker_orders): (Vec<_>, Vec<_>) = saved_taker_orders
        .into_iter()
        .partition(|order| maker_uuids.contains(&order.request.uuid));
    let converted_uuids: HashSet<Uuid> = converted_orders.iter().map(|order| order.request.uuid).collect();
    for uuid in &converted_uuids {
        log::info!(
            "Order {} has a maker and a taker record: the taker record is deleted and not restored",
            id_for_log(uuid)
        );
        if !delete_active_taker_order_with_retry(ctx, *uuid).await {
            ordermatch_ctx
                .taker_conversions
                .lock()
                .add_leftover(*uuid, ActiveRecord::Taker, now_ms());
        }
    }

    // CRD ch.12 R7c item 1: a stored active record whose removal the history already records is not restored.
    let skip_cancelled = maker_restore_skips_cancelled(ctx);
    for order in saved_maker_orders {
        if skip_cancelled {
            if let Some(status) = removal_recorded_in_history(&storage, &order).await {
                log::warn!(
                    "Not restoring the stored active record of maker order {}: the history records its removal \
                     (status {})",
                    order.uuid,
                    status
                );
                if let Err(e) = storage.delete_active_maker_order(order.uuid).await {
                    log::warn!(
                        "Deleting the stale active record of maker order {} failed: {}",
                        id_for_log(&order.uuid),
                        e
                    );
                }
                continue;
            }
        }
        let untradable = ordermatch_ctx.keep_untradable_saved_order(ctx, "Maker", &order.uuid, &order.base, &order.rel);
        coins.insert(order.base.clone());
        coins.insert(order.rel.clone());
        if order.save_in_history && converted_uuids.contains(&order.uuid) {
            complete_conversion_in_history(&storage, order.uuid).await;
        }
        let order_arc = Arc::new(AsyncMutex::new(order.clone()));
        ordermatch_ctx.maker_orders_ctx.lock().add_order(&order, order_arc);
        // The coins are not active yet: the minimum trading volume is applied to the order once they are.
        ordermatch_ctx.saved_floor_pending.lock().insert(order.uuid);
        if untradable {
            // No balance is ever read for it, so it starts no watch.
            continue;
        }
        // CRD ch.60 R60.4.6 item 4: the watch of the base coin starts unseeded, no balance is read here.
        start_maker_balance_watch(ctx, &ordermatch_ctx, &order.base, None);
    }

    let mut taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
    for order in saved_taker_orders {
        let request = &order.request;
        ordermatch_ctx.keep_untradable_saved_order(ctx, "Taker", &request.uuid, &request.base, &request.rel);
        coins.insert(order.request.base.clone());
        coins.insert(order.request.rel.clone());
        taker_orders.insert(order.request.uuid, order);
    }
    Ok(coins)
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum CancelBy {
    /// All orders of current node
    All,
    /// All orders of specific pair
    Pair { base: String, rel: String },
    /// All orders using the coin ticker as base or rel
    Coin { ticker: String },
}

pub async fn cancel_orders_by(ctx: &MmArc, cancel_by: CancelBy) -> Result<(Vec<Uuid>, Vec<Uuid>), String> {
    let mut cancelled = vec![];
    let mut cancelled_maker_orders: Vec<RemovedMakerOrder> = vec![];
    let mut cancelled_taker_orders = vec![];
    let mut currently_matching = vec![];

    let ordermatch_ctx = try_s!(OrdermatchContext::from_ctx(ctx));
    // The taker orders are locked before the maker orders are copied: an order that is being converted from taker to
    // maker, which is done with the taker orders locked, is in one of the two.
    let mut taker_orders = ordermatch_ctx.my_taker_orders.lock().await;
    let maker_orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();

    // `$order` is the locked order. A cancelled order leaves the container, and its cancellation is announced,
    // while its lock is held; the deletion from storage runs after the loop with no order lock held (CRD ch.12
    // R7a).
    macro_rules! cancel_maker_if_true {
        ($e: expr, $uuid: ident, $order: ident) => {
            if $e {
                if $order.is_cancellable() {
                    // This checks that the order hasn't been removed by another process
                    if let Some(removed) = RemovedMakerOrder::take_out(&ordermatch_ctx, &$order) {
                        maker_order_cancelled_p2p_notify(ctx.clone(), &$order);
                        cancelled_maker_orders.push(removed);
                    }
                    cancelled.push($uuid);
                } else {
                    currently_matching.push($uuid);
                }
            }
        };
    }

    macro_rules! cancel_taker_if_true {
        ($e: expr, $uuid: ident, $order: ident) => {
            if $e {
                if $order.is_cancellable() {
                    cancelled_taker_orders.push($order);
                    cancelled.push($uuid);
                    None
                } else {
                    currently_matching.push($uuid);
                    Some(($uuid, $order))
                }
            } else {
                Some(($uuid, $order))
            }
        };
    }

    match cancel_by {
        CancelBy::All => {
            for (uuid, order) in maker_orders.iter() {
                let uuid = *uuid;
                let order = order.lock().await;
                cancel_maker_if_true!(true, uuid, order);
            }
            *taker_orders = taker_orders
                .drain()
                .filter_map(|(uuid, order)| cancel_taker_if_true!(true, uuid, order))
                .collect();
        },
        CancelBy::Pair { base, rel } => {
            for (uuid, order) in maker_orders.iter() {
                let uuid = *uuid;
                let order = order.lock().await;
                cancel_maker_if_true!(order.base == base && order.rel == rel, uuid, order);
            }
            *taker_orders = taker_orders
                .drain()
                .filter_map(|(uuid, order)| {
                    cancel_taker_if_true!(order.request.base == base && order.request.rel == rel, uuid, order)
                })
                .collect();
        },
        CancelBy::Coin { ticker } => {
            for (uuid, order) in maker_orders.iter() {
                let uuid = *uuid;
                let order = order.lock().await;
                cancel_maker_if_true!(order.base == ticker || order.rel == ticker, uuid, order);
            }
            *taker_orders = taker_orders
                .drain()
                .filter_map(|(uuid, order)| {
                    cancel_taker_if_true!(order.request.base == ticker || order.request.rel == ticker, uuid, order)
                })
                .collect();
        },
    };
    for order in cancelled_maker_orders {
        order.delete(ctx, MakerOrderCancellationReason::Cancelled).await;
    }
    for order in cancelled_taker_orders {
        delete_my_taker_order(ctx.clone(), order, TakerOrderCancellationReason::Cancelled)
            .compat()
            .await
            .ok();
    }
    Ok((cancelled, currently_matching))
}

pub async fn cancel_all_orders(
    ctx: MmArc,
    cancel_by: CancelBy,
) -> Result<CancelAllOrdersResponse, MmError<CancelAllOrdersError>> {
    cancel_orders_by(&ctx, cancel_by)
        .await
        .map(|(cancelled, currently_matching)| CancelAllOrdersResponse {
            cancelled,
            currently_matching,
        })
        .map_to_mm(CancelAllOrdersError::InternalError)
}

/// The typed core of `cancel_all_orders` for the versioned surface: [`cancel_all_orders`] with the request struct.
pub async fn cancel_all_orders_core(
    ctx: MmArc,
    req: CancelAllOrdersReq,
) -> Result<CancelAllOrdersResponse, MmError<CancelAllOrdersError>> {
    cancel_all_orders(ctx, req.cancel_by).await
}

/// The legacy `cancel_all_orders`: decodes `cancel_by` from the inline body, calls [`cancel_all_orders`] and answers
/// `{"result": {"cancelled": [...], "currently_matching": [...]}}`.
pub async fn cancel_all_orders_rpc(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let cancel_by: CancelBy = try_s!(json::from_value(req["cancel_by"].clone()));
    legacy_result(cancel_all_orders(ctx, cancel_by).await)
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod heap_release_tests {
    use super::*;

    #[test]
    fn test_parse_statm_rss_bytes() {
        // size resident shared text lib data dt
        assert_eq!(
            parse_statm_rss_bytes("5000 1234 300 10 0 900 0\n", 4096),
            Some(1234 * 4096)
        );
        assert_eq!(parse_statm_rss_bytes("5000 0 0 0 0 0 0", 4096), Some(0));
        assert_eq!(parse_statm_rss_bytes("", 4096), None);
        assert_eq!(parse_statm_rss_bytes("5000", 4096), None);
        assert_eq!(parse_statm_rss_bytes("5000 abc 1", 4096), None);
        assert_eq!(parse_statm_rss_bytes("5000 -3 1", 4096), None);
        assert_eq!(parse_statm_rss_bytes("5000 18446744073709551615 1", 4096), None);
    }

    #[test]
    fn test_current_rss_bytes_is_readable_and_release_freed_heap_does_not_panic() {
        assert!(current_rss_bytes().is_some_and(|rss| rss > 0));
        release_freed_heap();
    }
}
