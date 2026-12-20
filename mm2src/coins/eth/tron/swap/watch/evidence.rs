//! Evidence reads of the watch side (CRD ch.51 R100, ch.21 D21.B8): the solidified chain time and the solidified
//! `payments(id)` record, asked of each distinct node of the coin's node list on its own, and the agreement of
//! their answers. The already-sent read of our own payment (ch.21 §21.11D) asks the same agreement of `payments(id)`
//! at each node's head, and the readiness probe asks one node for its solidified head block.
//!
//! The receipt of a transaction is read the same way (CRD ch.51 R100, ch.21 R21.B5): each node's receipt, and for a
//! success that node's solidified head block. A transaction is at depth N when the nodes agree on its receipt, a
//! success in block b, and the lower of their solidified heads h gives h − b + 1 ≥ N; depth 1 means solidified.
//!
//! # Invariants
//!
//! - An answer is the answer of one named node: no failover stands in for a node that does not answer.
//! - The agreement is [`crate::swap_evidence::agree`]'s: this module supplies only what is asked of a node
//!   ([`read_node`]) and the decision an answer falls into. The distinct-host and no-outvoting rules, the trusted
//!   node and the "fewer than two answers" outcome are the engine's. No error is ever mapped to a state.

use super::REVEALING_CLAIM_LOCK_MARGIN_SECS;
use crate::eth::tron::api::{GetNowBlockResponse, TransactionInfoResponse, TriggerConstantContractResponse,
                            TriggerConstantDataRequest, TronApiClient, TronApiError, TxByIdRequest};
use crate::eth::tron::swap::{decode_payments_output, encode_payments_query, PaymentRecord, PaymentState, TronSwapError};
use crate::eth::tron::TronAddress;
use crate::swap_evidence::{self, node_name, Agreement, SwapEvidencePolicy, Undetermined, UndeterminedReason};
use common::log::debug;
use serde::Serialize;
use std::sync::{Mutex, PoisonError};

/// The solidified head block of a node (CRD ch.21 D21.B8: only blocks the super-representative majority confirmed).
const SOLIDITY_NOW_BLOCK: &str = "/walletsolidity/getnowblock";
/// The constant-contract call on solidified state.
const SOLIDITY_TRIGGER: &str = "/walletsolidity/triggerconstantcontract";
/// The head block of a node, solidified or not: the already-sent read of our own payment reads at the head, so a
/// payment in the latest block reads as sent (CRD ch.21 §21.11D).
const HEAD_NOW_BLOCK: &str = "/wallet/getnowblock";
/// The constant-contract call on the state of the head block.
const HEAD_TRIGGER: &str = "/wallet/triggerconstantcontract";
/// The receipt of a transaction: its block and its execution result.
const TX_INFO: &str = "/wallet/gettransactioninfobyid";

#[derive(Serialize)]
struct Empty {}

/// What one node answered: its solidified head time in seconds and the solidified payment record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::eth::tron::swap) struct SolidifiedRead {
    pub chain_time_s: u64,
    pub record: PaymentRecord,
}

fn check_head(block: &GetNowBlockResponse) -> Result<(), TronApiError> {
    if block.block_header.raw_data.timestamp > 0 {
        Ok(())
    } else {
        Err(TronApiError::InvalidResponse(
            "getnowblock answer has a non-positive timestamp".to_owned(),
        ))
    }
}

fn check_read(answer: &TriggerConstantContractResponse) -> Result<(), TronApiError> {
    match answer.constant_result.as_ref().and_then(|results| results.first()) {
        Some(first) if !first.is_empty() && hex::decode(first).is_ok() => Ok(()),
        _ => Err(TronApiError::InvalidResponse(
            "constant_result is absent, empty or not hex".to_owned(),
        )),
    }
}

/// The payment record a `payments(id)` answer carries.
///
/// # Errors
///
/// [`TronSwapError::Node`] for an answer without a result, and the errors of [`decode_payments_output`].
pub(in crate::eth::tron::swap) fn record_of(
    answer: &TriggerConstantContractResponse,
) -> Result<PaymentRecord, TronSwapError> {
    let bad = |reason: &str| TronSwapError::Node(TronApiError::InvalidResponse(reason.to_owned()));
    let first = answer
        .constant_result
        .as_ref()
        .and_then(|results| results.first())
        .ok_or_else(|| bad("the payments answer carries no result"))?;
    let bytes = hex::decode(first).map_err(|_| bad("the payments answer is not hex"))?;
    decode_payments_output(&bytes)
}

