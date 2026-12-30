//! The payment step of a legacy swap on a coin that saves its payment before the broadcast: the first send, the wait
//! for a block after a refusal because too many transactions of the wallet wait, the resend, the new payment for a
//! dead one, the deadline, the stop of the node, and the restart. Every test runs for the maker and for the taker.
//!
//! The step runs from the swap's record on disk, as a kick-start runs it, and its events go through the decision and
//! the save of the run loop. The coin is scripted: it keeps a chain of its own on the test thread. Each signature gives
//! a distinct transaction that spends one output of the wallet as its first input, and the chain, not the test, says
//! which payments can still be mined.

use super::super::maker_swap::{MakerSwap, MakerSwapEvent};
use super::super::resumed_payment::{wait_lines_naming, ResumedPaymentPacing};
use super::super::taker_swap::{TakerSwap, TakerSwapEvent};
use super::super::terminal_report_tests::{record, Outcome, Role};
use super::super::{my_swaps_dir, recorded_by_maker, recorded_by_taker};
use super::*;
use coins::utxo::UtxoTx;
use coins::{MarketCoinOps, MmCoin, SwapOps, TestCoin};
use common::block_on;
use crypto::privkey::key_pair_from_seed;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::{MockResult, Mockable};
use serde_json::json;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

const CHAIN_REFUSAL: &str = "64: too-long-mempool-chain, too many unconfirmed ancestors [limit: 25]";
const OTHER_REFUSAL: &str = "bad-txns-inputs-missingorspent";
const MIN_FEE_REFUSAL: &str = "66: insufficient fee";
const NOT_SAVED: &str = "the signed payment transaction was not saved, so it was not broadcast";
const PLACEHOLDER: &str = "<signed payment transaction>";

/// How long after the validated taker fee the maker can still send its payment.
const TAKER_WAIT_FOR_MAKER_PAYMENT_SECS: u64 = 600;

/// The waits of an undetermined already-sent question at the start of the step.
const PACING: ResumedPaymentPacing = ResumedPaymentPacing {
    fast_interval_secs: 0.01,
    fast_attempts: 3,
    fast_window_secs: 600.,
    slow_interval_secs: 0.01,
};

/// What the step asked the coin for, in order. A payment is named by the number of its signature, from 1 on.
#[derive(Clone, Debug, PartialEq)]
enum Ask {
    Question,
    Sign(u32),
    Broadcast(u32),
    Resend(u32),
    Dead(u32),
    /// The copy published before the broadcast of a payment (CRD ch.09 §9.10B B10).
    Copy(u32),
}

type Action = Box<dyn FnOnce(&mut World)>;

/// The scripted chain and its node.
struct World {
    ctx: MmArc,
    uuid: Uuid,
    role: PaymentRole,
    asks: Vec<Ask>,
    /// The first input of each signed payment, by its number.
    inputs: HashMap<u32, u8>,
    /// The output of the wallet that the next signature spends.
    free_output: u8,
    /// How many versions one send signs: every one but the last is refused for its fee.
    versions: u32,
    /// How the node refuses a broadcast; the answer quotes the transaction. `None` accepts it.
    refusal: Option<&'static str>,
    /// The payments that a node holds, waiting or in a block.
    held: Vec<u32>,
    /// The outputs that another transaction in a block spends.
    spent_in_a_block: HashSet<u8>,
    /// What the dead check answers in place of the truth.
    dead_answer: Option<Result<bool, String>>,
    /// What the already-sent question answers in place of the truth.
    question_error: Option<&'static str>,
    /// Whether the send never returns after a broadcast that the node took.
    hangs_after_broadcast: bool,
    height: u64,
    /// Whether the height can be read.
    height_is_read: bool,
    /// What each new block brings, in order. A block comes with the second read of the height after the last one.
    blocks: std::collections::VecDeque<Action>,
    reads_since_block: u32,
    /// What happens at the already-sent question of a number, counted from 1 over the whole test.
    at_question: HashMap<usize, Action>,
    /// What happens after the save of the payment of a number and before its broadcast.
    after_save: HashMap<u32, Action>,
    /// What happens before the save of the payment of a number.
    before_save: HashMap<u32, Action>,
    args: Vec<SwapPaymentArgs>,
}

thread_local! {
    static WORLD: RefCell<Option<World>> = const { RefCell::new(None) };
}

fn world<T>(f: impl FnOnce(&mut World) -> T) -> T {
    WORLD.with(|world| f(world.borrow_mut().as_mut().expect("the test has a scripted chain")))
}

fn tx(number: u32) -> TransactionEnum {
    UtxoTx {
        lock_time: number,
        ..UtxoTx::default()
    }
    .into()
}

fn bytes(number: u32) -> Vec<u8> { tx(number).tx_hex() }

fn hex_of(number: u32) -> String { hex::encode(bytes(number)) }

impl World {
    fn number_of(&self, bytes: &[u8]) -> Option<u32> {
        self.inputs.keys().copied().find(|number| tx(*number).tx_hex() == bytes)
    }

    /// The error of a refused broadcast keeps the transaction, and its text quotes it.
    fn broadcast(&mut self, number: u32, refusal: Option<&str>) -> Result<TransactionEnum, TransactionErr> {
        if let Some(refusal) = refusal {
            let text = format!("{refusal} [{}]", hex_of(number));
            return Err(TransactionErr::TxRecoverable(tx(number), text));
        }
        assert!(
            !self.spent_in_a_block.contains(&self.inputs[&number]),
            "a payment whose input is spent in a block was accepted"
        );
        if !self.held.contains(&number) {
            self.held.push(number);
        }
        self.assert_one_payment_at_most();
        Ok(tx(number))
    }

    /// Two payments that a node holds spend one output: they can never both be mined.
    fn assert_one_payment_at_most(&self) {
        let outputs: HashSet<u8> = self.held.iter().map(|number| self.inputs[number]).collect();
        assert!(outputs.len() <= 1, "two payments of the swap can both be mined");
    }

    fn count(&self, ask: impl Fn(&Ask) -> bool) -> usize { self.asks.iter().filter(|a| ask(a)).count() }

    /// The next signature: the number of the payment and the refusal of its broadcast.
    fn sign(&mut self) -> u32 {
        let number = self.inputs.len() as u32 + 1;
        self.inputs.insert(number, self.free_output);
        self.asks.push(Ask::Sign(number));
        number
    }
}

fn signed() -> usize { world(|w| w.inputs.len()) }

fn asks() -> Vec<Ask> { world(|w| w.asks.clone()) }

fn asked_since(position: usize) -> Vec<Ask> { world(|w| w.asks[position..].to_vec()) }

fn take_action(pick: impl FnOnce(&mut World) -> Option<Action>) {
    if let Some(action) = world(pick) {
        world(action);
    }
}

/// The scripted send: it signs `versions` payments on one output, and hands each to the save before its broadcast. At
/// each broadcast the record holds the bytes.
async fn send(save: SaveSignedFee) -> Result<TransactionEnum, TransactionErr> {
    let versions = world(|w| w.versions);
    let mut refused = None;
    for version in 1..=versions {
        let number = world(World::sign);
        take_action(|w| w.before_save.remove(&number));
        if let Err(e) = save(bytes(number)).await {
            return Err(TransactionErr::Plain(format!("{NOT_SAVED}: {e}")));
        }
        take_action(|w| w.after_save.remove(&number));
        let (ctx, uuid, role) = world(|w| (w.ctx.clone(), w.uuid, w.role));
        let held = load_signed_payment(&ctx, uuid, role).await.unwrap();
        assert_eq!(held, Some(bytes(number)), "the payment is saved before its broadcast");
        let sent = world(|w| {
            w.asks.push(Ask::Broadcast(number));
            let refusal = if version < versions {
                Some(MIN_FEE_REFUSAL)
            } else {
                w.refusal
            };
            w.broadcast(number, refusal)
        });
        match sent {
            Ok(tx) => {
                if world(|w| w.hangs_after_broadcast) {
                    futures::future::pending::<()>().await;
                }
                return Ok(tx);
            },
            Err(e) => refused = Some(e),
        }
    }
    Err(refused.expect("a send signs one version at least"))
}

