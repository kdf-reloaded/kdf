//! A stale pending nonce (CRD ch.35 R35.1.12A items 1 to 4): the nonce of the last accepted broadcast of a chain
//! and sending address is kept in memory, with the hash of its transaction, and step 1 of a send whose nodes report
//! a pending nonce not above it is asked again for a bounded time.
//!
//! One rule for every nonce read (CRD ch.35, status note of 2026-12-14 after T35.41, items 1 to 3 and 5):
//!
//! - [`decide_nonce`]: the nonce the nodes of one round agree on (item 1), without a node and without a clock.
//! - [`decide_at_the_bound`]: what a read does at the bound of a stale round, from what the nodes answered about
//!   the recorded transaction (item 5), and [`decide_nonce_at_the_bound`]: the nonce it goes on with when that
//!   transaction is taken as dropped (item 1, first case). Both are as pure as the decision above.
//! - [`NonceReaders`]: the nodes a read is made over and the way their answers are counted ([`Counting`]), from
//!   the policy of the coin for swap evidence (item 1, first case; CRD ch.51 R100): the nodes of the coin, counted
//!   by host, or the trusted entries alone, each a voice of its own.
//! - [`agreed_pending_nonce`]: the nonce read of every transaction a coin signs: step 1, the decision, the wait on
//!   a stale round and the request for the recorded transaction at its bound.
//! - `EthCoin::nonce_for_build`: that read for a transaction that is built and returned without a broadcast
//!   (item 2), with the limit of such a site on each making of step 1.
//! - `EthCoin::record_accepted_raw_tx`: the record of a raw transaction that a node accepted through the coin's raw
//!   submission, when its sender is the coin's own address or an address that has a lock of [`NonceLocks`] (item 2).
//! - [`NonceLocks`]: the lock per chain and sending address that orders the signing sites (item 3).
//! - [`left_out_nonce_text`], [`stale_nonce_ahead_text`], [`nonce_wait_bound_text`], [`recorded_tx_returned_text`],
//!   [`left_out_after_recorded_text`]: the warn lines of items 1, 4 and 5, [`stale_nonce_ahead_bound_text`],
//!   [`recorded_tx_too_few_answers_text`]: the error texts of item 5, and [`no_trusted_node_answered_text`]: the
//!   error text of item 1 for a read over trusted entries of which none answers.

use super::*;
use crate::swap_evidence::{node_host, node_name};
use crate::SwapEvidencePolicy;
use std::collections::HashSet;

/// The pause between two askings of a stale step 1 (R35.1.12A item 2).
const STALE_NONCE_PAUSE_S: f64 = 1.;

/// How long a stale step 1 is asked again, counted from its first stale answer (R35.1.12A items 2 and 3).
const STALE_NONCE_BOUND_S: f64 = 30.;

/// The number of voices that must report one same value for that value to be the nonce the nodes agree on (CRD
/// ch.35, status note of 2026-12-14 after T35.41, item 1). A voice is a distinct host, or a trusted entry in a
/// read that is made over the trusted entries ([`Counting`]).
const AGREEING_VOICES: usize = 2;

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

/// What the record keeps of the last accepted broadcast of a chain and sending address: the nonce of the
/// transaction (R35.1.12A item 1) and its hash (CRD ch.35, status note of 2026-12-14 after T35.41, item 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedTx {
    pub(crate) nonce: U256,
    pub(crate) hash: H256,
}

/// The last accepted broadcasts, by chain and sending address (R35.1.12A item 1), in memory only.
#[derive(Default)]
pub(crate) struct AcceptedNonces {
    records: parking_lot::Mutex<HashMap<(NonceChain, Address), AcceptedTx>>,
    /// The clock a test runs the waits on, instead of the real one.
    #[cfg(test)]
    test_clock: parking_lot::Mutex<Option<Arc<SteppedClock>>>,
}

impl AcceptedNonces {
    /// Records `nonce` and `hash`, the nonce and the hash of an accepted transaction, for `chain` and `addr`; a
    /// higher nonce replaces a lower one with its hash.
    pub(crate) fn record(&self, chain: &NonceChain, addr: Address, nonce: U256, hash: H256) {
        let accepted = AcceptedTx { nonce, hash };
        let mut records = self.records.lock();
        let recorded = records.entry((chain.clone(), addr)).or_insert(accepted);
        if nonce > recorded.nonce {
            *recorded = accepted;
        }
    }

    /// The recorded nonce of `chain` and `addr`, if any.
    pub(crate) fn recorded(&self, chain: &NonceChain, addr: Address) -> Option<U256> {
        self.recorded_tx(chain, addr).map(|accepted| accepted.nonce)
    }

