//! A legacy saved record written by a reference node (CRD ch.51 §51.10A, test row T89): it loads, and a rewrite
//! keeps what the reference wrote. A swap that finishes with success writes its completion prices into its record
//! (CRD ch.51 R50C item 1.1), and the terminal report carries the prices and the watcher payload and decodes under the
//! strict rules of a reference receiver (R50A item 2, R50C, R50D, test row T90).
//!
//! The records are built in the tests from the text of §51.10A: the parts that item 2 lists as matching are those of
//! the record builder of the terminal-report tests, and the parts of item 3 are added to them as the reference writes
//! them: a refund event with `"data": null`, the payload of `WatcherMessageSent` (a two-element array, each slot an
//! array of byte values or `null`) and the two fiat price members (a decimal text or `null`).
//!
//! No assertion message carries a value, a record or an answer body: the messages are fixed texts.

use super::swap_status_answer_tests::{legacy_body, parsed};
use super::terminal_report_tests::{only_publication, price_response, record, report_form, Outcome, Role, TestNode};
use super::*;
use crate::mm2::lp_ordermatch::price_service::stub_server::{dead_url, price_document, serve, OK};
use crate::mm2::lp_swap::swap_v2_rpcs;
use crate::mm2::lp_swap::taker_swap::{TakerSavedEvent, TakerSwapEvent, WatcherMessageData};
use common::block_on;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;

/// The claim preimage of the payload: byte values over the whole range, so that the form of each value is checked.
fn claim_preimage() -> Vec<u8> { vec![0, 1, 127, 128, 254, 255] }

/// The maker price as the reference writes it: a decimal text with trailing zeros, which a reformatting would change.
const MAKER_PRICE_TEXT: &str = "0.03412000";

/// The events of a record of the builder, as JSON, up to the first `kept` of them.
fn builder_events(swap: &Value, kept: usize) -> Vec<Value> {
    let events = swap["events"].as_array().expect("the record has events");
    events.iter().take(kept).cloned().collect()
}

fn event(timestamp: u64, event: Value) -> Value { json!({ "timestamp": timestamp, "event": event }) }

/// The record of the builder for `role` as JSON, without the member that only this project writes outside the events.
fn builder_record(uuid: Uuid, role: Role) -> Value {
    let mut swap = json::to_value(record(uuid, role, "RIN", "KMD", Outcome::Success, false)).unwrap();
    swap.as_object_mut().unwrap().remove("signed_payment");
    swap
}

/// A maker record of a reference node whose coin refunded the maker payment by itself (§51.10A item 3.1): it ends with
/// `MakerPaymentRefunded` and `"data": null`.
fn reference_maker_record(uuid: Uuid) -> Value {
    let mut swap = builder_record(uuid, Role::Maker);
    let mut events = builder_events(&swap, 4);
    events.push(event(
        1_700_003_701_000,
        json!({ "type": "MakerPaymentWaitRefundStarted", "data": { "wait_until": 1_700_003_700 } }),
    ));
    events.push(event(1_700_003_702_000, json!({ "type": "MakerPaymentRefundStarted" })));
    events.push(event(
        1_700_003_703_000,
        json!({ "type": "MakerPaymentRefunded", "data": null }),
    ));
    swap["events"] = Value::Array(events);
    swap
}

/// A taker record of a reference node (§51.10A items 3.1 to 3.3): `WatcherMessageSent` with its payload (the claim
/// preimage, no refund preimage), a refund with `"data": null`, and both fiat price members, one a decimal text and
/// one `null`.
fn reference_taker_record(uuid: Uuid) -> Value {
    let mut swap = builder_record(uuid, Role::Taker);
    let mut events = builder_events(&swap, 7);
    events.push(event(
        1_699_990_007_000,
        json!({ "type": "WatcherMessageSent", "data": [claim_preimage(), null] }),
    ));
    events.push(event(
        1_700_003_701_000,
        json!({ "type": "TakerPaymentWaitRefundStarted", "data": { "wait_until": 1_700_003_700 } }),
    ));
    events.push(event(1_700_003_702_000, json!({ "type": "TakerPaymentRefundStarted" })));
    events.push(event(
        1_700_003_703_000,
        json!({ "type": "TakerPaymentRefunded", "data": null }),
    ));
    swap["events"] = Value::Array(events);
    swap["maker_coin_usd_price"] = json!(MAKER_PRICE_TEXT);
    swap["taker_coin_usd_price"] = Value::Null;
    swap
}

/// Writes `swap` as the node's record file, as a reference node left it in the moved folder.
fn write_record_file(node: &TestNode, uuid: Uuid, swap: &Value) {
    std::fs::write(my_swap_file_path(&node.ctx, &uuid), json::to_vec(swap).unwrap()).unwrap();
}

fn read_record_file(node: &TestNode, uuid: Uuid) -> Value {
    json::from_slice(&std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap()).unwrap()
}

/// The record loaded from the node's storage.
fn load(node: &TestNode, uuid: Uuid) -> SavedSwap {
    let Ok(Some(swap)) = block_on(SavedSwap::load_my_swap_from_db(&node.ctx, uuid)) else {
        panic!("the record loads");
    };
    swap
}

/// Appends `Finished` to the loaded record and saves it, as the run loop saves each event (CRD ch.44 R44.8A.6).
fn append_finished_and_save(node: &TestNode, mut swap: SavedSwap) {
    match &mut swap {
        SavedSwap::Maker(maker) => maker.events.push(MakerSavedEvent {
            timestamp: 1_700_003_704_000,
            event: MakerSwapEvent::Finished,
        }),
        SavedSwap::Taker(taker) => taker.events.push(TakerSavedEvent {
            timestamp: 1_700_003_704_000,
            event: TakerSwapEvent::Finished,
        }),
    }
    block_on(swap.save_to_db(&node.ctx)).unwrap();
}

/// `swap` with `Finished` appended, as JSON.
fn with_finished(swap: &Value) -> Value {
    let mut expected = swap.clone();
    let events = expected["events"].as_array_mut().unwrap();
    events.push(event(1_700_003_704_000, json!({ "type": "Finished" })));
    expected
}

fn find_event<'a>(swap: &'a Value, name: &str) -> &'a Value {
    let events = swap["events"].as_array().expect("the record has events");
    let found = events.iter().find(|saved| saved["event"]["type"] == name);
    &found.unwrap_or_else(|| panic!("the record holds the event"))["event"]
}

/// Whether the event holds the member `data` with the value `null` (not merely no `data`).
fn has_null_data(event: &Value) -> bool { event.get("data") == Some(&Value::Null) }

/// Inserts the swap's row in `my_swaps` as a reference node holds a legacy swap inserted after the migration step
/// `13 -> 14` (§51.10A item 1.1): `swap_type` `0`, `events_json` `[]`, and `swap_version` and the other version-two
/// columns null.
fn insert_reference_row(node: &TestNode, uuid: Uuid) {
    node.ctx
        .sqlite_connection()
        .execute(
            "INSERT INTO my_swaps (my_coin, other_coin, uuid, started_at, swap_type, is_finished, events_json) \
             VALUES ('KMD', 'RIN', ?1, 1699990000, 0, 0, '[]')",
            [uuid.to_string()],
        )
        .unwrap();
}