fn question() -> Result<Option<TransactionEnum>, String> {
    let nth = world(|w| {
        w.asks.push(Ask::Question);
        w.count(|ask| *ask == Ask::Question)
    });
    take_action(|w| w.at_question.remove(&nth));
    world(|w| match w.question_error {
        Some(error) => Err(error.to_owned()),
        None => Ok(w.held.first().map(|number| tx(*number))),
    })
}

fn script_coin() {
    TestCoin::ticker.mock_safe(|_| MockResult::Return("RIN"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::saves_payment_before_broadcast.mock_safe(|_| MockResult::Return(true));
    TestCoin::check_if_my_payment_sent
        .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::result(question()))));
    TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| panic!("the payment is not saved first"));
    TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| panic!("the payment is not saved first"));
    TestCoin::send_payment_saved_first.mock_safe(|_, args, save| {
        world(|w| w.args.push(args.clone()));
        MockResult::Return(Box::pin(async move { Some(send(save).await) }))
    });
    TestCoin::broadcast_saved_payment.mock_safe(|_, saved| {
        let sent = world(|w| {
            let number = w
                .number_of(saved)
                .expect("the saved bytes are those of a signed payment");
            w.asks.push(Ask::Resend(number));
            let refusal = w.refusal;
            w.broadcast(number, refusal)
                .map_err(|e| TransactionErr::Plain(e.get_plain_text_format()))
        });
        MockResult::Return(Box::pin(futures::future::ready(Some(sent))))
    });
    TestCoin::is_saved_payment_dead.mock_safe(|_, saved, _| {
        let dead = world(|w| {
            let number = w
                .number_of(saved)
                .expect("the saved bytes are those of a signed payment");
            w.asks.push(Ask::Dead(number));
            let truth = w.spent_in_a_block.contains(&w.inputs[&number]);
            w.dead_answer.clone().unwrap_or(Ok(truth))
        });
        MockResult::Return(Box::pin(futures::future::ready(dead)))
    });
    TestCoin::tx_enum_from_bytes.mock_safe(|_, bytes| {
        let number = world(|w| w.number_of(bytes));
        MockResult::Return(number.map(tx).ok_or_else(|| "not a payment of the test".to_owned()))
    });
    TestCoin::current_block.mock_safe(|_| {
        let block = world(|w| {
            w.reads_since_block += 1;
            if w.reads_since_block < 2 {
                return None;
            }
            let block = w.blocks.pop_front()?;
            w.reads_since_block = 0;
            w.height += 1;
            Some(block)
        });
        if let Some(block) = block {
            world(block);
        }
        let height = world(|w| {
            if w.height_is_read {
                Ok(w.height)
            } else {
                Err("no answer".to_owned())
            }
        });
        MockResult::Return(Box::new(futures01::future::result(height)))
    });
}

/// One swap whose next step is the payment: its node, its record and its scripted chain.
struct Swap {
    ctx: MmArc,
    uuid: Uuid,
    role: Role,
    dbdir: std::path::PathBuf,
}

impl Drop for Swap {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dbdir); }
}

fn node(dbdir: &std::path::Path) -> MmArc {
    let ctx = MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
        .with_secp256k1_key_pair(key_pair_from_seed("the payment of a swap waits for a block").unwrap())
        .into_mm_arc();
    std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
    ctx
}

/// What one run of the payment step left.
#[derive(Debug)]
struct End {
    /// The bytes of the payment-sent event.
    sent: Option<Vec<u8>>,
    /// The text of the payment-failed event and the bytes it keeps.
    failed: Option<(String, Option<Vec<u8>>)>,
    /// Whether the run loop saves the event.
    is_saved: bool,
}

impl End {
    fn number_sent(&self) -> u32 {
        let sent = self.sent.as_ref().expect("the payment was sent");
        world(|w| w.number_of(sent)).expect("the sent payment is one of the test")
    }

    fn failure(&self) -> (&str, Option<u32>) {
        let (text, kept) = self.failed.as_ref().expect("the payment failed");
        for number in 1..=signed() as u32 {
            assert!(!text.contains(&hex_of(number)), "the text holds signed bytes: {text}");
        }
        let kept = kept
            .as_ref()
            .map(|kept| world(|w| w.number_of(kept)).expect("the kept payment is one of the test"));
        (text, kept)
    }
}

/// How far ahead of the deadline the tests that do not end at it run, in seconds.
const IN_TIME: i64 = 1_000;

/// How long a step may run before it reaches the point where its test cuts it, in seconds.
const CUT_BOUND_SECS: u64 = 60;

/// A cut point: the step waits for a block and no scripted block is left. It read the height twice since the last
/// block, or since the start, and nothing came.
fn waiting_with_no_block_left(w: &World) -> bool { w.blocks.is_empty() && w.reads_since_block >= 2 }

/// A cut point: the node took the payment of the last broadcast, and the send does not return.
fn hanging_after_a_broadcast(w: &World) -> bool {
    w.hangs_after_broadcast && matches!(w.asks.last(), Some(Ask::Broadcast(number)) if w.held.contains(number))
}

impl Swap {
    /// A swap whose payment can be sent for `secs` more seconds.
    fn new(role: Role, secs: i64) -> Swap {
        let dbdir = std::env::temp_dir().join(format!("kdf-payment-retry-{}", Uuid::new_v4()));
        let swap = Swap {
            ctx: node(&dbdir),
            uuid: Uuid::new_v4(),
            role,
            dbdir,
        };
        let saved = match record(swap.uuid, role, "RIN", "RIN", Outcome::PaymentSendFailure, false) {
            SavedSwap::Maker(mut maker) => {
                // The payment-failed event and `Finished` go.
                maker.events.truncate(maker.events.len() - 2);
                maker.signed_payment = None;
                SavedSwap::Maker(recorded_by_maker(maker, &swap.ctx))
            },
            SavedSwap::Taker(mut taker) => {
                taker.events.truncate(taker.events.len() - 2);
                taker.signed_payment = None;
                SavedSwap::Taker(recorded_by_taker(taker, &swap.ctx))
            },
        };
        block_on(saved.save_to_db(&swap.ctx)).unwrap();
        swap.move_deadline(secs);
        WORLD.with(|world| {
            *world.borrow_mut() = Some(World {
                ctx: swap.ctx.clone(),
                uuid: swap.uuid,
                role: swap.payment_role(),
                asks: vec![],
                inputs: HashMap::new(),
                free_output: 1,
                versions: 1,
                refusal: None,
                held: vec![],
                spent_in_a_block: HashSet::new(),
                dead_answer: None,
                question_error: None,
                hangs_after_broadcast: false,
                height: 100,
                height_is_read: true,
                blocks: Default::default(),
                reads_since_block: 0,
                at_question: HashMap::new(),
                after_save: HashMap::new(),
                before_save: HashMap::new(),
                args: vec![],
            })
        });
        script_coin();
        swap
    }

    fn payment_role(&self) -> PaymentRole {
        match self.role {
            Role::Maker => PaymentRole::Maker,
            Role::Taker => PaymentRole::Taker,
        }
    }

