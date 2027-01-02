//! The nodes of an EVM coin under the node-health model (CRD ch.35, status note of 2026-12-16 after T35.47), over real
//! HTTP: what the status, the headers and the body of an answer become on the way from the socket to the caller.

use super::alloy_compat::node_set::NodeSet;
use super::alloy_compat::{build_provider, KdfProvider};
use super::eth_activation::{probe_eth_nodes, EthCoinBuildError};
use super::*;
use crate::node_health::{FailureReason, NodeHealth, NodeState};
use crate::node_url::listed_nodes;
use crate::SwapEvidencePolicy;
use alloy::providers::Provider as _;
use alloy::transports::{RpcError, TransportError};
use common::block_on;
use mm2_core::mm_ctx::MmCtxBuilder;
use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize};

/// What a node answers to one request.
struct HttpAnswer {
    /// The status line without the protocol, for example `500 Internal Server Error`.
    status: &'static str,
    headers: &'static str,
    body: String,
}

/// An EVM node on a loopback socket that chooses the status, the headers and the body of every answer. Its thread
/// stops when the node is dropped.
struct HttpNode {
    url: String,
    stop: Arc<AtomicBool>,
}

impl Drop for HttpNode {
    fn drop(&mut self) { self.stop.store(true, AtomicOrdering::SeqCst); }
}

/// The status of an [`HttpAnswer`] that closes the connection without an answer.
const CLOSE: &str = "";

/// Reads one request and writes its answer. `None` when the peer went away.
fn serve(mut stream: TcpStream, answer: &dyn Fn(&Json) -> HttpAnswer) -> Option<()> {
    stream.set_nonblocking(false).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let body = loop {
        let n = stream.read(&mut buf).ok().filter(|n| *n > 0)?;
        raw.extend_from_slice(&buf[..n]);
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
        let length = head.lines().find_map(|line| line.strip_prefix("content-length:"))?;
        if raw.len() >= end + 4 + length.trim().parse::<usize>().ok()? {
            break raw.split_off(end + 4);
        }
    };
    let HttpAnswer { status, headers, body } = answer(&json::from_slice(&body).ok()?);
    if status == CLOSE {
        return None;
    }
    let length = body.len();
    let head = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {length}\r\nConnection: close\r\n\r\n");
    stream.write_all(format!("{head}{body}").as_bytes()).ok()
}

impl HttpNode {
    fn spawn(answer: impl Fn(&Json) -> HttpAnswer + Send + Sync + 'static) -> HttpNode {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, answer) = (stop.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            while !stopped.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let answer = answer.clone();
                        std::thread::spawn(move || serve(stream, &*answer));
                    },
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        HttpNode { url, stop }
    }
}

fn closed() -> HttpAnswer {
    HttpAnswer {
        status: CLOSE,
        headers: "",
        body: String::new(),
    }
}

fn result(request: &Json, result: Json) -> HttpAnswer {
    HttpAnswer {
        status: "200 OK",
        headers: "",
        body: json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string(),
    }
}

fn error(request: &Json, status: &'static str, headers: &'static str, error: Json) -> HttpAnswer {
    HttpAnswer {
        status,
        headers,
        body: json!({"jsonrpc": "2.0", "id": request["id"], "error": error}).to_string(),
    }
}

const REVERT_DATA: &str = "0x08c379a0";

/// A node that answers every request with a reverted call, with the status `status` and the headers `headers`.
fn reverting(status: &'static str, headers: &'static str) -> HttpNode {
    HttpNode::spawn(move |request| {
        let revert = json!({"code": 3, "message": "execution reverted", "data": REVERT_DATA});
        error(request, status, headers, revert)
    })
}

/// Enables ETH with the nodes `urls`.
fn enable(urls: Vec<String>) -> (MmArc, EthCoin) { enable_trusting(None, urls) }

