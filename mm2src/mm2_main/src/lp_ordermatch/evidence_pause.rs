//! # Purpose
//!
//! The readiness check before a swap starts, on the order-matching side (maintainer decision of 2026-11-25/26,
//! Reloaded-original, under CRD ch.51 §51.6G R100). A coin whose swap-evidence reads cannot be agreed right now
//! (`MmCoin::swap_evidence_ready`) starts no swap: the maker declines a taker's request without an answer, its
//! orders with the coin are paused (no keep-alive, so peers drop them; they stay saved) and announced again in full
//! once the coin is ready; a taker's `buy`/`sell` is refused, and a taker swap stops before its fee.
//!
//! # Public exports
//!
//! - [`EvidencePause`] — the paused coins and the paused order-book pairs of this node, kept in the
//!   `OrdermatchContext`.
//! - [`pair_not_ready`] — the text of the first coin of a pair that is not ready.
//! - [`refresh_maker_pauses`] — the round of the check loop that judges the coins of the own maker orders, and the
//!   room of the orders (`chain_pause`), announces again the orders that neither pause holds back any more, and lets
//!   the orders follow the limits for the claim fee (`claim_fee_minimum`).
//! - [`PAUSE_JUDGE_TIMEOUT_SECS`] — the longest one coin's judgement may take in a round.
//! - [`paused_line`], [`resumed_line`], [`taker_refusal_text`] — the user-visible texts.
//!
//! # Invariants
//!
//! - One INFO line per change of a coin's state, naming the coin and the kind only.
//! - Nothing is sent to a peer for a declined request: there is no wire change.
//! - A paused order is never cancelled.

use super::claim_fee_minimum::{bring_orders_in_line, is_not_announced_by_the_round, refresh_limits};
use super::*;
use crate::mm2::lp_swap::swap_v2_start::own_protocol_info;
use common::custom_futures::FutureTimerExt;
use futures::future::join_all;

/// The longest the judgement of one coin may take in a round of the check loop (maintainer decision of 2026-12-18). A
/// judgement that takes longer is dropped: the coin keeps its state until the next round, and the questions to its
/// hosts, which run as their own tasks, go on and count then.
#[cfg(not(test))]
pub(crate) const PAUSE_JUDGE_TIMEOUT_SECS: f64 = 10.;
#[cfg(test)]
pub(crate) const PAUSE_JUDGE_TIMEOUT_SECS: f64 = 2.;

/// The coins whose swap evidence is not available now and the order-book pairs whose keep-alives are skipped.
#[derive(Debug, Default)]
pub(crate) struct EvidencePause {
    /// The tickers of the paused coins, each with its not-ready text of the last judgement.
    paused: HashMap<String, String>,
    /// The order-book pairs of the own maker orders with a paused coin, each with the not-ready texts of its paused
    /// coins; their keep-alives are not sent.
    paused_pairs: HashMap<AlbOrderedOrderbookPair, Vec<String>>,
    /// The pairs paused for a new order (`setprice`, a taker order that becomes a maker order), which the order
    /// snapshot of a running check round may not hold; see [`EvidencePause::rebuild_paused_pairs`].
    new_order_pairs: HashMap<AlbOrderedOrderbookPair, NewOrderPause>,
    /// Counts the pauses of pairs for a new order; a check round reads it before its order snapshot.
    generation: u64,
    /// The INFO lines logged since the node started, in order.
    #[cfg(test)]
    lines: Vec<String>,
    /// The WARN lines of the new orders that started paused, in order.
    #[cfg(test)]
    new_order_lines: Vec<String>,
}

/// The new orders that paused a pair.
#[derive(Debug)]
struct NewOrderPause {
    /// The value of [`EvidencePause::generation`] at the last of these pauses.
    generation: u64,
    /// The base and the rel of each of these orders.
    coins: Vec<(String, String)>,
}

/// How a coin's state changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PauseChange {
    Unchanged,
    Paused,
    Resumed,
}

impl EvidencePause {
    /// Records that `ticker` is not ready, with `not_ready` the coin's text; logs the one INFO line of the change.
    pub(crate) fn note_not_ready(&mut self, ticker: &str, not_ready: &str) -> PauseChange {
        if self.paused.insert(ticker.to_owned(), not_ready.to_owned()).is_some() {
            return PauseChange::Unchanged;
        }
        self.log(paused_line(not_ready));
        PauseChange::Paused
    }

    /// Records that `ticker` is ready; logs the one INFO line of the change.
    pub(crate) fn note_ready(&mut self, ticker: &str) -> PauseChange {
        if self.paused.remove(ticker).is_none() {
            return PauseChange::Unchanged;
        }
        self.log(resumed_line(ticker));
        PauseChange::Resumed
    }