    fn change_record(&self, change: impl FnOnce(&mut SavedSwap)) {
        let mut saved = block_on(SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid))
            .unwrap()
            .unwrap();
        change(&mut saved);
        block_on(saved.save_to_db(&self.ctx)).unwrap();
    }

    /// The swap started now, and the time for its payment ends in `secs` seconds. For the maker it is the wait of the
    /// taker that ends then.
    fn move_deadline(&self, secs: i64) {
        let now = now_ms() / 1000;
        let end = (now as i64 + secs) as u64;
        self.change_record(|saved| match saved {
            SavedSwap::Maker(maker) => {
                for saved in maker.events.iter_mut() {
                    match &mut saved.event {
                        MakerSwapEvent::Started(data) => {
                            data.started_at = now;
                            data.maker_payment_lock = now + 100_000;
                        },
                        MakerSwapEvent::TakerFeeValidated(_) => {
                            saved.timestamp = (end - TAKER_WAIT_FOR_MAKER_PAYMENT_SECS) * 1000
                        },
                        _ => {},
                    }
                }
            },
            SavedSwap::Taker(taker) => {
                if let TakerSwapEvent::Started(data) = &mut taker.events[0].event {
                    data.started_at = now;
                    data.taker_payment_lock = now + 100_000;
                    data.maker_payment_wait = end;
                }
            },
        });
    }

    async fn step(&self) -> End {
        let coin = || MmCoinEnum::Test(TestCoin::default());
        match self.role {
            Role::Maker => {
                let (events, is_saved) =
                    MakerSwap::run_saved_payment_step(&self.ctx, coin(), coin(), &self.uuid, PACING).await;
                match events.as_slice() {
                    [MakerSwapEvent::MakerPaymentSent(tx)] => End {
                        sent: Some(tx.tx_hex.0.clone()),
                        failed: None,
                        is_saved,
                    },
                    [MakerSwapEvent::MakerPaymentTransactionFailed(err)] => End::of_failure(err, is_saved),
                    other => panic!("not an end of the maker payment step: {other:?}"),
                }
            },
            Role::Taker => {
                let (events, is_saved) =
                    TakerSwap::run_saved_payment_step(&self.ctx, coin(), coin(), &self.uuid, PACING).await;
                match events.as_slice() {
                    [TakerSwapEvent::TakerPaymentSent(tx)] => End {
                        sent: Some(tx.tx_hex.0.clone()),
                        failed: None,
                        is_saved,
                    },
                    [TakerSwapEvent::TakerPaymentTransactionFailed(err)] => End::of_failure(err, is_saved),
                    other => panic!("not an end of the taker payment step: {other:?}"),
                }
            },
        }
    }

    fn run(&self) -> End { block_on(self.step()) }

    /// Runs the step until the scripted chain is at `cut_point`, and drops it there, as a node that is killed does.
    fn run_cut(&self, cut_point: fn(&World) -> bool) {
        let bound = now_ms() + CUT_BOUND_SECS * 1000;
        block_on(async {
            let mut step = Box::pin(self.step());
            loop {
                let look = Box::pin(Timer::sleep(0.01));
                if let futures::future::Either::Left((end, _)) = futures::future::select(&mut step, look).await {
                    panic!("the step ended before it was cut: {end:?}");
                }
                if world(|w| cut_point(w)) {
                    return;
                }
                assert!(
                    now_ms() < bound,
                    "the step did not reach its cut point in {CUT_BOUND_SECS} s"
                );
            }
        });
    }

    /// The node starts again on the same records.
    fn restart(&mut self) {
        self.ctx = node(&self.dbdir);
        let ctx = self.ctx.clone();
        world(|w| {
            w.ctx = ctx;
            w.reads_since_block = 0;
        });
    }

    fn saved_payment(&self) -> Option<u32> {
        let saved = block_on(load_signed_payment(&self.ctx, self.uuid, self.payment_role())).unwrap()?;
        world(|w| w.number_of(&saved))
    }

    /// The type of the last event in the record.
    fn last_event(&self) -> String {
        let text = std::fs::read_to_string(super::super::my_swap_file_path(&self.ctx, &self.uuid)).unwrap();
        let record: serde_json::Value = serde_json::from_str(&text).unwrap();
        let events = record["events"].as_array().unwrap();
        events.last().unwrap()["event"]["type"].as_str().unwrap().to_owned()
    }

    fn is_at_the_payment_step(&self) -> bool {
        ["TakerFeeValidated", "MakerPaymentValidatedAndConfirmed"].contains(&self.last_event().as_str())
    }

    fn lines(&self) -> Vec<String> {
        wait_lines_naming(&self.uuid)
            .into_iter()
            .map(|(level, line)| {
                assert_eq!(level, Level::Info);
                line
            })
            .collect()
    }
}

impl End {
    fn of_failure(err: &SwapError, is_saved: bool) -> End {
        End {
            sent: None,
            failed: Some((err.error.clone(), err.failed_tx.as_ref().map(|tx| tx.tx_hex.0.clone()))),
            is_saved,
        }
    }
}

fn refuse(refusal: &'static str) { world(|w| w.refusal = Some(refusal)) }

/// The next block brings `action`.
fn block(action: impl FnOnce(&mut World) + 'static) { world(|w| w.blocks.push_back(Box::new(action))) }

fn each_role(test: impl Fn(Role)) {
    for role in [Role::Maker, Role::Taker] {
        test(role);
    }
}

// ---------------------------------------------------------------------------------------------------------
// The first send
// ---------------------------------------------------------------------------------------------------------

/// The payment is signed once, saved before its broadcast and sent; the swap goes on. The coin gets the terms of the
/// swap.
#[test]
fn a_payment_is_saved_first_and_sent_once() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        let end = swap.run();
        assert_eq!((end.number_sent(), end.is_saved), (1, true));
        assert_eq!(asks(), [Ask::Question, Ask::Sign(1), Ask::Broadcast(1)]);
        assert_eq!(swap.saved_payment(), Some(1));
        assert!(swap.lines().is_empty());
        let args = world(|w| w.args.pop().unwrap());
        let (amount, other_side, start_block, contract) = match role {
            Role::Maker => ("1.25", "03", 11, 0x01),
            Role::Taker => ("2.5", "02", 12, 0x04),
        };
        assert_eq!(args.amount, amount.parse().unwrap());
        assert_eq!(hex::encode(&args.other_pub[..1]), other_side);
        assert_eq!(args.search_from_block, start_block);
        assert_eq!(args.secret_hash, vec![0x5e; 20]);
        let contract_address = args.swap_contract_address.unwrap().0;
        assert!(
            contract_address == vec![contract; 20] || contract_address == vec![0x03; 20],
            "{contract_address:?}"
        );
    });
}

/// A payment that cannot be saved is not broadcast: the step ends with the payment-failed event, which holds no
/// transaction.
#[test]
fn a_payment_that_cannot_be_saved_is_not_broadcast() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        let path = super::super::my_swap_file_path(&swap.ctx, &swap.uuid);
        let text = std::fs::read(&path).unwrap();
        let (removed, restored) = (path.clone(), path);
        world(|w| {
            w.before_save
                .insert(1, Box::new(move |_| std::fs::remove_file(removed).unwrap()))
        });
        let end = swap.run_and_put_back(restored, text);
        let (error, kept) = end.failure();
        assert!(error.contains(NOT_SAVED), "{error}");
        assert_eq!(kept, None);
        assert_eq!(asks(), [Ask::Question, Ask::Sign(1)], "nothing was broadcast");
    });
}

impl Swap {
    /// [`Swap::run`] for a test that removed the record: the run loop's save of the event needs it back.
    fn run_and_put_back(&self, path: std::path::PathBuf, text: Vec<u8>) -> End {
        TestCoin::send_payment_saved_first.mock_safe(move |_, _, save| {
            let (path, text) = (path.clone(), text.clone());
            MockResult::Return(Box::pin(async move {
                let sent = send(save).await;
                std::fs::write(path, text).unwrap();
                Some(sent)
            }))
        });
        self.run()
    }
}

/// A refusal of another kind ends the step as before, with the transaction that the error kept; nothing waits.
#[test]
fn another_refusal_ends_the_step_at_once() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        refuse(OTHER_REFUSAL);
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains(OTHER_REFUSAL) && error.contains(PLACEHOLDER), "{error}");
        assert_eq!(kept, Some(1));
        assert_eq!(asks(), [Ask::Question, Ask::Sign(1), Ask::Broadcast(1)]);
        assert!(swap.lines().is_empty());
    });
}

