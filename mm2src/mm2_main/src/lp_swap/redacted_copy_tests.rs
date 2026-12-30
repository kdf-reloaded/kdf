//! Two more places of the redaction of a legacy swap record (CRD ch.51 §51.6I (status note of 2026-12-07); the set
//! of fields is CRD ch.51 R50A item 3):
//! * the swap-status stream: the start event of a legacy swap reaches a subscriber with the redaction set blanked,
//!   a send-failure event reaches it with the id of its member `failed_tx` and without the bytes (CRD ch.51 §51.6I,
//!   status note of 2026-12-14; test row T68 item 4), and so does any other failure event that holds the member, as
//!   an event of a record that was imported can; every other event reaches it as it was sent;
//! * `import_swaps`: a record that is a redacted copy is not imported and is answered in `skipped` with a fixed
//!   text, and every other record is imported as before, a complete record with the member included (T68 item 6).
//!
//! The records are those of the tests of the RPC answers (`swap_status_answer_tests.rs`), for a maker and a taker,
//! with and without the per-swap peer-to-peer key.
//!
//! No assertion message carries a value, a record, a stream message or an answer body: the messages are fixed texts.

use super::swap_status_answer_tests::{legacy_body, parsed, stored_record, Case};
use super::terminal_report_tests::{failed_tx, failed_tx_members, send_failure_events, Outcome, Role, TestNode, ROLES,
                                   SEND_FAILURE_OUTCOMES};
use super::*;
use crate::mm2::lp_swap::maker_swap::MakerSwapEvent;
use crate::mm2::lp_swap::maker_swap_v2::MakerSwapEvent as MakerV2Event;
use crate::mm2::lp_swap::swap_events::{SwapStatusEvent, SwapStatusStreamer};
use crate::mm2::lp_swap::taker_swap::TakerSwapEvent;
use crate::mm2::lp_swap::taker_swap_v2::TakerSwapEvent as TakerV2Event;
use common::block_on;
use mm2_event_stream::StreamerId;
use serde_json::{json, Value};
use std::time::Duration;

// ---------------------------------------------------------------------------------------------------------
// The swap-status stream
// ---------------------------------------------------------------------------------------------------------

/// The stream messages of the events of the record, in their order, as the two legacy swaps build them where they
/// send an event to the stream: the uuid of the swap and a copy of the event.
fn stream_messages(swap: &SavedSwap) -> Vec<SwapStatusEvent> {
    match swap {
        SavedSwap::Maker(maker) => maker
            .events
            .iter()
            .map(|saved| SwapStatusEvent::MakerV1 {
                uuid: maker.uuid,
                event: saved.event.clone(),
            })
            .collect(),
        SavedSwap::Taker(taker) => taker
            .events
            .iter()
            .map(|saved| SwapStatusEvent::TakerV1 {
                uuid: taker.uuid,
                event: saved.event.clone(),
            })
            .collect(),
    }
}

/// Subscribes one client to the swap-status stream of the node, sends each message to the stream the way a swap
/// does, and returns what the client receives for each message.
fn received_by_a_subscriber(ctx: &MmArc, messages: Vec<SwapStatusEvent>) -> Vec<Value> {
    let manager = &ctx.event_stream_manager;
    let mut client = manager.new_client(1);
    if block_on(manager.add(1, SwapStatusStreamer)).is_err() {
        panic!("the swap-status streamer starts");
    }
    let mut received = Vec::with_capacity(messages.len());
    for message in messages {
        if manager.send_fn(&StreamerId::SwapStatus, || message).is_err() {
            panic!("the stream takes the message");
        }
        let delivered = block_on(async { tokio::time::timeout(Duration::from_secs(5), client.rx.recv()).await });
        let Ok(Some(event)) = delivered else {
            panic!("the subscriber receives the message");
        };
        assert!(
            event.origin() == "SWAP_STATUS" && !event.is_error(),
            "the message is a swap-status message"
        );
        received.push(event.get().1.clone());
    }
    received
}