/// What one node answered at its head: the time of its head block, in milliseconds, and the payment record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::eth::tron::swap) struct HeadRead {
    pub head_time_ms: i64,
    pub record: PaymentRecord,
}

/// The read of one node at its head: the head block first, then `payments(id)`. The record is read on a head no
/// older than the block whose time is returned, so a payment in a block up to that time shows in it.
async fn read_node_at_head(
    api: &TronApiClient,
    index: usize,
    owner: &TronAddress,
    contract: &TronAddress,
    id: &[u8; 32],
) -> Result<HeadRead, TronSwapError> {
    let head: GetNowBlockResponse = api
        .post_to_node(index, HEAD_NOW_BLOCK, &Empty {}, check_head)
        .await
        .map_err(TronSwapError::Node)?;
    let request = TriggerConstantDataRequest {
        owner_address: owner.to_base58(),
        contract_address: contract.to_base58(),
        data: hex::encode(encode_payments_query(id)?),
        call_value: 0,
        visible: true,
    };
    let answer: TriggerConstantContractResponse = api
        .post_to_node(index, HEAD_TRIGGER, &request, check_read)
        .await
        .map_err(TronSwapError::Node)?;
    Ok(HeadRead {
        head_time_ms: head.block_header.raw_data.timestamp,
        record: record_of(&answer)?,
    })
}

/// The readiness probe of one node (CRD ch.51 R100, the readiness check before a swap starts): its solidified head
/// block, asked of the node `index` alone and bounded by `bound_s`, the probe bound the readiness check passes.
pub(crate) async fn solidified_head_answers(api: &TronApiClient, index: usize, bound_s: f64) -> bool {
    api.post_to_node_within::<_, GetNowBlockResponse>(index, SOLIDITY_NOW_BLOCK, &Empty {}, check_head, bound_s)
        .await
        .is_ok()
}

/// The read of one node: its solidified head time and its solidified `payments(id)`.
async fn read_node(
    api: &TronApiClient,
    index: usize,
    owner: &TronAddress,
    contract: &TronAddress,
    id: &[u8; 32],
) -> Result<SolidifiedRead, TronSwapError> {
    let head: GetNowBlockResponse = api
        .post_to_node(index, SOLIDITY_NOW_BLOCK, &Empty {}, check_head)
        .await
        .map_err(TronSwapError::Node)?;
    let chain_time_s = u64::try_from(head.block_header.raw_data.timestamp / 1000).map_err(|_| {
        TronSwapError::Node(TronApiError::InvalidResponse(
            "getnowblock answer has a negative time".to_owned(),
        ))
    })?;
    let request = TriggerConstantDataRequest {
        owner_address: owner.to_base58(),
        contract_address: contract.to_base58(),
        data: hex::encode(encode_payments_query(id)?),
        call_value: 0,
        visible: true,
    };
    let answer: TriggerConstantContractResponse = api
        .post_to_node(index, SOLIDITY_TRIGGER, &request, check_read)
        .await
        .map_err(TronSwapError::Node)?;
    Ok(SolidifiedRead {
        chain_time_s,
        record: record_of(&answer)?,
    })
}

/// The error of an undetermined evidence read: the step waits. Its text is the core's text for the read
/// ([`Undetermined::to_err_string`]: the marker, the reason and what each node said, nodes named as `host[:port]`),
/// unchanged and first, so the swap engine's `is_undetermined` recognizes it (CRD ch.51 R100 item 9, ch.21
/// R21.11D.1), followed by the fix for the reason. The engine warns once per step; the per-node answers stay at DEBUG.
fn undetermined(why: Undetermined) -> TronSwapError {
    debug!("{why}");
    let fix = match why.reason {
        UndeterminedReason::TrustedNodeSilent => {
            "the node named by swap_evidence_node did not answer; check that node, or remove swap_evidence_node to \
             use two nodes on distinct hosts"
        },
        UndeterminedReason::TooFewAnswers | UndeterminedReason::Disagree | UndeterminedReason::TipGap => {
            "two TRON nodes on distinct hosts must agree; add a node on another host to the coin's node list or set \
             swap_evidence_node to the node to trust"
        },
    };
    TronSwapError::Undetermined(format!("{}: {fix}", why.to_err_string()))
}

