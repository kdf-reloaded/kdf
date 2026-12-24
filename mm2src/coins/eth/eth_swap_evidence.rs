//! The legacy (V1) EVM swap reads under the swap-evidence rule (CRD ch.51 §51.6G R100).
//!
//! # Purpose
//!
//! A refund or a claim of a legacy EVM swap rests on three chain reads: the counterparty's payment state, whether a
//! payment is claimed, refunded or not spent, and the chain time of the refund gate. With an adopted policy each of
//! them is asked of single nodes, addressed on their own, and decided by [`crate::swap_evidence::agree`]: two nodes
//! on distinct hosts must reach the same decision, or the one node the operator trusts answers alone.
//!
//! # Public exports
//!
//! - `Web3Instance::node_name` and the directed reads of one node: `latest_block`, `payment_state_at`,
//!   `transaction_by_hash`, `transaction_block`, `swap_logs`, `block_timestamp`.
//! - `EthCoin::agreed_swap_reads`: the policy the reads are agreed under, `None` while the coin reads as before.
//! - `EthCoin::agreed_payment_read`, `EthCoin::agreed_swap_tx_spend`, `EthCoin::wait_for_agreed_payment_spend`,
//!   `EthCoin::agreed_refund_gate`: the three reads.
//! - `EthCoin::agreed_spend_scan_progress`: what the log search of the spend read has done on each node, for the
//!   error of the recovery's bound (CRD ch.39, status note of 2026-12-13 after R39.5.5).
//! - `EthCoin::own_payment_state`, `EthCoin::find_own_sent_payment`, `EthCoin::is_own_payment_call`,
//!   `EthCoin::failed_send_left_no_payment`: the reads behind the already-sent question of the wallet's own payment
//!   (CRD ch.51, status note of 2026-11-28 after R29).
//!
//! # Invariants
//!
//! - A directed read asks one node, never fails over, and gives up after the per-node cutoff of the failover path. A
//!   log read applies that cutoff to each of its requests (`eth_logs_window`).
//! - The payment-state read and the spend read ask each node at its own latest block, and every answer carries that
//!   block's height and timestamp. Two answers whose tip timestamps are more than [`MAX_TIP_GAP_SECS`] apart leave
//!   the attempt undetermined.
//! - A node that is a block behind and has not seen a claim, a refund or a payment yet disagrees with a node that
//!   has. The read is then undetermined until both nodes show it. This is intended: no answer is taken at a block
//!   below a node's own tip, so a claim that carries the swap's secret is never hidden by a lagging node.
//! - One attempt takes one pair of answers. Two answers that differ leave the attempt undetermined; no further
//!   node is asked to outvote them.
//! - An undetermined read never yields "valid", "not spent" or an open refund gate.
//! - A node is named by host and port only, in every log line and error text.
//! - The log search of the spend read keeps, per node and payment, the blocks the node answered without the event,
//!   and scans the blocks its record does not hold from both ends in turn (CRD ch.17, status note of 2026-12-13
//!   after R17.8.3a). The record lives in the coin's window state (`eth_logs_window`).

use super::alloy_compat::assert_send_future;
use super::alloy_compat::provider::direct_node_line;
use super::alloy_compat::transport::NODE_CUTOFF_S;
use super::eth_logs_window::{LogsQuerier, NodeReadFailure, NodeScanState, PaymentKey, SpendEvent, REORG_MARGIN_BLOCKS};
use super::eth_swap_ops::{evm_refund_eligibility, secret_of_claim_call, secret_of_spent_logs};
use super::*;
use crate::eth::abi::Contract;
use crate::node_url::{host_only, scrub_node_url, UNNAMED_NODE};
use crate::swap_evidence::{agree_toward_send, agree_toward_send_and_peers, agree_with_tips_and_peers, node_name,
                           shown_spent, Agreement, Undetermined, UndeterminedReason};
use crate::{CanRefundHtlc, FindPaymentSpendError, KeptTransactionState, SwapEvidencePolicy};
use common::log::{debug, warn};
use std::future::Future as StdFuture;

/// A transaction as a node returns it.
pub(crate) type NodeTransaction = alloy::rpc::types::eth::Transaction;

/// Seconds between two attempts of the payment-state read while it is undetermined or the nodes do not show the
/// payment yet.
const PAYMENT_READ_RETRY_S: f64 = 10.;

/// The largest difference, in seconds, between the timestamps of the tip blocks of two nodes whose answers are
/// compared. A gap in time, not in blocks, fits every EVM chain whatever its block time: a node that is this far
/// behind is not reading the chain the other node reads.
pub(crate) const MAX_TIP_GAP_SECS: u64 = 60;

/// How many undetermined reads are remembered as already reported at WARN.
const REPORTED_CAP: usize = 256;

/// The undetermined reads already reported at WARN, oldest first.
static REPORTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `true` the first time `key` is seen.
fn first_report(key: String) -> bool {
    let mut reported = REPORTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if reported.contains(&key) {
        return false;
    }
    if reported.len() >= REPORTED_CAP {
        reported.remove(0);
    }
    reported.push(key);
    true
}

/// A lower-layer error text of the node `url` with the node named by host and port only.
fn node_error_text(url: &str, text: &str) -> String {
    let scrubbed = scrub_node_url(text, url);
    let label = host_only(url);
    if label == UNNAMED_NODE {
        scrubbed
    } else {
        scrubbed.replace(&label, &node_name(url))
    }
}

/// Runs one request of the node `url` for at most the per-node cutoff of the failover path.
async fn within_node_cutoff<T, E, F>(url: &str, method: &str, request: F) -> Result<T, String>
where
    E: fmt::Display,
    F: StdFuture<Output = Result<T, E>>,
{
    let request = Box::pin(request);
    match select(request, Timer::sleep(NODE_CUTOFF_S)).await {
        Either::Left((Ok(answer), _)) => Ok(answer),
        Either::Left((Err(e), _)) => Err(format!("{method} failed: {}", node_error_text(url, &e.to_string()))),
        Either::Right(_) => Err(format!("no answer to {method} within {NODE_CUTOFF_S} s")),
    }
}

impl EthCoin {
    /// The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under CRD ch.51 R100): the
    /// coin's configured nodes (a token's are its platform's) under its effective policy. A node counts as
    /// answering when the record of the nodes heard from it within [`crate::swap_evidence::READY_WINDOW_SECS`] (CRD
    /// ch.64 R64.6 item 4), which it never does of a left-out node; otherwise, and only
    /// while the answering hosts are not enough, it gets the probe of [`Web3Instance::readiness_probe`], in a
    /// series of attempts, at most once per window per host (one probe for a platform and all its tokens). A TRON
    /// coin is judged over its TRON node list ([`Self::tron_evidence_ready`]). `mode` is who asks
    /// ([`crate::swap_evidence::ReadyMode`]).
    ///
    /// Of the nodes, only those that are able for swap reads count (CRD ch.51, status note of 2026-12-19 on hosts that
    /// can read the swap history; ch.35, status note of 2026-12-19 after T35.56, item 5): a coin listed with two or more
    /// hosts is not ready while fewer than two hosts have an able node, and a coin with a trusted node while that node
    /// is not able. This gates the start of a swap only; the reads of a running swap never look at it.
    ///
    /// # Errors
    ///
    /// The text of [`crate::swap_evidence::not_ready_text`], which names the coin and the kind only.
    pub(crate) async fn evidence_ready(&self, mode: crate::swap_evidence::ReadyMode) -> Result<(), String> {
        use super::eth_node_capability::{hosts_with_able_node, trusted_node_is_able};
        use crate::swap_evidence::{evidence_ready, not_ready_text, shared_readiness_probes, HostReadiness,
                                   NotReadyKind, ReadyScope, READY_WINDOW_SECS};

        if self.is_tron_family() {
            return self.tron_evidence_ready(mode).await;
        }
        let policy = self.swap_evidence_policy();
        // Only the hosts with a node that is able for swap reads count (CRD ch.51, status note of 2026-12-19 on hosts
        // that can read the swap history). A coin listed with two or more hosts needs two of them, whatever the
        // single-host setting says; a trusted node must be able itself.
        let counts_able = matches!(
            policy,
            SwapEvidencePolicy::TwoNodes { .. } | SwapEvidencePolicy::Trusted { .. }
        );
        let able = |instance: &Web3Instance| self.node_is_able(instance);
        match &policy {
            SwapEvidencePolicy::TwoNodes { .. } if hosts_with_able_node(&self.web3_instances, able).len() < 2 => {
                return Err(not_ready_text(self.ticker(), NotReadyKind::TooFewHostsReadSwapHistory));
            },
            SwapEvidencePolicy::Trusted { node } if !trusted_node_is_able(&self.web3_instances, node, able) => {
                return Err(not_ready_text(
                    self.ticker(),
                    NotReadyKind::TrustedNodeCannotReadSwapHistory,
                ));
            },
            _ => (),
        }
        let scope = format!("evm:{}", self.platform_ticker());
        // Of two entries of one host the probe takes the first that is not known to answer, so the left-out ones are
        // last.
        let mut nodes = with_the_rest(nodes_to_ask(&self.web3_instances), &self.web3_instances, |_| true);
        if counts_able {
            nodes.retain(able);
        }
        evidence_ready(
            self.ticker(),
            &policy,
            &nodes,
            |instance| instance.node_name(),
            |instance| {
                if instance.heard_within(READY_WINDOW_SECS) {
                    HostReadiness::Answering
                } else {
                    HostReadiness::Unknown
                }
            },
            shared_readiness_probes(),
            ReadyScope {
                key: &scope,
                platform: self.platform_ticker(),
            },
            mode,
            |instance| {
                let instance = instance.clone();
                move |bound| {
                    let instance = instance.clone();
                    assert_send_future(async move { instance.readiness_probe(bound).await })
                }
            },
        )
        .await
    }

    /// The readiness check before a swap starts of a TRX or TRC20 coin (CRD ch.51 R100, maintainer decision of
    /// 2026-11-25/26): the coin's TRON node list (a token's is its platform's) under its effective policy: two
    /// distinct hosts that agree; the trusted node (`swap_evidence_node`); or the one host of a coin relaxed by
    /// `swap_evidence_allow_single_host`, which counts as the trusted node. Otherwise, with fewer than two distinct
    /// hosts, the coin is not ready. TRON keeps no record of when a node last answered, so every node is unknown and
    /// gets the probe of [`crate::eth::tron::swap::watch::solidified_head_answers`]: its solidified head block,
    /// asked of that node alone and bounded by the probe bound, at most once per
    /// host. The probes of a platform and its tokens share the scope `tron:<platform ticker>`.
    ///
    /// When the hosts are ready, the bound swap contract must be the reviewed build as well
    /// ([`EthCoin::swap_contract_ready`], CRD ch.21 R21.B2); a coin whose hosts are not ready answers the hosts'
    /// reason and reads no contract. A coin that binds no contract is not refused by that step.
    ///
    /// # Errors
    ///
    /// The text of [`crate::swap_evidence::not_ready_text`], which names the coin and the kind only, or the text of
    /// [`EthCoin::swap_contract_ready`].
    async fn tron_evidence_ready(&self, mode: crate::swap_evidence::ReadyMode) -> Result<(), String> {
        use crate::eth::tron::swap::watch::solidified_head_answers;
        use crate::swap_evidence::{evidence_ready, not_ready_text, shared_readiness_probes, HostReadiness,
                                   NotReadyKind, ReadyScope};

        let Some(api) = self.tron_api.clone() else {
            // A TRON coin without a node client has no node to read a swap's evidence from.
            return Err(not_ready_text(self.ticker(), NotReadyKind::TooFewNodes));
        };
        let policy = self.swap_evidence_policy();
        let scope = format!("tron:{}", self.platform_ticker());
        let nodes = api.node_urls();
        // The hosts come first: a coin whose hosts are not ready answers that reason, and reads no contract.
        evidence_ready(
            self.ticker(),
            &policy,
            &nodes,
            |url| node_name(url),
            |_| HostReadiness::Unknown,
            shared_readiness_probes(),
            ReadyScope {
                key: &scope,
                platform: self.platform_ticker(),
            },
            mode,
            |url| {
                let index = api.index_of_url(url);
                let api = api.clone();
                move |bound| {
                    let api = api.clone();
                    assert_send_future(async move {
                        match index {
                            Some(index) => solidified_head_answers(&api, index, bound).await,
                            None => false,
                        }
                    })
                }
            },
        )
        .await?;
        self.swap_contract_ready().await
    }
}

impl Web3Instance {
    /// The form in which a log line or an error text names this node: `host[:port]`.
    pub(crate) fn node_name(&self) -> String { node_name(&self.url) }

    /// The name under which the coin's window state keeps what it remembers of this node when the node is asked
    /// on its own: the name the transport gives it (the ticker of the node list, the host and the list position),
    /// which a token and its platform have in common. A provider that is not backed by the transport of the EVM
    /// nodes names no node; its node is then kept under [`Self::node_name`].
    pub(crate) fn scan_name(&self) -> String {
        direct_node_line(&self.web3, "", "").unwrap_or_else(|| self.node_name())
    }

