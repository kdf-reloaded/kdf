//! Tests of the refund by the chain, the claim guard and the broadcast of the Tendermint coin (CRD ch.18, status note
//! of 2026-12-29 after D18.11.3: tests 1, 6 and 7).
//!
//! The coin talks to the scripted node of the swap-flow tests. No chain is used.

use super::super::htlc::QueryHtlcResponse;
use super::super::tendermint_helpers::{BroadcastFailure, SentTxEnd};
use super::*;
use crate::OwnPaymentLook;
use std::sync::atomic::AtomicUsize;

/// What the scripted node answers: the HTLC record, the chain height, the claims, the broadcast and the look for the
/// sent transaction.
struct ChainScript {
    chain: Chain,
    /// The HTLC id, its state, its expiry height and its closing height; no record when `None`.
    htlc: Option<(String, i32, u64, u64)>,
    height: u64,
    claims: Vec<(Vec<u8>, u32)>,
    /// The answer of `broadcast_tx_commit`; the node has no such method when `None`.
    broadcast: Option<Json>,
    /// The look for the sent transaction finds it with this result code from the n-th request on (the first request
    /// is the number 1); it finds nothing when `None`.
    sent_found_from: Option<(usize, u32)>,
}

impl ChainScript {
    fn new(chain: Chain, height: u64) -> Self {
        ChainScript {
            chain,
            htlc: None,
            height,
            claims: Vec::new(),
            broadcast: None,
            sent_found_from: None,
        }
    }

