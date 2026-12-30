//! The claim stages of a legacy taker over whole runs (CRD ch.51 §51.6L, §51.6M): a saved swap whose taker payment the
//! maker has spent runs from its record with a scripted chain and a scripted clock, its events are saved as the run
//! loop saves them, and a restart loads the record again. No test waits for a pause of a stage.
//!
//! The stub coin stands for every family: a coin whose claim is a UTXO transaction (the UTXO coins, QRC20, the
//! transparent side of a shielded coin), a coin that has the read of a kept transaction (EVM), and a coin with neither
//! (Tendermint, TRON).

use super::taker_swap_tests::ch51_claim_confirm::{attempt_line, no_tx_error};
use super::taker_swap_tests::SAVED_WITH_TAKER_COIN_HTLC_PUB;
use super::*;
use crate::mm2::lp_swap::claim_retry::ClaimRetry;
use crate::mm2::lp_swap::kept_send_follow::resend_cases::{GONE, TAKEN};
use crate::mm2::lp_swap::kept_send_follow::scripted as followed;
use crate::mm2::lp_swap::kept_send_follow::{ask_again, NONCE_TAKEN, NO_NODE_HELD_IT, STATE_NOT_READ};
use crate::mm2::lp_swap::legacy_claim_wait::scripted::{advance, clock, failed, hash_of, ident, kept, lines_at, ops,
                                                       pacing, pending, script, start_clock, times_of, tx, with_chain,
                                                       Chain, Look, ThenGate, ThenRead, SECRET};
use crate::mm2::lp_swap::legacy_claim_wait::ClaimWaitPacing;
use crate::mm2::lp_swap::recovery_record::{load_attempts, record_run_send_failure, record_taker_claim_failure,
                                           RecoveryEntry, RecoveryOrigin};
use crate::mm2::lp_swap::{my_swap_file_path, my_swaps_dir};
use coins::swap_evidence::{send_stopped_before_signing_text, undetermined, FAILED_SEND_NONCE_UNUSED};
use coins::{CanRefundHtlc, FoundSwapTxSpend, MarketCoinOps, MmCoin, PaymentRebroadcast, SwapOps, TestCoin,
            TransactionEnum, TransactionErr};
use common::block_on;
use crypto::privkey::key_pair_from_seed;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::*;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[path = "one_host_followup_tests.rs"] mod one_host;
#[path = "claim_fee_raise_taker_tests.rs"] mod raise;
#[path = "reopen_finished_tests.rs"] mod reopen;
#[path = "taker_claim_request_tests.rs"] mod requests;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const SEND: &str = "send None";
/// The spend and the refund that the looks of these tests find.
const SPENT_BY: u32 = 70;
const REFUND: u32 = 71;

/// A kept transaction that a node holds at every ask.
const HELD: followed::Coin = followed::Coin {
    then: followed::Read::Held,
    ..followed::COIN
};
/// A kept transaction whose state is never read with the agreement of the nodes.
const UNREADABLE: followed::Coin = followed::Coin {
    then: followed::Read::Undetermined,
    ..followed::COIN
};
/// A kept transaction that no node holds and whose nonce is unused.
const NOT_TAKEN: followed::Coin = followed::Coin {
    then: followed::Read::NotTaken,
    ..followed::COIN
};

/// The pace of a run: the scripted clock moves through every pause of a stage.
fn scripted_pace() -> ClaimWaitPacing {
    ClaimWaitPacing {
        read_retry_secs: 15.,
        ..pacing()
    }
}

/// A node whose only swap is a taker swap that holds the maker's spend of the taker payment.
struct Node {
    uuid: Uuid,
    dir: std::path::PathBuf,
    ctx: MmArc,
}

impl Drop for Node {
    fn drop(&mut self) { std::fs::remove_dir_all(&self.dir).ok(); }
}

fn context(dir: &std::path::Path) -> MmArc {
    let ctx = MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762, "dbdir": dir.to_string_lossy() }))
        .with_secp256k1_key_pair(key_pair_from_seed("taker of the claim runs").unwrap())
        .into_mm_arc();
    let (tx_sender, rx) = futures::channel::mpsc::channel(1_000);
    crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&ctx);
    Box::leak(Box::new(rx));
    ctx
}

impl Node {
    /// `lock` is the lock time of the maker payment. The maker's spend of the taker payment is in the chain.
    fn new(lock: u64) -> Node {
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::tx_enum_from_bytes.mock_safe(|_, bytes| {
            // The lock time of a scripted transaction is its number; it is the last four bytes.
            let number = bytes.len().checked_sub(4).map(|at| {
                let mut last = [0; 4];
                last.copy_from_slice(&bytes[at..]);
                u32::from_le_bytes(last)
            });
            let read = number.map(tx).filter(|read| read.tx_hex() == bytes);
            MockResult::Return(read.ok_or_else(|| "not a transaction of the script".to_owned()))
        });
        own_payment(|| Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY)))));

        let uuid = Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("kdf-taker-claim-{uuid}"));
        let ctx = context(&dir);
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
        // Up to the validated maker payment.
        saved.events.truncate(6);
        saved.uuid = uuid;
        for event in saved.events.iter_mut() {
            match &mut event.event {
                TakerSwapEvent::Started(data) => {
                    data.uuid = uuid;
                    data.my_persistent_pub = H264::from(&**ctx.secp256k1_key_pair().public()).into();
                },
                TakerSwapEvent::Negotiated(data) => {
                    data.maker_payment_locktime = lock;
                    data.secret_hash = crypto::secret_hash_algo::SecretHashAlgo::DHASH160
                        .hash_secret(&SECRET)
                        .into();
                },
                _ => (),
            }
        }
        let spent = TakerPaymentSpentData {
            transaction: ident(&tx(SPENT_BY)),
            secret: H256Json::from(SECRET.as_slice()),
        };
        for event in [
            TakerSwapEvent::TakerPaymentSent(ident(&tx(SPENT_BY - 1))),
            TakerSwapEvent::TakerPaymentSpent(spent),
        ] {
            saved.events.push(TakerSavedEvent { timestamp: 0, event });
        }
        block_on(SavedSwap::Taker(saved).save_to_db(&ctx)).unwrap();
        Node { uuid, dir, ctx }
    }

    /// The record after the event `event` was saved.
    fn after(self, event: TakerSwapEvent) -> Node {
        let mut saved = self.record();
        saved.events.push(TakerSavedEvent { timestamp: 0, event });
        block_on(SavedSwap::Taker(saved).save_to_db(&self.ctx)).unwrap();
        self
    }

    /// The claim stage without a restart: the maker's spend was found a moment ago.
    fn run(&self, follow: KeptSendPacing) -> Vec<TakerSwapEvent> {
        let (swap, command) = self.load();
        drive(&swap, command, follow)
    }

    /// The swap restored by a new start of the node.
    fn restart(&mut self, follow: KeptSendPacing) -> Vec<TakerSwapEvent> {
        self.ctx = context(&self.dir);
        let (swap, command) = self.load();
        swap.note_kick_start_command(&command);
        drive(&swap, command, follow)
    }

    fn load(&self) -> (TakerSwap, TakerSwapCommand) {
        let coin = || MmCoinEnum::Test(TestCoin::default());
        let (swap, command) = TakerSwap::load_from_saved(self.ctx.clone(), coin(), coin(), self.record()).unwrap();
        (
            swap,
            command.expect("the record of a swap that is not finished has a next step"),
        )
    }

    fn record(&self) -> TakerSavedSwap {
        match block_on(SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid)) {
            Ok(Some(SavedSwap::Taker(saved))) => saved,
            _ => panic!("the node has no taker record"),
        }
    }

    fn file(&self) -> Vec<u8> { std::fs::read(my_swap_file_path(&self.ctx, &self.uuid)).unwrap() }

    fn file_of_the_recovery_record(&self) -> std::path::PathBuf {
        self.ctx
            .dbdir()
            .join("SWAPS")
            .join("RECOVERY")
            .join(format!("{}.json", self.uuid))
    }

    fn entries(&self) -> Vec<RecoveryEntry> { block_on(load_attempts(&self.ctx, &self.uuid)).unwrap() }

    /// Adds the entry of a claim `claim` that an earlier run could not send.
    fn with_failed_claim(self, claim: &TransactionEnum) -> Node {
        let text = "the node did not answer";
        block_on(record_taker_claim_failure(
            &self.ctx,
            &self.uuid,
            "ticker",
            Some(claim.clone()),
            text,
        ));
        self
    }
}

/// What the search of the taker coin for a spend of the taker's own payment answers.
fn own_payment(answer: fn() -> Result<Option<FoundSwapTxSpend>, String>) {
    TestCoin::search_for_swap_tx_spend_my
        .mock_safe(move |_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(answer()))));
}

/// One answer of the search of the taker coin for a spend of the taker's own payment.
type OwnAnswer = fn() -> Result<Option<FoundSwapTxSpend>, String>;

/// The answers of the looks at the taker payment, in order; the last one is given again and again. The answer is the
/// number of looks so far.
fn own_payment_in_order(answers: Vec<OwnAnswer>) -> Rc<std::cell::Cell<usize>> {
    let looks = Rc::new(std::cell::Cell::new(0));
    let counted = looks.clone();
    TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
        let made = counted.get();
        counted.set(made + 1);
        let answer = answers[made.min(answers.len() - 1)];
        MockResult::Return(Box::pin(futures::future::ready(answer())))
    });
    looks
}

/// The taker's refund of its payment that the stub coin sends.
const MY_REFUND: u32 = 72;

/// Each refund of the taker payment is the transaction [`MY_REFUND`]. The answer is the number of refunds sent so far.
fn refunds_of_the_taker_payment() -> Rc<std::cell::Cell<usize>> {
    let sends = Rc::new(std::cell::Cell::new(0));
    let counted = sends.clone();
    TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
        counted.set(counted.get() + 1);
        MockResult::Return(Box::new(futures01::future::ok(tx(MY_REFUND))))
    });
    sends
}

/// The waits of the refund stage in these tests: no wait of note, and the scripted clock.
fn refund_pace() -> RefundPacing {
    RefundPacing {
        non_final_retry_secs: 0.001,
        max_wait_step_secs: 0.001,
        min_wait_step_secs: 0.,
        chain_look_interval_secs: 0.,
        chain_look_timeout_secs: 5.,
        now_secs: clock,
    }
}

fn utxo_coin() { TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true)); }

/// Runs the stages from `command` as the run loop does: every event is saved, then applied. The answer is the events
/// of the run; it ends at the finish, or when the node is stopping.
fn drive(swap: &TakerSwap, command: TakerSwapCommand, follow: KeptSendPacing) -> Vec<TakerSwapEvent> {
    block_on(drive_at(swap, command, follow, scripted_pace()))
}

/// What a stage of the run returns.
type StageAnswer = Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String>;

/// The refund stage of `swap` with the waits of these tests. Built on the heap in a function of its own, so that the
/// frame of [`drive_at`], which a test polls on its stack, holds no second refund stage.
fn refund_stage_of(swap: &TakerSwap) -> futures::future::LocalBoxFuture<'_, StageAnswer> {
    swap.refund_stage(refund_pace()).boxed_local()
}

/// [`drive`] with the pace of the stages given.
async fn drive_at(
    swap: &TakerSwap,
    mut command: TakerSwapCommand,
    follow: KeptSendPacing,
    pace: ClaimWaitPacing,
) -> Vec<TakerSwapEvent> {
    let mut all = Vec::new();
    loop {
        let (next, events) = match command {
            TakerSwapCommand::SpendMakerPayment => swap.spend_maker_payment_following(pace, follow).await,
            TakerSwapCommand::SpendMakerPaymentAfterFailedSend => {
                swap.spend_maker_payment_after_failed_send(pace, follow).await
            },
            TakerSwapCommand::ConfirmMakerPaymentSpend => swap.confirm_maker_payment_spend(pace, follow).await,
            TakerSwapCommand::RefundTakerPayment => refund_stage_of(swap).await,
            other => swap.handle_command(other).await,
        }
        .unwrap();
        for event in events {
            let saved = TakerSavedEvent {
                timestamp: 0,
                event: event.clone(),
            };
            save_my_taker_swap_event(&swap.ctx, swap, saved).await.unwrap();
            swap.apply_event(event.clone());
            all.push(event);
        }
        match next {
            Some(next) if !swap.ctx.is_stopping() => command = next,
            Some(_) => return all,
            None => return all,
        }
    }
}

/// The events of a run whose claim was recorded and confirmed.
fn claimed_by(claim: u32) -> [TakerSwapEvent; 3] {
    [
        TakerSwapEvent::MakerPaymentSpent(ident(&tx(claim))),
        TakerSwapEvent::MakerPaymentSpendConfirmed,
        TakerSwapEvent::Finished,
    ]
}

/// A run ended by the maker's refund, and the text of its failure event.
fn refunded_text(events: &[TakerSwapEvent]) -> String {
    match events {
        [TakerSwapEvent::MakerPaymentSpendFailed(err), TakerSwapEvent::Finished]
        | [TakerSwapEvent::MakerPaymentSpendConfirmFailed(err), TakerSwapEvent::Finished] => err.error.clone(),
        other => panic!("the run did not end with one failure event and the finish: {other:?}"),
    }
}

/// The answer of a read: confirmed for each of `confirmed`, else not confirmed.
fn confirms(confirmed: &'static [u32]) -> Option<ThenRead> {
    Some(Box::new(|_, bytes| {
        match confirmed.iter().any(|claim| tx(*claim).tx_hex() == bytes) {
            true => Ok(()),
            false => pending(),
        }
    }))
}

/// How many times each send came after the one before it.
fn pauses(times: &[u64]) -> Vec<u64> { times.windows(2).map(|pair| pair[1] - pair[0]).collect() }

/// The state of the tries in the file `path` of a record, read from inside a running stage.
fn tries_in(path: &std::path::Path) -> Option<ClaimRetry> {
    let record: Json = json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    record
        .get("claim_retry")
        .map(|retry| json::from_value(retry.clone()).unwrap())
}

/// The warning about a look at the maker payment without an agreed answer after which nothing is sent.
fn waiting_line(node: &Node) -> String {
    format!(
        "Swap {}: the state of the maker payment on ticker could not be determined (no two nodes agreed, or the \
         trusted node did not answer), the step waits and reads again; add a server on a second host to the coin's \
         node list or set `swap_evidence_node`",
        node.uuid
    )
}

/// The warnings of that kind so far.
fn waiting_lines() -> Vec<String> {
    let mut lines = lines_at(Level::Warn);
    lines.retain(|line| line.contains("could not be determined"));
    lines
}

fn no_claim_retry(node: &Node) {
    assert!(
        node.record().claim_retry.is_none(),
        "the record holds the state of tries"
    );
}

// ---- the loop of the send stage ----