/// The message that a subscriber is to receive for an event of the record of `case` that goes out as `event`.
fn stream_message_json(case: &Case, event: &Value) -> Value {
    let swap_type = match case.stored {
        SavedSwap::Maker(_) => "MakerV1",
        SavedSwap::Taker(_) => "TakerV1",
    };
    json!({ "swap_type": swap_type, "swap_data": { "uuid": case.uuid, "event": event } })
}

/// The start event as a subscriber receives it holds none of the stored values of the redaction set anywhere in its
/// text, and is the start event of the record with exactly the redaction set blanked, in the unchanged shape of the
/// stream message. The record that the message was copied from is unchanged after the send: the level reached here
/// is the stream and the value handed to it, not the run loop of a swap.
#[test]
fn the_start_event_reaches_a_subscriber_redacted() {
    for role in ROLES {
        for ephemeral in [true, false] {
            let case = Case::new(role, Outcome::Success, ephemeral, false);
            let mut messages = stream_messages(&case.stored);
            messages.truncate(1);
            let received = received_by_a_subscriber(&case.node.ctx, messages);
            assert!(received.len() == 1, "one message was received");
            let start = &received[0];

            let text = start.to_string();
            let values = case.stored_values_of_the_redaction_set();
            assert!(values.len() >= 3, "the redaction set has at least three stored values");
            for value in values {
                assert!(
                    !text.contains(value.as_str()),
                    "the stream message carries a redacted field"
                );
            }
            assert!(
                start["swap_data"]["event"]["type"] == "Started",
                "the message carries the start event"
            );
            assert!(
                *start == stream_message_json(&case, &case.redacted_json()["events"][0]["event"]),
                "the start event goes out with exactly the redaction set blanked"
            );

            assert!(
                json::to_value(&case.stored).unwrap() == case.stored_json,
                "the event that the message was copied from is unchanged"
            );
            case.assert_stored_record_is_unchanged();
        }
    }
}

/// Every event after the start event reaches a subscriber as it is in the record, for a swap that succeeded and for
/// a swap that failed at the payment stage.
#[test]
fn an_event_other_than_the_start_event_reaches_a_subscriber_unchanged() {
    for role in ROLES {
        for ephemeral in [true, false] {
            for outcome in [Outcome::Success, Outcome::PaymentStageFailure] {
                let case = Case::new(role, outcome, ephemeral, false);
                let received = received_by_a_subscriber(&case.node.ctx, stream_messages(&case.stored));
                let stored_events = case.stored_json["events"].as_array().expect("the record has events");
                assert!(
                    received.len() == stored_events.len() && received.len() > 1,
                    "every event of the record was received"
                );
                for (message, stored_event) in received.iter().zip(stored_events).skip(1) {
                    assert!(
                        *message == stream_message_json(&case, &stored_event["event"]),
                        "an event other than the start event goes out unchanged"
                    );
                }
            }
        }
    }
}

