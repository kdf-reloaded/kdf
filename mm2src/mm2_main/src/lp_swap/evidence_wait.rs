//! How a legacy swap step waits on a chain read that is undetermined (CRD ch.51 §51.6G R100 items 3 and 9).
//!
//! A read the coin could not determine (no two nodes agreed, or the trusted node did not answer) reaches the
//! engine as an error that [`coins::swap_evidence::is_undetermined`] recognizes. The step that rests on it waits
//! and reads again; it neither refunds nor claims on it. The text the operator sees, and the one that ends a
//! refund step at its cap, are written here so every site uses the same words.

use coins::swap_evidence::is_undetermined;
use common::executor::Timer;
use common::log::log_crate::Level;
use common::log::{debug, id_for_log, warn};
use common::now_ms;
use std::fmt::Display;
use std::future::Future;
use uuid::Uuid;

/// The clock the cap of an undetermined look or gate is counted on, in seconds since the epoch.
pub(crate) fn clock_secs() -> u64 { now_ms() / 1000 }

/// How long after the first moment a refund could act an undetermined look or gate keeps the step waiting
/// (the span of `wait_refund_until()` after the lock time).
const UNDETERMINED_REFUND_WAIT_SECS: u64 = 3700;

/// The deadline of an undetermined look or gate in a refund chain: the later of `wait_refund_until` and one hour
/// after the first moment the refund could act (`first_could_act`: the first `CanRefundNow` answer of the gate,
/// the first undetermined gate answer at or after the lock time, or the first undetermined look at or after the
/// lock time). `None` while that moment has not come: there is no cap yet.
pub(crate) fn undetermined_refund_deadline(wait_refund_until: u64, first_could_act: Option<u64>) -> Option<u64> {
    first_could_act.map(|first| wait_refund_until.max(first.saturating_add(UNDETERMINED_REFUND_WAIT_SECS)))
}

/// What the operator can do about an undetermined read (CRD ch.51 §51.6G R100 item 9).
pub(crate) const FIX_HINT: &str = "add a server on a second host to the coin's node list or set `swap_evidence_node`";

/// Which read of a refund step could not be determined.
#[derive(Clone, Copy)]
pub(crate) enum Read {
    /// The look at the taker payment for a spend or a refund.
    Look,
    /// The look at the maker payment for a spend or a refund, which the claim of the taker rests on.
    MakerPaymentLook,
    /// The refund gate's check of the chain time.
    Gate,
    /// The check of the taker's payment (the maker's payment check, the watcher's validation).
    TakerPaymentCheck,
    /// The check of the maker's payment (the taker's payment check).
    MakerPaymentCheck,
    /// The search for the spend of the taker funding (the maker of a version-two swap).
    TakerFundingSearch,
    /// The read of the taker payment's confirmations (the maker of a version-two swap).
    TakerPaymentConfirmation,
    /// The read of the maker payment's confirmations (the taker of a version-two swap).
    MakerPaymentConfirmation,
    /// The read of the secret from the spend of the taker payment that was found (the taker, the watcher).
    SpendSecret,
    /// The read of the secret from a watcher's claim of the maker payment (the taker).
    ClaimSecret,
    /// The read of the minimum relay fee for the check of the taker funding (the maker of a version-two swap).
    FundingSpendMinFee,
}