/// The claim of the seventh try is taken: one claim event, a successful swap, and the state of the tries is in the
/// record from the third failed try on and gone when the claim is recorded.
#[test]
fn a_claim_taken_at_the_seventh_try_makes_the_swap_a_success() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let shown = Rc::new(RefCell::new(Vec::new()));
    let seen = shown.clone();
    let path = my_swap_file_path(&node.ctx, &node.uuid);
    script(Chain {
        sends: (1..7).map(|n| kept(tx(n))).chain([Ok(tx(7))]).collect(),
        then_look: Some(Box::new(move |now| {
            if let Some(retry) = tries_in(&path) {
                assert_eq!(
                    retry.next_try_at, now,
                    "the shown next try is not the time of the next look"
                );
                seen.borrow_mut().push(retry);
            }
            Look::Nothing
        })),
        then_read: confirms(&[7]),
        ..Default::default()
    });
    let events = node.run(followed::QUICK);
    assert_eq!(events, claimed_by(7));
    let times = times_of(SEND);
    assert_eq!(times[0], entered);
    assert_eq!(pauses(&times), [15, 15, MINUTE, 2 * MINUTE, 5 * MINUTE, 10 * MINUTE]);

    let shown = shown.borrow();
    let attempts: Vec<u32> = shown.iter().map(|retry| retry.attempts).collect();
    assert_eq!(attempts, [3, 4, 5, 6]);
    for (retry, at) in shown.iter().zip(&times[2..]) {
        assert_eq!((retry.first_failed_at, retry.last_tried_at), (entered, *at));
        assert_eq!(
            retry.last_error,
            "the send ended with an error after the claim was signed"
        );
    }
    let record = node.record();
    assert_eq!(record.is_success(), Ok(true));
    no_claim_retry(&node);
    let claims = record
        .events
        .iter()
        .filter(|saved| matches!(saved.event, TakerSwapEvent::MakerPaymentSpent(_)));
    assert_eq!(claims.count(), 1);
}

/// The maker's refund has its confirmation when a look between two tries finds it: the failure event, the finish, and
/// nothing is sent after it. The state of the tries is in the record until then and gone with the failure event.
#[test]
fn a_confirmed_refund_between_two_tries_ends_the_swap_as_failed() {
    utxo_coin();
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let path = my_swap_file_path(&node.ctx, &node.uuid);
    script(Chain {
        then_send: Some(Box::new(|_, number| kept(tx(number)))),
        then_look: Some(Box::new(move |now| match now >= entered + 4 * MINUTE {
            true => {
                assert_eq!(tries_in(&path).map(|retry| retry.attempts), Some(5));
                Look::Refunded(tx(REFUND))
            },
            false => Look::Nothing,
        })),
        then_read: confirms(&[REFUND]),
        ..Default::default()
    });
    let events = node.run(followed::QUICK);
    assert_eq!(
        refunded_text(&events),
        format!(
            "The maker refunded its ticker payment in {}; the maker payment cannot be claimed",
            hash_of(&tx(REFUND))
        )
    );
    assert_eq!(times_of(SEND).len(), 5);
    assert_eq!(ops()[ops().len() - 3..], [SEND, "look", "read"]);
    assert_eq!(node.record().is_success(), Ok(false));
    no_claim_retry(&node);
}

/// A refund without a confirmation neither ends the stage nor lets anything be sent; the payment is looked at again
/// within five minutes, and when the refund is gone the claim is sent and the swap is a success.
#[test]
fn a_refund_that_is_not_confirmed_and_drops_out_does_not_end_the_stage() {
    utxo_coin();
    let entered = start_clock();
    let node = Node::new(entered - HOUR);
    let gone_at = entered + 3 * HOUR;
    script(Chain {
        sends: [Err(no_tx_error()), Ok(tx(2))].into(),
        then_look: Some(Box::new(move |now| match now < gone_at {
            true => Look::Refunded(tx(REFUND)),
            false => Look::Nothing,
        })),
        then_read: confirms(&[2]),
        ..Default::default()
    });
    let events = node.run(followed::QUICK);
    assert_eq!(events, claimed_by(2));
    assert_eq!(node.record().is_success(), Ok(true));
    let sends = times_of(SEND);
    assert_eq!(sends.len(), 2);
    assert!(sends[1] >= gone_at);
    let looks = times_of("look");
    assert!(looks.len() > 30 && pauses(&looks).iter().all(|pause| (15..=5 * MINUTE).contains(pause)));
    let refund_lines: Vec<String> = lines_at(Level::Info)
        .into_iter()
        .filter(|line| line.contains("the maker's refund"))
        .collect();
    assert_eq!(refund_lines, [format!(
        "Swap {}: the maker's refund {} of its ticker payment is not confirmed; nothing is sent, and the payment is \
         looked at again",
        node.uuid,
        hash_of(&tx(REFUND))
    )]);
}

/// Each stage asks the refund for one confirmation within a short limit, and only on a coin whose look can see a
/// transaction that is not in the chain yet.
#[test]
fn the_refund_of_a_coin_that_reads_the_state_of_the_chain_needs_no_further_read() {
    for utxo in [true, false] {
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        let entered = start_clock();
        let node = Node::new(entered + HOUR);
        script(Chain {
            sends: [Err(no_tx_error())].into(),
            looks: [Look::Refunded(tx(REFUND))].into(),
            then_read: confirms(&[REFUND]),
            ..Default::default()
        });
        refunded_text(&node.run(followed::QUICK));
        let reads = with_chain(|c| c.read_args.clone());
        match utxo {
            true => {
                let (bytes, confirmations, nota, until, _) = reads[0].clone();
                assert_eq!((bytes, confirmations, nota), (tx(REFUND).tx_hex(), 1, false));
                assert_eq!(until, clock() + MINUTE);
            },
            false => assert!(reads.is_empty()),
        }
    }
}

/// The text of the failure event of a run ended by the maker's refund; a refund stage may follow it.
fn failure_text(events: &[TakerSwapEvent]) -> String {
    match events.first() {
        Some(TakerSwapEvent::MakerPaymentSpendFailed(err))
        | Some(TakerSwapEvent::MakerPaymentSpendConfirmFailed(err)) => err.error.clone(),
        other => panic!("the run did not begin with a failure event: {other:?}"),
    }
}

/// The text of either stage says when the taker payment is unspent, with the agreement of the taker coin, and names
/// no call for it; without that agreement it says nothing. An unspent payment, and a look without an answer, lead into
/// the refund stage, whose own look here finds the payment unspent or spent.
#[test]
fn the_failure_text_says_when_the_taker_payment_is_unspent() {
    let cases: [(Vec<OwnAnswer>, &str); 3] = [
        (vec![|| Ok(None)], "; the ticker taker payment is unspent"),
        (vec![|| Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY))))], ""),
        (
            vec![|| Err("no answer of node.example:443".to_owned()), || {
                Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY))))
            }],
            "",
        ),
    ];
    refunds_of_the_taker_payment();
    for (answers, clause) in cases {
        let refund = hash_of(&tx(REFUND));
        start_clock();
        let node = Node::new(clock());
        own_payment_in_order(answers.clone());
        script(Chain {
            sends: [Err(no_tx_error())].into(),
            looks: [Look::Refunded(tx(REFUND))].into(),
            ..Default::default()
        });
        assert_eq!(
            failure_text(&node.run(followed::QUICK)),
            format!("The maker refunded its ticker payment in {refund}; the maker payment cannot be claimed{clause}")
        );

        let node = Node::new(clock()).after(TakerSwapEvent::MakerPaymentSpent(ident(&tx(1))));
        own_payment_in_order(answers);
        script(Chain {
            reads_last: true,
            looks: [Look::Refunded(tx(REFUND))].into(),
            ..Default::default()
        });
        assert_eq!(
            failure_text(&node.run(followed::QUICK)),
            format!(
                "Own claim was broadcast but its confirmation could not be read: the ticker claim {} is not confirmed \
                 and the maker refunded its payment in {refund}{clause}",
                hash_of(&tx(1))
            )
        );
    }
}

/// Six hours in which no look has an agreed answer: a coin whose claim is a UTXO transaction sends at the pauses of
/// the tries, every other coin sends nothing until the answer is there, and one warning says why.
#[test]
fn hours_without_an_agreed_answer() {
    for utxo in [true, false] {
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        let entered = start_clock();
        let node = Node::new(entered + 100 * HOUR);
        let answered_at = entered + 6 * HOUR;
        script(Chain {
            then_look: Some(Box::new(move |now| match now < answered_at {
                true => Look::Unanswered,
                false => Look::Nothing,
            })),
            then_send: Some(Box::new(move |now, number| match now < answered_at {
                true => Err(no_tx_error()),
                false => Ok(tx(number)),
            })),
            then_read: Some(Box::new(|_, _| Ok(()))),
            ..Default::default()
        });
        let events = node.run(followed::QUICK);
        assert_eq!(node.record().is_success(), Ok(true));
        let (sends, looks) = (times_of(SEND), times_of("look"));
        assert_eq!(events, claimed_by(sends.len() as u32));
        assert_eq!(waiting_lines(), if utxo { vec![] } else { vec![waiting_line(&node)] });
        if utxo {
            assert_eq!(sends[1..], looks, "a look was not followed by a send");
            let pauses = pauses(&sends);
            assert_eq!(pauses[..6], [15, 15, MINUTE, 2 * MINUTE, 5 * MINUTE, 10 * MINUTE]);
            assert!(pauses[6..].iter().all(|pause| *pause == 15 * MINUTE));
        } else {
            assert_eq!(sends.len(), 2);
            assert!(sends[1] >= answered_at);
            let pauses = pauses(&looks);
            assert!(pauses[..20].iter().all(|pause| *pause == 30));
            assert_eq!(pauses[20..24], [MINUTE, 2 * MINUTE, 5 * MINUTE, 10 * MINUTE]);
            assert!(pauses[24..].iter().all(|pause| *pause == 15 * MINUTE));
        }
    }
}

/// A stop of the node while the stage waits for its fourth try, and the next start: a look comes first, then the
/// send; the count of the tries goes on from the record. When no look has an agreed answer, a coin whose claim is not
/// a UTXO transaction makes exactly one send.
#[test]
fn a_restart_looks_first_and_goes_on_counting() {
    for answered in [true, false] {
        let entered = start_clock();
        let mut node = Node::new(entered + 100 * HOUR);
        let ctx = node.ctx.clone();
        script(Chain {
            then_send: Some(Box::new(|_, number| kept(tx(number)))),
            looks: [Look::Nothing, Look::Nothing].into(),
            then_look: Some(Box::new(move |_| {
                ctx.stop().unwrap();
                Look::Nothing
            })),
            ..Default::default()
        });
        assert!(node.run(followed::QUICK).is_empty(), "a stopped stage saved an event");
        assert_eq!(times_of(SEND).len(), 3);
        let retry = node
            .record()
            .claim_retry
            .expect("the record holds the state of the tries");
        assert_eq!((retry.attempts, retry.first_failed_at), (3, entered));

        advance(HOUR);
        let restarted = clock();
        let answered_at = restarted + 2 * HOUR;
        script(Chain {
            sends: [kept(tx(14)), Ok(tx(15))].into(),
            then_look: Some(Box::new(move |now| match answered || now >= answered_at {
                true => Look::Nothing,
                false => Look::Unanswered,
            })),
            then_read: confirms(&[15]),
            ..Default::default()
        });
        let shown = Rc::new(RefCell::new(None));
        if !answered {
            // The state after the one send of the restart, read at the end of the time without an answer.
            let (seen, path) = (shown.clone(), my_swap_file_path(&node.ctx, &node.uuid));
            with_chain(|c| {
                c.then_look = Some(Box::new(move |now| {
                    if now < answered_at {
                        return Look::Unanswered;
                    }
                    *seen.borrow_mut() = tries_in(&path);
                    Look::Nothing
                }))
            });
        }
        assert_eq!(node.restart(followed::QUICK), claimed_by(15));
        assert_eq!(ops()[..2], ["look", SEND]);
        let sends = times_of(SEND);
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0], restarted);
        assert_eq!(
            lines_at(Level::Warn)[0],
            format!(
            "Swap {}: sending the claim of the ticker maker payment failed, try 4; the node keeps trying until the \
             claim is in or the maker's refund is confirmed",
            node.uuid
        )
        );
        match answered {
            true => assert_eq!(sends[1], restarted + 2 * MINUTE),
            false => {
                assert!(sends[1] >= answered_at);
                let retry = shown.borrow().clone().expect("the record holds the state of the tries");
                assert_eq!((retry.attempts, retry.first_failed_at), (4, entered));
            },
        }
        no_claim_retry(&node);
    }
}

/// A record that ends with the failed claim of an earlier build and has no finish: a look first, then the tries. The
/// swap gets its claim and still counts as failed.
#[test]
fn a_record_that_ends_with_a_failed_claim_looks_first_and_goes_on() {
    let entered = start_clock();
    let failed_event = TakerSwapEvent::MakerPaymentSpendFailed("the send failed".into());
    let mut node = Node::new(entered + 100 * HOUR).after(failed_event);
    script(Chain {
        sends: (1..5).map(|n| kept(tx(n))).chain([Ok(tx(5))]).collect(),
        then_read: confirms(&[5]),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), claimed_by(5));
    assert_eq!(ops()[..2], ["look", SEND]);
    assert_eq!(pauses(&times_of(SEND)), [15, 15, MINUTE, 2 * MINUTE]);
    assert_eq!(node.record().is_success(), Ok(false));
}

/// A send that signed nothing because the node is stopping is not a try: no event, no state of tries, and the record
/// stays as it was. The next step is the same stage. The same holds for a new claim of the confirm stage.
#[test]
fn a_send_that_signed_nothing_at_the_stop_leaves_the_record_unchanged() {
    let stopped = || Err(TransactionErr::Plain(send_stopped_before_signing_text("ticker")));
    start_clock();
    let node = Node::new(clock() + 100 * HOUR);
    let before = node.file();
    let (swap, _) = node.load();
    script(Chain {
        sends: [stopped()].into(),
        ..Default::default()
    });
    let (next, events) = block_on(swap.spend_maker_payment_following(scripted_pace(), followed::QUICK)).unwrap();
    assert!(matches!(next, Some(TakerSwapCommand::SpendMakerPayment)));
    assert!(events.is_empty());
    assert!(lines_at(Level::Warn).is_empty());
    assert!(node.file() == before, "the record changed");

    let node = Node::new(clock() + 100 * HOUR).after(TakerSwapEvent::MakerPaymentSpent(ident(&tx(1))));
    let before = node.file();
    let (swap, _) = node.load();
    followed::coin_answers(GONE, &tx(1));
    script(Chain {
        sends: [stopped()].into(),
        reads_last: true,
        ..Default::default()
    });
    let (next, events) = block_on(swap.confirm_maker_payment_spend(scripted_pace(), followed::QUICK)).unwrap();
    assert!(matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)));
    assert!(events.is_empty());
    assert_eq!(times_of(SEND).len(), 1);
    assert!(node.file() == before, "the record changed");
    assert!(node.entries().is_empty());
}

