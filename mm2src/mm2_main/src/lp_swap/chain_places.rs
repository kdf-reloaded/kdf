//! # Purpose
//!
//! The places swaps take in the wallet's chains of unconfirmed transactions (maintainer decisions of 2026-12-14 and
//! 2026-12-15, Reloaded-original; the coin side is `coins::utxo::chain_room`). A swap reserves the sends it will make
//! from each coin when it commits: the taker right before its fee, the maker when it answers a taker's request. A
//! place is released when its send is accepted, and every place of a swap at the swap's end, whatever the end, or
//! when a maker's match is dropped. After a restart the unfinished swaps note their places in the coins' context
//! (`coins::note_unfinished_swap_places`); every swap check and withdraw check of a coin enters them first, and
//! they are never refused.
//!
//! # Public exports
//!
//! - [`SwapPlaces`], [`taker_places`], [`maker_places`] — the sends of a swap on each coin.
//! - [`check_swap_room`] — the check, with or without the reservation.
//! - [`retake_swap_places`], [`release_swap_places`], [`SwapPlacesGuard`] — a running swap's places.
//! - [`note_unfinished_swap`] — the places of a swap found unfinished at start-up, entered at a coin's next check.
//! - [`hold_places_of_resumed_swap`], [`drop_places_of_unrun_swap`] — the places of a swap resumed from its record,
//!   from the start of its run, and when the swap's lock was not obtained.
//!
//! # Invariants
//!
//! - The coins a swap reserved through are noted, so its end releases every one of them. Both coins of a swap resumed
//!   from its record are noted when its run starts, because a coin's check may have entered the swap's start-up places
//!   into the coin's ledger before.
//! - The places a swap holds are never checked again: a swap that resumes is never refused.

use super::{get_locked_amount_by_other_swaps, SwapsContext};
use coins::{coin_conf, forget_unfinished_swap_places, note_unfinished_swap_places, ChainRoomRefusal, ChainRoomRequest,
            MmCoinEnum};
use common::log::{error, id_for_log};
use common::mm_number::BigDecimal;
use mm2_core::mm_ctx::MmArc;
use uuid::Uuid;

/// The sends a swap makes from each of its two coins.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SwapPlaces {
    pub(crate) maker_coin: u32,
    pub(crate) taker_coin: u32,
}

/// The place on QTUM a QRC20 token of the swap needs for this side: its claims and refunds spend QTUM outputs.
fn qrc20_place(is_qrc20: bool) -> u32 { u32::from(is_qrc20) }

/// The taker's sends: the fee and the payment from the taker coin (the payment only when the swap has no fee), and
/// one place on QTUM for each coin of the swap that is a QRC20 token.
pub(crate) fn taker_places(with_fee: bool, maker_coin_is_qrc20: bool, taker_coin_is_qrc20: bool) -> SwapPlaces {
    SwapPlaces {
        maker_coin: qrc20_place(maker_coin_is_qrc20),
        taker_coin: 1 + u32::from(with_fee) + qrc20_place(taker_coin_is_qrc20),
    }
}

/// The maker's sends: the payment from the maker coin, and one place on QTUM for each coin of the swap that is a
/// QRC20 token.
pub(crate) fn maker_places(maker_coin_is_qrc20: bool, taker_coin_is_qrc20: bool) -> SwapPlaces {
    SwapPlaces {
        maker_coin: 1 + qrc20_place(maker_coin_is_qrc20),
        taker_coin: qrc20_place(taker_coin_is_qrc20),
    }
}

/// Whether `coin` is a QRC20 token.
pub(crate) fn is_qrc20(coin: &MmCoinEnum) -> bool { matches!(coin, MmCoinEnum::Qrc20Coin(_)) }

/// Whether the coins file names `ticker` a QRC20 token, for a coin that is not active yet.
fn is_qrc20_ticker(ctx: &MmArc, ticker: &str) -> bool { coin_conf(ctx, ticker)["protocol"]["type"] == "QRC20" }

/// One coin of a swap's check: the coin, its places and the amount the swap pays from it.
pub(crate) struct SwapLeg<'a> {
    pub(crate) coin: &'a MmCoinEnum,
    pub(crate) places: u32,
    pub(crate) amount: BigDecimal,
}

