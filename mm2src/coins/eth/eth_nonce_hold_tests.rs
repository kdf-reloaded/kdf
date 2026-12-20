//! The nonce read, the broadcast and the look while a node is on hold or left out (CRD ch.35, status note of 2026-12-16
//! after T35.47, items (f), (g) and (h)): T35.53, T35.54 and T35.56.
//!
//! The nodes are stubs that share a node set. The seconds of the rules are scaled by [`s`]; the wait on a stale round
//! runs on a stepped clock, which a test moves past its bound in the middle of a round.

use super::*;
use crate::eth::alloy_compat::node_set::{NodePlace, NonceKind};
use crate::eth::eth_look_after_send::{look_after_send, LookEnd};
use crate::eth::eth_saved_fee::SAVED_FEE_STATE_NOT_READ;
use crate::eth::eth_swap_evidence::KeptSend;
use crate::node_health::{FailureReason, LeftOutCause, NodeFailure, NodeState};
use crate::swap_evidence::{is_failed_send_nonce_unused, is_undetermined};
use crate::KeptTransactionKind::{self, ClaimOrRefund, Fee, Payment};
use crate::{FailedBroadcastKind, PaymentRebroadcast, SwapEvidencePolicy};
use common::now_float;
use futures::future::{poll_fn, select, Either};
use std::future::Future as StdFuture;
use std::task::Poll;

const A: &str = "http://a.test";
const B: &str = "http://b.test";
const C: &str = "http://c.test";
const D: &str = "http://d.test";

const NONCE: &str = "eth_getTransactionCount";
const RAW_TX: &str = "eth_sendRawTransaction";
const BY_HASH: &str = "eth_getTransactionByHash";
const CHAIN_ID: &str = "eth_chainId";

/// The 10 s after which a node is silent, in the time of these tests.
const SILENCE: f64 = 1.;

/// `seconds` of the rules in the time of these tests.
fn s(seconds: f64) -> f64 { seconds * SILENCE / 10. }

/// What a node does with a request.
#[derive(Clone)]
enum Say {
    Is(Json),
    /// The result comes this many seconds of the rules after the request.
    After(f64, Json),
    Refuses(i64, &'static str),
    Silent,
    Down,
}

fn count(n: u64) -> Say { Say::Is(Json::String(format!("{n:#x}"))) }

fn count_after(seconds: f64, n: u64) -> Say { Say::After(seconds, Json::String(format!("{n:#x}"))) }

#[derive(Clone)]
struct Script {
    /// One answer per nonce request, the last one repeating.
    nonces: Vec<Say>,
    /// The answer to both questions of the check.
    check: Say,
    /// The answer to `web3_clientVersion`, where it is another one.
    version: Option<Say>,
    /// The answer to the question for a transaction.
    tx: Say,
    send: Say,
}

/// Called with the host and the number, from 1, of every nonce request before it is answered.
type OnNonce = Arc<Mutex<Option<Box<dyn Fn(&str, usize) + Send + Sync>>>>;

/// The coin `ETH` over stub nodes that have passed their check.
struct World {
    stub: StubNodes,
    coin: EthCoin,
    ctx: MmArc,
    coins_ctx: Arc<CoinsContext>,
    clock: Arc<SteppedClock>,
    scripts: Arc<Mutex<HashMap<String, Script>>>,
    on_nonce: OnNonce,
}

fn host(url: &str) -> &str { url.trim_start_matches("http://") }

impl World {
    /// Every node reports the pending nonce 5, knows no transaction and takes every one.
    fn new(urls: &[&str]) -> World { World::under(SwapEvidencePolicy::NotAdopted, urls) }

