//! The transaction of a failed send in the six send-failure events of a legacy swap (CRD ch.51, the status notes of
//! 2026-12-14 after R50A, after R105 and in §51.6I, test row T68; CRD ch.44, the status note of 2026-12-14 after
//! R44.8A.2):
//! * an event with the member and without it, as it is serialized, read, saved and loaded;
//! * a record that was written before the member existed;
//! * the function of each role that names the events whose member is redacted, over every variant of the event;
//! * the `Debug` text of the swap error.
//!
//! The copies that leave the node are checked where each way out is tested: the RPC answers in
//! `swap_status_answer_tests.rs`, the terminal report in `terminal_report_tests.rs`, the swap-status stream and
//! `import_swaps` in `redacted_copy_tests.rs`, `my_swap_recovery_status` in `recovery_status_tests.rs`. The six send
//! sites are checked beside the steps, in `maker_swap.rs` and `taker_swap.rs`.
//!
//! No assertion message carries a value, a record or an event: the messages are fixed texts.

use super::terminal_report_tests::{assert_old_record_is_redacted_on_load, failed_send_error, failed_tx,
                                   failed_tx_members, record, send_failure_events, Outcome, Role, TestNode, ROLES,
                                   SEND_FAILURE_OUTCOMES};
use super::*;
use crate::mm2::lp_swap::maker_swap::MakerSwapEvent;
use crate::mm2::lp_swap::taker_swap::{TakerPaymentSpentData, TakerSwapEvent};
use common::block_on;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

