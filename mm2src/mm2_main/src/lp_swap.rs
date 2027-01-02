//! Atomic swap loops and states
//!
//! # A note on the terminology used
//!
//! Alice = Buyer = Liquidity receiver = Taker
//! ("*The process of an atomic swap begins with the person who makes the initial request — this is the liquidity receiver*" - Komodo Whitepaper).
//!
//! Bob = Seller = Liquidity provider = Market maker
//! ("*On the other side of the atomic swap, we have the liquidity provider — we call this person, Bob*" - Komodo Whitepaper).
//!
//! # Algorithm updates
//!
//! At the end of 2018 most UTXO coins have BIP65 (https://github.com/bitcoin/bips/blob/master/bip-0065.mediawiki).
//! The previous swap protocol discussions took place at 2015-2016 when there were just a few
//! projects that implemented CLTV opcode support:
//! https://bitcointalk.org/index.php?topic=1340621.msg13828271#msg13828271
//! https://bitcointalk.org/index.php?topic=1364951
//! So the Tier Nolan approach is a bit outdated, the main purpose was to allow swapping of a coin
//! that doesn't have CLTV at least as Alice side (as APayment is 2of2 multisig).
//! Nowadays the protocol can be simplified to the following (UTXO coins, BTC and forks):
//!
//! 1. AFee: OP_DUP OP_HASH160 FEE_RMD160 OP_EQUALVERIFY OP_CHECKSIG
//!
//! 2. BPayment:
//!    OP_IF
//!    <now + LOCKTIME*2> OP_CLTV OP_DROP <bob_pub> OP_CHECKSIG
//!    OP_ELSE
//!    OP_SIZE 32 OP_EQUALVERIFY OP_HASH160 <hash(bob_privN)> OP_EQUALVERIFY <alice_pub> OP_CHECKSIG
//!    OP_ENDIF
//!
//! 3. APayment:
//!    OP_IF
//!    <now + LOCKTIME> OP_CLTV OP_DROP <alice_pub> OP_CHECKSIG
//!    OP_ELSE
//!    OP_SIZE 32 OP_EQUALVERIFY OP_HASH160 <hash(bob_privN)> OP_EQUALVERIFY <bob_pub> OP_CHECKSIG
//!    OP_ENDIF
//!