    fn under(policy: SwapEvidencePolicy, urls: &[&str]) -> World {
        let script = Script {
            nonces: vec![count(5)],
            check: count(1),
            version: None,
            tx: Say::Is(Json::Null),
            send: Say::Is(Json::String(TX_HASH.to_owned())),
        };
        let scripts: HashMap<String, Script> = urls.iter().map(|url| (host(url).to_owned(), script.clone())).collect();
        let scripts = Arc::new(Mutex::new(scripts));
        let on_nonce = OnNonce::default();
        let (of_nodes, hook) = (scripts.clone(), on_nonce.clone());
        let nonce_requests: Mutex<HashMap<String, usize>> = Mutex::default();
        let stub = stub_nodes_of_a_set("ETH", urls, SILENCE, move |call| {
            let script = of_nodes.lock().unwrap()[&call.host].clone();
            let say = match call.method.as_str() {
                CHAIN_ID => script.check,
                "web3_clientVersion" => script.version.unwrap_or(script.check),
                // The tip that a read of a kept transaction is made at.
                "eth_getBlockByNumber" => Say::Is(crate::eth::eth_swap_evidence_tests::rpc_block(100, now_ms() / 1000)),
                BY_HASH => script.tx,
                RAW_TX => script.send,
                NONCE => {
                    let number = {
                        let mut requests = nonce_requests.lock().unwrap();
                        let number = requests.entry(call.host.clone()).or_default();
                        *number += 1;
                        *number
                    };
                    if let Some(hook) = &*hook.lock().unwrap() {
                        hook(&call.host, number);
                    }
                    script.nonces[(number - 1).min(script.nonces.len() - 1)].clone()
                },
                _ => panic!("the stub node does not serve this method"),
            };
            match say {
                Say::Is(result) => Reply::Body(result_body(&call.request, &result.to_string())),
                Say::After(seconds, result) => {
                    Reply::BodyAfter(s(seconds), result_body(&call.request, &result.to_string()))
                },
                Say::Refuses(code, message) => Reply::Body(error_body(&call.request, code, message)),
                Say::Silent => Reply::Hang,
                Say::Down => Reply::Fail("connection refused".to_owned()),
            }
        });
        for place in &stub.places {
            place.pass_for_test(NonceKind::TransactionCount);
        }
        // The failover path of the coin has nodes of its own, so that it starts no check of the nodes above. It shows
        // no transaction and a nonce that is used up.
        let (main, _) = stub_provider(&["http://main.test"], 10., |call| match call.method.as_str() {
            "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
            "eth_feeHistory" => Reply::Body(result_body(
                &call.request,
                r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"gasUsedRatio":[0.5],"reward":[[]]}"#,
            )),
            BY_HASH => Reply::Body(result_body(&call.request, "null")),
            NONCE => Reply::Body(result_body(&call.request, r#""0x64""#)),
            _ => panic!("the main provider does not serve this method"),
        });
        let (ctx, coin) = eth_coin_for_test_with_providers(
            EthCoinType::Eth,
            main,
            stub.web3_instances(),
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        let mut coin = with_policy(coin, policy);
        let looks = &mut Arc::get_mut(&mut coin.0)
            .expect("the coin is not shared yet")
            .kept_send_looks;
        looks.second_broadcasts.limits.read_s = s(30.);
        let (coins_ctx, clock) = stepped(&ctx);
        World {
            stub,
            coin,
            ctx,
            coins_ctx,
            clock,
            scripts,
            on_nonce,
        }
    }

    fn set(&self, url: &str, change: impl FnOnce(&mut Script)) {
        change(self.scripts.lock().unwrap().get_mut(host(url)).unwrap());
    }

    fn nonces(&self, url: &str, nonces: &[Say]) { self.set(url, |script| script.nonces = nonces.to_vec()) }

    fn place(&self, url: &str) -> NodePlace {
        let mut nodes = self.coin.web3_instances.iter();
        nodes.find(|node| node.url == url).unwrap().place.clone()
    }

    fn state(&self, url: &str) -> NodeState { self.place(url).health().unwrap().state }

    fn fail(&self, url: &str, failure: NodeFailure) {
        let (place, now) = (self.place(url), now_float());
        place.set().book().failed(place.index(), now, now, failure);
    }

    fn hold(&self, url: &str) { self.fail(url, NodeFailure::new(FailureReason::Unreachable)) }

    /// The node is on hold, and no answer ends that.
    fn hold_for_good(&self, url: &str) { self.fail(url, NodeFailure::slow_down(None)) }

    fn lapse(&self, url: &str) { self.place(url).lapse_hold_for_test() }

    /// The node was down when the coin was enabled: it is left out and on hold.
    fn leave_out(&self, url: &str) {
        let place = self.place(url);
        place.set().book().leave_out(place.index(), LeftOutCause::NotChecked);
        self.hold(url);
    }

    /// The stale wait reaches its bound while the second round is made: the node `url` then has its second request.
    /// `also` is done at the same moment.
    fn pass_the_bound_in_the_second_round(&self, url: &'static str, also: impl Fn() + Send + Sync + 'static) {
        let clock = self.clock.clone();
        *self.on_nonce.lock().unwrap() = Some(Box::new(move |asked, number| {
            if (asked, number) == (host(url), 2) {
                clock.advance(40.);
                also();
            }
        }));
    }

    fn record(&self, nonce: u64) { record(&self.coins_ctx, &self.coin, tx_count(nonce)) }

    fn recorded(&self) -> Option<u64> { recorded(&self.coins_ctx, &self.coin).map(|nonce| nonce.as_u64()) }

    /// The nonce read of a send: the nonce and the hosts of the nodes of step 2, in the order of the list.
    fn read(&self) -> Result<(u64, Vec<String>), String> { block_on(self.reading()) }

    async fn reading(&self) -> Result<(u64, Vec<String>), String> {
        let (coin, records) = (&self.coin, &self.coins_ctx.evm_accepted_nonces);
        let readers = coin.nonce_readers();
        let step_one = |round| pending_nonce_answers(coin.my_address, &readers.nodes, round, 0.01);
        let (chain, addr) = (coin.nonce_chain(), coin.my_address);
        let read = agreed_pending_nonce(records, true, coin.ticker(), &chain, addr, &readers, step_one);
        read.await.map(|pending| {
            let hosts = pending.nodes.iter().map(|node| host(&node.url).to_owned());
            (pending.nonce.as_u64(), hosts.collect())
        })
    }

    /// The end of `read` and the seconds of the rules it took, while the node `url` answers another request as soon as
    /// it is on hold, so that `read` does not see the hold; with `fails_again` the request after that one fails, so
    /// that a new hold begins each time. Both go on in the thread of `read`, between two steps of it.
    fn while_holds_are_ended<T>(&self, url: &str, fails_again: bool, read: impl StdFuture<Output = T>) -> (T, f64) {
        let place = self.place(url);
        let ends_holds = poll_fn(|cx| {
            if self.state(url) == NodeState::OnHold {
                place.set().book().responded(place.index(), now_float());
                assert_eq!(self.state(url), NodeState::Active);
                if fails_again {
                    self.hold(url);
                }
            }
            cx.waker().wake_by_ref();
            Poll::<()>::Pending
        });
        let started = std::time::Instant::now();
        let end = match block_on(select(Box::pin(read), ends_holds)) {
            Either::Left((end, _)) => end,
            Either::Right(_) => unreachable!("it never ends"),
        };
        (end, started.elapsed().as_secs_f64() / s(1.))
    }

    /// [`Self::read`] with the seconds of the rules it took.
    fn timed_read(&self) -> (Result<(u64, Vec<String>), String>, f64) {
        let started = std::time::Instant::now();
        let read = self.read();
        (read, started.elapsed().as_secs_f64() / s(1.))
    }

    /// The hosts that got `method`, sorted; a host is there once per request.
    fn asked(&self, method: &str) -> Vec<String> {
        let mut hosts = self.stub.sender.hosts_for(method);
        hosts.sort();
        hosts
    }

    fn asked_times(&self, method: &str, url: &str) -> usize {
        self.asked(method).iter().filter(|asked| *asked == host(url)).count()
    }

    fn send(&self) -> Result<SignedEthTx, TransactionErr> { send(&self.ctx, &self.coin) }

    fn own_tx(&self, nonce: u64) -> SignedEthTx { signed_tx_of(&own_key(&self.coin), tx_count(nonce)) }

    /// The broadcast of a second broadcast alone, without the look at the nonce that comes before it.
    fn broadcast_without_a_look(&self) -> PaymentRebroadcast {
        let raw = rlp::encode(&self.own_tx(5)).to_vec();
        block_on(rebroadcast_signed_tx(&nodes_to_ask(&self.coin.web3_instances), &raw))
    }

    /// Every node refuses a transaction, so each node that is sent one is seen to get it: a broadcast ends with the
    /// first node that takes it.
    fn refusing(self) -> World {
        for script in self.scripts.lock().unwrap().values_mut() {
            script.send = Say::Refuses(-32000, "nonce too low");
        }
        self
    }

    /// The second broadcast of a transaction of the nonce 5.
    fn broadcast_again(&self, kind: KeptTransactionKind) -> PaymentRebroadcast {
        block_on(self.coin.rebroadcast_kept_payment(&self.own_tx(5), kind))
    }

    /// The place of the first request `method` to the node `url` among all requests to it.
    fn first(&self, url: &str, method: &str) -> usize {
        let calls = self.stub.sender.calls();
        let mut of_node = calls.iter().filter(|(asked, _)| asked == host(url));
        of_node.position(|(_, asked)| asked == method).unwrap()
    }
}

/// For what goes on beside a read.
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !condition() {
        assert!(started.elapsed().as_secs() < 20, "{what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn from(nonce: u64, hosts: &[&str]) -> Result<(u64, Vec<String>), String> {
    Ok((nonce, hosts.iter().map(|url| host(url).to_owned()).collect()))
}

// ---- T35.53: the nonce read ----------------------------------------------------------------------

/// Item (f): with three hosts and one on hold only two are asked. The third one is asked in the same round when one of
/// the two does not answer, whether that one is silent or fails, and has its 2 s from the moment it is asked.
#[test]
fn t35_53_a_held_node_is_asked_when_the_free_ones_are_not_enough() {
    let world = World::new(&[A, B, C]);
    world.hold(C);
    assert_eq!(world.read(), from(5, &[A, B]));
    assert_eq!(world.asked(NONCE), [host(A), host(B)]);

    let world = World::new(&[A, B, C]);
    world.hold(C);
    world.nonces(B, &[Say::Silent]);
    world.nonces(C, &[count_after(0.5, 5)]);
    let (read, took) = world.timed_read();
    assert_eq!(read, from(5, &[A, C]));
    assert!((10. ..20.).contains(&took), "the round took {took} s");
    assert_eq!(world.asked(NONCE), [host(A), host(B), host(C)]);
    assert_eq!(world.state(B), NodeState::OnHold);

    let world = World::new(&[A, B, C]);
    world.hold(C);
    world.nonces(B, &[Say::Down]);
    let (read, took) = world.timed_read();
    assert_eq!(read, from(5, &[A, C]));
    assert!(took < 10., "the round took {took} s");

    // Long after the first answer, with no other node left to wait for: the answer of B after 5 s is no nonce.
    let world = World::new(&[A, B, C]);
    world.hold(C);
    world.nonces(B, &[Say::After(5., Json::Null)]);
    world.nonces(C, &[count_after(0.5, 5)]);
    assert_eq!(world.read(), from(5, &[A, C]));
}

/// Item (f): with two hosts of which the second one is on hold and silent the round ends about 2 s after the first
/// answer. With a record of 5 the answer of 6 is taken, and the answer of 9 is one of a stale round.
#[test]
fn t35_53_a_silent_held_node_does_not_keep_a_round() {
    for (answers, pauses) in [(vec![count(6)], 0), (vec![count(9), count(6)], 1)] {
        let world = World::new(&[A, B]);
        world.record(5);
        world.hold(B);
        world.nonces(A, &answers);
        world.nonces(B, &[Say::Silent]);
        let rounds = answers.len();
        let (read, took) = world.timed_read();
        assert_eq!(read, from(6, &[A]));
        let took = took / rounds as f64;
        assert!((2. ..8.).contains(&took), "a round took {took} s");
        assert_eq!(world.clock.pauses(), pauses);
        assert_eq!(world.asked_times(NONCE, A), rounds);
        assert_eq!(world.asked_times(NONCE, B), rounds, "the held node is not asked");
    }
}

/// Item (f): a free node that falls silent is on hold after 10 s and has its 2 s from then on, so it keeps the round
/// for 12 s and not for the 30 s of an exchange.
#[test]
fn t35_53_a_free_node_that_is_silent_keeps_a_round_for_12_s() {
    let world = World::new(&[A, B]);
    world.nonces(B, &[Say::Silent]);
    let (read, took) = world.timed_read();
    assert_eq!(read, from(5, &[A]));
    assert!((12. ..25.).contains(&took), "the round took {took} s");
    assert_eq!(world.state(B), NodeState::OnHold);
}

/// Item (f): a free node that is silent for the nonce request counts as one of the other nodes after 10 s for the rest
/// of the round, also when an answer to another request ends its hold at once and when a later hold begins. So the held
/// node is asked, and the round ends after 12 s.
#[test]
fn t35_53_an_answer_to_another_request_does_not_make_a_silent_node_active_for_the_round() {
    for fails_again in [false, true] {
        let world = World::new(&[A, B, C]);
        world.hold(C);
        world.nonces(B, &[Say::Silent]);
        world.nonces(C, &[count_after(0.5, 5)]);
        let (read, took) = world.while_holds_are_ended(B, fails_again, world.reading());
        assert_eq!(
            world.asked(NONCE),
            [host(A), host(B), host(C)],
            "the held node is not asked"
        );
        assert_eq!(read, from(5, &[A, C]));
        assert!((12. ..25.).contains(&took), "the round took {took} s");
    }
}

/// Item (f): a free node that answers within its 10 s is one of the active ones until then, so no held node is asked
/// beside it.
#[test]
fn t35_53_a_slow_free_node_has_its_10_s_before_a_held_one_is_asked() {
    let world = World::new(&[A, B, C]);
    world.hold(C);
    world.nonces(B, &[count_after(6., 5)]);
    assert_eq!(world.read(), from(5, &[A, B]));
    assert_eq!(world.asked(NONCE), [host(A), host(B)]);
}

/// Item (f): the same in a poll after a transaction that was sent to the silent node, whether that node is free when
/// the poll begins or on hold.
#[test]
fn t35_53_an_answer_to_another_request_does_not_make_a_silent_node_active_for_a_poll() {
    for (is_held, fails_again) in [(false, false), (false, true), (true, false)] {
        let world = World::new(&[A, B]);
        if is_held {
            world.hold(B);
        }
        world.nonces(B, &[Say::Silent]);
        let nodes = &world.coin.web3_instances;
        let poll = pending_nonce_from_nodes(world.coin.my_address, nodes, &nodes[1..], 0.01);
        let (pending, took) = world.while_holds_are_ended(B, fails_again, poll);
        assert_eq!(pending.map(|pending| pending.nonce), Ok(tx_count(5)));
        assert_eq!(world.asked(NONCE), [host(A), host(B)]);
        assert!((12. ..25.).contains(&took), "the poll took {took} s");
    }
}

/// Items (c) and (f): the 10 s of a silent node count from its nonce request, not from what is asked before it. A node
/// that passes its check after 8 s, or that is asked for its nonce kind for 10 s in vain, is still waited for, and its
/// nonce, which comes 6 s later, is taken.
#[test]
fn t35_53_a_node_is_not_silent_while_it_is_checked() {
    // The other node answers when the check has passed: before that the round would end without the checked one.
    let world = World::new(&[A, B]);
    world.record(5);
    world.hold(B);
    world.lapse(B);
    world.set(B, |node| node.check = Say::After(8., Json::String("0x1".to_owned())));
    world.nonces(A, &[count_after(9., 5)]);
    world.nonces(B, &[count_after(6., 6)]);
    assert_eq!(world.read(), from(6, &[B]));
    assert_eq!((world.asked_times(CHAIN_ID, B), world.asked_times(NONCE, B)), (1, 1));
    assert_eq!(world.clock.pauses(), 0, "not one round");

    let world = World::new(&[A, B]);
    world.record(5);
    world.place(B).pass_for_test(NonceKind::Unknown);
    world.set(B, |node| node.check = Say::Silent);
    world.nonces(B, &[count_after(6., 6)]);
    assert_eq!(world.read(), from(6, &[B]));
    assert_eq!(world.asked("web3_clientVersion"), [host(B)]);
    assert_eq!((world.asked_times(NONCE, B), world.clock.pauses()), (1, 0));
}

/// Item (f): the answer that a held node gives within its 2 s is an answer of the round, and so is the one of the only
/// node of a coin.
#[test]
fn t35_53_the_answer_of_a_held_node_is_taken() {
    let world = World::new(&[A, B]);
    world.record(5);
    world.hold(B);
    world.nonces(B, &[count_after(0.5, 6)]);
    assert_eq!(world.read(), from(6, &[B]));
    assert_eq!((world.clock.pauses(), world.asked_times(NONCE, A)), (0, 1));

    let world = World::new(&[A]);
    world.hold(A);
    assert_eq!(world.read(), from(5, &[A]));
    assert_eq!(world.state(A), NodeState::Active, "the answer does not end the hold");
}

/// Item (f): a round without an answer waits for every node it asked, also for longer than 2 s.
#[test]
fn t35_53_a_round_without_an_answer_waits_for_every_node() {
    let world = World::new(&[A, B]);
    world.hold(A);
    world.hold(B);
    world.nonces(A, &[count_after(8., 5)]);
    world.nonces(B, &[Say::Silent]);
    assert_eq!(world.read(), from(5, &[A]));
    assert_eq!(world.asked(NONCE), [host(A), host(B)], "not one round");
}

/// Item (f): a silent host whose hold has ended does not keep a round for the 10 s of its check, and gets no nonce
/// request. Where the free nodes are enough, its check is made beside the round.
#[test]
fn t35_53_a_silent_host_whose_hold_has_ended_does_not_keep_a_round() {
    let world = World::new(&[A, B]);
    world.record(5);
    world.nonces(A, &[count(6)]);
    world.set(B, |node| node.check = Say::Silent);
    world.hold(B);
    world.lapse(B);
    let (read, took) = world.timed_read();
    assert_eq!(read, from(6, &[A]));
    assert!((2. ..8.).contains(&took), "the round took {took} s");
    assert_eq!((world.asked_times(CHAIN_ID, B), world.asked_times(NONCE, B)), (1, 0));

    let world = World::new(&[A, B, C]);
    world.hold(C);
    world.lapse(C);
    assert_eq!(world.read(), from(5, &[A, B]));
    assert_eq!(world.asked_times(NONCE, C), 0);
    wait_until("the round started no check", || world.state(C) == NodeState::Active);
}

/// Items (d) and (f): no round asks a left-out node for a nonce before it has passed its check. One whose check is not
/// due is not checked for the round either, and one whose check is due is asked when it passes.
#[test]
fn t35_53_a_left_out_node_gets_no_nonce_request_without_a_passed_check() {
    let world = World::new(&[A, B, C]);
    world.leave_out(C);
    world.nonces(B, &[Say::Down]);
    assert_eq!(world.read(), from(5, &[A]));
    assert_eq!(world.asked(NONCE), [host(A), host(B)]);
    assert_eq!(world.asked_times(CHAIN_ID, C), 0, "a check that is not due");

    world.lapse(C);
    world.set(C, |node| node.check = Say::Down);
    assert_eq!(world.read(), from(5, &[A]));
    assert_eq!((world.asked_times(CHAIN_ID, C), world.asked_times(NONCE, C)), (1, 0));

    world.lapse(C);
    world.set(C, |node| node.check = count(1));
    assert_eq!(world.read(), from(5, &[A, C]));
    assert_eq!((world.asked_times(CHAIN_ID, C), world.asked_times(NONCE, C)), (2, 1));
}

/// Item (f): the held node is asked when the answers of the free ones do not settle the nonce, and only then.
#[test]
fn t35_53_a_held_node_is_asked_when_the_answers_do_not_settle_the_nonce() {
    struct Row {
        recorded: Option<u64>,
        free: &'static [u64],
        held: u64,
        taken: u64,
        by: &'static [&'static str],
        asks_the_held: bool,
    }
    let row = |recorded, free, held, taken, by, asks_the_held| Row {
        recorded,
        free,
        held,
        taken,
        by,
        asks_the_held,
    };
    let rows = [
        row(None, &[5, 7], 5, 5, &[A, D], true),
        row(Some(5), &[7, 9], 7, 7, &[A, D], true),
        row(Some(5), &[6, 8], 8, 8, &[B, D], true),
        row(None, &[5, 5, 9], 9, 9, &[C, D], true),
        // A stale round that the held node makes fresh.
        row(Some(5), &[5, 5], 6, 6, &[D], true),
        row(Some(5), &[6, 5], 9, 6, &[A], false),
        row(Some(5), &[7, 7], 9, 7, &[A, B], false),
        row(None, &[5, 5, 4], 9, 5, &[A, B], false),
    ];
    for (number, row) in rows.iter().enumerate() {
        let free = &[A, B, C][..row.free.len()];
        let world = World::new(&[free, &[D]].concat());
        for (url, nonce) in free.iter().zip(row.free) {
            world.nonces(url, &[count(*nonce)]);
        }
        world.nonces(D, &[count(row.held)]);
        world.hold(D);
        if let Some(recorded) = row.recorded {
            world.record(recorded);
        }
        assert_eq!(world.read(), from(row.taken, row.by), "row {number}");
        assert_eq!(world.asked_times(NONCE, D) == 1, row.asks_the_held, "row {number}");
        assert_eq!(world.clock.pauses(), 0, "row {number}");
    }
}

/// Item (f): a trusted entry on hold is the only node that the read asks, and the transaction goes to it alone.
#[test]
fn t35_53_a_trusted_node_on_hold_is_still_the_only_one_asked() {
    let world = World::under(trusting(B), &[A, B, C]);
    world.hold_for_good(B);
    world.nonces(A, &[count(100)]);
    assert_eq!(world.read(), from(5, &[B]));
    assert_eq!(world.asked(NONCE), [host(B)]);
    let sent = world.send().unwrap();
    assert_eq!(sent.nonce.as_u64(), 5);
    assert_eq!(world.asked(RAW_TX), [host(B)]);
    assert_eq!(world.state(B), NodeState::OnHold);
}

/// Items (d) and (f): a trusted entry that is left out is checked and then asked, also while its hold runs. No other
/// node is asked in its place, and it gets no nonce request when it does not pass.
#[test]
fn t35_53_a_left_out_trusted_node_is_checked_and_then_asked() {
    let world = World::under(trusting(B), &[A, B]);
    world.leave_out(B);
    world.set(B, |node| node.check = Say::Down);
    let error = world.read().unwrap_err();
    assert!(
        error.contains(&no_trusted_node_answered_text("ETH", world.coin.my_address)),
        "another error"
    );
    assert_eq!(world.asked(NONCE), Vec::<String>::new());

    world.set(B, |node| node.check = count(1));
    assert_eq!(world.state(B), NodeState::OnHold);
    assert_eq!(world.read(), from(5, &[B]));
    assert_eq!(world.asked(NONCE), [host(B)]);
    assert!(world.send().is_ok());
    assert_eq!(world.asked(RAW_TX), [host(B)]);
}

/// Item (f): at the bound of a stale round the held node is asked for the recorded transaction. When it returns it, the
/// read takes the next nonce. When it does not answer, that is not "not found"; when it answers that it does not have
/// it, it is.
#[test]
fn t35_53_a_held_node_is_asked_for_the_recorded_transaction() {
    let at_the_bound = |tx: fn(&SignedEthTx) -> Say| {
        let world = World::new(&[A, B]);
        let recorded = world.own_tx(5);
        let records = &world.coins_ctx.evm_accepted_nonces;
        let (chain, addr) = (world.coin.nonce_chain(), world.coin.my_address);
        records.record(&chain, addr, recorded.nonce, recorded.tx_hash());
        world.hold_for_good(B);
        world.nonces(B, &[Say::Silent, Say::Silent, count(5)]);
        world.set(B, |node| node.tx = tx(&recorded));
        world.pass_the_bound_in_the_second_round(A, || ());
        let read = world.read();
        assert_eq!(world.asked(BY_HASH), [host(A), host(B)]);
        assert_eq!(world.state(B), NodeState::OnHold);
        (world, read)
    };
    let (world, read) = at_the_bound(|tx| Say::Is(node_tx(tx, None)));
    assert_eq!((read, world.recorded()), (from(6, &[B]), Some(5)));

    let (world, read) = at_the_bound(|_| Say::Down);
    assert!(read.unwrap_err().contains("too few nodes answered"), "another error");
    assert_eq!(world.recorded(), Some(5));

    let (world, read) = at_the_bound(|_| Say::Is(Json::Null));
    assert_eq!((read, world.recorded()), (from(5, &[A, B]), None));
}

/// Item (f): the question for the recorded transaction goes to a node whose hold has ended without a check first, and
/// not to a left-out one, whose place has no answer.
#[test]
fn t35_53_the_question_for_the_recorded_transaction_makes_no_check_first() {
    let world = World::new(&[A, B, C]);
    let recorded = world.own_tx(5);
    world.set(B, |node| {
        node.check = Say::Down;
        node.tx = Say::Is(node_tx(&recorded, None));
    });
    world.hold(B);
    world.lapse(B);
    world.leave_out(C);
    let asking = recorded_tx_answers(&world.coin.web3_instances, recorded.tx_hash());
    let answers: Vec<_> = block_on(asking).into_iter().map(|node| node.answer).collect();
    assert_eq!(answers, [
        RecordedTxAnswer::NotHeld,
        RecordedTxAnswer::Returned,
        RecordedTxAnswer::NoAnswer
    ]);
    assert_eq!(world.asked(CHAIN_ID), Vec::<String>::new());
}

/// Item (f): a node that is left out gave no answer to the question for the recorded transaction, never "not found",
/// and it is not asked: neither two of them by their hosts nor one trusted entry makes up for the node that failed the
/// question.
#[test]
fn t35_53_a_left_out_node_never_lacks_the_recorded_transaction() {
    for (policy, left_out) in [
        (SwapEvidencePolicy::NotAdopted, vec![B, C]),
        (SwapEvidencePolicy::OwnDaemon, vec![B]),
    ] {
        let world = World::under(policy, &[&[A], left_out.as_slice()].concat());
        world.record(5);
        world.set(A, |node| node.tx = Say::Refuses(-32603, "internal error"));
        for url in left_out {
            world.leave_out(url);
        }
        world.pass_the_bound_in_the_second_round(A, || ());
        assert!(
            world.read().unwrap_err().contains("too few nodes answered"),
            "another error"
        );
        assert_eq!(world.recorded(), Some(5));
        assert_eq!(world.asked(BY_HASH), [host(A)]);
        assert_eq!(world.asked(NONCE), [host(A); 3]);
    }
}

/// Item (f): the round that decides at the bound begins when the bound has been reached and waits for a node that needs
/// 15 s. Its answer is taken, the recorded nonce is not used again, and the nodes are not asked for the transaction.
/// The limit that a site which builds a transaction has for a step 1 does not cut this round.
#[test]
fn t35_53_the_deciding_round_waits_for_a_slow_node() {
    // A step 1 that is cut at 7 s.
    const LIMIT: f64 = 7.;
    for builds in [false, true] {
        let world = World::new(&[A, B]);
        world.record(5);
        world.hold(B);
        world.nonces(B, &[count_after(15., 6)]);
        world.pass_the_bound_in_the_second_round(A, || ());
        if builds {
            let (coins_ctx, addr) = (world.coins_ctx.clone(), world.coin.my_address);
            let read = world.coin.nonce_for_build(coins_ctx, addr, s(LIMIT));
            assert_eq!(read.wait(), Ok(tx_count(6)));
        } else {
            assert_eq!(world.read(), from(6, &[B]));
        }
        assert_eq!(
            world.asked_times(NONCE, A),
            3,
            "not two rounds and the one that decides"
        );
        assert_eq!(world.asked(BY_HASH), Vec::<String>::new());
        assert_eq!(world.recorded(), Some(5));
    }
}

/// Item (f): the round that decides makes no check first of a node whose hold has just ended, and does not wait for one
/// that something else has started. So a node that needs 15 s for every answer, and fails its check with that, is still
/// a voice.
#[test]
fn t35_53_the_deciding_round_makes_no_check_first() {
    for check_runs in [false, true] {
        let world = World::new(&[A, B]);
        world.record(5);
        world.hold(B);
        world.nonces(B, &[count_after(15., 6)]);
        world.set(B, |node| node.check = Say::After(15., Json::String("0x1".to_owned())));
        let node = world.coin.web3_instances[1].clone();
        world.pass_the_bound_in_the_second_round(B, move || {
            node.place.lapse_hold_for_test();
            if check_runs {
                let node = node.clone();
                common::executor::spawn(async move {
                    let _ended = node.check(now_float()).await;
                });
            }
        });
        assert_eq!(world.read(), from(6, &[B]));
        assert_eq!(world.asked_times(CHAIN_ID, B), usize::from(check_runs));
        assert_eq!(world.state(B), NodeState::Active, "the answer does not end the hold");
    }
}

/// Items (d) and (f): the round that decides does not ask a left-out node while another one is not left out. The check
/// of that node, which is due, is made beside the round.
#[test]
fn t35_53_the_deciding_round_does_not_ask_a_left_out_node() {
    let world = World::new(&[A, B, C]);
    world.record(5);
    world.nonces(B, &[count(5), count(5), count(6)]);
    world.nonces(C, &[count(5), count(5), count(9)]);
    world.set(C, |node| node.check = Say::After(8., Json::String("0x1".to_owned())));
    let place = world.place(C);
    world.pass_the_bound_in_the_second_round(C, move || {
        place.set().book().leave_out(place.index(), LeftOutCause::NotChecked);
        place.lapse_hold_for_test();
    });
    assert_eq!(world.read(), from(6, &[B]));
    assert_eq!((world.asked_times(NONCE, B), world.asked_times(NONCE, C)), (3, 2));
    wait_until("the round started no check", || world.asked(CHAIN_ID) == [host(C)]);
}

/// Item (f): the round that decides does not ask for a nonce kind that is not known, and reads such a node by its
/// transaction count.
#[test]
fn t35_53_the_deciding_round_does_not_ask_for_the_kind() {
    let world = World::new(&[A, B]);
    world.record(5);
    world.set(B, |node| node.check = Say::Silent);
    world.hold(B);
    world.nonces(B, &[Say::Silent, Say::Silent, count(6)]);
    let place = world.place(B);
    world.pass_the_bound_in_the_second_round(B, move || place.pass_for_test(NonceKind::Unknown));
    assert_eq!(world.read(), from(6, &[B]));
    assert_eq!(world.asked(CHAIN_ID), Vec::<String>::new());
    assert_eq!(world.asked("web3_clientVersion"), Vec::<String>::new());
}

/// Item (f): the round that decides is a single one. When no node answers it, the read fails and the record is kept.
#[test]
fn t35_53_a_deciding_round_without_an_answer_is_the_only_one() {
    let text = |coin: &EthCoin| format!("No node answered the nonce request for addr {:?}", coin.my_address);
    let trusted_text = |coin: &EthCoin| no_trusted_node_answered_text("ETH", coin.my_address);
    let rows: [(_, &dyn Fn(&EthCoin) -> String); 2] =
        [(SwapEvidencePolicy::NotAdopted, &text), (trusting(A), &trusted_text)];
    for (policy, text) in rows {
        let world = World::under(policy, &[A, B]);
        world.record(5);
        world.nonces(A, &[count(5), count(5), Say::Down, count(5)]);
        world.nonces(B, &[Say::Down]);
        world.pass_the_bound_in_the_second_round(A, || ());
        assert!(world.read().unwrap_err().contains(&text(&world.coin)), "another error");
        assert_eq!(world.asked_times(NONCE, A), 3);
        assert_eq!(world.recorded(), Some(5));
    }
}

/// Items (d) and (f): when every reader is left out, the round that decides makes their checks first and asks those
/// that pass.
#[test]
fn t35_53_the_deciding_round_checks_readers_that_are_all_left_out() {
    let world = World::under(trusting(A), &[A, B]);
    world.record(5);
    world.nonces(A, &[count(5), count(5), count(6)]);
    let place = world.place(A);
    world.pass_the_bound_in_the_second_round(A, move || {
        place.set().book().leave_out(place.index(), LeftOutCause::NotChecked)
    });
    assert_eq!(world.read(), from(6, &[A]));
    assert_eq!(world.asked(CHAIN_ID), [host(A)]);
}

// ---- T35.54: the broadcast and the look ----------------------------------------------------------

/// Items (f) and (g): a node that reported the nonce and is on hold gets the transaction, and the polls after the send
/// ask it, beside the active nodes. Another held node is asked by a poll only when none of these answers.
#[test]
fn t35_54_a_held_node_that_reported_the_nonce_gets_the_transaction_and_is_polled() {
    for first_ones_answer in [true, false] {
        let world = World::new(&[A, B, C]);
        world.record(5);
        world.hold_for_good(B);
        world.hold_for_good(C);
        if first_ones_answer {
            world.nonces(B, &[count(6), count(7)]);
        } else {
            world.nonces(A, &[count(5), Say::Down]);
            world.nonces(B, &[count(6), Say::Down]);
            world.nonces(C, &[count(5), count(7)]);
        }
        let sent = world.send().unwrap();
        assert_eq!(sent.nonce.as_u64(), 6);
        assert_eq!(world.asked(RAW_TX), [host(B)]);
        assert_eq!(world.state(B), NodeState::OnHold);
        assert_eq!(world.clock.pauses(), 0, "the first poll does not end the wait");
        let polled = [A, B, C].map(|url| world.asked_times(NONCE, url) - 1);
        assert_eq!(polled, [1, 1, usize::from(!first_ones_answer)]);
    }
}

/// Item (g) with item (b): a node that refuses the transaction gets no hold for it.
#[test]
fn t35_54_a_refusal_of_the_transaction_gives_no_hold() {
    let world = World::new(&[A]);
    world.set(A, |node| node.send = Say::Refuses(-32000, "nonce too low"));
    assert!(world.send().is_err());
    let health = world.place(A).health().unwrap();
    assert_eq!((health.state, health.row), (NodeState::Active, 0));
}

/// Item (g): a second broadcast goes to every node that is not left out, on hold or not, and makes no check first of
/// one whose hold has ended: its answer ends the hold. "Every node refused" speaks of the nodes that were asked.
#[test]
fn t35_54_a_second_broadcast_goes_to_held_nodes_and_not_to_left_out_ones() {
    let world = World::new(&[A, B, C, D]);
    for url in [A, B, C, D] {
        world.set(url, |node| node.send = Say::Refuses(-32000, "nonce too low"));
    }
    world.hold(B);
    world.leave_out(C);
    world.hold(D);
    world.lapse(D);
    assert_eq!(world.broadcast_without_a_look(), PaymentRebroadcast::Refused);
    assert_eq!(world.asked(RAW_TX), [host(A), host(B), host(D)]);
    assert_eq!(world.asked(CHAIN_ID), Vec::<String>::new());
    assert_eq!(world.state(D), NodeState::Active);
}

/// Items (d) and (g): when every node is left out, a second broadcast makes their checks first, also while they are on
/// hold, and the transaction goes to the node that has passed.
#[test]
fn t35_54_a_second_broadcast_to_left_out_nodes_alone_makes_their_checks_first() {
    let world = World::new(&[A, B]);
    world.leave_out(A);
    world.leave_out(B);
    world.set(B, |node| node.check = Say::Down);
    assert_eq!(world.broadcast_without_a_look(), PaymentRebroadcast::Held);
    assert_eq!(world.asked(RAW_TX), [host(A)]);
    assert!(
        world.first(A, CHAIN_ID) < world.first(A, RAW_TX),
        "the transaction was sent before the check"
    );
}

/// Item (h): a coin with two hosts of which one was down when it was enabled has the look. A node that is left out
/// for a wrong chain or a wrong kind is on no host that counts.
#[test]
fn t35_54_the_look_counts_the_hosts_of_usable_nodes() {
    let world = World::new(&[A, B]);
    world.leave_out(B);
    assert!(world.coin.has_look_after_send());
    for cause in [LeftOutCause::WrongKind, LeftOutCause::WrongChain] {
        let world = World::new(&[A, B, "http://a.test:8545", C]);
        let hosts = || usable_hosts(&world.coin.web3_instances);
        assert_eq!(hosts(), 3);
        for (url, left) in [(B, 2), (C, 1)] {
            let place = world.place(url);
            place.set().book().leave_out(place.index(), cause);
            assert_eq!(hosts(), left);
            assert_eq!(world.coin.has_look_after_send(), left > 1);
        }
    }
}

/// Items (g) and (h): the look asks every node that is not left out, on hold or not, without a check first, and its
/// lines count the hosts of the usable nodes. It ends early when nodes of two hosts return the transaction.
#[test]
fn t35_54_the_look_asks_held_nodes_without_a_check() {
    let capturing = install_log_capture();
    let world = World::new(&[A, B, C, D]);
    let tx = world.own_tx(5);
    let hash = format!("{:#x}", tx.tx_hash());
    let look = || {
        let raw = rlp::encode(&tx).to_vec();
        let (coin, ctx) = (world.coin.clone(), world.ctx.weak());
        block_on(look_after_send(coin, ctx, raw, now_float(), [0.; 3]))
    };
    world.hold(B);
    world.leave_out(C);
    let place = world.place(D);
    place.set().book().leave_out(place.index(), LeftOutCause::WrongKind);
    world.hold(D);
    assert_eq!(look(), LookEnd::NotFollowedFurther);
    assert_eq!(
        world.asked(BY_HASH),
        [[host(A); 3], [host(B); 3]].concat(),
        "another node is asked"
    );
    if capturing {
        let end = lines_with(&hash);
        assert!(
            end.iter()
                .any(|line| line.contains(": nodes of 0 of 3 hosts return it")),
            "the hosts are counted in another way"
        );
    }

    for url in [A, B] {
        world.set(url, |node| node.tx = Say::Is(node_tx(&tx, None)));
    }
    // A check of it would fail.
    world.set(B, |node| node.check = Say::Down);
    world.hold(B);
    world.lapse(B);
    assert_eq!(look(), LookEnd::EnoughHosts);
    assert_eq!(world.asked(CHAIN_ID), Vec::<String>::new());
}

/// Item (g): the question whether any node returns a transaction goes to a node whose hold has ended without a check
/// first, and not to a left-out one.
#[test]
fn t35_54_any_node_is_asked_for_a_kept_transaction_without_a_check() {
    let world = World::new(&[A, B, C]);
    let kept = world.own_tx(5);
    world.set(B, |node| {
        node.check = Say::Down;
        node.tx = Say::Is(node_tx(&kept, None));
    });
    world.hold(B);
    world.lapse(B);
    world.leave_out(C);
    let read = world.coin.kept_transaction_read(KeptSend::of(&kept));
    assert!(
        block_on(read).unwrap_err().contains("another node of the coin returns"),
        "another answer"
    );
    assert_eq!(world.asked(BY_HASH), [host(A), host(B)]);
    assert_eq!(world.asked(CHAIN_ID), Vec::<String>::new());
}

// ---- T35.56: the look at the nonce before a second broadcast -------------------------------------

const KINDS: [KeptTransactionKind; 3] = [Fee, Payment, ClaimOrRefund];

fn hosts(urls: &[&str]) -> Vec<String> { urls.iter().map(|url| host(url).to_owned()).collect() }

/// A reader on hold is asked at once and counts. With a second one above the nonce nothing is broadcast; alone above it
/// beside two that agree it stops a fee and a payment, and does not get a claim.
#[test]
fn t35_56_a_held_reader_is_asked_and_counts() {
    for kind in KINDS {
        let world = World::new(&[A, B, C]).refusing();
        world.nonces(A, &[count(6)]);
        world.nonces(C, &[count(6)]);
        world.hold(C);
        assert_eq!(
            (kind, world.broadcast_again(kind)),
            (kind, PaymentRebroadcast::NonceTaken)
        );
        assert_eq!(world.asked(NONCE), hosts(&[A, B, C]));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, hosts(&[])));

        let world = World::new(&[A, B, C]).refusing();
        world.nonces(C, &[count(6)]);
        world.hold(C);
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[A, B])),
        };
        assert_eq!((kind, world.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, sent));

        // Its answer is the second voice for a free nonce as well, and it gets the transaction.
        let world = World::new(&[A, B]).refusing();
        world.hold_for_good(B);
        assert_eq!((kind, world.broadcast_again(kind)), (kind, PaymentRebroadcast::Refused));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, hosts(&[A, B])));
    }
}

