//! The look after an accepted send (CRD ch.35 R35.1.12, status note of 2026-12-12).
//!
//! # Purpose
//!
//! The broadcast of a transaction the coin signed ends at the first acceptance (R35.1.12 step 2), so the transaction
//! can rest with one node. After such a broadcast the coin asks whether its nodes return the transaction, and sends
//! the same signed bytes again to every node while too few of them do.
//!
//! A send that ended with an error starts no look, since no node accepted it. When the coin then finds that a node
//! holds the transaction such a send kept, the same look is started for it, once per transaction (CRD ch.35, status
//! note of 2026-12-14 after R35.1.12).
//!
//! # Public exports
//!
//! - [`start_look_after_send`]: starts the look of one accepted send as a task of the coin instance.
//! - `EthCoin::start_look_for_kept_send`: starts the look for a kept transaction that a node holds, once per
//!   transaction, and `EthCoin::rebroadcast_kept_send_with_look`: the second broadcast of a kept transaction that
//!   starts it.
//! - [`KeptSendLooks`]: what a coin instance holds for these looks, their pace and the hashes they were started
//!   for, at most [`KEPT_SEND_LOOKS_CAP`].
//! - [`look_as_instance_work`]: the look bound to the registered instance of the coin.
//! - [`look_after_send`]: the look itself, and [`LookEnd`], how it ended.
//! - [`LOOK_ASKS_AFTER_S`]: when the asks of a look are made.
//! - `EthCoinImpl::has_look_after_send`: whether the sends of a coin have a look.
//! - [`look_broadcast_text`], [`look_not_followed_text`], [`look_ask_text`], [`look_end_text`]: the log lines.
//!
//! # Invariants
//!
//! - A coin of the TRON family, and a coin whose nodes are on fewer than two distinct hosts, has no look: no task is
//!   started and no request is made.
//! - The send does not wait for the look. The look takes no nonce lock, signs nothing, records no nonce and stores
//!   nothing.
//! - The look is work of the registered instance of the coin: its abort handle is registered with the `CoinWork` of
//!   that instance, so removing the instance ends it. An instance that is not the registered instance of its ticker
//!   has no look. A look makes no further request once the node is stopping.
//! - A look that has ended releases its abort handle: the `CoinWork` of an instance holds the handles of the looks
//!   that run or wait, and none of the looks that have ended.
//! - A line of the look names the coin and the transaction hash, never a node, a host or a node's text. The per-node
//!   lines of a broadcast inside a look are those of [`rebroadcast_signed_tx`], at DEBUG.
//! - A kept transaction starts at most one look per coin instance while its hash is among the last
//!   [`KEPT_SEND_LOOKS_CAP`] the instance kept. A coin without a look keeps no hash. A token keeps its own hashes.
//! - The look for a kept transaction changes no answer: the second broadcast and the read of a kept transaction
//!   answer, and record the nonce, as they do without it, and neither waits for the look.

use super::eth_second_broadcast::SecondBroadcasts;
use super::*;
use crate::coin_work::CoinWork;
use crate::swap_evidence::distinct_hosts;
use crate::{KeptTransactionKind, MmCoinEnum, PaymentRebroadcast};
use common::log::{debug, info, warn};
use std::collections::VecDeque;
use std::sync::PoisonError;

/// When the asks of a look are made, in seconds after the acceptance of the broadcast: three asks, with waits of
/// 15, 30 and 60 seconds between the acceptance and the first ask and between two asks (CRD ch.35 R35.1.12, status
/// note of 2026-12-12, item 4).
pub(crate) const LOOK_ASKS_AFTER_S: [f64; 3] = [15., 45., 105.];

/// The number of distinct hosts whose nodes must return the transaction for a look to end, and the number of
/// distinct hosts a coin's node list must hold for its sends to have a look.
const LOOK_HOSTS_NEEDED: usize = 2;

/// The distinct hosts of `nodes`, told apart as the swap reads tell them apart (CRD ch.51 R100 item 7): by the host
/// name, whatever the port and the scheme. A node whose URL names no host counts for no host.
fn hosts_of<'a>(nodes: impl Iterator<Item = &'a Web3Instance>) -> Vec<String> {
    let urls: Vec<String> = nodes.map(|node| node.url.clone()).collect();
    distinct_hosts(&urls)
}