    /// The height and the timestamp of this node's latest block (`eth_getBlockByNumber`).
    pub(crate) async fn latest_block(&self) -> Result<TipBlock, String> {
        use alloy::eips::BlockNumberOrTag;
        use alloy::providers::Provider;
        use std::future::IntoFuture;

        let request = self.web3.get_block_by_number(BlockNumberOrTag::Latest).into_future();
        match within_node_cutoff(&self.url, "eth_getBlockByNumber", request).await? {
            Some(block) => Ok(TipBlock {
                height: block.header.number,
                time: block.header.timestamp,
            }),
            None => Err("the node returned no latest block".to_owned()),
        }
    }

    /// The state of the legacy swap contract's payment `id` at `block`, as this node reports it.
    pub(crate) async fn payment_state_at(
        &self,
        from: Address,
        swap_contract_address: Address,
        id: &[u8],
        block: u64,
    ) -> Result<U256, String> {
        use alloy::providers::Provider;

        let function = SWAP_CONTRACT.function("payments").map_err(|e| e.to_string())?;
        let data = function
            .encode_input(&[Token::FixedBytes(id.to_vec())])
            .map_err(|e| e.to_string())?;
        let request = CallRequest {
            from: Some(from),
            to: swap_contract_address,
            gas: None,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            value: None,
            data: Some(data.into()),
        };
        let call = self
            .web3
            .client()
            .request::<_, Bytes>("eth_call", (request, BlockNumber::Number(block)));
        let bytes = within_node_cutoff(&self.url, "eth_call", call).await?;
        let decoded = function.decode_output(&bytes.0).map_err(|e| e.to_string())?;
        match decoded.get(2) {
            Some(Token::Uint(state)) => Ok(*state),
            other => Err(format!("the payment state must be a uint, got {:?}", other)),
        }
    }

    /// The stored payment hash and the state of the legacy swap contract's payment `id` at `block`, as this node
    /// reports them: the first and the third value of `payments(id)` (CRD ch.51, status note of 2026-12-19 after
    /// R118, item 1).
    pub(crate) async fn payment_record_at(
        &self,
        from: Address,
        swap_contract_address: Address,
        id: &[u8],
        block: u64,
    ) -> Result<([u8; 20], U256), String> {
        use alloy::providers::Provider;

        let function = SWAP_CONTRACT.function("payments").map_err(|e| e.to_string())?;
        let data = function
            .encode_input(&[Token::FixedBytes(id.to_vec())])
            .map_err(|e| e.to_string())?;
        let request = CallRequest {
            from: Some(from),
            to: swap_contract_address,
            gas: None,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            value: None,
            data: Some(data.into()),
        };
        let call = self
            .web3
            .client()
            .request::<_, Bytes>("eth_call", (request, BlockNumber::Number(block)));
        let bytes = within_node_cutoff(&self.url, "eth_call", call).await?;
        let decoded = function.decode_output(&bytes.0).map_err(|e| e.to_string())?;
        let stored_hash = match decoded.first() {
            Some(Token::FixedBytes(hash)) if hash.len() == 20 => {
                let mut stored = [0u8; 20];
                stored.copy_from_slice(hash);
                stored
            },
            other => return Err(format!("the stored payment hash must be bytes20, got {:?}", other)),
        };
        match decoded.get(2) {
            Some(Token::Uint(state)) => Ok((stored_hash, *state)),
            other => Err(format!("the payment state must be a uint, got {:?}", other)),
        }
    }

    /// The transaction count of `address` at `block`, as this node reports it (`eth_getTransactionCount`): the
    /// number of transactions the account has sent up to that block, which is its next unused nonce.
    pub(crate) async fn transaction_count_at(&self, address: Address, block: u64) -> Result<U256, String> {
        use alloy::providers::Provider;

        let count = self
            .web3
            .client()
            .request::<_, U256>("eth_getTransactionCount", (address, BlockNumber::Number(block)));
        within_node_cutoff(&self.url, "eth_getTransactionCount", count).await
    }

    /// The state of the payment `id` in the version 2 swap contract at `contract`, as this node reports it at
    /// `block`: the `state_index`-th value of the contract's `getter` (`makerPayments`, `takerPayments`).
    pub(crate) async fn payment_state_v2_at(
        &self,
        from: Address,
        contract: Address,
        spec: &V2PaymentSpec,
        id: &[u8],
        block: u64,
    ) -> Result<U256, String> {
        use alloy::providers::Provider;

        let function = spec.abi.function(spec.getter).map_err(|e| e.to_string())?;
        let data = function
            .encode_input(&[Token::FixedBytes(id.to_vec())])
            .map_err(|e| e.to_string())?;
        let request = CallRequest {
            from: Some(from),
            to: contract,
            gas: None,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            value: None,
            data: Some(data.into()),
        };
        let call = self
            .web3
            .client()
            .request::<_, Bytes>("eth_call", (request, BlockNumber::Number(block)));
        let bytes = within_node_cutoff(&self.url, "eth_call", call).await?;
        let decoded = function.decode_output(&bytes.0).map_err(|e| e.to_string())?;
        match decoded.get(spec.state_index) {
            Some(Token::Uint(state)) => Ok(*state),
            other => Err(format!("the payment state must be a uint, got {:?}", other)),
        }
    }

    /// What this node shows of the receipt of transaction `hash` (`eth_getTransactionReceipt`), `None` while it has
    /// no receipt of it.
    pub(crate) async fn receipt_facts(&self, hash: H256) -> Result<Option<ReceiptFacts>, String> {
        use alloy::providers::Provider;

        let hash = alloy::primitives::B256::from_slice(&hash.0);
        let receipt = within_node_cutoff(
            &self.url,
            "eth_getTransactionReceipt",
            self.web3.get_transaction_receipt(hash),
        )
        .await?;
        Ok(receipt.map(|receipt| ReceiptFacts {
            block: receipt.block_number,
            succeeded: receipt.inner.status(),
        }))
    }

    /// `eth_getTransactionByHash` of this node.
    pub(crate) async fn transaction_by_hash(&self, hash: H256) -> Result<Option<NodeTransaction>, String> {
        use alloy::providers::Provider;

        let hash = alloy::primitives::B256::from_slice(&hash.0);
        within_node_cutoff(
            &self.url,
            "eth_getTransactionByHash",
            self.web3.get_transaction_by_hash(hash),
        )
        .await
    }

    /// The block of the receipt of transaction `hash` (`eth_getTransactionReceipt`), `None` while this node has no
    /// receipt of it.
    pub(crate) async fn transaction_block(&self, hash: H256) -> Result<Option<u64>, String> {
        use alloy::providers::Provider;

        let hash = alloy::primitives::B256::from_slice(&hash.0);
        let receipt = within_node_cutoff(
            &self.url,
            "eth_getTransactionReceipt",
            self.web3.get_transaction_receipt(hash),
        )
        .await?;
        Ok(receipt.and_then(|receipt| receipt.block_number))
    }

    /// The logs of `address` with the first topic `topic` in blocks `from` to `to`, both inclusive, as this node
    /// reports them. `querier` must be a querier over this node's provider; each of its requests gives up after the
    /// per-node cutoff.
    pub(crate) async fn swap_logs(
        &self,
        querier: LogsQuerier,
        topic: H256,
        address: Address,
        from: u64,
        to: u64,
    ) -> Result<Vec<Log>, String> {
        // The read bounds each of its requests by the per-node cutoff itself, not the read as a whole (CRD ch.17,
        // status note of 2026-12-19 after R17.8.2, item 1).
        querier
            .get_logs(topic, address, from, to)
            .await
            .map_err(|e| format!("eth_getLogs failed: {}", node_error_text(&self.url, &e)))
    }

    /// The timestamp of block `block` of this node, or of its latest block (`eth_getBlockByNumber`).
    pub(crate) async fn block_timestamp(&self, block: Option<u64>) -> Result<u64, String> {
        use alloy::eips::BlockNumberOrTag;
        use alloy::providers::Provider;
        use std::future::IntoFuture;

        let tag = block.map_or(BlockNumberOrTag::Latest, BlockNumberOrTag::Number);
        let request = self.web3.get_block_by_number(tag).into_future();
        match within_node_cutoff(&self.url, "eth_getBlockByNumber", request).await? {
            Some(block) => Ok(block.header.timestamp),
            None => Err("the node returned no block".to_owned()),
        }
    }
}

/// What a node shows of a transaction's receipt.
pub(crate) struct ReceiptFacts {
    /// The block the transaction was mined in.
    pub(crate) block: Option<u64>,
    /// Whether the transaction succeeded.
    pub(crate) succeeded: bool,
}

/// Where a payment of a version 2 swap contract is read: the contract's ABI, the getter of its payments and the
/// position of the state in what the getter returns, the state of a payment that was spent, and the event the
/// spend emits.
#[derive(Clone, Copy)]
pub(crate) struct V2PaymentSpec {
    pub(crate) contract: Address,
    pub(crate) abi: &'static Contract,
    pub(crate) getter: &'static str,
    pub(crate) state_index: usize,
    /// The state of a payment its receiver spent.
    pub(crate) spent_state: u8,
    /// The states of a payment that exists and is neither spent nor refunded: its funds are locked in the contract.
    /// Only a node that shows one of them gives the one answer a refund may be sent on (CRD ch.52, the status note of
    /// 2026-12-22 after R34, item 3).
    pub(crate) locked_states: &'static [u8],
    /// The event the spend of a payment emits; its first 32 data bytes are the payment's id.
    pub(crate) spent_event: &'static str,
}

impl V2PaymentSpec {
    /// Whether `state` is one of [`V2PaymentSpec::locked_states`].
    fn is_locked(&self, state: U256) -> bool { self.locked_states.iter().any(|locked| state == U256::from(*locked)) }
}

/// What one node shows of the spend of a version 2 payment at one block.
#[derive(Debug)]
pub(crate) enum V2SpendRead {
    /// The contract does not show the payment as spent; `locked`: it shows it in one of its locked states
    /// ([`V2PaymentSpec::locked_states`]).
    NotSpent { locked: bool },
    /// The contract shows the payment as spent, by the transaction `tx`.
    SpentBy { tx: Box<SignedEthTx> },
}

/// A decision of a version 2 read and whether the node showed the payment in one of its locked states. Two decisions
/// are compared on `decision` only, so that an agreement of two nodes is decided as before; `locked` is asked only
/// of a single answer toward the send of a refund.
#[derive(Clone, Copy, Debug)]
struct WithLocked<D> {
    decision: D,
    locked: bool,
}

impl<D: PartialEq> PartialEq for WithLocked<D> {
    fn eq(&self, other: &Self) -> bool { self.decision == other.decision }
}

/// What two version 2 spend reads are compared on: the id of the spending transaction, or none.
fn v2_spend_decision(read: &V2SpendRead) -> WithLocked<Option<H256>> {
    match read {
        V2SpendRead::NotSpent { locked } => WithLocked {
            decision: None,
            locked: *locked,
        },
        V2SpendRead::SpentBy { tx } => WithLocked {
            decision: Some(tx.tx_hash()),
            locked: false,
        },
    }
}

/// What two confirmation reads are compared on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ConfirmationDecision {
    NotConfirmed,
    Confirmed,
    /// Mined, and the transaction failed.
    Failed,
}

/// The confirmation read of one node at its own tip `at`: whether the transaction `hash` is mined with at least
/// `required` confirmations, mined and failed, or not confirmed.
async fn confirmation_read_on(
    node: Web3Instance,
    hash: H256,
    required: u64,
    at: u64,
) -> Result<ConfirmationDecision, String> {
    Ok(match node.receipt_facts(hash).await? {
        None => ConfirmationDecision::NotConfirmed,
        Some(facts) if !facts.succeeded => ConfirmationDecision::Failed,
        Some(ReceiptFacts { block: Some(block), .. }) if block <= at && at - block + 1 >= required => {
            ConfirmationDecision::Confirmed
        },
        Some(_) => ConfirmationDecision::NotConfirmed,
    })
}

/// The spend read of one node at block `upto` for the version 2 payment `id`: the contract's state at `upto`
/// decides; for a spent payment the node's own logs, searched from `upto` down to `from_block`, name the
/// transaction.
async fn v2_spend_read_on(
    coin: EthCoin,
    node: Web3Instance,
    spec: V2PaymentSpec,
    id: Vec<u8>,
    from_block: u64,
    upto: u64,
) -> Result<V2SpendRead, String> {
    let state = node
        .payment_state_v2_at(coin.my_address, spec.contract, &spec, &id, upto)
        .await?;
    if state != U256::from(spec.spent_state) {
        return Ok(V2SpendRead::NotSpent {
            locked: spec.is_locked(state),
        });
    }
    // The node showed the payment spent: a read that fails from here on stays an answer against the send of a
    // refund (see [`crate::swap_evidence::SHOWN_SPENT`]).
    v2_spent_read_on(coin, node, spec, id, from_block, upto)
        .await
        .map_err(|e| crate::swap_evidence::shown_spent(&e))
}

