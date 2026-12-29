//! # Purpose
//!
//! The shared core of the swap-evidence rule (CRD ch.51 §51.6G, R100): the chain reads a refund or a claim rests
//! on must agree between two nodes of the coin's node pool, unless the operator trusts one named node
//! (`swap_evidence_node`) or the coin is served by the operator's own daemon.
//!
//! # Public exports
//!
//! - [`SwapEvidencePolicy`] — what a coin answers with, fixed at activation.
//! - [`node_host`] / [`swap_evidence_policy_from`] — the node identity rule and the policy from a node list.
//! - [`SwapEvidenceNodeNotInList`] — the one error of a `swap_evidence_node` outside the coin's node list.
//! - [`agree`] with [`Agreement`], [`Undetermined`], [`UndeterminedReason`] — the agreement helper the families
//!   wire into their swap reads.
//! - [`evidence_ready`] with [`HostReadiness`], [`NotReadyKind`], [`ReadinessProbes`] — the readiness check before a
//!   swap starts (maintainer decision of 2026-11-25/26), see the `readiness` submodule.
//! - [`chain_time_ready_at`] — its second judgement, whether the median time past can be read (maintainer decision of
//!   2026-12-17).
//!
//! # Invariants
//!
//! - A node is a distinct host name (case-insensitive); two ports or two schemes of one host count once.
//! - A policy never invents a node: `Trusted` names an entry of the list the coin was activated with.
//! - [`agree`] never takes a third node's answer to outvote two that differ in one attempt.

use crate::node_url::electrum_host_port;
use futures::stream::{FuturesUnordered, StreamExt};

mod readiness;
pub(crate) use readiness::{chain_time_ready_at, evidence_ready_at};
pub use readiness::{evidence_ready, not_ready_text, readiness_settings, readiness_settings_from_conf,
                    set_readiness_settings, shared_chain_time_probes, shared_readiness_probes, HostReadiness,
                    NotReadyKind, ProbeBound, ProbePurpose, ReadinessProbes, ReadinessSettings, ReadyMode, ReadyRun,
                    ReadyScope, CHAIN_TIME_WINDOW_SECS, HOST_LOG_INTERVAL_KEY, NOT_READY_MARKER, OWN_DAEMON_LABEL,
                    PROBE_ATTEMPTS_KEY, PROBE_TIMEOUT_KEY, READY_PROBE_ATTEMPTS, READY_PROBE_TIMEOUT_SECS,
                    READY_WINDOW_SECS};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::future::Future;

/// How a coin's swap-evidence reads are judged (CRD ch.51 R100).
#[derive(Clone, PartialEq, Eq)]
pub enum SwapEvidencePolicy {
    /// At least two distinct hosts; two of them must agree. `hosts` lists the distinct hosts in list order.
    TwoNodes { hosts: Vec<String> },
    /// The operator named one node of the list; its answer alone is taken.
    Trusted { node: String },
    /// The coin is served by the operator's own daemon, which is trusted without a field.
    OwnDaemon,
    /// Fewer than two distinct hosts and no trusted node: the coin does not start a swap.
    Insufficient { hosts: usize },
    /// The coin's family has not adopted R100 yet: today's reads, no admission refusal. See [`R100_ADOPTED`].
    NotAdopted,
}

/// The swap-capable coin families R100 binds (CRD ch.51 R100 item 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapFamily {
    Utxo,
    Bch,
    Slp,
    Qtum,
    Qrc20,
    Evm,
    Zcoin,
    Sia,
    Tendermint,
    Tron,
    Solana,
}

/// Where a family stands with R100 (CRD ch.51 R100 item 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum R100Adoption {
    /// The family's reads agree on two nodes; its `swap_evidence_policy()` answers the policy stored at activation.
    Adopted,
    /// Not adopted yet: today's reads, no admission refusal.
    NotAdopted,
    /// The family's swaps are switched off in this release, so no swap read exists to bind. Behaves as
    /// `NotAdopted`; the existing switches already refuse trading. The tie tests pin this entry to the real switches
    /// (`TENDERMINT_SWAPS_AVAILABLE`, `TRON_SWAPS_AVAILABLE`, the Solana untradable rule): a lane that switches swaps
    /// on must adopt R100, or CI fails.
    SwapsOff,
}

/// The one adoption table of R100 (maintainer decision of 2026-11-22). A family flips to
/// [`R100Adoption::Adopted`] once its reads agree on two nodes. The release gate
/// (`r100_release_gate_every_swap_family_adopted`, ignored in ordinary CI) passes when every entry is `Adopted` or
/// `SwapsOff`, so it binds only the families that swap in the release.
pub const R100_ADOPTED: &[(SwapFamily, R100Adoption)] = &[
    (SwapFamily::Utxo, R100Adoption::Adopted),
    (SwapFamily::Bch, R100Adoption::Adopted),
    (SwapFamily::Slp, R100Adoption::Adopted),
    (SwapFamily::Qtum, R100Adoption::Adopted),
    (SwapFamily::Qrc20, R100Adoption::Adopted),
    (SwapFamily::Evm, R100Adoption::Adopted),
    (SwapFamily::Zcoin, R100Adoption::Adopted),
    (SwapFamily::Sia, R100Adoption::Adopted),
    (SwapFamily::Tendermint, R100Adoption::SwapsOff),
    (SwapFamily::Tron, R100Adoption::Adopted),
    (SwapFamily::Solana, R100Adoption::SwapsOff),
];

/// The table entry of `family`.
pub fn adoption_of(family: SwapFamily) -> Option<R100Adoption> {
    R100_ADOPTED
        .iter()
        .find(|(candidate, _)| *candidate == family)
        .map(|(_, adoption)| *adoption)
}

/// Whether `family` has adopted R100 (true only for [`R100Adoption::Adopted`]).
pub fn family_adopted(family: SwapFamily) -> bool { adoption_of(family) == Some(R100Adoption::Adopted) }

/// What a coin of `family` answers with: its `stored` policy once the family has adopted R100, else
/// [`SwapEvidencePolicy::NotAdopted`] (also for a family whose swaps are off).
pub fn effective_policy(family: SwapFamily, stored: &SwapEvidencePolicy) -> SwapEvidencePolicy {
    if family_adopted(family) {
        stored.clone()
    } else {
        SwapEvidencePolicy::NotAdopted
    }
}

impl SwapEvidencePolicy {
    /// The kind of the policy as a fixed text, which is what a log line names. A node address may carry a
    /// credential and must never be formatted into a log or an error text, so this never reads the trusted node.
    pub fn kind(&self) -> &'static str {
        match self {
            SwapEvidencePolicy::TwoNodes { .. } => "two nodes",
            SwapEvidencePolicy::Trusted { .. } => "trusted node",
            SwapEvidencePolicy::OwnDaemon => "own daemon",
            SwapEvidencePolicy::Insufficient { .. } => "too few nodes",
            SwapEvidencePolicy::NotAdopted => "not adopted",
        }
    }
}

// A node address may carry a credential, so the debug form names the host only.
impl fmt::Debug for SwapEvidencePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SwapEvidencePolicy::TwoNodes { hosts } => f.debug_struct("TwoNodes").field("hosts", hosts).finish(),
            SwapEvidencePolicy::Trusted { node } => f
                .debug_struct("Trusted")
                .field("node", &node_host(node).unwrap_or_else(|| "<unnamed>".to_owned()))
                .finish(),
            SwapEvidencePolicy::OwnDaemon => f.write_str("OwnDaemon"),
            SwapEvidencePolicy::NotAdopted => f.write_str("NotAdopted"),
            SwapEvidencePolicy::Insufficient { hosts } => f.debug_struct("Insufficient").field("hosts", hosts).finish(),
        }
    }
}

/// A `swap_evidence_node` that names no entry of the coin's node list (or a coin that has no list). `node` is the
/// field as [`node_name`] renders it (`host[:port]`), never the raw value, which may carry a credential.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct SwapEvidenceNodeNotInList {
    pub ticker: String,
    pub node: String,
}

impl fmt::Display for SwapEvidenceNodeNotInList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "swap_evidence_node {} is not in the node list of {}",
            self.node, self.ticker
        )
    }
}

impl std::error::Error for SwapEvidenceNodeNotInList {}

/// The reason text of a refused order or swap start for a coin whose policy is [`SwapEvidencePolicy::Insufficient`].
pub fn insufficient_refusal(ticker: &str) -> String {
    format!("{ticker} has fewer than two nodes for swap evidence; add a second node or set swap_evidence_node")
}

/// The host and the port as written of a node address: an Electrum `host:port`, an `https://...` / `wss://...` URL
/// or a bare host. The host is lowercased; an IPv6 host keeps its brackets and is never split at a colon inside them.
fn parse_node(addr: &str) -> Option<(String, Option<u16>)> {
    let addr = addr.trim();
    let rest = addr.split_once("://").map_or(addr, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, host_port)| host_port);
    if let Some(after) = host_port.strip_prefix('[') {
        let (inner, tail) = after.split_once(']')?;
        if inner.is_empty() || !inner.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.') {
            return None;
        }
        let port = match tail {
            "" => None,
            tail => Some(tail.strip_prefix(':')?.parse::<u16>().ok()?),
        };
        return Some((format!("[{}]", inner.to_ascii_lowercase()), port));
    }
    let name = electrum_host_port(addr)?;
    Some(match name.rsplit_once(':') {
        Some((host, port)) => (host.to_ascii_lowercase(), port.parse::<u16>().ok()),
        None => (name.to_ascii_lowercase(), None),
    })
}

/// [`parse_node`] with the default port of an `http`, `https`, `ws` or `wss` scheme when none is written.
fn host_and_port(addr: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = parse_node(addr)?;
    let port = port.or_else(|| {
        match addr
            .trim()
            .split_once("://")
            .map(|(scheme, _)| scheme.to_ascii_lowercase())
        {
            Some(scheme) if scheme == "https" || scheme == "wss" => Some(443),
            Some(scheme) if scheme == "http" || scheme == "ws" => Some(80),
            _ => None,
        }
    });
    Some((host, port))
}

/// The form in which an error or a log line names a node, and in which a node is compared with the trusted node:
/// `host[:port]`, lowercased, with the port the address writes or else the default of its scheme (`https`/`wss` 443,
/// `http`/`ws` 80); an Electrum `host:port` or a bare host is unchanged. A scheme, userinfo, path and query (which may hold a credential) are dropped; an address with no host
/// is rendered as [`crate::node_url::UNNAMED_NODE`].
pub fn node_name(addr: &str) -> String {
    match host_and_port(addr) {
        Some((host, Some(port))) => format!("{host}:{port}"),
        Some((host, None)) => host,
        None => crate::node_url::UNNAMED_NODE.to_owned(),
    }
}

/// The word that replaces every node name in a published error text (see [`strip_node_names`]).
pub const NODE_PLACEHOLDER: &str = "<node>";

/// One token that can name a node: a URL, a bracketed IPv6 address, an IPv4 address, a dotted name or a single-label
/// name followed by a port. The alternatives are tried in this order at one position.
static NODE_TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(concat!(
        r#"[A-Za-z][A-Za-z0-9+.\-]*://(?:\[[0-9A-Fa-f:.]+\]|[^\s'"`,;)\]}>/?#]+)[^\s'"`,;)\]}>]*"#,
        r"|\[[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*\](?::[0-9]{1,5})?",
        r"|\b[0-9]{1,3}(?:\.[0-9]{1,3}){3}(?::[0-9]{1,5})?\b",
        r"|\b[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)+(?::[0-9]{1,5})?\b",
        r"|\b[A-Za-z_][A-Za-z0-9_-]*:[0-9]{1,5}\b",
    ))
    .expect("the node token pattern is valid")
});

/// Whether the token at `start..end` of `text` is a source position as the error macros write it: `name:line]`
/// with a lowercase snake_case single-label name, directly followed by `]`, at the start of the text or after
/// whitespace, but not after `[` or `, ` (so the last item of a bracketed list is still a node name).
/// A text that starts with `localhost:8545]` is kept by this rule: the accepted edge.
fn is_source_position(text: &str, start: usize, end: usize, name: &str) -> bool {
    let mut chars = name.chars();
    let name_ok = matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_lowercase())
        && chars.all(|c| c == '_' || c.is_ascii_lowercase() || c.is_ascii_digit());
    let before = &text[..start];
    let after_ok = before.is_empty() || (before.ends_with(char::is_whitespace) && !before.ends_with(", "));
    name_ok && text[end..].starts_with(']') && after_ok
}

/// Whether a dotted match reads as an amount or a version: its last label is all ASCII digits.
fn dotted_name_is_number_like(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or("");
    !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())
}