    /// Whether `ticker` is paused.
    pub(crate) fn is_paused(&self, ticker: &str) -> bool { self.paused.contains_key(ticker) }

    /// Whether the keep-alive of the order-book pair `alb_pair` is skipped.
    pub(crate) fn is_pair_paused(&self, alb_pair: &str) -> bool { self.paused_pairs.contains_key(alb_pair) }

    /// Adds the order-book pair of a new order of `base` and `rel` that starts paused, and marks it for the check
    /// round that runs meanwhile.
    fn pause_pair(&mut self, alb_pair: AlbOrderedOrderbookPair, base: &str, rel: &str) {
        self.generation += 1;
        let mark = self.new_order_pairs.entry(alb_pair.clone()).or_insert(NewOrderPause {
            generation: 0,
            coins: Vec::new(),
        });
        mark.generation = self.generation;
        let coins = (base.to_owned(), rel.to_owned());
        if !mark.coins.contains(&coins) {
            mark.coins.push(coins);
        }
        self.add_paused_pair(alb_pair, base, rel);
    }

    /// Adds the order-book pair of an order of `base` and `rel` to the paused pairs.
    fn add_paused_pair(&mut self, alb_pair: AlbOrderedOrderbookPair, base: &str, rel: &str) {
        let texts = self.texts_of(base, rel);
        note_texts(self.paused_pairs.entry(alb_pair).or_default(), texts);
    }

    /// Sets the paused pairs after a check round has recorded its judgements, and returns the paused pairs before.
    /// A pair is paused when an order of the round's snapshot (`own_orders`) has a paused coin.
    ///
    /// A new order can be paused while the round runs: `pause_pair` is called when the order's coins are judged, for
    /// `setprice` before the order is among the own orders, so the round's snapshot may not hold the order. Its pair is
    /// kept by a mark of the new orders that paused it, while one of the coins of those orders is still paused, and in
    /// any case when the mark is newer than the generation the round read before its snapshot (`snapshot_generation`):
    /// then the snapshot may not hold the order, and the round's judgement of its coins may be older than the order's
    /// own. The next round, whose snapshot holds the order, judges it like any other; its pair, paused before, is then
    /// announced again when it leaves the pause.
    fn rebuild_paused_pairs(
        &mut self,
        own_orders: &[OwnOrder],
        snapshot_generation: u64,
    ) -> HashMap<AlbOrderedOrderbookPair, Vec<String>> {
        let before = std::mem::take(&mut self.paused_pairs);
        for own in own_orders {
            if self.is_paused(&own.base) || self.is_paused(&own.rel) {
                self.add_paused_pair(own.alb_pair.clone(), &own.base, &own.rel);
            }
        }
        for (alb_pair, mark) in std::mem::take(&mut self.new_order_pairs) {
            let newer = mark.generation > snapshot_generation;
            let coin_paused = mark
                .coins
                .iter()
                .any(|(base, rel)| self.is_paused(base) || self.is_paused(rel));
            if !newer && !coin_paused {
                continue;
            }
            for (base, rel) in &mark.coins {
                self.add_paused_pair(alb_pair.clone(), base, rel);
            }
            // A pair kept for a newer mark whose coins the round found ready keeps the texts it had.
            let texts = self.paused_pairs.entry(alb_pair.clone()).or_default();
            if texts.is_empty() {
                note_texts(texts, before.get(&alb_pair).cloned().unwrap_or_default());
            }
            self.new_order_pairs.insert(alb_pair, mark);
        }
        before
    }

    /// The not-ready texts of those of the two coins that are paused, base first.
    fn texts_of(&self, base: &str, rel: &str) -> Vec<String> {
        let mut texts = Vec::new();
        note_texts(
            &mut texts,
            [base, rel]
                .iter()
                .filter_map(|ticker| self.paused.get(*ticker).cloned()),
        );
        texts
    }

    /// Why the orders of `base` and `rel` in the pair `alb_pair` are paused, `None` when the pair is not: the not-ready
    /// texts of the two coins, base first, joined by `"; "`; when both are ready (the pair is paused for an alias
    /// ticker's order), the texts of the pair.
    pub(crate) fn reason(&self, alb_pair: &str, base: &str, rel: &str) -> Option<String> {
        let of_pair = self.paused_pairs.get(alb_pair)?;
        let own = self.texts_of(base, rel);
        Some(if own.is_empty() {
            of_pair.join("; ")
        } else {
            own.join("; ")
        })
    }

