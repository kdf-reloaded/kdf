//! # Purpose
//! The start of version-two swaps after a match: the tag a new order carries, the choice between the legacy and the
//! version-two machines when a swap starts, and the fresh start of the version-two machines (CRD ch.13 §13.7B;
//! ch.52 R5 and the status note after it, R6, R59; plan `v2-swap-start-path` section 3, step 1).
//!
//! # Public exports
//! - [`new_order_swap_version`] — the tag of a new maker or taker order.
//! - [`own_protocol_info`], [`coin_lacking_swap_v2`] — the key `swap_v2_1` in the protocol information this node
//!   sends, and the coin whose protocol information a peer sent without it.
//! - [`choose_swap_start`], [`SwapStart`], [`StartRefusal`] — the choice at swap start, the same for both roles.
//! - [`coin_without_local_swap_key`] — the coin of a pair whose swap transactions this node cannot sign by itself.
//! - [`v2_secret_hash_algo`] — the secret-hash algorithm of a version-two swap.
//! - [`fresh_secret`], [`start_maker_swap_v2`], [`start_taker_swap_v2`] — the fresh start and run of each role.
//!
//! # Invariants
//! - A node of this project puts the tag `2` only on an order whose pair it can run as a version-two swap; in this
//!   step that is a pair of two standard UTXO coins, on a native build, with the setting `use_trading_proto_v2` set to
//!   the JSON value `true`. Every other order carries `1`, and `3` is never put.
//! - The protocol information of a coin carries the capability key `swap_v2_1` (CRD ch.59 §59.4A) exactly when this
//!   node can run a version-two swap with the coin, by the same conditions; in this step only a standard UTXO coin
//!   declares it. A version-two swap starts only with a peer whose message declares it for both coins (the
//!   maintainer's decision of 2026-12-28). The key is not a security boundary: it only keeps a peer of another
//!   implementation, or of an older release, on the legacy swap.
//! - A tag other than a missing tag, `1` or `2` refuses the swap before anything moves, also against a tag `1`
//!   (plan section 3 item 3, a recorded divergence that no reference peer triggers).
//! - A version-two swap that this node cannot carry out is refused before anything moves; a failed version-two swap
//!   is never restarted as a legacy one.
//! - A new swap, legacy or version two, with a coin whose swap transactions this node cannot sign by itself is
//!   refused before anything moves. A swap resumed from storage does not come here and is never refused for it.

use coins::coin_protocol_capability::{add_capability, declares_capability, CAPABILITY_SWAP_V2_1};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::{DexFee, MakerCoinSwapOpsV2, MmCoin, MmCoinEnum, TakerCoinSwapOpsV2};
use common::log::{id_for_log, warn};
use crypto::secret_hash_algo::SecretHashAlgo;
use mm2_core::mm_ctx::MmArc;
use mm2_state_machine::prelude::*;
#[cfg(test)] use mocktopus::macros::*;
use std::fmt;

use super::chain_places::{check_swap_room, is_qrc20, release_swap_places, taker_places, SwapLeg};
use super::maker_swap_v2::MakerSwapStateMachine;
use super::swap_v2_common::{log_v2_run_end, FreshSwapV2};
use super::swap_versioning::{negotiated_class, SwapVersion, TagClass, UnknownTag, LEGACY_SWAP_VERSION,
                             TPU_SWAP_VERSION};
use super::taker_swap_v2::TakerSwapStateMachine;

/// Whether this build can run a version-two swap at all. A WASM build cannot: its new orders carry `1`, and a
/// version-two swap negotiated there is refused as not carried out.
fn build_runs_v2() -> bool { cfg!(not(target_arch = "wasm32")) }

/// Whether the node's setting allows version two: `use_trading_proto_v2` is the JSON value `true` (CRD ch.13 §13.7B
/// item 1.1). A missing key, `false` and any value that is not a boolean read as not allowed.
fn setting_allows_v2(ctx: &MmArc) -> bool { ctx.conf["use_trading_proto_v2"].as_bool() == Some(true) }

/// Whether this node can run a version-two swap with `coin` in this step: the setting allows version two, the build
/// is native and the coin is a standard UTXO coin. EVM coins follow when their version-two start is built.
fn coin_runs_v2_here(ctx: &MmArc, coin: &MmCoinEnum) -> bool {
    setting_allows_v2(ctx) && build_runs_v2() && matches!(coin, MmCoinEnum::UtxoCoin(_))
}

