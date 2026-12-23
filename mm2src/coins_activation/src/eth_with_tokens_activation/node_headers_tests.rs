//! The request headers of an EVM node on the mmrpc 2.0 route (CRD ch.35 R35.1.18): T35.63, T35.64 and T35.66 end to
//! end against scripted EVM nodes on a local socket that record the headers of every request.

use super::*;
use crate::evm_test_support::*;
use common::block_on;
use mm2_core::mm_ctx::MmCtxBuilder;
use serde_json::json;

type Req = EnablePlatformCoinWithTokensReq<EthWithTokensActivationRequest>;

/// A distinctive header name and value of a node's own entry, so that a leak can be looked for.
const OWN_NAME: &str = "X-T3563-Probe";
const OWN_VALUE: &str = "T3563-OWN-SECRET";
/// A node URL whose userinfo and path carry credentials.
const KEYED_URL: &str = "https://user:T3563PW@rpc.example.org:8545/T3563KEY";

fn request(nodes: Json) -> Req {
    serde_json::from_value(json!({
        "ticker": PLATFORM,
        "nodes": nodes,
        "erc20_tokens_requests": [],
        "swap_contract_address": SWAP_CONTRACT,
    }))
    .expect("a request")
}

fn activate(
    ctx: &MmArc,
    req: Req,
) -> Result<EthWithTokensActivationResult, MmError<EnablePlatformCoinWithTokensError>> {
    block_on(enable_platform_coin_with_tokens::<EthCoin>(ctx.clone(), req))
}

/// The Iguana test context with the `extra` top-level `MM2.json` settings.
fn ctx_with(extra: Json) -> MmArc {
    let mut conf = json!({ "coins": coins_conf() });
    if let (Some(conf), Some(extra)) = (conf.as_object_mut(), extra.as_object()) {
        conf.extend(extra.clone());
    }
    let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
    crypto::CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "evm node headers test passphrase")
        .expect("initialize the crypto context");
    ctx
}

fn healthy(method: &str, params: &Json) -> Reply {
    healthy_node_reply(method, params, 1_500_000_000_000_000_000, 2_000_000)
}

fn seen(requests: &SeenRequests) -> Vec<(String, String)> { requests.lock().unwrap().clone() }

/// The error of a refused activation: its `error_type` and its text.
fn refusal(ctx: &MmArc, req: Req) -> (String, String) {
    let err = error_of(activate(ctx, req), "the activation was not refused");
    let wire = serde_json::to_value(err.get_inner()).expect("a serializable error");
    (
        wire["error_type"].as_str().unwrap_or_default().to_owned(),
        err.get_inner().to_string(),
    )
}

/// Whether `text` shows any of `secrets`, letter case ignored.
fn shows_any(text: &str, secrets: &[&str]) -> bool {
    let text = text.to_lowercase();
    secrets.iter().any(|secret| text.contains(&secret.to_lowercase()))
}

/// T35.63: an entry with headers activates, and every request to that node carries them: the questions of its check
/// and the requests through the coin's failover. Another node of the same host gets none.
#[test]
fn t35_63_an_entry_with_headers_activates_and_every_request_to_it_carries_them() {
    let ctx = iguana_ctx();
    let (failing, to_failing) = spawn_node_seeing(|_, _| Reply::HttpStatus(502));
    let (node, to_node) = spawn_node_seeing(healthy);
    let req = request(json!([
        { "url": failing.url },
        { "url": node.url, "headers": { OWN_NAME: OWN_VALUE } },
    ]));
    activate(&ctx, req).expect("the entry with headers activates");

    let header_line = format!("{}: {}", OWN_NAME.to_lowercase(), OWN_VALUE.to_lowercase());
    let to_node = seen(&to_node);
    assert!(
        to_node.iter().any(|(method, _)| method == "web3_clientVersion"),
        "the node had no check"
    );
    assert!(
        to_node.iter().any(|(method, _)| method == "eth_getBalance"),
        "the node was not asked through the failover"
    );
    assert!(
        to_node.iter().all(|(_, headers)| headers.contains(&header_line)),
        "a request to the node lacks its header"
    );
    assert!(
        to_node
            .iter()
            .all(|(_, headers)| headers.contains("content-type: application/json")),
        "a request to the node lacks the JSON-RPC content type"
    );
    // Whether the other node's check reached it before the activation went on depends on timing; the transport tests
    // show it deterministically. What reached it carries no header of the first.
    assert!(
        seen(&to_failing)
            .iter()
            .all(|(_, headers)| !headers.contains("x-t3563")),
        "another node of the same host got the header"
    );
}

