//! # Purpose
//!
//! The pause of a maker's orders when the wallet's chain of unconfirmed transactions has no room for any of them
//! (maintainer decisions of 2026-12-14 and 2026-12-15, Reloaded-original; the rule and the measurement are in
//! `coins::utxo::chain_room`). An own maker order has room when the maker would accept a request for its minimum volume
//! now. An order-book pair whose judged orders all have no room is paused: no keep-alive, so peers drop its orders,
//! which stay saved. It is announced again in full once an order of it has room.
//!
//! # Public exports
//!
//! - [`ChainPause`] — the last judgement and the paused order-book pairs, kept in the `OrdermatchContext`.
//! - [`refresh_chain_pause`] — the judgement, a step of the check loop.
//! - [`add_new_maker_order`] — a new order with the judgement made for it.
//! - [`pair_is_paused`] — the answer for this pause and the evidence pause together; [`paused_reason`] — that for an
//!   order, with the reason of the claim fee (`claim_fee_minimum`) or of a keep after a failed read
//!   (`failed_read_keep`).
//!
//! # Invariants
//!
//! - A coin is judged again only after a change: of its chain (`MmCoin::unconfirmed_chain_changed`), of its locked
//!   amounts, or of the own orders that send from it or their minimum volumes. A judgement whose outputs could not be
//!   listed is made again at the next pass.
//! - No lock is held across a request.
//! - One INFO line per change of a pair's state.
//! - A paused order is never cancelled.

use super::*;
use crate::mm2::lp_swap::get_locked_amount;
use coins::{ChainRoomAsk, ChainRoomRefusal, ChainRoomState};
use common::custom_futures::FutureTimerExt;
use futures::future::join_all;
use std::collections::BTreeMap;

/// The longest the judgement of one coin may hold up a round of the check loop. A coin that takes longer keeps its last
/// judgement and is judged at the next pass.
#[cfg(not(test))]
const JUDGE_TIMEOUT_SECS: f64 = 10.;
#[cfg(test)]
const JUDGE_TIMEOUT_SECS: f64 = 1.;

/// The last judgement of one coin.
#[derive(Debug)]
struct JudgedCoin {
    locked: BigDecimal,
    /// What was asked, ascending, each with its answer.
    asks: BTreeMap<ChainRoomAsk, Result<(), ChainRoomRefusal>>,
    /// The state of the judgement, `None` when it has to be made again.
    state: Option<ChainRoomState>,
}

/// The last judgement of one own maker order.
#[derive(Debug)]
struct JudgedOrder {
    alb_pair: AlbOrderedOrderbookPair,
    /// Why the order has no room, `None` when it has.
    no_room: Option<ChainRoomRefusal>,
}

/// The last judgement of the own maker orders and the order-book pairs whose keep-alives are skipped for it.
#[derive(Debug, Default)]
pub(crate) struct ChainPause {
    /// By ticker.
    coins: HashMap<String, JudgedCoin>,
    orders: HashMap<Uuid, JudgedOrder>,
    /// The pairs none of whose judged orders has room, each with the refusal of the order that needs the least.
    paused_pairs: BTreeMap<AlbOrderedOrderbookPair, ChainRoomRefusal>,
    /// The pairs that left the pause since the last round of the check loop, which announces their orders again.
    left: HashSet<AlbOrderedOrderbookPair>,
    /// The INFO lines logged since the node started, in order.
    #[cfg(test)]
    lines: Vec<String>,
}

impl ChainPause {
    /// Whether the keep-alive of the order-book pair `alb_pair` is skipped for this pause.
    pub(crate) fn is_pair_paused(&self, alb_pair: &str) -> bool { self.paused_pairs.contains_key(alb_pair) }

    /// Why the order `uuid` of the pair `alb_pair` is shown as paused: it has no room itself, or it was not judged yet
    /// and its pair is paused.
    fn reason(&self, alb_pair: &str, uuid: &Uuid) -> Option<String> {
        let own = self.orders.get(uuid).and_then(|judged| judged.no_room.as_ref());
        own.or_else(|| self.paused_pairs.get(alb_pair))
            .map(ChainRoomRefusal::to_string)
    }

