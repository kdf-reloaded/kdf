//! The follow-up of a fee, claim or refund send of a legacy swap that ended with an error which kept the signed
//! transaction (CRD ch.51 §51.6M R140 to R144).
//!
//! Such a send may have reached a node. When the coin has the read of a kept transaction for it (R140, R141), the
//! step asks the chain about that transaction at the pace of the payment stages and has the same bytes broadcast
//! again within a bound (R142), before it records a failure. A transaction a node holds counts as sent (R143); one
//! that no node holds ends the step as it ended before, and the stored text says how the wait ended (R144).
//!
//! The wait itself is [`ask_after_failed_send`], which the two payment stages use as well; this module gives it the
//! read and the broadcast of a kept transaction, the bounds of R142 and the name of the step.

use super::resumed_payment::{ask_after_failed_send, say, FailedSendStep, FailedSendWait, ResumedPaymentAnswer,
                             ResumedPaymentPacing, RESUMED_PAYMENT_PACING};
use coins::{FailedBroadcastKind, KeptTransactionState, MmCoinEnum, PaymentRebroadcast, TransactionEnum, TransactionErr};
use common::log::log_crate::Level;
use common::now_ms;
use futures::compat::Future01CompatExt;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

/// The kept transaction is broadcast again at each ask made not later than this after the send's error (CRD ch.51
/// §51.6M R142 item 3), in seconds.
pub(crate) const REBROADCAST_BOUND_SECS: u64 = 120;
/// After [`REBROADCAST_BOUND_SECS`], this many asks in a row that answer "no node returns the transaction and its
/// nonce is unused" end the wait (R142 item 3).
pub(crate) const UNHELD_ASKS_AFTER_BOUND: usize = 2;
/// The wait runs no longer than this after the send's error (R142 item 5), in seconds.
pub(crate) const WAIT_BOUND_SECS: u64 = 600;

/// The fixed phrase of a wait that ended by R142 item 3: after the bound for broadcasting again, no node held the
/// transaction.
pub(crate) const NO_NODE_HELD_IT: &str =
    "no node held the signed transaction after the bound for broadcasting it again had passed";
/// The fixed phrase of a wait that ended by R142 item 5: it reached its bound.
pub(crate) const STATE_NOT_READ: &str =
    "the state of the signed transaction could not be read within the bound of the wait";

/// Which of the followed sends a wait belongs to (R140). The payments have their own wait (the notes after R29).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FollowedStep {
    /// The taker fee.
    Fee,
    /// The maker's claim of the taker payment, or the taker's claim of the maker payment.
    Claim,
    /// The maker's refund, or the taker's refund.
    Refund,
}

impl FollowedStep {
    /// The name of the step in the lines of the wait.
    pub(crate) fn name(self) -> &'static str {
        match self {
            FollowedStep::Fee => "fee",
            FollowedStep::Claim => "claim",
            FollowedStep::Refund => "refund",
        }
    }

    /// Whether a transaction that is mined and failed is held (R141 item 1): for a claim it is, because the confirm
    /// stage owns that case; for a fee and a refund it is gone (R141 item 2).
    fn holds_mined_and_failed(self) -> bool { self == FollowedStep::Claim }
}

/// The waits and bounds of the follow-up (R142), given so a test can shorten them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeptSendPacing {
    /// The pace of the asks: that of the payment stages.
    pub asks: ResumedPaymentPacing,
    /// See [`REBROADCAST_BOUND_SECS`].
    pub rebroadcast_secs: u64,
    /// See [`UNHELD_ASKS_AFTER_BOUND`].
    pub unheld_asks: usize,
    /// See [`WAIT_BOUND_SECS`].
    pub bound_secs: u64,
    /// How long before the wait starts the send's error is taken to have happened, in seconds. Zero in a running
    /// swap: the bounds count from the send's error. A test places the error in the past, so that a bound has
    /// passed without a wait of real time.
    pub error_age_secs: u64,
}

/// The pacing a running swap uses.
pub(crate) const KEPT_SEND_PACING: KeptSendPacing = KeptSendPacing {
    asks: RESUMED_PAYMENT_PACING,
    rebroadcast_secs: REBROADCAST_BOUND_SECS,
    unheld_asks: UNHELD_ASKS_AFTER_BOUND,
    bound_secs: WAIT_BOUND_SECS,
    error_age_secs: 0,
};

/// How the wait of a followed send ended.
#[derive(Debug)]
pub(crate) enum KeptSendEnd {
    /// A node holds the kept transaction: it counts as sent (R143).
    Held(Box<TransactionEnum>),
    /// No node holds it: the step ends as it ended before (R144). `Some` is the fixed phrase of a wait that ended
    /// by R142 item 3 ([`NO_NODE_HELD_IT`]) or item 5 ([`STATE_NOT_READ`]); `None` for a send that was not
    /// followed and for a transaction the read answered as gone twice in a row.
    NotHeld(Option<&'static str>),
}

/// The stored text of the failure of a step (R144): the send's error `text`, then the fixed phrase of how the wait
/// ended, when it has one.
pub(crate) fn with_wait_end(text: String, end: Option<&'static str>) -> String {
    match end {
        Some(phrase) => format!("{}; {}", text, phrase),
        None => text,
    }
}

/// The INFO line of a wait whose read answered that the transaction is held (R142 item 6).
pub(crate) fn held_line(swap_uuid: &Uuid, step: FailedSendStep, ticker: &str) -> String {
    format!(
        "Swap {} ({} {}, {}): a node holds the transaction of the failed send, or it is mined; the {} counts as sent",
        swap_uuid, step.role, step.step, ticker, step.step
    )
}

type KeptRead = Box<dyn futures01::Future<Item = KeptTransactionState, Error = String> + Send>;

/// A send that is followed (R140): its error kept the signed transaction, and the coin has the read of R141 for
/// that transaction.
pub(crate) struct FollowedSend<'a> {
    coin: &'a MmCoinEnum,
    kept_tx: TransactionEnum,
    /// How the asked nodes answered the broadcast of the send ([`TransactionErr::failed_broadcast_kind`]).
    kind: Option<FailedBroadcastKind>,
    /// The first read, which the coin gave when it was asked whether it has one.
    first_read: KeptRead,
    /// The moment of the send's error, in seconds since the epoch.
    error_at: u64,
}

