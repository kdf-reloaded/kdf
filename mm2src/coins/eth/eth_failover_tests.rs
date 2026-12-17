//! CRD ch.35 §35.1.F at the level of the coin: nonce gathering and the signed-transaction broadcast
//! (R35.1.12, T35.31), the caller-supplied raw transaction (T35.32), the ERC-20 metadata reads and the node
//! order of tokens (T35.26, T35.33). Nodes are stubs; nothing here touches a network.

use super::eth_tests::{eth_coin_for_test, eth_coin_for_test_with_providers};
use super::*;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::*;
use crate::eth::alloy_compat::{AlloyTransport, KdfProvider};
use alloy::providers::Provider as _;
use common::block_on;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrd};

/// The per-request bound of a direct provider in production.
const DIRECT_BOUND_S: f64 = 30.;
const NODE_1: &str = "http://n1.test";
const NODE_2: &str = "http://n2.test";
const NODE_3: &str = "http://n3.test";
const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

fn instance(url: &str, handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> (Web3Instance, StubSender) {
    let (provider, sender) = stub_provider(&[url], DIRECT_BOUND_S, handler);
    (Web3Instance::for_test("", provider), sender)
}

/// The providers of `nodes` as nodes of one coin.
fn of_one_coin(nodes: Vec<Web3Instance>) -> Vec<Web3Instance> {
    Web3Instance::list_for_test(nodes.into_iter().map(|node| (node.url, node.web3)).collect())
}

fn nonce_reply(call: &Call, nonce: u64) -> Reply {
    Reply::Body(result_body(&call.request, &format!(r#""{nonce:#x}""#)))
}

fn rejection(call: &Call, message: &str) -> Reply { Reply::Body(error_body(&call.request, -32000, message)) }

fn my_address() -> Address {
    eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None)
        .1
        .my_address
}

/// The three nodes of T35.31: pending nonces 5, 7, 7; `send` decides what each of them answers to a
/// `eth_sendRawTransaction`.
fn three_nodes(send: [fn(&Call) -> Reply; 3]) -> (Vec<Web3Instance>, [StubSender; 3]) {
    let nonces = [5, 7, 7];
    let urls = [NODE_1, NODE_2, NODE_3];
    let mut instances = Vec::new();
    let mut senders = Vec::new();
    for ((url, nonce), send) in urls.into_iter().zip(nonces).zip(send) {
        let (node, sender) = instance(url, move |call| match call.method.as_str() {
            "eth_getTransactionCount" => nonce_reply(call, nonce),
            "eth_sendRawTransaction" => send(call),
            other => panic!("the stub node does not serve `{other}`"),
        });
        instances.push(node);
        senders.push(sender);
    }
    let [s1, s2, s3]: [StubSender; 3] = senders.try_into().ok().unwrap();
    (of_one_coin(instances), [s1, s2, s3])
}

fn accept(call: &Call) -> Reply { Reply::Body(result_body(&call.request, &format!(r#""{TX_HASH}""#))) }

#[test]
fn t35_31_the_highest_pending_nonce_wins_and_its_nodes_are_remembered() {
    let (nodes, [s1, s2, s3]) = three_nodes([accept, accept, accept]);
    let pending = block_on(pending_nonce_from_nodes(my_address(), &nodes, &[], 0.01)).unwrap();
    assert_eq!(pending.nonce, U256::from(7));
    assert_eq!(pending.nodes.len(), 2, "nodes two and three reported 7");
    for sender in [&s1, &s2, &s3] {
        assert_eq!(sender.hosts_for("eth_getTransactionCount").len(), 1, "one round");
    }
}

#[test]
fn t35_31_a_lagging_node_does_not_hold_the_send() {
    // Today's all-must-agree behavior would loop here; the highest nonce wins instead.
    let (nodes, _) = three_nodes([accept, accept, accept]);
    let nonce = get_addr_nonce(my_address(), nodes, vec![]).wait().unwrap();
    assert_eq!(nonce, U256::from(7));
}

#[test]
fn t35_31_the_transaction_goes_to_the_highest_nonce_nodes_only_and_one_acceptance_is_enough() {
    let (nodes, [s1, s2, s3]) = three_nodes([accept, |call| rejection(call, "already known"), accept]);
    let pending = block_on(pending_nonce_from_nodes(my_address(), &nodes, &[], 0.01)).unwrap();
    block_on(broadcast_signed_tx(&pending.nodes, &[1, 2, 3])).unwrap();
    assert!(s1.hosts_for("eth_sendRawTransaction").is_empty(), "node one is behind");
    assert_eq!(s2.hosts_for("eth_sendRawTransaction").len(), 1);
    assert_eq!(s3.hosts_for("eth_sendRawTransaction").len(), 1);
}

#[test]
fn t35_31_when_both_reject_the_send_fails_with_the_last_rejection() {
    let (nodes, _) = three_nodes([
        accept,
        |call| rejection(call, "already known"),
        |call| rejection(call, "replacement transaction underpriced"),
    ]);
    let pending = block_on(pending_nonce_from_nodes(my_address(), &nodes, &[], 0.01)).unwrap();
    let failed = block_on(broadcast_signed_tx(&pending.nodes, &[1, 2, 3])).unwrap_err();
    let err = failed.text;
    assert!(err.contains("replacement transaction underpriced"), "{err}");
    assert!(err.ends_with("(node http://n3.test)"), "{err}");
    assert!(!err.contains("already known"), "{err}");
    assert_eq!(failed.kind, crate::FailedBroadcastKind::NodeAlreadyHasIt);
}

#[test]
fn t35_31_the_broadcast_does_not_wait_for_a_node_that_never_answers() {
    // Node two hangs (only the 30 s bound would end it); node three accepts. The nodes are asked
    // concurrently and the first acceptance ends the broadcast.
    let (nodes, [_, s2, s3]) = three_nodes([accept, |_| Reply::Hang, accept]);
    let pending = block_on(pending_nonce_from_nodes(my_address(), &nodes, &[], 0.01)).unwrap();
    let started = std::time::Instant::now();
    block_on(broadcast_signed_tx(&pending.nodes, &[1, 2, 3])).unwrap();
    assert!(started.elapsed().as_secs_f64() < DIRECT_BOUND_S / 2.);
    assert_eq!(s2.hosts_for("eth_sendRawTransaction").len(), 1, "asked, not skipped");
    assert_eq!(s3.hosts_for("eth_sendRawTransaction").len(), 1);
}

// ---- The failures of a signed-transaction broadcast: their kind and their log lines (R35.1.12 step 2) ----

/// The per-request bound of the nodes of the tests below: short, so a node that never answers ends in a test's time.
const SHORT_BOUND_S: f64 = 0.05;

fn no_funds(call: &Call) -> Reply { rejection(call, "insufficient funds for gas * price + value") }

fn underpriced(call: &Call) -> Reply { rejection(call, "replacement transaction underpriced") }

fn already_known(call: &Call) -> Reply { rejection(call, "already known") }

fn refused_connection(_: &Call) -> Reply { Reply::Fail("connection refused".to_owned()) }

fn silent(_: &Call) -> Reply { Reply::Hang }

/// A JSON-RPC error that says nothing about the transaction: the internal error of the node.
fn internal_error(call: &Call) -> Reply { Reply::Body(error_body(&call.request, -32603, "Internal error")) }

/// A JSON-RPC error that says nothing about the transaction: the node limits the requests it serves.
fn limit_exceeded(call: &Call) -> Reply { Reply::Body(error_body(&call.request, -32005, "limit exceeded")) }

/// A JSON-RPC error whose code is not of the set of codes that say nothing about the transaction, with an ordinary
/// message: the node refuses the transaction.
fn method_not_found(call: &Call) -> Reply {
    Reply::Body(error_body(
        &call.request,
        -32601,
        "the method eth_sendRawTransaction does not exist/is not available",
    ))
}

/// The exchange with a node that answers the HTTP status 429, as the HTTP layer of the transport reports it.
fn http_429(_: &Call) -> Reply { Reply::Fail("HTTP 429 Too Many Requests".to_owned()) }

/// The nodes one to three of a coin with the ticker `ticker`, as many as `send` has entries, each behind its own
/// single-node provider with the bound [`SHORT_BOUND_S`]; `send` decides what each of them answers to a
/// `eth_sendRawTransaction`.
fn broadcast_nodes(ticker: &str, send: &[fn(&Call) -> Reply]) -> (Vec<Web3Instance>, Vec<StubSender>) {
    let urls: Vec<String> = [NODE_1, NODE_2, NODE_3][..send.len()]
        .iter()
        .map(|url| (*url).to_owned())
        .collect();
    let mut instances = Vec::new();
    let mut senders = Vec::new();
    for (node, send) in crate::node_url::listed_nodes(ticker, urls).into_iter().zip(send) {
        let send = *send;
        let (transport, sender) = stub_transport_of_nodes(vec![node], SHORT_BOUND_S, vec![], move |call| {
            assert_eq!(call.method, "eth_sendRawTransaction", "only the broadcast is served");
            send(call)
        });
        instances.push((String::new(), provider_from_transport(transport)));
        senders.push(sender);
    }
    (Web3Instance::list_for_test(instances), senders)
}

const RAW_TX: [u8; 3] = [1, 2, 3];

/// The hash the lines of a broadcast of [`RAW_TX`] name.
fn raw_tx_hash() -> String { format!("{:#x}", H256::from_slice(Keccak256::digest(&RAW_TX).as_slice())) }

/// The lines captured so far that name the coin `ticker`.
fn lines_of(ticker: &str) -> Vec<String> {
    let mark = format!("[{ticker}] ");
    captured_log_lines().into_iter().filter(|l| l.contains(&mark)).collect()
}

#[test]
fn a_failed_broadcast_names_how_the_asked_nodes_answered() {
    use crate::FailedBroadcastKind::{EveryNodeRefused, NodeAlreadyHasIt, NotEveryNodeAnswered};

    let cases: [(&[fn(&Call) -> Reply], crate::FailedBroadcastKind); 7] = [
        // Every asked node answered an error of its own.
        (&[no_funds, underpriced], EveryNodeRefused),
        (&[no_funds], EveryNodeRefused),
        // A node that gave no answer leaves it open whether it took the transaction.
        (&[no_funds, refused_connection], NotEveryNodeAnswered),
        (&[silent, no_funds], NotEveryNodeAnswered),
        (&[refused_connection, silent, refused_connection], NotEveryNodeAnswered),
        // A node that answers that it already has the transaction did not refuse it.
        (&[no_funds, already_known], NodeAlreadyHasIt),
        (&[already_known, refused_connection], NodeAlreadyHasIt),
    ];
    for (case, (send, kind)) in cases.into_iter().enumerate() {
        let (nodes, senders) = broadcast_nodes("TBCASTKIND", send);
        let failed = block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap_err();
        assert_eq!(failed.kind, kind, "case {case}");
        for sender in &senders {
            assert_eq!(sender.hosts_for("eth_sendRawTransaction").len(), 1, "case {case}");
        }
    }

    // No node to ask: no node refused.
    let failed = block_on(broadcast_signed_tx(&[], &RAW_TX)).unwrap_err();
    assert_eq!(failed.kind, NotEveryNodeAnswered);
    assert!(failed.text.contains("No node to broadcast the transaction to"));
}

#[test]
fn the_kind_of_a_failed_broadcast_is_decided_by_the_failures_of_its_nodes() {
    use crate::eth::alloy_compat::transport::NotedFailure;
    use crate::FailedBroadcastKind::{EveryNodeRefused, NodeAlreadyHasIt, NotEveryNodeAnswered};

    let error = |message: &str| NotedFailure::JsonRpc {
        code: -32000,
        message: message.to_owned(),
        http_status: None,
    };
    let no_answer = NotedFailure::Other("no answer within 30 s".to_owned());
    let kind = |failures: &[NotedFailure]| failed_broadcast_kind(failures.iter());

    assert_eq!(kind(&[error("nonce too low")]), EveryNodeRefused);
    assert_eq!(kind(&[error("nonce too low"), error("underpriced")]), EveryNodeRefused);
    assert_eq!(kind(&[error("nonce too low"), no_answer.clone()]), NotEveryNodeAnswered);
    assert_eq!(kind(&[no_answer.clone()]), NotEveryNodeAnswered);
    assert_eq!(kind(&[]), NotEveryNodeAnswered);
    assert_eq!(
        kind(&[error("nonce too low"), error("ALREADY KNOWN")]),
        NodeAlreadyHasIt
    );
    assert_eq!(kind(&[error("already known"), no_answer]), NodeAlreadyHasIt);
    // The text of a failure that is not a JSON-RPC error is not read for a phrase.
    assert_eq!(
        kind(&[NotedFailure::Other("already known".to_owned())]),
        NotEveryNodeAnswered
    );
}

/// Each phrase of the set is matched on its own, in the message of a common client and whatever the letter case;
/// a refusal is not matched, and "unknown transaction" is not matched by "known transaction".
#[test]
fn a_node_that_already_has_the_transaction_is_recognized_by_a_set_of_phrases() {
    let has_it = [
        ("already known", "already known"),
        // A client that writes the phrase without a space.
        ("alreadyknown", "AlreadyKnown"),
        (
            "known transaction",
            "Known transaction: 5d1cb7c1b0e1d1a0b3b0e1cbe1f2c36b",
        ),
        (
            "already imported",
            "Transaction with the same hash was already imported.",
        ),
        ("already exists", "transaction already exists in the pool"),
    ];
    for (phrase, message) in has_it {
        assert!(node_already_has_tx(message), "a message of the set is not matched");
        assert!(
            node_already_has_tx(&message.to_uppercase()),
            "a message of the set in upper case is not matched"
        );
        assert!(
            message.to_lowercase().contains(phrase),
            "a message does not hold the phrase it stands for"
        );
        let other_phrases = has_it.iter().filter(|(other, _)| *other != phrase);
        for (other, _) in other_phrases {
            assert!(
                !message.to_lowercase().contains(other),
                "a message holds two phrases of the set, so it does not test one phrase alone"
            );
        }
    }
    assert_eq!(
        has_it.len(),
        NODE_ALREADY_HAS_TX_PHRASES.len(),
        "the test does not cover the whole set"
    );
    for phrase in NODE_ALREADY_HAS_TX_PHRASES {
        assert!(
            has_it.iter().any(|(tested, _)| *tested == phrase),
            "a phrase of the set has no message in the test"
        );
        assert_eq!(
            phrase,
            phrase.to_lowercase(),
            "a phrase of the set is not in lower case"
        );
    }

    let refusals = [
        "nonce too low",
        "replacement transaction underpriced",
        "transaction underpriced",
        "insufficient funds for gas * price + value",
        "max fee per gas less than block base fee",
        "exceeds block gas limit",
        "unknown transaction",
        "Unknown Transaction type",
        "UnknownTransaction",
        "",
    ];
    for message in refusals {
        assert!(
            !node_already_has_tx(message),
            "a refusal is taken for a held transaction"
        );
    }
}

/// The code of an ordinary refusal: the server error most nodes answer for a transaction they do not take.
const REFUSAL_CODE: i64 = -32000;

/// A JSON-RPC error of a broadcast is one of three things: the node already has the transaction, the error says
/// nothing about the transaction (one of a set of codes, whatever the message, or one of a set of phrases, whatever
/// the code and the letter case), or the node refused the transaction.
#[test]
fn the_error_of_a_broadcast_is_a_held_transaction_no_answer_or_a_refusal() {
    use BroadcastErrorAnswer::{AlreadyHasTx, NoAnswerAboutTx, Refusal};

    // Each code alone: its message holds no phrase of the set, and is a refusal under another code.
    let codes = [
        (-32603, "Internal error"),
        (-32005, "limit exceeded"),
        (429, "slow down"),
    ];
    for (code, message) in codes {
        assert_eq!(
            broadcast_error_answer(code, message),
            NoAnswerAboutTx,
            "a code of the set is taken for an answer about the transaction"
        );
        assert_eq!(
            broadcast_error_answer(code, ""),
            NoAnswerAboutTx,
            "a code of the set does not decide without a message"
        );
        assert_eq!(
            broadcast_error_answer(REFUSAL_CODE, message),
            Refusal,
            "a message of a code of the set holds a phrase, so it does not test the code alone"
        );
    }
    assert_eq!(
        codes.len(),
        NO_ANSWER_ABOUT_TX_CODES.len(),
        "the test does not cover the whole set of codes"
    );
    for code in NO_ANSWER_ABOUT_TX_CODES {
        assert!(
            codes.iter().any(|(tested, _)| *tested == code),
            "a code of the set is not in the test"
        );
    }

    // A code that is not of the set decides nothing: method not found (JSON-RPC 2.0), method not supported and
    // resource unavailable (EIP-1474). With an ordinary message such an error refuses the transaction; with a
    // phrase of the set it says nothing about the transaction; with a phrase of a held transaction the node has it.
    let codes_outside_the_set = [
        (
            -32601,
            "the method eth_sendRawTransaction does not exist/is not available",
        ),
        (-32004, "method not supported"),
        (-32002, "resource unavailable"),
    ];
    for (code, message) in codes_outside_the_set {
        assert!(
            !NO_ANSWER_ABOUT_TX_CODES.contains(&code),
            "a code that decides nothing is in the set"
        );
        assert_eq!(
            broadcast_error_answer(code, message),
            Refusal,
            "a code outside the set with an ordinary message is not a refusal"
        );
        assert_eq!(
            broadcast_error_answer(code, ""),
            Refusal,
            "a code outside the set without a message is not a refusal"
        );
        for phrase in NO_ANSWER_ABOUT_TX_PHRASES {
            assert_eq!(
                broadcast_error_answer(code, &format!("{message}: {phrase}")),
                NoAnswerAboutTx,
                "a phrase of the set does not decide under a code outside the set"
            );
        }
        assert_eq!(
            broadcast_error_answer(code, "Request rate-limited, try later"),
            NoAnswerAboutTx,
            "a rate-limit message does not decide under a code outside the set"
        );
        assert_eq!(
            broadcast_error_answer(code, "already known"),
            AlreadyHasTx,
            "a held transaction is not recognized under a code outside the set"
        );
    }

    // Each phrase alone, under the code of an ordinary refusal and whatever the letter case.
    let phrases = [
        ("rate limit", "Rate limit reached for this endpoint"),
        ("rate-limit", "Request rate-limited, try later"),
        ("ratelimit", "RateLimit reached"),
        ("too many requests", "Too Many Requests"),
        ("throttl", "The request was Throttled"),
        ("quota", "Daily Quota used up"),
    ];
    for (phrase, message) in phrases {
        for text in [message.to_owned(), message.to_uppercase(), message.to_lowercase()] {
            assert_eq!(
                broadcast_error_answer(REFUSAL_CODE, &text),
                NoAnswerAboutTx,
                "a phrase of the set is taken for an answer about the transaction"
            );
        }
        assert!(
            message.to_lowercase().contains(phrase),
            "a message does not hold the phrase it stands for"
        );
        let other_phrases = phrases.iter().filter(|(other, _)| *other != phrase);
        for (other, _) in other_phrases {
            assert!(
                !message.to_lowercase().contains(other),
                "a message holds two phrases of the set, so it does not test one phrase alone"
            );
        }
    }
    assert_eq!(
        phrases.len(),
        NO_ANSWER_ABOUT_TX_PHRASES.len(),
        "the test does not cover the whole set of phrases"
    );
    for phrase in NO_ANSWER_ABOUT_TX_PHRASES {
        assert!(
            phrases.iter().any(|(tested, _)| *tested == phrase),
            "a phrase of the set has no message in the test"
        );
        assert_eq!(
            phrase,
            phrase.to_lowercase(),
            "a phrase of the set is not in lower case"
        );
    }

    // A node that already has the transaction wins over a code and over a phrase of the two sets.
    let held = [
        (-32603, "already known"),
        (429, "Already Known"),
        (REFUSAL_CODE, "already known; rate limit reached"),
    ];
    for (code, message) in held {
        assert_eq!(
            broadcast_error_answer(code, message),
            AlreadyHasTx,
            "a held transaction is not recognized under a code or a phrase of the sets"
        );
    }

    // Every other error refuses the transaction.
    let refusals = [
        (REFUSAL_CODE, "nonce too low"),
        (REFUSAL_CODE, "insufficient funds for gas * price + value"),
        (REFUSAL_CODE, "replacement transaction underpriced"),
        (REFUSAL_CODE, "exceeds block gas limit"),
        (REFUSAL_CODE, "max fee per gas less than block base fee"),
        (REFUSAL_CODE, ""),
        (-32003, "transaction rejected"),
        (-32602, "invalid params"),
    ];
    for (code, message) in refusals {
        assert_eq!(
            broadcast_error_answer(code, message),
            Refusal,
            "a refusal is not taken for a refusal"
        );
    }
}

/// A node whose JSON-RPC error says nothing about the transaction counts as a node that did not answer: the kind is
/// "every asked node refused" only when every asked node refused the transaction.
#[test]
fn an_error_that_says_nothing_about_the_transaction_counts_as_no_answer_in_the_kind() {
    use crate::eth::alloy_compat::transport::NotedFailure;
    use crate::FailedBroadcastKind::{EveryNodeRefused, NodeAlreadyHasIt, NotEveryNodeAnswered};

    let error = |code: i64, message: &str| NotedFailure::JsonRpc {
        code,
        message: message.to_owned(),
        http_status: None,
    };
    let kind = |failures: &[NotedFailure]| failed_broadcast_kind(failures.iter());

    assert_eq!(kind(&[error(-32603, "Internal error")]), NotEveryNodeAnswered);
    assert_eq!(
        kind(&[error(-32005, "limit exceeded"), error(REFUSAL_CODE, "nonce too low")]),
        NotEveryNodeAnswered
    );
    assert_eq!(
        kind(&[error(REFUSAL_CODE, "nonce too low"), error(-32005, "limit exceeded")]),
        NotEveryNodeAnswered
    );
    assert_eq!(
        kind(&[
            error(REFUSAL_CODE, "nonce too low"),
            error(REFUSAL_CODE, "replacement transaction underpriced")
        ]),
        EveryNodeRefused
    );
    assert_eq!(
        kind(&[
            error(REFUSAL_CODE, "rate limit reached"),
            error(REFUSAL_CODE, "already known")
        ]),
        NodeAlreadyHasIt
    );
    // Each code and each phrase of the two sets, as the only asked node and beside a node that refused.
    for code in NO_ANSWER_ABOUT_TX_CODES {
        assert_eq!(kind(&[error(code, "an error")]), NotEveryNodeAnswered);
        assert_eq!(
            kind(&[error(REFUSAL_CODE, "nonce too low"), error(code, "an error")]),
            NotEveryNodeAnswered
        );
    }
    for phrase in NO_ANSWER_ABOUT_TX_PHRASES {
        assert_eq!(kind(&[error(REFUSAL_CODE, phrase)]), NotEveryNodeAnswered);
    }
    // A code outside the set refuses the transaction with an ordinary message, and says nothing about it with a
    // phrase of the set.
    for code in [-32601, -32004, -32002] {
        assert_eq!(kind(&[error(code, "an error")]), EveryNodeRefused);
        assert_eq!(
            kind(&[error(REFUSAL_CODE, "nonce too low"), error(code, "an error")]),
            EveryNodeRefused
        );
        assert_eq!(kind(&[error(code, "rate limit reached")]), NotEveryNodeAnswered);
    }
}

/// The line of a node that failed a broadcast: the R35.1.16 form with the transaction hash and the failure, and
/// the note that another node took the transaction when one did.
#[test]
fn the_line_of_a_failed_broadcast_names_the_node_the_transaction_and_the_failure() {
    use crate::eth::alloy_compat::transport::NotedFailure;

    let hash = H256::from_slice(&[0xab; 32]);
    let hash_text = format!("0x{}", "ab".repeat(32));
    let named = |before: &str, after: &str| Some(format!("[TLINE] {before}http://n2.test (node 2 of 3){after}"));
    let refusal = NotedFailure::JsonRpc {
        code: -32000,
        message: "nonce too low".to_owned(),
        http_status: None,
    };
    let no_answer = NotedFailure::Other("no answer within 30 s".to_owned());

    assert_eq!(
        broadcast_failure_log(hash, &refusal, false, named),
        format!(
            "[TLINE] Broadcast of transaction {hash_text} failed (error -32000: nonce too low) on node \
             http://n2.test (node 2 of 3)"
        )
    );
    assert_eq!(
        broadcast_failure_log(hash, &no_answer, false, named),
        format!(
            "[TLINE] Broadcast of transaction {hash_text} failed (no answer within 30 s) on node http://n2.test \
             (node 2 of 3)"
        )
    );
    assert_eq!(
        broadcast_failure_log(hash, &refusal, true, named),
        format!(
            "[TLINE] Broadcast of transaction {hash_text} failed (error -32000: nonce too low) on node \
             http://n2.test (node 2 of 3); another node took the transaction"
        )
    );
    // A node that cannot be named keeps both forms without the node part.
    assert_eq!(
        broadcast_failure_log(hash, &no_answer, false, |_, _| None),
        format!("Broadcast of transaction {hash_text} failed (no answer within 30 s)")
    );
    assert_eq!(
        broadcast_failure_log(hash, &no_answer, true, |_, _| None),
        format!(
            "Broadcast of transaction {hash_text} failed (no answer within 30 s); another node took the transaction"
        )
    );
}

/// Every node whose failure a failed broadcast saw gets one WARN line, and a node that answered a JSON-RPC error is
/// not warned about a second time by the line of its transport.
#[test]
fn a_failed_broadcast_warns_once_about_every_node_that_failed() {
    let capturing = install_log_capture();
    let ticker = "TBCASTWARN";
    let (nodes, _) = broadcast_nodes(ticker, &[no_funds, silent, refused_connection]);
    let failed = block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap_err();
    assert_eq!(failed.kind, crate::FailedBroadcastKind::NotEveryNodeAnswered);
    if !capturing {
        return;
    }
    let warned: Vec<String> = lines_of(ticker)
        .into_iter()
        .filter(|l| l.starts_with("WARN ") && !is_hold_line(l))
        .collect();
    let line = |failure: &str, node: &str| {
        format!(
            "WARN [{ticker}] Broadcast of transaction {} failed ({failure}) on node {node}",
            raw_tx_hash()
        )
    };
    let expected = [
        line(
            "error -32000: insufficient funds for gas * price + value",
            "http://n1.test (node 1 of 3)",
        ),
        line("no answer within 0.05 s", "http://n2.test (node 2 of 3)"),
        line("connection refused", "http://n3.test (node 3 of 3)"),
    ];
    for expected in &expected {
        assert_eq!(
            warned.iter().filter(|l| *l == expected).count(),
            1,
            "the line of a failed node is not written exactly once"
        );
    }
    assert_eq!(warned.len(), 3, "a WARN line beside the one line per failed node");
}

/// A node whose failure the broadcast saw before another node accepted gets its line too, and the line says that
/// another node took the transaction.
#[test]
fn a_node_that_failed_before_another_accepted_is_warned_about_with_that_note() {
    let capturing = install_log_capture();
    let ticker = "TBCASTTOOK";
    let accept_later: fn(&Call) -> Reply =
        |call| Reply::BodyAfter(0.02, result_body(&call.request, &format!(r#""{TX_HASH}""#)));
    let (nodes, _) = broadcast_nodes(ticker, &[underpriced, accept_later]);
    block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap();
    if !capturing {
        return;
    }
    let warned: Vec<String> = lines_of(ticker)
        .into_iter()
        .filter(|l| l.starts_with("WARN "))
        .collect();
    let expected = format!(
        "WARN [{ticker}] Broadcast of transaction {} failed (error -32000: replacement transaction underpriced) on \
         node http://n1.test (node 1 of 2); another node took the transaction",
        raw_tx_hash()
    );
    assert_eq!(warned, [expected]);
}

/// When another node took the transaction, a node that answered that it already has it has the transaction from a
/// sibling: its line is written at DEBUG, and a node that answered another error keeps its WARN line. When no node
/// took the transaction, the line of a node that answered that it already has it is a WARN line like the others.
#[test]
fn a_node_that_already_has_the_transaction_is_warned_about_only_when_no_node_took_it() {
    let capturing = install_log_capture();
    let of_the_broadcast = |ticker: &str, level: &str| {
        let mark = format!("{level} [{ticker}] Broadcast of transaction {} failed (", raw_tx_hash());
        let lines: Vec<String> = lines_of(ticker).into_iter().filter(|l| l.starts_with(&mark)).collect();
        (mark, lines)
    };

    // Another node took the transaction.
    let taken = "TBCASTSIBLING";
    let accept_later: fn(&Call) -> Reply =
        |call| Reply::BodyAfter(0.02, result_body(&call.request, &format!(r#""{TX_HASH}""#)));
    let (nodes, _) = broadcast_nodes(taken, &[underpriced, already_known, accept_later]);
    block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap();
    // No node took the transaction.
    let not_taken = "TBCASTNOSIBLING";
    let (nodes, _) = broadcast_nodes(not_taken, &[no_funds, already_known]);
    let failed = block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap_err();
    assert_eq!(failed.kind, crate::FailedBroadcastKind::NodeAlreadyHasIt);
    if !capturing {
        return;
    }

    let (mark, warned) = of_the_broadcast(taken, "WARN");
    let expected = format!(
        "{mark}error -32000: replacement transaction underpriced) on node http://n1.test (node 1 of 3); another node \
         took the transaction"
    );
    assert_eq!(warned, [expected]);
    let (mark, quiet) = of_the_broadcast(taken, "DEBUG");
    let expected = format!(
        "{mark}error -32000: already known) on node http://n2.test (node 2 of 3); another node took the transaction"
    );
    assert_eq!(quiet, [expected]);

    let (mark, mut warned) = of_the_broadcast(not_taken, "WARN");
    warned.sort();
    let line = |failure: &str, node: &str| format!("{mark}error -32000: {failure}) on node {node}");
    let expected = [
        line("already known", "http://n2.test (node 2 of 2)"),
        line(
            "insufficient funds for gas * price + value",
            "http://n1.test (node 1 of 2)",
        ),
    ];
    assert_eq!(warned, expected);
    let (_, quiet) = of_the_broadcast(not_taken, "DEBUG");
    assert_eq!(
        quiet.len(),
        0,
        "a line of a broadcast that no node took is written at DEBUG"
    );
}

/// A re-broadcast answers held, refused or open, asks every node, and writes the lines of its failed nodes at DEBUG.
#[test]
fn a_rebroadcast_answers_held_refused_or_open_and_logs_at_debug() {
    use crate::PaymentRebroadcast::{Held, Open, Refused};

    let capturing = install_log_capture();
    let ticker = "TREBCAST";
    let accept_later: fn(&Call) -> Reply =
        |call| Reply::BodyAfter(0.02, result_body(&call.request, &format!(r#""{TX_HASH}""#)));
    let cases: [(&[fn(&Call) -> Reply], crate::PaymentRebroadcast); 8] = [
        (&[no_funds, accept_later], Held),
        (&[refused_connection, accept], Held),
        // A node that already has the transaction holds it, whatever the other nodes answer.
        (&[no_funds, already_known], Held),
        (&[already_known, silent], Held),
        (&[no_funds, underpriced, no_funds], Refused),
        (&[no_funds, refused_connection], Open),
        (&[silent, no_funds], Open),
        (&[refused_connection, refused_connection], Open),
    ];
    for (case, (send, answer)) in cases.into_iter().enumerate() {
        let (nodes, senders) = broadcast_nodes(ticker, send);
        assert_eq!(block_on(rebroadcast_signed_tx(&nodes, &RAW_TX)), answer, "case {case}");
        if answer != Held {
            for sender in &senders {
                assert_eq!(sender.hosts_for("eth_sendRawTransaction").len(), 1, "case {case}");
            }
        }
    }
    assert_eq!(block_on(rebroadcast_signed_tx(&[], &RAW_TX)), Open, "no node to ask");
    if !capturing {
        return;
    }
    let lines = lines_of(ticker);
    let of_the_broadcast = format!("[{ticker}] Broadcast of transaction {} failed (", raw_tx_hash());
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("DEBUG ") && l.contains(&of_the_broadcast)),
        "the line of a node that failed a re-broadcast is not written at DEBUG"
    );
    let above_debug = lines
        .iter()
        .filter(|l| l.starts_with("WARN ") || l.starts_with("ERROR ") || l.starts_with("INFO "))
        .filter(|l| !is_hold_line(l))
        .count();
    assert_eq!(above_debug, 0, "a re-broadcast writes a line above DEBUG");
}

/// A first broadcast to one node that answers an internal error is not refused: the node said nothing about the
/// transaction. The same holds for a node that limits its requests and for a node whose HTTP status is 429, which
/// is a failure of the exchange. The line of the node still names the code and the message of its error.
#[test]
fn a_first_broadcast_that_gets_no_answer_about_the_transaction_is_not_refused() {
    use crate::FailedBroadcastKind::{EveryNodeRefused, NotEveryNodeAnswered};

    let capturing = install_log_capture();
    let ticker = "TBCASTNOANSWER";
    let cases: [(&[fn(&Call) -> Reply], crate::FailedBroadcastKind); 9] = [
        (&[internal_error], NotEveryNodeAnswered),
        (&[limit_exceeded], NotEveryNodeAnswered),
        (&[http_429], NotEveryNodeAnswered),
        (&[limit_exceeded, no_funds], NotEveryNodeAnswered),
        (&[no_funds, http_429], NotEveryNodeAnswered),
        (&[internal_error, limit_exceeded, http_429], NotEveryNodeAnswered),
        // The nodes that refuse the transaction are still told from them.
        (&[no_funds], EveryNodeRefused),
        // A code outside the set with an ordinary message refuses the transaction.
        (&[method_not_found], EveryNodeRefused),
        (&[method_not_found, no_funds], EveryNodeRefused),
    ];
    for (case, (send, kind)) in cases.into_iter().enumerate() {
        let (nodes, senders) = broadcast_nodes(ticker, send);
        let failed = block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap_err();
        assert_eq!(failed.kind, kind, "case {case}");
        for sender in &senders {
            assert_eq!(sender.hosts_for("eth_sendRawTransaction").len(), 1, "case {case}");
        }
    }
    if !capturing {
        return;
    }
    let warned: Vec<String> = lines_of(ticker)
        .into_iter()
        .filter(|l| l.starts_with("WARN "))
        .collect();
    let line = |failure: &str, node: &str| {
        format!(
            "WARN [{ticker}] Broadcast of transaction {} failed ({failure}) on node {node}",
            raw_tx_hash()
        )
    };
    let expected = [
        line("error -32603: Internal error", "http://n1.test (node 1 of 1)"),
        line("error -32005: limit exceeded", "http://n1.test (node 1 of 1)"),
        line("HTTP 429 Too Many Requests", "http://n1.test (node 1 of 1)"),
    ];
    for expected in &expected {
        assert_eq!(
            warned.iter().filter(|l| *l == expected).count(),
            1,
            "the line of a node that gave no answer about the transaction is not written exactly once"
        );
    }
}

/// A re-broadcast to nodes that all answer an error which says nothing about the transaction stays open: it is
/// refused only when every node refused the transaction.
#[test]
fn a_rebroadcast_that_gets_no_answer_about_the_transaction_stays_open() {
    use crate::PaymentRebroadcast::{Held, Open, Refused};

    let cases: [(&[fn(&Call) -> Reply], crate::PaymentRebroadcast); 9] = [
        (&[limit_exceeded, limit_exceeded], Open),
        (&[internal_error], Open),
        (&[limit_exceeded, no_funds, underpriced], Open),
        (&[http_429, no_funds], Open),
        (&[no_funds, underpriced], Refused),
        // A code outside the set with an ordinary message refuses the transaction.
        (&[method_not_found], Refused),
        (&[method_not_found, no_funds], Refused),
        // A node that takes the transaction, or has it, still holds it.
        (&[limit_exceeded, accept], Held),
        (&[internal_error, already_known], Held),
    ];
    for (case, (send, answer)) in cases.into_iter().enumerate() {
        let (nodes, senders) = broadcast_nodes("TREBCASTNOANSWER", send);
        assert_eq!(block_on(rebroadcast_signed_tx(&nodes, &RAW_TX)), answer, "case {case}");
        if answer != Held {
            for sender in &senders {
                assert_eq!(sender.hosts_for("eth_sendRawTransaction").len(), 1, "case {case}");
            }
        }
    }
}

/// T35.34: a node of the nonce gathering that fails is named with the coin's ticker and its position in the
/// coin's list (R35.1.16), not "1 of 1". Another node answered in the round, so the line is a warning that says so
/// and does not read as an error (R35.1.12).
#[test]
fn t35_34_a_failing_node_of_the_nonce_gathering_is_named_with_ticker_and_list_position() {
    let capturing = install_log_capture();
    let listed = crate::node_url::listed_nodes("T3534NONCE", vec![NODE_1.into(), NODE_2.into(), NODE_3.into()]);
    let mut instances = Vec::new();
    for (i, node) in listed.into_iter().enumerate() {
        let failing = i == 1;
        let (transport, _) = stub_transport_of_nodes(vec![node], DIRECT_BOUND_S, vec![], move |call| {
            if failing {
                Reply::Fail("connection refused".to_owned())
            } else {
                nonce_reply(call, 7)
            }
        });
        instances.push((String::new(), provider_from_transport(transport)));
    }
    let instances = Web3Instance::list_for_test(instances);
    let pending = block_on(pending_nonce_from_nodes(my_address(), &instances, &[], 0.01)).unwrap();
    assert_eq!(pending.nodes.len(), 2);
    if capturing {
        let lines: Vec<String> = captured_log_lines()
            .into_iter()
            .filter(|l| l.contains("[T3534NONCE] "))
            .collect();
        let warned = format!("[T3534NONCE] Nonce request for addr {:?} failed (", my_address());
        assert!(
            lines.iter().any(|l| l.starts_with("WARN ")
                && l.contains(&warned)
                && l.ends_with(" on node http://n2.test (node 2 of 3); another node answered")),
            "{lines:?}"
        );
        assert!(lines.iter().all(|l| !l.starts_with("ERROR ")), "{lines:?}");
        assert!(
            lines
                .iter()
                .filter(|l| l.starts_with("WARN "))
                .all(|l| !l.contains("[T3534NONCE] Error ")),
            "{lines:?}"
        );
    }
}

/// R35.1.12: the level and the text of the line of a node that failed the nonce request depend on whether another
/// node answered in the same round and, when none did, on whether the round will be repeated. Only a failure in the
/// last round, when the request fails, reads as an error.
#[test]
fn t35_31_a_nonce_failure_is_an_error_only_when_no_node_answered_in_the_last_round() {
    use common::log::log_crate::Level;
    let addr = my_address();
    let named = |before: &str, after: &str| Some(format!("[T3531] {before}http://n2.test (node 2 of 3){after}"));
    let retrying = |round: u32| {
        format!(
            "[T3531] Nonce request for addr {addr:?} failed (HTTP 429) on node http://n2.test (node 2 of 3); no node \
             answered, retrying (round {round} of 6)"
        )
    };

    // Another node answered: a warning in any round.
    for round in [1, 6] {
        let (level, text) = nonce_failure_log("HTTP 429", addr, true, round, named);
        assert_eq!(level, Level::Warn);
        assert_eq!(
            text,
            format!(
                "[T3531] Nonce request for addr {addr:?} failed (HTTP 429) on node http://n2.test (node 2 of 3); \
                 another node answered"
            )
        );
        assert!(!text.contains("Error "), "{text}");
    }

    // No node answered and the round will be repeated: a warning that says so.
    for round in [1, 5] {
        let (level, text) = nonce_failure_log("HTTP 429", addr, false, round, named);
        assert_eq!(level, Level::Warn);
        assert_eq!(text, retrying(round));
        assert!(!text.contains("Error "), "{text}");
    }

    // No node answered in the last round, so the request fails: the error, in its original text.
    let (level, text) = nonce_failure_log("HTTP 429", addr, false, 6, named);
    assert_eq!(level, Level::Error);
    assert_eq!(
        text,
        format!("[T3531] Error HTTP 429 when getting nonce for addr {addr:?} from node http://n2.test (node 2 of 3)")
    );

    // A node that cannot be named keeps all three forms without the node part.
    let (level, text) = nonce_failure_log("HTTP 429", addr, true, 1, |_, _| None);
    assert_eq!(level, Level::Warn);
    assert_eq!(
        text,
        format!("Nonce request for addr {addr:?} failed (HTTP 429); another node answered")
    );
    let (level, text) = nonce_failure_log("HTTP 429", addr, false, 5, |_, _| None);
    assert_eq!(level, Level::Warn);
    assert_eq!(
        text,
        format!("Nonce request for addr {addr:?} failed (HTTP 429); no node answered, retrying (round 5 of 6)")
    );
    let (level, text) = nonce_failure_log("HTTP 429", addr, false, 6, |_, _| None);
    assert_eq!(level, Level::Error);
    assert_eq!(text, format!("Error HTTP 429 when getting nonce for addr {addr:?}"));
}

#[test]
fn t35_31_no_node_answering_the_nonce_is_six_rounds_then_failure() {
    let capturing = install_log_capture();
    let listed = crate::node_url::listed_nodes("T3531ROUNDS", vec![NODE_1.into(), NODE_2.into()]);
    let mut senders = Vec::new();
    let mut nodes = Vec::new();
    for node in listed {
        let (transport, sender) = stub_transport_of_nodes(vec![node], DIRECT_BOUND_S, vec![], |_| {
            Reply::Fail("connection refused".to_owned())
        });
        nodes.push((String::new(), provider_from_transport(transport)));
        senders.push(sender);
    }
    let nodes = Web3Instance::list_for_test(nodes);
    let started = std::time::Instant::now();
    let err = block_on(pending_nonce_from_nodes(my_address(), &nodes, &[], 0.02))
        .err()
        .unwrap();
    assert!(err.contains("Couldn't get nonce"), "{err}");
    for sender in &senders {
        assert_eq!(
            sender.hosts_for("eth_getTransactionCount").len(),
            6,
            "one request per round"
        );
    }
    // Five pauses between six rounds.
    assert!(started.elapsed().as_secs_f64() >= 5. * 0.02);

    // Rounds 1 to 5 are warnings that say the round is repeated; only round 6, which ends the request, is an error.
    if capturing {
        let lines: Vec<String> = captured_log_lines()
            .into_iter()
            .filter(|l| l.contains("[T3531ROUNDS] ") && (l.contains("Nonce request") || l.contains("getting nonce")))
            .collect();
        assert_eq!(lines.len(), 12, "two nodes, six rounds: {lines:?}");
        for (round, round_lines) in (1..=6).zip(lines.chunks(2)) {
            for (i, line) in round_lines.iter().enumerate() {
                let node = format!("http://n{0}.test (node {0} of 2)", i + 1);
                if round < 6 {
                    assert!(line.starts_with("WARN "), "{line}");
                    assert!(!line.contains("[T3531ROUNDS] Error "), "{line}");
                    assert!(
                        line.contains(&format!(" on node {node}; no node answered, retrying (round ")),
                        "{line}"
                    );
                    assert!(line.ends_with(&format!(" (round {round} of 6)")), "{line}");
                } else {
                    assert!(line.starts_with("ERROR "), "{line}");
                    let ending = format!(" when getting nonce for addr {:?} from node {node}", my_address());
                    assert!(line.ends_with(&ending), "{line}");
                }
            }
        }
    }
}

#[test]
fn t35_31_a_signed_swap_send_uses_the_highest_nonce_and_only_its_nodes() {
    // The whole path: nonce gathering, signing, broadcast, and the nonce-increase wait.
    let sent: Arc<Mutex<Vec<u64>>> = Arc::default();
    let node3_nonce = Arc::new(AtomicU64::new(7));
    let mut instances = Vec::new();
    let mut senders = Vec::new();
    for (url, start) in [(NODE_1, 5u64), (NODE_2, 7), (NODE_3, 7)] {
        let sent = sent.clone();
        let live = node3_nonce.clone();
        let (node, sender) = instance(url, move |call| match (call.host.as_str(), call.method.as_str()) {
            (_, "eth_getTransactionCount") if call.host == "n3.test" => nonce_reply(call, live.load(AtomicOrd::SeqCst)),
            (_, "eth_getTransactionCount") => nonce_reply(call, start),
            ("n2.test", "eth_sendRawTransaction") => rejection(call, "already known"),
            ("n3.test", "eth_sendRawTransaction") => {
                let raw = hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                let tx = signed_eth_tx_from_bytes(&raw).unwrap();
                sent.lock().unwrap().push(tx.nonce.as_u64());
                // The node now counts the transaction.
                live.store(8, AtomicOrd::SeqCst);
                accept(call)
            },
            other => panic!("the stub node must not receive {other:?}"),
        });
        instances.push(node);
        senders.push(sender);
    }
    let (main, _main_sender) = stub_provider(&["http://main.test"], 10., |call| match call.method.as_str() {
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"gasUsedRatio":[0.5],"reward":[[]]}"#,
        )),
        other => panic!("the main provider must not serve `{other}` here"),
    });
    let (ctx, coin) = eth_coin_for_test_with_providers(
        EthCoinType::Eth,
        main,
        of_one_coin(instances),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    block_on(sign_and_send_transaction_impl(
        ctx,
        coin.clone(),
        1000000000000u64.into(),
        Action::Call(coin.my_address),
        vec![],
        21000.into(),
    ))
    .unwrap();
    assert_eq!(*sent.lock().unwrap(), vec![7], "signed with the highest pending nonce");
    assert!(
        senders[0].hosts_for("eth_sendRawTransaction").is_empty(),
        "the lagging node gets no copy"
    );
    assert_eq!(senders[1].hosts_for("eth_sendRawTransaction").len(), 1);
    assert_eq!(senders[2].hosts_for("eth_sendRawTransaction").len(), 1);
}

/// The error of a signed send whose broadcast no asked node accepted keeps the signed transaction and the text of
/// the last failure, and names how the asked nodes answered.
#[test]
fn a_signed_send_whose_broadcast_failed_keeps_the_transaction_and_names_the_kind() {
    use crate::FailedBroadcastKind::{EveryNodeRefused, NotEveryNodeAnswered};

    let cases: [(fn(&Call) -> Reply, crate::FailedBroadcastKind); 2] =
        [(no_funds, EveryNodeRefused), (refused_connection, NotEveryNodeAnswered)];
    for (node_three, kind) in cases {
        // Node one is behind and is not sent the transaction; nodes two and three are asked.
        let (instances, [s1, s2, s3]) = three_nodes([accept, underpriced, node_three]);
        let (main, _main_sender) = stub_provider(&["http://main.test"], 10., |call| match call.method.as_str() {
            "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
            "eth_feeHistory" => Reply::Body(result_body(
                &call.request,
                concat!(
                    r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"#,
                    r#""gasUsedRatio":[0.5],"reward":[[]]}"#
                ),
            )),
            other => panic!("the main provider must not serve `{other}` here"),
        });
        let (ctx, coin) = eth_coin_for_test_with_providers(
            EthCoinType::Eth,
            main,
            instances,
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        let err = block_on(sign_and_send_transaction_impl(
            ctx,
            coin.clone(),
            1000000000000u64.into(),
            Action::Call(coin.my_address),
            vec![],
            21000.into(),
        ))
        .unwrap_err();
        let TransactionErr::BroadcastFailed { kind: named, .. } = &err else {
            panic!("the send did not end with the error of a failed broadcast");
        };
        assert_eq!(*named, kind);
        assert_eq!(err.failed_broadcast_kind(), Some(kind));
        assert!(err.get_tx().is_some(), "the signed transaction is not kept");
        assert!(s1.hosts_for("eth_sendRawTransaction").is_empty());
        assert_eq!(s2.hosts_for("eth_sendRawTransaction").len(), 1);
        assert_eq!(s3.hosts_for("eth_sendRawTransaction").len(), 1);
    }
    // An error that is not a failed broadcast names no kind.
    assert_eq!(TransactionErr::Plain("no".to_owned()).failed_broadcast_kind(), None);
}

/// The two layers of the coin, for a coin with one node. The signed send whose node answers an internal error ends
/// with the kind "not every asked node answered", which is the kind the swap's wait is given, and keeps the signed
/// transaction. The re-broadcast of the kept transaction stays open while the node answers that it limits its
/// requests, and is held once the node accepts: the same bytes each time.
#[test]
fn a_signed_send_to_one_node_that_answers_an_internal_error_is_not_refused_and_is_broadcast_again() {
    use crate::KeptTransactionKind::Payment;
    use crate::PaymentRebroadcast::{Held, Open};

    // What the node answers to a sent transaction: 0 an internal error, 1 a limit of its requests, 2 it accepts.
    let answers = Arc::new(AtomicU64::new(0));
    let sent: Arc<Mutex<Vec<String>>> = Arc::default();
    let (node, sender) = {
        let (answers, sent) = (answers.clone(), sent.clone());
        instance(NODE_1, move |call| match call.method.as_str() {
            "eth_getTransactionCount" => nonce_reply(call, 7),
            // The look at the nonce before a second broadcast asks for the kept transaction.
            "eth_getTransactionByHash" => Reply::Body(result_body(&call.request, "null")),
            "eth_sendRawTransaction" => {
                sent.lock()
                    .unwrap()
                    .push(call.request["params"][0].as_str().unwrap().to_owned());
                match answers.load(AtomicOrd::SeqCst) {
                    0 => internal_error(call),
                    1 => limit_exceeded(call),
                    _ => accept(call),
                }
            },
            other => panic!("the stub node does not serve `{other}`"),
        })
    };
    let (main, _main_sender) = stub_provider(&["http://main.test"], 10., |call| match call.method.as_str() {
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            concat!(
                r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"#,
                r#""gasUsedRatio":[0.5],"reward":[[]]}"#
            ),
        )),
        other => panic!("the main provider must not serve `{other}` here"),
    });
    let (ctx, coin) = eth_coin_for_test_with_providers(
        EthCoinType::Eth,
        main,
        vec![node],
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    let err = block_on(sign_and_send_transaction_impl(
        ctx.clone(),
        coin.clone(),
        1000000000000u64.into(),
        Action::Call(coin.my_address),
        vec![],
        21000.into(),
    ))
    .unwrap_err();
    assert_eq!(
        err.failed_broadcast_kind(),
        Some(crate::FailedBroadcastKind::NotEveryNodeAnswered),
        "a send whose only node answered an internal error does not name the kind of an unanswered broadcast"
    );
    let Some(TransactionEnum::SignedEthTx(kept)) = err.get_tx() else {
        panic!("the signed transaction is not kept");
    };
    assert_eq!(sender.hosts_for("eth_sendRawTransaction").len(), 1);

    answers.store(1, AtomicOrd::SeqCst);
    assert_eq!(block_on(coin.rebroadcast_kept_payment(&kept, Payment)), Open);
    answers.store(2, AtomicOrd::SeqCst);
    assert_eq!(block_on(coin.rebroadcast_kept_payment(&kept, Payment)), Held);

    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 3, "the send and two re-broadcasts");
    let kept_bytes = format!("0x{}", hex::encode(rlp::encode(&kept)));
    assert!(
        sent.iter().all(|raw| *raw == kept_bytes),
        "other bytes than those of the kept transaction were broadcast"
    );
}

/// A coin whose failover provider is over nodes A and B (played by `handler`) and whose single-node instances
/// are one stub that must never be asked.
fn coin_over_failover_nodes(
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> (EthCoin, StubSender, StubSender) {
    let (web3, failover) = stub_provider(&["http://a.test", "http://b.test"], 10., handler);
    let (single, single_sender) = instance(NODE_1, |call| {
        panic!("the single-node instance was asked {}", call.method)
    });
    let (_ctx, coin) = eth_coin_for_test_with_providers(
        EthCoinType::Eth,
        web3,
        vec![single],
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    (coin, failover, single_sender)
}

#[test]
fn t35_32_a_caller_supplied_raw_transaction_goes_through_rotation_not_the_signed_broadcast() {
    let (coin, failover, single) = coin_over_failover_nodes(|call| match call.host.as_str() {
        "a.test" => rejection(call, "nonce too low"),
        _ => accept(call),
    });
    let hash = coin.send_raw_tx_bytes(&[1, 2, 3]).wait().unwrap();
    assert_eq!(hash, TX_HASH.trim_start_matches("0x"));
    assert_eq!(
        failover.hosts(),
        ["a.test", "b.test"],
        "first node's rejection moved the request on"
    );
    assert!(single.calls().is_empty(), "the R35.1.12 broadcast set was not used");

    // The hex form takes the same route.
    failover.clear();
    coin.send_raw_tx("0x010203").wait().unwrap();
    assert_eq!(failover.hosts(), ["b.test"], "the accepting node is first now");
}

#[test]
fn t35_32_when_every_node_rejects_the_caller_sees_the_last_rejection_naming_it() {
    let (coin, failover, _) = coin_over_failover_nodes(|call| {
        let message = format!("rejected by {}", call.host);
        rejection(call, &message)
    });
    let err = coin.send_raw_tx_bytes(&[1, 2, 3]).wait().unwrap_err();
    assert_eq!(failover.hosts(), ["a.test", "b.test"]);
    assert!(err.contains("rejected by b.test"), "{err}");
    assert!(err.ends_with("(node http://b.test)"), "{err}");
}

fn uint_word(value: u8) -> String { format!("0x{}{:02x}", "00".repeat(31), value) }

fn string_word(text: &str) -> String {
    let mut padded = hex::encode(text);
    padded.push_str(&"00".repeat(32 - text.len()));
    format!(
        "0x{}{}{}",
        uint_word(0x20).trim_start_matches("0x"),
        uint_word(text.len() as u8).trim_start_matches("0x"),
        padded
    )
}

fn token_node(call: &Call) -> Reply {
    if call.host == "a.test" {
        return rejection(call, "execution reverted");
    }
    let data = call.request["params"][0]["data"].as_str().unwrap();
    let answer = if data.starts_with("0x313ce567") {
        uint_word(6)
    } else {
        string_word("ABC")
    };
    Reply::Body(result_body(&call.request, &format!(r#""{answer}""#)))
}

fn order_of(provider: &KdfProvider) -> Vec<String> {
    provider
        .client()
        .transport()
        .as_any()
        .downcast_ref::<AlloyTransport>()
        .expect("a failover transport")
        .order_labels()
}

#[test]
fn t35_33_token_metadata_reads_fail_over() {
    let (web3, failover) = stub_provider(&["http://a.test", "http://b.test"], 10., token_node);
    let token = Address::from_slice(&[0xab; 20]);
    assert_eq!(block_on(get_token_decimals(&web3, token)).unwrap(), 6);
    assert_eq!(block_on(get_token_symbol(&web3, token)).unwrap(), "ABC");
    // The decimals read tried A, then B; the symbol read started at B.
    assert_eq!(failover.hosts(), ["a.test", "b.test", "b.test"]);
}

#[test]
fn t35_33_activating_a_token_reads_decimals_through_failover_and_the_token_shares_the_platform_order() {
    // D35.8 (i): a token shares its platform's live node order. Flipping `TOKEN_SHARES_PLATFORM_NODE_ORDER`
    // to `false` makes the last assertion fail by design: the token's order is then its own.
    let (web3, _failover) = stub_provider(&["http://a.test", "http://b.test"], 10., token_node);
    let platform_provider = web3.clone();
    let (_ctx, platform) = eth_coin_for_test_with_providers(
        EthCoinType::Eth,
        web3,
        vec![],
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    // `JST` has no `decimals` in the test coins file, so activation reads them on-chain.
    let token = block_on(platform.erc20_token_from_conf_or_contract(
        "JST".to_owned(),
        Address::from_slice(&[0xab; 20]),
        1,
        false,
    ))
    .unwrap();
    assert_eq!(token.decimals, 6);
    // The read failed over from A to B on the platform's order; the token sees it.
    assert_eq!(order_of(&platform_provider), ["http://b.test", "http://a.test"]);
    assert_eq!(order_of(&token.alloy_provider()), ["http://b.test", "http://a.test"]);
    // And a request through the token moves the platform's order.
    let token_provider = token.alloy_provider();
    block_on(get_token_symbol(&token_provider, Address::from_slice(&[0xab; 20]))).unwrap();
    assert_eq!(order_of(&platform_provider), ["http://b.test", "http://a.test"]);
}

/// CRD ch.35, status note of 2026-12-16 after T35.47, item (b), T35.51: a JSON-RPC error that came with HTTP 500 is no
/// refusal of the broadcast, whatever its text, and the text is returned; "already known" in this form is "already has
/// it". HTTP 429 is no answer about the transaction, whatever the body. Only `slow_down` gives a hold.
#[test]
fn t35_51_an_error_with_a_failure_status_is_no_refusal_of_a_broadcast() {
    use crate::node_health::NodeState;
    use crate::FailedBroadcastKind::{self, EveryNodeRefused, NodeAlreadyHasIt, NotEveryNodeAnswered};

    type Send = fn(&Call) -> Reply;
    fn with_status(call: &Call, status: u16, message: &str) -> Reply {
        Reply::Http(status, None, error_body(&call.request, -32000, message))
    }
    let cases: [(Send, &str, FailedBroadcastKind, NodeState); 6] = [
        (
            |call| rejection(call, "nonce too low"),
            "nonce too low",
            EveryNodeRefused,
            NodeState::Active,
        ),
        (
            |call| with_status(call, 500, "nonce too low"),
            "nonce too low",
            NotEveryNodeAnswered,
            NodeState::Active,
        ),
        (
            |call| with_status(call, 500, "header not found"),
            "header not found",
            NotEveryNodeAnswered,
            NodeState::Active,
        ),
        (
            |call| with_status(call, 400, "insufficient funds"),
            "insufficient funds",
            NotEveryNodeAnswered,
            NodeState::Active,
        ),
        (
            |call| with_status(call, 500, "already known"),
            "already known",
            NodeAlreadyHasIt,
            NodeState::Active,
        ),
        (
            |call| with_status(call, 429, "nonce too low"),
            "HTTP 429 Too Many Requests",
            NotEveryNodeAnswered,
            NodeState::OnHold,
        ),
    ];
    for (case, (send, text, kind, state)) in cases.into_iter().enumerate() {
        let (nodes, _senders) = broadcast_nodes("T3549CAST", &[send]);
        let failed = block_on(broadcast_signed_tx(&nodes, &RAW_TX)).unwrap_err();
        assert_eq!(failed.kind, kind, "case {case}");
        assert!(
            failed.text.contains(text),
            "case {case}: the text of the node is missing"
        );
        assert_eq!(nodes[0].place.health().unwrap().state, state, "case {case}");
    }
}

/// CRD ch.35, status note of 2026-12-16 after T35.47, item (c), T35.52: a coin whose only node never settles its kind
/// signs with the transaction count of that node.
#[test]
fn t35_52_a_node_of_an_unknown_kind_gives_its_transaction_count() {
    use crate::eth::alloy_compat::node_set::NonceKind;

    let sent: Arc<Mutex<Vec<u64>>> = Arc::default();
    let record = sent.clone();
    let (node, sender) = instance(NODE_1, move |call| match call.method.as_str() {
        "web3_clientVersion" => Reply::Http(503, None, String::new()),
        "eth_getTransactionCount" => nonce_reply(call, 4 + record.lock().unwrap().len() as u64),
        "eth_sendRawTransaction" => {
            let raw = hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
            let tx = signed_eth_tx_from_bytes(&raw).unwrap();
            record.lock().unwrap().push(tx.nonce.as_u64());
            accept(call)
        },
        other => panic!("the stub node does not serve `{other}`"),
    });
    let node = node.of_kind_for_test(NonceKind::Unknown);
    let (main, _main_sender) = stub_provider(&["http://main.test"], 10., |call| match call.method.as_str() {
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"gasUsedRatio":[0.5],"reward":[[]]}"#,
        )),
        other => panic!("the main provider must not serve `{other}` here"),
    });
    let netid = mm2_net_config::SUPPORTED_NETIDS[0];
    let (ctx, coin) = eth_coin_for_test_with_providers(EthCoinType::Eth, main, vec![node.clone()], None, netid, 18);
    let to = Action::Call(coin.my_address);
    block_on(sign_and_send_transaction_impl(
        ctx,
        coin,
        1u64.into(),
        to,
        vec![],
        21000.into(),
    ))
    .unwrap();
    assert_eq!(*sent.lock().unwrap(), [4]);
    assert!(
        !sender.hosts_for("web3_clientVersion").is_empty(),
        "the node is not asked for its kind"
    );
    assert_eq!(node.place.nonce_kind(), NonceKind::Unknown);
}

/// CRD ch.35, status note of 2026-12-16 after T35.47, items (d) and (g): the nodes a direct path asks now are those
/// that are not left out, in the order of the record, and all of them when every one is left out. Asking for them
/// starts the due check of a left-out node and no other.
#[test]
fn the_nodes_a_direct_path_asks() {
    use crate::node_health::LeftOutCause;

    let urls = [NODE_1, NODE_2, NODE_3].map(str::to_owned).to_vec();
    let check = |call: &Call| match call.method.as_str() {
        "eth_chainId" | "web3_clientVersion" => Reply::Body(result_body(&call.request, r#""0x1""#)),
        other => panic!("the stub node does not serve `{other}`"),
    };
    let mut senders = Vec::new();
    let listed = crate::node_url::listed_nodes("TDIRECT", urls).into_iter();
    let providers = listed.map(|node| {
        let (transport, sender) = stub_transport_of_nodes(vec![node.clone()], DIRECT_BOUND_S, vec![], check);
        senders.push(sender);
        (node.url, provider_from_transport(transport))
    });
    let nodes = Web3Instance::list_for_test(providers.collect());
    let asked = || -> Vec<String> { nodes_to_ask(&nodes).into_iter().map(|node| node.url).collect() };
    assert_eq!(asked(), [NODE_1, NODE_2, NODE_3]);
    assert!(nodes_to_ask(&[]).is_empty());

    let now = common::now_float();
    let unreachable = || crate::node_health::NodeFailure::new(crate::node_health::FailureReason::Unreachable);
    let book = nodes[0].place.set().book();
    book.failed(0, now, now, unreachable());
    assert_eq!(asked(), [NODE_2, NODE_3, NODE_1]);
    nodes[0].place.lapse_hold_for_test();
    assert_eq!(asked(), [NODE_2, NODE_3, NODE_1]);
    assert!(
        senders[0].calls().is_empty(),
        "the answer of the node ends its hold, not a check"
    );

    book.leave_out(1, LeftOutCause::NotChecked);
    assert_eq!(asked(), [NODE_3, NODE_1], "a left-out node is asked");
    let started = std::time::Instant::now();
    while nodes[1].place.health().unwrap().left_out.is_some() {
        assert!(
            started.elapsed().as_secs() < 20,
            "the due check of the left-out node did not run"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(asked(), [NODE_2, NODE_3, NODE_1]);

    for node in 0..3 {
        book.failed(node, now, now, unreachable());
        book.leave_out(node, LeftOutCause::WrongKind);
    }
    assert_eq!(asked(), [NODE_1, NODE_2, NODE_3]);
}
