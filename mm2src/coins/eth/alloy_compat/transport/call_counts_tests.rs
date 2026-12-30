//! The count of the requests sent to EVM nodes at the level of the transport (CRD ch.35, status note of 2026-12-26
//! after T35.67, item 1; test row T35.68, its first four bullets): one count per attempt at a node, a batch counted by
//! its methods, and the check of a node under `node_check` whatever the caller of the request it comes before.

use super::test_support::*;
use super::*;
use crate::eth::alloy_compat::node_set::NonceKind;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::eth_call_counts::CallTotals;
use alloy::providers::Provider;
use common::block_on;
use common::request_caller::{with_caller, RequestCaller};
use serde_json::Value as Json;
use std::collections::BTreeMap;

const A: &str = "http://a.test";
const B: &str = "http://b.test";
/// Every stub answers at once, so no exchange comes near this.
const SILENCE_S: f64 = 5.;

/// The answer of a node that serves every request with a result.
fn result_of(call: &Call) -> Reply {
    let result = match call.method.as_str() {
        "eth_chainId" => r#""0x1""#,
        "web3_clientVersion" => r#""Geth/v1""#,
        "batch" => return Reply::Body(batch_answer(&call.request)),
        _ => r#""0x1""#,
    };
    Reply::Body(result_body(&call.request, result))
}

/// A result for each request of the batch `request`.
fn batch_answer(request: &Json) -> String {
    let answers: Vec<String> = request
        .as_array()
        .unwrap()
        .iter()
        .map(|single| result_body(single, r#""0x1""#))
        .collect();
    format!("[{}]", answers.join(","))
}

/// The nodes `urls` of one set, all of them past their check, so that a request goes to them in their order.
fn checked_nodes(urls: &[&str], handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> StubNodes {
    let nodes = stub_nodes_of_a_set("TEST", urls, SILENCE_S, handler);
    for place in &nodes.places {
        place.pass_for_test(NonceKind::TransactionCount);
    }
    nodes
}

/// The counts of the node `index` of the set of `nodes`, as `node_status` shows them.
fn node_totals(nodes: &StubNodes, index: usize) -> CallTotals {
    nodes.places[0]
        .set()
        .calls()
        .view()
        .nodes
        .get(index)
        .cloned()
        .unwrap_or_default()
}

/// `{method: count}` of the node at `index` of the set of `nodes`.
fn of_node(nodes: &StubNodes, index: usize) -> BTreeMap<String, u64> { node_totals(nodes, index).by_method }

/// `{caller: {method: count}}` of the set of `nodes`.
fn by_caller(nodes: &StubNodes) -> BTreeMap<&'static str, BTreeMap<String, u64>> {
    let view = nodes.places[0].set().calls().view();
    view.by_caller
        .into_iter()
        .map(|(caller, CallTotals { by_method, .. })| (caller, by_method))
        .collect()
}

fn counts(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
    pairs
        .iter()
        .map(|(method, count)| ((*method).to_owned(), *count))
        .collect()
}

fn block_number(nodes: &StubNodes) -> Result<String, TransportError> {
    let provider = provider_from_transport(nodes.failover.clone());
    block_on(provider.client().request_noparams::<String>("eth_blockNumber"))
}

/// T35.68: a request answered by the first node counts once on that node, under its method, and nowhere else.
#[test]
fn t35_68_a_request_answered_by_the_first_node_counts_once_on_it() {
    let nodes = checked_nodes(&[A, B], result_of);
    block_number(&nodes).expect("the first node answers");
    assert_eq!(nodes.sender.hosts(), ["a.test"], "the request went elsewhere");
    assert_eq!(
        of_node(&nodes, 0),
        counts(&[("eth_blockNumber", 1)]),
        "the count of the node that answered"
    );
    assert_eq!(of_node(&nodes, 1), counts(&[]), "a node that was not asked has a count");
    assert_eq!(
        by_caller(&nodes),
        BTreeMap::from([("other", counts(&[("eth_blockNumber", 1)]))]),
        "the count by caller"
    );
}

/// T35.68: a request that fails at the first node and is answered by the second counts once at each.
#[test]
fn t35_68_a_request_that_fails_at_the_first_node_counts_once_on_each() {
    let nodes = checked_nodes(&[A, B], |call| {
        if call.host == "a.test" {
            Reply::Fail("connection refused".to_owned())
        } else {
            result_of(call)
        }
    });
    block_number(&nodes).expect("the second node answers");
    assert_eq!(
        nodes.sender.hosts(),
        ["a.test", "b.test"],
        "the request did not move on"
    );
    for index in [0, 1] {
        assert_eq!(
            of_node(&nodes, index),
            counts(&[("eth_blockNumber", 1)]),
            "the count of node {index}"
        );
    }
    assert_eq!(
        by_caller(&nodes),
        BTreeMap::from([("other", counts(&[("eth_blockNumber", 2)]))]),
        "the count by caller"
    );
}

/// T35.68: a batch of two methods counts each method once.
#[test]
fn t35_68_a_batch_of_two_methods_counts_each_method_once() {
    let nodes = checked_nodes(&[A], result_of);
    let provider = provider_from_transport(nodes.failover.clone());
    let first = provider
        .client()
        .make_request("eth_blockNumber", ())
        .serialize()
        .unwrap();
    let second = provider.client().make_request("eth_chainId", ()).serialize().unwrap();
    let answer = block_on(nodes.failover.clone().call(RequestPacket::Batch(vec![first, second])))
        .expect("the node answers the batch");
    assert!(matches!(answer, ResponsePacket::Batch(ref answers) if answers.len() == 2));
    assert_eq!(nodes.sender.calls().len(), 1, "the batch did not go out as one body");
    assert_eq!(
        of_node(&nodes, 0),
        counts(&[("eth_blockNumber", 1), ("eth_chainId", 1)]),
        "the count of a batch"
    );
    assert_eq!(node_totals(&nodes, 0).total, 2, "the total of a batch");
}

/// T35.68: the check made before a request counts under `node_check`, also when the request runs under `my_balance`;
/// the request itself counts under `my_balance`.
#[test]
fn t35_68_a_check_before_a_request_counts_under_node_check() {
    // One node that has not passed its check yet: the request waits for the check, then goes to the node. The check
    // passes with the first answer, here that to `eth_chainId`, and sends `web3_clientVersion` after that in the
    // background: the request can be answered before it is sent. The node sees it once it has been counted.
    let (version_sent, version_seen) = std::sync::mpsc::channel();
    let nodes = stub_nodes_of_a_set("TEST", &[A], SILENCE_S, move |call| {
        if call.method == "web3_clientVersion" {
            let _ = version_sent.send(());
        }
        result_of(call)
    });
    let provider = provider_from_transport(nodes.failover.clone());
    let balance = with_caller(RequestCaller::MyBalance, async move {
        provider
            .client()
            .request::<_, String>(
                "eth_getBalance",
                ("0x0000000000000000000000000000000000000001", "latest"),
            )
            .await
    });
    block_on(balance).expect("the node answers after its check");
    version_seen
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the check did not send `web3_clientVersion`");
    assert_eq!(
        by_caller(&nodes),
        BTreeMap::from([
            ("my_balance", counts(&[("eth_getBalance", 1)])),
            ("node_check", counts(&[("eth_chainId", 1), ("web3_clientVersion", 1)])),
        ]),
        "the check counted under the caller of the request"
    );
    assert_eq!(
        of_node(&nodes, 0),
        counts(&[("eth_chainId", 1), ("eth_getBalance", 1), ("web3_clientVersion", 1)]),
        "the count of the node"
    );
}