/// The send of `coin` that ended with `err`, when it is followed (R140); `None` when the error kept no transaction
/// or the coin has no read for the one it kept. It is called at the send's error: the bounds of the wait count
/// from this moment.
pub(crate) fn followed_send<'a>(coin: &'a MmCoinEnum, err: &TransactionErr) -> Option<FollowedSend<'a>> {
    let kept_tx = err.get_tx()?;
    let first_read = coin.read_kept_transaction(&kept_tx)?;
    Some(FollowedSend {
        coin,
        kept_tx,
        kind: err.failed_broadcast_kind(),
        first_read,
        error_at: now_ms() / 1000,
    })
}

impl FollowedSend<'_> {
    /// The wait of R142 for the step `step` of `role` ("maker" or "taker"). `deadline` is the step's own deadline
    /// in seconds since the epoch, where the step has one: neither a broadcast nor the wait goes past it.
    ///
    /// - The read answers held, or a broadcast of the same bytes is taken by a node: [`KeptSendEnd::Held`].
    /// - The read answers gone twice in a row: [`KeptSendEnd::NotHeld`] without a phrase. For a send that every
    ///   asked node refused, "not taken" counts as gone, and nothing is broadcast again.
    /// - The read answers "not taken": the transaction is broadcast again at each ask made within
    ///   `pacing.rebroadcast_secs` of the send's error; after that, `pacing.unheld_asks` such answers in a row end
    ///   the wait with [`NO_NODE_HELD_IT`].
    /// - The wait reaches the earlier of `pacing.bound_secs` after the send's error and `deadline`: it ends with
    ///   [`STATE_NOT_READ`].
    pub(crate) async fn wait(
        self,
        swap_uuid: &Uuid,
        role: &str,
        step: FollowedStep,
        deadline: Option<u64>,
        pacing: KeptSendPacing,
    ) -> KeptSendEnd {
        let FollowedSend {
            coin,
            kept_tx,
            kind,
            first_read,
            error_at,
        } = self;
        let error_at = error_at.saturating_sub(pacing.error_age_secs);
        let not_past_deadline = |until: u64| deadline.map_or(until, |deadline| until.min(deadline));
        let wait = FailedSendWait {
            kind,
            rebroadcast_until: not_past_deadline(error_at + pacing.rebroadcast_secs),
            ends_after_asks: Some(pacing.unheld_asks),
            cap_ends_fast_phase: true,
        };
        let cap_until = not_past_deadline(error_at + pacing.bound_secs);
        let ticker = coin.ticker();
        let named = FailedSendStep {
            role,
            step: step.name(),
        };
        let mut first_read = Some(first_read);
        // The line of a broadcast that a node took says that the transaction is held; no second line follows it.
        let taken_at_broadcast = AtomicBool::new(false);
        let answer = ask_after_failed_send(
            swap_uuid,
            named,
            ticker,
            pacing.asks,
            cap_until,
            wait,
            &kept_tx,
            || {
                let asked = first_read.take().or_else(|| coin.read_kept_transaction(&kept_tx));
                let kept_tx = &kept_tx;
                async move {
                    let Some(asked) = asked else {
                        return ERR!("the coin has no read for the kept transaction");
                    };
                    match asked.compat().await? {
                        KeptTransactionState::Held => Ok(Some(kept_tx.clone())),
                        KeptTransactionState::MinedFailed if step.holds_mined_and_failed() => Ok(Some(kept_tx.clone())),
                        KeptTransactionState::MinedFailed | KeptTransactionState::Gone => Ok(None),
                    }
                }
            },
            || {
                let (kept_tx, taken_at_broadcast) = (&kept_tx, &taken_at_broadcast);
                async move {
                    let outcome = coin.rebroadcast_kept_transaction(kept_tx).await;
                    if outcome == Some(PaymentRebroadcast::Held) {
                        taken_at_broadcast.store(true, Ordering::Relaxed);
                    }
                    outcome
                }
            },
        )
        .await;
        match answer {
            ResumedPaymentAnswer::Found(_) => {
                if !taken_at_broadcast.load(Ordering::Relaxed) {
                    say(Level::Info, held_line(swap_uuid, named, ticker));
                }
                KeptSendEnd::Held(Box::new(kept_tx))
            },
            ResumedPaymentAnswer::NotSent | ResumedPaymentAnswer::NotSentAfterBound => KeptSendEnd::NotHeld(None),
            ResumedPaymentAnswer::NoNodeTookIt => KeptSendEnd::NotHeld(Some(NO_NODE_HELD_IT)),
            // `Failed` is not an answer to this question; were it given, the transaction would not be known to be
            // gone, so it reads as a wait that reached its bound.
            ResumedPaymentAnswer::UndeterminedAtCap(_) | ResumedPaymentAnswer::Failed(_) => {
                KeptSendEnd::NotHeld(Some(STATE_NOT_READ))
            },
        }
    }
}

/// [`FollowedSend::wait`] for a send that may not be followed: a send that is not followed ends as
/// [`KeptSendEnd::NotHeld`] without a phrase, at once.
pub(crate) async fn wait_if_followed(
    followed: Option<FollowedSend<'_>>,
    swap_uuid: &Uuid,
    role: &str,
    step: FollowedStep,
    deadline: Option<u64>,
    pacing: KeptSendPacing,
) -> KeptSendEnd {
    match followed {
        Some(followed) => followed.wait(swap_uuid, role, step, deadline, pacing).await,
        None => KeptSendEnd::NotHeld(None),
    }
}