/// The rest of [`v2_spend_read_on`] for a node whose contract state shows the payment spent at `upto`: the spending
/// transaction, named by the node's own logs.
async fn v2_spent_read_on(
    coin: EthCoin,
    node: Web3Instance,
    spec: V2PaymentSpec,
    id: Vec<u8>,
    from_block: u64,
    upto: u64,
) -> Result<V2SpendRead, String> {
    let topic = spec.abi.event(spec.spent_event).map_err(|e| e.to_string())?.signature();
    let mut top = upto;
    let found = loop {
        if top < from_block {
            break None;
        }
        let from = from_block.max(top.saturating_add(1).saturating_sub(coin.logs_window()));
        let querier = coin.logs_querier_on(node.web3.clone());
        let logs = node.swap_logs(querier, topic, spec.contract, from, top).await?;
        if let Some(log) = logs.into_iter().find(|log| log.data.0.get(..32) == Some(id.as_slice())) {
            break Some(log);
        }
        match from.checked_sub(1) {
            Some(below) => top = below,
            None => break None,
        }
    };
    let Some(log) = found else {
        return Err(format!(
            "the swap contract reports the payment as spent at block {upto}, but no {} log of it is in blocks \
             {from_block} to {upto}",
            spec.spent_event
        ));
    };
    let Some(spend_hash) = log.transaction_hash else {
        return Err(format!(
            "the {} log of the payment has no transaction hash",
            spec.spent_event
        ));
    };
    let Some(transaction) = node.transaction_by_hash(spend_hash).await? else {
        return Err(format!(
            "the {} transaction {:02x} is missing",
            spec.spent_event, spend_hash
        ));
    };
    Ok(V2SpendRead::SpentBy {
        tx: Box::new(signed_tx_from_alloy_tx(transaction)?),
    })
}

/// The counterparty's payment as one node shows it: the contract's state of the payment and the payment
/// transaction.
pub(crate) struct PaymentRead {
    pub(crate) state: U256,
    pub(crate) tx: Option<NodeTransaction>,
}

/// What two payment reads are compared on: the contract's state and what the transaction says (its sender, its
/// receiver, its value and its call input).
#[derive(PartialEq)]
pub(crate) struct PaymentDecision {
    state: U256,
    tx: Option<(Address, Option<Address>, U256, Vec<u8>)>,
}

impl fmt::Debug for PaymentDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "payment state {}, ", self.state)?;
        match &self.tx {
            Some((from, _, _, input)) => {
                write!(f, "transaction from {:?} with {} input bytes", from, input.len())
            },
            None => f.write_str("transaction unknown"),
        }
    }
}

fn payment_decision(read: &PaymentRead) -> PaymentDecision {
    use alloy::consensus::Transaction as _;

    let tx = read.tx.as_ref().map(|tx| {
        let envelope = tx.inner.inner();
        let value: [u8; 32] = envelope.value().to_be_bytes();
        (
            Address::from_slice(tx.inner.signer().as_slice()),
            envelope.to().map(|to| Address::from_slice(to.as_slice())),
            U256::from_big_endian(&value),
            envelope.input().to_vec(),
        )
    });
    PaymentDecision { state: read.state, tx }
}

/// The payment hash the legacy swap contract stores for a payment (CRD ch.51, status note of 2026-12-19 after R118,
/// item 1): `ripemd160` over the receiver, the sender, the 20 bytes of the secret hash, the token address (zero for
/// the coin itself) and the amount as 32 big-endian bytes, packed without padding, as the contract's `ethPayment`
/// and `erc20Payment` compute it.
pub(crate) fn legacy_stored_payment_hash(
    receiver: Address,
    sender: Address,
    secret_hash: &[u8; 20],
    token: Address,
    amount: U256,
) -> [u8; 20] {
    let mut packed = Vec::with_capacity(20 * 4 + 32);
    packed.extend_from_slice(receiver.as_bytes());
    packed.extend_from_slice(sender.as_bytes());
    packed.extend_from_slice(secret_hash);
    packed.extend_from_slice(token.as_bytes());
    let mut amount_bytes = [0u8; 32];
    amount.to_big_endian(&mut amount_bytes);
    packed.extend_from_slice(&amount_bytes);
    let mut stored = [0u8; 20];
    stored.copy_from_slice(kdf_crypto::ripemd160(&packed).as_slice());
    stored
}

/// Whether a payment is claimed, refunded or not spent, as one node shows it at one block.
#[derive(Debug)]
pub(crate) enum SpendRead {
    /// The contract holds the payment as sent, or does not know it.
    NotSpent,
    /// The receiver claimed the payment in `tx`. `proven` when the claim carries a secret whose hash is the secret
    /// hash of the payment.
    Claimed { tx: Box<SignedEthTx>, proven: bool },
    /// The sender refunded the payment in `tx`.
    Refunded { tx: Box<SignedEthTx> },
    /// The node's own payment is refunded, and the node returned no log of the refund: at the confirmed block the
    /// contract's state is refunded and its stored payment hash is the one this node computes (CRD ch.51, status
    /// note of 2026-12-19 after R118, item 1).
    RefundedWithoutLog,
}

/// What two spend reads are compared on.
///
/// Two refunds agree when both name the same transaction, and a refund without a log agrees with every refund (CRD
/// ch.51, status note of 2026-12-19 after R118, item 2). Every other pair agrees only when it is the same.
#[derive(Debug)]
pub(crate) enum SpendDecision {
    NotSpent,
    ClaimedBy(H256),
    RefundedBy(H256),
    RefundedWithoutLog,
}

/// The equality is not transitive: `RefundedBy(a)` and `RefundedBy(b)` each equal `RefundedWithoutLog`, but not each
/// other. That is fine for the agreement: it compares the answer it takes with each other answer of the attempt, and
/// an attempt has at most two answers (a pair under two hosts, one answer under the trusted or own node), so two
/// refunds with different transactions never meet through a third answer.
impl PartialEq for SpendDecision {
    fn eq(&self, other: &Self) -> bool {
        use SpendDecision::*;
        match (self, other) {
            (NotSpent, NotSpent) => true,
            (ClaimedBy(a), ClaimedBy(b)) | (RefundedBy(a), RefundedBy(b)) => a == b,
            (RefundedBy(_) | RefundedWithoutLog, RefundedBy(_) | RefundedWithoutLog) => true,
            _ => false,
        }
    }
}

fn spend_decision(read: &SpendRead) -> SpendDecision {
    match read {
        SpendRead::NotSpent => SpendDecision::NotSpent,
        SpendRead::Claimed { tx, .. } => SpendDecision::ClaimedBy(tx.tx_hash()),
        SpendRead::Refunded { tx } => SpendDecision::RefundedBy(tx.tx_hash()),
        SpendRead::RefundedWithoutLog => SpendDecision::RefundedWithoutLog,
    }
}

/// What a node's spend read needs to answer a refund without a log (CRD ch.51, status note of 2026-12-19 after
/// R118, items 1 and 2): the payment hash the contract stores for the node's own payment, and the coin's required
/// confirmations.
#[derive(Clone, Copy)]
struct OwnRefundCheck {
    stored_hash: [u8; 20],
    confirmations: u64,
}

/// Whether the node shows the node's own payment `id` as refunded at the confirmed block below `upto`, its own
/// latest block: the coin's required confirmations below it, at least one block (CRD ch.51, status note of
/// 2026-12-19 after R118, item 1). The contract's state there must be refunded and its stored payment hash must be
/// `check.stored_hash`. A read that fails is no answer.
async fn refunded_at_confirmed_block(
    coin: &EthCoin,
    node: &Web3Instance,
    key: &PaymentKey,
    upto: u64,
    check: OwnRefundCheck,
) -> bool {
    let Some(confirmed) = upto.checked_sub(check.confirmations.max(1)) else {
        return false;
    };
    match node.payment_record_at(coin.my_address, key.0, &key.1, confirmed).await {
        Ok((stored_hash, state)) => state == U256::from(_PAYMENT_STATE_REFUNDED) && stored_hash == check.stored_hash,
        Err(e) => {
            debug!(
                "[{}] the payment record at the confirmed block {confirmed} of {} was not read: {e}",
                coin.ticker(),
                node.node_name()
            );
            false
        },
    }
}

/// What two chain times are compared on (CRD ch.51 R100 item 1).
#[derive(Debug, PartialEq)]
enum ChainTime {
    PastTheLock,
    NotPastTheLock,
}

/// The latest block of a node when it answered.
#[derive(Clone, Copy)]
pub(crate) struct TipBlock {
    pub(crate) height: u64,
    /// The block's timestamp, in seconds.
    pub(crate) time: u64,
}

/// What a node shows at its own latest block.
pub(crate) struct AtTip<T> {
    pub(crate) tip: TipBlock,
    pub(crate) read: T,
}

/// A decision with the height it was read at. Two of them are equal when the decisions are; the height is only
/// shown, in the text of an undetermined read.
struct AtHeight<D> {
    decision: D,
    height: u64,
}

impl<D: PartialEq> PartialEq for AtHeight<D> {
    fn eq(&self, other: &Self) -> bool { self.decision == other.decision }
}

impl<D: fmt::Debug> fmt::Debug for AtHeight<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} at block {}", self.decision, self.height)
    }
}

/// The spend read of one node at block `upto`, the node's latest block. The contract's state decides; for a claimed
/// or a refunded payment the node's own logs name the transaction (CRD ch.17, status note of 2026-12-13 after
/// R17.8.3a):
///
/// - The blocks the node answered without the event are kept in the coin's window state, per node and payment, and
///   a read scans only the blocks that record does not hold. The record belongs to the event the state names.
/// - The unscanned blocks between the low end and `upto` are scanned from both ends in turn: the newest window of
///   the highest unscanned run, then the oldest window of the lowest one. A window has at most as many blocks as the
///   window of the node (CRD ch.17, status note of 2026-12-14 after R17.8.2, item 5), which is at most `W` and is
///   read afresh for every window, and is recorded after it was answered without the event.
/// - The low end is the higher of `search_from_block` and 12 blocks below the block of the payment's receipt, as a
///   reorganization can move the payment. When the node returns no receipt, or its receipt read fails, the low end
///   is `search_from_block`. A receipt block the node gave is kept with its record and not read again, until a
///   read scans its whole range without the event.
/// - The kind of a failed request, and a whole range scanned without the event, is kept with the record as the
///   node's last failure, and a read that ends without a failure clears it.
///
/// With `own_refund`, the node's own payment whose state names the refund while its log search ends without the
/// refund's transaction is a refund without a log when the contract shows it refunded at the confirmed block with the
/// stored payment hash of `own_refund` ([`refunded_at_confirmed_block`]; CRD ch.51, status note of 2026-12-19 after
/// R118, item 1). The record of the log search is kept as the search left it.
///
/// # Errors
///
/// A request failed; what the node answered before stays recorded. Or the logs hold no event in the whole range
/// while the state names one; the scanned blocks and the receipt block of the node's record are then cleared, so
/// the next read reads the receipt again and scans the range again, and the record keeps the range of this read and
/// that outcome as the kind of its last failure. Every error after a state that names a claim or a refund carries
/// [`crate::swap_evidence::SHOWN_SPENT`]: the node answered against the send of a refund.
#[allow(clippy::too_many_arguments)]
async fn spend_read_on(
    coin: EthCoin,
    node: Web3Instance,
    key: PaymentKey,
    payment_hash: H256,
    secret_hash: Vec<u8>,
    search_from_block: u64,
    upto: u64,
    own_refund: Option<OwnRefundCheck>,
) -> Result<SpendRead, String> {
    let (swap_contract_address, id) = (key.0, key.1.as_slice());
    let scans = coin.logs_window.clone();
    let name = node.scan_name();
    let failed = |failure: NodeReadFailure| scans.note_node_failure(&name, &key, search_from_block, failure);

    let state = match node
        .payment_state_at(coin.my_address, swap_contract_address, id, upto)
        .await
    {
        Ok(state) => state,
        Err(e) => {
            failed(NodeReadFailure::PaymentState);
            return Err(e);
        },
    };
    let searched = if state == U256::from(PAYMENT_STATE_UNINITIALIZED) || state == U256::from(PAYMENT_STATE_SENT) {
        scans.clear_node_failure(&name, &key);
        return Ok(SpendRead::NotSpent);
    } else if state == U256::from(PAYMENT_STATE_SPENT) {
        SpendEvent::Claim
    } else if state == U256::from(_PAYMENT_STATE_REFUNDED) {
        SpendEvent::Refund
    } else {
        failed(NodeReadFailure::PaymentState);
        return Err(format!("unknown payment state {state}"));
    };
    let by_log = spend_read_by_log_on(
        coin.clone(),
        node.clone(),
        key.clone(),
        payment_hash,
        secret_hash,
        search_from_block,
        upto,
        searched,
    )
    .await;
    match (by_log, own_refund) {
        (Err(e), Some(check)) if searched == SpendEvent::Refund => {
            if refunded_at_confirmed_block(&coin, &node, &key, upto, check).await {
                Ok(SpendRead::RefundedWithoutLog)
            } else {
                Err(e)
            }
        },
        (by_log, _) => by_log,
    }
}