/// A reader whose hold has ended gets its check first, and no nonce request while that has not passed. It is not left
/// out, so a claim goes to it.
#[test]
fn t35_56_a_reader_whose_hold_has_ended_is_checked_first() {
    for passes in [true, false] {
        for kind in KINDS {
            let world = World::new(&[A, B]).refusing();
            world.hold(B);
            world.lapse(B);
            if !passes {
                world.set(B, |node| node.check = Say::Silent);
            }
            let (answer, sent) = match (kind, passes) {
                (Fee | Payment, false) => (PaymentRebroadcast::NotMade, hosts(&[])),
                _ => (PaymentRebroadcast::Refused, hosts(&[A, B])),
            };
            assert_eq!((passes, kind, world.broadcast_again(kind)), (passes, kind, answer));
            assert_eq!((passes, kind, world.asked(RAW_TX)), (passes, kind, sent));
            assert_eq!(world.asked(CHAIN_ID), hosts(&[B]));
            assert_eq!(world.asked_times(NONCE, B), usize::from(passes));
        }
    }
}

/// With one of two hosts silent a claim is broadcast before the 30 s of the look have passed, and the answer of the
/// other host is used: when that one is above the nonce, the claim goes to the silent host only.
#[test]
fn t35_56_a_silent_host_does_not_use_up_the_look() {
    for (nonce, sent) in [(5, hosts(&[A, B])), (6, hosts(&[B]))] {
        let world = World::new(&[A, B]).refusing();
        world.nonces(A, &[count(nonce)]);
        world.nonces(B, &[Say::Silent]);
        let started = std::time::Instant::now();
        assert_eq!(world.broadcast_again(ClaimOrRefund), PaymentRebroadcast::Refused);
        let took = started.elapsed().as_secs_f64() / s(1.);
        // The round ends as one of step 1 does, not at its 25 s.
        assert!((12. ..25.).contains(&took), "the second broadcast took {took} s");
        assert_eq!(world.asked(RAW_TX), sent);
        assert_eq!(world.asked(NONCE), hosts(&[A, B]), "not one round");
    }
    let world = World::new(&[A, B]).refusing();
    world.nonces(B, &[Say::Silent]);
    assert_eq!(world.broadcast_again(Payment), PaymentRebroadcast::NotMade);
    assert_eq!(world.asked(RAW_TX), hosts(&[]));
}