/// T68 item 4, the stream (CRD ch.51 §51.6I, status note of 2026-12-14, item 2): a send-failure event that holds the
/// member `failed_tx` reaches a subscriber with the id of the member and without the bytes, for each of the six
/// events; its text and every other member are those of the event. No message of the record carries the bytes
/// anywhere in its text, every other event after the start event goes out as it is in the record, and the record that
/// the messages were copied from is unchanged.
#[test]
fn a_send_failure_event_reaches_a_subscriber_with_the_id_and_without_the_bytes() {
    let mut seen = Vec::new();
    for role in ROLES {
        for ephemeral in [true, false] {
            for outcome in SEND_FAILURE_OUTCOMES {
                let case = Case::new(role, outcome, ephemeral, false);
                let received = received_by_a_subscriber(&case.node.ctx, stream_messages(&case.stored));
                let stored_events = case.stored_json["events"].as_array().expect("the record has events");
                let redacted = case.redacted_json();
                let redacted_events = redacted["events"].as_array().expect("the record has events");
                assert!(
                    received.len() == stored_events.len() && received.len() == redacted_events.len(),
                    "every event of the record was received"
                );
                let bytes = case.stored_bytes_of_the_failed_sends();
                assert!(!bytes.is_empty(), "the record holds the member");

                for (index, message) in received.iter().enumerate() {
                    let text = message.to_string();
                    for bytes in &bytes {
                        assert!(
                            !text.contains(bytes.as_str()),
                            "the stream message carries the bytes of a failed send"
                        );
                    }
                    let stored_event = &stored_events[index]["event"];
                    let Some(stored_member) = stored_event.pointer("/data/failed_tx") else {
                        if index > 0 {
                            assert!(
                                *message == stream_message_json(&case, stored_event),
                                "an event without the member goes out unchanged"
                            );
                        }
                        continue;
                    };
                    assert!(
                        *message == stream_message_json(&case, &redacted_events[index]["event"]),
                        "a send-failure event goes out as the event of the record with the bytes emptied"
                    );
                    let sent = &message["swap_data"]["event"];
                    assert!(
                        sent["type"] == stored_event["type"] && sent["data"]["error"] == stored_event["data"]["error"],
                        "the type and the text of the event are those of the record"
                    );
                    assert!(
                        sent["data"]["failed_tx"]["tx_hash"] == stored_member["tx_hash"]
                            && stored_member["tx_hash"].as_str().map(str::len) == Some(64),
                        "the stream message keeps the id of the failed send"
                    );
                    assert!(
                        sent["data"]["failed_tx"]["tx_hex"] == "",
                        "the stream message holds the bytes of a failed send"
                    );
                    if ephemeral {
                        let Some(name) = stored_event["type"].as_str() else {
                            panic!("the event has its type name");
                        };
                        seen.push(name.to_owned());
                    }
                }

                assert!(
                    json::to_value(&case.stored).unwrap() == case.stored_json,
                    "the events that the messages were copied from are unchanged"
                );
                case.assert_stored_record_is_unchanged();
            }
        }
    }
    seen.sort();
    let mut six: Vec<&str> = ROLES.into_iter().flat_map(send_failure_events).collect();
    six.sort();
    assert!(seen == six, "the stream messages cover each of the six events once");
}

/// T68 item 4, the stream: a send-failure event without the member reaches a subscriber as it was sent, for each of
/// the six events.
#[test]
fn a_send_failure_event_without_the_member_reaches_a_subscriber_unchanged() {
    let node = TestNode::new();
    let uuid = Uuid::new_v4();
    let error = || SwapError::from("test error");
    let maker_events = [
        MakerSwapEvent::MakerPaymentTransactionFailed(error()),
        MakerSwapEvent::TakerPaymentSpendFailed(error()),
        MakerSwapEvent::MakerPaymentRefundFailed(error()),
    ];
    let taker_events = [
        TakerSwapEvent::TakerPaymentTransactionFailed(error()),
        TakerSwapEvent::MakerPaymentSpendFailed(error()),
        TakerSwapEvent::TakerPaymentRefundFailed(error()),
    ];
    let mut expected = Vec::new();
    let mut messages = Vec::new();
    for event in maker_events {
        let event_json = json::to_value(&event).unwrap();
        expected.push(json!({ "swap_type": "MakerV1", "swap_data": { "uuid": uuid, "event": event_json } }));
        messages.push(SwapStatusEvent::MakerV1 { uuid, event });
    }
    for event in taker_events {
        let event_json = json::to_value(&event).unwrap();
        expected.push(json!({ "swap_type": "TakerV1", "swap_data": { "uuid": uuid, "event": event_json } }));
        messages.push(SwapStatusEvent::TakerV1 { uuid, event });
    }

    let received = received_by_a_subscriber(&node.ctx, messages);

    assert!(received.len() == 6, "the six messages were received");
    for (message, expected) in received.iter().zip(&expected) {
        assert!(
            message == expected && message.pointer("/swap_data/event/data/failed_tx").is_none(),
            "a send-failure event without the member goes out unchanged"
        );
    }
}

