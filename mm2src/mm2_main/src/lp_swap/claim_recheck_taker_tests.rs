//! The recovery of a finished taker swap whose record holds its confirmed claim of the maker payment looks at that
//! claim again (plan `legacy-claim-finality-and-fee-raise`, part 2). The stub coin answers from the scripted chain of
//! the claim stage; a test mocks `claim_is_utxo_transaction` for a coin whose claim is a UTXO-based transaction.

use super::taker_swap_tests::{eth_tx_for_test, SAVED_WITH_TAKER_COIN_HTLC_PUB};
use super::*;
use crate::mm2::lp_swap::legacy_claim_wait::scripted::{ops, pending, script, tx, unsure, with_chain, Chain, Look,
                                                       SECRET};
use crate::mm2::lp_swap::my_swaps_dir;
use crate::mm2::lp_swap::recovery_record::{load_attempts, recorded_attempt, RecoveryBroadcast, RecoveryEntry};
use coins::broadcast_watch::{watch_broadcasts, BroadcastOutcome, BroadcastWatcher};
use coins::eth::signed_eth_tx_from_bytes;
use coins::{FoundSwapTxSpend, MarketCoinOps, MmCoin, SwapOps, TestCoin, TransactionEnum};
use common::block_on;
use crypto::privkey::key_pair_from_seed;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::*;
use std::sync::atomic::AtomicUsize;

const SEED: &str = "spice describe gravity federal blast come thank unfair canal monkey style afraid";
const CONFIRMED: &str = "Maker payment is spent and its claim is confirmed, swap is not recoverable";
const NOT_CONFIRMED_YET: &str = "is found and not confirmed yet";
const UNDETERMINED: &str = "could not be determined";

/// The taker's claim of the maker payment as the record holds it.
fn recorded_claim() -> TransactionEnum { tx(2) }

/// The finished taker record whose claim of the maker payment is confirmed, exactly as the confirm stage leaves it:
/// no settlement of the maker payment and no failed refund of the taker payment.
fn confirmed_record() -> TakerSavedSwap {
    let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
    saved.events.truncate(6);
    let taker_payment: TransactionEnum = eth_tx_for_test().into();
    let events = [
        TakerSwapEvent::TakerPaymentSent(ident_of(&taker_payment)),
        TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
            transaction: ident_of(&tx(3)),
            secret: H256Json::from(SECRET.as_slice()),
        }),
        TakerSwapEvent::MakerPaymentSpent(ident_of(&recorded_claim())),
        TakerSwapEvent::MakerPaymentSpendConfirmed,
        TakerSwapEvent::Finished,
    ];
    saved
        .events
        .extend(events.into_iter().map(|event| TakerSavedEvent { timestamp: 0, event }));
    saved
}

/// A copy of the record `saved`.
fn copy(saved: &TakerSavedSwap) -> TakerSavedSwap { json::from_value(json::to_value(saved).unwrap()).unwrap() }

fn ident_of(tx: &TransactionEnum) -> TransactionIdentifier {
    TransactionIdentifier {
        tx_hex: tx.tx_hex().into(),
        tx_hash: tx.tx_hash(),
        chain_refund: None,
    }
}

/// The swap of `saved` on a node of its own, whose records are kept in a new temporary directory; the record is saved
/// there. Returns the swap, the record as saved and the directory.
fn swap_of(saved: TakerSavedSwap) -> (TakerSwap, TakerSavedSwap, std::path::PathBuf) {
    let dbdir = std::env::temp_dir().join(format!("kdf-claim-recheck-{}", Uuid::new_v4()));
    let ctx = MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
        .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
        .into_mm_arc();
    let (tx_sender, rx) = futures::channel::mpsc::channel(10);
    crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&ctx);
    Box::leak(Box::new(rx));
    TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    let saved = crate::mm2::lp_swap::recorded_by_taker(saved, &ctx);
    std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
    block_on(SavedSwap::Taker(copy(&saved)).save_to_db(&ctx)).unwrap();
    let (swap, _) = TakerSwap::load_from_saved(
        ctx,
        MmCoinEnum::Test(TestCoin::default()),
        MmCoinEnum::Test(TestCoin::default()),
        copy(&saved),
    )
    .unwrap();
    swap.w().secret_hash = crypto::secret_hash_algo::SecretHashAlgo::DHASH160
        .hash_secret(&SECRET)
        .into();
    // The swap's own key of the taker payment, as a node that started the swap holds it.
    let per_swap_key_pair = KeyPair::random_compressed();
    swap.w().my_taker_coin_htlc_keypair = per_swap_key_pair;
    swap.w().my_taker_coin_htlc_pub = H264::from(&**per_swap_key_pair.public());
    (swap, saved, dbdir)
}

