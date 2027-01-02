//! CRD ch.52 T11: the propagation gate of version-two swaps (R20, R29 item 3). The gate runs on a scripted clock, so
//! no test waits the thirty seconds of its window. In the machines the gate runs on the node's clock (`now_ms` and
//! `Timer::sleep` at the call sites), which a test cannot drive without a production change, so the place of the gate
//! in `TakerFundingReceived` and `MakerPaymentAndFundingSpendPreimgReceived` is pinned on the state source, as in
//! `swap_v2_signed_store_tests.rs`.

use super::swap_v2_common::{poll_tx_visibility, tx_visibility_gate, TxVisibility, SWAP_TX_VISIBILITY_GRACE_SECS,
                            SWAP_TX_VISIBILITY_POLL_SECS};
use coins::{MarketCoinOps, MmCoin, RawTransactionError, RawTransactionRes, TestCoin, Transaction};
use common::block_on;
use mocktopus::mocking::*;
use rpc::v1::types::Bytes as BytesJson;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use uuid::Uuid;

/// The text of a read of a transaction the backend does not show.
const NOT_FOUND: &str = "No such mempool or blockchain transaction";

/// A scripted backend and clock for [`poll_tx_visibility`]. Each read takes the next answer, a missing transaction
/// once the script is used up, and moves the clock on by `read_ms`; each pause moves it on by its length.
struct Script {
    clock_ms: Cell<u64>,
    read_ms: u64,
    answers: RefCell<VecDeque<Result<(), String>>>,
    reads_at: RefCell<Vec<u64>>,
    rebroadcast_answer: Result<(), String>,
    rebroadcasts: Cell<usize>,
    pauses: Cell<usize>,
}

impl Script {
    fn new(answers: Vec<Result<(), String>>, rebroadcast_answer: Result<(), String>) -> Script {
        Script {
            clock_ms: Cell::new(0),
            read_ms: 0,
            answers: RefCell::new(answers.into()),
            reads_at: RefCell::new(Vec::new()),
            rebroadcast_answer,
            rebroadcasts: Cell::new(0),
            pauses: Cell::new(0),
        }
    }

    fn run(&self) -> TxVisibility {
        block_on(poll_tx_visibility(
            || {
                self.reads_at.borrow_mut().push(self.clock_ms.get());
                self.clock_ms.set(self.clock_ms.get() + self.read_ms);
                let answer = self
                    .answers
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| Err(NOT_FOUND.to_owned()));
                futures::future::ready(answer)
            },
            || {
                self.rebroadcasts.set(self.rebroadcasts.get() + 1);
                futures::future::ready(self.rebroadcast_answer.clone())
            },
            || self.clock_ms.get(),
            |secs| {
                self.pauses.set(self.pauses.get() + 1);
                self.clock_ms.set(self.clock_ms.get() + (secs * 1000.) as u64);
                futures::future::ready(())
            },
        ))
    }

    fn reads_at(&self) -> Vec<u64> { self.reads_at.borrow().clone() }
}

fn missing() -> Result<(), String> { Err(NOT_FOUND.to_owned()) }

fn window_ms() -> u64 { (SWAP_TX_VISIBILITY_GRACE_SECS * 1000.) as u64 }

#[test]
fn t52_11_the_window_is_thirty_seconds_at_one_second_resolution() {
    assert_eq!(SWAP_TX_VISIBILITY_GRACE_SECS, 30.);
    assert_eq!(SWAP_TX_VISIBILITY_POLL_SECS, 1.);
}

/// A transaction shown at the first read passes with no rebroadcast and no pause.
#[test]
fn t52_11_a_transaction_visible_at_once_passes() {
    let script = Script::new(vec![Ok(())], Ok(()));
    assert_eq!(script.run(), TxVisibility::Visible);
    assert_eq!(script.reads_at(), vec![0]);
    assert_eq!(script.rebroadcasts.get(), 0);
    assert_eq!(script.pauses.get(), 0);
}

/// The first miss makes the one rebroadcast; a transaction shown by the next read passes.
#[test]
fn t52_11_a_transaction_visible_after_the_rebroadcast_passes() {
    let script = Script::new(vec![missing(), Ok(())], Ok(()));
    assert_eq!(script.run(), TxVisibility::Visible);
    assert_eq!(script.reads_at(), vec![0, 1000]);
    assert_eq!(script.rebroadcasts.get(), 1);
}