/// Sets the member [`failed_tx`]`(1)` in the failure event of the payment stage of the record, which is not a
/// send-failure event (`TakerPaymentValidateFailed` of a maker, `MakerPaymentValidateFailed` of a taker); returns how
/// many events got it.
fn set_member_in_the_validate_failed_event(swap: &mut SavedSwap) -> usize {
    let mut set = 0;
    match swap {
        SavedSwap::Maker(maker) => {
            for saved in maker.events.iter_mut() {
                if let MakerSwapEvent::TakerPaymentValidateFailed(error) = &mut saved.event {
                    error.failed_tx = Some(failed_tx(1));
                    set += 1;
                }
            }
        },
        SavedSwap::Taker(taker) => {
            for saved in taker.events.iter_mut() {
                if let TakerSwapEvent::MakerPaymentValidateFailed(error) = &mut saved.event {
                    error.failed_tx = Some(failed_tx(1));
                    set += 1;
                }
            }
        },
    }
    set
}

/// T68 item 4, a failure event that is not a send-failure event (CRD ch.51 §51.6I, status note of 2026-12-14,
/// item 1): a record that holds the member `failed_tx` in such an event, as a record that was imported can, leaves
/// the node with the id of the member and without the bytes, in the answer of `my_swap_status` and in the stream
/// message of the event. The text of the event is the stored one and the node's own record is unchanged.
#[test]
fn a_member_in_another_failure_event_leaves_the_node_with_the_id_and_without_the_bytes() {
    for role in ROLES {
        let node = TestNode::new();
        let uuid = Uuid::new_v4();
        let mut stored = stored_record(uuid, role, Outcome::PaymentStageFailure, false);
        assert!(
            set_member_in_the_validate_failed_event(&mut stored) == 1,
            "the record has one failure event of the payment stage"
        );
        let case = Case::from_record(node, uuid, role, false, stored);
        let stored_members = failed_tx_members(&case.stored_json);
        let [(name, tx_hash, tx_hex)] = &stored_members[..] else {
            panic!("the stored record holds the member in one event");
        };
        assert!(
            !send_failure_events(role).contains(&name.as_str()) && tx_hash.len() == 64 && tx_hex.len() == 80,
            "the stored record holds the id and the bytes in a failure event that is not a send-failure event"
        );
        let stored_event = case.stored_json["events"]
            .as_array()
            .and_then(|events| events.iter().find(|saved| saved["event"]["type"] == name.as_str()))
            .map(|saved| saved["event"].clone());
        let Some(stored_event) = stored_event else {
            panic!("the stored record holds the event");
        };

        // The answer of `my_swap_status`.
        let request = json!({ "params": { "uuid": case.uuid } });
        let body = legacy_body(block_on(my_swap_status(case.ctx(), request)));
        assert!(
            !body.contains(tx_hex.as_str()),
            "the answer carries the bytes of the member"
        );
        let answer = parsed(&body);
        let answered = failed_tx_members(&answer["result"]);
        let [(answered_name, answered_hash, answered_hex)] = &answered[..] else {
            panic!("the answer holds the member in one event");
        };
        assert!(
            answered_name == name && answered_hash == tx_hash,
            "the answer keeps the id of the member in its event"
        );
        assert!(answered_hex.is_empty(), "the answer carries the bytes of the member");
        let answered_event = answer["result"]["events"]
            .as_array()
            .and_then(|events| events.iter().find(|saved| saved["event"]["type"] == name.as_str()));
        assert!(
            answered_event.is_some_and(|saved| saved["event"]["data"]["error"] == stored_event["data"]["error"]),
            "the answer keeps the text of the event"
        );

        // The stream messages of the events of the record.
        let received = received_by_a_subscriber(&case.node.ctx, stream_messages(&case.stored));
        let mut with_member = 0;
        for message in &received {
            assert!(
                !message.to_string().contains(tx_hex.as_str()),
                "the stream message carries the bytes of the member"
            );
            let sent = &message["swap_data"]["event"];
            if sent["type"] != name.as_str() {
                continue;
            }
            with_member += 1;
            assert!(
                sent["data"]["failed_tx"]["tx_hash"] == tx_hash.as_str(),
                "the stream message keeps the id of the member"
            );
            assert!(
                sent["data"]["failed_tx"]["tx_hex"] == "",
                "the stream message carries the bytes of the member"
            );
            assert!(
                sent["data"]["error"] == stored_event["data"]["error"],
                "the stream message keeps the text of the event"
            );
        }
        assert!(with_member == 1, "the event with the member was received once");

        assert!(
            json::to_value(&case.stored).unwrap() == case.stored_json,
            "the events that the messages were copied from are unchanged"
        );
        case.assert_stored_record_is_unchanged();
    }
}