    fn install(self, fx: &Fixture) -> Arc<AtomicUsize> {
        let account = QueryAccountResponse {
            account: Some(Any {
                type_url: "/cosmos.auth.v1beta1.BaseAccount".to_owned(),
                value: BaseAccount {
                    account_number: 7,
                    sequence: 3,
                    ..Default::default()
                }
                .encode_to_vec(),
            }),
        }
        .encode_to_vec();
        let simulation = SimulateResponse {
            gas_info: Some(GasInfo {
                gas_wanted: 125_000,
                gas_used: 80_000,
            }),
            ..Default::default()
        }
        .encode_to_vec();
        let get_tx_requests = Arc::new(AtomicUsize::new(0));
        let counter = get_tx_requests.clone();
        let ChainScript {
            chain,
            htlc,
            height,
            claims,
            broadcast,
            sent_found_from,
        } = self;
        fx.node.answer(move |method, params| match method {
            "abci_info" => Some(json!({ "response": {
                "data": "test", "version": "0", "app_version": "1",
                "last_block_height": height.to_string(), "last_block_app_hash": ""
            } })),
            "abci_query" if params["path"] == "/cosmos.auth.v1beta1.Query/Account" => Some(abci_value(&account)),
            "abci_query" if params["path"] == "/cosmos.tx.v1beta1.Service/Simulate" => Some(abci_value(&simulation)),
            "abci_query" if params["path"] == "/cosmos.tx.v1beta1.Service/GetTx" => {
                let number = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let response = match sent_found_from {
                    Some((from, code)) if number >= from => GetTxResponse {
                        tx_response: Some(TxResponse {
                            code,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    _ => GetTxResponse::default(),
                };
                Some(abci_value(&response.encode_to_vec()))
            },
            "abci_query" if params["path"] == chain.query_path() => match &htlc {
                Some((id, state, expiration, closed)) => Some(htlc_answer_at_heights(
                    chain,
                    id,
                    *state,
                    hex::encode(secret_hash()),
                    *expiration,
                    *closed,
                )),
                None => Some(abci_value(&[])),
            },
            "tx_search" => Some(search_reply(&claims)),
            "broadcast_tx_commit" => broadcast.clone(),
            _ => None,
        });
        get_tx_requests
    }
}

/// The hash the scripted node answers to a broadcast.
fn commit_answer() -> Json {
    let tx_result = json!({ "code": 0, "data": null, "log": "", "info": "", "gas_wanted": "0", "gas_used": "0",
                            "events": [], "codespace": "" });
    json!({ "check_tx": tx_result, "deliver_tx": tx_result, "hash": "AA".repeat(32), "height": "1001" })
}

/// A node error that tells nothing of the transaction (the node's wait for the block ended).
fn commit_timeout() -> Json { json!({ "__rpc_error": { "code": -32603, "message": "timed out waiting for tx" } }) }

/// A payment of the peer to us (the maker payment of a taker, say) and the id of its HTLC.
fn payment_of_the_peer(fx: &Fixture, chain: Chain) -> (Vec<u8>, String) {
    let peer = account(chain, &pubkey(&PEER_KEY));
    let tx = payment_tx(
        fx,
        chain,
        &peer,
        &fx.coin.account_id,
        coin_of(chain, AMOUNT_SAT),
        hex::encode(secret_hash()),
        1_000,
    );
    (tx, payment_htlc_id(fx, chain, &peer))
}

fn claim_as_taker(fx: &Fixture, payment: &[u8]) -> Result<TransactionEnum, TransactionErr> {
    common::block_on(
        fx.coin
            .send_taker_spends_maker_payment(payment, 0, &pubkey(&PEER_KEY), &PREIMAGE, &[], &None)
            .compat(),
    )
}

// ---------------------------------------------------------------------------
// Item 1: the expiry and closing heights of the HTLC record, in both dialects
// ---------------------------------------------------------------------------

#[test]
fn tm_chain_refund_the_htlc_record_yields_its_expiry_and_closing_heights() {
    for chain in Chain::BOTH {
        let answer = htlc_answer_at_heights(chain, "ID", STATE_REFUNDED, hex::encode(secret_hash()), 1_234, 1_200);
        let bytes = base64::decode(answer["response"]["value"].as_str().expect("a value")).expect("base64");
        let record = QueryHtlcResponse::decode(chain.htlc_type(), &bytes).expect("an HTLC answer");
        assert_eq!(record.expiration_height(), Some(1_234));
        assert_eq!(record.closed_block(), Some(1_200));
        assert_eq!(record.htlc_state(), Some(STATE_REFUNDED));

        let none = QueryHtlcResponse::decode(chain.htlc_type(), &[]).expect("an empty answer");
        assert_eq!(none.expiration_height(), None);
        assert_eq!(none.closed_block(), None);
    }
}

// ---------------------------------------------------------------------------
// Item 2: the look at the own payment while the chain's refund is awaited
// ---------------------------------------------------------------------------

fn look(fx: &Fixture, payment: &[u8]) -> Result<OwnPaymentLook, String> {
    common::block_on(fx.coin.look_at_own_payment_for_chain_refund(payment, &secret_hash()))
}

#[test]
fn tm_chain_refund_the_coin_and_the_look_for_an_open_htlc() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        assert!(fx.coin.refunds_own_payment_by_chain());
        // The interval is the coin's `avg_blocktime` (5 s in the test conf), never under five seconds.
        assert_eq!(fx.coin.chain_refund_poll_secs(), 5.);
        let (payment, id) = own_payment(&fx, chain);

        // The chain is before the expiry height, at it, and ten blocks past it: not overdue.
        for height in [100, 5_000, 5_010] {
            let mut script = ChainScript::new(chain, height);
            script.htlc = Some((id.clone(), STATE_OPEN, 5_000, 0));
            script.install(&fx);
            assert_eq!(
                look(&fx, &payment),
                Ok(OwnPaymentLook::Open { overdue: false }),
                "{height}"
            );
        }
        // One block more: overdue.
        let mut script = ChainScript::new(chain, 5_011);
        script.htlc = Some((id.clone(), STATE_OPEN, 5_000, 0));
        script.install(&fx);
        assert_eq!(look(&fx, &payment), Ok(OwnPaymentLook::Open { overdue: true }));
    }
}

#[test]
fn tm_chain_refund_the_look_for_a_refunded_and_a_completed_htlc() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = own_payment(&fx, chain);

