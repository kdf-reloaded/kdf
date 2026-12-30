// utxo_swap_agreement — the swap chain reads of an Electrum-backed UTXO, QTUM or BCH coin, judged by the R100
// agreement helper (CRD ch.51 §51.6G). A coin served by its own daemon, and a coin whose family has not adopted
// R100, read as before (one node).

use super::*;
use crate::swap_evidence::{agree, agree_toward_send, is_shown_spent, node_name, shown_spent, Agreement, ReadyMode,
                           ReadyRun, SwapEvidencePolicy};
use crate::utxo::header_layout_fallback::{HeaderLayoutFallback, HeaderReadPolicy};
use crate::utxo::rpc_clients::{ElectrumClient, SpentOutputInfo};

/// The servers of an Electrum client a read is agreed on, in the pool's own preference order.
pub(crate) struct EvidenceNodes {
    pub(crate) client: ElectrumClient,
    pub(crate) nodes: Vec<String>,
    /// The most blocks two servers' tips may differ by for their median time past to be compared: the pool's own
    /// tolerance for the coin (CRD ch.51 R100), the figure that also judges a server up to date.
    pub(crate) tip_gap: u64,
}

/// The servers to ask under `policy`, or `None` when the read goes the single-node way: a coin without an
/// Electrum client (own daemon, lightwalletd) and a policy that is not adopted or is the own daemon's.
pub(crate) fn evidence_nodes(coin: &UtxoCoinFields, policy: &SwapEvidencePolicy) -> Option<EvidenceNodes> {
    if matches!(policy, SwapEvidencePolicy::NotAdopted | SwapEvidencePolicy::OwnDaemon) {
        return None;
    }
    match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => Some(EvidenceNodes {
            nodes: client.server_addrs(),
            tip_gap: client.tolerance_blocks(),
            client: client.clone(),
        }),
        _ => None,
    }
}

/// The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under CRD ch.51 R100) of an
/// Electrum-backed or daemon-backed UTXO, QTUM or BCH coin under its effective `policy`. Over Electrum the servers are
/// judged by [`ElectrumClient::swap_evidence_ready`]; a coin read through the operator's own daemon is ready while the
/// daemon answers `getblockcount` within the probe timeout (asked in a series of attempts, at most once per window).
/// Then the chain time must be readable ([`chain_time_ready`]). A coin whose family has not adopted R100 is ready.
/// `mode` is who asks ([`ReadyMode`]).
///
/// # Errors
///
/// The text of [`crate::swap_evidence::not_ready_text`], which names the coin and the kind only.
pub(crate) async fn swap_evidence_ready(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    mode: ReadyMode,
) -> Result<(), String> {
    swap_evidence_ready_as(&coin.conf.ticker, &coin.conf.ticker, coin, policy, mode).await
}

/// [`swap_evidence_ready`] of the nodes of `coin`, named in the text as `ticker` (an SLP token names itself while
/// its platform's servers are judged; `platform` is the platform coin's ticker, which scopes the probes and names the
/// host lines, so a platform and its tokens probe each host once).
pub(crate) async fn swap_evidence_ready_as(
    ticker: &str,
    platform: &str,
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    mode: ReadyMode,
) -> Result<(), String> {
    if matches!(policy, SwapEvidencePolicy::NotAdopted) {
        return Ok(());
    }
    match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => {
            client
                .swap_evidence_ready(ticker, platform, policy, false, mode)
                .await?
        },
        UtxoRpcClientEnum::Native(native) => {
            let native = native.clone();
            own_daemon_ready(ticker, platform, &native_policy(policy), mode, move |_bound| {
                // The request is built here, not inside the future: the first attempt is built by the check itself.
                let request = native.get_block_count().compat();
                async move { request.await.is_ok() }
            })
            .await?
        },
        // A Light-mode ZHTLC coin judges its lightwalletd servers itself (`ZCoin::swap_evidence_ready`); no UTXO
        // coin is built over this backend.
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => return Ok(()),
    }
    chain_time_ready(ticker, platform, coin, policy, mode).await
}