/// An event of a swap of version two reaches a subscriber as it was sent.
#[test]
fn an_event_of_a_swap_of_version_two_reaches_a_subscriber_unchanged() {
    let node = TestNode::new();
    let uuid = Uuid::new_v4();
    let received = received_by_a_subscriber(&node.ctx, vec![
        SwapStatusEvent::MakerV2 {
            uuid,
            event: MakerV2Event::Completed,
        },
        SwapStatusEvent::TakerV2 {
            uuid,
            event: TakerV2Event::Completed,
        },
    ]);

    let maker_event = json::to_value(MakerV2Event::Completed).unwrap();
    let taker_event = json::to_value(TakerV2Event::Completed).unwrap();
    assert!(
        received[0] == json!({ "swap_type": "MakerV2", "swap_data": { "uuid": uuid, "event": maker_event } }),
        "the maker event of version two goes out unchanged"
    );
    assert!(
        received[1] == json!({ "swap_type": "TakerV2", "swap_data": { "uuid": uuid, "event": taker_event } }),
        "the taker event of version two goes out unchanged"
    );
}

// ---------------------------------------------------------------------------------------------------------
// `import_swaps`
// ---------------------------------------------------------------------------------------------------------

/// The text that `import_swaps` answers in `skipped` for a redacted copy.
const REDACTED_COPY_TEXT: &str = "the record is a redacted copy; only a complete swap record can be imported";

/// The two forms of `import_swaps`: the legacy handler, and the function that the versioned dispatcher runs with the
/// decoded `params`.
#[derive(Clone, Copy)]
enum Form {
    Legacy,
    Versioned,
}

const FORMS: [Form; 2] = [Form::Legacy, Form::Versioned];

/// The `result` of `import_swaps` for `swaps`, in the given form.
fn import(ctx: &MmArc, form: Form, swaps: &[&SavedSwap]) -> Value {
    let request = json!({ "swaps": swaps });
    match form {
        Form::Legacy => {
            let mut answer = parsed(&legacy_body(block_on(import_swaps(ctx.clone(), request))));
            assert!(
                answer.as_object().map(|members| members.len()) == Some(1),
                "the legacy answer has the member result only"
            );
            answer["result"].take()
        },
        Form::Versioned => {
            let Ok(request) = json::from_value::<ImportSwapsRequest>(request) else {
                panic!("the request decodes");
            };
            let Ok(answer) = block_on(import_swaps_core(ctx.clone(), request)) else {
                panic!("the versioned form answers");
            };
            json::to_value(answer).unwrap()
        },
    }
}

/// The `result` of an import that stored the records of `imported`, in this order, and skipped the redacted copies
/// of `skipped`.
fn import_result(imported: &[Uuid], skipped: &[Uuid]) -> Value {
    let skipped: HashMap<String, &str> = skipped
        .iter()
        .map(|uuid| (uuid.to_string(), REDACTED_COPY_TEXT))
        .collect();
    json!({ "imported": imported, "skipped": skipped })
}

/// The redacted copy of the record of `case`, as the node gives it out.
fn redacted_copy_of(case: &Case) -> SavedSwap {
    let Ok(Some(copy)) = block_on(SavedSwap::load_my_swap_secrets_hidden(&case.node.ctx, case.uuid)) else {
        panic!("the node gives the redacted copy of its record");
    };
    assert!(
        json::to_value(&copy).unwrap() == case.redacted_json(),
        "the copy is the stored record with the redaction set blanked"
    );
    copy
}