/// A stop during a pause ends the stage within two seconds, with the stage itself as the next step and the record as
/// it was. This test runs on the real clock with the waits of a running node.
#[test]
fn a_stop_during_a_pause_ends_the_stage_at_once() {
    let claimed = TakerSwapEvent::MakerPaymentSpent(ident(&tx(1)));
    for confirm in [false, true] {
        start_clock();
        let mut node = Node::new(clock() + 100 * HOUR);
        if confirm {
            node = node.after(claimed.clone());
        }
        let before = node.file();
        let (swap, _) = node.load();
        script(Chain {
            then_send: Some(Box::new(|_, _| Err(no_tx_error()))),
            ..Default::default()
        });
        let ctx = node.ctx.clone();
        let stopped = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1_300));
            let at = Instant::now();
            ctx.stop().unwrap();
            at
        });
        let (next, events) = match confirm {
            false => block_on(swap.spend_maker_payment_following(CLAIM_WAIT_PACING, KEPT_SEND_PACING)),
            true => block_on(swap.confirm_maker_payment_spend(CLAIM_WAIT_PACING, KEPT_SEND_PACING)),
        }
        .unwrap();
        let took = stopped.join().unwrap().elapsed();
        assert!(took < Duration::from_secs(2), "the stage ended {took:?} after the stop");
        match confirm {
            false => assert!(matches!(next, Some(TakerSwapCommand::SpendMakerPayment))),
            true => assert!(matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend))),
        }
        assert!(events.is_empty());
        assert!(node.file() == before, "the record changed");
    }
}

// ---- the kept claim of a coin that has the read of a kept transaction ----

/// A claim that is kept by the first try or by the fourth one, and what each end of its wait leads to.
#[test]
fn each_end_of_the_wait_for_a_kept_claim_after_a_quick_and_a_later_try() {
    struct Row {
        name: &'static str,
        coin: followed::Coin,
        kind: Option<coins::FailedBroadcastKind>,
        follow: KeptSendPacing,
        /// The claim counts as sent.
        held: bool,
        /// The entry of the failed send ends with this phrase.
        phrase: Option<&'static str>,
        /// The claim is asked about again before the send after a later try.
        asked_again: bool,
    }
    let rows = [
        Row {
            name: "held",
            coin: HELD,
            kind: None,
            follow: followed::QUICK,
            held: true,
            phrase: None,
            asked_again: false,
        },
        Row {
            name: "the nonce is used",
            coin: GONE,
            kind: None,
            follow: followed::QUICK,
            held: false,
            phrase: None,
            asked_again: false,
        },
        Row {
            name: "the nonce is taken",
            coin: TAKEN,
            kind: None,
            follow: followed::QUICK,
            held: false,
            phrase: Some(NONCE_TAKEN),
            asked_again: false,
        },
        Row {
            name: "every node refused it",
            coin: NOT_TAKEN,
            kind: Some(coins::FailedBroadcastKind::EveryNodeRefused),
            follow: followed::PAST_THE_REBROADCAST_BOUND,
            held: false,
            phrase: None,
            asked_again: true,
        },
        Row {
            name: "no node held it",
            coin: NOT_TAKEN,
            kind: None,
            follow: followed::PAST_THE_REBROADCAST_BOUND,
            held: false,
            phrase: Some(NO_NODE_HELD_IT),
            asked_again: true,
        },
    ];
    for row in rows {
        for quick in [true, false] {
            let name = format!("{}, {}", row.name, if quick { "a quick try" } else { "a later try" });
            start_clock();
            let node = Node::new(clock() + 100 * HOUR);
            let before = if quick { 0 } else { 3 };
            script(Chain {
                sends: std::iter::repeat_with(|| Err(no_tx_error()))
                    .take(before)
                    .chain([Err(followed::send_error_keeping(&tx(20), row.kind)), Ok(tx(21))])
                    .collect(),
                then_read: confirms(&[20, 21]),
                ..Default::default()
            });
            // The reads of one wait of its own.
            followed::coin_answers_about(&[(&tx(20), row.coin), (&tx(21), HELD)]);
            let err = followed::send_error_keeping(&tx(20), row.kind);
            let coin = MmCoinEnum::Test(TestCoin::default());
            let wait = followed_send(&coin, &err).expect("the coin has the read");
            block_on(wait.wait(&Uuid::new_v4(), "taker", FollowedStep::Claim, None, row.follow));
            let one_wait = followed::reads();

            followed::coin_answers_about(&[(&tx(20), row.coin), (&tx(21), HELD)]);
            let events = node.run(row.follow);
            let sends = times_of(SEND).len();
            if row.held {
                assert_eq!(events, claimed_by(20), "{name}");
                assert_eq!(sends, before + 1, "{name}");
                assert!(node.entries().is_empty(), "{name}");
                continue;
            }
            assert_eq!(events, claimed_by(21), "{name}");
            assert_eq!(sends, before + 2, "{name}");
            let last = ops().iter().rposition(|op| op == SEND).unwrap();
            assert_eq!(ops()[last - 1], "look", "{name}");
            let entries = node.entries();
            assert_eq!(entries.len(), 1, "{name}");
            let text = entries[0].error.clone().unwrap();
            match row.phrase {
                Some(phrase) => assert!(text.ends_with(phrase), "{name}: {text}"),
                None => assert!(text.ends_with(followed::SEND_ERROR), "{name}: {text}"),
            }
            let asked = followed::asked_about(&tx(20)).0;
            match row.asked_again && !quick {
                true => assert!(asked > one_wait, "{name}: {asked} reads"),
                false => assert_eq!(asked, one_wait, "{name}"),
            }
        }
    }
}

/// The state of a kept claim that cannot be read: nothing is signed, after a quick try and after a later one; the claim
/// is asked about again at each pause with one read, and counts as sent when a node holds it.
#[test]
fn a_kept_claim_whose_state_cannot_be_read_is_asked_about_again() {
    const HELD_AT_THE_SIXTH_READ: followed::Coin = followed::Coin {
        reads: &[followed::Read::Undetermined; 5],
        then: followed::Read::Held,
        ..followed::COIN
    };
    for before in [0, 3] {
        let entered = start_clock();
        let node = Node::new(entered + 100 * HOUR);
        followed::coin_answers(HELD_AT_THE_SIXTH_READ, &tx(20));
        script(Chain {
            sends: std::iter::repeat_with(|| Err(no_tx_error()))
                .take(before)
                .chain([kept(tx(20))])
                .collect(),
            then_read: confirms(&[20]),
            ..Default::default()
        });
        let events = node.run(followed::AT_THE_BOUND);
        assert_eq!(events, claimed_by(20));
        assert_eq!(
            times_of(SEND).len(),
            before + 1,
            "a claim was signed while the kept one was unread"
        );
        let looks = times_of("look").len();
        // The wait after the send ends at its first read; every later look is followed by one read.
        assert_eq!((followed::reads(), followed::broadcasts()), (6, 0));
        assert_eq!(looks, before + 5);
        // One warning for each failed try, and one for all asks that got no answer.
        assert_eq!(unread_claim_lines(Level::Warn).len(), 1);
        assert_eq!(lines_at(Level::Warn).len(), before + 2);
    }
}

/// The state of the kept claim can never be read and the maker payment is unspent: nothing is signed until 30 minutes
/// before its lock time, and one claim is sent at that moment. A stage that begins later sends at once.
#[test]
fn a_kept_claim_that_stays_unreadable_is_replaced_at_30_minutes_before_the_lock_time() {
    let entered = start_clock();
    let lock = entered + 5 * HOUR + 7;
    let node = Node::new(lock);
    followed::coin_answers_about(&[(&tx(20), UNREADABLE), (&tx(21), HELD)]);
    script(Chain {
        sends: [kept(tx(20)), Ok(tx(21))].into(),
        then_read: confirms(&[21]),
        ..Default::default()
    });
    assert_eq!(node.run(followed::AT_THE_BOUND), claimed_by(21));
    assert_eq!(times_of(SEND), [entered, lock - 30 * MINUTE]);

    for (resumed, until_lock) in [(false, 20 * MINUTE), (true, 30 * MINUTE), (true, 0)] {
        let entered = start_clock();
        let mut node = Node::new(entered + until_lock).with_failed_claim(&tx(20));
        followed::coin_answers_about(&[(&tx(20), UNREADABLE), (&tx(21), HELD)]);
        let sends = match resumed {
            true => vec![Ok(tx(21))],
            false => vec![kept(tx(20)), Ok(tx(21))],
        };
        script(Chain {
            sends: sends.into(),
            then_read: confirms(&[21]),
            ..Default::default()
        });
        match resumed {
            true => {
                assert_eq!(node.restart(followed::AT_THE_BOUND), claimed_by(21));
                assert_eq!(times_of(SEND), [entered]);
                assert_eq!(ops()[..2], ["look", SEND]);
            },
            false => {
                assert_eq!(node.run(followed::AT_THE_BOUND), claimed_by(21));
                assert_eq!(times_of(SEND), [entered, entered + 15]);
            },
        }
    }
}

/// While the state of the kept claim cannot be read, also past 30 minutes before the lock time only a look that is
/// agreed "unspent" lets a new claim be signed: the first send after a restart has no exception then.
#[test]
fn an_unreadable_kept_claim_and_an_unanswered_look_let_nothing_be_signed() {
    let entered = start_clock();
    let mut node = Node::new(entered).with_failed_claim(&tx(20));
    followed::coin_answers_about(&[(&tx(20), UNREADABLE), (&tx(21), HELD)]);
    script(Chain {
        looks: [Look::Unanswered, Look::Unanswered, Look::Nothing].into(),
        sends: [Ok(tx(21))].into(),
        then_read: confirms(&[21]),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::AT_THE_BOUND), claimed_by(21));
    assert_eq!(ops()[..4], ["look", "look", "look", SEND]);
    assert_eq!(waiting_lines(), [waiting_line(&node)]);
}

/// The same before that moment, when the claim is asked about again: the warning is written after a look without an
/// agreed answer, and not after a look that found the payment unspent.
#[test]
fn an_ask_that_lets_nothing_be_signed_is_explained_by_the_unanswered_look_before_it() {
    for (look, warnings) in [(Look::Unanswered, 1), (Look::Nothing, 0)] {
        start_clock();
        let mut node = Node::new(clock() + 100 * HOUR).with_failed_claim(&tx(20));
        let then_held = followed::Coin {
            reads: &[followed::Read::Undetermined],
            ..HELD
        };
        followed::coin_answers_about(&[(&tx(20), then_held)]);
        script(Chain {
            looks: [look].into(),
            then_read: confirms(&[20]),
            ..Default::default()
        });
        assert_eq!(node.restart(followed::QUICK), claimed_by(20));
        assert!(times_of(SEND).is_empty());
        assert_eq!(waiting_lines(), vec![waiting_line(&node); warnings]);
        // The line about the claim does not depend on the line about the look.
        assert_eq!(unread_claim_lines(Level::Warn).len(), 1);
    }
}

/// The lines at `level` that say that the state of the kept claim could not be read.
fn unread_claim_lines(level: Level) -> Vec<String> {
    let mut lines = lines_at(level);
    lines.retain(|line| line.contains("could not be read, so no new claim is signed"));
    lines
}

/// The state of the kept claim cannot be read at three asks: each stage says so once as a warning and then at the debug
/// level, with the moment from which a new claim can be signed. A claim that a node holds, one that no node holds and
/// one whose nonce was used have no such line.
#[test]
fn a_claim_whose_state_cannot_be_read_is_said_once_in_each_stage() {
    let unread_at_first = followed::Coin {
        reads: &[followed::Read::Undetermined; 3],
        ..HELD
    };
    let cases = [
        (unread_at_first, followed::QUICK, 3),
        (HELD, followed::QUICK, 0),
        (NOT_TAKEN, followed::PAST_THE_REBROADCAST_BOUND, 0),
        (GONE, followed::QUICK, 0),
    ];
    for in_the_confirm_stage in [false, true] {
        for (coin, follow, asks) in cases {
            let entered = start_clock();
            let lock = entered + 100 * HOUR;
            let mut node = match in_the_confirm_stage {
                true => node_with_claim(lock),
                false => Node::new(lock).with_failed_claim(&tx(1)),
            };
            followed::coin_answers_about(&[(&tx(1), coin), (&tx(2), HELD)]);
            script(Chain {
                reads_last: true,
                sends: [Ok(tx(2))].into(),
                then_read: Some(Box::new(move |now, _| match now >= entered + 2 * HOUR {
                    true => Ok(()),
                    false => pending(),
                })),
                ..Default::default()
            });
            node.restart(follow);
            assert_eq!(node.record().is_success(), Ok(true));
            let line = format!(
                "Swap {}: the state of the ticker claim {} could not be read, so no new claim is signed; the claim is \
                 asked about again, and a new one can be signed from {} (seconds since the epoch) on",
                node.uuid,
                hash_of(&tx(1)),
                lock - 30 * MINUTE
            );
            let mut expected = vec![line; asks];
            let debug = expected.split_off(asks.min(1));
            assert_eq!(unread_claim_lines(Level::Warn), expected);
            assert_eq!(unread_claim_lines(Level::Debug), debug);
        }
    }
}

/// A restart with a kept claim in the recovery record: the claim is asked about before anything is signed. Held: it is
/// the claim. Its nonce used, or held by no node: one new claim, once per answer. Unreadable: one read per look and
/// nothing signed.
#[test]
fn a_restart_asks_about_the_claim_of_the_recovery_record_before_it_signs() {
    const HELD_AT_THE_FOURTH_READ: followed::Coin = followed::Coin {
        reads: &[followed::Read::Undetermined; 3],
        then: followed::Read::Held,
        ..followed::COIN
    };
    // (what the coin answers, the pace, the claim of the swap, the looks of the send stage, the sends)
    let cases = [
        (HELD, followed::QUICK, 20, 1, 0),
        (GONE, followed::QUICK, 21, 1, 1),
        (TAKEN, followed::QUICK, 21, 1, 1),
        (NOT_TAKEN, followed::PAST_THE_REBROADCAST_BOUND, 21, 1, 1),
        (HELD_AT_THE_FOURTH_READ, followed::AT_THE_BOUND, 20, 4, 0),
    ];
    for (place, (coin, follow, claim, looks, sends)) in cases.into_iter().enumerate() {
        start_clock();
        // An older claim of the run is not the one that is asked about.
        let mut node = Node::new(clock() + 100 * HOUR)
            .with_failed_claim(&tx(19))
            .with_failed_claim(&tx(20));
        followed::coin_answers_about(&[(&tx(20), coin), (&tx(21), HELD)]);
        script(Chain {
            sends: [Ok(tx(21))].into(),
            then_read: confirms(&[20, 21]),
            ..Default::default()
        });
        assert_eq!(node.restart(follow), claimed_by(claim), "case {place}");
        assert_eq!(times_of("look").len(), looks, "case {place}");
        assert_eq!(times_of(SEND).len(), sends, "case {place}");
        assert!(followed::reads() >= looks, "case {place}");
    }
}

