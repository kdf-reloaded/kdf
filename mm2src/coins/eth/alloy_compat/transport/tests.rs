//! Unit tests of the multi-node access contract (CRD ch.35 §35.1.F): T35.24 -- T35.27, T35.29, T35.30 and the
//! batch half of T35.33, at the level of the transport with stub nodes.

use super::test_support::*;
use super::*;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::KdfProvider;
use crate::node_url::listed_nodes;
use alloy::providers::Provider;
use common::block_on;
use serde_json::Value as Json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const A: &str = "http://a.test";
const B: &str = "http://b.test";
const C: &str = "http://c.test";
const D: &str = "http://d.test";
/// Short enough for a test, long enough that a stub that answers at once is never cut off.
const CUTOFF: f64 = 0.2;

fn eth_call(provider: &KdfProvider) -> Result<String, TransportError> {
    block_on(provider.client().request::<_, String>("eth_call", ("0xdead",)))
}

/// The direct transport of `node`, the only one of its set.
fn direct_to(node: ListedNode) -> AlloyTransport {
    let set = NodeSet::new(std::slice::from_ref(&node), Default::default());
    AlloyTransport::direct(node, set.places().remove(0), vec![]).unwrap()
}

fn host_of(url: &str) -> String { url.trim_start_matches("http://").to_owned() }