    /// The recorded transaction of `chain` and `addr`, if any: its nonce and its hash.
    pub(crate) fn recorded_tx(&self, chain: &NonceChain, addr: Address) -> Option<AcceptedTx> {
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

    pub(crate) fn advance(&self, seconds: f64) {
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

/// The warn line of the first stale round of a read in which no answer is at or below the recorded nonce, in place
/// of [`stale_nonce_text`] (CRD ch.35, status note of 2026-12-14 after T35.41, item 1, first case): `reported` is
/// the highest answer of the round.
pub(crate) fn stale_nonce_ahead_text(ticker: &str, reported: U256, addr: Address, recorded: U256) -> String {
    format!(
        "[{ticker}] the nodes report pending nonce {reported} for addr {addr:?}, more than one above nonce {recorded} \
         of the last accepted transaction, and no two hosts report one same value; asking again"
    )
}

/// The error text of a read that ends at the bound of a stale round in which no answer is at or below the recorded
/// nonce while a node returns the recorded transaction (CRD ch.35, status note of 2026-12-14 after T35.41, item 5,
/// first case, the exception): `reported` is the highest answer of the round. It carries no text of a node.
pub(crate) fn stale_nonce_ahead_bound_text(ticker: &str, reported: U256, addr: Address, recorded: U256) -> String {
    format!(
        "[{ticker}] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s, more than one above \
         nonce {recorded} of the last accepted transaction, and no two hosts report one same value; no nonce is taken"
    )
}

/// The warn line of a send that goes on with a stale answer after the bound (R35.1.12A item 3).
pub(crate) fn stale_nonce_bound_text(ticker: &str, reported: U256, addr: Address) -> String {
    format!("[{ticker}] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s; going on with it")
}

/// The warn line of a read that goes on at the bound of a stale round with the nonce after the recorded one (CRD
/// ch.35, status note of 2026-12-14 after T35.41, item 5): the nodes still report `reported`, and a node returns
/// the recorded transaction `hash` of nonce `recorded`.
pub(crate) fn recorded_tx_returned_text(
    ticker: &str,
    reported: U256,
    addr: Address,
    hash: H256,
    recorded: U256,
    next: U256,
) -> String {
    format!(
        "[{ticker}] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s, and a node returns \
         transaction {hash:#x} of nonce {recorded}; going on with nonce {next}"
    )
}

/// The error text of a read that ends at the bound of a stale round because no node returned the recorded
/// transaction `hash` and too few nodes answered that they do not have it, or none answered at all (CRD ch.35,
/// status note of 2026-12-14 after T35.41, item 5, third case). It carries no text of a node.
pub(crate) fn recorded_tx_too_few_answers_text(ticker: &str, hash: H256, addr: Address) -> String {
    format!(
        "[{ticker}] too few nodes answered the request for transaction {hash:#x}, the last accepted transaction of \
         addr {addr:?}; no nonce is taken"
    )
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

/// The warn line of a node whose answer is left out of a read that goes on with the nonce after the recorded one,
/// because a node returned the recorded transaction (CRD ch.35, status note of 2026-12-14 after T35.41, item 5,
/// first case): the node reported `reported`, above `next`, and did not return that transaction. No node reported
/// `next`, so the line names no hosts for it. The node is named as in [`left_out_nonce_text`].
pub(crate) fn left_out_after_recorded_text(
    ticker: &str,
    reported: U256,
    addr: Address,
    next: U256,
    node_line: impl Fn(&str, &str) -> Option<String>,
) -> String {
    let after = format!(
        " reports pending nonce {reported} for addr {addr:?}, above nonce {next}, the nonce after the last accepted \
         transaction; it is left out of this read"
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

/// The error text of a read over the trusted entries of a coin of which none answered step 1, or of which the coin
/// has none (CRD ch.35, status note of 2026-12-14 after T35.41, item 1, first case). It carries no node and no URL.
pub(crate) fn no_trusted_node_answered_text(ticker: &str, addr: Address) -> String {
    format!("[{ticker}] no trusted node answered the nonce request for addr {addr:?}; no nonce is taken")
}

/// How the answers of a round are counted, which follows from the nodes the round was made over ([`NonceReaders`];
/// CRD ch.35, status note of 2026-12-14 after T35.41, item 1, first case). It is no policy: a decision reads only
/// what a voice is and whether the only answer of a round counts alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Counting {
    /// The round was made over the nodes of the coin. A voice is a distinct host; a node without a host is no
    /// voice. An answer that is more than one above a record needs two voices.
    Hosts,
    /// The round was made over the trusted entries of the coin. Each answer is a voice of its own, whatever its
    /// host, and the only answer of a round counts alone above a record.
    TrustedEntries,
}

/// The nodes a nonce read of a coin is made over, and the way their answers are counted (CRD ch.35, status note of
/// 2026-12-14 after T35.41, item 1, first case). Both follow the coin's policy for swap evidence (CRD ch.51 R100)
/// as the coin holds it since its activation; nothing is judged by the hosts that answer a round.
///
/// The read does everything over `nodes`: the rounds of step 1, the question for the recorded transaction at the
/// bound of a stale round, and the set of nodes of step 2. A node of the coin that is not among them is not asked
/// by the read, and gets no transaction from it.
pub(crate) struct NonceReaders {
    /// The nodes of the read, in the order of the node list of the coin.
    pub(crate) nodes: Vec<Web3Instance>,
    pub(crate) counting: Counting,
}

impl NonceReaders {
    /// The nodes of the read of a coin that answers `policy` and whose node list is `web3s`.
    ///
    /// - A trusted node: the trusted entries alone, which are the entries of `web3s` with the node name of the
    ///   trusted node, as the swap-evidence reads find it ([`node_name`]: host and port, so two schemes of one host
    ///   and port are two trusted entries, and another port of that host is none). An entry whose URL names no
    ///   host is never one of them.
    /// - The operator's own daemon: every entry of `web3s`, as trusted entries.
    /// - Every other policy: the nodes of the coin, counted by host.
    pub(crate) fn of(policy: &SwapEvidencePolicy, web3s: &[Web3Instance]) -> NonceReaders {
        match policy {
            SwapEvidencePolicy::Trusted { node } => {
                let trusted = node_host(node).map(|_| node_name(node));
                let is_trusted =
                    |entry: &&Web3Instance| node_host(&entry.url).is_some() && Some(entry.node_name()) == trusted;
                NonceReaders {
                    nodes: web3s.iter().filter(is_trusted).cloned().collect(),
                    counting: Counting::TrustedEntries,
                }
            },
            SwapEvidencePolicy::OwnDaemon => NonceReaders {
                nodes: web3s.to_vec(),
                counting: Counting::TrustedEntries,
            },
            SwapEvidencePolicy::TwoNodes { .. }
            | SwapEvidencePolicy::Insufficient { .. }
            | SwapEvidencePolicy::NotAdopted => NonceReaders {
                nodes: web3s.to_vec(),
                counting: Counting::Hosts,
            },
        }
    }
}

/// One answer of a round of step 1, as the decisions see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoundAnswer {
    /// The host of the node, if the URL of the node names one.
    pub(crate) host: Option<String>,
    /// The pending nonce the node reported.
    pub(crate) nonce: U256,
}

/// What the answers of one round of step 1 give (CRD ch.35, status note of 2026-12-14 after T35.41, item 1).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NonceDecision {
    /// No answer counts against the nonce `recorded` of the last accepted broadcast, and at least one answer is at
    /// or below it. `highest` is the highest answer that is not above the recorded nonce.
    Stale { highest: U256, recorded: U256 },
    /// No answer counts against the nonce `recorded`, and no answer is at or below it: every answer is more than
    /// one above it, and no two voices report one same value. `highest` is the highest answer of the round.
    StaleAhead { highest: U256, recorded: U256 },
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
/// one round of step 1, the way they are counted and the nonce `recorded` for the chain and the address, if any.
/// A voice is a distinct host, or each answer in a round of trusted entries ([`Counting`]).
///
/// - With a record, an answer that is not above the recorded nonce does not count. An answer above it counts when
///   it is the recorded nonce plus one, or when two or more voices report that same value, or, in a round of
///   trusted entries, when it is the only answer of the round. One voice among others thus moves the nonce to the
///   next one and not past it, whatever the others report. When no answer counts, the round is stale:
///   [`NonceDecision::Stale`] when an answer is at or below the recorded nonce, and [`NonceDecision::StaleAhead`]
///   when none is.
/// - Without a record every answer counts, whoever gave it.
/// - Of the answers that count: when two or more voices report one same value, the highest such value is the
///   nonce, and every node with an answer above it is left out.
/// - Otherwise the highest answer that counts is the nonce, and every node with an answer above it, which does not
///   count, is left out.
///
/// A node without a host counts for no host; its answer is an answer like any other. `None` when the round holds
/// no answer.
pub(crate) fn decide_nonce(
    answers: &[RoundAnswer],
    counting: Counting,
    recorded: Option<U256>,
) -> Option<NonceDecision> {
    let highest = answers.iter().map(|answer| answer.nonce).max()?;
    // One trusted entry that answers decides alone; a second entry that is silent is no answer of the round.
    let the_only_answer_counts = counting == Counting::TrustedEntries && answers.len() == 1;
    let voices = |value: U256| voices_reporting(answers, counting, value);
    let counts = |answer: &RoundAnswer| match recorded {
        None => true,
        Some(recorded) => {
            let next = recorded.saturating_add(U256::one());
            let on_its_own = answer.nonce == next || the_only_answer_counts;
            answer.nonce > recorded && (on_its_own || voices(answer.nonce) >= AGREEING_VOICES)
        },
    };
    let counting_answers = answers
        .iter()
        .filter(|answer| counts(answer))
        .map(|answer| answer.nonce);
    let Some(highest_counting) = counting_answers.clone().max() else {
        // Without a record every answer counts, so a round that holds an answer is stale only against a record.
        let recorded = recorded?;
        let not_above = answers
            .iter()
            .map(|answer| answer.nonce)
            .filter(|nonce| *nonce <= recorded);
        return Some(match not_above.max() {
            Some(highest) => NonceDecision::Stale { highest, recorded },
            // Every answer is more than one above the recorded nonce, and none of them counts.
            None => NonceDecision::StaleAhead { highest, recorded },
        });
    };
    let agreed_on = counting_answers.filter(|nonce| voices(*nonce) >= AGREEING_VOICES).max();
    // Without a value that two voices report, the highest answer that counts is the nonce.
    let nonce = match agreed_on {
        Some(value) => value,
        None => highest_counting,
    };
    Some(NonceDecision::Agreed(AgreedNonce {
        nonce,
        reported_by: positions_of(answers, |answer| answer == nonce),
        left_out: positions_of(answers, |answer| answer > nonce),
        hosts: hosts_reporting(answers, nonce),
    }))
}

/// The nonce a read goes on with at the bound of a stale round when the recorded transaction is taken as dropped
/// (R35.1.12A item 3; CRD ch.35, status note of 2026-12-14 after T35.41, item 1, first case): `answers` are the
/// answers of a round that is stale to `recorded`.
///
/// - When at least one answer equals `recorded`, that nonce is the nonce and the nodes that reported it are the
///   nodes of the read. A node that reports more is left out; an answer below the recorded nonce comes from a node
///   that is further behind, which is not named.
/// - When no answer equals `recorded`, every answer counts, and the decision is the one of [`decide_nonce`] without
///   a record, with the same way of counting.
///
/// `None` when the round holds no answer.
pub(crate) fn decide_nonce_at_the_bound(
    answers: &[RoundAnswer],
    counting: Counting,
    recorded: U256,
) -> Option<AgreedNonce> {
    let reported_by = positions_of(answers, |answer| answer == recorded);
    if !reported_by.is_empty() {
        return Some(AgreedNonce {
            nonce: recorded,
            reported_by,
            left_out: positions_of(answers, |answer| answer > recorded),
            hosts: hosts_reporting(answers, recorded),
        });
    }
    match decide_nonce(answers, counting, None)? {
        NonceDecision::Agreed(agreed) => Some(agreed),
        // Without a record no round is stale.
        NonceDecision::Stale { .. } | NonceDecision::StaleAhead { .. } => None,
    }
}

/// Whether the answers of a round settle the nonce of a read, so that no node is needed beyond those that gave them
/// (CRD ch.35, status note of 2026-12-16 after T35.47, item (f)). By the decision of [`decide_nonce`] over them they do
/// not when the round is stale, when an answer above the nonce is left out, or when answers are counted by host, no
/// record exists and no two hosts report the nonce.
pub(crate) fn is_settled(answers: &[RoundAnswer], counting: Counting, recorded: Option<U256>) -> bool {
    match decide_nonce(answers, counting, recorded) {
        Some(NonceDecision::Agreed(agreed)) => {
            let is_agreed_on =
                recorded.is_some() || counting == Counting::TrustedEntries || agreed.hosts >= AGREEING_VOICES;
            agreed.left_out.is_empty() && is_agreed_on
        },
        Some(NonceDecision::Stale { .. } | NonceDecision::StaleAhead { .. }) | None => false,
    }
}

/// What one node answered when it was asked for the recorded transaction at the bound of a stale round (CRD ch.35,
/// status note of 2026-12-14 after T35.41, item 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordedTxAnswer {
    /// The node returned the transaction, pending or in a block.
    Returned,
    /// The node answered that it does not have the transaction.
    NotHeld,
    /// The node gave no answer: its request failed, or reached the bound of one node.
    NoAnswer,
}

/// What one node of the read answered about the recorded transaction, and what the decision at the bound knows of
/// that node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeTxAnswer {
    /// The host of the node, if the URL of the node names one.
    pub(crate) host: Option<String>,
    pub(crate) answer: RecordedTxAnswer,
}

/// What a read does at the bound of a stale round (CRD ch.35, status note of 2026-12-14 after T35.41, item 5).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BoundDecision {
    /// A node returned the recorded transaction, and an answer of the round is at or below the recorded nonce: the
    /// read goes on with the nonce after the recorded one, and the record is kept.
    Next(NextNonce),
    /// A node returned the recorded transaction, and no answer of the round is at or below the recorded nonce: the
    /// read ends with an error that names `highest`, the highest answer of the round, and the record is kept. No
    /// nonce is taken from such a round while the recorded transaction is alive.
    AheadOfTheRecord { highest: U256 },
    /// No node returned the recorded transaction, and enough nodes answered that they do not have it: the record
    /// is deleted and the read goes on with the decision of [`decide_nonce_at_the_bound`].
    Dropped(AgreedNonce),
    /// No node returned the recorded transaction, and too few nodes answered that they do not have it, or none
    /// answered at all: the read ends with an error, and the record is kept.
    TooFewAnswers,
}

/// The nonce after the recorded one, which a read goes on with when a node returned the recorded transaction.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NextNonce {
    pub(crate) nonce: U256,
    /// The places in the node list of the read of the nodes that returned the recorded transaction: the nodes of
    /// step 2; never empty.
    pub(crate) nodes: Vec<usize>,
    /// The positions of the answers above `nonce` whose nodes did not return the recorded transaction: the nodes
    /// that are left out of the read.
    pub(crate) left_out: Vec<usize>,
}