fn swap_version_is_null(node: &TestNode, uuid: Uuid) -> bool {
    node.ctx
        .sqlite_connection()
        .query_row(
            "SELECT swap_version IS NULL FROM my_swaps WHERE uuid = ?1",
            [uuid.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

// ---------------------------------------------------------------------------------------------------------
// T89
// ---------------------------------------------------------------------------------------------------------

/// T89, maker: a record with `MakerPaymentRefunded` and `"data": null` loads; appending one event and saving keeps
/// the `null` payload and the rest of the record as it was read.
#[test]
fn t51_89_a_maker_record_with_a_null_refund_loads_and_is_rewritten_unchanged() {
    let node = TestNode::new();
    let uuid = Uuid::new_v4();
    let reference = reference_maker_record(uuid);
    write_record_file(&node, uuid, &reference);

    let loaded = load(&node, uuid);
    let SavedSwap::Maker(maker) = &loaded else {
        panic!("a maker record was written");
    };
    assert!(
        maker.events.last().map(|saved| &saved.event) == Some(&MakerSwapEvent::MakerPaymentRefunded(None)),
        "the null refund reads as the refund without a transaction"
    );
    append_finished_and_save(&node, loaded);

    let rewritten = read_record_file(&node, uuid);
    assert!(
        has_null_data(find_event(&rewritten, "MakerPaymentRefunded")),
        "the rewrite keeps the null payload"
    );
    assert!(
        rewritten == with_finished(&reference),
        "the rewrite is the record as read with the one event appended"
    );
}

/// T89, taker: a record with `TakerPaymentRefunded` and `"data": null`, a `WatcherMessageSent` with its two-element
/// payload and both fiat price members loads; appending one event and saving keeps all of them as they were read.
#[test]
fn t51_89_a_taker_record_with_payload_prices_and_a_null_refund_loads_and_is_rewritten_unchanged() {
    let node = TestNode::new();
    let uuid = Uuid::new_v4();
    let reference = reference_taker_record(uuid);
    write_record_file(&node, uuid, &reference);

    let loaded = load(&node, uuid);
    let SavedSwap::Taker(taker) = &loaded else {
        panic!("a taker record was written");
    };
    let watcher = WatcherMessageData {
        claim: Some(claim_preimage()),
        refund: None,
    };
    assert!(
        taker
            .events
            .iter()
            .any(|saved| saved.event == TakerSwapEvent::WatcherMessageSent(Some(watcher.clone()))),
        "the payload reads with the claim preimage first and no refund preimage"
    );
    assert!(
        taker.events.last().map(|saved| &saved.event) == Some(&TakerSwapEvent::TakerPaymentRefunded(None)),
        "the null refund reads as the refund without a transaction"
    );
    assert!(
        taker.maker_coin_usd_price == Some(json!(MAKER_PRICE_TEXT)),
        "the decimal text is read as it is"
    );
    assert!(
        taker.taker_coin_usd_price == Some(Value::Null),
        "the null price is read as present and null"
    );
    append_finished_and_save(&node, loaded);

    let rewritten = read_record_file(&node, uuid);
    assert!(
        find_event(&rewritten, "WatcherMessageSent")["data"] == json!([claim_preimage(), null]),
        "the rewrite keeps the payload"
    );
    assert!(
        has_null_data(find_event(&rewritten, "TakerPaymentRefunded")),
        "the rewrite keeps the null payload"
    );
    assert!(
        rewritten.get("maker_coin_usd_price") == Some(&json!(MAKER_PRICE_TEXT)),
        "the rewrite keeps the decimal text"
    );
    assert!(
        rewritten.get("taker_coin_usd_price") == Some(&Value::Null),
        "the rewrite keeps the null price"
    );
    assert!(
        rewritten == with_finished(&reference),
        "the rewrite is the record as read with the one event appended"
    );
}

/// T89, the row: a legacy `my_swaps` row with a null `swap_version` (§51.10A item 1.1) is a legacy swap of version 1
/// wherever a row is read: `my_recent_swaps` lists it and the status answers load the swap, in the legacy form and in
/// the versioned form. The insert of this build leaves the column null as well.
#[test]
fn t51_89_a_legacy_row_with_a_null_swap_version_reads_as_version_1() {
    let node = TestNode::new();
    let uuid = Uuid::new_v4();
    let reference = reference_taker_record(uuid);
    write_record_file(&node, uuid, &reference);
    insert_reference_row(&node, uuid);
    assert!(
        swap_version_is_null(&node, uuid),
        "the fixture row holds a null swap version"
    );

    let Ok(Some(swap_type)) = block_on(swap_v2_rpcs::get_swap_type(&node.ctx, &uuid)) else {
        panic!("the row is found");
    };
    assert!(swap_type == LEGACY_SWAP_TYPE, "the row is a legacy swap");

    let recent = parsed(&legacy_body(block_on(my_recent_swaps_rpc(node.ctx.clone(), json!({})))));
    assert!(recent["result"]["total"] == 1, "the list counts the row");
    let swaps = recent["result"]["swaps"].as_array().expect("the list has swaps");
    assert!(
        swaps.len() == 1 && swaps[0]["uuid"] == json!(uuid),
        "the list holds the swap"
    );

    let status = parsed(&legacy_body(block_on(my_swap_status(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid } }),
    ))));
    assert!(
        status["result"]["uuid"] == json!(uuid),
        "the legacy status loads the swap"
    );

    let request = json::from_value(json!({ "uuid": uuid })).unwrap();
    let Ok(versioned) = block_on(swap_v2_rpcs::my_swap_status_rpc(node.ctx.clone(), request)) else {
        panic!("the versioned status answers");
    };
    let versioned = json::to_value(versioned).unwrap();
    assert!(
        versioned["swap_type"] == "TakerV1",
        "the versioned status answers the legacy taker swap"
    );

    let own = Uuid::new_v4();
    block_on(insert_new_swap_to_db(
        node.ctx.clone(),
        "KMD",
        "RIN",
        own,
        1_699_990_000,
    ))
    .unwrap();
    assert!(
        swap_version_is_null(&node, own),
        "the insert of a legacy row leaves the swap version null"
    );
}

// ---------------------------------------------------------------------------------------------------------
// The payload of `WatcherMessageSent` (§51.10A item 3.2)
// ---------------------------------------------------------------------------------------------------------

fn read_event(event: Value) -> TakerSwapEvent { json::from_value(event).unwrap_or_else(|_| panic!("the event reads")) }

/// The payload with data, with two `null` slots and without data each read and are written back as read.
#[test]
fn t51_89_the_watcher_payload_round_trips_in_each_form() {
    let cases = [
        (
            json!({ "type": "WatcherMessageSent", "data": [claim_preimage(), null] }),
            Some(WatcherMessageData {
                claim: Some(claim_preimage()),
                refund: None,
            }),
        ),
        (
            json!({ "type": "WatcherMessageSent", "data": [null, [9, 8]] }),
            Some(WatcherMessageData {
                claim: None,
                refund: Some(vec![9, 8]),
            }),
        ),
        (
            json!({ "type": "WatcherMessageSent", "data": [null, null] }),
            Some(WatcherMessageData {
                claim: None,
                refund: None,
            }),
        ),
        (json!({ "type": "WatcherMessageSent" }), None),
    ];
    for (stored, expected) in cases {
        let read = read_event(stored.clone());
        assert!(
            read == TakerSwapEvent::WatcherMessageSent(expected),
            "the payload reads in its form"
        );
        assert!(
            json::to_value(&read).unwrap() == stored,
            "the event is written as it was read"
        );
    }
}