/// [`enable`] with `trusted` as the trusted node of the request.
fn enable_trusting(trusted: Option<String>, urls: Vec<String>) -> (MmArc, EthCoin) {
    let params = EthCoinActivationParams {
        urls,
        swap_evidence_node: trusted,
        swap_contract_address: Some(Address::from_low_u64_be(1)),
        ..Default::default()
    };
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let enabled = block_on(eth_coin_from_params_with_priv_key(
        &ctx,
        "ETH",
        &json!({"coin": "ETH"}),
        &params,
        &[1; 32],
        CoinProtocol::ETH { chain_id: None },
    ));
    match enabled {
        Ok(coin) => (ctx, coin),
        Err(e) => panic!("the coin is not enabled: {e}"),
    }
}

fn provider_over(url: &str) -> KdfProvider {
    build_provider(listed_nodes("TEST", vec![url.to_owned()]), vec![]).unwrap()
}

fn eth_call(provider: &KdfProvider) -> Result<String, TransportError> {
    block_on(provider.client().request("eth_call", json!([{}, "latest"])))
}

/// T35.51, item (b): a reverted call that comes with HTTP 500 or HTTP 400 reaches the caller with its code, message and
/// data, as one that comes with 200 does.
#[test]
fn t35_51_a_revert_with_a_failure_status_reaches_the_caller() {
    for status in ["200 OK", "500 Internal Server Error", "400 Bad Request"] {
        let node = reverting(status, "");
        match eth_call(&provider_over(&node.url)).unwrap_err() {
            RpcError::ErrorResp(payload) => {
                assert_eq!(payload.code, 3, "{status}");
                assert!(payload.message.starts_with("execution reverted"), "{status}");
                let data = payload.data.map(|data| data.get().to_owned());
                assert_eq!(data, Some(format!("\"{REVERT_DATA}\"")), "{status}");
            },
            other => panic!("with {status} the caller got no JSON-RPC error: {other}"),
        }
    }
}

/// T35.51, item (b): HTTP 429 and 503 decide themselves, whatever the body, and so does every failure status that comes
/// with `Retry-After`: the caller sees a transport failure.
#[test]
fn t35_51_other_failure_statuses_stay_transport_failures() {
    let answers = [
        ("429 Too Many Requests", ""),
        ("503 Service Unavailable", ""),
        ("500 Internal Server Error", "Retry-After: 5\r\n"),
        ("400 Bad Request", "Retry-After: 5\r\n"),
    ];
    for (status, headers) in answers {
        let node = reverting(status, headers);
        let e = eth_call(&provider_over(&node.url)).unwrap_err();
        assert!(matches!(e, RpcError::Transport(_)), "{status}: not a transport failure");
        assert!(e.to_string().contains(&format!("HTTP {status}")), "{status}: not named");
    }
}

/// T35.51, item (b): a log range that a node refuses with HTTP 400 makes the log window smaller, as a refusal with 200
/// does (CRD ch.17 R17.8.2).
#[test]
fn t35_51_a_log_range_refused_with_http_400_makes_the_window_smaller() {
    let number = |value: &Json| u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let sizes = asked.clone();
    let node = HttpNode::spawn(move |request| {
        let filter = &request["params"][0];
        let size = number(&filter["toBlock"]) - number(&filter["fromBlock"]) + 1;
        sizes.lock().unwrap().push(size);
        if size > 500 {
            let refusal = json!({"code": -32005, "message": "query returned more than 10000 results"});
            return error(request, "400 Bad Request", "", refusal);
        }
        result(request, json!([]))
    });
    let (_ctx, coin) = super::eth_tests::eth_coin_for_test(EthCoinType::Eth, vec![node.url.clone()], None);
    assert_eq!(coin.logs_window(), 1000);
    let read = coin.logs_querier().get_logs(H256::zero(), Address::zero(), 0, 1999);
    block_on(read).unwrap();
    assert_eq!(*asked.lock().unwrap(), [1000, 500, 500, 500, 500]);
    assert_eq!(coin.logs_window(), 500);
}

/// T35.52, item (c): a node that offers no `web3_clientVersion` and answers `eth_chainId` enables a coin.
#[test]
fn t35_52_a_node_without_a_client_version_enables_a_coin() {
    let node = HttpNode::spawn(|request| match request["method"].as_str().unwrap() {
        "eth_chainId" => result(request, json!("0x1")),
        _ => error(
            request,
            "200 OK",
            "",
            json!({"code": -32601, "message": "the method does not exist"}),
        ),
    });
    enable(vec![node.url.clone()]);
}

