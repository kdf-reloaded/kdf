//! The nonce guard of a second broadcast (`eth_second_broadcast.rs`): its decision without a node, and the broadcast
//! of a kept transaction over the stub nodes of the parent module.
//!
//! Where a test needs the nodes that a transaction is sent to, every node refuses it: a broadcast that a node accepts
//! ends at that answer, so not every node is seen to receive it. A nonce read that no node answers is made with a
//! short limit, at which the other end of the read is the same: no answer. No other test shortens a limit against an
//! event that must come first.

use super::*;
use crate::eth::eth_second_broadcast::*;
use crate::eth::eth_swap_evidence::KeptSend;
use crate::swap_evidence::{is_failed_send_nonce_unused, is_undetermined};
use crate::KeptTransactionKind::{self, ClaimOrRefund, Fee, Payment};
use crate::PaymentRebroadcast;

/// The nonce of the kept transaction.
const N: u64 = 5;

const KINDS: [KeptTransactionKind; 3] = [Fee, Payment, ClaimOrRefund];

const URLS: [&str; 3] = ["http://n1.test", "http://n2.test", "http://n3.test"];

const UNDECIDED: &str = "the nodes do not agree whether nonce";

// ---- the decision ----

use NonceOfKept::{Free, Taken, Undecided};

/// The answers of a read in which `not_above` voices are at or below [`N`] and `above` voices are above it: one list
/// per mix of "exactly the nonce" and "below it".
fn mixes(not_above: usize, above: usize) -> Vec<Vec<RoundAnswer>> {
    let hosts = ["a.test", "b.test", "c.test"];
    (0..1u32 << not_above)
        .map(|below| {
            (0..not_above + above)
                .map(|place| {
                    let nonce = match place {
                        place if place >= not_above => N + 4,
                        place if below & (1 << place) != 0 => N - 1,
                        _ => N,
                    };
                    RoundAnswer {
                        host: Some(hosts[place].to_owned()),
                        nonce: tx_count(nonce),
                    }
                })
                .collect()
        })
        .collect()
}

#[test]
fn the_decision_of_a_second_broadcast_for_every_mix_of_answers() {
    use Counting::{Hosts, TrustedEntries};

    // The voices in total, the voices at or below the nonce and above it (the others are silent), and the decisions:
    // without a record for a fee and a payment, and for a claim and a refund; then the same two with the record of
    // another transaction that no node returns, or of a later nonce.
    type Row = (usize, usize, usize, [NonceOfKept; 4]);
    let one_voice: [Row; 3] = [
        (1, 1, 0, [Free, Free, Free, Free]),
        (1, 0, 1, [Taken, Taken, Undecided, Taken]),
        (1, 0, 0, [Undecided, Undecided, Undecided, Taken]),
    ];
    let two_voices: [Row; 5] = [
        (2, 2, 0, [Free, Free, Free, Free]),
        (2, 1, 1, [Undecided, Undecided, Undecided, Taken]),
        (2, 1, 0, [Undecided, Free, Undecided, Taken]),
        (2, 0, 2, [Taken, Taken, Undecided, Taken]),
        (2, 0, 0, [Undecided, Undecided, Undecided, Taken]),
    ];
    let three_hosts: [Row; 10] = [
        (3, 3, 0, [Free, Free, Free, Free]),
        (3, 2, 1, [Undecided, Undecided, Free, Free]),
        (3, 2, 0, [Free, Free, Free, Free]),
        (3, 1, 2, [Taken, Taken, Undecided, Taken]),
        (3, 1, 1, [Undecided, Undecided, Undecided, Taken]),
        (3, 1, 0, [Undecided, Free, Undecided, Taken]),
        (3, 0, 3, [Taken, Taken, Undecided, Taken]),
        (3, 0, 2, [Taken, Taken, Undecided, Taken]),
        (3, 0, 1, [Undecided, Undecided, Undecided, Taken]),
        (3, 0, 0, [Undecided, Undecided, Undecided, Taken]),
    ];
    let mut rows: Vec<(Counting, Row)> = Vec::new();
    for counting in [Hosts, TrustedEntries] {
        rows.extend(one_voice.iter().chain(&two_voices).map(|row| (counting, *row)));
    }
    rows.extend(three_hosts.iter().map(|row| (Hosts, *row)));
    // One of two hosts above the nonce beside a silent one decides nothing; one of two trusted entries does.
    rows.push((Hosts, (2, 0, 1, [Undecided, Undecided, Undecided, Taken])));
    rows.push((TrustedEntries, (2, 0, 1, [Taken, Taken, Undecided, Taken])));

    for (counting, (in_total, not_above, above, expected)) in rows {
        let case = (counting == TrustedEntries, in_total, not_above, above);
        for answers in mixes(not_above, above) {
            let decide =
                |kind, record| decide_second_broadcast(&answers, counting, in_total, tx_count(N), kind, record);
            for kind in KINDS {
                let place = usize::from(kind == ClaimOrRefund);
                assert_eq!((case, kind, decide(kind, None)), (case, kind, expected[place]));
                let other = decide(kind, Some(RecordOfAnother::Other));
                assert_eq!((case, kind, other), (case, kind, expected[2 + place]));
                let returned = decide(kind, Some(RecordOfAnother::SameNonceReturned));
                assert_eq!((case, kind, returned), (case, kind, Taken));
            }
        }
    }
}

