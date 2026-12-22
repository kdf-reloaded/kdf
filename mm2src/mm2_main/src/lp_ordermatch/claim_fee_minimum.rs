//! # Purpose
//!
//! The least volume of the own maker orders (plan `swap-minimum-for-claim-fee`): the claim of a swap pays its fee out of
//! the claimed value, so an order whose volume is only a few times that fee is not worth a swap. A coin has a limit, a
//! multiple of its claim fee (`MmCoin::claim_fee_limit`), that follows the fee while the order is open. An order whose
//! available volume is below the limit is hidden, any other is published with a minimum volume of at least the limit.
//!
//! # Public exports
//!
//! - [`ClaimFeeMinimum`]: the limits of the coins and what was last published for each own order, kept in the
//!   `OrdermatchContext`.
//! - [`OrderFacts`]: what the rule needs of an order.
//! - [`note_coins`], [`note_coin`], [`note_request_readings`]: tell the state which coins have a limit, and what a
//!   request has read of it. The first two do not await; the third is called before the order's lock is taken.
//! - [`judge_created`], [`judge_updated`]: what a created or an updated message of an own order becomes.
//! - [`hold_missing_order`], [`is_held_back`], [`is_not_announced_by_the_round`]: which orders the announcements skip.
//! - [`admits_request`]: whether a taker's request can match an own order.
//! - [`keeps_after_failed_read`]: whether an order whose volume could not be read stays without being cancelled.
//! - [`held_back_reason`], [`published_min_base_vol`]: what the RPC answers show.
//! - [`refresh_limits`], [`bring_orders_in_line`]: the step of the check loop.
//! - [`order_claim_fee_limit`], [`OrderClaimFeeLimit`], [`maker_min_for_check`]: the limit of a request that places or
//!   updates an order, which refuses a new order below it (part 1 of the plan), and the minimum volume the pre-trade
//!   check of CRD ch.60 R60.6.7 sees under it.
//!
//! # Invariants
//!
//! - `min_base_vol` of an order is never changed for the limit, neither in memory nor in the storage.
//! - A hidden order is not cancelled: it keeps its uuid and its key, no message about it is sent, and it is not among the
//!   recently cancelled ones, so peers take it back when it is announced again.
//! - The lock of the state is never held across an await, and no other lock is taken while it is held; the lines are
//!   logged after it is released. It may be taken while another lock is held.
//! - A coin has to be noted before the view of its orders is asked for: a coin the state does not know has no limit.
//! - The limits are lowered only by a reading that is half of the known one or less, and an order follows a moved limit
//!   at most every 30 minutes, so an order near the limit does not appear and disappear.
//!
//! # Known limits
//!
//! When the hidden order was the maker's last one on the pair, the pair is no longer advertised. A peer with per-pair
//! liveness drops it after its timeout; a peer without that keeps the old copy as long as it hears from the maker. Its
//! request then gets no answer.

use super::evidence_pause::PAUSE_JUDGE_TIMEOUT_SECS;
use super::*;
use crate::mm2::lp_swap::display_amounts::{display_rounded_up, display_truncated};
use coins::claim_fee_limit::{node_claim_fee_multiple, ClaimFeeLimit, ClaimFeeLimitSource};
use common::custom_futures::FutureTimerExt;
use common::log::id_for_log;
use futures::future::join_all;
use std::collections::{BTreeMap, HashSet};

const MINUTE_MS: u64 = 60 * 1000;
/// The age at which the limit of a coin is read again.
const READING_AGE_MS: u64 = 30 * MINUTE_MS;
/// The least time between two changes of one order that a moved limit causes.
pub(crate) const ORDER_PACE_MS: u64 = 30 * MINUTE_MS;
/// How long the orders of a coin wait for the first reading of its limit.
pub(crate) const WAITING_ENDS_MS: u64 = 30 * MINUTE_MS;
/// How long a limit from a real estimate is kept while the server says that it has none.
pub(crate) const ESTIMATE_KEPT_MS: u64 = 120 * MINUTE_MS;
/// Why an order that [`keeps_after_failed_read`] keeps is not announced, as the RPC answers show it.
const FAILED_READ_REASON: &str = "not announced yet: its volume could not be read; it is tried again";
/// The decimals of a volume in a text.
const TEXT_DECIMALS: u8 = 8;

/// The limit of one coin.
#[derive(Debug)]
struct CoinLimit {
    /// The effective limit, `None` until the first reading.
    limit: Option<MmNumber>,
    /// When the server last answered a reading that can lower the limit.
    read_at: Option<u64>,
    /// When the server last had an estimate.
    estimated_at: Option<u64>,
    /// Since when own orders wait for the first reading.
    waiting_since: u64,
    /// Whether the wait for the first reading has ended without one: until there is one the coin has no limit.
    waiting_ended: bool,
}

/// What the rule needs of an own maker order.
#[derive(Clone, Debug)]
pub(crate) struct OrderFacts {
    base: String,
    rel: String,
    available: MmNumber,
    price: MmNumber,
    /// The minimum volume of the user or the default one.
    own_min: MmNumber,
}

impl From<&MakerOrder> for OrderFacts {
    fn from(order: &MakerOrder) -> OrderFacts {
        OrderFacts {
            base: order.base.clone(),
            rel: order.rel.clone(),
            available: order.available_amount(),
            price: order.price.clone(),
            own_min: order.min_base_vol.clone(),
        }
    }
}

/// How an order is to be shown under the limits known now.
#[derive(Clone, Debug, PartialEq)]
enum View {
    /// The limit of `coin` applies and is not known yet.
    Waiting { coin: String },
    /// The available volume is below `least`, in the base coin `base`, which the claim fee of `coin` asks for.
    Hidden {
        coin: String,
        base: String,
        least: MmNumber,
    },
    /// With this minimum volume.
    Published(MmNumber),
}

impl View {
    /// Whether both show the order in the same way; the amounts of a hidden order do not count.
    fn same_as(&self, other: &View) -> bool {
        match (self, other) {
            (View::Waiting { .. }, View::Waiting { .. }) | (View::Hidden { .. }, View::Hidden { .. }) => true,
            (View::Published(one), View::Published(another)) => one == another,
            _ => false,
        }
    }

    /// Why the order is not announced, `None` for one that is.
    fn reason(&self) -> Option<String> {
        match self {
            View::Waiting { coin } => Some(format!(
                "{coin}: the claim fee is not known yet; the order is announced once it is"
            )),
            View::Hidden { coin, base, least } => Some(format!(
                "{coin}: the order is hidden, its volume is below the least one for the claim fee, {} {base} now",
                volume_text(least)
            )),
            View::Published(_) => None,
        }
    }
}

