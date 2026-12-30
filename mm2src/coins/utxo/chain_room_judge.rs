//! # Purpose
//!
//! The room check of a coin for several swaps at once, without a reservation, for the pause of a maker's orders
//! (maintainer decisions of 2026-12-14 and 2026-12-15, Reloaded-original). The rule is the one of
//! [`super::swap_chain_room`]. The outputs are listed and measured once for all the amounts, and the judgement
//! remembers the state it was made in, so that it is made again only after a change.
//!
//! # Public exports
//!
//! - [`ChainRoomAsk`] — one swap to judge.
//! - [`ChainRoomJudgement`], [`ChainRoomState`] — the answers and the state they were given in.
//! - [`judge_chain_rooms`], [`chain_changed`] — the judgement and the question whether it has to be made again.
//!
//! # Invariants
//!
//! - Nothing is reserved.
//! - [`chain_changed`] sends at most one request, the block height, and only when no connection reports new blocks by
//!   itself (a native daemon, or an Electrum pool with `electrum_tip_checks` off) and a new block could change the
//!   judgement.

use super::*;
use common::log::debug;

/// One swap to judge: its sends from the coin and the amount it pays from it.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ChainRoomAsk {
    /// `N`: the sends the swap will make from this coin.
    pub places: u32,
    /// The amount the swap pays from this coin, in the coin's units.
    pub amount: BigDecimal,
}

/// The state of a coin's chain of unconfirmed transactions in which a judgement was made.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChainRoomState {
    /// The number of this node's sends the coin's record had entered.
    pub own_sends: u64,
    /// `U`.
    pub reserved: u64,
    /// The distinct tip heights the Electrum connections had reported before the judgement; empty for a native daemon.
    pub tips: Vec<u64>,
    /// The block height of the measurement, when it has to be asked again to learn of a new block: no connection
    /// reports new blocks, and a swap was refused for its unconfirmed ancestors or they could not be read. Without
    /// either, a new block, which only confirms ancestors, changes no answer.
    pub height: Option<u64>,
    /// For a shielded coin read from its own wallet database: the spendable value and the value of the node's own
    /// unconfirmed change, in the coin's smallest unit (maintainer decision of 2026-12-30, Reloaded-original). A block
    /// that mines the change and an own send both move them. `None` for every other coin.
    pub shielded: Option<(u64, u64)>,
}

/// The answers of one judgement.
#[derive(Clone, Debug, PartialEq)]
pub struct ChainRoomJudgement {
    /// The answer to each ask, in the order of the asks.
    pub answers: Vec<Result<(), ChainRoomRefusal>>,
    /// The state the answers were given in; `None` when the outputs could not be listed or the measurement could not be
    /// dated, so that the judgement has to be made again.
    pub state: Option<ChainRoomState>,
}

impl ChainRoomJudgement {
    /// Room for each of `asks` swaps, for a coin that is not checked.
    pub fn room_for_all(asks: usize) -> ChainRoomJudgement {
        ChainRoomJudgement {
            answers: vec![Ok(()); asks],
            state: Some(ChainRoomState::default()),
        }
    }
}

/// The asks of a token, whose amount is not paid from the platform's outputs: only the outputs a send of the token
/// spends at least are measured.
pub(crate) fn without_amounts(mut asks: Vec<ChainRoomAsk>) -> Vec<ChainRoomAsk> {
    for ask in &mut asks {
        ask.amount = 0.into();
    }
    asks
}

/// The tip heights the coin's connections have reported; empty for a backend that reports none by itself.
fn reported_tips(fields: &UtxoCoinFields) -> Vec<u64> {
    match &fields.rpc_client {
        UtxoRpcClientEnum::Electrum(electrum) => electrum.reported_tips(),
        _ => Vec::new(),
    }
}