/// Bytes that the coin cannot read count as no kept claim: the stage looks and sends.
#[test]
fn an_unreadable_claim_of_the_recovery_record_is_no_kept_claim() {
    start_clock();
    let mut node = Node::new(clock() + 100 * HOUR).with_failed_claim(&tx(20));
    TestCoin::tx_enum_from_bytes.mock_safe(|_, _| MockResult::Return(Err("not a transaction".to_owned())));
    script(Chain {
        sends: [Ok(tx(21))].into(),
        then_read: confirms(&[21]),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), claimed_by(21));
    assert_eq!(ops(), ["look", SEND, "read"]);
}

/// A recovery record that cannot be read is logged without its content and counts as no kept claim.
#[test]
fn a_recovery_record_that_cannot_be_read_does_not_stop_the_stage() {
    start_clock();
    let mut node = Node::new(clock() + 100 * HOUR).with_failed_claim(&tx(20));
    let record = node.file_of_the_recovery_record();
    assert!(record.exists());
    std::fs::write(record, "{").unwrap();
    script(Chain {
        sends: [Ok(tx(21))].into(),
        then_read: confirms(&[21]),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), claimed_by(21));
    let warnings = lines_at(Level::Warn);
    assert!(
        warnings[0].starts_with(&format!(
            "Swap {}: the recovery record could not be read, so no earlier claim is asked about: ",
            node.uuid
        )),
        "{}",
        warnings[0]
    );
}

/// After the nonce of a kept claim was used, and a new send that kept no transaction, the old claim is not asked about
/// again. A claim that no node held is asked about again before later sends, because sending it again can still help.
#[test]
fn only_a_claim_that_can_still_be_mined_is_asked_about_again() {
    for (coin, follow, forgotten) in [
        (GONE, followed::QUICK, true),
        (TAKEN, followed::QUICK, true),
        (NOT_TAKEN, followed::PAST_THE_REBROADCAST_BOUND, false),
    ] {
        start_clock();
        let node = Node::new(clock() + 100 * HOUR);
        followed::coin_answers_about(&[(&tx(20), coin), (&tx(21), HELD)]);
        let reads = Rc::new(RefCell::new(Vec::new()));
        let seen = reads.clone();
        script(Chain {
            sends: std::iter::once(kept(tx(20)))
                .chain(std::iter::repeat_with(|| Err(no_tx_error())).take(5))
                .chain([Ok(tx(21))])
                .collect(),
            then_look: Some(Box::new(move |_| {
                seen.borrow_mut().push(followed::reads());
                Look::Nothing
            })),
            then_read: confirms(&[21]),
            ..Default::default()
        });
        assert_eq!(node.run(follow), claimed_by(21));
        let reads = reads.borrow();
        match forgotten {
            true => assert!(reads.iter().all(|count| *count == reads[0]), "{reads:?}"),
            false => assert!(reads.last() > reads.first(), "{reads:?}"),
        }
    }
}

/// The nonce of the kept claim was used by another transaction: the look that comes before the new claim finds a spend
/// or the maker's refund, and nothing is sent.
#[test]
fn a_look_that_finds_a_spend_or_a_refund_comes_before_a_new_claim() {
    for spent in [true, false] {
        for resumed in [true, false] {
            start_clock();
            let mut node = Node::new(clock() + 100 * HOUR);
            followed::coin_answers_about(&[(&tx(20), GONE), (&tx(SPENT_BY), HELD)]);
            let found = match spent {
                true => Look::Spent(tx(SPENT_BY)),
                false => Look::Refunded(tx(REFUND)),
            };
            script(Chain {
                sends: [kept(tx(20))].into(),
                looks: [found].into(),
                then_read: confirms(&[SPENT_BY]),
                ..Default::default()
            });
            let events = match resumed {
                true => {
                    node = node.with_failed_claim(&tx(20));
                    node.restart(followed::QUICK)
                },
                false => node.run(followed::QUICK),
            };
            match spent {
                true => assert_eq!(events, claimed_by(SPENT_BY)),
                false => assert!(refunded_text(&events).contains("cannot be claimed")),
            }
            assert_eq!(times_of(SEND).len(), usize::from(!resumed));
        }
    }
}

/// A claim is signed within two minutes of the look at the maker payment: when the answer about the kept claim took
/// longer, the payment is looked at again first, and the claim is not asked about twice.
#[test]
fn a_look_that_is_too_old_is_made_again_before_a_claim_is_signed() {
    start_clock();
    let mut node = Node::new(clock() + 100 * HOUR).with_failed_claim(&tx(20));
    script(Chain {
        sends: [Ok(tx(21))].into(),
        then_read: confirms(&[21]),
        ..Default::default()
    });
    followed::coin_answers(NOT_TAKEN, &tx(20));
    TestCoin::read_kept_transaction.mock_safe(|_, _| {
        with_chain(|c| {
            c.ops.push("ask".to_owned());
            c.op_times.push(clock());
        });
        advance(130);
        let answer = undetermined(FAILED_SEND_NONCE_UNUSED, &["node.example:443"]);
        MockResult::Return(Some(Box::new(futures01::future::err(answer))))
    });
    assert_eq!(node.restart(followed::PAST_THE_REBROADCAST_BOUND), claimed_by(21));
    let ops = ops();
    assert_eq!(ops[..2], ["look", "ask"]);
    let again = ops.iter().rposition(|op| op == "look").unwrap();
    assert!(ops[1..again].iter().all(|op| op == "ask"));
    assert_eq!(ops[again..], ["look", SEND, "read"]);
}

/// A later ask that finds the claim held, mined and failed, or without an answer makes one read: it writes no line of a
/// wait, and no wait starts. Only "nonce unused" and "gone" go on to the wait, which says so in a line of its own.
#[test]
fn a_later_ask_starts_a_wait_only_when_no_node_holds_the_claim() {
    use crate::mm2::lp_swap::resumed_payment::later_ask_start_line;

    let coin = MmCoinEnum::Test(TestCoin::default());
    TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
    let ask = |answers: followed::Coin, follow: KeptSendPacing| {
        let uuid = Uuid::new_v4();
        followed::coin_answers(answers, &tx(20));
        let end = block_on(ask_again(&coin, &tx(20), &uuid, "taker", FollowedStep::Claim, follow));
        (end.expect("the coin has the read"), uuid)
    };
    let mined_and_failed = followed::Coin {
        then: followed::Read::MinedFailed,
        ..followed::COIN
    };
    for (answers, held) in [
        (HELD, true),
        (mined_and_failed, true),
        (UNREADABLE, false),
        (followed::COIN, false),
    ] {
        let (end, uuid) = ask(answers, followed::QUICK);
        match end {
            KeptSendEnd::Held(kept) => assert!(held && kept.tx_hash() == tx(20).tx_hash()),
            KeptSendEnd::NotHeld(phrase) => assert!(!held && phrase == Some(STATE_NOT_READ)),
            KeptSendEnd::NonceUsed(_) => panic!("the claim counts as impossible"),
        }
        assert_eq!((followed::reads(), followed::broadcasts()), (1, 0));
        assert!(followed::lines(&uuid).is_empty(), "a later ask wrote a line");
    }

    let start_line = |uuid: &Uuid| {
        let step = FailedSendStep {
            role: "taker",
            step: FollowedStep::Claim.name(),
        };
        (Level::Warn, later_ask_start_line(uuid, step, "ticker"))
    };
    let (end, uuid) = ask(GONE, followed::QUICK);
    assert!(matches!(end, KeptSendEnd::NonceUsed(_)));
    assert!(followed::reads() >= 2);
    assert_eq!(followed::lines(&uuid)[0], start_line(&uuid));

    let taken_at_the_first_broadcast = followed::Coin {
        broadcasts: Some(&[PaymentRebroadcast::Held]),
        ..NOT_TAKEN
    };
    let (end, uuid) = ask(taken_at_the_first_broadcast, followed::QUICK);
    assert!(
        matches!(end, KeptSendEnd::Held(_)),
        "the bytes were not broadcast again"
    );
    assert_eq!(followed::broadcasts(), 1);
    let lines = followed::lines(&uuid);
    assert_eq!(lines[0], start_line(&uuid));
    assert!(
        !lines.iter().any(|(_, line)| line.contains("ended with an error")),
        "a line of a later ask says that a send ended"
    );
    followed::assert_no_node_text(&uuid, &[]);

    let no_read = followed::Coin {
        has_read: false,
        ..followed::COIN
    };
    followed::coin_answers(no_read, &tx(20));
    let end = block_on(ask_again(
        &coin,
        &tx(20),
        &Uuid::new_v4(),
        "taker",
        FollowedStep::Claim,
        followed::QUICK,
    ));
    assert!(end.is_none());
}

// ---- the confirm stage ----

/// A node whose swap has recorded the claim `tx(1)`.
fn node_with_claim(lock: u64) -> Node { Node::new(lock).after(TakerSwapEvent::MakerPaymentSpent(ident(&tx(1)))) }

/// The events of a confirm stage that ended as confirmed.
const CONFIRMED: [TakerSwapEvent; 2] = [TakerSwapEvent::MakerPaymentSpendConfirmed, TakerSwapEvent::Finished];

/// Three families in which nothing is sent: a claim that stays held on a coin with the read of a kept transaction, a
/// claim that never confirms on a coin without it, and a claim that is mined but short of its confirmations. The
/// payment is looked at every 10 minutes; the maker's refund ends the stage, a confirmation ends it as confirmed.
#[test]
fn an_unconfirmed_claim_is_waited_for_until_it_confirms_or_the_maker_refunds() {
    for has_read in [true, false] {
        for refunded in [true, false] {
            let entered = start_clock();
            let node = node_with_claim(entered + HOUR);
            let ends_at = entered + 8 * HOUR;
            let coin = followed::Coin { has_read, ..HELD };
            followed::coin_answers(coin, &tx(1));
            script(Chain {
                reads_last: true,
                then_read: Some(Box::new(move |now, _| match !refunded && now >= ends_at {
                    true => Ok(()),
                    false => pending(),
                })),
                then_look: Some(Box::new(move |now| match refunded && now >= ends_at {
                    true => Look::Refunded(tx(REFUND)),
                    false => Look::Nothing,
                })),
                ..Default::default()
            });
            let events = node.run(followed::QUICK);
            match refunded {
                true => assert!(refunded_text(&events).contains("is not confirmed and the maker refunded")),
                false => assert_eq!(events, CONFIRMED),
            }
            assert!(times_of(SEND).is_empty() && times_of("broadcast").is_empty());
            let looks = times_of("look");
            assert!(looks.len() >= 46);
            let pauses = pauses(&looks);
            // One look comes earlier: that at 30 minutes before the lock time.
            assert!(pauses.iter().all(|pause| *pause <= 10 * MINUTE + 15), "{pauses:?}");
            let limits = with_chain(|c| c.read_args.iter().map(|args| args.3).collect::<Vec<_>>());
            for (read_at, limit) in times_of("read").iter().zip(limits) {
                assert!(limit <= read_at + 10 * MINUTE);
            }
            if has_read {
                assert!(
                    followed::reads() <= looks.len(),
                    "the claim was asked about more often than looked for"
                );
            }
        }
    }
}