/// The round ends 25 s after its start with the answers it has. The second host is an active one until 29 s have passed:
/// it passes its check after 9 s, is asked for its kind for 10 s, and is then silent for 10 s. Without the 25 s the 30 s
/// of the look would pass first, and the answer of the first host, which is above the nonce, would be lost.
#[test]
fn t35_56_the_round_ends_before_the_look_with_the_answers_it_has() {
    let world = World::new(&[A, B]).refusing();
    world.nonces(A, &[count_after(12., 6)]);
    world.nonces(B, &[Say::Silent]);
    world.place(B).pass_for_test(NonceKind::Unknown);
    world.hold(B);
    world.lapse(B);
    world.set(B, |node| {
        node.check = Say::After(9., Json::String("0x1".to_owned()));
        node.version = Some(Say::Silent);
    });
    assert_eq!(world.broadcast_again(ClaimOrRefund), PaymentRebroadcast::Refused);
    assert_eq!(world.asked(RAW_TX), hosts(&[B]), "the answer of the first host is lost");
    assert_eq!(world.asked(NONCE), hosts(&[A, B]), "not one round");
}

/// The round is a single one: when no host answers it, the nodes are not asked again. A claim goes to every node then, a
/// fee and a payment to none.
#[test]
fn t35_56_a_round_without_an_answer_is_the_only_one() {
    for kind in KINDS {
        let world = World::new(&[A, B]).refusing();
        for url in [A, B] {
            world.nonces(url, &[Say::Down, count(6)]);
        }
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[A, B])),
        };
        assert_eq!((kind, world.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, sent));
        assert_eq!(world.asked(NONCE), hosts(&[A, B]));
    }
}