/// The tag of a new maker or taker order of the coins `base` and `rel`: `2` only when the setting allows version two
/// and this node can run a version-two swap for the pair, otherwise `1` (plan `v2-swap-start-path` section 3 item 1,
/// a compatible divergence from the setting-only tag of CRD ch.13 §13.7B item 1.2). The tag is never `3`.
pub(crate) fn new_order_swap_version(ctx: &MmArc, base: &MmCoinEnum, rel: &MmCoinEnum) -> SwapVersion {
    let version = if coin_runs_v2_here(ctx, base) && coin_runs_v2_here(ctx, rel) {
        TPU_SWAP_VERSION
    } else {
        LEGACY_SWAP_VERSION
    };
    SwapVersion { version }
}

/// The protocol information this node sends for `coin` in an order, a request or a reservation: the coin's own, with
/// the key `swap_v2_1` merged into its capability word when this node can run a version-two swap with the coin (CRD
/// ch.59 R59.4A.1).
pub(crate) fn own_protocol_info(ctx: &MmArc, coin: &MmCoinEnum) -> Vec<u8> {
    let info = coin.coin_protocol_info();
    if coin_runs_v2_here(ctx, coin) {
        add_capability(info, CAPABILITY_SWAP_V2_1)
    } else {
        info
    }
}

/// The first of the two coins, named `base` and `rel`, whose protocol information a peer sent without the key
/// `swap_v2_1`, read fail-closed (CRD ch.59 R59.4A.2); `None` when both declare it. A key declared for one coin only
/// counts as absent.
pub(crate) fn coin_lacking_swap_v2<'a>(
    base: &'a str,
    base_info: &Option<Vec<u8>>,
    rel: &'a str,
    rel_info: &Option<Vec<u8>>,
) -> Option<&'a str> {
    if !declares_capability(base_info, CAPABILITY_SWAP_V2_1) {
        Some(base)
    } else if !declares_capability(rel_info, CAPABILITY_SWAP_V2_1) {
        Some(rel)
    } else {
        None
    }
}

/// Whether a peer's two protocol-information values both declare the key `swap_v2_1`.
pub(crate) fn declares_swap_v2(base_info: &Option<Vec<u8>>, rel_info: &Option<Vec<u8>>) -> bool {
    coin_lacking_swap_v2("base", base_info, "rel", rel_info).is_none()
}

/// What a side runs when its swap starts.
pub(crate) enum SwapStart {
    /// The legacy swap (CRD ch.51).
    Legacy,
    /// The version-two machines for a pair of two standard UTXO coins (CRD ch.52).
    V2Utxo {
        maker_coin: UtxoStandardCoin,
        taker_coin: UtxoStandardCoin,
    },
}

/// Why a swap is not started. Each is decided before anything moves.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum StartRefusal {
    /// This node holds no private key that signs the swap transactions of `coin` (`MmCoin::no_local_swap_key`), so
    /// it could not sign the swap's claims and refunds by itself. Legacy and version two alike.
    NoLocalSwapKey { coin: String },
    /// A tag value other than a missing tag, `1` or `2` (plan `v2-swap-start-path` section 3 item 3).
    UnknownTag(UnknownTag),
    /// Both tags are `2` and the pair is of the version-two families, but this node cannot carry out the swap.
    V2NotCarriedOut { maker_coin: String, taker_coin: String },
}

impl fmt::Display for StartRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartRefusal::NoLocalSwapKey { coin } => write!(
                f,
                "{} is wallet only: this node holds no private key that signs its swap transactions",
                coin
            ),
            StartRefusal::UnknownTag(UnknownTag { tag, own }) => {
                let whose = if *own { "this node's" } else { "the other side's" };
                write!(f, "{} swap version tag {} is not 1 or 2", whose, tag)
            },
            StartRefusal::V2NotCarriedOut { maker_coin, taker_coin } => write!(
                f,
                "a version-two swap was negotiated, and this node cannot run one for {}/{}",
                maker_coin, taker_coin
            ),
        }
    }
}