/// The error text `text` with every node name replaced by [`NODE_PLACEHOLDER`], for the report a node publishes.
///
/// 1. A text that holds [`UNDETERMINED_PREFIX`] keeps the text before it, the prefix and the label-free kind of
///    [`undetermined_reason_kind`]; everything after the prefix is dropped (so [`is_undetermined`] still holds).
/// 2. In the rest, a URL, a bracketed IPv6 address, an IPv4 address, a dotted DNS name and a single-label name with
///    a port (each with an optional port) is replaced. When unsure, a token is replaced.
/// 3. Never replaced: a source position, which is `name:line]` as the error macros write it (a lowercase
///    snake_case name, directly followed by `]`, at the start of the text or after whitespace but not after `[` or
///    `, `) or a name ending in `.rs`; a token equal to one of `keep` (the tickers of the swap's coins, compared
///    exactly); and a dotted token (not a URL, not bracketed, not an IPv4 address) whose last label is all digits
///    (an amount or a version). Every other dotted token is replaced; a dotted word that is not a host, such as a
///    method name, is replaced as well.
pub fn strip_node_names(text: &str, keep: &[&str]) -> String {
    let (head, tail) = match text.find(UNDETERMINED_PREFIX) {
        Some(at) => {
            let kind = undetermined_reason_kind(text).unwrap_or("undetermined");
            (&text[..at], Some(format!("{UNDETERMINED_PREFIX}{kind}")))
        },
        None => (text, None),
    };
    let mut out = NODE_TOKEN
        .replace_all(head, |caps: &regex::Captures| {
            let whole = caps.get(0).expect("group 0 always matches");
            let token = whole.as_str();
            let name = match token.rsplit_once(':') {
                Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
                _ => token,
            };
            let is_url = token.contains("://");
            let is_dotted_only = !is_url && !token.starts_with('[') && name.contains('.');
            let parts: Vec<&str> = name.split('.').collect();
            let is_ipv4 = parts.len() == 4
                && parts
                    .iter()
                    .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
            let keep_it = keep.contains(&token)
                || keep.contains(&name)
                || name.ends_with(".rs")
                || (!token.contains('.') && !is_url && is_source_position(head, whole.start(), whole.end(), name))
                || (is_dotted_only && !is_ipv4 && dotted_name_is_number_like(name));
            if keep_it {
                token.to_owned()
            } else {
                NODE_PLACEHOLDER.to_owned()
            }
        })
        .into_owned();
    if let Some(tail) = tail {
        out.push_str(&tail);
    }
    out
}

/// The host of one node address, lowercased (CRD ch.51 R100 item 1: a node is a distinct host name). `None` when
/// the address names no host.
pub fn node_host(url: &str) -> Option<String> { host_and_port(url).map(|(host, _)| host) }

/// Whether the `swap_evidence_node` value `field` names the list entry `entry`: the same host, and the same port only
/// when BOTH the field and the entry have one (written, or the default of an `http(s)`/`ws(s)` scheme); the scheme
/// itself is ignored. So a bare-host entry matches a field `host:443`, a field `host` matches an entry `host:50002`,
/// and an entry `https://a.example:8443` does not match a field `a.example:443`.
pub fn node_matches(field: &str, entry: &str) -> bool {
    let (Some((field_host, field_port)), Some((entry_host, entry_port))) = (host_and_port(field), host_and_port(entry))
    else {
        return false;
    };
    field_host == entry_host
        && match (field_port, entry_port) {
            (Some(field_port), Some(entry_port)) => field_port == entry_port,
            _ => true,
        }
}

/// The distinct hosts of `nodes`, in list order.
pub(crate) fn distinct_hosts(nodes: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for host in nodes.iter().filter_map(|node| node_host(node)) {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// The policy of a coin with the node list `nodes` and the optional `swap_evidence_node` value `field`.
pub fn swap_evidence_policy_from(
    ticker: &str,
    field: Option<&str>,
    nodes: &[String],
) -> Result<SwapEvidencePolicy, SwapEvidenceNodeNotInList> {
    if let Some(field) = field {
        return match nodes.iter().find(|entry| node_matches(field, entry)) {
            Some(entry) => Ok(SwapEvidencePolicy::Trusted { node: entry.clone() }),
            None => Err(SwapEvidenceNodeNotInList {
                ticker: ticker.to_owned(),
                node: node_name(field),
            }),
        };
    }
    let hosts = distinct_hosts(nodes);
    if hosts.len() >= 2 {
        Ok(SwapEvidencePolicy::TwoNodes { hosts })
    } else {
        Ok(SwapEvidencePolicy::Insufficient { hosts: hosts.len() })
    }
}

/// The MM2.json key of the single-host switch.
pub const ALLOW_SINGLE_HOST_KEY: &str = "swap_evidence_allow_single_host";

/// Reads the MM2.json bool `swap_evidence_allow_single_host`: `true` when absent or `null`; a value that is not a
/// bool is an error that names the key (the start-up refuses it like other MM2.json bools).
pub fn allow_single_host_from_conf(conf: &serde_json::Value) -> Result<bool, String> {
    match conf.get(ALLOW_SINGLE_HOST_KEY) {
        None | Some(serde_json::Value::Null) => Ok(true),
        Some(serde_json::Value::Bool(allow)) => Ok(*allow),
        Some(other) => Err(format!(
            "invalid '{ALLOW_SINGLE_HOST_KEY}' value {other}: the value must be a boolean"
        )),
    }
}

/// The switch of the node (the one place that reads it): `true` unless MM2.json sets it to `false`. A value that is
/// not a bool was refused at start-up; here it reads as the default.
pub fn allow_single_host(ctx: &mm2_core::mm_ctx::MmArc) -> bool {
    allow_single_host_from_conf(&ctx.conf).unwrap_or(true)
}

/// Relaxes `policy` for a coin whose CONFIGURED node list names exactly one distinct host (maintainer decision of
/// 2026-11-24, relaxing R100). Returns the possibly relaxed policy and `true` when it relaxed it.
///
/// The policy is relaxed only when `allow` is set, `field` (`swap_evidence_node`) is absent, `policy` is
/// [`SwapEvidencePolicy::Insufficient`] and `configured` has exactly one distinct host ([`node_host`]; two ports or
/// schemes of one host are one host). The result is `Trusted { node: <the first entry of that host> }`, exactly what
/// a `swap_evidence_node` naming that entry gives. The judgement is by the configured list, never by the hosts that
/// answer: a list of two hosts stays strict even when one of them is down. Every other policy is returned as it is.
pub fn relax_single_host(
    policy: SwapEvidencePolicy,
    field: Option<&str>,
    configured: &[String],
    allow: bool,
) -> (SwapEvidencePolicy, bool) {
    if !allow || field.is_some() || !matches!(policy, SwapEvidencePolicy::Insufficient { .. }) {
        return (policy, false);
    }
    let hosts = distinct_hosts(configured);
    let [host] = hosts.as_slice() else {
        return (policy, false);
    };
    match configured
        .iter()
        .find(|entry| node_host(entry).as_deref() == Some(host.as_str()))
    {
        Some(entry) => (SwapEvidencePolicy::Trusted { node: entry.clone() }, true),
        None => (policy, false),
    }
}

/// For `skip_serializing_if`: the response field `swap_evidence_single_host` is written only when it is `true`.
pub fn is_false(value: &bool) -> bool { !*value }

/// The one warning of a coin whose policy was relaxed at activation: the ticker and the kind, no host, no URL.
pub fn single_host_warning(ticker: &str) -> String {
    format!("{ticker}: swap evidence relaxed to a single host ({ALLOW_SINGLE_HOST_KEY})")
}

/// [`relax_single_host`] at an activation site: reads the switch, relaxes, and records the outcome
/// ([`record_single_host_outcome`]). Call it after [`swap_evidence_policy_from`] with the node list as CONFIGURED.
pub fn apply_single_host(
    ctx: &mm2_core::mm_ctx::MmArc,
    ticker: &str,
    policy: SwapEvidencePolicy,
    field: Option<&str>,
    configured: &[String],
) -> SwapEvidencePolicy {
    let (policy, relaxed) = relax_single_host(policy, field, configured, allow_single_host(ctx));
    record_single_host_outcome(ctx, ticker, relaxed);
    policy
}

/// Writes the one warning of a relaxed coin and records the outcome of `ticker` for its activation response
/// ([`single_host_relaxed`]); an activation that did not relax clears an earlier record of the ticker.
pub fn record_single_host_outcome(ctx: &mm2_core::mm_ctx::MmArc, ticker: &str, relaxed: bool) {
    if relaxed {
        common::log::warn!("{}", single_host_warning(ticker));
    }
    if let Ok(coins_ctx) = crate::CoinsContext::from_ctx(ctx) {
        coins_ctx.set_single_host_relaxed(ticker, relaxed);
    }
}

/// Whether the activation of `ticker` that just ran relaxed its swap evidence to a single host: the value of the
/// response field `swap_evidence_single_host`.
pub fn single_host_relaxed(ctx: &mm2_core::mm_ctx::MmArc, ticker: &str) -> bool {
    crate::CoinsContext::from_ctx(ctx)
        .map(|coins_ctx| coins_ctx.is_single_host_relaxed(ticker))
        .unwrap_or(false)
}

/// The one warning of a BCH platform whose SLP token reads were relaxed to its one configured bchd host: the
/// ticker and the kind, no host, no URL.
pub fn single_bchd_host_warning(ticker: &str) -> String {
    format!("{ticker}: SLP token reads relaxed to a single bchd host ({ALLOW_SINGLE_HOST_KEY})")
}

/// Writes the one warning of a BCH platform whose `bchd_urls` were relaxed to one host and records the outcome of
/// `ticker` for its activation response ([`single_bchd_host_relaxed`]). The record is kept apart from the
/// Electrum-list record of the same ticker ([`record_single_host_outcome`]); an activation that did not relax
/// clears an earlier bchd record of the ticker.
pub fn record_single_bchd_host_outcome(ctx: &mm2_core::mm_ctx::MmArc, ticker: &str, relaxed: bool) {
    if relaxed {
        common::log::warn!("{}", single_bchd_host_warning(ticker));
    }
    if let Ok(coins_ctx) = crate::CoinsContext::from_ctx(ctx) {
        coins_ctx.set_single_bchd_host_relaxed(ticker, relaxed);
    }
}

/// Whether the activation of the BCH platform `ticker` that just ran relaxed its SLP token reads to a single bchd
/// host: the value of the response field `swap_evidence_single_bchd_host`.
pub fn single_bchd_host_relaxed(ctx: &mm2_core::mm_ctx::MmArc, ticker: &str) -> bool {
    crate::CoinsContext::from_ctx(ctx)
        .map(|coins_ctx| coins_ctx.is_single_bchd_host_relaxed(ticker))
        .unwrap_or(false)
}

/// A `swap_evidence_node` set for a coin that has no node list (a coin served by its own daemon).
pub fn swap_evidence_field_without_list(ticker: &str, field: Option<&str>) -> Result<(), SwapEvidenceNodeNotInList> {
    match field {
        Some(node) => Err(SwapEvidenceNodeNotInList {
            ticker: ticker.to_owned(),
            node: node_name(node),
        }),
        None => Ok(()),
    }
}

/// Why a read is undetermined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndeterminedReason {
    /// Two nodes answered with different decisions.
    Disagree,
    /// Fewer than two nodes answered (or the coin has no two nodes to ask).
    TooFewAnswers,
    /// The trusted node did not answer; no other node is taken in its place.
    TrustedNodeSilent,
    /// The two answering nodes gave the same decision, but their tips differ by more than the allowed gap
    /// ([`agree_with_tips`]).
    TipGap,
}

/// A read that cannot be decided: the step waits and must not refund or claim on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undetermined {
    pub reason: UndeterminedReason,
    /// For each node asked, its label and a short summary of its answer or its error, for the log line.
    pub per_node: Vec<(String, String)>,
}

/// The start of the text of every undetermined swap read, the one marker the engine matches on (see
/// [`is_undetermined`]).
pub const UNDETERMINED_PREFIX: &str = "swap evidence undetermined: ";

/// The fixed reason of a confirmation wait whose last read did not reach a node.
const CONFIRMATION_READ_FAILED: &str = "the read of the confirmations failed";

/// The text a confirmation wait appends to its "waited too long" error when the last read of the wait did not reach
/// a node (`last_read_failed`): a read that failed is undetermined, never "not confirmed". Empty when the last read
/// was answered. It carries no text of a node.
pub fn read_failed_suffix(last_read_failed: bool) -> String {
    if last_read_failed {
        format!("; {}", undetermined(CONFIRMATION_READ_FAILED, &[]))
    } else {
        String::new()
    }
}