/// The policy a coin read through the operator's own daemon is judged under: the daemon is the node the operator
/// trusts (R100 item 6), whatever form the stored policy takes.
fn native_policy(policy: &SwapEvidencePolicy) -> SwapEvidencePolicy {
    match policy {
        SwapEvidencePolicy::Insufficient { .. } => policy.clone(),
        _ => SwapEvidencePolicy::OwnDaemon,
    }
}

/// The second judgement of the readiness check, after the first has passed (maintainer decision of 2026-12-17 under
/// CRD ch.51 R100): the chain time (the median time past) of `coin`, which a claim takes its lock time from and a
/// refund waits for, has been read from as many hosts as a refund needs. Over Electrum every usable server may be
/// asked, each at its own tip with the coin's own header reader; the own daemon is asked as [`get_current_mtp`] asks it.
/// The names are those of [`swap_evidence_ready_as`].
///
/// # Errors
///
/// The text of [`crate::swap_evidence::not_ready_text`], which names the coin and the kind only.
pub(crate) async fn chain_time_ready(
    ticker: &str,
    platform: &str,
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    mode: ReadyMode,
) -> Result<(), String> {
    let run = ReadyRun::of_node(mode);
    chain_time_ready_at(ticker, platform, coin, policy, run, common::now_float()).await
}

/// [`chain_time_ready`] at the time `now`, with the settings of `run`.
pub(crate) async fn chain_time_ready_at(
    ticker: &str,
    platform: &str,
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    run: ReadyRun,
    now: f64,
) -> Result<(), String> {
    let own_daemon = crate::swap_evidence::shared_chain_time_probes();
    chain_time_ready_over(ticker, platform, coin, policy, own_daemon, run, now).await
}

/// [`chain_time_ready_at`] with the reads of an own daemon kept in `own_daemon_probes`, which the node shares by
/// process (a test passes a record of its own: the record forgets what has expired at the time of a claim, so a check
/// at a moved time would change what another check sees). An Electrum client keeps its own record.
pub(crate) async fn chain_time_ready_over(
    ticker: &str,
    platform: &str,
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    own_daemon_probes: &crate::swap_evidence::ReadinessProbes,
    run: ReadyRun,
    now: f64,
) -> Result<(), String> {
    let count = coin.conf.mtp_block_count;
    let headers = HeaderReadPolicy::for_conf(&coin.conf);
    // Two coins can share one client and read its headers differently: each reading has its own record.
    let fallback = HeaderLayoutFallback::for_conf(&coin.conf).is_some();
    let reader = format!("{:?}, fallback {fallback}, {count} blocks", headers.layout());
    match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => {
            client
                .chain_time_ready_at(ticker, platform, policy, &reader, count, &headers, run, now)
                .await
        },
        UtxoRpcClientEnum::Native(native) => {
            let native = native.clone();
            crate::swap_evidence::chain_time_ready_at(
                ticker,
                &native_policy(policy),
                &[crate::swap_evidence::OWN_DAEMON_LABEL],
                |label| (*label).to_owned(),
                |_| true,
                own_daemon_probes,
                crate::swap_evidence::ReadyScope {
                    key: &format!("{platform}, {reader}"),
                    platform,
                },
                run,
                |_| {
                    let (native, headers) = (native.clone(), headers.clone());
                    move |_bound| {
                        let (native, headers) = (native.clone(), headers.clone());
                        // Built here, as the probe of the daemon above.
                        let tip = native.get_block_count().compat();
                        async move {
                            let read = match tip.await {
                                Ok(tip) => native
                                    .get_median_time_past_with_policy(tip, count, headers)
                                    .compat()
                                    .await
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            if let Err(e) = &read {
                                debug!(
                                    "swap evidence: the chain time of {} cannot be read from the own daemon: {}",
                                    native.coin_ticker, e
                                );
                            }
                            read.is_ok()
                        }
                    }
                },
                now,
            )
            .await
        },
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => Ok(()),
    }
}

