//! The transport over the node set of a coin (CRD ch.35, status note of 2026-12-16 after T35.47): T35.50, T35.51 and
//! T35.52 with stub nodes. The 10 s of an exchange and of a check are scaled to [`SILENCE`].

use super::test_support::*;
use super::*;
use crate::eth::alloy_compat::node_set::{CheckOutcome, NonceKind};
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::node_health::{FailureReason, LeftOutCause, NodeFailure as HealthFailure, NodeHealth, NodeState};
use alloy::providers::Provider;
use alloy::transports::RpcError;
use common::{block_on, now_float};
use futures::future::{join, join_all};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const A: &str = "http://a.test";
const B: &str = "http://b.test";
const C: &str = "http://c.test";
/// Long enough that a stub that answers at once is never silent.
const SILENCE: f64 = 0.4;
const CHAIN_ID: &str = "eth_chainId";
const VERSION: &str = "web3_clientVersion";
const NEXT_NONCE: &str = "parity_nextNonce";

fn ok(call: &Call, result: &str) -> Reply { Reply::Body(result_body(&call.request, result)) }

fn refused() -> Reply { Reply::Fail("connection refused".to_owned()) }

fn unknown_method(call: &Call) -> Reply { Reply::Body(error_body(&call.request, -32601, "the method does not exist")) }

/// A node that passes its check and answers every request with its host.
fn healthy(call: &Call) -> Reply {
    match call.method.as_str() {
        CHAIN_ID => ok(call, r#""0x1""#),
        VERSION => ok(call, r#""Geth/v1""#),
        _ => ok(call, &format!("\"{}\"", call.host)),
    }
}

/// The host that answered an ordinary request through `transport`.
async fn ask(transport: &AlloyTransport) -> Result<String, TransportError> {
    let provider = provider_from_transport(transport.clone());
    provider.client().request::<_, String>("eth_call", ("0xdead",)).await
}

fn health(nodes: &StubNodes, node: usize) -> NodeHealth { nodes.places[node].health().unwrap() }

/// The node `node` fails an exchange that begins and ends now.
fn fail(nodes: &StubNodes, node: usize, reason: FailureReason) {
    nodes.places[node].failed(now_float(), HealthFailure::new(reason));
}

/// [`stub_nodes_of_a_set`] with nodes that have passed their check.
fn checked_nodes(ticker: &str, urls: &[&str], handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> StubNodes {
    let nodes = stub_nodes_of_a_set(ticker, urls, SILENCE, handler);
    for place in &nodes.places {
        place.pass_for_test(NonceKind::TransactionCount);
    }
    nodes
}

/// Waits for what a task in the background does.
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < Duration::from_secs(20), "it did not come: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn checks_of(nodes: &StubNodes, host: &str) -> usize {
    nodes
        .sender
        .hosts_for(CHAIN_ID)
        .iter()
        .filter(|asked| *asked == host)
        .count()
}

fn lines_of(ticker: &str) -> Vec<String> {
    let mark = format!("[{ticker}] EVM RPC ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.contains(&mark))
        .collect()
}

// ---- T35.50: the record --------------------------------------------------------------------------

/// Item (d): the check that a request starts runs beside it. The node that has passed answers at once, and the other is
/// used when its check has passed.
#[test]
fn t35_50_a_request_does_not_wait_for_a_check_that_is_due() {
    let nodes = stub_nodes_of_a_set("T3548A", &[A, B], 10. * SILENCE, |call| match call.host.as_str() {
        "a.test" if call.method != "eth_call" => Reply::BodyAfter(5. * SILENCE, result_body(&call.request, r#""0x1""#)),
        _ => healthy(call),
    });
    nodes.places[1].pass_for_test(NonceKind::TransactionCount);
    let started = Instant::now();
    for _ in 0..3 {
        assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "b.test");
    }
    assert!(
        started.elapsed().as_secs_f64() < 4. * SILENCE,
        "a request waited for the check"
    );
    assert_eq!(nodes.sender.hosts_for("eth_call"), ["b.test"; 3]);
    wait_until("node a passes", || health(&nodes, 0).left_out.is_none());
    assert_eq!(checks_of(&nodes, "a.test"), 1, "one check serves every request");
    fail(&nodes, 1, FailureReason::Unreachable);
    assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "a.test");
}

/// Items (d) and (e): a node on hold is asked last, by a request that no other node answered, without a check, and its
/// answer ends the hold. The rotation is made in the coin's own order, not in the order of the request.
#[test]
fn t35_50_a_held_node_is_asked_last_and_the_rotation_keeps_the_coins_order() {
    let refusing = Arc::new(Mutex::new(vec!["a.test"]));
    let refuses = refusing.clone();
    let nodes = checked_nodes("T3548B", &[A, B, C], move |call| {
        if refuses.lock().unwrap().contains(&call.host.as_str()) {
            refused()
        } else {
            healthy(call)
        }
    });
    fail(&nodes, 1, FailureReason::Unreachable);
    // The request has the order A, C, B. C answers, and C, A, B is the coin's order turned to C.
    assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "c.test");
    assert_eq!(nodes.sender.hosts(), ["a.test", "c.test"]);
    assert_eq!(nodes.failover.order_labels(), [C, A, B]);

    *refusing.lock().unwrap() = vec!["a.test", "c.test"];
    nodes.sender.clear();
    assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "b.test");
    // A has been on hold longer than B was, so it is after B: holds go by their end.
    assert_eq!(nodes.sender.hosts().first().map(String::as_str), Some("c.test"));
    assert!(
        nodes.sender.hosts_for(CHAIN_ID).is_empty(),
        "a running hold asks for no check"
    );
    assert_eq!(health(&nodes, 1).state, NodeState::Active);
    assert_eq!(health(&nodes, 1).row, 0);
}

/// Item (d): a node whose hold has ended gets its check before the request, and is passed over when that fails.
#[test]
fn t35_50_a_node_whose_hold_has_ended_is_checked_before_the_request() {
    let down = Arc::new(AtomicBool::new(true));
    let is_down = down.clone();
    let nodes = checked_nodes("T3548C", &[A, B], move |call| match call.host.as_str() {
        "a.test" if is_down.load(Ordering::SeqCst) => refused(),
        "b.test" if call.method == "eth_call" => Reply::Body(error_body(&call.request, 3, "execution reverted")),
        _ => healthy(call),
    });
    fail(&nodes, 0, FailureReason::Unreachable);
    nodes.places[0].lapse_hold_for_test();
    // B answers with an error, so the request comes to A, whose check fails. The error of B is the answer.
    let error = block_on(ask(&nodes.failover)).unwrap_err();
    assert!(error.to_string().contains("execution reverted"), "{error}");
    assert_eq!(
        nodes.sender.hosts_for("eth_call"),
        ["b.test"],
        "no request without a passed check"
    );
    assert_eq!(checks_of(&nodes, "a.test"), 1);
    assert_eq!(health(&nodes, 0).state, NodeState::OnHold);

    down.store(false, Ordering::SeqCst);
    nodes.places[0].lapse_hold_for_test();
    assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "a.test");
    assert_eq!(health(&nodes, 0).state, NodeState::Active);
}

