//! The phrase of a node's refusal of a transaction for its signatures, in what a legacy swap stores and logs (CRD ch.51
//! §51.6M, status note of 2026-12-29, items 2 and 3).
//!
//! The refusal is matched by [`signature_refusal`] in the text of the send's error. The stored text of the step's
//! failure event gets the phrase first, and each refused broadcast gives one line at the error level. Neither takes any
//! other part of the refusal: no text of a node or a server, no address and no transaction. The kind of the refusal,
//! the tries, the events, the stages and the messages stay as they are (item 4).
//!
//! The status note of 2026-12-30 adds the broadcasts of R138 and of the recorded claim in a recovery (step
//! [`CLAIM_BROADCAST_STEP`]) and the fee raise of a claim (step [`CLAIM_FEE_RAISE_STEP`]): one line at the error level,
//! in one run of the claim stage at the first such refusal of a step only ([`say_refused_signature_once`]), and in a
//! recovery at each call.

use coins::utxo::utxo_common::{signature_refusal, SignatureRefusal};
use common::log::{error, id_for_log};
use uuid::Uuid;

/// The step of the line of a broadcast again of the bytes of a claim: R138 and the recorded claim in a recovery (CRD
/// ch.51 §51.6M, status note of 2026-12-30, item 1).
pub(crate) const CLAIM_BROADCAST_STEP: &str = "claim broadcast";

/// The step of the line of a replacement of the claim at a raised fee (status note of 2026-12-30, item 2).
pub(crate) const CLAIM_FEE_RAISE_STEP: &str = "claim fee raise";

/// `text`, the stored text of the failure event of a send by `ticker`, with the phrase of a refusal of the signatures
/// first when the text holds one; `text` unchanged otherwise.
pub(crate) fn with_signature_phrase(text: String, ticker: &str) -> String {
    match signature_refusal(&text) {
        Some(refusal) => format!("{}; {}", refusal.phrase(ticker), text),
        None => text,
    }
}

/// The line at the error level for a broadcast by `ticker` in the step `step` of `role` in the swap `swap_uuid` that
/// was refused with `rejection`, when the refusal is one of the signatures; `None` for any other refusal. The line
/// names the swap, the role, the coin, the step and the phrase, and nothing else.
pub(crate) fn refused_signature_line(
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    step: &str,
    rejection: &str,
) -> Option<String> {
    let refusal = signature_refusal(rejection)?;
    Some(signature_line(swap_uuid, role, ticker, step, refusal))
}

/// The line of [`refused_signature_line`] for a refusal of the group `refusal`.
fn signature_line(swap_uuid: &Uuid, role: &str, ticker: &str, step: &str, refusal: SignatureRefusal) -> String {
    format!(
        "Swap {} ({} {}, {}): {}",
        id_for_log(swap_uuid),
        role,
        step,
        ticker,
        refusal.phrase(ticker)
    )
}

#[cfg(test)]
thread_local! {
    /// The lines [`say_refused_signature`] wrote on this thread, for the tests: a test runs its step on its own
    /// thread, so it sees its own lines only.
    static REFUSED_SIGNATURE_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The lines [`say_refused_signature`] wrote on this thread since the last call, in the order they were written.
#[cfg(test)]
pub(crate) fn take_refused_signature_lines() -> Vec<String> {
    REFUSED_SIGNATURE_LINES.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

/// Writes the line of [`refused_signature_line`] at the error level, when the refusal is one of the signatures (and
/// keeps it for the tests).
pub(crate) fn say_refused_signature(swap_uuid: &Uuid, role: &str, ticker: &str, step: &str, rejection: &str) {
    if let Some(refusal) = signature_refusal(rejection) {
        say_signature_refusal(swap_uuid, role, ticker, step, refusal);
    }
}

/// [`say_refused_signature`] once in a run of a step: nothing when `said` is set, and `said` is set once the line was
/// written (CRD ch.51 §51.6M, status note of 2026-12-30, item 3).
pub(crate) fn say_refused_signature_once(
    said: &mut bool,
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    step: &str,
    rejection: &str,
) {
    if *said {
        return;
    }
    if let Some(refusal) = signature_refusal(rejection) {
        *said = true;
        say_signature_refusal(swap_uuid, role, ticker, step, refusal);
    }
}

/// Writes the line at the error level for a refusal of the group `refusal` that a coin answered without the text of
/// the refusal, such as a replacement of the claim at a raised fee (and keeps it for the tests).
pub(crate) fn say_signature_refusal(swap_uuid: &Uuid, role: &str, ticker: &str, step: &str, refusal: SignatureRefusal) {
    let line = signature_line(swap_uuid, role, ticker, step, refusal);
    #[cfg(test)]
    REFUSED_SIGNATURE_LINES.with(|lines| lines.borrow_mut().push(line.clone()));
    error!("{}", line);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    const REASON: &str = "mandatory-script-verify-flag-failed (Signature must use SIGHASH_FORKID)";
    const PHRASE: &str = "the node refused a signature of the transaction; if RIN needs another signature type, check \
                          fork_id and signature_version of RIN in the coins file";

    fn swap_uuid() -> Uuid { Uuid::parse_str("8e4c8d77-0d3c-4c8b-a1a6-0b2f0e7e4c51").unwrap() }

    /// CRD ch.51 T91, item 3: the phrase goes first in the stored text, and any other text stays as it is.
    #[test]
    fn t91_the_phrase_goes_first_in_the_stored_text() {
        let text = format!("taker_swap.rs:1] !send: {REASON}");
        assert_eq!(with_signature_phrase(text.clone(), "RIN"), format!("{PHRASE}; {text}"));
        let other = "taker_swap.rs:1] !send: bad-txns-inputs-missingorspent".to_owned();
        assert_eq!(with_signature_phrase(other.clone(), "RIN"), other);
    }

    /// CRD ch.51 T91, item 3: the line names the swap, the role, the coin, the step and the phrase; any other refusal
    /// gives no line.
    #[test]
    fn t91_the_line_of_a_refused_broadcast_names_the_swap_role_coin_step_and_phrase() {
        let uuid = swap_uuid();
        assert_eq!(
            refused_signature_line(&uuid, "taker", "RIN", "claim", REASON),
            Some(format!("Swap {} (taker claim, RIN): {PHRASE}", id_for_log(&uuid)))
        );
        assert_eq!(
            refused_signature_line(&uuid, "taker", "RIN", "claim", "min relay fee not met, 200 < 1000"),
            None
        );
    }

    /// CRD ch.51 T91, no leak: neither the stored phrase nor the line holds a host name, a URL or a transaction of
    /// the server's text.
    #[test]
    fn t91_the_phrase_and_the_line_hold_no_part_of_the_server_text() {
        const HOST: &str = "leaky-host.example";
        const URL: &str = "https://leaky-host.example:50002/";
        const TX_HEX: &str = "0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe32";
        let rejection = format!("{HOST} ({URL}) refused: {REASON}\n[{TX_HEX}]");
        let line = refused_signature_line(&swap_uuid(), "maker", "RIN", "refund", &rejection).unwrap_or_default();
        let stored = with_signature_phrase(rejection.clone(), "RIN");
        let phrase = stored.strip_suffix(&rejection).unwrap_or_default();
        assert!(!line.is_empty() && !phrase.is_empty(), "the refusal is not named");
        for text in [line, phrase.to_owned()] {
            for part in [HOST, URL, TX_HEX, "SIGHASH_FORKID", "mandatory-script"] {
                assert!(!text.contains(part), "the phrase holds a part of the server text");
            }
        }
    }
}
