//! CRD ch.35 R35.1.12A items 1 to 4, a stale pending nonce: T35.39 to T35.41. Nodes are stubs and the waits run on
//! a stepped clock; nothing here touches a network or waits a second.

use super::eth_stale_nonce::*;
use super::eth_tests::eth_coin_for_test_with_providers;
use super::*;
use crate::eth::alloy_compat::transport::test_support::*;
use common::block_on;
use std::sync::atomic::{AtomicBool, AtomicUsize};

const DIRECT_BOUND_S: f64 = 30.;
const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

/// The transaction count `n` of an account, as a node reports it and a transaction carries it. The values of the
/// tests are counts of a stub account. The tests of the one rule for every nonce read use it too.
pub(super) fn tx_count(n: u64) -> U256 { U256::from(n) }

/// What every stub node received: the host and the nonce of each `eth_sendRawTransaction`.
type Sent = Arc<Mutex<Vec<(String, u64)>>>;

/// Stub nodes whose answers to the pending-nonce request follow a script, one entry per request, the last one
/// repeating; `None` is a node that answers with HTTP 429. A broadcast is accepted while `accepting` is set and
/// rejected otherwise.
struct Nodes {
    instances: Vec<Web3Instance>,
    sent: Sent,
    accepting: Arc<AtomicBool>,
    nonce_requests: Vec<Arc<AtomicUsize>>,
}