/// The part of [`spend_read_on`] after the contract's state at `upto` named `searched`: the node's logs are searched
/// for that event, and its transaction is the answer.
///
/// # Errors
///
/// As [`spend_read_on`].
#[allow(clippy::too_many_arguments)]
async fn spend_read_by_log_on(
    coin: EthCoin,
    node: Web3Instance,
    key: PaymentKey,
    payment_hash: H256,
    secret_hash: Vec<u8>,
    search_from_block: u64,
    upto: u64,
    searched: SpendEvent,
) -> Result<SpendRead, String> {
    let (swap_contract_address, id) = (key.0, key.1.as_slice());
    let scans = coin.logs_window.clone();
    let name = node.scan_name();
    let failed = |failure: NodeReadFailure| scans.note_node_failure(&name, &key, search_from_block, failure);
    let claimed = searched == SpendEvent::Claim;
    let event = if claimed { "ReceiverSpent" } else { "SenderRefunded" };
    let topic = SWAP_CONTRACT.event(event).map_err(|e| e.to_string())?.signature();

    let kept_receipt = scans.begin_node_scan(&name, &key, searched, search_from_block);
    // A receipt the node does not return and a receipt read that fails both leave the search's start block as the
    // low end, and the read goes on.
    let read_receipt = match kept_receipt {
        Some(_) => None,
        None => node.transaction_block(payment_hash).await.ok().flatten(),
    };
    let floor = match kept_receipt.or(read_receipt) {
        Some(block) => search_from_block.max(block.saturating_sub(REORG_MARGIN_BLOCKS)),
        None => search_from_block,
    };
    scans.set_node_range(&name, &key, read_receipt, floor, upto);

    // What this read has not asked yet: the blocks above `top` and below `bottom` were asked, so no block is asked
    // twice, the newest blocks that are never recorded included.
    let (mut bottom, mut top) = (floor, upto);
    let mut from_top = true;
    let found = loop {
        // Cut by the window of this node, not by `W`.
        let window = scans.next_node_window(&name, &key, (bottom, top), coin.node_logs_window(&name), from_top);
        let Some((from, to)) = window else {
            break None;
        };
        let querier = coin.logs_querier_on(node.web3.clone());
        let logs = match node.swap_logs(querier, topic, swap_contract_address, from, to).await {
            Ok(logs) => logs,
            Err(e) => {
                failed(NodeReadFailure::LogRequest);
                // The state named a claim or a refund: the node is not silent (see `SHOWN_SPENT`).
                return Err(shown_spent(&e));
            },
        };
        if let Some(log) = logs.into_iter().find(|log| log.data.0.get(..32) == Some(id)) {
            break Some(log);
        }
        // Recorded window by window, so a read that its caller drops keeps what was answered. A window in which
        // the event matches is not recorded.
        scans.mark_node_scanned(&name, &key, from, to, upto);
        let moved = if from_top {
            from.checked_sub(1).map(|below| top = below)
        } else {
            to.checked_add(1).map(|above| bottom = above)
        };
        if moved.is_none() {
            break None;
        }
        from_top = !from_top;
    };
    let Some(log) = found else {
        // The logs contradict the state. A node that lagged behind its own tip can have answered a window as empty,
        // so the scanned blocks and the receipt block are cleared and the next read reads the receipt and scans
        // the range again; the record stays.
        scans.note_node_range_without_event(&name, &key, floor, upto);
        return Err(shown_spent(&format!(
            "the swap contract reports the payment as {} at block {upto}, but no {event} log of it is in blocks \
             {floor} to {upto}",
            if claimed { "claimed" } else { "refunded" }
        )));
    };
    let read = async {
        let Some(spend_hash) = log.transaction_hash else {
            return Err(format!("the {event} log of the payment has no transaction hash"));
        };
        let Some(transaction) = node.transaction_by_hash(spend_hash).await? else {
            return Err(format!("the {event} transaction {:02x} is missing", spend_hash));
        };
        let tx = Box::new(signed_tx_from_alloy_tx(transaction)?);
        if !claimed {
            return Ok(SpendRead::Refunded { tx });
        }
        let spent_log = (
            log.topics.first().map(|topic| topic.as_bytes().to_vec()),
            log.data.0.clone(),
        );
        let proven = secret_of_claim_call(&tx.data, &secret_hash)?.is_some()
            || secret_of_spent_logs(&[spent_log], &secret_hash)?.is_some();
        Ok(SpendRead::Claimed { tx, proven })
    }
    .await;
    match &read {
        Ok(_) => scans.clear_node_failure(&name, &key),
        Err(_) => failed(NodeReadFailure::EventTransaction),
    }
    read.map_err(|e| shown_spent(&e))
}

/// The progress text of the log search of nodes asked on their own (CRD ch.39, status note of 2026-12-13 after
/// R39.5.5), over the records of `nodes`, each with the node's name by host and port; `None` without a record.
///
/// The low end the text names is the lowest low end of the nodes, and the tip the highest latest block a node
/// showed. A node that scans from a higher low end of its own (it gave the payment's receipt, another node did not)
/// has that low end named with its count. A node that keeps the kind of a last failure is listed with its count
/// and that kind, so a node whose next read is under way shows how far it got. The text holds block numbers,
/// counts, node names by host and port and fixed words only.
fn spend_scan_progress_text(nodes: &[(String, NodeScanState)]) -> Option<String> {
    let low_end = nodes.iter().map(|(_, state)| state.low_end).min()?;
    let tip = nodes.iter().filter_map(|(_, state)| state.tip).max();
    let mut text = match tip {
        Some(tip) => {
            let blocks = if tip >= low_end { tip - low_end + 1 } else { 0 };
            format!("the event logs of blocks {low_end} to {tip} are searched, {blocks} blocks")
        },
        None => format!("the event logs are searched back to block {low_end}"),
    };
    for (name, state) in nodes {
        text.push_str(&format!("; {name}: {} blocks scanned", state.scanned));
        if state.low_end != low_end {
            text.push_str(&format!(" from block {}", state.low_end));
        }
        if let Some(failure) = state.last_failure {
            text.push_str(&format!(" (last failure: {})", failure.phrase()));
        }
    }
    text.push_str(&format!(
        "; the coin's nodes have to serve event logs back to block {low_end}"
    ));
    Some(text)
}

/// [`EthCoin::agreed_swap_reads`] for a coin that answers `policy`; `tron_family` is whether it is a TRX or TRC20
/// coin, which is checked before the policy.
fn agreed_reads_policy(tron_family: bool, policy: SwapEvidencePolicy) -> Option<SwapEvidencePolicy> {
    if tron_family {
        return None;
    }
    match policy {
        SwapEvidencePolicy::OwnDaemon | SwapEvidencePolicy::NotAdopted => None,
        policy => Some(policy),
    }
}

impl EthCoin {
    /// The policy this coin's legacy swap reads are agreed under (CRD ch.51 R100), or `None` when they are read
    /// as before: a family that has not adopted the rule, and a coin served by the operator's own daemon.
    ///
    /// A TRX or TRC20 coin always gets `None`: TRON reads its swap evidence through its own TRON swap operations,
    /// never through the EVM agreed reads, whatever TRON's adoption state.
    pub(crate) fn agreed_swap_reads(&self) -> Option<SwapEvidencePolicy> {
        agreed_reads_policy(self.is_tron_family(), self.swap_evidence_policy())
    }

    /// The nodes a read under `policy` asks, in their order ([`nodes_to_ask`]): the nodes of the coin that are not left
    /// out, those on hold last (CRD ch.51 R100, status note of 2026-12-16, item 3). Under a trusted node and without
    /// `with_rest` only that node, found as [`agree`] finds it (by its `node_name`): the other nodes could only be
    /// asked for an answer that proves itself, which such a read never has. The trusted node is there also while it is
    /// left out: the read then makes its check first, and is undetermined when the node does not pass (item 4).
    fn evidence_instances(&self, policy: &SwapEvidencePolicy, with_rest: bool) -> Vec<Web3Instance> {
        match policy {
            SwapEvidencePolicy::Trusted { node } => {
                let trusted_name = node_name(node);
                let rest = if with_rest {
                    nodes_to_ask(&self.web3_instances)
                } else {
                    Vec::new()
                };
                with_the_rest(rest, &self.web3_instances, |instance| {
                    instance.node_name() == trusted_name
                })
            },
            _ => nodes_to_ask(&self.web3_instances),
        }
    }

    /// One attempt of a read that each node answers at its own latest block: the node's latest block is read
    /// first, then `read` runs on that node at that block's height. The answers are compared by
    /// [`agree_with_tips`] with the timestamps of the tip blocks, so two nodes more than [`MAX_TIP_GAP_SECS`] apart
    /// leave the attempt undetermined, and an answer that proves itself is taken from any one node.
    async fn agree_at_own_tips<T, D, R, Fut>(
        &self,
        policy: &SwapEvidencePolicy,
        with_rest: bool,
        read: R,
        classify: impl Fn(&T) -> D,
        proves_itself: impl Fn(&T) -> bool,
    ) -> Agreement<AtTip<T>, AtHeight<D>>
    where
        D: PartialEq + fmt::Debug,
        R: Fn(Web3Instance, u64) -> Fut,
        Fut: StdFuture<Output = Result<T, String>>,
    {
        self.agree_at_own_tips_noting(policy, with_rest, read, classify, proves_itself, |_| (), None)
            .await
            .0
    }

    /// [`Self::agree_at_own_tips`] for a read that keeps the kind of a node's failure: `tip_not_read` is called
    /// with each node whose latest block was not read. `toward_send`, when given, is `true` for a decision that
    /// leads toward the send of a refund of the node's own payment (see [`agree_toward_send_and_peers`]). It also
    /// returns the other answers that agreed with the one taken ([`agree_with_tips_and_peers`]).
    #[allow(clippy::too_many_arguments)]
    async fn agree_at_own_tips_noting<T, D, R, Fut>(
        &self,
        policy: &SwapEvidencePolicy,
        with_rest: bool,
        read: R,
        classify: impl Fn(&T) -> D,
        proves_itself: impl Fn(&T) -> bool,
        tip_not_read: impl Fn(&Web3Instance),
        toward_send: Option<&(dyn Fn(&D) -> bool + Sync)>,
    ) -> (Agreement<AtTip<T>, AtHeight<D>>, Vec<AtTip<T>>)
    where
        D: PartialEq + fmt::Debug,
        R: Fn(Web3Instance, u64) -> Fut,
        Fut: StdFuture<Output = Result<T, String>>,
    {
        let instances = self.evidence_instances(policy, with_rest);
        let read = &read;
        let tip_not_read = &tip_not_read;
        let ask = |instance: &Web3Instance| {
            let instance = instance.clone();
            async move {
                let tip = match instance.latest_block().await {
                    Ok(tip) => tip,
                    Err(e) => {
                        tip_not_read(&instance);
                        return Err(e);
                    },
                };
                let read = read(instance, tip.height).await?;
                Ok(AtTip { tip, read })
            }
        };
        let classify = |answer: &AtTip<T>| AtHeight {
            decision: classify(&answer.read),
            height: answer.tip.height,
        };
        let proves_itself = |answer: &AtTip<T>| proves_itself(&answer.read);
        let tip_of = |answer: &AtTip<T>| Some(answer.tip.time);
        match toward_send {
            Some(toward_send) => {
                agree_toward_send_and_peers(
                    policy,
                    &instances,
                    |instance| instance.node_name(),
                    ask,
                    classify,
                    proves_itself,
                    tip_of,
                    MAX_TIP_GAP_SECS,
                    |at: &AtHeight<D>| toward_send(&at.decision),
                )
                .await
            },
            None => {
                agree_with_tips_and_peers(
                    policy,
                    &instances,
                    |instance| instance.node_name(),
                    ask,
                    classify,
                    proves_itself,
                    tip_of,
                    MAX_TIP_GAP_SECS,
                )
                .await
            },
        }
    }

    /// The error text of an undetermined read: the core's text of it ([`Undetermined::to_err_string`], which the
    /// swap engine recognizes by `swap_evidence::is_undetermined`), with the coin, the read, its subject and the
    /// two ways to fix it (CRD ch.51 R100 item 9).
    ///
    /// The text, which names what each node said, is logged at DEBUG every time. The first time a read of `subject`
    /// is undetermined, one WARN line is written as well. It names the kind only: the coin, the read, its subject,
    /// the reason and the two fixes, and no node, since a refund wait's warning carries no node identity
    /// (CRD ch.51 R80, R81).
    fn report_undetermined(&self, read: &str, subject: &str, undetermined: &Undetermined) -> String {
        const FIXES: &str = "To fix it, add a node on another host to the coin's node list or set swap_evidence_node";
        let head = format!(
            "[{}] the {} of {} is undetermined and the step waits",
            self.ticker(),
            read,
            subject
        );
        let text = format!("{head}: {}. {FIXES}", undetermined.to_err_string());
        if first_report(format!("{}:{}:{}", self.ticker(), read, subject)) {
            let kind = Undetermined {
                reason: undetermined.reason,
                per_node: Vec::new(),
            };
            warn!("{head}: {}. {FIXES}", kind.to_err_string());
        }
        debug!("{}", text);
        text
    }