/// Item (d): a request that none of its nodes answered waits, before it fails, for the check of its left-out node that
/// runs, and asks that node when it passes. A check that fails leaves the error of the request as it is.
#[test]
fn t35_50_a_left_out_node_whose_check_runs_is_the_last_resort_of_a_request() {
    for passes in [true, false] {
        let nodes = stub_nodes_of_a_set("T3548H", &[A, B, C], SILENCE, move |call| match call.host.as_str() {
            "a.test" => Reply::Body(error_body(&call.request, 3, "execution reverted")),
            "b.test" if call.method != "eth_call" => {
                let page = "a page".to_owned();
                let body = if passes {
                    result_body(&call.request, r#""0x1""#)
                } else {
                    page
                };
                Reply::BodyAfter(0.5 * SILENCE, body)
            },
            "b.test" => healthy(call),
            _ => panic!("a node whose check does not run is asked"),
        });
        nodes.places[0].pass_for_test(NonceKind::TransactionCount);
        fail(&nodes, 2, FailureReason::Unreachable);
        let answer = block_on(ask(&nodes.failover));
        if passes {
            assert_eq!(answer.unwrap(), "b.test");
            assert_eq!(nodes.sender.hosts_for("eth_call"), ["a.test", "b.test"]);
        } else {
            let error = answer.unwrap_err();
            assert!(
                matches!(&error, RpcError::ErrorResp(payload) if payload.code == 3),
                "{error}"
            );
            assert_eq!(nodes.sender.hosts_for("eth_call"), ["a.test"]);
        }
        assert_eq!(checks_of(&nodes, "b.test"), 1);
    }
}

/// Item (d): while the request waits for the check of a left-out node, also for one that something else has started, an
/// exchange that it has started may still answer.
#[test]
fn t35_50_a_started_exchange_answers_while_a_check_is_waited_for() {
    let nodes = stub_nodes_of_a_set("T3548I", &[A, B], SILENCE, |call| match call.method.as_str() {
        "eth_call" => Reply::BodyAfter(1.5 * SILENCE, result_body(&call.request, "\"late\"")),
        _ => Reply::Hang,
    });
    nodes.places[0].pass_for_test(NonceKind::TransactionCount);
    // Its hold runs, so the request starts no check of it.
    fail(&nodes, 1, FailureReason::Unreachable);
    let check = async {
        Timer::sleep(0.8 * SILENCE).await;
        nodes.direct[1].check(now_float()).await
    };
    let (answer, outcome) = block_on(join(ask(&nodes.failover), check));
    assert_eq!(answer.unwrap(), "late");
    assert!(outcome.is_err());
    assert_eq!(nodes.sender.hosts_for("eth_call"), ["a.test"]);
}

/// Item (b): the exchange of a node that lost to a faster one, and one that its caller ended, report nothing.
#[test]
fn t35_50_an_exchange_that_was_ended_leaves_no_hold() {
    let nodes = checked_nodes("T3548D", &[A, B], |call| match call.host.as_str() {
        // It answers after its cutoff, while B is being asked.
        "a.test" => Reply::BodyAfter(1.5 * SILENCE, result_body(&call.request, r#""a.test""#)),
        _ => Reply::Hang,
    });
    assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "a.test");
    assert_eq!(nodes.sender.hosts(), ["a.test", "b.test"]);
    let b = health(&nodes, 1);
    assert_eq!(
        (b.state, b.row),
        (NodeState::Active, 0),
        "the node that lost has a hold"
    );

    assert_eq!(
        block_on(within_cutoff(0.1 * SILENCE, ask(&nodes.direct[1]))).map(|_| ()),
        None
    );
    let b = health(&nodes, 1);
    assert_eq!(
        (b.state, b.row),
        (NodeState::Active, 0),
        "an ended exchange gives a hold"
    );
}

/// Item (b): the silence is reported when its time has passed, while the caller waits on. The answer that comes after
/// it ends the hold; a failure that comes after it belongs to the same failure.
#[test]
fn t35_50_a_late_answer_ends_the_hold_of_its_own_silence() {
    for (late, row_after) in [(r#"{"jsonrpc":"2.0","id":0,"result":"late"}"#, 0), ("a page", 1)] {
        let nodes = checked_nodes("T3548E", &[A], move |_| Reply::BodyAfter(2. * SILENCE, late.to_owned()));
        let (answer, silent) = block_on(join(ask(&nodes.direct[0]), async {
            Timer::sleep(1.5 * SILENCE).await;
            health(&nodes, 0)
        }));
        assert_eq!(answer.is_ok(), row_after == 0);
        assert_eq!(
            (silent.state, silent.row),
            (NodeState::OnHold, 1),
            "the silence gave no hold"
        );
        assert_eq!(silent.last_failure, Some(FailureReason::Timeout));
        let after = health(&nodes, 0);
        assert_eq!(after.row, row_after, "the silence and the late answer are one failure");
        assert_eq!(after.state == NodeState::Active, row_after == 0);
    }
}

/// Item (b): an exchange with a shorter bound reports its silence at that bound, also when the caller's own timer of
/// the same length ends first.
#[test]
fn t35_50_an_exchange_is_silent_at_its_shorter_bound() {
    let short = 0.5 * SILENCE;
    let nodes = checked_nodes("T3548F", &[A, B], |_| Reply::Hang);
    block_on(ask(&nodes.direct[0].with_cutoff(short))).unwrap_err();
    assert_eq!(health(&nodes, 0).last_failure, Some(FailureReason::Timeout));

    // That timer begins before the exchange does.
    assert!(block_on(within_cutoff(0.95 * SILENCE, ask(&nodes.direct[1]))).is_none());
    assert_eq!(health(&nodes, 1).last_failure, Some(FailureReason::Timeout));
}

/// Item (k): the first hold of a row is a warning with the node, the length and the reason, the later ones are at debug
/// level, and the node that comes back has one info line.
#[test]
fn t35_50_the_lines_of_a_hold() {
    let capturing = install_log_capture();
    let down = Arc::new(AtomicBool::new(true));
    let is_down = down.clone();
    let nodes = checked_nodes("T3548G", &["http://u:p@a.test/KEY", B], move |_| {
        if is_down.load(Ordering::SeqCst) {
            refused()
        } else {
            Reply::Body(r#"{"jsonrpc":"2.0","id":0,"result":"x"}"#.to_owned())
        }
    });
    let transport = nodes.direct[0].without_check_first();
    for _ in 0..2 {
        block_on(ask(&transport)).unwrap_err();
        nodes.places[0].lapse_hold_for_test();
    }
    down.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        block_on(ask(&transport)).unwrap();
    }
    if !capturing {
        return;
    }
    let lines = lines_of("T3548G");
    let holds: Vec<&String> = lines.iter().filter(|line| line.contains(" is on hold for ")).collect();
    let node = "[T3548G] EVM RPC http://a.test (node 1 of 2)";
    assert_eq!(holds.len(), 2, "one line per hold");
    assert!(holds[0].starts_with("WARN "), "the first hold is no warning");
    assert!(
        holds[0].ends_with(&format!("{node} is on hold for 20 s (unreachable)")),
        "another text"
    );
    assert!(holds[1].starts_with("DEBUG "), "a later hold is not at debug level");
    let back: Vec<&String> = lines.iter().filter(|line| line.ends_with(" answers again")).collect();
    assert_eq!(back.len(), 1, "one line for the return");
    assert!(back[0].starts_with("INFO ") && back[0].contains(node), "another text");
}

// ---- T35.51: the answers -------------------------------------------------------------------------

/// Item (b): what the caller gets and what the record learns from one answer.
#[test]
fn t35_51_an_answer_is_judged_once_for_the_caller_and_for_the_record() {
    struct Case {
        status: u16,
        retry_after: Option<&'static str>,
        error: (i64, &'static str),
        /// The caller gets the JSON-RPC error; else a transport failure.
        to_caller: bool,
        hold: Option<(FailureReason, f64)>,
    }
    let about_tx = |status, code, message| Case {
        status,
        retry_after: None,
        error: (code, message),
        to_caller: true,
        hold: None,
    };
    let failing = |status, retry_after, to_caller, reason, secs| Case {
        status,
        retry_after,
        error: (-32005, "rate limit"),
        to_caller,
        hold: Some((reason, secs)),
    };
    let cases = [
        about_tx(200, 3, "execution reverted"),
        about_tx(500, 3, "execution reverted"),
        about_tx(400, 3, "execution reverted"),
        about_tx(200, -32000, "nonce too low"),
        about_tx(500, -32000, "nonce too low"),
        about_tx(500, -32000, "already known"),
        about_tx(200, -32005, "query returned more than 10000 results"),
        failing(429, Some("1200"), false, FailureReason::SlowDown, 1200.),
        failing(429, None, false, FailureReason::SlowDown, 300.),
        failing(503, None, false, FailureReason::ServerError, 20.),
        failing(400, None, true, FailureReason::SlowDown, 300.),
    ];
    for case in cases {
        let Case {
            status,
            retry_after,
            error: (code, message),
            to_caller,
            hold,
        } = case;
        let nodes = checked_nodes("T3549A", &[A], move |call| {
            Reply::Http(status, retry_after, error_body(&call.request, code, message))
        });
        let error = block_on(ask(&nodes.direct[0])).unwrap_err();
        let what = format!("{status} {message}");
        match &error {
            RpcError::ErrorResp(payload) => {
                assert!(to_caller, "{what}");
                assert_eq!(payload.code, code, "{what}");
                assert!(payload.message.starts_with(message), "{what}");
            },
            RpcError::Transport(_) => assert!(!to_caller, "{what}"),
            other => panic!("{what}: {other}"),
        }
        let health = health(&nodes, 0);
        let secs = health.hold_until.map(|until| until - now_float());
        match hold {
            None => assert_eq!((health.state, health.row), (NodeState::Active, 0), "{what}"),
            Some((reason, named)) => {
                assert_eq!(health.last_failure, Some(reason), "{what}");
                assert!((secs.unwrap() - named).abs() < 5., "{what}: {secs:?}");
            },
        }
        let heard = nodes.places[0].set().book().heard_within(0, now_float() + 100., 99.);
        assert!(!heard, "{what}: an error is not what the node is heard by");
    }
}

// ---- T35.52: the check and the kind --------------------------------------------------------------

/// The check of one node that answers as `handler` says, and the node.
fn check_of(ticker: &str, handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> (CheckOutcome, StubNodes) {
    let nodes = stub_nodes_of_a_set(ticker, &[A], SILENCE, handler);
    let outcome = block_on(nodes.direct[0].check(now_float()));
    (outcome, nodes)
}

/// Item (c): a node passes with a result of either question, and then counts as heard from. It fails when both failed,
/// with the reason of `eth_chainId`, or with `slow_down` when either gave that.
#[test]
fn t35_52_what_passes_the_check() {
    use FailureReason::*;
    const PAGE: fn(&Call) -> Reply = |_| Reply::Body("a page".to_owned());
    const RESULT: fn(&Call) -> Reply = |call| ok(call, r#""0x1""#);
    const LIMITED: fn(&Call) -> Reply = |_| Reply::Http(429, None, String::new());
    const BROKEN: fn(&Call) -> Reply = |_| Reply::Http(503, None, String::new());
    const SILENT: fn(&Call) -> Reply = |_| Reply::Hang;
    const DOWN: fn(&Call) -> Reply = |_| refused();
    let cases = [
        (RESULT, RESULT, None),
        (RESULT, unknown_method as fn(&Call) -> Reply, None),
        (RESULT, SILENT, None),
        (SILENT, RESULT, None),
        (BROKEN, RESULT, None),
        (unknown_method, unknown_method, Some(WrongKind)),
        (PAGE, BROKEN, Some(WrongKind)),
        (BROKEN, PAGE, Some(ServerError)),
        (BROKEN, LIMITED, Some(SlowDown)),
        (LIMITED, PAGE, Some(SlowDown)),
        (SILENT, PAGE, Some(Timeout)),
        (DOWN, SILENT, Some(Unreachable)),
    ];
    for (case, (chain, version, reason)) in cases.into_iter().enumerate() {
        let (outcome, nodes) = check_of("T3550A", move |call| match call.method.as_str() {
            CHAIN_ID => chain(call),
            VERSION => version(call),
            NEXT_NONCE => unknown_method(call),
            other => panic!("the check asks `{other}`"),
        });
        assert_eq!(outcome.err().map(|failure| failure.reason), reason, "case {case}");
        let health = health(&nodes, 0);
        assert_eq!(health.left_out.is_none(), reason.is_none(), "case {case}");
        assert_eq!(health.row, u32::from(reason.is_some()), "case {case}");
        let heard = nodes.places[0].set().book().heard_within(0, now_float(), 60.);
        assert_eq!(heard, reason.is_none(), "case {case}");
    }
}

/// Item (c): the kind of a node by the text of its version; a node that refuses the version is asked `parity_nextNonce`
/// once; every other answer leaves the kind as it was.
#[test]
fn t35_52_the_nonce_kind() {
    use NonceKind::*;
    const PARITY: fn(&Call) -> Reply = |call| ok(call, r#""OpenEthereum//Parity-Ethereum//v2""#);
    const GETH: fn(&Call) -> Reply = |call| ok(call, r#""Geth/v1""#);
    const NONCE: fn(&Call) -> Reply = |call| ok(call, r#""0x5""#);
    const FORBIDDEN: fn(&Call) -> Reply = |_| Reply::Http(403, None, String::new());
    const BROKEN: fn(&Call) -> Reply = |_| Reply::Http(503, None, String::new());
    const LATER: fn(&Call) -> Reply = |_| Reply::Http(400, Some("5"), String::new());
    const NEVER: fn(&Call) -> Reply = |_| panic!("the node is not asked for a nonce");
    const METHOD: fn(&Call) -> Reply = unknown_method;
    let cases = [
        (PARITY, NEVER, ParityNextNonce),
        (GETH, NEVER, TransactionCount),
        (METHOD, NONCE, ParityNextNonce),
        (METHOD, METHOD, TransactionCount),
        (METHOD, FORBIDDEN, TransactionCount),
        (METHOD, BROKEN, Unknown),
        (FORBIDDEN, NONCE, ParityNextNonce),
        (BROKEN, NEVER, Unknown),
        (LATER, NEVER, Unknown),
    ];
    for (case, (version, next_nonce, kind)) in cases.into_iter().enumerate() {
        let (outcome, nodes) = check_of("T3550B", move |call| match call.method.as_str() {
            CHAIN_ID => ok(call, r#""0x1""#),
            VERSION => version(call),
            _ => next_nonce(call),
        });
        assert_eq!(outcome, Ok(()), "case {case}");
        wait_until("the kind", || nodes.places[0].nonce_kind() == kind);
        assert!(
            kind == Unknown || nodes.sender.hosts_for(NEXT_NONCE).len() < 2,
            "case {case}"
        );
        assert_eq!(block_on(nodes.direct[0].nonce_kind()), Ok(kind), "case {case}");
    }
}

/// Item (c): a version that comes after the chain id sets the kind, and a 503 to the version of a later check leaves
/// it.
#[test]
fn t35_52_a_late_version_sets_the_kind_and_a_failure_keeps_it() {
    let broken = Arc::new(AtomicBool::new(false));
    let is_broken = broken.clone();
    // The version is answered when the test releases it, after the check has passed with the chain id.
    let version = Arc::new(HeldReply::default());
    let held = version.clone();
    let (outcome, nodes) = check_of("T3550C", move |call| match call.method.as_str() {
        CHAIN_ID => ok(call, r#""0x1""#),
        _ if is_broken.load(Ordering::SeqCst) => Reply::Http(503, None, String::new()),
        _ => held.hold(call),
    });
    assert_eq!(outcome, Ok(()));
    assert_eq!(nodes.places[0].nonce_kind(), NonceKind::Unknown);
    assert_eq!(health(&nodes, 0).left_out, None, "the node waits for its version");
    wait_until("the question for the version", || version.holds());
    assert_eq!(nodes.places[0].nonce_kind(), NonceKind::Unknown);
    version.release(|request| Reply::Body(result_body(request, r#""Parity/v1""#)));
    wait_until("the version", || {
        nodes.places[0].nonce_kind() == NonceKind::ParityNextNonce
    });

    broken.store(true, Ordering::SeqCst);
    nodes.sender.clear();
    assert_eq!(block_on(nodes.direct[0].check(now_float())), Ok(()));
    wait_until("the second version", || nodes.sender.hosts_for(VERSION).len() == 1);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(nodes.places[0].nonce_kind(), NonceKind::ParityNextNonce);
}

/// Item (c): a node that never answers the question for its kind is asked for it once more after a check, by the first
/// nonce read, which everyone who reads meanwhile waits for, and not at every read. It gets no hold for that, and its
/// transaction count is a voice beside another host.
#[test]
fn t35_52_a_kind_that_stays_unknown_is_asked_for_once_after_a_check() {
    let nodes = stub_nodes_of_a_set("T3550J", &[A, B], SILENCE, |call| match call.method.as_str() {
        VERSION if call.host == "a.test" => Reply::Hang,
        "eth_getTransactionCount" => ok(call, r#""0x7""#),
        _ => healthy(call),
    });
    for direct in &nodes.direct {
        assert_eq!(block_on(direct.check(now_float())), Ok(()));
    }
    let versions = || {
        nodes
            .sender
            .hosts_for(VERSION)
            .iter()
            .filter(|host| *host == "a.test")
            .count()
    };
    // The check passes with the chain id, and its question for the version goes on.
    wait_until("the question for the version", || versions() == 1);
    let instances = nodes.web3_instances();
    let read = || {
        let started = Instant::now();
        let address = ethereum_types::Address::zero();
        let round = crate::eth::NonceRound::StepOne {
            counting: crate::eth::eth_stale_nonce::Counting::Hosts,
            recorded: None,
        };
        let answers = block_on(crate::eth::pending_nonce_answers(address, &instances, round, 0.01)).unwrap();
        assert_eq!(answers.len(), 2, "a node is no voice");
        started.elapsed().as_secs_f64()
    };
    let direct = &nodes.direct[0];
    let started = Instant::now();
    let kinds = block_on(join_all((0..3).map(|_| direct.nonce_kind())));
    assert!(
        started.elapsed().as_secs_f64() >= SILENCE,
        "a reader does not wait for the question that runs"
    );
    assert!(kinds.iter().all(|kind| *kind == Ok(NonceKind::Unknown)));
    assert_eq!(versions(), 2, "the question is asked once after a check");
    let node = health(&nodes, 0);
    assert_eq!(
        (node.state, node.row),
        (NodeState::Active, 0),
        "the silence is a failure of the node"
    );
    for _ in 0..3 {
        assert!(read() < 0.8 * SILENCE, "a read waits for the kind again");
    }
    assert_eq!(versions(), 2, "the node is asked for its kind at every read");
    // A node on hold is still read, and needs no check for that.
    fail(&nodes, 0, FailureReason::Unreachable);
    assert_eq!(block_on(direct.nonce_kind()), Ok(NonceKind::Unknown));
    read();
    let node = health(&nodes, 0);
    assert_eq!(
        (node.state, node.row),
        (NodeState::Active, 0),
        "the answer did not end the hold"
    );

    // The next check asks, and so does the first read after it.
    assert_eq!(block_on(direct.check(now_float())), Ok(()));
    wait_until("the question for the version of the check", || versions() == 3);
    assert!(read() >= SILENCE, "the first read after a check does not ask");
    assert_eq!(versions(), 4);
    assert_eq!(health(&nodes, 0).row, 0);
}

/// Item (c): how the question for a kind that stayed unknown ends is no failure of the node, but for `slow_down`. An
/// answer of the node is an answer also here: it ends a hold.
#[test]
fn t35_52_the_question_for_the_kind_is_no_failure_of_the_node() {
    use NonceKind::*;
    const DOWN: fn(&Call) -> Reply = |_| refused();
    const BROKEN: fn(&Call) -> Reply = |_| Reply::Http(503, None, String::new());
    const PAGE: fn(&Call) -> Reply = |_| Reply::Body("a page".to_owned());
    const LIMITED: fn(&Call) -> Reply = |_| Reply::Http(429, None, String::new());
    const GETH: fn(&Call) -> Reply = |call| ok(call, r#""Geth/v1""#);
    let cases = [
        (BROKEN, Unknown, None),
        (DOWN, Unknown, None),
        (PAGE, Unknown, None),
        (LIMITED, Unknown, Some(FailureReason::SlowDown)),
        (GETH, TransactionCount, None),
        (unknown_method as fn(&Call) -> Reply, TransactionCount, None),
    ];
    for (case, (version, kind, hold)) in cases.into_iter().enumerate() {
        let asked = Arc::new(AtomicUsize::new(0));
        let versions = asked.clone();
        let (outcome, nodes) = check_of("T3550L", move |call| match call.method.as_str() {
            CHAIN_ID => ok(call, r#""0x1""#),
            // The check leaves the kind unknown, and the question after it gets the answer of the case.
            VERSION if versions.fetch_add(1, Ordering::SeqCst) == 0 => BROKEN(call),
            VERSION => version(call),
            _ => unknown_method(call),
        });
        assert_eq!(outcome, Ok(()), "case {case}");
        wait_until("the check ends", || asked.load(Ordering::SeqCst) == 1);
        fail(&nodes, 0, FailureReason::Unreachable);
        let before = health(&nodes, 0);
        assert_eq!(block_on(nodes.direct[0].nonce_kind()), Ok(kind), "case {case}");
        assert_eq!(
            asked.load(Ordering::SeqCst),
            2,
            "case {case}: the kind is not asked for"
        );
        let after = health(&nodes, 0);
        match (kind, hold) {
            (Unknown, None) => assert_eq!(after, before, "case {case}: the record learned something"),
            (Unknown, reason) => assert_eq!(after.last_failure, reason, "case {case}"),
            _ => assert_eq!(after.state, NodeState::Active, "case {case}: the answer ends no hold"),
        }
    }
}

/// Item (d): a trusted node among three hosts, which a direct path asks alone, passed its check once and then failed
/// one with a page. While it is on hold the next request makes its check and uses it; no other node is asked.
#[test]
fn t35_52_the_only_node_a_request_may_ask_is_found_again() {
    let page = Arc::new(AtomicBool::new(true));
    let serves_page = page.clone();
    let nodes = checked_nodes("T3550D", &[A, B, C], move |call| match call.host.as_str() {
        "b.test" if serves_page.load(Ordering::SeqCst) => Reply::Body("a page".to_owned()),
        "b.test" => healthy(call),
        _ => panic!("another node is asked"),
    });
    let trusted = &nodes.direct[1];
    assert!(block_on(trusted.check(now_float())).is_err());
    let held = health(&nodes, 1);
    assert_eq!(
        (held.state, held.left_out),
        (NodeState::OnHold, Some(LeftOutCause::WrongKind))
    );

    // No check passes: the caller gets a transport failure that names the node, and the node got no request.
    let error = block_on(ask(trusted)).unwrap_err();
    assert!(matches!(error, RpcError::Transport(_)), "{error:?}");
    assert!(
        error
            .to_string()
            .ends_with("no node of T3550D is usable: b.test:80 (wrong_kind)"),
        "{error}"
    );
    // A caller that wants no check first changes nothing about that.
    block_on(ask(&trusted.without_check_first())).unwrap_err();
    assert!(
        nodes.sender.hosts_for("eth_call").is_empty(),
        "a left-out node got a request"
    );

    page.store(false, Ordering::SeqCst);
    assert_eq!(health(&nodes, 1).state, NodeState::OnHold);
    assert_eq!(block_on(ask(trusted)).unwrap(), "b.test");
    assert_eq!(health(&nodes, 1).left_out, None);
}

/// Item (d): a request that finds every node left out makes their checks, also of the nodes on hold, and goes on with
/// the first that passes. A node on a wrong chain gets none while its hold runs.
#[test]
fn t35_52_every_node_left_out_is_checked_first() {
    let up = Arc::new(Mutex::new(vec![]));
    let is_up = up.clone();
    let nodes = stub_nodes_of_a_set(
        "T3550E",
        &[A, "http://user:pw@b.test:8545/KEY", C],
        SILENCE,
        move |call| match call.host.as_str() {
            host if is_up.lock().unwrap().contains(&host) => healthy(call),
            "a.test" => Reply::Hang,
            _ => refused(),
        },
    );
    for node in 0..3 {
        fail(&nodes, node, FailureReason::Unreachable);
    }
    nodes.places[2].set().book().leave_out(2, LeftOutCause::WrongChain);
    nodes.sender.clear();
    let error = block_on(ask(&nodes.failover)).unwrap_err();
    let text = "no node of T3550E is usable: a.test:80 (timeout), b.test:8545 (unreachable), c.test:80 (wrong_chain)";
    assert!(matches!(error, RpcError::Transport(_)), "another class");
    assert!(error.to_string().ends_with(text), "another text");
    assert_eq!((checks_of(&nodes, "a.test"), checks_of(&nodes, "b.test")), (1, 1));
    assert_eq!(
        checks_of(&nodes, "c.test"),
        0,
        "a node on a wrong chain is checked during its hold"
    );

    // B passes at once, so the request does not wait for the silence of A.
    up.lock().unwrap().push("b.test");
    let started = Instant::now();
    assert_eq!(block_on(ask(&nodes.failover)).unwrap(), "b.test");
    assert!(
        started.elapsed().as_secs_f64() < 0.8 * SILENCE,
        "the request waited for every check"
    );
}

/// Item (d): a request goes by the check it has started, also when that fails at once: it makes no second one and sends
/// the node nothing.
#[test]
fn t35_52_a_request_goes_by_the_check_it_has_started() {
    let nodes = stub_nodes_of_a_set("T3550K", &[A, B], SILENCE, |_| refused());
    let inner = &nodes.failover.inner;
    let started = inner.start_due_checks(&[0, 1]);
    wait_until("both checks end", || (0..2).all(|node| health(&nodes, node).row == 1));
    for node in 0..2 {
        let Gate::Check(check) = inner.gate_of_request(&started, node, true) else {
            panic!("the request does not go by its check");
        };
        assert_eq!(
            block_on(outcome_of(check)).unwrap_err().reason,
            FailureReason::Unreachable
        );
    }
    assert_eq!((checks_of(&nodes, "a.test"), checks_of(&nodes, "b.test")), (1, 1));
}

/// Item (d): at most one check of a node runs at a time, and everyone who needs it waits for that one.
#[test]
fn t35_52_one_check_of_a_node_at_a_time() {
    let running = Arc::new(AtomicUsize::new(0));
    let asked = running.clone();
    let nodes = stub_nodes_of_a_set("T3550F", &[A], SILENCE, move |call| match call.method.as_str() {
        CHAIN_ID => {
            asked.fetch_add(1, Ordering::SeqCst);
            Reply::BodyAfter(0.25 * SILENCE, result_body(&call.request, r#""0x1""#))
        },
        VERSION => Reply::Hang,
        _ => healthy(call),
    });
    let direct = &nodes.direct[0];
    let requests = join_all((0..4).map(|_| ask(direct)).chain((0..4).map(|_| ask(&nodes.failover))));
    let (answers, _, outcome) = block_on(futures::future::join3(
        requests,
        async { nodes.failover.start_due_checks_of_left_out() },
        direct.check(now_float()),
    ));
    assert!(answers.iter().all(Result::is_ok));
    assert_eq!(outcome, Ok(()));
    assert_eq!(running.load(Ordering::SeqCst), 1, "a node had two checks at a time");
    // The next one is a new check.
    assert_eq!(block_on(direct.check(now_float())), Ok(()));
    assert_eq!(running.load(Ordering::SeqCst), 2);
}

/// A check that is cut at a bound shorter than its own is a `timeout`, not a node of the wrong kind.
#[test]
fn t35_52_a_check_cut_short_is_a_timeout() {
    let nodes = checked_nodes("T3550G", &[A], |call| match call.method.as_str() {
        CHAIN_ID => unknown_method(call),
        _ => Reply::Hang,
    });
    let cut = nodes.direct[0].with_cutoff(0.25 * SILENCE);
    let failure = block_on(cut.check(now_float())).unwrap_err();
    assert_eq!(failure.reason, FailureReason::Timeout);
    assert_eq!(health(&nodes, 0).left_out, None);
    // With its whole time the refusal of the chain id says what the node is.
    let failure = block_on(nodes.direct[0].check(now_float())).unwrap_err();
    assert_eq!(failure.reason, FailureReason::WrongKind);
    assert_eq!(health(&nodes, 0).left_out, Some(LeftOutCause::WrongKind));
}

/// A check in the background holds nothing of the transport that started it, and ends at its bound.
#[test]
fn t35_52_a_check_does_not_hold_the_transport() {
    let nodes = stub_nodes_of_a_set("T3550H", &[A], SILENCE, |_| Reply::Hang);
    nodes.direct[0].start_due_checks_of_left_out();
    let StubNodes {
        failover,
        mut direct,
        places,
        ..
    } = nodes;
    let inner = Arc::downgrade(&direct.remove(0).inner);
    drop(failover);
    assert!(inner.upgrade().is_none(), "the running check holds the transport");
    wait_until("the check ends", || places[0].health().unwrap().row == 1);
    assert_eq!(places[0].health().unwrap().last_failure, Some(FailureReason::Timeout));
}

/// Item (g): a transport that makes no check first sends to a node whose hold has ended, and the answer ends the hold;
/// a left-out node gets its check first here as well.
#[test]
fn t35_52_without_a_check_first() {
    let nodes = checked_nodes("T3550I", &[A], healthy);
    let direct = nodes.direct[0].without_check_first();
    fail(&nodes, 0, FailureReason::Unreachable);
    nodes.places[0].lapse_hold_for_test();
    block_on(ask(&direct)).unwrap();
    assert!(nodes.sender.hosts_for(CHAIN_ID).is_empty(), "the node is checked first");
    assert_eq!(health(&nodes, 0).state, NodeState::Active);

    fail(&nodes, 0, FailureReason::Unreachable);
    nodes.places[0].lapse_hold_for_test();
    // It is the choice of the caller for its request: the next one through the node's own transport checks first.
    block_on(ask(&nodes.direct[0])).unwrap();
    assert_eq!(checks_of(&nodes, "a.test"), 1);

    nodes.places[0].set().book().leave_out(0, LeftOutCause::WrongKind);
    block_on(ask(&direct)).unwrap();
    assert_eq!(checks_of(&nodes, "a.test"), 2);
}