impl EthCoinImpl {
    /// Whether an accepted send of this coin has a look (CRD ch.35 R35.1.12, status note of 2026-12-12, item 1): the
    /// coin is not of the TRON family and its node list holds nodes of at least two distinct hosts.
    ///
    /// The nodes that are left out for a wrong chain or a wrong kind do not count ([`usable_hosts`]); a node that is
    /// down does (status note of 2026-12-16 after T35.47, item (h)).
    pub(crate) fn has_look_after_send(&self) -> bool {
        !self.is_tron_family() && usable_hosts(&self.web3_instances) >= LOOK_HOSTS_NEEDED
    }
}

/// What one ask of a look showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LookAsk {
    /// The distinct hosts whose nodes returned the transaction.
    pub(crate) hosts: usize,
    /// Whether a node returned the transaction with a block.
    pub(crate) mined: bool,
    /// The nodes whose read failed.
    pub(crate) failed: usize,
    /// The nodes that were asked.
    pub(crate) asked: usize,
}

/// How a look ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LookEnd {
    /// A node returned the transaction with a block.
    Mined,
    /// Nodes of two or more hosts returned the transaction.
    EnoughHosts,
    /// Every node refused the signed bytes when they were broadcast again.
    EveryNodeRefused,
    /// The last ask and its broadcast were made.
    NotFollowedFurther,
    /// The node is stopping.
    NodeStopping,
}

/// The INFO line of a look, written once, at its first broadcast (CRD ch.35 R35.1.12, status note of 2026-12-12,
/// item 5): nodes of `seen` of the coin's `hosts` hosts returned the transaction `secs` seconds after the
/// acceptance.
pub(crate) fn look_broadcast_text(ticker: &str, hash: H256, seen: usize, hosts: usize, secs: u64) -> String {
    format!(
        "[{ticker}] transaction {hash:#x}: nodes of {seen} of {hosts} hosts return it {secs} s after a node accepted \
         it; it is broadcast again to every node"
    )
}

/// The WARN line of a look that ended after its last ask without two hosts and without a block (CRD ch.35 R35.1.12,
/// status note of 2026-12-12, item 5): nodes of `seen` of the coin's `hosts` hosts returned the transaction `secs`
/// seconds after the acceptance, and the look broadcast it `broadcasts` times.
pub(crate) fn look_not_followed_text(
    ticker: &str,
    hash: H256,
    seen: usize,
    hosts: usize,
    secs: u64,
    broadcasts: usize,
) -> String {
    format!(
        "[{ticker}] transaction {hash:#x}: nodes of {seen} of {hosts} hosts return it {secs} s after a node accepted \
         it; it was broadcast again {broadcasts} times and is not followed further here"
    )
}

/// The DEBUG line of the ask `number` of `of` of a look, made `secs` seconds after the acceptance, of a coin whose
/// nodes are on `hosts` hosts (CRD ch.35 R35.1.12, status note of 2026-12-12, item 5).
pub(crate) fn look_ask_text(
    ticker: &str,
    hash: H256,
    number: usize,
    of: usize,
    ask: &LookAsk,
    hosts: usize,
    secs: u64,
) -> String {
    let block = if ask.mined {
        "one with a block"
    } else {
        "none with a block"
    };
    format!(
        "[{ticker}] transaction {hash:#x}: ask {number} of {of}, {secs} s after a node accepted it: nodes of {} of \
         {hosts} hosts return it, {block}; {} of {} reads failed",
        ask.hosts, ask.failed, ask.asked
    )
}

/// The DEBUG line of a look that ended in another way than after its last ask (CRD ch.35 R35.1.12, status note of
/// 2026-12-12, item 5). [`LookEnd::NotFollowedFurther`] has the WARN line of [`look_not_followed_text`] instead.
pub(crate) fn look_end_text(ticker: &str, hash: H256, end: LookEnd) -> String {
    let reason = match end {
        LookEnd::Mined => "a node returns it with a block",
        LookEnd::EnoughHosts => "nodes of two or more hosts return it",
        LookEnd::EveryNodeRefused => "every node refused it when it was broadcast again",
        LookEnd::NotFollowedFurther => "the last ask and its broadcast were made",
        LookEnd::NodeStopping => "the node is stopping",
    };
    format!("[{ticker}] transaction {hash:#x}: the look after its send ends: {reason}")
}