/// [`crate::MmCoin::unconfirmed_chain_rooms`] of the coin `scope.ticker`, whose sends spend the outputs of `coin` (the
/// coin itself, or the platform of an SLP token).
///
/// One listing of the outputs, and one measurement when the largest amount reaches an unconfirmed output: the smaller
/// amounts spend a part of the same outputs and are counted from its answers. When the listing fails, the swaps are
/// judged by the reserved places alone, as [`super::swap_chain_room`] does.
pub(crate) async fn judge_chain_rooms<T>(
    coin: &T,
    scope: &LedgerScope,
    asks: &[ChainRoomAsk],
    locked: &BigDecimal,
) -> ChainRoomJudgement
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let ticker = scope.ticker.as_str();
    let fields = coin.as_ref();
    let limit = fields.conf.unconfirmed_chain_limit;
    if limit == 0 {
        return ChainRoomJudgement::room_for_all(asks.len());
    }
    let tips = reported_tips(fields);
    let listed = match active_utxo_sender_address(fields, "chain room check").await {
        Ok(sender) => match coin.get_unspent_ordered_list(&sender.address).await {
            Ok((unspents, guard)) => Ok((sender.address, unspents, guard)),
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    };
    let (address, unspents, mut record) = match listed {
        Ok(listed) => listed,
        Err(e) => {
            // Not a warning: the judgement is made again at every pass until the listing is there.
            debug!("{ticker}: the unspent outputs could not be listed for the orders' chain check: {e}");
            let _record = fields.recently_spent_outpoints.lock().await;
            let reserved = fields.chain_places.reserved_with_pending(scope);
            return ChainRoomJudgement {
                answers: asks
                    .iter()
                    .map(|ask| chain_room_verdict(ticker, limit, 0, reserved, ask.places))
                    .collect(),
                state: None,
            };
        },
    };

    // The unconfirmed outputs each ask would spend, the largest amount first. The outputs are spent in one order, so
    // those of a smaller amount are among those of a larger one.
    let mut spends: Vec<(usize, u64)> = asks
        .iter()
        .map(|ask| {
            // An amount that has no satoshi value measures every listed output.
            sat_from_big_decimal(&(&ask.amount + locked), fields.decimals)
                .unwrap_or(u64::MAX)
                .max(1)
        })
        .enumerate()
        .collect();
    spends.sort_unstable_by_key(|(_, needed)| std::cmp::Reverse(*needed));
    let mut ancestors = vec![0u64; asks.len()];
    // `None` until something unconfirmed is measured, then the height of the measurement.
    let mut measured_at: Option<Option<u64>> = None;
    let mut unread = false;
    for (index, needed) in spends {
        let spent = unconfirmed_outputs_spent(&unspents, needed);
        if spent.is_empty() {
            break;
        }
        let first = measured_at.is_none();
        if first {
            measured_at = Some(date_answers(fields, &mut record).await);
        }
        let pending: Vec<&UnspentInfo> = spent.iter().collect();
        let measured = count_ancestors(fields, &mut record, &address, &pending, first).await;
        unread |= measured.source == MeasureSource::OwnRecord;
        ancestors[index] = measured.ancestors;
    }
    if measured_at == Some(None) {
        // Answers that no block height dates are not kept.
        record.chain.answers.clear();
    }

    let reserved = fields.chain_places.reserved_with_pending(scope);
    let answers: Vec<_> = asks
        .iter()
        .zip(&ancestors)
        .map(|(ask, ancestors)| chain_room_verdict(ticker, limit, *ancestors, reserved, ask.places))
        .collect();
    let refused_for_ancestors = answers
        .iter()
        .zip(&ancestors)
        .any(|(answer, ancestors)| answer.is_err() && *ancestors > 0);
    let state = ChainRoomState {
        own_sends: record.chain.own_sends,
        reserved,
        height: None,
        tips,
        shielded: None,
    };
    let state = match measured_at {
        Some(height) if state.tips.is_empty() && (refused_for_ancestors || unread) => {
            height.map(|height| ChainRoomState {
                height: Some(height),
                ..state
            })
        },
        _ => Some(state),
    };
    ChainRoomJudgement { answers, state }
}

/// [`crate::MmCoin::unconfirmed_chain_changed`] of the coin `scope.ticker` whose sends spend the outputs of `fields`. A
/// height that cannot be learned is no change.
pub(crate) async fn chain_changed(fields: &UtxoCoinFields, scope: &LedgerScope, last: &ChainRoomState) -> bool {
    if fields.conf.unconfirmed_chain_limit == 0 {
        return false;
    }
    let tips = reported_tips(fields);
    if !tips.is_empty() && tips != last.tips {
        return true;
    }
    if fields.chain_places.reserved_with_pending(scope) != last.reserved {
        return true;
    }
    if fields.recently_spent_outpoints.lock().await.chain.own_sends != last.own_sends {
        return true;
    }
    match last.height {
        Some(height) => matches!(fields.rpc_client.get_block_count().compat().await, Ok(now) if now != height),
        None => false,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "chain_room_judge_tests.rs"]
mod chain_room_judge_tests;