    /// One attempt of the payment-state read: the contract's state of payment `id` and the payment transaction.
    async fn payment_read_once(
        &self,
        policy: &SwapEvidencePolicy,
        swap_contract_address: Address,
        id: &[u8],
        payment_hash: H256,
    ) -> Agreement<AtTip<PaymentRead>, AtHeight<PaymentDecision>> {
        // Nothing can decide this read without two nodes or a trusted one, so no node is asked.
        if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) {
            return Agreement::Undetermined(Undetermined {
                reason: UndeterminedReason::TooFewAnswers,
                per_node: Vec::new(),
            });
        }
        let (from, id) = (self.my_address, id.to_vec());
        self.agree_at_own_tips(
            policy,
            false,
            move |node: Web3Instance, at: u64| {
                let id = id.clone();
                assert_send_future(async move {
                    let state = node.payment_state_at(from, swap_contract_address, &id, at).await?;
                    let tx = node.transaction_by_hash(payment_hash).await?;
                    Ok::<_, String>(PaymentRead { state, tx })
                })
            },
            payment_decision,
            |_| false,
        )
        .await
    }

    /// The counterparty's payment under `policy` (CRD ch.51 R100): the state of payment `id` and the payment
    /// transaction, as two nodes agree on them, each at its own latest block, or as the trusted node shows them.
    ///
    /// The read is repeated until `wait_until` (UNIX seconds) while it is undetermined, and while the nodes agree
    /// that the contract does not know the payment yet. It is made at least once, and no attempt starts at or after
    /// `wait_until`.
    ///
    /// # Errors
    ///
    /// The read is still undetermined at `wait_until`. The text names what each node said.
    pub(crate) async fn agreed_payment_read(
        &self,
        policy: &SwapEvidencePolicy,
        swap_contract_address: Address,
        id: &[u8],
        payment_hash: H256,
        wait_until: u64,
    ) -> Result<PaymentRead, String> {
        loop {
            let attempt = assert_send_future(self.payment_read_once(policy, swap_contract_address, id, payment_hash));
            // What the read answers when the deadline has passed.
            let at_deadline = match attempt.await {
                Agreement::Agreed { answer, .. } => {
                    if answer.read.state != U256::from(PAYMENT_STATE_UNINITIALIZED) {
                        return Ok(answer.read);
                    }
                    Ok(answer.read)
                },
                Agreement::Undetermined(undetermined) => {
                    let subject = format!("payment {}", hex::encode(id));
                    Err(self.report_undetermined("payment state", &subject, &undetermined))
                },
            };
            // The wait never runs past the deadline: it is cut to the time that is left, and the deadline is
            // checked again after it, so no attempt starts at or after `wait_until`.
            let remaining = wait_until.saturating_sub(now_ms() / 1000);
            if remaining == 0 {
                return at_deadline;
            }
            Timer::sleep(PAYMENT_READ_RETRY_S.min(remaining as f64)).await;
            if now_ms() / 1000 >= wait_until {
                return at_deadline;
            }
        }
    }

    /// The `bytes20` secret hash the payment call of `payment_tx` carries (CRD ch.51 R72A).
    fn payment_secret_hash_arg(&self, payment_tx: &SignedEthTx) -> Result<Vec<u8>, String> {
        let (function, index) = match self.coin_type {
            EthCoinType::Eth => ("ethPayment", 2),
            EthCoinType::Erc20 { .. } => ("erc20Payment", 4),
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                return Err("a TRON coin has no legacy EVM payment call".to_owned())
            },
        };
        let function = SWAP_CONTRACT.function(function).map_err(|e| e.to_string())?;
        let Some(args) = payment_tx.data.get(4..) else {
            return Err("the payment's call input is shorter than a selector".to_owned());
        };
        let decoded = function.decode_input(args).map_err(|e| e.to_string())?;
        match decoded.get(index) {
            Some(Token::FixedBytes(secret_hash)) => Ok(secret_hash.clone()),
            other => Err(format!("the payment's secret hash argument is {:?}", other)),
        }
    }

    /// The payment hash the swap contract stores for `payment_tx` when this node sent it, computed as the contract
    /// computes it ([`legacy_stored_payment_hash`]) from the swap's own values: the receiver, the secret hash and the
    /// amount of the payment call, this node's address as the sender, and the coin's token address, zero for the coin
    /// itself (CRD ch.51, status note of 2026-12-19 after R118, item 1). `None` for a payment another address sent.
    ///
    /// # Errors
    ///
    /// The payment's call input does not decode as the coin's payment call.
    pub(crate) fn own_stored_payment_hash(&self, payment_tx: &SignedEthTx) -> Result<Option<[u8; 20]>, String> {
        if payment_tx.sender() != self.my_address {
            return Ok(None);
        }
        // The positions of the receiver, the secret hash and the amount in the payment call; the amount of the coin
        // itself is the value of the transaction.
        let (function, receiver_index, secret_index, amount_index, token) = match self.coin_type {
            EthCoinType::Eth => ("ethPayment", 1, 2, None, Address::zero()),
            EthCoinType::Erc20 { token_addr, .. } => ("erc20Payment", 3, 4, Some(1), token_addr),
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                return Err("a TRON coin has no legacy EVM payment call".to_owned())
            },
        };
        let function = SWAP_CONTRACT.function(function).map_err(|e| e.to_string())?;
        let Some(args) = payment_tx.data.get(4..) else {
            return Err("the payment's call input is shorter than a selector".to_owned());
        };
        let decoded = function.decode_input(args).map_err(|e| e.to_string())?;
        let receiver = match decoded.get(receiver_index) {
            Some(Token::Address(receiver)) => *receiver,
            other => return Err(format!("the payment's receiver argument is {:?}", other)),
        };
        let secret_hash: [u8; 20] = match decoded.get(secret_index) {
            Some(Token::FixedBytes(secret_hash)) => secret_hash
                .as_slice()
                .try_into()
                .map_err(|_| format!("the payment's secret hash argument has {} bytes", secret_hash.len()))?,
            other => return Err(format!("the payment's secret hash argument is {:?}", other)),
        };
        let amount = match amount_index.map(|index| decoded.get(index)) {
            None => payment_tx.value,
            Some(Some(Token::Uint(amount))) => *amount,
            Some(other) => return Err(format!("the payment's amount argument is {:?}", other)),
        };
        Ok(Some(legacy_stored_payment_hash(
            receiver,
            self.my_address,
            &secret_hash,
            token,
            amount,
        )))
    }

    /// One attempt of the spend read of payment `id`. For the node's own payment (`own_payment`) "not spent" leads
    /// toward the send of its refund (see [`agree_toward_send`]).
    ///
    /// For the node's own payment a node whose read ends without an answer while the contract shows the payment as
    /// refunded at the confirmed block, with the stored payment hash of [`Self::own_stored_payment_hash`], answers a
    /// refund without a log (CRD ch.51, status note of 2026-12-19 after R118, items 1 and 2). That answer is not "not
    /// spent", so beside it a single "not spent" is never taken. When the agreed answer is such a refund and another
    /// node that agreed with it returned the refund's log, that log's transaction is the answer.
    async fn spend_read_once(
        &self,
        policy: &SwapEvidencePolicy,
        payment_tx: &SignedEthTx,
        id: &[u8],
        swap_contract_address: Address,
        search_from_block: u64,
        own_payment: bool,
    ) -> Result<Agreement<AtTip<SpendRead>, AtHeight<SpendDecision>>, String> {
        let not_spent = |decision: &SpendDecision| *decision == SpendDecision::NotSpent;
        let secret_hash = self.payment_secret_hash_arg(payment_tx)?;
        let coin = self.clone();
        let key: PaymentKey = (swap_contract_address, id.to_vec());
        let payment_hash = payment_tx.tx_hash();
        // The nodes outside the pair (or beside the trusted node) are passed too: a claim whose secret matches the
        // payment's secret hash proves itself and is taken from any one of them (CRD ch.51 R100). This holds under
        // an `Insufficient` policy too: `agree` then asks the coin's nodes for such a claim only and ignores every
        // other answer, so "not spent" and a claim without the secret stay undetermined.
        let (scans, failed_key) = (self.logs_window.clone(), key.clone());
        let own_refund = self
            .own_stored_payment_hash(payment_tx)?
            .map(|stored_hash| OwnRefundCheck {
                stored_hash,
                confirmations: self.required_confirmations(),
            });
        let (mut agreement, peers) = self
            .agree_at_own_tips_noting(
                policy,
                true,
                move |node: Web3Instance, at: u64| {
                    let (coin, key, secret_hash) = (coin.clone(), key.clone(), secret_hash.clone());
                    assert_send_future(spend_read_on(
                        coin,
                        node,
                        key,
                        payment_hash,
                        secret_hash,
                        search_from_block,
                        at,
                        own_refund,
                    ))
                },
                spend_decision,
                |read| matches!(read, SpendRead::Claimed { proven: true, .. }),
                // The kind of the failure is kept with the node's record of the payment, as the read of the node
                // keeps its own (CRD ch.17, status note of 2026-12-13 after R17.8.3a, item 5).
                move |node: &Web3Instance| {
                    let failure = NodeReadFailure::LatestBlock;
                    scans.note_node_failure(&node.scan_name(), &failed_key, search_from_block, failure)
                },
                own_payment.then_some(&not_spent as &(dyn Fn(&SpendDecision) -> bool + Sync)),
            )
            .await;
        // A refund without a log agrees with a refund of which a node returned the log; that log's transaction is the
        // answer (item 2). It is taken only from the answers that agreed with the one taken: never from a node that
        // was asked only for a claim that proves itself, nor from a node beside the trusted node.
        if let Agreement::Agreed { answer, .. } = &mut agreement {
            if matches!(answer.read, SpendRead::RefundedWithoutLog) {
                let logged = peers.into_iter().find_map(|peer| match peer.read {
                    SpendRead::Refunded { tx } => Some(tx),
                    _ => None,
                });
                if let Some(tx) = logged {
                    answer.read = SpendRead::Refunded { tx };
                }
            }
        }
        Ok(agreement)
    }

    /// What the log search for the spend of the payment with the swap id `id` has done on the nodes it asked on
    /// their own, for the error of the recovery's bound (CRD ch.39, status note of 2026-12-13 after R39.5.5): the
    /// low end of the search and the number of blocks between it and the highest latest block a node showed; for
    /// each node with a record, in the order of the coin's node list and named by host and port only, the number
    /// of blocks it has scanned and, when it keeps one, the kind of its last failure; and that the coin's nodes
    /// have to serve event logs back to the low end. `None` when no node has a record of that payment.
    pub(crate) fn agreed_spend_scan_progress(&self, id: &[u8]) -> Option<String> {
        let records = self.logs_window.node_scans_of(id);
        let nodes: Vec<(String, NodeScanState)> = self
            .web3_instances
            .iter()
            .filter_map(|instance| {
                let scan_name = instance.scan_name();
                records
                    .iter()
                    .find(|(name, _)| *name == scan_name)
                    .map(|(_, state)| (instance.node_name(), *state))
            })
            .collect();
        spend_scan_progress_text(&nodes)
    }

    /// Whether the payment `payment_tx` (swap id `id`) is claimed, refunded or not spent, under `policy`
    /// (CRD ch.51 R100). "Not spent" is answered only when two nodes agree on it, each at its own tip, or the trusted
    /// node says so.
    ///
    /// # Errors
    ///
    /// The read is undetermined: the nodes disagree, too few of them answer, or the trusted node is silent. The
    /// text names what each node said. An undetermined read is never answered as "not spent", except as
    /// [`agree_toward_send`] allows for the node's own payment (`own_payment`).
    pub(crate) async fn agreed_swap_tx_spend(
        &self,
        policy: &SwapEvidencePolicy,
        payment_tx: &SignedEthTx,
        id: &[u8],
        swap_contract_address: Address,
        search_from_block: u64,
        own_payment: bool,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        let attempt = assert_send_future(self.spend_read_once(
            policy,
            payment_tx,
            id,
            swap_contract_address,
            search_from_block,
            own_payment,
        ));
        match attempt.await? {
            Agreement::Agreed { answer, .. } => Ok(match answer.read {
                SpendRead::NotSpent => None,
                SpendRead::Claimed { tx, .. } => Some(FoundSwapTxSpend::Spent(TransactionEnum::from(*tx))),
                SpendRead::Refunded { tx } => Some(FoundSwapTxSpend::Refunded(TransactionEnum::from(*tx))),
                SpendRead::RefundedWithoutLog => Some(FoundSwapTxSpend::RefundedWithoutTx),
            }),
            Agreement::Undetermined(undetermined) => {
                let subject = format!("payment {}", hex::encode(id));
                Err(self.report_undetermined("spend state", &subject, &undetermined))
            },
        }
    }

    /// Waits until the payment `payment_tx` (swap id `id`) is claimed, or `wait_until` (UNIX seconds) passes, under
    /// `policy` (CRD ch.51 R100). Every `poll_every` seconds one attempt of the spend read is made. A claim that
    /// carries the secret of the payment is taken on one node's answer; any other claim needs the agreement. An
    /// undetermined attempt, like "not spent", leaves the wait going to its deadline.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn wait_for_agreed_payment_spend(
        &self,
        policy: &SwapEvidencePolicy,
        payment_tx: &SignedEthTx,
        id: &[u8],
        swap_contract_address: Address,
        wait_until: u64,
        from_block: u64,
        poll_every: f64,
    ) -> Result<TransactionEnum, crate::TransactionErr> {
        loop {
            let attempt = assert_send_future(self.spend_read_once(
                policy,
                payment_tx,
                id,
                swap_contract_address,
                from_block,
                false,
            ));
            // The text of this attempt when it was undetermined.
            let mut undetermined_text = None;
            match attempt.await {
                Ok(Agreement::Agreed {
                    answer:
                        AtTip {
                            read: SpendRead::Claimed { tx, .. },
                            ..
                        },
                    ..
                }) => return Ok(TransactionEnum::from(*tx)),
                Ok(Agreement::Agreed { .. }) => (),
                Ok(Agreement::Undetermined(undetermined)) => {
                    let subject = format!("payment {}", hex::encode(id));
                    undetermined_text = Some(self.report_undetermined("spend state", &subject, &undetermined));
                },
                Err(e) => return TX_PLAIN_ERR!("{}", e),
            }

            if now_ms() / 1000 > wait_until {
                // A wait whose last read was undetermined says so, in the form the swap engine recognizes.
                return match undetermined_text {
                    Some(text) => TX_PLAIN_ERR!(
                        "Waited too long until {} for transaction {:?} to be spent; {}",
                        wait_until,
                        payment_tx,
                        text
                    ),
                    None => TX_PLAIN_ERR!(
                        "Waited too long until {} for transaction {:?} to be spent",
                        wait_until,
                        payment_tx,
                    ),
                };
            }
            Timer::sleep(poll_every).await;
        }
    }

    /// The refund gate under `policy` once the local clock `now` is past `locktime` (CRD ch.51 R100, §51.6E R88):
    /// each node's latest block timestamp is read, and the gate opens when two nodes (or the trusted node) show a
    /// time past the lock, whatever the two times are. Nodes that agree on a time not past the lock leave the gate
    /// closed with a wait of at most `EVM_TIP_RECHECK_MAX_SECS`.
    ///
    /// # Errors
    ///
    /// The read is undetermined. The swap engine recognizes the text, reads the gate again and holds the refund
    /// until the read is determined or the engine's own cap ends the step; the gate is never open on it.
    pub(crate) async fn agreed_refund_gate(
        &self,
        policy: &SwapEvidencePolicy,
        now: u64,
        locktime: u64,
    ) -> Result<CanRefundHtlc, String> {
        let relaxed = crate::one_host_refund::relaxes();
        let outcome = if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) && !relaxed {
            // Nothing can decide this read without two nodes or a trusted one, so no node is asked.
            Self::too_few_nodes()
        } else {
            let instances = self.evidence_instances(policy, false);
            // A time past the lock leads toward the send of the refund.
            let reading = agree_toward_send(
                policy,
                &instances,
                |instance| instance.node_name(),
                |instance| {
                    let instance = instance.clone();
                    assert_send_future(async move { instance.block_timestamp(None).await })
                },
                // Strictly past the lock, as the gate has judged a block timestamp since CRD ch.51 §51.6E R88.
                |timestamp: &u64| {
                    if *timestamp > locktime {
                        ChainTime::PastTheLock
                    } else {
                        ChainTime::NotPastTheLock
                    }
                },
                |_| false,
                |_| None,
                0,
                |chain_time| *chain_time == ChainTime::PastTheLock,
            );
            assert_send_future(reading).await
        };
        match outcome {
            Agreement::Agreed { answer, .. } => Ok(evm_refund_eligibility(now, locktime, Some(answer))),
            Agreement::Undetermined(undetermined) => {
                let subject = format!("lock time {locktime}");
                Err(self.report_undetermined("chain time of the refund gate", &subject, &undetermined))
            },
        }
    }
}