/// The node's refusal of a signature, for the tests of CRD ch.51 T91.
const SIGNATURE_REFUSAL: &str = "16: mandatory-script-verify-flag-failed (Signature must use SIGHASH_FORKID)";

impl Swap {
    /// The phrase of [`SIGNATURE_REFUSAL`] and the line at the error level of its broadcast in this swap.
    fn signature_phrase_and_line(&self) -> (String, String) {
        let phrase = coins::utxo::utxo_common::SignatureRefusal::Signature.phrase("RIN");
        let line = format!(
            "Swap {} ({} payment, RIN): {}",
            id_for_log(&self.uuid),
            self.payment_role().name(),
            phrase
        );
        (phrase, line)
    }
}

/// CRD ch.51 T91 (§51.6M, status note of 2026-12-29, item 3): a payment refused for its signatures ends the step as
/// before, its text starts with the phrase, and the refused broadcast writes one line at the error level.
#[test]
fn t91_a_payment_refused_for_its_signatures_is_named() {
    use super::super::signature_refusal::take_refused_signature_lines;

    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        refuse(SIGNATURE_REFUSAL);
        take_refused_signature_lines();
        let end = swap.run();
        let (error, kept) = end.failure();
        let (phrase, line) = swap.signature_phrase_and_line();
        assert!(
            error.starts_with(&format!("{phrase}; ")) && error.contains(SIGNATURE_REFUSAL),
            "the stored text does not start with the phrase, followed by the send's error"
        );
        assert!(
            error.matches(phrase.as_str()).count() == 1,
            "the stored text holds the phrase twice"
        );
        assert_eq!(kept, Some(1));
        assert_eq!(asks(), [Ask::Question, Ask::Sign(1), Ask::Broadcast(1)]);
        assert!(
            take_refused_signature_lines() == [line],
            "not one line at the error level per refused broadcast"
        );
    });
}

/// CRD ch.51 T91: a saved payment sent again after a restart and refused for its signatures until the deadline: the
/// text, which holds the last answer, starts with the phrase, and each refused broadcast writes its line.
#[test]
fn t91_a_resend_refused_for_its_signatures_is_named() {
    use super::super::signature_refusal::take_refused_signature_lines;

    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        swap.run_cut(waiting_with_no_block_left);
        swap.restart();
        swap.move_deadline(1);
        refuse(SIGNATURE_REFUSAL);
        take_refused_signature_lines();
        let from = asks().len();
        let end = swap.run();
        let (error, kept) = end.failure();
        let (phrase, line) = swap.signature_phrase_and_line();
        assert!(
            error.starts_with(&format!("{phrase}; ")) && error.contains("its deadline has passed"),
            "the stored text does not start with the phrase, followed by the send's error"
        );
        assert!(
            error.matches(phrase.as_str()).count() == 1,
            "the stored text holds the phrase twice"
        );
        assert_eq!(kept, Some(1));
        let resends = asked_since(from).iter().filter(|ask| **ask == Ask::Resend(1)).count();
        let lines = take_refused_signature_lines();
        assert!(
            resends > 0 && lines.len() == resends && lines.iter().all(|written| *written == line),
            "not one line at the error level per refused broadcast"
        );
    });
}

/// A step whose deadline has passed signs nothing, as before.
#[test]
fn nothing_is_signed_after_the_deadline() {
    each_role(|role| {
        let swap = Swap::new(role, -1);
        let end = swap.run();
        let (error, kept) = end.failure();
        let text = match role {
            Role::Maker => "the taker's wait for the maker payment has passed",
            Role::Taker => "Timeout ",
        };
        assert!(error.contains(text), "{error}");
        assert_eq!(kept, None);
        assert_eq!(asks(), [Ask::Question]);
    });
}

/// A coin that does not save its payment first goes its own way: the record gets no payment, and none is read.
#[test]
fn a_coin_without_the_saved_payment_sends_as_before() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        TestCoin::saves_payment_before_broadcast.mock_safe(|_| MockResult::Return(false));
        fn sent() -> coins::TransactionFut {
            world(|w| {
                let number = w.sign();
                w.asks.push(Ask::Broadcast(number));
                Box::new(futures01::future::result(w.broadcast(number, w.refusal)))
            })
        }
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(sent()));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(sent()));
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(swap.saved_payment(), None);

        // Also a refusal for the chain is a failed payment for it.
        let swap = Swap::new(role, IN_TIME);
        TestCoin::saves_payment_before_broadcast.mock_safe(|_| MockResult::Return(false));
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(sent()));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(sent()));
        TestCoin::check_if_my_payment_sent_after_failed_send.mock_safe(|_, _, _, _, _, _| MockResult::Return(None));
        refuse(CHAIN_REFUSAL);
        assert_eq!(swap.run().failed.unwrap().1, Some(bytes(1)));
        assert_eq!(signed(), 1);
    });
}

// ---------------------------------------------------------------------------------------------------------
// The wait
// ---------------------------------------------------------------------------------------------------------

/// Refused for the chain: the same bytes are sent again after the next block and accepted, and nothing new is signed.
/// Nothing is asked between the blocks. The wait has one line at its start and one at its end, without the payment.
#[test]
fn the_same_bytes_are_sent_again_after_the_next_block() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        block(|_| {});
        block(|w| w.refusal = None);
        let end = swap.run();
        assert_eq!((end.number_sent(), end.is_saved), (1, true));
        assert_eq!(signed(), 1, "nothing new was signed");
        let pass = [Ask::Resend(1), Ask::Question, Ask::Dead(1)];
        let mut expected = vec![Ask::Question, Ask::Sign(1), Ask::Broadcast(1)];
        expected.extend(pass);
        expected.push(Ask::Resend(1));
        assert_eq!(asks(), expected, "one pass for each block");
        let lines = swap.lines();
        let name = swap.payment_role().name();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with(&format!("RIN: the {name} payment of swap "))
                && lines[0].ends_with(
                    "was refused because too many of this wallet's transactions are waiting for a block; it is sent \
                     again after the next block"
                ),
            "{lines:?}"
        );
        assert!(lines[1].ends_with("was sent again and accepted"), "{lines:?}");
        assert!(lines.iter().all(|line| !line.contains(&hex_of(1))));
    });
}

/// The output of the refused payment is spent in a block by another payment of the wallet: the payment is dead and is
/// signed anew once, on another output. The scripted chain checks that the two can never both be mined.
#[test]
fn a_dead_payment_is_signed_anew_once() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        block(|w| {
            w.spent_in_a_block.insert(1);
            w.free_output = 2;
        });
        // The new payment is refused for the chain too, and accepted after another block.
        block(|w| w.refusal = None);
        let end = swap.run();
        assert_eq!(end.number_sent(), 2);
        assert_eq!(asks(), [
            Ask::Question,
            Ask::Sign(1),
            Ask::Broadcast(1),
            Ask::Resend(1),
            Ask::Question,
            Ask::Dead(1),
            Ask::Question,
            Ask::Sign(2),
            Ask::Broadcast(2),
            Ask::Resend(2),
        ]);
        assert_eq!(swap.saved_payment(), Some(2));
        let lines = swap.lines();
        assert!(
            lines[1].contains("was signed, because the refused one can no longer be mined"),
            "{lines:?}"
        );
    });
}

/// Whatever is not shown to be dead is not signed anew: the spender of the first input waits or is another version of
/// this payment (the coin answers "not dead"), and the servers disagree or give an error (the coin answers an error).
#[test]
fn a_payment_that_is_not_shown_to_be_dead_is_never_signed_anew() {
    each_role(|role| {
        for answer in [Ok(false), Err("the servers disagree on the spender".to_owned())] {
            let swap = Swap::new(role, IN_TIME);
            refuse(CHAIN_REFUSAL);
            world(|w| {
                // Even when the truth is that it is dead.
                w.spent_in_a_block.insert(9);
                w.dead_answer = Some(answer.clone());
            });
            block(|_| {});
            block(|_| {});
            block(|w| w.refusal = None);
            assert_eq!(swap.run().number_sent(), 1);
            assert_eq!(signed(), 1, "{answer:?}");
            assert_eq!(world(|w| w.count(|ask| matches!(ask, Ask::Dead(_)))), 2);
        }
    });
}