/// T35.63: an invalid name, a name that describes the request itself (`Transfer-Encoding`, `Connection`, letter case
/// ignored), an invalid value, a value that is not a string and a `headers` that is not an object each refuse the
/// activation before any node is asked. The error names the position and the host, and contains no header name or
/// value and no other part of the URL.
#[test]
fn t35_63_invalid_headers_refuse_the_activation_naming_position_and_host() {
    let ctx = iguana_ctx();
    let (node, to_node) = spawn_node_seeing(healthy);
    for headers in [
        json!({ "bad name X-T3563-Probe": "v" }),
        json!({ OWN_NAME: "v", "Transfer-Encoding": "chunked" }),
        json!({ OWN_NAME: "v", "transfer-ENCODING": "chunked" }),
        json!({ OWN_NAME: "v", "Connection": "keep-alive" }),
        json!({ OWN_NAME: "v", "cOnNeCtIoN": "keep-alive" }),
        json!({ OWN_NAME: "T3563-OWN-SECRET\r\nInjected: 1" }),
        json!({ OWN_NAME: 5 }),
        json!(["T3563-OWN-SECRET"]),
        json!("T3563-OWN-SECRET"),
    ] {
        let req = request(json!([
            { "url": node.url },
            { "url": KEYED_URL, "headers": headers },
        ]));
        let (error_type, text) = refusal(&ctx, req);
        assert_eq!(error_type, "InvalidPayload", "the refusal is not InvalidPayload");
        assert!(
            text.contains("EVM node 2 (https://rpc.example.org:8545)"),
            "the error does not name the position and the host"
        );
        assert!(
            !shows_any(&text, &[
                "x-t3563",
                OWN_VALUE,
                "Injected",
                "T3563PW",
                "T3563KEY",
                "transfer-encoding",
                "chunked",
                "connection",
                "keep-alive"
            ]),
            "the error shows a header or a credential"
        );
    }
    assert!(seen(&to_node).is_empty(), "a node was asked before the refusal");
}

/// T35.64: a setting that is not an object, a host name with a scheme, port or path, and an invalid header each refuse
/// the activation of an EVM coin before any node is asked. The error names `node_headers` only.
#[test]
fn t35_64_an_invalid_node_headers_refuses_the_activation_naming_the_key_only() {
    let (node, to_node) = spawn_node_seeing(healthy);
    for setting in [
        json!(["T3564-HOST-SECRET"]),
        json!({ "https://rpc.example.org": { "X-T3564-Probe": "T3564-HOST-SECRET" } }),
        json!({ "rpc.example.org:443": { "X-T3564-Probe": "T3564-HOST-SECRET" } }),
        json!({ "rpc.example.org/v3": { "X-T3564-Probe": "T3564-HOST-SECRET" } }),
        json!({ "rpc.example.org": { "bad name X-T3564-Probe": "T3564-HOST-SECRET" } }),
        json!({ "rpc.example.org": { "X-T3564-Probe": "T3564-HOST-SECRET\nInjected: 1" } }),
    ] {
        let ctx = ctx_with(json!({ "node_headers": setting }));
        let (_, text) = refusal(&ctx, request(json!([{ "url": node.url }])));
        assert!(text.contains("'node_headers'"), "the error does not name node_headers");
        assert!(
            !shows_any(&text, &["rpc.example.org", "x-t3564", "T3564-HOST-SECRET", "Injected"]),
            "the error repeats a configured string"
        );
    }
    assert!(seen(&to_node).is_empty(), "a node was asked before the refusal");
}

/// T35.64: an `http` node gets nothing from `node_headers`, while the headers of its own entry still go with its
/// requests.
#[test]
fn t35_64_an_http_node_gets_nothing_from_node_headers() {
    let ctx = ctx_with(json!({ "node_headers": { "127.0.0.1": { "X-T3564-Probe": "T3564-HOST-SECRET" } } }));
    let (node, to_node) = spawn_node_seeing(healthy);
    activate(
        &ctx,
        request(json!([{ "url": node.url, "headers": { "X-T3564-Own": "mine" } }])),
    )
    .expect("the node activates");
    let to_node = seen(&to_node);
    assert!(!to_node.is_empty(), "the node was not asked");
    assert!(
        to_node.iter().all(|(_, headers)| headers.contains("x-t3564-own: mine")),
        "a request lacks the node's own header"
    );
    assert!(
        to_node.iter().all(|(_, headers)| !headers.contains("x-t3564-probe")),
        "an http node got a header of its host"
    );
}

/// T35.66: the debug forms of the node entry and of the request say `<set>` and show no header name or value.
#[test]
fn t35_66_the_debug_form_of_the_node_entry_shows_no_header() {
    let req = request(json!([{ "url": KEYED_URL, "headers": { OWN_NAME: OWN_VALUE } }]));
    let entry = format!("{:?}", req.request.nodes.as_ref().expect("nodes")[0]);
    assert!(entry.contains("headers: <set>"), "the node entry does not say <set>");
    let whole = format!("{req:?}");
    for text in [entry, whole] {
        assert!(
            !shows_any(&text, &["x-t3563", OWN_VALUE, "T3563PW", "T3563KEY"]),
            "a debug form shows a header or a credential"
        );
    }
}
