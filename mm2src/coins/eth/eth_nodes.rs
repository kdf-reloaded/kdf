//! The nodes of an EVM coin that are asked one by one, outside the failover path: what the direct paths need of the
//! shared node set (CRD ch.35, status note of 2026-12-16 after T35.47, items (a), (c) and (d)), and the wait for the
//! first usable one when the coin is enabled (item (i)).

use super::alloy_compat::node_set::{CheckFailure, CheckOutcome, NonceKind};
use super::alloy_compat::provider::{alloy_transport_of, provider_with_cutoff, provider_without_check_first};
use super::alloy_compat::transport::Admission;
use super::eth_types::Web3Instance;
use crate::node_health::LeftOutCause;
use crate::swap_evidence::distinct_hosts;
use common::executor::Timer;
use common::now_float;
use common::request_caller::{with_caller, RequestCaller};
use futures::future::{pending, select, Either};
use futures::stream::{FuturesUnordered, StreamExt};
use std::future::Future;

/// The bounds of the wait for the first usable node of a coin that is being enabled (CRD ch.64 R64.8 item 2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnableWait {
    /// The most rounds that are made.
    pub rounds: u32,
    /// The longest time a round lasts, in seconds. A check that still runs then goes on.
    pub round_s: f64,
    /// The time between the end of a round and the next one, in seconds.
    pub pause_s: f64,
}

impl Default for EnableWait {
    fn default() -> Self {
        EnableWait {
            rounds: 3,
            round_s: 5.,
            pause_s: 2.,
        }
    }
}

/// The checks that the wait for the first usable node listens to.
struct CheckRounds<'a, F, N> {
    running: FuturesUnordered<F>,
    nodes: Vec<CheckedNode>,
    first_failure: &'a mut N,
}

#[derive(Clone, Default)]
struct CheckedNode {
    /// The check of the node is one of those that run.
    is_running: bool,
    /// The failure of its last check; `None` while its first one runs.
    last: Option<CheckFailure>,
}

impl<F, N> CheckRounds<'_, F, N>
where
    F: Future<Output = (usize, CheckOutcome)>,
    N: FnMut(usize, &CheckFailure),
{
    /// Listens until `end`, and no longer than a check runs when `while_checks_run`. `true` as soon as a check has
    /// passed.
    async fn passed_before(&mut self, end: impl Future<Output = ()>, while_checks_run: bool) -> bool {
        let mut end = Box::pin(end);
        loop {
            let ended = match select(self.running.next(), &mut end).await {
                Either::Left((ended, _)) => ended,
                Either::Right(_) => return false,
            };
            match ended {
                Some((_, Ok(()))) => return true,
                Some((index, Err(failure))) => {
                    let node = &mut self.nodes[index];
                    node.is_running = false;
                    if node.last.is_none() {
                        (self.first_failure)(index, &failure);
                    }
                    node.last = Some(failure);
                },
                None => {
                    if !while_checks_run {
                        end.await;
                    }
                    return false;
                },
            }
        }
    }
}

/// Waits until one of `nodes` has passed its check, over the rounds of `wait` (CRD ch.64 R64.8; ch.35, status note of
/// 2026-12-16 after T35.47, item (i)). A round asks every node, on hold or not, but for one whose check of an earlier
/// round still runs: that one goes on and is listened to. The failures of the whole wait are one place in the row of a
/// node. The checks are tasks of their own: when this returns or is dropped, the ones that run go on to their bound and
/// no further one is made.
///
/// `first_failure` is called with the index of a node and the failure of its first check that fails.
///
/// # Errors
///
/// No check passed and none runs any more: the last failure of every node, in the order of `nodes`.
pub(super) async fn first_usable_node(
    nodes: &[Web3Instance],
    wait: EnableWait,
    mut first_failure: impl FnMut(usize, &CheckFailure),
) -> Result<(), Vec<CheckFailure>> {
    let began = now_float();
    let mut checks = CheckRounds {
        running: FuturesUnordered::new(),
        nodes: vec![CheckedNode::default(); nodes.len()],
        first_failure: &mut first_failure,
    };
    for round in 1..=wait.rounds {
        for (index, node) in nodes.iter().enumerate() {
            if !std::mem::replace(&mut checks.nodes[index].is_running, true) {
                checks.running.push(async move { (index, node.check(began).await) });
            }
        }
        let passed = if round < wait.rounds {
            checks.passed_before(Timer::sleep(wait.round_s), true).await
                || checks.passed_before(Timer::sleep(wait.pause_s), false).await
        } else {
            // Each check ends at its own bound.
            checks.passed_before(pending(), true).await
        };
        if passed {
            return Ok(());
        }
    }
    Err(checks.nodes.into_iter().filter_map(|node| node.last).collect())
}

