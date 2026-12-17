//! The nonce guard of a second broadcast.
//!
//! # Purpose
//!
//! A signed transaction whose send ended with an error, a recorded claim or refund, and a taker fee that was saved
//! before its broadcast can be broadcast once more. By then another transaction of the address may have the nonce of
//! that transaction. Broadcast to a node that does not show the other one, the first transaction would then compete
//! with it, and one of the two would never be mined. Before such a broadcast the coin looks at the nonce, under the
//! lock that orders the sends of the address, and broadcasts only what the look allows.
//!
//! # Public exports
//!
//! - [`decide_second_broadcast`]: whether the nonce is free, from the answers of one nonce read and from the record
//!   of the last accepted broadcast, without a node and without a clock; its answer is [`NonceOfKept`].
//! - [`voices_in_total`]: how many voices the nodes of the read have.
//! - `EthCoin::lock_for_second_broadcast` and `EthCoin::guard_second_broadcast`: the wait for the lock and the look,
//!   whose answer is [`GuardAnswer`].
//! - [`SecondBroadcasts`]: what a coin instance holds for the guard: its limits ([`SecondBroadcastLimits`]) and the
//!   hashes it wrote the warn line [`undecided_nonce_text`] for.
//!
//! # Invariants
//!
//! - The guard signs nothing, broadcasts nothing and records no nonce; its caller does the broadcast and the record
//!   while it still holds the lock.
//! - A fee or a payment is broadcast only when the nonce is known to be free. A claim or a refund is also broadcast
//!   when the nodes do not agree, since the swap contract lets one claim or refund of a payment succeed: it then goes
//!   to the nodes that do not report a later nonce.
//! - A node that is left out gets neither the nonce request nor the transaction before it has passed a check, and it is
//!   counted in the voices in total (CRD ch.35, status note of 2026-12-16 after T35.47, item (g)).
//! - No text of the guard carries a node, a host or a text of a node.

use super::eth_look_after_send::keep_hash;
use super::eth_stale_nonce::{Counting, NonceReaders, RoundAnswer};
use super::*;
use crate::swap_evidence::node_host;
use crate::KeptTransactionKind;
use std::collections::{HashSet, VecDeque};

/// The number of voices that together say that a nonce is used, or that it is free.
const AGREEING_VOICES: usize = 2;

/// How long a second broadcast waits for the nonce lock, in seconds.
const LOCK_LIMIT_S: f64 = 30.;

/// How long the nonce read of a second broadcast may take, in seconds. A longer read counts as no answer. The round of
/// the read ([`NonceRound::SecondBroadcast`]) ends before it, with the answers it has.
const READ_LIMIT_S: f64 = 30.;

/// The longest pause between two looks at whether the node is stopping, while the lock is waited for.
const LOCK_TICK_S: f64 = 0.5;

/// The limits of the guard, given so a test can shorten them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SecondBroadcastLimits {
    /// See [`LOCK_LIMIT_S`].
    pub(crate) lock_s: f64,
    /// See [`READ_LIMIT_S`].
    pub(crate) read_s: f64,
}

impl Default for SecondBroadcastLimits {
    fn default() -> Self {
        SecondBroadcastLimits {
            lock_s: LOCK_LIMIT_S,
            read_s: READ_LIMIT_S,
        }
    }
}

/// What a coin instance holds for the guard, in memory only. A token has its own.
#[derive(Debug, Default)]
pub(crate) struct SecondBroadcasts {
    pub(crate) limits: SecondBroadcastLimits,
    /// The hashes the line [`undecided_nonce_text`] was written for, the oldest first.
    undecided: Mutex<VecDeque<H256>>,
}

/// What the record of the last accepted broadcast of the address says when it holds the nonce of the transaction, or
/// a later one, under another hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordOfAnother {
    /// The record holds exactly the nonce of the transaction, and a node returns the recorded transaction.
    SameNonceReturned,
    /// The record holds a later nonce, or no node returns the recorded transaction.
    Other,
}

/// What the look at the nonce of a kept transaction shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NonceOfKept {
    /// The transaction may go to every node of the coin that is not left out.
    Free,
    /// Another transaction of the address has the nonce.
    Taken,
    /// The answers do not decide.
    Undecided,
}

/// The number of voices the nodes of the read have together: the distinct hosts of the configured nodes, or, in a
/// read over trusted entries, the entries. The nodes that did not answer count too, also those that are left out.
pub(crate) fn voices_in_total(readers: &NonceReaders) -> usize {
    match readers.counting {
        Counting::Hosts => {
            let hosts: HashSet<String> = readers.nodes.iter().filter_map(|node| node_host(&node.url)).collect();
            hosts.len()
        },
        Counting::TrustedEntries => readers.nodes.len(),
    }
}