impl Read {
    /// What could not be determined, for the log line.
    fn waiting_on(self) -> &'static str {
        match self {
            Read::Look => "the state of the taker payment",
            Read::MakerPaymentLook => "the state of the maker payment",
            Read::Gate => "the chain time of the refund gate",
            Read::TakerPaymentCheck => "the check of the taker payment",
            Read::MakerPaymentCheck => "the check of the maker payment",
            Read::TakerFundingSearch => "the search for the spend of the taker funding",
            Read::TakerPaymentConfirmation => "the confirmation of the taker payment",
            Read::MakerPaymentConfirmation => "the confirmation of the maker payment",
            Read::SpendSecret => "the secret in the spend of the taker payment",
            Read::ClaimSecret => "the secret in the watcher's claim of the maker payment",
            Read::FundingSpendMinFee => "the minimum relay fee for the check of the taker funding",
        }
    }

    /// What could not be determined, for the event that ends the step.
    fn capped_on(self) -> &'static str {
        match self {
            Read::Look => "the look for a spend or refund of the taker payment",
            Read::MakerPaymentLook => "the look for a spend or refund of the maker payment",
            Read::Gate => "the refundability check",
            Read::TakerPaymentCheck => "the check of the taker payment",
            Read::MakerPaymentCheck => "the check of the maker payment",
            Read::TakerFundingSearch => "the search for the spend of the taker funding",
            Read::TakerPaymentConfirmation => "the read of the confirmation of the taker payment",
            Read::MakerPaymentConfirmation => "the read of the confirmation of the maker payment",
            Read::SpendSecret => "the read of the secret from the spend of the taker payment",
            Read::ClaimSecret => "the read of the secret from the watcher's claim of the maker payment",
            Read::FundingSpendMinFee => "the read of the minimum relay fee for the check of the taker funding",
        }
    }

    fn plain_kind(self) -> &'static str {
        match self {
            Read::Look | Read::MakerPaymentLook | Read::TakerFundingSearch => "the search failed or did not finish",
            Read::Gate | Read::TakerPaymentCheck | Read::MakerPaymentCheck => "the check failed",
            Read::TakerPaymentConfirmation
            | Read::MakerPaymentConfirmation
            | Read::SpendSecret
            | Read::ClaimSecret
            | Read::FundingSpendMinFee => "the read failed or did not finish",
        }
    }
}

/// The kind of the failure, named without the error text (CRD ch.51 R80, R81: a warning does not carry an
/// address, host or response text). An undetermined read names the two-node cause; any other failure is named by
/// what kind of read it was, with nothing claimed about its cause.
fn kind(read: Read, reason: &str) -> String {
    if is_undetermined(reason) {
        "(no two nodes agreed, or the trusted node did not answer)".to_owned()
    } else {
        format!("({})", read.plain_kind())
    }
}

/// The text of the log line that tells an operator a step waits on a read that was not determined.
pub(crate) fn wait_text(ticker: &str, read: Read, reason: &str) -> String {
    let fix = if is_undetermined(reason) {
        format!("; {FIX_HINT}")
    } else {
        String::new()
    };
    format!(
        "{} on {ticker} could not be determined {}, the step waits and reads again{fix}",
        read.waiting_on(),
        kind(read, reason)
    )
}

fn cap_text(read: Read, ticker: &str, reason: &str, not_refunded: &str) -> String {
    let head = format!(
        "{} on {ticker} did not give a determined answer before the refund deadline {}; the {not_refunded} payment \
         is not refunded",
        read.capped_on(),
        kind(read, reason)
    );
    if is_undetermined(reason) {
        format!("{head}; {FIX_HINT}, then run `recover_funds_of_swap`")
    } else {
        format!("{head}; run `recover_funds_of_swap` once the coin answers again")
    }
}

/// The text of the event that ends the taker's refund step whose look at the taker payment stayed undetermined
/// until its cap. `reason` is the last error of the look; it only decides the kind and is not part of the text.
pub(crate) fn refund_cap_text(ticker: &str, reason: &str) -> String { cap_text(Read::Look, ticker, reason, "taker") }

/// The text of the event that ends the taker's refund step whose refund gate stayed undetermined until its cap.
pub(crate) fn refund_gate_cap_text(ticker: &str, reason: &str) -> String {
    cap_text(Read::Gate, ticker, reason, "taker")
}

/// The same for the maker's refund step; `ticker` is the taker coin's, whose payment is looked at.
pub(crate) fn maker_refund_cap_text(ticker: &str, reason: &str) -> String {
    cap_text(Read::Look, ticker, reason, "maker")
}