impl EthCoin {
    /// An attempt that no node can decide, for a policy that has too few nodes: no node is asked.
    fn too_few_nodes<T, D>() -> Agreement<T, D> {
        crate::one_host_refund::note_undetermined(UndeterminedReason::TooFewAnswers);
        Agreement::Undetermined(Undetermined {
            reason: UndeterminedReason::TooFewAnswers,
            per_node: Vec::new(),
        })
    }

    /// Whether the version 2 payment `id` is in the state `wanted` of its contract (`spec.getter`), under `policy`
    /// (CRD ch.51 R100): the state is read from two nodes at their own latest blocks, and the answer is whether
    /// it is `wanted`, as two nodes agree on it, or as the trusted node shows it.
    ///
    /// # Errors
    ///
    /// The read is undetermined: the nodes disagree, too few of them answer, or their tips are too far apart. The
    /// text carries the marker of [`crate::swap_evidence::undetermined`]. A read of the state is never answered
    /// as "not in that state" without a determined answer.
    ///
    /// "Not in that state" leads toward the send of the taker's refund of its funding: inside a relaxing scope of
    /// [`crate::one_host_refund`] one such answer, with nothing against it, is taken, also under an `Insufficient`
    /// policy (see [`agree_toward_send_and_peers`]), only from a node that shows the payment in one of its locked
    /// states ([`V2PaymentSpec::locked_states`]). "In that state" is never taken on one answer, and neither is a state
    /// of a payment that does not exist, is spent or is refunded. Two nodes agree on "in that state or not" as before.
    pub(crate) async fn agreed_v2_payment_is(
        &self,
        policy: &SwapEvidencePolicy,
        spec: &V2PaymentSpec,
        id: &[u8],
        wanted: u8,
    ) -> Result<bool, String> {
        let spec = *spec;
        let relaxed = crate::one_host_refund::relaxes();
        let outcome = if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) && !relaxed {
            Self::too_few_nodes()
        } else {
            let (from, id) = (self.my_address, id.to_vec());
            // One answer leads toward the send only from a node that shows the payment locked and not `wanted`.
            let toward_send = |in_state: &WithLocked<bool>| !in_state.decision && in_state.locked;
            assert_send_future(self.agree_at_own_tips_noting(
                policy,
                false,
                move |node: Web3Instance, at: u64| {
                    let id = id.clone();
                    assert_send_future(
                        async move { node.payment_state_v2_at(from, spec.contract, &spec, &id, at).await },
                    )
                },
                |state: &U256| WithLocked {
                    decision: *state == U256::from(wanted),
                    locked: spec.is_locked(*state),
                },
                |_| false,
                |_| (),
                Some(&toward_send),
            ))
            .await
            .0
        };
        match outcome {
            Agreement::Agreed { decision, .. } => Ok(decision.decision.decision),
            Agreement::Undetermined(undetermined) => {
                let subject = format!("payment {}", hex::encode(id));
                Err(self.report_undetermined("payment state", &subject, &undetermined))
            },
        }
    }

    /// One attempt of the spend read of the version 2 payment `id`: each node's contract state at its own latest
    /// block, and for a spent payment the spending transaction. No spend proves itself here, so two nodes must
    /// agree on it, or the trusted node answers alone.
    ///
    /// # Errors
    ///
    /// The read is undetermined, with the marker of [`crate::swap_evidence::undetermined`] in the text.
    ///
    /// No spend leads toward the send of the refund of the node's own payment: inside a relaxing scope of
    /// [`crate::one_host_refund`] one such answer, with nothing against it, is taken, also under an `Insufficient`
    /// policy (see [`agree_toward_send_and_peers`]), only from a node that shows the payment in one of its locked
    /// states ([`V2PaymentSpec::locked_states`]). A spend is never taken on one answer, nor a payment that does not
    /// exist or is refunded, and a node that showed the payment spent and then failed is an answer against the send.
    /// Two nodes agree on the spending transaction, or none, as before.
    async fn agreed_v2_spend_once(
        &self,
        policy: &SwapEvidencePolicy,
        spec: &V2PaymentSpec,
        id: &[u8],
        from_block: u64,
    ) -> Result<Option<SignedEthTx>, String> {
        let spec = *spec;
        let relaxed = crate::one_host_refund::relaxes();
        let outcome = if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) && !relaxed {
            Self::too_few_nodes()
        } else {
            let coin = self.clone();
            let id = id.to_vec();
            // One answer leads toward the send only from a node that shows the payment locked and not spent.
            let toward_send = |spend: &WithLocked<Option<H256>>| spend.decision.is_none() && spend.locked;
            assert_send_future(self.agree_at_own_tips_noting(
                policy,
                false,
                move |node: Web3Instance, at: u64| {
                    assert_send_future(v2_spend_read_on(coin.clone(), node, spec, id.clone(), from_block, at))
                },
                v2_spend_decision,
                |_| false,
                |_| (),
                Some(&toward_send),
            ))
            .await
            .0
        };
        match outcome {
            Agreement::Agreed { answer, .. } => Ok(match answer.read {
                V2SpendRead::NotSpent { .. } => None,
                V2SpendRead::SpentBy { tx } => Some(*tx),
            }),
            Agreement::Undetermined(undetermined) => {
                let subject = format!("payment {}", hex::encode(id));
                Err(self.report_undetermined("spend state", &subject, &undetermined))
            },
        }
    }

    /// Waits for the spend of the version 2 payment `id` to be shown by two nodes (or the trusted node), polling
    /// every `check_every` seconds until `wait_until` (UNIX seconds), under `policy` (CRD ch.51 R100).
    ///
    /// A call whose `wait_until` has not passed asks its nodes at least once. "Timed out" is answered only after a
    /// determined read that showed no spend. An undetermined read ends the call at once with a `Transport` error
    /// whose text carries the marker of [`crate::swap_evidence::undetermined`], and a read that failed is
    /// undetermined; neither is taken for "no spend".
    pub(crate) async fn wait_for_agreed_v2_spend(
        &self,
        policy: &SwapEvidencePolicy,
        spec: &V2PaymentSpec,
        id: &[u8],
        from_block: u64,
        wait_until: u64,
        check_every: f64,
    ) -> MmResult<SignedEthTx, FindPaymentSpendError> {
        loop {
            let now_secs = now_ms() / 1000;
            if now_secs > wait_until {
                return MmError::err(FindPaymentSpendError::Timeout {
                    wait_until,
                    now: now_secs,
                });
            }
            match assert_send_future(self.agreed_v2_spend_once(policy, spec, id, from_block)).await {
                Ok(Some(spend)) => return Ok(spend),
                Ok(None) => (),
                Err(text) => return MmError::err(FindPaymentSpendError::Transport(text)),
            }
            Timer::sleep(check_every).await;
        }
    }

    /// Waits until the transaction `tx` has `required` confirmations as two nodes (or the trusted node) agree, each
    /// read at its own latest block, polling every `check_every` seconds until `wait_until` (UNIX seconds), under
    /// `policy` (CRD ch.51 R100).
    ///
    /// The call asks its nodes at least once. "Waited too long" says that the last read was determined and
    /// showed the transaction as not confirmed; when the last read was undetermined the text carries the marker of
    /// [`crate::swap_evidence::undetermined`] as well. A transaction that is mined and failed is answered with
    /// [`crate::swap_evidence::mined_and_failed`].
    ///
    /// # Errors
    ///
    /// The transaction failed, or the confirmations were not shown in time.
    pub(crate) async fn wait_for_agreed_confirmations(
        &self,
        policy: &SwapEvidencePolicy,
        tx: &SignedEthTx,
        required: u64,
        wait_until: u64,
        check_every: f64,
    ) -> Result<(), String> {
        let hash = tx.tx_hash();
        loop {
            let outcome = if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) {
                Self::too_few_nodes()
            } else {
                assert_send_future(self.agree_at_own_tips(
                    policy,
                    false,
                    move |node: Web3Instance, at: u64| {
                        assert_send_future(confirmation_read_on(node, hash, required, at))
                    },
                    |decision: &ConfirmationDecision| *decision,
                    |_| false,
                ))
                .await
            };
            let mut undetermined_text = None;
            match outcome {
                Agreement::Agreed { answer, .. } => match answer.read {
                    ConfirmationDecision::Confirmed => return Ok(()),
                    ConfirmationDecision::Failed => {
                        // The marker tells a swap step that the transaction is mined and failed, apart from one
                        // that is not confirmed yet.
                        return ERR!(
                            "{} ({} receipt status failed)",
                            crate::swap_evidence::mined_and_failed(&format!("{:02x}", hash)),
                            self.ticker()
                        );
                    },
                    ConfirmationDecision::NotConfirmed => (),
                },
                Agreement::Undetermined(undetermined) => {
                    let subject = format!("transaction {:02x}", hash);
                    undetermined_text = Some(self.report_undetermined("confirmation count", &subject, &undetermined));
                },
            }
            if now_ms() / 1000 > wait_until {
                return match undetermined_text {
                    Some(text) => ERR!(
                        "Waited too long until {} for transaction {:?} confirmation ; {}",
                        wait_until,
                        tx,
                        text
                    ),
                    None => ERR!(
                        "Waited too long until {} for transaction {:?} confirmation ",
                        wait_until,
                        tx
                    ),
                };
            }
            Timer::sleep(check_every).await;
        }
    }
}