/// Two nodes of one host are one voice, and a node without a host is an answer but no voice.
#[test]
fn a_voice_of_the_decision_is_a_host() {
    let decide = |answers: &[(&str, u64)], in_total, kind| {
        decide_second_broadcast(&round(answers), Counting::Hosts, in_total, tx_count(N), kind, None)
    };
    for kind in KINDS {
        assert_eq!(decide(&[("a.test", 9), ("a.test", 9)], 2, kind), Undecided);
        assert_eq!(decide(&[("a.test", 9), ("a.test", 9)], 1, kind), Taken);
        assert_eq!(decide(&[("", 9), ("", 9)], 2, kind), Undecided);
    }
    assert_eq!(decide(&[("a.test", N), ("a.test", N)], 2, Payment), Undecided);
    assert_eq!(decide(&[("a.test", N), ("", N)], 2, Fee), Undecided);
    assert_eq!(decide(&[("a.test", N), ("", N)], 2, ClaimOrRefund), Free);
}

/// The voices of a read are counted over the configured nodes: those that do not answer count too.
#[test]
fn the_voices_in_total_are_those_of_the_configured_nodes() {
    let voices = |urls: &[&'static str], policy| {
        let nodes = Nodes::new(urls.iter().map(|url| silent(url)).collect());
        voices_in_total(&NonceReaders::of(&policy, &nodes.instances))
    };
    let not_adopted = crate::SwapEvidencePolicy::NotAdopted;
    assert_eq!(voices(&URLS, not_adopted.clone()), 3);
    assert_eq!(voices(&["http://n1.test:1", "http://n1.test:2"], not_adopted), 1);
    assert_eq!(voices(&URLS, trusting("http://n1.test")), 1);
    assert_eq!(
        voices(&["http://n1.test:443", "https://n1.test"], trusting("n1.test:443")),
        2
    );
}

// ---- the guard, with nodes ----

/// A coin over stub nodes, and a transaction of the nonce [`N`] that its own address signed.
struct Guarded {
    nodes: Nodes,
    ctx: MmArc,
    coin: EthCoin,
    coins_ctx: Arc<CoinsContext>,
    kept: SignedEthTx,
}

impl Guarded {
    /// Every node refuses a transaction, so each node that is sent one is seen to receive it.
    fn over(specs: Vec<Spec>) -> Guarded { Guarded::with(specs, crate::SwapEvidencePolicy::NotAdopted) }

