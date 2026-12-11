//! The question whether a legacy swap's own payment is on chain, asked again within a bound when it cannot be
//! decided (CRD ch.39 §39.11.5A, status note of 2026-11-22; CRD ch.51, status note of 2026-11-28 after R29).
//!
//! A swap restored from a saved log that ends just before the role's payment event may have broadcast its
//! payment before the stop. When the already-sent question cannot be decided (the coin answers an error),
//! such a swap asks again within a bound instead of finishing as unsent. After the bound it treats the
//! payment as possibly sent: it sends nothing, keeps asking at a slower pace, and adopts a payment it finds,
//! so that the ordinary refund chain can recover it.
//!
//! A swap that was not resumed at this step does the same for an answer the coin marks as undetermined
//! ([`coins::swap_evidence::is_undetermined`]); any other error ends its step at once (CRD ch.39 R39.11.19).
//!
//! A payment send that ended with an error which kept the signed transaction is followed in the same way: the
//! coin's read for such a send is asked at the same pace, nothing is sent again, and the step ends as unsent
//! only when that read answers "not sent" twice in a row.

use coins::swap_evidence::{is_undetermined, undetermined_reason_kind};
use coins::TransactionEnum;
use common::executor::Timer;
use common::log::{debug, info, warn};
use common::now_ms;
use std::future::Future;
use uuid::Uuid;

/// The wait between two attempts of the fast phase: the pace the refund stages use after a failed read.
const FAST_INTERVAL_SECS: f64 = 30.;
/// The attempts of the fast phase, the first one included: long enough for a node that is catching up, short
/// enough that an answer of "not sent" can still be followed by a send inside the step's deadline. The last one
/// starts at least 330 s after the first, so the fast phase outlasts one hold of 300 s of an Electrum server
/// after a resource refusal.
const FAST_ATTEMPTS: usize = 12;
/// No attempt of the fast phase starts later than this after the step began, so slow answers cannot stretch
/// the phase beyond a known length.
const FAST_WINDOW_SECS: f64 = 600.;
/// The wait between two attempts of the slow phase: nothing is sent in it, so it only has to find a payment
/// well before the refund deadline.
const SLOW_INTERVAL_SECS: f64 = 120.;

/// The waits of [`ask_already_sent_resumed`], given so a test can shorten them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResumedPaymentPacing {
    pub fast_interval_secs: f64,
    pub fast_attempts: usize,
    pub fast_window_secs: f64,
    pub slow_interval_secs: f64,
}

/// The pacing a running swap uses.
pub(crate) const RESUMED_PAYMENT_PACING: ResumedPaymentPacing = ResumedPaymentPacing {
    fast_interval_secs: FAST_INTERVAL_SECS,
    fast_attempts: FAST_ATTEMPTS,
    fast_window_secs: FAST_WINDOW_SECS,
    slow_interval_secs: SLOW_INTERVAL_SECS,
};

/// Which question [`ask_already_sent_resumed`] asks, and so which answers it asks again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PaymentQuestion {
    /// The already-sent question of a swap resumed at its payment step: every error is asked again.
    Resumed,
    /// The already-sent question of a swap that was not resumed at its payment step: only an error the coin marks
    /// as undetermined is asked again; any other error ends the question at once.
    NotResumed,
    /// The coin's read for a payment whose send ended with an error which kept the signed transaction: every
    /// error is asked again, and "not sent" must be answered twice in a row.
    FailedSend,
}

/// How the question of [`ask_already_sent_resumed`] ended.
pub(crate) enum ResumedPaymentAnswer {
    /// The coin returned the payment; the swap adopts it.
    Found(Box<TransactionEnum>),
    /// The fast phase got the answer "not sent". For the already-sent question the step goes on to its deadline
    /// check and the send; for a failed send (two such answers in a row) the step fails with the send's error.
    NotSent,
    /// The slow phase got the answer "not sent" (for a failed send: the second of two in a row): nothing is sent
    /// any more, the step fails.
    NotSentAfterBound,
    /// The question stayed undetermined until `cap_until`; the text is the coin's last error.
    UndeterminedAtCap(String),
    /// [`PaymentQuestion::NotResumed`] only: the coin answered an error it does not mark as undetermined. The
    /// step fails with this error, as it always did.
    Failed(String),
}

