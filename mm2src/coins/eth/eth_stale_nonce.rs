//! A stale pending nonce (CRD ch.35 R35.1.12A items 1 to 4): the nonce of the last accepted broadcast of a chain
//! and sending address is kept in memory, and step 1 of a send whose nodes report a pending nonce not above it is
//! asked again for a bounded time.
//!
//! One rule for every nonce read (CRD ch.35, status note of 2026-12-14 after T35.41, items 1 to 3):
//!
//! - [`decide_nonce`]: the nonce the nodes of one round agree on (item 1), without a node and without a clock.
//! - [`decide_nonce_at_the_bound`]: the nonce a read goes on with at the bound of a stale round (item 1, first
//!   case), as pure as the decision above.
//! - [`agreed_pending_nonce`]: the nonce read of every transaction a coin signs: step 1, the decision and the wait
//!   on a stale round.
//! - `EthCoin::nonce_for_build`: that read for a transaction that is built and returned without a broadcast
//!   (item 2), with the limit of such a site on each making of step 1.
//! - `EthCoin::record_accepted_raw_tx`: the record of a raw transaction of the coin's own address that a node
//!   accepted through the coin's raw submission (item 2).
//! - [`NonceLocks`]: the lock per chain and sending address that orders the signing sites (item 3).
//! - [`left_out_nonce_text`], [`nonce_wait_bound_text`]: the warn lines of items 1 and 4.

use super::*;
use crate::swap_evidence::node_host;
use std::collections::HashSet;

/// The pause between two askings of a stale step 1 (R35.1.12A item 2).
const STALE_NONCE_PAUSE_S: f64 = 1.;

/// How long a stale step 1 is asked again, counted from its first stale answer (R35.1.12A items 2 and 3).
const STALE_NONCE_BOUND_S: f64 = 30.;

/// The number of distinct hosts whose nodes must report one same value for that value to be the nonce the nodes
/// agree on (CRD ch.35, status note of 2026-12-14 after T35.41, item 1).
const AGREEING_HOSTS: usize = 2;

/// The limit of one making of step 1 at a site that builds a transaction and returns it without a broadcast:
/// `withdraw`, the NFT withdraw and the raw-transaction signer (CRD ch.35, status note of 2026-12-14 after T35.41,
/// item 2).
pub(crate) const BUILD_NONCE_STEP_LIMIT_S: f64 = 30.;

/// The error text of a making of step 1 that reached the limit of its site.
const NONCE_STEP_TIMED_OUT: &str = "Get address nonce timed out";

/// How long the polls after an accepted send go on, counted from the acceptance (CRD ch.35, status note of
/// 2026-12-14 after T35.41, item 4).
pub(crate) const NONCE_WAIT_BOUND_S: f64 = 30.;

/// The pause between two polls after an accepted send (CRD ch.35 R35.1.12 step 3).
pub(crate) const NONCE_WAIT_POLL_S: f64 = 1.;

/// The chain part of the key of a record (R35.1.12A item 1). A platform coin and its tokens give the same value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NonceChain {
    /// The coin's chain id, which its tokens carry too.
    Id(u64),
    /// A coin without a chain id: the ticker of its platform coin.
    Platform(String),
}

impl NonceChain {
    /// The chain of a coin with `chain_id` whose platform coin is `platform`.
    pub(crate) fn of(chain_id: Option<u64>, platform: &str) -> NonceChain {
        match chain_id {
            Some(id) => NonceChain::Id(id),
            None => NonceChain::Platform(platform.to_owned()),
        }
    }
}

impl EthCoinImpl {
    /// The chain this coin's sends share their nonces with (R35.1.12A item 1).
    pub(crate) fn nonce_chain(&self) -> NonceChain { NonceChain::of(self.chain_id, &self.gas_price_chain()) }

    /// Whether the sends of this coin keep the record of R35.1.12A item 1 and wait on a stale step 1 (items 2 and
    /// 3). Always `true` today; a configuration key may set it later.
    pub(crate) fn guards_stale_nonce(&self) -> bool { true }
}

/// The nonces of the last accepted broadcasts, by chain and sending address (R35.1.12A item 1), in memory only.
#[derive(Default)]
pub(crate) struct AcceptedNonces {
    records: parking_lot::Mutex<HashMap<(NonceChain, Address), U256>>,
    /// The clock a test runs the waits on, instead of the real one.
    #[cfg(test)]
    test_clock: parking_lot::Mutex<Option<Arc<SteppedClock>>>,
}