/// One ask of a look (CRD ch.35 R35.1.12, status note of 2026-12-12, item 3): every node of `nodes` is asked at
/// the same time, each on its own, for the transaction `hash` (`eth_getTransactionByHash`), and the hosts of the
/// nodes that return it are counted. A read that fails counts as a node that does not return it. The ended hold of a
/// node does not delay its request (status note of 2026-12-16 after T35.47, item (g)).
async fn ask_nodes(nodes: &[Web3Instance], hash: H256) -> LookAsk {
    let asking = nodes.iter().map(Web3Instance::without_check_first);
    let answers = join_all(asking.map(|node| async move { node.transaction_by_hash(hash).await })).await;
    let mut returning = Vec::new();
    let (mut mined, mut failed) = (false, 0);
    for (node, answer) in nodes.iter().zip(answers) {
        match answer {
            Ok(Some(transaction)) => {
                mined |= transaction.block_number.is_some();
                returning.push(node);
            },
            Ok(None) => (),
            Err(_) => failed += 1,
        }
    }
    LookAsk {
        hosts: hosts_of(returning.into_iter()).len(),
        mined,
        failed,
        asked: nodes.len(),
    }
}

/// Whether the node is stopping, or is gone.
fn node_is_stopping(ctx: &MmWeak) -> bool {
    match MmArc::from_weak(ctx) {
        Some(ctx) => ctx.is_stopping(),
        None => true,
    }
}

/// The look after the send of the signed transaction `raw`, which a node of `coin` accepted at `accepted_at` (CRD
/// ch.35 R35.1.12, status note of 2026-12-12, items 3 to 5).
///
/// An ask is made at each of `asks_after_s`, seconds after the acceptance ([`LOOK_ASKS_AFTER_S`]; a test gives
/// shorter ones). Every node of the coin that is not left out then is asked at the same time for the transaction by its
/// hash:
///
/// - a node returns it with a block: the look ends;
/// - nodes of two or more hosts return it: the look ends;
/// - otherwise, also when a read failed: the same signed bytes are broadcast again to every node that is not left out
///   ([`rebroadcast_signed_tx`]: nothing is signed and no nonce is asked or recorded). When every node refuses
///   them, the look ends; otherwise it goes on to the next ask. After the last ask and its broadcast the look ends.
///
/// The lines name the coin and the transaction hash: one INFO line at the first broadcast
/// ([`look_broadcast_text`]), one WARN line when the look ends after its last ask ([`look_not_followed_text`]), and
/// DEBUG lines for each ask and for every other end. The look makes no request once the node is stopping.
pub(crate) async fn look_after_send(
    coin: EthCoin,
    ctx: MmWeak,
    raw: Vec<u8>,
    accepted_at: f64,
    asks_after_s: [f64; 3],
) -> LookEnd {
    let ticker = coin.ticker();
    let hash = H256::from_slice(Keccak256::digest(&raw).as_slice());
    let ended = |end: LookEnd| {
        debug!("{}", look_end_text(ticker, hash, end));
        end
    };
    let mut broadcasts = 0;
    // What the last ask showed, and when it was made.
    let mut last_ask = None;
    for (index, after_s) in asks_after_s.into_iter().enumerate() {
        let wait = accepted_at + after_s - common::now_float();
        if wait > 0. {
            Timer::sleep(wait).await;
        }
        if node_is_stopping(&ctx) {
            return ended(LookEnd::NodeStopping);
        }
        let secs = (common::now_float() - accepted_at).max(0.).round() as u64;
        let ask = ask_nodes(&nodes_to_ask(&coin.web3_instances), hash).await;
        let hosts = usable_hosts(&coin.web3_instances);
        debug!(
            "{}",
            look_ask_text(ticker, hash, index + 1, asks_after_s.len(), &ask, hosts, secs)
        );
        if ask.mined {
            return ended(LookEnd::Mined);
        }
        if ask.hosts >= LOOK_HOSTS_NEEDED {
            return ended(LookEnd::EnoughHosts);
        }
        if node_is_stopping(&ctx) {
            return ended(LookEnd::NodeStopping);
        }
        if broadcasts == 0 {
            info!("{}", look_broadcast_text(ticker, hash, ask.hosts, hosts, secs));
        }
        broadcasts += 1;
        let answer = rebroadcast_signed_tx(&nodes_to_ask(&coin.web3_instances), &raw).await;
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: a rebroadcast of a kept transaction drops the
        // cached reads of the platform after the attempt, whatever its outcome.
        coin.drop_cached_reads();
        if answer == PaymentRebroadcast::Refused {
            return ended(LookEnd::EveryNodeRefused);
        }
        last_ask = Some((ask.hosts, hosts, secs));
    }
    if let Some((seen, hosts, secs)) = last_ask {
        warn!(
            "{}",
            look_not_followed_text(ticker, hash, seen, hosts, secs, broadcasts)
        );
    }
    LookEnd::NotFollowedFurther
}