/// The same for the maker's refund gate; `ticker` is the maker coin's.
pub(crate) fn maker_refund_gate_cap_text(ticker: &str, reason: &str) -> String {
    cap_text(Read::Gate, ticker, reason, "maker")
}

/// The same for the taker's refund of its funding, whose search for the spend of the funding stayed undetermined.
pub(crate) fn funding_refund_cap_text(ticker: &str, reason: &str) -> String {
    cap_text(Read::TakerFundingSearch, ticker, reason, "taker funding")
}

/// The same for the refund gate of the taker's funding.
pub(crate) fn funding_refund_gate_cap_text(ticker: &str, reason: &str) -> String {
    cap_text(Read::Gate, ticker, reason, "taker funding")
}

/// The text of the event that ends the refund step of `owner` (`maker` or `taker`) whose payment on `ticker` the chain
/// did not refund by the time the wait for the chain's refund ends (CRD ch.18, status note of 2026-12-29 after
/// D18.11.3, item 2): the chain is past the expiry height of the payment's HTLC by the blocks of the wait, and the
/// machine's own refund deadline has passed.
pub(crate) fn chain_refund_overdue_text(ticker: &str, owner: &str) -> String {
    format!(
        "The chain did not refund the {owner} payment on {ticker} within the blocks the wait for its refund allows; \
         the payment is not refunded; run `recover_funds_of_swap` to look at it again"
    )
}

/// The text of the event that ends the maker's refund step whose payment on `ticker` the other side has claimed: the
/// payment is not refunded, and there is nothing to wait for.
pub(crate) fn own_payment_claimed_text(ticker: &str) -> String {
    format!("The maker payment on {ticker} was claimed by the other side; it is not refunded")
}

/// How a text names a refund `tx` that was found: a refund the chain made by itself by the HTLC id and the closing
/// height, any other by `prefix` and the transaction hash (CRD ch.18, status note of 2026-12-29 after D18.11.3,
/// item 4).
pub(crate) fn refund_by_text(tx: &coins::TransactionEnum, prefix: &str) -> String {
    match tx.chain_refund() {
        Some(refund) => format!(
            "the chain (HTLC {}, closing height {})",
            refund.htlc_id, refund.closed_block
        ),
        None => format!("{prefix} {:02x}", tx.tx_hash()),
    }
}

/// The name of a claim that was not found and is stood in for by the secret of the HTLC record: it has no hash.
pub(crate) const CLAIM_FROM_RECORD_TEXT: &str = "the claim read from the HTLC record";

/// The text of a found spend in a line of the form "by {spend}": the transaction hash, or for the stand-in of a claim
/// that was not found a name without a hash (a hash of it exists on no chain).
pub(crate) fn spend_in_text(tx: &coins::TransactionEnum) -> String {
    if tx.is_claim_from_record() {
        return CLAIM_FROM_RECORD_TEXT.to_owned();
    }
    format!("{:02x}", tx.tx_hash())
}

/// The same for a text of the form "in {refund}": the transaction hash, or for a refund by the chain the block of its
/// closing height and the HTLC id.
pub(crate) fn refund_in_text(tx: &coins::TransactionEnum) -> String {
    match tx.chain_refund() {
        Some(refund) => format!("the block {} (HTLC {})", refund.closed_block, refund.htlc_id),
        None => format!("{:02x}", tx.tx_hash()),
    }
}

/// The text of the event that ends the taker's search for the secret of a claim it cannot read, once the maker payment
/// has reached its refund time. `ticker` is the taker coin's, `maker_ticker` the maker coin's.
pub(crate) fn claimed_secret_unread_text(ticker: &str, maker_ticker: &str) -> String {
    format!(
        "{ticker} taker payment was claimed by the other side, but its secret could not be read; the {maker_ticker} \
         maker payment has reached its refund time; manual recovery applies"
    )
}