/// What was last published for an own order.
#[derive(Clone, Debug, PartialEq)]
enum Shown {
    /// With this minimum volume.
    Published(MmNumber),
    /// Hidden or waiting.
    HeldBack(View),
    /// It was hidden or waiting and no longer is; the step for the missing own orders announces it.
    ToAnnounce,
}

impl Shown {
    fn agrees_with(&self, view: &View) -> bool {
        match self {
            Shown::Published(min) => matches!(view, View::Published(wanted) if wanted == min),
            Shown::HeldBack(held) => held.same_as(view),
            Shown::ToAnnounce => matches!(view, View::Published(_)),
        }
    }

    fn is_hidden(&self) -> bool { matches!(self, Shown::HeldBack(View::Hidden { .. })) }
}

/// What was last published for an own order, and why.
#[derive(Debug)]
struct OrderRecord {
    shown: Shown,
    /// When a moved limit last changed [`OrderRecord::shown`].
    limit_changed_at: Option<u64>,
    /// The order as it was when it was last judged: tells a change of the order from a moved limit.
    facts: OrderFacts,
}

/// What an updated message of an own order becomes.
#[derive(Debug, PartialEq)]
pub(crate) enum UpdateVerdict {
    /// The message is sent. `last_min` is the minimum volume peers know.
    Send { min: MmNumber, last_min: MmNumber },
    /// The order is taken out of the order book and nothing is sent.
    Hide,
    /// Nothing is sent: peers do not hold the order.
    Skip,
}

/// What a round of the check loop does with an own order.
#[derive(Debug, PartialEq)]
enum RoundVerdict {
    Nothing,
    /// Its published minimum volume is to be replaced.
    Update,
    Hide,
}

enum LogLine {
    Info(String),
    Warn(String),
}

/// The limits of the coins of the own maker orders and what was last published for each of these orders.
#[derive(Default)]
pub(crate) struct ClaimFeeMinimum {
    /// By ticker; `None` for a coin without a limit.
    coins: HashMap<String, Option<CoinLimit>>,
    orders: HashMap<Uuid, OrderRecord>,
    /// The orders left to the step for the missing own orders whose announcement failed because their volume could not
    /// be read, and was logged once; an order leaves the set once it is announced, held back again or gone.
    failed_reads: HashSet<Uuid>,
    /// The lines to log once the lock is released.
    pending_lines: Vec<LogLine>,
    /// The lines logged since the node started, in order.
    #[cfg(test)]
    lines: Vec<String>,
    /// How far the clock of the state is ahead of the computer's.
    #[cfg(test)]
    pub(crate) clock_ahead_ms: u64,
}

impl ClaimFeeMinimum {
    fn now(&self) -> u64 {
        #[cfg(test)]
        return now_ms() + self.clock_ahead_ms;
        #[cfg(not(test))]
        now_ms()
    }

    /// The lines logged since the node started.
    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<String> { self.lines.clone() }

    /// The known limit of `ticker`.
    pub(crate) fn limit_of(&self, ticker: &str) -> Option<MmNumber> { self.coins.get(ticker)?.as_ref()?.limit.clone() }

    /// Whether the state holds a record of the order.
    #[cfg(test)]
    pub(crate) fn has_record(&self, uuid: &Uuid) -> bool { self.orders.contains_key(uuid) }

    fn take_lines(&mut self) -> Vec<LogLine> {
        let lines = std::mem::take(&mut self.pending_lines);
        #[cfg(test)]
        self.lines.extend(lines.iter().map(|line| match line {
            LogLine::Info(line) | LogLine::Warn(line) => line.clone(),
        }));
        lines
    }

    /// Records whether a limit applies to `ticker`. A coin that has one waits for its first reading from now on.
    fn note_coin(&mut self, ticker: &str, applies: bool, now: u64) {
        let known = self.coins.entry(ticker.to_owned()).or_default();
        if !applies {
            *known = None;
        } else if known.is_none() {
            *known = Some(CoinLimit {
                limit: None,
                read_at: None,
                estimated_at: None,
                waiting_since: now,
                waiting_ended: false,
            });
        }
    }

    /// Whether the limit of `ticker` is to be read: it is not known, or its last reading is old.
    fn is_reading_due(&self, ticker: &str, now: u64) -> bool {
        let Some(Some(coin)) = self.coins.get(ticker) else {
            return false;
        };
        let old = |read_at: u64| now.saturating_sub(read_at) >= READING_AGE_MS;
        coin.limit.is_none() || coin.read_at.is_none_or(old)
    }

    /// The effective limit after a reading. A higher one replaces the known limit at once, one of half of it or less
    /// replaces it too, any other changes nothing.
    ///
    /// Without an estimate of the server the reading is that of the default rate. It is taken when no limit is known,
    /// and when the last real estimate is two hours old. The default rate read through the scope of a request may stand
    /// for a missing estimate, so it never lowers a known limit, and the next round reads the limit itself.
    fn note_reading(&mut self, ticker: &str, reading: ClaimFeeLimit, now: u64) {
        let Some(Some(coin)) = self.coins.get_mut(ticker) else {
            return;
        };
        let ClaimFeeLimit { limit: read, source } = reading;
        let may_lower = match source {
            ClaimFeeLimitSource::Estimate => {
                coin.read_at = Some(now);
                coin.estimated_at = Some(now);
                true
            },
            ClaimFeeLimitSource::NoEstimate => {
                coin.read_at = Some(now);
                let recent = |estimated_at: u64| now.saturating_sub(estimated_at) < ESTIMATE_KEPT_MS;
                !coin.estimated_at.is_some_and(recent)
            },
            ClaimFeeLimitSource::DefaultOrEstimate => false,
        };
        let replaces = match &coin.limit {
            None => true,
            Some(known) => read > *known || (may_lower && &read * &MmNumber::from(2) <= *known),
        };
        if !replaces {
            return;
        }
        let known = coin.limit.replace(read.clone());
        let known = known.map_or_else(
            || "not known before".to_owned(),
            |known| format!("{} before", volume_text(&known)),
        );
        self.pending_lines.push(LogLine::Info(format!(
            "{ticker}: the least volume of a maker order for the claim fee is now {}, {known}",
            volume_text(&read)
        )));
    }

