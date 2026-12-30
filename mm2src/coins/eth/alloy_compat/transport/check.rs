//! The check of an EVM node and the question for its nonce kind (CRD ch.35, status note of 2026-12-16 after T35.47,
//! items (c) and (d)).

use super::judge::{ExchangeReport, Judged, Verdict};
use super::{describe, exchange, AlloyTransport, Inner, Methods, Node, Wire};
use crate::eth::alloy_compat::node_set::{outcome_of, CheckFailure, CheckOutcome, CheckTicket, CheckWait, KindTicket,
                                         NodePlace, NonceKind};
use crate::node_health::{AnswerTo, FailureReason, LeftOutCause, NodeHealth, NodeState};
use alloy::rpc::json_rpc::{ResponsePacket, ResponsePayload};
use common::executor::spawn;
use common::now_float;
use common::request_caller::{with_caller, RequestCaller};
use futures::future::{select, Either};
use serde_json::{json, Value as Json};

const CHAIN_ID: &str = "eth_chainId";
const CLIENT_VERSION: &str = "web3_clientVersion";
const PARITY_NEXT_NONCE: &str = "parity_nextNonce";

/// The address the question whether a node serves `parity_nextNonce` is asked for. Any address will do, so it is none
/// of the wallet's.
const NOBODYS_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// What stands between a request and a node it has come to.
pub(super) enum Gate {
    /// Nothing: the node gets the request.
    Open,
    /// The check of the node runs: the node gets the request when it passes.
    Check(CheckWait),
    /// The node failed its check and gets nothing from this request.
    Shut(CheckFailure),
}

/// One node with all that is needed to ask it, owned, so that a check or the question for the nonce kind can go on when
/// the request that started it has ended. It holds nothing of the coin.
struct AskedNode {
    node: Node,
    wire: Wire,
    /// How long the whole check or question may take.
    bound_s: f64,
    /// The bound is shorter than the one a check has of its own.
    cut_short: bool,
}

impl Inner {
    fn asked(&self, node: &Node, place: &NodePlace) -> AskedNode {
        let bound_s = self.silent_after_s(node);
        AskedNode {
            node: node.clone(),
            wire: self.wire.clone(),
            bound_s,
            cut_short: bound_s < place.set().silence_s(),
        }
    }

    /// The check of `node` that runs, or a new one when `wanted` holds. The new one is a task of its own, which ends at
    /// its bound at the latest; its failure counts as one of an exchange that began at `began`. `None` when no check
    /// runs and none is wanted, and for a node that is in no set.
    fn check_or_start(&self, node: &Node, began: f64, wanted: impl FnOnce(&NodeHealth) -> bool) -> Option<CheckWait> {
        let place = node.place.as_ref()?;
        place.check_or_start(wanted, |ticket| spawn(self.asked(node, place).check(ticket, began)))
    }

    /// Starts the checks of `nodes` that are due and does not wait for them (item (d)). A transport that sends
    /// without a check first starts only those of left-out nodes: a node that is merely on hold comes back by its
    /// answer. Returns the checks that run now, each with the index of its node.
    pub(super) fn start_due_checks(&self, nodes: &[usize]) -> Vec<(usize, CheckWait)> {
        let check_of = |index: &usize| {
            let node = &self.nodes[*index];
            let place = node.place.as_ref()?;
            let check = self.check_or_start(node, now_float(), |health| {
                place.check_is_due() && (self.check_first || health.left_out.is_some())
            })?;
            Some((*index, check))
        };
        nodes.iter().filter_map(check_of).collect()
    }