    fn with(specs: Vec<Spec>, policy: crate::SwapEvidencePolicy) -> Guarded {
        let nodes = Nodes::new(specs);
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let coin = with_policy(coin, policy);
        let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
        let kept = signed_tx_of(&own_key(&coin), tx_count(N));
        Guarded {
            nodes,
            ctx,
            coin,
            coins_ctx,
            kept,
        }
    }

    /// The coin with the limits `limits` of a second broadcast.
    fn limited(mut self, limits: SecondBroadcastLimits) -> Guarded {
        Arc::get_mut(&mut self.coin.0)
            .expect("the coin is not shared yet")
            .kept_send_looks
            .second_broadcasts
            .limits = limits;
        self
    }

    /// The limits for a coin of whose nodes none answers the nonce read.
    fn with_a_read_no_node_answers(self) -> Guarded {
        self.limited(SecondBroadcastLimits {
            read_s: SHORT_LIMIT_S,
            ..SecondBroadcastLimits::default()
        })
    }

    /// The nodes know the kept transaction.
    fn knowing_the_kept_one(self) -> Guarded {
        let known = &self.nodes.known;
        known.lock().unwrap().insert(self.kept.tx_hash(), self.kept.clone());
        self
    }

    fn broadcast_again(&self, kind: KeptTransactionKind) -> PaymentRebroadcast {
        block_on(self.coin.rebroadcast_kept_payment(&self.kept, kind))
    }

    /// The hosts that were sent the kept transaction since the last call.
    fn sent_to(&self) -> Vec<String> {
        let sent = self.nodes.take_sent();
        assert!(
            sent.iter().all(|(_, nonce)| *nonce == N),
            "a node was sent another transaction"
        );
        sent.into_iter().map(|(host, _)| host).collect()
    }
}

/// The nodes of [`URLS`] with these answers; `None` is a node that does not answer.
fn answering(answers: &[Option<u64>]) -> Vec<Spec> {
    URLS.iter()
        .zip(answers)
        .map(|(url, answer)| match answer {
            Some(nonce) => node(url, &[*nonce]),
            None => silent(url),
        })
        .collect()
}

fn hosts(places: &[usize]) -> Vec<String> { places.iter().map(|place| format!("n{place}.test")).collect() }

/// The nonce is free: every node of the coin gets the bytes, whatever the transaction is.
#[test]
fn a_free_nonce_gives_the_transaction_to_every_node() {
    for answers in [[Some(N); 3], [Some(N), Some(N - 1), Some(N)]] {
        for kind in KINDS {
            let fx = Guarded::over(answering(&answers));
            assert_eq!(fx.broadcast_again(kind), PaymentRebroadcast::Refused);
            assert_eq!((kind, fx.sent_to()), (kind, hosts(&[1, 2, 3])));
            assert_eq!(
                recorded(&fx.coins_ctx, &fx.coin),
                None,
                "a refused broadcast was recorded"
            );
        }
    }
}

/// Two hosts report a later nonce: another transaction has the nonce, and nothing is sent.
#[test]
fn a_nonce_that_two_hosts_report_as_used_stops_the_broadcast() {
    for answers in [
        &[Some(N + 1), Some(N + 1)][..],
        &[Some(N + 1), Some(N), Some(N + 3)][..],
    ] {
        for kind in KINDS {
            let fx = Guarded::over(answering(answers));
            assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NonceTaken));
            assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
        }
    }
}

/// One of three hosts reports too high a nonce: a fee and a payment are not sent, and a claim or a refund goes to the
/// two other hosts only.
#[test]
fn one_host_with_too_high_a_nonce_gets_no_claim_and_stops_a_payment() {
    for kind in [Fee, Payment] {
        let fx = Guarded::over(answering(&[Some(N + 4), Some(N), Some(N)]));
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NotMade));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
    }
    let fx = Guarded::over(answering(&[Some(N + 4), Some(N), Some(N)]));
    assert_eq!(fx.broadcast_again(ClaimOrRefund), PaymentRebroadcast::Refused);
    assert_eq!(fx.sent_to(), hosts(&[2, 3]));
}