    /// Ends the wait of a coin whose limit could not be read for [`WAITING_ENDS_MS`]. The wait of a coin that is not
    /// among `used` starts again when an order needs it.
    fn end_waiting(&mut self, used: &BTreeMap<&String, &MmCoinEnum>, now: u64) {
        for (ticker, coin) in self.coins.iter_mut() {
            let Some(coin) = coin.as_mut().filter(|coin| coin.limit.is_none()) else {
                continue;
            };
            if !used.contains_key(&ticker) {
                coin.waiting_since = now;
                coin.waiting_ended = false;
            } else if !coin.waiting_ended && now.saturating_sub(coin.waiting_since) >= WAITING_ENDS_MS {
                coin.waiting_ended = true;
                self.pending_lines.push(LogLine::Warn(format!(
                    "{ticker}: the claim fee could not be read for {} minutes; the maker orders of the coin are \
                     announced with their own minimum volumes until it can be",
                    WAITING_ENDS_MS / MINUTE_MS
                )));
            }
        }
    }

    /// How the order is to be shown: waiting when the limit of one of its coins is not known yet; hidden when its
    /// available volume is below the larger of the base coin's limit and the rel coin's limit divided by the price;
    /// otherwise published with that amount as the least minimum volume.
    fn view(&self, facts: &OrderFacts) -> View {
        let mut least: Option<(MmNumber, &String)> = None;
        for (ticker, is_rel) in [(&facts.base, false), (&facts.rel, true)] {
            let Some(Some(coin)) = self.coins.get(ticker) else {
                continue;
            };
            let limit = match &coin.limit {
                // A price is never zero; the amount of such an order says nothing about its rel volume.
                Some(_) if is_rel && facts.price <= MmNumber::from(0) => continue,
                Some(limit) if is_rel => limit / &facts.price,
                Some(limit) => limit.clone(),
                None if coin.waiting_ended => continue,
                None => return View::Waiting { coin: ticker.clone() },
            };
            if least.as_ref().is_none_or(|(least, _)| limit > *least) {
                least = Some((limit, ticker));
            }
        }
        match least {
            Some((least, coin)) if facts.available < least => View::Hidden {
                coin: coin.clone(),
                base: facts.base.clone(),
                least,
            },
            Some((least, _)) if least > facts.own_min => View::Published(least),
            _ => View::Published(facts.own_min.clone()),
        }
    }

    /// Whether the order, shown otherwise than `view` now, changes because a limit moved: the order as it was judged
    /// last would be shown in the same way under the limits known now. The end of waiting is not such a change.
    fn is_limit_caused(&self, record: &OrderRecord, view: &View) -> bool {
        if record.shown.agrees_with(view) {
            return false;
        }
        let of_the_last_facts = self.view(&record.facts);
        match (&record.shown, view) {
            (Shown::HeldBack(View::Waiting { .. }), _) => false,
            // With which minimum volume a hidden order is published does not matter here.
            (Shown::HeldBack(_), View::Published(_)) => matches!(of_the_last_facts, View::Published(_)),
            _ => of_the_last_facts.same_as(view),
        }
    }

    /// Whether a change of the order to `view` has to wait for the pace of the changes that moved limits cause.
    fn is_held_by_pace(&self, record: &OrderRecord, view: &View, now: u64) -> bool {
        let recent = |changed_at: u64| now.saturating_sub(changed_at) < ORDER_PACE_MS;
        self.is_limit_caused(record, view) && record.limit_changed_at.is_some_and(recent)
    }

    /// Records what is shown of the order from now on, `view` being its view.
    fn record(&mut self, uuid: Uuid, facts: &OrderFacts, view: &View, shown: Shown, now: u64) {
        if shown != Shown::ToAnnounce {
            self.failed_reads.remove(&uuid);
        }
        let last = self.orders.get(&uuid);
        let was_hidden = last.is_some_and(|last| last.shown.is_hidden());
        let limit_changed_at = match last {
            Some(last) if self.is_limit_caused(last, view) => Some(now),
            Some(last) => last.limit_changed_at,
            None => None,
        };
        let line = match (&shown, was_hidden) {
            (Shown::HeldBack(View::Hidden { least, base, coin }), false) => Some(format!(
                "Maker order {} is hidden: its volume is below {} {base}, the least one for the claim fee of {coin}",
                id_for_log(&uuid),
                volume_text(least)
            )),
            (shown, true) if !shown.is_hidden() => Some(format!(
                "Maker order {} is no longer hidden: its volume is not below the least one for the claim fee",
                id_for_log(&uuid)
            )),
            _ => None,
        };
        self.pending_lines.extend(line.map(LogLine::Info));
        self.orders.insert(uuid, OrderRecord {
            shown,
            limit_changed_at,
            facts: facts.clone(),
        });
    }

    /// The minimum volume of a created message of the order, `None` when the order is not to be announced.
    fn created(&mut self, uuid: Uuid, facts: &OrderFacts, now: u64) -> Option<MmNumber> {
        let view = self.view(facts);
        match &view {
            View::Published(min) => {
                self.record(uuid, facts, &view, Shown::Published(min.clone()), now);
                Some(min.clone())
            },
            held => {
                self.record(uuid, facts, &view, Shown::HeldBack(held.clone()), now);
                None
            },
        }
    }

    fn updated(&mut self, uuid: Uuid, facts: &OrderFacts, now: u64) -> UpdateVerdict {
        let view = self.view(facts);
        // What peers know of the order: nothing is recorded for one that was not announced by this node yet.
        let last_min = match self.orders.get(&uuid).map(|record| &record.shown) {
            None => Some(facts.own_min.clone()),
            Some(Shown::Published(min)) => Some(min.clone()),
            Some(Shown::HeldBack(_) | Shown::ToAnnounce) => None,
        };
        match (view, last_min) {
            (View::Published(min), Some(last_min)) => {
                if self.orders.contains_key(&uuid) {
                    self.record(
                        uuid,
                        facts,
                        &View::Published(min.clone()),
                        Shown::Published(min.clone()),
                        now,
                    );
                }
                UpdateVerdict::Send { min, last_min }
            },
            (view @ View::Published(_), None) => {
                self.show_again(uuid, facts, &view, now);
                UpdateVerdict::Skip
            },
            (held, last_min) => {
                self.record(uuid, facts, &held, Shown::HeldBack(held.clone()), now);
                match last_min {
                    Some(_) => UpdateVerdict::Hide,
                    None => UpdateVerdict::Skip,
                }
            },
        }
    }

    /// Leaves an order that was hidden or waiting, and is to be published, to the step for the missing own orders,
    /// unless the pace holds the change back.
    fn show_again(&mut self, uuid: Uuid, facts: &OrderFacts, view: &View, now: u64) {
        let held = self
            .orders
            .get(&uuid)
            .is_some_and(|record| self.is_held_by_pace(record, view, now));
        if !held {
            self.record(uuid, facts, view, Shown::ToAnnounce, now);
        }
    }