/// The record of the swap in the node's record storage, as JSON.
fn stored_on(ctx: &MmArc, uuid: Uuid) -> Option<Value> {
    let Ok(stored) = block_on(SavedSwap::load_my_swap_from_db(ctx, uuid)) else {
        panic!("the record storage answers");
    };
    stored.map(|swap| json::to_value(swap).unwrap())
}

/// The uuids of the node's swap index, as sorted texts.
fn indexed_uuids(ctx: &MmArc) -> Vec<String> {
    let filter = MySwapsFilter {
        my_coin: None,
        other_coin: None,
        from_timestamp: None,
        to_timestamp: None,
    };
    let Ok(found) = block_on(MySwapsStorage::new(ctx.clone()).my_recent_swaps_with_filters(&filter, None)) else {
        panic!("the swap index answers");
    };
    sorted(found.uuids_and_types.iter().map(|(uuid, _)| *uuid))
}

fn sorted(uuids: impl IntoIterator<Item = Uuid>) -> Vec<String> {
    let mut uuids: Vec<String> = uuids.into_iter().map(|uuid| uuid.to_string()).collect();
    uuids.sort();
    uuids
}

/// The number of files in the node's directory of swap records.
fn stored_files(ctx: &MmArc) -> usize { std::fs::read_dir(my_swaps_dir(ctx)).unwrap().count() }

/// The rule that recognizes a redacted copy rests on the other side's public key in the start event only: a record
/// that the redaction went over is a redacted copy, a complete record is not, and a complete maker record with a
/// blank secret and without the optional keys is not.
#[test]
fn only_a_record_with_a_blank_peer_key_in_its_start_event_is_a_redacted_copy() {
    for role in ROLES {
        for ephemeral in [true, false] {
            let complete = stored_record(Uuid::new_v4(), role, Outcome::Success, ephemeral);
            assert!(!complete.is_redacted_copy(), "a complete record is not a redacted copy");

            let mut copy = stored_record(Uuid::new_v4(), role, Outcome::Success, ephemeral);
            copy.hide_secrets();
            assert!(
                copy.is_redacted_copy(),
                "a record after the redaction is a redacted copy"
            );
        }
    }

    let complete = record_with_a_blank_secret_and_no_optional_key(Uuid::new_v4());
    assert!(
        !complete.is_redacted_copy(),
        "a maker record with a blank secret and the taker's key is not a redacted copy"
    );
}

/// A maker record as `recreate_swap_data` makes it from a taker record: the secret is blank, the optional keys are
/// absent, the taker's public key is set.
fn record_with_a_blank_secret_and_no_optional_key(uuid: Uuid) -> SavedSwap {
    let mut swap = stored_record(uuid, Role::Maker, Outcome::Success, false);
    if let SavedSwap::Maker(maker) = &mut swap {
        if let Some(MakerSwapEvent::Started(data)) = maker.events.first_mut().map(|saved| &mut saved.event) {
            data.secret = Default::default();
            data.maker_coin_htlc_privkey = None;
            data.taker_coin_htlc_privkey = None;
            data.p2p_privkey = None;
        }
    }
    swap
}

/// A redacted copy that is imported on the node that holds the complete record is skipped with the fixed text, and
/// the node's record, its file and its index row stay as they were.
#[test]
fn a_redacted_copy_is_skipped_on_a_node_that_holds_the_complete_record() {
    for role in ROLES {
        for ephemeral in [true, false] {
            for form in FORMS {
                let case = Case::new(role, Outcome::Success, ephemeral, false);
                let copy = redacted_copy_of(&case);

                let result = import(&case.ctx(), form, &[&copy]);

                assert!(
                    result == import_result(&[], &[case.uuid]),
                    "the redacted copy is skipped with the fixed text"
                );
                case.assert_stored_record_is_unchanged();
                assert!(stored_files(&case.node.ctx) == 1, "the node holds one record file");
                assert!(
                    indexed_uuids(&case.node.ctx) == sorted([case.uuid]),
                    "the swap index is unchanged"
                );
            }
        }
    }
}