/// The text of the event that ends the taker's wait for the secret of the maker's spend of the taker payment
/// (`ticker`) once the maker's refund `refund_hash` of its payment (`maker_ticker`) is final: the claim of the maker
/// payment cannot succeed any more. `reason` is the last error of the read; it only decides the kind and is not part
/// of the text.
pub(crate) fn secret_unread_maker_refunded_text(
    ticker: &str,
    maker_ticker: &str,
    refund_hash: &str,
    reason: &str,
) -> String {
    let read = Read::SpendSecret;
    let fix = if is_undetermined(reason) {
        format!("; {FIX_HINT}")
    } else {
        String::new()
    };
    format!(
        "{} on {ticker} did not give a determined answer {} before the maker's refund {refund_hash} of its \
         {maker_ticker} payment was final; the maker payment cannot be claimed{fix}",
        read.capped_on(),
        kind(read, reason)
    )
}

/// The text with which a watcher stops when its read of the secret from the spend of the taker payment (`ticker`)
/// stayed undetermined until its limit. `reason` is the last error of the read; it only decides the kind and is not
/// part of the text.
pub(crate) fn watcher_secret_limit_text(ticker: &str, reason: &str) -> String {
    let read = Read::SpendSecret;
    let fix = if is_undetermined(reason) {
        format!("; {FIX_HINT}")
    } else {
        String::new()
    };
    format!(
        "{} on {ticker} did not give a determined answer {} before the watcher's limit; the watcher does not claim \
         the maker payment{fix}",
        read.capped_on(),
        kind(read, reason)
    )
}

/// The error a manual recovery answers when a read its refund rests on gave no answer it may act on: the read,
/// the coin, the kind and, for a read undetermined under R100, the fix. `reason` only decides the kind; no part of
/// it is in the text. `payment` names what is not refunded.
pub(crate) fn recovery_unanswered_text(ticker: &str, read: Read, reason: &str, payment: &str) -> String {
    let fix = if is_undetermined(reason) {
        format!("; {FIX_HINT}, then run `recover_funds_of_swap` again")
    } else {
        "; run `recover_funds_of_swap` again once the coin answers".to_owned()
    };
    format!(
        "{} on {ticker} did not give an answer the refund may rest on {}; the {payment} is not refunded{fix}",
        read.capped_on(),
        kind(read, reason)
    )
}

/// The WARN line of a refund the node rejected as non-final: the swap, the ticker and the kind, never the node's
/// text (CRD ch.51 R80); `side` is "maker" or "taker".
pub(crate) fn non_final_retry_text(uuid: &Uuid, ticker: &str, side: &str, retry_secs: f64) -> String {
    format!(
        "Swap {uuid}: the {ticker} refund of the {side} payment was rejected as non-final, retrying in {retry_secs} s"
    )
}

/// The pause after the undetermined read number `round` (counted from 1) of a wait that backs off: `first_secs`,
/// doubled with each round, and at most `cap_secs`.
pub(crate) fn doubling_pause_secs(first_secs: f64, round: u32, cap_secs: f64) -> f64 {
    let doublings = round.saturating_sub(1).min(32) as i32;
    (first_secs * 2f64.powi(doublings)).min(cap_secs)
}

/// The longest pause of a wait that backs off for up to 30 days after a lock time (seconds): between two reads of the
/// secret of a found spend by the watcher while the read stays undetermined, and between two reads of a refund gate
/// that one host answers with "not yet" in the one more attempt of a refund step.
pub(crate) const SECRET_REREAD_CAP_SECS: f64 = 3600.0;

/// Logs one situation of a step: the first line at WARN, its repeats at DEBUG.
#[derive(Default)]
pub(crate) struct WaitLog {
    warned: bool,
}

impl WaitLog {
    pub(crate) fn new() -> Self { Self::default() }

    /// The next line of the situation, without the swap, and its level, for a step that writes its lines itself: WARN
    /// the first time, DEBUG after it. The line names the ticker, the read and the kind, never the `reason`.
    pub(crate) fn next_line(&mut self, ticker: &str, read: Read, reason: &str) -> (Level, String) {
        let level = match std::mem::replace(&mut self.warned, true) {
            false => Level::Warn,
            true => Level::Debug,
        };
        (level, wait_text(ticker, read, reason))
    }