/// What the legacy swap contract shows of a payment id, as far as the already-sent question needs it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OwnPaymentState {
    /// The state `Uninitialized`: the contract holds no payment of this id.
    Absent,
    /// Any other state: a payment of this id was mined.
    Present,
}

fn own_payment_state_of(state: &U256) -> OwnPaymentState {
    if *state == U256::from(PAYMENT_STATE_UNINITIALIZED) {
        OwnPaymentState::Absent
    } else {
        OwnPaymentState::Present
    }
}

/// What the read after a failed send needs of the signed transaction the send kept.
#[derive(Clone, Copy)]
pub(crate) struct KeptSend {
    hash: H256,
    /// The account nonce the transaction was signed with.
    nonce: U256,
    /// The signer of the transaction.
    sender: Address,
}

impl KeptSend {
    pub(crate) fn of(tx: &SignedEthTx) -> KeptSend {
        KeptSend {
            hash: tx.tx_hash(),
            nonce: tx.nonce,
            sender: tx.sender(),
        }
    }
}

/// What one node shows of a transaction whose send ended with an error.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FailedSendFate {
    /// The node does not return the transaction, and the sender's transaction count is not above the transaction's
    /// nonce: the nonce is unused, so the transaction can still be mined.
    UnknownNonceUnused,
    /// The node does not return the transaction, and the sender's transaction count is above the transaction's
    /// nonce: another transaction took the nonce, so this one can never be mined.
    UnknownNonceUsed,
    /// The node returns the transaction and has no receipt of it.
    Pending,
    /// The transaction is mined and succeeded.
    Mined,
    /// The transaction is mined and failed.
    MinedFailed,
}

/// What the read of a kept transaction shows when it can decide ([`EthCoin::kept_transaction_read`]). It is the
/// answer of the swap op, [`KeptTransactionState`], with the held transaction told apart: only a transaction that a
/// node returns and that is not mined starts the look for a kept transaction (CRD ch.35, status note of 2026-12-14
/// after R35.1.12, item 1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeptTransactionRead {
    /// A node of the coin returns the transaction and it is not mined.
    HeldNotMined,
    /// The transaction is mined and succeeded.
    MinedSucceeded,
    /// The transaction is mined and failed.
    MinedFailed,
    /// No node of the coin returns the transaction and another transaction has used its nonce.
    Gone,
}

impl KeptTransactionRead {
    /// The answer of the swap op for this read ([`crate::SwapOps::read_kept_transaction`]).
    pub(crate) fn state(self) -> KeptTransactionState {
        match self {
            KeptTransactionRead::HeldNotMined | KeptTransactionRead::MinedSucceeded => KeptTransactionState::Held,
            KeptTransactionRead::MinedFailed => KeptTransactionState::MinedFailed,
            KeptTransactionRead::Gone => KeptTransactionState::Gone,
        }
    }
}

/// The fate of a transaction no node returns, by the sender's transaction `count`: the count is the next unused
/// nonce of the account.
fn unknown_fate(count: U256, nonce: U256) -> FailedSendFate {
    if count > nonce {
        FailedSendFate::UnknownNonceUsed
    } else {
        FailedSendFate::UnknownNonceUnused
    }
}

/// The fate of the transaction `kept` as one node shows it at its block `at`: the transaction by its hash, then its
/// receipt, or, when the node does not return it, the sender's transaction count at `at`.
async fn failed_send_fate_on(node: Web3Instance, kept: KeptSend, at: u64) -> Result<FailedSendFate, String> {
    if node.transaction_by_hash(kept.hash).await?.is_none() {
        let count = node.transaction_count_at(kept.sender, at).await?;
        return Ok(unknown_fate(count, kept.nonce));
    }
    Ok(match node.receipt_facts(kept.hash).await? {
        None => FailedSendFate::Pending,
        Some(facts) if facts.succeeded => FailedSendFate::Mined,
        Some(_) => FailedSendFate::MinedFailed,
    })
}

// The fixed reasons of an own-payment read that cannot decide (CRD ch.51, status note of 2026-11-28 after R29).
const STATE_READ_FAILED: &str = "the read of the payment state failed";
const BLOCK_NUMBER_READ_FAILED: &str = "the read of the block number failed";
const EVENTS_REQUEST_FAILED: &str = "a payment-events request failed";
const EVENT_WITHOUT_HASH: &str = "the node returned a payment event without a transaction hash";
const PAYMENT_TX_READ_FAILED: &str = "the read of the payment transaction failed";
const PAYMENT_TX_NOT_DECODED: &str = "the payment transaction the node returned cannot be decoded";
const EVENT_WITHOUT_TX: &str = "a payment event was found, but the node does not return its transaction";
const STATE_WITHOUT_EVENT: &str = "the swap contract reports a payment for this swap, but no payment event was found";
const FAILED_SEND_READ_FAILED: &str = "the read of the transaction of the failed send failed";
const FAILED_SEND_PENDING: &str = "a node returns the transaction of the failed send, and it is not mined";
const FAILED_SEND_MINED_WITHOUT_STATE: &str =
    "the transaction of the failed send is mined, but the swap contract does not report the payment";
const FAILED_SEND_KNOWN_ELSEWHERE: &str = "another node of the coin returns the transaction of the failed send";
// The swap machine tells this reason from the others ([`crate::swap_evidence::is_failed_send_nonce_unused`]).
use crate::swap_evidence::FAILED_SEND_NONCE_UNUSED;

/// The error of an own-payment read that cannot decide: the marker of [`crate::swap_evidence::undetermined`] with
/// the fixed `reason`, then `detail` (chain data: a block range, a transaction hash; never a node's text).
fn own_payment_undetermined(reason: &str, detail: &str) -> String {
    format!(
        "Undetermined whether the payment was sent: {}{}",
        crate::swap_evidence::undetermined(reason, &[]),
        detail
    )
}

/// The error of a read of a kept transaction that cannot decide (CRD ch.51 §51.6M R141): the marker of
/// [`crate::swap_evidence::undetermined`] with the fixed `reason`, then `detail` (a transaction hash; never a node's
/// text).
fn kept_transaction_undetermined(reason: &str, detail: &str) -> String {
    format!(
        "Undetermined what became of the kept transaction: {}{}",
        crate::swap_evidence::undetermined(reason, &[]),
        detail
    )
}

/// The reads behind the already-sent question of the wallet's own legacy payment (CRD ch.39 §39.11.5A; ch.51, status
/// note of 2026-11-28 after R29). Every answer that cannot decide is an error with the marker of
/// [`crate::swap_evidence::undetermined`]; the text of a node's error is logged at DEBUG and is not part of it.
impl EthCoin {
    /// Logs the node's text of a failed own-payment read at DEBUG; the error the caller returns names the kind only.
    fn debug_own_payment_read(&self, id: &[u8], reason: &str, node_text: &dyn fmt::Display) {
        debug!(
            "[{}] already-sent question of payment {}: {}: {}",
            self.ticker(),
            hex::encode(id),
            reason,
            node_text
        );
    }

