//! An EVM refund that the contract shows without a log (CRD ch.51, status note of 2026-12-19 after R118, test row
//! T81 items 2, 4, 5 and 6 on the coin's side).
//!
//! The nodes are the scripted nodes of the swap-evidence tests: none of them serves the `SenderRefunded` log unless a
//! test gives it one, and each answers the stored payment hash a test gives it. Nothing reaches a network and no test
//! waits for a time to pass.

use super::*;
use crate::eth::eth_swap_evidence::legacy_stored_payment_hash;
use crate::swap_evidence::is_not_in_sent_state;

/// The block in which the payment is refunded in most tests.
const REFUND_BLOCK: u64 = 95;

/// The payment hash the contract stores for the fixture's payment: its receiver (the coin's own address), the coin's
/// address as its sender, its secret hash, no token and its amount.
fn own_stored_hash(fx: &Fixture) -> [u8; 20] {
    let secret_hash: [u8; 20] = secret_hash().as_slice().try_into().unwrap();
    legacy_stored_payment_hash(
        fx.coin.my_address,
        fx.coin.my_address,
        &secret_hash,
        Address::zero(),
        paid_wei(),
    )
}

/// The payment hash of a payment with the same id that another address sent.
fn stored_hash_of_another_sender(fx: &Fixture) -> [u8; 20] {
    let secret_hash: [u8; 20] = secret_hash().as_slice().try_into().unwrap();
    let another = Address::from_str("0x00000000000000000000000000000000000000aa").unwrap();
    legacy_stored_payment_hash(fx.coin.my_address, another, &secret_hash, Address::zero(), paid_wei())
}

/// The coin's required confirmations.
fn require_confirmations(fx: &Fixture, confirmations: u64) {
    fx.coin
        .required_confirmations
        .store(confirmations, AtomicOrdering::Relaxed);
}

/// The node `url` shows the payment refunded from block `from` on, with the stored payment hash `stored_hash`, and
/// serves no log of the refund.
fn refunded_without_log_on(fx: &Fixture, url: &str, from: u64, stored_hash: [u8; 20]) {
    fx.set(url, |node| {
        node.states.push((from, REFUNDED));
        node.stored_hash = stored_hash;
    });
}

/// Asserts that the read is undetermined, with `reason` in its text.
fn assert_concludes_nothing(found: Result<Option<FoundSwapTxSpend>, String>, reason: &str) {
    let text = match found {
        Err(text) => text,
        Ok(found) => panic!("the read concluded: {found:?}"),
    };
    assert!(is_undetermined(&text), "{text}");
    assert!(text.contains(reason), "{text}");
}

/// T81 item 2: two hosts both show the payment refunded with the matching stored hash at the confirmed block and
/// neither returns the log; the read answers a refund without its transaction. Each node is read at its tip and at
/// the confirmed block, the coin's required confirmations below it.
#[test]
fn t81_two_hosts_without_the_log_answer_a_refund_without_its_transaction() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    require_confirmations(&fx, 3);
    for url in [A, B, C] {
        refunded_without_log_on(&fx, url, REFUND_BLOCK, own_stored_hash(&fx));
    }

    assert_eq!(fx.search(), Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)));
    for node in [A, B] {
        assert_eq!(fx.call_blocks(node), [100, 97], "{node}");
        assert!(!fx.asked(node).contains(&"eth_sendRawTransaction".to_owned()));
    }
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));
    fx.assert_failover_unused();
}

/// T81 item 2: the trusted node answers the refund without a log alone.
#[test]
fn t81_the_trusted_node_answers_a_refund_without_a_log_alone() {
    let fx = Fixture::eth(&[A, B], trusting(A, &[A, B]));
    refunded_without_log_on(&fx, A, REFUND_BLOCK, own_stored_hash(&fx));

    assert_eq!(fx.search(), Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)));
    fx.assert_failover_unused();
}

/// T81 item 6: the log's transaction is taken only from a node that agreed. The trusted node answers the refund
/// without a log alone; a node beside it that would return the refund's log is not an agreeing node, so the answer
/// stays a refund without its transaction (the swap's event carries the empty identifier).
#[test]
fn t81_a_log_beside_the_trusted_node_is_not_the_answer() {
    let fx = Fixture::eth(&[A, B], trusting(A, &[A, B]));
    refunded_without_log_on(&fx, A, REFUND_BLOCK, own_stored_hash(&fx));
    let refund = fx.refund(REFUND_BLOCK);
    fx.spent_on(B, REFUNDED, &refund);
    fx.set(B, |node| node.stored_hash = own_stored_hash(&fx));

    assert_eq!(fx.search(), Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)));
    // The trusted node's answer decides: the node beside it is not asked at all.
    assert!(
        fx.asked(B).is_empty(),
        "the node beside the trusted node was asked: {:?}",
        fx.asked(B)
    );
    fx.assert_failover_unused();
}

/// T81 item 5: a stored hash that does not match, such as that of a payment with the same id that another address
/// sent, concludes nothing.
#[test]
fn t81_a_stored_hash_of_another_sender_concludes_nothing() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    for url in [A, B] {
        refunded_without_log_on(&fx, url, REFUND_BLOCK, stored_hash_of_another_sender(&fx));
    }

    assert_concludes_nothing(fx.search(), "fewer than two nodes answered");
}