#[test]
fn the_only_host_with_too_high_a_nonce_stops_the_broadcast() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N + 4)]));
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NonceTaken));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
    }
}

/// No node answers the nonce read: a fee and a payment are not sent; a claim or a refund goes to every node.
#[test]
fn a_failed_nonce_read_stops_a_payment_and_not_a_claim() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[None, None])).with_a_read_no_node_answers();
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[1, 2])),
        };
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, fx.sent_to()), (kind, sent));
    }
}

/// The trusted node is silent: a claim or a refund, as the manual recovery broadcasts it, goes to every node, and a
/// fee and a payment are not sent. In the run of a swap the read that precedes a second broadcast does not decide, so
/// the run asks for none.
#[test]
fn a_silent_trusted_node_is_a_failed_nonce_read() {
    let silent_trusted = || {
        Guarded::with(answering(&[None, Some(N), Some(N)]), trusting("http://n1.test")).with_a_read_no_node_answers()
    };
    for kind in KINDS {
        let fx = silent_trusted();
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[1, 2, 3])),
        };
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, fx.sent_to()), (kind, sent));
    }

    let fx = silent_trusted();
    fx.nodes.show(&[Shows::Fails, Shows::Nothing, Shows::Nothing]);
    let Err(undecided) = block_on(fx.coin.kept_transaction_read(KeptSend::of(&fx.kept))) else {
        panic!("a read without an answer of the trusted node decides");
    };
    assert!(
        is_undetermined(&undecided) && !is_failed_send_nonce_unused(&undecided),
        "a read without an answer of the trusted node says that the nonce is unused"
    );
}

/// The trusted node reports a later nonce: the nonce is taken, also when the other nodes report the nonce itself.
#[test]
fn a_trusted_node_above_the_nonce_stops_the_broadcast() {
    for kind in KINDS {
        let specs = answering(&[Some(N + 1), Some(N), Some(N)]);
        let fx = Guarded::with(specs, trusting("http://n1.test"));
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NonceTaken));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
    }
}

/// Without a record, a node that returns the kept transaction decides although the nonce is used: it was used by that
/// transaction. It is broadcast to every node.
#[test]
fn a_kept_transaction_that_a_node_returns_is_broadcast_although_its_nonce_is_used() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N + 1); 3])).knowing_the_kept_one();
        fx.nodes.show(&[Shows::Nothing, Shows::Pending, Shows::Nothing]);
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::Refused));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[1, 2, 3])));
    }
}

/// The record holds another transaction of exactly the nonce, and a node returns it: nothing is sent, whatever the
/// nodes report as the next nonce.
#[test]
fn a_recorded_transaction_of_the_nonce_that_a_node_returns_stops_the_broadcast() {
    for kind in KINDS {
        for answers in [[Some(N); 3], [Some(N + 1), Some(N), Some(N)]] {
            let fx = Guarded::over(answering(&answers));
            let other = record_other(&fx, N);
            fx.nodes.show(&[Shows::Nothing, Shows::Nothing, Shows::Pending]);
            assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NonceTaken));
            assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
            assert_eq!(recorded_tx(&fx.coins_ctx, &fx.coin), Some((tx_count(N), other)));
        }
    }
}