    /// What stands between a request and `node`, which it has come to. `all_left_out` says that the request found every
    /// node it may ask left out: then a left-out node on hold is checked as well, but for one on a wrong chain (item
    /// (d)). For a transport that sends without a check first only a left-out node is not usable.
    pub(super) fn gate(&self, node: &Node, all_left_out: bool) -> Gate {
        let is_usable =
            |health: &NodeHealth| health.left_out.is_none() && (health.state == NodeState::Active || !self.check_first);
        match node.place.as_ref().and_then(|place| place.health()) {
            Some(health) if !is_usable(&health) => (),
            _ => return Gate::Open,
        }
        let mut gate = Gate::Open;
        let check = self.check_or_start(node, now_float(), |health| {
            let failed = match (health.left_out, health.state) {
                (None, NodeState::Active) => return false,
                // The node passed its check beside a `slow_down` hold, or a hold is all that is wrong with it.
                (None, NodeState::OnHold) if all_left_out => return false,
                (Some(LeftOutCause::WrongChain), NodeState::OnHold) => Some(FailureReason::WrongChain),
                (Some(_), NodeState::OnHold) if all_left_out => None,
                (_, NodeState::OnHold) => health.last_failure,
                (_, NodeState::Active | NodeState::HoldEnded) => None,
            };
            let Some(reason) = failed else {
                return true;
            };
            gate = Gate::Shut(CheckFailure {
                reason,
                text: "its last check failed".to_owned(),
            });
            false
        });
        check.map_or(gate, Gate::Check)
    }

    /// [`Self::gate`] for the node `index` of a request that has started the checks `started`. Such a check is the
    /// one the request goes by, also when it has ended meanwhile.
    pub(super) fn gate_of_request(&self, started: &[(usize, CheckWait)], index: usize, all_left_out: bool) -> Gate {
        match started.iter().find(|(of, _)| *of == index) {
            Some((_, check)) => Gate::Check(check.clone()),
            None => self.gate(&self.nodes[index], all_left_out),
        }
    }

    /// What stands between a request that no node has answered and the node `index`, which it has not come to because
    /// the node was left out when the request began. `None` when no check of the node runs: the node gets nothing
    /// then. A node that has passed a check meanwhile is open.
    pub(super) fn gate_of_left_out(&self, started: &[(usize, CheckWait)], index: usize) -> Option<Gate> {
        let place = self.nodes[index].place.as_ref()?;
        let mut is_usable = false;
        let running = place.check_or_start(
            |health| {
                is_usable = health.left_out.is_none();
                false
            },
            drop,
        );
        match running {
            Some(check) => Some(Gate::Check(check)),
            None if is_usable => Some(Gate::Open),
            // It ended without passing the node; the request says so.
            None => {
                let (_, check) = started.iter().find(|(of, _)| *of == index)?;
                Some(Gate::Check(check.clone()))
            },
        }
    }

    /// Waits until `node`, the only one a request may ask, is usable.
    async fn pass_gate(&self, node: &Node) -> CheckOutcome {
        match self.gate(node, true) {
            Gate::Open => Ok(()),
            Gate::Check(check) => outcome_of(check).await,
            Gate::Shut(failure) => Err(failure),
        }
    }
}

/// Leave for a request to go to a node: at once, or when the check of the node that runs has passed.
pub(crate) struct Admission(Option<CheckWait>);

impl Admission {
    /// Leave to go to a node at once.
    pub(crate) fn at_once() -> Admission { Admission(None) }

    /// Waits until the node may get the request.
    ///
    /// # Errors
    ///
    /// The node did not pass its check.
    pub(crate) async fn passed(self) -> CheckOutcome {
        match self.0 {
            Some(check) => outcome_of(check).await,
            None => Ok(()),
        }
    }
}