/// T81 item 5: the refund at the tip that is not yet at the confirmed block concludes nothing, and the read at the
/// confirmed block is at least one block below the tip also when the coin requires no confirmation. Once the refund
/// is as deep as the confirmations, the read concludes.
#[test]
fn t81_a_refund_at_the_tip_but_not_at_the_confirmed_block_concludes_nothing() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    require_confirmations(&fx, 3);
    for url in [A, B] {
        refunded_without_log_on(&fx, url, 98, own_stored_hash(&fx));
    }
    assert_concludes_nothing(fx.search(), "fewer than two nodes answered");
    assert_eq!(fx.call_blocks(A), [100, 97]);

    // No confirmation required: the refund in the tip block is still not at the confirmed block.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    require_confirmations(&fx, 0);
    for url in [A, B] {
        refunded_without_log_on(&fx, url, 100, own_stored_hash(&fx));
    }
    assert_concludes_nothing(fx.search(), "fewer than two nodes answered");
    assert_eq!(fx.call_blocks(A), [100, 99]);

    // The chain moves on: the refund is at the confirmed block of both nodes.
    for url in [A, B] {
        fx.set(url, |node| node.tip = 101);
    }
    assert_eq!(fx.search(), Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)));
}

/// T81 item 5: under a policy of two hosts, one host that answers the refund without a log concludes nothing.
#[test]
fn t81_one_answering_host_under_two_hosts_concludes_nothing() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    refunded_without_log_on(&fx, A, REFUND_BLOCK, own_stored_hash(&fx));
    refunded_without_log_on(&fx, B, REFUND_BLOCK, own_stored_hash(&fx));
    fx.set(B, |node| node.down = true);

    assert_concludes_nothing(fx.search(), "fewer than two nodes answered");
}

/// T81 item 6: when one node returns the log and the other answers only the state and the hash, the two agree and
/// the log's transaction is the answer, whichever node of the pair returns it.
#[test]
fn t81_a_log_on_one_node_names_the_transaction() {
    for (with_log, without_log) in [(A, B), (B, A)] {
        let fx = Fixture::eth(&[A, B], listed(&[A, B]));
        let refund = fx.refund(REFUND_BLOCK);
        fx.spent_on(with_log, REFUNDED, &refund);
        fx.set(with_log, |node| node.stored_hash = own_stored_hash(&fx));
        refunded_without_log_on(&fx, without_log, REFUND_BLOCK, own_stored_hash(&fx));

        assert_eq!(fx.search(), Ok(refunded(&refund)), "the log is on {with_log}");
    }
}

/// The claimed path is unchanged: a claim the contract shows while no node returns its log concludes nothing, also
/// with the matching stored hash.
#[test]
fn t81_a_claim_without_its_log_still_concludes_nothing() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    for url in [A, B] {
        fx.set(url, |node| {
            node.states.push((REFUND_BLOCK, SPENT));
            node.stored_hash = own_stored_hash(&fx);
        });
    }

    assert_concludes_nothing(fx.search(), "fewer than two nodes answered");
    // No node was read at a confirmed block.
    assert_eq!(fx.call_blocks(A), [100]);
}

/// T81 item 4, the coin's side: the refund send of a payment that a node shows as refunded is refused with the words
/// the maker's refund step recognizes, and nothing is sent.
#[test]
fn t81_a_refund_send_of_a_refunded_payment_is_refused_as_not_in_the_sent_state() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    refunded_without_log_on(&fx, A, REFUND_BLOCK, own_stored_hash(&fx));
    *fx.world.failover.lock().unwrap() = Some(host_of(A));

    let sent = fx
        .coin
        .send_maker_refunds_payment(
            &rlp::encode(&fx.payment),
            fx.time_lock,
            &[],
            &secret_hash(),
            &[],
            &fx.coin.swap_contract_address(),
        )
        .wait();
    let err = match sent {
        Err(err) => err,
        Ok(tx) => panic!("a refund was sent: {:?}", tx.tx_hash()),
    };
    assert!(is_not_in_sent_state(&err.get_plain_text_format()), "{err:?}");
    assert!(!fx.asked(A).contains(&"eth_sendRawTransaction".to_owned()));
}

/// T83 with T81 (CRD ch.51 §51.6G, status note of 2026-12-19, item 3): a node that answers a refund without a log
/// answers otherwise than "not spent". Beside it, the other node's single "not spent" is not taken in a relaxing scope:
/// the read is undetermined as a disagreement and the scope counts no single answer. Outside the scope the two answers
/// disagree as well. When that node is silent instead, the "not spent" is the one answer the scope takes.
#[test]
fn t83_a_refund_without_a_log_beside_a_single_not_spent_is_undetermined() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    refunded_without_log_on(&fx, A, REFUND_BLOCK, own_stored_hash(&fx));
    let (found, singles) = relaxed(fx.own_search());
    assert_concludes_nothing(found, "disagree");
    assert_eq!(singles, 0, "a single answer was taken");
    assert_concludes_nothing(block_on(fx.own_search()), "disagree");

    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    fx.set(A, |node| node.down = true);
    let (found, singles) = relaxed(fx.own_search());
    assert_eq!(found, Ok(None));
    assert_eq!(singles, 1);
}