fn confirmed_swap() -> (TakerSwap, TakerSavedSwap, std::path::PathBuf) {
    let (swap, saved, dbdir) = swap_of(confirmed_record());
    // The taker payment is unspent unless a test answers otherwise.
    answer_own_reads(|| Ok(None));
    assert!(swap.maker_payment_spend_confirmed.load(Ordering::Relaxed));
    assert!(!saved.is_recoverable(), "the flag of such a record is false");
    (swap, saved, dbdir)
}

/// The record of `swap` is as it was saved and its flag stays false: the recovery writes no event.
fn assert_record_unchanged(swap: &TakerSwap, saved: &TakerSavedSwap, dbdir: std::path::PathBuf) {
    let now = match block_on(SavedSwap::load_my_swap_from_db(&swap.ctx, swap.uuid)).unwrap() {
        Some(SavedSwap::Taker(now)) => now,
        other => panic!("{other:?}"),
    };
    assert_eq!(now.events, saved.events);
    assert!(!now.is_recoverable());
    assert!(swap.maker_payment_spend_confirmed.load(Ordering::Relaxed));
    assert_eq!(swap.r().maker_payment_spend, Some(ident_of(&recorded_claim())));
    assert!(swap.r().taker_payment_refund.is_none());
    std::fs::remove_dir_all(dbdir).ok();
}

/// The coins read the recorded claim and the taker payment.
fn mock_tx_reading() {
    TestCoin::tx_enum_from_bytes.mock_safe(|_, bytes| {
        MockResult::Return(match bytes == recorded_claim().tx_hex().as_slice() {
            true => Ok(recorded_claim()),
            false => signed_eth_tx_from_bytes(bytes).map(TransactionEnum::from),
        })
    });
}

/// A found claim has `count` confirmations: a read for more ends without them.
fn claim_has(count: u64) {
    TestCoin::wait_for_confirmations.mock_safe(move |_, tx, confirmations, nota, until, every| {
        let answer = with_chain(|c| {
            c.ops.push("read".to_owned());
            c.read_args.push((tx.to_vec(), confirmations, nota, until, every));
            match confirmations <= count {
                true => Ok(()),
                false => Err(format!(
                    "Waited too long until {until} for {confirmations} confirmations"
                )),
            }
        });
        MockResult::Return(Box::new(futures01::future::result(answer)))
    });
}

/// The refunds of the taker payment are counted; `spent` is what a look at the taker payment finds.
/// The reads of the node's own taker payment: each is noted as "own" among the operations of the script and answered with
/// `answer()`.
fn answer_own_reads(answer: impl Fn() -> Result<Option<FoundSwapTxSpend>, String> + 'static) {
    TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
        with_chain(|c| c.ops.push("own".to_owned()));
        MockResult::Return(Box::pin(futures::future::ready(answer())))
    });
}

/// How many reads of the own taker payment the script saw.
fn own_reads() -> usize { ops().iter().filter(|op| *op == "own").count() }

fn count_refunds(refunds: &'static AtomicUsize, spent: Option<TransactionEnum>) {
    answer_own_reads(move || Ok(spent.clone().map(FoundSwapTxSpend::Spent)));
    TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
        refunds.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::ok(tx(77))))
    });
}

/// A watcher of the hand-overs of the covered send paths (R114, R115): it notes each built transaction and each outcome.
#[derive(Default)]
struct HandOvers(std::sync::Mutex<Vec<String>>);

impl BroadcastWatcher for HandOvers {
    fn built(&self, tx: TransactionEnum) -> futures::future::BoxFuture<'static, ()> {
        self.0.lock().unwrap().push(format!("built {:02x}", tx.tx_hash()));
        Box::pin(futures::future::ready(()))
    }

    fn outcome(&self, outcome: BroadcastOutcome) { self.0.lock().unwrap().push(format!("{outcome:?}")); }
}

/// The error of a broadcast that ended on the way to the node: not a refusal for the fee, not an answer that the node
/// holds the bytes, not one that their input is spent, missing or in conflict.
const TRANSPORT_ERROR: &str = "node.example:443: the connection was closed before the answer arrived";

fn sent_steps() -> Vec<Option<ClaimGasStep>> { with_chain(|c| c.sent_steps.clone()) }

fn broadcasts() -> Vec<Vec<u8>> { with_chain(|c| c.broadcasts.clone()) }

fn looks() -> usize { ops().iter().filter(|op| *op == "look").count() }

fn recover(swap: &TakerSwap) -> Result<RecoveredSwap, String> { block_on(swap.recover_funds()) }

/// The preview of `swap`: what it would send, and its error.
fn preview(swap: &TakerSwap) -> (Option<(RecoveredSwapAction, String)>, Result<RecoveredSwap, String>) {
    let stages = Arc::new(RecoveryStages::preview_only());
    let answer = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
    (stages.would_send(), answer)
}