/// The nodes refuse every read at once for an hour: the payment is looked at, and the claim asked about, at most every
/// 10 minutes.
#[test]
fn reads_that_fail_at_once_do_not_make_the_stage_ask_more_often() {
    let entered = start_clock();
    let node = node_with_claim(entered + 100 * HOUR);
    followed::coin_answers(UNREADABLE, &tx(1));
    script(Chain {
        then_read: Some(Box::new(move |now, _| match now >= entered + HOUR {
            true => Ok(()),
            false => Err("connection refused".to_owned()),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("read").len() as u64, HOUR / 15 + 1);
    assert_eq!(times_of("look"), [1, 2, 3, 4, 5].map(|n| entered + n * 10 * MINUTE));
    assert_eq!((followed::reads(), followed::broadcasts()), (5, 0));
    assert!(times_of(SEND).is_empty());
}

/// A read that ends as mined and failed leads to the resends of a failed claim: the claim is not asked about.
#[test]
fn a_claim_that_was_mined_and_failed_is_sent_again_without_an_ask() {
    start_clock();
    let node = node_with_claim(clock() + 100 * HOUR);
    followed::coin_answers_about(&[(&tx(1), HELD), (&tx(2), HELD)]);
    script(Chain {
        reads: [failed(&tx(1)), Ok(())].into(),
        sends: [Ok(tx(2))].into(),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(ops(), ["read", "look", "send Some(OneAndAHalf)", "read"]);
    assert_eq!(followed::asked_about(&tx(1)), (0, 0));
}

/// After three failed resends one resend an hour follows, and one is made at 30 minutes before the lock time.
#[test]
fn later_resends_are_an_hour_apart_with_one_before_the_lock_time() {
    let entered = start_clock();
    let lock = entered + 3 * HOUR;
    let node = node_with_claim(lock);
    script(Chain {
        then_read: Some(Box::new(move |now, _| match now >= lock + HOUR {
            true => Ok(()),
            false => failed(&tx(1)),
        })),
        then_send: Some(Box::new(|_, _| Err(no_tx_error()))),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    let mut resends = times_of("send Some(OneAndAHalf)");
    resends.extend(times_of("send Some(Double)"));
    resends.extend(times_of("send Some(Triple)"));
    let third = resends[2];
    assert!(third <= entered + MINUTE);
    let lead = lock - 30 * MINUTE;
    assert_eq!(resends[3..], [third + HOUR, third + 2 * HOUR, lead, lead + HOUR]);
}

/// A UTXO claim that is not confirmed for a day is broadcast again after a look every 10 minutes, and its confirmation
/// ends the stage as a success.
#[test]
fn a_utxo_claim_confirms_long_after_the_lock_time() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim(entered - HOUR);
    script(Chain {
        reads_last: true,
        then_read: Some(Box::new(move |now, _| match now >= entered + 24 * HOUR {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(node.record().is_success(), Ok(true));
    let broadcasts = with_chain(|c| c.broadcasts.clone());
    assert!(broadcasts.len() > 100 && broadcasts.iter().all(|bytes| *bytes == tx(1).tx_hex()));
    assert!(times_of(SEND).is_empty());
}

/// The servers refuse the bytes of a UTXO claim for their fee: a new claim is built and is the current one. A new claim
/// that cannot be sent leaves the old one as the current one, and its bytes are broadcast again.
#[test]
fn a_utxo_claim_that_is_refused_for_its_fee_is_built_again() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim(entered + 100 * HOUR);
    script(Chain {
        reads_last: true,
        sends: [kept(tx(2)), Ok(tx(3))].into(),
        broadcast_refusal: Some("node.example:50002: min relay fee not met, 200 < 1000".to_owned()),
        then_read: confirms(&[3]),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(ops(), [
        "read",
        "look",
        "broadcast",
        SEND,
        "read",
        "look",
        "broadcast",
        SEND,
        "read"
    ]);
    let read = |index: usize| with_chain(|c| c.read_args[index].0.clone());
    assert_eq!((read(1), read(2)), (tx(1).tx_hex(), tx(3).tx_hex()));
    assert_eq!(with_chain(|c| c.broadcasts.clone()), [tx(1).tx_hex(), tx(1).tx_hex()]);
    assert_eq!(node.entries().len(), 1);
    let debug = lines_at(Level::Debug).concat();
    assert!(debug.contains("did not take the claim's bytes: ") && !debug.contains("example"));
    let (old, uuid) = (hash_of(&tx(1)), node.uuid);
    assert_eq!(lines_at(Level::Warn)[1..], [
        format!(
            "Swap {uuid}: the ticker claim {old} has to be replaced, because the servers refuse its fee; sending a \
             new claim failed"
        ),
        format!(
            "Swap {uuid}: the ticker claim {old} is replaced, because the servers refuse its fee; sent a new claim {}",
            hash_of(&tx(3))
        )
    ]);
    // The record keeps one claim.
    let record = node.record();
    let claims = record
        .events
        .iter()
        .filter(|saved| matches!(saved.event, TakerSwapEvent::MakerPaymentSpent(_)));
    assert_eq!(claims.count(), 1);

    // Another refusal of the servers builds nothing.
    let node = node_with_claim(clock() + 100 * HOUR);
    script(Chain {
        reads: [pending(), Ok(())].into(),
        reads_last: true,
        broadcast_refused: true,
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert!(times_of(SEND).is_empty());
}

/// A claim that no node holds any more is sent again with the same bytes; when no node takes them, or when another
/// transaction used its nonce, one new claim is sent after a look.
#[test]
fn a_claim_that_dropped_out_is_sent_again() {
    let taken_again = followed::Coin {
        broadcasts: Some(&[PaymentRebroadcast::Held]),
        ..NOT_TAKEN
    };
    // (what the coin answers about the claim, the pace, the reason of a new claim)
    let cases = [
        (taken_again, followed::QUICK, None),
        (
            NOT_TAKEN,
            followed::PAST_THE_REBROADCAST_BOUND,
            Some("no node holds it"),
        ),
        (GONE, followed::QUICK, Some("another transaction used its nonce")),
    ];
    for (coin, follow, reason) in cases {
        start_clock();
        let node = node_with_claim(clock() + 100 * HOUR);
        followed::coin_answers_about(&[(&tx(1), coin), (&tx(2), HELD)]);
        script(Chain {
            reads: [pending(), Ok(())].into(),
            reads_last: true,
            sends: [Ok(tx(2))].into(),
            ..Default::default()
        });
        assert_eq!(node.run(follow), CONFIRMED);
        match reason {
            None => {
                assert_eq!(ops(), ["read", "look", "read"]);
                assert_eq!(followed::broadcasts(), 1);
            },
            Some(reason) => {
                assert_eq!(ops(), ["read", "look", SEND, "read"]);
                assert_eq!(
                    lines_at(Level::Warn)[1],
                    format!(
                        "Swap {}: the ticker claim {} is replaced, because {reason}; sent a new claim {}",
                        node.uuid,
                        hash_of(&tx(1)),
                        hash_of(&tx(2))
                    )
                );
            },
        }
    }
}

/// A coin whose claim expires and which has no read of a kept transaction (TRON), with the bound `bound_secs` of the
/// expiry; the claim `tx(1)` is recorded, and the looks answer with `look` (from the clock after the look).
/// Returns the times of the sends and the lines of the warn level.
fn run_expiring_claim(bound_secs: u64, look: impl FnMut(u64) -> Look + 'static) -> (u64, Vec<u64>, Vec<String>) {
    let entered = start_clock();
    let node = node_with_claim(entered + 100 * HOUR);
    TestCoin::claim_expiry_bound_secs.mock_safe(move |_| MockResult::Return(Some(bound_secs)));
    let no_read = followed::Coin {
        has_read: false,
        ..HELD
    };
    followed::coin_answers_about(&[(&tx(1), no_read), (&tx(2), no_read)]);
    let confirmed_at = entered + 3 * HOUR;
    script(Chain {
        reads_last: true,
        then_look: Some(Box::new(look)),
        then_read: Some(Box::new(move |now, bytes| {
            match now >= confirmed_at || tx(2).tx_hex() == bytes {
                true => Ok(()),
                false => pending(),
            }
        })),
        sends: [Ok(tx(2))].into(),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    (entered, times_of(SEND), lines_at(Level::Warn))
}

/// The reason text of the replaced TRON claim.
const EXPIRED_CLAIM_REASON: &str = "the claim was not found on the chain and has expired";

/// A claim that expires on a coin without the read of a kept transaction (a TRON coin) is replaced after a look that
/// agrees the payment is unspent and the bound of its expiry has passed since the stage first agreed it (a restart has
/// no instant of the last claim): the first look only sets the instant, the next one, past the bound, sends one claim.
#[test]
fn a_claim_that_expires_is_replaced_after_an_agreed_unspent_look_past_its_bound() {
    let (entered, sends, warns) = run_expiring_claim(90, |_| Look::Nothing);
    // The looks are 10 minutes apart: the first one sets the instant, the second one is past the bound.
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert!(
        sends[0] >= entered + 2 * 10 * MINUTE && sends[0] < entered + 3 * HOUR,
        "{sends:?}"
    );
    assert!(
        warns.iter().any(|line| line.contains(&format!(
            "is replaced, because {EXPIRED_CLAIM_REASON}; sent a new claim {}",
            hash_of(&tx(2))
        ))),
        "{warns:?}"
    );
}

/// Looks without an agreed answer sign nothing for a claim that expires, however long the stage waits.
#[test]
fn a_claim_that_expires_is_not_replaced_after_a_look_without_an_agreed_answer() {
    let (_, sends, _) = run_expiring_claim(90, |_| Look::Unanswered);
    assert!(sends.is_empty(), "{sends:?}");
}

/// The bound is counted from the first agreed look: with a bound of 25 minutes and looks 10 minutes apart, the looks
/// at 10 and 20 minutes after it send nothing, and the one at 30 minutes sends the claim.
#[test]
fn a_claim_that_expires_is_not_replaced_before_its_bound_has_passed() {
    let (_, sends, _) = run_expiring_claim(25 * MINUTE, |_| Look::Nothing);
    let looks = times_of("look");
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert!(sends[0] >= looks[3], "{sends:?} {looks:?}");
    assert!(
        looks[3] - looks[0] >= 25 * MINUTE && looks[2] - looks[0] < 25 * MINUTE,
        "{looks:?}"
    );
}

/// The state of the recorded claim can never be read: nothing is signed before 30 minutes before the lock time, and one
/// new claim is sent then. A stage that begins later sends it at its first look.
#[test]
fn an_unreadable_claim_of_the_confirm_stage_is_replaced_at_30_minutes_before_the_lock_time() {
    let entered = start_clock();
    for (lock, sent_at) in [
        (entered + 5 * HOUR + 7, entered + 5 * HOUR + 7 - 30 * MINUTE),
        (entered + 10 * MINUTE, entered + 10 * MINUTE),
    ] {
        start_clock();
        let entered_now = clock();
        let shift = entered_now - entered;
        let node = node_with_claim(lock + shift);
        followed::coin_answers_about(&[(&tx(1), UNREADABLE), (&tx(2), HELD)]);
        script(Chain {
            reads_last: true,
            sends: [Ok(tx(2))].into(),
            then_read: confirms(&[2]),
            ..Default::default()
        });
        assert_eq!(node.run(followed::AT_THE_BOUND), CONFIRMED);
        assert_eq!(times_of(SEND), [sent_at + shift]);
        let warnings = lines_at(Level::Warn);
        assert!(warnings[warnings.len() - 1].contains("because its state cannot be read; sent a new claim"));
        // Only an ask before that moment says from when on a new claim can be signed.
        let asked_before = usize::from(sent_at > entered + 10 * MINUTE);
        assert_eq!(unread_claim_lines(Level::Warn).len(), asked_before);
    }
}

/// When the state of the claims stays unreadable, the first three new claims of a run come at the looks, 10 minutes
/// apart, and the later ones an hour apart. A claim replaced because its nonce was used does not count.
#[test]
fn later_replacements_of_unreadable_claims_are_an_hour_apart() {
    let cases = [
        (UNREADABLE, [10, 20, 30, 90, 150]),
        // The second claim is replaced because its nonce was used.
        (GONE, [10, 20, 30, 40, 100]),
    ];
    for (second, minutes) in cases {
        let entered = start_clock();
        let node = node_with_claim(entered + 10 * MINUTE);
        let claims: Vec<TransactionEnum> = (1..6).map(tx).collect();
        let about: Vec<_> = claims
            .iter()
            .enumerate()
            .map(|(place, claim)| (claim, if place == 1 { second } else { UNREADABLE }))
            .collect();
        followed::coin_answers_about(&about);
        script(Chain {
            reads_last: true,
            sends: (2..7).map(|n| Ok(tx(n))).collect(),
            then_read: confirms(&[6]),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), CONFIRMED);
        assert_eq!(times_of(SEND), minutes.map(|minute| entered + minute * MINUTE));
        // The payment is looked at every 10 minutes all the same.
        assert!(pauses(&times_of("look")).iter().all(|pause| *pause == 10 * MINUTE));
    }
}

/// Hours in which no look of the confirm stage has an agreed answer: the bytes of a UTXO claim are broadcast every 10
/// minutes, and a new claim is built when the servers refuse them for their fee. On every other coin nothing is sent,
/// and one warning says why.
#[test]
fn the_confirm_stage_without_an_agreed_answer() {
    for (utxo, refused_for_fee) in [(true, false), (true, true), (false, false)] {
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        let entered = start_clock();
        let node = node_with_claim(entered + 100 * HOUR);
        followed::coin_answers_about(&[(&tx(1), HELD)]);
        let confirmed_at = entered + 3 * HOUR;
        script(Chain {
            reads_last: true,
            then_look: Some(Box::new(|_| Look::Unanswered)),
            then_read: Some(Box::new(move |now, bytes| {
                match now >= confirmed_at || tx(2).tx_hex() == bytes {
                    true => Ok(()),
                    false => pending(),
                }
            })),
            sends: [Ok(tx(2))].into(),
            broadcast_refusal: refused_for_fee.then(|| "min relay fee not met, 200 < 1000".to_owned()),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), CONFIRMED);
        let broadcasts = times_of("broadcast");
        let expected = match (utxo, refused_for_fee) {
            (true, false) => (17, 0, 0),
            (true, true) => (1, 1, 0),
            (false, _) => (0, 0, 1),
        };
        assert_eq!(
            (broadcasts.len(), times_of(SEND).len(), waiting_lines().len()),
            expected
        );
        assert!(pauses(&broadcasts).iter().all(|pause| *pause == 10 * MINUTE));
        assert!(with_chain(|c| c
            .broadcasts
            .iter()
            .all(|bytes| *bytes == tx(1).tx_hex())));
        if !utxo {
            assert_eq!(waiting_lines(), [waiting_line(&node)]);
            assert!(times_of("look").len() > 10);
        }
    }
}

/// The look comes before the ask and before a new claim: a spend with the secret is adopted and a refund ends the stage
/// without a claim being signed, and without an agreed answer nothing is signed.
#[test]
fn the_confirm_stage_looks_before_it_signs() {
    for (look, sends) in [
        (Look::Spent(tx(SPENT_BY)), 0),
        (Look::Refunded(tx(REFUND)), 0),
        (Look::Unanswered, 1),
    ] {
        let refunded = matches!(look, Look::Refunded(_));
        let entered = start_clock();
        let node = node_with_claim(entered + 100 * HOUR);
        followed::coin_answers_about(&[(&tx(1), GONE), (&tx(2), HELD), (&tx(SPENT_BY), HELD)]);
        script(Chain {
            reads_last: true,
            looks: [look].into(),
            sends: [Ok(tx(2))].into(),
            then_read: confirms(&[2, SPENT_BY]),
            ..Default::default()
        });
        let events = node.run(followed::QUICK);
        match refunded {
            true => assert!(refunded_text(&events).contains("the maker refunded its payment")),
            false => assert_eq!(events, CONFIRMED),
        }
        assert_eq!(times_of(SEND).len(), sends);
        if sends > 0 {
            // The nonce of the claim is known to be used; the new claim waits for the next look.
            assert_eq!(ops(), ["read", "look", "read", "look", SEND, "read"]);
        }
    }
}

/// A refund without a confirmation does not end the confirm stage either; nothing is sent while it is seen, also not
/// the resend of a failed claim, and the payment is looked at again within five minutes.
#[test]
fn an_unconfirmed_refund_does_not_end_the_confirm_stage() {
    utxo_coin();
    for mined_and_failed in [false, true] {
        let entered = start_clock();
        let node = node_with_claim(entered - HOUR);
        let gone_at = entered + 2 * HOUR;
        script(Chain {
            reads_last: !mined_and_failed,
            then_read: Some(Box::new(move |now, bytes| {
                let refund = tx(REFUND).tx_hex() == bytes;
                match now >= gone_at + HOUR {
                    true if !refund => Ok(()),
                    _ if mined_and_failed && !refund => failed(&tx(1)),
                    _ => pending(),
                }
            })),
            then_look: Some(Box::new(move |now| match now < gone_at {
                true => Look::Refunded(tx(REFUND)),
                false => Look::Nothing,
            })),
            then_send: Some(Box::new(|_, _| Err(no_tx_error()))),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), CONFIRMED);
        let first_send = match mined_and_failed {
            true => times_of("send Some(OneAndAHalf)")[0],
            false => times_of("broadcast")[0],
        };
        assert!(first_send >= gone_at);
        let looks: Vec<u64> = times_of("look").into_iter().filter(|at| *at < gone_at).collect();
        assert!(looks.len() >= 15);
        // The read of the refund lasts up to a minute.
        assert!(pauses(&looks).iter().all(|pause| *pause <= 6 * MINUTE + 30));
    }
}

/// A resumed confirm stage reads the claim of the record again; a claim that replaced it before the stop and was mined
/// is adopted by the first look.
#[test]
fn a_restart_of_the_confirm_stage_adopts_the_claim_that_was_mined() {
    start_clock();
    let mut node = node_with_claim(clock() + 100 * HOUR);
    followed::coin_answers_about(&[(&tx(1), GONE), (&tx(2), HELD)]);
    script(Chain {
        reads_last: true,
        looks: [Look::Spent(tx(2))].into(),
        then_read: confirms(&[2]),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), CONFIRMED);
    assert_eq!(ops(), ["read", "look", "read"]);
    assert_eq!(followed::asked_about(&tx(1)), (0, 0));
}

// ---- the saved state and the recovery record ----

/// The state of the tries stays in the record over every event but the one that records the claim and the one that ends
/// the stage as failed.
#[test]
fn a_later_event_keeps_the_state_of_the_tries_and_the_end_of_the_stage_removes_it() {
    let retry = ClaimRetry {
        attempts: 4,
        first_failed_at: 1,
        last_tried_at: 2,
        next_try_at: 3,
        last_error: "the send of the claim ended with an error".to_owned(),
    };
    let claim = || ident(&tx(1));
    let cases = [
        (TakerSwapEvent::WatcherMessageSent(None), true),
        (TakerSwapEvent::Finished, true),
        (TakerSwapEvent::MakerPaymentSpent(claim()), false),
        (TakerSwapEvent::MakerPaymentSpentByWatcher(claim()), false),
        (TakerSwapEvent::MakerPaymentSpendFailed("text".into()), false),
    ];
    for (event, stays) in cases {
        let node = Node::new(0);
        let (swap, _) = node.load();
        let mut record = node.record();
        record.claim_retry = Some(retry.clone());
        block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
        let saved = TakerSavedEvent { timestamp: 0, event };
        block_on(save_my_taker_swap_event(&node.ctx, &swap, saved)).unwrap();
        assert_eq!(node.record().claim_retry, stays.then(|| retry.clone()));
    }
}

/// A record without the member loads and is written back without it; a record with it loads in a reader that does not
/// know it.
#[test]
fn a_record_loads_with_and_without_the_state_of_the_tries() {
    /// The record as a build before the member reads it.
    #[derive(Deserialize)]
    struct OlderRecord {
        uuid: Uuid,
        events: Vec<TakerSavedEvent>,
        #[serde(default)]
        signed_taker_fee: Option<BytesJson>,
    }

    let node = Node::new(0);
    let file: Json = json::from_slice(&node.file()).unwrap();
    assert!(
        file.get("claim_retry").is_none(),
        "a record without tries holds the member"
    );

    let mut record = node.record();
    assert!(record.claim_retry.is_none());
    record.claim_retry = Some(ClaimRetry {
        attempts: 3,
        first_failed_at: 10,
        last_tried_at: 40,
        next_try_at: 100,
        last_error: "every asked node refused the transaction".to_owned(),
    });
    let written = json::to_value(SavedSwap::Taker(record)).unwrap();
    assert_eq!(
        written["claim_retry"],
        json!({
            "attempts": 3,
            "first_failed_at": 10,
            "last_tried_at": 40,
            "next_try_at": 100,
            "last_error": "every asked node refused the transaction",
        })
    );
    let Ok(SavedSwap::Taker(read)) = json::from_value::<SavedSwap>(written.clone()) else {
        panic!("the record with the member is read");
    };
    assert!(json::to_value(&read.claim_retry).unwrap() == written["claim_retry"]);
    let older: OlderRecord = json::from_value(written).unwrap();
    assert_eq!((older.uuid, older.events), (read.uuid, read.events));
    assert!(older.signed_taker_fee.is_none());
}

/// Two hundred failed tries with one kept transaction are one entry. Two hundred with two hundred transactions leave
/// the newest five, and every entry of a recovery call and of a refund stays.
#[test]
fn the_recovery_record_holds_five_claims_of_the_run_at_most() {
    start_clock();
    let node = Node::new(0);
    let fail = |node: &Node, n: u32| {
        block_on(record_taker_claim_failure(
            &node.ctx,
            &node.uuid,
            "ticker",
            Some(tx(n)),
            &format!("text {n}"),
        ))
    };
    for _ in 0..200 {
        fail(&node, 1);
    }
    let entries = node.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].repeats, entries[0].tx_hash.clone()),
        (200, Some(tx(1).tx_hash()))
    );
    assert!(entries[0].ended_at >= entries[0].started_at);

    let node = Node::new(0);
    for n in 901..904 {
        let refund = RecoveredSwapAction::RefundedMyPayment;
        let failed = record_run_send_failure(&node.ctx, &node.uuid, refund, "ticker", Some(tx(n)), "a refund");
        block_on(failed);
    }
    // A claim of `recover_funds_of_swap`.
    let called = crate::mm2::lp_swap::recovery_record::recorded_attempt(
        &node.ctx,
        node.uuid,
        RecoveryStages::for_legacy(Vec::new()),
        |_| async { Err("a refused call".to_owned()) },
    );
    assert!(block_on(called).is_err());
    let others = node.entries();
    assert_eq!(others.len(), 4);
    for n in 1..=200 {
        fail(&node, n);
    }
    let entries = node.entries();
    assert!(
        entries[..4] == others[..],
        "an entry of another origin or of a refund changed"
    );
    let claims: Vec<_> = entries[4..].iter().map(|entry| entry.tx_hash.clone()).collect();
    assert_eq!(claims, (196..=200).map(|n| Some(tx(n).tx_hash())).collect::<Vec<_>>());
    assert!(entries[4..]
        .iter()
        .all(|entry| entry.origin == RecoveryOrigin::Swap && entry.repeats == 1));
    // The newest claim again updates its entry, with the new text.
    fail(&node, 200);
    let entries = node.entries();
    assert_eq!((entries.len(), entries[8].repeats), (9, 2));
    assert_eq!(entries[8].error.as_deref(), Some("text 200"));
    // An older one is the newest again.
    fail(&node, 198);
    let hashes: Vec<_> = node.entries()[4..].iter().map(|entry| entry.tx_hash.clone()).collect();
    assert_eq!(hashes, [197, 198, 199, 200, 198].map(|n| Some(tx(n).tx_hash())));
}

/// The maker's claim and the refund of either role share the older writer: every failed send adds an entry, also the
/// sixth one, and none is merged or removed.
#[test]
fn the_failed_sends_of_a_maker_claim_and_of_a_refund_each_add_an_entry() {
    for action in [
        RecoveredSwapAction::SpentOtherPayment,
        RecoveredSwapAction::RefundedMyPayment,
    ] {
        let node = Node::new(0);
        for n in [1, 2, 3, 4, 5, 6, 6] {
            let failed = record_run_send_failure(&node.ctx, &node.uuid, action, "ticker", Some(tx(n)), "text");
            block_on(failed);
        }
        let hashes: Vec<_> = node.entries().into_iter().map(|entry| entry.tx_hash).collect();
        assert_eq!(hashes, [1, 2, 3, 4, 5, 6, 6].map(|n| Some(tx(n).tx_hash())));
    }
}

/// `recover_funds_of_swap` refuses the swap while its tries go on, with the last error and the next try. Neither the
/// refusal, nor the record, nor the recovery entry, nor a log line carries the name of a host that
/// the error of the send names.
#[test]
fn the_refusal_of_a_recovery_names_the_tries_and_no_host() {
    const HOST: &str = "node-c.example";
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let ctx = node.ctx.clone();
    script(Chain {
        then_send: Some(Box::new(|_, number| {
            let text = format!("no answer of https://{HOST}:50002 (wss://{HOST}:50004)");
            Err(TransactionErr::TxRecoverable(tx(number), text))
        })),
        looks: (0..3).map(|_| Look::Nothing).collect(),
        then_look: Some(Box::new(move |_| {
            ctx.stop().unwrap();
            Look::Nothing
        })),
        ..Default::default()
    });
    assert!(node.run(followed::QUICK).is_empty());
    let (swap, _) = node.load();
    let refusal = block_on(swap.recover_funds()).unwrap_err();
    assert!(
        refusal.ends_with(&format!(
            "Swap must be finished before recover funds attempt: the node keeps trying to claim the ticker maker \
             payment until the claim is in or the maker's refund is confirmed; failed tries: 4, last error: the send \
             ended with an error after the claim was signed, next try at {} (seconds since the epoch)",
            entered + 30 + 3 * MINUTE
        )),
        "{refusal}"
    );
    let entries = json::to_string(&node.entries()).unwrap();
    assert!(entries.contains("no answer of"), "{entries}");
    let lines = [
        lines_at(Level::Error),
        lines_at(Level::Warn),
        lines_at(Level::Info),
        lines_at(Level::Debug),
    ]
    .concat();
    assert!(lines.iter().any(|line| line.contains("the claim send failed: ")));
    let record = String::from_utf8(node.file()).unwrap();
    for text in lines.iter().chain([&refusal, &entries, &record]) {
        assert!(!text.contains("example"), "a text names a host");
    }

    // Without tries the text is the one of every unfinished swap.
    let (swap, _) = Node::new(0).load();
    let refusal = block_on(swap.recover_funds()).unwrap_err();
    assert!(
        refusal.ends_with("Swap must be finished before recover funds attempt"),
        "{refusal}"
    );
}

/// The lines of the pauses: the warning counts the tries, and from the third failed one on the next try is said.
#[test]
fn the_lines_of_the_tries() {
    start_clock();
    let node = Node::new(clock() + 100 * HOUR);
    script(Chain {
        sends: (1..5).map(|n| kept(tx(n))).chain([Ok(tx(5))]).collect(),
        then_read: confirms(&[5]),
        ..Default::default()
    });
    node.run(followed::QUICK);
    let (swap, _) = node.load_finished();
    let warnings: Vec<String> = (1..5).map(|attempt| attempt_line(&swap, attempt)).collect();
    assert_eq!(lines_at(Level::Warn), warnings);
    let next = |secs: u64| {
        format!(
            "Swap {}: the next try to claim the ticker maker payment is in {secs} s",
            node.uuid
        )
    };
    assert_eq!(lines_at(Level::Info), [next(60), next(120)]);
}

impl Node {
    fn load_finished(&self) -> (TakerSwap, Option<TakerSwapCommand>) {
        let coin = || MmCoinEnum::Test(TestCoin::default());
        TakerSwap::load_from_saved(self.ctx.clone(), coin(), coin(), self.record()).unwrap()
    }
}

// ---- one loop for each family ----

/// The properties of a family that the stages ask the coin for.
struct Family {
    name: &'static str,
    claim_is_utxo: bool,
    has_read: bool,
}

/// One run for each family with the properties its coin has: tries that fail, an hour without an agreed answer, a claim
/// that is taken, and its confirmation after some hours. The stub coin has the answers of the family; that the real
/// coins answer these two questions so is tested in their own crate.
#[test]
fn the_tries_of_each_family_end_with_a_confirmed_claim() {
    let family = |name, claim_is_utxo, has_read| Family {
        name,
        claim_is_utxo,
        has_read,
    };
    for family in [
        family("UTXO", true, false),
        family("EVM", false, true),
        family("QRC20", true, false),
        family("Tendermint", false, false),
        family("ZHTLC", true, false),
    ] {
        let utxo = family.claim_is_utxo;
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        let entered = start_clock();
        let node = Node::new(entered + 8 * HOUR);
        let no_read = followed::Coin {
            has_read: family.has_read,
            ..HELD
        };
        let gone = followed::Coin {
            has_read: family.has_read,
            ..GONE
        };
        let claims: Vec<TransactionEnum> = (1..60).map(tx).collect();
        let about: Vec<_> = claims[..4]
            .iter()
            .map(|claim| (claim, gone))
            .chain(claims[4..].iter().map(|claim| (claim, no_read)))
            .collect();
        followed::coin_answers_about(&about);
        let (silent_from, silent_to) = (entered + 100, entered + 100 + HOUR);
        let confirmed_at = entered + 7 * HOUR;
        script(Chain {
            then_look: Some(Box::new(move |now| match (silent_from..silent_to).contains(&now) {
                true => Look::Unanswered,
                false => Look::Nothing,
            })),
            then_send: Some(Box::new(move |now, number| match now < silent_to {
                true if number <= 4 => kept(tx(number)),
                true => Err(no_tx_error()),
                false => Ok(tx(number)),
            })),
            reads_last: true,
            then_read: Some(Box::new(move |now, _| match now >= confirmed_at {
                true => Ok(()),
                false => pending(),
            })),
            ..Default::default()
        });
        let events = node.run(followed::QUICK);
        let sends = times_of(SEND);
        assert_eq!(events, claimed_by(sends.len() as u32), "{}", family.name);
        assert_eq!(node.record().is_success(), Ok(true), "{}", family.name);
        let sent_in_silence = sends.iter().filter(|at| (silent_from..silent_to).contains(at)).count();
        assert_eq!(sent_in_silence > 0, family.claim_is_utxo, "{}", family.name);
        assert_eq!(
            !times_of("broadcast").is_empty(),
            family.claim_is_utxo,
            "{}",
            family.name
        );
        assert_eq!(followed::asked_about(&tx(1)).0 > 0, family.has_read, "{}", family.name);
    }
}

// ---- the refund of the taker payment after the maker's refund ----

/// The maker's refund is confirmed and the taker payment is unspent: the maker's spend of it that the record holds
/// never got into the chain. The run goes on from the failure event into the refund stage, which refunds the taker
/// payment once, in the send stage and in the confirm stage, for a coin whose claim is a UTXO transaction and for one
/// that has the read of a kept transaction.
#[test]
fn an_unspent_taker_payment_is_refunded_after_the_maker_refund() {
    for confirm_stage in [false, true] {
        for utxo in [false, true] {
            TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
            start_clock();
            let node = match confirm_stage {
                false => Node::new(clock()),
                true => node_with_claim(clock()),
            };
            let looks = own_payment_in_order(vec![|| Ok(None)]);
            let refunds = refunds_of_the_taker_payment();
            script(Chain {
                sends: [Err(no_tx_error())].into(),
                reads_last: confirm_stage,
                looks: [Look::Refunded(tx(REFUND))].into(),
                then_read: confirms(&[REFUND]),
                ..Default::default()
            });
            let events = node.run(followed::QUICK);
            let case = format!("confirm stage {confirm_stage}, utxo {utxo}");
            assert_eq!(events.len(), 3, "{case}: {events:?}");
            assert!(
                failure_text(&events).ends_with("; the ticker taker payment is unspent"),
                "{case}"
            );
            assert_eq!(
                events[1..],
                [
                    TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(MY_REFUND)))),
                    TakerSwapEvent::Finished
                ],
                "{case}"
            );
            assert_eq!(refunds.get(), 1, "{case}");
            // The look of the claim stage, the look on entry to the refund stage and the look before the send.
            assert_eq!(looks.get(), 3, "{case}");
            let record = node.record();
            assert_eq!(
                record.maker_payment_settled.as_ref().map(|settled| settled.result),
                Some(MakerPaymentSettlement::Refunded),
                "{case}"
            );
            assert_eq!(record.is_success(), Ok(false), "{case}");
            assert!(!record.is_recoverable(), "{case}");
            let spends = record
                .events
                .iter()
                .filter(|saved| matches!(saved.event, TakerSwapEvent::TakerPaymentSpent(_)));
            assert_eq!(spends.count(), 1, "{case}");
        }
    }
}

/// The look at the taker payment at the maker's confirmed refund has no answer: the failure text names nothing, and the
/// refund stage looks itself and waits while its looks have no answer. A later "unspent" leads to the refund, a later
/// "spent" to the finish without an event.
#[test]
fn a_look_without_an_answer_leaves_the_decision_to_the_refund_stage() {
    let no_answer: OwnAnswer = || Err("no answer of node.example:443".to_owned());
    let cases: [(OwnAnswer, bool); 2] = [
        (|| Ok(None), true),
        (|| Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY)))), false),
    ];
    for (later, refunded) in cases {
        start_clock();
        let node = Node::new(clock());
        let looks = own_payment_in_order(vec![no_answer, no_answer, no_answer, later]);
        let refunds = refunds_of_the_taker_payment();
        script(Chain {
            sends: [Err(no_tx_error())].into(),
            looks: [Look::Refunded(tx(REFUND))].into(),
            ..Default::default()
        });
        let events = node.run(followed::QUICK);
        assert_eq!(
            failure_text(&events),
            format!(
                "The maker refunded its ticker payment in {}; the maker payment cannot be claimed",
                hash_of(&tx(REFUND))
            )
        );
        match refunded {
            true => {
                assert_eq!(events[1..], [
                    TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(MY_REFUND)))),
                    TakerSwapEvent::Finished
                ]);
                assert_eq!(refunds.get(), 1);
                assert_eq!(looks.get(), 5);
            },
            false => {
                assert_eq!(events[1..], [TakerSwapEvent::Finished]);
                assert_eq!(refunds.get(), 0);
                assert_eq!(looks.get(), 4);
                assert!(!node.record().is_recoverable());
            },
        }
        // The maker payment is not looked at again, and no claim is sent after the failure event.
        assert_eq!(times_of("look").len(), 1, "{:?}", ops());
        assert_eq!(times_of(SEND).len(), 1, "{:?}", ops());
    }
}

/// The taker payment is spent at the first look: the events are those of a run before this change, and no refund stage
/// runs.
#[test]
fn a_spent_taker_payment_at_the_first_look_ends_the_swap_as_before() {
    for confirm_stage in [false, true] {
        start_clock();
        let node = match confirm_stage {
            false => Node::new(clock()),
            true => node_with_claim(clock()),
        };
        let looks = own_payment_in_order(vec![|| Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY))))]);
        let refunds = refunds_of_the_taker_payment();
        script(Chain {
            sends: [Err(no_tx_error())].into(),
            reads_last: confirm_stage,
            looks: [Look::Refunded(tx(REFUND))].into(),
            ..Default::default()
        });
        refunded_text(&node.run(followed::QUICK));
        assert_eq!((looks.get(), refunds.get()), (1, 0), "confirm stage {confirm_stage}");
        assert!(!node.record().is_recoverable());
    }
}