/// The ticker of the first coin of the pair, maker coin first, whose swap transactions this node cannot sign by
/// itself: a coin activated under a hardware-wallet policy or with an external signer (`MmCoin::no_local_swap_key`).
/// `None` when this node signs for both.
#[cfg_attr(test, mockable)]
pub(crate) fn coin_without_local_swap_key(maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum) -> Option<String> {
    [maker_coin, taker_coin]
        .into_iter()
        .find(|coin| coin.no_local_swap_key())
        .map(|coin| coin.ticker().to_owned())
}

/// Whether `coin` is of a family whose swaps the reference runs as version two: a standard UTXO coin, or an EVM coin
/// of the ETH platform or its ERC20 tokens (CRD ch.13 §13.7B item 3.2). TRON coins are not: this project has no
/// version-two swap for them (plan `v2-swap-start-path` section 3 item 2).
fn is_v2_family(coin: &MmCoinEnum) -> bool {
    match coin {
        MmCoinEnum::UtxoCoin(_) => true,
        MmCoinEnum::EthCoin(coin) => !coin.is_tron_family(),
        _ => false,
    }
}

/// The choice at swap start, the same for both roles (CRD ch.13 §13.7B item 3; plan `v2-swap-start-path` section 3
/// items 2 and 3). `own` is this node's tag (its order's for the maker, its request's for the taker) and `other` the
/// other side's (the request's for the maker, the reservation's for the taker). `other_declares_v2` is whether the
/// other side's message declared the key `swap_v2_1` for both coins (the maintainer's decision of 2026-12-28).
///
/// A pair with a coin whose swap transactions this node cannot sign by itself ([`coin_without_local_swap_key`]) is
/// refused before the tags are read, in both protocols.
///
/// Both tags are checked next, so an unknown value refuses the swap whatever the other tag is. If either tag is
/// `1`, or the other side did not declare the key for both coins, the legacy swap runs. If both are `2`, a pair of
/// two coins of the version-two families runs the version-two machines, and any other pair the legacy swap. In this
/// step only a pair of two standard UTXO coins on a native build is carried out; any other pair of the version-two
/// families is refused as not carried out.
///
/// # Errors
///
/// [`StartRefusal`] when the swap must not start.
pub(crate) fn choose_swap_start(
    own: SwapVersion,
    other: SwapVersion,
    other_declares_v2: bool,
    maker_coin: &MmCoinEnum,
    taker_coin: &MmCoinEnum,
) -> Result<SwapStart, StartRefusal> {
    if let Some(coin) = coin_without_local_swap_key(maker_coin, taker_coin) {
        return Err(StartRefusal::NoLocalSwapKey { coin });
    }
    match negotiated_class(own, other).map_err(StartRefusal::UnknownTag)? {
        TagClass::Legacy => return Ok(SwapStart::Legacy),
        TagClass::V2 => (),
    }
    if !other_declares_v2 || !is_v2_family(maker_coin) || !is_v2_family(taker_coin) {
        return Ok(SwapStart::Legacy);
    }
    match (maker_coin, taker_coin) {
        (MmCoinEnum::UtxoCoin(maker), MmCoinEnum::UtxoCoin(taker)) if build_runs_v2() => Ok(SwapStart::V2Utxo {
            maker_coin: maker.clone(),
            taker_coin: taker.clone(),
        }),
        _ => Err(StartRefusal::V2NotCarriedOut {
            maker_coin: maker_coin.ticker().to_owned(),
            taker_coin: taker_coin.ticker().to_owned(),
        }),
    }
}

/// The secret-hash algorithm of a version-two swap: the 20-byte form (code `1`) when both coins are UTXO coins, the
/// 32-byte form (code `2`) when at least one is an EVM coin (CRD ch.52 the status note after R70).
pub(crate) fn v2_secret_hash_algo(maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum) -> SecretHashAlgo {
    if matches!(maker_coin, MmCoinEnum::EthCoin(_)) || matches!(taker_coin, MmCoinEnum::EthCoin(_)) {
        SecretHashAlgo::SHA256
    } else {
        SecretHashAlgo::DHASH160
    }
}

/// 32 fresh random bytes: the maker secret, or the taker's immediate-refund secret of the funding (CRD ch.52 the status
/// note after R5, item 2).
pub(crate) fn fresh_secret() -> [u8; 32] {
    use rand::Rng;
    rand::thread_rng().gen()
}