/// A transaction never shown is read every second over the whole window, rebroadcast exactly once, and the gate
/// fails when the window has passed, with the last read's text for the log.
#[test]
fn t52_11_a_transaction_never_visible_fails_after_one_rebroadcast() {
    let script = Script::new(Vec::new(), Ok(()));
    assert_eq!(script.run(), TxVisibility::NotVisible {
        last_error: Some(NOT_FOUND.to_owned())
    });
    let expected: Vec<u64> = (0..=30).map(|second| second * 1000).collect();
    assert_eq!(script.reads_at(), expected);
    assert_eq!(script.rebroadcasts.get(), 1);
    assert_eq!(script.clock_ms.get(), window_ms());
}

/// Node and transport errors during the window are misses of their second, not a failure of the gate: a
/// transaction shown after them passes, and only one rebroadcast is made.
#[test]
fn t52_11_errors_during_the_window_are_misses() {
    let refused = || Err("connection refused by node.example:50002".to_owned());
    let script = Script::new(
        vec![refused(), Err("request timed out".to_owned()), refused(), Ok(())],
        Ok(()),
    );
    assert_eq!(script.run(), TxVisibility::Visible);
    assert_eq!(script.reads_at(), vec![0, 1000, 2000, 3000]);
    assert_eq!(script.rebroadcasts.get(), 1);

    let script = Script::new((0..40).map(|_| refused()).collect(), Ok(()));
    assert!(matches!(script.run(), TxVisibility::NotVisible { .. }));
    assert_eq!(script.reads_at().len(), 31);
    assert_eq!(script.rebroadcasts.get(), 1);
}

/// A rebroadcast answered as a transaction the backend already has (waiting, or mined on a daemon without a
/// transaction index) is visible at once.
#[test]
fn t52_11_a_rebroadcast_answered_as_already_known_is_visible() {
    for answer in [
        "error -27: Transaction already in block chain",
        "error -27: Transaction outputs already in utxo set",
        "258: txn-already-known",
    ] {
        let script = Script::new(Vec::new(), Err(answer.to_owned()));
        assert_eq!(script.run(), TxVisibility::Visible, "{answer}");
        assert_eq!(script.reads_at(), vec![0]);
        assert_eq!(script.pauses.get(), 0);
    }
}

/// A rebroadcast that fails in another way changes nothing: the reads go on and decide.
#[test]
fn t52_11_a_failed_rebroadcast_does_not_end_the_gate() {
    let spent = || Err("bad-txns-inputs-missingorspent".to_owned());
    let script = Script::new(vec![missing(), missing(), Ok(())], spent());
    assert_eq!(script.run(), TxVisibility::Visible);
    assert_eq!(script.rebroadcasts.get(), 1);

    let script = Script::new(Vec::new(), spent());
    assert!(matches!(script.run(), TxVisibility::NotVisible { .. }));
    assert_eq!(script.reads_at().len(), 31);
    assert_eq!(script.rebroadcasts.get(), 1);
}

/// The window is measured on the clock: slow reads make fewer reads, never a longer window.
#[test]
fn t52_11_slow_reads_do_not_lengthen_the_window() {
    let mut script = Script::new(Vec::new(), Ok(()));
    script.read_ms = 10_000;
    assert!(matches!(script.run(), TxVisibility::NotVisible { .. }));
    assert_eq!(script.reads_at(), vec![0, 11_000, 22_000]);
    assert_eq!(script.rebroadcasts.get(), 1);
}

// The coin adapter ------------------------------------------------------------

/// A transaction the node holds, with a fixed id.
#[derive(Debug)]
struct HeldTx;

const HELD_BYTES: [u8; 4] = [1, 2, 3, 4];

impl Transaction for HeldTx {
    fn tx_hex(&self) -> Vec<u8> { HELD_BYTES.to_vec() }

    fn tx_hash(&self) -> BytesJson { vec![0xab; 32].into() }
}

/// The adapter asks the coin for the transaction by its id, under the coin's ticker, and rebroadcasts the bytes the
/// node holds, once, after the first miss.
#[test]
fn t52_11_the_gate_reads_the_coin_by_id_and_rebroadcasts_the_held_bytes() {
    let asked: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
    let sent: Rc<RefCell<Vec<Vec<u8>>>> = Rc::default();
    let reads = asked.clone();
    TestCoin::get_raw_transaction.mock_safe(move |_, req| {
        reads.borrow_mut().push((req.coin.clone(), req.tx_hash.clone()));
        let answer = match reads.borrow().len() {
            1 => Err(RawTransactionError::HashNotExist(req.tx_hash).into()),
            _ => Ok(RawTransactionRes {
                tx_hex: HELD_BYTES.to_vec().into(),
                tx_json: None,
            }),
        };
        MockResult::Return(Box::new(futures01::future::result(answer)))
    });
    let broadcasts = sent.clone();
    TestCoin::send_raw_tx_bytes.mock_safe(move |_, bytes| {
        broadcasts.borrow_mut().push(bytes.to_vec());
        MockResult::Return(Box::new(futures01::future::ok("taken".to_owned())))
    });

    let clock = Cell::new(0u64);
    let coin = TestCoin::new("RIN");
    let visibility = block_on(tx_visibility_gate(
        &coin,
        &Uuid::new_v4(),
        &HeldTx,
        || clock.get(),
        |secs| {
            clock.set(clock.get() + (secs * 1000.) as u64);
            futures::future::ready(())
        },
    ));
    assert_eq!(visibility, TxVisibility::Visible);
    let id = "ab".repeat(32);
    assert_eq!(*asked.borrow(), vec![
        ("RIN".to_owned(), id.clone()),
        ("RIN".to_owned(), id)
    ]);
    assert_eq!(*sent.borrow(), vec![HELD_BYTES.to_vec()]);
}