/// The readiness of a coin read through the operator's own daemon: `probe` asks the daemon a cheap call (with the
/// attempt's bound); its outcome is kept for the window in the shared probe record under the PLATFORM's ticker, so
/// the tokens of one daemon share one probe.
pub(crate) async fn own_daemon_ready<F, Fut>(
    ticker: &str,
    platform: &str,
    policy: &SwapEvidencePolicy,
    mode: ReadyMode,
    probe: F,
) -> Result<(), String>
where
    F: Fn(f64) -> Fut + Clone + crate::swap_evidence::ProbeBound,
    Fut: std::future::Future<Output = bool> + crate::swap_evidence::ProbeBound,
{
    crate::swap_evidence::evidence_ready(
        ticker,
        policy,
        &[crate::swap_evidence::OWN_DAEMON_LABEL],
        |label| (*label).to_owned(),
        |_| crate::swap_evidence::HostReadiness::Unknown,
        crate::swap_evidence::shared_readiness_probes(),
        crate::swap_evidence::ReadyScope {
            key: platform,
            platform,
        },
        mode,
        |_| probe.clone(),
    )
    .await
}

/// The error text of a failed ask: never the server's own text, which may name an address.
pub(crate) fn ask_error(what: &str, label: &str, detail: impl std::fmt::Display) -> String {
    debug!("swap evidence: {what} on {label} failed: {detail}");
    format!("{what} failed")
}

/// What a server shows of the spend of a swap output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SpendDecision {
    NotSpent,
    Claimed(H256),
    Refunded(H256),
    /// Spent by a transaction that has no input at the index the server named. Every input script is a claim or a
    /// refund (CRD ch.51, status note of 2026-12-30 at the end of §51.6E), so this is the server's data, not a
    /// classification.
    Unclassified(H256),
}

/// The decision a server's answer shows, with [`classify_swap_spend`] on the input that spends the swap output (CRD
/// ch.51, status note of 2026-12-30 at the end of §51.6E). `secret_hash` is the swap's, when the read knows it.
pub(crate) fn spend_decision(
    spend: &Option<SpentOutputInfo>,
    tx_hash_algo: TxHashAlgo,
    secret_hash: Option<&[u8]>,
) -> SpendDecision {
    let Some(info) = spend else {
        return SpendDecision::NotSpent;
    };
    let mut tx = info.spending_tx.clone();
    tx.tx_hash_algo = tx_hash_algo;
    let txid = tx.hash();
    let kind = tx
        .inputs
        .get(info.input_index)
        .map(|input| classify_swap_spend(&input.script_sig.clone().into(), secret_hash));
    match kind {
        Some(SwapSpendKind::Spent) => SpendDecision::Claimed(txid),
        Some(SwapSpendKind::Refunded) => SpendDecision::Refunded(txid),
        None => SpendDecision::Unclassified(txid),
    }
}

/// A claim whose secret hashes to the swap's secret hash proves itself (R100): the input that spends the swap output
/// is a claim by [`classify_swap_spend`] (CRD ch.51, status note of 2026-12-30 at the end of §51.6E), and the secret
/// is found by [`extract_secret_from_script_sigs`].
fn spend_proves_itself(spend: &Option<SpentOutputInfo>, secret_hash: Option<&[u8]>) -> bool {
    let (Some(info), Some(secret_hash)) = (spend, secret_hash) else {
        return false;
    };
    let Some(input) = info.spending_tx.inputs.get(info.input_index) else {
        return false;
    };
    if classify_swap_spend(&input.script_sig.clone().into(), Some(secret_hash)) != SwapSpendKind::Spent {
        return false;
    }
    extract_secret_from_script_sigs(
        secret_hash,
        info.spending_tx
            .inputs
            .iter()
            .map(|input| input.script_sig.clone().into()),
    )
    .is_ok()
}