/// A redacted copy that is imported on a node without a record of the swap is skipped with the fixed text: no file
/// and no index row are written.
#[test]
fn a_redacted_copy_is_skipped_on_a_node_that_does_not_hold_the_record() {
    for role in ROLES {
        for ephemeral in [true, false] {
            for form in FORMS {
                let source = Case::new(role, Outcome::Success, ephemeral, false);
                let copy = redacted_copy_of(&source);
                let node = TestNode::new();

                let result = import(&node.ctx, form, &[&copy]);

                assert!(
                    result == import_result(&[], &[source.uuid]),
                    "the redacted copy is skipped with the fixed text"
                );
                assert!(
                    !my_swap_file_path(&node.ctx, &source.uuid).exists() && stored_files(&node.ctx) == 0,
                    "no record file is written"
                );
                assert!(indexed_uuids(&node.ctx).is_empty(), "no index row is written");
            }
        }
    }
}

/// A complete record is imported as before: it is stored and indexed, and a second import of the same uuid replaces
/// the stored record. A maker record with a blank secret and without the optional keys is complete.
#[test]
fn a_complete_record_is_imported_as_before_also_over_an_existing_one() {
    for role in ROLES {
        for ephemeral in [true, false] {
            for form in FORMS {
                let node = TestNode::new();
                let uuid = Uuid::new_v4();
                let first = stored_record(uuid, role, Outcome::PaymentStageFailure, ephemeral);
                let second = stored_record(uuid, role, Outcome::Success, ephemeral);
                assert!(
                    json::to_value(&first).unwrap() != json::to_value(&second).unwrap(),
                    "the two records differ"
                );

                let result = import(&node.ctx, form, &[&first]);
                assert!(result == import_result(&[uuid], &[]), "the complete record is imported");
                assert!(
                    stored_on(&node.ctx, uuid) == Some(json::to_value(&first).unwrap()),
                    "the node stores the record as given"
                );
                assert!(indexed_uuids(&node.ctx) == sorted([uuid]), "the swap is indexed");

                let result = import(&node.ctx, form, &[&second]);
                assert!(
                    result == import_result(&[uuid], &[]),
                    "the complete record is imported over the stored one"
                );
                assert!(
                    stored_on(&node.ctx, uuid) == Some(json::to_value(&second).unwrap()),
                    "the node stores the second record as given"
                );
                assert!(indexed_uuids(&node.ctx) == sorted([uuid]), "the swap is indexed once");
            }
        }
    }

    for form in FORMS {
        let node = TestNode::new();
        let uuid = Uuid::new_v4();
        let complete = record_with_a_blank_secret_and_no_optional_key(uuid);
        let result = import(&node.ctx, form, &[&complete]);
        assert!(
            result == import_result(&[uuid], &[]),
            "a maker record with a blank secret is imported"
        );
        assert!(
            stored_on(&node.ctx, uuid) == Some(json::to_value(&complete).unwrap()),
            "the node stores the record as given"
        );
    }
}

/// T68 item 6 (CRD ch.51 §51.6I, status note of 2026-12-14, item 4): the redacted copy of a record whose send-failure
/// events hold the member `failed_tx` is recognized by its start event as before and is not imported; the complete
/// record is imported, and the node that imported it reads it back with the id and the bytes of each member.
#[test]
fn a_redacted_copy_with_the_member_is_skipped_and_the_complete_record_is_imported_with_it() {
    for role in ROLES {
        for outcome in SEND_FAILURE_OUTCOMES {
            for form in FORMS {
                let source = Case::new(role, outcome, false, false);
                let copy = redacted_copy_of(&source);
                assert!(
                    copy.is_redacted_copy() && !source.stored.is_redacted_copy(),
                    "the copy is a redacted copy and the stored record is not"
                );
                let node = TestNode::new();

                let result = import(&node.ctx, form, &[&copy]);
                assert!(
                    result == import_result(&[], &[source.uuid]),
                    "the redacted copy is skipped with the fixed text"
                );
                assert!(
                    stored_on(&node.ctx, source.uuid).is_none() && stored_files(&node.ctx) == 0,
                    "the redacted copy is not stored"
                );
                assert!(indexed_uuids(&node.ctx).is_empty(), "no index row is written");

                let result = import(&node.ctx, form, &[&source.stored]);
                assert!(
                    result == import_result(&[source.uuid], &[]),
                    "the complete record is imported"
                );
                let Some(read_back) = stored_on(&node.ctx, source.uuid) else {
                    panic!("the node holds the imported record");
                };
                assert!(read_back == source.stored_json, "the node stores the record as given");
                let members = failed_tx_members(&read_back);
                assert!(
                    !members.is_empty() && members == failed_tx_members(&source.stored_json),
                    "the imported record is read back with the member of each send-failure event"
                );
                assert!(
                    members
                        .iter()
                        .all(|(_, tx_hash, tx_hex)| tx_hash.len() == 64 && tx_hex.len() == 80),
                    "the imported record is read back with the id and the bytes in full"
                );
                assert!(indexed_uuids(&node.ctx) == sorted([source.uuid]), "the swap is indexed");
            }
        }
    }
}