    /// Returns whether the line went out at WARN (the first one) rather than at DEBUG. The warning names the
    /// ticker and the kind only; the full `reason` goes to DEBUG, every time.
    pub(crate) fn note(&mut self, swap_uuid: &Uuid, ticker: &str, read: Read, reason: &str) -> bool {
        let (level, text) = self.next_line(ticker, read, reason);
        let first = level == Level::Warn;
        if first {
            warn!("Swap {}: {}", id_for_log(swap_uuid), text);
        } else {
            debug!("Swap {}: {}", id_for_log(swap_uuid), text);
        }
        debug!(
            "Swap {}: {} on {}: {}",
            id_for_log(swap_uuid),
            read.waiting_on(),
            ticker,
            reason
        );
        first
    }
}

/// The words by which the fix that a coin wrote into the text of its undetermined read is recognized. Every coin
/// family that writes one names the `swap_evidence_node` field in it; a Sia coin whose trusted node did not
/// answer names the check of its walletd node instead.
const COIN_FIX_MARKS: [&str; 2] = ["swap_evidence_node", "check that walletd is reachable"];

/// `err` with the fix appended when it is an undetermined read that names no fix yet, unchanged otherwise: an
/// undetermined text in which the coin already says how to fix it carries that one fix. It is for the error a
/// recovery returns to the RPC caller, not for a log line.
pub(crate) fn with_fix_hint(err: String) -> String {
    if is_undetermined(&err) && !COIN_FIX_MARKS.iter().any(|mark| err.contains(mark)) {
        format!("{err}; to fix it, {FIX_HINT}")
    } else {
        err
    }
}