    fn in_round(&mut self, uuid: Uuid, facts: &OrderFacts, now: u64) -> RoundVerdict {
        let view = self.view(facts);
        // An order without a record was not announced yet: the step for the missing own orders judges it.
        let Some(record) = self.orders.get(&uuid) else {
            return RoundVerdict::Nothing;
        };
        if self.is_held_by_pace(record, &view, now) {
            return RoundVerdict::Nothing;
        }
        let is_published = matches!(record.shown, Shown::Published(_));
        let agrees = record.shown.agrees_with(&view);
        match (&view, is_published) {
            (View::Published(_), true) if !agrees => RoundVerdict::Update,
            (View::Published(min), true) => {
                self.record(uuid, facts, &view, Shown::Published(min.clone()), now);
                RoundVerdict::Nothing
            },
            (View::Published(_), false) => {
                self.show_again(uuid, facts, &view, now);
                RoundVerdict::Nothing
            },
            (held, _) => {
                self.record(uuid, facts, &view, Shown::HeldBack(held.clone()), now);
                match is_published {
                    true => RoundVerdict::Hide,
                    false => RoundVerdict::Nothing,
                }
            },
        }
    }

    /// Whether the order, which is not in the own order book, stays out of it; an order that has to is recorded so.
    fn holds_missing(&mut self, uuid: Uuid, facts: &OrderFacts, now: u64) -> bool {
        if self.is_held_back(&uuid) {
            return true;
        }
        match self.view(facts) {
            View::Published(_) => false,
            held => {
                self.record(uuid, facts, &held, Shown::HeldBack(held.clone()), now);
                true
            },
        }
    }

    fn is_held_back(&self, uuid: &Uuid) -> bool {
        matches!(
            self.orders.get(uuid).map(|record| &record.shown),
            Some(Shown::HeldBack(_))
        )
    }

    /// Whether a limit applies to a coin of the order.
    fn applies_to(&self, base: &str, rel: &str) -> bool {
        [base, rel]
            .iter()
            .any(|ticker| matches!(self.coins.get(*ticker), Some(Some(_))))
    }
}

/// `volume` for a text, rounded up.
fn volume_text(volume: &MmNumber) -> String { display_rounded_up(&volume.to_decimal(), TEXT_DECIMALS).to_string() }

/// Runs `with` on the state and logs the lines it leaves once the lock is released.
fn with_state<R>(ordermatch_ctx: &OrdermatchContext, with: impl FnOnce(&mut ClaimFeeMinimum, u64) -> R) -> R {
    let (result, lines) = {
        let mut state = ordermatch_ctx.claim_fee_minimum.lock();
        let now = state.now();
        let result = with(&mut state, now);
        (result, state.take_lines())
    };
    for line in lines {
        match line {
            LogLine::Info(line) => log::info!("{}", line),
            LogLine::Warn(line) => log::warn!("{}", line),
        }
    }
    result
}

/// The node's multiple, `None` when the node checks no order for the claim fee at all (`pre_trade_spend_check` is off).
fn node_multiple(ctx: &MmArc) -> Option<u64> {
    pre_trade_spend_check_enabled(ctx).then(|| node_claim_fee_multiple(&ctx.conf).0)
}

fn limit_applies(ctx: &MmArc, coin: &MmCoinEnum) -> bool {
    node_multiple(ctx).is_some_and(|multiple| coin.claim_fee_limit_applies(multiple))
}

/// Tells the state which of `coins` have a limit. No request is sent.
pub(crate) fn note_coins(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, coins: [&MmCoinEnum; 2]) {
    let coins = coins.map(|coin| (coin.ticker(), limit_applies(ctx, coin)));
    with_state(ordermatch_ctx, |state, now| {
        for (ticker, applies) in coins {
            state.note_coin(ticker, applies, now);
        }
    });
}

/// [`note_coins`] for one coin. No request is sent.
pub(crate) fn note_coin(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, coin: &MmCoinEnum) {
    let applies = limit_applies(ctx, coin);
    with_state(ordermatch_ctx, |state, now| {
        state.note_coin(coin.ticker(), applies, now)
    });
}

/// Reads the limits of the two coins of an order inside the fee scope of the request that places or updates it, which
/// has read the fees already. A limit that cannot be read does not refuse the request.
pub(crate) async fn note_request_readings(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, coins: [&MmCoinEnum; 2]) {
    note_coins(ctx, ordermatch_ctx, coins);
    let Some(multiple) = node_multiple(ctx) else {
        return;
    };
    for coin in coins {
        let reading = coin.claim_fee_limit(multiple).await;
        note_answer(ordermatch_ctx, coin.ticker(), reading.ok().flatten());
    }
}

/// The limit of a request that places or updates an own order (plan `swap-minimum-for-claim-fee`, part 1): the least
/// base volume of the order for the claim fee of its coins, and the leg that sets it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OrderClaimFeeLimit {
    /// The larger of the base coin's limit and the rel coin's limit divided by the price.
    least: MmNumber,
    /// The coin of the leg that sets [`OrderClaimFeeLimit::least`].
    coin: String,
    decimals: u8,
    /// That coin's own limit, in that coin.
    coin_limit: MmNumber,
    /// The price of the order when the rel leg sets the limit.
    rel_price: Option<MmNumber>,
}

impl OrderClaimFeeLimit {
    /// The least base volume.
    pub(crate) fn least(&self) -> &MmNumber { &self.least }

    /// Refuses a base `volume` below the limit with the data and rounding of the volume-too-low refusal of CRD
    /// ch.60 R60.6.7 item 4, but with its own text: the coin of the leg that sets the limit, the volume of that leg
    /// truncated and that coin's own limit rounded up, at the coin's decimals. For the rel leg the volume is the base
    /// volume times the price and the threshold the rel coin's own limit, so no second rounding enters.
    ///
    /// # Errors
    ///
    /// [`SpendSafetyError::BelowClaimFeeLimit`] when `volume` is below the limit.
    pub(crate) fn check_volume(&self, volume: &MmNumber) -> Result<(), SpendSafetyError> {
        if *volume >= self.least {
            return Ok(());
        }
        let leg_volume = match &self.rel_price {
            Some(price) => volume * price,
            None => volume.clone(),
        };
        Err(SpendSafetyError::BelowClaimFeeLimit {
            coin: self.coin.clone(),
            volume: display_truncated(&leg_volume.to_decimal(), self.decimals),
            threshold: display_rounded_up(&self.coin_limit.to_decimal(), self.decimals),
        })
    }
}