impl Nodes {
    fn new(scripts: Vec<(&str, Vec<Option<u64>>)>) -> Nodes {
        let sent: Sent = Arc::default();
        let accepting = Arc::new(AtomicBool::new(true));
        let mut instances = Vec::new();
        let mut nonce_requests = Vec::new();
        for (url, script) in scripts {
            let requests = Arc::new(AtomicUsize::new(0));
            let (sent, accepting, count) = (sent.clone(), accepting.clone(), requests.clone());
            let (web3, _sender) = stub_provider(&[url], DIRECT_BOUND_S, move |call| match call.method.as_str() {
                "eth_getTransactionCount" => {
                    let i = count.fetch_add(1, AtomicOrdering::SeqCst).min(script.len() - 1);
                    match script[i] {
                        Some(nonce) => Reply::Body(result_body(&call.request, &format!(r#""{nonce:#x}""#))),
                        None => Reply::Fail("HTTP 429 Too Many Requests".to_owned()),
                    }
                },
                "eth_sendRawTransaction" => {
                    let raw =
                        hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                    let tx = signed_eth_tx_from_bytes(&raw).unwrap();
                    sent.lock().unwrap().push((call.host.clone(), tx.nonce.as_u64()));
                    if accepting.load(AtomicOrdering::SeqCst) {
                        Reply::Body(result_body(&call.request, &format!(r#""{TX_HASH}""#)))
                    } else {
                        Reply::Body(error_body(&call.request, -32000, "nonce too low"))
                    }
                },
                // At the bound of a stale round the nodes are asked for the recorded transaction (CRD ch.35, status
                // note of 2026-12-14 after T35.41, item 5): these nodes answer that they do not have it.
                "eth_getTransactionByHash" => Reply::Body(result_body(&call.request, "null")),
                other => panic!("the stub node does not serve `{other}`"),
            });
            instances.push((String::new(), web3));
            nonce_requests.push(requests);
        }
        Nodes {
            instances: Web3Instance::list_for_test(instances),
            sent,
            accepting,
            nonce_requests,
        }
    }

    /// The broadcasts so far, and forgets them.
    fn take_sent(&self) -> Vec<(String, u64)> { std::mem::take(&mut *self.sent.lock().unwrap()) }

    /// How many pending-nonce requests the first node received.
    fn nonce_requests(&self) -> usize { self.nonce_requests[0].load(AtomicOrdering::SeqCst) }
}

/// A coin of `coin_type` over `nodes`, whose failover provider answers the gas price and the fee history.
fn coin_over(coin_type: EthCoinType, nodes: &Nodes) -> (MmArc, EthCoin) {
    let (main, _main_sender) = stub_provider(&["http://main.test"], 10., |call| match call.method.as_str() {
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"gasUsedRatio":[0.5],"reward":[[]]}"#,
        )),
        other => panic!("the main provider must not serve `{other}` here"),
    });
    eth_coin_for_test_with_providers(
        coin_type,
        main,
        nodes.instances.clone(),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    )
}

/// The record of `ctx`, with its waits put on a new stepped clock.
fn stepped(ctx: &MmArc) -> (Arc<CoinsContext>, Arc<SteppedClock>) {
    let coins_ctx = CoinsContext::from_ctx(ctx).unwrap();
    let clock = Arc::new(SteppedClock::default());
    coins_ctx.evm_accepted_nonces.use_test_clock(clock.clone());
    (coins_ctx, clock)
}

fn send(ctx: &MmArc, coin: &EthCoin) -> Result<SignedEthTx, TransactionErr> {
    block_on(sign_and_send_transaction_impl(
        ctx.clone(),
        coin.clone(),
        1000000000000u64.into(),
        Action::Call(coin.my_address),
        vec![],
        21000.into(),
    ))
}

/// The lines of R35.1.12A items 2 and 3 this thread logged.
fn stale_lines() -> Vec<String> {
    captured_log_lines_of_this_thread()
        .into_iter()
        .filter(|l| l.contains("] the nodes report pending nonce ") || l.contains("] the nodes still report "))
        .collect()
}

fn hosts(sent: &[(String, u64)]) -> Vec<&str> { sent.iter().map(|(host, _)| host.as_str()).collect() }

fn nonces(sent: &[(String, u64)]) -> Vec<u64> { sent.iter().map(|(_, nonce)| *nonce).collect() }

/// The nonce of the copies of one accepted transaction the nodes received. The broadcast ends at the first
/// acceptance, so the number of copies is not fixed.
fn the_nonce(sent: &[(String, u64)]) -> u64 {
    assert!(!sent.is_empty(), "nothing was broadcast");
    assert!(sent.iter().all(|(_, nonce)| *nonce == sent[0].1), "{sent:?}");
    sent[0].1
}

#[test]
fn t35_39_a_stale_answer_is_asked_again() {
    let capturing = install_log_capture();
    // Send 1: the nodes report 7, the transaction is accepted, and node one counts it. Send 2: node one answers with
    // HTTP 429; nodes two and three report 7 in the first round and 8 in the second.
    let nodes = Nodes::new(vec![
        ("http://n1.test", vec![Some(7), Some(8), None]),
        ("http://n2.test", vec![Some(7), Some(7), Some(7), Some(8), Some(9)]),
        ("http://n3.test", vec![Some(7), Some(7), Some(7), Some(8), Some(9)]),
    ]);
    let (ctx, coin) = coin_over(EthCoinType::Eth, &nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let before = stale_lines().len();

    send(&ctx, &coin).unwrap();
    assert_eq!(
        the_nonce(&nodes.take_sent()),
        7,
        "the first send is accepted with nonce 7"
    );
    let chain = coin.nonce_chain();
    assert_eq!(
        coins_ctx.evm_accepted_nonces.recorded(&chain, coin.my_address),
        Some(7.into())
    );
    assert_eq!(clock.pauses(), 0, "the first send has no record to wait on");

    send(&ctx, &coin).unwrap();
    let sent = nodes.take_sent();
    assert_eq!(the_nonce(&sent), 8, "signed with the answer of the second round");
    assert!(!hosts(&sent).contains(&"n1.test"), "{sent:?}");
    assert_eq!(
        nodes.nonce_requests(),
        4,
        "two rounds of step 1; the poll of step 3 does not ask the node, which is on hold and got no transaction"
    );
    assert_eq!(clock.pauses(), 1, "one pause, injected");
    assert_eq!(
        coins_ctx.evm_accepted_nonces.recorded(&chain, coin.my_address),
        Some(8.into())
    );
    if capturing {
        let lines = stale_lines().split_off(before);
        assert_eq!(lines, vec![format!(
            "WARN [ETH] the nodes report pending nonce 7 for addr {:?}, not above nonce 7 of the last accepted \
             transaction; asking again",
            coin.my_address
        )]);
    }
}

#[test]
fn t35_40_after_the_bound_the_record_is_deleted_and_the_answer_taken() {
    let capturing = install_log_capture();
    // Nodes two and three keep reporting 7 after the first send.
    let nodes = Nodes::new(vec![
        ("http://n1.test", vec![Some(7), Some(8), None]),
        ("http://n2.test", vec![Some(7)]),
        ("http://n3.test", vec![Some(7)]),
    ]);
    let (ctx, coin) = coin_over(EthCoinType::Eth, &nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let chain = coin.nonce_chain();
    let before = stale_lines().len();

    send(&ctx, &coin).unwrap();
    assert_eq!(the_nonce(&nodes.take_sent()), 7);

    // The nodes do not accept the second transaction, so no new record is made: what is left of the record after
    // the bound is what the bound left.
    nodes.accepting.store(false, AtomicOrdering::SeqCst);
    let err = send(&ctx, &coin).unwrap_err();
    assert!(err.get_plain_text_format().contains("nonce too low"), "{err:?}");
    assert_eq!(nonces(&nodes.take_sent()), vec![7, 7], "signed with the nodes' answer");
    assert_eq!(clock.pauses(), 30, "asked again once a second for 30 s");
    assert_eq!(nodes.nonce_requests(), 2 + 31);
    assert_eq!(coins_ctx.evm_accepted_nonces.recorded(&chain, coin.my_address), None);
    if capturing {
        let lines = stale_lines().split_off(before);
        assert_eq!(lines, vec![
            format!(
                "WARN [ETH] the nodes report pending nonce 7 for addr {:?}, not above nonce 7 of the last accepted \
                 transaction; asking again",
                coin.my_address
            ),
            format!(
                "WARN [ETH] the nodes still report pending nonce 7 for addr {:?} after 30 s; going on with it",
                coin.my_address
            ),
        ]);
    }

    // A third send whose nodes again report 7 does not wait.
    let requests = nodes.nonce_requests();
    send(&ctx, &coin).unwrap_err();
    assert_eq!(nonces(&nodes.take_sent()), vec![7, 7]);
    assert_eq!(clock.pauses(), 30, "no pause");
    assert_eq!(nodes.nonce_requests(), requests + 1, "one round of step 1");
    if capturing {
        assert_eq!(stale_lines().split_off(before).len(), 2, "no new line");
    }
}

#[test]
fn t35_41_without_a_record_a_send_does_not_wait() {
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![("http://n1.test", vec![Some(3), Some(4)])]);
    let (ctx, coin) = coin_over(EthCoinType::Eth, &nodes);
    let (_coins_ctx, clock) = stepped(&ctx);
    let before = stale_lines().len();
    send(&ctx, &coin).unwrap();
    assert_eq!(nonces(&nodes.take_sent()), vec![3]);
    assert_eq!(clock.pauses(), 0);
    if capturing {
        assert!(stale_lines().split_off(before).is_empty());
    }
}

#[test]
fn t35_41_a_platform_send_makes_the_send_of_its_token_wait() {
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![("http://n1.test", vec![
        Some(7),
        Some(8),
        Some(7),
        Some(8),
        Some(9),
    ])]);
    let (ctx, platform) = coin_over(EthCoinType::Eth, &nodes);
    let token_addr = Address::from_slice(&[0xab; 20]);
    let (_token_ctx, token) = coin_over(
        EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr,
        },
        &nodes,
    );
    assert_eq!(platform.nonce_chain(), token.nonce_chain());
    assert_eq!(platform.my_address, token.my_address);
    let (_coins_ctx, clock) = stepped(&ctx);
    let before = stale_lines().len();

    send(&ctx, &platform).unwrap();
    assert_eq!(nonces(&nodes.take_sent()), vec![7]);
    // The token's send runs in the platform's node: the same context.
    block_on(sign_and_send_transaction_impl(
        ctx.clone(),
        token.clone(),
        0.into(),
        Action::Call(token_addr),
        vec![],
        21000.into(),
    ))
    .unwrap();
    assert_eq!(
        nonces(&nodes.take_sent()),
        vec![8],
        "the token waited for the platform's transaction"
    );
    assert_eq!(clock.pauses(), 1);
    if capturing {
        let lines = stale_lines().split_off(before);
        assert_eq!(lines, vec![format!(
            "WARN [JST] the nodes report pending nonce 7 for addr {:?}, not above nonce 7 of the last accepted \
             transaction; asking again",
            token.my_address
        )]);
    }
}

#[test]
fn t35_41_a_record_of_another_chain_does_not_bind() {
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![("http://n1.test", vec![Some(7), Some(8)])]);
    let (ctx, coin) = coin_over(EthCoinType::Eth, &nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let other = NonceChain::Id(137);
    assert_ne!(coin.nonce_chain(), other);
    coins_ctx
        .evm_accepted_nonces
        .record(&other, coin.my_address, tx_count(9), H256::repeat_byte(9));
    let before = stale_lines().len();

    send(&ctx, &coin).unwrap();
    assert_eq!(nonces(&nodes.take_sent()), vec![7]);
    assert_eq!(clock.pauses(), 0);
    if capturing {
        assert!(stale_lines().split_off(before).is_empty());
    }
}

#[test]
fn t35_41_the_chain_is_the_chain_id_else_the_platform() {
    // A platform coin and its tokens carry the platform's chain id, or none, and name the platform alike.
    assert_eq!(NonceChain::of(Some(137), "MATIC"), NonceChain::Id(137));
    assert_eq!(NonceChain::of(None, "ETH"), NonceChain::Platform("ETH".to_owned()));
    assert_ne!(NonceChain::of(Some(1), "ETH"), NonceChain::of(Some(137), "ETH"));
    assert_ne!(NonceChain::of(None, "ETH"), NonceChain::of(None, "ETC"));
}

#[test]
fn t35_41_the_polls_of_step_three_never_wait() {
    // Step 3 reads the pending nonce through `get_addr_nonce`, which no record binds: with a record above the
    // nodes' answer it answers at once.
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![("http://n1.test", vec![Some(7)])]);
    let (ctx, coin) = coin_over(EthCoinType::Eth, &nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    coins_ctx
        .evm_accepted_nonces
        .record(&coin.nonce_chain(), coin.my_address, tx_count(9), H256::repeat_byte(9));
    let before = stale_lines().len();

    let nonce = get_addr_nonce(coin.my_address, nodes.instances.clone(), vec![])
        .wait()
        .unwrap();
    assert_eq!(nonce, U256::from(7));
    assert_eq!(nodes.nonce_requests(), 1);
    assert_eq!(clock.pauses(), 0);
    if capturing {
        assert!(stale_lines().split_off(before).is_empty());
    }
}
