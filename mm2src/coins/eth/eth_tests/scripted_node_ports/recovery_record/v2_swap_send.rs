//! CRD ch.51 R27a item 3 for the EVM sends of a version-two swap that spend or refund a swap payment, over the stub
//! nodes of the parent module and the real send path: a send that counts as sent is handled as a broadcast a node
//! took (CRD ch.35 R35.1.12): its nonce is recorded and the look after the send is started for it, once. A send that
//! is returned as an error records nothing and starts no look.

use super::*;

/// A claim or refund call of version two of the coin of `fx`, through the helper of the seven sends.
fn send_v2(fx: &Fixture) -> Result<SignedEthTx, TransactionErr> {
    block_on(
        fx.coin
            .send_v2_swap_spend(fx.coin.swap_contract_address, vec![1, 2, 3], 200_000),
    )
}

/// Every node answers that it already has the transaction: the send counts as sent, the nonce of the transaction is
/// recorded, and the look after the send is started for it, once.
#[test]
fn a_v2_send_that_the_nodes_already_have_records_the_nonce_and_starts_the_look() {
    for kind in KINDS {
        let fx = Fixture::registered_on(kind, 2, Takes::AlreadyHas, NOT_IN_THIS_TEST);

        let sent = send_v2(&fx).expect("a send that the nodes already have counts as sent");

        assert_eq!(sent.nonce, U256::from(pending_count()));
        assert_eq!(fx.recorded_nonce(), Some(sent.nonce), "the nonce was not recorded");
        assert_eq!(fx.hashes_kept(), 1, "the look was not started for the transaction");
        assert!(
            comes(|| fx.looks() == Some(1)),
            "the look is not bound to the coin instance"
        );
        assert_eq!(fx.asks(), [0, 0], "a node was asked for the transaction");
        fx.end();
    }
}

/// Every node refuses the transaction, and a node returns it when asked by its hash: the send counts as sent, the
/// nonce is recorded and the look is started. The node is made to return the transaction of a first send that was
/// refused and that it did not show; the send made again signs the same transaction, at the same nonce and fee.
#[test]
fn a_refused_v2_send_that_a_node_shows_records_the_nonce_and_starts_the_look() {
    for kind in KINDS {
        let scripts = [
            (A, Takes::Refuses, Returns::NotMined),
            (B, Takes::Refuses, Returns::Nothing),
        ];
        let fx = Fixture::registered(kind, &scripts, NOT_IN_THIS_TEST);
        let (_, first, _) = failed(send_v2(&fx).map(TransactionEnum::from));
        let TransactionEnum::SignedEthTx(first) = first else {
            panic!("the kept transaction is not an EVM transaction");
        };
        assert_eq!(fx.recorded_nonce(), None, "the first send recorded a nonce");
        *fx.world.recorded.lock().unwrap() = Some((first.clone(), State::Gone));

        let sent = send_v2(&fx).expect("a refused send that a node shows counts as sent");

        assert_eq!(sent, first, "the send made again signed another transaction");
        assert_eq!(fx.asks(), [2, 2], "the nodes were not asked once per send");
        assert_eq!(fx.recorded_nonce(), Some(sent.nonce), "the nonce was not recorded");
        assert_eq!(fx.hashes_kept(), 1, "the look was not started for the transaction");
        fx.end();
    }
}

/// Every node refuses the transaction and none returns it: the send is the error of the broadcast, no nonce is
/// recorded and no look is started.
#[test]
fn a_v2_send_returned_as_an_error_records_nothing() {
    for kind in KINDS {
        let fx = Fixture::registered_on(kind, 2, Takes::Refuses, NOT_IN_THIS_TEST);

        let (_, kept, kind_of_answers) = failed(send_v2(&fx).map(TransactionEnum::from));

        assert!(matches!(kept, TransactionEnum::SignedEthTx(_)));
        assert_eq!(kind_of_answers, FailedBroadcastKind::EveryNodeRefused);
        assert_eq!(fx.asks(), [1, 1], "the nodes were not asked once for the transaction");
        assert_eq!(fx.recorded_nonce(), None, "a nonce was recorded");
        assert_eq!(fx.hashes_kept(), 0, "a look was started");
        assert_eq!(fx.looks(), Some(0), "a look is bound to the coin instance");
        fx.end();
    }
}