/// A send-failure event of one role: its type name and the function that makes it of an error.
type NamedEvent<E> = (&'static str, fn(SwapError) -> E);

/// The three send-failure events of a maker, each with its type name.
const MAKER_EVENTS: [NamedEvent<MakerSwapEvent>; 3] = [
    (
        "MakerPaymentTransactionFailed",
        MakerSwapEvent::MakerPaymentTransactionFailed,
    ),
    ("TakerPaymentSpendFailed", MakerSwapEvent::TakerPaymentSpendFailed),
    ("MakerPaymentRefundFailed", MakerSwapEvent::MakerPaymentRefundFailed),
];

/// The three send-failure events of a taker, each with its type name.
const TAKER_EVENTS: [NamedEvent<TakerSwapEvent>; 3] = [
    (
        "TakerPaymentTransactionFailed",
        TakerSwapEvent::TakerPaymentTransactionFailed,
    ),
    ("MakerPaymentSpendFailed", TakerSwapEvent::MakerPaymentSpendFailed),
    ("TakerPaymentRefundFailed", TakerSwapEvent::TakerPaymentRefundFailed),
];

/// The member of [`failed_send_error`]`(1)` as JSON.
fn member_json() -> Value { json!({ "tx_hex": "f1".repeat(40), "tx_hash": "e1".repeat(32) }) }

/// An event of the type `name` with the member is serialized with the text and the member with both fields, an event
/// without the member has no such key, and each one is read back equal.
fn check_event_json<E>(name: &str, make: fn(SwapError) -> E)
where
    E: Serialize + DeserializeOwned + PartialEq,
{
    let event = make(failed_send_error(1));
    let event_json = json::to_value(&event).unwrap();
    assert!(
        event_json == json!({ "type": name, "data": { "error": "test error", "failed_tx": member_json() } }),
        "an event with the member has its type, its text and the member with both fields"
    );
    let Ok(read) = json::from_value::<E>(event_json) else {
        panic!("an event with the member is read");
    };
    assert!(read == event, "an event with the member is read back equal");

    let event = make(SwapError::from("test error"));
    let event_json = json::to_value(&event).unwrap();
    assert!(
        event_json == json!({ "type": name, "data": { "error": "test error" } }),
        "an event without the member has its type and its text only"
    );
    let Ok(read) = json::from_value::<E>(event_json) else {
        panic!("an event without the member is read");
    };
    assert!(read == event, "an event without the member is read back equal");
}

/// T68 item 1: each of the six events with the member has `failed_tx` with `tx_hex` and `tx_hash` in its JSON, and the
/// same event without the member has no such key.
#[test]
fn each_send_failure_event_is_serialized_with_the_member_and_without_it() {
    for (name, make) in MAKER_EVENTS {
        check_event_json(name, make);
    }
    for (name, make) in TAKER_EVENTS {
        check_event_json(name, make);
    }
}

/// The conversions from a text leave the member unset.
#[test]
fn an_error_made_from_a_text_has_no_member() {
    assert!(
        SwapError::from("a text").failed_tx.is_none() && SwapError::from("a text".to_owned()).failed_tx.is_none(),
        "an error made from a text holds a member"
    );
}

/// T68 item 1: a record with the member in its send-failure events is saved, loaded and equal, and its file holds
/// the member with the id and the bytes. The records of the two roles hold the six events between them.
#[test]
fn a_record_with_the_member_is_saved_and_loaded_equal() {
    let mut seen = Vec::new();
    for role in ROLES {
        for outcome in SEND_FAILURE_OUTCOMES {
            let node = TestNode::new();
            let uuid = Uuid::new_v4();
            let stored = record(uuid, role, "RIN", "KMD", outcome, false);
            node.store_own_record(&stored);

            let Ok(Some(loaded)) = block_on(SavedSwap::load_my_swap_from_db(&node.ctx, uuid)) else {
                panic!("the node holds the record");
            };
            let equal = match (&loaded, &stored) {
                (SavedSwap::Maker(loaded), SavedSwap::Maker(stored)) => loaded == stored,
                (SavedSwap::Taker(loaded), SavedSwap::Taker(stored)) => loaded == stored,
                _ => false,
            };
            assert!(equal, "the loaded record is the saved one");

            let file = std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap();
            let file: Value = json::from_slice(&file).unwrap_or_else(|_| panic!("the file of the record is JSON"));
            let members = failed_tx_members(&file);
            assert!(!members.is_empty(), "the file of the record holds the member");
            for (name, tx_hash, tx_hex) in members {
                assert!(
                    tx_hex.len() == 80 && tx_hash.len() == 64,
                    "the file of the record holds the bytes and the id in full"
                );
                assert!(
                    send_failure_events(role).contains(&name.as_str()),
                    "an event of another type holds the member"
                );
                seen.push(name);
            }
        }
    }
    seen.sort();
    let mut six: Vec<&str> = MAKER_EVENTS
        .iter()
        .map(|(name, _)| *name)
        .chain(TAKER_EVENTS.iter().map(|(name, _)| *name))
        .collect();
    six.sort();
    assert!(
        seen == six,
        "the records hold each of the six events with the member once"
    );
}

/// A maker record as a build before the member wrote it: its three send-failure events have `error` only.
fn old_maker_record() -> String {
    [
        r#"{"type":"Maker","uuid":"f87fa9ce-0820-4675-b85d-db18c7bc9fb4","#,
        r#""my_order_uuid":"f87fa9ce-0820-4675-b85d-db18c7bc9fb4","events":["#,
        r#"{"timestamp":1638984440546,"event":{"type":"Started","data":{"taker_coin":"MARTY","maker_coin":"DOC","#,
        r#""taker":"b1e544ce2d860219bc91314b5483421a553a7b33044659eff0be9214ed58addd","#,
        r#""secret":"1111111111111111111111111111111111111111111111111111111111111111","#,
        r#""secret_hash":"4da9e7080175e8e10842e0e161b33cd298cab30b","#,
        r#""my_persistent_pub":"0315d9c51c657ab1be4ae9d3ab6e76a619d3bccfe830d5363fa168424c0d044732","#,
        r#""lock_duration":7800,"maker_amount":"0.5","taker_amount":"1","maker_payment_confirmations":1,"#,
        r#""maker_payment_requires_nota":false,"taker_payment_confirmations":1,"#,
        r#""taker_payment_requires_nota":false,"maker_payment_lock":1639000040,"#,
        r#""uuid":"f87fa9ce-0820-4675-b85d-db18c7bc9fb4","started_at":1638984440,"#,
        r#""maker_coin_start_block":1207822,"taker_coin_start_block":1222573,"#,
        r#""maker_payment_trade_fee":null,"taker_payment_spend_trade_fee":null}}},"#,
        r#"{"timestamp":1638984456603,"event":{"type":"Negotiated","data":{"taker_payment_locktime":1638992240,"#,
        r#""taker_pubkey":"03b1e544ce2d860219bc91314b5483421a553a7b33044659eff0be9214ed58addd","#,
        r#""maker_coin_swap_contract_addr":null,"taker_coin_swap_contract_addr":null}}},"#,
        r#"{"timestamp":1638984457822,"event":{"type":"MakerPaymentTransactionFailed","#,
        r#""data":{"error":"maker_swap:1319] the first old text"}}},"#,
        r#"{"timestamp":1638984457823,"event":{"type":"TakerPaymentSpendFailed","#,
        r#""data":{"error":"maker_swap:1589] the second old text"}}},"#,
        r#"{"timestamp":1638984457824,"event":{"type":"MakerPaymentRefundFailed","#,
        r#""data":{"error":"maker_swap:2077] the third old text"}}},"#,
        r#"{"timestamp":1638984457825,"event":{"type":"Finished"}}],"#,
        r#""maker_amount":"0.5","maker_coin":"DOC","taker_amount":"1","taker_coin":"MARTY","gui":null,"#,
        r#""mm_version":"","success_events":["Started","Finished"],"#,
        r#""error_events":["MakerPaymentTransactionFailed","TakerPaymentSpendFailed","MakerPaymentRefundFailed"]}"#,
    ]
    .concat()
}

/// A taker record as a build before the member wrote it: its three send-failure events have `error` only.
fn old_taker_record() -> String {
    [
        r#"{"type":"Taker","uuid":"f87fa9ce-0820-4675-b85d-db18c7bc9fb4","#,
        r#""my_order_uuid":"f87fa9ce-0820-4675-b85d-db18c7bc9fb4","events":["#,
        r#"{"timestamp":1638984440198,"event":{"type":"Started","data":{"taker_coin":"MARTY","maker_coin":"DOC","#,
        r#""maker":"15d9c51c657ab1be4ae9d3ab6e76a619d3bccfe830d5363fa168424c0d044732","#,
        r#""my_persistent_pub":"03b1e544ce2d860219bc91314b5483421a553a7b33044659eff0be9214ed58addd","#,
        r#""lock_duration":7800,"maker_amount":"0.5","taker_amount":"1","maker_payment_confirmations":1,"#,
        r#""maker_payment_requires_nota":false,"taker_payment_confirmations":1,"#,
        r#""taker_payment_requires_nota":false,"taker_payment_lock":1638992240,"#,
        r#""uuid":"f87fa9ce-0820-4675-b85d-db18c7bc9fb4","started_at":1638984440,"maker_payment_wait":1638987560,"#,
        r#""maker_coin_start_block":1207822,"taker_coin_start_block":1222573,"fee_to_send_taker_fee":null,"#,
        r#""taker_payment_trade_fee":null,"maker_payment_spend_trade_fee":null}}},"#,
        r#"{"timestamp":1638984456204,"event":{"type":"Negotiated","data":{"maker_payment_locktime":1639000040,"#,
        r#""maker_pubkey":"0315d9c51c657ab1be4ae9d3ab6e76a619d3bccfe830d5363fa168424c0d044732","#,
        r#""secret_hash":"4da9e7080175e8e10842e0e161b33cd298cab30b","#,
        r#""maker_coin_swap_contract_addr":null,"taker_coin_swap_contract_addr":null}}},"#,
        r#"{"timestamp":1638984457215,"event":{"type":"TakerPaymentTransactionFailed","#,
        r#""data":{"error":"taker_swap:2023] the first old text"}}},"#,
        r#"{"timestamp":1638984457216,"event":{"type":"MakerPaymentSpendFailed","#,
        r#""data":{"error":"the second old text"}}},"#,
        r#"{"timestamp":1638984457217,"event":{"type":"TakerPaymentRefundFailed","#,
        r#""data":{"error":"taker_swap:2828] the third old text"}}},"#,
        r#"{"timestamp":1638984457218,"event":{"type":"Finished"}}],"#,
        r#""maker_amount":"0.5","maker_coin":"DOC","taker_amount":"1","taker_coin":"MARTY","gui":null,"#,
        r#""mm_version":"","success_events":["Started","Finished"],"#,
        r#""error_events":["TakerPaymentTransactionFailed","MakerPaymentSpendFailed","TakerPaymentRefundFailed"]}"#,
    ]
    .concat()
}

/// The swap errors of the send-failure events of the record, in the order of the events.
fn send_failure_errors(swap: &SavedSwap) -> Vec<&SwapError> {
    match swap {
        SavedSwap::Maker(maker) => maker
            .events
            .iter()
            .filter_map(|saved| match &saved.event {
                MakerSwapEvent::MakerPaymentTransactionFailed(error)
                | MakerSwapEvent::TakerPaymentSpendFailed(error)
                | MakerSwapEvent::MakerPaymentRefundFailed(error) => Some(error),
                _ => None,
            })
            .collect(),
        SavedSwap::Taker(taker) => taker
            .events
            .iter()
            .filter_map(|saved| match &saved.event {
                TakerSwapEvent::TakerPaymentTransactionFailed(error)
                | TakerSwapEvent::MakerPaymentSpendFailed(error)
                | TakerSwapEvent::TakerPaymentRefundFailed(error) => Some(error),
                _ => None,
            })
            .collect(),
    }
}

/// T68 item 2: a record saved before this change, whose failure events have `error` only, loads; its events have no
/// member and their texts are the stored ones; written again, the events have no `failed_tx` key. The redacted copy
/// of such a record is the record with the redaction set of its start event blanked, as before.
#[test]
fn a_record_written_before_the_member_reads_as_before() {
    for (role, text) in [(Role::Maker, old_maker_record()), (Role::Taker, old_taker_record())] {
        let Ok(read) = json::from_str::<SavedSwap>(&text) else {
            panic!("the old record is read");
        };
        let errors = send_failure_errors(&read);
        assert!(errors.len() == 3, "the old record has its three send-failure events");
        assert!(
            errors.iter().all(|error| error.failed_tx.is_none()),
            "an event of the old record got a member"
        );
        assert!(
            errors[0].error.ends_with("the first old text")
                && errors[1].error.ends_with("the second old text")
                && errors[2].error.ends_with("the third old text"),
            "the texts of the old record are the stored ones"
        );

        let written = json::to_value(&read).unwrap();
        let Ok(stored) = json::from_str::<Value>(&text) else {
            panic!("the old record is JSON");
        };
        assert!(
            failed_tx_members(&written).is_empty() && !written.to_string().contains("failed_tx"),
            "an old record is written with the member"
        );
        // The start event and the negotiation event are written with members that the old text does not hold; the
        // three send-failure events and the last event are written as they were stored.
        let (Some(written_events), Some(stored_events)) = (written["events"].as_array(), stored["events"].as_array())
        else {
            panic!("the record has events");
        };
        assert!(
            written_events.len() == 6 && written_events[2..] == stored_events[2..],
            "the send-failure events of an old record are written as they were stored"
        );

        assert_old_record_is_redacted_on_load(&text, role);
    }
}

/// Every event of a maker that carries a swap error, each with its type name: the three send-failure events and
/// the eight other failure events.
const MAKER_ERROR_EVENTS: [NamedEvent<MakerSwapEvent>; 11] = [
    ("StartFailed", MakerSwapEvent::StartFailed),
    ("NegotiateFailed", MakerSwapEvent::NegotiateFailed),
    ("TakerFeeValidateFailed", MakerSwapEvent::TakerFeeValidateFailed),
    (
        "MakerPaymentTransactionFailed",
        MakerSwapEvent::MakerPaymentTransactionFailed,
    ),
    ("MakerPaymentDataSendFailed", MakerSwapEvent::MakerPaymentDataSendFailed),
    (
        "MakerPaymentWaitConfirmFailed",
        MakerSwapEvent::MakerPaymentWaitConfirmFailed,
    ),
    ("TakerPaymentValidateFailed", MakerSwapEvent::TakerPaymentValidateFailed),
    (
        "TakerPaymentWaitConfirmFailed",
        MakerSwapEvent::TakerPaymentWaitConfirmFailed,
    ),
    ("TakerPaymentSpendFailed", MakerSwapEvent::TakerPaymentSpendFailed),
    (
        "TakerPaymentSpendConfirmFailed",
        MakerSwapEvent::TakerPaymentSpendConfirmFailed,
    ),
    ("MakerPaymentRefundFailed", MakerSwapEvent::MakerPaymentRefundFailed),
];

/// Every event of a taker that carries a swap error, each with its type name: the three send-failure events and
/// the nine other failure events.
const TAKER_ERROR_EVENTS: [NamedEvent<TakerSwapEvent>; 12] = [
    ("StartFailed", TakerSwapEvent::StartFailed),
    ("NegotiateFailed", TakerSwapEvent::NegotiateFailed),
    ("TakerFeeSendFailed", TakerSwapEvent::TakerFeeSendFailed),
    ("MakerPaymentValidateFailed", TakerSwapEvent::MakerPaymentValidateFailed),
    (
        "MakerPaymentWaitConfirmFailed",
        TakerSwapEvent::MakerPaymentWaitConfirmFailed,
    ),
    (
        "TakerPaymentTransactionFailed",
        TakerSwapEvent::TakerPaymentTransactionFailed,
    ),
    ("TakerPaymentDataSendFailed", TakerSwapEvent::TakerPaymentDataSendFailed),
    (
        "TakerPaymentWaitConfirmFailed",
        TakerSwapEvent::TakerPaymentWaitConfirmFailed,
    ),
    (
        "TakerPaymentWaitForSpendFailed",
        TakerSwapEvent::TakerPaymentWaitForSpendFailed,
    ),
    (
        "MakerPaymentSpendConfirmFailed",
        TakerSwapEvent::MakerPaymentSpendConfirmFailed,
    ),
    ("MakerPaymentSpendFailed", TakerSwapEvent::MakerPaymentSpendFailed),
    ("TakerPaymentRefundFailed", TakerSwapEvent::TakerPaymentRefundFailed),
];

/// The number of the variants of `MakerSwapEvent`.
const MAKER_VARIANTS: usize = 27;
/// The number of the variants of `TakerSwapEvent`.
const TAKER_VARIANTS: usize = 31;

/// Every event of a maker that carries no swap error. The start event and the negotiation event are those of a
/// record of the builder; an event with a transaction holds one with bytes.
fn maker_events_without_an_error() -> Vec<MakerSwapEvent> {
    let SavedSwap::Maker(swap) = record(Uuid::new_v4(), Role::Maker, "RIN", "KMD", Outcome::Success, true) else {
        panic!("the record is that of a maker");
    };
    let mut events: Vec<MakerSwapEvent> = swap.events.into_iter().take(2).map(|saved| saved.event).collect();
    events.extend([
        MakerSwapEvent::MakerPaymentInstructionsReceived(None),
        MakerSwapEvent::TakerFeeValidated(failed_tx(2)),
        MakerSwapEvent::MakerPaymentSent(failed_tx(2)),
        MakerSwapEvent::TakerPaymentReceived(failed_tx(2)),
        MakerSwapEvent::TakerPaymentWaitConfirmStarted,
        MakerSwapEvent::TakerPaymentValidatedAndConfirmed,
        MakerSwapEvent::TakerPaymentSpent(failed_tx(2)),
        MakerSwapEvent::TakerPaymentSpendConfirmStarted,
        MakerSwapEvent::TakerPaymentSpendConfirmed,
        MakerSwapEvent::MakerPaymentWaitRefundStarted {
            wait_until: 1_700_003_700,
        },
        MakerSwapEvent::MakerPaymentRefundStarted,
        MakerSwapEvent::MakerPaymentRefunded(Some(failed_tx(3))),
        MakerSwapEvent::MakerPaymentRefundFinished,
        MakerSwapEvent::Finished,
    ]);
    events
}

/// Every event of a taker that carries no swap error. The start event and the negotiation event are those of a
/// record of the builder; an event with a transaction holds one with bytes.
fn taker_events_without_an_error() -> Vec<TakerSwapEvent> {
    let SavedSwap::Taker(swap) = record(Uuid::new_v4(), Role::Taker, "RIN", "KMD", Outcome::Success, true) else {
        panic!("the record is that of a taker");
    };
    let mut events: Vec<TakerSwapEvent> = swap.events.into_iter().take(2).map(|saved| saved.event).collect();
    events.extend([
        TakerSwapEvent::TakerFeeSent(failed_tx(2)),
        TakerSwapEvent::TakerPaymentInstructionsReceived(None),
        TakerSwapEvent::MakerPaymentReceived(failed_tx(2)),
        TakerSwapEvent::MakerPaymentWaitConfirmStarted,
        TakerSwapEvent::MakerPaymentValidatedAndConfirmed,
        TakerSwapEvent::TakerPaymentSent(failed_tx(2)),
        TakerSwapEvent::WatcherMessageSent(None),
        TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
            transaction: failed_tx(2),
            secret: "cd".repeat(32).parse().unwrap(),
        }),
        TakerSwapEvent::MakerPaymentSpent(failed_tx(2)),
        TakerSwapEvent::MakerPaymentSpendConfirmed,
        TakerSwapEvent::MakerPaymentSpentByWatcher(failed_tx(2)),
        TakerSwapEvent::TakerPaymentWaitRefundStarted {
            wait_until: 1_700_003_700,
        },
        TakerSwapEvent::TakerPaymentRefundStarted,
        TakerSwapEvent::TakerPaymentRefunded(Some(failed_tx(3))),
        TakerSwapEvent::TakerPaymentRefundFinished,
        TakerSwapEvent::TakerPaymentRefundedByWatcher(failed_tx(3)),
        TakerSwapEvent::Finished,
    ]);
    events
}