/// The limit of a request that places or updates an own order at `price`, `None` when `pre_trade_spend_check` is off,
/// when no limit applies to either coin, and when the price is one the order builder refuses (its refusal comes first).
///
/// Each coin with a limit reads it inside the fee scope of the request, which has read or will read the coin's fee for
/// its other checks, so the reading costs no further node request (CRD ch.60 R60.6.7 item 8). The reading is noted in the
/// state as [`note_request_readings`] notes it, and the coin's limit is the larger of the reading and the state's
/// effective limit after it. A server without an estimate is no error: the reading is that of the default rate, or the
/// known limit stays. Called before any lock of the order is taken.
///
/// # Errors
///
/// [`SpendSafetyError::EstimateUnavailable`] when the limit of a coin cannot be read (CRD ch.60 R60.6.7 item 6), and
/// [`SpendSafetyError::Internal`] when the node's order state cannot be had.
pub(crate) async fn order_claim_fee_limit(
    ctx: &MmArc,
    base: &MmCoinEnum,
    rel: &MmCoinEnum,
    price: &MmNumber,
) -> Result<Option<OrderClaimFeeLimit>, SpendSafetyError> {
    let Some(multiple) = node_multiple(ctx) else {
        return Ok(None);
    };
    let legs =
        [(base, false), (rel, true)].map(|(coin, is_rel)| (coin, is_rel, coin.claim_fee_limit_applies(multiple)));
    if legs.iter().all(|(_, _, applies)| !applies) || validate_price(price.clone()).is_err() {
        return Ok(None);
    }
    let ordermatch_ctx = OrdermatchContext::from_ctx(ctx).map_err(SpendSafetyError::Internal)?;
    note_coins(ctx, &ordermatch_ctx, [base, rel]);
    let mut order_limit: Option<OrderClaimFeeLimit> = None;
    for (coin, is_rel, applies) in legs {
        if !applies {
            continue;
        }
        let ticker = coin.ticker();
        let reading = coin
            .claim_fee_limit(multiple)
            .await
            .map_err(|e| SpendSafetyError::EstimateUnavailable {
                coin: ticker.to_owned(),
                error: e.to_string(),
            })?;
        let Some(reading) = reading else {
            continue;
        };
        let read = reading.limit.clone();
        note_answer(&ordermatch_ctx, ticker, Some(reading));
        let known = ordermatch_ctx.claim_fee_minimum.lock().limit_of(ticker);
        let coin_limit = match known {
            Some(known) if known > read => known,
            _ => read,
        };
        let least = if is_rel {
            &coin_limit / price
        } else {
            coin_limit.clone()
        };
        if order_limit.as_ref().is_none_or(|larger| least > larger.least) {
            order_limit = Some(OrderClaimFeeLimit {
                least,
                coin: ticker.to_owned(),
                decimals: coin.decimals(),
                coin_limit,
                rel_price: is_rel.then(|| price.clone()),
            });
        }
    }
    Ok(order_limit)
}

/// The minimum volume that the pre-trade check of CRD ch.60 R60.6.7 sees for a maker order under `limit` (the
/// maintainer's decision of 2026-12-21: where a limit applies, the check compares the effective minimum): the larger of
/// the order's own minimum (`own`, `None` for the default of R60.4.2 step 3) and the limit. Without a limit, and for an
/// own minimum that the order builder refuses anyway, `own` as it is, so the check and the builder answer as without a
/// limit.
///
/// The default minimum of R60.6.8 is not raised to the limit in the order: the effective minimum, which is published,
/// already meets the plan's rule (the larger of that default and the limit, without its factor 10) and follows the fee,
/// while a stored default would keep the limit of the moment the order was placed.
pub(crate) fn maker_min_for_check(
    base: &MmCoinEnum,
    rel: &MmCoinEnum,
    price: &MmNumber,
    own: Option<MmNumber>,
    limit: Option<&OrderClaimFeeLimit>,
) -> Option<MmNumber> {
    let Some(limit) = limit else {
        return own;
    };
    match validate_and_get_min_vol(
        base.min_trading_vol(),
        rel.min_trading_vol(),
        own.clone(),
        price.clone(),
    ) {
        Ok(own_or_default) => Some(own_or_default.max(limit.least.clone())),
        Err(_) => own,
    }
}

/// Records the answer of a reading of `ticker`'s limit, `None` when there was none.
fn note_answer(ordermatch_ctx: &OrdermatchContext, ticker: &str, reading: Option<ClaimFeeLimit>) {
    match reading {
        Some(reading) => {
            log::debug!("{ticker}: the claim fee limit was read, {:?}", reading.source);
            with_state(ordermatch_ctx, |state, now| state.note_reading(ticker, reading, now));
        },
        None => log::debug!("{ticker}: no claim fee limit was read"),
    }
}

/// Judges an own order that is to be announced in full: the minimum volume of the created message, or `None` when the
/// order is hidden or waiting, and then is not announced.
pub(crate) fn judge_created(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) -> Option<MmNumber> {
    with_state(ordermatch_ctx, |state, now| {
        state.created(order.uuid, &OrderFacts::from(order), now)
    })
}

/// Judges an own order whose change is to be announced.
pub(crate) fn judge_updated(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) -> UpdateVerdict {
    with_state(ordermatch_ctx, |state, now| {
        state.updated(order.uuid, &OrderFacts::from(order), now)
    })
}

/// Whether an own order that is not in the own order book stays out of it because it is hidden or waiting.
pub(crate) fn hold_missing_order(ordermatch_ctx: &OrdermatchContext, uuid: Uuid, facts: &OrderFacts) -> bool {
    with_state(ordermatch_ctx, |state, now| state.holds_missing(uuid, facts, now))
}

/// Whether the order was hidden, or left waiting, when it was last judged.
pub(crate) fn is_held_back(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) -> bool {
    ordermatch_ctx.claim_fee_minimum.lock().is_held_back(uuid)
}

/// Whether the check loop must not announce the order: it is hidden or waiting, or it no longer is and the step for the
/// missing own orders announces it, after a look at the balance.
pub(crate) fn is_not_announced_by_the_round(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) -> bool {
    let state = ordermatch_ctx.claim_fee_minimum.lock();
    let shown = state.orders.get(uuid).map(|record| &record.shown);
    matches!(shown, Some(Shown::HeldBack(_) | Shown::ToAnnounce))
}

/// Whether a request for `base_amount` can match the order: it is neither hidden nor waiting, it is not left to the step
/// for the missing own orders to be announced again (a peer may still hold an old copy of it), and the amount is not
/// below its effective minimum volume.
pub(crate) fn admits_request(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder, base_amount: &MmNumber) -> bool {
    let state = ordermatch_ctx.claim_fee_minimum.lock();
    let shown = state.orders.get(&order.uuid).map(|record| &record.shown);
    !matches!(shown, Some(Shown::HeldBack(_) | Shown::ToAnnounce))
        && matches!(state.view(&OrderFacts::from(order)), View::Published(min) if *base_amount >= min)
}