    /// Forgets the orders that are gone and sets the paused pairs by the judged orders that are left; logs the one INFO
    /// line of each change.
    fn update_pairs(&mut self, maker_orders: &MakerOrdersContext) {
        self.orders.retain(|uuid, _| maker_orders.contains_key(uuid));
        let mut with_room = HashSet::new();
        let mut paused_pairs: BTreeMap<AlbOrderedOrderbookPair, ChainRoomRefusal> = BTreeMap::new();
        for judged in self.orders.values() {
            let Some(refusal) = &judged.no_room else {
                with_room.insert(judged.alb_pair.clone());
                continue;
            };
            let least = paused_pairs
                .entry(judged.alb_pair.clone())
                .or_insert_with(|| refusal.clone());
            if (refusal.count, &refusal.ticker) < (least.count, &least.ticker) {
                *least = refusal.clone();
            }
        }
        paused_pairs.retain(|alb_pair, _| !with_room.contains(alb_pair));

        let before = std::mem::replace(&mut self.paused_pairs, paused_pairs);
        let mut lines = Vec::new();
        for (alb_pair, refusal) in &self.paused_pairs {
            if !before.contains_key(alb_pair) {
                self.left.remove(alb_pair);
                lines.push(paused_line(alb_pair, refusal));
            }
        }
        for alb_pair in before.into_keys() {
            if !self.paused_pairs.contains_key(&alb_pair) {
                // A pair can also leave because its judged orders are gone; there is nothing to say then.
                if with_room.contains(&alb_pair) {
                    lines.push(resumed_line(&alb_pair));
                }
                self.left.insert(alb_pair);
            }
        }
        for line in lines {
            log::info!("{}", line);
            #[cfg(test)]
            self.lines.push(line);
        }
    }

    /// The INFO lines logged since the node started.
    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<String> { self.lines.clone() }
}

/// The pair as the lines name it: `BASE/REL`, in the order of the order-book pair, which holds both directions.
fn pair_name(alb_pair: &str) -> String { alb_pair.replacen(':', "/", 1) }

/// The INFO line of a pair whose orders are paused.
fn paused_line(alb_pair: &str, refusal: &ChainRoomRefusal) -> String {
    format!(
        "{}: no order has room ({}); its orders are paused",
        pair_name(alb_pair),
        refusal
    )
}

/// The INFO line of a pair whose orders are resumed.
fn resumed_line(alb_pair: &str) -> String {
    format!(
        "{}: an order has room again; its orders are resumed",
        pair_name(alb_pair)
    )
}

/// Whether the order-book pair `alb_pair` is paused, for either cause: its keep-alive is skipped and its orders are not
/// announced.
#[cfg_attr(test, mockable)]
pub(crate) fn pair_is_paused(ordermatch_ctx: &OrdermatchContext, alb_pair: &str) -> bool {
    let no_evidence = ordermatch_ctx.evidence_pause.lock().is_pair_paused(alb_pair);
    no_evidence || ordermatch_ctx.chain_pause.lock().is_pair_paused(alb_pair)
}