/// CRD ch.51 T81 item 8: a refund that the chain shows without its transaction is a refund in the chain for the look at
/// the taker payment, as a refund with a transaction is.
#[test]
fn t81_a_refund_without_its_transaction_is_a_refund_for_the_look_at_the_taker_payment() {
    let answers: [OwnAnswer; 2] = [
        || Ok(Some(FoundSwapTxSpend::Refunded(tx(MY_REFUND)))),
        || Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)),
    ];
    for answer in answers {
        start_clock();
        let node = Node::new(clock());
        own_payment(answer);
        let (swap, _) = node.load();
        assert_eq!(
            block_on(swap.look_at_taker_payment(5.)),
            super::taker_claim::TakerPaymentLook::Refunded,
            "{:?}",
            answer()
        );
    }
}

/// A spend found by the look right before the refund is sent ends the refund stage: no event, nothing sent, and the
/// swap is not recoverable.
#[test]
fn a_spend_found_right_before_the_refund_is_sent_ends_the_swap_without_an_event() {
    start_clock();
    let node = Node::new(clock());
    let looks = own_payment_in_order(vec![|| Ok(None), || Ok(None), || {
        Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY + 10))))
    }]);
    let refunds = refunds_of_the_taker_payment();
    script(Chain {
        sends: [Err(no_tx_error())].into(),
        looks: [Look::Refunded(tx(REFUND))].into(),
        ..Default::default()
    });
    let events = node.run(followed::QUICK);
    assert!(failure_text(&events).ends_with("; the ticker taker payment is unspent"));
    assert_eq!(events[1..], [TakerSwapEvent::Finished]);
    assert_eq!((looks.get(), refunds.get()), (3, 0));
    let record = node.record();
    assert!(record.is_finished());
    assert!(!record.is_recoverable());
}