/// Records another transaction of the nonce `nonce` than the kept one, which the nodes know. Its hash.
fn record_other(fx: &Guarded, nonce: u64) -> H256 {
    let mut tx = UnSignedEthTx {
        nonce: tx_count(nonce),
        value: 2.into(),
        action: Action::Call(Address::from_slice(&[0xee; 20])),
        data: vec![],
        gas: 21000.into(),
        gas_price: 1000000000u64.into(),
    };
    tx.value += U256::from(1);
    let tx = tx.sign(own_key(&fx.coin).secret(), None);
    let hash = tx.tx_hash();
    assert!(hash != fx.kept.tx_hash(), "the other transaction is the kept one");
    fx.nodes.known.lock().unwrap().insert(hash, tx);
    let (chain, addr) = (fx.coin.nonce_chain(), fx.coin.my_address);
    let records = &fx.coins_ctx.evm_accepted_nonces;
    records.record(&chain, addr, tx_count(nonce), hash);
    hash
}

/// The record holds another transaction of exactly the nonce that no node returns, or of a later nonce: the
/// transaction is sent only when two hosts are at or below the nonce. Otherwise the nonce of a claim or a refund
/// counts as taken, and a fee and a payment are not sent.
#[test]
fn a_recorded_transaction_that_is_not_returned_needs_two_hosts_for_a_broadcast() {
    for recorded_nonce in [N, N + 2] {
        // A node that returns a transaction of a later nonce says nothing about this nonce.
        let shows = if recorded_nonce == N {
            Shows::Nothing
        } else {
            Shows::Pending
        };
        for kind in KINDS {
            let case = (recorded_nonce, kind);
            for answers in [&[Some(N), Some(N)][..], &[Some(N + 4), Some(N), Some(N - 1)][..]] {
                let fx = Guarded::over(answering(answers));
                record_other(&fx, recorded_nonce);
                fx.nodes.show(&vec![shows; answers.len()]);
                let all: Vec<usize> = (1..=answers.len()).collect();
                assert_eq!((case, fx.broadcast_again(kind)), (case, PaymentRebroadcast::Refused));
                assert_eq!((case, fx.sent_to()), (case, hosts(&all)));
            }
            for answers in [[Some(N + 1), None], [Some(N), None]] {
                let fx = Guarded::over(answering(&answers));
                record_other(&fx, recorded_nonce);
                fx.nodes.show(&[shows; 2]);
                let answer = match kind {
                    Fee | Payment => PaymentRebroadcast::NotMade,
                    ClaimOrRefund => PaymentRebroadcast::NonceTaken,
                };
                assert_eq!((case, fx.broadcast_again(kind)), (case, answer));
                assert_eq!((case, fx.sent_to()), (case, hosts(&[])));
            }
        }
    }
}

/// The nodes return the kept transaction and the recorded other one of the same nonce: nothing is sent.
#[test]
fn two_transactions_of_one_nonce_on_the_nodes_stop_the_broadcast() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N); 3])).knowing_the_kept_one();
        record_other(&fx, N);
        fx.nodes.show(&[Shows::Pending, Shows::Pending, Shows::Nothing]);
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NonceTaken));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
    }
}

/// The record holds an earlier nonce, or the kept transaction itself: the guard decides as without a record.
#[test]
fn a_record_of_an_earlier_nonce_or_of_the_kept_transaction_changes_nothing() {
    for recorded_nonce in [N - 1, N] {
        for kind in KINDS {
            let case = (recorded_nonce, kind);
            let with_record = |answers: &[Option<u64>]| {
                let fx = Guarded::over(answering(answers));
                if recorded_nonce == N {
                    let (chain, addr) = (fx.coin.nonce_chain(), fx.coin.my_address);
                    let records = &fx.coins_ctx.evm_accepted_nonces;
                    records.record(&chain, addr, tx_count(N), fx.kept.tx_hash());
                } else {
                    record_other(&fx, recorded_nonce);
                }
                fx
            };
            // One host beside a silent one: enough for a claim or a refund, as without a record.
            let fx = with_record(&[Some(N), None]);
            let (answer, sent) = match kind {
                Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
                ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[1, 2])),
            };
            assert_eq!((case, fx.broadcast_again(kind)), (case, answer));
            assert_eq!((case, fx.sent_to()), (case, sent));

            let fx = with_record(&[Some(N + 1), Some(N + 1)]);
            assert_eq!((case, fx.broadcast_again(kind)), (case, PaymentRebroadcast::NonceTaken));
            assert_eq!((case, fx.sent_to()), (case, hosts(&[])));
        }
    }
}