/// A call with a complete record and a redacted copy imports the first and skips the second, in either order of the
/// two records.
#[test]
fn a_call_with_a_complete_record_and_a_redacted_copy_imports_the_first_and_skips_the_second() {
    for role in ROLES {
        for form in FORMS {
            for copy_first in [true, false] {
                let source = Case::new(role, Outcome::Success, true, false);
                let copy = redacted_copy_of(&source);
                let complete_role = match role {
                    Role::Maker => Role::Taker,
                    Role::Taker => Role::Maker,
                };
                let complete_uuid = Uuid::new_v4();
                let complete = stored_record(complete_uuid, complete_role, Outcome::Success, true);
                let node = TestNode::new();

                let swaps = if copy_first {
                    [&copy, &complete]
                } else {
                    [&complete, &copy]
                };
                let result = import(&node.ctx, form, &swaps);

                assert!(
                    result == import_result(&[complete_uuid], &[source.uuid]),
                    "the complete record is imported and the redacted copy is skipped"
                );
                assert!(
                    stored_on(&node.ctx, complete_uuid) == Some(json::to_value(&complete).unwrap()),
                    "the node stores the complete record as given"
                );
                assert!(
                    stored_on(&node.ctx, source.uuid).is_none() && stored_files(&node.ctx) == 1,
                    "the redacted copy is not stored"
                );
                assert!(
                    indexed_uuids(&node.ctx) == sorted([complete_uuid]),
                    "only the complete record is indexed"
                );
            }
        }
    }
}

/// A record without events, and a record whose first event is not the start event, is not a redacted copy by the
/// rule and is imported as before: it is stored as given, and it gets an index row only when the record gives the
/// data of one.
#[test]
fn a_record_without_a_start_event_is_treated_as_before() {
    for role in ROLES {
        for form in FORMS {
            for keep_later_events in [true, false] {
                let node = TestNode::new();
                let uuid = Uuid::new_v4();
                let mut swap = stored_record(uuid, role, Outcome::Success, true);
                // Either the start event alone is taken away, or every event.
                match &mut swap {
                    SavedSwap::Maker(maker) => {
                        let taken = if keep_later_events { 1 } else { maker.events.len() };
                        maker.events.drain(..taken);
                    },
                    SavedSwap::Taker(taker) => {
                        let taken = if keep_later_events { 1 } else { taker.events.len() };
                        taker.events.drain(..taken);
                    },
                }
                swap.hide_secrets();
                assert!(
                    !swap.is_redacted_copy(),
                    "a record without a start event is not a redacted copy"
                );

                let result = import(&node.ctx, form, &[&swap]);

                assert!(result == import_result(&[uuid], &[]), "the record is imported");
                assert!(
                    stored_on(&node.ctx, uuid) == Some(json::to_value(&swap).unwrap()),
                    "the node stores the record as given"
                );
                let indexed = if swap.get_my_info().is_some() {
                    sorted([uuid])
                } else {
                    Vec::new()
                };
                assert!(indexed_uuids(&node.ctx) == indexed, "the swap index is as before");
            }
        }
    }
}