/// Runs `read` until it does not fail with an undetermined read, or until `deadline_secs` (seconds since the
/// epoch) has passed; the last answer is returned then, so the step fails as it does for any other error. Errors
/// that are not undetermined are returned at once. `interval_secs` is the wait between two reads.
pub(crate) async fn retry_while_undetermined<T, E, F, Fut>(
    swap_uuid: &Uuid,
    ticker: &str,
    what: Read,
    interval_secs: f64,
    deadline_secs: u64,
    mut read: F,
) -> Result<T, E>
where
    E: Display,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut log = WaitLog::new();
    loop {
        let err = match read().await {
            Err(err) => err,
            ok => return ok,
        };
        let text = err.to_string();
        let now = clock_secs();
        if !is_undetermined(&text) || now >= deadline_secs {
            return Err(err);
        }
        log.note(swap_uuid, ticker, what, &text);
        Timer::sleep(interval_secs.min((deadline_secs - now) as f64)).await;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use coins::swap_evidence::undetermined;
    use common::block_on;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn undetermined_reason() -> String { undetermined("the nodes differ", &["node.example:443", "node-b.example"]) }

    const PLAIN_REASON: &str = "error sending request for url (http://node.example:443/): connection refused";

    fn all_texts(reason: &str) -> Vec<String> {
        vec![
            wait_text("BTC", Read::Look, reason),
            wait_text("BTC", Read::Gate, reason),
            refund_cap_text("BTC", reason),
            refund_gate_cap_text("BTC", reason),
        ]
    }

    #[test]
    fn no_text_carries_an_address_a_host_or_the_reason() {
        for reason in [undetermined_reason(), PLAIN_REASON.to_owned()] {
            for text in all_texts(&reason) {
                assert!(!text.contains("node.example"), "{text}");
                assert!(!text.contains("node-b"), "{text}");
                assert!(!text.contains("http"), "{text}");
                assert!(!text.contains("connection refused"), "{text}");
                assert!(text.contains("BTC"), "{text}");
            }
        }
    }

    #[test]
    fn an_undetermined_reason_names_the_cause_and_the_fix() {
        for text in all_texts(&undetermined_reason()) {
            assert!(text.contains("no two nodes agreed"), "{text}");
            assert!(text.contains("second host"), "{text}");
            assert!(text.contains("`swap_evidence_node`"), "{text}");
        }
        for text in [
            refund_cap_text("BTC", &undetermined_reason()),
            refund_gate_cap_text("BTC", &undetermined_reason()),
        ] {
            assert!(text.ends_with("then run `recover_funds_of_swap`"), "{text}");
        }
    }

    #[test]
    fn a_plain_failure_is_named_by_its_kind_and_no_cause_is_claimed() {
        let texts = all_texts(PLAIN_REASON);
        for text in &texts {
            assert!(!text.contains("swap_evidence_node"), "{text}");
            assert!(!text.contains("no two nodes agreed"), "{text}");
        }
        assert!(
            texts[0].contains("(the search failed or did not finish)"),
            "{}",
            texts[0]
        );
        assert!(texts[1].contains("(the check failed)"), "{}", texts[1]);
        assert!(
            texts[2].contains("(the search failed or did not finish)"),
            "{}",
            texts[2]
        );
        assert!(texts[3].contains("(the check failed)"), "{}", texts[3]);
        for text in &texts[2..] {
            assert!(
                text.ends_with("; run `recover_funds_of_swap` once the coin answers again"),
                "{text}"
            );
            assert!(text.contains("the taker payment is not refunded;"), "{text}");
        }
    }

    #[test]
    fn the_maker_texts_name_the_maker_payment_and_carry_no_reason() {
        for reason in [undetermined_reason(), PLAIN_REASON.to_owned()] {
            for text in [
                maker_refund_cap_text("BTC", &reason),
                maker_refund_gate_cap_text("KMD", &reason),
                wait_text("BTC", Read::TakerPaymentCheck, &reason),
                wait_text("BTC", Read::MakerPaymentCheck, &reason),
                wait_text("BTC", Read::MakerPaymentLook, &reason),
            ] {
                assert!(!text.contains("node.example") && !text.contains("http"), "{text}");
                assert!(!text.contains("connection refused"), "{text}");
            }
            for text in [
                maker_refund_cap_text("BTC", &reason),
                maker_refund_gate_cap_text("KMD", &reason),
            ] {
                assert!(text.contains("the maker payment is not refunded"), "{text}");
                assert!(!text.contains("the taker payment is not refunded"), "{text}");
            }
        }
        assert!(maker_refund_cap_text("BTC", PLAIN_REASON).contains("(the search failed or did not finish)"));
        assert!(maker_refund_gate_cap_text("KMD", PLAIN_REASON).contains("(the check failed)"));
        assert!(maker_refund_cap_text("BTC", &undetermined_reason()).contains("`swap_evidence_node`"));
    }

    #[test]
    fn the_fix_is_added_to_an_undetermined_error_only() {
        let text = with_fix_hint(undetermined_reason());
        assert!(
            text.contains("second host") && text.contains("`swap_evidence_node`"),
            "{text}"
        );
        assert_eq!(with_fix_hint("plain".to_owned()), "plain");
    }

    /// An undetermined text without a fix of the coin gets the fix of the swap layer, once.
    #[test]
    fn an_undetermined_error_without_a_fix_of_the_coin_gets_the_fix_once() {
        let reason = undetermined_reason();
        let with_fix = format!(
            "{reason}; to fix it, add a server on a second host to the coin's node list or set `swap_evidence_node`"
        );
        assert_eq!(with_fix_hint(reason), with_fix);
        assert_eq!(with_fix_hint(with_fix.clone()), with_fix);
    }

    /// An undetermined text in which the coin already says how to fix it is left as it is: the error carries one
    /// fix. The texts are the endings the coin families write after the marker and the reason.
    #[test]
    fn an_undetermined_error_with_a_fix_of_the_coin_is_left_as_it_is() {
        let fixes_of_coins = [
            // An EVM coin.
            ". To fix it, add a node on another host to the coin's node list or set swap_evidence_node",
            // A TRON coin, its two endings.
            ": the node named by swap_evidence_node did not answer; check that node, or remove swap_evidence_node to \
             use two nodes on distinct hosts",
            ": two TRON nodes on distinct hosts must agree; add a node on another host to the coin's node list or \
             set swap_evidence_node to the node to trust",
            // A QRC20 coin.
            " [QRC: the spend state of the payment waits; to fix it, add an Electrum server on another host that \
             serves the contract reads to the server list, or set swap_evidence_node]",
            // A shielded coin.
            "; add a lightwalletd server on another host to light_wallet_d_servers, or set swap_evidence_node to one \
             of the listed servers",
            // A Sia coin, its two endings.
            "; SC has one walletd node (node.example); set swap_evidence_node to the walletd server_url to trust it",
            "; the node is node.example; it must answer for the swap to go on, check that walletd is reachable",
        ];
        for fix in fixes_of_coins {
            let wrapped = format!(
                "maker_swap:1] Error {}{fix} when trying to find taker payment spend",
                undetermined_reason()
            );
            assert_eq!(with_fix_hint(wrapped.clone()), wrapped);
        }
    }

    #[test]
    fn a_read_is_repeated_while_undetermined_and_returns_the_first_answer() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let deadline = clock_secs() + 100;
        let answer = block_on(retry_while_undetermined(
            &Uuid::nil(),
            "BTC",
            Read::TakerPaymentCheck,
            0.01,
            deadline,
            || async {
                if CALLS.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(undetermined_reason())
                } else {
                    Ok(7)
                }
            },
        ));
        assert_eq!(answer, Ok(7));
        assert_eq!(CALLS.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_read_that_stays_undetermined_fails_at_the_deadline() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let answer: Result<u8, String> = block_on(retry_while_undetermined(
            &Uuid::nil(),
            "BTC",
            Read::MakerPaymentCheck,
            0.01,
            clock_secs(),
            || async {
                CALLS.fetch_add(1, Ordering::SeqCst);
                Err(undetermined_reason())
            },
        ));
        assert!(is_undetermined(&answer.unwrap_err()));
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn another_error_is_returned_at_once() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let answer: Result<u8, String> = block_on(retry_while_undetermined(
            &Uuid::nil(),
            "BTC",
            Read::TakerPaymentCheck,
            0.01,
            clock_secs() + 100,
            || async {
                CALLS.fetch_add(1, Ordering::SeqCst);
                Err("bad payment".to_owned())
            },
        ));
        assert_eq!(answer.unwrap_err(), "bad payment");
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn only_the_first_line_of_a_situation_is_a_warning() {
        let mut log = WaitLog::new();
        let uuid = Uuid::nil();
        assert!(log.note(&uuid, "BTC", Read::Look, "x"));
        assert!(!log.note(&uuid, "BTC", Read::Look, "x"));
        assert!(!log.note(&uuid, "BTC", Read::Gate, "y"));

        let mut log = WaitLog::new();
        let levels = [(); 3].map(|()| log.next_line("BTC", Read::MakerPaymentLook, "x").0);
        assert_eq!(levels, [Level::Warn, Level::Debug, Level::Debug]);
    }

    #[test]
    fn non_final_warning_carries_no_node_text() {
        let text = non_final_retry_text(&Uuid::nil(), "BTC", "maker", 30.0);
        assert!(text.contains("BTC"), "the ticker is expected in the line");
        assert!(
            text.contains("rejected as non-final"),
            "the kind is expected in the line"
        );
        assert!(
            !text.contains("mandatory-script-verify"),
            "the node text must stay out of the line"
        );
    }
}

#[cfg(test)]
mod chain_refund_text_tests {
    use super::chain_refund_overdue_text;

    #[test]
    fn the_overdue_text_is_one_sentence_with_single_spaces() {
        assert_eq!(
            chain_refund_overdue_text("IRIS", "maker"),
            "The chain did not refund the maker payment on IRIS within the blocks the wait for its refund allows; the \
             payment is not refunded; run `recover_funds_of_swap` to look at it again"
        );
    }
}