/// What a read does at the bound of a stale round (CRD ch.35, status note of 2026-12-14 after T35.41, item 5),
/// without a node and without a clock. `answers` are the answers of the round, which is stale to `recorded`, and
/// `places[i]` is the place of the node of `answers[i]` in the node list of the read ([`NonceReaders`]).
/// `tx_answers` holds what each node of that list answered about the recorded transaction, in the order of the
/// list, and `counting` is the way the answers of the round are counted.
///
/// - A node returned the transaction, and an answer of the round is at or below `recorded`: the nonce is
///   `recorded` plus one, which no node reported; the transaction that a node returns stands for it. The nodes of
///   step 2 are the nodes that returned it. A node that reports more than that nonce is left out, unless it
///   returned the transaction and so is a node of step 2.
/// - A node returned the transaction, and the round holds answers of which none is at or below `recorded`:
///   [`BoundDecision::AheadOfTheRecord`]. The recorded nonce plus one would be below what every node reports, and
///   the highest answer is not taken while the recorded transaction is alive.
/// - No node returned it, and enough nodes answered that they do not have it: [`decide_nonce_at_the_bound`]. Enough
///   are every node whose answer is in the round, or nodes of two or more distinct hosts; in a read over trusted
///   entries one entry is enough. A node whose request failed may hold the transaction, so its silence is not
///   counted as "not found".
/// - Otherwise, when no node answered the question or too few did: [`BoundDecision::TooFewAnswers`].
///
/// `None` when the transaction is taken as dropped and the round holds no answer. A round without an answer is
/// never stale; were one given, a returned transaction gives the first case, and no node of it answers "not found"
/// for the round.
pub(crate) fn decide_at_the_bound(
    answers: &[RoundAnswer],
    places: &[usize],
    counting: Counting,
    recorded: U256,
    tx_answers: &[NodeTxAnswer],
) -> Option<BoundDecision> {
    let answer_of = |place: usize| tx_answers.get(place).map(|node| node.answer);
    let returned_by = |place: usize| answer_of(place) == Some(RecordedTxAnswer::Returned);
    let nodes: Vec<usize> = (0..tx_answers.len()).filter(|place| returned_by(*place)).collect();
    if nodes.is_empty() {
        let not_held = || {
            tx_answers
                .iter()
                .filter(|node| node.answer == RecordedTxAnswer::NotHeld)
        };
        let every_node_of_the_round = !places.is_empty()
            && places
                .iter()
                .all(|place| answer_of(*place) == Some(RecordedTxAnswer::NotHeld));
        let hosts: HashSet<&str> = not_held().filter_map(|node| node.host.as_deref()).collect();
        let enough = match counting {
            Counting::Hosts => every_node_of_the_round || hosts.len() >= AGREEING_VOICES,
            Counting::TrustedEntries => not_held().next().is_some(),
        };
        if !enough {
            return Some(BoundDecision::TooFewAnswers);
        }
        return decide_nonce_at_the_bound(answers, counting, recorded).map(BoundDecision::Dropped);
    }
    let highest = answers.iter().map(|answer| answer.nonce).max();
    if let Some(highest) = highest.filter(|_| answers.iter().all(|answer| answer.nonce > recorded)) {
        return Some(BoundDecision::AheadOfTheRecord { highest });
    }
    let nonce = recorded.saturating_add(U256::one());
    let above = positions_of(answers, |answer| answer > nonce);
    let left_out = above
        .into_iter()
        .filter(|position| !places.get(*position).is_some_and(|place| returned_by(*place)))
        .collect();
    Some(BoundDecision::Next(NextNonce { nonce, nodes, left_out }))
}