impl AcceptedNonces {
    /// Records `nonce` for `chain` and `addr` after an accepted broadcast; a higher nonce replaces a lower one.
    pub(crate) fn record(&self, chain: &NonceChain, addr: Address, nonce: U256) {
        let mut records = self.records.lock();
        let recorded = records.entry((chain.clone(), addr)).or_insert(nonce);
        if nonce > *recorded {
            *recorded = nonce;
        }
    }

    /// The recorded nonce of `chain` and `addr`, if any.
    pub(crate) fn recorded(&self, chain: &NonceChain, addr: Address) -> Option<U256> {
        self.records.lock().get(&(chain.clone(), addr)).copied()
    }

    fn forget(&self, chain: &NonceChain, addr: Address) { self.records.lock().remove(&(chain.clone(), addr)); }

    /// The time of the clock the waits of this context run on, in seconds.
    pub(crate) fn now(&self) -> f64 {
        #[cfg(test)]
        {
            let clock = self.test_clock.lock().clone();
            if let Some(clock) = clock {
                return clock.now();
            }
        }
        common::now_float()
    }

    /// Waits `seconds` on the clock the waits of this context run on.
    pub(crate) async fn pause(&self, seconds: f64) {
        #[cfg(test)]
        {
            let clock = self.test_clock.lock().clone();
            if let Some(clock) = clock {
                clock.advance(seconds);
                return;
            }
        }
        Timer::sleep(seconds).await
    }

    /// Runs the waits of this context on `clock` from now on.
    #[cfg(test)]
    pub(crate) fn use_test_clock(&self, clock: Arc<SteppedClock>) { *self.test_clock.lock() = Some(clock); }
}

/// A clock that moves only when a wait pauses on it, so a test waits for nothing.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct SteppedClock {
    now: parking_lot::Mutex<f64>,
    pauses: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl SteppedClock {
    fn now(&self) -> f64 { *self.now.lock() }

    fn advance(&self, seconds: f64) {
        *self.now.lock() += seconds;
        self.pauses.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// How many pauses were made on this clock.
    pub(crate) fn pauses(&self) -> usize { self.pauses.load(AtomicOrdering::SeqCst) }
}

/// The warn line of the first stale answer of a send (R35.1.12A item 2).
pub(crate) fn stale_nonce_text(ticker: &str, reported: U256, addr: Address, recorded: U256) -> String {
    format!(
        "[{ticker}] the nodes report pending nonce {reported} for addr {addr:?}, not above nonce {recorded} of the \
         last accepted transaction; asking again"
    )
}

/// The warn line of a send that goes on with a stale answer after the bound (R35.1.12A item 3).
pub(crate) fn stale_nonce_bound_text(ticker: &str, reported: U256, addr: Address) -> String {
    format!("[{ticker}] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s; going on with it")
}

/// The warn line of a node whose answer is left out of a nonce read (CRD ch.35, status note of 2026-12-14 after
/// T35.41, item 1): the node reported `reported`, above `nonce`, which nodes of `hosts` hosts report.
/// `node_line(before, after)` builds the node's R35.1.16 line around the two texts, or gives `None` when the node
/// cannot be named; such a node is called "a node" in a line that starts with the coin's `ticker`.
pub(crate) fn left_out_nonce_text(
    ticker: &str,
    reported: U256,
    addr: Address,
    nonce: U256,
    hosts: usize,
    node_line: impl Fn(&str, &str) -> Option<String>,
) -> String {
    let after = format!(
        " reports pending nonce {reported} for addr {addr:?}, above nonce {nonce} that nodes of {hosts} hosts report; \
         it is left out of this read"
    );
    node_line("", &after).unwrap_or_else(|| format!("[{ticker}] a node{after}"))
}

/// The warn line of a send whose polls reached their bound (CRD ch.35, status note of 2026-12-14 after T35.41, item
/// 4): no node reported a pending nonce above `nonce`, the nonce of the accepted transaction `hash`.
pub(crate) fn nonce_wait_bound_text(ticker: &str, nonce: U256, addr: Address, hash: H256) -> String {
    format!(
        "[{ticker}] no node reports a pending nonce above {nonce} for addr {addr:?} 30 s after transaction {hash:#x} \
         was accepted; going on"
    )
}

/// What the answers of one round of step 1 give (CRD ch.35, status note of 2026-12-14 after T35.41, item 1).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NonceDecision {
    /// No answer counts: every answer is at or below the nonce `recorded` of the last accepted broadcast. `highest`
    /// is the highest answer of the round.
    Stale { highest: U256, recorded: U256 },
    /// The nonce of the read.
    Agreed(AgreedNonce),
}