/// The refund stage finds a spend of the taker payment whose secret cannot be read: it does not end the stage, which
/// goes on with the refund as for an unspent payment. The node refuses that refund, so the run ends with
/// `TakerPaymentRefundFailed`, no second `TakerPaymentSpent` is written, the claim stage does not run again, and the
/// record is recoverable.
#[test]
fn a_spend_whose_secret_cannot_be_read_goes_on_with_the_refund() {
    start_clock();
    let node = Node::new(clock());
    own_payment_in_order(vec![|| Ok(None), || {
        Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY + 10))))
    }]);
    let refunds = Rc::new(std::cell::Cell::new(0));
    let counted = refunds.clone();
    TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
        counted.set(counted.get() + 1);
        MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
            "the node refused the refund".to_owned(),
        ))))
    });
    script(Chain {
        sends: [Err(no_tx_error())].into(),
        looks: [Look::Refunded(tx(REFUND))].into(),
        ..Default::default()
    });
    TestCoin::extract_secret_from_spend.mock_safe(|_, _, _| {
        MockResult::Return(Box::pin(futures::future::ready(Err(
            "no secret in this spend".to_owned()
        ))))
    });
    let events = node.run(followed::QUICK);
    assert_eq!(events.len(), 3, "{events:?}");
    match &events[1] {
        TakerSwapEvent::TakerPaymentRefundFailed(err) => {
            assert!(err.error.contains("the node refused the refund"), "{}", err.error)
        },
        other => panic!("{other:?}"),
    }
    assert_eq!(events[2], TakerSwapEvent::Finished);
    assert_eq!(refunds.get(), 1);
    let record = node.record();
    let spends = record
        .events
        .iter()
        .filter(|saved| matches!(saved.event, TakerSwapEvent::TakerPaymentSpent(_)));
    assert_eq!(spends.count(), 1);
    assert!(record.is_recoverable());
    assert_eq!(times_of(SEND).len(), 1, "{:?}", ops());
    assert_eq!(times_of("look").len(), 1, "{:?}", ops());
}

/// The refund stage finds a spend of the taker payment whose secret could not be read for an undetermined reason: the
/// stage waits, and a later look, whose secret proves itself, ends it without an event and without a refund. The
/// stage does not go on toward the refund meanwhile: the lock time is not asked for.
#[test]
fn a_spend_whose_secret_read_is_undetermined_waits_for_a_later_look() {
    start_clock();
    let node = Node::new(clock());
    own_payment_in_order(vec![|| Ok(None), || {
        Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY + 10))))
    }]);
    let refunds = refunds_of_the_taker_payment();
    script(Chain {
        sends: [Err(no_tx_error())].into(),
        looks: [Look::Refunded(tx(REFUND))].into(),
        ..Default::default()
    });
    let reads = Rc::new(std::cell::Cell::new(0));
    let counted = reads.clone();
    TestCoin::extract_secret_from_spend.mock_safe(move |_, _, _| {
        counted.set(counted.get() + 1);
        let answer = match counted.get() {
            1 => Err(undetermined("the spend could not be read", &[])),
            _ => Ok(SECRET.to_vec()),
        };
        MockResult::Return(Box::pin(futures::future::ready(answer)))
    });
    let gates = Rc::new(std::cell::Cell::new(0));
    let asked = gates.clone();
    TestCoin::can_refund_htlc.mock_safe(move |_, _| {
        asked.set(asked.get() + 1);
        MockResult::Return(Box::new(futures01::future::ok(coins::CanRefundHtlc::CanRefundNow)))
    });
    let events = node.run(followed::QUICK);
    assert_eq!(events[1..], [TakerSwapEvent::Finished]);
    assert_eq!((reads.get(), gates.get(), refunds.get()), (2, 0, 0));
    let record = node.record();
    assert!(record.is_finished());
    assert!(!record.is_recoverable());
}

/// A node that stopped after the failure event of either claim stage: the next start resumes the saved swap at its
/// refund stage, which refunds, because the saved swap says that the maker's refund is confirmed.
#[test]
fn a_resume_after_the_failure_event_refunds() {
    for confirm_stage in [false, true] {
        start_clock();
        let mut node = match confirm_stage {
            false => Node::new(clock()),
            true => node_with_claim(clock()),
        };
        let swap = node.load().0;
        let event = match confirm_stage {
            false => TakerSwapEvent::MakerPaymentSpendFailed("the maker refunded".into()),
            true => TakerSwapEvent::MakerPaymentSpendConfirmFailed("the maker refunded".into()),
        };
        block_on(save_my_taker_swap_event(&node.ctx, &swap, TakerSavedEvent {
            timestamp: 5,
            event,
        }))
        .unwrap();
        let looks = own_payment_in_order(vec![|| Ok(None)]);
        let refunds = refunds_of_the_taker_payment();
        script(Chain::default());
        let (_, command) = node.load();
        assert!(matches!(command, TakerSwapCommand::RefundTakerPayment), "{command:?}");
        assert_eq!(node.restart(followed::QUICK), [
            TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(MY_REFUND)))),
            TakerSwapEvent::Finished
        ]);
        assert_eq!((looks.get(), refunds.get()), (2, 1), "confirm stage {confirm_stage}");
        assert!(ops().is_empty(), "{:?}", ops());
    }
}

/// Without the member `maker_payment_settled` with the result `refunded`, the refund stage hands a record that holds
/// the maker's spend of the taker payment back to the claim stages, as before: a record with the result `claimed`, and
/// an older record that ends with a failed claim send and has no member. Nothing is looked at and no refund is built.
#[test]
fn without_the_refunded_member_the_refund_stage_hands_the_swap_back_to_the_claim() {
    type Change = fn(&mut TakerSavedSwap);
    let cases: [(&str, bool, Change); 4] = [
        ("claimed, failed send", false, |record| {
            record.maker_payment_settled = Some(MakerPaymentSettled {
                result: MakerPaymentSettlement::Claimed,
                at: 1,
            })
        }),
        ("claimed, failed confirmation", true, |record| {
            record.maker_payment_settled = Some(MakerPaymentSettled {
                result: MakerPaymentSettlement::Claimed,
                at: 1,
            })
        }),
        ("older record, failed send", false, |_| ()),
        ("older record, failed confirmation", true, |_| ()),
    ];
    for (name, confirm_stage, change) in cases {
        start_clock();
        let node = match confirm_stage {
            false => Node::new(clock()).after(TakerSwapEvent::MakerPaymentSpendFailed("the send failed".into())),
            true => {
                node_with_claim(clock()).after(TakerSwapEvent::MakerPaymentSpendConfirmFailed("not confirmed".into()))
            },
        };
        let mut record = node.record();
        change(&mut record);
        block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
        let looks = own_payment_in_order(vec![|| Ok(None)]);
        let refunds = refunds_of_the_taker_payment();
        let (swap, command) = node.load();
        assert!(matches!(command, TakerSwapCommand::RefundTakerPayment), "{name}");
        let (next, events) = block_on(swap.refund_stage(refund_pace())).unwrap();
        let handed_over = match confirm_stage {
            false => matches!(next, Some(TakerSwapCommand::SpendMakerPaymentAfterFailedSend)),
            true => matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
        };
        assert!(handed_over, "{name}: {next:?}");
        assert!(events.is_empty(), "{name}");
        assert_eq!((looks.get(), refunds.get()), (0, 0), "{name}");
    }
}

/// The recoverable flag of a record whose saved swap says that the maker payment was refunded: true only after a
/// failed refund stage without a refund of the taker payment. A record with the result `claimed` stays not
/// recoverable, and a record without the member keeps its rule.
#[test]
fn the_flag_of_a_record_whose_maker_payment_was_refunded() {
    start_clock();
    let failed: TakerSwapEvent = TakerSwapEvent::TakerPaymentRefundFailed("the node refused the refund".into());
    let base = Node::new(clock())
        .after(TakerSwapEvent::MakerPaymentSpendFailed("the maker refunded".into()))
        .record();
    let with = |events: Vec<TakerSwapEvent>, result: Option<MakerPaymentSettlement>| {
        let mut record: TakerSavedSwap = json::from_value(json::to_value(&base).unwrap()).unwrap();
        for event in events.into_iter().chain([TakerSwapEvent::Finished]) {
            record.events.push(TakerSavedEvent { timestamp: 0, event });
        }
        record.maker_payment_settled = result.map(|result| MakerPaymentSettled { result, at: 1 });
        record
    };
    let refunded = Some(MakerPaymentSettlement::Refunded);
    let cases: [(&str, TakerSavedSwap, bool); 7] = [
        ("refund failed", with(vec![failed.clone()], refunded), true),
        (
            "refunded",
            with(
                vec![TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(MY_REFUND))))],
                refunded,
            ),
            false,
        ),
        (
            "refund failed, then refunded by a watcher",
            with(
                vec![
                    failed.clone(),
                    TakerSwapEvent::TakerPaymentRefundedByWatcher(ident(&tx(MY_REFUND))),
                ],
                refunded,
            ),
            false,
        ),
        ("ended on a found spend", with(vec![], refunded), false),
        (
            "claimed, refund failed",
            with(vec![failed.clone()], Some(MakerPaymentSettlement::Claimed)),
            false,
        ),
        ("no member, failed send", with(vec![], None), true),
        ("no member, refund failed", with(vec![failed], None), true),
    ];
    for (name, record, recoverable) in cases {
        assert_eq!(record.is_recoverable(), recoverable, "{name}");
    }
}