/// One recorded attempt of `swap`'s recovery: the answer and the entries of the record afterwards.
fn attempt(swap: &TakerSwap) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>) {
    let answer = block_on(recorded_attempt(
        &swap.ctx,
        swap.uuid,
        RecoveryStages::for_legacy(Vec::new()),
        |stages| swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages),
    ));
    (answer, block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap())
}

/// The claim found with the swap's secret at the swap's own maker-coin count is refused as before; nothing is built.
#[test]
fn a_claim_found_at_the_swaps_count_is_refused_as_before() {
    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    let (swap, saved, dbdir) = confirmed_swap();
    swap.w().data.maker_payment_confirmations = 3;
    script(Chain {
        looks: [Look::Spent(tx(5))].into(),
        ..Default::default()
    });
    claim_has(3);
    count_refunds(&REFUNDS, None);
    let err = recover(&swap).unwrap_err();
    assert!(err.contains(CONFIRMED), "{err}");
    assert_eq!(ops(), ["look", "read"]);
    assert_eq!(
        with_chain(|c| c.read_args[0].1),
        3,
        "the read asks for the swap's count"
    );
    assert_eq!(with_chain(|c| c.read_args[0].0.clone()), tx(5).tx_hex());
    assert!(sent_steps().is_empty() && broadcasts().is_empty());
    assert_eq!(REFUNDS.load(Ordering::SeqCst), 0);
    assert_record_unchanged(&swap, &saved, dbdir);

    // At a count of one, a coin whose claim is not a UTXO-based transaction takes the found claim as final.
    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain {
        looks: [Look::Spent(tx(5))].into(),
        ..Default::default()
    });
    let err = recover(&swap).unwrap_err();
    assert!(err.contains(CONFIRMED), "{err}");
    assert_eq!(ops(), ["look"]);
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// A claim found below the swap's count, or whose read fails, is refused with its own text; nothing is built.
#[test]
fn a_claim_found_below_the_swaps_count_is_refused_as_not_confirmed_yet() {
    for (utxo, confirmations, count) in [(false, 3, 1), (false, 3, 0), (true, 1, 0)] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        swap.w().data.maker_payment_confirmations = confirmations;
        script(Chain {
            looks: [Look::Spent(tx(5))].into(),
            ..Default::default()
        });
        claim_has(count);
        let err = recover(&swap).unwrap_err();
        assert!(err.contains(NOT_CONFIRMED_YET), "{err}");
        assert!(err.contains(&format!("{:02x}", tx(5).tx_hash())), "{err}");
        assert!(!err.contains(CONFIRMED), "{err}");
        assert_eq!(with_chain(|c| c.read_args[0].1), confirmations);
        assert!(sent_steps().is_empty() && broadcasts().is_empty());
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// An unspent maker payment, agreed, gets a new claim through the ordinary send on a coin whose claim is not a
/// UTXO-based transaction (EVM): normal gas, one look, no event.
#[test]
fn an_unspent_maker_payment_gets_a_new_claim_on_an_evm_coin() {
    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain {
        looks: [Look::Nothing].into(),
        ..Default::default()
    });
    let recovered = recover(&swap).unwrap();
    assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
    assert_eq!(recovered.coin, "ticker");
    assert_eq!(recovered.transaction, tx(1001));
    assert_eq!(sent_steps(), [None], "the ordinary send, not the capped one");
    assert_eq!(looks(), 1, "{:?}", ops());
    assert!(broadcasts().is_empty());
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// On a coin whose claim is a UTXO-based transaction the recorded bytes are broadcast first; when a node takes them,
/// or answers that it holds them already, the answer is that claim and nothing is built.
#[test]
fn an_unspent_maker_payment_gets_the_recorded_bytes_on_a_utxo_coin() {
    for already_known in [false, true] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
        mock_tx_reading();
        script(Chain {
            looks: [Look::Nothing].into(),
            broadcast_refused: already_known,
            ..Default::default()
        });
        let recovered = recover(&swap).unwrap();
        assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
        assert_eq!(recovered.transaction, recorded_claim());
        assert_eq!(broadcasts(), [recorded_claim().tx_hex()]);
        assert!(sent_steps().is_empty(), "nothing is built");
        assert_eq!(ops().last().map(String::as_str), Some("broadcast"));
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// Recorded bytes refused for their fee are followed by a new claim through the ordinary send.
#[test]
fn recorded_bytes_refused_for_their_fee_are_followed_by_a_new_claim() {
    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
    mock_tx_reading();
    script(Chain {
        looks: [Look::Nothing].into(),
        broadcast_refusal: Some("node.example: min relay fee not met, 200 < 1000 (code 66)".to_owned()),
        ..Default::default()
    });
    let (answer, entries) = attempt(&swap);
    assert_eq!(answer.map(|r| r.transaction), Ok(tx(1001)));
    assert_eq!(broadcasts(), [recorded_claim().tx_hex()]);
    assert_eq!(sent_steps(), [None]);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].broadcast, RecoveryBroadcast::Accepted);
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// A broadcast of the recorded bytes that fails on the way to the node is handed over to the recovery record with the
/// outcome unknown; a new claim is then built and sent once, and the answer is that new claim.
#[test]
fn recorded_bytes_lost_on_the_way_are_unknown_and_a_new_claim_is_sent() {
    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
    mock_tx_reading();
    script(Chain {
        looks: [Look::Nothing].into(),
        broadcast_refusal: Some(TRANSPORT_ERROR.to_owned()),
        ..Default::default()
    });
    let hand_overs = Arc::new(HandOvers::default());
    let recovered = block_on(watch_broadcasts(hand_overs.clone(), swap.recover_funds())).unwrap();
    assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
    assert_eq!(recovered.transaction, tx(1001), "the answer is the new claim");
    assert_eq!(broadcasts(), [recorded_claim().tx_hex()]);
    assert_eq!(sent_steps(), [None], "one new claim, at the normal limit");
    assert_eq!(ops().last().map(String::as_str), Some("send None"));
    let hand_overs = hand_overs.0.lock().unwrap().clone();
    assert_eq!(hand_overs.len(), 2, "{hand_overs:?}");
    assert_eq!(hand_overs[0], format!("built {:02x}", recorded_claim().tx_hash()));
    assert!(hand_overs[1].starts_with("Unknown("), "{hand_overs:?}");
    assert!(hand_overs[1].contains("the connection was closed"), "{hand_overs:?}");
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// Recorded bytes refused with an error that their input is spent, missing or in conflict on the node: the call refuses
/// and builds nothing.
#[test]
fn recorded_bytes_refused_as_spent_are_refused_and_nothing_is_built() {
    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
    mock_tx_reading();
    script(Chain {
        looks: [Look::Nothing].into(),
        broadcast_refusal: Some("node.example: bad-txns-inputs-missingorspent (code 16)".to_owned()),
        ..Default::default()
    });
    let (answer, entries) = attempt(&swap);
    let err = answer.unwrap_err();
    assert!(err.contains("refused the recorded claim"), "{err}");
    assert!(
        err.contains("its input is spent, missing or in conflict on that node"),
        "{err}"
    );
    assert!(!err.contains("another spend"), "{err}");
    assert!(sent_steps().is_empty(), "nothing is built");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].broadcast, RecoveryBroadcast::Refused);
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// The maker's final refund of the maker payment, found on the exact record of the confirm stage: the taker payment is
/// refunded after a real look at it when it is unspent, and refused when it is spent. The maker payment is not
/// claimed.
#[test]
fn the_makers_final_refund_refunds_the_taker_payment_after_a_look_at_it() {
    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    let (swap, saved, dbdir) = confirmed_swap();
    assert!(saved.maker_payment_settled.is_none());
    assert!(!swap.taker_payment_refund_failed.load(Ordering::Relaxed));
    script(Chain {
        looks: [Look::Refunded(tx(9))].into(),
        ..Default::default()
    });
    count_refunds(&REFUNDS, None);
    let recovered = recover(&swap).unwrap();
    assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
    assert_eq!(recovered.transaction, tx(77));
    assert_eq!(REFUNDS.load(Ordering::SeqCst), 1);
    assert!(sent_steps().is_empty() && broadcasts().is_empty());
    assert_record_unchanged(&swap, &saved, dbdir);

    // The taker payment is spent: refused, nothing built.
    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain {
        looks: [Look::Refunded(tx(9))].into(),
        ..Default::default()
    });
    count_refunds(&REFUNDS, Some(tx(10)));
    let err = recover(&swap).unwrap_err();
    assert!(err.contains("so it cannot be refunded"), "{err}");
    assert_eq!(REFUNDS.load(Ordering::SeqCst), 1, "no second refund");
    assert!(sent_steps().is_empty() && broadcasts().is_empty());
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// A refund of the maker payment without its confirmation, on a coin whose claim is a UTXO-based transaction, is
/// refused; nothing is built.
#[test]
fn a_makers_refund_without_its_confirmation_is_refused() {
    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
    script(Chain {
        looks: [Look::Refunded(tx(9))].into(),
        reads: [pending()].into(),
        ..Default::default()
    });
    count_refunds(&REFUNDS, None);
    let err = recover(&swap).unwrap_err();
    assert!(err.contains("The maker's refund"), "{err}");
    assert!(err.contains(NOT_CONFIRMED_YET), "{err}");
    assert_eq!(ops(), ["look", "read"]);
    assert_eq!(with_chain(|c| c.read_args[0].1), 1);
    assert_eq!(REFUNDS.load(Ordering::SeqCst), 0);
    assert!(sent_steps().is_empty() && broadcasts().is_empty());
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// A look without an agreed answer, or one that finds a spend without the swap's secret, refuses; nothing is built.
#[test]
fn an_undetermined_look_or_a_spend_without_the_secret_is_refused() {
    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain {
        looks: [Look::Unanswered].into(),
        ..Default::default()
    });
    let err = recover(&swap).unwrap_err();
    assert!(err.contains(UNDETERMINED), "{err}");
    assert_eq!(ops(), ["look"]);
    assert!(sent_steps().is_empty() && broadcasts().is_empty());
    assert_record_unchanged(&swap, &saved, dbdir);

    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain {
        looks: [Look::Spent(tx(5))].into(),
        ..Default::default()
    });
    TestCoin::extract_secret_from_spend
        .mock_safe(|_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(vec![8; 32])))));
    let err = recover(&swap).unwrap_err();
    assert!(err.contains(UNDETERMINED), "{err}");
    assert!(err.contains("does not carry the swap's secret"), "{err}");
    assert_eq!(ops(), ["look"], "nothing is read or sent");
    assert!(sent_steps().is_empty() && broadcasts().is_empty());
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// The preview answers each row as the call does, and sends, broadcasts and refunds nothing.
#[test]
fn the_preview_answers_each_row_as_the_call_does() {
    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    let rows: Vec<(Look, bool, Option<RecoveredSwapAction>, &str)> = vec![
        (Look::Spent(tx(5)), false, None, CONFIRMED),
        (Look::Spent(tx(5)), true, None, NOT_CONFIRMED_YET),
        (Look::Nothing, false, Some(RecoveredSwapAction::SpentOtherPayment), ""),
        (Look::Nothing, true, Some(RecoveredSwapAction::SpentOtherPayment), ""),
        (
            Look::Refunded(tx(9)),
            false,
            Some(RecoveredSwapAction::RefundedMyPayment),
            "",
        ),
        (Look::Refunded(tx(9)), true, None, NOT_CONFIRMED_YET),
        (Look::Unanswered, false, None, UNDETERMINED),
    ];
    for (look, utxo, would_send, refusal) in rows {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        mock_tx_reading();
        script(Chain {
            looks: [look].into(),
            ..Default::default()
        });
        count_refunds(&REFUNDS, None);
        let (sends, answer) = preview(&swap);
        assert_eq!(
            sends,
            would_send.map(|action| (action, "ticker".to_owned())),
            "{answer:?}"
        );
        if would_send.is_none() {
            let err = answer.unwrap_err();
            assert!(err.contains(refusal), "{err}");
        }
        assert!(sent_steps().is_empty() && broadcasts().is_empty(), "{:?}", ops());
        assert_eq!(REFUNDS.load(Ordering::SeqCst), 0);
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// A second call after a claim that was taken and never mined, whose look again finds the maker payment unspent,
/// sends or broadcasts again.
#[test]
fn a_second_call_after_an_unmined_claim_puts_a_claim_on_the_chain_again() {
    for utxo in [false, true] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        mock_tx_reading();
        for call in 1..=2 {
            script(Chain {
                looks: [Look::Nothing].into(),
                ..Default::default()
            });
            let (answer, entries) = attempt(&swap);
            assert!(answer.is_ok(), "call {call}: {answer:?}");
            assert_eq!(entries.len(), call);
            match utxo {
                true => assert_eq!(broadcasts(), [recorded_claim().tx_hex()], "call {call}"),
                false => assert_eq!(sent_steps(), [None], "call {call}"),
            }
        }
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// A record without a confirmed claim answers as before: its recorded claim is sent again at the capped limit.
#[test]
fn a_record_without_a_confirmed_claim_answers_as_before() {
    let mut record = confirmed_record();
    record
        .events
        .retain(|saved_event| !matches!(saved_event.event, TakerSwapEvent::MakerPaymentSpendConfirmed));
    let (swap, saved, dbdir) = swap_of(record);
    assert!(!swap.maker_payment_spend_confirmed.load(Ordering::Relaxed));
    script(Chain::default());
    let recovered = recover(&swap).unwrap();
    assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
    assert_eq!(sent_steps(), [Some(ClaimGasStep::CAP)]);
    assert!(broadcasts().is_empty());
    let now = match block_on(SavedSwap::load_my_swap_from_db(&swap.ctx, swap.uuid)).unwrap() {
        Some(SavedSwap::Taker(now)) => now,
        other => panic!("{other:?}"),
    };
    assert_eq!(now.events, saved.events);
    std::fs::remove_dir_all(dbdir).ok();
}

/// The look at the maker payment as the coins read the counterparty's payment: two hosts, of which only the first
/// answers ("not spent"). Nothing in the read leads toward a send, so one answer decides nothing, also in a relaxing
/// scope.
async fn counterparty_look_of_one_host() -> Result<Option<FoundSwapTxSpend>, String> {
    use coins::swap_evidence::{agree, Agreement, SwapEvidencePolicy};
    let policy = SwapEvidencePolicy::TwoNodes {
        hosts: vec!["a.test".to_owned(), "b.test".to_owned()],
    };
    let nodes = [("a.test", true), ("b.test", false)];
    let read = agree(
        &policy,
        &nodes,
        |(label, _)| (*label).to_owned(),
        |(_, answers)| {
            let answer = if *answers { Ok(()) } else { Err("no answer".to_owned()) };
            async move { answer }
        },
        |_: &()| (),
        |_| false,
    );
    match read.await {
        Agreement::Agreed { .. } => Ok(None),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// The search of the taker's own payment from two hosts of which only the first answers "not spent": a read toward the
/// send of its refund, which a relaxing scope takes from one host. The refunds of the taker payment are counted.
fn own_search_of_one_host_and_count_refunds(refunds: &'static AtomicUsize) {
    use crate::mm2::lp_swap::one_host_followup::read_of_two_hosts;
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        MockResult::Return(Box::pin(async {
            read_of_two_hosts([Some(true), None]).await.map(|_| None)
        }))
    });
    TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
        refunds.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::ok(tx(77))))
    });
}