/// When only a left-out node remains for a claim, because the other one is above the nonce, its check comes first: the
/// claim goes to it when it passes, and to no node when it does not. An undecided fee or payment goes nowhere. When no
/// node at all remains, nothing is broadcast either.
#[test]
fn t35_56_a_claim_for_a_left_out_node_alone_makes_its_check_first() {
    for passes in [true, false] {
        for kind in KINDS {
            let world = World::new(&[A, B]).refusing();
            world.nonces(A, &[count(6)]);
            world.leave_out(B);
            if !passes {
                world.set(B, |node| node.check = Say::Down);
            }
            let (answer, checks, sent) = match (kind, passes) {
                (Fee | Payment, _) => (PaymentRebroadcast::NotMade, 0, hosts(&[])),
                (ClaimOrRefund, true) => (PaymentRebroadcast::Refused, 1, hosts(&[B])),
                (ClaimOrRefund, false) => (PaymentRebroadcast::Open, 1, hosts(&[])),
            };
            assert_eq!((passes, kind, world.broadcast_again(kind)), (passes, kind, answer));
            assert_eq!((passes, kind, world.asked(RAW_TX)), (passes, kind, sent));
            assert_eq!(world.asked(NONCE), hosts(&[A]));
            assert_eq!(world.asked_times(CHAIN_ID, B), checks);
            if answer == PaymentRebroadcast::Refused {
                assert!(
                    world.first(B, CHAIN_ID) < world.first(B, RAW_TX),
                    "the claim was sent before the check"
                );
            }
        }
    }

    // Every node is above the nonce, and none of them has a host, so that no voice says so.
    let nodes = Nodes::new(vec![
        node_without_host("http://n1.test", &[6]),
        node_without_host("http://n2.test", &[6]),
    ]);
    nodes.accepting.store(false, AtomicOrdering::SeqCst);
    let (_ctx, coin) = eth_over(&nodes);
    let kept = signed_tx_of(&own_key(&coin), tx_count(5));
    let answer = block_on(coin.rebroadcast_kept_payment(&kept, ClaimOrRefund));
    assert_eq!(answer, PaymentRebroadcast::NotMade);
    assert_eq!(nodes.take_sent(), vec![]);
}