    /// Logs the one WARN line of a new maker order that starts paused.
    pub(crate) fn log_new_order_paused(&mut self, line: String) {
        log::warn!("{}", line);
        #[cfg(test)]
        self.new_order_lines.push(line);
    }

    /// The WARN lines of the new orders that started paused.
    #[cfg(test)]
    pub(crate) fn new_order_lines(&self) -> Vec<String> { self.new_order_lines.clone() }

    fn log(&mut self, line: String) {
        log::info!("{}", line);
        #[cfg(test)]
        self.lines.push(line);
    }

    /// The INFO lines logged since the node started.
    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<String> { self.lines.clone() }
}

/// Adds to `texts` those of `more` it does not hold yet.
fn note_texts(texts: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    for text in more {
        if !texts.contains(&text) {
            texts.push(text);
        }
    }
}

/// The INFO line of a coin whose orders are paused: `"{ticker}: swap evidence not available ({kind}); its orders are
/// paused"`.
pub(crate) fn paused_line(not_ready: &str) -> String { format!("{not_ready}; its orders are paused") }

/// The INFO line of a coin whose orders are resumed.
pub(crate) fn resumed_line(ticker: &str) -> String {
    format!("{ticker}: swap evidence available again; its orders are resumed")
}

/// The kinds whose silent host the node names in an INFO line of its log.
const HOST_NAMED_KINDS: [coins::swap_evidence::NotReadyKind; 2] = [
    coins::swap_evidence::NotReadyKind::TooFewHostsAnswering,
    coins::swap_evidence::NotReadyKind::TrustedNodeSilent,
];