// Wiring ---------------------------------------------------------------------------

/// The text of the `on_changed` of the state whose impl header is `header`, up to the next impl.
fn state_body<'a>(source: &'a str, header: &str) -> &'a str {
    let at = source.find(header).expect("the state is missing");
    let body = &source[at + header.len()..];
    let end = body.find("\nimpl").unwrap_or(body.len());
    &body[..end]
}

/// Where `needle` is in `body`; it must be there exactly once.
fn once_at(body: &str, needle: &str) -> usize {
    assert_eq!(body.matches(needle).count(), 1, "{needle} is not there exactly once");
    body.find(needle).unwrap()
}

/// CRD ch.52 R17 step 2 and R20: under the default policy the maker runs the gate on the taker funding after its
/// validation and before anything of its own is generated or sent; a funding that is not seen ends in `Aborted`
/// with a reason of an abort that commits nothing. The stricter branch keeps its confirmation wait, and a run with
/// saved bytes, which passed the gate before it saved them, broadcasts them before the gate.
#[test]
fn t52_11_the_maker_gates_the_taker_funding_before_its_payment() {
    let body = state_body(
        include_str!("maker_swap_v2.rs"),
        " State for TakerFundingReceived<M, T> {",
    );
    let saved_at = once_at(body, "saved_maker_payment(");
    let validated_at = once_at(body, "validate_taker_funding(");
    let strict_at = once_at(body, "if sm.require_taker_funding_confirm {");
    let confirmed_at = once_at(body, "wait_for_confirmations(");
    let default_at = once_at(body, "} else if let TxVisibility::NotVisible { .. } =");
    let gate_at = once_at(
        body,
        "tx_visibility_gate(&sm.taker_coin, &sm.uuid, &taker_funding, now_ms, Timer::sleep)",
    );
    let preimage_at = once_at(body, "gen_taker_funding_spend_preimage(");
    let send_at = once_at(body, "first_send(");
    let order = [
        saved_at,
        validated_at,
        strict_at,
        confirmed_at,
        default_at,
        gate_at,
        preimage_at,
        send_at,
    ];
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");

    let not_seen = &body[gate_at..preimage_at];
    let reason_at = once_at(
        not_seen,
        "AbortReason::ConfirmationTimeout(format!(\"Taker funding not seen on ",
    );
    assert!(not_seen[reason_at..].contains("return Self::change_state(Aborted::new(reason), sm).await;"));
}

/// CRD ch.52 R29 item 3 and R30: the taker runs the gate on the maker payment after both validations, before the
/// confirmation branch and the funding spend; a payment that is not seen leads to the funding refund.
#[test]
fn t52_11_the_taker_gates_the_maker_payment_before_the_funding_spend() {
    let body = state_body(
        include_str!("taker_swap_v2.rs"),
        "T: MmCoin + TakerCoinSwapOpsV2> State\n    for MakerPaymentAndFundingSpendPreimgReceived<M, T>\n{",
    );
    let payment_at = once_at(body, "validate_maker_payment_v2(");
    let preimage_at = once_at(body, "validate_taker_funding_spend_preimage(");
    let gate_at = once_at(
        body,
        "tx_visibility_gate(&sm.maker_coin, &sm.uuid, &maker_payment_tx, now_ms, Timer::sleep)",
    );
    let branch_at = once_at(body, "if sm.require_maker_payment_confirm {");
    let spend_at = once_at(body, "sign_and_send_taker_funding_spend(");
    let order = [payment_at, preimage_at, gate_at, branch_at, spend_at];
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");

    let not_seen = &body[gate_at..branch_at];
    let reason_at = once_at(
        not_seen,
        "AbortReason::DidNotReceiveMakerPayment(format!(\"Maker payment not seen on ",
    );
    assert!(not_seen[reason_at..].contains("return self.abort_to_funding_refund_required(reason, sm).await;"));
    assert!(!not_seen.contains("Aborted::new("));
}