/// The function `hide` of one role over every variant of the role's event, `variants` in number. `with_error` are
/// the events that carry a swap error and `without_error` are all the others; `has_error_text` is whether
/// `error_text_mut` of the role gives a text for the event.
///
/// An event with a swap error and the member keeps its type, its text and the id, and has empty bytes; the same event
/// without the member is equal before and after. An event without a swap error is equal before and after.
fn check_the_function_over_every_variant<E>(
    with_error: &[NamedEvent<E>],
    without_error: Vec<E>,
    variants: usize,
    hide: fn(&mut E),
    has_error_text: fn(&mut E) -> bool,
) where
    E: Serialize + Clone + PartialEq,
{
    let mut names = Vec::new();
    for (name, make) in with_error {
        let mut event = make(failed_send_error(1));
        assert!(
            has_error_text(&mut event),
            "an event of the list of the events with a swap error carries none"
        );
        hide(&mut event);
        let event_json = json::to_value(&event).unwrap();
        assert!(
            event_json["type"] == *name && event_json["data"]["error"] == "test error",
            "the redaction changed the type or the text of the event"
        );
        assert!(
            event_json["data"]["failed_tx"]["tx_hash"] == "e1".repeat(32),
            "the redaction changed the id"
        );
        assert!(
            event_json["data"]["failed_tx"]["tx_hex"] == "",
            "the redaction left the bytes"
        );
        let expected = json!({
            "type": name,
            "data": { "error": "test error", "failed_tx": { "tx_hex": "", "tx_hash": "e1".repeat(32) } },
        });
        assert!(
            event_json == expected,
            "the redacted event holds more than its type, its text, the id and the empty bytes"
        );

        let mut event = make(SwapError::from("test error"));
        hide(&mut event);
        assert!(
            event == make(SwapError::from("test error")),
            "an event without the member is changed"
        );
        names.push((*name).to_owned());
    }
    for mut event in without_error {
        assert!(
            !has_error_text(&mut event),
            "an event of the list of the events without a swap error carries one"
        );
        let mut copy = event.clone();
        hide(&mut copy);
        assert!(copy == event, "an event without a swap error is changed");
        let event_json = json::to_value(&event).unwrap();
        let Some(name) = event_json["type"].as_str() else {
            panic!("the event has its type name");
        };
        names.push(name.to_owned());
    }
    let listed = names.len();
    names.sort();
    names.dedup();
    assert!(
        listed == variants && names.len() == variants,
        "the two lists do not hold every variant of the event once"
    );
}