/// The only constructor of the error text of an undetermined read: [`UNDETERMINED_PREFIX`], the `reason` and the
/// node labels (`host[:port]` forms, see [`node_name`], never URLs).
pub fn undetermined(reason: &str, nodes: &[&str]) -> String {
    if nodes.is_empty() {
        format!("{UNDETERMINED_PREFIX}{reason}")
    } else {
        format!("{UNDETERMINED_PREFIX}{reason} ({})", nodes.join(", "))
    }
}

/// The only test of an error text for an undetermined read. It looks for the prefix anywhere in the text, because
/// `try_s!` and `ERR!` put a `file:line]` in front of it. It matches the prefix anywhere, so a lower-layer error
/// that quotes it counts as undetermined; that errs toward waiting, the safe side.
pub fn is_undetermined(err: &str) -> bool { err.contains(UNDETERMINED_PREFIX) }

/// The start of the error text of a search that shows an own payment claimed by the other side while the claim
/// itself is not found (a Tendermint HTLC in the state `Completed`, CRD ch.18, status note of 2026-12-29 after
/// D18.11.3, item 2). The payment is settled, so the wait for the claim has no end by time: a later search finds
/// the claim, or the secret in the module's record.
pub const CLAIM_UNSEEN_PREFIX: &str = "the own payment is claimed and the claim is not found: ";

/// The only constructor of the error text of a claim that is shown and not found: [`CLAIM_UNSEEN_PREFIX`] and the
/// `reason`.
pub fn claim_unseen(reason: &str) -> String { format!("{CLAIM_UNSEEN_PREFIX}{reason}") }

/// The only test of an error text for a claim that is shown and not found. It looks for the prefix anywhere in the
/// text, because `ERR!` puts a `file:line]` in front of it.
pub fn is_claim_unseen(err: &str) -> bool { err.contains(CLAIM_UNSEEN_PREFIX) }

/// The start of the error text of a confirmation wait whose transaction was mined but failed (an EVM receipt with
/// a failed status), the one marker the engine matches on (see [`is_mined_and_failed`]). Only a coin whose mined
/// transactions can fail writes it; a UTXO coin never does.
pub const MINED_AND_FAILED_PREFIX: &str = "transaction mined but failed: ";

/// The only constructor of the error text of a mined transaction that failed: [`MINED_AND_FAILED_PREFIX`] and the
/// transaction hash.
pub fn mined_and_failed(tx_hash: &str) -> String { format!("{MINED_AND_FAILED_PREFIX}{tx_hash}") }

/// The only test of an error text for a mined transaction that failed. Like [`is_undetermined`] it looks for the
/// prefix anywhere in the text, because `ERR!` puts a `file:line]` in front of it.
pub fn is_mined_and_failed(err: &str) -> bool { err.contains(MINED_AND_FAILED_PREFIX) }

impl UndeterminedReason {
    /// Every reason. A new variant fails to compile in [`Self::phrase`] and in the match of the test
    /// `every_reason_is_listed_in_all` until it is handled there; that test then fails until it is listed here.
    pub const ALL: [UndeterminedReason; 4] = [
        UndeterminedReason::Disagree,
        UndeterminedReason::TooFewAnswers,
        UndeterminedReason::TrustedNodeSilent,
        UndeterminedReason::TipGap,
    ];

    /// The fixed phrase of the reason, free of any node label.
    pub fn phrase(&self) -> &'static str {
        match self {
            UndeterminedReason::Disagree => "the nodes disagree",
            UndeterminedReason::TooFewAnswers => "fewer than two nodes answered",
            UndeterminedReason::TrustedNodeSilent => "the trusted node did not answer",
            UndeterminedReason::TipGap => "the tips of the nodes differ too much",
        }
    }
}

/// The label-free kind of an undetermined error text, or `None` when the text carries no marker. The text may be
/// wrapped (`file:line] `). A known reason gives its phrase; a free reason (any other text after the marker, which
/// may carry server names) gives the generic "undetermined". A caller can print the result, never the text.
pub fn undetermined_reason_kind(err: &str) -> Option<&'static str> {
    let at = err.find(UNDETERMINED_PREFIX)?;
    let rest = &err[at + UNDETERMINED_PREFIX.len()..];
    Some(
        UndeterminedReason::ALL
            .iter()
            .map(UndeterminedReason::phrase)
            .find(|phrase| rest.starts_with(phrase))
            .unwrap_or("undetermined"),
    )
}

/// The words of the error of an EVM refund that was not sent because a node showed the payment in another state than
/// sent (`eth_impl`'s refund of a legacy payment): the marker [`is_not_in_sent_state`] matches.
pub const NOT_IN_SENT_STATE: &str = "state is not PAYMENT_STATE_SENT";

/// Whether the error text of a refund send says that the payment is no longer in the sent state. The text may be
/// wrapped (`file:line] `) or formatted with `{:?}`. Such a refusal comes from one node and decides nothing on its
/// own: it only starts the agreed read of the maker's own payment (CRD ch.51, status note of 2026-12-19 after R118,
/// item 4).
pub fn is_not_in_sent_state(err: &str) -> bool { err.contains(NOT_IN_SENT_STATE) }

/// The fixed reason of the read after a failed payment send
/// ([`crate::SwapOps::check_if_my_payment_sent_after_failed_send`]) when no node returns the kept transaction and
/// its nonce is unused. A coin gives it as the reason of [`undetermined`], without node labels.
pub const FAILED_SEND_NONCE_UNUSED: &str =
    "no node returns the transaction of the failed send, but its nonce is unused, so it can still be mined";

/// Whether the error text of the read after a failed payment send says that no node returns the kept transaction
/// and its nonce is unused: the marker of [`undetermined`] followed by [`FAILED_SEND_NONCE_UNUSED`]. The text may
/// be wrapped (`file:line] `), and chain data may follow the reason. No text of a node is looked at.
pub fn is_failed_send_nonce_unused(err: &str) -> bool {
    err.find(UNDETERMINED_PREFIX)
        .is_some_and(|at| err[at + UNDETERMINED_PREFIX.len()..].starts_with(FAILED_SEND_NONCE_UNUSED))
}

/// The start of the error text of a node whose read showed a payment claimed or refunded, but whose read of the
/// spending transaction then failed. Such a node answers against the send of a refund, and is not silent: inside a
/// relaxing scope, [`agree_toward_send`] never takes a single answer toward the send beside it.
pub(crate) const SHOWN_SPENT: &str = "the node shows the payment spent, but its read of the spend failed: ";

/// The error text `error` of a node that showed the payment spent, behind [`SHOWN_SPENT`].
pub(crate) fn shown_spent(error: &str) -> String { format!("{SHOWN_SPENT}{error}") }

/// Whether the error text of a node's read carries [`SHOWN_SPENT`].
pub(crate) fn is_shown_spent(error: &str) -> bool { error.contains(SHOWN_SPENT) }

/// The fixed text that says a send signed nothing because the node is stopping: the wait for the nonce lock of the
/// send ended with the stop of the node, so no nonce was read, nothing was signed and nothing was broadcast. It holds
/// no character that the `{:?}` formatting of a text changes, so it stays in an error text that a swap formats into
/// an abort reason.
pub const SEND_STOPPED_BEFORE_SIGNING: &str = "the send signed nothing because the node is stopping";

/// The error text of a send of `ticker` whose wait for the nonce lock ended because the node is stopping: the
/// marker [`SEND_STOPPED_BEFORE_SIGNING`], the ticker and the stop of the node.
pub fn send_stopped_before_signing_text(ticker: &str) -> String {
    format!(
        "{SEND_STOPPED_BEFORE_SIGNING}: {ticker} send, MM is stopping, aborting sign_and_send_transaction_impl in \
         NONCE_LOCK"
    )
}

/// Whether the error text of a send carries [`SEND_STOPPED_BEFORE_SIGNING`]. The text may be wrapped (`file:line] `)
/// or formatted with `{:?}`.
pub fn is_send_stopped_before_signing(err: &str) -> bool { err.contains(SEND_STOPPED_BEFORE_SIGNING) }

impl Undetermined {
    /// The error text of this read: [`UNDETERMINED_PREFIX`], the reason, and what each node said, as
    /// `(label: summary; label: summary)`. A summary is the decision or the fixed error text of the node's `ask`,
    /// which carries no URL or credential by the contract of [`agree`]. [`undetermined`] builds the labels-only form
    /// for callers without an `Undetermined` value; both start with the prefix.
    pub fn to_err_string(&self) -> String {
        let reason = self.reason.phrase();
        if self.per_node.is_empty() {
            return format!("{UNDETERMINED_PREFIX}{reason}");
        }
        let nodes: Vec<String> = self
            .per_node
            .iter()
            .map(|(label, summary)| format!("{label}: {summary}"))
            .collect();
        format!("{UNDETERMINED_PREFIX}{reason} ({})", nodes.join("; "))
    }
}

impl fmt::Display for Undetermined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.to_err_string()) }
}

/// The outcome of [`agree`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Agreement<A, K> {
    /// The answer taken (the first of the agreeing answers in node order, or the one that proves itself, or the
    /// trusted or own node's) and the decision it carries.
    Agreed {
        answer: A,
        decision: K,
    },
    Undetermined(Undetermined),
}

enum Asked<A, K> {
    Answer { index: usize, answer: A, decision: K },
    Failed { index: usize, error: String },
}

/// Asks `nodes` the same read under `policy` and compares the decisions (CRD ch.51 R100).
///
/// - `ask` asks one node and returns its answer or an error text;
/// - `classify` reduces an answer to the step's decision, which two answers are compared on;
/// - `proves_itself` is `true` for an answer the node cannot be wrong about (a secret whose hash is the swap's
///   secret hash): it is taken alone, at once;
/// - `label` names a node for the log line and for matching the trusted node.
///
/// `label` must return a `host[:port]` form of the node (see [`node_name`]), never a raw URL: it is matched against
/// the trusted node and it appears in the log line of an undetermined read. The per-node texts of an
/// [`Undetermined`] carry what `ask` returns as its error, so an `ask` error must be free of URLs and credentials,
/// as `label` must be.
///
/// A secret that proves itself needs no agreeing read (R100): whenever the read would otherwise end undetermined
/// because too few nodes answered (an `Insufficient` policy, a silent trusted node, fewer than two answers), the nodes
/// not asked yet are asked and an answer that proves itself is taken from any of them. Any other answer of those
/// nodes is ignored and the result stays undetermined with the original reason; a disagreement of two answers is not
/// reopened.
///
/// Each call asks one pair and decides only when that pair agrees: when two answers differ, no third node is asked.
///
/// `ask` must read each node at that node's own tip: comparing the nodes at a common lower height is not allowed for
/// a read that can prove itself, because a node that is behind could hide a claim the other node already shows. Use
/// [`agree_with_tips`] to refuse a pair whose tips are far apart.
pub async fn agree<N, A, K, F, Fut>(
    policy: &SwapEvidencePolicy,
    nodes: &[N],
    label: impl Fn(&N) -> String,
    ask: F,
    classify: impl Fn(&A) -> K,
    proves_itself: impl Fn(&A) -> bool,
) -> Agreement<A, K>
where
    K: PartialEq + fmt::Debug,
    F: Fn(&N) -> Fut,
    Fut: Future<Output = Result<A, String>>,
{
    agree_with_tips(policy, nodes, label, ask, classify, proves_itself, |_| None, 0).await
}