/// The answer the nodes of the policy agree on, by the decision `classify` reduces each answer to (CRD ch.51 R100
/// item 1: each answer on its own satisfies the step's condition). `ask` reads the node at an index. `toward_send`,
/// when given, is `true` for a decision that leads toward the send of a refund of the node's own payment (see
/// [`swap_evidence::agree_toward_send`]).
///
/// # Errors
///
/// [`TronSwapError::Undetermined`], whose text carries the core's marker and names the fix.
async fn agreed_answer<A, K, Fut>(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    ask: impl Fn(usize) -> Fut,
    classify: impl Fn(&A) -> K,
    toward_send: Option<&(dyn Fn(&K) -> bool + Sync)>,
) -> Result<A, TronSwapError>
where
    K: PartialEq + std::fmt::Debug,
    Fut: std::future::Future<Output = Result<A, TronSwapError>>,
{
    let nodes = api.node_urls();
    let ask = |url: &String| {
        let pending = api.index_of_url(url).map(&ask);
        async move {
            match pending {
                Some(pending) => pending.await.map_err(|e| e.to_string()),
                None => Err("no such node".to_owned()),
            }
        }
    };
    // A solidified read never proves itself.
    let agreement = match toward_send {
        Some(toward_send) => {
            swap_evidence::agree_toward_send(
                policy,
                &nodes,
                |url: &String| node_name(url),
                ask,
                classify,
                |_| false,
                |_| None,
                0,
                toward_send,
            )
            .await
        },
        None => swap_evidence::agree(policy, &nodes, |url: &String| node_name(url), ask, classify, |_| false).await,
    };
    match agreement {
        Agreement::Agreed { answer, .. } => Ok(answer),
        Agreement::Undetermined(why) => Err(undetermined(why)),
    }
}

/// The payment record the nodes agree on: the same state, the same stored hash and the same lock time.
pub(in crate::eth::tron::swap) async fn agreed_payment(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    owner: &TronAddress,
    contract: &TronAddress,
    id: &[u8; 32],
) -> Result<PaymentRecord, TronSwapError> {
    let read = agreed_answer(
        api,
        policy,
        |index| read_node(api, index, owner, contract, id),
        |read: &SolidifiedRead| (read.record.state, read.record.payment_hash, read.record.lock_time),
        None,
    )
    .await?;
    Ok(read.record)
}

/// The payment state the nodes agree on. For the node's own payment (`own_payment`) `PaymentSent` leads toward the
/// send of its refund (see [`swap_evidence::agree_toward_send`]).
pub(in crate::eth::tron::swap) async fn agreed_state(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    owner: &TronAddress,
    contract: &TronAddress,
    id: &[u8; 32],
    own_payment: bool,
) -> Result<PaymentState, TronSwapError> {
    let sent = |state: &PaymentState| *state == PaymentState::PaymentSent;
    let read = agreed_answer(
        api,
        policy,
        |index| read_node(api, index, owner, contract, id),
        |read: &SolidifiedRead| read.record.state,
        own_payment.then_some(&sent as &(dyn Fn(&PaymentState) -> bool + Sync)),
    )
    .await?;
    Ok(read.record.state)
}

/// The payment record of the swap `id` the nodes agree on at their heads, for the already-sent read of our own
/// payment (CRD ch.51 R100, ch.21 §21.11D). The nodes must agree on the state and the stored payment hash, and on an
/// uninitialized record also on `gate_open` of their head time: whether it is past the latest expiration a payment
/// transaction of the swap may carry, plus the grace. The answer is the first agreeing node's. A payment held as
/// `PaymentSent` leads toward the send of its refund (see [`swap_evidence::agree_toward_send`]).
///
/// # Errors
///
/// [`TronSwapError::Undetermined`], whose text carries the core's marker, when the nodes of the policy do not agree.
pub(in crate::eth::tron::swap) async fn agreed_head_payment(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    owner: &TronAddress,
    contract: &TronAddress,
    id: &[u8; 32],
    gate_open: impl Fn(i64) -> bool,
) -> Result<HeadRead, TronSwapError> {
    agreed_answer(
        api,
        policy,
        |index| read_node_at_head(api, index, owner, contract, id),
        |read: &HeadRead| {
            let uninitialized = read.record.state == PaymentState::Uninitialized;
            (
                read.record.state,
                read.record.payment_hash,
                uninitialized.then(|| gate_open(read.head_time_ms)),
            )
        },
        Some(&|decision: &(PaymentState, [u8; 32], Option<bool>)| decision.0 == PaymentState::PaymentSent),
    )
    .await
}

