//! Tests of the refund by the chain, the claim guard and the broadcast of the Tendermint coin (CRD ch.18, status note
//! of 2026-12-29 after D18.11.3: tests 1, 6 and 7).
//!
//! The coin talks to the scripted node of the swap-flow tests. No chain is used.

use super::super::htlc::QueryHtlcResponse;
use super::super::tendermint_helpers::{BroadcastFailure, SentTxEnd, SwapSendKind};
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
    /// The secret the module's record of the HTLC holds, as hex; empty when it holds none.
    record_secret: String,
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
            record_secret: String::new(),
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
            record_secret,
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
                Some((id, state, expiration, closed)) => Some(htlc_answer_with_secret(
                    chain,
                    id,
                    *state,
                    hex::encode(secret_hash()),
                    *expiration,
                    *closed,
                    &record_secret,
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
    common::block_on(
        fx.coin
            .swap_send_raw_tx_bytes(any, fee, 200, "", timeout, SwapSendKind::Other),
    )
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
    let _serial = WAIT_CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
            .wait_for_sent_tx(&"AB".repeat(32), 200, 1_000, None, wait_clock_ms, 0.01),
    );
    assert!(matches!(end, SentTxEnd::OutcomeUnknown));
    assert!(WAIT_CLOCK_MS.load(Ordering::SeqCst) >= 1_000);
}