/// [`agree`] with a tip-gap rule. After `proves_itself` (an answer that proves itself is taken at once, whatever the
/// other node says) the two decisions are compared first: different decisions are `Undetermined(Disagree)`, even when
/// the tips are also far apart (the gap is only logged at DEBUG, naming the two node labels). Equal decisions from a
/// pair that both report a tip, the tips differing by more than `max_gap`, are `Undetermined(TipGap)`. So `TipGap`
/// always means "the same answer, tips too far apart", and a caller that keeps a second source for the cases that are
/// not a disagreement cannot use it to outvote a pair that disagreed.
///
/// `tip_of` returns a monotonic tip measure in the same unit as `max_gap`: a block height, or the timestamp of the tip
/// block in seconds, at the caller's choice. `ask` must read each node at that node's own tip; comparing at a common
/// lower height is not allowed for a read that can prove itself.
///
/// Otherwise as [`agree`].
///
/// # Arguments
///
/// - `ask` asks one node and returns its answer or an error text;
/// - `classify` reduces an answer to the step's decision, which two answers are compared on;
/// - `proves_itself` is `true` for an answer the node cannot be wrong about (a secret whose hash is the swap's
///   secret hash): it is taken alone, at once;
/// - `label` names a node for the log line and for matching the trusted node.
///
/// `label` must return a `host[:port]` form of the node (see [`node_name`]), never a raw URL: it is matched against
/// the trusted node and it appears in the log line of an undetermined read. The per-node texts of an
/// [`Undetermined`] carry what `ask` returns as its error, so an `ask` error must be free of URLs and credentials,
/// as `label` must be.
///
/// A secret that proves itself needs no agreeing read (R100): whenever the read would otherwise end undetermined
/// because too few nodes answered (an `Insufficient` policy, a silent trusted node, fewer than two answers), the nodes
/// not asked yet are asked and an answer that proves itself is taken from any of them. Any other answer of those
/// nodes is ignored and the result stays undetermined with the original reason; a disagreement of two answers is not
/// reopened.
///
/// Each call asks one pair and decides only when that pair agrees: when two answers differ, no third node is asked.
pub async fn agree_with_tips<N, A, K, F, Fut>(
    policy: &SwapEvidencePolicy,
    nodes: &[N],
    label: impl Fn(&N) -> String,
    ask: F,
    classify: impl Fn(&A) -> K,
    proves_itself: impl Fn(&A) -> bool,
    tip_of: impl Fn(&A) -> Option<u64>,
    max_gap: u64,
) -> Agreement<A, K>
where
    K: PartialEq + fmt::Debug,
    F: Fn(&N) -> Fut,
    Fut: Future<Output = Result<A, String>>,
{
    agree_inner(
        policy,
        nodes,
        label,
        ask,
        classify,
        proves_itself,
        tip_of,
        max_gap,
        None,
    )
    .await
    .0
}

/// [`agree_with_tips`] that also returns the other answers that agreed with the one taken: the answers of the agreeing
/// pair after the first in node order. It is empty when one answer decides alone (the trusted or own node's, an answer
/// that proves itself) and when the read is undetermined. An answer of a node asked only for an answer that proves
/// itself is never among them. A caller whose agreeing answers carry more than their decision takes it from these
/// (CRD ch.51, status note of 2026-12-19 after R118, item 2: the transaction of a refund log that an agreeing node
/// returned).
pub async fn agree_with_tips_and_peers<N, A, K, F, Fut>(
    policy: &SwapEvidencePolicy,
    nodes: &[N],
    label: impl Fn(&N) -> String,
    ask: F,
    classify: impl Fn(&A) -> K,
    proves_itself: impl Fn(&A) -> bool,
    tip_of: impl Fn(&A) -> Option<u64>,
    max_gap: u64,
) -> (Agreement<A, K>, Vec<A>)
where
    K: PartialEq + fmt::Debug,
    F: Fn(&N) -> Fut,
    Fut: Future<Output = Result<A, String>>,
{
    agree_inner(
        policy,
        nodes,
        label,
        ask,
        classify,
        proves_itself,
        tip_of,
        max_gap,
        None,
    )
    .await
}

/// [`agree_with_tips`] for a read of a refund of the node's own payment. `toward_send` is `true` for a decision that
/// leads toward the send of the refund. Inside a relaxing scope of [`crate::one_host_refund`], under a `TwoNodes` or
/// an `Insufficient` policy, a read that got exactly one answer, with no answer against it, takes that answer when
/// `toward_send` holds for its decision; the scope counts it. A node whose error carries [`SHOWN_SPENT`] is an answer
/// against it: the read is then undetermined as a disagreement. Every other read decides as [`agree_with_tips`].
pub async fn agree_toward_send<N, A, K, F, Fut>(
    policy: &SwapEvidencePolicy,
    nodes: &[N],
    label: impl Fn(&N) -> String,
    ask: F,
    classify: impl Fn(&A) -> K,
    proves_itself: impl Fn(&A) -> bool,
    tip_of: impl Fn(&A) -> Option<u64>,
    max_gap: u64,
    toward_send: impl Fn(&K) -> bool + Sync,
) -> Agreement<A, K>
where
    K: PartialEq + fmt::Debug,
    F: Fn(&N) -> Fut,
    Fut: Future<Output = Result<A, String>>,
{
    agree_toward_send_and_peers(
        policy,
        nodes,
        label,
        ask,
        classify,
        proves_itself,
        tip_of,
        max_gap,
        toward_send,
    )
    .await
    .0
}