/// The `CoinWork` of `coin` when it is the registered instance of its ticker; `None` for an instance that is not
/// registered, or no longer, and when the node is gone.
pub(crate) async fn registered_work(ctx: &MmWeak, coin: &EthCoin) -> Option<Arc<CoinWork>> {
    let ctx = MmArc::from_weak(ctx)?;
    let coins_ctx = CoinsContext::from_ctx(&ctx).ok()?;
    let coins = coins_ctx.coins.lock().await;
    let registered = coins.registered();
    match registered.get(coin.ticker()) {
        Some(MmCoinEnum::EthCoin(found)) if Arc::ptr_eq(&found.0, &coin.0) => registered.work(coin.ticker()).cloned(),
        _ => None,
    }
}

/// [`look_after_send`] as work of the registered instance of `coin` (CRD ch.35 R35.1.12, status note of 2026-12-12,
/// item 2): the abort handle of the look is registered with the `CoinWork` of that instance, so removing the
/// instance ends a look that runs or waits. When the look has ended, in whatever way, its handle is released again
/// (`CoinWork::release`), so the looks that have ended leave no handle with the instance.
///
/// The answer is how the look ended; `None` when `coin` is not the registered instance of its ticker (no look is
/// made) and when the instance was removed before the look ended.
pub(crate) async fn look_as_instance_work(
    coin: EthCoin,
    ctx: MmWeak,
    raw: Vec<u8>,
    accepted_at: f64,
    asks_after_s: [f64; 3],
) -> Option<LookEnd> {
    let work = registered_work(&ctx, &coin).await?;
    let (look, handle) = futures::future::abortable(look_after_send(coin, ctx, raw, accepted_at, asks_after_s));
    work.add(handle.clone());
    let end = look.await;
    work.release(&handle);
    end.ok()
}

/// Starts the look after the send of the signed transaction `raw`, which a node of `coin` has just accepted (CRD
/// ch.35 R35.1.12, status note of 2026-12-12, items 1 and 2). The caller does not wait for it: this function only
/// spawns the task.
///
/// A coin without a look ([`EthCoinImpl::has_look_after_send`]) starts nothing. Otherwise the look runs as work of
/// the registered instance of the coin ([`look_as_instance_work`]): it ends when the instance is removed, and an
/// instance that is not the registered instance of its ticker has no look.
pub(crate) fn start_look_after_send(ctx: &MmArc, coin: &EthCoin, raw: Vec<u8>, asks_after_s: [f64; 3]) {
    if !coin.has_look_after_send() {
        return;
    }
    let accepted_at = common::now_float();
    let (ctx, coin) = (ctx.weak(), coin.clone());
    common::executor::spawn(async move {
        look_as_instance_work(coin, ctx, raw, accepted_at, asks_after_s).await;
    });
}

/// The most hashes a coin instance keeps of the kept transactions for which it started a look (CRD ch.35, status
/// note of 2026-12-14 after R35.1.12, item 2).
pub(crate) const KEPT_SEND_LOOKS_CAP: usize = 1_024;

/// What a coin instance holds for the looks it starts for kept transactions that a node holds (CRD ch.35, status
/// note of 2026-12-14 after R35.1.12, items 2 and 3): the hashes of the transactions for which it started such a
/// look, and the pace of these looks. It also holds what the guard of a second broadcast of these transactions keeps
/// ([`SecondBroadcasts`]). It lives as long as the instance, in memory only. A token has its own.
#[derive(Debug)]
pub(crate) struct KeptSendLooks {
    /// The hashes, the oldest first, at most [`KEPT_SEND_LOOKS_CAP`] of them.
    hashes: Mutex<VecDeque<H256>>,
    /// When the asks of such a look are made, in seconds after its start: [`LOOK_ASKS_AFTER_S`], except in a test
    /// that builds its coin with shorter ones.
    asks_after_s: [f64; 3],
    pub(crate) second_broadcasts: SecondBroadcasts,
}