/// Why the order is not announced, `None` when it is not held back by this module: from what was recorded for the
/// order (an order whose volume could not be read since it was to be announced included), or, for one that was not
/// judged yet, from the limits known now.
pub(crate) fn held_back_reason(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) -> Option<String> {
    let state = ordermatch_ctx.claim_fee_minimum.lock();
    match state.orders.get(&order.uuid).map(|record| &record.shown) {
        Some(Shown::HeldBack(held)) => held.reason(),
        Some(Shown::ToAnnounce) if state.failed_reads.contains(&order.uuid) => Some(FAILED_READ_REASON.to_owned()),
        Some(Shown::Published(_) | Shown::ToAnnounce) => None,
        None => state.view(&OrderFacts::from(order)).reason(),
    }
}

/// The minimum volume the order is published with when it is not its own one.
pub(crate) fn published_min_base_vol(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) -> Option<MmNumber> {
    let state = ordermatch_ctx.claim_fee_minimum.lock();
    let published = match state.orders.get(&order.uuid).map(|record| &record.shown) {
        Some(Shown::Published(min)) => min.clone(),
        Some(Shown::HeldBack(_)) => return None,
        Some(Shown::ToAnnounce) | None => match state.view(&OrderFacts::from(order)) {
            View::Published(min) => min,
            _ => return None,
        },
    };
    (published != order.min_base_vol).then_some(published)
}

/// Forgets an order that left the own orders.
pub(crate) fn forget_order(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) {
    let mut state = ordermatch_ctx.claim_fee_minimum.lock();
    state.orders.remove(uuid);
    state.failed_reads.remove(uuid);
}

/// Whether an order that this module held back, and that the step for the missing own orders was to announce, stays as
/// it is although its volume could not be read (the fee or the balance): it is not cancelled for that, it stays out of
/// the order book, and the step tries again on its next pass. The first failure of an order is logged once. `false`
/// for any other order, which the step treats as without this module.
pub(crate) fn keeps_after_failed_read(ordermatch_ctx: &OrdermatchContext, uuid: Uuid) -> bool {
    with_state(ordermatch_ctx, |state, _| {
        let to_announce = state
            .orders
            .get(&uuid)
            .is_some_and(|record| record.shown == Shown::ToAnnounce);
        if to_announce && state.failed_reads.insert(uuid) {
            state.pending_lines.push(LogLine::Warn(format!(
                "Maker order {} is not announced yet: its volume could not be read; it is tried again",
                id_for_log(&uuid)
            )));
        }
        to_announce
    })
}

/// Takes an own order out of the own order book without a message to peers, and drops a message of the order that still
/// waits in the maker outbox. Peers learn it from the next keep-alive, whose pair root has changed. Call it with the
/// order's lock held.
pub(crate) fn hide_order(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) {
    hide_my_order(ctx, order.uuid);
    ordermatch_ctx
        .maker_outbox
        .outboxes
        .lock()
        .discard(&maker_pubkey_hex(ctx, order.p2p_keypair()), &order.uuid);
}

/// The first half of the step of the check loop: reads the limit of every active coin of the own maker orders (`coins`)
/// whose limit is not known or whose last reading is old, all at the same time and each for at most
/// [`PAUSE_JUDGE_TIMEOUT_SECS`], and ends the wait of a coin that could not be read for too long. A coin that does not
/// answer keeps its limit and is asked again in the next round.
pub(crate) async fn refresh_limits(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    coins: &HashMap<String, MmCoinEnum>,
) {
    let coins: BTreeMap<&String, &MmCoinEnum> = coins.iter().collect();
    let multiple = node_multiple(ctx);
    let applies: Vec<(&String, bool)> = coins
        .iter()
        .map(|(ticker, coin)| (*ticker, limit_applies(ctx, coin)))
        .collect();
    let due: Vec<&String> = with_state(ordermatch_ctx, |state, now| {
        for (ticker, applies) in &applies {
            state.note_coin(ticker, *applies, now);
        }
        coins
            .keys()
            .copied()
            .filter(|ticker| state.is_reading_due(ticker, now))
            .collect()
    });
    if let Some(multiple) = multiple {
        let readings = join_all(due.iter().map(|ticker| {
            coins[ticker]
                .claim_fee_limit(multiple)
                .timeout_secs(PAUSE_JUDGE_TIMEOUT_SECS)
        }));
        for (ticker, reading) in due.iter().zip(readings.await) {
            let reading = reading.ok().and_then(|reading| reading.ok()).flatten();
            note_answer(ordermatch_ctx, ticker, reading);
        }
    }
    with_state(ordermatch_ctx, |state, now| state.end_waiting(&coins, now));
}