/// A claim proves itself from the payment alone, with no secret hash known (R100 item 3): the input spends the
/// payment's HTLC outpoint and reads as pushes; its last push, the redeem script, hashes (hash160) to the payment
/// output's P2SH; the push below it, the branch item, reads false; and one of its pushes is a secret of the hash the
/// redeem script commits to (`OP_HASH160 <hash> OP_EQUALVERIFY`). No push has a fixed position (CRD ch.51, status
/// note of 2026-12-30 at the end of §51.6E).
fn claim_proves_itself_from_payment(
    spend: &Option<SpentOutputInfo>,
    payment: &PaymentOutputs,
    output_index: usize,
) -> bool {
    let Some(info) = spend else {
        return false;
    };
    let Some(input) = info.spending_tx.inputs.get(info.input_index) else {
        return false;
    };
    if input.previous_output.hash != payment.tx_hash || input.previous_output.index != output_index as u32 {
        return false;
    }
    let Some(pushes) = script_pushes(&input.script_sig.clone().into()) else {
        return false;
    };
    let [.., branch_item, redeem_script] = pushes.as_slice() else {
        return false;
    };
    if reads_true(branch_item) {
        return false;
    }
    let redeem_p2sh = Builder::build_p2sh(&dhash160(redeem_script).into()).to_bytes();
    if redeem_p2sh != payment.spent_script_pubkey {
        return false;
    }
    let Some(committed) = redeem_script_committed_hash(redeem_script) else {
        return false;
    };
    pushes.iter().any(|push| is_secret_of(push, &committed))
}