/// An already-sent question without an answer keeps the wait going, before the dead check and after it: nothing is
/// signed until it answers.
#[test]
fn an_undetermined_question_signs_nothing() {
    each_role(|role| {
        // The second question of the test follows the first resend, the third one the first dead check.
        for nth in [2, 3] {
            let swap = Swap::new(role, IN_TIME);
            refuse(CHAIN_REFUSAL);
            world(|w| {
                w.at_question
                    .insert(nth, Box::new(|w| w.question_error = Some("the servers disagree")));
            });
            block(|w| {
                w.spent_in_a_block.insert(1);
                w.free_output = 2;
            });
            block(move |w| {
                assert_eq!(w.inputs.len(), 1, "a payment was signed on an undetermined question");
                w.question_error = None;
                // The resend of the dead payment is refused by its own rule.
                w.refusal = Some(OTHER_REFUSAL);
                w.at_question.insert(nth + 2, Box::new(|w| w.refusal = None));
            });
            assert_eq!(swap.run().number_sent(), 2);
            assert_eq!(signed(), 2);
        }
    });
}

/// Another server took an earlier version of the payment: the question finds it at the next block, and the swap goes on
/// with it. A payment found by the question right before the signature is adopted too.
#[test]
fn a_payment_that_the_question_finds_is_adopted_at_the_next_block() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        world(|w| w.versions = 2);
        refuse(CHAIN_REFUSAL);
        block(|w| w.held.push(1));
        let end = swap.run();
        assert_eq!(end.number_sent(), 1);
        assert_eq!(signed(), 2);
        assert_eq!(asked_since(5), [Ask::Resend(2), Ask::Question]);

        let swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        world(|w| w.dead_answer = Some(Ok(true)));
        world(|w| w.at_question.insert(3, Box::new(|w| w.held.push(1))));
        block(|_| {});
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(signed(), 1, "the question right before the signature found the payment");
    });
}

/// A height that cannot be read is no new block: the bytes are not sent again until it can be read.
#[test]
fn an_unreadable_height_is_no_new_block() {
    each_role(|role| {
        let swap = Swap::new(role, 1);
        refuse(CHAIN_REFUSAL);
        world(|w| w.after_save.insert(1, Box::new(|w| w.height_is_read = false)));
        block(|_| {});
        let end = swap.run();
        end.failure();
        assert_eq!(world(|w| w.count(|ask| matches!(ask, Ask::Resend(_)))), 0);
        assert_eq!(signed(), 1);
    });
}

/// The new payment for a dead one ends with another refusal: the step ends as after any failed send, with the new one.
#[test]
fn another_refusal_of_the_new_payment_ends_the_step() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        block(|w| {
            w.spent_in_a_block.insert(1);
            w.free_output = 2;
            w.refusal = Some(OTHER_REFUSAL);
        });
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains(OTHER_REFUSAL), "{error}");
        assert_eq!(kept, Some(2));
        assert_eq!(signed(), 2);
    });
}

// ---------------------------------------------------------------------------------------------------------
// The deadline
// ---------------------------------------------------------------------------------------------------------

/// The deadline ends the wait: the question is asked once more, nothing is sent after it, and the event holds the text
/// of the node, how long the payment was sent again, and the kept payment. Two versions were signed and the node quotes
/// the transaction: the text holds neither.
#[test]
fn the_deadline_ends_the_wait_with_the_text_of_the_node() {
    each_role(|role| {
        let swap = Swap::new(role, 1);
        world(|w| w.versions = 2);
        refuse(CHAIN_REFUSAL);
        block(|_| {});
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains(&format!("{CHAIN_REFUSAL} [{PLACEHOLDER}]")), "{error}");
        assert!(
            error.ends_with(" (sent again after each new block until the deadline)"),
            "{error}"
        );
        assert_eq!(kept, Some(2));
        assert!(end.is_saved);
        assert_eq!(asks().last(), Some(&Ask::Question));
        assert_eq!(signed(), 2);
    });
}

/// The maker has two bounds; the one counted from the start of the swap ends the wait as well.
#[test]
fn the_send_deadline_of_the_maker_ends_the_wait_too() {
    let swap = Swap::new(Role::Maker, IN_TIME);
    let now = now_ms() / 1000;
    swap.change_record(|saved| {
        if let SavedSwap::Maker(maker) = saved {
            if let MakerSwapEvent::Started(data) = &mut maker.events[0].event {
                data.started_at = now + 1 - data.lock_duration / 3;
            }
        }
    });
    refuse(CHAIN_REFUSAL);
    let end = swap.run();
    let (error, kept) = end.failure();
    assert!(
        error.ends_with(" (sent again after each new block until the deadline)"),
        "{error}"
    );
    assert_eq!(kept, Some(1));
}

/// The question after the deadline finds the payment: the swap goes on with it. Without an answer the step ends.
#[test]
fn the_question_after_the_deadline_can_find_the_payment() {
    each_role(|role| {
        let swap = Swap::new(role, 1);
        refuse(CHAIN_REFUSAL);
        world(|w| w.at_question.insert(2, Box::new(|w| w.held.push(1))));
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(asks(), [Ask::Question, Ask::Sign(1), Ask::Broadcast(1), Ask::Question]);

        let swap = Swap::new(role, 1);
        refuse(CHAIN_REFUSAL);
        world(|w| {
            w.at_question
                .insert(2, Box::new(|w| w.question_error = Some("the servers disagree")));
        });
        assert_eq!(swap.run().failure().1, Some(1));
    });
}

/// A payment that was shown to be dead is not kept for a later recovery: there is nothing to follow.
#[test]
fn a_dead_payment_is_not_kept_at_the_deadline() {
    each_role(|role| {
        let swap = Swap::new(role, 1);
        refuse(CHAIN_REFUSAL);
        block(|w| {
            w.spent_in_a_block.insert(1);
            // The last question before a new payment stays open until the deadline.
            w.at_question
                .insert(3, Box::new(|w| w.question_error = Some("the servers disagree")));
        });
        let end = swap.run();
        assert_eq!(end.failure().1, None);
        assert_eq!(signed(), 1);
    });
}

// ---------------------------------------------------------------------------------------------------------
// The restart
// ---------------------------------------------------------------------------------------------------------

/// The node is killed during the wait. The record holds the payment; after the restart it is sent again at once,
/// before anything is signed, and the swap goes on.
#[test]
fn a_restart_during_the_wait_sends_the_saved_payment_at_once() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        swap.run_cut(waiting_with_no_block_left);
        assert!(swap.is_at_the_payment_step());
        assert_eq!(swap.saved_payment(), Some(1));

        let before = asks().len();
        swap.restart();
        // No block comes: the first pass does not wait for one. It is refused again, the next one is not.
        block(|w| w.refusal = None);
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(asked_since(before), [
            Ask::Question,
            Ask::Resend(1),
            Ask::Question,
            Ask::Dead(1),
            Ask::Resend(1),
        ]);
        let lines = swap.lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("was signed before the restart and is not found")),
            "{lines:?}"
        );
    });
}