/// A left-out node whose check is not due gets neither the nonce request nor the transaction, also when another node
/// returns the transaction. It is one of the voices in total: a payment beside one answering host is not broadcast.
#[test]
fn t35_56_a_left_out_node_gets_nothing_and_is_counted() {
    for kind in KINDS {
        let world = World::new(&[A, B]).refusing();
        world.leave_out(B);
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[A])),
        };
        assert_eq!((kind, world.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, sent));

        // The nonce is used by the transaction itself, which the other node returns.
        world.stub.sender.clear();
        let kept = world.own_tx(5);
        world.set(A, |node| {
            node.nonces = vec![count(6)];
            node.tx = Say::Is(node_tx(&kept, None));
        });
        assert_eq!((kind, world.broadcast_again(kind)), (kind, PaymentRebroadcast::Refused));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, hosts(&[A])));
        let to_b = world
            .stub
            .sender
            .hosts()
            .iter()
            .filter(|asked| *asked == host(B))
            .count();
        assert_eq!(to_b, 0, "the left-out node was asked");
    }

    // An undecided claim goes to the one node that is neither left out nor above the nonce.
    let world = World::new(&[A, B, C]).refusing();
    world.nonces(A, &[count(6)]);
    world.leave_out(C);
    assert_eq!(world.broadcast_again(ClaimOrRefund), PaymentRebroadcast::Refused);
    assert_eq!(world.asked(RAW_TX), hosts(&[B]));
    assert_eq!(world.asked(CHAIN_ID), hosts(&[]));
}