/// The solidified head time of one node, in seconds.
async fn head_time_of_node(api: &TronApiClient, index: usize) -> Result<u64, TronSwapError> {
    let head: GetNowBlockResponse = api
        .post_to_node(index, SOLIDITY_NOW_BLOCK, &Empty {}, check_head)
        .await
        .map_err(TronSwapError::Node)?;
    u64::try_from(head.block_header.raw_data.timestamp / 1000).map_err(|_| {
        TronSwapError::Node(TronApiError::InvalidResponse(
            "getnowblock answer has a negative time".to_owned(),
        ))
    })
}

/// The solidified head time, in seconds, of the nodes that agree on whether it is at or past `lock_time` (the
/// refund gate's read: CRD ch.51 R88, R100 item 1). A time at or past the lock leads toward the send of the refund
/// (see [`swap_evidence::agree_toward_send`]).
pub(in crate::eth::tron::swap) async fn agreed_chain_time(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    lock_time: u64,
) -> Result<u64, TronSwapError> {
    agreed_answer(
        api,
        policy,
        |index| head_time_of_node(api, index),
        |time: &u64| *time >= lock_time,
        Some(&|past: &bool| *past),
    )
    .await
}

/// The read of the claim that reveals the secret: the nodes must agree on the payment state and on whether the
/// solidified chain time plus [`REVEALING_CLAIM_LOCK_MARGIN_SECS`] is below the stored lock time. The answer carries
/// both the chain time and the record.
pub(in crate::eth::tron::swap) async fn agreed_claim_read(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    owner: &TronAddress,
    contract: &TronAddress,
    id: &[u8; 32],
) -> Result<SolidifiedRead, TronSwapError> {
    agreed_answer(
        api,
        policy,
        |index| read_node(api, index, owner, contract, id),
        |read: &SolidifiedRead| {
            (
                read.record.state,
                read.chain_time_s.saturating_add(REVEALING_CLAIM_LOCK_MARGIN_SECS) < read.record.lock_time,
            )
        },
        None,
    )
    .await
}

/// What one node holds of the receipt of a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::eth::tron::swap) enum Receipt {
    /// The node has the transaction in no block.
    NotInBlock,
    /// In `block`, executed with success.
    Success { block: u64 },
    /// In `block`, and its execution did not succeed: the result as the node names it.
    Failed { block: u64, result: String },
}

/// The receipt `info` describes. `contract_call` says whether an execution result is required: a contract call
/// whose receipt carries none did not succeed.
fn receipt_of(info: &TransactionInfoResponse, contract_call: bool) -> Receipt {
    let Some(block) = info.block_number else {
        return Receipt::NotInBlock;
    };
    match info.receipt.as_ref().and_then(|receipt| receipt.result.as_deref()) {
        Some("SUCCESS") => Receipt::Success { block },
        Some(other) => Receipt::Failed {
            block,
            result: other.to_owned(),
        },
        None if contract_call => Receipt::Failed {
            block,
            result: "the receipt carries no execution result".to_owned(),
        },
        None => Receipt::Success { block },
    }
}

/// The receipt of `txid` as the node `index` alone holds it.
async fn info_of_node(api: &TronApiClient, index: usize, txid: &str) -> Result<TransactionInfoResponse, TronSwapError> {
    let request = TxByIdRequest { value: txid.to_owned() };
    api.post_to_node(index, TX_INFO, &request, |_| Ok(()))
        .await
        .map_err(TronSwapError::Node)
}

/// The number of the solidified head block of the node `index`.
async fn solidified_number_of_node(api: &TronApiClient, index: usize) -> Result<u64, TronSwapError> {
    let head: GetNowBlockResponse = api
        .post_to_node(index, SOLIDITY_NOW_BLOCK, &Empty {}, check_head)
        .await
        .map_err(TronSwapError::Node)?;
    Ok(head.block_header.raw_data.number)
}

/// What the agreed receipt of a transaction says (CRD ch.51 R100, ch.21 R21.B5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::eth::tron::swap) enum AgreedReceipt {
    /// The nodes agree the transaction is in no block.
    NotInBlock,
    /// The nodes agree on a success in `block`, which the lower of their solidified heads does not yet put at the
    /// depth asked.
    Shallow { block: u64 },
    /// The nodes agree on a success in `block`, at the depth asked.
    Deep { block: u64 },
    /// The nodes agree the transaction did not succeed in `block`, which is above the lower of their solidified
    /// heads: the block can still be replaced, so the failure is not yet final.
    ShallowFailure { block: u64 },
    /// The nodes agree the transaction was mined and did not succeed, in a block at or below the lower of their
    /// solidified heads.
    Failed { result: String },
}