/// Several versions are on the record's last one; its second input is spent in a block, which the coin does not take
/// for dead. Nothing is signed, before the restart and after it. When the first input is spent, one payment is signed.
#[test]
fn a_restart_signs_nothing_until_the_first_input_is_spent() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        world(|w| w.versions = 2);
        refuse(CHAIN_REFUSAL);
        block(|_| {});
        swap.run_cut(waiting_with_no_block_left);
        assert_eq!((signed(), swap.saved_payment()), (2, Some(2)));
        swap.restart();
        block(|_| {});
        swap.run_cut(waiting_with_no_block_left);
        assert_eq!(signed(), 2, "the restart signed nothing");

        swap.restart();
        world(|w| w.versions = 1);
        block(|w| {
            w.spent_in_a_block.insert(1);
            w.free_output = 2;
            w.refusal = Some(OTHER_REFUSAL);
        });
        world(|w| {
            let questions = w.count(|ask| *ask == Ask::Question);
            // The first question of the step, the pass at once, and the two of the pass after the block.
            w.at_question.insert(questions + 4, Box::new(|w| w.refusal = None));
        });
        assert_eq!(swap.run().number_sent(), 3);
        assert_eq!(signed(), 3, "one new payment");
    });
}

/// The run is cut between the broadcast of a payment and its answer, for the first payment and for a new one. After the
/// restart the question does not find it yet, and nothing is signed while it can be mined.
#[test]
fn a_run_cut_after_the_broadcast_signs_nothing_after_the_restart() {
    each_role(|role| {
        for second in [false, true] {
            let mut swap = Swap::new(role, IN_TIME);
            world(|w| w.hangs_after_broadcast = true);
            if second {
                refuse(CHAIN_REFUSAL);
                block(|w| {
                    w.spent_in_a_block.insert(1);
                    w.free_output = 2;
                    // The dead payment is refused at its resend, the new one is taken.
                    w.after_save.insert(2, Box::new(|w| w.refusal = None));
                });
            }
            swap.run_cut(hanging_after_a_broadcast);
            let last = if second { 2 } else { 1 };
            assert_eq!(signed(), last as usize);
            assert_eq!(swap.saved_payment(), Some(last));
            assert_eq!(world(|w| w.held.clone()), [last], "the node took the payment");

            swap.restart();
            // No server shows the payment, and none takes it again for now.
            world(|w| {
                w.held.clear();
                w.refusal = Some(OTHER_REFUSAL);
                w.hangs_after_broadcast = false;
            });
            block(|_| {});
            block(|w| w.refusal = None);
            assert_eq!(swap.run().number_sent(), last);
            assert_eq!(signed(), last as usize, "nothing new was signed");
        }
    });
}

/// A restart after the deadline broadcasts nothing: the question is asked, and the event has a text of its own and the
/// saved payment.
#[test]
fn a_restart_after_the_deadline_broadcasts_nothing() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        swap.run_cut(waiting_with_no_block_left);
        let before = asks().len();
        swap.restart();
        swap.move_deadline(-1);
        world(|w| w.refusal = None);
        let end = swap.run();
        let (error, kept) = end.failure();
        let name = swap.payment_role().name();
        assert!(
            error.ends_with(&format!(
                "the {name} payment was signed before the restart, it was not found, and its deadline has passed"
            )),
            "{error}"
        );
        assert_eq!(kept, Some(1));
        assert!(end.is_saved);
        assert_eq!(asked_since(before), [Ask::Question, Ask::Question]);
    });
}

/// After a restart the saved payment is sent again and refused with an answer that quotes it; the text of the event
/// holds the placeholder.
#[test]
fn a_refused_resend_after_a_restart_leaves_no_signed_bytes_in_the_event() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        swap.run_cut(waiting_with_no_block_left);
        swap.restart();
        swap.move_deadline(1);
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains("its deadline has passed"), "{error}");
        assert!(error.contains(&format!("{CHAIN_REFUSAL} [{PLACEHOLDER}]")), "{error}");
        assert_eq!(kept, Some(1));
        assert_eq!(signed(), 1);
    });
}

/// The question at the start of the step stays undetermined, or answers "not sent" only after its bound: the step ends
/// without a send, as before, and its event keeps the saved payment.
#[test]
fn a_step_that_ends_at_its_first_question_keeps_the_saved_payment() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        swap.run_cut(waiting_with_no_block_left);
        swap.restart();
        let before = asks().len();
        world(|w| {
            let questions = w.count(|ask| *ask == Ask::Question);
            w.question_error = Some("the servers disagree");
            w.at_question
                .insert(questions + 4, Box::new(|w| w.question_error = None));
        });
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains("nothing was sent"), "{error}");
        assert_eq!(kept, Some(1));
        assert!(asked_since(before).iter().all(|ask| *ask == Ask::Question));
    });
}

/// A record without the field loads, and one without a payment is written without it. The save refuses to put another
/// payment in the place of a saved one that it does not know to be replaceable, and leaves the record as it was.
#[test]
fn the_record_keeps_one_payment() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        let path = super::super::my_swap_file_path(&swap.ctx, &swap.uuid);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("signed_payment"));
        assert_eq!(swap.saved_payment(), None);

        let save = |bytes: &[u8], may_replace: &[Vec<u8>]| {
            let role = swap.payment_role();
            block_on(save_signed_payment(
                &swap.ctx,
                swap.uuid,
                role,
                bytes.to_vec(),
                may_replace,
            ))
        };
        let load = || block_on(load_signed_payment(&swap.ctx, swap.uuid, swap.payment_role())).unwrap();
        save(&[1], &[]).unwrap();
        save(&[1], &[]).unwrap();
        let error = save(&[2], &[vec![3]]).unwrap_err();
        assert!(error.contains("already holds another signed payment"), "{error}");
        assert_eq!(load(), Some(vec![1]));
        save(&[2], &[vec![3], vec![1]]).unwrap();
        assert_eq!(load(), Some(vec![2]));

        let other_role = match role {
            Role::Maker => PaymentRole::Taker,
            Role::Taker => PaymentRole::Maker,
        };
        assert!(block_on(save_signed_payment(&swap.ctx, swap.uuid, other_role, vec![4], &[])).is_err());
        assert!(block_on(load_signed_payment(&swap.ctx, swap.uuid, other_role)).is_err());
        assert!(block_on(save_signed_payment(&swap.ctx, Uuid::new_v4(), other_role, vec![4], &[])).is_err());
    });
}

/// A later event of the swap leaves the payment in the record.
#[test]
fn the_saved_payment_stays_in_the_record_after_the_next_event() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        swap.run();
        assert!(!swap.is_at_the_payment_step(), "the event was saved");
        assert_eq!(swap.saved_payment(), Some(1));
    });
}

// ---------------------------------------------------------------------------------------------------------
// A later version that cannot be saved
// ---------------------------------------------------------------------------------------------------------

/// Makes every save of the payment `number` fail: the record holds another payment by then, which is put back as it was
/// before the step reads it again.
fn fail_the_save_of(swap: &Swap, number: u32, also: impl FnOnce(&mut World) + 'static) {
    let dir = my_swaps_dir(&swap.ctx);
    let moved = dir.with_extension("moved");
    world(move |w| {
        w.before_save.insert(
            number,
            Box::new(move |w| {
                std::fs::rename(&dir, &moved).unwrap();
                also(w);
            }),
        );
    });
    let dir = my_swaps_dir(&swap.ctx);
    TestCoin::send_payment_saved_first.mock_safe(move |_, _, save| {
        let dir = dir.clone();
        MockResult::Return(Box::pin(async move {
            let sent = send(save).await;
            let moved = dir.with_extension("moved");
            if moved.exists() {
                std::fs::rename(moved, dir).unwrap();
            }
            Some(sent)
        }))
    });
}

/// The first version was saved, broadcast and refused for its fee; the second one cannot be saved. The error of the
/// send holds no transaction, but a node may still have the first version: the event keeps it.
#[test]
fn a_second_version_that_cannot_be_saved_leaves_the_first_one_in_the_event() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        world(|w| w.versions = 2);
        fail_the_save_of(&swap, 2, |_| {});
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains(NOT_SAVED), "{error}");
        assert_eq!(kept, Some(1));
        assert!(end.is_saved);
        assert_eq!(asks(), [Ask::Question, Ask::Sign(1), Ask::Broadcast(1), Ask::Sign(2)]);
    });
}