/// What a log line or a stored reason shows of the last error of the question. An error the coin marks as
/// undetermined is named by its kind, which carries no text of a node; so is every error of the read for a failed
/// send. Any other error of the already-sent question of a resumed swap is shown as the coin gave it.
fn shown_error(question: PaymentQuestion, error: &str) -> String {
    match undetermined_reason_kind(error) {
        Some(kind) => kind.to_owned(),
        None if question == PaymentQuestion::FailedSend && error.is_empty() => "none".to_owned(),
        None if question == PaymentQuestion::FailedSend => "the read failed".to_owned(),
        None => error.to_owned(),
    }
}

/// The INFO line of the fast phase when it starts to wait, or `None` when the answer of `attempt` that is asked
/// again does not start a wait that the log has to show.
///
/// The line is written for the already-sent question ([`PaymentQuestion::Resumed`] and
/// [`PaymentQuestion::NotResumed`]) at its first attempt, when the fast phase has more than one attempt. Every
/// other answer of the first attempt ends that question, so its first answer that is asked again is the answer of
/// the first attempt, and the line is written once. [`PaymentQuestion::FailedSend`] writes a WARN line when it
/// starts, and with one attempt the WARN line of the slow phase follows at once.
///
/// The line names the swap, the step and the coin, the pace and the bound. It takes nothing from the coin's error.
fn fast_wait_line(
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    question: PaymentQuestion,
    pacing: &ResumedPaymentPacing,
    attempt: usize,
) -> Option<String> {
    if question == PaymentQuestion::FailedSend || attempt != 1 || pacing.fast_attempts <= 1 {
        return None;
    }
    Some(format!(
        "Swap {} ({} payment, {}): the already-sent check is undetermined; nothing is sent while the swap waits and \
         asks again every {} s, at most {} attempts in all within {} s",
        swap_uuid, role, ticker, pacing.fast_interval_secs, pacing.fast_attempts, pacing.fast_window_secs
    ))
}