/// The nonce of a read, and what the answers of the round are to it. A position is the place of an answer in the
/// round the decision was made over.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AgreedNonce {
    pub(crate) nonce: U256,
    /// The positions of the answers that equal `nonce`; never empty.
    pub(crate) reported_by: Vec<usize>,
    /// The positions of the answers above `nonce`: the nodes that are left out of the read.
    pub(crate) left_out: Vec<usize>,
    /// The number of distinct hosts whose nodes reported `nonce`.
    pub(crate) hosts: usize,
}

/// The nonce the nodes agree on (CRD ch.35, status note of 2026-12-14 after T35.41, item 1), from the answers of
/// one round of step 1 and the nonce `recorded` for the chain and the address, if any. An answer is the host of its
/// node, if the URL of the node names one, and the pending nonce the node reported.
///
/// - With a record, an answer that is not above the recorded nonce does not count. When no answer counts, the
///   round is stale.
/// - Of the answers that count: when nodes of two or more distinct hosts report one same value, the highest such
///   value is the nonce, and every node with an answer above it is left out.
/// - Otherwise the highest answer that counts is the nonce.
///
/// A node without a host counts for no host; its answer is an answer like any other. `None` when the round holds
/// no answer.
pub(crate) fn decide_nonce(answers: &[(Option<String>, U256)], recorded: Option<U256>) -> Option<NonceDecision> {
    let highest = answers.iter().map(|(_, nonce)| *nonce).max()?;
    let counts = |nonce: U256| match recorded {
        Some(recorded) => nonce > recorded,
        None => true,
    };
    if let Some(recorded) = recorded {
        if !counts(highest) {
            return Some(NonceDecision::Stale { highest, recorded });
        }
    }
    let agreed_on = answers
        .iter()
        .map(|(_, nonce)| *nonce)
        .filter(|nonce| counts(*nonce) && hosts_reporting(answers, *nonce) >= AGREEING_HOSTS)
        .max();
    // Without a value that two hosts report, the highest answer is the nonce; it counts, or the round were stale.
    let nonce = match agreed_on {
        Some(value) => value,
        None => highest,
    };
    Some(NonceDecision::Agreed(AgreedNonce {
        nonce,
        reported_by: positions_of(answers, |answer| answer == nonce),
        left_out: positions_of(answers, |answer| answer > nonce),
        hosts: hosts_reporting(answers, nonce),
    }))
}

/// The nonce a read goes on with at the bound of a stale round (R35.1.12A item 3; CRD ch.35, status note of
/// 2026-12-14 after T35.41, item 1, first case): `answers` are the answers of a round that is stale to `recorded`,
/// so none of them is above it.
///
/// - When at least one answer equals `recorded`, that nonce is the nonce, the nodes that reported it are the nodes
///   of the read, and no node is left out: an answer below the recorded nonce comes from a node that is further
///   behind.
/// - When no answer equals `recorded`, every answer counts, and the decision is the one of [`decide_nonce`] without
///   a record.
///
/// `None` when the round holds no answer.
pub(crate) fn decide_nonce_at_the_bound(answers: &[(Option<String>, U256)], recorded: U256) -> Option<AgreedNonce> {
    let reported_by = positions_of(answers, |answer| answer == recorded);
    if !reported_by.is_empty() {
        return Some(AgreedNonce {
            nonce: recorded,
            reported_by,
            left_out: Vec::new(),
            hosts: hosts_reporting(answers, recorded),
        });
    }
    match decide_nonce(answers, None)? {
        NonceDecision::Agreed(agreed) => Some(agreed),
        // Without a record no round is stale.
        NonceDecision::Stale { .. } => None,
    }
}

/// The number of distinct hosts whose nodes reported `value` in `answers`.
fn hosts_reporting(answers: &[(Option<String>, U256)], value: U256) -> usize {
    let hosts: HashSet<&str> = answers
        .iter()
        .filter(|(_, nonce)| *nonce == value)
        .filter_map(|(host, _)| host.as_deref())
        .collect();
    hosts.len()
}