/// Asks every node of `web3s` that is not left out for the transaction `hash`, on hold or not, at the same time, each
/// on its own, within the bound of one node ([`Web3Instance::transaction_by_hash`]) and without a check first. The
/// answers are in the order of `web3s`, each with the host of its node. A node that is left out gave none (CRD ch.35,
/// status note of 2026-12-16 after T35.47, item (f)); only when every one is left out do their checks come first
/// (item (d)).
pub(crate) async fn recorded_tx_answers(web3s: &[Web3Instance], hash: H256) -> Vec<NodeTxAnswer> {
    let asked = nodes_to_ask(web3s);
    let asking = web3s.iter().map(|node| {
        let asked = asked.iter().find(|asked| asked.place.index() == node.place.index());
        let node = asked.map(Web3Instance::without_check_first);
        // The request of a node is not `Send` in the browser build, where one thread runs everything.
        crate::eth::alloy_compat::assert_send_future(async move {
            match node?.transaction_by_hash(hash).await {
                Ok(Some(_)) => Some(RecordedTxAnswer::Returned),
                Ok(None) => Some(RecordedTxAnswer::NotHeld),
                Err(_) => None,
            }
        })
    });
    let answers = join_all(asking).await;
    let answers = web3s.iter().zip(answers).map(|(node, answer)| NodeTxAnswer {
        host: node_host(&node.url),
        answer: answer.unwrap_or(RecordedTxAnswer::NoAnswer),
    });
    answers.collect()
}