/// The stub coin with a scripted read and a scripted broadcast of a kept transaction, and the shortened pace of the
/// tests of the followed sends.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod scripted {
    use super::*;
    use coins::swap_evidence::{undetermined, FAILED_SEND_NONCE_UNUSED};
    use coins::{SwapOps, TestCoin};
    use mocktopus::mocking::*;
    use std::cell::{Cell, RefCell};

    /// One answer of the scripted read of a kept transaction.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Read {
        Held,
        MinedFailed,
        Gone,
        /// No node returns the transaction and its nonce is unused: the marked error the swap machine recognizes.
        NotTaken,
        /// An answer the coin marks as undetermined for another reason; it names a node.
        Undetermined,
        /// A plain error that names a node.
        Fails,
    }

    /// The label of a node in the marked errors of the scripted read; no line and no stored text may carry it.
    pub(crate) const NODE: &str = "node-a.example:8545";
    /// The plain error of the scripted read; no line and no stored text may carry it.
    pub(crate) const READ_ERROR: &str = "read refused by node-b.example:8545";
    /// The parts of the texts of the scripted coin that no line of a wait and no stored text may carry.
    pub(crate) const NODE_TEXTS: [&str; 4] = [NODE, READ_ERROR, "node-a.example", "node-b.example"];

    thread_local! {
        static HAS_READ: Cell<bool> = const { Cell::new(false) };
        /// The answers of the read, in order; `THEN` for ever after the last one.
        static SCRIPT: RefCell<Vec<Read>> = const { RefCell::new(Vec::new()) };
        static THEN: Cell<Read> = const { Cell::new(Read::Fails) };
        /// How many times the coin was asked whether it has the read, and how many reads it gave.
        static READ_REQUESTS: Cell<usize> = const { Cell::new(0) };
        static READS: Cell<usize> = const { Cell::new(0) };
        /// What the broadcast answers, call by call, and "open" after the last one; `None`: the coin has no such op.
        static BROADCASTS: Cell<Option<&'static [PaymentRebroadcast]>> = const { Cell::new(None) };
        static BROADCAST_CALLS: Cell<usize> = const { Cell::new(0) };
        /// The hash of the transaction the coin is to be asked about.
        static KEPT_HASH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    /// What the scripted coin answers about the kept transaction.
    #[derive(Clone, Copy)]
    pub(crate) struct Coin {
        /// Whether the coin has the read for the kept transaction.
        pub has_read: bool,
        /// The answers of the read, in order.
        pub reads: &'static [Read],
        /// What the read answers after `reads`.
        pub then: Read,
        /// What the broadcast answers, call by call, and "open" after the last one; `None`: the coin has no op.
        pub broadcasts: Option<&'static [PaymentRebroadcast]>,
    }

    /// A coin with the read, which fails for ever, and with a broadcast that stays open.
    pub(crate) const COIN: Coin = Coin {
        has_read: true,
        reads: &[],
        then: Read::Fails,
        broadcasts: Some(&[]),
    };

    /// Makes the stub coin answer as `coin` says about the kept transaction `kept`, and starts the counts again.
    pub(crate) fn coin_answers(coin: Coin, kept: &TransactionEnum) {
        HAS_READ.with(|c| c.set(coin.has_read));
        SCRIPT.with(|script| *script.borrow_mut() = coin.reads.to_vec());
        THEN.with(|c| c.set(coin.then));
        READ_REQUESTS.with(|c| c.set(0));
        READS.with(|c| c.set(0));
        BROADCASTS.with(|c| c.set(coin.broadcasts));
        BROADCAST_CALLS.with(|c| c.set(0));
        KEPT_HASH.with(|hash| *hash.borrow_mut() = kept.tx_hash().0);
        TestCoin::read_kept_transaction.mock_safe(|_, kept| {
            READ_REQUESTS.with(|c| c.set(c.get() + 1));
            if !HAS_READ.with(|c| c.get()) {
                return MockResult::Return(None);
            }
            let is_the_kept_tx = KEPT_HASH.with(|hash| *hash.borrow() == kept.tx_hash().0);
            assert!(is_the_kept_tx, "another transaction than the kept one is read");
            let asked = READS.with(|c| c.replace(c.get() + 1));
            let scripted = SCRIPT.with(|script| script.borrow().get(asked).copied());
            let answer = match scripted.unwrap_or_else(|| THEN.with(|c| c.get())) {
                Read::Held => Ok(KeptTransactionState::Held),
                Read::MinedFailed => Ok(KeptTransactionState::MinedFailed),
                Read::Gone => Ok(KeptTransactionState::Gone),
                Read::NotTaken => Err(undetermined(FAILED_SEND_NONCE_UNUSED, &[NODE])),
                Read::Undetermined => Err(undetermined("the nodes disagree", &[NODE])),
                Read::Fails => Err(READ_ERROR.to_owned()),
            };
            MockResult::Return(Some(Box::new(futures01::future::result(answer))))
        });
        TestCoin::rebroadcast_kept_transaction.mock_safe(|_, kept| {
            let call = BROADCAST_CALLS.with(|c| c.replace(c.get() + 1));
            let is_the_kept_tx = KEPT_HASH.with(|hash| *hash.borrow() == kept.tx_hash().0);
            assert!(
                is_the_kept_tx,
                "another transaction than the kept one is broadcast again"
            );
            let outcome = BROADCASTS
                .with(|c| c.get())
                .map(|script| script.get(call).copied().unwrap_or(PaymentRebroadcast::Open));
            MockResult::Return(Box::pin(futures::future::ready(outcome)))
        });
    }

    /// How many times the coin was asked whether it has the read.
    pub(crate) fn read_requests() -> usize { READ_REQUESTS.with(|c| c.get()) }

    /// How many reads the coin gave.
    pub(crate) fn reads() -> usize { READS.with(|c| c.get()) }

    /// How many times the coin was asked to broadcast the kept transaction again.
    pub(crate) fn broadcasts() -> usize { BROADCAST_CALLS.with(|c| c.get()) }

    /// The asks of the tests: three attempts of the fast phase, a few milliseconds apart.
    pub(crate) const QUICK_ASKS: ResumedPaymentPacing = ResumedPaymentPacing {
        fast_interval_secs: 0.01,
        fast_attempts: 3,
        fast_window_secs: 600.,
        slow_interval_secs: 0.01,
    };

    /// The bounds of a running swap at the pace of the tests; the send's error is now.
    pub(crate) const QUICK: KeptSendPacing = KeptSendPacing {
        asks: QUICK_ASKS,
        ..KEPT_SEND_PACING
    };

    /// The same with the send's error past the bound for broadcasting again and within the bound of the wait.
    pub(crate) const PAST_THE_REBROADCAST_BOUND: KeptSendPacing = KeptSendPacing {
        error_age_secs: REBROADCAST_BOUND_SECS + 10,
        ..QUICK
    };

    /// The same with the send's error the whole bound of the wait back.
    pub(crate) const AT_THE_BOUND: KeptSendPacing = KeptSendPacing {
        error_age_secs: WAIT_BOUND_SECS,
        ..QUICK
    };

    /// The error of the scripted send.
    pub(crate) const SEND_ERROR: &str = "the broadcast was answered by no node";

    /// The error of a send that kept `tx` and names `kind`, when it names one.
    pub(crate) fn send_error_keeping(tx: &TransactionEnum, kind: Option<FailedBroadcastKind>) -> TransactionErr {
        let text = SEND_ERROR.to_owned();
        match kind {
            None => TransactionErr::TxRecoverable(tx.clone(), text),
            Some(kind) => TransactionErr::BroadcastFailed {
                tx: tx.clone(),
                text,
                kind,
            },
        }
    }

    /// The lines of a wait that name the swap `uuid`: the level and the text, in the order they were written.
    pub(crate) fn lines(uuid: &Uuid) -> Vec<(Level, String)> { super::super::resumed_payment::wait_lines_naming(uuid) }

    /// Asserts that no line of the waits of the swap `uuid` and none of `texts` carries a text of the scripted
    /// coin's nodes.
    pub(crate) fn assert_no_node_text(uuid: &Uuid, texts: &[&str]) {
        let lines = lines(uuid);
        let all = lines.iter().map(|(_, line)| line.as_str()).chain(texts.iter().copied());
        for text in all {
            for part in NODE_TEXTS {
                assert!(!text.contains(part), "a line or a stored text carries a text of a node");
            }
        }
    }

    // ---- the cases every followed send of a swap is tested with ----

    /// The transaction the scripted sends keep.
    pub(crate) fn kept_tx() -> TransactionEnum {
        coins::utxo::UtxoTx {
            lock_time: 51_142,
            ..Default::default()
        }
        .into()
    }

    /// What a step of a swap did after its send ended with an error.
    pub(crate) struct StepRun {
        pub uuid: Uuid,
        /// The ticker of the coin of the send.
        pub ticker: String,
        /// The hash of the transaction of the step's success event, when the step went on as after a send that
        /// returned its transaction. The runner has asserted the stage that follows a successful send.
        pub sent: Option<Vec<u8>>,
        /// The stored text of the failed send, when the step stored one: the text of the step's failure event, or,
        /// for the taker's claim, the text of the entry of R118 of the send. The runner has asserted the stage that
        /// follows a failed send.
        pub stored: Option<String>,
        /// The number of entries of R118 the step added.
        pub entries: usize,
    }

    /// One of the five followed sends, as the cases below run it.
    pub(crate) struct Step {
        /// Runs the step of a swap whose send ends with the given error, on a coin that answers as scripted, at the
        /// given pace. It installs the script with [`coin_answers`] for [`kept_tx`].
        pub run: fn(Coin, TransactionErr, KeptSendPacing) -> StepRun,
        pub role: &'static str,
        pub step: FollowedStep,
        /// Whether a failed send of the step that kept its transaction adds an entry of R118: every step but the
        /// fee.
        pub records: bool,
    }

    const UNANSWERED: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::NotEveryNodeAnswered);
    const REFUSED_BY_ALL: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::EveryNodeRefused);

    fn named(step: &Step) -> FailedSendStep<'static> {
        FailedSendStep {
            role: step.role,
            step: step.step.name(),
        }
    }

    /// The line that starts the wait of `run` after a send whose error names `kind`.
    fn start_line(run: &StepRun, step: &Step, kind: Option<FailedBroadcastKind>) -> (Level, String) {
        let wait = FailedSendWait {
            kind,
            rebroadcast_until: 0,
            ends_after_asks: None,
            cap_ends_fast_phase: true,
        };
        let line = super::super::resumed_payment::failed_send_start_line(&run.uuid, named(step), &run.ticker, &wait);
        (Level::Warn, line)
    }

    /// R143: the step went on as after a send that returned the kept transaction, without a failure and without
    /// an entry of R118.
    fn assert_counts_as_sent(run: &StepRun) {
        assert!(
            run.sent == Some(kept_tx().tx_hash().0),
            "the step did not record the kept transaction as sent"
        );
        assert!(
            run.stored.is_none(),
            "a step whose transaction is held stored a failure"
        );
        assert_eq!(
            run.entries, 0,
            "a step whose transaction is held added an entry of R118"
        );
        assert_no_node_text(&run.uuid, &[]);
    }

    /// R144: the step ended as a failed send ends, and its stored text is the send's error, then `phrase` when
    /// the wait ended by R142 item 3 or item 5.
    fn assert_not_held(run: &StepRun, step: &Step, phrase: Option<&str>) {
        assert!(run.sent.is_none(), "a transaction no node holds was recorded as sent");
        let stored = run
            .stored
            .as_deref()
            .expect("the step stored no text of the failed send");
        assert!(
            stored.contains(SEND_ERROR),
            "the stored text does not carry the send's error"
        );
        match phrase {
            Some(phrase) => assert!(
                stored.ends_with(&format!("; {}", phrase)),
                "the stored text does not end with the phrase of how the wait ended"
            ),
            None => assert!(
                !stored.contains(NO_NODE_HELD_IT) && !stored.contains(STATE_NOT_READ),
                "the stored text carries a phrase of a wait"
            ),
        }
        assert_eq!(
            run.entries,
            usize::from(step.records),
            "the step added another number of entries of R118 than a failed send adds"
        );
        assert_no_node_text(&run.uuid, &[stored]);
    }

    /// Held at the first ask (R142 item 1, R143): the success event with the kept transaction, the next stage, no
    /// failure event and no entry of R118; one line starts the wait and one says that the transaction is held.
    pub(crate) fn check_held_at_the_first_ask(step: &Step) {
        let script = Coin {
            reads: &[Read::Held],
            ..COIN
        };
        let run = (step.run)(script, send_error_keeping(&kept_tx(), UNANSWERED), QUICK);
        assert_counts_as_sent(&run);
        assert_eq!((reads(), broadcasts()), (1, 0));
        assert_eq!(lines(&run.uuid), vec![
            start_line(&run, step, UNANSWERED),
            (Level::Info, held_line(&run.uuid, named(step), &run.ticker)),
        ]);
    }

    /// Not taken, then a broadcast that a node takes (R142 items 3 and 6): the same end as held; the lines are
    /// the warning of the start, the line of the first broadcast and the line of the broadcast a node took.
    pub(crate) fn check_not_taken_then_a_broadcast_a_node_takes(step: &Step) {
        use super::super::resumed_payment::{rebroadcast_held_line, rebroadcast_started_line};

        let script = Coin {
            then: Read::NotTaken,
            broadcasts: Some(&[PaymentRebroadcast::Open, PaymentRebroadcast::Held]),
            ..COIN
        };
        let run = (step.run)(script, send_error_keeping(&kept_tx(), UNANSWERED), QUICK);
        assert_counts_as_sent(&run);
        assert_eq!((reads(), broadcasts()), (2, 2));
        let lines = lines(&run.uuid);
        assert_eq!(lines.len(), 3, "the wait wrote another number of lines than three");
        assert_eq!(lines[0], start_line(&run, step, UNANSWERED));
        // The line of the first broadcast names the seconds that are left of the bound; any number is taken.
        let first_broadcast = rebroadcast_started_line(&run.uuid, named(step), &run.ticker, &QUICK.asks, 0);
        let head = first_broadcast
            .strip_suffix("0 s more")
            .expect("the line ends with the seconds left");
        assert_eq!(lines[1].0, Level::Info);
        assert!(
            lines[1].1.starts_with(head) && lines[1].1.ends_with(" s more"),
            "the line of the first broadcast has another text"
        );
        assert_eq!(
            lines[2],
            (Level::Info, rebroadcast_held_line(&run.uuid, named(step), &run.ticker))
        );
    }

    /// A send every asked node refused (R142 item 3): nothing is broadcast again, and after two asks the step
    /// ends as a failed send ends, with the send's error and no phrase.
    pub(crate) fn check_a_send_every_node_refused(step: &Step) {
        let script = Coin {
            then: Read::NotTaken,
            broadcasts: Some(&[PaymentRebroadcast::Held]),
            ..COIN
        };
        let run = (step.run)(script, send_error_keeping(&kept_tx(), REFUSED_BY_ALL), QUICK);
        assert_not_held(&run, step, None);
        assert_eq!((reads(), broadcasts()), (2, 0));
        assert_eq!(lines(&run.uuid), vec![start_line(&run, step, REFUSED_BY_ALL)]);
    }

    /// Not taken past the bound for broadcasting again (R142 item 3): nothing is broadcast, two asks end the wait,
    /// and the stored text ends with the phrase of that end.
    pub(crate) fn check_not_taken_past_the_rebroadcast_bound(step: &Step) {
        use super::super::resumed_payment::rebroadcast_bound_passed_line;

        let script = Coin {
            then: Read::NotTaken,
            broadcasts: Some(&[PaymentRebroadcast::Held]),
            ..COIN
        };
        let run = (step.run)(
            script,
            send_error_keeping(&kept_tx(), UNANSWERED),
            PAST_THE_REBROADCAST_BOUND,
        );
        assert_not_held(&run, step, Some(NO_NODE_HELD_IT));
        assert_eq!((reads(), broadcasts()), (2, 0));
        assert_eq!(lines(&run.uuid), vec![
            start_line(&run, step, UNANSWERED),
            (
                Level::Info,
                rebroadcast_bound_passed_line(&run.uuid, named(step), &run.ticker)
            ),
        ]);
    }

    /// Undetermined to the bound (R142 items 4 and 5): the step ends as a failed send ends, and the stored text
    /// ends with the phrase of the bound.
    pub(crate) fn check_undetermined_to_the_bound(step: &Step) {
        let script = Coin {
            then: Read::Undetermined,
            ..COIN
        };
        let run = (step.run)(script, send_error_keeping(&kept_tx(), UNANSWERED), AT_THE_BOUND);
        assert_not_held(&run, step, Some(STATE_NOT_READ));
        assert_eq!((reads(), broadcasts()), (1, 0));
        assert_eq!(lines(&run.uuid), vec![start_line(&run, step, UNANSWERED)]);
    }

    /// Mined and failed (R141): held for a claim, gone for a fee and a refund.
    pub(crate) fn check_mined_and_failed(step: &Step) {
        let script = Coin {
            then: Read::MinedFailed,
            ..COIN
        };
        let run = (step.run)(script, send_error_keeping(&kept_tx(), UNANSWERED), QUICK);
        if step.step == FollowedStep::Claim {
            assert_counts_as_sent(&run);
            assert_eq!((reads(), broadcasts()), (1, 0));
        } else {
            assert_not_held(&run, step, None);
            assert_eq!((reads(), broadcasts()), (2, 0));
        }
    }

    /// A send that is not followed (R140): an error that kept no transaction, and a coin without the read. The
    /// step ends as a failed send ends, at once and without a line of a wait.
    pub(crate) fn check_a_send_that_is_not_followed(step: &Step) {
        let script = Coin {
            reads: &[Read::Held],
            ..COIN
        };
        let run = (step.run)(script, TransactionErr::Plain(SEND_ERROR.to_owned()), QUICK);
        assert!(
            run.sent.is_none(),
            "a send that kept no transaction was recorded as sent"
        );
        assert_eq!(run.entries, 0, "a send that kept no transaction added an entry of R118");
        if let Some(stored) = run.stored.as_deref() {
            assert!(
                stored.contains(SEND_ERROR) && !stored.contains(STATE_NOT_READ) && !stored.contains(NO_NODE_HELD_IT),
                "the stored text is not the send's error alone"
            );
        }
        assert_eq!((read_requests(), reads(), broadcasts()), (0, 0, 0));
        assert!(
            lines(&run.uuid).is_empty(),
            "a send that is not followed wrote a line of a wait"
        );

        let script = Coin {
            has_read: false,
            reads: &[Read::Held],
            ..COIN
        };
        let run = (step.run)(script, send_error_keeping(&kept_tx(), UNANSWERED), QUICK);
        assert_not_held(&run, step, None);
        assert_eq!((read_requests(), reads(), broadcasts()), (1, 0, 0));
        assert!(
            lines(&run.uuid).is_empty(),
            "a send that is not followed wrote a line of a wait"
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::scripted::{coin_answers, Coin, Read, AT_THE_BOUND, COIN, PAST_THE_REBROADCAST_BOUND, QUICK};
    use super::*;
    use crate::mm2::lp_swap::resumed_payment::{failed_send_start_line, rebroadcast_bound_passed_line,
                                               rebroadcast_held_line, rebroadcast_started_line};
    use coins::TestCoin;
    use common::block_on;

    fn kept_tx() -> TransactionEnum { TransactionEnum::from(coins::utxo::UtxoTx::default()) }

    fn coin() -> MmCoinEnum { MmCoinEnum::Test(TestCoin::new("ETH")) }

    const UNANSWERED: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::NotEveryNodeAnswered);
    const REFUSED_BY_ALL: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::EveryNodeRefused);

    /// What a wait did.
    struct Run {
        uuid: Uuid,
        end: KeptSendEnd,
        reads: usize,
        broadcasts: usize,
    }

    /// Runs the wait of `step` after a send whose error kept a transaction and names `kind`, with the coin `script`.
    /// `deadline_in_secs` is how far ahead the step's deadline lies, when it has one.
    fn run(
        script: Coin,
        kind: Option<FailedBroadcastKind>,
        step: FollowedStep,
        deadline_in_secs: Option<u64>,
        pacing: KeptSendPacing,
    ) -> Run {
        let kept = kept_tx();
        coin_answers(script, &kept);
        let coin = coin();
        let err = scripted::send_error_keeping(&kept, kind);
        let followed = followed_send(&coin, &err).expect("the send is followed");
        let uuid = Uuid::new_v4();
        let deadline = deadline_in_secs.map(|secs| now_ms() / 1000 + secs);
        let end = block_on(followed.wait(&uuid, "taker", step, deadline, pacing));
        Run {
            uuid,
            end,
            reads: scripted::reads(),
            broadcasts: scripted::broadcasts(),
        }
    }

    fn is_held(end: &KeptSendEnd) -> bool {
        matches!(end, KeptSendEnd::Held(tx) if tx.tx_hash() == kept_tx().tx_hash())
    }

    const STEPS: [FollowedStep; 3] = [FollowedStep::Fee, FollowedStep::Claim, FollowedStep::Refund];

    /// R140: a send whose error kept no transaction, and a coin without the read, are not followed; the coin is
    /// asked for the read only when a transaction was kept.
    #[test]
    fn a_send_without_a_kept_transaction_or_of_a_coin_without_the_read_is_not_followed() {
        let kept = kept_tx();
        coin_answers(COIN, &kept);
        let plain = TransactionErr::Plain("no transaction was signed".to_owned());
        assert!(
            followed_send(&coin(), &plain).is_none(),
            "a send without a transaction is followed"
        );
        assert_eq!(scripted::read_requests(), 0);

        coin_answers(
            Coin {
                has_read: false,
                ..COIN
            },
            &kept,
        );
        let err = scripted::send_error_keeping(&kept, None);
        assert!(
            followed_send(&coin(), &err).is_none(),
            "a coin without the read is followed"
        );
        assert_eq!((scripted::read_requests(), scripted::reads()), (1, 0));

        let end = block_on(wait_if_followed(
            None,
            &Uuid::new_v4(),
            "maker",
            FollowedStep::Claim,
            None,
            QUICK,
        ));
        assert!(
            matches!(end, KeptSendEnd::NotHeld(None)),
            "a send that is not followed has an end of a wait"
        );
    }

    /// R142 item 1, R143: held at the first ask ends the wait at once, with the kept transaction; one line starts
    /// the wait and one says that the transaction is held.
    #[test]
    fn held_at_the_first_ask_ends_the_wait_with_the_kept_transaction() {
        for step in STEPS {
            let script = Coin {
                reads: &[Read::Held],
                ..COIN
            };
            let run = run(script, UNANSWERED, step, None, QUICK);
            assert!(is_held(&run.end), "the wait did not end as held");
            assert_eq!((run.reads, run.broadcasts), (1, 0));
            let named = FailedSendStep {
                role: "taker",
                step: step.name(),
            };
            let wait = FailedSendWait {
                kind: UNANSWERED,
                rebroadcast_until: 0,
                ends_after_asks: None,
                cap_ends_fast_phase: true,
            };
            assert_eq!(scripted::lines(&run.uuid), vec![
                (Level::Warn, failed_send_start_line(&run.uuid, named, "ETH", &wait)),
                (Level::Info, held_line(&run.uuid, named, "ETH")),
            ]);
        }
    }

    /// R141: a transaction that is mined and failed is held for a claim and gone for a fee and a refund.
    #[test]
    fn mined_and_failed_is_held_for_a_claim_and_gone_for_a_fee_and_a_refund() {
        let script = Coin {
            then: Read::MinedFailed,
            ..COIN
        };
        let run_of = |step| run(script, UNANSWERED, step, None, QUICK);
        let claim = run_of(FollowedStep::Claim);
        assert!(is_held(&claim.end), "a claim that is mined and failed is not held");
        assert_eq!(claim.reads, 1);
        for step in [FollowedStep::Fee, FollowedStep::Refund] {
            let run = run_of(step);
            assert!(
                matches!(run.end, KeptSendEnd::NotHeld(None)),
                "mined and failed is not gone"
            );
            assert_eq!((run.reads, run.broadcasts), (2, 0));
        }
    }

    /// R142 item 2: gone twice in a row ends the wait without a phrase; another answer between starts the two
    /// again.
    #[test]
    fn gone_twice_in_a_row_ends_the_wait_without_a_phrase() {
        let script = Coin {
            reads: &[Read::Gone, Read::Gone],
            ..COIN
        };
        let run_twice = run(script, UNANSWERED, FollowedStep::Refund, None, QUICK);
        assert!(
            matches!(run_twice.end, KeptSendEnd::NotHeld(None)),
            "gone twice has a phrase"
        );
        assert_eq!((run_twice.reads, run_twice.broadcasts), (2, 0));

        let script = Coin {
            reads: &[Read::Gone, Read::Undetermined, Read::Gone, Read::Gone],
            ..COIN
        };
        let run_again = run(script, UNANSWERED, FollowedStep::Refund, None, QUICK);
        assert!(
            matches!(run_again.end, KeptSendEnd::NotHeld(None)),
            "gone twice has a phrase"
        );
        assert_eq!(run_again.reads, 4);

        let script = Coin {
            reads: &[Read::Gone, Read::Held],
            ..COIN
        };
        let run_held = run(script, UNANSWERED, FollowedStep::Refund, None, QUICK);
        assert!(
            is_held(&run_held.end),
            "held after one gone did not end the wait as held"
        );
    }

    /// R142 items 3 and 6: "not taken" is followed by a broadcast of the same bytes at each ask within the bound; a
    /// broadcast that a node takes ends the wait as held. The lines: one warning at the start, one at the first
    /// broadcast, one when a node took it.
    #[test]
    fn not_taken_is_broadcast_again_and_a_broadcast_a_node_takes_is_held() {
        for step in STEPS {
            let script = Coin {
                then: Read::NotTaken,
                broadcasts: Some(&[
                    PaymentRebroadcast::Open,
                    PaymentRebroadcast::Refused,
                    PaymentRebroadcast::Held,
                ]),
                ..COIN
            };
            let run = run(script, UNANSWERED, step, None, QUICK);
            assert!(is_held(&run.end), "the wait did not end as held");
            assert_eq!((run.reads, run.broadcasts), (3, 3));
            let named = FailedSendStep {
                role: "taker",
                step: step.name(),
            };
            let lines = scripted::lines(&run.uuid);
            assert_eq!(lines.len(), 3, "the wait wrote another number of lines than three");
            let wait = FailedSendWait {
                kind: UNANSWERED,
                rebroadcast_until: 0,
                ends_after_asks: None,
                cap_ends_fast_phase: true,
            };
            assert_eq!(
                lines[0],
                (Level::Warn, failed_send_start_line(&run.uuid, named, "ETH", &wait))
            );
            // The line of the first broadcast names the seconds that are left of the bound; any number is taken.
            let first_broadcast = rebroadcast_started_line(&run.uuid, named, "ETH", &QUICK.asks, 0);
            let head = first_broadcast
                .strip_suffix("0 s more")
                .expect("the line ends with the seconds left");
            assert_eq!(lines[1].0, Level::Info);
            assert!(
                lines[1].1.starts_with(head) && lines[1].1.ends_with(" s more"),
                "the line of the first broadcast has another text"
            );
            assert_eq!(lines[2], (Level::Info, rebroadcast_held_line(&run.uuid, named, "ETH")));
        }
    }

    /// R142 item 3: a send that every asked node refused is not broadcast again, and "not taken" counts as gone
    /// for it: two in a row end the wait without a phrase.
    #[test]
    fn a_send_every_node_refused_is_not_broadcast_again_and_ends_after_two_asks() {
        let script = Coin {
            then: Read::NotTaken,
            broadcasts: Some(&[PaymentRebroadcast::Held]),
            ..COIN
        };
        for pacing in [QUICK, PAST_THE_REBROADCAST_BOUND] {
            let run = run(script, REFUSED_BY_ALL, FollowedStep::Fee, None, pacing);
            assert!(matches!(run.end, KeptSendEnd::NotHeld(None)), "the wait has a phrase");
            assert_eq!((run.reads, run.broadcasts), (2, 0));
        }
    }

    /// R142 items 3 and 6: after the bound for broadcasting again nothing is broadcast, one line says so, and two
    /// asks in a row with "not taken" end the wait with the phrase of that end.
    #[test]
    fn not_taken_past_the_rebroadcast_bound_ends_after_two_asks_with_its_phrase() {
        let script = Coin {
            then: Read::NotTaken,
            broadcasts: Some(&[PaymentRebroadcast::Held]),
            ..COIN
        };
        let run_past = run(
            script,
            UNANSWERED,
            FollowedStep::Refund,
            None,
            PAST_THE_REBROADCAST_BOUND,
        );
        assert!(
            matches!(run_past.end, KeptSendEnd::NotHeld(Some(NO_NODE_HELD_IT))),
            "the wait did not end with the phrase of a transaction no node held"
        );
        assert_eq!((run_past.reads, run_past.broadcasts), (2, 0));
        let named = FailedSendStep {
            role: "taker",
            step: "refund",
        };
        let lines = scripted::lines(&run_past.uuid);
        assert_eq!(lines.len(), 2, "the wait wrote another number of lines than two");
        assert_eq!(
            lines[1],
            (Level::Info, rebroadcast_bound_passed_line(&run_past.uuid, named, "ETH"))
        );

        // Another answer between the two starts them again.
        let script = Coin {
            reads: &[Read::NotTaken, Read::Undetermined],
            then: Read::NotTaken,
            ..COIN
        };
        let run_again = run(
            script,
            UNANSWERED,
            FollowedStep::Refund,
            None,
            PAST_THE_REBROADCAST_BOUND,
        );
        assert!(
            matches!(run_again.end, KeptSendEnd::NotHeld(Some(NO_NODE_HELD_IT))),
            "the wait did not end with the phrase of a transaction no node held"
        );
        assert_eq!((run_again.reads, run_again.broadcasts), (4, 0));
    }

    /// R142 items 4 and 5: an undetermined answer is asked again, and a wait that reaches its bound ends with the
    /// phrase of the bound. The bound is the earlier of the bound of the wait and the step's deadline.
    #[test]
    fn an_undetermined_wait_ends_at_its_bound_with_the_phrase_of_the_bound() {
        for then in [Read::Undetermined, Read::Fails] {
            let script = Coin { then, ..COIN };
            let run_bound = run(script, UNANSWERED, FollowedStep::Claim, None, AT_THE_BOUND);
            assert!(
                matches!(run_bound.end, KeptSendEnd::NotHeld(Some(STATE_NOT_READ))),
                "the wait did not end with the phrase of the bound"
            );
            assert_eq!((run_bound.reads, run_bound.broadcasts), (1, 0));

            // The step's deadline has come: the wait ends there although its own bound lies ahead.
            let run_deadline = run(script, UNANSWERED, FollowedStep::Claim, Some(0), QUICK);
            assert!(
                matches!(run_deadline.end, KeptSendEnd::NotHeld(Some(STATE_NOT_READ))),
                "the wait did not end at the step's deadline"
            );
            assert_eq!(run_deadline.reads, 1);
        }

        // Within the bound an undetermined answer is asked again.
        let script = Coin {
            reads: &[
                Read::Undetermined,
                Read::Fails,
                Read::Undetermined,
                Read::Fails,
                Read::Held,
            ],
            ..COIN
        };
        let run_asked = run(script, UNANSWERED, FollowedStep::Claim, Some(10_000), QUICK);
        assert!(is_held(&run_asked.end), "the wait did not go on to the held answer");
        assert_eq!(run_asked.reads, 5);
    }

    /// R142 item 3: nothing is broadcast past the step's deadline, although the bound for broadcasting again lies
    /// ahead.
    #[test]
    fn nothing_is_broadcast_again_past_the_deadline_of_the_step() {
        let script = Coin {
            then: Read::NotTaken,
            broadcasts: Some(&[PaymentRebroadcast::Held]),
            ..COIN
        };
        // The deadline lay one second before the wait started.
        let kept = kept_tx();
        coin_answers(script, &kept);
        let coin = coin();
        let err = scripted::send_error_keeping(&kept, UNANSWERED);
        let followed = followed_send(&coin, &err).expect("the send is followed");
        let deadline = now_ms() / 1000 - 1;
        let end = block_on(followed.wait(&Uuid::new_v4(), "taker", FollowedStep::Fee, Some(deadline), QUICK));
        assert!(
            matches!(end, KeptSendEnd::NotHeld(Some(STATE_NOT_READ))),
            "the wait did not end at the step's deadline"
        );
        assert_eq!((scripted::reads(), scripted::broadcasts()), (1, 0));
    }

    /// The bounds of a running swap are those of R142, and its asks are those of the payment stages.
    #[test]
    fn the_bounds_of_a_running_swap_are_those_of_the_rule() {
        assert_eq!(KEPT_SEND_PACING.rebroadcast_secs, 120);
        assert_eq!(KEPT_SEND_PACING.unheld_asks, 2);
        assert_eq!(KEPT_SEND_PACING.bound_secs, 600);
        assert_eq!(KEPT_SEND_PACING.error_age_secs, 0);
        assert_eq!(KEPT_SEND_PACING.asks.fast_interval_secs, 30.);
        assert_eq!(
            KEPT_SEND_PACING.asks.fast_interval_secs,
            RESUMED_PAYMENT_PACING.fast_interval_secs
        );
    }

    /// R142 item 6: the lines of a fee, a claim and a refund name the swap, the role, the coin and the step, with
    /// these exact texts.
    #[test]
    fn the_lines_of_a_wait_name_the_swap_the_role_the_coin_and_the_step() {
        let uuid = Uuid::new_v4();
        let wait_of = |kind| FailedSendWait {
            kind,
            rebroadcast_until: 0,
            ends_after_asks: Some(2),
            cap_ends_fast_phase: true,
        };
        let fee = FailedSendStep {
            role: "taker",
            step: "fee",
        };
        let claim = FailedSendStep {
            role: "maker",
            step: "claim",
        };
        let refund = FailedSendStep {
            role: "taker",
            step: "refund",
        };
        assert_eq!(
            failed_send_start_line(&uuid, fee, "ETH", &wait_of(UNANSWERED)),
            format!(
                "Swap {uuid} (taker fee, ETH): the fee send ended with an error after the transaction was signed; \
                 kind of the send failure: not every asked node answered; no new fee is signed, the signed \
                 transaction is broadcast again within a bound while no node holds it, and the chain is asked \
                 whether the fee exists"
            )
        );
        assert_eq!(
            failed_send_start_line(&uuid, claim, "MATIC", &wait_of(REFUSED_BY_ALL)),
            format!(
                "Swap {uuid} (maker claim, MATIC): the claim send ended with an error after the transaction was \
                 signed; kind of the send failure: every asked node refused the transaction; no new claim is \
                 signed, the signed transaction is not broadcast again, and the chain is asked whether the claim \
                 exists"
            )
        );
        assert_eq!(
            rebroadcast_started_line(&uuid, refund, "ETH", &RESUMED_PAYMENT_PACING, 90),
            format!(
                "Swap {uuid} (taker refund, ETH): no node holds the transaction of the failed send; it was \
                 broadcast again to every node of the coin, and it is broadcast again at each check while no node \
                 holds it (every 30 s, later every 120 s), for at most 90 s more"
            )
        );
        assert_eq!(
            rebroadcast_bound_passed_line(&uuid, claim, "ETH"),
            format!(
                "Swap {uuid} (maker claim, ETH): no node holds the transaction of the failed send, and the bound \
                 for broadcasting it again has passed; it is not broadcast any more"
            )
        );
        assert_eq!(
            rebroadcast_held_line(&uuid, fee, "ETH"),
            format!(
                "Swap {uuid} (taker fee, ETH): a node took the transaction of the failed send at a re-broadcast; \
                 the fee counts as sent"
            )
        );
        assert_eq!(
            held_line(&uuid, refund, "ETH"),
            format!(
                "Swap {uuid} (taker refund, ETH): a node holds the transaction of the failed send, or it is mined; \
                 the refund counts as sent"
            )
        );
    }

    /// R144: the stored text is the send's error, and a wait that ended by R142 item 3 or item 5 adds its fixed
    /// phrase.
    #[test]
    fn the_stored_text_is_the_send_error_and_the_phrase_of_the_end_of_the_wait() {
        let text = || "the send's error".to_owned();
        assert_eq!(with_wait_end(text(), None), "the send's error");
        assert_eq!(
            with_wait_end(text(), Some(NO_NODE_HELD_IT)),
            "the send's error; no node held the signed transaction after the bound for broadcasting it again had \
             passed"
        );
        assert_eq!(
            with_wait_end(text(), Some(STATE_NOT_READ)),
            "the send's error; the state of the signed transaction could not be read within the bound of the wait"
        );
    }

    /// R142 item 6: no line of a wait carries a text of a node, whatever the read answers, and a wait that goes
    /// on past the attempts of its fast phase writes no line beyond those of the rule.
    #[test]
    fn no_line_of_a_wait_carries_a_text_of_a_node() {
        let script = Coin {
            reads: &[
                Read::Fails,
                Read::Undetermined,
                Read::NotTaken,
                Read::Fails,
                Read::Undetermined,
            ],
            then: Read::NotTaken,
            ..COIN
        };
        let run = run(
            script,
            UNANSWERED,
            FollowedStep::Claim,
            None,
            PAST_THE_REBROADCAST_BOUND,
        );
        assert!(
            matches!(run.end, KeptSendEnd::NotHeld(Some(NO_NODE_HELD_IT))),
            "the wait did not end with the phrase of a transaction no node held"
        );
        assert_eq!(run.reads, 7);
        let named = FailedSendStep {
            role: "taker",
            step: "claim",
        };
        let lines = scripted::lines(&run.uuid);
        assert_eq!(lines.len(), 2, "the wait wrote another number of lines than two");
        assert_eq!(lines[0].0, Level::Warn);
        assert_eq!(
            lines[1],
            (Level::Info, rebroadcast_bound_passed_line(&run.uuid, named, "ETH"))
        );
        scripted::assert_no_node_text(&run.uuid, &[]);
    }
}