/// Asks whether the swap's own payment is on chain until the question is decided or `cap_until` (seconds since
/// the epoch) has passed. `ask` runs one query; `question` says which answers are asked again. `role` is
/// "maker" or "taker" and, like `ticker`, is only used in the log lines.
///
/// When the fast phase of the already-sent question starts to wait, one INFO line says so and gives the pace and
/// the bound ([`fast_wait_line`]).
pub(crate) async fn ask_already_sent_resumed<F, Fut>(
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    question: PaymentQuestion,
    pacing: ResumedPaymentPacing,
    cap_until: u64,
    mut ask: F,
) -> ResumedPaymentAnswer
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<TransactionEnum>, String>>,
{
    let failed_send = question == PaymentQuestion::FailedSend;
    if failed_send {
        warn!(
            "Swap {} ({} payment, {}): the payment send ended with an error after the transaction was signed; \
             nothing is sent again, and the chain is asked whether the payment exists until the refund deadline",
            swap_uuid, role, ticker
        );
    }
    let started_ms = now_ms();
    let mut last_error = String::new();
    // A failed send only: the answer before this one was "not sent".
    let mut not_sent_once = false;
    for attempt in 1..=pacing.fast_attempts {
        if attempt > 1 {
            Timer::sleep(pacing.fast_interval_secs).await;
            let elapsed_secs = now_ms().saturating_sub(started_ms) as f64 / 1000.;
            if elapsed_secs >= pacing.fast_window_secs {
                break;
            }
        }
        match ask().await {
            Ok(Some(tx)) => return ResumedPaymentAnswer::Found(Box::new(tx)),
            Ok(None) if failed_send && !not_sent_once => not_sent_once = true,
            Ok(None) => return ResumedPaymentAnswer::NotSent,
            Err(e) if question == PaymentQuestion::NotResumed && !is_undetermined(&e) => {
                return ResumedPaymentAnswer::Failed(e)
            },
            Err(e) => {
                debug!(
                    "Swap {} ({} payment, {}): the already-sent check is undetermined (attempt {}): {}",
                    swap_uuid, role, ticker, attempt, e
                );
                if let Some(line) = fast_wait_line(swap_uuid, role, ticker, question, &pacing, attempt) {
                    info!("{}", line);
                }
                last_error = e;
                not_sent_once = false;
            },
        }
    }

    if failed_send {
        warn!(
            "Swap {} ({} payment, {}): whether the payment of the failed send exists stayed undetermined; nothing \
             is sent, and the chain is asked every {} s until the refund deadline; kind of the last error: {}",
            swap_uuid,
            role,
            ticker,
            pacing.slow_interval_secs,
            shown_error(question, &last_error)
        );
    } else {
        warn!(
            "Swap {} ({} payment, {}): the already-sent check stayed undetermined; the payment is treated as \
             possibly sent, nothing is sent, and the check is repeated every {} s until the refund deadline: {}",
            swap_uuid,
            role,
            ticker,
            pacing.slow_interval_secs,
            shown_error(question, &last_error)
        );
    }
    loop {
        let now = now_ms() / 1000;
        if now >= cap_until {
            return ResumedPaymentAnswer::UndeterminedAtCap(last_error);
        }
        // A "not sent" of a failed send is asked once more after one fast interval.
        let interval_secs = if not_sent_once {
            pacing.fast_interval_secs
        } else {
            pacing.slow_interval_secs
        };
        Timer::sleep(interval_secs.min((cap_until - now) as f64)).await;
        match ask().await {
            Ok(Some(tx)) => return ResumedPaymentAnswer::Found(Box::new(tx)),
            Ok(None) if failed_send && !not_sent_once => not_sent_once = true,
            Ok(None) => return ResumedPaymentAnswer::NotSentAfterBound,
            Err(e) if question == PaymentQuestion::NotResumed && !is_undetermined(&e) => {
                return ResumedPaymentAnswer::Failed(e)
            },
            Err(e) => {
                debug!(
                    "Swap {} ({} payment, {}): the already-sent check is still undetermined: {}",
                    swap_uuid, role, ticker, e
                );
                last_error = e;
                not_sent_once = false;
            },
        }
    }
}

/// The text of the payment-failed event when the slow phase got the answer "not sent".
pub(crate) fn not_sent_after_bound_text(role: &str, ticker: &str) -> String {
    format!(
        "the already-sent check of the {} payment on {} was undetermined and now reports no payment; nothing was sent",
        role, ticker
    )
}

/// The text of the payment-failed event when the question stayed undetermined until the refund deadline.
/// `question` is [`PaymentQuestion::Resumed`] or [`PaymentQuestion::NotResumed`]; an error the coin marks as
/// undetermined is named by its kind only.
pub(crate) fn undetermined_at_cap_text(
    role: &str,
    ticker: &str,
    question: PaymentQuestion,
    last_error: &str,
) -> String {
    format!(
        "the already-sent check of the {} payment on {} stayed undetermined until the refund deadline; nothing was \
         sent; if a payment exists, recover_funds_of_swap recovers it; last error: {}",
        role,
        ticker,
        shown_error(question, last_error)
    )
}

