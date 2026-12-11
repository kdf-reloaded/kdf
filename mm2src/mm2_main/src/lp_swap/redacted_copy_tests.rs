//! Two more places of the redaction of a legacy swap record (CRD ch.51 §51.6I (status note of 2026-12-07); the set
//! of fields is CRD ch.51 R50A item 3):
//! * the swap-status stream: the start event of a legacy swap reaches a subscriber with the redaction set blanked,
//!   every other event reaches it as it was sent;
//! * `import_swaps`: a record that is a redacted copy is not imported and is answered in `skipped` with a fixed
//!   text, and every other record is imported as before.
//!
//! The records are those of the tests of the RPC answers (`swap_status_answer_tests.rs`), for a maker and a taker,
//! with and without the per-swap peer-to-peer key.
//!
//! No assertion message carries a value, a record, a stream message or an answer body: the messages are fixed texts.

use super::swap_status_answer_tests::{legacy_body, parsed, stored_record, Case};
use super::terminal_report_tests::{Outcome, Role, TestNode, ROLES};
use super::*;
use crate::mm2::lp_swap::maker_swap::MakerSwapEvent;
use crate::mm2::lp_swap::maker_swap_v2::MakerSwapEvent as MakerV2Event;
use crate::mm2::lp_swap::swap_events::{SwapStatusEvent, SwapStatusStreamer};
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