impl Web3Instance {
    /// Makes the check of the node, or waits for the one that runs, whatever is known of the node (item (c)). It takes
    /// 10 s at the longest and goes on when the caller stops waiting. `began` is the moment its failure counts from.
    pub(crate) async fn check(&self, began: f64) -> CheckOutcome {
        match alloy_transport_of(&self.web3) {
            Some(transport) => transport.check(began).await,
            None => Ok(()),
        }
    }

    /// Whether the node gave a result within the last `window` seconds (R64.6 item 4). Never for a left-out node.
    pub(crate) fn heard_within(&self, window: f64) -> bool {
        let book = self.place.set().book();
        book.heard_within(self.place.index(), now_float(), window)
    }

    /// One readiness probe of this node (maintainer decision of 2026-11-25/26 under CRD ch.51 R100): an
    /// `eth_blockNumber` whose exchange is bounded by `bound` seconds itself, not by the lower-layer bound of the
    /// node's direct provider, so a node that accepts and never answers keeps nothing running past the probe's
    /// bound. `true` when the node answered.
    ///
    /// A left-out node gets its check in place of the probe, with the same bound (CRD ch.35, status note of 2026-12-16
    /// after T35.47, item (j)). When a check of it runs already, the probe waits for that one, up to its own bound.
    pub(crate) async fn readiness_probe(&self, bound: f64) -> bool {
        use alloy::providers::Provider;

        let is_left_out = self.place.health().map_or(false, |health| health.left_out.is_some());
        match alloy_transport_of(&self.web3) {
            Some(transport) if is_left_out => {
                let transport = transport.with_cutoff(bound);
                let check = Box::pin(transport.check(now_float()));
                let ended = select(check, Timer::sleep(bound)).await;
                matches!(ended, Either::Left((Ok(()), _)))
            },
            _ => {
                // A provider not backed by the project's transport (none is built in production) has its own bound, and
                // the check's bound around the probe.
                let provider = provider_with_cutoff(&self.web3, bound).unwrap_or_else(|| self.web3.clone());
                // The probe counts under `readiness` (CRD ch.35, status note of 2026-12-26 after T35.67, item 2).
                with_caller(RequestCaller::Readiness, provider.get_block_number())
                    .await
                    .is_ok()
            },
        }
    }

    /// This node for a request that an ended hold does not delay: its check is not made first, and the answer ends the
    /// hold (item (g)). A left-out node gets nothing before it has passed its check, here as well.
    pub(crate) fn without_check_first(&self) -> Web3Instance {
        Web3Instance {
            web3: provider_without_check_first(&self.web3).unwrap_or_else(|| self.web3.clone()),
            ..self.clone()
        }
    }

    /// Whether a nonce round may ask the node now ([`super::alloy_compat::transport::AlloyTransport::admission`]).
    pub(super) fn admission(&self, all_left_out: bool) -> Option<Admission> {
        match alloy_transport_of(&self.web3) {
            Some(transport) => transport.admission(all_left_out),
            None => Some(Admission::at_once()),
        }
    }

    /// The nonce kind of the node. When it is unknown, the first caller after a check asks the node for it once more,
    /// for at most 10 s. It can stay unknown: such a node is read as one of the kind [`NonceKind::TransactionCount`].
    ///
    /// # Errors
    ///
    /// The node is left out and did not pass the check that this made first.
    pub(crate) async fn nonce_kind(&self) -> Result<NonceKind, CheckFailure> {
        match alloy_transport_of(&self.web3) {
            Some(transport) => transport.nonce_kind().await,
            None => Ok(self.place.nonce_kind()),
        }
    }
}