/// T35.50, items (a) and (d): a node that does not answer when the coin is enabled is used when its hold has ended, by
/// the platform coin and by a token, which share what is known of it.
#[test]
fn t35_50_a_node_down_at_enable_is_used_after_its_hold() {
    /// A node that passes its check and whose balance answer is `balance`; it closes every connection while `down`.
    fn node(balance: u64, down: &Arc<AtomicBool>) -> HttpNode {
        let down = down.clone();
        HttpNode::spawn(move |request| {
            if down.load(AtomicOrdering::SeqCst) {
                return closed();
            }
            match request["method"].as_str().unwrap() {
                "eth_getBalance" => result(request, json!(format!("{balance:#x}"))),
                // The decimals of the token.
                "eth_call" => result(request, json!(format!("{:#066x}", 18))),
                _ => result(request, json!("0x1")),
            }
        })
    }
    let (first_down, second_down) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(true)));
    let (first, second) = (node(1, &first_down), node(2, &second_down));
    let (_ctx, coin) = enable(vec![first.url.clone(), second.url.clone()]);
    let token =
        block_on(coin.erc20_token_from_conf_or_contract("TKN".to_owned(), Address::from_low_u64_be(2), 1, false));
    let token = match token {
        Ok(token) => token,
        Err(e) => panic!("the token is not enabled: {e}"),
    };
    let balance = |coin: &EthCoin| {
        let read = coin
            .web3
            .client()
            .request::<_, U256>("eth_getBalance", (Address::zero(), "latest"));
        block_on(read).unwrap().as_u64()
    };
    let places = coin.web3_instances[0].place.set().places();
    let left_out: Vec<_> = places
        .iter()
        .filter(|place| place.health().unwrap().left_out.is_some())
        .collect();
    assert_eq!(
        left_out.len(),
        1,
        "the node that was down is not a node of the coin, or the other one is not used"
    );
    assert_eq!((balance(&coin), balance(&token)), (1, 1));

    // What the record knows of the node once `condition` holds for it, or after `bound_s` seconds.
    let wait_for = |bound_s: u64, condition: &dyn Fn(&NodeHealth) -> bool| {
        let started = std::time::Instant::now();
        loop {
            let health = left_out[0].health().unwrap();
            if condition(&health) || started.elapsed().as_secs() >= bound_s {
                return health;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    // The coin is enabled by the other node and does not wait for the end of this check, whose failure starts a hold.
    // The hold's time can pass under load before this look, but its record stays until something ends the hold: the
    // node is still down, so nothing does.
    let held = |health: &NodeHealth| health.row > 0 && health.hold_until.is_some();
    assert!(
        held(&wait_for(60, &held)),
        "the node is not held after its check at enable"
    );
    second_down.store(false, AtomicOrdering::SeqCst);
    // One check over loopback HTTP, bounded by the 10 s of the coin, brings the node back. Under load the request can
    // still find the failed check of the enable ending and go by it, or the new check can run past its bound and put
    // the node on hold again: then the hold is ended once more, and the next request checks the node again.
    let started = std::time::Instant::now();
    loop {
        left_out[0].lapse_hold_for_test();
        // This request starts the check and is answered by the other node.
        assert_eq!(balance(&coin), 1);
        // Longer than a check may run.
        let health = wait_for(15, &|health| {
            health.left_out.is_none() || health.state == NodeState::OnHold
        });
        if health.left_out.is_none() {
            break;
        }
        assert!(
            started.elapsed().as_secs() < 120,
            "the node did not come back: {health:?}"
        );
    }
    first_down.store(true, AtomicOrdering::SeqCst);
    assert_eq!((balance(&token), balance(&coin)), (2, 2));
}

/// T35.53, items (d) and (f): a coin whose trusted node was down when it was enabled reads no nonce to sign with while
/// that node is down, and reads it from that node as soon as it answers, without being enabled again.
#[test]
fn t35_53_a_coin_whose_trusted_node_was_down_at_enable_signs_when_it_is_back() {
    let down = Arc::new(AtomicBool::new(true));
    let is_down = down.clone();
    let other = HttpNode::spawn(|request| result(request, json!("0x1")));
    let trusted = HttpNode::spawn(move |request| match request["method"].as_str().unwrap() {
        _ if is_down.load(AtomicOrdering::SeqCst) => closed(),
        "eth_getTransactionCount" => result(request, json!("0x7")),
        _ => result(request, json!("0x1")),
    });
    let urls = vec![other.url.clone(), trusted.url.clone()];
    let (ctx, coin) = enable_trusting(Some(trusted.url.clone()), urls);
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    // Long enough for a round over loopback sockets, and too short for the second one after a pause of 1 s.
    let nonce = |limit_s| coin.nonce_for_build(coins_ctx.clone(), coin.my_address, limit_s).wait();
    assert!(nonce(0.9).is_err(), "another node is asked in place of the trusted one");
    down.store(false, AtomicOrdering::SeqCst);
    assert_eq!(nonce(BUILD_NONCE_STEP_LIMIT_S), Ok(U256::from(7)));
}

// ---- T35.55: enabling ----------------------------------------------------------------------------

/// The 10 s of a check, scaled; [`WAIT`] has the bounds of the rounds in the same scale.
const SILENCE: f64 = 2.;
const WAIT: EnableWait = EnableWait {
    rounds: 3,
    round_s: 1.,
    pause_s: 0.4,
};

/// A node with the number of checks it got.
struct CheckedNode {
    node: HttpNode,
    /// How often it was asked for its chain id and for its version.
    asked: Arc<[AtomicUsize; 2]>,
}

impl CheckedNode {
    /// `answer` gets every request with the number of the check it belongs to, from 1. Each check asks both questions.
    fn spawn(answer: impl Fn(&Json, usize) -> HttpAnswer + Send + Sync + 'static) -> CheckedNode {
        let asked: Arc<[AtomicUsize; 2]> = Arc::default();
        let counts = asked.clone();
        let node = HttpNode::spawn(move |request| {
            let question = match request["method"].as_str().unwrap() {
                "eth_chainId" => 0,
                "web3_clientVersion" => 1,
                other => panic!("the enable asks `{other}`"),
            };
            let check = counts[question].fetch_add(1, AtomicOrdering::SeqCst) + 1;
            answer(request, check)
        });
        CheckedNode { node, asked }
    }

    /// The checks that have reached the node. Both questions of a check are sent at the same time and the first result
    /// passes it, so one of them may still be on its way.
    fn checks(&self) -> usize {
        let counts = self.asked.iter().map(|count| count.load(AtomicOrdering::SeqCst));
        counts.max().unwrap_or(0)
    }

    /// `host:port` of the node.
    fn name(&self) -> String { self.node.url.trim_start_matches("http://").to_owned() }
}

fn sleep_s(seconds: f64) { std::thread::sleep(std::time::Duration::from_secs_f64(seconds)) }

/// Enables a coin with the nodes `urls` up to its node list, within the scaled bounds.
async fn probe(ticker: &str, urls: Vec<String>, wait: EnableWait) -> Result<Vec<Web3Instance>, EthCoinBuildError> {
    let nodes = listed_nodes(ticker, urls);
    let silence_s = SILENCE * wait.round_s / WAIT.round_s;
    let set = NodeSet::with_silence(&nodes, Default::default(), silence_s);
    let probed = probe_eth_nodes(&set, &nodes, vec![], wait).await;
    probed.map_err(|e| e.into_inner())
}

/// A node that gives no usable answer in the first round and passes in the second one enables the coin.
#[test]
fn t35_55_a_node_that_answers_in_the_second_round_enables_the_coin() {
    let node = CheckedNode::spawn(|request, check| {
        if check == 1 {
            closed()
        } else {
            result(request, json!("0x1"))
        }
    });
    let started = std::time::Instant::now();
    let nodes = block_on(probe("T3553A", vec![node.node.url.clone()], WAIT)).unwrap();
    assert!(
        started.elapsed().as_secs_f64() >= WAIT.pause_s,
        "no time between the rounds"
    );
    assert_eq!((nodes.len(), node.checks()), (1, 2));
    let health = nodes[0].place.health().unwrap();
    assert_eq!((health.state, health.left_out), (NodeState::Active, None));
}

/// A node that needs longer than a round passes in a later one, by the check that the first round began: no second one
/// is made beside it.
#[test]
fn t35_55_a_node_that_needs_longer_than_a_round_enables_the_coin() {
    let node = CheckedNode::spawn(|request, _| {
        sleep_s(0.8 * SILENCE);
        result(request, json!("0x1"))
    });
    let started = std::time::Instant::now();
    let nodes = block_on(probe("T3553B", vec![node.node.url.clone()], WAIT)).unwrap();
    assert!(started.elapsed().as_secs_f64() >= 0.8 * SILENCE);
    assert_eq!((nodes.len(), node.checks()), (1, 1));
}

/// One node of two enables the coin without waiting for the other, which stays a node of the coin.
#[test]
fn t35_55_one_node_enables_the_coin_without_waiting_for_the_other() {
    let silent = CheckedNode::spawn(|_, _| {
        sleep_s(1.5 * SILENCE);
        closed()
    });
    let node = CheckedNode::spawn(|request, _| result(request, json!("0x1")));
    let urls = vec![silent.node.url.clone(), node.node.url.clone()];
    let started = std::time::Instant::now();
    let nodes = block_on(probe("T3553C", urls.clone(), WAIT)).unwrap();
    assert!(
        started.elapsed().as_secs_f64() < 0.9 * SILENCE,
        "the enable waits for the silent node"
    );
    assert_eq!(nodes.iter().map(|node| node.url.clone()).collect::<Vec<_>>(), urls);
    assert!(nodes[0].place.health().unwrap().left_out.is_some());
    assert!(nodes[1].place.health().unwrap().left_out.is_none());
    // Its check goes on to its own bound.
    while nodes[0].place.health().unwrap().row == 0 {
        assert!(
            started.elapsed().as_secs_f64() < 20.,
            "the check of the silent node does not end"
        );
        sleep_s(0.005);
    }
    assert_eq!(
        nodes[0].place.health().unwrap().last_failure,
        Some(FailureReason::Timeout)
    );
}

/// When no node passes, the enable fails after three rounds with both nodes named by host and port and the reason of
/// their last check, in the order of the request. The failures of the wait are one place in the row of a node, and
/// each node has one line.
#[test]
fn t35_55_no_node_enables_no_coin() {
    use super::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};

    let capturing = install_log_capture();
    let first = CheckedNode::spawn(|_, _| closed());
    let second = CheckedNode::spawn(|_, check| HttpAnswer {
        status: if check < 3 { "503 Service Unavailable" } else { "200 OK" },
        headers: "",
        body: "a page".to_owned(),
    });
    let secret_url = |node: &CheckedNode| format!("http://user:pw@{}/v3/KEY?token=X", node.name());
    let wait = EnableWait { pause_s: 0.05, ..WAIT };
    let mut nodes = listed_nodes("T3553D", vec![secret_url(&first), secret_url(&second)]);
    // Another order than the one of the request was drawn (R35.1.7).
    nodes.reverse();
    let set = NodeSet::with_silence(&nodes, Default::default(), SILENCE);
    let error = block_on(probe_eth_nodes(&set, &nodes, vec![], wait))
        .unwrap_err()
        .into_inner();
    let text = format!(
        "Failed to get client version for all nodes: {} (unreachable), {} (wrong_kind)",
        first.name(),
        second.name()
    );
    assert!(
        matches!(&error, EthCoinBuildError::Transport(found) if *found == text),
        "another error"
    );
    assert_eq!((first.checks(), second.checks()), (3, 3));
    for place in set.places() {
        assert_eq!(
            place.health().unwrap().row,
            1,
            "the wait is more than one place in the row"
        );
    }
    if !capturing {
        return;
    }
    for at in 1..=2 {
        let mark = format!("(node {at} of 2)");
        let lines = captured_log_lines();
        let of_node = |text: &str| {
            let marks = ["[T3553D] ", mark.as_str(), text];
            lines
                .iter()
                .filter(|line| marks.iter().all(|mark| line.contains(mark)))
                .count()
        };
        assert_eq!(of_node("Couldn't get client version for node "), 1);
        assert_eq!(of_node(" is on hold for "), 1);
    }
}

/// An enable that is given up leaves nothing behind but the checks that run: each ends at its bound, and no node is
/// asked or put on hold again afterwards.
#[test]
fn t35_55_an_enable_that_is_given_up_makes_no_further_check() {
    use super::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};

    let capturing = install_log_capture();
    let wait = EnableWait {
        rounds: 3,
        round_s: 0.3,
        pause_s: 0.1,
    };
    let silence = SILENCE * wait.round_s / WAIT.round_s;
    let closing = CheckedNode::spawn(|_, _| closed());
    let silent = CheckedNode::spawn(move |_, _| {
        sleep_s(3. * silence);
        closed()
    });
    let nodes = listed_nodes("T3553E", vec![closing.node.url.clone(), silent.node.url.clone()]);
    let set = NodeSet::with_silence(&nodes, Default::default(), silence);
    block_on(async {
        let enable = Box::pin(probe_eth_nodes(&set, &nodes, vec![], wait));
        let given_up = Timer::sleep(0.5 * wait.round_s);
        assert!(matches!(
            futures::future::select(enable, given_up).await,
            futures::future::Either::Right(_)
        ));
    });
    let started = std::time::Instant::now();
    let places = set.places();
    while places.iter().any(|place| place.health().unwrap().row == 0) {
        assert!(started.elapsed().as_secs_f64() < 20., "a check does not end");
        sleep_s(0.005);
    }
    // Longer than the rest of the rounds.
    sleep_s(wait.round_s + 2. * wait.pause_s);
    assert_eq!((closing.checks(), silent.checks()), (1, 1), "a node is asked again");
    assert!(places.iter().all(|place| place.health().unwrap().row == 1));
    if capturing {
        let lines = captured_log_lines();
        let holds = lines
            .iter()
            .filter(|line| line.contains("[T3553E] ") && line.contains(" is on hold for "));
        assert_eq!(holds.count(), 2);
    }
}