impl AlloyTransport {
    /// Whether the node of a transport with one node may get a request now that can also go to other nodes: at once
    /// when it is active or on hold; after its check when its hold has ended (but for a transport that sends without
    /// a check first), or when it is left out and its check is due or runs. A check that is due is started. `None`
    /// for any other left-out node, unless `all_left_out` says that the request has no other node to ask: then its
    /// check is made also while it is on hold (item (d)).
    pub(crate) fn admission(&self, all_left_out: bool) -> Option<Admission> {
        let inner = &self.inner;
        let Some((node, place)) = inner.nodes.first().and_then(|node| Some((node, node.place.as_ref()?))) else {
            return Some(Admission::at_once());
        };
        let health = place.health()?;
        if health.left_out.is_none() && health.state == NodeState::OnHold {
            return Some(Admission::at_once());
        }
        match inner.gate(node, all_left_out) {
            Gate::Open => Some(Admission::at_once()),
            Gate::Check(check) => Some(Admission(Some(check))),
            Gate::Shut(_) => None,
        }
    }

    /// Makes the check of the node of a transport with one node, or waits for the one that runs, whatever the record
    /// says of the node: enabling a coin and the readiness check begin with it. It is bounded like an exchange of this
    /// transport, at 10 s at the latest. `began` is the moment its failure counts from (R64.4 item 2; R64.8 item 4).
    /// The check goes on when the caller stops waiting. A node that is in no set has no check and is usable.
    pub(crate) async fn check(&self, began: f64) -> CheckOutcome {
        let node = self.inner.nodes.first();
        match node.and_then(|node| self.inner.check_or_start(node, began, |_| true)) {
            Some(check) => outcome_of(check).await,
            None => Ok(()),
        }
    }

    /// The nonce kind of the node of a transport with one node (item (c)). When it is unknown after a check, the node
    /// is asked for it once more, and this waits at most 10 s for that; whoever needs the kind meanwhile waits for
    /// the same question. A kind that stays unknown is returned at once from then on, until the next check of the
    /// node.
    ///
    /// # Errors
    ///
    /// The node is left out and did not pass the check that this made first.
    pub(crate) async fn nonce_kind(&self) -> Result<NonceKind, CheckFailure> {
        let inner = &self.inner;
        let Some((node, place)) = inner.nodes.first().and_then(|node| Some((node, node.place.as_ref()?))) else {
            return Ok(NonceKind::Unknown);
        };
        if place.nonce_kind() == NonceKind::Unknown {
            inner.pass_gate(node).await?;
        }
        // The check may have told it.
        if place.nonce_kind() == NonceKind::Unknown {
            let question = place.ask_kind_once(|ticket| spawn(inner.asked(node, place).ask_kind(ticket)));
            if let Some(question) = question {
                // It ends without a value.
                let _ended = question.await;
            }
        }
        Ok(place.nonce_kind())
    }
}

impl AskedNode {
    /// One question to the node. One of the check is not reported, because the check is reported as a whole; of one
    /// that was asked for the kind alone an answer is reported, and of its failures only a `slow_down`.
    ///
    /// Every question, of the check and for the kind alike, counts under `node_check`, whoever's request started it (CRD
    /// ch.35, status note of 2026-12-26 after T35.67, item 2).
    async fn ask(&self, method: &str, params: Json, bound_s: f64, to: AnswerTo) -> Judged {
        let body = question(method, params);
        let report = match to {
            AnswerTo::Check => None,
            AnswerTo::Request => {
                Some(ExchangeReport::begin(self.node.place.as_ref(), method, bound_s).of_kind_question())
            },
        };
        let sent = exchange(
            &self.wire,
            &self.node,
            Methods::Single(method),
            &body,
            to,
            bound_s,
            report,
        );
        with_caller(RequestCaller::NodeCheck, sent).await
    }

    /// The question for the kind that stayed unknown after a check.
    async fn ask_kind(self, _ticket: KindTicket) {
        let started = now_float();
        let version = self
            .ask(CLIENT_VERSION, json!([]), self.bound_s, AnswerTo::Request)
            .await;
        self.learn_kind(version, started, AnswerTo::Request).await;
    }