/// T68 item 4, the function of each role, over every variant of the role's event (CRD ch.51 §51.6I, status note of
/// 2026-12-14, item 1): the member of every event that carries a swap error keeps the id and holds no bytes, in the
/// three send-failure events and in every other failure event, and the text of the event is equal. An event with a
/// swap error and without the member, and every event without a swap error (a success event with a transaction
/// among them), is equal before and after.
#[test]
fn the_function_of_each_role_empties_the_bytes_in_every_event_with_a_swap_error() {
    check_the_function_over_every_variant(
        &MAKER_ERROR_EVENTS,
        maker_events_without_an_error(),
        MAKER_VARIANTS,
        MakerSwapEvent::hide_failed_tx_bytes,
        |event| event.error_text_mut().is_some(),
    );
    check_the_function_over_every_variant(
        &TAKER_ERROR_EVENTS,
        taker_events_without_an_error(),
        TAKER_VARIANTS,
        TakerSwapEvent::hide_failed_tx_bytes,
        |event| event.error_text_mut().is_some(),
    );
}

/// The `Debug` text of a swap error without the member is the text it had before the member existed: the text of an
/// event that `recreate_swap_data` writes is built from it. With the member the text names the id and the number of
/// the bytes, never the bytes.
#[test]
fn the_debug_text_of_a_swap_error_holds_no_bytes() {
    let without = format!("{:?}", SwapError::from("An error"));
    assert!(
        without == r#"SwapError { error: "An error" }"#,
        "the debug text of an error without the member changed"
    );

    let with = format!("{:?}", failed_send_error(1));
    assert!(
        with.starts_with(r#"SwapError { error: "test error", "#),
        "the debug text of an error with the member does not start with its text"
    );
    assert!(
        with.contains(&"e1".repeat(32)) && with.contains("40"),
        "the debug text of an error with the member does not name the id and the number of the bytes"
    );
    assert!(
        !with.contains("f1f1"),
        "the debug text of an error with the member holds the bytes"
    );
}
