//! The request headers of an EVM node (CRD ch.35 R35.1.18): T35.63 and T35.66 with stub nodes that see the headers
//! of every request.

use super::test_support::*;
use super::*;
use crate::eth::alloy_compat::node_set::NonceKind;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::node_headers::{node_request_headers, parse_header_object, HostHeaders};
use crate::node_url::listed_nodes_with_headers;
use alloy::providers::Provider;
use common::{block_on, now_float};
use serde_json::{json, Value as Json};

/// Two nodes on one host with different paths, and a node of another host.
const A1: &str = "https://a.test/k1";
const A2: &str = "https://a.test/k2";
const B: &str = "https://b.test/rpc";
/// Long enough that a stub that answers at once is never silent.
const SILENCE: f64 = 0.4;
/// A distinctive header name and value of a node's own entry, so that a leak can be looked for.
const OWN_NAME: &str = "x-t3563-probe";
const OWN_VALUE: &str = "T3563-OWN-SECRET";
/// A distinctive header name and value of `node_headers`.
const HOST_NAME: &str = "x-t3566-host";
const HOST_VALUE: &str = "T3566-HOST-SECRET";

fn ok(call: &Call, result: &str) -> Reply { Reply::Body(result_body(&call.request, result)) }

/// The host that answered an ordinary request through `transport`.
async fn ask(transport: &AlloyTransport) -> Result<String, TransportError> {
    let provider = provider_from_transport(transport.clone());
    provider.client().request::<_, String>("eth_call", ("0xdead",)).await
}

/// The headers of a node whose own entry carries `own`, with the `node_headers` setting `conf`.
fn headers_of(url: &str, own: Json, conf: &Json) -> RequestHeaders {
    let own = parse_header_object(&own).expect("valid headers");
    let host_headers = HostHeaders::from_conf(conf).expect("a valid setting");
    RequestHeaders::from(node_request_headers(url, own, host_headers.as_ref()))
}

fn value_of(frame: &RequestFrame, name: &str) -> Option<String> {
    frame
        .headers
        .get(name)
        .map(|value| value.to_str().expect("visible ASCII").to_owned())
}