/// The second half of the step: brings each own order in line whose view differs from what was last published. An order
/// that is to be hidden is, one that is to have another minimum volume gets an update, and one that is no longer hidden
/// or waiting is only recorded so: the step for the missing own orders announces it, after its look at the balance.
///
/// Left alone: an order with ongoing matches, one whose pair cannot trade, and one whose pair is paused for another
/// cause.
pub(crate) async fn bring_orders_in_line(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    own_orders: &[OwnOrder],
    coins: &HashMap<String, MmCoinEnum>,
) {
    // The recorded orders are taken before the own orders are looked at, so none that is added meanwhile is forgotten.
    let recorded: Vec<Uuid> = ordermatch_ctx.claim_fee_minimum.lock().orders.keys().copied().collect();
    let gone: Vec<Uuid> = {
        let maker_orders = ordermatch_ctx.maker_orders_ctx.lock();
        recorded
            .into_iter()
            .filter(|uuid| !maker_orders.contains_key(uuid))
            .collect()
    };
    for uuid in gone {
        forget_order(ordermatch_ctx, &uuid);
    }

    for own in own_orders {
        if !ordermatch_ctx.claim_fee_minimum.lock().applies_to(&own.base, &own.rel) {
            continue;
        }
        let (Some(base_coin), Some(rel_coin)) = (coins.get(&own.base), coins.get(&own.rel)) else {
            continue;
        };
        if ordermatch_ctx.order_is_untradable(ctx, "Maker", &own.uuid, base_coin, rel_coin)
            || own_order_is_paused(ordermatch_ctx, &own.alb_pair, &own.base, &own.rel)
        {
            continue;
        }
        let order = own.order.lock().await;
        if order.has_ongoing_matches() || !ordermatch_ctx.maker_orders_ctx.lock().contains_key(&own.uuid) {
            continue;
        }
        let facts = OrderFacts::from(&*order);
        match with_state(ordermatch_ctx, |state, now| state.in_round(own.uuid, &facts, now)) {
            RoundVerdict::Nothing => {},
            RoundVerdict::Hide => hide_order(ctx, ordermatch_ctx, &order),
            // The message gets the effective minimum volume, which is recorded then.
            RoundVerdict::Update => {
                log::debug!(
                    "Maker order {}: its published minimum volume changes",
                    id_for_log(&own.uuid)
                );
                let message = new_protocol::MakerOrderUpdated::new(own.uuid);
                maker_order_updated_p2p_notify(ctx.clone(), &order, message);
            },
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::ClaimFeeLimitSource::{DefaultOrEstimate, Estimate, NoEstimate};
    use super::*;

    const HOUR_MS: u64 = 60 * MINUTE_MS;

    fn amount(amount: &str) -> MmNumber { MmNumber::from(amount.parse::<BigDecimal>().unwrap()) }

    fn read(state: &mut ClaimFeeMinimum, ticker: &str, limit: &str, source: ClaimFeeLimitSource, now: u64) {
        let limit = amount(limit);
        state.note_reading(ticker, ClaimFeeLimit { limit, source }, now);
    }

    /// A state in which the coins of `limits` have a limit, known where one is given, and every other coin has none.
    fn state_with(limits: &[(&str, Option<&str>)]) -> ClaimFeeMinimum {
        let mut state = ClaimFeeMinimum::default();
        for (ticker, limit) in limits {
            state.note_coin(ticker, true, 0);
            if let Some(limit) = limit {
                read(&mut state, ticker, limit, Estimate, 0);
            }
        }
        state
    }

    fn facts(available: &str, price: &str, own_min: &str) -> OrderFacts {
        OrderFacts {
            base: "BASE".to_owned(),
            rel: "REL".to_owned(),
            available: amount(available),
            price: amount(price),
            own_min: amount(own_min),
        }
    }

    fn published(min: &str) -> View { View::Published(amount(min)) }

    fn hidden(coin: &str, least: &str) -> View {
        View::Hidden {
            coin: coin.to_owned(),
            base: "BASE".to_owned(),
            least: amount(least),
        }
    }

    /// Test 2: a higher reading replaces the limit at once, a lower one only at half of it or less.
    #[test]
    fn the_limit_goes_up_at_once_and_down_only_at_a_half() {
        let mut state = state_with(&[("BASE", Some("10"))]);
        for (reading, effective) in [
            ("10.00000001", "10.00000001"),
            ("20", "20"),
            ("19.99999999", "20"),
            ("10.00000001", "20"),
            ("10", "10"),
            ("5.1", "10"),
            ("1", "1"),
        ] {
            read(&mut state, "BASE", reading, Estimate, 0);
            assert_eq!(state.limit_of("BASE"), Some(amount(effective)), "{reading}");
        }
        // One line per change, the first reading included.
        let lines = state.take_lines().len();
        assert_eq!(lines, 5, "{:?}", state.lines());
        assert_eq!(state.lines()[..2], [
            "BASE: the least volume of a maker order for the claim fee is now 10, not known before",
            "BASE: the least volume of a maker order for the claim fee is now 10.00000001, 10 before",
        ]);
    }

    /// Test 6c: what a server without an estimate, and a default rate from the scope of a request, may change.
    #[test]
    fn no_estimate_and_the_default_of_a_request_do_not_lower_a_known_limit() {
        // After a high reading: kept for two hours after the last real estimate, whatever comes between.
        let mut state = state_with(&[("BASE", Some("100"))]);
        for now in [0, HOUR_MS, ESTIMATE_KEPT_MS - 1] {
            read(&mut state, "BASE", "2", NoEstimate, now);
            assert_eq!(state.limit_of("BASE"), Some(amount("100")), "{now}");
        }
        read(&mut state, "BASE", "2", NoEstimate, ESTIMATE_KEPT_MS);
        assert_eq!(state.limit_of("BASE"), Some(amount("2")));

        // As the first reading: the limit of the default rate, so the coin is not waiting.
        let mut state = state_with(&[("BASE", None)]);
        assert!(matches!(state.view(&facts("10", "1", "1")), View::Waiting { .. }));
        read(&mut state, "BASE", "2", NoEstimate, 0);
        assert_eq!(state.limit_of("BASE"), Some(amount("2")));
        assert!(!state.is_reading_due("BASE", READING_AGE_MS - 1));

        // From the scope of a request: it sets an unknown limit, which the next round reads itself, and never lowers
        // a known one, however old the last estimate is.
        let mut state = state_with(&[("BASE", None), ("REL", Some("100"))]);
        read(&mut state, "BASE", "2", DefaultOrEstimate, 0);
        assert_eq!(state.limit_of("BASE"), Some(amount("2")));
        assert!(state.is_reading_due("BASE", 0));
        read(&mut state, "REL", "2", DefaultOrEstimate, 10 * ESTIMATE_KEPT_MS);
        assert_eq!(state.limit_of("REL"), Some(amount("100")));
        assert!(
            state.is_reading_due("REL", 10 * ESTIMATE_KEPT_MS),
            "it is no reading of the round"
        );
        // A real estimate from the scope does both.
        read(&mut state, "REL", "20", Estimate, 10 * ESTIMATE_KEPT_MS);
        assert_eq!(state.limit_of("REL"), Some(amount("20")));
        assert!(!state.is_reading_due("REL", 10 * ESTIMATE_KEPT_MS));

        // A coin without a limit takes no reading.
        let mut state = ClaimFeeMinimum::default();
        state.note_coin("BASE", false, 0);
        read(&mut state, "BASE", "2", Estimate, 0);
        assert_eq!(state.limit_of("BASE"), None);
        assert!(!state.is_reading_due("BASE", 0));
    }

    /// Test 3: the view on each leg. The limit of the rel coin is divided by the price, the larger of the two counts, and
    /// an order exactly at the limit is published.
    #[test]
    fn the_view_takes_the_larger_limit_of_the_two_coins() {
        let base = state_with(&[("BASE", Some("5"))]);
        assert_eq!(base.view(&facts("5", "4", "1")), published("5"));
        assert_eq!(base.view(&facts("4.99999999", "4", "1")), hidden("BASE", "5"));
        assert_eq!(base.view(&facts("10", "4", "7")), published("7"));

        let rel = state_with(&[("REL", Some("20"))]);
        assert_eq!(rel.view(&facts("5", "4", "1")), published("5"));
        assert_eq!(rel.view(&facts("4.99999999", "4", "1")), hidden("REL", "5"));
        assert_eq!(rel.view(&facts("10", "0.5", "1")), hidden("REL", "40"));
        assert_eq!(rel.view(&facts("40", "0.5", "1")), published("40"));

        let both = state_with(&[("BASE", Some("5")), ("REL", Some("20"))]);
        assert_eq!(both.view(&facts("4", "10", "1")), hidden("BASE", "5"));
        assert_eq!(both.view(&facts("4", "1", "1")), hidden("REL", "20"));
        assert_eq!(both.view(&facts("30", "10", "1")), published("5"));
        assert_eq!(both.view(&facts("30", "1", "1")), published("20"));

        // An unknown limit of either coin counts before a known one.
        let waiting = state_with(&[("BASE", Some("5")), ("REL", None)]);
        assert!(matches!(waiting.view(&facts("1", "1", "1")), View::Waiting { coin } if coin == "REL"));
        // No coin with a limit: the order as it is, also below its own minimum, for which it is cancelled elsewhere.
        assert_eq!(state_with(&[]).view(&facts("1", "1", "3")), published("3"));
    }

    /// Test 8: a moved limit changes an order at most every 30 minutes, a change of the order itself is not held back.
    #[test]
    fn only_a_change_that_a_moved_limit_causes_waits_for_the_pace() {
        let uuid = Uuid::new_v4();
        let small = facts("10", "1", "1");
        let mut state = state_with(&[("BASE", Some("8"))]);
        assert_eq!(state.created(uuid, &small, 0), Some(amount("8")));

        // The first move hides it at once; the next one within 30 minutes waits, and its end does not.
        read(&mut state, "BASE", "12", Estimate, 1);
        assert_eq!(state.in_round(uuid, &small, 1), RoundVerdict::Hide);
        read(&mut state, "BASE", "6", Estimate, 2);
        for now in [2, ORDER_PACE_MS] {
            assert_eq!(state.in_round(uuid, &small, now), RoundVerdict::Nothing);
            assert!(state.is_held_back(&uuid), "{now}");
            assert_eq!(state.updated(uuid, &small, now), UpdateVerdict::Skip);
            assert!(state.is_held_back(&uuid), "an update that does not enlarge it, {now}");
        }
        assert_eq!(state.in_round(uuid, &small, ORDER_PACE_MS + 1), RoundVerdict::Nothing);
        assert!(!state.is_held_back(&uuid));

        // Hidden by a moved limit a moment ago, and large enough by a change of the order: in the next round, or at
        // once with an update.
        for by_update in [false, true] {
            let mut state = state_with(&[("BASE", Some("8"))]);
            state.created(uuid, &small, 0);
            read(&mut state, "BASE", "12", Estimate, 1);
            assert_eq!(state.in_round(uuid, &small, 1), RoundVerdict::Hide);
            let large = facts("12", "1", "1");
            match by_update {
                true => assert_eq!(state.updated(uuid, &large, 2), UpdateVerdict::Skip),
                false => assert_eq!(state.in_round(uuid, &large, 2), RoundVerdict::Nothing),
            }
            assert!(!state.is_held_back(&uuid), "{by_update}");
        }

        // A changed minimum waits too.
        let mut state = state_with(&[("BASE", Some("2"))]);
        state.created(uuid, &small, 0);
        read(&mut state, "BASE", "3", Estimate, 1);
        assert_eq!(state.in_round(uuid, &small, 1), RoundVerdict::Update);
        let sent = UpdateVerdict::Send {
            min: amount("3"),
            last_min: amount("2"),
        };
        assert_eq!(state.updated(uuid, &small, 1), sent);
        read(&mut state, "BASE", "4", Estimate, 2);
        assert_eq!(state.in_round(uuid, &small, ORDER_PACE_MS), RoundVerdict::Nothing);
        assert_eq!(state.in_round(uuid, &small, ORDER_PACE_MS + 1), RoundVerdict::Update);
    }

    /// Test 8: with the limit moving around the volume of an order, the order is hidden once and stays hidden.
    #[test]
    fn an_order_near_the_limit_does_not_appear_and_disappear() {
        let uuid = Uuid::new_v4();
        let order = facts("10", "1", "1");
        let mut state = state_with(&[("BASE", Some("9.9"))]);
        state.created(uuid, &order, 0);
        let mut hides = 0;
        for round in 1..100 {
            let limit = if round % 2 == 0 { "9.9" } else { "10.1" };
            let now = round * READING_AGE_MS;
            read(&mut state, "BASE", limit, Estimate, now);
            hides += usize::from(state.in_round(uuid, &order, now) == RoundVerdict::Hide);
            assert!(state.is_held_back(&uuid));
        }
        assert_eq!(hides, 1);
    }

    /// Test 9: waiting ends 30 minutes after its start without a reading, with one warning, and the first reading after
    /// that counts at once. The wait of a coin no order uses does not run.
    #[test]
    fn waiting_ends_after_thirty_minutes_without_a_reading() {
        let uuid = Uuid::new_v4();
        let order = facts("10", "1", "1");
        let coin = MmCoinEnum::Test(coins::TestCoin::new("BASE"));
        let ticker = "BASE".to_owned();
        let used = BTreeMap::from([(&ticker, &coin)]);
        let mut state = state_with(&[("BASE", None)]);
        state.end_waiting(&BTreeMap::new(), HOUR_MS);
        assert_eq!(state.created(uuid, &order, HOUR_MS), None);

        state.end_waiting(&used, HOUR_MS + WAITING_ENDS_MS - 1);
        state.in_round(uuid, &order, HOUR_MS + WAITING_ENDS_MS - 1);
        assert!(state.is_held_back(&uuid));
        for _ in 0..3 {
            state.end_waiting(&used, HOUR_MS + WAITING_ENDS_MS);
            assert_eq!(
                state.in_round(uuid, &order, HOUR_MS + WAITING_ENDS_MS),
                RoundVerdict::Nothing
            );
            assert!(!state.is_held_back(&uuid));
        }
        assert_eq!(
            state.created(uuid, &order, HOUR_MS + WAITING_ENDS_MS),
            Some(amount("1"))
        );
        assert_eq!(state.take_lines().len(), 1);
        assert!(state.lines()[0].starts_with("BASE: the claim fee could not be read for 30 minutes"));

        assert!(state.is_reading_due("BASE", HOUR_MS + WAITING_ENDS_MS));
        read(&mut state, "BASE", "11", Estimate, HOUR_MS + WAITING_ENDS_MS + 1);
        assert_eq!(
            state.in_round(uuid, &order, HOUR_MS + WAITING_ENDS_MS + 1),
            RoundVerdict::Hide
        );
    }
}