/// Writes the warn line of a node that is left out of a read ([`left_out_nonce_text`]): its answer `left_out` is
/// above `nonce`, which nodes of `hosts` hosts report.
fn warn_left_out(ticker: &str, addr: Address, left_out: &NodeNonce, nonce: U256, hosts: usize) {
    let line = left_out_nonce_text(ticker, left_out.nonce, addr, nonce, hosts, |before, after| {
        crate::eth::alloy_compat::provider::direct_node_line(&left_out.node.web3, before, after)
    });
    common::log::warn!("{line}");
}

/// Writes the warn line of a node that is left out of a read which goes on with `next`, the nonce after the
/// recorded one ([`left_out_after_recorded_text`]): its answer `left_out` is above `next`.
fn warn_left_out_after_recorded(ticker: &str, addr: Address, left_out: &NodeNonce, next: U256) {
    let line = left_out_after_recorded_text(ticker, left_out.nonce, addr, next, |before, after| {
        crate::eth::alloy_compat::provider::direct_node_line(&left_out.node.web3, before, after)
    });
    common::log::warn!("{line}");
}

/// The number of distinct hosts whose nodes reported `value` in `answers`.
fn hosts_reporting(answers: &[RoundAnswer], value: U256) -> usize {
    let hosts: HashSet<&str> = answers
        .iter()
        .filter(|answer| answer.nonce == value)
        .filter_map(|answer| answer.host.as_deref())
        .collect();
    hosts.len()
}