/// A left-out node whose check is due gets it before the nonce request and before the transaction, and neither of them
/// when it does not pass.
#[test]
fn t35_56_a_left_out_node_is_asked_after_a_passed_check() {
    for kind in KINDS {
        let world = World::new(&[A, B]).refusing();
        world.leave_out(B);
        world.lapse(B);
        world.set(B, |node| node.check = Say::Down);
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[A])),
        };
        assert_eq!((kind, world.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, sent));
        assert_eq!((world.asked_times(CHAIN_ID, B), world.asked_times(NONCE, B)), (1, 0));

        world.stub.sender.clear();
        world.lapse(B);
        world.set(B, |node| node.check = count(1));
        assert_eq!((kind, world.broadcast_again(kind)), (kind, PaymentRebroadcast::Refused));
        assert_eq!((kind, world.asked(RAW_TX)), (kind, hosts(&[A, B])));
        let first = |method| world.first(B, method);
        assert!(
            first(CHAIN_ID) < first(NONCE) && first(NONCE) < first(RAW_TX),
            "the node was asked before its check"
        );
    }
}

/// Two hosts of which one has been down since the coin was enabled: the read of a kept fee and of a kept payment does
/// not decide, and the look answers "not made" for both. Once that host has passed its check, the read decides and both
/// are broadcast.
#[test]
fn t35_56_a_kept_fee_and_payment_wait_for_the_second_host() {
    let policy = SwapEvidencePolicy::TwoNodes { hosts: hosts(&[A, B]) };
    let world = World::under(policy, &[A, B]).refusing();
    world.leave_out(B);
    let kept = world.own_tx(5);
    let saved = rlp::encode(&kept).to_vec();
    let read = || {
        let Err(read) = block_on(world.coin.kept_transaction_read(KeptSend::of(&kept))) else {
            panic!("the state of a transaction that no node returns was read");
        };
        assert!(is_undetermined(&read), "another error");
        is_failed_send_nonce_unused(&read)
    };
    let broadcast_fee = || match block_on(world.coin.broadcast_saved_fee(&saved)) {
        Ok(_) => panic!("a fee that no node took is sent"),
        Err(e) => (e.failed_broadcast_kind(), e.get_plain_text_format()),
    };

    assert!(!read(), "the read of one host decides");
    let (answered, text) = broadcast_fee();
    assert!(
        answered.is_none() && text.contains(SAVED_FEE_STATE_NOT_READ),
        "another error"
    );
    for kind in [Fee, Payment] {
        assert_eq!((kind, world.broadcast_again(kind)), (kind, PaymentRebroadcast::NotMade));
    }
    assert_eq!(world.asked(RAW_TX), hosts(&[]));

    let node = world.coin.web3_instances.iter().find(|node| node.url == B).unwrap();
    assert!(
        block_on(node.check(now_float())).is_ok(),
        "the node did not pass its check"
    );
    assert!(read(), "the read of two hosts does not decide");
    assert_eq!(broadcast_fee().0, Some(FailedBroadcastKind::EveryNodeRefused));
    assert_eq!(world.asked(RAW_TX), hosts(&[A, B]));
    assert_eq!(world.broadcast_again(Payment), PaymentRebroadcast::Refused);
    assert_eq!(world.asked(RAW_TX), hosts(&[A, A, B, B]));
}