        let mut script = ChainScript::new(chain, 9_000);
        script.htlc = Some((id.clone(), STATE_REFUNDED, 5_000, 5_001));
        script.install(&fx);
        match look(&fx, &payment) {
            Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::Refunded(tx))) => {
                let refund = tx.chain_refund().expect("the refund by the chain");
                assert_eq!(refund.htlc_id, id);
                assert_eq!(refund.closed_block, 5_001);
            },
            other => panic!("expected the refund by the chain, got {other:?}"),
        }

        // A completed HTLC is the claim, found by the transaction search.
        let claim_any = fx
            .coin
            .gen_claim_htlc_tx(id.clone(), &PREIMAGE)
            .expect("a claim-HTLC message")
            .msg_payload;
        let claim = signed_tx_bytes(&fx.coin, chain, claim_any);
        let mut script = ChainScript::new(chain, 9_000);
        script.htlc = Some((id.clone(), STATE_COMPLETED, 5_000, 5_001));
        script.claims = vec![(claim, 0)];
        script.install(&fx);
        assert!(matches!(
            look(&fx, &payment),
            Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::Spent(_)))
        ));

        // A completed HTLC whose claim the search does not find: the state alone is the answer.
        let mut script = ChainScript::new(chain, 9_000);
        script.htlc = Some((id.clone(), STATE_COMPLETED, 5_000, 5_001));
        script.install(&fx);
        assert!(matches!(look(&fx, &payment), Ok(OwnPaymentLook::Completed)));

        // No record: an error, never an answer.
        ChainScript::new(chain, 9_000).install(&fx);
        assert!(look(&fx, &payment).is_err());
    }
}

// ---------------------------------------------------------------------------
// Item 6: no claim into the expiry block
// ---------------------------------------------------------------------------

#[test]
fn tm_chain_refund_no_claim_is_sent_when_the_next_block_is_the_expiry_block() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = payment_of_the_peer(&fx, chain);

        // The chain is at 99 and the HTLC expires at 100: the claim would be included in the expiry block.
        let mut script = ChainScript::new(chain, 99);
        script.htlc = Some((id.clone(), STATE_OPEN, 100, 0));
        script.broadcast = Some(commit_answer());
        script.install(&fx);
        match claim_as_taker(&fx, &payment) {
            Err(TransactionErr::Plain(text)) => assert!(text.contains("No claim is sent"), "{text}"),
            other => panic!("expected the refusal, got {other:?}"),
        }
        // Nothing was simulated (no fee estimated, none spent) and nothing broadcast.
        assert!(fx.node.requests("broadcast_tx_commit").is_empty());
        assert!(fx
            .node
            .requests("abci_query")
            .iter()
            .all(|q| q["path"] != "/cosmos.tx.v1beta1.Service/Simulate"));

        // Past the expiry height as well.
        let mut script = ChainScript::new(chain, 150);
        script.htlc = Some((id.clone(), STATE_OPEN, 100, 0));
        script.broadcast = Some(commit_answer());
        script.install(&fx);
        assert!(claim_as_taker(&fx, &payment).is_err());
        assert!(fx.node.requests("broadcast_tx_commit").is_empty());
    }
}

#[test]
fn tm_chain_refund_the_claim_one_block_before_the_expiry_block_is_sent() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = payment_of_the_peer(&fx, chain);

        let mut script = ChainScript::new(chain, 98);
        script.htlc = Some((id, STATE_OPEN, 100, 0));
        script.broadcast = Some(commit_answer());
        script.install(&fx);
        claim_as_taker(&fx, &payment).expect("the claim is sent");
        assert_eq!(fx.node.requests("broadcast_tx_commit").len(), 1);
    }
}

#[test]
fn tm_chain_refund_a_claim_whose_record_cannot_be_read_is_not_sent() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let (payment, _) = payment_of_the_peer(&fx, chain);

    // The module holds no HTLC.
    let mut script = ChainScript::new(chain, 10);
    script.broadcast = Some(commit_answer());
    script.install(&fx);
    match claim_as_taker(&fx, &payment) {
        Err(TransactionErr::Plain(text)) => assert!(text.contains("the module holds no HTLC"), "{text}"),
        other => panic!("expected the refusal, got {other:?}"),
    }
    assert!(fx.node.requests("broadcast_tx_commit").is_empty());

    // The node fails the query; its text is not part of the answer.
    fx.node.answer(|method, params| match method {
        "abci_info" => Some(json!({ "response": { "data": "t", "version": "0", "app_version": "1",
                                                  "last_block_height": "10", "last_block_app_hash": "" } })),
        "abci_query" if params["path"] == "/irismod.htlc.Query/HTLC" => {
            Some(json!({ "__rpc_error": { "code": -32603, "message": "http://private-node.example secret text" } }))
        },
        _ => None,
    });
    match claim_as_taker(&fx, &payment) {
        Err(TransactionErr::Plain(text)) => {
            assert!(text.contains("could not be read"), "{text}");
            assert!(!text.contains("private-node"), "{text}");
        },
        other => panic!("expected the refusal, got {other:?}"),
    }
}