/// The number of voices that reported `value` in `answers`: the distinct hosts whose nodes reported it, or, in a
/// round of trusted entries, the answers that equal it.
fn voices_reporting(answers: &[RoundAnswer], counting: Counting, value: U256) -> usize {
    match counting {
        Counting::Hosts => hosts_reporting(answers, value),
        Counting::TrustedEntries => answers.iter().filter(|answer| answer.nonce == value).count(),
    }
}

/// The positions of the answers that `keep` holds for.
fn positions_of(answers: &[RoundAnswer], keep: impl Fn(U256) -> bool) -> Vec<usize> {
    let kept = answers.iter().enumerate().filter(|(_, answer)| keep(answer.nonce));
    kept.map(|(position, _)| position).collect()
}

/// The nonce read of every transaction a coin signs (CRD ch.35, status note of 2026-12-14 after T35.41, items 1,
/// 2 and 5): step 1 of R35.1.12, made by `ask` over the nodes of `readers`, the decision of [`decide_nonce`] over
/// its answers, and the wait on a stale round of R35.1.12A items 2 and 3. `ask` is told which round to make: step 1
/// with what decides whether its answers settle the nonce, or the one that decides at the bound.
///
/// `readers` are the nodes of the read and the way their answers are counted ([`NonceReaders`]): the nodes of the
/// coin, or its trusted entries alone. `ask` must make its rounds over those nodes and no other. In a read over
/// trusted entries a step 1 without an answer fails the read with [`no_trusted_node_answered_text`] in place of
/// the text of `ask`, and a coin without a trusted entry fails so before `ask` is made.
///
/// While a record of `chain` and `addr` exists and no answer counts against it, `ask` is made again after a pause,
/// up to [`STALE_NONCE_BOUND_S`] from the first stale round. The first stale round writes one warn line:
/// [`stale_nonce_text`], or [`stale_nonce_ahead_text`] when no answer of that round is at or below the recorded
/// nonce. The first round that begins when the bound has been reached decides; one that began before it decides
/// nothing, whenever it ends (status note of 2026-12-16 after T35.47, item (f)). When that round is stale too, the
/// nodes of the read are asked for the recorded transaction, and the read does what [`decide_at_the_bound`] gives:
///
/// - a node returns the transaction, and an answer of the round is at or below the recorded nonce: the read goes
///   on with the nonce after the recorded one, the record is kept, and the nodes of step 2 are the nodes that
///   returned it ([`recorded_tx_returned_text`]);
/// - a node returns the transaction, and no answer of the round is at or below the recorded nonce: the read fails
///   with [`stale_nonce_ahead_bound_text`], and the record is kept;
/// - no node returns it and enough nodes answered that they do not have it: the record is deleted and the read
///   goes on with the decision of [`decide_nonce_at_the_bound`] over that round ([`stale_nonce_bound_text`]);
/// - otherwise: the read fails with [`recorded_tx_too_few_answers_text`], and the record is kept.
///
/// A coin that is not `guarded` reads no record, so its rounds are never stale. A failing `ask` fails the read at
/// once.
///
/// The answer is the nonce and the set of nodes of step 2: the nodes that reported the nonce, or the nodes that
/// returned the recorded transaction. Each node that is left out gets one warn line ([`left_out_nonce_text`], or
/// [`left_out_after_recorded_text`] in a read that goes on with the nonce after the recorded one). The read writes
/// no record.
pub(crate) async fn agreed_pending_nonce<F, Fut>(
    records: &AcceptedNonces,
    guarded: bool,
    ticker: &str,
    chain: &NonceChain,
    addr: Address,
    readers: &NonceReaders,
    mut ask: F,
) -> Result<PendingNonce, String>
where
    F: FnMut(NonceRound<'static>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<NodeNonce>, String>>,
{
    let (web3s, counting) = (readers.nodes.as_slice(), readers.counting);
    let over_trusted_entries = counting == Counting::TrustedEntries;
    // A coin whose trusted node is not among its nodes has no node to ask, and no other node stands in for it.
    if over_trusted_entries && web3s.is_empty() {
        return ERR!("{}", no_trusted_node_answered_text(ticker, addr));
    }
    let recorded_tx = || {
        if guarded {
            records.recorded_tx(chain, addr)
        } else {
            None
        }
    };
    let mut first_stale_at: Option<f64> = None;
    loop {
        let decides = first_stale_at.map_or(false, |since| records.now() - since >= STALE_NONCE_BOUND_S);
        let round = if decides {
            NonceRound::AtTheBound
        } else {
            NonceRound::StepOne {
                counting,
                recorded: recorded_tx().map(|accepted| accepted.nonce),
            }
        };
        let answers = match ask(round).await {
            Ok(answers) => answers,
            // No trusted entry answered step 1, after its rounds or at the limit of the site.
            Err(_) if over_trusted_entries => return ERR!("{}", no_trusted_node_answered_text(ticker, addr)),
            Err(e) => return Err(e),
        };
        let of_hosts: Vec<RoundAnswer> = answers
            .iter()
            .map(|answer| RoundAnswer {
                host: node_host(&answer.node.url),
                nonce: answer.nonce,
            })
            .collect();
        let recorded = recorded_tx();
        let mut decision = decide_nonce(&of_hosts, counting, recorded.map(|accepted| accepted.nonce));
        let mut after_the_bound = false;
        // A round is stale only against a record. `ahead` says that no answer is at or below the recorded nonce.
        let stale = match (&decision, recorded) {
            (Some(NonceDecision::Stale { highest, .. }), Some(accepted)) => Some((*highest, accepted, false)),
            (Some(NonceDecision::StaleAhead { highest, .. }), Some(accepted)) => Some((*highest, accepted, true)),
            _ => None,
        };
        if let Some((highest, accepted, ahead)) = stale {
            match first_stale_at {
                Some(_) if decides => {
                    // CRD ch.35, status note of 2026-12-14 after T35.41, item 5: before a nonce is taken, every
                    // node of the read is asked for the recorded transaction.
                    let tx_answers = recorded_tx_answers(web3s, accepted.hash).await;
                    let places: Vec<usize> = answers.iter().map(|answer| answer.place).collect();
                    match decide_at_the_bound(&of_hosts, &places, counting, accepted.nonce, &tx_answers) {
                        Some(BoundDecision::Next(next)) => {
                            let (hash, nonce) = (accepted.hash, accepted.nonce);
                            let line = recorded_tx_returned_text(ticker, highest, addr, hash, nonce, next.nonce);
                            common::log::warn!("{line}");
                            for answer in next.left_out.iter().filter_map(|position| answers.get(*position)) {
                                warn_left_out_after_recorded(ticker, addr, answer, next.nonce);
                            }
                            let nodes = next.nodes.iter().filter_map(|place| web3s.get(*place).cloned());
                            return Ok(PendingNonce {
                                nonce: next.nonce,
                                nodes: nodes.collect(),
                            });
                        },
                        // No answer is at or below the recorded nonce while the recorded transaction is alive: no
                        // nonce is taken, and the record is kept.
                        Some(BoundDecision::AheadOfTheRecord { highest }) => {
                            let text = stale_nonce_ahead_bound_text(ticker, highest, addr, accepted.nonce);
                            return ERR!("{}", text);
                        },
                        Some(BoundDecision::Dropped(agreed)) => {
                            records.forget(chain, addr);
                            decision = Some(NonceDecision::Agreed(agreed));
                            after_the_bound = true;
                        },
                        Some(BoundDecision::TooFewAnswers) => {
                            return ERR!("{}", recorded_tx_too_few_answers_text(ticker, accepted.hash, addr));
                        },
                        None => decision = None,
                    }
                },
                Some(since) => {
                    // A round that ended after the bound is followed by the one that decides at once.
                    if records.now() - since < STALE_NONCE_BOUND_S {
                        records.pause(STALE_NONCE_PAUSE_S).await;
                    }
                    continue;
                },
                None => {
                    let line = if ahead {
                        stale_nonce_ahead_text(ticker, highest, addr, accepted.nonce)
                    } else {
                        stale_nonce_text(ticker, highest, addr, accepted.nonce)
                    };
                    common::log::warn!("{line}");
                    first_stale_at = Some(records.now());
                    records.pause(STALE_NONCE_PAUSE_S).await;
                    continue;
                },
            }
        }
        let Some(NonceDecision::Agreed(agreed)) = decision else {
            if over_trusted_entries {
                return ERR!("{}", no_trusted_node_answered_text(ticker, addr));
            }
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
                warn_left_out(ticker, addr, &answer, agreed.nonce, agreed.hosts);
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
    /// nonce is read, over the record of `coins_ctx` and over the nodes of [`Self::nonce_readers`]. Each making of
    /// step 1 is bounded by `step_limit_s` seconds ([`BUILD_NONCE_STEP_LIMIT_S`]; a test gives a shorter one) and
    /// fails the read with a fixed text when it reaches the bound. The wait on a stale round is not cut by that
    /// limit: it runs to its own bound, where the nodes are asked for the recorded transaction as in every read
    /// (item 5). The round that decides there is not cut either (status note of 2026-12-16 after T35.47, item (f)).
    /// The read writes no record.
    pub(crate) fn nonce_for_build(
        &self,
        coins_ctx: Arc<CoinsContext>,
        addr: Address,
        step_limit_s: f64,
    ) -> Box<dyn Future<Item = U256, Error = String> + Send> {
        let coin = self.clone();
        let fut = async move {
            let chain = coin.nonce_chain();
            let readers = coin.nonce_readers();
            let web3s = &readers.nodes;
            let step_one = |round: NonceRound<'static>| async move {
                let step = Box::pin(pending_nonce_answers(addr, web3s, round, NONCE_ROUND_INTERVAL_S));
                if matches!(round, NonceRound::AtTheBound) {
                    return step.await;
                }
                match select(step, Timer::sleep(step_limit_s)).await {
                    Either::Left((answers, _)) => answers,
                    Either::Right(_) => Err(NONCE_STEP_TIMED_OUT.to_owned()),
                }
            };
            let records = &coins_ctx.evm_accepted_nonces;
            let guarded = coin.guards_stale_nonce();
            let read = agreed_pending_nonce(records, guarded, coin.ticker(), &chain, addr, &readers, step_one);
            Ok(read.await?.nonce)
        };
        Box::new(fut.boxed().compat())
    }
}

impl EthCoin {
    /// The nodes the nonce reads of this coin are made over, and the way their answers are counted
    /// ([`NonceReaders`]): by the policy for swap evidence that the coin answers with since its activation, over
    /// the node list of the coin. A token answers with the policy and the node list of its platform coin, which it
    /// was made from. The nodes that are on hold or left out are among them: a round asks them by what is known of
    /// them then ([`super::eth_nonce_round::nonce_round`]). Every site that reads a nonce to sign with takes its nodes
    /// from here.
    pub(crate) fn nonce_readers(&self) -> NonceReaders {
        NonceReaders::of(&self.swap_evidence_policy(), &self.web3_instances)
    }

    /// Records the nonce and the hash of the raw transaction `raw`, which a node has just accepted through the raw
    /// submission of this coin, as those of an accepted broadcast of its sender on the chain of this coin (CRD
    /// ch.35, status note of 2026-12-14 after T35.41, items 2 and 5; R35.1.12A item 1).
    ///
    /// The record is written when the sender is the coin's own address, or an address whose nonce this node has
    /// read since it started: an address that has a lock of [`NonceLocks`] on this chain, as the sender of a
    /// `withdraw` from another address of the wallet has. Nothing is recorded for any other sender, when the coin
    /// does not guard a stale nonce, or when the bytes are not read as a signed transaction. The records thereby
    /// stay bounded by the addresses the node itself uses.
    pub(crate) fn record_accepted_raw_tx(&self, raw: &[u8]) {
        if !self.guards_stale_nonce() {
            return;
        }
        let Ok(tx) = signed_eth_tx_from_bytes(raw) else {
            return;
        };
        let Some(coins_ctx) = MmArc::from_weak(&self.ctx).and_then(|ctx| CoinsContext::from_ctx(&ctx).ok()) else {
            return;
        };
        let (chain, sender) = (self.nonce_chain(), tx.sender());
        if sender == self.my_address || coins_ctx.evm_nonce_locks.has(&chain, sender) {
            coins_ctx
                .evm_accepted_nonces
                .record(&chain, sender, tx.nonce, tx.tx_hash());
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
    /// Whether the lock of `chain` and `addr` exists: whether a site has asked for it since the node started, held
    /// or not. The look makes no lock.
    pub(crate) fn has(&self, chain: &NonceChain, addr: Address) -> bool {
        self.locks.lock().contains_key(&(chain.clone(), addr))
    }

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