/// The text of the payment-failed event when, after a payment send that ended with an error, the question
/// whether the payment reached the chain stayed undetermined until the refund deadline. `last_error` only decides
/// the kind that is named; no part of it is in the text.
pub(crate) fn failed_send_undetermined_at_cap_text(role: &str, ticker: &str, last_error: &str) -> String {
    format!(
        "the send of the {} payment on {} ended with an error, and whether the payment reached the chain stayed \
         undetermined until the refund deadline; nothing more was sent; if a payment exists, recover_funds_of_swap \
         recovers it; kind of the last error: {}",
        role,
        ticker,
        shown_error(PaymentQuestion::FailedSend, last_error)
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use coins::swap_evidence::undetermined;

    const NODE: &str = "node-a.example:8545";
    const PLAIN: &str = "connection refused by node-b.example:8545";

    /// The base hold of an Electrum server after a resource refusal, in seconds: `RESOURCE_HOLD_BASE` of the
    /// `coins` crate, which is not visible here.
    const ELECTRUM_BASE_HOLD_SECS: f64 = 300.;

    /// The fast phase of a running swap outlasts one base hold of an Electrum server: its last attempt starts more
    /// than 300 s after the first, and within the fast window, so the window does not cut it off.
    #[test]
    fn the_fast_phase_outlasts_one_base_hold_of_an_electrum_server() {
        let pacing = RESUMED_PAYMENT_PACING;
        let last_attempt_starts_secs = (pacing.fast_attempts - 1) as f64 * pacing.fast_interval_secs;
        assert!(
            last_attempt_starts_secs > ELECTRUM_BASE_HOLD_SECS,
            "the last attempt of the fast phase starts within one base hold of an Electrum server"
        );
        assert!(
            last_attempt_starts_secs < pacing.fast_window_secs,
            "the last attempt of the fast phase starts outside the fast window"
        );
    }

    /// An error the coin marks as undetermined is shown by its kind for every question: a reason the core knows by
    /// its phrase, any other reason as "undetermined", and never with the node the coin named.
    #[test]
    fn a_marked_error_is_shown_by_its_kind_only() {
        let known = undetermined("the nodes disagree", &[NODE]);
        let free = undetermined("the read of the payment state failed", &[NODE]);
        let questions = [
            PaymentQuestion::Resumed,
            PaymentQuestion::NotResumed,
            PaymentQuestion::FailedSend,
        ];
        for question in questions {
            assert_eq!(shown_error(question, &known), "the nodes disagree");
            assert_eq!(shown_error(question, &free), "undetermined");
        }
    }

    /// A plain error of the already-sent question of a resumed swap is shown as the coin gave it, as before; the
    /// read for a failed send names the kind of a plain error only.
    #[test]
    fn a_plain_error_is_shown_in_full_only_for_a_resumed_swap() {
        assert_eq!(shown_error(PaymentQuestion::Resumed, PLAIN), PLAIN);
        assert_eq!(shown_error(PaymentQuestion::FailedSend, PLAIN), "the read failed");
        assert_eq!(shown_error(PaymentQuestion::FailedSend, ""), "none");
    }

    /// The texts of the payment-failed event at the refund deadline name the manual recovery, and carry no part
    /// of a marked error but its kind.
    #[test]
    fn the_cap_texts_name_the_manual_recovery_and_no_node() {
        let marked = undetermined("the nodes disagree", &[NODE]);
        let already_sent = undetermined_at_cap_text("maker", "ETH", PaymentQuestion::NotResumed, &marked);
        let failed_send = failed_send_undetermined_at_cap_text("taker", "ETH", PLAIN);
        for text in [&already_sent, &failed_send] {
            assert!(
                text.contains("recover_funds_of_swap"),
                "a cap text does not name the manual recovery"
            );
            assert!(
                !text.contains("node-a.example") && !text.contains("node-b.example"),
                "a cap text names a node"
            );
        }
        assert!(
            already_sent.ends_with("last error: the nodes disagree"),
            "the cap text of the already-sent question does not end with the kind of the last error"
        );
        assert!(
            failed_send.contains("nothing more was sent")
                && failed_send.ends_with("kind of the last error: the read failed"),
            "the cap text of a failed send does not say that nothing more was sent, or does not end with the kind"
        );
    }

    /// A pacing whose numbers differ from one another and from those of a running swap.
    const LINE_PACING: ResumedPaymentPacing = ResumedPaymentPacing {
        fast_interval_secs: 7.,
        fast_attempts: 5,
        fast_window_secs: 41.,
        slow_interval_secs: 13.,
    };

    const ALREADY_SENT_QUESTIONS: [PaymentQuestion; 2] = [PaymentQuestion::Resumed, PaymentQuestion::NotResumed];

    /// The number of lines of the fast wait that one call writes when every attempt of its fast phase is asked
    /// again.
    fn fast_wait_lines_of_a_call(question: PaymentQuestion, pacing: &ResumedPaymentPacing) -> usize {
        let uuid = Uuid::new_v4();
        (1..=pacing.fast_attempts)
            .filter(|attempt| fast_wait_line(&uuid, "maker", "ETH", question, pacing, *attempt).is_some())
            .count()
    }

    /// The line of the fast wait names the swap, the step, the coin, the pace and the bound of the pacing it is
    /// given, and it is the same line for both forms of the already-sent question.
    #[test]
    fn the_fast_wait_line_names_the_swap_the_step_the_coin_the_pace_and_the_bound() {
        let uuid = Uuid::new_v4();
        let line = fast_wait_line(&uuid, "taker", "RIN", PaymentQuestion::Resumed, &LINE_PACING, 1)
            .expect("the first answer of a resumed swap that is asked again starts the wait");
        let swap_step_and_coin = format!("Swap {uuid} (taker payment, RIN): the already-sent check is undetermined");
        assert!(line.starts_with(&swap_step_and_coin), "{line}");
        assert!(
            line.contains("nothing is sent while the swap waits and asks again"),
            "{line}"
        );
        assert!(line.contains("every 7 s"), "{line}");
        assert!(line.ends_with("at most 5 attempts in all within 41 s"), "{line}");
        assert_eq!(
            fast_wait_line(&uuid, "taker", "RIN", PaymentQuestion::NotResumed, &LINE_PACING, 1),
            Some(line)
        );

        let running = fast_wait_line(
            &uuid,
            "maker",
            "ETH",
            PaymentQuestion::Resumed,
            &RESUMED_PAYMENT_PACING,
            1,
        )
        .expect("the pacing of a running swap has a fast wait");
        assert!(
            running.ends_with("asks again every 30 s, at most 12 attempts in all within 600 s"),
            "{running}"
        );
    }

    /// One call writes the line once for the already-sent question, at its first attempt, and never for the read
    /// of a failed send. A fast phase of one attempt has no wait, so no line is written for any question.
    #[test]
    fn the_fast_wait_line_is_written_once_and_only_for_the_already_sent_question() {
        let one_attempt = ResumedPaymentPacing {
            fast_attempts: 1,
            ..LINE_PACING
        };
        let uuid = Uuid::new_v4();
        for pacing in [LINE_PACING, RESUMED_PAYMENT_PACING] {
            for question in ALREADY_SENT_QUESTIONS {
                assert_eq!(fast_wait_lines_of_a_call(question, &pacing), 1, "{question:?}");
                assert!(
                    fast_wait_line(&uuid, "maker", "ETH", question, &pacing, 1).is_some(),
                    "{question:?}: the line is not written at the first attempt"
                );
            }
            assert_eq!(fast_wait_lines_of_a_call(PaymentQuestion::FailedSend, &pacing), 0);
        }
        for question in [
            PaymentQuestion::Resumed,
            PaymentQuestion::NotResumed,
            PaymentQuestion::FailedSend,
        ] {
            assert_eq!(fast_wait_lines_of_a_call(question, &one_attempt), 0, "{question:?}");
        }
    }

    /// The line of the fast wait holds no part of an error the coin gave, marked or plain: it is built from the
    /// swap, the step, the coin and the pacing only.
    #[test]
    fn the_fast_wait_line_holds_no_part_of_the_error_of_the_coin() {
        let uuid = Uuid::new_v4();
        let marked = undetermined("the nodes disagree", &[NODE]);
        let parts = [
            marked.as_str(),
            NODE,
            PLAIN,
            "node-a.example",
            "node-b.example",
            "the nodes disagree",
            "connection refused",
        ];
        for question in ALREADY_SENT_QUESTIONS {
            let line = fast_wait_line(&uuid, "maker", "ETH", question, &RESUMED_PAYMENT_PACING, 1)
                .expect("the pacing of a running swap has a fast wait");
            for part in parts {
                assert!(
                    !line.contains(part),
                    "the line of the fast wait holds a part of the error of the coin"
                );
            }
        }
    }
}