#[test]
fn tm_chain_refund_a_refused_claim_is_sent_on_the_next_round_once_the_record_reads() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let (payment, id) = payment_of_the_peer(&fx, chain);

    // The first round: the record cannot be read, the claim is refused and nothing is sent.
    let mut script = ChainScript::new(chain, 10);
    script.broadcast = Some(commit_answer());
    script.install(&fx);
    assert!(claim_as_taker(&fx, &payment).is_err());
    assert!(fx.node.requests("broadcast_tx_commit").is_empty());

    // The next round: the record reads and the expiry is far; the same call sends the claim.
    let mut script = ChainScript::new(chain, 10);
    script.htlc = Some((id, STATE_OPEN, 100, 0));
    script.broadcast = Some(commit_answer());
    script.install(&fx);
    claim_as_taker(&fx, &payment).expect("the claim is sent on the next round");
    assert_eq!(fx.node.requests("broadcast_tx_commit").len(), 1);
}

// ---------------------------------------------------------------------------
// Item 7: the broadcast and its deadline
// ---------------------------------------------------------------------------

fn send_a_message(fx: &Fixture, chain: Chain, timeout: Duration) -> Result<(String, cosmrs::tx::Raw), TransactionErr> {
    let any = fx
        .coin
        .gen_claim_htlc_tx("AB".repeat(32), &PREIMAGE)
        .expect("a claim-HTLC message")
        .msg_payload;
    let fee = Fee::from_amount_and_gas(coin_of(chain, 5_000), 125_000u64);
    common::block_on(fx.coin.swap_send_raw_tx_bytes(any, fee, 200, "", timeout))
}

#[test]
fn tm_chain_refund_nothing_is_sent_once_the_deadline_has_passed() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let mut script = ChainScript::new(chain, 100);
        script.broadcast = Some(commit_answer());
        script.install(&fx);

        match send_a_message(&fx, chain, Duration::ZERO) {
            Err(TransactionErr::Plain(text)) => assert!(text.contains("deadline"), "{text}"),
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert!(fx.node.requests("broadcast_tx_commit").is_empty());

        // With time left the same send goes out.
        send_a_message(&fx, chain, Duration::from_secs(60)).expect("the broadcast is made");
        assert_eq!(fx.node.requests("broadcast_tx_commit").len(), 1);
    }
}

#[test]
fn tm_chain_refund_a_sent_transaction_is_waited_for_past_the_deadline() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    // The node's wait for the block ended with an error that tells nothing of the transaction. The look for it finds
    // nothing the first time and finds it included the second time, one poll interval (5 s) later, which is after the
    // deadline of 2 s.
    let mut script = ChainScript::new(chain, 100);
    script.broadcast = Some(commit_timeout());
    script.sent_found_from = Some((2, 0));
    let looks = script.install(&fx);

    let started = std::time::Instant::now();
    let (hash, _) = send_a_message(&fx, chain, Duration::from_secs(2)).expect("the transaction is included");
    assert!(
        started.elapsed() > Duration::from_secs(2),
        "the wait ended with the deadline"
    );
    assert_eq!(hash.len(), 64);
    assert_eq!(looks.load(Ordering::SeqCst), 2);
    // The transaction was sent once.
    assert_eq!(fx.node.requests("broadcast_tx_commit").len(), 1);
}

#[test]
fn tm_chain_refund_a_sent_transaction_whose_delivery_failed_ends_the_wait() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let mut script = ChainScript::new(chain, 100);
    script.broadcast = Some(commit_timeout());
    script.sent_found_from = Some((1, 5));
    script.install(&fx);

    match send_a_message(&fx, chain, Duration::from_secs(60)) {
        Err(TransactionErr::Plain(text)) => assert!(text.contains("delivery failed with code 5"), "{text}"),
        other => panic!("expected the failed delivery, got {other:?}"),
    }
}

#[test]
fn tm_chain_refund_the_wait_for_a_sent_transaction_ends_when_the_chain_passes_its_timeout_height() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    // The transaction carries the timeout height 200; the chain is at 201 and the transaction is not in it.
    let mut script = ChainScript::new(chain, 201);
    script.broadcast = Some(commit_timeout());
    let looks = script.install(&fx);

    match send_a_message(&fx, chain, Duration::from_secs(60)) {
        Err(TransactionErr::Plain(text)) => assert!(text.contains("timeout height 200"), "{text}"),
        other => panic!("expected the timeout, got {other:?}"),
    }
    assert!(looks.load(Ordering::SeqCst) >= 1);
}