/// A payload of any other shape reads as the event without payload, and the record still loads; the event is then
/// written without `data`.
#[test]
fn t51_89_a_payload_of_another_shape_reads_as_no_payload() {
    let shapes = [
        json!([[1]]),
        json!([[1], null, null]),
        json!([]),
        json!(["0a0b", null]),
        json!([null, "0a0b"]),
        json!([[256], null]),
        json!([[-1], null]),
        json!([[1.5], null]),
        json!({ "ignored": true }),
        json!({ "claim": [1], "refund": null }),
        json!("0a0b"),
        json!(7),
        Value::Null,
    ];
    for shape in shapes {
        let read = read_event(json!({ "type": "WatcherMessageSent", "data": shape }));
        assert!(
            read == TakerSwapEvent::WatcherMessageSent(None),
            "the event reads without payload"
        );
        assert!(
            json::to_value(&read).unwrap() == json!({ "type": "WatcherMessageSent" }),
            "the event without payload is written without data"
        );

        let node = TestNode::new();
        let uuid = Uuid::new_v4();
        let mut swap = reference_taker_record(uuid);
        swap["events"][7]["event"]["data"] = shape.clone();
        write_record_file(&node, uuid, &swap);
        assert!(matches!(load(&node, uuid), SavedSwap::Taker(_)), "the record loads");
    }
}

// ---------------------------------------------------------------------------------------------------------
// The fiat price members (§51.10A item 3.3)
// ---------------------------------------------------------------------------------------------------------