/// `recover_funds_of_swap` and its preview for a record whose refund stage failed after the maker's refund: the taker
/// payment is looked at first. Unspent: it is refunded; spent: refused with a text that names the spend, and nothing is
/// built; refunded already: answered as for any taker refund. The maker payment is never looked at or claimed.
#[test]
fn the_recovery_of_a_record_whose_refund_failed_after_the_maker_refund() {
    start_clock();
    let node = Node::new(clock());
    let swap = node.load().0;
    block_on(save_my_taker_swap_event(&node.ctx, &swap, TakerSavedEvent {
        timestamp: 5,
        event: TakerSwapEvent::MakerPaymentSpendFailed("the maker refunded".into()),
    }))
    .unwrap();
    let node = node
        .after(TakerSwapEvent::TakerPaymentRefundFailed(
            "the node refused the refund".into(),
        ))
        .after(TakerSwapEvent::Finished);
    assert!(node.record().is_recoverable());
    // The taker payment pays the script of the node's own key, which the recovery then signs with.
    let own_key = node.ctx.secp256k1_key_pair().public().to_vec();
    TestCoin::check_payment_pays_htlc.mock_safe(move |_, _, first, _, _, _| {
        let check = match first == own_key.as_slice() {
            true => coins::HtlcPaymentCheck::Pays,
            false => coins::HtlcPaymentCheck::PaysAnotherScript {
                payment_id: "abcd".to_owned(),
            },
        };
        MockResult::Return(Box::pin(futures::future::ready(Ok(check))))
    });
    let cases: [(OwnAnswer, Result<(), String>); 3] = [
        (|| Ok(None), Ok(())),
        (
            || Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY + 10)))),
            Err(format!(
                "The ticker taker payment was spent by tx {}, so it cannot be refunded; the maker's refund of the \
                 maker payment is confirmed, and nothing was built",
                hash_of(&tx(SPENT_BY + 10))
            )),
        ),
        (
            || Ok(Some(FoundSwapTxSpend::Refunded(tx(MY_REFUND)))),
            Err(format!(
                "Taker payment has been refunded already by transaction {}",
                hash_of(&tx(MY_REFUND))
            )),
        ),
    ];
    for (answer, expected) in cases {
        script(Chain::default());
        own_payment_in_order(vec![answer]);
        let refunds = refunds_of_the_taker_payment();
        let (swap, _) = node.load_finished();

        let stages = Arc::new(RecoveryStages::preview_only());
        let preview = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
        match &expected {
            Ok(()) => assert_eq!(
                stages.would_send(),
                Some((RecoveredSwapAction::RefundedMyPayment, "ticker".to_owned())),
                "{preview:?}"
            ),
            Err(text) => {
                assert_eq!(stages.would_send(), None);
                let refusal = preview.unwrap_err();
                assert!(refusal.contains(text.as_str()), "{refusal}");
            },
        }
        assert_eq!(refunds.get(), 0, "the preview built a refund");

        let answer =
            block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, Arc::new(RecoveryStages::default())));
        match expected {
            Ok(()) => {
                let recovered = answer.unwrap();
                assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
                assert_eq!(recovered.coin, "ticker");
                assert_eq!(refunds.get(), 1);
            },
            Err(text) => {
                let refusal = answer.unwrap_err();
                assert!(refusal.contains(text.as_str()), "{refusal}");
                assert_eq!(refunds.get(), 0);
            },
        }
        assert!(
            ops().is_empty(),
            "the maker payment was looked at or claimed: {:?}",
            ops()
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Plan `claim-care-by-chain-time`, step A1: the taker's care of its claim
// ---------------------------------------------------------------------------------------------------------------------

/// The 30 days after the swap's last lock time (here 5 hours after the maker lock) end the confirm stage with the failed
/// event of the stage and the finish: nothing is claimed, broadcast or refunded after it.
#[test]
fn the_confirm_stage_ends_30_days_after_the_last_lock_time_and_sends_nothing_after_it() {
    let entered = start_clock();
    let node = node_with_claim(entered + HOUR);
    let refunds = refunds_of_the_taker_payment();
    script(Chain {
        reads_last: true,
        ..Default::default()
    });
    let pace = ClaimWaitPacing {
        care_limit_secs: 5 * HOUR,
        ..scripted_pace()
    };
    let (swap, command) = node.load();
    let events = block_on(drive_at(&swap, command, followed::QUICK, pace));
    match events.as_slice() {
        [TakerSwapEvent::MakerPaymentSpendConfirmFailed(err), TakerSwapEvent::Finished] => {
            assert!(
                err.error
                    .starts_with(crate::mm2::lp_swap::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE),
                "{}",
                err.error
            );
            assert!(err.error.contains("30 days after the last lock time"), "{}", err.error);
            assert!(err.error.contains("recover_funds_of_swap applies"), "{}", err.error);
        },
        other => panic!("{other:?}"),
    }
    assert!(times_of(SEND).is_empty() && times_of("broadcast").is_empty());
    assert_eq!(refunds.get(), 0, "no refund follows");
    let ended = clock();
    assert!(
        ended >= entered + 6 * HOUR && ended <= entered + 6 * HOUR + 11 * MINUTE,
        "ended {} s after the start",
        ended - entered
    );
}

/// Urgency: the maker coin's refund gate is asked about the maker payment, with its lock time, in each round until it
/// answers "can refund now"; an answer that cannot be read counts as "not yet"; the open race is said once with the swap
/// id, and the stage reads and looks every 10 minutes at most, past one hour and past 24 hours after the lock time,
/// until the claim is confirmed.
#[test]
fn the_race_is_said_once_and_the_confirm_stage_keeps_its_interval_past_24_hours() {
    let entered = start_clock();
    let lock = entered - 30 * HOUR;
    let node = node_with_claim(lock);
    script(Chain {
        reads_last: true,
        gates: [Err("no node answers".to_owned()), Ok(CanRefundHtlc::HaveToWait(30))].into(),
        then_gate: Some(Box::new(|_| Ok(CanRefundHtlc::CanRefundNow))),
        then_read: Some(Box::new(move |now, _| match now >= entered + 3 * HOUR {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    let locks = with_chain(|c| c.gate_locks.clone());
    assert_eq!(locks.len(), 3, "asked until it opens: {locks:?}");
    assert!(locks.iter().all(|asked| *asked == lock));
    let opened: Vec<String> = lines_at(Level::Info)
        .into_iter()
        .filter(|line| line.contains("can now refund"))
        .collect();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(
        opened[0].starts_with(&format!("Swap {}:", id_for_log(&node.uuid))),
        "{opened:?}"
    );
    let pauses = pauses(&times_of("look"));
    assert!(pauses.iter().all(|pause| *pause <= 10 * MINUTE + 15), "{pauses:?}");
    assert!(times_of(SEND).is_empty());
}

/// The pauses between the tries to send the claim, 30 hours after the lock time: with the race open they stay at five
/// minutes at most and the hourly step is not taken; without it they are an hour apart. The quick tries are the same.
#[test]
fn with_the_race_open_the_tries_are_not_an_hour_apart_past_24_hours() {
    let run = |race: bool| -> Vec<u64> {
        let entered = start_clock();
        let node = Node::new(entered - 30 * HOUR);
        script(Chain {
            then_send: Some(Box::new(move |now, _| match now >= entered + 3 * HOUR {
                true => Ok(tx(7)),
                false => Err(no_tx_error()),
            })),
            then_read: confirms(&[7]),
            then_gate: race.then(|| -> Box<dyn FnMut(u64) -> Result<CanRefundHtlc, String>> {
                Box::new(|_| Ok(CanRefundHtlc::CanRefundNow))
            }),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), claimed_by(7));
        pauses(&times_of(SEND))
    };
    let open = run(true);
    assert_eq!(open[..5], [15, 15, MINUTE, 2 * MINUTE, 5 * MINUTE]);
    assert!(open.iter().all(|pause| *pause <= 5 * MINUTE), "{open:?}");
    assert!(open.len() > 30, "the tries go on every five minutes: {}", open.len());
    let closed = run(false);
    assert_eq!(closed[..4], [15, 15, HOUR, HOUR]);
}

/// `recover_funds_of_swap` on a taker swap in the state that the 30-day end leaves, `MakerPaymentSpendConfirmFailed` and
/// `Finished` after the recorded claim: a claim that reads mined and failed is sent once, a claim that cannot be read
/// sends nothing, and a second call sends nothing more than the first did. The taker payment is never refunded.
#[test]
fn recovery_after_the_30_day_end_sends_what_the_state_needs_once() {
    let entered = start_clock();
    let node = node_with_claim(entered + HOUR);
    let refunds = refunds_of_the_taker_payment();
    script(Chain {
        reads_last: true,
        ..Default::default()
    });
    let pace = ClaimWaitPacing {
        care_limit_secs: 5 * HOUR,
        ..scripted_pace()
    };
    let (swap, command) = node.load();
    let events = block_on(drive_at(&swap, command, followed::QUICK, pace));
    assert!(matches!(events.as_slice(), [
        TakerSwapEvent::MakerPaymentSpendConfirmFailed(_),
        TakerSwapEvent::Finished
    ]));
    let (swap, _) = node.load_finished();

    // A claim that cannot be read: nothing is sent.
    script(Chain {
        reads: [pending()].into(),
        ..Default::default()
    });
    let first = block_on(swap.recover_funds());
    assert!(times_of(SEND).is_empty(), "{first:?} {:?}", ops());
    assert_eq!(refunds.get(), 0);

    // A claim that was mined and failed: sent again once; the second call sends nothing more.
    script(Chain {
        reads: [failed(&tx(1))].into(),
        ..Default::default()
    });
    let again = block_on(swap.recover_funds());
    let sent = times_of(SEND).len();
    assert!(sent <= 1, "{again:?} {:?}", ops());
    script(Chain {
        reads: [pending()].into(),
        ..Default::default()
    });
    let _ = block_on(swap.recover_funds());
    assert!(times_of(SEND).is_empty(), "no second send: {:?}", ops());
    assert_eq!(refunds.get(), 0, "the taker payment is not refunded");
}

/// Decision 9, the crash window: a record whose last event is a failed event of the claim care resumes at the refund
/// step, and 30 days after the swap's last lock time or later it finishes instead, without a refund attempt; before
/// that time the resume keeps its way.
#[test]
fn a_resume_after_the_failed_event_of_the_care_finishes_only_past_the_30_days() {
    let now = common::now_ms() / 1000;
    let failed = |confirm: bool| match confirm {
        true => TakerSwapEvent::MakerPaymentSpendConfirmFailed("the care ended".to_owned().into()),
        false => TakerSwapEvent::MakerPaymentSpendFailed("the care ended".to_owned().into()),
    };
    for confirm in [true, false] {
        let (swap, command) = Node::new(now - 31 * 86_400).after(failed(confirm)).load();
        drop(swap);
        assert!(matches!(command, TakerSwapCommand::Finish), "{command:?}");
        let (swap, command) = Node::new(now - 5 * 86_400).after(failed(confirm)).load();
        drop(swap);
        assert!(matches!(command, TakerSwapCommand::RefundTakerPayment), "{command:?}");
    }
}

/// The 30 days after the swap's last lock time end the tries to send the claim with the failed event of the stage:
/// nothing is looked at, sent or refunded after it.
#[test]
fn the_tries_to_send_the_claim_end_30_days_after_the_last_lock_time() {
    let entered = start_clock();
    let node = Node::new(entered - 6 * HOUR);
    let refunds = refunds_of_the_taker_payment();
    script(Chain::default());
    let pace = ClaimWaitPacing {
        care_limit_secs: 5 * HOUR,
        ..scripted_pace()
    };
    let (swap, command) = node.load();
    let events = block_on(drive_at(&swap, command, followed::QUICK, pace));
    match events.as_slice() {
        [TakerSwapEvent::MakerPaymentSpendFailed(err), TakerSwapEvent::Finished] => {
            assert!(err.error.contains("30 days after the last lock time"), "{}", err.error);
            assert!(err.error.contains("recover_funds_of_swap applies"), "{}", err.error);
        },
        other => panic!("{other:?}"),
    }
    assert!(ops().is_empty(), "{:?}", ops());
    assert_eq!(refunds.get(), 0);
}

/// A restart in the middle of the claim care: the stage is stopped after two hours, the record is loaded by a new
/// start of the node, and the care reaches the same 30-day end.
#[test]
fn a_restart_in_the_middle_of_the_care_reaches_the_same_end() {
    let entered = start_clock();
    let mut node = node_with_claim(entered + HOUR);
    let refunds = refunds_of_the_taker_payment();
    let ctx = node.ctx.clone();
    script(Chain {
        reads_last: true,
        then_read: Some(Box::new(move |now, _| {
            if now >= entered + 2 * HOUR {
                ctx.stop().unwrap();
            }
            pending()
        })),
        ..Default::default()
    });
    let pace = || ClaimWaitPacing {
        care_limit_secs: 5 * HOUR,
        ..scripted_pace()
    };
    let (swap, command) = node.load();
    assert!(block_on(drive_at(&swap, command, followed::QUICK, pace())).is_empty());
    assert!(clock() < entered + 4 * HOUR, "the first run ended in the middle");

    node.ctx = context(&node.dir);
    script(Chain {
        reads_last: true,
        ..Default::default()
    });
    let (swap, command) = node.load();
    let events = block_on(drive_at(&swap, command, followed::QUICK, pace()));
    match events.as_slice() {
        [TakerSwapEvent::MakerPaymentSpendConfirmFailed(err), TakerSwapEvent::Finished] => {
            assert!(err.error.contains("30 days after the last lock time"), "{}", err.error)
        },
        other => panic!("{other:?}"),
    }
    assert!(clock() >= entered + 6 * HOUR);
    assert!(times_of(SEND).is_empty() && times_of("broadcast").is_empty());
    assert_eq!(refunds.get(), 0);
}

/// The resends of a claim that was mined and failed, 24 hours past the lock time: with the race open they are 600 s
/// apart at most (as the broadcasts of R138 are); without it they are an hour apart, as before.
#[test]
fn with_the_race_open_the_resends_of_a_failed_claim_are_10_minutes_apart() {
    let run = |race: bool| -> Vec<u64> {
        let entered = start_clock();
        let lock = entered - 26 * HOUR;
        let node = node_with_claim(lock);
        script(Chain {
            then_read: Some(Box::new(move |now, _| match now >= entered + 5 * HOUR {
                true => Ok(()),
                false => failed(&tx(1)),
            })),
            then_send: Some(Box::new(|_, _| Err(no_tx_error()))),
            then_gate: race.then(|| -> ThenGate { Box::new(|_| Ok(CanRefundHtlc::CanRefundNow)) }),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), CONFIRMED);
        let mut resends = times_of("send Some(OneAndAHalf)");
        resends.extend(times_of("send Some(Double)"));
        resends.extend(times_of("send Some(Triple)"));
        resends.sort_unstable();
        pauses(&resends)
    };
    let open = run(true);
    assert!(open.len() > 10, "{open:?}");
    assert!(open[2..].iter().all(|pause| *pause <= 10 * MINUTE + 15), "{open:?}");
    let closed = run(false);
    assert!(closed[2..].iter().all(|pause| *pause >= HOUR), "{closed:?}");
}