/// Whether `not_ready` ends with the kind of a Light-mode shielded coin's wallet scan in parentheses
/// (`coins::z_coin::wallet_scan_readiness`): the last wallet sync failed, the first scan pass has not finished, or the
/// scan is a number of blocks behind the chain tip. The last kind is recognized by its fixed parts around the number.
fn is_wallet_scan_kind(not_ready: &str) -> bool {
    use coins::z_coin::{WALLET_FIRST_PASS_KIND, WALLET_SCAN_BEHIND_KIND_END, WALLET_SCAN_BEHIND_KIND_START,
                        WALLET_SYNC_FAILED_KIND};
    let fixed = [WALLET_SYNC_FAILED_KIND, WALLET_FIRST_PASS_KIND]
        .iter()
        .any(|kind| not_ready.ends_with(&format!("({kind})")));
    fixed
        || not_ready
            .strip_suffix(&format!("{WALLET_SCAN_BEHIND_KIND_END})"))
            .and_then(|head| head.rsplit_once(&format!("({WALLET_SCAN_BEHIND_KIND_START}")))
            .is_some_and(|(_, blocks)| !blocks.is_empty() && blocks.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The text a taker gets: `"{ticker}: swap evidence not available ({kind}); try again when the coin's servers
/// answer"`. For the kinds whose silent host the log names ([`HOST_NAMED_KINDS`]) it says so before the advice:
/// `"{ticker}: swap evidence not available ({kind}); the log names the host that is not answering; try again when the
/// coin's servers answer"`. For the kinds of a Light-mode shielded coin's wallet scan ([`is_wallet_scan_kind`]) the
/// servers are not the cause, and the advice is to wait for the scan: `"{ticker}: swap evidence not available
/// ({kind}); try again when the coin's wallet scan has caught up"`. When the chain time cannot be read the servers do
/// answer, and the text says what is at stake: `"{ticker}: swap evidence not available ({kind}); a claim or refund of
/// this coin could not be built now; try again later"`. `not_ready` is the coin's text
/// (`coins::swap_evidence::not_ready_text` or `coins::z_coin::wallet_scan_readiness`), which ends with the phrase of
/// its kind in parentheses.
pub(crate) fn taker_refusal_text(not_ready: &str) -> String {
    let host_named = HOST_NAMED_KINDS
        .iter()
        .any(|kind| not_ready.ends_with(&format!("({})", kind.phrase())));
    if host_named {
        format!("{not_ready}; the log names the host that is not answering; try again when the coin's servers answer")
    } else if is_wallet_scan_kind(not_ready) {
        format!("{not_ready}; try again when the coin's wallet scan has caught up")
    } else if not_ready.ends_with(&format!(
        "({})",
        coins::swap_evidence::NotReadyKind::ChainTimeUnreadable.phrase()
    )) {
        format!("{not_ready}; a claim or refund of this coin could not be built now; try again later")
    } else {
        format!("{not_ready}; try again when the coin's servers answer")
    }
}

/// The text of the first coin of the pair that cannot start a swap now (`MmCoin::swap_evidence_ready`), base first;
/// `None` when both can. The two coins are judged at the same time.
pub(crate) async fn pair_not_ready(first: &MmCoinEnum, second: &MmCoinEnum) -> Option<String> {
    let (first, second) = futures::join!(first.swap_evidence_ready(), second.swap_evidence_ready());
    first.err().or_else(|| second.err())
}

/// Judges the coins of a new maker order (`setprice`; a taker order that becomes a maker order is judged by
/// [`converted_maker_order_starts_paused`]): the not-ready texts of the coins that are not ready, base first (empty
/// when the order does not start paused). A non-empty answer records the paused coin (with its INFO line at a change)
/// and the order's pair. A coin that is ready is left to the check loop, which re-announces the other orders of a
/// coin that recovered.
pub(crate) async fn new_maker_order_starts_paused(
    ordermatch_ctx: &OrdermatchContext,
    order: &MakerOrder,
    base: &MmCoinEnum,
    rel: &MmCoinEnum,
) -> Vec<String> {
    let (base_ready, rel_ready) = futures::join!(
        base.swap_evidence_ready_for_pause(),
        rel.swap_evidence_ready_for_pause()
    );
    let mut pause = ordermatch_ctx.evidence_pause.lock();
    let mut not_ready_texts = Vec::new();
    for (coin, readiness) in [(base, base_ready), (rel, rel_ready)] {
        if let Err(not_ready) = readiness {
            pause.note_not_ready(coin.ticker(), &not_ready);
            not_ready_texts.push(not_ready);
        }
    }
    if !not_ready_texts.is_empty() {
        pause.pause_pair(order_pair(order), &order.base, &order.rel);
    }
    not_ready_texts
}

/// Judges, without asking any node, whether the maker order a timed-out taker order becomes starts paused: `true`
/// when one of its coins is paused now, which records the order's pair. It runs while the taker orders are locked, so
/// it never waits on a probe; a coin that is not ready but not paused yet is judged by the next check round,
/// which pauses the order's pair then, and a request for the order meanwhile is still declined by [`pair_not_ready`].
pub(crate) fn converted_maker_order_starts_paused(ordermatch_ctx: &OrdermatchContext, order: &MakerOrder) -> bool {
    let mut pause = ordermatch_ctx.evidence_pause.lock();
    if !pause.is_paused(&order.base) && !pause.is_paused(&order.rel) {
        return false;
    }
    pause.pause_pair(order_pair(order), &order.base, &order.rel);
    true
}

/// The order-book pair of `order`, the unit of both pauses.
pub(crate) fn order_pair(order: &MakerOrder) -> AlbOrderedOrderbookPair {
    alb_ordered_pair(order.base_orderbook_ticker(), order.rel_orderbook_ticker())
}

/// What the judgements need of an own maker order, copied under its lock.
pub(crate) struct OwnOrder {
    pub(crate) uuid: Uuid,
    pub(crate) order: Arc<AsyncMutex<MakerOrder>>,
    pub(crate) base: String,
    pub(crate) rel: String,
    pub(crate) alb_pair: AlbOrderedOrderbookPair,
    pub(crate) min_base_vol: MmNumber,
}

/// A round of the check loop (maintainer decisions of 2026-11-25/26, 2026-12-15 and 2026-12-18; the keep-alives
/// only read what it sets): judges every coin of the own maker orders (a check that, in the healthy case, sends
/// nothing), all at the same time and each for at most [`PAUSE_JUDGE_TIMEOUT_SECS`], and beside them the room of the
/// orders in the wallet's chains of unconfirmed transactions ([`refresh_chain_pause`]); logs one INFO line per change,
/// in ticker order; sets the order-book pairs whose keep-alives are skipped; and announces again in full the orders of
/// a coin that is ready again and every order of a pair that is no longer paused, unless the order's pair is still
/// paused for either cause or its matches leave less than its minimum available. Beside the judgements it reads the limits of the coins for the claim fee, and at the end it
/// brings the orders in line with them (`claim_fee_minimum`). Orders whose coins are not active are left alone.
pub(crate) async fn refresh_maker_pauses(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext) {
    // Read before the snapshot: a pair paused for a new order after this is kept by the rebuild below.
    let snapshot_generation = ordermatch_ctx.evidence_pause.lock().generation;
    // What each order needs, copied under its lock, which is released at once.
    let orders = ordermatch_ctx.maker_orders_ctx.lock().clone_orders();
    let mut tickers: BTreeSet<String> = BTreeSet::new();
    let mut own_orders = Vec::with_capacity(orders.len());
    for (uuid, order_mutex) in orders {
        let order = order_mutex.lock().await;
        tickers.insert(order.base.clone());
        tickers.insert(order.rel.clone());
        own_orders.push(OwnOrder {
            uuid,
            order: order_mutex.clone(),
            base: order.base.clone(),
            rel: order.rel.clone(),
            alb_pair: order_pair(&order),
            min_base_vol: order.min_base_vol.clone(),
        });
    }

    // Every active coin is looked up first, outside any time limit, so that a coin whose judgement is dropped stays
    // among the coins the chain-room pause and the re-announcement see. A coin that is not active is left out.
    let mut coins: HashMap<String, MmCoinEnum> = HashMap::new();
    for ticker in &tickers {
        if let Ok(Some(coin)) = lp_coinfind(ctx, ticker).await {
            coins.insert(ticker.clone(), coin);
        }
    }

    // All coins at the same time, each for at most the limit, and the chain-room pause beside them. The maker's pause:
    // a host whose retries are pending still counts (CRD ch.51 R100, readiness retries).
    let judged: Vec<&String> = tickers.iter().filter(|ticker| coins.contains_key(*ticker)).collect();
    let judgements = join_all(judged.iter().map(|ticker| {
        coins[*ticker]
            .swap_evidence_ready_for_pause()
            .timeout_secs(PAUSE_JUDGE_TIMEOUT_SECS)
    }));
    let (judgements, left_chain_pause, ()) = futures::join!(
        judgements,
        refresh_chain_pause(ctx, ordermatch_ctx, &own_orders, &coins),
        refresh_limits(ctx, ordermatch_ctx, &coins)
    );

    // An order is announced again when one of its coins resumed, and every order of a pair whose keep-alives were
    // skipped and no longer are: the pair is shared by the orders of every ticker with the same order-book ticker (a
    // coin and its alias), so an order whose own coins never paused lost its keep-alives too.
    let mut to_announce = Vec::new();
    {
        // One hold of the lock for the results and the paused pairs, so that no keep-alive sees a coin paused and its
        // pair not. The results are recorded in ticker order, whatever order the judgements ended in; a dropped
        // judgement changes nothing.
        let mut pause = ordermatch_ctx.evidence_pause.lock();
        let mut resumed: HashSet<&str> = HashSet::new();
        for (ticker, judgement) in judged.into_iter().zip(judgements) {
            let change = match judgement {
                Ok(Ok(())) => pause.note_ready(ticker),
                Ok(Err(not_ready)) => pause.note_not_ready(ticker, &not_ready),
                Err(_dropped) => continue,
            };
            if change == PauseChange::Resumed {
                resumed.insert(ticker);
            }
        }
        let before = pause.rebuild_paused_pairs(&own_orders, snapshot_generation);
        let chain_pause = ordermatch_ctx.chain_pause.lock();
        for own in &own_orders {
            if pause.is_pair_paused(&own.alb_pair) || chain_pause.is_pair_paused(&own.alb_pair) {
                continue;
            }
            if resumed.contains(own.base.as_str())
                || resumed.contains(own.rel.as_str())
                || before.contains_key(&own.alb_pair)
                || left_chain_pause.contains(&own.alb_pair)
            {
                to_announce.push(own);
            }
        }
    }

    for own in to_announce {
        let (uuid, order_mutex) = (own.uuid, &own.order);
        let (Some(base_coin), Some(rel_coin)) = (coins.get(&own.base), coins.get(&own.rel)) else {
            continue;
        };
        // CRD ch.60 R60.6.5: an order of a pair that cannot trade is never announced.
        if ordermatch_ctx.order_is_untradable(ctx, "Maker", &uuid, base_coin, rel_coin) {
            continue;
        }
        let order = order_mutex.lock().await;
        // An order kept after a failed read of its volume is left to the step for the missing own orders, which reads
        // it again before it announces it (`failed_read_keep`).
        if is_not_announced_by_the_round(ordermatch_ctx, &uuid) || failed_read_keep::is_kept(ordermatch_ctx, &uuid) {
            continue;
        }
        // The order may have been cancelled or filled meanwhile: then it is not announced.
        if !ordermatch_ctx.maker_orders_ctx.lock().contains_key(&uuid) {
            continue;
        }
        // Nor is an order whose matches leave less than its minimum: in the order book it keeps the copy last
        // announced, and one that is not there is left to the step for the missing own orders.
        if order.available_amount() < order.min_base_vol {
            continue;
        }
        maker_order_created_p2p_notify(
            ctx.clone(),
            &order,
            own_protocol_info(ctx, base_coin),
            own_protocol_info(ctx, rel_coin),
        );
    }

    bring_orders_in_line(ctx, ordermatch_ctx, &own_orders, &coins).await;
}
