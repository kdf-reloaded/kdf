//! One round of pending-nonce requests: which nodes of its list it asks, when, and when it ends (CRD ch.35 R35.1.12
//! steps 1 and 3; status note of 2026-12-16 after T35.47, items (f) and (g)).
//!
//! What the answers give is not decided here: [`super::eth_stale_nonce::agreed_pending_nonce`] decides it for a
//! transaction the coin signs, [`super::pending_nonce_from_nodes`] takes the highest one, and
//! [`super::eth_second_broadcast::decide_second_broadcast`] decides it for a transaction that is broadcast again.

use super::alloy_compat::assert_send_future;
use super::alloy_compat::node_set::NonceKind;
use super::alloy_compat::provider::alloy_transport_of;
use super::alloy_compat::transport::NODE_CUTOFF_S;
use super::eth_impl::NodeNonce;
use super::eth_stale_nonce::{is_settled, Counting, RoundAnswer};
use super::eth_types::Web3Instance;
use super::wire_types::BlockNumber;
use crate::node_health::NodeState;
use crate::swap_evidence::node_host;
use alloy::providers::Provider;
use common::executor::Timer;
use common::now_float;
use ethereum_types::{Address, U256};
use futures::future::{select, Either};
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

/// How long a round that holds an answer waits for a node that is not active, in seconds. It has the ratio to the
/// silence of the node set that it has to [`NODE_CUTOFF_S`].
const NOT_ACTIVE_WAIT_S: f64 = 2.;

/// How often the record of the nodes is looked at while a round waits, in seconds, in the same ratio: a node can go on
/// hold by an exchange that is not one of the round.
const LOOK_EVERY_S: f64 = 0.1;

/// After how long the round of a second broadcast ends at the latest, in seconds, in the same ratio. It is below the
/// limit of the look it is made for ([`super::eth_second_broadcast::SecondBroadcastLimits::read_s`]), at which the
/// answers of the round would be lost.
const SECOND_BROADCAST_ROUND_S: f64 = 25.;

/// What a round is made for.
#[derive(Clone, Copy)]
pub(crate) enum NonceRound<'a> {
    /// Step 1 of a nonce read whose stale rounds have not reached their bound. `recorded` is the nonce of the last
    /// accepted broadcast, if any.
    StepOne { counting: Counting, recorded: Option<U256> },
    /// The round that decides at the bound of a stale round (item 3 of R35.1.12A).
    AtTheBound,
    /// The look at the nonce before a second broadcast (status note of 2026-12-16 after R35.1.12).
    SecondBroadcast,
    /// A poll of step 3 after a transaction that was sent to the nodes `sent_to`.
    Poll { sent_to: &'a [Web3Instance] },
}

/// What a round gave.
pub(crate) struct RoundEnd {
    /// The answers, in the order of the list.
    pub(crate) answers: Vec<NodeNonce>,
    /// The place and the failure of every node that was asked and failed, in the order of the list. A node that was
    /// not asked, or was not waited for, is in neither.
    pub(crate) failed: Vec<(usize, String)>,
}

/// Whether the answers and the nodes of `hosts` are enough for a read: one trusted entry, or two distinct hosts. An
/// entry without a host is `None`.
fn are_enough<'a>(counting: Counting, hosts: impl Iterator<Item = Option<&'a str>>) -> bool {
    match counting {
        Counting::TrustedEntries => hosts.count() > 0,
        Counting::Hosts => hosts.flatten().collect::<HashSet<_>>().len() > 1,
    }
}

/// Since when a node has been none of the active ones; `None` while it is active. A node that is left out without a
/// hold has no beginning of its own.
fn not_active_since(node: &Web3Instance) -> Option<f64> {
    let health = node.place.health()?;
    let is_active = health.left_out.is_none() && health.state == NodeState::Active;
    (!is_active).then_some(health.hold_began.unwrap_or(0.))
}

fn is_active(node: &Web3Instance) -> bool { not_active_since(node).is_none() }