/// Every node named in `failing` answers with `fail`, the others with the result `"0x01"`.
fn failing_nodes(failing: &'static [&'static str], fail: fn(&Call) -> Reply) -> impl Fn(&Call) -> Reply {
    move |call| {
        if failing.iter().any(|f| host_of(f) == call.host) {
            fail(call)
        } else {
            Reply::Body(result_body(&call.request, r#""0x01""#))
        }
    }
}

#[test]
fn t35_24_failover_on_a_json_rpc_error_body() {
    for code in [-32000, 3] {
        let (provider, sender) = stub_provider(&[A, B], CUTOFF, move |call| {
            if call.host == "a.test" {
                Reply::Body(error_body(&call.request, code, "execution reverted"))
            } else {
                Reply::Body(result_body(&call.request, r#""0xabc""#))
            }
        });
        assert_eq!(eth_call(&provider).unwrap(), "0xabc", "code {code}");
        assert_eq!(sender.hosts(), ["a.test", "b.test"], "code {code}");
        // The answering node is first for the next request.
        sender.clear();
        assert_eq!(eth_call(&provider).unwrap(), "0xabc");
        assert_eq!(sender.hosts(), ["b.test"], "code {code}");
    }
}

#[test]
fn t35_24_every_other_failure_of_the_first_node_advances_to_the_second() {
    let failures: [(&str, fn(&Call) -> Reply); 5] = [
        ("HTTP 502", |_| Reply::Fail("HTTP 502 Bad Gateway".to_owned())),
        ("connection refused", |_| {
            Reply::Fail("Transport error: connection refused".to_owned())
        }),
        ("undecodable body", |_| Reply::Body("<html>oops</html>".to_owned())),
        ("batch envelope", |call| {
            Reply::Body(format!(
                r#"[{{"jsonrpc":"2.0","id":{},"result":"0xbad"}}]"#,
                call.request["id"]
            ))
        }),
        ("timeout", |_| Reply::Hang),
    ];
    for (name, fail) in failures {
        let (provider, sender) = stub_provider(&[A, B], CUTOFF, failing_nodes(&[A], fail));
        assert_eq!(eth_call(&provider).unwrap(), "0x01", "{name}");
        assert_eq!(sender.hosts(), ["a.test", "b.test"], "{name}");
    }
}

#[test]
fn a_success_passes_through_byte_for_byte() {
    // Odd spacing and an unusual number format survive: the result is handed on as the node sent it.
    let raw = r#"{ "a" : [1,  2.50 ,   "x"] }"#;
    let (transport, _) = stub_transport(&[A], CUTOFF, move |call| Reply::Body(result_body(&call.request, raw)));
    let provider = provider_from_transport(transport);
    let got: Box<serde_json::value::RawValue> = block_on(provider.client().request("eth_call", ("0xdead",))).unwrap();
    assert_eq!(got.get(), raw);
}

#[test]
fn event_handlers_fire_for_every_attempt() {
    #[derive(Default)]
    struct Counting {
        outgoing: AtomicUsize,
        incoming: AtomicUsize,
    }
    impl RpcTransportEventHandler for Counting {
        fn debug_info(&self) -> String { "counting".to_owned() }

        fn on_outgoing_request(&self, _: &[u8]) { self.outgoing.fetch_add(1, Ordering::SeqCst); }

        fn on_incoming_response(&self, _: &[u8]) { self.incoming.fetch_add(1, Ordering::SeqCst); }

        fn on_connected(&self, _: String) -> Result<(), String> { Ok(()) }
    }
    let counting = Arc::new(Counting::default());
    let shared: RpcTransportEventHandlerShared = counting.clone();
    // Node A answers a JSON-RPC error, node B fails at HTTP level, node C answers.
    let (transport, _) =
        stub_transport_with_handlers(&[A, B, C], CUTOFF, vec![shared], |call| match call.host.as_str() {
            "a.test" => Reply::Body(error_body(&call.request, 3, "revert")),
            "b.test" => Reply::Fail("HTTP 502".to_owned()),
            _ => Reply::Body(result_body(&call.request, r#""0x01""#)),
        });
    let provider = provider_from_transport(transport);
    eth_call(&provider).unwrap();
    assert_eq!(counting.outgoing.load(Ordering::SeqCst), 3, "one per attempt");
    assert_eq!(counting.incoming.load(Ordering::SeqCst), 2, "one per 2xx answer");
}

#[test]
fn t35_25_all_nodes_revert_the_third_nodes_error_names_it() {
    let (provider, sender) = stub_provider(&[A, B, C], CUTOFF, |call| {
        let message = format!("revert from {}", call.host);
        let code = match call.host.as_str() {
            "a.test" => -32000,
            "b.test" => 3,
            _ => 5,
        };
        Reply::Body(error_body(&call.request, code, &message))
    });
    let err = eth_call(&provider).unwrap_err();
    assert_eq!(sender.hosts(), ["a.test", "b.test", "c.test"]);
    // The error-response class, not the transport class: the coin layer sees a node's own answer.
    assert!(err.is_error_resp() && !err.is_transport_error(), "{err}");
    let TransportError::ErrorResp(payload) = &err else {
        panic!("expected an error response, got {err}")
    };
    assert_eq!(payload.code, 5);
    assert_eq!(payload.message, "revert from c.test (node http://c.test)");
}

#[test]
fn t35_25_two_reverts_and_a_cutoff_answer_with_the_second_nodes_error() {
    let (provider, _) = stub_provider(&[A, B, C], CUTOFF, |call| match call.host.as_str() {
        "c.test" => Reply::Hang,
        host => Reply::Body(error_body(&call.request, 3, &format!("revert from {host}"))),
    });
    let err = eth_call(&provider).unwrap_err();
    let TransportError::ErrorResp(payload) = &err else {
        panic!("expected an error response, got {err}")
    };
    assert_eq!(payload.message, "revert from b.test (node http://b.test)");
}

#[test]
fn t35_25_every_node_at_the_cutoff_is_a_generic_error_naming_no_node() {
    let (provider, sender) = stub_provider(&[A, B, C], 0.05, |_| Reply::Hang);
    let err = eth_call(&provider).unwrap_err();
    assert_eq!(sender.hosts().len(), 3);
    assert!(err.is_transport_error(), "{err}");
    let text = err.to_string();
    assert!(text.contains("unreachable"), "{text}");
    for host in ["a.test", "b.test", "c.test"] {
        assert!(!text.contains(host), "{text}");
    }
}

#[test]
fn t35_26_stickiness_and_a_fresh_instance_does_not_inherit_the_order() {
    let all_fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = all_fail.clone();
    let (transport, sender) = stub_transport(&[A, B, C, D], CUTOFF, move |call| {
        let failing = flag.load(Ordering::SeqCst) || matches!(call.host.as_str(), "a.test" | "b.test");
        if failing {
            Reply::Fail("HTTP 502".to_owned())
        } else {
            Reply::Body(result_body(&call.request, r#""0x01""#))
        }
    });
    let provider = provider_from_transport(transport.clone());
    eth_call(&provider).unwrap();
    assert_eq!(sender.hosts(), ["a.test", "b.test", "c.test"]);
    sender.clear();
    // The next request starts at C, then D, then A, then B.
    all_fail.store(true, Ordering::SeqCst);
    eth_call(&provider).unwrap_err();
    assert_eq!(sender.hosts(), ["c.test", "d.test", "a.test", "b.test"]);
    // A transport built for the same nodes (a re-activation) starts from its own, configured order.
    let (fresh, _) = stub_transport(&[A, B, C, D], CUTOFF, |_| Reply::Fail("HTTP 502".to_owned()));
    assert_eq!(fresh.order_labels(), [A, B, C, D]);
}

#[test]
fn t35_26_a_copy_starts_from_the_current_order_and_then_evolves_alone() {
    let (transport, _) = stub_transport(&[A, B, C], CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::Fail("HTTP 502".to_owned()),
        _ => Reply::Body(result_body(&call.request, r#""0x01""#)),
    });
    let platform = provider_from_transport(transport.clone());
    eth_call(&platform).unwrap();
    assert_eq!(transport.order_labels(), [B, C, A]);

    let copy = transport.with_own_order();
    assert_eq!(
        copy.order_labels(),
        [B, C, A],
        "starts from the platform's then-current order"
    );
    let token = provider_from_transport(copy.clone());
    // A request on the copy that has to skip B moves C to the front of the copy only.
    let (skipping, _) = stub_transport(&[B, C, A], CUTOFF, |call| match call.host.as_str() {
        "b.test" => Reply::Fail("HTTP 502".to_owned()),
        _ => Reply::Body(result_body(&call.request, r#""0x01""#)),
    });
    let own = skipping.with_own_order();
    eth_call(&provider_from_transport(own.clone())).unwrap();
    assert_eq!(own.order_labels(), [C, A, B]);
    assert_eq!(skipping.order_labels(), [B, C, A], "the original order is untouched");
    drop(token);
}

#[test]
fn a_shared_provider_shares_the_order() {
    let (transport, _) = stub_transport(&[A, B], CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::Fail("HTTP 502".to_owned()),
        _ => Reply::Body(result_body(&call.request, r#""0x01""#)),
    });
    let platform = provider_from_transport(transport.clone());
    let token = platform.clone();
    eth_call(&token).unwrap();
    assert_eq!(
        transport.order_labels(),
        [B, A],
        "a request through the clone moved the shared order"
    );
}

#[test]
fn t35_27_the_cutoff_moves_on_before_the_lower_layer_would() {
    // A node that never answers is given up at the cutoff, not at the 30 s lower-layer bound.
    let (provider, sender) = stub_provider(&[A, B], 0.1, failing_nodes(&[A], |_| Reply::Hang));
    let started = Instant::now();
    assert_eq!(eth_call(&provider).unwrap(), "0x01");
    let took = started.elapsed().as_secs_f64();
    assert!(took >= 0.1 && took < DIRECT_NODE_TIMEOUT_S, "took {took}");
    assert_eq!(sender.hosts(), ["a.test", "b.test"]);
}

#[test]
fn t35_27_with_four_hanging_nodes_the_request_fails_after_the_sum_of_the_cutoffs_and_not_earlier() {
    let (provider, sender) = stub_provider(&[A, B, C, D], 0.1, |_| Reply::Hang);
    let started = Instant::now();
    assert!(eth_call(&provider).is_err());
    assert_eq!(sender.hosts().len(), 4);
    assert!(
        started.elapsed().as_secs_f64() >= 0.4,
        "four cutoffs of 0.1 s in series"
    );
}

#[test]
fn the_production_bounds_are_ten_seconds_for_failover_and_thirty_for_a_direct_node() {
    assert_eq!(NODE_CUTOFF_S, 10.);
    assert_eq!(DIRECT_NODE_TIMEOUT_S, 30.);
    let failover =
        AlloyTransport::with_event_handlers(listed_nodes("TEST", vec![A.to_owned(), B.to_owned()]), vec![]).unwrap();
    assert_eq!(failover.inner.cutoff_s, NODE_CUTOFF_S);
    // A cut-off exchange of the failover path is kept until the lower-layer bound (CRD ch.35 D35.11).
    assert_eq!(failover.inner.exchange_bound_s, DIRECT_NODE_TIMEOUT_S);
    let direct = direct_to(listed_nodes("TEST", vec![A.to_owned()]).remove(0));
    assert_eq!(direct.inner.cutoff_s, DIRECT_NODE_TIMEOUT_S);
    assert_eq!(direct.inner.exchange_bound_s, DIRECT_NODE_TIMEOUT_S);
    // One node has no later node to move on to: no exchange outlives its cutoff.
    let single = AlloyTransport::with_event_handlers(listed_nodes("TEST", vec![A.to_owned()]), vec![]).unwrap();
    assert_eq!(single.inner.exchange_bound_s, NODE_CUTOFF_S);
}

#[test]
fn t35_30_the_all_failed_text_lists_each_host_once_and_nothing_more() {
    // Two configured URLs on one host (different keys) and a second host.
    let urls = [
        "https://user:secret@rpc.example.org:8545/v3/APIKEY?token=X",
        "https://user:secret@rpc.example.org:8545/v3/OTHERKEY?token=Y",
        "https://other.example.net/key/THIRDKEY",
    ];
    let (provider, _) = stub_provider(&urls, CUTOFF, |call| {
        Reply::Fail(format!("Transport '{}' error: HTTP 502 Bad Gateway", call.uri))
    });
    let err = eth_call(&provider).unwrap_err();
    assert!(err.is_transport_error(), "the failure is not a transport error");
    let text = err.to_string();
    assert_eq!(
        text.matches("https://rpc.example.org:8545").count(),
        1,
        "the first host is not listed exactly once"
    );
    assert_eq!(
        text.matches("https://other.example.net").count(),
        1,
        "the second host is not listed exactly once"
    );
    for secret in [
        "user", "secret", "/v3/", "APIKEY", "OTHERKEY", "THIRDKEY", "token=", "/key/",
    ] {
        assert!(!text.contains(secret), "a credential part is rendered");
    }
    // A transport-class outcome carries no node suffix (R35.1.15).
    assert!(
        !text.contains("(node "),
        "a node suffix is on a transport-class outcome"
    );
}

#[test]
fn t35_30_a_single_node_that_fails_is_named_without_all_nodes_having_failed() {
    let (provider, _) = stub_provider(&[A], CUTOFF, |_| Reply::Fail("HTTP 429 Too Many Requests".to_owned()));
    let err = eth_call(&provider).unwrap_err();
    assert!(err.is_transport_error(), "the failure is not a transport error");
    let text = err.to_string();
    assert!(
        text.ends_with("http://a.test: HTTP 429 Too Many Requests"),
        "the node and its failure do not close the text: {text}"
    );
    assert!(
        !text.contains("all EVM nodes failed"),
        "one node is called all nodes: {text}"
    );

    // The same with a credential in the node's URL: the host alone is named, once.
    let url = "https://user:secret@rpc.example.org:8545/v3/APIKEY?token=X";
    let (provider, _) = stub_provider(&[url], CUTOFF, |call| {
        Reply::Fail(format!("Transport '{}' error: HTTP 429 Too Many Requests", call.uri))
    });
    let text = eth_call(&provider).unwrap_err().to_string();
    assert!(!text.contains("all EVM nodes failed"), "one node is called all nodes");
    assert_eq!(
        text.matches("https://rpc.example.org:8545").count(),
        1,
        "the host is not named exactly once"
    );
    for secret in ["user", "secret", "/v3/", "APIKEY", "token="] {
        assert!(!text.contains(secret), "a credential part is rendered");
    }
}

#[test]
fn t35_30_two_failing_nodes_keep_the_all_failed_listing() {
    let (provider, _) = stub_provider(&[A, B], CUTOFF, |_| Reply::Fail("HTTP 429".to_owned()));
    let text = eth_call(&provider).unwrap_err().to_string();
    assert!(
        text.contains("all EVM nodes failed: http://a.test: HTTP 429; http://b.test: HTTP 429"),
        "the listing changed: {text}"
    );
}

#[test]
fn t35_28_nothing_secret_reaches_a_returned_text_or_a_log_line() {
    let capturing = install_log_capture();
    let url = "https://user:secret@rpc.example.org:8545/v3/APIKEY?token=X";
    let secrets = ["user", "secret", "/v3/APIKEY", "APIKEY", "token=X"];

    // Lower-layer failures that embed the URL in several forms, including a DNS failure.
    let (provider, _) = stub_provider(&[url], CUTOFF, |call| {
        Reply::Fail(format!(
            "Transport '{0}' error: dns error: failed to lookup address information for {0}",
            call.uri
        ))
    });
    let err = eth_call(&provider).unwrap_err().to_string();
    assert!(
        err.contains("https://rpc.example.org:8545"),
        "the host-only form is missing from the text"
    );
    for secret in secrets {
        assert!(!err.contains(secret), "a credential part is rendered");
    }

    // A node that answers a JSON-RPC error whose message mentions its own URL.
    let (provider, _) = stub_provider(&[url], CUTOFF, |call| {
        Reply::Body(error_body(
            &call.request,
            3,
            &format!("execution reverted at {}", call.uri),
        ))
    });
    let err = eth_call(&provider).unwrap_err().to_string();
    assert!(
        err.ends_with("(node https://rpc.example.org:8545)"),
        "the node suffix is not the host-only form"
    );
    for secret in secrets {
        assert!(!err.contains(secret), "a credential part is rendered");
    }

    let lines: Vec<String> = captured_log_lines()
        .into_iter()
        .filter(|line| line.contains("EVM RPC"))
        .collect();
    if capturing {
        assert!(
            lines.iter().any(|line| line
                == "WARN [TEST] EVM RPC https://rpc.example.org:8545 (node 1 of 1) answered eth_call with error 3: \
                    execution reverted at https://rpc.example.org:8545"),
            "the host-only log line is missing"
        );
    }
    for line in &lines {
        for secret in secrets {
            assert!(!line.contains(secret), "a credential part is rendered in a log line");
        }
    }
}

#[test]
fn t35_29_the_node_suffix_is_on_a_json_rpc_outcome_only() {
    let (provider, _) = stub_provider(&[A, B], CUTOFF, |call| {
        if call.host == "b.test" {
            Reply::Body(error_body(&call.request, 3, "execution reverted"))
        } else {
            Reply::Fail("HTTP 502".to_owned())
        }
    });
    let json_rpc = eth_call(&provider).unwrap_err();
    assert!(
        json_rpc
            .to_string()
            .ends_with("execution reverted (node http://b.test)"),
        "{json_rpc}"
    );

    let (provider, _) = stub_provider(&[A, B], CUTOFF, |_| Reply::Fail("HTTP 502".to_owned()));
    let transport = eth_call(&provider).unwrap_err();
    assert!(!transport.to_string().contains("(node "), "{transport}");
}

fn batch_packet(provider: &KdfProvider) -> RequestPacket {
    let first = provider
        .client()
        .make_request("eth_blockNumber", ())
        .serialize()
        .unwrap();
    let second = provider.client().make_request("eth_chainId", ()).serialize().unwrap();
    RequestPacket::Batch(vec![first, second])
}

fn batch_body(request: &Json, error_in_second: bool) -> String {
    let ids: Vec<Json> = request.as_array().unwrap().iter().map(|r| r["id"].clone()).collect();
    let second = if error_in_second {
        format!(
            r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32000,"message":"boom"}}}}"#,
            ids[1]
        )
    } else {
        format!(r#"{{"jsonrpc":"2.0","id":{},"result":"0x2"}}"#, ids[1])
    };
    format!(r#"[{{"jsonrpc":"2.0","id":{},"result":"0x1"}},{}]"#, ids[0], second)
}

#[test]
fn t35_33_a_batch_with_one_error_element_fails_the_node_as_a_whole() {
    let (transport, sender) = stub_transport(&[A, B], CUTOFF, |call| {
        Reply::Body(batch_body(&call.request, call.host == "a.test"))
    });
    let provider = provider_from_transport(transport.clone());
    let packet = batch_packet(&provider);
    let answer = block_on(transport.clone().call(packet)).unwrap();
    assert!(matches!(answer, ResponsePacket::Batch(ref v) if v.len() == 2));
    assert_eq!(sender.hosts(), ["a.test", "b.test"]);
}

#[test]
fn t35_33_a_single_envelope_answering_a_batch_is_a_node_failure() {
    let (transport, sender) = stub_transport(&[A, B], CUTOFF, |call| {
        if call.host == "a.test" {
            Reply::Body(r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#.to_owned())
        } else {
            Reply::Body(batch_body(&call.request, false))
        }
    });
    let provider = provider_from_transport(transport.clone());
    let packet = batch_packet(&provider);
    block_on(transport.clone().call(packet)).unwrap();
    assert_eq!(sender.hosts(), ["a.test", "b.test"]);
}

#[test]
fn an_empty_node_list_is_an_error_not_a_panic() {
    let (transport, _) = stub_transport(&[], CUTOFF, |_| Reply::Hang);
    let provider = provider_from_transport(transport);
    assert!(eth_call(&provider).is_err());
}

// ---- T35.34: coin and list position in node log lines (CRD ch.35 R35.1.16) ----

/// Four nodes of the coin `ticker` on one host, different paths, in the order the request gave them.
fn four_nodes_of(ticker: &str) -> Vec<ListedNode> {
    listed_nodes(
        ticker,
        (1..=4).map(|i| format!("http://same.test/path{i}/KEY{i}")).collect(),
    )
}

/// The captured lines that carry `ticker`'s prefix.
fn lines_of(ticker: &str) -> Vec<String> {
    let prefix = format!("[{ticker}] ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.contains(&prefix))
        .collect()
}

#[test]
fn t35_34_the_warn_and_the_debug_line_have_the_exact_form() {
    let nodes = four_nodes_of("ETC");
    let (transport, _) = stub_transport_of_nodes(vec![nodes[1].clone()], CUTOFF, vec![], |_| Reply::Hang);
    let node = &transport.inner.nodes[0];
    let payload = ErrorPayload {
        code: 3,
        message: "execution reverted".into(),
        data: None,
    };
    assert_eq!(
        answered_with_error_line(node, "eth_call", &payload),
        "[ETC] EVM RPC http://same.test (node 2 of 4) answered eth_call with error 3: execution reverted"
    );
    assert_eq!(
        attempt_failed_line(node, "eth_call", &NodeFailure::Transport("HTTP 502".to_owned()), CUTOFF),
        "[ETC] EVM RPC http://same.test (node 2 of 4) failed eth_call: HTTP 502"
    );
    assert_eq!(
        attempt_failed_line(node, "eth_call", &NodeFailure::Cutoff, 10.),
        "[ETC] EVM RPC http://same.test (node 2 of 4) failed eth_call: no answer within 10 s"
    );
}

#[test]
fn t35_34_the_failover_path_logs_the_coins_ticker_and_the_configured_position() {
    let capturing = install_log_capture();
    // Node 3 of the request answers with an error, node 1 fails on the wire; the request is given in the order
    // 3, 1, 2, 4 (as a shuffle could have drawn it) and each node keeps its configured position.
    let nodes = four_nodes_of("T3534FAIL");
    let drawn = vec![nodes[2].clone(), nodes[0].clone(), nodes[1].clone(), nodes[3].clone()];
    let (transport, _) = stub_transport_of_nodes(drawn, CUTOFF, vec![], |call| {
        if call.uri.contains("path3") {
            Reply::Body(error_body(&call.request, 3, "execution reverted"))
        } else if call.uri.contains("path1") {
            Reply::Fail("HTTP 502".to_owned())
        } else {
            Reply::Body(result_body(&call.request, r#""0x01""#))
        }
    });
    eth_call(&provider_from_transport(transport)).unwrap();
    if !capturing {
        return;
    }
    let lines = lines_of("T3534FAIL");
    let has = |text: &str| lines.iter().any(|l| l.ends_with(text));
    assert!(
        has("[T3534FAIL] EVM RPC http://same.test (node 3 of 4) answered eth_call with error 3: execution reverted"),
        "{lines:?}"
    );
    assert!(
        has("[T3534FAIL] EVM RPC http://same.test (node 1 of 4) failed eth_call: HTTP 502"),
        "{lines:?}"
    );
    // The returned texts are unchanged: no ticker, no position.
    let (failing, _) = stub_provider(&[A], CUTOFF, |call| {
        Reply::Body(error_body(&call.request, 3, "reverted"))
    });
    assert!(
        eth_call(&failing)
            .unwrap_err()
            .to_string()
            .ends_with("reverted (node http://a.test)"),
        "the R35.1.15 suffix is unchanged"
    );
}

#[test]
fn t35_34_a_direct_single_node_transport_reports_the_nodes_place_in_the_coins_list() {
    let nodes = four_nodes_of("XPL");
    let direct = direct_to(nodes[2].clone());
    assert_eq!(
        direct
            .first_node_line("Error x when getting nonce for addr y from node ", "")
            .unwrap(),
        "[XPL] Error x when getting nonce for addr y from node http://same.test (node 3 of 4)"
    );
    let provider = provider_from_transport(direct);
    assert_eq!(
        crate::eth::alloy_compat::provider::direct_node_line(&provider, "n ", ", z").unwrap(),
        "[XPL] n http://same.test (node 3 of 4), z"
    );
}

#[test]
fn t35_34_a_direct_transport_logs_a_failure_with_the_list_position_not_one_of_one() {
    let capturing = install_log_capture();
    let nodes = four_nodes_of("T3534DIRECT");
    let (transport, _) = stub_transport_of_nodes(vec![nodes[1].clone()], DIRECT_NODE_TIMEOUT_S, vec![], |call| {
        Reply::Body(error_body(&call.request, -32000, "nonce too low"))
    });
    assert!(eth_call(&provider_from_transport(transport)).is_err());
    if capturing {
        let lines = lines_of("T3534DIRECT");
        assert!(
            lines.iter().any(|l| l.ends_with(
                "[T3534DIRECT] EVM RPC http://same.test (node 2 of 4) answered eth_call with error -32000: nonce too low"
            )),
            "{lines:?}"
        );
        assert!(lines.iter().all(|l| !l.contains("1 of 1")), "{lines:?}");
    }
}

#[test]
fn t35_34_a_copy_with_its_own_order_keeps_the_ticker_and_the_positions() {
    let capturing = install_log_capture();
    let nodes = four_nodes_of("T3534OWN");
    let drawn = vec![nodes[3].clone(), nodes[1].clone()];
    let (transport, _) = stub_transport_of_nodes(drawn, CUTOFF, vec![], |call| {
        if call.uri.contains("path4") {
            Reply::Fail("HTTP 502".to_owned())
        } else {
            Reply::Body(result_body(&call.request, r#""0x01""#))
        }
    });
    let copy = transport.with_own_order();
    eth_call(&provider_from_transport(copy)).unwrap();
    if capturing {
        let lines = lines_of("T3534OWN");
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with("[T3534OWN] EVM RPC http://same.test (node 4 of 4) failed eth_call: HTTP 502")),
            "{lines:?}"
        );
    }
}

#[test]
fn t35_34_two_coins_on_one_host_differ_in_the_ticker_and_two_nodes_of_a_coin_in_the_position() {
    let capturing = install_log_capture();
    for ticker in ["T3534ONE", "T3534TWO"] {
        let nodes = four_nodes_of(ticker);
        let (transport, _) = stub_transport_of_nodes(nodes[..2].to_vec(), CUTOFF, vec![], |_| {
            Reply::Fail("HTTP 502".to_owned())
        });
        assert!(eth_call(&provider_from_transport(transport)).is_err());
    }
    if capturing {
        for ticker in ["T3534ONE", "T3534TWO"] {
            let lines = lines_of(ticker);
            for position in [1, 2] {
                let wanted =
                    format!("[{ticker}] EVM RPC http://same.test (node {position} of 4) failed eth_call: HTTP 502");
                assert_eq!(
                    lines.iter().filter(|l| l.ends_with(&wanted)).count(),
                    1,
                    "{wanted}: {lines:?}"
                );
            }
        }
    }
}

#[test]
fn t35_36_the_debug_form_of_the_transport_names_each_node_host_only() {
    let urls = [
        "https://user:secret@rpc.example.org:8545/v3/APIKEY?token=X",
        "https://other.example.net/key/THIRDKEY",
    ];
    let (transport, _) = stub_transport(&urls, CUTOFF, |call| {
        Reply::Body(result_body(&call.request, r#""0x01""#))
    });
    let direct = direct_to(listed_nodes("TEST", vec![urls[0].to_owned()]).remove(0));
    for rendered in [
        format!("{transport:?}"),
        format!("{direct:?}"),
        format!("{:#?}", transport.with_own_order()),
    ] {
        assert!(
            rendered.contains("https://rpc.example.org:8545"),
            "the host-only form is missing"
        );
        for secret in ["user", "secret", "/v3/", "APIKEY", "THIRDKEY", "token=", "/key/"] {
            assert!(!rendered.contains(secret), "a credential part is rendered");
        }
    }
}

// ---- T35.37: a cut-off exchange is kept and the first answer wins (CRD ch.35 R35.1.10, D35.11) ----

/// The cutoff of the keep-listening tests. The bound of a kept exchange is three times it, as 30 s are three times
/// 10 s in production.
const SLOW_CUTOFF: f64 = 0.4;

/// `paper_s` seconds of the production scale (10 s cutoff, 30 s exchange bound) in the scaled time of these tests.
fn scaled(paper_s: f64) -> f64 { paper_s * SLOW_CUTOFF / NODE_CUTOFF_S }

/// Every host in `hosts` was asked exactly once and no other host was asked: nothing is sent twice.
fn asked_once(sender: &StubSender, hosts: &[&str]) {
    let mut asked = sender.hosts();
    asked.sort();
    assert_eq!(asked, hosts, "each node asked once");
}

#[test]
fn t35_37_a_slow_first_node_wins_over_a_second_node_that_fails_at_once() {
    // Node A answers 2 s after node B is asked at the cutoff, so 12 s into the request; node B answers HTTP 429 at
    // once. A answers only once B has been asked, so a cutoff that comes late cannot let A answer before it.
    let a = HeldReply::default();
    let (transport, sender) = stub_transport(&[A, B], SLOW_CUTOFF, move |call| match call.host.as_str() {
        "a.test" => a.hold(call),
        _ => {
            a.release(|request| Reply::BodyAfter(scaled(2.), result_body(request, r#""0xaaa""#)));
            Reply::Fail("HTTP 429 Too Many Requests".to_owned())
        },
    });
    let provider = provider_from_transport(transport.clone());
    let started = Instant::now();
    assert_eq!(eth_call(&provider).unwrap(), "0xaaa");
    let took = started.elapsed().as_secs_f64();
    assert!(took >= scaled(12.) * 0.9, "took {took}");
    asked_once(&sender, &["a.test", "b.test"]);
    assert_eq!(transport.order_labels(), [A, B], "the answering node is first");

    // The rotation follows the node that answered, not the node asked last: B is slow and answers 2 s after C has been
    // asked at the cutoff, A and C fail at once.
    let b = HeldReply::default();
    let (transport, sender) = stub_transport(&[A, B, C], SLOW_CUTOFF, move |call| match call.host.as_str() {
        "b.test" => b.hold(call),
        "c.test" => {
            b.release(|request| Reply::BodyAfter(scaled(2.), result_body(request, r#""0xbbb""#)));
            Reply::Fail("HTTP 429 Too Many Requests".to_owned())
        },
        _ => Reply::Fail("HTTP 429 Too Many Requests".to_owned()),
    });
    let provider = provider_from_transport(transport.clone());
    assert_eq!(eth_call(&provider).unwrap(), "0xbbb");
    asked_once(&sender, &["a.test", "b.test", "c.test"]);
    // The answering node first, the node after it behind it, the node that failed before it last.
    assert_eq!(transport.order_labels(), [B, C, A]);
}

#[test]
fn t35_37_the_first_answer_wins_while_a_later_node_is_also_slow() {
    // A answers 15 s into the request. B, asked at the cutoff, would answer at 18 s into the request: 8 s after it
    // was asked.
    let (transport, sender) = stub_transport(&[A, B], SLOW_CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::BodyAfter(scaled(15.), result_body(&call.request, r#""0xaaa""#)),
        _ => Reply::BodyAfter(scaled(8.), result_body(&call.request, r#""0xbbb""#)),
    });
    let provider = provider_from_transport(transport.clone());
    let started = Instant::now();
    assert_eq!(eth_call(&provider).unwrap(), "0xaaa");
    let took = started.elapsed().as_secs_f64();
    assert!(took >= scaled(15.) * 0.9, "took {took}");
    asked_once(&sender, &["a.test", "b.test"]);
    assert_eq!(transport.order_labels(), [A, B]);
}

#[test]
fn t35_37_a_late_answer_stops_the_walk_before_the_next_node_is_asked() {
    // A answers 12 s in, B hangs from the cutoff on; C would be asked at 20 s, but A has answered by then.
    let (provider, sender) = stub_provider(&[A, B, C], SLOW_CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::BodyAfter(scaled(12.), result_body(&call.request, r#""0xaaa""#)),
        "b.test" => Reply::Hang,
        _ => Reply::Body(result_body(&call.request, r#""0xccc""#)),
    });
    assert_eq!(eth_call(&provider).unwrap(), "0xaaa");
    asked_once(&sender, &["a.test", "b.test"]);
}

#[test]
fn t35_37_a_late_failure_of_an_earlier_node_does_not_end_the_wait_for_the_node_being_asked() {
    // A fails 12 s in, while B (asked at the cutoff) is still being waited for; B answers 5 s after it was asked.
    let (transport, sender) = stub_transport(&[A, B], SLOW_CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::FailAfter(scaled(12.), "HTTP 502 Bad Gateway".to_owned()),
        _ => Reply::BodyAfter(scaled(5.), result_body(&call.request, r#""0xbbb""#)),
    });
    let provider = provider_from_transport(transport.clone());
    assert_eq!(eth_call(&provider).unwrap(), "0xbbb");
    asked_once(&sender, &["a.test", "b.test"]);
    assert_eq!(transport.order_labels(), [B, A]);
}

#[test]
fn t35_37_when_every_node_fails_fast_the_error_and_the_timing_are_unchanged() {
    let (provider, sender) = stub_provider(&[A, B, C], SLOW_CUTOFF, |_| Reply::Fail("HTTP 429".to_owned()));
    let started = Instant::now();
    let text = eth_call(&provider).unwrap_err().to_string();
    let took = started.elapsed().as_secs_f64();
    assert!(took < 2. * SLOW_CUTOFF, "no wait for a cutoff, took {took}");
    let listing = "http://a.test: HTTP 429; http://b.test: HTTP 429; http://c.test: HTTP 429";
    assert_eq!(text, format!("all EVM nodes failed: {listing}"));
    asked_once(&sender, &["a.test", "b.test", "c.test"]);

    // The same for JSON-RPC errors: the last node's error, at once.
    let (provider, sender) = stub_provider(&[A, B], SLOW_CUTOFF, |call| {
        Reply::Body(error_body(&call.request, 3, &format!("revert from {}", call.host)))
    });
    let started = Instant::now();
    let err = eth_call(&provider).unwrap_err();
    let took = started.elapsed().as_secs_f64();
    assert!(took < 2. * SLOW_CUTOFF, "no wait for a cutoff, took {took}");
    let TransportError::ErrorResp(payload) = &err else {
        panic!("expected an error response, got {err}")
    };
    assert_eq!(payload.message, "revert from b.test (node http://b.test)");
    asked_once(&sender, &["a.test", "b.test"]);
}

#[test]
fn t35_37_when_every_node_times_out_the_text_is_unchanged_and_the_request_ends_at_its_bound() {
    let (provider, sender) = stub_provider(&[A, B, C], SLOW_CUTOFF, |_| Reply::Hang);
    let started = Instant::now();
    let err = eth_call(&provider).unwrap_err();
    let took = started.elapsed().as_secs_f64();
    // Two cutoffs to reach the third node, then that node's exchange runs to its bound of three cutoffs:
    // (N - 1) x 10 s + 30 s on the production scale.
    let expected = 2. * SLOW_CUTOFF + 3. * SLOW_CUTOFF;
    assert!(took >= expected * 0.98 && took < expected + 0.8, "took {took}");
    assert!(err.is_transport_error(), "{err}");
    let unreachable = format!("EVM nodes unreachable: no node answered within {SLOW_CUTOFF} s");
    assert_eq!(err.to_string(), unreachable);
    asked_once(&sender, &["a.test", "b.test", "c.test"]);
    // Every exchange was given the bound of a kept exchange, so that the work it starts ends by it.
    let bounds = sender.bounds();
    assert_eq!(bounds.len(), 3);
    assert!(bounds.iter().all(|b| (b - 3. * SLOW_CUTOFF).abs() < 1e-9), "{bounds:?}");
}

#[test]
fn t35_37_a_kept_exchange_that_fails_late_is_that_nodes_failure_not_a_cutoff() {
    // A fails 12 s in with a 502; B fails at once with a 429 when asked at the cutoff.
    let (provider, sender) = stub_provider(&[A, B], SLOW_CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::FailAfter(scaled(12.), "HTTP 502 Bad Gateway".to_owned()),
        _ => Reply::Fail("HTTP 429 Too Many Requests".to_owned()),
    });
    let text = eth_call(&provider).unwrap_err().to_string();
    let listing = "http://a.test: HTTP 502 Bad Gateway; http://b.test: HTTP 429 Too Many Requests";
    assert_eq!(text, format!("all EVM nodes failed: {listing}"));
    asked_once(&sender, &["a.test", "b.test"]);

    // A late JSON-RPC error of the first node, then a cutoff of the second: the last non-cutoff failure is A's.
    let (provider, sender) = stub_provider(&[A, B], SLOW_CUTOFF, |call| match call.host.as_str() {
        "a.test" => Reply::BodyAfter(scaled(12.), error_body(&call.request, 3, "revert")),
        _ => Reply::Hang,
    });
    let err = eth_call(&provider).unwrap_err();
    let TransportError::ErrorResp(payload) = &err else {
        panic!("expected an error response, got {err}")
    };
    assert_eq!(payload.message, "revert (node http://a.test)");
    asked_once(&sender, &["a.test", "b.test"]);
}

#[test]
fn t35_37_a_single_node_transport_is_unchanged() {
    // The node that is silent at the cutoff ends the request there, not at three times the cutoff.
    let (provider, sender) = stub_provider(&[A], SLOW_CUTOFF, |_| Reply::Hang);
    let started = Instant::now();
    let text = eth_call(&provider).unwrap_err().to_string();
    let took = started.elapsed().as_secs_f64();
    assert!(took >= SLOW_CUTOFF * 0.98 && took < 2. * SLOW_CUTOFF, "took {took}");
    let unreachable = format!("EVM nodes unreachable: no node answered within {SLOW_CUTOFF} s");
    assert_eq!(text, unreachable);
    assert_eq!(sender.bounds(), [SLOW_CUTOFF], "the exchange is bound by the cutoff");

    // An answer after the cutoff is not used.
    let (provider, sender) = stub_provider(&[A], SLOW_CUTOFF, |call| {
        Reply::BodyAfter(scaled(12.), result_body(&call.request, r#""0xaaa""#))
    });
    assert!(eth_call(&provider).is_err());
    asked_once(&sender, &["a.test"]);
}

#[test]
fn t35_37_the_kept_exchange_and_its_late_answer_are_logged_by_host_only_name() {
    let capturing = install_log_capture();
    let nodes = four_nodes_of("T3537LOG");
    let (transport, _) = stub_transport_of_nodes(nodes[..2].to_vec(), SLOW_CUTOFF, vec![], |call| {
        if call.uri.contains("path1") {
            Reply::BodyAfter(scaled(12.), result_body(&call.request, r#""0xaaa""#))
        } else {
            Reply::Fail("HTTP 429".to_owned())
        }
    });
    let provider = provider_from_transport(transport.clone());
    assert_eq!(eth_call(&provider).unwrap(), "0xaaa");
    let node = &transport.inner.nodes[0];
    let listening = still_listening_line(node, "eth_call", SLOW_CUTOFF);
    let late = late_answer_line(node, "eth_call");
    assert_eq!(
        listening,
        "[T3537LOG] EVM RPC http://same.test (node 1 of 4) has no answer to eth_call within 0.4 s, still listening"
    );
    assert_eq!(
        late,
        "[T3537LOG] EVM RPC http://same.test (node 1 of 4) answered eth_call after its cutoff; the answer is used"
    );
    if capturing {
        let lines = lines_of("T3537LOG");
        for wanted in [&listening, &late] {
            let count = lines.iter().filter(|l| l.ends_with(wanted.as_str())).count();
            assert_eq!(count, 1, "{wanted}: {lines:?}");
        }
        for line in &lines {
            for secret in ["path1", "KEY1"] {
                assert!(!line.contains(secret), "a URL part is rendered in a log line");
            }
        }
    }
}

#[test]
fn install_log_capture_answers_the_same_to_concurrent_callers() {
    const CALLERS: usize = 8;
    let barrier = Arc::new(std::sync::Barrier::new(CALLERS));
    let handles: Vec<_> = (0..CALLERS)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                install_log_capture()
            })
        })
        .collect();
    let answers: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
    assert_eq!(install_log_capture(), answers[0]);
}

#[test]
fn captured_log_lines_of_this_thread_leaves_out_the_lines_of_other_threads() {
    let capturing = install_log_capture();
    let own = "THREADSCOPE own line";
    let foreign = "THREADSCOPE line of another thread";

    common::log::warn!("{own}");
    std::thread::spawn(move || common::log::warn!("{foreign}"))
        .join()
        .unwrap();

    let mine = captured_log_lines_of_this_thread();
    assert!(!mine.iter().any(|l| l.contains(foreign)), "{mine:?}");
    if capturing {
        assert_eq!(mine.iter().filter(|l| l.contains(own)).count(), 1, "{mine:?}");
        // The process-wide list still holds both lines.
        let all = captured_log_lines();
        assert_eq!(all.iter().filter(|l| l.contains(own)).count(), 1);
        assert_eq!(all.iter().filter(|l| l.contains(foreign)).count(), 1);
    }
}