/// The same while the node stops: the event holds no transaction, so it is not saved and the swap resumes at this step.
#[test]
fn a_second_version_that_cannot_be_saved_while_the_node_stops_ends_nothing() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        world(|w| w.versions = 2);
        fail_the_save_of(&swap, 2, |w| w.ctx.stop().unwrap());
        let end = swap.run();
        assert_eq!(end.failure().1, None);
        assert!(!end.is_saved);
        assert!(swap.is_at_the_payment_step());
        swap.restart();
        world(|w| w.versions = 1);
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(signed(), 2);
    });
}

/// The new payment for a dead one cannot be saved: the event does not keep the dead one.
#[test]
fn a_new_payment_that_cannot_be_saved_does_not_bring_back_the_dead_one() {
    each_role(|role| {
        let swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        block(|w| {
            w.spent_in_a_block.insert(1);
            w.free_output = 2;
        });
        fail_the_save_of(&swap, 2, |_| {});
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains(NOT_SAVED), "{error}");
        assert_eq!(kept, None);
        assert_eq!(world(|w| w.count(|ask| *ask == Ask::Broadcast(2))), 0);
    });
}

// ---------------------------------------------------------------------------------------------------------
// The stop of the node
// ---------------------------------------------------------------------------------------------------------

/// The node stops during the wait: the run loop saves no failed event, and the swap resumes at this step with the same
/// payment.
#[test]
fn a_stop_during_the_wait_saves_no_failure() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        block(|w| w.ctx.stop().unwrap());
        let end = swap.run();
        assert_eq!(end.failure().1, None);
        assert!(!end.is_saved, "the decision of the run loop saves the failure");
        assert!(swap.is_at_the_payment_step());

        swap.restart();
        world(|w| w.refusal = None);
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(signed(), 1);
    });
}

/// The node stops at the last question before a new signature: nothing is signed, no failed event is saved, and the
/// next start signs the new payment.
#[test]
fn a_stop_right_before_the_signature_signs_nothing() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(CHAIN_REFUSAL);
        block(|w| {
            w.spent_in_a_block.insert(1);
            w.free_output = 2;
        });
        world(|w| w.at_question.insert(3, Box::new(|w| w.ctx.stop().unwrap())));
        let end = swap.run();
        assert_eq!(asks().last(), Some(&Ask::Question));
        assert_eq!(signed(), 1);
        assert!(!end.is_saved);
        assert!(swap.is_at_the_payment_step());

        swap.restart();
        world(|w| w.after_save.insert(2, Box::new(|w| w.refusal = None)));
        assert_eq!(swap.run().number_sent(), 2);
        assert_eq!(signed(), 2);
    });
}

/// The node stops while the payment is broadcast, and the broadcast ends with an error that the wait does not answer. The
/// record holds the payment, so the run loop saves no failed event, and the next start sends the same payment. Without
/// a stop the same error ends the step with the kept payment.
#[test]
fn a_stop_during_a_failed_broadcast_saves_no_failure() {
    each_role(|role| {
        let mut swap = Swap::new(role, IN_TIME);
        refuse(OTHER_REFUSAL);
        world(|w| w.after_save.insert(1, Box::new(|w| w.ctx.stop().unwrap())));
        let end = swap.run();
        let (error, kept) = end.failure();
        assert!(error.contains(OTHER_REFUSAL), "{error}");
        assert_eq!(kept, None);
        assert!(!end.is_saved, "the decision of the run loop saves the failure");
        assert!(swap.is_at_the_payment_step());
        assert_eq!(swap.saved_payment(), Some(1));

        let before = asks().len();
        swap.restart();
        world(|w| w.refusal = None);
        assert_eq!(swap.run().number_sent(), 1);
        assert_eq!(asked_since(before), [Ask::Question, Ask::Resend(1)]);
        assert_eq!(signed(), 1);

        let swap = Swap::new(role, IN_TIME);
        refuse(OTHER_REFUSAL);
        let end = swap.run();
        assert_eq!(end.failure().1, Some(1));
        assert!(end.is_saved && !swap.is_at_the_payment_step());
    });
}

/// The same for the broadcast of the last version of a send and for that of the new payment for a dead one: the record
/// holds the payment of the failed broadcast, and the next start sends it.
#[test]
fn a_stop_during_the_failed_broadcast_of_a_later_payment_saves_no_failure() {
    each_role(|role| {
        for is_new_payment in [false, true] {
            let mut swap = Swap::new(role, IN_TIME);
            if is_new_payment {
                refuse(CHAIN_REFUSAL);
                block(|w| {
                    w.spent_in_a_block.insert(1);
                    w.free_output = 2;
                    w.refusal = Some(OTHER_REFUSAL);
                });
            } else {
                world(|w| w.versions = 2);
                refuse(OTHER_REFUSAL);
            }
            world(|w| w.after_save.insert(2, Box::new(|w| w.ctx.stop().unwrap())));
            let end = swap.run();
            assert_eq!(end.failure().1, None);
            assert!(!end.is_saved, "the decision of the run loop saves the failure");
            assert!(swap.is_at_the_payment_step());
            assert_eq!(swap.saved_payment(), Some(2));

            swap.restart();
            world(|w| w.refusal = None);
            assert_eq!(swap.run().number_sent(), 2);
            assert_eq!(signed(), 2);
        }
    });
}

/// The placeholder replaces the bytes in either case of their hex.
#[test]
fn the_placeholder_replaces_signed_bytes() {
    let text = "lower abcd, upper ABCD, other abce".to_owned();
    assert_eq!(
        without_signed_bytes(text, &[0xab, 0xcd], PLACEHOLDER),
        format!("lower {PLACEHOLDER}, upper {PLACEHOLDER}, other abce")
    );
    assert_eq!(without_signed_bytes("abc".to_owned(), &[], PLACEHOLDER), "abc");
}

// ---------------------------------------------------------------------------------------------------------
// The copy before each broadcast (CRD ch.09 §9.10B B10, plan D2 (c))
// ---------------------------------------------------------------------------------------------------------

/// The taker payment of `swap` on the scripted coin, with `copy` before each broadcast.
fn taker_payment_with<'a>(swap: &'a Swap, coin: &'a MmCoinEnum, copy: CopyBeforeBroadcast) -> SavedPayment<'a> {
    SavedPayment {
        ctx: &swap.ctx,
        uuid: swap.uuid,
        role: PaymentRole::Taker,
        coin,
        payment: SwapPaymentArgs {
            time_lock: 1_000,
            my_pub: vec![2; 33],
            other_pub: vec![3; 33],
            secret_hash: vec![0x5e; 20],
            amount: "2.5".parse().unwrap(),
            swap_contract_address: None,
            search_from_block: 12,
        },
        copy_before_broadcast: Some(copy),
    }
}

/// A copy that notes the payment it was given.
fn noting_copy() -> CopyBeforeBroadcast {
    CopyBeforeBroadcast {
        publish: Arc::new(|bytes: Vec<u8>| {
            world(|w| {
                let number = w
                    .number_of(&bytes)
                    .expect("the copy gets the bytes of a signed payment");
                w.asks.push(Ask::Copy(number));
            });
            Box::pin(futures::future::ready(()))
        }),
        bound_secs: 5.,
    }
}

fn pay_with(swap: &Swap, copy: CopyBeforeBroadcast) -> Result<TransactionEnum, SwapError> {
    let coin = MmCoinEnum::Test(TestCoin::default());
    block_on(taker_payment_with(swap, &coin, copy).pay(|_| None, || futures::future::ready(question())))
}