fn is_left_out(node: &Web3Instance) -> bool { node.place.health().map_or(false, |health| health.left_out.is_some()) }

/// A node of the list, as the round sees it.
enum Standing {
    NotAsked,
    /// Asked at this moment; its check, where that comes first, is a part of it.
    Asked(f64),
    Answered(U256),
    Failed(String),
}

/// The request to one node, with its check where that comes first, ending with the place of the node.
type Asking<'a> = Pin<Box<dyn Future<Output = (usize, Result<U256, String>)> + Send + 'a>>;

/// A round that runs.
struct Round<'a> {
    kind: NonceRound<'a>,
    addr: Address,
    nodes: &'a [Web3Instance],
    hosts: Vec<Option<String>>,
    standings: Vec<Standing>,
    /// When the nonce request itself went out to each node, after its check and the question for its kind.
    requested_at: &'a [OnceLock<f64>],
    running: FuturesUnordered<Asking<'a>>,
    began: f64,
    first_answer_at: Option<f64>,
    /// The time of a wait of this module on the clock of the node set: a test shortens its silence.
    scale: f64,
}

impl<'a> Round<'a> {
    fn waited_for(&self) -> impl Iterator<Item = (usize, f64)> + '_ {
        let asked = |(place, standing): (usize, &Standing)| match standing {
            Standing::Asked(at) => Some((place, *at)),
            _ => None,
        };
        self.standings.iter().enumerate().filter_map(asked)
    }

    fn answered(&self) -> impl Iterator<Item = (usize, U256)> + '_ {
        let answer = |(place, standing): (usize, &Standing)| match standing {
            Standing::Answered(nonce) => Some((place, *nonce)),
            _ => None,
        };
        self.standings.iter().enumerate().filter_map(answer)
    }

    /// Since when the node `place` has been none of the active ones for this round: as the record says now, or, when
    /// that is earlier, since its nonce request had been silent for the time of a `timeout`. An answer to another
    /// request can end the hold of such a node, but it is not the one the round waits for.
    fn not_active_since(&self, place: usize) -> Option<f64> {
        let requested_at = self.requested_at[place].get();
        let silent_since = requested_at.map(|at| at + NODE_CUTOFF_S * self.scale);
        let silent_since = silent_since.filter(|since| *since <= now_float());
        let by_record = not_active_since(&self.nodes[place]);
        by_record.into_iter().chain(silent_since).reduce(f64::min)
    }

    /// Whether the round asks `node` before it looks at an answer.
    fn asks_first(&self, node: &Web3Instance) -> bool {
        match self.kind {
            NonceRound::StepOne { .. } => is_active(node),
            NonceRound::AtTheBound | NonceRound::SecondBroadcast => true,
            NonceRound::Poll { sent_to } => {
                is_active(node) || sent_to.iter().any(|sent| sent.place.index() == node.place.index())
            },
        }
    }

    /// Asks those of the nodes `places` that may be asked now.
    fn ask(&mut self, places: &[usize]) {
        let (nodes, addr) = (self.nodes, self.addr);
        let all_left_out = nodes.iter().all(is_left_out);
        let at_the_bound = matches!(self.kind, NonceRound::AtTheBound);
        for &place in places {
            let (node, requested_at) = (&nodes[place], &self.requested_at[place]);
            let admission = if !at_the_bound {
                node.admission(all_left_out)
            } else if all_left_out || !is_left_out(node) {
                node.without_check_first().admission(all_left_out)
            } else {
                None
            };
            let Some(admission) = admission else {
                continue;
            };
            self.standings[place] = Standing::Asked(now_float());
            self.running.push(Box::pin(assert_send_future(async move {
                let answer = match admission.passed().await {
                    Ok(()) => pending_nonce_of(node, addr, at_the_bound, requested_at).await,
                    Err(failure) => Err(failure.text),
                };
                (place, answer)
            })));
        }
    }

    /// Whether the nodes that the round did not ask first are needed as well.
    fn needs_the_rest(&self) -> bool {
        match self.kind {
            NonceRound::StepOne { counting, recorded } => {
                let waited_for = self.waited_for().map(|(place, _)| place);
                let may_answer: Vec<usize> = waited_for
                    .filter(|place| self.not_active_since(*place).is_none())
                    .collect();
                let answered = self.answered().map(|(place, _)| place);
                let voices = answered.chain(may_answer.iter().copied());
                if !are_enough(counting, voices.map(|place| self.hosts[place].as_deref())) {
                    return true;
                }
                let answers: Vec<RoundAnswer> = self
                    .answered()
                    .map(|(place, nonce)| RoundAnswer {
                        host: self.hosts[place].clone(),
                        nonce,
                    })
                    .collect();
                may_answer.is_empty() && !is_settled(&answers, counting, recorded)
            },
            NonceRound::AtTheBound | NonceRound::SecondBroadcast => false,
            // One answer is enough for a poll. A node that has been silent for the time of a `timeout` did not answer.
            NonceRound::Poll { .. } => {
                let silent_since = now_float() - NODE_CUTOFF_S * self.scale;
                self.first_answer_at.is_none() && self.waited_for().all(|(_, asked_at)| asked_at <= silent_since)
            },
        }
    }

    /// Whether the round ends without the nodes it still waits for: it holds an answer, and each of them has been none
    /// of the active ones for long enough ([`Self::not_active_since`]).
    fn ends_without_the_waited_for(&self) -> bool {
        let Some(first_answer_at) = self.first_answer_at else {
            return false;
        };
        let had_its_time = |(place, asked_at): (usize, f64)| {
            self.not_active_since(place).map_or(false, |since| {
                let from = first_answer_at.max(asked_at).max(since);
                now_float() - from >= NOT_ACTIVE_WAIT_S * self.scale
            })
        };
        !matches!(self.kind, NonceRound::AtTheBound) && self.waited_for().all(had_its_time)
    }

    /// Whether the time of the round has passed, for a kind of round that has one.
    fn is_over(&self) -> bool {
        matches!(self.kind, NonceRound::SecondBroadcast)
            && now_float() - self.began >= SECOND_BROADCAST_ROUND_S * self.scale
    }
}