/// T83 with T84 (CRD ch.51 §51.6G, status note of 2026-12-19, item 3): inside the relaxing scope of
/// `recover_funds_of_swap`, the look at the maker payment of a confirmed claim keeps two agreeing hosts. With one host
/// silent, the other's "not spent" is not taken: the call answers that the state could not be determined, builds
/// nothing, and its entry has no `sent_on_one_host`. After the maker's final refund, the refund of the taker payment is
/// the one step that may take one host's answer; it does, and its entry carries the member.
#[test]
fn t83_the_look_at_a_confirmed_claim_keeps_two_hosts_and_only_the_own_refund_takes_one() {
    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain::default());
    TestCoin::search_for_swap_tx_spend_other
        .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(counterparty_look_of_one_host())));
    own_search_of_one_host_and_count_refunds(&REFUNDS);
    let (answer, entries) = attempt(&swap);
    let err = answer.unwrap_err();
    assert!(err.contains(UNDETERMINED), "{err}");
    assert!(sent_steps().is_empty() && broadcasts().is_empty(), "a claim was built");
    assert_eq!(REFUNDS.load(Ordering::SeqCst), 0);
    assert!(entries.iter().all(|entry| !entry.sent_on_one_host), "{entries:?}");
    assert_record_unchanged(&swap, &saved, dbdir);

    let (swap, saved, dbdir) = confirmed_swap();
    script(Chain {
        looks: [Look::Refunded(tx(9))].into(),
        ..Default::default()
    });
    own_search_of_one_host_and_count_refunds(&REFUNDS);
    let (answer, entries) = attempt(&swap);
    let recovered = answer.unwrap();
    assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
    assert_eq!(recovered.transaction, tx(77));
    assert_eq!(REFUNDS.load(Ordering::SeqCst), 1);
    match entries.as_slice() {
        [entry] => assert!(entry.sent_on_one_host, "{entry:?}"),
        other => panic!("expected one entry, got {other:?}"),
    }
    assert_record_unchanged(&swap, &saved, dbdir);
}