/// A node that finds nothing of the sent transaction until its `found_from`-th look (when given) and answers the height
/// by `height_of(n)` for the n-th read (counted from 1); `None` is a height that cannot be read. Returns the counts of
/// the looks and of the height reads.
fn wait_node(
    fx: &Fixture,
    height_of: impl Fn(usize) -> Option<u64> + Send + Sync + 'static,
    found_from: Option<usize>,
) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let looks = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let (looks_t, reads_t) = (looks.clone(), reads.clone());
    fx.node.answer(move |method, params| match method {
        "abci_info" => {
            let n = reads_t.fetch_add(1, Ordering::SeqCst) + 1;
            height_of(n).map(|height| {
                json!({ "response": { "data": "t", "version": "0", "app_version": "1",
                                      "last_block_height": height.to_string(), "last_block_app_hash": "" } })
            })
        },
        "abci_query" if params["path"] == "/cosmos.tx.v1beta1.Service/GetTx" => {
            let n = looks_t.fetch_add(1, Ordering::SeqCst) + 1;
            let response = match found_from {
                Some(from) if n >= from => GetTxResponse {
                    tx_response: Some(TxResponse {
                        code: 0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                _ => GetTxResponse::default(),
            };
            Some(abci_value(&response.encode_to_vec()))
        },
        _ => None,
    });
    (looks, reads)
}

fn wait_on(fx: &Fixture, stall_after_ms: Option<u64>, give_up_at_ms: u64) -> SentTxEnd {
    WAIT_CLOCK_MS.store(0, Ordering::SeqCst);
    common::block_on(fx.coin.wait_for_sent_tx(
        &"AB".repeat(32),
        200,
        give_up_at_ms,
        stall_after_ms,
        wait_clock_ms,
        0.001,
    ))
}

// The tests below share the injected clock, so they run one after the other.
static WAIT_CLOCK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn tm_chain_refund_a_claim_wait_ends_unknown_when_the_height_does_not_move() {
    let _serial = WAIT_CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let fx = fixture(Chain::Iris);
    let (looks, _) = wait_node(&fx, |_| Some(100), None);

    // The stall time is 1,000 ms on the clock that moves 100 ms per read.
    let end = wait_on(&fx, Some(1_000), u64::MAX);

    assert!(matches!(end, SentTxEnd::OutcomeUnknown));
    // Not before the stall time: the clock stood at 1,100 ms or later at the end.
    assert!(WAIT_CLOCK_MS.load(Ordering::SeqCst) >= 1_100);
    assert!(looks.load(Ordering::SeqCst) >= 10);
}

#[test]
fn tm_chain_refund_a_claim_wait_does_not_stall_while_the_height_keeps_rising() {
    let _serial = WAIT_CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let fx = fixture(Chain::Iris);
    // Every read is one block higher, below the timeout height 200; the transaction is found at the 60th look, long
    // after the stall time.
    let (looks, _) = wait_node(&fx, |n| Some(100 + n as u64), Some(60));

    let end = wait_on(&fx, Some(1_000), u64::MAX);

    assert!(matches!(end, SentTxEnd::Included));
    assert!(looks.load(Ordering::SeqCst) >= 60);
}

#[test]
fn tm_chain_refund_a_creation_wait_keeps_waiting_through_a_height_that_does_not_move() {
    let _serial = WAIT_CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let fx = fixture(Chain::Iris);
    // The height stays at 100 for far longer than the stall time of a claim; the transaction is found at the 60th look.
    let (looks, reads) = wait_node(&fx, |_| Some(100), Some(60));

    let end = wait_on(&fx, None, u64::MAX);

    assert!(matches!(end, SentTxEnd::Included));
    assert!(looks.load(Ordering::SeqCst) >= 60);
    // The height was read many times, every time the same.
    assert!(reads.load(Ordering::SeqCst) >= 50);
}

#[test]
fn tm_chain_refund_a_wait_ends_unknown_when_the_height_cannot_be_read_for_either_kind() {
    let _serial = WAIT_CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for stall in [None, Some(1_000)] {
        let fx = fixture(Chain::Iris);
        wait_node(&fx, |_| None, None);
        assert!(matches!(wait_on(&fx, stall, 1_000), SentTxEnd::OutcomeUnknown));
    }
}

#[test]
fn tm_chain_refund_the_retry_of_a_claim_sends_the_same_bytes() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    // The node refuses the check, so each call ends at once; the chain does not move between the calls.
    let tx_result = json!({ "code": 4, "data": null, "log": "refused", "info": "", "gas_wanted": "0",
                            "gas_used": "0", "events": [], "codespace": "sdk" });
    let ok = json!({ "code": 0, "data": null, "log": "", "info": "", "gas_wanted": "0", "gas_used": "0",
                     "events": [], "codespace": "" });
    let mut script = ChainScript::new(chain, 100);
    script.broadcast = Some(json!({ "check_tx": tx_result, "deliver_tx": ok, "hash": "AA".repeat(32), "height": "0" }));
    script.install(&fx);

    for _ in 0..2 {
        let any = fx
            .coin
            .gen_claim_htlc_tx("AB".repeat(32), &PREIMAGE)
            .expect("a claim-HTLC message")
            .msg_payload;
        let fee = Fee::from_amount_and_gas(coin_of(chain, 5_000), 125_000u64);
        let _ = common::block_on(fx.coin.swap_send_raw_tx_bytes(
            any,
            fee,
            200,
            "",
            Duration::from_secs(60),
            SwapSendKind::Claim,
        ));
    }

    let sent = fx.node.requests("broadcast_tx_commit");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
}

// ---------------------------------------------------------------------------
// Item 2: the secret in the record of a claimed HTLC whose claim the search does not find
// ---------------------------------------------------------------------------

fn completed_without_a_claim(fx: &Fixture, chain: Chain, id: &str, record_secret: &str) {
    let mut script = ChainScript::new(chain, 9_000);
    script.htlc = Some((id.to_owned(), STATE_COMPLETED, 5_000, 5_001));
    script.record_secret = record_secret.to_owned();
    script.install(fx);
}

#[test]
fn tm_chain_refund_the_record_of_each_dialect_keeps_its_secret() {
    for chain in Chain::BOTH {
        let answer = htlc_answer_with_secret(chain, "ID", STATE_COMPLETED, hex::encode(secret_hash()), 1, 2, "abcd");
        let bytes = base64::decode(answer["response"]["value"].as_str().expect("a value")).expect("base64");
        let record = QueryHtlcResponse::decode(
            <super::super::htlc::HtlcType as std::str::FromStr>::from_str(chain.prefix()).expect("a dialect"),
            &bytes,
        )
        .expect("a record");
        assert!(record.secret() == Some("abcd"), "{}", chain.ticker());
    }
}

#[test]
fn tm_chain_refund_a_claim_that_is_not_found_is_stood_in_for_by_the_secret_of_the_record() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = own_payment(&fx, chain);
        completed_without_a_claim(&fx, chain, &id, &hex::encode(PREIMAGE));

        // The look of the owner of the payment, the search of the coin and the search of the other side agree.
        let from_look = match look(&fx, &payment) {
            Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::Spent(tx))) => tx,
            other => panic!("expected the stand-in claim, got {other:?}"),
        };
        for found in [search_my(&fx, &payment), search_other(&fx, &payment)] {
            match found {
                Ok(Some(FoundSwapTxSpend::Spent(tx))) => assert!(tx.is_claim_from_record()),
                other => panic!("expected the stand-in claim, got {other:?}"),
            }
        }

        // The secret is read from it as from a found claim, and a record names it by the empty placeholder.
        assert!(from_look.is_claim_from_record());
        assert_eq!(
            fx.coin
                .extract_secret(&secret_hash(), &from_look.tx_hex())
                .expect("the secret"),
            PREIMAGE.to_vec()
        );
        let (bytes, hash) = from_look.record_claim_placeholder().expect("the placeholder");
        assert!(bytes.is_empty());
        assert_eq!(hash.0, Sha256::digest(&[]).to_vec());
        assert!(from_look.chain_refund().is_none());
    }
}

#[test]
fn tm_chain_refund_a_record_secret_that_is_not_usable_leaves_the_claim_not_found() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = own_payment(&fx, chain);
        let other_secret = hex::encode([0x45u8; 32]);
        for (case, record_secret) in ["", "zz", "4444", other_secret.as_str()].into_iter().enumerate() {
            completed_without_a_claim(&fx, chain, &id, record_secret);
            let err = search_my(&fx, &payment).expect_err("no claim and no usable secret");
            assert!(crate::swap_evidence::is_claim_unseen(&err), "{err}");
            assert!(!crate::swap_evidence::is_undetermined(&err), "{err}");
            assert!(
                matches!(look(&fx, &payment), Ok(OwnPaymentLook::Completed)),
                "case {case} of the unusable record secrets"
            );
        }
    }
}