impl Default for KeptSendLooks {
    fn default() -> Self {
        KeptSendLooks {
            hashes: Mutex::default(),
            asks_after_s: LOOK_ASKS_AFTER_S,
            second_broadcasts: SecondBroadcasts::default(),
        }
    }
}

/// Keeps `hash` in `hashes`, the oldest first, and answers `true`, unless it is kept already: then nothing changes
/// and the answer is `false`. When [`KEPT_SEND_LOOKS_CAP`] hashes are kept, the oldest one is dropped for the new one.
pub(crate) fn keep_hash(hashes: &Mutex<VecDeque<H256>>, hash: H256) -> bool {
    let mut hashes = hashes.lock().unwrap_or_else(PoisonError::into_inner);
    if hashes.contains(&hash) {
        return false;
    }
    if hashes.len() >= KEPT_SEND_LOOKS_CAP {
        hashes.pop_front();
    }
    hashes.push_back(hash);
    true
}

impl KeptSendLooks {
    /// The state of a test coin whose looks for kept transactions make their asks at `asks_after_s`.
    #[cfg(test)]
    pub(crate) fn with_asks_after_s(asks_after_s: [f64; 3]) -> Self {
        KeptSendLooks {
            asks_after_s,
            ..KeptSendLooks::default()
        }
    }

    /// Keeps `hash` and answers `true`, unless it is kept already ([`keep_hash`]).
    pub(crate) fn keep(&self, hash: H256) -> bool { keep_hash(&self.hashes, hash) }

    /// When the asks of a look for a kept transaction are made, in seconds after its start.
    pub(crate) fn asks_after_s(&self) -> [f64; 3] { self.asks_after_s }

    /// How many hashes are kept.
    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize { self.hashes.lock().unwrap_or_else(PoisonError::into_inner).len() }
}

impl EthCoin {
    /// Starts the look for `kept`, the signed transaction of a send that ended with an error, which a node of the
    /// coin holds (CRD ch.35, status note of 2026-12-14 after R35.1.12, items 1 to 3). The callers are the second
    /// broadcast of a kept transaction that answered that a node holds it
    /// ([`EthCoin::rebroadcast_kept_send_with_look`]) and the read of a kept transaction that found it returned by
    /// a node and not mined. The second broadcast of the recorded transaction of a legacy claim or refund
    /// ([`EthCoin::rebroadcast_recorded`]) is a caller in both ways (CRD ch.51 §51.6J, status note of 2026-12-14).
    ///
    /// The look is the one of an accepted send ([`start_look_after_send`]), with the same signed bytes, and its
    /// times count from this call. The caller does not wait for it.
    ///
    /// Nothing is started, and no hash is kept, for a coin without a look
    /// ([`EthCoinImpl::has_look_after_send`]), for a transaction another address signed, and when the node is gone.
    /// A transaction whose hash the instance keeps ([`KeptSendLooks`]) starts no second look.
    pub(crate) fn start_look_for_kept_send(&self, kept: &SignedEthTx) {
        if !self.has_look_after_send() || kept.sender() != self.my_address {
            return;
        }
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return;
        };
        let raw = rlp::encode(kept).to_vec();
        // The hash the look itself names: the one of the signed bytes.
        let hash = H256::from_slice(Keccak256::digest(&raw).as_slice());
        if !self.kept_send_looks.keep(hash) {
            return;
        }
        start_look_after_send(&ctx, self, raw, self.kept_send_looks.asks_after_s());
    }

    /// The second broadcast of `kept`, the signed transaction of a send that ended with an error
    /// ([`EthCoin::rebroadcast_kept_payment`]), for the swap ops and for the second broadcast of a recorded
    /// transaction ([`EthCoin::rebroadcast_recorded`]): when it answers that a node holds the transaction
    /// ([`PaymentRebroadcast::Held`]), the look for the kept transaction is started
    /// ([`EthCoin::start_look_for_kept_send`]; CRD ch.35, status note of 2026-12-14 after R35.1.12, item 1). The
    /// answer and the record of the nonce are those of the broadcast, which does not wait for the look (item 4).
    /// `kind` is what the transaction is to its swap.
    pub(crate) async fn rebroadcast_kept_send_with_look(
        &self,
        kept: &SignedEthTx,
        kind: KeptTransactionKind,
    ) -> PaymentRebroadcast {
        let answer = self.rebroadcast_kept_payment(kept, kind).await;
        if answer == PaymentRebroadcast::Held {
            self.start_look_for_kept_send(kept);
        }
        answer
    }
}