/// The nodes of `nodes` that a direct path asks now: those that are not left out, in the order of their record (R64.1
/// item 1), which puts the nodes on hold last. When every node is left out it is the list as it is, so that the request
/// to each makes its check first. The checks of left-out nodes that are due are started and not waited for. `nodes` are
/// nodes of one coin, which share their set.
pub(crate) fn nodes_to_ask(nodes: &[Web3Instance]) -> Vec<Web3Instance> {
    let Some(first) = nodes.first() else {
        return Vec::new();
    };
    let in_record: Vec<usize> = nodes.iter().map(|node| node.place.index()).collect();
    let ordered = first.place.set().book().order(&in_record, now_float());
    // After the list is made, so that it does not depend on how fast a check ends.
    for transport in nodes.iter().filter_map(|node| alloy_transport_of(&node.web3)) {
        transport.start_due_checks_of_left_out();
    }
    let asked: Vec<Web3Instance> = ordered
        .iter()
        .filter_map(|ordered| nodes.iter().find(|node| node.place.index() == ordered.node))
        .cloned()
        .collect();
    if asked.is_empty() {
        nodes.to_vec()
    } else {
        asked
    }
}

/// `asked` and, after it, the nodes of `nodes` that are not in it and that `wanted` names: the nodes a path needs also
/// while they are left out.
pub(crate) fn with_the_rest(
    mut asked: Vec<Web3Instance>,
    nodes: &[Web3Instance],
    wanted: impl Fn(&Web3Instance) -> bool,
) -> Vec<Web3Instance> {
    for node in nodes {
        if wanted(node) && !asked.iter().any(|known| known.place.index() == node.place.index()) {
            asked.push(node.clone());
        }
    }
    asked
}

/// The number of distinct hosts of `nodes`, the configured nodes of a coin, without the nodes that are left out because
/// they are on another chain or of another kind (item (h)). A node that is down, or that was never checked, counts.
/// Hosts are told apart as the swap reads tell them apart (CRD ch.51 R100 item 7), and a node whose URL names no host
/// counts for none.
pub(crate) fn usable_hosts(nodes: &[Web3Instance]) -> usize {
    let is_usable = |node: &&Web3Instance| {
        let left_out = node.place.health().and_then(|health| health.left_out);
        !matches!(left_out, Some(LeftOutCause::WrongChain | LeftOutCause::WrongKind))
    };
    let urls: Vec<String> = nodes.iter().filter(is_usable).map(|node| node.url.clone()).collect();
    distinct_hosts(&urls).len()
}

#[cfg(test)]
impl Web3Instance {
    /// The nodes of one coin from `(url, provider)`: they share one set, have passed their check and are of the kind
    /// [`NonceKind::TransactionCount`]. The providers are put into the places of the set; the instance stands for the
    /// first node of its provider.
    pub(crate) fn list_for_test(nodes: Vec<(String, super::alloy_compat::KdfProvider)>) -> Vec<Web3Instance> {
        use super::alloy_compat::node_set::NodeSet;
        use super::alloy_compat::provider::provider_from_transport;

        let listed: Vec<_> = nodes
            .iter()
            .flat_map(|(_, web3)| alloy_transport_of(web3).unwrap().listed_nodes_for_test())
            .collect();
        let mut places = NodeSet::new(&listed, Default::default()).places();
        for place in &places {
            place.pass_for_test(NonceKind::TransactionCount);
        }
        nodes
            .into_iter()
            .map(|(url, web3)| {
                let transport = alloy_transport_of(&web3).unwrap();
                let rest = places.split_off(transport.listed_nodes_for_test().len());
                let own = std::mem::replace(&mut places, rest);
                Web3Instance {
                    url,
                    place: own[0].clone(),
                    web3: provider_from_transport(transport.in_places(own)),
                }
            })
            .collect()
    }

    /// The only node of a coin ([`Self::list_for_test`]).
    pub(crate) fn for_test(url: impl Into<String>, web3: super::alloy_compat::KdfProvider) -> Web3Instance {
        Self::list_for_test(vec![(url.into(), web3)]).remove(0)
    }

    /// This node as one of the kind `kind`.
    pub(crate) fn of_kind_for_test(self, kind: NonceKind) -> Web3Instance {
        self.place.pass_for_test(kind);
        self
    }

    /// This node as one of the kind [`NonceKind::ParityNextNonce`].
    pub(crate) fn parity_for_test(self) -> Web3Instance { self.of_kind_for_test(NonceKind::ParityNextNonce) }
}