/// The positions of the answers that `keep` holds for.
fn positions_of(answers: &[(Option<String>, U256)], keep: impl Fn(U256) -> bool) -> Vec<usize> {
    let kept = answers.iter().enumerate().filter(|(_, (_, answer))| keep(*answer));
    kept.map(|(position, _)| position).collect()
}

/// The nonce read of every transaction a coin signs (CRD ch.35, status note of 2026-12-14 after T35.41, items 1
/// and 2): step 1 of R35.1.12, made by `ask`, the decision of [`decide_nonce`] over its answers, and the wait on a
/// stale round of R35.1.12A items 2 and 3.
///
/// While a record of `chain` and `addr` exists and no answer is above it, `ask` is made again after a pause, up to
/// [`STALE_NONCE_BOUND_S`] from the first stale round; then the record is deleted and the read goes on with the
/// decision of [`decide_nonce_at_the_bound`] over that round. A coin that is not `guarded` reads no record, so its
/// rounds are never stale. A failing `ask` fails the read at once.
///
/// The answer is the nonce and the nodes that reported it: the set of nodes of step 2. Each node that is left out
/// gets one warn line ([`left_out_nonce_text`]). The read writes no record.
pub(crate) async fn agreed_pending_nonce<F, Fut>(
    records: &AcceptedNonces,
    guarded: bool,
    ticker: &str,
    chain: &NonceChain,
    addr: Address,
    mut ask: F,
) -> Result<PendingNonce, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<NodeNonce>, String>>,
{
    let mut first_stale_at: Option<f64> = None;
    loop {
        let answers = ask().await?;
        let of_hosts: Vec<(Option<String>, U256)> = answers
            .iter()
            .map(|answer| (node_host(&answer.node.url), answer.nonce))
            .collect();
        let recorded = if guarded { records.recorded(chain, addr) } else { None };
        let mut decision = decide_nonce(&of_hosts, recorded);
        let mut after_the_bound = false;
        if let Some(NonceDecision::Stale { highest, recorded }) = decision {
            let now = records.now();
            match first_stale_at {
                Some(since) if now - since >= STALE_NONCE_BOUND_S => {
                    records.forget(chain, addr);
                    decision = decide_nonce_at_the_bound(&of_hosts, recorded).map(NonceDecision::Agreed);
                    after_the_bound = true;
                },
                Some(_) => {
                    records.pause(STALE_NONCE_PAUSE_S).await;
                    continue;
                },
                None => {
                    common::log::warn!("{}", stale_nonce_text(ticker, highest, addr, recorded));
                    first_stale_at = Some(now);
                    records.pause(STALE_NONCE_PAUSE_S).await;
                    continue;
                },
            }
        }
        let Some(NonceDecision::Agreed(agreed)) = decision else {
            return ERR!("No node answered the nonce request for addr {:?}", addr);
        };
        if after_the_bound {
            common::log::warn!("{}", stale_nonce_bound_text(ticker, agreed.nonce, addr));
        }
        let mut nodes = Vec::with_capacity(agreed.reported_by.len());
        for (position, answer) in answers.into_iter().enumerate() {
            if agreed.reported_by.contains(&position) {
                nodes.push(answer.node);
            } else if agreed.left_out.contains(&position) {
                let line = left_out_nonce_text(
                    ticker,
                    answer.nonce,
                    addr,
                    agreed.nonce,
                    agreed.hosts,
                    |before, after| {
                        crate::eth::alloy_compat::provider::direct_node_line(&answer.node.web3, before, after)
                    },
                );
                common::log::warn!("{line}");
            }
        }
        return Ok(PendingNonce {
            nonce: agreed.nonce,
            nodes,
        });
    }
}