    /// The check (item (c)): both questions are asked at the same time, and the node passes with the first result.
    async fn check(self, ticket: CheckTicket, began: f64) {
        let started = now_float();
        let place = ticket.place().clone();
        let chain = Box::pin(self.ask(CHAIN_ID, json!([]), self.bound_s, AnswerTo::Check));
        let version = Box::pin(self.ask(CLIENT_VERSION, json!([]), self.bound_s, AnswerTo::Check));
        let pass = |ticket: CheckTicket| {
            place.passed_check();
            ticket.end(Ok(()));
        };
        let (chain, version) = match select(chain, version).await {
            Either::Left((chain, version)) if chain.passes() => {
                pass(ticket);
                // The version request goes on to its own end.
                return self.learn_kind(version.await, started, AnswerTo::Check).await;
            },
            Either::Right((version, _)) if version.passes() => {
                // Who waits for the check finds the kind.
                self.learn_kind(version, started, AnswerTo::Check).await;
                return pass(ticket);
            },
            Either::Left((chain, version)) => (chain, version.await),
            Either::Right((version, chain)) => (chain.await, version),
        };
        let (Verdict::Failure(of_chain), Verdict::Failure(of_version)) = (&chain.verdict, &version.verdict) else {
            pass(ticket);
            return self.learn_kind(version, started, AnswerTo::Check).await;
        };
        // The failure is the one of `eth_chainId`, or `slow_down` when either gave that. A check that was cut at a
        // shorter bound while the version was still to come is a `timeout`.
        let by_version = of_chain.reason != FailureReason::SlowDown
            && (of_version.reason == FailureReason::SlowDown
                || (self.cut_short && of_version.reason == FailureReason::Timeout));
        let (failure, judged) = if by_version {
            (of_version, &version)
        } else {
            (of_chain, &chain)
        };
        let text = match &judged.outcome {
            Err(failure) => self.node.scrub(&describe(failure, self.bound_s)),
            Ok(_) => failure.reason.name().to_owned(),
        };
        place.failed(began, failure.clone());
        ticket.end(Err(CheckFailure {
            reason: failure.reason,
            text,
        }));
    }

    /// Takes the nonce kind from the answer to `web3_clientVersion` of a node that passed its check. The question
    /// that a refusal of it leads to has what is left of the bound that began at `started`.
    async fn learn_kind(&self, version: Judged, started: f64, to: AnswerTo) {
        let left_s = started + self.bound_s - now_float();
        let kind = if !version.refusal {
            kind_of_version(&version)
        } else if left_s > 0. {
            kind_of_next_nonce(&self.ask(PARITY_NEXT_NONCE, json!([NOBODYS_ADDRESS]), left_s, to).await)
        } else {
            None
        };
        if let (Some(kind), Some(place)) = (kind, &self.node.place) {
            place.set_nonce_kind(kind);
        }
    }
}

impl Judged {
    /// Whether this answer to a question of the check passes it: a result does.
    fn passes(&self) -> bool { !matches!(self.verdict, Verdict::Failure(_)) }
}

/// The kind that a result of `web3_clientVersion` names.
fn kind_of_version(version: &Judged) -> Option<NonceKind> {
    let Ok(ResponsePacket::Single(response)) = &version.outcome else {
        return None;
    };
    let ResponsePayload::Success(text) = &response.payload else {
        return None;
    };
    let text: String = serde_json::from_str(text.get()).ok()?;
    Some(NonceKind::of_client_version(&text))
}

/// The kind that the answer to `parity_nextNonce` shows: a result the first one, a definite refusal the second.
fn kind_of_next_nonce(next_nonce: &Judged) -> Option<NonceKind> {
    match &next_nonce.outcome {
        Ok(_) => Some(NonceKind::ParityNextNonce),
        Err(_) if next_nonce.refusal => Some(NonceKind::TransactionCount),
        Err(_) => None,
    }
}

/// The body of a request of the client's own.
fn question(method: &str, params: Json) -> Vec<u8> {
    json!({"jsonrpc": "2.0", "id": 0, "method": method, "params": params})
        .to_string()
        .into_bytes()
}