/// CRD ch.51 R100, status note of 2026-12-16: a coin with two hosts of which one is down when it is enabled needs two
/// hosts that agree. It is not refused as a coin with too few nodes, it is not ready, and it gets ready when the second
/// host passes its check, without being enabled again.
#[test]
fn a_coin_with_a_host_down_at_enable_is_judged_by_its_configured_hosts() {
    let down = Arc::new(AtomicBool::new(true));
    let is_down = down.clone();
    let first = HttpNode::spawn(|request| result(request, json!("0x1")));
    let second = HttpNode::spawn(move |request| {
        if is_down.load(AtomicOrdering::SeqCst) {
            closed()
        } else {
            result(request, json!("0x1"))
        }
    });
    let second_url = second.url.replace("127.0.0.1", "localhost");
    let (_ctx, coin) = enable(vec![first.url.clone(), second_url.clone()]);
    assert!(
        matches!(coin.swap_evidence_policy(), SwapEvidencePolicy::TwoNodes { hosts } if hosts.len() == 2),
        "the policy is not the one of the configured nodes"
    );
    assert_eq!(coin.web3_instances.len(), 2);
    assert_eq!(coin.swap_evidence_refusal(), None);
    assert_eq!(
        block_on(coin.swap_evidence_ready()),
        Err("ETH: swap evidence not available (fewer than two hosts answering)".to_owned())
    );

    down.store(false, AtomicOrdering::SeqCst);
    let node = coin.web3_instances.iter().find(|node| node.url == second_url).unwrap();
    // Under load this check can go by a failed one of the host that is still ending, or run past its bound over
    // loopback HTTP; then the host is checked once more.
    let started = std::time::Instant::now();
    while let Err(failure) = block_on(node.check(common::now_float())) {
        assert!(
            started.elapsed().as_secs() < 120,
            "the second host does not pass its check: {failure:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(block_on(coin.swap_evidence_ready()), Ok(()));
}