/// The lock of the coin's own address, held as a send holds it.
async fn held_lock(fx: &Guarded) -> NonceLockGuard {
    let (chain, addr) = (fx.coin.nonce_chain(), fx.coin.my_address);
    let locks = &fx.coins_ctx.evm_nonce_locks;
    let tick = |_, _| Ok::<f64, ()>(1.);
    locks.lock(&chain, addr, tick).await.expect("the lock is free")
}

/// A send holds the lock and takes the nonce while the second broadcast waits: no node is asked before the lock is
/// free, and nothing is sent afterwards.
#[test]
fn a_send_that_takes_the_nonce_first_stops_the_second_broadcast() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N); 2]));
        let held = block_on(held_lock(&fx));
        let mut second = Box::pin(fx.coin.rebroadcast_kept_payment(&fx.kept, kind));
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        for _ in 0..POLLS {
            assert!(
                second.as_mut().poll(&mut cx).is_pending(),
                "the lock was not waited for"
            );
        }
        assert!(
            fx.nodes.asked().is_empty(),
            "the nonce was read before the lock was free"
        );
        assert_eq!(fx.sent_to(), hosts(&[]));

        // The send that holds the lock is accepted: its nonce and its hash are recorded, and a node returns it.
        record_other(&fx, N);
        fx.nodes.show(&[Shows::Pending, Shows::Nothing]);
        drop(held);
        assert_eq!((kind, block_on(second)), (kind, PaymentRebroadcast::NonceTaken));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
    }
}

/// The lock is not free within the bound, or the node stops while it is waited for: the broadcast is not made.
#[test]
fn a_lock_that_is_not_free_or_a_stopping_node_gives_no_broadcast() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N); 2])).limited(SecondBroadcastLimits {
            lock_s: SHORT_LIMIT_S,
            ..SecondBroadcastLimits::default()
        });
        let held = block_on(held_lock(&fx));
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NotMade));
        assert!(fx.nodes.asked().is_empty(), "the nonce was read without the lock");
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
        drop(held);

        // The bound is far beyond the test: only the stop of the node can end the wait.
        let fx = Guarded::over(answering(&[Some(N); 2])).limited(SecondBroadcastLimits {
            lock_s: 1_000_000.,
            ..SecondBroadcastLimits::default()
        });
        let held = block_on(held_lock(&fx));
        let mut second = Box::pin(fx.coin.rebroadcast_kept_payment(&fx.kept, kind));
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(
            second.as_mut().poll(&mut cx).is_pending(),
            "the lock was not waited for"
        );
        fx.ctx.stop().unwrap();
        assert_eq!((kind, block_on(second)), (kind, PaymentRebroadcast::NotMade));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));
        drop(held);
    }
}

/// The manual recovery of a recorded transaction that could not be broadcast, here because the lock of the address is
/// not free in time: the answer says that nothing was broadcast, with a text of its own, and no node is asked.
#[test]
fn a_recorded_transaction_that_is_not_broadcast_has_an_unknown_outcome() {
    let fx = Guarded::over(answering(&[Some(N); 2])).limited(SecondBroadcastLimits {
        lock_s: 0.,
        ..SecondBroadcastLimits::default()
    });
    let held = block_on(held_lock(&fx));
    let answer = block_on(fx.coin.rebroadcast_recorded(&rlp::encode(&fx.kept)));
    assert_eq!(
        answer,
        crate::broadcast_watch::RecordedRebroadcast::NotMade(RECORDED_TX_NOT_BROADCAST.to_owned())
    );
    assert!(fx.nodes.asked().is_empty(), "the nonce was read without the lock");
    assert_eq!(fx.sent_to(), hosts(&[]));
    drop(held);
}