// ---- the read of the own payment before the claim is sent again (follow-up to part 2) ----

/// Where `op` is among the operations of the script.
fn position_of(op: &str) -> Option<usize> { ops().iter().position(|o| o == op) }

/// The own payment unspent, or spent by the counterparty: the claim is sent again as before, after one read of the
/// own payment made after the look and before the send.
#[test]
fn the_claim_is_sent_again_when_the_own_payment_is_unspent_or_spent_by_the_counterparty() {
    for spent in [false, true] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(false));
        script(Chain {
            looks: [Look::Nothing].into(),
            ..Default::default()
        });
        answer_own_reads(move || Ok(spent.then(|| FoundSwapTxSpend::Spent(tx(11)))));
        let recovered = recover(&swap).unwrap();
        assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
        assert_eq!(recovered.transaction, tx(1001));
        assert_eq!(sent_steps(), [None]);
        assert_eq!(own_reads(), 1, "{:?}", ops());
        assert!(position_of("look") < position_of("own"), "{:?}", ops());
        assert!(position_of("own") < position_of("send None"), "{:?}", ops());
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// The own payment refunded, with its transaction or without: the call refuses, names the refund when it is known,
/// builds and broadcasts nothing (not even the recorded bytes of a UTXO claim), and changes nothing.
#[test]
fn a_refunded_own_payment_stops_the_claim_sent_again() {
    for with_tx in [true, false] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
        mock_tx_reading();
        script(Chain {
            looks: [Look::Nothing].into(),
            ..Default::default()
        });
        answer_own_reads(move || {
            Ok(Some(match with_tx {
                true => FoundSwapTxSpend::Refunded(tx(12)),
                false => FoundSwapTxSpend::RefundedWithoutTx,
            }))
        });
        let (answer, entries) = attempt(&swap);
        let err = answer.unwrap_err();
        assert!(err.contains("The taker payment on ticker is refunded"), "{err}");
        assert!(err.contains("so no claim is sent; nothing was built"), "{err}");
        assert_eq!(err.contains(&format!("{:02x}", tx(12).tx_hash())), with_tx, "{err}");
        assert_eq!(own_reads(), 1);
        assert!(sent_steps().is_empty() && broadcasts().is_empty(), "{:?}", ops());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].broadcast, RecoveryBroadcast::None);
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// A read of the own payment that fails, or whose nodes do not agree, stops the claim as undetermined; nothing is
/// built or broadcast.
#[test]
fn an_undetermined_own_payment_read_stops_the_claim_sent_again() {
    for agreed in [true, false] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
        mock_tx_reading();
        script(Chain {
            looks: [Look::Nothing].into(),
            ..Default::default()
        });
        answer_own_reads(move || match agreed {
            true => Err("the backend did not answer".to_owned()),
            false => unsure().map(|_| None),
        });
        let err = recover(&swap).unwrap_err();
        assert!(
            err.contains("The state of the taker payment on ticker could not be determined"),
            "{err}"
        );
        assert!(
            err.contains("so no claim is sent; nothing was built, call again later or on another server"),
            "{err}"
        );
        assert_eq!(own_reads(), 1);
        assert!(sent_steps().is_empty() && broadcasts().is_empty(), "{:?}", ops());
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// The preview answers each refused row of the own read as a refusal (`would_refuse`), and sends nothing.
#[test]
fn the_preview_refuses_when_the_own_payment_is_refunded_or_unread() {
    for (row, refusal) in [
        (0, "is refunded in"),
        (1, "is refunded (the swap contract shows it"),
        (2, "could not be determined"),
    ] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
        mock_tx_reading();
        script(Chain {
            looks: [Look::Nothing].into(),
            ..Default::default()
        });
        answer_own_reads(move || match row {
            0 => Ok(Some(FoundSwapTxSpend::Refunded(tx(12)))),
            1 => Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)),
            _ => unsure().map(|_| None),
        });
        let (sends, answer) = preview(&swap);
        assert_eq!(sends, None, "a refusal, not a send: {answer:?}");
        let err = answer.unwrap_err();
        assert!(err.contains(refusal), "{err}");
        assert_eq!(own_reads(), 1);
        assert!(sent_steps().is_empty() && broadcasts().is_empty(), "{:?}", ops());
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// The bound of the call ends inside the read of the own payment: the answer names that read's stage and no
/// broadcast, and nothing is built or broadcast.
#[test]
fn an_outer_bound_shorter_than_the_own_read_ends_with_nothing_built() {
    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
    mock_tx_reading();
    script(Chain {
        looks: [Look::Nothing].into(),
        ..Default::default()
    });
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        with_chain(|c| c.ops.push("own".to_owned()));
        MockResult::Return(Box::pin(futures::future::pending()))
    });
    let stages = Arc::new(RecoveryStages::for_legacy(Vec::new()));
    let err = block_on(swap.recover_funds_traced(std::time::Duration::from_millis(300), stages)).unwrap_err();
    assert!(err.contains("did not finish within"), "{err}");
    assert!(
        err.contains("searching for a spend of the payment\" on coin ticker"),
        "{err}"
    );
    assert!(!err.contains("may already have been broadcast"), "{err}");
    assert_eq!(own_reads(), 1);
    assert!(sent_steps().is_empty() && broadcasts().is_empty(), "{:?}", ops());
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// The rows of the re-check other than the claim sent again make no read of the taker payment of their own: the claim
/// found, an undetermined look and an unconfirmed refund refuse without it; the maker's final refund reads the taker
/// payment once, in the refund path that follows as before.
#[test]
fn rows_other_than_the_claim_sent_again_make_no_own_payment_read() {
    let refusals: Vec<(bool, Chain)> = vec![
        (false, Chain {
            looks: [Look::Spent(tx(5))].into(),
            ..Default::default()
        }),
        (false, Chain {
            looks: [Look::Unanswered].into(),
            ..Default::default()
        }),
        (true, Chain {
            looks: [Look::Refunded(tx(9))].into(),
            reads: [pending()].into(),
            ..Default::default()
        }),
    ];
    for (utxo, chain) in refusals {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        script(chain);
        assert!(recover(&swap).is_err());
        assert_eq!(own_reads(), 0, "{:?}", ops());
        assert_record_unchanged(&swap, &saved, dbdir);
    }

    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(false));
    script(Chain {
        looks: [Look::Refunded(tx(9))].into(),
        ..Default::default()
    });
    count_refunds(&REFUNDS, None);
    let recovered = recover(&swap).unwrap();
    assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
    assert_eq!(own_reads(), 1, "the refund path's own read only: {:?}", ops());
    assert_record_unchanged(&swap, &saved, dbdir);
}