/// T83, the rebroadcast of the follow-up of a refund sent on one host's answer: two listed hosts of which one has been
/// down since the coin was enabled, and a list too short for the two-node rule with its one host. A kept transaction
/// that the answering host does not return, with its nonce unused, reads as "nonce unused" only inside a relaxing
/// scope: one answering host is then enough to send its recorded bytes again.
#[test]
fn t83_one_answering_host_that_does_not_know_a_kept_transaction_is_enough_in_a_relaxing_scope() {
    use crate::one_host_refund::{within, OneHostScope};
    let two_listed = World::under(SwapEvidencePolicy::TwoNodes { hosts: hosts(&[A, B]) }, &[A, B]);
    two_listed.leave_out(B);
    let too_short = World::under(SwapEvidencePolicy::Insufficient { hosts: 1 }, &[A]);
    for (case, world) in [("two listed", &two_listed), ("too short", &too_short)] {
        let kept = world.own_tx(5);
        let outside = block_on(world.coin.kept_transaction_read(KeptSend::of(&kept))).unwrap_err();
        assert!(is_undetermined(&outside), "{case}");
        assert!(!is_failed_send_nonce_unused(&outside), "{case}");

        let scope = OneHostScope::relaxing();
        let relaxed = block_on(within(
            scope.clone(),
            world.coin.kept_transaction_read(KeptSend::of(&kept)),
        ))
        .unwrap_err();
        assert!(is_failed_send_nonce_unused(&relaxed), "{case}");
        assert_eq!(scope.single_answers(), 1, "{case}");
    }
}