#[cfg_attr(test, mockable)]
impl EthCoin {
    /// The nonce of `addr` for a transaction that this coin builds and returns without a broadcast: `withdraw`, the
    /// NFT withdraw and the raw-transaction signer (CRD ch.35, status note of 2026-12-14 after T35.41, item 2).
    ///
    /// It is the read of [`agreed_pending_nonce`], keyed by the chain of the coin and by `addr`, the address whose
    /// nonce is read, over the record of `coins_ctx`. Each making of step 1 is bounded by `step_limit_s` seconds
    /// ([`BUILD_NONCE_STEP_LIMIT_S`]; a test gives a shorter one) and fails the read with a fixed text when it
    /// reaches the bound. The wait on a stale round is not cut by that limit: it runs to its own bound. The read
    /// writes no record.
    pub(crate) fn nonce_for_build(
        &self,
        coins_ctx: Arc<CoinsContext>,
        addr: Address,
        step_limit_s: f64,
    ) -> Box<dyn Future<Item = U256, Error = String> + Send> {
        let coin = self.clone();
        let fut = async move {
            let chain = coin.nonce_chain();
            let web3s = &coin.web3_instances;
            let step_one = || async move {
                let step = Box::pin(pending_nonce_answers(addr, web3s, NONCE_ROUND_INTERVAL_S));
                match select(step, Timer::sleep(step_limit_s)).await {
                    Either::Left((answers, _)) => answers,
                    Either::Right(_) => Err(NONCE_STEP_TIMED_OUT.to_owned()),
                }
            };
            let records = &coins_ctx.evm_accepted_nonces;
            let guarded = coin.guards_stale_nonce();
            let pending = agreed_pending_nonce(records, guarded, coin.ticker(), &chain, addr, step_one).await?;
            Ok(pending.nonce)
        };
        Box::new(fut.boxed().compat())
    }
}

impl EthCoin {
    /// Records the nonce of the raw transaction `raw`, which a node has just accepted through the raw submission
    /// of this coin, as the nonce of an accepted broadcast (CRD ch.35, status note of 2026-12-14 after T35.41, item
    /// 2; R35.1.12A item 1). Nothing is recorded when the coin does not guard a stale nonce, when the bytes are not
    /// read as a signed transaction, or when another address than the coin's own signed it.
    pub(crate) fn record_accepted_raw_tx(&self, raw: &[u8]) {
        if !self.guards_stale_nonce() {
            return;
        }
        let Ok(tx) = signed_eth_tx_from_bytes(raw) else {
            return;
        };
        if tx.sender() != self.my_address {
            return;
        }
        let coins_ctx = MmArc::from_weak(&self.ctx).and_then(|ctx| CoinsContext::from_ctx(&ctx).ok());
        if let Some(coins_ctx) = coins_ctx {
            coins_ctx
                .evm_accepted_nonces
                .record(&self.nonce_chain(), self.my_address, tx.nonce);
        }
    }
}

/// The guard of a lock of [`NonceLocks`]: the lock is held until the guard is dropped.
pub(crate) struct NonceLockGuard(#[allow(dead_code)] futures::lock::OwnedMutexGuard<()>);

/// The locks that order the sites which read a nonce and sign with it, one per pair of chain and sending address,
/// the pair of the record of R35.1.12A item 1 (CRD ch.35, status note of 2026-12-14 after T35.41, item 3). A
/// platform coin and its tokens share a lock; coins of different chains, and different addresses of one chain, do
/// not. A lock is made on its first use and kept for the life of the node.
#[derive(Default)]
pub(crate) struct NonceLocks {
    locks: parking_lot::Mutex<HashMap<(NonceChain, Address), Arc<futures::lock::Mutex<()>>>>,
}

impl NonceLocks {
    /// Waits for the lock of `chain` and `addr` and returns its guard.
    ///
    /// `tick` is invoked while the lock is waited for, as [`common::custom_futures::TimedAsyncMutex::lock`]
    /// invokes it: with the time the wait started and the current time, which are equal at the first invocation.
    /// It returns the seconds until its next invocation, or an error that ends the wait.
    pub(crate) async fn lock<F, E>(&self, chain: &NonceChain, addr: Address, mut tick: F) -> Result<NonceLockGuard, E>
    where
        F: FnMut(f64, f64) -> Result<f64, E>,
    {
        let lock = self.locks.lock().entry((chain.clone(), addr)).or_default().clone();
        let start = common::now_float();
        let mut now = start;
        let mut locking = lock.lock_owned();
        loop {
            let tick_after = tick(start, now)?;
            match select(locking, Timer::till(now + tick_after)).await {
                Either::Left((guard, _)) => return Ok(NonceLockGuard(guard)),
                Either::Right((_, still_locking)) => {
                    now = common::now_float();
                    locking = still_locking;
                },
            }
        }
    }
}