/// Makes one round of pending-nonce requests for `addr` over `nodes`, the nodes of one list.
///
/// - [`NonceRound::StepOne`]: the active nodes are asked first. The other ones, which are the nodes on hold, those
///   whose hold has ended and those that are left out and whose check is due or runs, are asked in the same round: at
///   once when the active ones are not enough, and otherwise when no active one is waited for any more and the answers
///   are too few or do not settle the nonce ([`is_settled`]).
/// - [`NonceRound::Poll`]: the active nodes and those the transaction was sent to are asked first, and the other ones
///   when none of these answers.
/// - [`NonceRound::AtTheBound`]: every node that is not left out is asked at once, without a check first and without
///   the question for a kind that is not known.
/// - [`NonceRound::SecondBroadcast`]: every node that is not left out, and every left-out one whose check is due or
///   runs, is asked at once.
///
/// A node whose hold has ended and a left-out one get their check first and are asked when it has passed. When every
/// node is left out, all of them get their check, also while they are on hold.
///
/// The round ends when every node it asked has ended. But for the one at the bound it ends earlier when it holds an
/// answer and every node it still waits for has been none of the active ones for [`NOT_ACTIVE_WAIT_S`], counted from
/// the latest of the first answer, the asking of that node and the beginning of its hold. A node that has not answered
/// its nonce request for the time of a `timeout` is none of the active ones from then on, also when an answer to
/// another request has ended its hold. The round of a second broadcast also ends [`SECOND_BROADCAST_ROUND_S`] after its
/// start, with or without an answer.
pub(crate) async fn nonce_round(addr: Address, nodes: &[Web3Instance], kind: NonceRound<'_>) -> RoundEnd {
    let silence_s = nodes.first().map_or(NODE_CUTOFF_S, |node| node.place.set().silence_s());
    let requested_at: Vec<OnceLock<f64>> = nodes.iter().map(|_| OnceLock::new()).collect();
    let mut round = Round {
        kind,
        addr,
        nodes,
        hosts: nodes.iter().map(|node| node_host(&node.url)).collect(),
        standings: nodes.iter().map(|_| Standing::NotAsked).collect(),
        requested_at: &requested_at,
        running: FuturesUnordered::new(),
        began: now_float(),
        first_answer_at: None,
        scale: silence_s / NODE_CUTOFF_S,
    };
    let first: Vec<usize> = (0..nodes.len())
        .filter(|place| round.asks_first(&nodes[*place]))
        .collect();
    // The checks that are due are started and waited for only where the round comes to the node (item (d)). At the
    // bound a node whose hold has ended comes back by its answer.
    for transport in nodes.iter().filter_map(|node| alloy_transport_of(&node.web3)) {
        match kind {
            NonceRound::AtTheBound => transport.start_due_checks_of_left_out(),
            NonceRound::StepOne { .. } | NonceRound::SecondBroadcast | NonceRound::Poll { .. } => {
                transport.start_due_checks()
            },
        }
    }

    round.ask(&first);
    loop {
        if round.needs_the_rest() {
            let not_asked = |place: &usize| matches!(round.standings[*place], Standing::NotAsked);
            let rest: Vec<usize> = (0..nodes.len()).filter(not_asked).collect();
            round.ask(&rest);
        }
        if round.ends_without_the_waited_for() || round.is_over() {
            break;
        }
        let look = Timer::sleep(LOOK_EVERY_S * round.scale);
        let ended = match select(round.running.next(), look).await {
            Either::Left((ended, _)) => ended,
            Either::Right(_) => continue,
        };
        let Some((place, answer)) = ended else {
            break;
        };
        round.standings[place] = match answer {
            Ok(nonce) => {
                round.first_answer_at.get_or_insert_with(now_float);
                Standing::Answered(nonce)
            },
            Err(text) => Standing::Failed(text),
        };
    }

    let mut end = RoundEnd {
        answers: Vec::new(),
        failed: Vec::new(),
    };
    for (place, standing) in round.standings.into_iter().enumerate() {
        match standing {
            Standing::Answered(nonce) => end.answers.push(NodeNonce {
                node: nodes[place].clone(),
                place,
                nonce,
            }),
            Standing::Failed(text) => end.failed.push((place, text)),
            Standing::NotAsked | Standing::Asked(_) => (),
        }
    }
    end
}

/// The pending nonce of `addr` as `node` reports it: `parity_nextNonce` from a node of the first kind, and
/// `eth_getTransactionCount` for the pending state from any other. A node whose kind is not known is asked for it, but
/// not `at_the_bound` (item (c)), where the request makes no check first as well. `requested_at` gets the moment at
/// which the nonce request itself goes out.
async fn pending_nonce_of(
    node: &Web3Instance,
    addr: Address,
    at_the_bound: bool,
    requested_at: &OnceLock<f64>,
) -> Result<U256, String> {
    let (kind, web3) = if at_the_bound {
        (node.place.nonce_kind(), node.without_check_first().web3)
    } else {
        let kind = node.nonce_kind().await.map_err(|failure| failure.text)?;
        (kind, node.web3.clone())
    };
    let client = web3.client();
    requested_at.get_or_init(now_float);
    let answer = match kind {
        NonceKind::ParityNextNonce => client.request("parity_nextNonce", (addr,)).await,
        NonceKind::TransactionCount | NonceKind::Unknown => {
            let pending = (addr, BlockNumber::Pending);
            client.request("eth_getTransactionCount", pending).await
        },
    };
    answer.map_err(|e| e.to_string())
}