#[test]
fn tm_chain_refund_a_broadcast_the_node_refused_is_not_waited_for() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let tx_result = json!({ "code": 4, "data": null, "log": "refused", "info": "", "gas_wanted": "0",
                            "gas_used": "0", "events": [], "codespace": "sdk" });
    let ok = json!({ "code": 0, "data": null, "log": "", "info": "", "gas_wanted": "0", "gas_used": "0",
                     "events": [], "codespace": "" });
    let mut script = ChainScript::new(chain, 100);
    script.broadcast = Some(
        json!({ "check_tx": tx_result, "deliver_tx": ok, "hash": "AA".repeat(32),
                                    "height": "0" }),
    );
    let looks = script.install(&fx);

    match send_a_message(&fx, chain, Duration::from_secs(60)) {
        Err(TransactionErr::Plain(text)) => assert!(text.contains("Tx check failed"), "{text}"),
        other => panic!("expected the refusal, got {other:?}"),
    }
    assert_eq!(looks.load(Ordering::SeqCst), 0);
}

/// The same message sent as a transaction that is not a swap's (staking, for one).
fn send_a_message_as_staking(fx: &Fixture, chain: Chain) -> Result<(String, cosmrs::tx::Raw), TransactionErr> {
    let any = fx
        .coin
        .gen_claim_htlc_tx("AB".repeat(32), &PREIMAGE)
        .expect("a claim-HTLC message")
        .msg_payload;
    let fee = Fee::from_amount_and_gas(coin_of(chain, 5_000), 125_000u64);
    common::block_on(
        fx.coin
            .common_send_raw_tx_bytes(any, fee, 200, "", Duration::from_secs(60)),
    )
}

#[test]
fn tm_chain_refund_a_broadcast_with_an_unknown_outcome_is_not_waited_for_when_it_is_not_a_swaps() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    // The look would find the transaction included from its first request on; a staking send does not look.
    let mut script = ChainScript::new(chain, 100);
    script.broadcast = Some(commit_timeout());
    script.sent_found_from = Some((1, 0));
    let looks = script.install(&fx);

    match send_a_message_as_staking(&fx, chain) {
        Err(TransactionErr::Plain(text)) => assert!(text.contains("Transaction failed"), "{text}"),
        other => panic!("expected the failure as it arises, got {other:?}"),
    }
    assert_eq!(looks.load(Ordering::SeqCst), 0);
    assert_eq!(fx.node.requests("broadcast_tx_commit").len(), 1);
}

#[test]
fn tm_chain_refund_bytes_that_do_not_encode_a_transaction_are_not_sent() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let mut script = ChainScript::new(chain, 100);
    script.broadcast = Some(commit_answer());
    script.install(&fx);

    let failure = common::block_on(fx.coin.broadcast_tx_bytes(&[0xff, 0xff, 0xff])).expect_err("not a transaction");
    assert!(matches!(failure, BroadcastFailure::NotSent(_)), "{failure:?}");
    assert!(!failure.outcome_is_unknown());
    assert!(fx.node.requests("broadcast_tx_commit").is_empty());
}

static WAIT_CLOCK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The injected clock: every read is 100 ms later than the one before.
fn wait_clock_ms() -> u64 { WAIT_CLOCK_MS.fetch_add(100, Ordering::SeqCst) + 100 }

#[test]
fn tm_chain_refund_the_wait_ends_with_an_unknown_outcome_when_the_height_cannot_be_read() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    // The node finds nothing of the transaction and does not answer the height.
    fx.node.answer(|method, params| match method {
        "abci_query" if params["path"] == "/cosmos.tx.v1beta1.Service/GetTx" => {
            Some(abci_value(&GetTxResponse::default().encode_to_vec()))
        },
        _ => None,
    });
    WAIT_CLOCK_MS.store(0, Ordering::SeqCst);

    // The timeout height is expected at 1,000 ms on the injected clock; the poll pause is 10 ms.
    let end = common::block_on(
        fx.coin
            .wait_for_sent_tx(&"AB".repeat(32), 200, 1_000, wait_clock_ms, 0.01),
    );
    assert!(matches!(end, SentTxEnd::OutcomeUnknown));
    assert!(WAIT_CLOCK_MS.load(Ordering::SeqCst) >= 1_000);
}