/// Each price member of either role keeps its form: absent stays absent, `null` stays `null` and a text keeps its
/// characters.
#[test]
fn t51_89_the_price_members_keep_their_form() {
    let forms = [
        None,
        Some(Value::Null),
        Some(json!(MAKER_PRICE_TEXT)),
        Some(json!("12")),
    ];
    for role in [Role::Maker, Role::Taker] {
        for maker_price in forms.iter() {
            for taker_price in forms.iter() {
                let node = TestNode::new();
                let uuid = Uuid::new_v4();
                let mut swap = builder_record(uuid, role);
                let members = swap.as_object_mut().unwrap();
                if let Some(price) = maker_price {
                    members.insert("maker_coin_usd_price".into(), price.clone());
                }
                if let Some(price) = taker_price {
                    members.insert("taker_coin_usd_price".into(), price.clone());
                }
                write_record_file(&node, uuid, &swap);
                block_on(load(&node, uuid).save_to_db(&node.ctx)).unwrap();

                let rewritten = read_record_file(&node, uuid);
                assert!(
                    rewritten.get("maker_coin_usd_price") == maker_price.as_ref(),
                    "the maker price keeps its form"
                );
                assert!(
                    rewritten.get("taker_coin_usd_price") == taker_price.as_ref(),
                    "the taker price keeps its form"
                );
                assert!(rewritten == swap, "the rest of the record is as read");
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Older records of this project (rule: older forms keep loading)
// ---------------------------------------------------------------------------------------------------------

/// A record that an earlier build of this project wrote (a refund with a transaction or with the empty identifier,
/// `WatcherMessageSent` without data, no price member) loads and is rewritten unchanged.
#[test]
fn t51_89_an_older_record_of_this_project_loads_and_is_rewritten_unchanged() {
    let refunds = [
        json!({ "tx_hex": "0a0b0c", "tx_hash": "0d0e0f" }),
        json!({ "tx_hex": "", "tx_hash": "" }),
    ];
    for refund in refunds {
        for role in [Role::Maker, Role::Taker] {
            let node = TestNode::new();
            let uuid = Uuid::new_v4();
            let mut swap = json::to_value(record(uuid, role, "RIN", "KMD", Outcome::Success, false)).unwrap();
            let events = swap["events"].as_array_mut().unwrap();
            let finished = events.pop().unwrap();
            if let Role::Taker = role {
                events.push(event(1_699_990_007_500, json!({ "type": "WatcherMessageSent" })));
            }
            let refunded = match role {
                Role::Maker => "MakerPaymentRefunded",
                Role::Taker => "TakerPaymentRefunded",
            };
            events.push(event(
                1_700_003_703_000,
                json!({ "type": refunded, "data": refund.clone() }),
            ));
            events.push(finished);
            write_record_file(&node, uuid, &swap);

            block_on(load(&node, uuid).save_to_db(&node.ctx)).unwrap();
            let rewritten = read_record_file(&node, uuid);
            assert!(rewritten == swap, "the older record is rewritten unchanged");
            assert!(
                rewritten.get("maker_coin_usd_price").is_none() && rewritten.get("taker_coin_usd_price").is_none(),
                "no price member is added"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// What leaves the node (CRD ch.51 R50A items 2 and 4)
// ---------------------------------------------------------------------------------------------------------

/// The statistics file that the node holds for the swap `uuid` of `role`, as JSON.
fn stats_file(node: &TestNode, uuid: Uuid, role: Role) -> Value {
    let path = match role {
        Role::Maker => crate::mm2::lp_swap::maker_swap::stats_maker_swap_file_path(&node.ctx, &uuid),
        Role::Taker => crate::mm2::lp_swap::taker_swap::stats_taker_swap_file_path(&node.ctx, &uuid),
    };
    json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The publication and the node's own statistics file of the report of `uuid`, which the test has just made.
fn report_and_stats(node: &mut TestNode, uuid: Uuid, role: Role) -> (Value, Value) {
    let report: Value = json::from_slice(&only_publication(node.published(), uuid)).unwrap();
    (report["data"].clone(), stats_file(node, uuid, role))
}

/// Whether the start event of `copy` holds no value in the HTLC private-key fields and in the per-swap key field
/// (CRD ch.51 T27, R50A item 3).
fn holds_no_private_key(copy: &Value) -> bool {
    let start = &copy["events"][0]["event"]["data"];
    ["maker_coin_htlc_privkey", "taker_coin_htlc_privkey", "p2p_privkey"]
        .iter()
        .all(|field| start[*field] == Value::Null)
}

/// The terminal report of a kept reference record is the complete record after the redaction of item 3 only (CRD
/// ch.51 R50A item 2): the publication and the node's own statistics file carry the payload of `WatcherMessageSent`,
/// both price members as read (the swap did not succeed, so the report sets none) and the null refund, and neither
/// carries the counterparty key or a private key. The stored record is not changed. The RPC answers show the record
/// as stored.
#[test]
fn t51_89_the_report_carries_the_payload_and_the_prices_and_the_answers_show_them() {
    let mut node = TestNode::with_price_urls(json!([dead_url()]));
    let uuid = Uuid::new_v4();
    let mut reference = reference_taker_record(uuid);
    reference["taker_coin_usd_price"] = json!("1.50");
    write_record_file(&node, uuid, &reference);
    let stored_file = std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap();
    assert!(
        !holds_no_private_key(&reference),
        "the stored record holds the private keys"
    );

    node.report_for_real(uuid);
    let (published, stats) = report_and_stats(&mut node, uuid, Role::Taker);
    let expected = report_form(&reference, Role::Taker, false);
    for (copy, what) in [(&published, "the publication"), (&stats, "the statistics file")] {
        assert!(
            *copy == expected,
            "{what}: the record after the redaction of item 3 only"
        );
        assert!(
            copy.get("maker_coin_usd_price") == Some(&json!(MAKER_PRICE_TEXT))
                && copy.get("taker_coin_usd_price") == Some(&json!("1.50")),
            "{what}: the price members as stored"
        );
        assert!(
            find_event(copy, "WatcherMessageSent")["data"] == json!([claim_preimage(), null]),
            "{what}: the payload as stored"
        );
        assert!(
            has_null_data(find_event(copy, "TakerPaymentRefunded")),
            "{what}: the refund as stored"
        );
        assert!(holds_no_private_key(copy), "{what}: no private key");
        assert!(
            copy["events"][0]["event"]["data"]["maker"] != reference["events"][0]["event"]["data"]["maker"],
            "{what}: the counterparty key is blanked"
        );
    }
    assert!(
        std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap() == stored_file,
        "the stored record is not changed by the report"
    );

    insert_reference_row(&node, uuid);
    let status = parsed(&legacy_body(block_on(my_swap_status(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid } }),
    ))));
    let recent = parsed(&legacy_body(block_on(my_recent_swaps_rpc(node.ctx.clone(), json!({})))));
    for (answer, what) in [
        (&status["result"], "my_swap_status"),
        (&recent["result"]["swaps"][0], "my_recent_swaps"),
    ] {
        assert!(
            answer.get("maker_coin_usd_price") == Some(&json!(MAKER_PRICE_TEXT))
                && answer.get("taker_coin_usd_price") == Some(&json!("1.50")),
            "{what}: the price members as stored"
        );
        assert!(
            find_event(answer, "WatcherMessageSent")["data"] == json!([claim_preimage(), null]),
            "{what}: the payload as stored"
        );
        assert!(
            has_null_data(find_event(answer, "TakerPaymentRefunded")),
            "{what}: the null refund as stored"
        );
    }
}

/// The report of a kept maker record carries its price members as read, the null refund, and no private key or
/// counterparty key, in the publication and in the node's own statistics file.
#[test]
fn t51_89_the_report_of_a_maker_record_carries_the_prices() {
    let mut node = TestNode::with_price_urls(json!([dead_url()]));
    let uuid = Uuid::new_v4();
    let mut reference = reference_maker_record(uuid);
    reference["maker_coin_usd_price"] = json!(MAKER_PRICE_TEXT);
    reference["taker_coin_usd_price"] = Value::Null;
    write_record_file(&node, uuid, &reference);

    node.report_for_real(uuid);
    let (published, stats) = report_and_stats(&mut node, uuid, Role::Maker);
    let expected = report_form(&reference, Role::Maker, false);
    for (copy, what) in [(&published, "the publication"), (&stats, "the statistics file")] {
        assert!(
            *copy == expected,
            "{what}: the record after the redaction of item 3 only"
        );
        assert!(
            copy.get("maker_coin_usd_price") == Some(&json!(MAKER_PRICE_TEXT))
                && copy.get("taker_coin_usd_price") == Some(&Value::Null),
            "{what}: the price members as stored"
        );
        assert!(
            has_null_data(find_event(copy, "MakerPaymentRefunded")),
            "{what}: the refund as stored"
        );
        assert!(holds_no_private_key(copy), "{what}: no private key");
    }
}

/// A `WatcherMessageSent` without payload, as this project writes it, goes into the publication and the node's own
/// statistics file as the two-element payload with both slots `null`, the form a reference receiver reads (§51.10A
/// item 3.2); the stored record and the RPC answer keep the event without `data`.
#[test]
fn t51_89_the_report_writes_a_watcher_event_without_payload_as_two_nulls() {
    let mut node = TestNode::with_price_urls(json!([dead_url()]));
    let uuid = Uuid::new_v4();
    let mut swap = reference_taker_record(uuid);
    for saved in swap["events"].as_array_mut().unwrap() {
        if saved["event"]["type"] == "WatcherMessageSent" {
            saved["event"].as_object_mut().unwrap().remove("data");
        }
    }
    write_record_file(&node, uuid, &swap);
    let stored_file = std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap();

    node.report_for_real(uuid);
    let (published, stats) = report_and_stats(&mut node, uuid, Role::Taker);
    for (copy, what) in [(&published, "the publication"), (&stats, "the statistics file")] {
        assert!(
            find_event(copy, "WatcherMessageSent").get("data") == Some(&json!([null, null])),
            "{what}: the watcher event with two null slots"
        );
    }
    assert!(
        std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap() == stored_file,
        "the stored record is not changed by the report"
    );
    insert_reference_row(&node, uuid);
    let status = parsed(&legacy_body(block_on(my_swap_status(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid } }),
    ))));
    assert!(
        find_event(&status["result"], "WatcherMessageSent")
            .get("data")
            .is_none(),
        "the RPC answer shows the event as stored"
    );
}

// ---------------------------------------------------------------------------------------------------------
// The fiat prices written on completion (§51.10A item 3.3)
// ---------------------------------------------------------------------------------------------------------

/// `swap` without the two price members.
fn without_prices(swap: &Value) -> Value {
    let mut swap = swap.clone();
    let members = swap.as_object_mut().unwrap();
    members.remove("maker_coin_usd_price");
    members.remove("taker_coin_usd_price");
    swap
}

/// A swap of either role that finishes with success writes both price members into its saved record, as the decimal
/// strings of the completion snapshot, fetched once. The rest of the record is not changed. The publication and the
/// node's own statistics file are the record with those prices after the redaction of item 3 (CRD ch.51 R50A item 2),
/// and the index of the statistics store holds the same snapshot.
#[test]
fn t51_89_a_successful_swap_writes_both_prices_from_the_completion_snapshot() {
    for role in [Role::Maker, Role::Taker] {
        let (source, hits) = serve(OK, price_response());
        let mut node = TestNode::with_price_urls(json!([source]));
        let uuid = Uuid::new_v4();
        node.store_own_record(&record(uuid, role, "RIN", "KMD", Outcome::Success, false));
        let stored = read_record_file(&node, uuid);

        node.report_for_real(uuid);

        assert!(hits.load(Ordering::SeqCst) == 1, "the prices are fetched once");
        let written = read_record_file(&node, uuid);
        assert!(
            written.get("maker_coin_usd_price") == Some(&json!("0.02")),
            "the maker price as a decimal string"
        );
        assert!(
            written.get("taker_coin_usd_price") == Some(&json!("0.25")),
            "the taker price as a decimal string"
        );
        assert!(
            without_prices(&written) == without_prices(&stored),
            "the rest of the record is not changed"
        );
        let (_, _, maker_price, taker_price) = node.stats_row(uuid);
        assert!(
            maker_price.as_deref() == Some("0.02") && taker_price.as_deref() == Some("0.25"),
            "the statistics store holds the same snapshot"
        );
        let (published, stats) = report_and_stats(&mut node, uuid, role);
        let expected = report_form(&written, role, false);
        for (copy, what) in [(&published, "the publication"), (&stats, "the statistics file")] {
            assert!(
                *copy == expected,
                "{what}: the record with the prices after the redaction of item 3"
            );
            assert!(
                copy.get("maker_coin_usd_price") == Some(&json!("0.02"))
                    && copy.get("taker_coin_usd_price") == Some(&json!("0.25")),
                "{what}: the prices written at completion"
            );
            assert!(holds_no_private_key(copy), "{what}: no private key");
        }
    }
}

/// A swap that finishes with success while no price source answers writes both price members as `null`: present, not
/// left out, even over price members the record held before.
#[test]
fn t51_89_a_successful_swap_without_a_snapshot_writes_both_prices_as_null() {
    for role in [Role::Maker, Role::Taker] {
        for held in [None, Some(json!(MAKER_PRICE_TEXT))] {
            let mut node = TestNode::with_price_urls(json!([dead_url()]));
            let uuid = Uuid::new_v4();
            let mut swap = json::to_value(record(uuid, role, "RIN", "KMD", Outcome::Success, false)).unwrap();
            if let Some(price) = &held {
                swap["maker_coin_usd_price"] = price.clone();
                swap["taker_coin_usd_price"] = price.clone();
            }
            write_record_file(&node, uuid, &swap);

            node.report_for_real(uuid);

            let written = read_record_file(&node, uuid);
            assert!(
                written.get("maker_coin_usd_price") == Some(&Value::Null),
                "the maker price is written as null"
            );
            assert!(
                written.get("taker_coin_usd_price") == Some(&Value::Null),
                "the taker price is written as null"
            );
            assert!(
                without_prices(&written) == without_prices(&swap),
                "the rest of the record is not changed"
            );
            let (published, stats) = report_and_stats(&mut node, uuid, role);
            for (copy, what) in [(&published, "the publication"), (&stats, "the statistics file")] {
                assert!(
                    copy.get("maker_coin_usd_price") == Some(&Value::Null)
                        && copy.get("taker_coin_usd_price") == Some(&Value::Null),
                    "{what}: both prices null"
                );
            }
        }
    }
}

/// A swap that fails keeps the price members of its saved record as read (absent, `null` or a text), with no price
/// request made for it. Its report carries both keys: as read, and `null` for an absent one (CRD ch.51 R50C item 1.1).
#[test]
fn t51_89_a_failed_swap_keeps_the_price_members_as_read() {
    let forms = [None, Some(Value::Null), Some(json!(MAKER_PRICE_TEXT))];
    for role in [Role::Maker, Role::Taker] {
        for outcome in [Outcome::NegotiationRefusal, Outcome::PaymentStageFailure] {
            for price in forms.iter() {
                let (source, hits) = serve(OK, price_response());
                let mut node = TestNode::with_price_urls(json!([source]));
                let uuid = Uuid::new_v4();
                let mut swap = json::to_value(record(uuid, role, "RIN", "KMD", outcome, false)).unwrap();
                if let Some(price) = price {
                    swap["maker_coin_usd_price"] = price.clone();
                    swap["taker_coin_usd_price"] = price.clone();
                }
                write_record_file(&node, uuid, &swap);
                let stored_file = std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap();

                node.report_for_real(uuid);

                assert!(hits.load(Ordering::SeqCst) == 0, "no price request for a failed swap");
                assert!(
                    std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap() == stored_file,
                    "the record of a failed swap is not written again"
                );
                let (published, stats) = report_and_stats(&mut node, uuid, role);
                let reported = price.as_ref().unwrap_or(&Value::Null);
                for (copy, what) in [(&published, "the publication"), (&stats, "the statistics file")] {
                    assert!(
                        copy.get("maker_coin_usd_price") == Some(reported)
                            && copy.get("taker_coin_usd_price") == Some(reported),
                        "{what}: both price keys, as read or null"
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// T90 (CRD ch.51 §51.7A R50C to R50E)
// ---------------------------------------------------------------------------------------------------------

/// Every outcome of the record builder.
const ALL_OUTCOMES: [Outcome; 5] = [
    Outcome::Success,
    Outcome::NegotiationRefusal,
    Outcome::PaymentStageFailure,
    Outcome::PaymentSendFailure,
    Outcome::ClaimAndRefundSendFailure,
];

/// The refund preimage of a full watcher payload.
fn refund_preimage() -> Vec<u8> { vec![255, 128, 64, 9, 0] }

/// A successful taker record of the builder that holds `WatcherMessageSent` with both preimages after its payment, as
/// a reference taker records it (R50C item 1.2); this build does not record the event itself.
fn successful_taker_record_with_watcher_event(uuid: Uuid) -> Value {
    let mut swap = json::to_value(record(uuid, Role::Taker, "RIN", "KMD", Outcome::Success, false)).unwrap();
    let events = swap["events"].as_array_mut().unwrap();
    let paid = events
        .iter()
        .position(|saved| saved["event"]["type"] == "TakerPaymentSent")
        .expect("the record holds the payment");
    let timestamp = events[paid]["timestamp"].clone();
    events.insert(
        paid + 1,
        json!({
            "timestamp": timestamp,
            "event": { "type": "WatcherMessageSent", "data": [claim_preimage(), refund_preimage()] }
        }),
    );
    swap
}

/// Makes the real report of `swap` on a node whose price source is `price_urls`, and returns the publication (the
/// whole `swapstatus` object), its record and the node's own statistics file.
fn real_report(uuid: Uuid, role: Role, swap: &Value, price_urls: Value) -> (Value, Value, Value) {
    let mut node = TestNode::with_price_urls(price_urls);
    write_record_file(&node, uuid, swap);
    node.report_for_real(uuid);
    let report: Value = json::from_slice(&only_publication(node.published(), uuid)).unwrap();
    let stats = stats_file(&node, uuid, role);
    let written = read_record_file(&node, uuid);
    (report, stats, written)
}

/// The event types of chapter 44 R44.8A.3 (maker) and R44.8A.4 (taker).
const MAKER_TYPES: [&str; 27] = [
    "Started",
    "StartFailed",
    "Negotiated",
    "NegotiateFailed",
    "MakerPaymentInstructionsReceived",
    "TakerFeeValidated",
    "TakerFeeValidateFailed",
    "MakerPaymentSent",
    "MakerPaymentTransactionFailed",
    "MakerPaymentDataSendFailed",
    "MakerPaymentWaitConfirmFailed",
    "TakerPaymentReceived",
    "TakerPaymentWaitConfirmStarted",
    "TakerPaymentValidatedAndConfirmed",
    "TakerPaymentValidateFailed",
    "TakerPaymentWaitConfirmFailed",
    "TakerPaymentSpent",
    "TakerPaymentSpendFailed",
    "TakerPaymentSpendConfirmStarted",
    "TakerPaymentSpendConfirmed",
    "TakerPaymentSpendConfirmFailed",
    "MakerPaymentWaitRefundStarted",
    "MakerPaymentRefundStarted",
    "MakerPaymentRefunded",
    "MakerPaymentRefundFailed",
    "MakerPaymentRefundFinished",
    "Finished",
];
const TAKER_TYPES: [&str; 31] = [
    "Started",
    "StartFailed",
    "Negotiated",
    "NegotiateFailed",
    "TakerFeeSent",
    "TakerFeeSendFailed",
    "TakerPaymentInstructionsReceived",
    "MakerPaymentReceived",
    "MakerPaymentWaitConfirmStarted",
    "MakerPaymentValidatedAndConfirmed",
    "MakerPaymentValidateFailed",
    "MakerPaymentWaitConfirmFailed",
    "TakerPaymentSent",
    "WatcherMessageSent",
    "TakerPaymentTransactionFailed",
    "TakerPaymentDataSendFailed",
    "TakerPaymentWaitConfirmFailed",
    "TakerPaymentSpent",
    "TakerPaymentWaitForSpendFailed",
    "MakerPaymentSpent",
    "MakerPaymentSpendConfirmed",
    "MakerPaymentSpendConfirmFailed",
    "MakerPaymentSpentByWatcher",
    "MakerPaymentSpendFailed",
    "TakerPaymentWaitRefundStarted",
    "TakerPaymentRefundStarted",
    "TakerPaymentRefunded",
    "TakerPaymentRefundFailed",
    "TakerPaymentRefundFinished",
    "TakerPaymentRefundedByWatcher",
    "Finished",
];

/// What the strict decode of R50D item 2 needs of one role. The lists of types without payload, of transaction
/// payloads and of the members of the negotiation payloads follow this codebase's event types; the members of the start
/// events are those that R50D item 2.3 names.
struct RoleShape {
    types: &'static [&'static str],
    without_payload: &'static [&'static str],
    start: &'static [&'static str],
    negotiated: &'static [&'static str],
    transaction: &'static [&'static str],
    refunded: &'static str,
}

const MAKER_SHAPE: RoleShape = RoleShape {
    types: &MAKER_TYPES,
    without_payload: &[
        "TakerPaymentWaitConfirmStarted",
        "TakerPaymentValidatedAndConfirmed",
        "TakerPaymentSpendConfirmStarted",
        "TakerPaymentSpendConfirmed",
        "MakerPaymentRefundStarted",
        "MakerPaymentRefundFinished",
        "Finished",
    ],
    start: &[
        "taker_coin",
        "maker_coin",
        "taker",
        "secret",
        "my_persistent_pub",
        "lock_duration",
        "maker_amount",
        "taker_amount",
        "maker_payment_confirmations",
        "taker_payment_confirmations",
        "maker_payment_lock",
        "uuid",
        "started_at",
        "maker_coin_start_block",
        "taker_coin_start_block",
    ],
    negotiated: &["taker_payment_locktime", "taker_pubkey"],
    transaction: &[
        "TakerFeeValidated",
        "MakerPaymentSent",
        "TakerPaymentReceived",
        "TakerPaymentSpent",
        "MakerPaymentRefunded",
    ],
    refunded: "MakerPaymentRefunded",
};

const TAKER_SHAPE: RoleShape = RoleShape {
    types: &TAKER_TYPES,
    without_payload: &[
        "MakerPaymentWaitConfirmStarted",
        "MakerPaymentValidatedAndConfirmed",
        "MakerPaymentSpendConfirmed",
        "TakerPaymentRefundStarted",
        "TakerPaymentRefundFinished",
        "Finished",
    ],
    start: &[
        "taker_coin",
        "maker_coin",
        "maker",
        "my_persistent_pub",
        "lock_duration",
        "maker_amount",
        "taker_amount",
        "maker_payment_confirmations",
        "taker_payment_confirmations",
        "taker_payment_lock",
        "uuid",
        "started_at",
        "maker_payment_wait",
        "maker_coin_start_block",
        "taker_coin_start_block",
    ],
    negotiated: &["maker_payment_locktime", "maker_pubkey", "secret_hash"],
    transaction: &[
        "TakerFeeSent",
        "MakerPaymentReceived",
        "TakerPaymentSent",
        "MakerPaymentSpent",
        "MakerPaymentSpentByWatcher",
        "TakerPaymentRefunded",
        "TakerPaymentRefundedByWatcher",
    ],
    refunded: "TakerPaymentRefunded",
};

/// Whether `payload` is an object that holds every one of `members` with a value other than `null`.
fn holds_members(payload: Option<&Value>, members: &[&str]) -> bool {
    payload.and_then(Value::as_object).is_some_and(|object| {
        members
            .iter()
            .all(|member| object.get(*member).is_some_and(|value| !value.is_null()))
    })
}

/// Whether `value` is a JSON array of integers from 0 to 255.
fn is_byte_array(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|bytes| bytes.iter().all(|byte| byte.as_u64().is_some_and(|byte| byte <= 255)))
}

/// The problems that the strict decode of CRD ch.51 R50D item 2 finds in the report `payload` (the whole `swapstatus`
/// object), each a fixed text without a value: an empty list is a report every reference receiver decodes.
fn strict_decode_problems(payload: &Value) -> Vec<&'static str> {
    let mut problems = vec![];
    let data = &payload["data"];
    let shape = match data["type"].as_str() {
        Some("Maker") => &MAKER_SHAPE,
        Some("Taker") => &TAKER_SHAPE,
        _ => return vec!["the record type"],
    };
    if !holds_members(Some(data), &["uuid", "events", "success_events", "error_events"]) {
        problems.push("a record member");
    }
    let no_events = vec![];
    for saved in data["events"].as_array().unwrap_or(&no_events) {
        if !holds_members(Some(saved), &["timestamp", "event"]) {
            problems.push("an event envelope member");
            continue;
        }
        let event = &saved["event"];
        let Some(name) = event["type"].as_str() else {
            problems.push("an event without type");
            continue;
        };
        if !shape.types.contains(&name) {
            problems.push("an event type outside the vocabulary");
        }
        let payload = event.get("data").filter(|data| !data.is_null());
        if shape.without_payload.contains(&name) && payload.is_some() {
            problems.push("a payload on a type without payload");
        }
        if name == "Started" && !holds_members(payload, shape.start) {
            problems.push("a start-event member");
        }
        if name == "Negotiated" && !holds_members(payload, shape.negotiated) {
            problems.push("a negotiation member");
        }
        let refunded_without_transaction = name == shape.refunded && payload.is_none();
        if shape.transaction.contains(&name)
            && !refunded_without_transaction
            && !holds_members(payload, &["tx_hex", "tx_hash"])
        {
            problems.push("a transaction member");
        }
        if name.contains("Failed") && !holds_members(payload, &["error"]) {
            problems.push("a failure without error");
        }
        if name.ends_with("WaitRefundStarted") && !holds_members(payload, &["wait_until"]) {
            problems.push("a refund wait without deadline");
        }
        if data["type"] == "Taker" && name == "TakerPaymentSpent" {
            let spent = holds_members(payload, &["transaction", "secret"])
                && holds_members(payload.map(|payload| &payload["transaction"]), &["tx_hex", "tx_hash"]);
            if !spent {
                problems.push("a spend-observed member");
            }
        }
        if name == "WatcherMessageSent" {
            let two_slots = payload.and_then(Value::as_array).is_some_and(|slots| {
                slots.len() == 2 && slots.iter().all(|slot| slot.is_null() || is_byte_array(slot))
            });
            if !two_slots {
                problems.push("a watcher payload of another shape");
            }
        }
    }
    problems
}

/// A reference-form report of `swap` as a publishing node sends it: the record after the redaction of item 3.
fn reference_report(swap: &Value, role: Role) -> Value {
    json!({ "method": "swapstatus", "data": report_form(swap, role, false) })
}

/// `payload` with a member unknown to the receiver at each level that R50D item 1.1 names: beside `method` and
/// `data`, in the record, in each event envelope, in each `event` object and in each payload object.
fn with_unknown_members(payload: &Value) -> Value {
    let mut payload = payload.clone();
    payload["unknown_outer"] = json!(1);
    payload["data"]["unknown_record"] = json!("member");
    for saved in payload["data"]["events"].as_array_mut().unwrap() {
        saved["unknown_envelope"] = json!(true);
        saved["event"]["unknown_event"] = json!([1, 2]);
        if let Some(object) = saved["event"]["data"].as_object_mut() {
            object.insert("unknown_payload".into(), json!({ "inner": 1 }));
        }
    }
    payload
}

/// T90 item 1: a successful taker swap whose record holds `WatcherMessageSent`: the report carries both price keys as
/// the decimal strings of the completion prices and the event with its two preimages as arrays of byte values, and
/// the start-event redaction is that of T27.
#[test]
fn t51_90_1_a_successful_taker_report_carries_the_prices_and_the_watcher_payload() {
    let uuid = Uuid::new_v4();
    let (source, _) = serve(OK, price_response());
    let swap = successful_taker_record_with_watcher_event(uuid);
    let (report, stats, written) = real_report(uuid, Role::Taker, &swap, json!([source]));

    let published = &report["data"];
    assert!(
        *published == report_form(&written, Role::Taker, false),
        "the record after the redaction of T27 only"
    );
    assert!(*published == stats, "the statistics file holds the published record");
    assert!(
        published.get("maker_coin_usd_price") == Some(&json!("0.02"))
            && published.get("taker_coin_usd_price") == Some(&json!("0.25")),
        "the completion prices"
    );
    assert!(
        find_event(published, "WatcherMessageSent")["data"] == json!([claim_preimage(), refund_preimage()]),
        "the two preimages as recorded"
    );
    assert!(holds_no_private_key(published), "no private key");
}

/// T90 item 2: a successful maker swap: both price keys with the completion prices, and no `WatcherMessageSent`.
#[test]
fn t51_90_2_a_successful_maker_report_carries_the_prices_and_no_watcher_event() {
    let uuid = Uuid::new_v4();
    let (source, _) = serve(OK, price_response());
    let swap = json::to_value(record(uuid, Role::Maker, "RIN", "KMD", Outcome::Success, false)).unwrap();
    let (report, _, _) = real_report(uuid, Role::Maker, &swap, json!([source]));

    let published = &report["data"];
    assert!(
        published.get("maker_coin_usd_price") == Some(&json!("0.02"))
            && published.get("taker_coin_usd_price") == Some(&json!("0.25")),
        "the completion prices"
    );
    let events = published["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .all(|saved| saved["event"]["type"] != "WatcherMessageSent"),
        "no watcher event"
    );
}

/// T90 item 3: a failed swap of either role, and a successful one whose completion fetch yields no rate, report both
/// price keys with `null`.
#[test]
fn t51_90_3_a_failed_or_unpriced_report_carries_both_price_keys_as_null() {
    for role in [Role::Maker, Role::Taker] {
        for outcome in ALL_OUTCOMES {
            let uuid = Uuid::new_v4();
            let swap = json::to_value(record(uuid, role, "RIN", "KMD", outcome, false)).unwrap();
            let (report, stats, _) = real_report(uuid, role, &swap, json!([dead_url()]));
            for (copy, what) in [(&report["data"], "the publication"), (&stats, "the statistics file")] {
                assert!(
                    copy.get("maker_coin_usd_price") == Some(&Value::Null)
                        && copy.get("taker_coin_usd_price") == Some(&Value::Null),
                    "{what}: both price keys null"
                );
            }
        }
    }
}

/// T90 item 4: every captured report decodes under the strict rules of R50D item 2: each event type is in the role's
/// vocabulary, every member that may not be `null` is present, no type without payload has a non-null `data`, and the
/// watcher payload has the two-slot form.
#[test]
fn t51_90_4_every_captured_report_decodes_under_the_strict_rules() {
    let mut reports = vec![];
    for role in [Role::Maker, Role::Taker] {
        for outcome in ALL_OUTCOMES {
            let uuid = Uuid::new_v4();
            let swap = json::to_value(record(uuid, role, "RIN", "KMD", outcome, false)).unwrap();
            reports.push(real_report(uuid, role, &swap, json!([dead_url()])).0);
        }
        let uuid = Uuid::new_v4();
        let refunded = match role {
            Role::Maker => with_finished(&reference_maker_record(uuid)),
            Role::Taker => with_finished(&reference_taker_record(uuid)),
        };
        reports.push(real_report(uuid, role, &refunded, json!([dead_url()])).0);
    }
    let uuid = Uuid::new_v4();
    let (source, _) = serve(OK, price_response());
    let swap = successful_taker_record_with_watcher_event(uuid);
    reports.push(real_report(uuid, Role::Taker, &swap, json!([source])).0);
    let uuid = Uuid::new_v4();
    let mut without_payload = with_finished(&reference_taker_record(uuid));
    for saved in without_payload["events"].as_array_mut().unwrap() {
        if saved["event"]["type"] == "WatcherMessageSent" {
            saved["event"].as_object_mut().unwrap().remove("data");
        }
    }
    reports.push(real_report(uuid, Role::Taker, &without_payload, json!([dead_url()])).0);

    for report in reports.iter() {
        assert!(
            strict_decode_problems(report).is_empty(),
            "the report decodes under the strict rules"
        );
    }
    let mut refused = reports[reports.len() - 1].clone();
    for saved in refused["data"]["events"].as_array_mut().unwrap() {
        if saved["event"]["type"] == "WatcherMessageSent" {
            saved["event"].as_object_mut().unwrap().remove("data");
        }
    }
    assert!(
        !strict_decode_problems(&refused).is_empty(),
        "the check refuses a watcher event without data"
    );
}

/// T90 item 5: a received reference-form report with both prices and the watcher payload, plus a member unknown to
/// the receiver at each level, is stored as the receiver's own re-encoding, without the unknown members. With a
/// receive-time fetch that yields a rate, the stored prices are the fetched ones; with one that yields none, they are
/// the prices the report carried, in the statistics file and in the two price columns; a report that carried none is
/// stored without prices (R50D item 4).
#[test]
fn t51_90_5_a_received_reference_report_is_stored_with_the_right_prices() {
    for role in [Role::Maker, Role::Taker] {
        for rate in [true, false] {
            for carried in [Some(("9.99", "1.5")), None] {
                let uuid = Uuid::new_v4();
                let mut swap = match role {
                    Role::Maker => with_finished(&reference_maker_record(uuid)),
                    Role::Taker => with_finished(&reference_taker_record(uuid)),
                };
                let members = swap.as_object_mut().unwrap();
                members.remove("maker_coin_usd_price");
                members.remove("taker_coin_usd_price");
                if let Some((maker_price, taker_price)) = carried {
                    members.insert("maker_coin_usd_price".into(), json!(maker_price));
                    members.insert("taker_coin_usd_price".into(), json!(taker_price));
                }
                let plain = reference_report(&swap, role);
                let mut sent = with_unknown_members(&plain);
                if carried.is_none() {
                    let record = sent["data"].as_object_mut().unwrap();
                    record.remove("maker_coin_usd_price");
                    record.remove("taker_coin_usd_price");
                }

                let receiver = if rate {
                    let (source, _) = serve(OK, price_response());
                    TestNode::with_price_urls(json!([source]))
                } else {
                    TestNode::with_price_urls(json!([dead_url()]))
                };
                let status: SwapStatus = json::from_slice(&json::to_vec(&sent).unwrap()).unwrap();
                block_on(save_stats_swap(&receiver.ctx, status.data)).unwrap();

                let stored = stats_file(&receiver, uuid, role);
                let expected = match (rate, carried) {
                    (true, _) => Some(("0.02", "0.25")),
                    (false, carried) => carried,
                };
                match expected {
                    Some((maker_price, taker_price)) => assert!(
                        stored.get("maker_coin_usd_price") == Some(&json!(maker_price))
                            && stored.get("taker_coin_usd_price") == Some(&json!(taker_price)),
                        "the stored prices"
                    ),
                    None => assert!(
                        stored.get("maker_coin_usd_price").is_none() && stored.get("taker_coin_usd_price").is_none(),
                        "a report without prices is stored without prices"
                    ),
                }
                assert!(
                    without_prices(&stored) == without_prices(&plain["data"]),
                    "the record is stored as its own re-encoding"
                );
                assert!(
                    !json::to_string(&stored).unwrap().contains("unknown_"),
                    "no unknown member is kept"
                );
                if let Role::Taker = role {
                    assert!(
                        find_event(&stored, "WatcherMessageSent")["data"] == json!([claim_preimage(), null]),
                        "the payload is stored as received"
                    );
                }
                let (_, _, maker_column, taker_column) = receiver.stats_row(uuid);
                let (maker_expected, taker_expected) = expected.unwrap_or(("", ""));
                assert!(
                    maker_column.as_deref() == Some(maker_expected) && taker_column.as_deref() == Some(taker_expected),
                    "the price columns"
                );
            }
        }
    }
}

/// CRD ch.51 R50D item 4 and the status note of 2026-12-22 after §51.10A, item 5: a carried price fills a column only
/// when it is a plain decimal number: digits with at most one decimal point and digits on both sides of it. Every
/// form of the node's own price strings passes; those forms are plain digits with an optional fractional part.
#[test]
fn t51_90_a_column_price_reads_as_a_non_negative_decimal() {
    use common::mm_number::{BigRational, MmNumber};

    let ten_to_30 = || {
        format!("1{}", "0".repeat(30))
            .parse::<common::mm_number::BigInt>()
            .unwrap()
    };
    let own_forms = [
        MmNumber::from(25u64).to_string(),
        MmNumber::from(BigRational::new(1.into(), 50.into())).to_string(),
        MmNumber::from(BigRational::new(1.into(), 3.into())).to_string(),
        MmNumber::from(BigRational::new(1.into(), ten_to_30())).to_string(),
        MmNumber::from(BigRational::from_integer(ten_to_30())).to_string(),
    ];
    for own in own_forms.iter() {
        assert!(
            !own.contains(['e', 'E', '+', '-', ' ']),
            "the node's own price string is plain digits with an optional fraction"
        );
        assert!(is_column_price(own), "the node's own price string passes");
    }
    for text in ["0", "1.25", "0.000001", "00012.5000"] {
        assert!(is_column_price(text), "a plain decimal passes");
    }
    let failing = [
        "1e-5",
        "2.5E3",
        "1e9999",
        "1E-9999",
        "1e+5",
        "1.5e-9223372036854775807",
        "1e-9223372036854775808",
        "1e99999",
        "1e",
        "1e+",
        "1e5e5",
        "1e-5.0",
        "-1",
        "-0.5",
        "+1",
        "-1e5",
        " 1",
        "1 ",
        "1 .5",
        "1.",
        ".5",
        ".",
        "1.2.3",
        "",
        "1_0",
        "abc",
        "NaN",
        "inf",
    ];
    for text in failing {
        assert!(!is_column_price(text), "a text that is not a plain decimal fails");
    }
}

/// The node's own writer (CRD ch.51 R50C item 1.1, R50D item 4): a successful swap whose completion prices are a very
/// small and a very large value, as the price service yields them, writes both as plain decimals into its saved
/// record, its published report and its statistics copy: each passes [`is_column_price`], holds no exponent and reads
/// back as the same value.
#[test]
fn t51_90_the_own_writer_writes_a_tiny_and_a_huge_price_as_plain_decimals() {
    const TINY: &str = "0.00000001234";
    const HUGE: &str = "123456789012345678901234567890.5";
    let response = price_document(&[
        ("RIN", TINY, "livecoinwatch", 1_794_066_000),
        ("KMD", HUGE, "coingecko", 1_794_066_000),
    ]);
    for role in [Role::Maker, Role::Taker] {
        let (source, _) = serve(OK, response.clone());
        let mut node = TestNode::with_price_urls(json!([source]));
        let uuid = Uuid::new_v4();
        node.store_own_record(&record(uuid, role, "RIN", "KMD", Outcome::Success, false));

        node.report_for_real(uuid);

        let written = read_record_file(&node, uuid);
        let (published, stats) = report_and_stats(&mut node, uuid, role);
        for (copy, what) in [
            (&written, "the saved record"),
            (&published, "the publication"),
            (&stats, "the statistics file"),
        ] {
            for (member, expected) in [("maker_coin_usd_price", TINY), ("taker_coin_usd_price", HUGE)] {
                let Some(text) = copy.get(member).and_then(Value::as_str) else {
                    panic!("{what}: the price member is a string");
                };
                assert!(is_column_price(text), "{what}: the price is a plain decimal");
                assert!(!text.contains(['e', 'E']), "{what}: the price holds no exponent");
                assert!(
                    text.parse::<BigDecimal>().unwrap() == expected.parse::<BigDecimal>().unwrap(),
                    "{what}: the price reads back as the same value"
                );
            }
        }
    }
}

/// CRD ch.51 R50D item 4 and the status note of 2026-12-22 after §51.10A, item 5: with no rate of the receiver's
/// own, a carried price fills its column only when it is a plain decimal number; a failing price
/// leaves its column empty, the other column is still filled, and the statistics file keeps both carried members
/// as received.
#[test]
fn t51_90_a_received_price_that_is_not_a_non_negative_decimal_fills_no_column() {
    let cases = [
        (json!("-1"), json!("2.5"), "", "2.5"),
        (json!("2.5"), json!("-1"), "2.5", ""),
        (json!(3), json!("0.5"), "", "0.5"),
        (json!("abc"), json!(" 1"), "", ""),
    ];
    for role in [Role::Maker, Role::Taker] {
        for (maker_price, taker_price, maker_column_expected, taker_column_expected) in cases.iter() {
            let uuid = Uuid::new_v4();
            let mut swap = match role {
                Role::Maker => with_finished(&reference_maker_record(uuid)),
                Role::Taker => with_finished(&reference_taker_record(uuid)),
            };
            let members = swap.as_object_mut().unwrap();
            members.insert("maker_coin_usd_price".into(), maker_price.clone());
            members.insert("taker_coin_usd_price".into(), taker_price.clone());
            let sent = reference_report(&swap, role);

            let receiver = TestNode::with_price_urls(json!([dead_url()]));
            let status: SwapStatus = json::from_slice(&json::to_vec(&sent).unwrap()).unwrap();
            block_on(save_stats_swap(&receiver.ctx, status.data)).unwrap();

            let stored = stats_file(&receiver, uuid, role);
            assert!(
                stored.get("maker_coin_usd_price") == Some(maker_price)
                    && stored.get("taker_coin_usd_price") == Some(taker_price),
                "the statistics file keeps both carried prices as received"
            );
            let (_, _, maker_column, taker_column) = receiver.stats_row(uuid);
            assert!(
                maker_column.as_deref() == Some(*maker_column_expected)
                    && taker_column.as_deref() == Some(*taker_column_expected),
                "only a plain decimal fills its price column"
            );
        }
    }
}

/// CRD ch.51 R50C item 3: when the node cannot write its own statistics file, it does not publish the report.
#[test]
fn t51_90_no_report_is_published_when_the_own_statistics_file_cannot_be_written() {
    for role in [Role::Maker, Role::Taker] {
        let mut node = TestNode::with_price_urls(json!([dead_url()]));
        let uuid = Uuid::new_v4();
        node.store_own_record(&record(uuid, role, "RIN", "KMD", Outcome::NegotiationRefusal, false));
        let stats_path = match role {
            Role::Maker => crate::mm2::lp_swap::maker_swap::stats_maker_swap_file_path(&node.ctx, &uuid),
            Role::Taker => crate::mm2::lp_swap::taker_swap::stats_taker_swap_file_path(&node.ctx, &uuid),
        };
        // A folder where the file goes makes its write fail.
        std::fs::create_dir_all(stats_path.join("occupied")).unwrap();

        assert!(
            block_on(broadcast_my_swap_status(&node.ctx, uuid)).is_err(),
            "the report fails"
        );
        assert!(node.published().is_empty(), "nothing is published");
    }
}

/// CRD ch.51 R50C item 3: a failure inside the table fill does not stop the publication.
#[test]
fn t51_90_a_failed_table_fill_does_not_stop_the_publication() {
    let mut node = TestNode::with_price_urls(json!([dead_url()]));
    let uuid = Uuid::new_v4();
    node.store_own_record(&record(
        uuid,
        Role::Taker,
        "RIN",
        "KMD",
        Outcome::NegotiationRefusal,
        false,
    ));
    node.ctx
        .sqlite_connection()
        .execute("DROP TABLE stats_swaps", [])
        .unwrap();

    node.report_for_real(uuid);
    only_publication(node.published(), uuid);
    stats_file(&node, uuid, Role::Taker);
}