/// Why the own maker order is shown as paused, by the last judgements and without a request: the not-ready texts of its
/// coins when its pair is paused for them, the refusal when its pair has no order with room or the order itself has
/// none, and the text of an order that its volume and the claim fee hold back (`claim_fee_minimum`), or else that of an
/// order kept after a failed read of its volume (`failed_read_keep`), joined by `"; "`. `None` for an order that is not
/// paused.
pub(crate) fn paused_reason(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) -> Option<String> {
    let alb_pair = order_pair(order);
    let not_ready = ordermatch_ctx
        .evidence_pause
        .lock()
        .reason(&alb_pair, &order.base, &order.rel);
    let no_room = ordermatch_ctx.chain_pause.lock().reason(&alb_pair, &order.uuid);
    let held_back = claim_fee_minimum::held_back_reason(ordermatch_ctx, order)
        .or_else(|| failed_read_keep::kept_reason(ordermatch_ctx, &order.uuid));
    let reasons: Vec<String> = [not_ready, no_room, held_back].into_iter().flatten().collect();
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Adds a new maker order to the own orders together with the judgement made for it (`no_room`), in one step, so that no
/// pass sees the order without it. Its pair is paused when none of the pair's judged orders has room, this one included,
/// and leaves the pause when this one has.
///
/// `order` is the locked state of `order_arc`: the caller holds that lock until it has announced the order, so that a
/// cancellation, which takes it too, is announced after it.
pub(crate) fn add_new_maker_order(
    ordermatch_ctx: &OrdermatchContext,
    order: &MakerOrder,
    order_arc: Arc<AsyncMutex<MakerOrder>>,
    no_room: Option<ChainRoomRefusal>,
) {
    let mut pause = ordermatch_ctx.chain_pause.lock();
    let mut maker_orders = ordermatch_ctx.maker_orders_ctx.lock();
    maker_orders.add_order(order, order_arc);
    let alb_pair = order_pair(order);
    pause.orders.insert(order.uuid, JudgedOrder { alb_pair, no_room });
    pause.update_pairs(&maker_orders);
}

/// What the running swaps still have to pay from the coin.
#[cfg_attr(test, mockable)]
pub(crate) fn locked_of(ctx: &MmArc, ticker: &str) -> BigDecimal { get_locked_amount(ctx, ticker).to_decimal() }

/// Judges the coin for `asks`, unless nothing changed since its last judgement.
async fn judge_coin(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    ticker: &str,
    coin: &MmCoinEnum,
    asks: BTreeSet<ChainRoomAsk>,
) {
    let locked = locked_of(ctx, ticker);
    let last_state = ordermatch_ctx
        .chain_pause
        .lock()
        .coins
        .get(ticker)
        .filter(|last| last.locked == locked && last.asks.keys().eq(asks.iter()))
        .and_then(|last| last.state.clone());
    let judged = async {
        if let Some(last_state) = last_state {
            if !coin.unconfirmed_chain_changed(last_state).await {
                return None;
            }
        }
        let asks: Vec<ChainRoomAsk> = asks.into_iter().collect();
        let judgement = coin.unconfirmed_chain_rooms(asks.clone(), locked.clone()).await;
        Some(JudgedCoin {
            locked,
            asks: asks.into_iter().zip(judgement.answers).collect(),
            state: judgement.state,
        })
    };
    if let Ok(Some(judged)) = Box::pin(judged).timeout_secs(JUDGE_TIMEOUT_SECS).await {
        ordermatch_ctx
            .chain_pause
            .lock()
            .coins
            .insert(ticker.to_owned(), judged);
    }
}

/// Judges the room of the own maker orders `own_orders` by the coins that changed since their last judgement, each coin
/// once for all its orders and all coins at the same time, and sets the paused pairs. An order one of whose coins is not
/// in `coins` (not active) or whose pair cannot trade is not judged. Returns the pairs that left the pause since the
/// last pass; their orders have to be announced again.
pub(crate) async fn refresh_chain_pause(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    own_orders: &[OwnOrder],
    coins: &HashMap<String, MmCoinEnum>,
) -> HashSet<AlbOrderedOrderbookPair> {
    // The asks of each order, its maker coin's first, and of each coin.
    let mut order_asks: Vec<(&OwnOrder, Vec<(&str, ChainRoomAsk)>)> = Vec::new();
    let mut coin_asks: HashMap<&str, (&MmCoinEnum, BTreeSet<ChainRoomAsk>)> = HashMap::new();
    for own in own_orders {
        let (Some(base), Some(rel)) = (coins.get(&own.base), coins.get(&own.rel)) else {
            continue;
        };
        if ordermatch_ctx.order_is_untradable(ctx, "Maker", &own.uuid, base, rel) {
            continue;
        }
        let mut asks = Vec::new();
        for leg in maker_swap_legs(base, rel, &own.min_base_vol) {
            if leg.places == 0 {
                continue;
            }
            let ask = ChainRoomAsk {
                places: leg.places,
                amount: leg.amount,
            };
            let ticker = leg.coin.ticker();
            let (_, of_coin) = coin_asks.entry(ticker).or_insert_with(|| (leg.coin, BTreeSet::new()));
            of_coin.insert(ask.clone());
            asks.push((ticker, ask));
        }
        order_asks.push((own, asks));
    }
    let judged_tickers: HashSet<String> = coin_asks.keys().map(|ticker| (*ticker).to_owned()).collect();

    join_all(
        coin_asks
            .into_iter()
            .map(|(ticker, (coin, asks))| judge_coin(ctx, ordermatch_ctx, ticker, coin, asks)),
    )
    .await;

    let mut pause = ordermatch_ctx.chain_pause.lock();
    pause.coins.retain(|ticker, _| judged_tickers.contains(ticker));
    for own in own_orders {
        pause.orders.remove(&own.uuid);
    }
    for (own, asks) in order_asks {
        let answers: Vec<Option<&Result<(), ChainRoomRefusal>>> = asks
            .iter()
            .map(|(ticker, ask)| pause.coins.get(*ticker).and_then(|coin| coin.asks.get(ask)))
            .collect();
        let no_room = answers
            .iter()
            .flatten()
            .find_map(|answer| answer.as_ref().err().cloned());
        // Without an answer of every coin (a judgement that took too long) and without a refusal it is not judged.
        if no_room.is_some() || answers.iter().all(Option::is_some) {
            let alb_pair = own.alb_pair.clone();
            pause.orders.insert(own.uuid, JudgedOrder { alb_pair, no_room });
        }
    }
    let maker_orders = ordermatch_ctx.maker_orders_ctx.lock();
    pause.update_pairs(&maker_orders);
    std::mem::take(&mut pause.left)
}