/// Whether a receipt in `block` is at depth `confirmations` under the solidified head `head`: `head − block + 1 ≥
/// confirmations`, and never while the block is above the head (it is not solidified then).
fn at_depth(head: u64, block: u64, confirmations: u64) -> bool {
    head.checked_sub(block)
        .is_some_and(|below| below.saturating_add(1) >= confirmations)
}

/// The receipt of `txid` the nodes of the policy agree on, and its depth (CRD ch.51 R100, ch.21 R21.B5). Each node is
/// asked for its receipt and, for a receipt in a block, for its solidified head block. The nodes must agree on the receipt: the
/// same success in the same block, the same failed result in the same block, or no block on both. The depth of an
/// agreed success counts on the lower of the agreeing nodes' solidified heads, so one node that is behind holds the
/// answer at [`AgreedReceipt::Shallow`]. An agreed failure is final only once its block is at or below the same lower
/// head (depth 1); until then the answer is [`AgreedReceipt::ShallowFailure`], which every caller reads as "not
/// yet". `contract_call` says whether an execution result is required.
///
/// # Errors
///
/// [`TronSwapError::Undetermined`], whose text carries the core's marker, when a node fails or the nodes disagree on
/// the receipt.
pub(in crate::eth::tron::swap) async fn agreed_receipt(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    txid: &str,
    contract_call: bool,
    confirmations: u64,
) -> Result<AgreedReceipt, TronSwapError> {
    // The solidified head of every node whose answer `agree` counted. `agree` hands back one answer, and the depth
    // counts on the lower head of the agreeing nodes. A head is kept only with a complete answer: in an agreed read
    // the complete answers are exactly the ones the agreement compared.
    let heads: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let heads_ref = &heads;
    let receipt = agreed_answer(
        api,
        policy,
        |index| async move {
            let receipt = receipt_of(&info_of_node(api, index, txid).await?, contract_call);
            if let Receipt::Success { .. } | Receipt::Failed { .. } = receipt {
                let head = solidified_number_of_node(api, index).await?;
                heads_ref.lock().unwrap_or_else(PoisonError::into_inner).push(head);
            }
            Ok(receipt)
        },
        |receipt: &Receipt| receipt.clone(),
        // A receipt concludes (a confirmed or a failed transaction): it is never taken from one host's answer.
        None,
    )
    .await?;
    let lower = heads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .min()
        .copied();
    // One depth rule for both outcomes: a success counts at the depth asked, a failure once it is solidified.
    let solidified_at = |block: u64, depth: u64| lower.is_some_and(|head| at_depth(head, block, depth));
    Ok(match receipt {
        Receipt::NotInBlock => AgreedReceipt::NotInBlock,
        Receipt::Failed { block, result } => {
            if solidified_at(block, 1) {
                AgreedReceipt::Failed { result }
            } else {
                AgreedReceipt::ShallowFailure { block }
            }
        },
        Receipt::Success { block } => {
            if solidified_at(block, confirmations) {
                AgreedReceipt::Deep { block }
            } else {
                AgreedReceipt::Shallow { block }
            }
        },
    })
}

/// The receipt of `txid` the nodes of the policy agree on, with the facts `facts` reads from each node's receipt
/// (CRD ch.51 R100): the nodes must agree on both. The facts are compared by value and printed only through their
/// `Debug` form, which must carry no secret.
///
/// # Errors
///
/// [`TronSwapError::Undetermined`], whose text carries the core's marker, when a node fails or the nodes disagree.
pub(in crate::eth::tron::swap) async fn agreed_receipt_facts<K>(
    api: &TronApiClient,
    policy: &SwapEvidencePolicy,
    txid: &str,
    contract_call: bool,
    facts: impl Fn(&TransactionInfoResponse) -> K,
) -> Result<(Receipt, K), TronSwapError>
where
    K: Clone + PartialEq + std::fmt::Debug,
{
    let facts = &facts;
    agreed_answer(
        api,
        policy,
        |index| async move {
            let info = info_of_node(api, index, txid).await?;
            Ok((receipt_of(&info, contract_call), facts(&info)))
        },
        |answer: &(Receipt, K)| answer.clone(),
        None,
    )
    .await
}
