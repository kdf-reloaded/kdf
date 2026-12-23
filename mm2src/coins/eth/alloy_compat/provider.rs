//! # Purpose
//!
//! Construction helpers for the alloy [`Provider`] used by the EVM
//! coin family. Wraps the project-specific [`AlloyTransport`] in
//! alloy's standard `RpcClient` + `RootProvider` pipeline so call-sites
//! get the full set of EIP-1474 methods (`get_balance`,
//! `get_transaction_count`, `estimate_gas`, `call`, `get_logs`,
//! `send_raw_transaction`, `get_transaction_by_hash`,
//! `get_transaction_receipt`, `get_block_number`, `get_gas_price`,
//! `get_chain_id`, `client_version`, …) as native `async fn`s.
//!
//! # Public exports
//!
//! - [`KdfProvider`] — type alias for the concrete provider used
//!   throughout the EVM stack.
//! - [`build_provider`] — convenience constructor that takes the same
//!   arguments as the legacy `Web3Transport::with_event_handlers` and
//!   returns a ready-to-use [`KdfProvider`].
//! - `build_provider_over_set` — the same over the shared node set of a coin, which is what a coin uses.
//! - `alloy_transport_of` — the transport behind a provider, for the node check and the nonce kind.
//! - `provider_without_check_first` — a provider that sends to a node whose hold has ended without its check.
//! - [`provider_with_own_node_order`] — a copy of a provider's node order.
//! - `direct_node_line` — the R35.1.16 log line for the node of a direct provider.
//! - `provider_for_log_reads` — a provider for the `eth_getLogs` request of a log read.
//!
//! # Invariants
//!
//! - **Mainnet network:** the provider is parameterised on
//!   `alloy::network::Ethereum`, matching the only network handled by
//!   web3 today (chain-specific differences are encoded in `chain_id`,
//!   not in the network type).
//! - **`is_local = false`:** matches the legacy assumption that every
//!   configured RPC URL is a remote node. Setting this affects only
//!   alloy-internal latency hints, not wire bytes.

use alloy::network::Ethereum;
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::client::RpcClient;

use crate::eth::alloy_compat::node_set::NodeSet;
use crate::eth::alloy_compat::transport::{AlloyTransport, FailureNotes, LogFailureNote, LogReadNodes};
use crate::node_url::ListedNode;
use crate::RpcTransportEventHandlerShared;
use std::sync::Arc;

/// Concrete provider type used by every EVM coin in the project.
///
/// Always parameterised on the `Ethereum` network — chain selection is
/// handled at call time via `chain_id`, not via the type system.
pub type KdfProvider = RootProvider<Ethereum>;

/// Build a [`KdfProvider`] from a list of equivalent RPC nodes and a
/// list of metrics handlers. The provider fails over between the nodes
/// (CRD ch.35 §35.1.F). Each node carries the ticker and the list position its log lines name (R35.1.16). Nothing is
/// kept of the nodes' health: a coin uses [`build_provider_over_set`].
pub fn build_provider(
    nodes: Vec<ListedNode>,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
) -> Result<KdfProvider, String> {
    let transport = AlloyTransport::with_event_handlers(nodes, event_handlers)?;
    Ok(provider_from_transport(transport))
}

/// Build a [`KdfProvider`] that fails over between the nodes of `set`; `nodes` is the list the set was made of.
pub(crate) fn build_provider_over_set(
    set: &Arc<NodeSet>,
    nodes: Vec<ListedNode>,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
) -> Result<KdfProvider, String> {
    Ok(provider_from_transport(AlloyTransport::over_set(
        set,
        nodes,
        event_handlers,
    )?))
}

/// The transport of `provider`. `None` when the provider is not backed by an [`AlloyTransport`].
pub(crate) fn alloy_transport_of(provider: &KdfProvider) -> Option<&AlloyTransport> {
    provider.client().transport().as_any().downcast_ref::<AlloyTransport>()
}

/// A provider over the same nodes as `provider` that makes no check first of a node whose hold has ended (see
/// [`AlloyTransport::without_check_first`]). `None` when the provider is not backed by an [`AlloyTransport`].
pub(crate) fn provider_without_check_first(provider: &KdfProvider) -> Option<KdfProvider> {
    Some(provider_from_transport(
        alloy_transport_of(provider)?.without_check_first(),
    ))
}

/// A provider over the same nodes as `provider` that starts from `provider`'s current node order and keeps its
/// own order afterwards (CRD ch.35 R35.1.7 / D35.8 (i): a token that starts from a copy). `None` when the
/// provider is not backed by an [`AlloyTransport`].
pub fn provider_with_own_node_order(provider: &KdfProvider) -> Option<KdfProvider> {
    let transport = alloy_transport_of(provider)?;
    Some(provider_from_transport(transport.with_own_order()))
}

/// A provider over the same nodes as `provider` whose every exchange is bounded by `cutoff_s` (see
/// [`AlloyTransport::with_cutoff`]). `None` when the provider is not backed by an [`AlloyTransport`].
pub(crate) fn provider_with_cutoff(provider: &KdfProvider, cutoff_s: f64) -> Option<KdfProvider> {
    let transport = alloy_transport_of(provider)?;
    Some(provider_from_transport(transport.with_cutoff(cutoff_s)))
}

/// A provider over the same nodes as `provider` whose node failures are noted for the caller, with the notes (see
/// [`AlloyTransport::with_failures_noted`]). `None` when the provider is not backed by an [`AlloyTransport`].
pub(crate) fn provider_with_failures_noted(provider: &KdfProvider) -> Option<(KdfProvider, FailureNotes)> {
    let transport = alloy_transport_of(provider)?;
    let (transport, notes) = transport.with_failures_noted();
    Some((provider_from_transport(transport), notes))
}

/// A provider over the same nodes as `provider` whose `eth_getLogs` requests note what they ended with, with the note
/// (see [`AlloyTransport::noting_log_failures`]). `None` when the provider is not backed by an [`AlloyTransport`].
pub(crate) fn provider_noting_log_failures(provider: &KdfProvider) -> Option<(KdfProvider, LogFailureNote)> {
    let transport = alloy_transport_of(provider)?;
    let (transport, note) = transport.noting_log_failures();
    Some((provider_from_transport(transport), note))
}

/// A provider over the same nodes as `provider` for the `eth_getLogs` request of the log read `reads` (see
/// [`AlloyTransport::for_log_reads`]). `None` when the provider is not backed by an [`AlloyTransport`].
pub(crate) fn provider_for_log_reads(provider: &KdfProvider, reads: Arc<dyn LogReadNodes>) -> Option<KdfProvider> {
    let transport = alloy_transport_of(provider)?;
    Some(provider_from_transport(transport.for_log_reads(reads)))
}

/// A log line that names the node of a provider that talks to one node on its own, in the form of CRD ch.35
/// R35.1.16: `[<ticker>] <before><host> (node <i> of <n>)<after>`. `None` when the provider is not backed by an
/// [`AlloyTransport`] or has no node.
pub(crate) fn direct_node_line(provider: &KdfProvider, before: &str, after: &str) -> Option<String> {
    alloy_transport_of(provider)?.first_node_line(before, after)
}

pub(crate) fn provider_from_transport(transport: AlloyTransport) -> KdfProvider {
    RootProvider::new(RpcClient::new(transport, false))
}