/// Each saved version gets one copy, after its save and before its broadcast: a version signed again after a
/// refusal for its fee gets its own.
#[test]
fn each_saved_version_gets_one_copy_before_its_broadcast() {
    let swap = Swap::new(Role::Taker, IN_TIME);
    world(|w| w.versions = 2);
    let sent = pay_with(&swap, noting_copy()).unwrap();
    assert_eq!(world(|w| w.number_of(&sent.tx_hex())), Some(2));
    assert_eq!(asks(), [
        Ask::Sign(1),
        Ask::Copy(1),
        Ask::Broadcast(1),
        Ask::Sign(2),
        Ask::Copy(2),
        Ask::Broadcast(2)
    ]);
}

/// Bytes loaded from the record after a restart get one copy before their first broadcast in the run, and none at
/// the broadcasts after the next blocks.
#[test]
fn loaded_bytes_get_one_copy_before_their_first_broadcast_only() {
    let swap = Swap::new(Role::Taker, IN_TIME);
    let number = world(World::sign);
    block_on(save_signed_payment(
        &swap.ctx,
        swap.uuid,
        PaymentRole::Taker,
        bytes(number),
        &[],
    ))
    .unwrap();
    refuse(CHAIN_REFUSAL);
    block(|_| ());
    block(|w| w.refusal = None);
    let sent = pay_with(&swap, noting_copy()).unwrap();
    assert_eq!(world(|w| w.number_of(&sent.tx_hex())), Some(1));
    let asked = asks();
    assert_eq!(asked.iter().filter(|ask| **ask == Ask::Copy(1)).count(), 1, "one copy");
    assert_eq!(
        asked.iter().filter(|ask| **ask == Ask::Resend(1)).count(),
        3,
        "three resends"
    );
    let first_resend = asked.iter().position(|ask| *ask == Ask::Resend(1)).unwrap();
    assert!(
        asked[..first_resend].contains(&Ask::Copy(1)),
        "the copy before the first resend"
    );
}

/// A copy that never returns delays the broadcast by its bound and no more; the payment is broadcast.
#[test]
fn a_copy_that_never_returns_delays_the_broadcast_by_its_bound() {
    let swap = Swap::new(Role::Taker, IN_TIME);
    let hanging = CopyBeforeBroadcast {
        publish: Arc::new(|_| Box::pin(futures::future::pending())),
        bound_secs: 0.3,
    };
    let started = now_ms();
    let sent = pay_with(&swap, hanging).unwrap();
    let elapsed = now_ms() - started;
    assert_eq!(world(|w| w.number_of(&sent.tx_hex())), Some(1));
    assert_eq!(asks(), [Ask::Sign(1), Ask::Broadcast(1)]);
    assert!(elapsed >= 300, "the broadcast waited for the copy");
    assert!(elapsed < 10_000, "the broadcast waited no longer than the bound");
}

/// A save that fails publishes no copy, and nothing is broadcast.
#[test]
fn a_failed_save_publishes_no_copy() {
    let swap = Swap::new(Role::Taker, IN_TIME);
    let path = super::super::my_swap_file_path(&swap.ctx, &swap.uuid);
    world(|w| {
        w.before_save
            .insert(1, Box::new(move |_| std::fs::remove_file(path).unwrap()))
    });
    assert!(pay_with(&swap, noting_copy()).is_err());
    assert_eq!(asks(), [Ask::Sign(1)]);
}

thread_local! {
    static PUBLISHED: RefCell<Option<futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>>> =
        const { RefCell::new(None) };
}

/// The watcher payloads published on the P2P layer since the last call.
fn published_payloads() -> Vec<super::super::TakerSwapWatcherData> {
    use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;
    PUBLISHED.with(|published| {
        let mut published = published.borrow_mut();
        let published = published.as_mut().expect("the test has a P2P layer");
        let mut payloads = Vec::new();
        while let Ok(cmd) = published.try_recv() {
            let msg = match cmd {
                AdexBehaviourCmd::PublishMsg { topics, msg, .. }
                | AdexBehaviourCmd::PublishMsgFrom { topics, msg, .. }
                    if topics[0].starts_with(super::super::WATCHER_PREFIX) =>
                {
                    msg
                },
                _ => continue,
            };
            let (super::super::SwapWatcherMsg::TakerSwapWatcherMsg(data), _, _) =
                mm2_p2p::decode_signed::<super::super::SwapWatcherMsg>(&msg).unwrap();
            payloads.push(data);
        }
        payloads
    })
}

/// The taker's payment step with watchers: each saved version is published before its broadcast with its own
/// payment identifier, and the copy after the step and the recorded event carry the templates of the copy before the
/// broadcast that was accepted. The templates are built once per version.
#[test]
fn the_taker_publishes_each_saved_version_before_its_broadcast() {
    use super::super::taker_swap::{watcher_coin_opts_in, watcher_template, WatcherMessageData, WatcherTemplate};

    let swap = Swap::new(Role::Taker, IN_TIME);
    world(|w| w.versions = 2);
    let (sender, receiver) = futures::channel::mpsc::channel(100);
    crate::mm2::lp_network::P2PContext::new(sender).store_to_mm_arc(&swap.ctx);
    PUBLISHED.with(|published| *published.borrow_mut() = Some(receiver));
    watcher_coin_opts_in.mock_safe(|_| MockResult::Return(true));
    static TEMPLATES_BUILT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    watcher_template.mock_safe(|_, template, payment, _, _, _, _| {
        TEMPLATES_BUILT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let marker = 5_000 + payment.len() as u32 + if template == WatcherTemplate::Claim { 0 } else { 1 };
        MockResult::Return(Box::new(futures01::future::ok(tx(marker))))
    });
    thread_local! {
        static BEFORE: RefCell<Vec<(u32, super::super::TakerSwapWatcherData)>> = const { RefCell::new(Vec::new()) };
    }
    for number in [1, 2] {
        world(|w| {
            w.after_save.insert(
                number,
                Box::new(move |_| {
                    let copies = published_payloads();
                    assert_eq!(copies.len(), 1, "one copy before the broadcast");
                    BEFORE.with(|before| before.borrow_mut().push((number, copies[0].clone())));
                }),
            )
        });
    }

    let (events, _) = block_on(TakerSwap::run_saved_payment_step(
        &swap.ctx,
        MmCoinEnum::Test(TestCoin::default()),
        MmCoinEnum::Test(TestCoin::default()),
        &swap.uuid,
        PACING,
    ));

    let before = BEFORE.with(|before| before.borrow().clone());
    assert_eq!(before.len(), 2);
    for (number, copy) in &before {
        assert_eq!(
            copy.taker_payment_hash,
            tx(*number).tx_hash().0,
            "the identifier of its version"
        );
    }
    let after = published_payloads();
    assert_eq!(after.len(), 1, "one copy after the broadcast");
    assert_eq!(after[0].taker_payment_hash, tx(2).tx_hash().0);
    assert!(
        after[0].maker_payment_spend_preimage == before[1].1.maker_payment_spend_preimage,
        "the claim template of the copy before the broadcast"
    );
    assert!(
        after[0].taker_payment_refund_preimage == before[1].1.taker_payment_refund_preimage,
        "the refund template of the copy before the broadcast"
    );
    match events.as_slice() {
        [TakerSwapEvent::TakerPaymentSent(sent), TakerSwapEvent::WatcherMessageSent(Some(data))] => {
            assert!(sent.tx_hex.0 == bytes(2), "the second version is sent");
            assert!(
                *data
                    == WatcherMessageData {
                        claim: Some(before[1].1.maker_payment_spend_preimage.clone()),
                        refund: Some(before[1].1.taker_payment_refund_preimage.clone()),
                    },
                "the templates of the copy before the broadcast"
            );
        },
        _ => panic!("not the events of a payment with watchers"),
    }
    assert_eq!(asks(), [
        Ask::Question,
        Ask::Sign(1),
        Ask::Broadcast(1),
        Ask::Sign(2),
        Ask::Broadcast(2)
    ]);
    assert_eq!(
        TEMPLATES_BUILT.load(std::sync::atomic::Ordering::SeqCst),
        4,
        "built once per version"
    );
}