/// After a second broadcast that a node took the next send takes the next nonce, although the nodes still report the
/// nonce of the kept transaction.
#[test]
fn the_send_after_a_second_broadcast_takes_the_next_nonce() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N); 2]));
        fx.nodes.accepting.store(true, AtomicOrdering::SeqCst);
        let (coins_ctx, _clock) = stepped(&fx.ctx);
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::Held));
        assert_eq!(
            recorded_tx(&coins_ctx, &fx.coin),
            Some((tx_count(N), fx.kept.tx_hash()))
        );
        fx.nodes.show(&[Shows::Pending; 2]);
        let next = send(&fx.ctx, &fx.coin).expect("the next send fails");
        assert_eq!((kind, next.nonce), (kind, tx_count(N + 1)));
    }
}

/// One of two hosts answers with the nonce itself and the other one is silent: enough for a claim or a refund, and
/// not for a fee or a payment.
#[test]
fn one_answer_of_two_hosts_is_enough_for_a_claim_only() {
    for kind in KINDS {
        let fx = Guarded::over(answering(&[Some(N), None]));
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[1, 2])),
        };
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, answer));
        assert_eq!((kind, fx.sent_to()), (kind, sent));
    }
}

/// Two trusted entries: one above the nonce beside a silent one is enough for "taken"; one above it beside one at it
/// decides nothing.
#[test]
fn two_trusted_entries_decide_together() {
    let entries = |second: Spec| vec![node("http://n1.test:443", &[N + 1]), second];
    for kind in KINDS {
        let fx = Guarded::with(entries(silent("https://n1.test")), trusting("n1.test:443"));
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, PaymentRebroadcast::NonceTaken));
        assert_eq!((kind, fx.sent_to()), (kind, hosts(&[])));

        let fx = Guarded::with(entries(node("https://n1.test", &[N])), trusting("n1.test:443"));
        let (answer, sent) = match kind {
            Fee | Payment => (PaymentRebroadcast::NotMade, hosts(&[])),
            ClaimOrRefund => (PaymentRebroadcast::Refused, hosts(&[1])),
        };
        assert_eq!((kind, fx.broadcast_again(kind)), (kind, answer));
        // Only the entry that did not report a later nonce gets the claim.
        assert_eq!((kind, fx.sent_to()), (kind, sent));
    }
}

/// A claim or a refund that is broadcast without an agreement on its nonce is named in one warn line, however often
/// it is broadcast. The line holds the hash and the nonce and no node.
#[test]
fn an_undecided_claim_writes_its_line_once() {
    if !install_log_capture() {
        return;
    }
    let lines_of = |fx: &Guarded| -> Vec<String> {
        let hash = format!("{:#x}", fx.kept.tx_hash());
        let lines = lines_with(UNDECIDED).into_iter();
        lines.filter(|line| line.contains(&hash)).collect()
    };
    let before = lines_with(UNDECIDED).len();
    let fx = Guarded::over(answering(&[Some(N + 4), Some(N), Some(N)]));
    // A payment that is not sent writes no line.
    assert_eq!(fx.broadcast_again(Payment), PaymentRebroadcast::NotMade);
    assert_eq!(lines_with(UNDECIDED).len(), before);
    for _ in 0..3 {
        assert_eq!(fx.broadcast_again(ClaimOrRefund), PaymentRebroadcast::Refused);
    }
    let lines = lines_of(&fx);
    let text = undecided_nonce_text("ETH", fx.kept.tx_hash(), tx_count(N));
    assert_eq!(lines.len(), before + 1, "the line is not written once");
    assert_eq!(lines.last(), Some(&format!("WARN {text}")));
    for part in ["n1.test", "n2.test", "n3.test", "nonce too low"] {
        assert!(!text.contains(part), "the line carries a node or a text of a node");
    }
}