    /// Whether the legacy swap contract at `swap_contract_address` holds a payment `id`. Under an agreed policy two
    /// nodes, each at its own latest block, or the trusted node alone, decide; without one the state is read once
    /// through the coin's node failover.
    ///
    /// # Errors
    ///
    /// The read cannot decide: it failed, the nodes disagree, too few of them answer, or the trusted node is silent.
    /// The text carries the marker of [`crate::swap_evidence::undetermined`]. Such a read is never answered as
    /// [`OwnPaymentState::Absent`].
    pub(crate) async fn own_payment_state(
        &self,
        swap_contract_address: Address,
        id: &[u8],
    ) -> Result<OwnPaymentState, String> {
        let Some(policy) = self.agreed_swap_reads() else {
            let read = self.payment_status(swap_contract_address, Token::FixedBytes(id.to_vec()));
            return match read.compat().await {
                Ok(state) => Ok(own_payment_state_of(&state)),
                Err(e) => {
                    self.debug_own_payment_read(id, STATE_READ_FAILED, &e);
                    Err(own_payment_undetermined(STATE_READ_FAILED, ""))
                },
            };
        };
        let relaxed = crate::one_host_refund::relaxes();
        let outcome = if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) && !relaxed {
            Self::too_few_nodes()
        } else {
            let (from, payment_id) = (self.my_address, id.to_vec());
            // A payment present leads toward the send of its refund.
            let present = |state: &OwnPaymentState| *state == OwnPaymentState::Present;
            assert_send_future(self.agree_at_own_tips_noting(
                &policy,
                false,
                move |node: Web3Instance, at: u64| {
                    let payment_id = payment_id.clone();
                    assert_send_future(async move {
                        node.payment_state_at(from, swap_contract_address, &payment_id, at)
                            .await
                    })
                },
                own_payment_state_of,
                |_| false,
                |_| (),
                Some(&present),
            ))
            .await
            .0
        };
        match outcome {
            Agreement::Agreed { decision, .. } => Ok(decision.decision),
            Agreement::Undetermined(undetermined) => {
                let subject = format!("payment {}", hex::encode(id));
                Err(self.report_undetermined("own payment state", &subject, &undetermined))
            },
        }
    }

    /// The transaction of the wallet's own payment `id`, found by its `PaymentSent` event in the blocks from
    /// `from_block` up to the current block (CRD ch.39 R39.11.5A.2, reads 2 to 4), through the coin's node failover.
    /// It is called only after [`EthCoin::own_payment_state`] answered [`OwnPaymentState::Present`], so a search that
    /// does not end with the transaction contradicts the state and cannot decide.
    ///
    /// # Errors
    ///
    /// A read failed, the event has no transaction hash, the node does not return or the coin cannot decode the
    /// event's transaction, or no event is in the range. The text carries the marker of
    /// [`crate::swap_evidence::undetermined`].
    pub(crate) async fn find_own_sent_payment(
        &self,
        swap_contract_address: Address,
        id: &[u8],
        from_block: u64,
    ) -> Result<SignedEthTx, String> {
        use alloy::providers::Provider;

        let search_from_block = from_block;
        let mut current_block = match self.current_block().compat().await {
            Ok(block) => block,
            Err(e) => {
                self.debug_own_payment_read(id, BLOCK_NUMBER_READ_FAILED, &e);
                return Err(own_payment_undetermined(BLOCK_NUMBER_READ_FAILED, ""));
            },
        };
        if current_block < from_block {
            current_block = from_block;
        }
        let mut from_block = from_block;
        loop {
            let to_block = self.log_window_end(from_block, current_block);
            let request = self.payment_sent_events(swap_contract_address, from_block, to_block);
            let events = match request.compat().await {
                Ok(events) => events,
                Err(e) => {
                    self.debug_own_payment_read(id, EVENTS_REQUEST_FAILED, &e);
                    let detail = format!(" (blocks {} to {})", from_block, to_block);
                    return Err(own_payment_undetermined(EVENTS_REQUEST_FAILED, &detail));
                },
            };
            let Some(event) = events.iter().find(|event| event.data.0.get(..32) == Some(id)) else {
                if to_block >= current_block {
                    // CRD ch.39 R39.11.5A.4, D39.11.5A.1 (a): the state said a payment exists, so a search that ends
                    // without the event contradicts the state.
                    let detail = format!(" in blocks {} to {}", search_from_block, current_block);
                    return Err(own_payment_undetermined(STATE_WITHOUT_EVENT, &detail));
                }
                from_block = to_block + 1;
                continue;
            };
            let Some(hash) = event.transaction_hash else {
                let detail = format!(" (blocks {} to {})", from_block, to_block);
                return Err(own_payment_undetermined(EVENT_WITHOUT_HASH, &detail));
            };
            let event_hash = alloy::primitives::B256::from_slice(&hash.0);
            let provider = self.alloy_provider();
            let transaction = match assert_send_future(provider.get_transaction_by_hash(event_hash)).await {
                Ok(transaction) => transaction,
                Err(e) => {
                    self.debug_own_payment_read(id, PAYMENT_TX_READ_FAILED, &e);
                    let detail = format!(" ({:#x})", event_hash);
                    return Err(own_payment_undetermined(PAYMENT_TX_READ_FAILED, &detail));
                },
            };
            return match transaction {
                Some(transaction) => signed_tx_from_alloy_tx(transaction).map_err(|e| {
                    self.debug_own_payment_read(id, PAYMENT_TX_NOT_DECODED, &e);
                    own_payment_undetermined(PAYMENT_TX_NOT_DECODED, &format!(" ({:#x})", event_hash))
                }),
                // CRD ch.39 R39.11.5A.6, D39.11.5A.1 (a): an event without its transaction does not show that no
                // payment exists.
                None => {
                    let detail = format!(" {:#x} (block range {} to {})", event_hash, from_block, to_block);
                    Err(own_payment_undetermined(EVENT_WITHOUT_TX, &detail))
                },
            };
        }
    }

    /// Whether `tx` is the payment call of the swap `id` to the swap contract at `swap_contract_address`
    /// (`ethPayment`, or `erc20Payment` for a token). A send that ended at an earlier transaction, the approval of a
    /// token, kept that transaction, and it is not a payment.
    pub(crate) fn is_own_payment_call(&self, tx: &SignedEthTx, swap_contract_address: Address, id: &[u8]) -> bool {
        let function = match self.coin_type {
            EthCoinType::Eth => "ethPayment",
            EthCoinType::Erc20 { .. } => "erc20Payment",
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => return false,
        };
        let Ok(function) = SWAP_CONTRACT.function(function) else {
            return false;
        };
        if !matches!(&tx.action, Action::Call(to) if *to == swap_contract_address) {
            return false;
        }
        let Some((selector, args)) = tx.data.split_at_checked(4) else {
            return false;
        };
        if selector != function.short_signature() {
            return false;
        }
        match function.decode_input(args) {
            Ok(tokens) => matches!(tokens.first(), Some(Token::FixedBytes(called)) if called.as_slice() == id),
            Err(_) => false,
        }
    }

    /// Answers `Ok(())` when the transaction `kept`, whose send ended with an error, can never pay: it is mined with
    /// a failed status, or no node of the coin returns it and another transaction has used its nonce (the sender's
    /// transaction count is above the nonce `kept` was signed with). A transaction no node returns stays valid while
    /// its nonce is unused, and a node that was not asked may still hold it, so that case is not "can never pay".
    /// The caller has read the contract's state of the payment as [`OwnPaymentState::Absent`] before.
    ///
    /// Under an agreed policy two nodes, each at its own latest block, or the trusted node alone, must show the same
    /// fate; a node that does not return the transaction reads the sender's transaction count at that block. A node
    /// that returns the transaction while it is not mined and failed is taken alone, from any node of the coin: a
    /// returned transaction proves that the node holds it. Without a policy the transaction, its receipt and the
    /// transaction count at the latest block are read once through the coin's node failover.
    ///
    /// On either path, when that read shows the nonce as used, every node of the coin is asked for the transaction
    /// once more, and one that returns it leaves the answer undetermined.
    ///
    /// The state read of the caller and this read are not one moment: when `kept` is mined between them, the state
    /// the caller read is still `Absent` while the nonce is used here. The swap machine covers that by taking "not
    /// sent" only from two answers in a row; the second one reads the state again and finds the payment.
    ///
    /// # Errors
    ///
    /// Everything else, with the marker of [`crate::swap_evidence::undetermined`]: no node returns the transaction
    /// and its nonce is unused, a node returns it and it is not mined, it is mined and succeeded while the state
    /// read before did not show the payment, a read failed, the nodes disagree, too few of them answer, or the
    /// trusted node is silent.
    pub(crate) async fn failed_send_left_no_payment(&self, kept: KeptSend) -> Result<(), String> {
        let transaction = format!(" ({:#x})", kept.hash);
        let fate = self.failed_send_fate(kept, own_payment_undetermined, false).await?;
        match fate {
            FailedSendFate::MinedFailed => Ok(()),
            FailedSendFate::UnknownNonceUsed => {
                if self.any_node_returns(kept.hash).await {
                    return Err(own_payment_undetermined(FAILED_SEND_KNOWN_ELSEWHERE, &transaction));
                }
                Ok(())
            },
            FailedSendFate::UnknownNonceUnused => Err(own_payment_undetermined(FAILED_SEND_NONCE_UNUSED, &transaction)),
            FailedSendFate::Pending => Err(own_payment_undetermined(FAILED_SEND_PENDING, &transaction)),
            FailedSendFate::Mined => Err(own_payment_undetermined(FAILED_SEND_MINED_WITHOUT_STATE, &transaction)),
        }
    }

    /// The fate of the transaction `kept`, whose send ended with an error, as the nodes of the coin show it. Under
    /// an agreed policy two nodes, each at its own latest block, or the trusted node alone, must show the same fate;
    /// a node that returns the transaction while it is not mined and failed is taken alone. Without a policy the
    /// reads go once through the coin's node failover ([`EthCoin::failed_send_fate_by_failover`]).
    ///
    /// # Errors
    ///
    /// A read failed, the nodes disagree, too few of them answer, or the trusted node is silent. The text carries
    /// the marker of [`crate::swap_evidence::undetermined`]; `undetermined` builds the text of a failed read of the
    /// failover path from the fixed reason and the transaction.
    ///
    /// With `unknown_toward_send`, a transaction that no answering node returns and whose nonce is unused leads
    /// toward sending its recorded bytes again (see [`agree_toward_send`]): inside a relaxing scope of
    /// [`crate::one_host_refund`] one answering node is then enough for that fate, also under an `Insufficient`
    /// policy. Any node that returns the transaction still decides alone.
    async fn failed_send_fate(
        &self,
        kept: KeptSend,
        undetermined: fn(&str, &str) -> String,
        unknown_toward_send: bool,
    ) -> Result<FailedSendFate, String> {
        let Some(policy) = self.agreed_swap_reads() else {
            return self.failed_send_fate_by_failover(kept, undetermined).await;
        };
        let relaxed = unknown_toward_send && crate::one_host_refund::relaxes();
        let outcome = if matches!(policy, SwapEvidencePolicy::Insufficient { .. }) && !relaxed {
            Self::too_few_nodes()
        } else {
            let unknown = |fate: &FailedSendFate| *fate == FailedSendFate::UnknownNonceUnused;
            assert_send_future(self.agree_at_own_tips_noting(
                &policy,
                true,
                move |node: Web3Instance, at: u64| assert_send_future(failed_send_fate_on(node, kept, at)),
                |fate: &FailedSendFate| *fate,
                |fate| matches!(fate, FailedSendFate::Pending | FailedSendFate::Mined),
                |_| (),
                unknown_toward_send.then_some(&unknown as &(dyn Fn(&FailedSendFate) -> bool + Sync)),
            ))
            .await
            .0
        };
        match outcome {
            Agreement::Agreed { decision, .. } => Ok(decision.decision),
            Agreement::Undetermined(undetermined) => {
                let subject = format!("transaction {:#x}", kept.hash);
                Err(self.report_undetermined("state of the failed send", &subject, &undetermined))
            },
        }
    }

    /// The signed EVM transaction in `kept_tx` when this coin has the read of a kept transaction for it (CRD ch.51
    /// §51.6M R140): the coin is not of the TRON family, and its own address signed the transaction.
    pub(crate) fn own_kept_transaction<'a>(&self, kept_tx: &'a TransactionEnum) -> Option<&'a SignedEthTx> {
        if self.is_tron_family() {
            return None;
        }
        match kept_tx {
            TransactionEnum::SignedEthTx(tx) if tx.sender() == self.my_address => Some(tx),
            _ => None,
        }
    }

    /// The read of the kept transaction `kept` of a send that ended with an error (CRD ch.51 §51.6M R141; CRD
    /// ch.35, status note of 2026-12-13 after R35.1.12, item 1). It answers for the transaction only and asks no
    /// swap contract for a state:
    ///
    /// - [`KeptTransactionRead::HeldNotMined`]: a node returns the transaction and it is not mined;
    /// - [`KeptTransactionRead::MinedSucceeded`]: it is mined and succeeded;
    /// - [`KeptTransactionRead::MinedFailed`]: it is mined and failed;
    /// - [`KeptTransactionRead::Gone`]: no node of the coin returns it and the signer's transaction count is above
    ///   its nonce. Every node of the coin was asked for the transaction once more before this answer.
    ///
    /// The answer of the swap op is [`KeptTransactionRead::state`]. The first two answers are one answer there;
    /// they are told apart here because only the first starts the look for the kept transaction (CRD ch.35, status
    /// note of 2026-12-14 after R35.1.12, item 1).
    ///
    /// The fates are read as [`EthCoin::failed_send_left_no_payment`] reads them ([`EthCoin::failed_send_fate`]).
    ///
    /// # Errors
    ///
    /// Everything else, with the marker of [`crate::swap_evidence::undetermined`]: no node returns the transaction
    /// and its nonce is unused (the reason [`crate::swap_evidence::is_failed_send_nonce_unused`] recognizes), the
    /// nonce reads as used while a node of the coin returns the transaction, a read failed, the nodes disagree, too
    /// few of them answer, or the trusted node is silent.
    pub(crate) async fn kept_transaction_read(&self, kept: KeptSend) -> Result<KeptTransactionRead, String> {
        let transaction = format!(" ({:#x})", kept.hash);
        // A transaction no answering node knows leads toward sending its recorded bytes again, which is harmless.
        match self.failed_send_fate(kept, kept_transaction_undetermined, true).await? {
            FailedSendFate::Pending => Ok(KeptTransactionRead::HeldNotMined),
            FailedSendFate::Mined => Ok(KeptTransactionRead::MinedSucceeded),
            FailedSendFate::MinedFailed => Ok(KeptTransactionRead::MinedFailed),
            FailedSendFate::UnknownNonceUsed => {
                if self.any_node_returns(kept.hash).await {
                    return Err(kept_transaction_undetermined(FAILED_SEND_KNOWN_ELSEWHERE, &transaction));
                }
                Ok(KeptTransactionRead::Gone)
            },
            FailedSendFate::UnknownNonceUnused => {
                Err(kept_transaction_undetermined(FAILED_SEND_NONCE_UNUSED, &transaction))
            },
        }
    }

    /// The fate of the transaction `kept` read once through the coin's node failover; the sender's transaction count
    /// is read at the latest block. `undetermined` builds the error of a failed read.
    async fn failed_send_fate_by_failover(
        &self,
        kept: KeptSend,
        undetermined: fn(&str, &str) -> String,
    ) -> Result<FailedSendFate, String> {
        use alloy::providers::Provider;

        let hash = kept.hash;
        let failed = |e: &dyn fmt::Display| {
            debug!("[{}] {} ({:#x}): {}", self.ticker(), FAILED_SEND_READ_FAILED, hash, e);
            undetermined(FAILED_SEND_READ_FAILED, &format!(" ({:#x})", hash))
        };
        let provider = self.alloy_provider();
        let alloy_hash = alloy::primitives::B256::from_slice(&hash.0);
        match assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await {
            Ok(Some(_)) => (),
            Ok(None) => {
                let count = provider
                    .client()
                    .request::<_, U256>("eth_getTransactionCount", (kept.sender, BlockNumber::Latest));
                return match assert_send_future(count).await {
                    Ok(count) => Ok(unknown_fate(count, kept.nonce)),
                    Err(e) => Err(failed(&e)),
                };
            },
            Err(e) => return Err(failed(&e)),
        }
        match assert_send_future(provider.get_transaction_receipt(alloy_hash)).await {
            Ok(None) => Ok(FailedSendFate::Pending),
            Ok(Some(receipt)) if receipt.inner.status() => Ok(FailedSendFate::Mined),
            Ok(Some(_)) => Ok(FailedSendFate::MinedFailed),
            Err(e) => Err(failed(&e)),
        }
    }

    /// Whether any node of the coin returns the transaction `hash`: every node that is not left out is asked at the
    /// same time, each on its own, and one that returns the transaction is enough. A node that does not answer, or
    /// does not return the transaction, says nothing. The ended hold of a node does not delay it (CRD ch.35, status
    /// note of 2026-12-16 after T35.47, item (g)).
    pub(crate) async fn any_node_returns(&self, hash: H256) -> bool {
        let asking = nodes_to_ask(&self.web3_instances)
            .into_iter()
            .map(|instance| instance.without_check_first())
            .map(|instance| assert_send_future(async move { instance.transaction_by_hash(hash).await }));
        join_all(asking)
            .await
            .into_iter()
            .any(|answer| matches!(answer, Ok(Some(_))))
    }
}

#[cfg(test)]
mod agreed_reads_policy_tests {
    use super::*;

    /// A TRX or TRC20 coin never takes the EVM agreed reads, also when it answers an adopted policy.
    #[test]
    fn a_tron_family_coin_never_takes_the_evm_agreed_reads() {
        let policies = [
            SwapEvidencePolicy::TwoNodes {
                hosts: vec!["a.example".to_owned(), "b.example".to_owned()],
            },
            SwapEvidencePolicy::Trusted {
                node: "https://a.example".to_owned(),
            },
            SwapEvidencePolicy::Insufficient { hosts: 1 },
        ];
        for policy in policies {
            assert_eq!(agreed_reads_policy(true, policy.clone()), None);
            assert_eq!(agreed_reads_policy(false, policy.clone()), Some(policy));
        }
        assert_eq!(agreed_reads_policy(false, SwapEvidencePolicy::NotAdopted), None);
        assert_eq!(agreed_reads_policy(false, SwapEvidencePolicy::OwnDaemon), None);
    }
}