/// The reads of the own taker payment from two hosts of which only the first answers "not spent", as a coin makes
/// them: a "not spent" leads toward the send of the refund, so a relaxing scope would take it from one host. Each read
/// is noted as "own" among the operations of the script.
fn own_reads_of_one_host() {
    use crate::mm2::lp_swap::one_host_followup::read_of_two_hosts;
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        with_chain(|c| c.ops.push("own".to_owned()));
        MockResult::Return(Box::pin(async {
            read_of_two_hosts([Some(true), None]).await.map(|_| None)
        }))
    });
}

/// T83 (CRD ch.51 §51.6M, status note "A refund sent on one host's answer", item 3): inside the relaxing scope of
/// `recover_funds_of_swap`, the read of the taker payment before the claim is sent again is a read of a claim step and
/// keeps two agreeing hosts. With one host silent, the other's "not spent" is not taken: the call answers that the
/// state could not be determined, builds, broadcasts and refunds nothing, and its entry has no `sent_on_one_host`.
#[test]
fn t83_the_own_payment_read_before_a_claim_sent_again_keeps_two_hosts() {
    static REFUNDS: AtomicUsize = AtomicUsize::new(0);
    for utxo in [false, true] {
        let (swap, saved, dbdir) = confirmed_swap();
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        mock_tx_reading();
        script(Chain {
            looks: [Look::Nothing].into(),
            ..Default::default()
        });
        count_refunds(&REFUNDS, None);
        own_reads_of_one_host();
        let (answer, entries) = attempt(&swap);
        let err = answer.unwrap_err();
        assert!(
            err.contains("The state of the taker payment on ticker could not be determined"),
            "{err}"
        );
        assert!(err.contains("so no claim is sent; nothing was built"), "{err}");
        assert_eq!(own_reads(), 1, "{:?}", ops());
        assert!(sent_steps().is_empty() && broadcasts().is_empty(), "{:?}", ops());
        assert_eq!(REFUNDS.load(Ordering::SeqCst), 0);
        assert!(entries.iter().all(|entry| !entry.sent_on_one_host), "{entries:?}");
        assert_record_unchanged(&swap, &saved, dbdir);
    }
}