/// The number of voices of `answers` that reported a nonce `keep` holds for. A voice is a distinct host, or each
/// answer in a read over trusted entries ([`Counting`]).
fn voices_for(answers: &[RoundAnswer], counting: Counting, keep: impl Fn(U256) -> bool) -> usize {
    let kept = answers.iter().filter(|answer| keep(answer.nonce));
    match counting {
        Counting::Hosts => {
            let hosts: HashSet<&str> = kept.filter_map(|answer| answer.host.as_deref()).collect();
            hosts.len()
        },
        Counting::TrustedEntries => kept.count(),
    }
}

/// Whether `nonce`, the nonce of a kept transaction of `kind`, is free, from the `answers` of one nonce read, without
/// a node and without a clock. `in_total` is the number of voices the nodes of the read have together
/// ([`voices_in_total`]).
///
/// With a record of another transaction that holds `nonce` or a later one (`record`):
///
/// - a node returns that transaction and it has exactly `nonce`: taken, whatever the count says;
/// - two voices are at or below `nonce`, or one when the nodes have one voice in total: free;
/// - everything else: taken for a claim or a refund, and undecided for a fee or a payment.
///
/// Without such a record:
///
/// - taken, when two voices report a nonce above `nonce`, or the nodes have one voice in total and it reports one, or,
///   in a read over trusted entries, at least one entry is above it and none is at or below it;
/// - free, when no answer is above `nonce` and at least one answered; a fee or a payment needs two voices when the
///   nodes have two or more;
/// - undecided otherwise, also when there is no answer.
pub(crate) fn decide_second_broadcast(
    answers: &[RoundAnswer],
    counting: Counting,
    in_total: usize,
    nonce: U256,
    kind: KeptTransactionKind,
    record: Option<RecordOfAnother>,
) -> NonceOfKept {
    let claim_or_refund = kind == KeptTransactionKind::ClaimOrRefund;
    let not_above = voices_for(answers, counting, |answer| answer <= nonce);
    let above = voices_for(answers, counting, |answer| answer > nonce);
    let enough = |voices: usize| voices >= AGREEING_VOICES || (in_total == 1 && voices == 1);

    match record {
        Some(RecordOfAnother::SameNonceReturned) => return NonceOfKept::Taken,
        Some(RecordOfAnother::Other) => {
            return match (enough(not_above), claim_or_refund) {
                (true, _) => NonceOfKept::Free,
                (false, true) => NonceOfKept::Taken,
                (false, false) => NonceOfKept::Undecided,
            }
        },
        None => (),
    }

    let every_trusted_entry_above = counting == Counting::TrustedEntries && above > 0 && not_above == 0;
    if enough(above) || every_trusted_entry_above {
        return NonceOfKept::Taken;
    }
    let no_answer_above = answers.iter().all(|answer| answer.nonce <= nonce);
    let answered = if claim_or_refund || in_total < AGREEING_VOICES {
        !answers.is_empty()
    } else {
        not_above >= AGREEING_VOICES
    };
    if no_answer_above && answered {
        NonceOfKept::Free
    } else {
        NonceOfKept::Undecided
    }
}

/// The warn line of a claim or a refund that is broadcast again although the nodes do not agree whether its nonce is
/// free. It carries no node and no text of a node.
pub(crate) fn undecided_nonce_text(ticker: &str, hash: H256, nonce: U256) -> String {
    format!(
        "[{ticker}] the nodes do not agree whether nonce {nonce} of transaction {hash:#x} is free; the transaction is \
         broadcast again to the nodes that report no later nonce"
    )
}

/// What the guard of a second broadcast answers.
pub(crate) enum GuardAnswer {
    /// The transaction may be broadcast to these nodes; never empty. They hold a left-out node only when all of them
    /// are left out: the broadcast then makes their checks first.
    Broadcast(Vec<Web3Instance>),
    /// Another transaction of the address has its nonce: nothing may be broadcast.
    NonceTaken,
    /// Whether the nonce is free is not known: nothing may be broadcast.
    NotMade,
}

impl EthCoin {
    /// The lock that orders the sends of the coin's own address, for a second broadcast. `None` when it was not free
    /// within the limit of [`SecondBroadcasts`], and when the node is stopping.
    pub(crate) async fn lock_for_second_broadcast(
        &self,
        ctx: &MmArc,
        coins_ctx: &CoinsContext,
    ) -> Option<NonceLockGuard> {
        let limit_s = self.kept_send_looks.second_broadcasts.limits.lock_s;
        let tick = |start: f64, now: f64| {
            let left_s = limit_s - (now - start);
            if ctx.is_stopping() || left_s <= 0. {
                return Err(());
            }
            Ok(left_s.min(LOCK_TICK_S))
        };
        let (chain, addr) = (self.nonce_chain(), self.my_address);
        coins_ctx.evm_nonce_locks.lock(&chain, addr, tick).await.ok()
    }