/// Builds and runs a new maker swap (CRD ch.52 the status note after R5, items 1 to 3). The run takes the lock of
/// R6, writes the record, subscribes, creates the inbox and registers the swap, and releases all of it on every end
/// (R5, R59). The places the match reserved are released here too when the run did not get past its start, or when
/// the machine could not be built (see `MakerSwapStateMachine::new_fresh`).
pub(crate) async fn start_maker_swap_v2<M, T>(start: FreshSwapV2<M, T>)
where
    M: MmCoin + MakerCoinSwapOpsV2,
    T: MmCoin + TakerCoinSwapOpsV2,
{
    let ctx = start.ctx.clone();
    let uuid = start.uuid;
    let mut machine = match MakerSwapStateMachine::new_fresh(start) {
        Ok(machine) => machine,
        Err(e) => {
            warn!("Swap {} not started: {}", id_for_log(&uuid), e);
            release_swap_places(&ctx, &uuid);
            return;
        },
    };
    if let Err(e) = machine.run(Box::new(super::maker_swap_v2::Initialize::default())).await {
        log_v2_run_end(&uuid, &e);
    }
    release_swap_places(&ctx, &uuid);
}

/// Builds and runs a new taker swap (CRD ch.52 the status note after R5, items 1 to 3). Before anything moves, the
/// premium of the taker funding is read once, and the room of the taker's sends is checked and reserved as the legacy
/// taker does it (`taker_places`, with the fee when the swap has one), for the whole funding: the volume, the dex fee
/// and the premium. A refusal ends the start with a log line. The first state takes the same read of the premium; a
/// failed read skips the room check, and the first state ends the swap with it. `room_coins` are the maker coin and
/// the taker coin as the node's coin list holds them. The run then takes the lock of R6, writes the record,
/// subscribes, creates the inbox and registers the swap, and releases all of it on every end (R5, R59).
pub(crate) async fn start_taker_swap_v2<M, T>(start: FreshSwapV2<M, T>, room_coins: (&MmCoinEnum, &MmCoinEnum))
where
    M: MmCoin + MakerCoinSwapOpsV2,
    T: MmCoin + TakerCoinSwapOpsV2,
{
    let ctx = start.ctx.clone();
    let uuid = start.uuid;
    let mut machine = match TakerSwapStateMachine::new_fresh(start) {
        Ok(machine) => machine,
        Err(e) => {
            warn!("Swap {} not started: {}", id_for_log(&uuid), e);
            return;
        },
    };
    // The same computation `new_fresh` just made, so it cannot fail here; answered all the same.
    let dex_fee = match machine.taker_dex_fee() {
        Ok(dex_fee) => dex_fee,
        Err(e) => {
            warn!("Swap {} not started: {}", id_for_log(&uuid), e);
            return;
        },
    };
    // The premium, read once: the room check counts it, and `Initialize` takes the same read instead of reading again.
    let premium_read = machine.read_premium().await;
    // A failed read skips the room check: `Initialize` ends the swap with it before anything is reserved or sent.
    if let Ok(premium) = &premium_read {
        let (maker_room_coin, taker_room_coin) = room_coins;
        let with_fee = !matches!(dex_fee, DexFee::NoFee);
        let places = taker_places(with_fee, is_qrc20(maker_room_coin), is_qrc20(taker_room_coin));
        // What the taker funding holds, as `taker_start_required_amount` gives it: volume, dex fee and premium.
        let funding = &(&machine.taker_volume + &dex_fee.total_spend_amount()) + premium;
        let legs = [
            SwapLeg {
                coin: taker_room_coin,
                places: places.taker_coin,
                amount: funding.to_decimal(),
            },
            SwapLeg {
                coin: maker_room_coin,
                places: places.maker_coin,
                amount: 0.into(),
            },
        ];
        if let Err(refusal) = check_swap_room(&ctx, Some(uuid), &legs).await {
            warn!("Swap {} not started: {}", id_for_log(&uuid), refusal);
            release_swap_places(&ctx, &uuid);
            return;
        }
    }
    let first_state = super::taker_swap_v2::Initialize::with_premium_read(premium_read);
    if let Err(e) = machine.run(Box::new(first_state)).await {
        log_v2_run_end(&uuid, &e);
    }
    release_swap_places(&ctx, &uuid);
}