/// Notes that the run of the swap `uuid` releases its places through `coin` when it ends.
fn note_holder(swap_ctx: &SwapsContext, uuid: Uuid, coin: &MmCoinEnum) {
    let mut holders = super::lock_ignoring_poison(&swap_ctx.chain_place_holders);
    let coins = holders.entry(uuid).or_default();
    if !coins.iter().any(|held| held.ticker() == coin.ticker()) {
        coins.push(coin.clone());
    }
}

/// Whether the swap `uuid` is noted with `coin`: it reserved places through it, or was resumed with it.
fn holds(swap_ctx: &SwapsContext, uuid: &Uuid, coin: &MmCoinEnum) -> bool {
    super::lock_ignoring_poison(&swap_ctx.chain_place_holders)
        .get(uuid)
        .is_some_and(|coins| coins.iter().any(|held| held.ticker() == coin.ticker()))
}

/// The check of the room of a swap on its coins `legs` (a coin with no place is not checked). With `reserve_for`,
/// the places are reserved in the step of each coin's check, and a refusal on one coin releases what this check
/// reserved on the other. A coin through which the swap holds places already is not checked again. The coin's check
/// enters the places of the swaps found unfinished at start-up first.
///
/// # Errors
///
/// The refusal of the first coin without room.
pub(crate) async fn check_swap_room(
    ctx: &MmArc,
    reserve_for: Option<Uuid>,
    legs: &[SwapLeg<'_>],
) -> Result<(), ChainRoomRefusal> {
    let swap_ctx = match SwapsContext::from_ctx(ctx) {
        Ok(swap_ctx) => swap_ctx,
        Err(e) => {
            error!("The chain room of a swap could not be checked: {}", e);
            return Ok(());
        },
    };
    let mut reserved_now: Vec<&MmCoinEnum> = Vec::new();
    for leg in legs.iter().filter(|leg| leg.places > 0) {
        if let Some(uuid) = &reserve_for {
            if holds(&swap_ctx, uuid, leg.coin) {
                continue;
            }
        }
        // What the running swaps still have to pay from the coin; the swap being judged is not one of them.
        let except = reserve_for.unwrap_or_else(Uuid::nil);
        let locked = get_locked_amount_by_other_swaps(ctx, &except, leg.coin.ticker()).to_decimal();
        let request = ChainRoomRequest {
            places: leg.places,
            amount: leg.amount.clone(),
            locked,
            reserve_for: reserve_for.map(|uuid| *uuid.as_bytes()),
        };
        match leg.coin.unconfirmed_chain_room(request).await {
            Ok(()) => {
                if let Some(uuid) = reserve_for {
                    note_holder(&swap_ctx, uuid, leg.coin);
                    reserved_now.push(leg.coin);
                }
            },
            Err(refusal) => {
                if let Some(uuid) = &reserve_for {
                    for coin in reserved_now {
                        coin.release_chain_places(uuid.as_bytes());
                        if let Some(coins) = super::lock_ignoring_poison(&swap_ctx.chain_place_holders).get_mut(uuid) {
                            coins.retain(|held| held.ticker() != coin.ticker());
                        }
                    }
                }
                return Err(refusal);
            },
        }
    }
    Ok(())
}

/// Takes back, without a check, the places a resuming swap still needs on its two coins; the places it held before
/// are replaced. Its entries noted at start-up are dropped.
pub(crate) fn retake_swap_places(
    ctx: &MmArc,
    uuid: Uuid,
    maker_coin: &MmCoinEnum,
    taker_coin: &MmCoinEnum,
    places: SwapPlaces,
) {
    let Ok(swap_ctx) = SwapsContext::from_ctx(ctx) else {
        return;
    };
    forget_unfinished_swap_places(ctx, uuid.as_bytes());
    for (coin, places) in [(maker_coin, places.maker_coin), (taker_coin, places.taker_coin)] {
        coin.release_chain_places(uuid.as_bytes());
        if places > 0 {
            note_holder(&swap_ctx, uuid, coin);
            coin.reserve_chain_places(*uuid.as_bytes(), places);
        }
    }
}

/// Drops the start-up entries of the swap `uuid`: a version-two swap whose state machine started takes its places
/// itself.
pub(crate) fn forget_unfinished_swap(ctx: &MmArc, uuid: &Uuid) { forget_unfinished_swap_places(ctx, uuid.as_bytes()) }

/// Releases every place of the swap `uuid` on every coin it reserved through, and its start-up entries: the swap
/// ended, or the maker's match that reserved them was dropped.
pub(crate) fn release_swap_places(ctx: &MmArc, uuid: &Uuid) {
    forget_unfinished_swap_places(ctx, uuid.as_bytes());
    let Ok(swap_ctx) = SwapsContext::from_ctx(ctx) else {
        return;
    };
    let coins = super::lock_ignoring_poison(&swap_ctx.chain_place_holders).remove(uuid);
    for coin in coins.into_iter().flatten() {
        coin.release_chain_places(uuid.as_bytes());
    }
}

/// Notes that a run of the swap `uuid`, resumed from its record, holds the places of both its coins: those a coin's
/// check entered from the swap's start-up entries, and those the swap takes later. From then on
/// [`release_swap_places`] (a [`SwapPlacesGuard`]) releases them all, also when the run ends before the swap takes its
/// places back. Returns `false` when another run in this process holds them already.
pub(crate) fn hold_places_of_resumed_swap(
    ctx: &MmArc,
    uuid: Uuid,
    maker_coin: &MmCoinEnum,
    taker_coin: &MmCoinEnum,
) -> bool {
    let Ok(swap_ctx) = SwapsContext::from_ctx(ctx) else {
        return false;
    };
    let mut holders = super::lock_ignoring_poison(&swap_ctx.chain_place_holders);
    if holders.contains_key(&uuid) {
        return false;
    }
    holders.insert(uuid, vec![maker_coin.clone(), taker_coin.clone()]);
    true
}

/// The places of a swap whose run could not take the swap's lock. A new swap (`resumed_coins` is `None`) releases what
/// its match reserved. A swap resumed from its record with `resumed_coins`, the maker and the taker coin, drops its
/// start-up entries and releases those that a check entered into the coins' ledgers, unless another run in this
/// process holds the swap's places: that run releases them when it ends.
pub(crate) fn drop_places_of_unrun_swap(ctx: &MmArc, uuid: &Uuid, resumed_coins: Option<&(MmCoinEnum, MmCoinEnum)>) {
    let Some((maker_coin, taker_coin)) = resumed_coins else {
        release_swap_places(ctx, uuid);
        return;
    };
    forget_unfinished_swap(ctx, uuid);
    let Ok(swap_ctx) = SwapsContext::from_ctx(ctx) else {
        return;
    };
    // Kept locked until the release, so that no run starts to hold the places in between.
    let holders = super::lock_ignoring_poison(&swap_ctx.chain_place_holders);
    if !holders.contains_key(uuid) {
        maker_coin.release_chain_places(uuid.as_bytes());
        taker_coin.release_chain_places(uuid.as_bytes());
    }
}

/// Releases every place of a swap when the run of the swap ends, whatever the end.
pub(crate) struct SwapPlacesGuard {
    ctx: MmArc,
    uuid: Uuid,
}

impl SwapPlacesGuard {
    pub(crate) fn new(ctx: &MmArc, uuid: Uuid) -> SwapPlacesGuard { SwapPlacesGuard { ctx: ctx.clone(), uuid } }
}

impl Drop for SwapPlacesGuard {
    fn drop(&mut self) { release_swap_places(&self.ctx, &self.uuid) }
}

/// Notes the places of a swap found unfinished at start-up, all the sends of its role, in the coins' context: every
/// swap check and withdraw check of a coin whose chain they are in enters them first (the swap is not running yet
/// then), and they are replaced by what the swap still needs when it resumes.
pub(crate) fn note_unfinished_swap(ctx: &MmArc, uuid: Uuid, maker_coin: &str, taker_coin: &str, is_maker: bool) {
    let (maker_qrc20, taker_qrc20) = (is_qrc20_ticker(ctx, maker_coin), is_qrc20_ticker(ctx, taker_coin));
    let places = if is_maker {
        maker_places(maker_qrc20, taker_qrc20)
    } else {
        taker_places(true, maker_qrc20, taker_qrc20)
    };
    for (ticker, places) in [(maker_coin, places.maker_coin), (taker_coin, places.taker_coin)] {
        note_unfinished_swap_places(ctx, *uuid.as_bytes(), ticker, places);
    }
    common::log::debug!(
        "Swap {} keeps its places in the chains of unconfirmed transactions until it resumes",
        id_for_log(&uuid)
    );
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "chain_places_tests.rs"]
pub(crate) mod chain_places_tests;