#[test]
fn tm_chain_refund_the_wait_for_the_claim_takes_the_secret_of_the_record() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = own_payment(&fx, chain);
        let long_ago = common::now_ms() / 1000 - 1;

        // A usable secret ends the wait with the stand-in claim.
        completed_without_a_claim(&fx, chain, &id, &hex::encode(PREIMAGE));
        let tx = common::block_on(fx.coin.wait_for_tx_spend(&payment, long_ago + 1_000, 0, &None).compat())
            .expect("the stand-in claim");
        assert!(tx.is_claim_from_record());

        // An unusable one does not: the search goes on, here until the deadline that has passed.
        completed_without_a_claim(&fx, chain, &id, "");
        assert!(common::block_on(fx.coin.wait_for_tx_spend(&payment, long_ago, 0, &None).compat()).is_err());
    }
}

// ---------------------------------------------------------------------------
// Plan `claim-care-by-chain-time`, decision 7: the refund gate by the module's record of the HTLC
// ---------------------------------------------------------------------------

fn gate(fx: &Fixture, payment: &[u8]) -> Result<crate::CanRefundHtlc, String> {
    // The lock time is not used by this coin's gate: a lock time in the past must not open it.
    common::block_on(fx.coin.can_refund_htlc_of_payment(payment, &secret_hash(), 1))
}

#[test]
fn tm_refund_gate_an_open_htlc_opens_one_block_before_its_expiry_height() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = own_payment(&fx, chain);

        // The chain at 98 and the expiry at 100: the next block is 99, so the gate is closed, with the blocks left at
        // the coin's block time (5 s).
        let mut script = ChainScript::new(chain, 98);
        script.htlc = Some((id.clone(), STATE_OPEN, 100, 0));
        script.install(&fx);
        assert_eq!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::HaveToWait(5)));

        // At 99 the next block is the expiry block: the threshold of the refusal of a claim.
        for height in [99, 100, 5_000] {
            let mut script = ChainScript::new(chain, height);
            script.htlc = Some((id.clone(), STATE_OPEN, 100, 0));
            script.install(&fx);
            assert_eq!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::CanRefundNow), "{height}");
        }

        // The wait is at most an hour.
        let mut script = ChainScript::new(chain, 1);
        script.htlc = Some((id.clone(), STATE_OPEN, 1_000_000, 0));
        script.install(&fx);
        assert_eq!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::HaveToWait(3600)));
    }
}

#[test]
fn tm_refund_gate_a_refunded_htlc_can_be_refunded_and_a_completed_one_never() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, id) = own_payment(&fx, chain);

        let mut script = ChainScript::new(chain, 1);
        script.htlc = Some((id.clone(), STATE_REFUNDED, 5_000, 5_001));
        script.install(&fx);
        assert_eq!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::CanRefundNow));

        // Completed, even past its expiry height.
        for height in [1, 9_000] {
            let mut script = ChainScript::new(chain, height);
            script.htlc = Some((id.clone(), STATE_COMPLETED, 5_000, 5_001));
            script.install(&fx);
            assert!(
                matches!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::HaveToWait(_))),
                "{height}"
            );
        }
    }
}

#[test]
fn tm_refund_gate_a_record_that_cannot_be_read_is_not_yet() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let (payment, id) = own_payment(&fx, chain);

    // The module holds no HTLC.
    ChainScript::new(chain, 9_000).install(&fx);
    assert!(matches!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::HaveToWait(_))));

    // The node fails the query.
    fx.node.answer(|method, params| match method {
        "abci_info" => Some(json!({ "response": { "data": "t", "version": "0", "app_version": "1",
                                                  "last_block_height": "9000", "last_block_app_hash": "" } })),
        "abci_query" if params["path"] == "/irismod.htlc.Query/HTLC" => {
            Some(json!({ "__rpc_error": { "code": -32603, "message": "private-node.example" } }))
        },
        _ => None,
    });
    assert!(matches!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::HaveToWait(_))));

    // An open record whose height cannot be read.
    fx.node.answer(move |method, params| match method {
        "abci_query" if params["path"] == chain.query_path() => Some(htlc_answer_with_secret(
            chain,
            &id,
            STATE_OPEN,
            hex::encode(secret_hash()),
            100,
            0,
            "",
        )),
        _ => None,
    });
    assert!(matches!(gate(&fx, &payment), Ok(crate::CanRefundHtlc::HaveToWait(_))));

    // Bytes that are no payment.
    assert!(matches!(gate(&fx, &[1, 2, 3]), Ok(crate::CanRefundHtlc::HaveToWait(_))));
}