/// T35.63: the own headers of an entry go with every request to that node -- through the failover, on the direct
/// request and on the questions of its check -- and to no other node, not even a node of the same host. A
/// `Content-Type` among them is replaced by the one of a JSON-RPC request.
#[test]
fn t35_63_own_headers_go_with_every_request_to_their_node_only() {
    let own = json!({ "X-T3563-Probe": OWN_VALUE, "Content-Type": "text/plain" });
    let nodes = listed_nodes_with_headers("T3563", vec![
        (A1.to_owned(), headers_of(A1, own, &json!({}))),
        (A2.to_owned(), RequestHeaders::default()),
        (B.to_owned(), RequestHeaders::default()),
    ]);
    // Node 1 and node 2 refuse `eth_call`, so a request through the failover reaches every node.
    let nodes = stub_set_of_nodes(nodes, SILENCE, |call| match call.method.as_str() {
        "eth_chainId" => ok(call, r#""0x1""#),
        "web3_clientVersion" => ok(call, r#""Geth/v1""#),
        _ if call.uri != B => Reply::Body(error_body(&call.request, -32000, "refused")),
        _ => ok(call, &format!("\"{}\"", call.host)),
    });
    assert!(
        block_on(nodes.direct[0].check(now_float())).is_ok(),
        "node 1 failed its check"
    );
    for place in &nodes.places {
        place.pass_for_test(NonceKind::TransactionCount);
    }
    assert_eq!(
        block_on(ask(&nodes.failover)).expect("node 3 answers"),
        "b.test",
        "the request did not reach node 3"
    );
    let _ = block_on(ask(&nodes.direct[0]));

    let frames = nodes.sender.frames();
    let methods_of = |uri: &str| -> Vec<String> {
        frames
            .iter()
            .filter(|(sent_to, _, _)| sent_to == uri)
            .map(|(_, method, _)| method.clone())
            .collect()
    };
    let to_a1 = methods_of(A1);
    assert!(
        to_a1.iter().any(|method| method == "eth_chainId"),
        "node 1 had no check"
    );
    assert_eq!(
        to_a1.iter().filter(|method| *method == "eth_call").count(),
        2,
        "node 1 was not asked directly and through the failover"
    );
    assert!(!methods_of(A2).is_empty(), "node 2 was not asked");
    assert!(!methods_of(B).is_empty(), "node 3 was not asked");
    for (uri, _, frame) in &frames {
        assert_eq!(
            value_of(frame, "content-type").as_deref(),
            Some("application/json"),
            "a request went out without the JSON-RPC content type"
        );
        assert_eq!(
            frame.headers.get_all("content-type").iter().count(),
            1,
            "a second content type went out"
        );
        if uri == A1 {
            assert_eq!(
                value_of(frame, OWN_NAME).as_deref(),
                Some(OWN_VALUE),
                "a request to node 1 lacks its header"
            );
            assert_eq!(frame.headers.len(), 2, "a request to node 1 carries a header too many");
            assert!(frame.no_redirect, "a request to node 1 may follow a redirect");
        } else {
            assert_eq!(frame.headers.len(), 1, "another node got a header of node 1");
            assert!(!frame.no_redirect, "a node without headers changed its redirect rule");
        }
    }
}

/// T35.63: the headers stay with their node through the order the activation draws and through a copy of the
/// transport that evolves its order on its own.
#[test]
fn t35_63_headers_stay_with_their_node_through_reordering() {
    let own = json!({ "X-T3563-Probe": OWN_VALUE });
    let mut listed = listed_nodes_with_headers("T3563", vec![
        (A2.to_owned(), RequestHeaders::default()),
        (A1.to_owned(), headers_of(A1, own, &json!({}))),
    ]);
    listed.reverse();
    let (transport, sender) = stub_transport_of_nodes(listed, 1., vec![], |call| {
        if call.uri == A1 {
            Reply::Fail("connection refused".to_owned())
        } else {
            ok(call, r#""a2""#)
        }
    });
    let copy = transport.with_own_order();
    assert_eq!(block_on(ask(&copy)).expect("node 1 answers"), "a2");
    for (uri, _, frame) in sender.frames() {
        assert_eq!(
            value_of(&frame, OWN_NAME).is_some(),
            uri == A1,
            "a header moved to another node"
        );
    }
    let listed = transport.listed_nodes_for_test();
    let with_headers: Vec<&str> = listed
        .iter()
        .filter(|node| !node.headers.is_empty())
        .map(|node| node.url.as_str())
        .collect();
    assert_eq!(with_headers, [A1], "the headers left their node");
}

/// T35.66: the browser-build request of a node with headers is built with manual redirect handling; a node without
/// headers keeps its request as it was.
#[test]
fn t35_66_a_node_with_headers_is_asked_without_following_a_redirect() {
    let with = headers_of(A1, json!({ "X-T3563-Probe": OWN_VALUE }), &json!({}));
    assert!(
        request_frame(&with).no_redirect,
        "a node with headers may follow a redirect"
    );
    let from_host = headers_of(
        A1,
        json!(null),
        &json!({ "node_headers": { "a.test": { HOST_NAME: HOST_VALUE } } }),
    );
    assert!(
        request_frame(&from_host).no_redirect,
        "a node with headers of its host may follow a redirect"
    );
    assert!(
        !request_frame(&RequestHeaders::default()).no_redirect,
        "a node without headers changed its redirect rule"
    );
    let text = format!("{:?}", request_frame(&with));
    assert!(text.contains("<set>"), "the frame does not say <set>");
    assert!(
        !text.contains(OWN_VALUE) && !text.to_lowercase().contains(OWN_NAME),
        "the frame renders a header"
    );
}

/// T35.66: with headers from both sources, the debug forms of the node entry and of the transport show `<set>`, and
/// no error answer of the node, timeout, all-failed error or log line shows a header name or value.
#[test]
fn t35_66_no_text_shows_a_header_of_either_source() {
    let capturing = install_log_capture();
    let conf = json!({ "node_headers": { "a.test": { HOST_NAME: HOST_VALUE } } });
    let headers = headers_of(A1, json!({ "X-T3563-Probe": OWN_VALUE }), &conf);
    assert_eq!(headers.map().len(), 2, "a source of headers is missing");
    let listed = listed_nodes_with_headers("T3566", vec![
        (A1.to_owned(), headers.clone()),
        (A2.to_owned(), headers),
    ]);
    let mut texts = vec![format!("{:?}", listed[0])];
    assert!(texts[0].contains("headers: <set>"), "the node entry does not say <set>");

    // An error answer of the node, on its own.
    let (alone, _) = stub_transport_of_nodes(vec![listed[0].clone()], 1., vec![], |call| {
        Reply::Body(error_body(&call.request, -32000, "execution reverted"))
    });
    texts.push(format!("{alone:?}"));
    assert!(texts[1].contains("<set>"), "the transport does not say <set>");
    texts.push(block_on(ask(&alone)).expect_err("the node refuses").to_string());
    // A timeout.
    let (silent, _) = stub_transport_of_nodes(vec![listed[0].clone()], 0.05, vec![], |_| Reply::Hang);
    texts.push(block_on(ask(&silent)).expect_err("the node is silent").to_string());
    // The error after every node failed.
    let (failing, _) = stub_transport_of_nodes(listed, 1., vec![], |_| Reply::Http(403, None, "{}".to_owned()));
    texts.push(block_on(ask(&failing)).expect_err("every node fails").to_string());
    if capturing {
        texts.extend(captured_log_lines().into_iter().filter(|line| line.contains("[T3566]")));
    }
    for text in &texts {
        let lower = text.to_lowercase();
        for secret in [
            OWN_NAME,
            HOST_NAME,
            &OWN_VALUE.to_lowercase(),
            &HOST_VALUE.to_lowercase(),
        ] {
            assert!(!lower.contains(secret), "a text shows a header name or value");
        }
    }
}