/// [`agree_toward_send`] that also returns the other agreeing answers, as [`agree_with_tips_and_peers`] does. A single
/// answer taken in a relaxing scope has no peers.
pub(crate) async fn agree_toward_send_and_peers<N, A, K, F, Fut>(
    policy: &SwapEvidencePolicy,
    nodes: &[N],
    label: impl Fn(&N) -> String,
    ask: F,
    classify: impl Fn(&A) -> K,
    proves_itself: impl Fn(&A) -> bool,
    tip_of: impl Fn(&A) -> Option<u64>,
    max_gap: u64,
    toward_send: impl Fn(&K) -> bool + Sync,
) -> (Agreement<A, K>, Vec<A>)
where
    K: PartialEq + fmt::Debug,
    F: Fn(&N) -> Fut,
    Fut: Future<Output = Result<A, String>>,
{
    agree_inner(
        policy,
        nodes,
        label,
        ask,
        classify,
        proves_itself,
        tip_of,
        max_gap,
        Some(&toward_send),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn agree_inner<N, A, K, F, Fut>(
    policy: &SwapEvidencePolicy,
    nodes: &[N],
    label: impl Fn(&N) -> String,
    ask: F,
    classify: impl Fn(&A) -> K,
    proves_itself: impl Fn(&A) -> bool,
    tip_of: impl Fn(&A) -> Option<u64>,
    max_gap: u64,
    toward_send: Option<&(dyn Fn(&K) -> bool + Sync)>,
) -> (Agreement<A, K>, Vec<A>)
where
    K: PartialEq + fmt::Debug,
    F: Fn(&N) -> Fut,
    Fut: Future<Output = Result<A, String>>,
{
    let insufficient = matches!(policy, SwapEvidencePolicy::Insufficient { .. });
    // Whether a single answer toward the send may be taken (see `agree_toward_send`).
    let relax = toward_send.is_some()
        && (insufficient || matches!(policy, SwapEvidencePolicy::TwoNodes { .. }))
        && crate::one_host_refund::relaxes();
    let labels: Vec<String> = nodes.iter().map(&label).collect();
    let classify = &classify;
    let proves_itself = &proves_itself;
    // The nodes not in `asked`, all at once: the first answer that proves itself, any other answer ignored.
    let proof_from_rest = |asked: Vec<usize>| {
        let pending: FuturesUnordered<_> = (0..nodes.len())
            .filter(|index| !asked.contains(index))
            .map(|index| {
                let future = ask(&nodes[index]);
                async move { future.await.ok() }
            })
            .collect();
        async move {
            let mut pending = pending;
            while let Some(answer) = pending.next().await {
                if let Some(answer) = answer.filter(|answer| proves_itself(answer)) {
                    let decision = classify(&answer);
                    return Some((answer, decision));
                }
            }
            None
        }
    };
    let mut per_node: Vec<(usize, String, String)> = Vec::new();
    let finish = |reason: UndeterminedReason, mut per_node: Vec<(usize, String, String)>| {
        crate::one_host_refund::note_undetermined(reason);
        per_node.sort_by_key(|(index, _, _)| *index);
        Agreement::Undetermined(Undetermined {
            reason,
            per_node: per_node
                .into_iter()
                .map(|(_, label, summary)| (label, summary))
                .collect(),
        })
    };

    // The candidate indexes in the order they are asked, and how many answers decide.
    let (candidates, needed, silent_reason): (Vec<usize>, usize, UndeterminedReason) = match policy {
        SwapEvidencePolicy::Insufficient { .. } if !relax => {
            let agreement = match proof_from_rest(Vec::new()).await {
                Some((answer, decision)) => Agreement::Agreed { answer, decision },
                None => finish(UndeterminedReason::TooFewAnswers, per_node),
            };
            return (agreement, Vec::new());
        },
        // A family that has not adopted R100 reads as today: one routed node, its answer taken.
        SwapEvidencePolicy::OwnDaemon | SwapEvidencePolicy::NotAdopted => {
            ((0..nodes.len()).take(1).collect(), 1, UndeterminedReason::TooFewAnswers)
        },
        SwapEvidencePolicy::Trusted { node } => (
            (0..nodes.len())
                .filter(|index| node_name(node) == node_name(&labels[*index]))
                .collect(),
            1,
            UndeterminedReason::TrustedNodeSilent,
        ),
        // A relaxed `Insufficient` read asks its nodes as a `TwoNodes` read does; it never gets two answers.
        SwapEvidencePolicy::TwoNodes { .. } | SwapEvidencePolicy::Insufficient { .. } => {
            let mut seen: Vec<String> = Vec::new();
            let mut candidates = Vec::new();
            for (index, node_label) in labels.iter().enumerate() {
                let host = node_host(node_label).unwrap_or_else(|| node_label.to_ascii_lowercase());
                if !seen.contains(&host) {
                    seen.push(host);
                    candidates.push(index);
                }
            }
            (candidates, 2, UndeterminedReason::TooFewAnswers)
        },
    };

    let ask_one = |index: usize| {
        let future = ask(&nodes[index]);
        async move {
            match future.await {
                Ok(answer) => {
                    let decision = classify(&answer);
                    Asked::Answer {
                        index,
                        answer,
                        decision,
                    }
                },
                Err(error) => Asked::Failed { index, error },
            }
        }
    };

    let mut next = candidates.into_iter();
    let mut in_flight = FuturesUnordered::new();
    for index in next.by_ref().take(needed) {
        in_flight.push(ask_one(index));
    }
    let mut answers: Vec<(usize, A, K, Option<u64>)> = Vec::new();
    // Whether a node that did not answer showed the payment spent (see [`SHOWN_SPENT`]).
    let mut spent_shown = false;
    while let Some(asked) = in_flight.next().await {
        match asked {
            Asked::Answer {
                index,
                answer,
                decision,
            } => {
                if proves_itself(&answer) {
                    return (Agreement::Agreed { answer, decision }, Vec::new());
                }
                per_node.push((index, labels[index].clone(), format!("{decision:?}")));
                let tip = tip_of(&answer);
                answers.push((index, answer, decision, tip));
                if answers.len() == needed {
                    break;
                }
            },
            Asked::Failed { index, error } => {
                spent_shown |= is_shown_spent(&error);
                per_node.push((index, labels[index].clone(), format!("no answer: {error}")));
                if let Some(index) = next.next() {
                    in_flight.push(ask_one(index));
                }
            },
        }
    }

    if answers.len() < needed {
        let asked: Vec<usize> = per_node.iter().map(|(index, _, _)| *index).collect();
        if let Some((answer, decision)) = proof_from_rest(asked).await {
            return (Agreement::Agreed { answer, decision }, Vec::new());
        }
        let single_toward_send = match (answers.as_slice(), toward_send) {
            ([(_, _, decision, _)], Some(toward_send)) => relax && toward_send(decision),
            _ => false,
        };
        // A node that showed the payment spent answered against the send: the single answer is not taken.
        if single_toward_send && spent_shown {
            let per_node = if insufficient { Vec::new() } else { per_node };
            return (finish(UndeterminedReason::Disagree, per_node), Vec::new());
        }
        if single_toward_send {
            crate::one_host_refund::note_single_answer();
            let (_, answer, decision, _) = answers.remove(0);
            return (Agreement::Agreed { answer, decision }, Vec::new());
        }
        // A single answer of a relaxing scope that does not lead toward the send, with no answer against it, stays
        // undetermined; the scope notes it, so a refund step can tell a refund gate that one host answers "not yet".
        let single_not_toward_send = match (answers.as_slice(), toward_send) {
            ([(_, _, decision, _)], Some(toward_send)) => relax && !spent_shown && !toward_send(decision),
            _ => false,
        };
        if single_not_toward_send {
            crate::one_host_refund::note_single_not_toward_send();
        }
        // An `Insufficient` read ends with the text it has outside the scope, which names no node.
        let per_node = if insufficient { Vec::new() } else { per_node };
        return (finish(silent_reason, per_node), Vec::new());
    }
    answers.sort_by_key(|(index, _, _, _)| *index);
    // The decisions are compared first: two different decisions are a disagreement, whatever the tips are, so
    // `TipGap` always means "the same answer, tips too far apart".
    let tip_gap = match answers.as_slice() {
        [(first, _, _, Some(first_tip)), (second, _, _, Some(second_tip))] => {
            let gap = first_tip.abs_diff(*second_tip);
            (gap > max_gap).then(|| {
                common::log::debug!(
                    "swap evidence: tips differ by {gap}, more than {max_gap}: {} and {}",
                    labels[*first],
                    labels[*second]
                );
            })
        },
        _ => None,
    };
    let (_, answer, decision, _) = answers.remove(0);
    let same = answers.iter().all(|(_, _, other, _)| *other == decision);
    if insufficient {
        // A relaxed `Insufficient` read is never an agreed read under R100: it takes only an answer toward the send,
        // counted as a single answer, and otherwise ends as it ends outside the scope.
        if same && tip_gap.is_none() && toward_send.is_some_and(|toward_send| toward_send(&decision)) {
            crate::one_host_refund::note_single_answer();
            return (Agreement::Agreed { answer, decision }, Vec::new());
        }
        let asked: Vec<usize> = per_node.iter().map(|(index, _, _)| *index).collect();
        let agreement = match proof_from_rest(asked).await {
            Some((answer, decision)) => Agreement::Agreed { answer, decision },
            None => finish(UndeterminedReason::TooFewAnswers, Vec::new()),
        };
        return (agreement, Vec::new());
    }
    if !same {
        return (finish(UndeterminedReason::Disagree, per_node), Vec::new());
    }
    if tip_gap.is_some() {
        // The same answer from nodes whose tips are far apart: undetermined, and the nodes not asked yet may still
        // show a proof.
        let asked: Vec<usize> = per_node.iter().map(|(index, _, _)| *index).collect();
        let agreement = match proof_from_rest(asked).await {
            Some((answer, decision)) => Agreement::Agreed { answer, decision },
            None => finish(UndeterminedReason::TipGap, per_node),
        };
        return (agreement, Vec::new());
    }
    let peers = answers.into_iter().map(|(_, answer, _, _)| answer).collect();
    (Agreement::Agreed { answer, decision }, peers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use std::cell::RefCell;

    fn list(entries: &[&str]) -> Vec<String> { entries.iter().map(|entry| (*entry).to_owned()).collect() }

    /// The policy is logged by its kind only: a trusted node is the operator's field and can carry a credential.
    #[test]
    fn the_policy_kind_names_no_node() {
        let trusted = SwapEvidencePolicy::Trusted {
            node: "https://user:secret@h:443".to_owned(),
        };
        let kind = trusted.kind();
        assert_eq!(kind, "trusted node");
        assert!(
            !kind.contains("secret") && !kind.contains("user"),
            "the kind names a credential"
        );
        for (policy, expected) in [
            (
                SwapEvidencePolicy::TwoNodes {
                    hosts: vec!["a".to_owned(), "b".to_owned()],
                },
                "two nodes",
            ),
            (SwapEvidencePolicy::OwnDaemon, "own daemon"),
            (SwapEvidencePolicy::Insufficient { hosts: 1 }, "too few nodes"),
            (SwapEvidencePolicy::NotAdopted, "not adopted"),
        ] {
            assert_eq!(policy.kind(), expected);
        }
    }

    #[test]
    fn undetermined_marker_survives_wrapping() {
        let text = undetermined("disagree", &["a:1", "b:2"]);
        assert!(is_undetermined(&format!("x.rs:1] {text}")));
        assert!(is_undetermined(&text));
        assert!(!is_undetermined("x.rs:1] connection refused"));
        assert!(!text.contains("://"));
        assert_eq!(text, "swap evidence undetermined: disagree (a:1, b:2)");
        let read = Undetermined {
            reason: UndeterminedReason::TipGap,
            per_node: vec![("a:1".to_owned(), "x".to_owned())],
        };
        assert!(is_undetermined(&read.to_err_string()));
        assert_eq!(read.to_string(), read.to_err_string());
        // the long form carries what each node said
        let disagree = Undetermined {
            reason: UndeterminedReason::Disagree,
            per_node: vec![
                ("a:1".to_owned(), "Claimed".to_owned()),
                ("b:2".to_owned(), "NotSpent".to_owned()),
            ],
        };
        let long = disagree.to_err_string();
        assert_eq!(
            long,
            "swap evidence undetermined: the nodes disagree (a:1: Claimed; b:2: NotSpent)"
        );
        assert_eq!(disagree.to_string(), long);
        assert!(is_undetermined(&long));
        assert!(is_undetermined(&format!("x.rs:1] {long}")));
    }

    #[test]
    fn strip_node_names_replaces_every_label_form() {
        for text in [
            "read failed on node.example",
            "read failed on node.example:50002",
            "read failed on 203.0.113.7",
            "read failed on 203.0.113.7:50002",
            "read failed on [2001:db8::1]:50002",
            "read failed on [2001:db8::1]",
            "read failed on https://node.example:8443/path?key=abc",
            "read failed on wss://[2001:db8::1]:443/ws",
            "read failed on localhost:8545",
            "read failed on host.a1",
            "read failed on srv.net2:50001",
            "read failed on x.y",
            "read failed on NODE.Example.COM:443.",
        ] {
            let stripped = strip_node_names(text, &[]);
            assert_eq!(
                stripped.matches(NODE_PLACEHOLDER).count(),
                1,
                "exactly one node name is replaced"
            );
            assert!(stripped.starts_with("read failed on <node>"), "the kind phrase is kept");
            assert!(!stripped.contains("example") && !stripped.contains("203.0") && !stripped.contains("8545"));
            assert!(!stripped.contains("a1") && !stripped.contains("net2") && !stripped.contains("x.y"));
            assert!(!stripped.contains("2001") && !stripped.contains("abc"));
        }
    }

    #[test]
    fn strip_node_names_keeps_positions_tickers_amounts_and_plain_text() {
        let text = "[taker_swap.rs:1599] BTC.x and KMD:5 send 0.001 BTC 12.5 BTC, txid \
                    3a1fd5b0c4e5d6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f, v1.2.3";
        assert_eq!(strip_node_names(text, &["BTC.x", "KMD:5"]), text);
        let plain = "payment not confirmed after 3 attempts";
        assert_eq!(strip_node_names(plain, &[]), plain);
        assert_eq!(strip_node_names("", &[]), "");
        assert_eq!(
            strip_node_names("[taker_swap.rs:1599] failed via a.example:1", &[]),
            "[taker_swap.rs:1599] failed via <node>"
        );
    }

    #[test]
    fn strip_node_names_keeps_the_positions_the_error_macros_write() {
        let inner: Result<(), String> = ERR!("RPC error: connection to {} failed", "node.example:8545");
        let nested = ERRL!("{}", inner.clone().unwrap_err());
        let nested = ERRL!("{}", nested);
        let stripped = strip_node_names(&nested, &[]);
        assert_eq!(
            stripped,
            nested.replace("node.example:8545", NODE_PLACEHOLDER),
            "only the node name changes"
        );
        assert!(stripped.starts_with("swap_evidence:"), "the position prefix is kept");
        assert_eq!(
            stripped.matches("swap_evidence:").count(),
            3,
            "all three positions are kept"
        );

        let text = "lp_swap:1888] eth:654] RPC error: connection to node.example:8545 failed";
        assert_eq!(
            strip_node_names(text, &[]),
            "lp_swap:1888] eth:654] RPC error: connection to <node> failed"
        );
        assert_eq!(
            strip_node_names("[a.example:1, geth:8545]", &[]),
            "[<node>, <node>]",
            "both items of a list are replaced"
        );
        assert_eq!(strip_node_names("failed on geth:8545", &[]), "failed on <node>");
        // The accepted edge: a text that starts with `name:digits]` reads as a source position.
        assert_eq!(strip_node_names("localhost:8545] x", &[]), "localhost:8545] x");
    }

    #[test]
    fn strip_node_names_of_an_undetermined_text_keeps_prefix_and_kind_only() {
        let text = format!(
            "[swap_evidence.rs:10] {}",
            undetermined(UndeterminedReason::Disagree.phrase(), &[
                "a.example:50002: height 5",
                "203.0.113.7:50001: height 6"
            ])
        );
        let stripped = strip_node_names(&text, &[]);
        assert_eq!(
            stripped,
            format!(
                "[swap_evidence.rs:10] {UNDETERMINED_PREFIX}{}",
                UndeterminedReason::Disagree.phrase()
            )
        );
        assert!(is_undetermined(&stripped), "the stripped text is still undetermined");
        let free = format!("{UNDETERMINED_PREFIX}server b.example said no (c.example:1: x)");
        let stripped = strip_node_names(&free, &[]);
        assert_eq!(stripped, format!("{UNDETERMINED_PREFIX}undetermined"));
    }

    #[test]
    fn undetermined_reason_kind_names_no_label() {
        let long = Undetermined {
            reason: UndeterminedReason::Disagree,
            per_node: vec![
                ("a.example:50002".to_owned(), "Claimed".to_owned()),
                ("b.example:50002".to_owned(), "NotSpent".to_owned()),
            ],
        }
        .to_err_string();
        for text in [long.clone(), format!("x.rs:1] {long}")] {
            let kind = undetermined_reason_kind(&text);
            assert_eq!(kind, Some("the nodes disagree"), "the reason phrase is expected");
            assert!(!kind.unwrap().contains(':'), "the phrase must carry no label");
            assert!(!kind.unwrap().contains("example"), "the phrase must carry no host");
        }
        assert_eq!(undetermined_reason_kind("x.rs:1] connection refused"), None);
    }

    /// The answer "no node returns the kept transaction and its nonce is unused" is recognized by the marker and
    /// its fixed reason, wrapped or followed by chain data; the reason without the marker, another reason, and a
    /// plain error are not.
    #[test]
    fn the_unused_nonce_of_a_failed_send_is_recognized_by_its_fixed_reason() {
        let plain = undetermined(FAILED_SEND_NONCE_UNUSED, &[]);
        let with_detail = undetermined(FAILED_SEND_NONCE_UNUSED, &["nonce 7, count 7"]);
        for text in [plain.clone(), with_detail, format!("eth_swap_evidence.rs:10] {plain}")] {
            assert!(
                is_failed_send_nonce_unused(&text),
                "the fixed reason after the marker is not recognized"
            );
            assert!(is_undetermined(&text), "the answer is not an undetermined one");
        }
        assert!(
            !is_failed_send_nonce_unused(FAILED_SEND_NONCE_UNUSED),
            "the reason without the marker is recognized"
        );
        for reason in UndeterminedReason::ALL {
            assert!(
                !is_failed_send_nonce_unused(&undetermined(reason.phrase(), &[])),
                "another reason is recognized"
            );
        }
        let other = undetermined("the transaction of the failed send is not mined", &[]);
        assert!(!is_failed_send_nonce_unused(&other), "another reason is recognized");
        assert!(
            !is_failed_send_nonce_unused("connection refused"),
            "a plain error is recognized"
        );
        assert!(!is_failed_send_nonce_unused(""), "an empty text is recognized");
    }

    /// The error text of a send that signed nothing because the node is stopping is recognized, plain, wrapped and
    /// after the `{:?}` formatting that the swap states give it; a text without the marker is not, and the marker
    /// is not part of any other fixed text of this module.
    #[test]
    fn the_stop_of_a_send_before_signing_is_recognized_by_its_marker() {
        let text = send_stopped_before_signing_text("ETH");
        assert!(
            text.contains("ETH") && text.contains("MM is stopping"),
            "the text lost its facts"
        );
        let wrapped = format!("eth_impl.rs:1:1] {text:?}");
        let formatted = format!("{:?}", crate::TransactionErr::Plain(wrapped.clone()));
        let in_reason = format!("Maker payment send failed: {formatted:?}");
        for shown in [text.clone(), wrapped, formatted, in_reason] {
            assert!(
                is_send_stopped_before_signing(&shown),
                "the marker is not recognized in a text of a send"
            );
        }
        for other in [
            "",
            "connection refused",
            "MM is stopping, aborting sign_and_send_transaction_impl in NONCE_LOCK",
            FAILED_SEND_NONCE_UNUSED,
        ] {
            assert!(
                !is_send_stopped_before_signing(other),
                "a text without the marker is recognized"
            );
        }
        assert!(
            !is_send_stopped_before_signing(&undetermined(FAILED_SEND_NONCE_UNUSED, &[])),
            "the unused nonce of a failed send carries the marker"
        );
    }

    #[test]
    fn every_reason_gives_its_phrase_and_a_free_reason_the_generic_kind() {
        for reason in UndeterminedReason::ALL {
            let text = Undetermined {
                reason,
                per_node: vec![("a.example:50002".to_owned(), "x".to_owned())],
            }
            .to_err_string();
            assert_eq!(undetermined_reason_kind(&text), Some(reason.phrase()));
        }
        let free = undetermined("srv.example:50002 refused", &["srv.example:50002"]);
        assert_eq!(undetermined_reason_kind(&free), Some("undetermined"));
        assert_eq!(undetermined_reason_kind("plain text"), None);
    }

    #[test]
    fn every_reason_is_listed_in_all() {
        // Exhaustive on purpose (no wildcard): a new variant does not compile here until it is handled.
        fn listed(r: UndeterminedReason) -> bool {
            match r {
                UndeterminedReason::Disagree
                | UndeterminedReason::TooFewAnswers
                | UndeterminedReason::TrustedNodeSilent
                | UndeterminedReason::TipGap => UndeterminedReason::ALL.contains(&r),
            }
        }
        assert!(listed(UndeterminedReason::Disagree));
        assert!(listed(UndeterminedReason::TooFewAnswers));
        assert!(listed(UndeterminedReason::TrustedNodeSilent));
        assert!(listed(UndeterminedReason::TipGap));
    }

    #[test]
    fn node_host_forms() {
        assert_eq!(
            node_host("Electrum.Example.com:50002").as_deref(),
            Some("electrum.example.com")
        );
        assert_eq!(
            node_host("https://Node.Example.com:8545/path?key=1").as_deref(),
            Some("node.example.com")
        );
        assert_eq!(
            node_host("wss://node.example.com/ws").as_deref(),
            Some("node.example.com")
        );
        assert_eq!(node_host("node.example.com").as_deref(), Some("node.example.com"));
        assert_eq!(node_host("[2001:DB8::1]:50002").as_deref(), Some("[2001:db8::1]"));
        assert_eq!(node_host("https://[::1]:8545").as_deref(), Some("[::1]"));
        assert_eq!(
            node_host("https://user:secret@node.example.com/x").as_deref(),
            Some("node.example.com")
        );
        assert_eq!(node_host(""), None);
    }

    #[test]
    fn field_match_rule() {
        let nodes = list(&[
            "a.example.com:50001",
            "a.example.com:50002",
            "wss://B.example.com/ws",
            "https://c.example.com:8545",
        ]);
        // a port in the field must match; no port matches by host
        assert!(node_matches("a.example.com:50002", &nodes[1]));
        assert!(!node_matches("a.example.com:50003", &nodes[1]));
        assert!(node_matches("A.EXAMPLE.COM", &nodes[0]));
        // the scheme is ignored
        assert!(node_matches("https://b.example.com", &nodes[2]));
        assert!(node_matches("b.example.com:443", &nodes[2]));
        assert!(!node_matches("b.example.com:444", &nodes[2]));
        assert!(node_matches("c.example.com:8545", &nodes[3]));
        assert!(node_matches("wss://c.example.com:8545", &nodes[3]));
        let policy = swap_evidence_policy_from("T", Some("a.example.com:50002"), &nodes).unwrap();
        assert_eq!(policy, SwapEvidencePolicy::Trusted { node: nodes[1].clone() });
        // a field outside the list is an error, with the wire shape
        let error = swap_evidence_policy_from("T", Some("z.example.com"), &nodes).unwrap_err();
        assert_eq!(
            error.to_string(),
            "swap_evidence_node z.example.com is not in the node list of T"
        );
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            serde_json::json!({"ticker": "T", "node": "z.example.com"})
        );
        // IPv6
        let v6 = list(&["[::1]:50001", "[::2]:50001"]);
        assert!(swap_evidence_policy_from("T", Some("[::2]:50001"), &v6).is_ok());
        assert!(swap_evidence_policy_from("T", Some("[::2]:50002"), &v6).is_err());
    }

    /// A field that carries a credential is named `host[:port]` only, in the error and in its text.
    #[test]
    fn a_field_outside_the_list_is_named_without_its_credential() {
        let nodes = list(&["a.example:50002"]);
        let error = swap_evidence_policy_from("T", Some("https://user:secret@evil.example:8545/v3/KEY?x=1"), &nodes)
            .unwrap_err();
        assert_eq!(error.node, "evil.example:8545", "the node is not host[:port]");
        let text = error.to_string();
        assert!(!text.contains("secret"), "the text carries the userinfo");
        assert!(!text.contains("KEY"), "the text carries the path");
        assert!(!text.contains("x=1"), "the text carries the query");
        let wire = serde_json::to_string(&error).unwrap();
        assert!(
            !wire.contains("secret") && !wire.contains("KEY"),
            "the wire form carries a credential"
        );
        assert_eq!(node_name("HTTPS://Node.Example.com/v3/KEY"), "node.example.com:443");
    }

    /// One rule for the field match and the Trusted selection: the scheme's default port is written by `node_name`.
    #[test]
    fn node_name_writes_the_default_port_of_a_scheme() {
        assert_eq!(node_name("https://a.example/x"), "a.example:443");
        assert_eq!(node_name("wss://a.example/ws"), "a.example:443");
        assert_eq!(node_name("http://a.example"), "a.example:80");
        assert_eq!(node_name("https://a.example:8545"), "a.example:8545");
        assert_eq!(node_name("a.example:50002"), "a.example:50002");
        assert_eq!(node_name("A.Example"), "a.example");
    }

    /// A trusted https node without a port is found by its own label.
    #[test]
    fn agree_trusted_node_without_a_port_matches_its_label() {
        let entry = "https://walletd.example/";
        let policy = SwapEvidencePolicy::Trusted { node: entry.to_owned() };
        let label = node_name(entry);
        assert_eq!(label, "walletd.example:443");
        let script: Script = vec![("other.example:443", Ok("none")), ("walletd.example:443", Ok("spent"))];
        let (outcome, asked) = run(policy, &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "spent",
            decision: "spent".to_owned()
        });
        assert_eq!(asked, vec![label]);
    }

    /// Ports are compared only when both sides have one.
    #[test]
    fn ports_are_compared_only_when_both_sides_have_one() {
        let bare = list(&["lwd.example"]);
        assert_eq!(
            swap_evidence_policy_from("T", Some("lwd.example:443"), &bare).unwrap(),
            SwapEvidencePolicy::Trusted {
                node: "lwd.example".to_owned()
            }
        );
        assert!(node_matches("lwd.example", "lwd.example:50002"));
        assert!(node_matches("https://lwd.example", "lwd.example"));
        let https = list(&["https://a.example:8443"]);
        assert!(swap_evidence_policy_from("T", Some("a.example:443"), &https).is_err());
        assert!(swap_evidence_policy_from("T", Some("a.example:8443"), &https).is_ok());
        // two explicit ports of one host are still one node for counting
        let policy = swap_evidence_policy_from("T", None, &list(&["a.example:1", "a.example:2"])).unwrap();
        assert_eq!(policy, SwapEvidencePolicy::Insufficient { hosts: 1 });
    }

    #[test]
    fn policy_from_node_lists() {
        let one = swap_evidence_policy_from("T", None, &list(&["a.example.com:50001"])).unwrap();
        assert_eq!(one, SwapEvidencePolicy::Insufficient { hosts: 1 });
        let two_ports =
            swap_evidence_policy_from("T", None, &list(&["a.example.com:50001", "A.example.com:50002"])).unwrap();
        assert_eq!(two_ports, SwapEvidencePolicy::Insufficient { hosts: 1 });
        let schemes =
            swap_evidence_policy_from("T", None, &list(&["https://a.example.com", "wss://a.example.com/ws"])).unwrap();
        assert_eq!(schemes, SwapEvidencePolicy::Insufficient { hosts: 1 });
        let two = swap_evidence_policy_from("T", None, &list(&["a.example.com:50001", "b.example.com:50001"])).unwrap();
        assert_eq!(two, SwapEvidencePolicy::TwoNodes {
            hosts: list(&["a.example.com", "b.example.com"])
        });
        let none = swap_evidence_policy_from("T", None, &[]).unwrap();
        assert_eq!(none, SwapEvidencePolicy::Insufficient { hosts: 0 });
        assert!(swap_evidence_field_without_list("T", None).is_ok());
        assert!(swap_evidence_field_without_list("T", Some("x")).is_err());
    }

    #[test]
    fn the_single_host_switch_defaults_to_true_and_must_be_a_bool() {
        assert!(allow_single_host_from_conf(&serde_json::json!({})).unwrap());
        assert!(allow_single_host_from_conf(&serde_json::json!({ ALLOW_SINGLE_HOST_KEY: null })).unwrap());
        assert!(allow_single_host_from_conf(&serde_json::json!({ ALLOW_SINGLE_HOST_KEY: true })).unwrap());
        assert!(!allow_single_host_from_conf(&serde_json::json!({ ALLOW_SINGLE_HOST_KEY: false })).unwrap());
        for bad in [serde_json::json!("false"), serde_json::json!(0), serde_json::json!([])] {
            let error = allow_single_host_from_conf(&serde_json::json!({ ALLOW_SINGLE_HOST_KEY: bad })).unwrap_err();
            assert!(error.contains(ALLOW_SINGLE_HOST_KEY), "{error}");
        }
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new().into_mm_arc();
        assert!(allow_single_host(&ctx));
        let off = mm2_core::mm_ctx::MmCtxBuilder::new()
            .with_conf(serde_json::json!({ ALLOW_SINGLE_HOST_KEY: false }))
            .into_mm_arc();
        assert!(!allow_single_host(&off));
    }

    #[test]
    fn relax_single_host_cases() {
        let relax = |field: Option<&str>, nodes: &[&str], allow: bool| {
            let nodes = list(nodes);
            let policy = swap_evidence_policy_from("T", field, &nodes).unwrap();
            relax_single_host(policy, field, &nodes, allow)
        };
        // one host: relaxed to the first entry of the host
        assert_eq!(
            relax(None, &["a.example:50002"], true),
            (
                SwapEvidencePolicy::Trusted {
                    node: "a.example:50002".to_owned()
                },
                true
            )
        );
        // the switch off: today's behavior
        assert_eq!(
            relax(None, &["a.example:50002"], false),
            (SwapEvidencePolicy::Insufficient { hosts: 1 }, false)
        );
        // two ports, and http plus wss of one host, are one host; the first entry is trusted
        assert_eq!(
            relax(None, &["a.example:50001", "A.example:50002"], true),
            (
                SwapEvidencePolicy::Trusted {
                    node: "a.example:50001".to_owned()
                },
                true
            )
        );
        assert_eq!(
            relax(None, &["https://a.example", "wss://a.example/ws"], true),
            (
                SwapEvidencePolicy::Trusted {
                    node: "https://a.example".to_owned()
                },
                true
            )
        );
        // two distinct hosts stay strict
        let (policy, relaxed) = relax(None, &["a.example:1", "b.example:1"], true);
        assert!(matches!(policy, SwapEvidencePolicy::TwoNodes { .. }) && !relaxed);
        // a field set: unchanged, not counted as relaxed
        assert_eq!(
            relax(Some("a.example"), &["a.example:50002"], true),
            (
                SwapEvidencePolicy::Trusted {
                    node: "a.example:50002".to_owned()
                },
                false
            )
        );
        // an empty list stays Insufficient
        assert_eq!(
            relax(None, &[], true),
            (SwapEvidencePolicy::Insufficient { hosts: 0 }, false)
        );
        // the other policies are returned as they are
        for policy in [SwapEvidencePolicy::OwnDaemon, SwapEvidencePolicy::NotAdopted] {
            assert_eq!(
                relax_single_host(policy.clone(), None, &list(&["a.example:1"]), true),
                (policy, false)
            );
        }
    }

    #[test]
    fn the_warning_names_the_ticker_and_no_host() {
        let text = single_host_warning("RIN");
        assert_eq!(
            text,
            "RIN: swap evidence relaxed to a single host (swap_evidence_allow_single_host)"
        );
        assert!(!text.contains("example") && !text.contains("://"), "{text}");
    }

    #[test]
    fn the_outcome_is_recorded_per_ticker() {
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new().into_mm_arc();
        assert!(!single_host_relaxed(&ctx, "RIN"));
        let nodes = list(&["a.example:50002"]);
        let policy = swap_evidence_policy_from("RIN", None, &nodes).unwrap();
        let policy = apply_single_host(&ctx, "RIN", policy, None, &nodes);
        assert!(matches!(policy, SwapEvidencePolicy::Trusted { .. }));
        assert!(single_host_relaxed(&ctx, "RIN"));
        assert!(!single_host_relaxed(&ctx, "OTHER"));
        // a later activation that does not relax clears the record
        let two = list(&["a.example:1", "b.example:1"]);
        let policy = swap_evidence_policy_from("RIN", None, &two).unwrap();
        apply_single_host(&ctx, "RIN", policy, None, &two);
        assert!(!single_host_relaxed(&ctx, "RIN"));
    }

    #[test]
    fn debug_form_names_the_host_only() {
        let policy = SwapEvidencePolicy::Trusted {
            node: "https://node.example.com/v3/APIKEY".to_owned(),
        };
        let text = format!("{policy:?}");
        assert!(text.contains("node.example.com") && !text.contains("APIKEY"), "{text}");
    }

    type Script = Vec<(&'static str, Result<&'static str, &'static str>)>;

    /// Runs `agree` over scripted nodes; answers are `(label, result)`. Returns the outcome and the labels asked.
    fn run(
        policy: SwapEvidencePolicy,
        script: &Script,
        proves: &'static [&'static str],
    ) -> (Agreement<&'static str, String>, Vec<String>) {
        let asked = RefCell::new(Vec::new());
        let outcome = block_on(agree(
            &policy,
            script,
            |(label, _)| (*label).to_owned(),
            |(label, result)| {
                asked.borrow_mut().push((*label).to_owned());
                let result = result.map_err(str::to_owned);
                async move { result }
            },
            |answer: &&'static str| answer.split(':').next().unwrap().to_owned(),
            |answer| proves.contains(answer),
        ));
        (outcome, asked.into_inner())
    }

    fn two() -> SwapEvidencePolicy {
        SwapEvidencePolicy::TwoNodes {
            hosts: list(&["a", "b", "c"]),
        }
    }

    #[test]
    fn agree_two_agreeing() {
        let script: Script = vec![("a:1", Ok("spent:1")), ("b:1", Ok("spent:2")), ("c:1", Ok("none"))];
        let (outcome, asked) = run(two(), &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "spent:1",
            decision: "spent".to_owned()
        });
        assert_eq!(asked, vec!["a:1", "b:1"]);
    }

    /// Runs `agree_with_tips_and_peers` over scripted nodes, without a tip-gap rule. Returns the outcome and the other
    /// agreeing answers.
    fn run_with_peers(
        policy: SwapEvidencePolicy,
        script: &Script,
        proves: &'static [&'static str],
    ) -> (Agreement<&'static str, String>, Vec<&'static str>) {
        block_on(agree_with_tips_and_peers(
            &policy,
            script,
            |(label, _)| (*label).to_owned(),
            |(_, result)| {
                let result = result.map_err(str::to_owned);
                async move { result }
            },
            |answer: &&'static str| answer.split(':').next().unwrap().to_owned(),
            |answer| proves.contains(answer),
            |_| None,
            0,
        ))
    }

    /// The other agreeing answers are the answers of the agreeing pair after the one taken, and only those: never the
    /// answer of a node asked only for an answer that proves itself, and none when one answer decides alone or the
    /// read is undetermined (CRD ch.51, status note of 2026-12-19 after R118, item 2).
    #[test]
    fn t81_the_peers_are_the_other_agreeing_answers_only() {
        let proves: &'static [&'static str] = &["secret:s"];
        // A pair agrees: the second answer of the pair is the peer.
        let script: Script = vec![("a:1", Ok("spent:1")), ("b:1", Ok("spent:2")), ("c:1", Ok("spent:3"))];
        let (outcome, peers) = run_with_peers(two(), &script, proves);
        assert!(
            matches!(outcome, Agreement::Agreed { answer: "spent:1", .. }),
            "{outcome:?}"
        );
        assert_eq!(peers, vec!["spent:2"]);
        // The trusted node decides alone: no peer, whatever the other nodes would answer.
        let trusted = SwapEvidencePolicy::Trusted { node: "a:1".to_owned() };
        let (outcome, peers) = run_with_peers(trusted.clone(), &script, proves);
        assert!(
            matches!(outcome, Agreement::Agreed { answer: "spent:1", .. }),
            "{outcome:?}"
        );
        assert!(peers.is_empty(), "{peers:?}");
        // The trusted node is silent and another node proves: its answer is taken, and no plain answer is a peer.
        let script: Script = vec![("a:1", Err("down")), ("b:1", Ok("spent:2")), ("c:1", Ok("secret:s"))];
        let (outcome, peers) = run_with_peers(trusted, &script, proves);
        assert!(
            matches!(outcome, Agreement::Agreed { answer: "secret:s", .. }),
            "{outcome:?}"
        );
        assert!(peers.is_empty(), "{peers:?}");
        // A disagreement: no peer.
        let script: Script = vec![("a:1", Ok("spent:1")), ("b:1", Ok("none"))];
        let (outcome, peers) = run_with_peers(two(), &script, proves);
        assert!(matches!(outcome, Agreement::Undetermined(_)), "{outcome:?}");
        assert!(peers.is_empty(), "{peers:?}");
    }

    #[test]
    fn agree_two_differing_asks_no_third() {
        let script: Script = vec![("a:1", Ok("spent")), ("b:1", Ok("none")), ("c:1", Ok("spent"))];
        let (outcome, asked) = run(two(), &script, &[]);
        match outcome {
            Agreement::Undetermined(u) => {
                assert_eq!(u.reason, UndeterminedReason::Disagree);
                assert_eq!(u.per_node.len(), 2);
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(asked, vec!["a:1", "b:1"]);
    }

    #[test]
    fn agree_skips_a_host_already_asked_and_walks_past_a_failure() {
        let script: Script = vec![
            ("a:1", Err("down")),
            ("a:2", Ok("x")),
            ("b:1", Ok("x")),
            ("c:1", Ok("x")),
        ];
        let (outcome, asked) = run(two(), &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "x",
            decision: "x".to_owned()
        });
        // a:2 is the same host as the failed a:1 and is not asked; b and c answer
        assert_eq!(asked, vec!["a:1", "b:1", "c:1"]);
    }

    #[test]
    fn agree_one_answering_is_undetermined() {
        let script: Script = vec![("a:1", Ok("x")), ("b:1", Err("down")), ("c:1", Err("down"))];
        let (outcome, _) = run(two(), &script, &[]);
        match outcome {
            Agreement::Undetermined(u) => {
                assert_eq!(u.reason, UndeterminedReason::TooFewAnswers);
                assert_eq!(u.per_node.len(), 3);
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn agree_trusted_answering_and_silent() {
        let policy = SwapEvidencePolicy::Trusted { node: "b:1".to_owned() };
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Ok("spent")), ("c:1", Ok("none"))];
        let (outcome, asked) = run(policy.clone(), &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "spent",
            decision: "spent".to_owned()
        });
        assert_eq!(asked, vec!["b:1"]);

        let script: Script = vec![("a:1", Ok("none")), ("b:1", Err("down")), ("c:1", Ok("none"))];
        let (outcome, asked) = run(policy, &script, &[]);
        match outcome {
            Agreement::Undetermined(u) => assert_eq!(u.reason, UndeterminedReason::TrustedNodeSilent),
            other => panic!("{other:?}"),
        }
        // the trusted node is asked first; the others are asked only for a self-proving answer
        assert_eq!(asked.first().map(String::as_str), Some("b:1"));
    }

    #[test]
    fn agree_an_answer_that_proves_itself_is_taken_alone() {
        let script: Script = vec![("a:1", Ok("secret:s")), ("b:1", Err("down"))];
        let (outcome, _) = run(two(), &script, &["secret:s"]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "secret:s",
            decision: "secret".to_owned()
        });
    }

    #[test]
    fn agree_chain_times_both_past_the_lock_agree() {
        // The decision is "past the lock", not the time itself.
        let script: Script = vec![("a:1", Ok("past:1000")), ("b:1", Ok("past:1003"))];
        let (outcome, _) = run(two(), &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "past:1000",
            decision: "past".to_owned()
        });
        let script: Script = vec![("a:1", Ok("past:1000")), ("b:1", Ok("before:990"))];
        let (outcome, _) = run(two(), &script, &[]);
        assert!(matches!(outcome, Agreement::Undetermined(u) if u.reason == UndeterminedReason::Disagree));
    }

    #[test]
    #[ignore = "release gate R100: must pass before tagging 0.5.0"]
    fn r100_release_gate_every_swap_family_adopted() {
        let open: Vec<_> = R100_ADOPTED
            .iter()
            .filter(|(_, adoption)| *adoption == R100Adoption::NotAdopted)
            .map(|(family, _)| *family)
            .collect();
        assert!(
            open.is_empty(),
            "families that swap and have not adopted R100: {open:?}"
        );
    }

    /// `SwapsOff` is tied to the real switches in both directions (CRD ch.51 R100 item 5): a family marked
    /// `SwapsOff` must have its swaps off, and a family whose swaps are on must not be `SwapsOff`, so a lane that
    /// switches swaps on without adopting R100 fails CI. The Solana entry is tied in mm2_main, where its untradable
    /// rule lives.
    #[test]
    fn swaps_off_entries_follow_the_real_switches() {
        for (family, adoption) in R100_ADOPTED {
            let swaps_on = match family {
                SwapFamily::Tendermint => crate::TENDERMINT_SWAPS_AVAILABLE,
                SwapFamily::Tron => crate::TRON_SWAPS_AVAILABLE,
                // Solana: mm2_main `r100_swaps_off_for_solana_follows_the_untradable_rule`.
                SwapFamily::Solana => continue,
                // every other family swaps in the release
                SwapFamily::Utxo
                | SwapFamily::Bch
                | SwapFamily::Slp
                | SwapFamily::Qtum
                | SwapFamily::Qrc20
                | SwapFamily::Evm
                | SwapFamily::Zcoin
                | SwapFamily::Sia => true,
            };
            if *adoption == R100Adoption::SwapsOff {
                assert!(!swaps_on, "a family marked SwapsOff has its swaps switched on");
            }
            if swaps_on {
                assert!(
                    *adoption != R100Adoption::SwapsOff,
                    "a family whose swaps are on is marked SwapsOff"
                );
            }
        }
    }

    #[test]
    fn adoption_table_gates_the_stored_policy() {
        let stored = SwapEvidencePolicy::Insufficient { hosts: 1 };
        for (family, adoption) in R100_ADOPTED {
            let effective = effective_policy(*family, &stored);
            let adopted = *adoption == R100Adoption::Adopted;
            assert_eq!(effective == stored, adopted, "{family:?}");
            assert_eq!(family_adopted(*family), adopted, "{family:?}");
            assert!(adopted || effective == SwapEvidencePolicy::NotAdopted);
        }
    }

    #[test]
    fn agree_not_adopted_takes_the_one_routed_node() {
        let script: Script = vec![("a:1", Ok("spent")), ("b:1", Ok("none"))];
        let (outcome, asked) = run(SwapEvidencePolicy::NotAdopted, &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "spent",
            decision: "spent".to_owned()
        });
        assert_eq!(asked, vec!["a:1"]);
    }

    /// R100: a secret that proves itself is taken from any node when the read would otherwise be undetermined.
    #[test]
    fn agree_a_self_proving_answer_of_another_node_is_taken_when_the_read_is_undetermined() {
        let proves: &'static [&'static str] = &["secret:s"];
        // Insufficient policy, one node answers a self-proving answer
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Ok("secret:s"))];
        let (outcome, _) = run(SwapEvidencePolicy::Insufficient { hosts: 1 }, &script, proves);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "secret:s",
            decision: "secret".to_owned()
        });
        // Trusted node silent, another node proves
        let trusted = SwapEvidencePolicy::Trusted { node: "b:1".to_owned() };
        let script: Script = vec![("a:1", Ok("secret:s")), ("b:1", Err("down"))];
        let (outcome, _) = run(trusted.clone(), &script, proves);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "secret:s",
            decision: "secret".to_owned()
        });
        // Trusted node silent, another node answers a plain answer: it is ignored
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Err("down"))];
        let (outcome, _) = run(trusted, &script, proves);
        match outcome {
            Agreement::Undetermined(u) => {
                assert_eq!(u.reason, UndeterminedReason::TrustedNodeSilent);
                assert_eq!(u.per_node.len(), 1, "the plain answer of the other node is not used");
            },
            other => panic!("{other:?}"),
        }
        // Two nodes of a pair, one silent, a third proves
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Err("down")), ("c:1", Ok("secret:s"))];
        let (outcome, _) = run(two(), &script, proves);
        assert!(matches!(outcome, Agreement::Agreed { .. }));
    }

    type TipScript = Vec<(&'static str, Result<(&'static str, u64), &'static str>)>;

    fn run_tips(
        script: &TipScript,
        max_gap: u64,
        proves: &'static [&'static str],
    ) -> Agreement<(&'static str, u64), String> {
        block_on(agree_with_tips(
            &two(),
            script,
            |(label, _)| (*label).to_owned(),
            |(_, result)| {
                let result = result.map_err(str::to_owned);
                async move { result }
            },
            |answer: &(&'static str, u64)| answer.0.to_owned(),
            |answer| proves.contains(&answer.0),
            |answer| Some(answer.1),
            max_gap,
        ))
    }

    /// A tip gap above the maximum is undetermined, within it the normal comparison runs, and an answer that proves
    /// itself wins whatever the gap.
    #[test]
    fn agree_with_tips_refuses_a_large_gap_and_lets_a_proof_win() {
        // block heights
        let script: TipScript = vec![("a:1", Ok(("none", 1000))), ("b:1", Ok(("none", 1010)))];
        assert!(matches!(run_tips(&script, 5, &[]),
            Agreement::Undetermined(u) if u.reason == UndeterminedReason::TipGap));
        assert!(matches!(run_tips(&script, 10, &[]), Agreement::Agreed { .. }));
        // different decisions within the gap: the normal comparison
        let script: TipScript = vec![("a:1", Ok(("none", 1000))), ("b:1", Ok(("spent", 1001)))];
        assert!(matches!(run_tips(&script, 5, &[]),
            Agreement::Undetermined(u) if u.reason == UndeterminedReason::Disagree));
        // timestamps in seconds, max gap 60
        let script: TipScript = vec![
            ("a:1", Ok(("none", 1_780_000_000))),
            ("b:1", Ok(("none", 1_780_000_045))),
        ];
        assert!(matches!(run_tips(&script, 60, &[]), Agreement::Agreed { .. }));
        let script: TipScript = vec![
            ("a:1", Ok(("none", 1_780_000_000))),
            ("b:1", Ok(("none", 1_780_000_300))),
        ];
        assert!(matches!(run_tips(&script, 60, &[]),
            Agreement::Undetermined(u) if u.reason == UndeterminedReason::TipGap));
        // one node shows a self-proving answer and the gap is huge: the proof is taken
        let script: TipScript = vec![("a:1", Ok(("secret:s", 5))), ("b:1", Ok(("none", 5_000_000)))];
        assert!(matches!(run_tips(&script, 5, &["secret:s"]), Agreement::Agreed {
            answer: ("secret:s", 5),
            ..
        }));
    }

    /// Different decisions with far-apart tips are a disagreement, equal decisions with far-apart tips are a tip gap,
    /// and a self-proving answer wins over both.
    #[test]
    fn agree_with_tips_compares_the_decisions_before_the_gap() {
        let far_apart_different: TipScript = vec![("a:1", Ok(("none", 1000))), ("b:1", Ok(("spent", 9000)))];
        assert!(matches!(run_tips(&far_apart_different, 5, &[]),
            Agreement::Undetermined(u) if u.reason == UndeterminedReason::Disagree));
        let far_apart_equal: TipScript = vec![("a:1", Ok(("none", 1000))), ("b:1", Ok(("none", 9000)))];
        assert!(matches!(run_tips(&far_apart_equal, 5, &[]),
            Agreement::Undetermined(u) if u.reason == UndeterminedReason::TipGap));
        let proof: TipScript = vec![("a:1", Ok(("secret:s", 1000))), ("b:1", Ok(("none", 9000)))];
        assert!(matches!(run_tips(&proof, 5, &["secret:s"]), Agreement::Agreed { .. }));
        let proof_vs_spent: TipScript = vec![("a:1", Ok(("spent", 1000))), ("b:1", Ok(("secret:s", 9000)))];
        assert!(matches!(
            run_tips(&proof_vs_spent, 5, &["secret:s"]),
            Agreement::Agreed { .. }
        ));
    }

    /// A bracketed IPv6 host is never split at a colon inside the brackets.
    #[test]
    fn ipv6_hosts_that_differ_in_the_last_group_stay_two_nodes() {
        let nodes = list(&["[fe80::1:2]:8080", "[fe80::1:3]:8080"]);
        assert_eq!(node_host(&nodes[0]).as_deref(), Some("[fe80::1:2]"));
        assert!(matches!(
            swap_evidence_policy_from("T", None, &nodes).unwrap(),
            SwapEvidencePolicy::TwoNodes { hosts } if hosts.len() == 2
        ));
        assert!(node_matches("[fe80::1:2]:8080", &nodes[0]));
        assert!(!node_matches("[fe80::1:2]:9090", &nodes[0]));
        assert!(node_matches("[fe80::1:2]", &nodes[0]));
        assert!(!node_matches("[fe80::1:2]", &nodes[1]));
        assert_eq!(node_host("[fe80::1:2]").as_deref(), Some("[fe80::1:2]"));
        assert_eq!(node_name("https://[FE80::1:2]:8545/x"), "[fe80::1:2]:8545");
    }

    #[test]
    fn agree_own_daemon_and_insufficient() {
        let script: Script = vec![("d:1", Ok("spent"))];
        let (outcome, _) = run(SwapEvidencePolicy::OwnDaemon, &script, &[]);
        assert_eq!(outcome, Agreement::Agreed {
            answer: "spent",
            decision: "spent".to_owned()
        });
        let script: Script = vec![("d:1", Err("down"))];
        let (outcome, _) = run(SwapEvidencePolicy::OwnDaemon, &script, &[]);
        assert!(matches!(outcome, Agreement::Undetermined(_)));
        let script: Script = vec![("a:1", Ok("x")), ("b:1", Ok("x"))];
        let (outcome, asked) = run(SwapEvidencePolicy::Insufficient { hosts: 1 }, &script, &[]);
        assert!(matches!(outcome, Agreement::Undetermined(u) if u.reason == UndeterminedReason::TooFewAnswers));
        // plain answers are ignored: the read stays undetermined whoever answers
        assert_eq!(asked.len(), 2);
    }

    /// `agree_toward_send` over scripted nodes, where the decisions in `toward` lead toward the send.
    async fn read_toward(
        policy: &SwapEvidencePolicy,
        script: &Script,
        toward: &'static [&'static str],
    ) -> Agreement<&'static str, String> {
        agree_toward_send(
            policy,
            script,
            |(label, _)| (*label).to_owned(),
            |(_, result)| {
                let result = result.map_err(str::to_owned);
                async move { result }
            },
            |answer: &&'static str| answer.split(':').next().unwrap().to_owned(),
            |_| false,
            |_| None,
            0,
            move |decision: &String| toward.contains(&decision.as_str()),
        )
        .await
    }

    /// The outcome of [`read_toward`] outside any scope, in a watching scope and in a relaxing scope, with the number
    /// of single answers each scope counted.
    fn read_in_each_scope(
        policy: &SwapEvidencePolicy,
        script: &Script,
        toward: &'static [&'static str],
    ) -> [(Agreement<&'static str, String>, usize); 3] {
        let outside = block_on(read_toward(policy, script, toward));
        let watching = crate::one_host_refund::OneHostScope::watching();
        let watched = block_on(crate::one_host_refund::within(
            watching.clone(),
            read_toward(policy, script, toward),
        ));
        let relaxing = crate::one_host_refund::OneHostScope::relaxing();
        let relaxed = block_on(crate::one_host_refund::within(
            relaxing.clone(),
            read_toward(policy, script, toward),
        ));
        [
            (outside, 0),
            (watched, watching.single_answers()),
            (relaxed, relaxing.single_answers()),
        ]
    }

    /// T83: one host answers toward the send, the other hosts give no answer: the answer is taken only in a relaxing
    /// scope, which counts it; outside it and in a watching scope the read is undetermined with the text of today.
    #[test]
    fn t83_a_single_answer_toward_the_send_is_taken_only_in_a_relaxing_scope() {
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Err("down")), ("c:1", Err("down"))];
        let [(outside, _), (watched, watched_count), (relaxed, relaxed_count)] =
            read_in_each_scope(&two(), &script, &["none"]);
        assert!(matches!(&outside, Agreement::Undetermined(u) if u.reason == UndeterminedReason::TooFewAnswers));
        assert_eq!(watched, outside);
        assert_eq!(watched_count, 0);
        assert_eq!(relaxed, Agreement::Agreed {
            answer: "none",
            decision: "none".to_owned()
        });
        assert_eq!(relaxed_count, 1);
    }

    /// T83: a single answer that does not lead toward the send, two answers that differ, a silent trusted node and no
    /// answer at all stay undetermined in a relaxing scope, with the same outcome as outside it, and are not counted.
    #[test]
    fn t83_every_other_read_decides_as_outside_the_scope() {
        let away: Script = vec![("a:1", Ok("spent")), ("b:1", Err("down")), ("c:1", Err("down"))];
        let differing: Script = vec![("a:1", Ok("none")), ("b:1", Ok("spent")), ("c:1", Ok("none"))];
        let silent: Script = vec![("a:1", Ok("none")), ("b:1", Err("down"))];
        let nobody: Script = vec![("a:1", Err("down")), ("b:1", Err("down"))];
        let trusted = SwapEvidencePolicy::Trusted { node: "b:1".to_owned() };
        for (policy, script, reason) in [
            (two(), &away, UndeterminedReason::TooFewAnswers),
            (two(), &differing, UndeterminedReason::Disagree),
            (trusted, &silent, UndeterminedReason::TrustedNodeSilent),
            (two(), &nobody, UndeterminedReason::TooFewAnswers),
        ] {
            let [(outside, _), (_, _), (relaxed, relaxed_count)] = read_in_each_scope(&policy, script, &["none"]);
            assert!(matches!(&outside, Agreement::Undetermined(u) if u.reason == reason));
            assert_eq!(relaxed, outside);
            assert_eq!(relaxed_count, 0);
        }
    }

    /// T83: two agreeing answers are taken as before and are not counted as a single answer.
    #[test]
    fn t83_an_agreed_read_is_not_counted() {
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Ok("none"))];
        let [(outside, _), (_, _), (relaxed, relaxed_count)] = read_in_each_scope(&two(), &script, &["none"]);
        assert!(matches!(outside, Agreement::Agreed { .. }));
        assert_eq!(relaxed, outside);
        assert_eq!(relaxed_count, 0);
    }

    /// T83: a list too short for R100 asks its one host in a relaxing scope and takes an answer toward the send. Any
    /// other answer ends with the text of the read outside the scope, which names no node.
    #[test]
    fn t83_a_list_too_short_asks_its_one_host_in_a_relaxing_scope() {
        let policy = SwapEvidencePolicy::Insufficient { hosts: 1 };
        let toward: Script = vec![("a:1", Ok("none"))];
        let [(outside, _), (watched, _), (relaxed, relaxed_count)] = read_in_each_scope(&policy, &toward, &["none"]);
        assert!(matches!(&outside, Agreement::Undetermined(u) if u.reason == UndeterminedReason::TooFewAnswers));
        assert_eq!(watched, outside);
        assert_eq!(relaxed, Agreement::Agreed {
            answer: "none",
            decision: "none".to_owned()
        });
        assert_eq!(relaxed_count, 1);
        for script in [
            vec![("a:1", Ok("spent"))],
            vec![("a:1", Err("down"))],
            vec![("a:1", Ok("spent")), ("b:1", Ok("spent"))],
            vec![("a:1", Ok("none")), ("b:1", Ok("spent"))],
        ] {
            let [(outside, _), (_, _), (relaxed, relaxed_count)] = read_in_each_scope(&policy, &script, &["none"]);
            assert_eq!(relaxed, outside);
            assert!(matches!(&relaxed, Agreement::Undetermined(u) if u.per_node.is_empty()));
            assert_eq!(relaxed_count, 0);
        }
        // Two hosts that answer under a policy too short for R100 are no agreed read: the answer toward the send is
        // taken as a single answer.
        let both: Script = vec![("a:1", Ok("none")), ("b:1", Ok("none"))];
        let [(outside, _), (_, _), (relaxed, relaxed_count)] = read_in_each_scope(&policy, &both, &["none"]);
        assert!(matches!(&outside, Agreement::Undetermined(_)));
        assert!(matches!(relaxed, Agreement::Agreed { .. }));
        assert_eq!(relaxed_count, 1);
    }

    /// A future that is pending at its first poll and wakes its task at once.
    struct YieldOnce(bool);

    impl Future for YieldOnce {
        type Output = ();

        fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
            if self.0 {
                return std::task::Poll::Ready(());
            }
            self.0 = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }

    /// T83: a read of another future, polled on the same thread while the relaxed attempt waits between its polls,
    /// is not relaxed; the attempt's own read after the wait is.
    #[test]
    fn t83_a_read_polled_on_the_same_thread_while_the_attempt_waits_is_not_relaxed() {
        let script: Script = vec![("a:1", Ok("none")), ("b:1", Err("down"))];
        let policy = two();
        let scope = crate::one_host_refund::OneHostScope::relaxing();
        let attempt = crate::one_host_refund::within(scope.clone(), async {
            YieldOnce(false).await;
            read_toward(&policy, &script, &["none"]).await
        });
        let other = async { read_toward(&policy, &script, &["none"]).await };
        let (attempt, other) = block_on(futures::future::join(attempt, other));
        assert!(matches!(attempt, Agreement::Agreed { .. }));
        assert!(matches!(&other, Agreement::Undetermined(u) if u.reason == UndeterminedReason::TooFewAnswers));
        assert_eq!(scope.single_answers(), 1);
    }
}