/// The spend of the output `output_index` of the payment, agreed on the servers under `policy`. `secret_hash` is
/// given for the reads that serve the secret. `own_payment` is `true` for the node's own payment: no spend then
/// leads toward the send of its refund (see [`agree_toward_send`]).
pub(crate) async fn agreed_spend(
    tx_hash_algo: TxHashAlgo,
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    payment: &PaymentOutputs,
    output_index: usize,
    secret_hash: Option<&[u8]>,
    own_payment: bool,
) -> Result<Option<SpentOutputInfo>, String> {
    let client = &servers.client;
    let agreement = agree_toward_send(
        policy,
        &servers.nodes,
        |addr| node_name(addr),
        |addr| {
            let addr = addr.clone();
            async move {
                client
                    .find_output_spend_from(&addr, payment.tx_hash, &payment.spent_script_pubkey, output_index)
                    .await
                    .map_err(|e| {
                        let text = ask_error("the search for a spend", &node_name(&addr), &e);
                        // A server that showed a spend stays an answer against the send of a refund.
                        if is_shown_spent(&e) {
                            shown_spent(&text)
                        } else {
                            text
                        }
                    })
            }
        },
        |spend| spend_decision(spend, tx_hash_algo, secret_hash),
        |spend| match secret_hash {
            // The secret hash of the swap is known: the claim's secret must hash to it.
            Some(_) => spend_proves_itself(spend, secret_hash),
            // Not known (the wait for the spend): the claim proves itself from the payment alone.
            None => claim_proves_itself_from_payment(spend, payment, output_index),
        },
        |_| None,
        0,
        |decision| own_payment && *decision == SpendDecision::NotSpent,
    )
    .await;
    match agreement {
        Agreement::Agreed { answer, .. } => Ok(answer),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// The spend of the output `output_index` of `payment`, agreed on the servers under `policy`, for a swap output
/// that is not an HTLC of the legacy shape (the version 2 funding and the version 2 taker payment). The decision of a
/// node is the id of the spending transaction, or none; two nodes agree when both show no spend or both show the same
/// spending transaction. `proves_itself` is `true` for a spend a server cannot be wrong about (a claim whose secret
/// hashes to the swap's secret hash); it is taken alone, at once.
///
/// Both reads lead toward the send of a refund of the node's own swap output when they show no spend: inside a
/// relaxing scope of [`crate::one_host_refund`] one answer "not spent", with nothing against it, is taken (see
/// [`agree_toward_send`]); a found spend is never taken on one answer. A server that showed the output spent and then
/// failed stays an answer against the send.
pub(crate) async fn agreed_output_spend(
    tx_hash_algo: TxHashAlgo,
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    payment: &PaymentOutputs,
    output_index: usize,
    proves_itself: impl Fn(&Option<SpentOutputInfo>) -> bool,
) -> Result<Option<SpentOutputInfo>, String> {
    let client = &servers.client;
    let agreement = agree_toward_send(
        policy,
        &servers.nodes,
        |addr| node_name(addr),
        |addr| {
            let addr = addr.clone();
            async move {
                client
                    .find_output_spend_from(&addr, payment.tx_hash, &payment.spent_script_pubkey, output_index)
                    .await
                    .map_err(|e| {
                        let text = ask_error("the search for a spend", &node_name(&addr), &e);
                        // A server that showed a spend stays an answer against the send of a refund.
                        if is_shown_spent(&e) {
                            shown_spent(&text)
                        } else {
                            text
                        }
                    })
            }
        },
        |spend: &Option<SpentOutputInfo>| {
            spend.as_ref().map(|info| {
                let mut tx = info.spending_tx.clone();
                tx.tx_hash_algo = tx_hash_algo;
                tx.hash()
            })
        },
        proves_itself,
        |_| None,
        0,
        |decision: &Option<H256>| decision.is_none(),
    )
    .await;
    match agreement {
        Agreement::Agreed { answer, .. } => Ok(answer),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// The look on every usable server (CRD ch.51 R31a with R100): the agreed pair search of [`agreed_spend`], and then
/// every server of the list is asked for a PROOF ONLY, a claim whose secret hashes to the swap's secret hash. A
/// proof found on any server is returned; every other answer of the sweep is ignored. Without a proof the result of
/// the pair search stands, whatever it is (an agreed spend, none, or an undetermined read).
pub(crate) async fn agreed_spend_with_proof_sweep(
    tx_hash_algo: TxHashAlgo,
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    payment: &PaymentOutputs,
    output_index: usize,
    secret_hash: &[u8],
) -> Result<Option<SpentOutputInfo>, String> {
    let pair = agreed_spend(
        tx_hash_algo,
        policy,
        servers,
        payment,
        output_index,
        Some(secret_hash),
        true,
    )
    .await;
    if matches!(&pair, Ok(spend) if spend_proves_itself(spend, Some(secret_hash))) {
        return pair;
    }
    let client = &servers.client;
    let mut sweep: futures::stream::FuturesUnordered<_> = servers
        .nodes
        .iter()
        .map(|addr| async move {
            match client
                .find_output_spend_from(addr, payment.tx_hash, &payment.spent_script_pubkey, output_index)
                .await
            {
                Ok(spend) => Some(spend).filter(|spend| spend_proves_itself(spend, Some(secret_hash))),
                Err(e) => {
                    debug!("swap evidence: the proof sweep on {} failed: {}", node_name(addr), e);
                    None
                },
            }
        })
        .collect();
    while let Some(found) = futures::StreamExt::next(&mut sweep).await {
        if let Some(proof) = found {
            return Ok(proof);
        }
    }
    pair
}

/// The raw payment transaction of `txid`, agreed on the servers: the decision of a node is whether its bytes are
/// the bytes of `expected`.
pub(crate) async fn agreed_payment_bytes(
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    txid: &H256Json,
    matches_expected: impl Fn(&[u8]) -> bool,
) -> Result<BytesJson, String> {
    let client = &servers.client;
    let agreement = agree(
        policy,
        &servers.nodes,
        |addr| node_name(addr),
        |addr| {
            let addr = addr.clone();
            async move {
                client
                    .transaction_get_from(&addr, txid)
                    .compat()
                    .await
                    .map_err(|e| ask_error("the payment fetch", &node_name(&addr), e))
            }
        },
        |bytes: &BytesJson| matches_expected(&bytes.0),
        |_| false,
    )
    .await;
    match agreement {
        Agreement::Agreed { answer, .. } => Ok(answer),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// The first transaction paying `script_hash` (hex), agreed on the servers: the decision is its id, or none. A sent
/// payment leads toward the send of its refund (see [`agree_toward_send`]).
pub(crate) async fn agreed_payment_sent(
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    script_hash: &str,
) -> Result<Option<(H256Json, BytesJson)>, String> {
    let client = &servers.client;
    let agreement = agree_toward_send(
        policy,
        &servers.nodes,
        |addr| node_name(addr),
        |addr| {
            let addr = addr.clone();
            async move {
                client
                    .first_history_tx_from(&addr, script_hash)
                    .await
                    .map_err(|e| ask_error("the already-sent read", &node_name(&addr), e))
            }
        },
        |found: &Option<(H256Json, BytesJson)>| found.as_ref().map(|(txid, _)| *txid),
        |_| false,
        |_| None,
        0,
        |decision| decision.is_some(),
    )
    .await;
    match agreement {
        Agreement::Agreed { answer, .. } => Ok(answer),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// Whether the transaction has at least `required` confirmations, agreed on the servers.
pub(crate) async fn agreed_confirmed(
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    txid: &H256Json,
    required: u32,
    requires_notarization: bool,
) -> Result<bool, String> {
    let client = &servers.client;
    let agreement = agree(
        policy,
        &servers.nodes,
        |addr| node_name(addr),
        |addr| {
            let addr = addr.clone();
            async move {
                client
                    .transaction_get_verbose_from(&addr, txid)
                    .compat()
                    .await
                    .map(|t| {
                        if requires_notarization {
                            t.confirmations
                        } else {
                            t.rawconfirmations.unwrap_or(t.confirmations)
                        }
                    })
                    .map_err(|e| ask_error("the confirmation count", &node_name(&addr), e))
            }
        },
        |confirmations| *confirmations >= required,
        |_| false,
    )
    .await;
    match agreement {
        Agreement::Agreed { decision, .. } => Ok(decision),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// The decision of one server's read of the median time past: whether it is past the lock, with the time and the
/// server's tip, which the per-server summary of an undetermined read shows at debug level. Two decisions are the
/// same when they agree on `past`; the time and the tip are not compared.
#[derive(Clone, Copy)]
struct PastTheLock {
    past: bool,
    mtp: u32,
    tip: u64,
}

impl PartialEq for PastTheLock {
    fn eq(&self, other: &Self) -> bool { self.past == other.past }
}

impl std::fmt::Debug for PastTheLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (median time past {}, tip {})", self.past, self.mtp, self.tip)
    }
}

/// The median time past agreed on the servers, each read at its server's own tip; two tips more than
/// [`servers.tip_gap`] apart are undetermined. The decision of a node is `is_past(mtp)`; the answer is the
/// first agreeing node's tip and median time past. A time past the lock leads toward the send of the refund (see
/// [`agree_toward_send`]). The summary of each server in the text of an undetermined read names its decision, its
/// median time past and its tip.
pub(crate) async fn agreed_mtp(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    is_past: impl Fn(u32) -> bool,
) -> Result<u32, String> {
    let client = &servers.client;
    let header_policy = HeaderReadPolicy::for_conf(&coin.conf);
    let header_policy = &header_policy;
    let count = coin.conf.mtp_block_count;
    let agreement = agree_toward_send(
        policy,
        &servers.nodes,
        |addr| node_name(addr),
        |addr| {
            let addr = addr.clone();
            async move {
                client
                    .median_time_past_from(&addr, count, header_policy)
                    .await
                    .map_err(|e| ask_error("the median time past", &node_name(&addr), e))
            }
        },
        |read| PastTheLock {
            past: is_past(read.mtp),
            mtp: read.mtp,
            tip: read.tip,
        },
        |_| false,
        |read| Some(read.tip),
        servers.tip_gap,
        |decision| decision.past,
    )
    .await;
    match agreement {
        Agreement::Agreed { answer, .. } => Ok(answer.mtp),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}