/// CRD ch.51 T92 (§51.6M, status note of 2026-12-30, items 1 and 3; mutation s6): recorded bytes that the servers
/// refuse for their signature type write the line of the step "claim broadcast" at each call, with no part of the
/// server's text, and the call goes on to a new claim as before. A refusal of no group writes no line.
#[test]
fn t92_recorded_bytes_refused_for_their_signatures_are_named_at_each_call() {
    use crate::mm2::lp_swap::signature_refusal::take_refused_signature_lines;
    use coins::utxo::utxo_common::SignatureRefusal;

    let (swap, saved, dbdir) = confirmed_swap();
    TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
    mock_tx_reading();
    let line = format!(
        "Swap {} (taker claim broadcast, ticker): {}",
        id_for_log(&swap.uuid),
        SignatureRefusal::SignatureType.phrase("ticker")
    );
    take_refused_signature_lines();
    for (refusal, named) in [
        ("node.example:50002: new-style-sig-fork-id (code 16)", true),
        ("node.example:50002: OLD-STYLE-SIG-FORK-ID (code 16)", true),
        ("node.example:50002: bad-txns-in-belowout (code 16)", false),
    ] {
        script(Chain {
            looks: [Look::Nothing].into(),
            broadcast_refusal: Some(refusal.to_owned()),
            ..Default::default()
        });
        let recovered = recover(&swap).unwrap();
        assert_eq!(recovered.transaction, tx(1001));
        assert_eq!(broadcasts(), [recorded_claim().tx_hex()]);
        assert_eq!(sent_steps(), [None]);
        let lines = take_refused_signature_lines();
        match named {
            true => {
                assert!(lines == [line.clone()], "the call does not write the line once");
                for part in ["node.example", "50002", "sig-fork-id", "code 16"] {
                    assert!(!lines[0].contains(part), "the line holds a part of the server text");
                }
            },
            false => assert!(lines.is_empty(), "a refusal of no group is named"),
        }
    }
    assert_record_unchanged(&swap, &saved, dbdir);
}