    /// Looks whether the nonce of `kept`, a signed transaction of `kind` of the coin's own address, is free, and
    /// answers where it may be broadcast. The caller holds the lock of [`EthCoin::lock_for_second_broadcast`] until
    /// it has recorded the nonce of the broadcast.
    ///
    /// 1. The pending nonce is read in one round ([`NonceRound::SecondBroadcast`]) from the nodes of
    ///    [`EthCoin::nonce_readers`]. A read that fails, or reaches its limit, is a read without an answer.
    /// 2. When the last accepted broadcast of the address has the nonce of `kept` or a later one under another hash,
    ///    the answers and that record decide. This comes before the next step on purpose: one node can hold `kept`
    ///    while others hold the other transaction.
    /// 3. Otherwise a node that returns `kept` ends the look: it is broadcast to every node of the coin.
    /// 4. Otherwise the answers decide.
    ///
    /// The decisions of items 2 and 4 are [`decide_second_broadcast`]. An undecided claim or refund goes to every node
    /// of the coin except those that reported a nonce above the one of `kept`, with one warn line per transaction; an
    /// undecided fee or payment is not broadcast.
    ///
    /// "Every node" are those that are not left out when the guard answers, on hold or not ([`nodes_to_ask`]). Only
    /// when every node that may get the transaction is left out does it go to these, after their checks.
    pub(crate) async fn guard_second_broadcast(
        &self,
        coins_ctx: &CoinsContext,
        kept: &SignedEthTx,
        kind: KeptTransactionKind,
    ) -> GuardAnswer {
        let (hash, nonce) = (kept.tx_hash(), kept.nonce);
        let second_broadcasts = &self.kept_send_looks.second_broadcasts;
        let readers = self.nonce_readers();
        let read = Box::pin(pending_nonce_answers(
            self.my_address,
            &readers.nodes,
            NonceRound::SecondBroadcast,
            NONCE_ROUND_INTERVAL_S,
        ));
        let read = match select(read, Timer::sleep(second_broadcasts.limits.read_s)).await {
            Either::Left((answers, _)) => answers.unwrap_or_default(),
            Either::Right(_) => Vec::new(),
        };
        let answers: Vec<RoundAnswer> = read
            .iter()
            .map(|answer| RoundAnswer {
                host: node_host(&answer.node.url),
                nonce: answer.nonce,
            })
            .collect();

        let recorded = if self.guards_stale_nonce() {
            coins_ctx
                .evm_accepted_nonces
                .recorded_tx(&self.nonce_chain(), self.my_address)
        } else {
            None
        };
        let record = match recorded.filter(|recorded| recorded.nonce >= nonce && recorded.hash != hash) {
            Some(other) if other.nonce == nonce && self.any_node_returns(other.hash).await => {
                Some(RecordOfAnother::SameNonceReturned)
            },
            Some(_) => Some(RecordOfAnother::Other),
            None => None,
        };
        if record.is_none() && self.any_node_returns(hash).await {
            return GuardAnswer::Broadcast(nodes_to_ask(&self.web3_instances));
        }
        let in_total = voices_in_total(&readers);
        let decision = decide_second_broadcast(&answers, readers.counting, in_total, nonce, kind, record);
        match (decision, kind) {
            (NonceOfKept::Free, _) => GuardAnswer::Broadcast(nodes_to_ask(&self.web3_instances)),
            (NonceOfKept::Taken, _) => GuardAnswer::NonceTaken,
            (NonceOfKept::Undecided, KeptTransactionKind::Fee | KeptTransactionKind::Payment) => GuardAnswer::NotMade,
            (NonceOfKept::Undecided, KeptTransactionKind::ClaimOrRefund) => {
                let above: HashSet<&str> = read
                    .iter()
                    .filter(|answer| answer.nonce > nonce)
                    .map(|answer| answer.node.url.as_str())
                    .collect();
                // The left-out nodes are taken out after the ones above: they remain when no other node does.
                let not_above: Vec<Web3Instance> = self
                    .web3_instances
                    .iter()
                    .filter(|node| !above.contains(node.url.as_str()))
                    .cloned()
                    .collect();
                if not_above.is_empty() {
                    return GuardAnswer::NotMade;
                }
                if keep_hash(&second_broadcasts.undecided, hash) {
                    common::log::warn!("{}", undecided_nonce_text(self.ticker(), hash, nonce));
                }
                GuardAnswer::Broadcast(nodes_to_ask(&not_above))
            },
        }
    }
}