/******************************************************************************
 * Copyright © 2014-2018 The SuperNET Developers.                             *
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
//  lp_swap.rs
//  marketmaker
//

use crate::mm2::lp_network::{broadcast_p2p_msg, Libp2pPeerId};
use async_std::sync as async_std_sync;
use claim_request::ClaimRequests;
use coins::{lp_coinfind, lp_coinfind_or_err, CoinFindError, HtlcPaymentCheck, MmCoinEnum, TradeFee, TransactionEnum,
            SWAP_HTLC_PUBKEY_LEN};
use common::log::{debug, id_for_log, warn};
use common::{bits256, calc_total_pages,
             executor::{spawn, Timer},
             log::{error, info},
             mm_number::{BigDecimal, MmNumber, MmNumberMultiRepr},
             now_ms, HttpStatusCode, PagingOptions};
use crypto::privkey::SerializableSecp256k1Keypair;
use crypto::secret_hash_algo::SecretHashAlgo;
use derive_more::Display;
use futures::future::{abortable, AbortHandle, TryFutureExt};
use http::{Response, StatusCode};
use kdf_crypto::sha256;
use mm2_core::mm_ctx::{from_ctx, MmArc};
use mm2_err_handle::prelude::*;
use mm2_p2p::{decode_signed, encode_and_sign, pub_sub_topic, TopicPrefix};
use primitives::hash::{H160, H264};
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json};
use secp256k1::ecdsa::Signature;
use secp256k1::{PublicKey, SecretKey};
use serde::Serialize;
use serde_json::{self as json, Value as Json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use swap_v2_common::ActiveSwapV2Info;
use swap_v2_pb::*;
use uuid::Uuid;

#[cfg(feature = "custom-swap-locktime")]
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "lp_swap/chain_places.rs"] pub(crate) mod chain_places;
#[path = "lp_swap/check_balance.rs"] mod check_balance;
#[path = "lp_swap/claim_fee_raise.rs"] mod claim_fee_raise;
#[path = "lp_swap/claim_request.rs"] mod claim_request;
#[path = "lp_swap/claim_retry.rs"] mod claim_retry;
#[path = "lp_swap/dex_fee.rs"] mod dex_fee;
#[path = "lp_swap/display_amounts.rs"]
pub(crate) mod display_amounts;
#[path = "lp_swap/lock_choice.rs"] mod lock_choice;
pub(crate) use recovery_bound::{recover_within, HtlcDetectionParams, RecoveryStage, RecoveryStages,
                                RECOVER_FUNDS_TOTAL_BOUND};
pub(crate) use refund_retry::{retried_refund_rejection, NON_FINAL_REFUND_RETRY_SECS};

#[allow(unused_imports)]
pub use dex_fee::{compute_dex_fee, compute_dex_fee_with_taker_pubkey, dex_fee_amount, dex_fee_amount_from_taker_coin};
pub(crate) use dex_fee::{compute_dex_fee_v2_from_coin, compute_dex_fee_v2_with_taker_pubkey_from_coin, dex_fee_rate,
                         dex_fee_threshold};
#[path = "lp_swap/evidence_wait.rs"] mod evidence_wait;
#[path = "lp_swap/kept_send_follow.rs"] mod kept_send_follow;
#[path = "lp_swap/legacy_claim_wait.rs"] mod legacy_claim_wait;
#[cfg(test)]
#[macro_use]
#[path = "lp_swap/recorded_refund_wait_tests.rs"]
mod recorded_refund_wait_tests;
#[path = "lp_swap/maker_swap.rs"] mod maker_swap;
#[path = "lp_swap/maker_swap_v2.rs"] pub mod maker_swap_v2;
#[path = "lp_swap/max_maker_vol_rpc.rs"] mod max_maker_vol_rpc;
#[path = "lp_swap/my_swaps_storage.rs"] mod my_swaps_storage;
#[path = "lp_swap/one_host_followup.rs"] mod one_host_followup;
#[path = "lp_swap/one_host_v2.rs"] mod one_host_v2;
#[path = "lp_swap/payment_retry.rs"] mod payment_retry;
#[path = "lp_swap/pubkey_banning.rs"] mod pubkey_banning;
#[path = "lp_swap/recovery_bound.rs"] mod recovery_bound;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/recovery_bound_tests.rs"]
mod recovery_bound_tests;
#[path = "lp_swap/recovery_record.rs"] mod recovery_record;
#[path = "lp_swap/recovery_status.rs"] mod recovery_status;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/recovery_status_tests.rs"]
mod recovery_status_tests;
#[path = "lp_swap/recreate_swap_data.rs"] mod recreate_swap_data;
#[path = "lp_swap/refund_retry.rs"] mod refund_retry;
#[path = "lp_swap/resumed_payment.rs"] mod resumed_payment;
#[path = "lp_swap/saved_swap.rs"] mod saved_swap;
#[path = "lp_swap/signature_refusal.rs"] mod signature_refusal;
#[path = "lp_swap/stale_tip_watch.rs"] mod stale_tip_watch;
#[path = "lp_swap/swap_events.rs"] pub(crate) mod swap_events;
#[path = "lp_swap/swap_lock.rs"] mod swap_lock;
#[path = "lp_swap/swap_step_stop.rs"] mod swap_step_stop;
#[path = "lp_swap/mm2_swap_v2.pb.rs"]
#[rustfmt::skip]
mod swap_v2_pb;
#[path = "lp_swap/nft_maker_swap_v2.rs"]
pub mod nft_maker_swap_v2;
#[path = "lp_swap/swap_v2_common.rs"] pub mod swap_v2_common;
#[path = "lp_swap/swap_v2_record.rs"] pub mod swap_v2_record;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/swap_v2_record_tests.rs"]
mod swap_v2_record_tests;
#[path = "lp_swap/swap_v2_rpcs.rs"] pub(crate) mod swap_v2_rpcs;
#[path = "lp_swap/swap_v2_signed_store.rs"]
mod swap_v2_signed_store;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/swap_v2_signed_store_tests.rs"]
mod swap_v2_signed_store_tests;
#[path = "lp_swap/swap_v2_start.rs"]
pub(crate) mod swap_v2_start;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/swap_v2_start_tests.rs"]
mod swap_v2_start_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/swap_v2_visibility_tests.rs"]
mod swap_v2_visibility_tests;
#[path = "lp_swap/swap_versioning.rs"] pub mod swap_versioning;
#[path = "lp_swap/swap_watcher.rs"] pub mod swap_watcher;
#[path = "lp_swap/taker_swap.rs"] mod taker_swap;
#[path = "lp_swap/taker_swap_v2.rs"] pub mod taker_swap_v2;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/tendermint_saved_record_tests.rs"]
mod tendermint_saved_record_tests;
#[path = "lp_swap/trade_preimage.rs"] mod trade_preimage;
#[path = "lp_swap/unfinished_swaps_view.rs"]
pub(crate) mod unfinished_swaps_view;
#[path = "lp_swap/v2_claim_care.rs"] mod v2_claim_care;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/v2_send_fee_reservation_tests.rs"]
mod v2_send_fee_reservation_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/v2_start_balance_tests.rs"]
mod v2_start_balance_tests;
// The fresh runs of these tests ask scripted daemons on a loopback socket.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/v2_start_read_reasons_tests.rs"]
mod v2_start_read_reasons_tests;
// The resumed machines of these tests are built over coins whose daemon does not answer.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/v2_funding_premium_tests.rs"]
mod v2_funding_premium_tests;
// The runs of these tests ask scripted daemons on a loopback socket.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/v2_maker_payout_address_tests.rs"]
mod v2_maker_payout_address_tests;
// The run of the maker's first state asks scripted daemons on a loopback socket.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/v2_maker_stored_address_tests.rs"]
mod v2_maker_stored_address_tests;
// The tests of the cached balance and allowance reads listen on a loopback socket.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "lp_swap/evm_read_cache_tests.rs"]
pub(crate) mod evm_read_cache_tests;
// The browser build keeps no stored watcher jobs (plan D8 (a)), so the listing is native-only.
#[cfg(not(target_arch = "wasm32"))]
#[path = "lp_swap/watcher_jobs_rpc.rs"]
pub(crate) mod watcher_jobs_rpc;

#[cfg(target_arch = "wasm32")]
#[path = "lp_swap/swap_wasm_db.rs"]
mod swap_wasm_db;

#[allow(unused_imports)]
pub use check_balance::{check_other_coin_balance_for_swap, CheckBalanceError};

#[path = "lp_swap/swap_msg.rs"] mod swap_msg;
pub use swap_msg::*;

#[path = "lp_swap/swap_rpc.rs"] mod swap_rpc;
#[path = "lp_swap/swap_rpc_errors.rs"] mod swap_rpc_errors;
use keys::{KeyPair, Public, SECP_SIGN, SECP_VERIFY};
pub use maker_swap::{calc_max_maker_vol, check_balance_for_maker_swap, maker_swap_trade_preimage, run_maker_swap,
                     MakerSavedEvent, MakerSavedSwap, MakerSwap, MakerSwapEvent, MakerSwapStatusChanged,
                     MakerTradePreimage, RunMakerSwapInput};
pub use max_maker_vol_rpc::max_maker_vol;
use my_swaps_storage::{MySwapsOps, MySwapsStorage};
use pubkey_banning::BannedPubkey;
pub use pubkey_banning::{ban_pubkey_core, ban_pubkey_rpc, is_pubkey_banned, list_banned_pubkeys_core,
                         list_banned_pubkeys_rpc, unban_pubkeys_core, unban_pubkeys_rpc};
pub use recovery_status::{swap_recovery_status, swap_recovery_status_core, SWAP_RECOVERY_STATUS_METHOD};
pub use recreate_swap_data::recreate_swap_data;
#[allow(unused_imports)]
pub use saved_swap::{SavedSwap, SavedSwapError, SavedSwapIo, SavedSwapResult};
use std::num::NonZeroUsize;
pub use swap_rpc::*;
pub use swap_rpc_errors::*;
#[allow(unused_imports)]
pub use swap_watcher::{process_watcher_msg, watcher_topic, SwapWatcherMsg, TakerSwapWatcherData, WATCHER_PREFIX};
#[cfg(test)] pub(crate) use taker_swap::penalise_maker_if_due;
#[allow(unused_imports)]
pub use taker_swap::{calc_max_taker_vol, check_balance_for_taker_swap, max_taker_vol, max_taker_vol_from_available,
                     max_taker_vol_v2, min_trading_vol_v2, run_taker_swap, taker_swap_trade_preimage,
                     MakerPaymentSettled, MakerPaymentSettlement, RunTakerSwapInput, TakerSavedSwap, TakerSwap,
                     TakerSwapEvent, TakerSwapPreparedParams, TakerTradePreimage};
pub use trade_preimage::trade_preimage_rpc;

pub const SWAP_PREFIX: TopicPrefix = "swap";

pub const TX_HELPER_PREFIX: TopicPrefix = "txhlp";

/// V2 swap P2P topic prefix.
pub const SWAP_V2_PREFIX: TopicPrefix = "swapv2";

/// Swap type discriminant for legacy V1 swaps in the DB.
pub const LEGACY_SWAP_TYPE: u8 = 0;
/// Swap type discriminant for maker V2 swaps in the DB.
pub const MAKER_SWAP_V2_TYPE: u8 = 1;
/// Swap type discriminant for taker V2 swaps in the DB.
pub const TAKER_SWAP_V2_TYPE: u8 = 2;

cfg_wasm32! {
    use mm2_db::indexed_db::{ConstructibleDb, DbLocked};
    use swap_wasm_db::{InitDbResult, SwapDb};

    pub type SwapDbLocked<'a> = DbLocked<'a, SwapDb>;
}

/// Interval for broadcasting negotiation messages (seconds).
pub const NEGOTIATE_SEND_INTERVAL: f64 = 30.0;

/// Interval for broadcasting transaction info messages (seconds).
pub const TX_INFO_SEND_INTERVAL: f64 = 600.0;

async fn recv_swap_msg<T>(
    ctx: MmArc,
    mut getter: impl FnMut(&mut SwapMsgStore) -> Option<T>,
    uuid: &Uuid,
    timeout: u64,
) -> Result<T, String> {
    let started = now_ms() / 1000;
    let timeout = BASIC_COMM_TIMEOUT + timeout;
    let wait_until = started + timeout;
    loop {
        Timer::sleep(1.).await;
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        let mut msgs = swap_ctx.swap_msgs.lock().unwrap();
        if let Some(msg_store) = msgs.get_mut(uuid) {
            if let Some(msg) = getter(msg_store) {
                return Ok(msg);
            }
        }
        let now = now_ms() / 1000;
        if now > wait_until {
            return ERR!("Timeout ({} > {})", now - started, timeout);
        }
    }
}

/// Includes the grace time we add to the "normal" timeouts
/// in order to give different and/or heavy communication channels a chance.
const BASIC_COMM_TIMEOUT: u64 = 90;

#[cfg(not(feature = "custom-swap-locktime"))]
/// Default atomic swap payment locktime, in seconds.
/// Maker sends payment with LOCKTIME * 2
/// Taker sends payment with LOCKTIME
const PAYMENT_LOCKTIME: u64 = 3600 * 2 + 300 * 2;

#[cfg(feature = "custom-swap-locktime")]
/// Default atomic swap payment locktime, in seconds.
/// Maker sends payment with LOCKTIME * 2
/// Taker sends payment with LOCKTIME
pub(crate) static PAYMENT_LOCKTIME: AtomicU64 = AtomicU64::new(super::CUSTOM_PAYMENT_LOCKTIME_DEFAULT);

#[inline]
/// Returns `PAYMENT_LOCKTIME`
pub fn get_payment_locktime() -> u64 {
    #[cfg(not(feature = "custom-swap-locktime"))]
    return PAYMENT_LOCKTIME;
    #[cfg(feature = "custom-swap-locktime")]
    PAYMENT_LOCKTIME.load(Ordering::Relaxed)
}

const _SWAP_DEFAULT_NUM_CONFIRMS: u32 = 1;
const _SWAP_DEFAULT_MAX_CONFIRMS: u32 = 6;
/// MM2 checks that swap payment is confirmed every WAIT_CONFIRM_INTERVAL seconds
const WAIT_CONFIRM_INTERVAL: u64 = 15;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum RecoveredSwapAction {
    RefundedMyPayment,
    SpentOtherPayment,
}

#[derive(Debug, PartialEq)]
pub struct RecoveredSwap {
    action: RecoveredSwapAction,
    coin: String,
    transaction: TransactionEnum,
}

/// Represents the amount of a coin locked by ongoing swap
#[derive(Debug)]
pub struct LockedAmount {
    coin: String,
    amount: MmNumber,
    trade_fee: Option<TradeFee>,
}

/// The fee descriptor `fee` of a payment sent with the coin `paying`, as the swap reserves it (CRD ch.18, status note of
/// 2027-01-02 after D18.11.13, item 3, decision (b)). A reference node labels the payment fee of a paying Tendermint
/// token with the token's ticker although the amount is platform-coin gas; such a descriptor counts toward the token's
/// platform coin, with the amount as recorded. A descriptor that names another coin (the platform coin, as this project
/// writes them) and any other paying coin are returned as they are. The saved record is not changed: only the value
/// handed to the reservation differs.
///
/// It serves the payment fee of a maker and of a taker and, by the maintainer's decision of 2027-01-02 (reading (i)),
/// the taker's fee to send the taker fee.
pub(crate) fn payment_fee_as_reserved(paying: &MmCoinEnum, fee: Option<TradeFee>) -> Option<TradeFee> {
    match (paying, fee) {
        (MmCoinEnum::TendermintToken(token), Some(mut fee)) if fee.coin == token.ticker => {
            fee.coin = coins::MarketCoinOps::ticker(&token.platform_coin).to_owned();
            Some(fee)
        },
        (_, fee) => fee,
    }
}

pub trait AtomicSwap: Send + Sync {
    fn locked_amount(&self) -> Vec<LockedAmount>;

    fn uuid(&self) -> &Uuid;

    fn maker_coin(&self) -> &str;

    fn taker_coin(&self) -> &str;

    /// The claim stages of the run, which a call of `recover_funds_of_swap` can ask for a try. `None`: the run of the
    /// swap has none that can be asked.
    fn claim_requests(&self) -> Option<&ClaimRequests> { None }
}

#[derive(Serialize)]
#[serde(tag = "type", content = "event")]
pub enum SwapEvent {
    Maker(MakerSwapEvent),
    Taker(TakerSwapEvent),
}

impl From<MakerSwapEvent> for SwapEvent {
    fn from(maker_event: MakerSwapEvent) -> Self { SwapEvent::Maker(maker_event) }
}

impl From<TakerSwapEvent> for SwapEvent {
    fn from(taker_event: TakerSwapEvent) -> Self { SwapEvent::Taker(taker_event) }
}

/// What a V2 ledger entry reserves. One swap can hold up to three entries for the
/// same coin — a UTXO coin pays its own send fee, so the volume and the send fee
/// share its bucket, and an ERC20 trade against its own platform coin adds the
/// spend headroom there too — so removal has to name the kind as well as the swap
/// (CRD ch.52, the status note of 2026-12-22 after R58).
#[derive(Clone, Copy, Debug, PartialEq)]
enum LockedAmountV2Kind {
    /// The role's own outgoing volume (CRD ch.52 R58, entry 1).
    Volume,
    /// The fee to send the role's own payment, in the coin that pays it (ch.52
    /// R58, entry 2).
    SendFee,
    /// Balance kept free to pay for spending the incoming payment (ch.52 R64).
    SpendHeadroom,
}

/// V2 swap locked amount information, keyed by coin ticker in SwapsContext.
#[derive(Debug)]
struct LockedAmountV2Info {
    swap_uuid: Uuid,
    kind: LockedAmountV2Kind,
    locked_amount: LockedAmount,
}

/// Storage for P2P messages, which are exchanged during SwapV2 protocol execution.
#[derive(Debug)]
pub struct SwapV2MsgStore {
    maker_negotiation: Option<MakerNegotiation>,
    taker_negotiation: Option<TakerNegotiation>,
    maker_negotiated: Option<MakerNegotiated>,
    taker_funding: Option<TakerFundingInfo>,
    maker_payment: Option<MakerPaymentInfo>,
    taker_payment: Option<TakerPaymentInfo>,
    taker_payment_spend_preimage: Option<TakerPaymentSpendPreimage>,
    accept_only_from: PublicKey,
}

impl SwapV2MsgStore {
    pub fn new(accept_only_from: PublicKey) -> Self {
        SwapV2MsgStore {
            maker_negotiation: None,
            taker_negotiation: None,
            maker_negotiated: None,
            taker_funding: None,
            maker_payment: None,
            taker_payment: None,
            taker_payment_spend_preimage: None,
            accept_only_from,
        }
    }
}

/// Locks the mutex even if a previous holder panicked: registry cleanup runs from `Drop`, possibly while
/// unwinding, where a second panic would abort the process.
fn lock_ignoring_poison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes a swap's running-swap registry entry and V1 message store when dropped (CRD ch.51 R58A item 2,
/// R58B). It is created right after the entry is inserted and lives in the swap's run function, so every
/// exit path (normal completion, failure, abort by shutdown, early return, panic, cancellation of the
/// run future) removes the entry by key, independently of how many other handles on the swap exist.
pub(crate) struct RunningSwapGuard {
    swap_ctx: Arc<SwapsContext>,
    uuid: Uuid,
}

impl Drop for RunningSwapGuard {
    fn drop(&mut self) { self.swap_ctx.finish_running_swap(&self.uuid); }
}

struct SwapsContext {
    /// The running-swap registry (CRD ch.51 R51, R58A): swap uuid -> owning handle. An entry exists exactly
    /// while the swap's run loop is executing; see `RunningSwapGuard`.
    running_swaps: Mutex<HashMap<Uuid, Arc<dyn AtomicSwap>>>,
    banned_pubkeys: Mutex<HashMap<H256Json, BannedPubkey>>,
    /// The cloneable receiver of multi-consumer async channel awaiting for shutdown_tx.send() to be
    /// invoked to stop all running swaps.
    /// MM2 is used as static lib on some platforms e.g. iOS so it doesn't run as separate process.
    /// So when stop was invoked the swaps could stay running on shared executors causing
    /// Very unpleasant consequences
    shutdown_rx: async_std_sync::Receiver<()>,
    swap_msgs: Mutex<HashMap<Uuid, SwapMsgStore>>,
    /// Per-swap message stores for V2 protocol messages. Keyed by swap UUID.
    swap_v2_msgs: Mutex<HashMap<Uuid, SwapV2MsgStore>>,
    /// Active V2 swaps currently running (for status queries).
    active_swaps_v2: Mutex<Vec<ActiveSwapV2Info>>,
    /// V2 swap locked amounts, keyed by coin ticker.
    locked_amounts_v2: Mutex<HashMap<String, Vec<LockedAmountV2Info>>>,
    /// The coins through which each swap reserved places in the chains of unconfirmed transactions
    /// (`chain_places`), so that the swap's end releases them all.
    chain_place_holders: Mutex<HashMap<Uuid, Vec<MmCoinEnum>>>,
    /// The node's watcher jobs: their entries, which keep a second job of the same swap from starting while one runs,
    /// and the limits of the fee checks and the jobs (CRD ch.09 §9.10B B6).
    pub(crate) watcher_jobs: Arc<swap_watcher::WatcherJobs>,
    /// The store of the watcher jobs kept over a restart (CRD ch.09 §9.10B B12), opened when first needed; `None` when
    /// its file cannot be opened.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) watcher_store: std::sync::OnceLock<Option<Arc<dyn swap_watcher::WatcherStore>>>,
    /// The swaps whose recovery record got a refund sent on one host's answer since the follow-up of such refunds
    /// last looked (`one_host_followup`).
    one_host_refunds: Mutex<HashSet<Uuid>>,
    #[cfg(target_arch = "wasm32")]
    swap_db: ConstructibleDb<SwapDb>,
    /// The database of the recovery records (CRD ch.51 R102 item 2), apart from the swap database.
    #[cfg(target_arch = "wasm32")]
    recovery_record_db: ConstructibleDb<recovery_record::RecoveryRecordDb>,
}

impl SwapsContext {
    /// Obtains a reference to this crate context, creating it if necessary.
    fn from_ctx(ctx: &MmArc) -> Result<Arc<SwapsContext>, String> {
        Ok(try_s!(from_ctx(&ctx.swaps_ctx, move || {
            let (shutdown_tx, shutdown_rx) = async_std_sync::channel(1);
            let mut shutdown_tx = Some(shutdown_tx);
            ctx.on_stop(Box::new(move || {
                if let Some(shutdown_tx) = shutdown_tx.take() {
                    info!("on_stop] firing shutdown_tx!");
                    spawn(async move {
                        shutdown_tx.send(()).await;
                    });
                    Ok(())
                } else {
                    ERR!("on_stop callback called twice!")
                }
            }));

            Ok(SwapsContext {
                running_swaps: Mutex::new(HashMap::new()),
                banned_pubkeys: Mutex::new(HashMap::new()),
                shutdown_rx,
                swap_msgs: Mutex::new(HashMap::new()),
                swap_v2_msgs: Mutex::new(HashMap::new()),
                active_swaps_v2: Mutex::new(Vec::new()),
                locked_amounts_v2: Mutex::new(HashMap::new()),
                chain_place_holders: Mutex::new(HashMap::new()),
                watcher_jobs: Arc::default(),
                #[cfg(not(target_arch = "wasm32"))]
                watcher_store: std::sync::OnceLock::new(),
                one_host_refunds: Mutex::new(HashSet::new()),
                #[cfg(target_arch = "wasm32")]
                swap_db: ConstructibleDb::new(ctx),
                #[cfg(target_arch = "wasm32")]
                recovery_record_db: ConstructibleDb::new(ctx),
            })
        })))
    }

    pub fn init_msg_store(&self, uuid: Uuid, accept_only_from: bits256) {
        let store = SwapMsgStore::new(accept_only_from);
        self.swap_msgs.lock().unwrap().insert(uuid, store);
    }

    /// Inserts the swap into the running-swap registry, keyed by its uuid (R58A item 1), and returns the
    /// guard that removes the entry, and the swap's V1 message store (R58B), when dropped.
    /// The guard must be kept alive for exactly as long as the swap's run loop executes.
    fn register_running_swap(self: &Arc<Self>, swap: Arc<dyn AtomicSwap>) -> RunningSwapGuard {
        let uuid = *swap.uuid();
        lock_ignoring_poison(&self.running_swaps).insert(uuid, swap);
        RunningSwapGuard {
            swap_ctx: self.clone(),
            uuid,
        }
    }

    /// Removes the registry entry and the V1 message store of the swap by key (R58A item 2, R58B).
    /// Idempotent: a missing entry (e.g. after `clear_running_swaps`) is not an error.
    fn finish_running_swap(&self, uuid: &Uuid) {
        // Take the handle out first and drop it after the locks are released.
        let removed = lock_ignoring_poison(&self.running_swaps).remove(uuid);
        let removed_store = lock_ignoring_poison(&self.swap_msgs).remove(uuid);
        drop(removed);
        drop(removed_store);
    }

    /// Drops every strong handle in the registry in one step (R58A item 3). Stops no swap.
    fn clear_running_swaps(&self) {
        let drained = std::mem::take(&mut *lock_ignoring_poison(&self.running_swaps));
        drop(drained);
    }

    /// Initialise a V2 message store for the given swap UUID.
    /// Messages from senders other than `accept_only_from` are silently dropped.
    pub fn init_v2_msg_store(&self, uuid: Uuid, accept_only_from: PublicKey) {
        let store = SwapV2MsgStore::new(accept_only_from);
        self.swap_v2_msgs.lock().unwrap().insert(uuid, store);
    }

    /// Remove the V2 message store for a finished swap.
    pub fn remove_v2_msg_store(&self, uuid: &Uuid) { self.swap_v2_msgs.lock().unwrap().remove(uuid); }

    /// Register an active V2 swap for RPC queries.
    pub fn add_active_swap_v2(&self, info: ActiveSwapV2Info) { self.active_swaps_v2.lock().unwrap().push(info); }

    /// Remove an active V2 swap by UUID.
    pub fn remove_active_swap_v2(&self, uuid: &Uuid) {
        self.active_swaps_v2.lock().unwrap().retain(|s| &s.uuid != uuid);
    }

    /// Return a snapshot of currently active V2 swaps.
    pub fn active_swaps_v2_snapshot(&self) -> Vec<ActiveSwapV2Info> { self.active_swaps_v2.lock().unwrap().clone() }

    #[cfg(target_arch = "wasm32")]
    pub async fn swap_db(&self) -> InitDbResult<SwapDbLocked<'_>> { Ok(self.swap_db.get_or_initialize().await?) }

    /// Opens the database of the recovery records the way [`SwapsContext::swap_db`] opens the swap database.
    #[cfg(target_arch = "wasm32")]
    async fn recovery_record_db(&self) -> InitDbResult<DbLocked<'_, recovery_record::RecoveryRecordDb>> {
        Ok(self.recovery_record_db.get_or_initialize().await?)
    }
}

/// How much of a trade fee that is not itself skimmed from a payment the payer
/// must keep free in its own balance.
///
/// Both protocols owe the same answer here (CRD ch.51 R53/R54/R55, ch.52
/// R58/R62/R64), and it is not simply the fee amount. A coin that reports
/// `paid_from_trading_vol` takes the fee out of the payment it concerns — a
/// UTXO spend pays the miner from the HTLC output itself — so nothing has to
/// stay free for it. A coin that does not report it burns the fee from the
/// account balance, and that balance is the one named by `TradeFee::coin`,
/// which for an ERC20 payment is the platform coin rather than the token.
/// This is the same predicate V1's `get_locked_amount` applies to a
/// registry entry's nested `trade_fee` (chapter 51 R53); here it is applied
/// once, at estimation time, rather than re-evaluated on every query.
///
/// Returns the reservable amount; the caller files it under `fee.coin`.
fn fee_reservable_amount(fee: &TradeFee) -> MmNumber {
    if fee.paid_from_trading_vol {
        MmNumber::from(0)
    } else {
        fee.amount.clone()
    }
}

/// Record one component of a running V2 swap's ledger entry — a headroom
/// reservation (ch.52 R64), a volume reservation or a send-fee reservation
/// (R58) — under the named coin's bucket. Idempotent per (swap, kind, coin):
/// re-applying the same event does not double-reserve, which matters because a
/// resumed process re-derives its reservations by reading its own persisted log
/// back (R63). Entries of different kinds never stand in for each other, also
/// when they share a bucket.
///
/// The whole reservation goes in `LockedAmount::amount` rather than in a
/// synthesised nested `trade_fee`: the caller has already applied
/// `fee_reservable_amount`'s paid-from-trading-volume rule, so nesting it
/// would apply that rule a second time and, worse, only when the bucket
/// happens to equal the descriptor's own coin — which is exactly the
/// coin-conflation bug this per-kind, per-coin bucketing avoids.
fn reserve_v2_amount(ctx: &MmArc, uuid: Uuid, kind: LockedAmountV2Kind, coin: &str, amount: MmNumber) {
    let swap_ctx = match SwapsContext::from_ctx(ctx) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to reserve amount for swap {}: {}", id_for_log(&uuid), e);
            return;
        },
    };
    let mut locked = swap_ctx.locked_amounts_v2.lock().unwrap();
    let entries = locked.entry(coin.to_owned()).or_default();
    if entries.iter().any(|info| info.swap_uuid == uuid && info.kind == kind) {
        return;
    }
    entries.push(LockedAmountV2Info {
        swap_uuid: uuid,
        kind,
        locked_amount: LockedAmount {
            coin: coin.to_owned(),
            amount,
            trade_fee: None,
        },
    });
}

/// Release every entry of `kind` that `uuid` holds in `coin`'s bucket, and no
/// entry of another kind. A no-op if none exist, so callers may name a bucket
/// unconditionally, including one the swap never reserved in.
fn release_v2_amount(ctx: &MmArc, uuid: &Uuid, kind: LockedAmountV2Kind, coin: &str) {
    let swap_ctx = match SwapsContext::from_ctx(ctx) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to release amount for swap {}: {}", id_for_log(uuid), e);
            return;
        },
    };
    let mut locked = swap_ctx.locked_amounts_v2.lock().unwrap();
    if let Some(entries) = locked.get_mut(coin) {
        entries.retain(|info| !(info.swap_uuid == *uuid && info.kind == kind));
    }
}

/// Record the headroom a running V2 swap needs to spend the payment it is owed
/// (ch.52 R64).
///
/// `fee_coin` is the coin that actually pays the fee — `platform_ticker()` of
/// the counterparty coin — which is also the ledger bucket the balance checks
/// read.
fn reserve_v2_spend_headroom(ctx: &MmArc, uuid: Uuid, fee_coin: &str, headroom: MmNumber) {
    reserve_v2_amount(ctx, uuid, LockedAmountV2Kind::SpendHeadroom, fee_coin, headroom);
}

/// Release the headroom entry of `uuid` once the incoming payment has been spent
/// and the fee is no longer owed (ch.52 R64).
fn release_v2_spend_headroom(ctx: &MmArc, uuid: &Uuid, fee_coin: &str) {
    release_v2_amount(ctx, uuid, LockedAmountV2Kind::SpendHeadroom, fee_coin);
}

/// Remove every ledger entry belonging to `uuid`, whatever coin it was filed
/// under (ch.52 R59).
///
/// The two coins of the swap are not enough to find them all: an ERC20 leg files
/// its spend headroom under the platform coin, which need be neither of them.
fn release_all_v2_locked_amounts(ctx: &MmArc, uuid: &Uuid) {
    let swap_ctx = match SwapsContext::from_ctx(ctx) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to release locked amounts for swap {}: {}", id_for_log(uuid), e);
            return;
        },
    };
    let mut locked = swap_ctx.locked_amounts_v2.lock().unwrap();
    for entries in locked.values_mut() {
        entries.retain(|info| info.swap_uuid != *uuid);
    }
}

/// Get total amount of selected coin locked by all currently ongoing swaps
pub fn get_locked_amount(ctx: &MmArc, coin: &str) -> MmNumber {
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();

    // V1 locked amounts (from running_swaps)
    let swap_lock = swap_ctx.running_swaps.lock().unwrap();
    let v1_total =
        swap_lock
            .values()
            .flat_map(|swap| swap.locked_amount())
            .fold(MmNumber::from(0), |mut total_amount, locked| {
                if locked.coin == coin {
                    total_amount += locked.amount;
                }
                if let Some(trade_fee) = locked.trade_fee {
                    if trade_fee.coin == coin && !trade_fee.paid_from_trading_vol {
                        total_amount += trade_fee.amount;
                    }
                }
                total_amount
            });
    drop(swap_lock);

    // V2 locked amounts
    let locked_v2 = swap_ctx.locked_amounts_v2.lock().unwrap();
    let v2_total = locked_v2
        .get(coin)
        .map(|entries| {
            entries.iter().fold(MmNumber::from(0), |mut total, info| {
                total += info.locked_amount.amount.clone();
                if let Some(ref fee) = info.locked_amount.trade_fee {
                    if fee.coin == coin && !fee.paid_from_trading_vol {
                        total += fee.amount.clone();
                    }
                }
                total
            })
        })
        .unwrap_or_else(|| MmNumber::from(0));

    v1_total + v2_total
}

// ────────────────────────────────────────────────────────────────────────────
// get_locked_amount RPC
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GetLockedAmountReq {
    coin: String,
}

#[derive(Serialize)]
pub struct GetLockedAmountResp {
    coin: String,
    locked_amount: MmNumberMultiRepr,
}

#[derive(Debug, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum GetLockedAmountRpcError {
    #[display(fmt = "No such coin: {coin}")]
    NoSuchCoin { coin: String },
}

impl HttpStatusCode for GetLockedAmountRpcError {
    fn status_code(&self) -> StatusCode {
        match self {
            GetLockedAmountRpcError::NoSuchCoin { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<CoinFindError> for GetLockedAmountRpcError {
    fn from(e: CoinFindError) -> Self {
        match e {
            CoinFindError::NoSuchCoin { coin } => GetLockedAmountRpcError::NoSuchCoin { coin },
        }
    }
}

pub async fn get_locked_amount_rpc(
    ctx: MmArc,
    req: GetLockedAmountReq,
) -> Result<GetLockedAmountResp, MmError<GetLockedAmountRpcError>> {
    let coin = lp_coinfind_or_err(&ctx, &req.coin).await.mm_err(Into::into)?;
    let locked_amount = get_locked_amount(&ctx, &req.coin);

    // The answer shows the amount at the coin's decimals; `rational` and `fraction` stay exact.
    let mut locked_amount = MmNumberMultiRepr::from(locked_amount);
    locked_amount.decimal = display_amounts::display_truncated(&locked_amount.decimal, coin.decimals());

    Ok(GetLockedAmountResp {
        coin: req.coin,
        locked_amount,
    })
}

/// Registers an active second-generation swap of the two coins, as the V2 swap state machines do, so that the tests of
/// the checks that read the active swaps (`disable_coin`, CRD ch.43 R43.1E.3) can have a running swap.
#[cfg(test)]
pub(crate) fn add_active_swap_v2_for_test(ctx: &MmArc, uuid: Uuid, maker_coin: &str, taker_coin: &str) {
    let info = ActiveSwapV2Info {
        uuid,
        maker_coin: maker_coin.to_owned(),
        taker_coin: taker_coin.to_owned(),
        swap_type: swap_v2_common::SwapV2Type::MakerV2,
    };
    SwapsContext::from_ctx(ctx).unwrap().add_active_swap_v2(info);
}

/// Removes the swap that [`add_active_swap_v2_for_test`] registered, as the V2 swap state machines do at their end.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn remove_active_swap_v2_for_test(ctx: &MmArc, uuid: &Uuid) {
    SwapsContext::from_ctx(ctx).unwrap().remove_active_swap_v2(uuid);
}

/// Registers a running legacy swap, as the run functions of the legacy swaps do. It runs until the guard is dropped.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn register_running_swap_for_test(ctx: &MmArc, swap: Arc<dyn AtomicSwap>) -> RunningSwapGuard {
    SwapsContext::from_ctx(ctx).unwrap().register_running_swap(swap)
}

/// Runs `ask` on the claim stages of the running swap `uuid` and answers with the ticker of its maker coin. `None`: the
/// swap does not run on this node, or its run has no claim stage that can be asked. The handle of the swap is given
/// back before the answer is returned, so a caller that waits for a try does not keep the swap alive.
fn ask_running_claim<T>(ctx: &MmArc, uuid: &Uuid, ask: impl FnOnce(&ClaimRequests) -> T) -> Option<(String, T)> {
    let swap_ctx = SwapsContext::from_ctx(ctx).ok()?;
    let swap = lock_ignoring_poison(&swap_ctx.running_swaps).get(uuid).cloned()?;
    let answer = ask(swap.claim_requests()?);
    Some((swap.maker_coin().to_owned(), answer))
}

/// Get number of currently running swaps
pub fn running_swaps_num(ctx: &MmArc) -> u64 {
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();
    let swaps = swap_ctx.running_swaps.lock().unwrap();
    swaps.len() as u64
}

/// Drops every strong handle in the running-swap registry in one step. Called at node shutdown once the
/// stop signal has been observed (CRD ch.51 R58A item 3); it does not wait for swaps and stops none.
pub fn clear_running_swaps(ctx: &MmArc) {
    if let Ok(swap_ctx) = SwapsContext::from_ctx(ctx) {
        swap_ctx.clear_running_swaps();
    }
}

/// Get total amount of selected coin locked by all currently ongoing swaps except the one with selected uuid
fn get_locked_amount_by_other_swaps(ctx: &MmArc, except_uuid: &Uuid, coin: &str) -> MmNumber {
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();
    let swap_lock = swap_ctx.running_swaps.lock().unwrap();

    let v1_total = swap_lock
        .values()
        .filter(|swap| swap.uuid() != except_uuid)
        .flat_map(|swap| swap.locked_amount())
        .fold(MmNumber::from(0), |mut total_amount, locked| {
            if locked.coin == coin {
                total_amount += locked.amount;
            }
            if let Some(trade_fee) = locked.trade_fee {
                if trade_fee.coin == coin && !trade_fee.paid_from_trading_vol {
                    total_amount += trade_fee.amount;
                }
            }
            total_amount
        });
    drop(swap_lock);

    // V2 swaps reserve through their own ledger rather than the running-swap
    // registry above, so reading only the registry would report a node with
    // live V2 swaps as having balance it has already committed — admitting a
    // new swap against it (CRD ch.52 R61). The aggregate `get_locked_amount`
    // already sums both; this self-excluding variant is what every swap-start
    // balance check calls, so it must agree.
    let locked_v2 = swap_ctx.locked_amounts_v2.lock().unwrap();
    let v2_total = locked_v2
        .get(coin)
        .map(|entries| {
            entries
                .iter()
                .filter(|info| &info.swap_uuid != except_uuid)
                .fold(MmNumber::from(0), |mut total, info| {
                    total += info.locked_amount.amount.clone();
                    if let Some(ref fee) = info.locked_amount.trade_fee {
                        if fee.coin == coin && !fee.paid_from_trading_vol {
                            total += fee.amount.clone();
                        }
                    }
                    total
                })
        })
        .unwrap_or_else(|| MmNumber::from(0));

    v1_total + v2_total
}

pub fn active_swaps_using_coin(ctx: &MmArc, coin: &str) -> Result<Vec<Uuid>, String> {
    let swap_ctx = try_s!(SwapsContext::from_ctx(ctx));
    let swaps = try_s!(swap_ctx.running_swaps.lock());
    let mut uuids = vec![];
    for swap in swaps.values() {
        if swap.maker_coin() == coin || swap.taker_coin() == coin {
            uuids.push(*swap.uuid())
        }
    }
    drop(swaps);

    for swap in swap_ctx.active_swaps_v2_snapshot() {
        if swap.maker_coin == coin || swap.taker_coin == coin {
            uuids.push(swap.uuid);
        }
    }
    Ok(uuids)
}

pub fn active_swaps(ctx: &MmArc) -> Result<Vec<(Uuid, u8)>, String> {
    let swap_ctx = try_s!(SwapsContext::from_ctx(ctx));
    let swaps = try_s!(swap_ctx.running_swaps.lock());
    let mut uuids: Vec<(Uuid, u8)> = swaps.values().map(|swap| (*swap.uuid(), LEGACY_SWAP_TYPE)).collect();
    drop(swaps);

    let v2_swaps = swap_ctx.active_swaps_v2_snapshot();
    uuids.extend(v2_swaps.iter().map(|info| (info.uuid, info.swap_type as u8)));
    Ok(uuids)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct SwapConfirmationsSettings {
    pub maker_coin_confs: u64,
    pub maker_coin_nota: bool,
    pub taker_coin_confs: u64,
    pub taker_coin_nota: bool,
}

impl SwapConfirmationsSettings {
    pub fn requires_notarization(&self) -> bool { self.maker_coin_nota || self.taker_coin_nota }
}

fn coin_with_4x_locktime(ticker: &str) -> bool { matches!(ticker, "BCH" | "BTG" | "SBTC") }

#[derive(Debug)]
pub enum AtomicLocktimeVersion {
    V1,
    V2 {
        my_conf_settings: SwapConfirmationsSettings,
        other_conf_settings: SwapConfirmationsSettings,
    },
}

pub fn lp_atomic_locktime_v1(maker_coin: &str, taker_coin: &str) -> u64 {
    if maker_coin == "BTC" || taker_coin == "BTC" {
        get_payment_locktime() * 10
    } else if coin_with_4x_locktime(maker_coin) || coin_with_4x_locktime(taker_coin) {
        get_payment_locktime() * 4
    } else {
        get_payment_locktime()
    }
}

pub fn lp_atomic_locktime_v2(
    maker_coin: &str,
    taker_coin: &str,
    my_conf_settings: &SwapConfirmationsSettings,
    other_conf_settings: &SwapConfirmationsSettings,
) -> u64 {
    if maker_coin == "BTC"
        || taker_coin == "BTC"
        || coin_with_4x_locktime(maker_coin)
        || coin_with_4x_locktime(taker_coin)
        || my_conf_settings.requires_notarization()
        || other_conf_settings.requires_notarization()
    {
        get_payment_locktime() * 4
    } else {
        get_payment_locktime()
    }
}

/// Some coins are "slow" (block time is high - e.g. BTC average block time is ~10 minutes).
/// https://bitinfocharts.com/comparison/bitcoin-confirmationtime.html
/// We need to increase payment locktime accordingly when at least 1 side of swap uses "slow" coin.
pub fn lp_atomic_locktime(maker_coin: &str, taker_coin: &str, version: AtomicLocktimeVersion) -> u64 {
    match version {
        AtomicLocktimeVersion::V1 => lp_atomic_locktime_v1(maker_coin, taker_coin),
        AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        } => lp_atomic_locktime_v2(maker_coin, taker_coin, &my_conf_settings, &other_conf_settings),
    }
}

#[derive(Clone, Debug, Eq, Deserialize, PartialEq, Serialize)]
pub struct NegotiationDataV1 {
    started_at: u64,
    payment_locktime: u64,
    secret_hash: [u8; 20],
    persistent_pubkey: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Deserialize, PartialEq, Serialize)]
pub struct NegotiationDataV2 {
    started_at: u64,
    payment_locktime: u64,
    secret_hash: Vec<u8>,
    persistent_pubkey: Vec<u8>,
    maker_coin_swap_contract: Vec<u8>,
    taker_coin_swap_contract: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Deserialize, PartialEq, Serialize)]
pub struct NegotiationDataV3 {
    started_at: u64,
    payment_locktime: u64,
    secret_hash: Vec<u8>,
    maker_coin_swap_contract: Vec<u8>,
    taker_coin_swap_contract: Vec<u8>,
    maker_coin_htlc_pub: Vec<u8>,
    taker_coin_htlc_pub: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum NegotiationDataMsg {
    V1(NegotiationDataV1),
    V2(NegotiationDataV2),
    V3(NegotiationDataV3),
}

impl NegotiationDataMsg {
    pub fn started_at(&self) -> u64 {
        match self {
            NegotiationDataMsg::V1(v1) => v1.started_at,
            NegotiationDataMsg::V2(v2) => v2.started_at,
            NegotiationDataMsg::V3(v3) => v3.started_at,
        }
    }

    pub fn payment_locktime(&self) -> u64 {
        match self {
            NegotiationDataMsg::V1(v1) => v1.payment_locktime,
            NegotiationDataMsg::V2(v2) => v2.payment_locktime,
            NegotiationDataMsg::V3(v3) => v3.payment_locktime,
        }
    }

    pub fn secret_hash(&self) -> &[u8] {
        match self {
            NegotiationDataMsg::V1(v1) => &v1.secret_hash,
            NegotiationDataMsg::V2(v2) => &v2.secret_hash,
            NegotiationDataMsg::V3(v3) => &v3.secret_hash,
        }
    }

    pub fn maker_coin_htlc_pub(&self) -> &[u8] {
        match self {
            NegotiationDataMsg::V1(v1) => &v1.persistent_pubkey,
            NegotiationDataMsg::V2(v2) => &v2.persistent_pubkey,
            NegotiationDataMsg::V3(v3) => &v3.maker_coin_htlc_pub,
        }
    }

    pub fn taker_coin_htlc_pub(&self) -> &[u8] {
        match self {
            NegotiationDataMsg::V1(v1) => &v1.persistent_pubkey,
            NegotiationDataMsg::V2(v2) => &v2.persistent_pubkey,
            NegotiationDataMsg::V3(v3) => &v3.taker_coin_htlc_pub,
        }
    }

    pub fn maker_coin_swap_contract(&self) -> Option<&[u8]> {
        match self {
            NegotiationDataMsg::V1(_) => None,
            NegotiationDataMsg::V2(v2) => Some(&v2.maker_coin_swap_contract),
            NegotiationDataMsg::V3(v3) => Some(&v3.maker_coin_swap_contract),
        }
    }

    pub fn taker_coin_swap_contract(&self) -> Option<&[u8]> {
        match self {
            NegotiationDataMsg::V1(_) => None,
            NegotiationDataMsg::V2(v2) => Some(&v2.taker_coin_swap_contract),
            NegotiationDataMsg::V3(v3) => Some(&v3.taker_coin_swap_contract),
        }
    }
}

/// Width of a public-key field on the legacy swap wire (CRD ch.51 R62).
///
/// The same width the coin layer is held to by R63, seen from the message
/// layer, so the two are one constant rather than two that could drift.
pub const SWAP_WIRE_PUBKEY_LEN: usize = SWAP_HTLC_PUBKEY_LEN;

/// Width of the secret hash carried by the shape-1 negotiation payload
/// (CRD ch.51 R65). Shapes 2 and 3 carry a variable-length hash, so this is a
/// lower bound on what the fixed-width field can be narrowed to, not an
/// equality.
pub const SWAP_WIRE_SECRET_HASH_MIN_LEN: usize = 20;

/// Reject a counterparty-supplied field that cannot fill its fixed-width slot.
///
/// These fields arrive as variable-length byte sequences and are narrowed to
/// fixed-width types whose conversion indexes the slice without checking it. A
/// field shorter than the target therefore panics the swap task, and a longer
/// one is silently truncated — both reachable from a peer-supplied negotiation
/// message, so neither may be left to the conversion.
///
/// A chain whose native key is not a 33-byte secp256k1 point reaches the short
/// case honestly rather than maliciously; ch.51 R64 binds how such a key
/// occupies the field, and until a coin produces that form its negotiation must
/// fail as a length error (R62) rather than take the process down.
pub fn validate_wire_field_len(field: &[u8], expected: usize, what: &str) -> Result<(), String> {
    if field.len() < expected {
        return Err(format!("{what} is {} bytes, expected at least {expected}", field.len()));
    }
    Ok(())
}

/// Exact-width check for the public-key fields bound by ch.51 R62.
pub fn validate_wire_pubkey(field: &[u8], what: &str) -> Result<(), String> {
    if field.len() != SWAP_WIRE_PUBKEY_LEN {
        return Err(format!(
            "{what} must be exactly {SWAP_WIRE_PUBKEY_LEN} bytes, got {}",
            field.len()
        ));
    }
    Ok(())
}

/// Select the secret-hash algorithm for a legacy swap's `(maker_coin,
/// taker_coin)` pair (CRD ch.51 R71/R72).
///
/// The 20-byte `RIPEMD160(SHA-256(_))` default is correct for the ordinary
/// case, but a coin family whose own atomic-swap payment construction
/// commits to a native 32-byte hash -- Siacoin's spend-policy HTLC, Bitcoin
/// Lightning, a Tendermint-family coin's IBC-HTLC, or the Tron-VM swap
/// contract of a TRX or TRC20 coin, which locks with SHA-256 over 32 bytes
/// (CRD ch.21 R21.B6) -- has no way to accept or be satisfied by a shorter
/// external value. Whenever one of those
/// families sits on either side of the pair, both peers must independently
/// select the 32-byte `SHA-256(_)` alternate instead; the algorithm itself is
/// never carried on the wire, only its result, so this selection has to be a
/// pure function of the two coins' identities that every conforming peer
/// evaluates identically (R71).
pub fn select_secret_hash_algo(maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum) -> SecretHashAlgo {
    fn commits_to_a_native_32_byte_hash(coin: &MmCoinEnum) -> bool {
        match coin {
            MmCoinEnum::SiaCoin(_) | MmCoinEnum::TendermintCoin(_) | MmCoinEnum::TendermintToken(_) => true,
            #[cfg(not(target_arch = "wasm32"))]
            MmCoinEnum::LightningCoin(_) => true,
            // CRD ch.21 R21.B6: TRX and TRC20 only. An ETH or ERC20 coin is
            // the same variant and keeps the 20-byte default.
            MmCoinEnum::EthCoin(coin) => coin.is_tron_family(),
            _ => false,
        }
    }

    if commits_to_a_native_32_byte_hash(maker_coin) || commits_to_a_native_32_byte_hash(taker_coin) {
        SecretHashAlgo::SHA256
    } else {
        SecretHashAlgo::DHASH160
    }
}

/// Resolve the two per-coin public keys this node negotiates a legacy swap
/// with, by asking each coin (ch.51 R63).
///
/// A secp256k1 chain answers with the key it is handed — its own HTLC keypair
/// when [`SwapOps::get_htlc_key_pair`] gives one, otherwise this node's
/// persistent key (`node_pubkey`, the swap's own node key, CRD ch.05 R47) —
/// so nothing changes for it. A chain that signs with another
/// curve answers with its own key, in the 33-byte form R64 dictates. Neither
/// the negotiation message nor the swap machines become key-length-polymorphic
/// in the process: the result is exactly `SWAP_WIRE_PUBKEY_LEN` bytes either
/// way.
///
/// # Errors
///
/// Fails when either coin cannot produce a key of the bound width; the swap
/// then fails to start rather than negotiating a key it cannot sign with.
pub fn derive_htlc_pubkeys(
    node_pubkey: &Public,
    maker_coin: &MmCoinEnum,
    maker_coin_htlc_key_pair: &Option<KeyPair>,
    taker_coin: &MmCoinEnum,
    taker_coin_htlc_key_pair: &Option<KeyPair>,
) -> Result<(H264, H264), String> {
    let maker_coin_htlc_pubkey = maker_coin
        .derive_htlc_pubkey(maker_coin_htlc_key_pair.as_ref().map_or(node_pubkey, |k| k.public()))
        .map_err(|e| format!("!{}.derive_htlc_pubkey {}", maker_coin.ticker(), e))?;
    let taker_coin_htlc_pubkey = taker_coin
        .derive_htlc_pubkey(taker_coin_htlc_key_pair.as_ref().map_or(node_pubkey, |k| k.public()))
        .map_err(|e| format!("!{}.derive_htlc_pubkey {}", taker_coin.ticker(), e))?;

    Ok((
        H264::from(&maker_coin_htlc_pubkey[..]),
        H264::from(&taker_coin_htlc_pubkey[..]),
    ))
}

/// Which HTLC key a recovery rebuilt a payment's script with (CRD ch.39 R39.5.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RecoveryHtlcKeyKind {
    /// The per-swap key re-derived from the swap's saved input (CRD ch.39 R39.5.11).
    Derived,
    /// The key this node negotiated for the swap, read from the swap's saved record, with the private
    /// key saved with it.
    PerSwap,
    /// The coin's persistent key.
    Persistent,
    /// The legacy passphrase key (CRD ch.05 R46, R47): the node key of a swap an earlier build started under a
    /// global-HD login.
    LegacyPassphrase,
}

impl RecoveryHtlcKeyKind {
    pub fn label(self) -> &'static str {
        match self {
            RecoveryHtlcKeyKind::Derived => "derived per-swap key",
            RecoveryHtlcKeyKind::PerSwap => "per-swap key",
            RecoveryHtlcKeyKind::Persistent => "persistent key",
            RecoveryHtlcKeyKind::LegacyPassphrase => "legacy passphrase key",
        }
    }
}

/// The HTLC key recovery uses for one payment: the first candidate that rebuilds the script the payment pays.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecoveryHtlcKey {
    pub(crate) kind: RecoveryHtlcKeyKind,
    pub(crate) pubkey: H264,
    pub(crate) keypair: KeyPair,
}

/// Whose payment a recovery is looking at, which decides the role of this node's key in the HTLC script.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PaymentOwner {
    /// This node sent it: this node's key is the refund key.
    Mine,
    /// The counterparty sent it: this node's key is the spend key.
    Other,
}

pub(crate) struct RecoveryKeyRequest<'a> {
    pub(crate) ctx: &'a MmArc,
    pub(crate) coin: &'a MmCoinEnum,
    pub(crate) owner: PaymentOwner,
    /// The key this node negotiated for the swap, as saved with it.
    pub(crate) per_swap_pubkey: H264,
    /// The key pair re-derived from the saved swap input, for a coin that derives its per-swap HTLC key
    /// (R39.5.11); `None` for other coins.
    pub(crate) derived_keypair: Option<KeyPair>,
    /// The private key held for the saved public key besides the derived one: the one saved with the swap
    /// (a swap of an earlier build), or for a coin that does not derive its key the pair the swap holds.
    /// `None` when none is saved.
    pub(crate) saved_keypair: Option<KeyPair>,
    pub(crate) other_pubkey: &'a [u8],
    pub(crate) time_lock: u32,
    pub(crate) secret_hash: &'a [u8],
    pub(crate) payment_tx: &'a [u8],
    /// The stage tracker of the recovery this key is resolved for (R39.5.5).
    pub(crate) stages: &'a RecoveryStages,
}

/// The public key a coin negotiates for `keypair`: the pair's own public key on a secp256k1 chain.
fn htlc_pubkey_of_keypair(coin: &MmCoinEnum, keypair: &KeyPair) -> Result<H264, String> {
    let derived = try_s!(coin.derive_htlc_pubkey(keypair.public()));
    Ok(H264::from(&derived[..]))
}

/// A leg's HTLC key pair at swap start and the private key to save with the swap for it (CRD ch.39
/// R39.5.6, ch.05 R41 and R43). A coin that derives its key gets the derived pair and nothing is saved: the
/// key is derived again from `swap_unique_input` for every later use. Any other coin keeps its key and saves
/// it: the pair of [`SwapOps::get_htlc_key_pair`] (an HD key policy, Tendermint) or, for a coin with a single
/// key of its own ([`SwapOps::own_signing_key_pair`]: a single-key UTXO coin, an EVM coin with a software
/// signer), that key when it is not the node's persistent key `node_pubkey`. A coin whose key is the
/// persistent key announces the persistent key and saves nothing, which is what every coin does under an
/// iguana login.
///
/// # Errors
///
/// Fails when the coin cannot derive its key; the swap then fails to start.
pub(crate) fn start_htlc_key_pair(
    coin: &MmCoinEnum,
    node_pubkey: &Public,
    swap_unique_input: &[u8],
) -> Result<(Option<KeyPair>, Option<SerializableSecp256k1Keypair>), String> {
    if coin.derives_swap_htlc_key() {
        let pair = coin
            .derive_swap_htlc_key_pair(swap_unique_input)
            .map_err(|e| format!("!{}.derive_swap_htlc_key_pair {}", coin.ticker(), e))?;
        return Ok((Some(pair), None));
    }
    let pair = coin.get_htlc_key_pair().or_else(|| {
        coin.own_signing_key_pair()
            .filter(|own| **own.public() != **node_pubkey)
    });
    Ok((pair, pair.map(SerializableSecp256k1Keypair::from)))
}

/// The node key pair a swap that is restored runs with (CRD ch.05 R47, Decision CT): the key pair, out of the
/// node key (the internal key under a global-HD login) and the legacy passphrase key, whose public key is the
/// `my_persistent_pub` the swap's Started event recorded. It signs the swap's messages and transaction-helper
/// messages, is the HTLC key of a coin that saved no pair (R43), and signs the spend and the refund.
///
/// # Errors
///
/// A recorded key that is neither key is an error naming the swap, and the swap is not resumed.
pub(crate) fn swap_node_key_pair(ctx: &MmArc, uuid: &Uuid, recorded_persistent_pub: &[u8]) -> Result<KeyPair, String> {
    let node = ctx.secp256k1_key_pair();
    if **node.public() == *recorded_persistent_pub {
        return Ok(*node);
    }
    let legacy = ctx.legacy_passphrase_key_pair();
    if **legacy.public() == *recorded_persistent_pub {
        return Ok(*legacy);
    }
    ERR!(
        "Swap {}: the persistent key it recorded ({}) is neither the node key nor the legacy passphrase key, \
         the swap is not resumed",
        uuid,
        hex::encode(recorded_persistent_pub)
    )
}

/// Test support: the saved maker swap with its Started event recording the persistent key of `ctx`, as a swap
/// started by the node whose context this is does (CRD ch.05 R47).
#[cfg(test)]
pub(crate) fn recorded_by_maker(mut saved: MakerSavedSwap, ctx: &MmArc) -> MakerSavedSwap {
    if let MakerSwapEvent::Started(ref mut data) = saved.events[0].event {
        data.my_persistent_pub = H264::from(&**ctx.secp256k1_key_pair().public()).into();
    }
    saved
}

/// Test support: the saved taker swap with its Started event recording the persistent key of `ctx`.
#[cfg(test)]
pub(crate) fn recorded_by_taker(mut saved: TakerSavedSwap, ctx: &MmArc) -> TakerSavedSwap {
    if let TakerSwapEvent::Started(ref mut data) = saved.events[0].event {
        data.my_persistent_pub = H264::from(&**ctx.secp256k1_key_pair().public()).into();
    }
    saved
}

/// The HTLC key pair a swap holds for a leg after its Started event is replayed (CRD ch.39 R39.5.11).
///
/// A coin that does not derive its key restores the pair saved with the swap, if any. A coin that derives it
/// re-derives it from `swap_unique_input`; a swap saved by an earlier build with a random key and its private
/// key keeps that pair when the re-derived key is not the saved public key and the saved pair belongs to it.
/// When neither does, the re-derived pair is held and [`check_held_htlc_key`] reports the mismatch.
pub(crate) fn restored_htlc_key_pair(
    coin: &MmCoinEnum,
    uuid: &Uuid,
    swap_unique_input: &[u8],
    saved_pair: Option<KeyPair>,
    saved_pubkey: Option<H264>,
) -> Option<KeyPair> {
    if !coin.derives_swap_htlc_key() {
        return saved_pair;
    }
    let derived = match coin.derive_swap_htlc_key_pair(swap_unique_input) {
        Ok(derived) => derived,
        Err(e) => {
            error!(
                "Swap {}: the {} HTLC key could not be re-derived: {}",
                uuid,
                coin.ticker(),
                e
            );
            return saved_pair;
        },
    };
    // A swap that predates the negotiated-key field negotiated with its saved pair's public key.
    let Some(saved_pubkey) = saved_pubkey.or_else(|| saved_pair.map(|pair| H264::from(&**pair.public()))) else {
        return Some(derived);
    };
    if htlc_keypair_owns_pubkey(coin, &derived, &saved_pubkey) {
        return Some(derived);
    }
    match saved_pair {
        Some(saved) if htlc_keypair_owns_pubkey(coin, &saved, &saved_pubkey) => Some(saved),
        _ => Some(derived),
    }
}

/// The informative pre-check of CRD ch.39 R39.5.11 for a resumed swap: the HTLC key held for a leg must be
/// the key whose public half was negotiated and saved. A swap that fails it is not resumed: it would build
/// scripts with the saved public key and sign with a key that is not its own.
///
/// # Errors
///
/// Names the coin and the swap, never a key.
pub(crate) fn check_held_htlc_key(
    coin: &MmCoinEnum,
    uuid: &Uuid,
    held: &KeyPair,
    saved_pubkey: &H264,
) -> Result<(), String> {
    if !coin.derives_swap_htlc_key() || htlc_keypair_owns_pubkey(coin, held, saved_pubkey) {
        return Ok(());
    }
    ERR!(
        "Swap {}: the {} HTLC key re-derived from this wallet is not the HTLC public key saved with the swap -- \
         the swap was started with another wallet, or with a different private-key policy; it is not resumed. \
         Use the wallet it was started with",
        uuid,
        coin.ticker()
    )
}

/// The key pairs a recovery of a leg holds besides the persistent one (see [`RecoveryKeyRequest`]):
/// `(derived, saved)`.
pub(crate) fn recovery_key_pairs(
    coin: &MmCoinEnum,
    swap_unique_input: &[u8],
    held_pair: KeyPair,
    saved_privkey: &Option<SerializableSecp256k1Keypair>,
) -> Result<(Option<KeyPair>, Option<KeyPair>), String> {
    if coin.derives_swap_htlc_key() {
        let derived = try_s!(coin.derive_swap_htlc_key_pair(swap_unique_input));
        return Ok((
            Some(derived),
            saved_privkey.map(SerializableSecp256k1Keypair::into_inner),
        ));
    }
    Ok((None, Some(held_pair)))
}

/// The public key the already-sent check of an own payment that was not saved is made with (R39.5.11(c)).
/// A coin that derives its key searches with the key it holds: the re-derived one, so that a wallet that is not
/// the swap's finds nothing; a swap of an earlier build searches with its saved key. Any other coin searches
/// with the key saved with the swap.
pub(crate) fn already_sent_check_pubkey(
    coin: &MmCoinEnum,
    derived: &Option<KeyPair>,
    saved: &Option<KeyPair>,
    saved_pubkey: H264,
) -> Result<H264, String> {
    let Some(derived) = derived else {
        return Ok(saved_pubkey);
    };
    if saved.is_some_and(|saved| htlc_keypair_owns_pubkey(coin, &saved, &saved_pubkey)) {
        return Ok(saved_pubkey);
    }
    htlc_pubkey_of_keypair(coin, derived)
}

/// Whether `keypair` is the key pair `pubkey` was negotiated from: the public key the coin derives for the
/// pair's public half is `pubkey` (on a secp256k1 chain the pair's own public key; a coin that signs with
/// another curve derives its field from the pair).
fn htlc_keypair_owns_pubkey(coin: &MmCoinEnum, keypair: &KeyPair, pubkey: &H264) -> bool {
    coin.derive_htlc_pubkey(keypair.public())
        .is_ok_and(|derived| derived[..] == pubkey[..])
}

/// Whether a payment step skips the already-sent question (CRD ch.39 R39.11.27). It does when this process
/// started the swap (it was not restored from its saved log), the log holds no payment event of this
/// role, and either the paying coin's HTLC key is random per swap or the coin's payment id is new for each swap
/// (a TRON coin, CRD ch.51 R100, ch.21 §21.11D), so no payment of the swap can exist unless this swap sent it,
/// and a swap started a moment ago has not sent it before this step. A restored swap, a swap with a payment event
/// and every other coin keep asking (CRD ch.39 R39.11.18). One `info` line names the swap, the coin and the rule.
pub(crate) fn skips_already_sent_question(
    coin: &MmCoinEnum,
    swap_uuid: &Uuid,
    role: &str,
    started_in_this_process: bool,
    has_payment_event: bool,
) -> bool {
    if !started_in_this_process || has_payment_event {
        return false;
    }
    if coin.htlc_key_is_random_per_swap() {
        info!(
            "Swap {} ({} payment, {}): skipping the already-sent question, a swap started in this process has \
             sent nothing to this coin's per-swap HTLC script (CRD ch.39 R39.11.27)",
            id_for_log(swap_uuid),
            role,
            coin.ticker()
        );
        return true;
    }
    if coin.payment_id_is_new_per_swap() {
        info!(
            "Swap {} ({} payment, {}): skipping the already-sent question, a swap started in this process has \
             sent nothing under this coin's per-swap payment id (CRD ch.39 R39.11.27, ch.51 R100)",
            id_for_log(swap_uuid),
            role,
            coin.ticker()
        );
        return true;
    }
    false
}

/// Picks the HTLC key a recovery uses for a payment (CRD ch.39 R39.5.4 and its candidate-order amendment):
/// (1) the key re-derived from the saved swap input, (2) the private key saved with the swap that belongs to
/// the saved public key, (3) the coin's persistent key; whichever first rebuilds the script the payment pays.
/// A candidate whose public key an earlier one already has is not tried twice. A payment that matches none is
/// a hard stop.
///
/// A key is a key pair: the private key returned is the one that belongs to the public key that matched. A
/// swap record whose saved private key does not belong to its saved public key is signed with the persistent
/// key pair when the saved public key is the persistent one; otherwise the saved public key is a candidate
/// that can be matched but not signed with, and when it is the one the payment pays recovery stops, before
/// anything is built, naming the public key. A swap record that saved no private key at all (a derived key is
/// never saved) has no such candidate: with another seed the derived key simply does not pay the script.
pub(crate) async fn resolve_recovery_htlc_key(req: RecoveryKeyRequest<'_>) -> Result<RecoveryHtlcKey, String> {
    req.stages
        .enter(RecoveryStage::ResolveHtlcKey, req.coin, Some(req.payment_tx), None);
    let persistent_keypair = req.ctx.secp256k1_key_pair();
    let persistent = RecoveryHtlcKey {
        kind: RecoveryHtlcKeyKind::Persistent,
        pubkey: H264::from(&**persistent_keypair.public()),
        keypair: *persistent_keypair,
    };
    // The legacy passphrase key (CRD ch.05 R47) is one more candidate when it is another key than the node key.
    let legacy_keypair = req.ctx.legacy_passphrase_key_pair();
    let legacy = RecoveryHtlcKey {
        kind: RecoveryHtlcKeyKind::LegacyPassphrase,
        pubkey: H264::from(&**legacy_keypair.public()),
        keypair: *legacy_keypair,
    };
    // Each candidate is a public key to match the payment with and, if one is held, the key pair that signs.
    let mut candidates: Vec<(RecoveryHtlcKeyKind, H264, Option<KeyPair>)> = Vec::with_capacity(4);
    if let Some(derived) = req.derived_keypair {
        let pubkey = try_s!(htlc_pubkey_of_keypair(req.coin, &derived));
        candidates.push((RecoveryHtlcKeyKind::Derived, pubkey, Some(derived)));
    }
    let saved_candidate = match req.saved_keypair {
        Some(saved) if htlc_keypair_owns_pubkey(req.coin, &saved, &req.per_swap_pubkey) => {
            Some((RecoveryHtlcKeyKind::PerSwap, req.per_swap_pubkey, Some(saved)))
        },
        Some(_) if persistent.pubkey == req.per_swap_pubkey => {
            Some((persistent.kind, persistent.pubkey, Some(persistent.keypair)))
        },
        Some(_) if legacy.pubkey == req.per_swap_pubkey => Some((legacy.kind, legacy.pubkey, Some(legacy.keypair))),
        Some(_) => Some((RecoveryHtlcKeyKind::PerSwap, req.per_swap_pubkey, None)),
        None => None,
    };
    if let Some(candidate) = saved_candidate {
        if !candidates.iter().any(|(_, pubkey, _)| *pubkey == candidate.1) {
            candidates.push(candidate);
        }
    }
    if !candidates.iter().any(|(_, pubkey, _)| *pubkey == persistent.pubkey) {
        candidates.push((persistent.kind, persistent.pubkey, Some(persistent.keypair)));
    }
    // True when the legacy key is a candidate of its own, besides the swap's keys and the node key.
    let legacy_is_extra = !candidates.iter().any(|(_, pubkey, _)| *pubkey == legacy.pubkey);
    if legacy_is_extra {
        candidates.push((legacy.kind, legacy.pubkey, Some(legacy.keypair)));
    }
    if let Some(derived) = req.derived_keypair {
        let derived_pubkey = try_s!(htlc_pubkey_of_keypair(req.coin, &derived));
        if derived_pubkey != req.per_swap_pubkey {
            // R39.5.11 informative pre-check: said once, whatever the outcome of the candidates.
            warn!(
                "Swap recovery of a {} payment: the HTLC key re-derived from this wallet is not the HTLC public \
                 key saved with the swap -- the swap was made with another wallet, or an earlier build saved its \
                 own key",
                req.coin.ticker()
            );
        }
    }

    let mut other_script_payment = None;
    for (kind, pubkey, keypair) in &candidates {
        let (first, second) = match req.owner {
            PaymentOwner::Mine => (pubkey.as_slice(), req.other_pubkey),
            PaymentOwner::Other => (req.other_pubkey, pubkey.as_slice()),
        };
        match try_s!(
            req.coin
                .check_payment_pays_htlc(req.time_lock, first, second, req.secret_hash, req.payment_tx)
                .await
        ) {
            HtlcPaymentCheck::Pays => {
                let Some(keypair) = keypair else {
                    return ERR!(
                        "No private key is held for the HTLC public key {}, which the {} payment pays: the \
                         private key saved with the swap does not belong to it and it is not the persistent \
                         key -- recovery stops before anything is built",
                        hex::encode(pubkey.as_slice()),
                        req.coin.ticker()
                    );
                };
                info!(
                    "Swap recovery of a {} payment: the {} rebuilds the HTLC script it pays",
                    req.coin.ticker(),
                    kind.label()
                );
                return Ok(RecoveryHtlcKey {
                    kind: *kind,
                    pubkey: *pubkey,
                    keypair: *keypair,
                });
            },
            HtlcPaymentCheck::PaysAnotherScript { payment_id } => other_script_payment = Some(payment_id),
        }
    }

    // Every candidate either returned above or recorded the payment's id, and there is always one candidate.
    let Some(payment_id) = other_script_payment else {
        return ERR!("No HTLC key candidate was checked against the payment");
    };
    // The swap's own key is the legacy key (a swap of an earlier build under a global-HD login): name the keys that
    // were really tried, the swap's key as the legacy key it is.
    let swaps_key_is_legacy = req.per_swap_pubkey == legacy.pubkey && legacy.pubkey != persistent.pubkey;
    let tried = if swaps_key_is_legacy {
        let labels: Vec<&str> = candidates
            .iter()
            .map(|(kind, pubkey, _)| {
                if *pubkey == legacy.pubkey {
                    RecoveryHtlcKeyKind::LegacyPassphrase.label()
                } else {
                    kind.label()
                }
            })
            .collect();
        format!("the {} were tried", labels.join(" and the "))
    } else {
        let tried = match candidates.len() - usize::from(legacy_is_extra) {
            1 => "the swap's key, which is also the persistent key, was tried",
            2 => "both the swap's per-swap key and the persistent key were tried",
            _ => "the swap's re-derived key, its saved key and the persistent key were tried",
        };
        tried.to_owned()
    };
    let tried_legacy = if legacy_is_extra && !swaps_key_is_legacy {
        ", and so was the legacy passphrase key"
    } else {
        ""
    };
    ERR!(
        "Payment tx {} output 0 does not pay the HTLC script this swap negotiated: {}{} -- this payment cannot be \
         recovered automatically",
        payment_id,
        tried,
        tried_legacy
    )
}

/// Data to be exchanged and validated on swap start, the replacement of LP_pubkeys_data, LP_choosei_data, etc.
#[derive(Debug, Default, Deserializable, Eq, PartialEq, Serializable)]
struct SwapNegotiationData {
    started_at: u64,
    payment_locktime: u64,
    secret_hash: H160,
    persistent_pubkey: H264,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TransactionIdentifier {
    /// Raw bytes of signed transaction in hexadecimal string, this should be sent as is to send_raw_transaction RPC to broadcast the transaction
    tx_hex: BytesJson,
    /// Transaction hash in hexadecimal format
    tx_hash: BytesJson,
    /// Set on the identifier of a refund that the chain made by itself (CRD ch.18, status note of 2026-12-29 after
    /// D18.11.3, item 3): the HTLC id and the closing height. Written only for such a refund; a record without it reads
    /// as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chain_refund: Option<coins::ChainRefund>,
}

impl TransactionIdentifier {
    /// Whether this is the placeholder of a claim read from the HTLC record: empty transaction bytes, the SHA-256 of
    /// the empty byte string as the hash, and no refund by the chain (that placeholder has the same bytes and hash).
    /// The caller also asks the coin whether it refunds payments by the chain.
    pub(crate) fn is_record_claim_placeholder(&self) -> bool {
        self.tx_hex.0.is_empty()
            && self.chain_refund.is_none()
            && hex::encode(&self.tx_hash.0) == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    }

    /// The identifier of `tx`, a transaction the node found or sent. A placeholder that stands for a refund by the
    /// chain keeps the HTLC id and the closing height it carries (CRD ch.18 D18.11.3 option (b)).
    pub(crate) fn of_transaction(tx: &TransactionEnum) -> TransactionIdentifier {
        // The stand-in for a claim that was not found is named by the empty placeholder (item 2 of the note).
        if let Some((tx_hex, tx_hash)) = tx.record_claim_placeholder() {
            return TransactionIdentifier {
                tx_hex: tx_hex.into(),
                tx_hash,
                chain_refund: None,
            };
        }
        TransactionIdentifier {
            tx_hex: tx.tx_hex().into(),
            tx_hash: tx.tx_hash(),
            chain_refund: tx.chain_refund().cloned(),
        }
    }

    /// The empty transaction identifier of CRD ch.51 R14: empty transaction bytes and an empty hash. A refund event
    /// carries it when the swap contract shows the refund and no node returned its transaction (CRD ch.51, status
    /// note of 2026-12-19 after R118, item 3).
    pub(crate) fn empty() -> TransactionIdentifier {
        TransactionIdentifier {
            tx_hex: Vec::new().into(),
            tx_hash: Vec::new().into(),
            chain_refund: None,
        }
    }
}

#[cfg(test)]
mod ironwood_freeze_margin_tests {
    use super::*;

    /// The swap depth of an EVM coin (CRD ch.35, status note of 2026-12-19, item 2) is computed in `coins` from the
    /// longest default lock time: the default payment lock time, which lives here, times 4, the factor the settings
    /// form gives a pair with a slow coin. This test stops the two drifting.
    #[cfg(not(feature = "custom-swap-locktime"))]
    #[test]
    fn evm_swap_depth_uses_the_longest_default_lock_time() {
        let settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        assert_eq!(coins::eth::DEFAULT_SWAP_LOCK_S, get_payment_locktime() * 4);
        assert_eq!(
            coins::eth::DEFAULT_SWAP_LOCK_S,
            lp_atomic_locktime_v2("BTC", "ETH", &settings, &settings)
        );
    }

    /// A shielded coin that cannot yet build Ironwood-era transactions stops
    /// entering new swaps `coins::z_coin::IRONWOOD_SWAP_FREEZE_MARGIN_SECS` before
    /// its upgrade, so that a payment made in the last tradeable second is still
    /// spendable or refundable before activation.
    ///
    /// That margin has to be a constant in `coins`, because the locktime rules live
    /// here and this crate depends on `coins` rather than the other way round. This
    /// test is what stops the two drifting: if the locktime or its multipliers
    /// change, the margin must be raised to match.
    #[test]
    fn payment_locktime_covers_ironwood_freeze_margin() {
        // The longest lock the framework produces: the maker leg (`* 2`) under the
        // legacy slow-coin rule (`* 10`, `lp_atomic_locktime_v1`), which a peer
        // negotiating without confirmation settings can still reach.
        let longest_maker_payment_lock = get_payment_locktime() * 10 * 2;
        assert!(
            coins::z_coin::IRONWOOD_SWAP_FREEZE_MARGIN_SECS >= longest_maker_payment_lock,
            "Ironwood freeze margin {}s no longer covers the longest maker payment lock {}s \
             (payment locktime {}s); raise IRONWOOD_SWAP_FREEZE_MARGIN_SECS in coins::z_coin",
            coins::z_coin::IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            longest_maker_payment_lock,
            get_payment_locktime()
        );

        // And the refund grace the swap machines add on top of the lock.
        let longest_wait_refund_until = longest_maker_payment_lock + 3700;
        assert!(
            coins::z_coin::IRONWOOD_SWAP_FREEZE_MARGIN_SECS >= longest_wait_refund_until,
            "Ironwood freeze margin {}s does not cover the refund deadline {}s",
            coins::z_coin::IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            longest_wait_refund_until
        );
    }
}

#[cfg(test)]
mod wire_field_tests {
    use super::*;

    /// ch.51 R62: a key field is exactly 33 bytes, and any other width is a
    /// length error rather than something the narrowing conversion has to cope
    /// with. The conversion indexes the slice unchecked, so a short field would
    /// otherwise panic the swap task on a peer-supplied message.
    #[test]
    fn wire_pubkey_accepts_only_the_bound_width() {
        assert!(validate_wire_pubkey(&[0u8; SWAP_WIRE_PUBKEY_LEN], "k").is_ok());

        // A 32-byte ed25519 key is the honest short case: until it is padded to
        // the bound width (R64) it must be refused, not truncated or panicked on.
        assert!(validate_wire_pubkey(&[0u8; 32], "k").is_err());

        assert!(validate_wire_pubkey(&[], "k").is_err());
        assert!(validate_wire_pubkey(&[0u8; 34], "k").is_err());
    }

    /// R64's padding convention makes an ed25519 key acceptable: native bytes
    /// first, trailing zero. Guards the width, not the curve.
    #[test]
    fn ed25519_key_padded_to_the_bound_width_is_accepted() {
        let mut padded = [7u8; SWAP_WIRE_PUBKEY_LEN];
        padded[SWAP_WIRE_PUBKEY_LEN - 1] = 0;
        assert!(validate_wire_pubkey(&padded, "k").is_ok());
        assert_eq!(&padded[..32], &[7u8; 32], "native key occupies the leading bytes");
    }

    /// R65: the secret hash is fixed-width in shape 1 but variable in shapes 2
    /// and 3, so the guard is a lower bound — enough to keep the narrowing
    /// conversion in range without rejecting a legitimately wider hash.
    #[test]
    fn secret_hash_guard_is_a_lower_bound() {
        assert!(validate_wire_field_len(&[0u8; 20], SWAP_WIRE_SECRET_HASH_MIN_LEN, "h").is_ok());
        assert!(validate_wire_field_len(&[0u8; 32], SWAP_WIRE_SECRET_HASH_MIN_LEN, "h").is_ok());
        assert!(validate_wire_field_len(&[0u8; 19], SWAP_WIRE_SECRET_HASH_MIN_LEN, "h").is_err());
    }
}

#[cfg(test)]
mod persisted_event_vocabulary_tests {
    use super::maker_swap::{MAKER_ERROR_EVENTS, MAKER_SUCCESS_EVENTS};
    use super::taker_swap::{TAKER_ERROR_EVENTS, TAKER_SUCCESS_EVENTS};

    /// Pin the legacy persisted event vocabularies.
    ///
    /// The saved-swap JSON is a public compatibility surface: deployed peers
    /// and GUIs read these lists, and CRD ch.44 R44.8A.3/.4 binds the names
    /// each side's parser accepts. Nothing else in this tree checks them
    /// against a fixed expectation — the recreate-swap fixtures derive them
    /// from these same constants, so they agree by construction, and the
    /// integration tests that use them need a live network.
    ///
    /// So this test exists to make a change deliberate rather than silent:
    /// adding, removing, renaming or reordering an event must be accompanied
    /// by updating this list and the chapter that binds it.
    #[test]
    fn legacy_event_vocabulary_is_pinned() {
        assert_eq!(
            TAKER_SUCCESS_EVENTS.as_slice(),
            [
            "Started",
            "Negotiated",
            "TakerFeeSent",
            "TakerPaymentInstructionsReceived",
            "MakerPaymentReceived",
            "MakerPaymentWaitConfirmStarted",
            "MakerPaymentValidatedAndConfirmed",
            "TakerPaymentSent",
            "WatcherMessageSent",
            "TakerPaymentSpent",
            "MakerPaymentSpent",
            "MakerPaymentSpendConfirmed",
            "MakerPaymentSpentByWatcher",
            "TakerPaymentRefundStarted",
            "TakerPaymentRefundFinished",
            "TakerPaymentRefundedByWatcher",
            "Finished",
            ],
            "TAKER_SUCCESS_EVENTS is a persisted compatibility surface (CRD ch.44 R44.8A); changing it must be deliberate"
        );
        assert_eq!(
            TAKER_ERROR_EVENTS.as_slice(),
            [
            "StartFailed",
            "NegotiateFailed",
            "TakerFeeSendFailed",
            "MakerPaymentValidateFailed",
            "MakerPaymentWaitConfirmFailed",
            "TakerPaymentTransactionFailed",
            "TakerPaymentWaitConfirmFailed",
            "TakerPaymentDataSendFailed",
            "TakerPaymentWaitForSpendFailed",
            "MakerPaymentSpendFailed",
            "MakerPaymentSpendConfirmFailed",
            "TakerPaymentWaitRefundStarted",
            "TakerPaymentRefunded",
            "TakerPaymentRefundFailed",
            ],
            "TAKER_ERROR_EVENTS is a persisted compatibility surface (CRD ch.44 R44.8A); changing it must be deliberate"
        );
        assert_eq!(
            MAKER_SUCCESS_EVENTS.as_slice(),
            [
            "Started",
            "Negotiated",
            "MakerPaymentInstructionsReceived",
            "TakerFeeValidated",
            "MakerPaymentSent",
            "TakerPaymentReceived",
            "TakerPaymentWaitConfirmStarted",
            "TakerPaymentValidatedAndConfirmed",
            "TakerPaymentSpent",
            "TakerPaymentSpendConfirmStarted",
            "TakerPaymentSpendConfirmed",
            "MakerPaymentRefundStarted",
            "MakerPaymentRefundFinished",
            "Finished",
            ],
            "MAKER_SUCCESS_EVENTS is a persisted compatibility surface (CRD ch.44 R44.8A); changing it must be deliberate"
        );
        assert_eq!(
            MAKER_ERROR_EVENTS.as_slice(),
            [
            "StartFailed",
            "NegotiateFailed",
            "TakerFeeValidateFailed",
            "MakerPaymentTransactionFailed",
            "MakerPaymentDataSendFailed",
            "MakerPaymentWaitConfirmFailed",
            "TakerPaymentValidateFailed",
            "TakerPaymentWaitConfirmFailed",
            "TakerPaymentSpendFailed",
            "TakerPaymentSpendConfirmFailed",
            "MakerPaymentWaitRefundStarted",
            "MakerPaymentRefunded",
            "MakerPaymentRefundFailed",
            ],
            "MAKER_ERROR_EVENTS is a persisted compatibility surface (CRD ch.44 R44.8A); changing it must be deliberate"
        );
    }

    /// The test helpers hold a copy of the lists for the integration tests, which CI does not all run.
    #[test]
    fn test_helpers_use_the_pinned_vocabulary() {
        use mm2_test_helpers::for_tests;

        assert_eq!(for_tests::TAKER_SUCCESS_EVENTS, TAKER_SUCCESS_EVENTS);
        assert_eq!(for_tests::TAKER_ERROR_EVENTS, TAKER_ERROR_EVENTS);
        assert_eq!(for_tests::MAKER_SUCCESS_EVENTS, MAKER_SUCCESS_EVENTS);
        assert_eq!(for_tests::MAKER_ERROR_EVENTS, MAKER_ERROR_EVENTS);
    }
}

#[cfg(test)]
mod v2_spend_headroom_tests {
    use super::*;
    use common::new_uuid;
    use mm2_core::mm_ctx::MmCtxBuilder;

    fn test_ctx() -> MmArc {
        MmCtxBuilder::default()
            .with_conf(json::json!({"netid": 8762}))
            .into_mm_arc()
    }

    /// The shape V1 files its counterparty-spend reservation in: zero volume,
    /// carrying the coin's own fee descriptor (ch.51 R54/R55, and see
    /// `TakerSwap::locked_amount`). Placed in the V2 ledger so that both shapes
    /// are scored by the same predicate — which ch.52 R62 requires the two totals
    /// to share anyway.
    fn v1_shaped_headroom_total(fee: &TradeFee) -> MmNumber {
        let ctx = test_ctx();
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        swap_ctx
            .locked_amounts_v2
            .lock()
            .unwrap()
            .entry(fee.coin.clone())
            .or_default()
            .push(LockedAmountV2Info {
                swap_uuid: new_uuid(),
                kind: LockedAmountV2Kind::Volume,
                locked_amount: LockedAmount {
                    coin: fee.coin.clone(),
                    amount: MmNumber::from(0),
                    trade_fee: Some(fee.clone()),
                },
            });
        get_locked_amount(&ctx, &fee.coin)
    }

    fn v2_headroom_total(fee: &TradeFee) -> MmNumber {
        let ctx = test_ctx();
        reserve_v2_spend_headroom(&ctx, new_uuid(), &fee.coin, fee_reservable_amount(fee));
        get_locked_amount(&ctx, &fee.coin)
    }

    /// A UTXO spend pays the miner out of the HTLC output it is claiming, so no
    /// balance has to stay free for it. An EVM spend burns gas from the account,
    /// so it does. These are the two coin families on the V2 surface, and they are
    /// the reason the answer cannot be "reserve the fee" or "reserve nothing".
    fn utxo_style_fee() -> TradeFee {
        TradeFee {
            coin: "MARTY".into(),
            amount: MmNumber::from("0.00001"),
            paid_from_trading_vol: true,
        }
    }

    fn evm_style_fee() -> TradeFee {
        TradeFee {
            coin: "ETH".into(),
            amount: MmNumber::from("0.0021"),
            paid_from_trading_vol: false,
        }
    }

    /// ch.52 R64 with ch.51 R54/R55: closing the V2 gap only helps if the two
    /// protocols then answer the same question the same way, since one node runs
    /// both and `max_taker_vol` sums them.
    #[test]
    fn v2_spend_headroom_agrees_with_the_v1_reservation() {
        for (label, fee) in [
            ("a fee paid out of the payment being claimed", utxo_style_fee()),
            ("a fee burned from our own balance", evm_style_fee()),
        ] {
            assert_eq!(
                v1_shaped_headroom_total(&fee),
                v2_headroom_total(&fee),
                "V1 and V2 must reserve the same amount for {label}"
            );
        }

        // And the answers are actually different from each other, so the
        // agreement above is not two zeroes agreeing by accident.
        assert_eq!(v2_headroom_total(&utxo_style_fee()), MmNumber::from(0));
        assert_eq!(v2_headroom_total(&evm_style_fee()), MmNumber::from("0.0021"));
    }

    /// Both directions, as `finished_swap_releases_its_reservation` does for the
    /// legacy registry: reserving must be visible, and releasing must undo it.
    /// A headroom that were never released would shrink `max_taker_vol` for the
    /// life of the process, the ledger being in-memory only (ch.52 R65).
    #[test]
    fn v2_spend_headroom_is_held_until_the_incoming_payment_is_spent() {
        let ctx = test_ctx();
        let uuid = new_uuid();
        let fee = evm_style_fee();

        assert_eq!(
            get_locked_amount(&ctx, &fee.coin),
            MmNumber::from(0),
            "nothing is reserved before the swap initialises"
        );

        reserve_v2_spend_headroom(&ctx, uuid, &fee.coin, fee_reservable_amount(&fee));
        assert_eq!(
            get_locked_amount(&ctx, &fee.coin),
            MmNumber::from("0.0021"),
            "a live swap must hold the fee it needs to claim what it is owed"
        );

        // Re-applying the same event must not double-reserve; a resume can apply
        // it a second time (ch.52 R63).
        reserve_v2_spend_headroom(&ctx, uuid, &fee.coin, fee_reservable_amount(&fee));
        assert_eq!(
            get_locked_amount(&ctx, &fee.coin),
            MmNumber::from("0.0021"),
            "reserving twice for one swap must not reserve twice"
        );

        release_v2_spend_headroom(&ctx, &uuid, &fee.coin);
        assert_eq!(
            get_locked_amount(&ctx, &fee.coin),
            MmNumber::from(0),
            "once the payment is spent the fee is no longer owed"
        );
    }

    /// ch.52 R61: the self-excluding total is what every swap-start balance check
    /// reads, so a headroom invisible to it would admit a second swap against the
    /// balance the first needs to collect — the failure R61 was written for,
    /// reached by a different route.
    #[test]
    fn v2_spend_headroom_is_visible_to_the_self_excluding_total() {
        let ctx = test_ctx();
        let holder = new_uuid();
        let other = new_uuid();
        let fee = evm_style_fee();

        reserve_v2_spend_headroom(&ctx, holder, &fee.coin, fee_reservable_amount(&fee));

        assert_eq!(
            get_locked_amount_by_other_swaps(&ctx, &other, &fee.coin),
            MmNumber::from("0.0021"),
            "another swap's balance check must see the headroom"
        );
        assert_eq!(
            get_locked_amount_by_other_swaps(&ctx, &holder, &fee.coin),
            MmNumber::from(0),
            "a swap must not block itself"
        );
    }

    /// An ERC20 leg files its headroom under the platform coin, which need be
    /// neither of the swap's two coins — and which may equally well be one of
    /// them, when the other leg is that same platform coin. Both cases have to
    /// work: the volume entry must not carry the headroom away with it, and
    /// termination must still find the headroom to release (ch.52 R59).
    #[test]
    fn erc20_headroom_shares_a_bucket_with_the_volume_entry_without_colliding() {
        let ctx = test_ctx();
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        let uuid = new_uuid();

        // Volume reserved in ETH, headroom for spending an ERC20 payment also
        // billed to ETH: one bucket, two entries, one swap.
        swap_ctx
            .locked_amounts_v2
            .lock()
            .unwrap()
            .entry("ETH".to_owned())
            .or_default()
            .push(LockedAmountV2Info {
                swap_uuid: uuid,
                kind: LockedAmountV2Kind::Volume,
                locked_amount: LockedAmount {
                    coin: "ETH".into(),
                    amount: MmNumber::from("1"),
                    trade_fee: None,
                },
            });
        reserve_v2_spend_headroom(&ctx, uuid, "ETH", MmNumber::from("0.0021"));
        assert_eq!(get_locked_amount(&ctx, "ETH"), MmNumber::from("1.0021"));

        // The payment goes out: the volume is committed, the headroom is not.
        if let Some(entries) = swap_ctx.locked_amounts_v2.lock().unwrap().get_mut("ETH") {
            entries.retain(|info| info.swap_uuid != uuid || info.kind != LockedAmountV2Kind::Volume);
        }
        assert_eq!(
            get_locked_amount(&ctx, "ETH"),
            MmNumber::from("0.0021"),
            "committing the volume must leave the headroom standing"
        );

        release_all_v2_locked_amounts(&ctx, &uuid);
        assert_eq!(
            get_locked_amount(&ctx, "ETH"),
            MmNumber::from(0),
            "termination must clear every bucket the swap wrote to"
        );
    }

    /// ch.52 R58/V5: this is the shape the volume entry used before this fix —
    /// one `LockedAmountV2Info`, filed under the trading coin's bucket, with the
    /// send fee nested inside as a `TradeFee` naming whatever coin the fee is
    /// actually billed to. `get_locked_amount` only ever checks a nested
    /// `trade_fee` against the bucket it is iterating, never against the fee's
    /// own coin — so a fee that disagrees with its bucket, which is exactly what
    /// an ERC20 leg's platform-coin gas fee does, was silently uncounted
    /// everywhere: not in the trading coin's total, and not in the fee's own
    /// coin's total either. Confirms the defect this fix closes actually existed
    /// in the shape the old code produced, independent of any code this commit
    /// changed.
    #[test]
    fn nested_trade_fee_naming_a_different_coin_than_its_bucket_was_invisible() {
        let ctx = test_ctx();
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        swap_ctx
            .locked_amounts_v2
            .lock()
            .unwrap()
            .entry("MYTOKEN".to_owned())
            .or_default()
            .push(LockedAmountV2Info {
                swap_uuid: new_uuid(),
                kind: LockedAmountV2Kind::Volume,
                locked_amount: LockedAmount {
                    coin: "MYTOKEN".into(),
                    amount: MmNumber::from("1"),
                    trade_fee: Some(TradeFee {
                        coin: "ETH".into(),
                        amount: MmNumber::from("0.01"),
                        paid_from_trading_vol: false,
                    }),
                },
            });

        assert_eq!(
            get_locked_amount(&ctx, "MYTOKEN"),
            MmNumber::from("1"),
            "the volume amount is still counted in its own bucket"
        );
        assert_eq!(
            get_locked_amount(&ctx, "ETH"),
            MmNumber::from(0),
            "but the nested fee, naming a coin other than the bucket it was filed under, was invisible everywhere — the real gas fee this represents was never reserved"
        );
    }

    /// The fix for the test above: the send fee is its own ledger entry, in its
    /// own coin's bucket, rather than nested inside the volume entry (ch.52 R58,
    /// closing V5). Mirrors `finished_swap_releases_its_reservation` and
    /// `erc20_headroom_shares_a_bucket_with_the_volume_entry_without_colliding`:
    /// both directions, plus idempotency and a shared-bucket case.
    #[test]
    fn send_fee_in_a_different_coin_than_the_trading_coin_is_reserved_and_released_in_its_own_bucket() {
        let ctx = test_ctx();
        let uuid = new_uuid();

        // A token traded against its own platform coin's gas: the volume lives
        // under the token, the send fee under the platform coin.
        reserve_v2_amount(&ctx, uuid, LockedAmountV2Kind::Volume, "MYTOKEN", MmNumber::from("1"));
        reserve_v2_amount(&ctx, uuid, LockedAmountV2Kind::SendFee, "ETH", MmNumber::from("0.01"));

        assert_eq!(get_locked_amount(&ctx, "MYTOKEN"), MmNumber::from("1"));
        assert_eq!(
            get_locked_amount(&ctx, "ETH"),
            MmNumber::from("0.01"),
            "the send fee must be visible in its own coin's bucket, unlike the nested shape above"
        );

        // A resume re-derives its reservations by reading the persisted log
        // back (R63); re-applying the same event must not double-reserve.
        reserve_v2_amount(&ctx, uuid, LockedAmountV2Kind::SendFee, "ETH", MmNumber::from("0.01"));
        assert_eq!(get_locked_amount(&ctx, "ETH"), MmNumber::from("0.01"));

        // The payment is broadcast: both halves were committed together and
        // release together, whether or not they shared a bucket.
        release_v2_amount(&ctx, &uuid, LockedAmountV2Kind::Volume, "MYTOKEN");
        release_v2_amount(&ctx, &uuid, LockedAmountV2Kind::SendFee, "ETH");
        assert_eq!(get_locked_amount(&ctx, "MYTOKEN"), MmNumber::from(0));
        assert_eq!(get_locked_amount(&ctx, "ETH"), MmNumber::from(0));
    }
}

#[cfg(test)]
mod secret_hash_algo_selection_tests {
    use super::*;
    use coins::TestCoin;

    // The overwhelmingly common case, and the one this repository's swap
    // test suite already builds coin pairs for throughout
    // (`MmCoinEnum::Test`) -- confirms the default stays the 20-byte
    // algorithm when neither side is one of the R72-named families.
    #[test]
    fn an_ordinary_pair_selects_the_20_byte_default() {
        let a = MmCoinEnum::Test(TestCoin::default());
        let b = MmCoinEnum::Test(TestCoin::default());
        assert!(matches!(select_secret_hash_algo(&a, &b), SecretHashAlgo::DHASH160));
    }

    // NOT independently tested here: that Sia, Tendermint, TendermintToken,
    // and (off-wasm32) Lightning select the 32-byte alternate. This
    // repository's test infrastructure has no lightweight way to construct a
    // functional SiaCoin/TendermintToken/LightningCoin (each wraps a real API
    // client, unlike the MmCoinEnum::Test double used above; a Tendermint
    // platform coin is built in `with_real_coins` below, but only for a pair
    // with TRX, which the TRON arm decides on its own), and a test that
    // merely re-typed the same family list a second time to compare against
    // itself would pass regardless of whether `select_secret_hash_algo`'s
    // match arms were ever kept in sync with it — worse than no test, since
    // it would look like coverage. That branch is verified by CRD ch.51 R72
    // cross-reference and code review instead (see the doc comment on
    // `select_secret_hash_algo` above); a real regression test needs test
    // doubles for these coin families that do not exist yet.

    // The selection has one caller, the maker's start of a new swap, and its
    // result is saved with the swap. Every later step, a restart included,
    // reads the saved bytes: a record keeps the hash it was started with,
    // whatever the selection would answer for its pair today, and a record
    // from before the member existed keeps the 20-byte default.
    #[test]
    fn a_saved_maker_record_keeps_the_hash_it_was_started_with() {
        use super::maker_swap::{maker_htlc_key_input, MakerSwapData};

        let secret = [0x33u8; 32];
        for algo in [SecretHashAlgo::DHASH160, SecretHashAlgo::SHA256] {
            let saved_hash = algo.hash_secret(&secret);
            let data = MakerSwapData {
                secret: secret.into(),
                secret_hash: Some(saved_hash.clone().into()),
                ..Default::default()
            };
            assert_eq!(maker_htlc_key_input(&data), saved_hash);
        }

        let before_the_member = MakerSwapData {
            secret: secret.into(),
            secret_hash: None,
            ..Default::default()
        };
        assert_eq!(
            maker_htlc_key_input(&before_the_member),
            SecretHashAlgo::DHASH160.hash_secret(&secret)
        );
    }

    /// CRD ch.21 R21.B6, ch.51 R72: the selection over real coins of the EVM
    /// variant, which holds TRX and TRC20 next to ETH and ERC20.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) mod with_real_coins {
        use super::*;
        use coins::eth::eth_coin_from_conf_and_request;
        use coins::eth::tron::tron_coin_from_conf_and_request;
        use coins::tendermint::{tendermint_coin_from_conf_and_request, RpcNode};
        use coins::CoinProtocol;
        use common::block_on;
        use mm2_core::mm_ctx::MmCtxBuilder;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        /// Nothing listens on port 1 of the loopback interface; building a TRON or a Tendermint coin asks no node.
        const NO_NODE: &str = "http://127.0.0.1:1";
        const KEY: [u8; 32] = [1u8; 32];

        /// An ordinary coin, of no family the selection names; a UTXO coin reaches the same arm.
        fn plain() -> MmCoinEnum { MmCoinEnum::Test(TestCoin::new("DOC")) }

        fn tron(ctx: &MmArc, ticker: &str, protocol: Json) -> MmCoinEnum {
            let conf = json::json!({ "coin": ticker, "mm2": 1, "decimals": 6, "protocol": protocol });
            let protocol = CoinProtocol::from_conf_json(conf["protocol"].clone()).unwrap();
            let request =
                json::json!({ "urls": [NO_NODE], "swap_contract_address": "TTTzsLDg81qoUkiEbeHsKbXZ4rWi1uFpo3" });
            let coin = block_on(tron_coin_from_conf_and_request(
                ctx, ticker, &conf, &request, &KEY, protocol,
            ))
            .unwrap_or_else(|e| panic!("cannot build {ticker}: {e}"));
            MmCoinEnum::from(coin)
        }

        pub(crate) fn trx(ctx: &MmArc) -> MmCoinEnum {
            tron(
                ctx,
                "TRX",
                json::json!({ "type": "TRX", "protocol_data": { "network": "Nile" } }),
            )
        }

        fn trc20(ctx: &MmArc) -> MmCoinEnum {
            tron(
                ctx,
                "USDT-TRC20",
                json::json!({ "type": "TRC20", "protocol_data": {
                    "platform": "TRX", "contract_address": "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t" } }),
            )
        }

        /// A loopback JSON-RPC node that answers every request with a string result, which is all the build of an
        /// EVM coin asks (the client version). Its thread stops when the value is dropped.
        pub(crate) struct EvmStub {
            url: String,
            stop: Arc<AtomicBool>,
        }

        impl Drop for EvmStub {
            fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
        }

        fn serve(mut stream: TcpStream) {
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let body_start = loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
                let Some(head_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
                let content_length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if raw.len() >= head_end + 4 + content_length {
                    break head_end + 4;
                }
            };
            let request: Json = json::from_slice(&raw[body_start..]).unwrap_or(Json::Null);
            let reply = json::json!({ "jsonrpc": "2.0", "id": request["id"], "result": "stub" }).to_string();
            let response = format!(
                "HTTP/1.1 200 Stub\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(response.as_bytes()).ok();
            stream.flush().ok();
        }

        impl EvmStub {
            pub(crate) fn start() -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub node");
                let port = listener.local_addr().expect("local address").port();
                listener.set_nonblocking(true).expect("non-blocking listener");
                let stop = Arc::new(AtomicBool::new(false));
                let stop_thread = stop.clone();
                std::thread::spawn(move || {
                    while !stop_thread.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).ok();
                                std::thread::spawn(move || serve(stream));
                            },
                            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            },
                            Err(_) => break,
                        }
                    }
                });
                EvmStub {
                    url: format!("http://127.0.0.1:{port}"),
                    stop,
                }
            }
        }

        pub(crate) fn evm(ctx: &MmArc, node: &EvmStub, conf: Json) -> MmCoinEnum {
            let ticker = conf["coin"].as_str().unwrap();
            let protocol = CoinProtocol::from_conf_json(conf["protocol"].clone()).unwrap();
            let request = json::json!({
                "urls": [node.url],
                "swap_contract_address": "0x24ABE4c71FC658C91313b6552cd40cD808b3Ea80",
            });
            let coin = block_on(eth_coin_from_conf_and_request(
                ctx, ticker, &conf, &request, &KEY, protocol,
            ))
            .unwrap_or_else(|e| panic!("cannot build {ticker}: {e}"));
            MmCoinEnum::from(coin)
        }

        #[test]
        fn a_tron_coin_on_either_side_selects_the_32_byte_alternate() {
            let ctx = MmCtxBuilder::new().into_mm_arc();
            let (trx, trc20, plain) = (trx(&ctx), trc20(&ctx), plain());

            for tron in [&trx, &trc20] {
                assert_eq!(select_secret_hash_algo(tron, &plain), SecretHashAlgo::SHA256);
                assert_eq!(select_secret_hash_algo(&plain, tron), SecretHashAlgo::SHA256);
            }
            assert_eq!(select_secret_hash_algo(&trx, &trc20), SecretHashAlgo::SHA256);
            assert_eq!(select_secret_hash_algo(&trc20, &trx), SecretHashAlgo::SHA256);
        }

        #[test]
        fn an_eth_or_erc20_coin_keeps_the_20_byte_default() {
            let ctx = MmCtxBuilder::new().into_mm_arc();
            let node = EvmStub::start();
            let eth = evm(
                &ctx,
                &node,
                json::json!({ "coin": "ETH", "mm2": 1, "protocol": { "type": "ETH" } }),
            );
            let erc20 = evm(
                &ctx,
                &node,
                json::json!({ "coin": "USDT-ERC20", "mm2": 1, "decimals": 6, "protocol": {
                    "type": "ERC20", "protocol_data": {
                        "platform": "ETH", "contract_address": "0xdAC17F958D2ee523a2206206994597C13D831ec7" } } }),
            );
            let plain = plain();

            for coin in [&eth, &erc20] {
                assert_eq!(select_secret_hash_algo(coin, &plain), SecretHashAlgo::DHASH160);
                assert_eq!(select_secret_hash_algo(&plain, coin), SecretHashAlgo::DHASH160);
            }
            assert_eq!(select_secret_hash_algo(&eth, &erc20), SecretHashAlgo::DHASH160);

            // The same variant with a TRON coin across: the TRON side decides.
            let trx = trx(&ctx);
            assert_eq!(select_secret_hash_algo(&eth, &trx), SecretHashAlgo::SHA256);
            assert_eq!(select_secret_hash_algo(&trx, &erc20), SecretHashAlgo::SHA256);
        }

        #[test]
        fn trx_with_a_tendermint_coin_selects_the_32_byte_alternate() {
            let ctx = MmCtxBuilder::new().into_mm_arc();
            let conf = json::json!({
                "coin": "IRIS", "mm2": 1, "avg_blocktime": 5,
                "protocol": { "type": "TENDERMINT", "protocol_data": {
                    "denom": "uiris", "decimals": 6, "account_prefix": "iaa", "chain_id": "irishub-1" } },
            });
            let node: RpcNode = json::from_value(json::json!({ "url": NO_NODE })).unwrap();
            let iris = block_on(tendermint_coin_from_conf_and_request(
                &ctx,
                "IRIS".to_owned(),
                &conf,
                vec![node],
                &KEY,
                false,
            ))
            .unwrap_or_else(|e| panic!("cannot build IRIS: {e}"));
            let iris = MmCoinEnum::from(iris);
            let trx = trx(&ctx);

            assert_eq!(select_secret_hash_algo(&trx, &iris), SecretHashAlgo::SHA256);
            assert_eq!(select_secret_hash_algo(&iris, &trx), SecretHashAlgo::SHA256);
        }
    }
}

#[cfg(test)]
mod running_swap_registry_tests {
    //! CRD ch.51 R58A / R58B / T24 / T25: the running-swap registry is a keyed map of owning handles whose
    //! entry (and the V1 message store) is removed by a guard when the run function exits.
    use super::*;
    use common::{block_on, new_uuid};
    use crypto::privkey::key_pair_from_seed;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::time::{Duration, Instant};

    struct DummySwap {
        uuid: Uuid,
        maker_coin: String,
        taker_coin: String,
        locked: Option<(String, i32)>,
    }

    impl DummySwap {
        fn new(uuid: Uuid) -> Arc<DummySwap> {
            Arc::new(DummySwap {
                uuid,
                maker_coin: "AAA".into(),
                taker_coin: "BBB".into(),
                locked: None,
            })
        }
    }

    impl AtomicSwap for DummySwap {
        fn locked_amount(&self) -> Vec<LockedAmount> {
            self.locked
                .iter()
                .map(|(coin, amount)| LockedAmount {
                    coin: coin.clone(),
                    amount: MmNumber::from(*amount),
                    trade_fee: None,
                })
                .collect()
        }
        fn uuid(&self) -> &Uuid { &self.uuid }
        fn maker_coin(&self) -> &str { &self.maker_coin }
        fn taker_coin(&self) -> &str { &self.taker_coin }
    }

    fn test_ctx() -> MmArc {
        MmCtxBuilder::default()
            .with_conf(json::json!({"netid": 8762}))
            .into_mm_arc()
    }

    fn registry_len(sc: &SwapsContext) -> usize { sc.running_swaps.lock().unwrap().len() }
    fn store_len(sc: &SwapsContext) -> usize { sc.swap_msgs.lock().unwrap().len() }

    /// Mirrors the run functions: store, register, then run.
    fn start(sc: &Arc<SwapsContext>, swap: Arc<dyn AtomicSwap>) -> RunningSwapGuard {
        sc.init_msg_store(*swap.uuid(), bits256::default());
        sc.register_running_swap(swap)
    }

    #[test]
    fn guard_removes_registry_entry_and_message_store_on_drop() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let uuid = new_uuid();
        let swap = DummySwap::new(uuid);
        let probe = Arc::downgrade(&swap);
        let guard = start(&sc, swap);
        assert_eq!(registry_len(&sc), 1);
        assert_eq!(store_len(&sc), 1);
        assert_eq!(running_swaps_num(&ctx), 1);
        assert_eq!(active_swaps(&ctx).unwrap(), vec![(uuid, LEGACY_SWAP_TYPE)]);
        assert_eq!(active_swaps_using_coin(&ctx, "AAA").unwrap(), vec![uuid]);
        assert!(active_swaps_using_coin(&ctx, "ZZZ").unwrap().is_empty());
        drop(guard);
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(store_len(&sc), 0);
        assert_eq!(running_swaps_num(&ctx), 0);
        assert!(active_swaps(&ctx).unwrap().is_empty());
        // The owning handle was released: removal does not depend on other clones, and nothing leaks.
        assert!(probe.upgrade().is_none());
    }

    #[test]
    fn guard_removes_entry_although_the_run_function_holds_other_clones() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let swap = DummySwap::new(new_uuid());
        let keep_alive = swap.clone();
        let guard = start(&sc, swap);
        assert_eq!(Arc::strong_count(&keep_alive), 2);
        drop(guard);
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(Arc::strong_count(&keep_alive), 1);
    }

    #[test]
    fn guard_removes_entry_on_early_return() {
        fn run(sc: &Arc<SwapsContext>, swap: Arc<dyn AtomicSwap>) -> Result<(), String> {
            let _guard = start(sc, swap);
            Err::<(), String>("refused".into())?;
            Ok(())
        }
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        assert!(run(&sc, DummySwap::new(new_uuid())).is_err());
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(store_len(&sc), 0);
    }

    #[test]
    fn guard_removes_entry_on_panic_unwinding() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let res = catch_unwind(AssertUnwindSafe(|| {
            let _guard = start(&sc, DummySwap::new(new_uuid()));
            assert_eq!(registry_len(&sc), 1);
            panic!("swap run function panicked");
        }));
        assert!(res.is_err());
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(store_len(&sc), 0);
        assert_eq!(running_swaps_num(&ctx), 0);
    }

    #[test]
    fn guard_removes_entry_when_the_run_future_is_dropped_unfinished() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let sc2 = sc.clone();
        let swap = DummySwap::new(new_uuid());
        let mut fut = Box::pin(async move {
            let _guard = start(&sc2, swap);
            futures::future::pending::<()>().await;
        });
        // Poll once so the body (and the guard) runs, then cancel.
        assert!(futures::FutureExt::now_or_never(&mut fut).is_none());
        assert_eq!(registry_len(&sc), 1);
        drop(fut);
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(store_len(&sc), 0);
    }

    #[test]
    fn registry_size_never_exceeds_the_swaps_alive_and_is_empty_afterwards() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let mut alive: std::collections::VecDeque<(RunningSwapGuard, std::sync::Weak<DummySwap>)> = Default::default();
        let mut probes = vec![];
        for i in 0..2000usize {
            let swap = DummySwap::new(new_uuid());
            probes.push(Arc::downgrade(&swap));
            let weak = Arc::downgrade(&swap);
            alive.push_back((start(&sc, swap), weak));
            // Interleave: keep at most 7 swaps running at once.
            if alive.len() > 7 {
                alive.pop_front();
            }
            assert_eq!(registry_len(&sc), alive.len(), "iteration {i}");
            assert_eq!(store_len(&sc), alive.len(), "iteration {i}");
            assert_eq!(running_swaps_num(&ctx), alive.len() as u64);
        }
        alive.clear();
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(store_len(&sc), 0);
        assert_eq!(running_swaps_num(&ctx), 0);
        assert!(
            probes.iter().all(|p| p.upgrade().is_none()),
            "a finished swap stayed allocated"
        );
        println!(
            "size_of per running entry: key {} + handle {} bytes",
            std::mem::size_of::<Uuid>(),
            std::mem::size_of::<Arc<dyn AtomicSwap>>()
        );
    }

    #[test]
    fn locked_amount_is_zero_after_the_swaps_finish() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let mut guards = vec![];
        for _ in 0..10 {
            let swap = Arc::new(DummySwap {
                uuid: new_uuid(),
                maker_coin: "AAA".into(),
                taker_coin: "BBB".into(),
                locked: Some(("AAA".into(), 3)),
            });
            guards.push(start(&sc, swap));
        }
        assert_eq!(get_locked_amount(&ctx, "AAA"), MmNumber::from(30));
        assert_eq!(
            get_locked_amount_by_other_swaps(&ctx, &new_uuid(), "AAA"),
            MmNumber::from(30)
        );
        guards.clear();
        assert_eq!(get_locked_amount(&ctx, "AAA"), MmNumber::from(0));
        assert_eq!(
            get_locked_amount_by_other_swaps(&ctx, &new_uuid(), "AAA"),
            MmNumber::from(0)
        );
    }

    #[test]
    fn shutdown_clear_returns_immediately_with_live_entries_and_drops_handles() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let mut guards = vec![];
        let mut probes = vec![];
        for _ in 0..50 {
            let swap = DummySwap::new(new_uuid());
            probes.push(Arc::downgrade(&swap));
            guards.push(start(&sc, swap));
        }
        assert_eq!(running_swaps_num(&ctx), 50);
        let started = Instant::now();
        clear_running_swaps(&ctx);
        assert!(started.elapsed() < Duration::from_secs(1), "clearing must not wait");
        assert_eq!(running_swaps_num(&ctx), 0);
        assert_eq!(registry_len(&sc), 0);
        assert!(
            probes.iter().all(|p| p.upgrade().is_none()),
            "registry handles were not dropped"
        );
        // The run functions are still "running": their guards later remove by key and find nothing.
        drop(guards);
        assert_eq!(registry_len(&sc), 0);
        assert_eq!(store_len(&sc), 0);
    }

    #[test]
    fn late_message_for_a_finished_swap_is_ignored() {
        let ctx = test_ctx();
        let sc = SwapsContext::from_ctx(&ctx).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let mut accept = bits256::default();
        accept.bytes.copy_from_slice(&key_pair.public_slice()[1..33]);
        let uuid = new_uuid();
        let encoded = encode_and_sign(&SwapMsg::Negotiated(true), &key_pair.private_bytes()).unwrap();

        // Running: the message from the negotiated counterparty is stored.
        sc.init_msg_store(uuid, accept);
        let guard = sc.register_running_swap(DummySwap::new(uuid));
        block_on(process_msg(ctx.clone(), &uuid.to_string(), &encoded));
        assert_eq!(sc.swap_msgs.lock().unwrap().get(&uuid).unwrap().negotiated, Some(true));

        // Finished: the store is gone and a late message is ignored without panicking or re-creating it.
        drop(guard);
        block_on(process_msg(ctx.clone(), &uuid.to_string(), &encoded));
        assert_eq!(store_len(&sc), 0);
    }
}
