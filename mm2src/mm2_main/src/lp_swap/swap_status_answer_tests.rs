//! The RPC answers that return a legacy swap record return it redacted (CRD ch.51 §51.6I (status note of
//! 2026-12-07); the set of fields is CRD ch.51 R50A item 3): `my_swap_status`, `my_recent_swaps` and `active_swaps`
//! with `include_status`, in the legacy form and in the versioned form.
//!
//! Every test calls the real handler on a node that holds the record, for a maker record and a taker record, with
//! and without the per-swap peer-to-peer key, and checks that
//! * the serialized answer holds none of the stored values of the redaction set, anywhere in its text;
//! * the record in the answer is the stored record with exactly the redaction set blanked, each field in its place;
//! * the record loaded again from the node's storage is the stored one, and its file has the same bytes.
//!
//! The table of the cases holds records whose send-failure events hold the member `failed_tx` (CRD ch.51 test row
//! T68 item 4; the status notes of 2026-12-14 after R50A and in §51.6I): in the answer, the member of each of the
//! six events keeps the id and holds no bytes, and every other member of the event is the stored one.
//!
//! Every record of the table holds a signed payment outside its events; no answer has the member.
//!
//! No assertion message carries a value, a record or an answer body: the messages are fixed texts.

use super::terminal_report_tests::{failed_tx_members, record, redaction_set, send_failure_events, signed_payment,
                                   with_redaction_set_blanked, Outcome, Role, TestNode, ROLES};
use super::*;
use crate::mm2::lp_swap::maker_swap::MakerSwapEvent;
use crate::mm2::lp_swap::swap_v2_rpcs::{self, MySwapStatusError};
use crate::mm2::lp_swap::taker_swap::TakerSwapEvent;
use common::block_on;
use serde_json::{json, Value};

/// The number of events of a record whose swap still runs: the start event and the three events after it.
const RUNNING_EVENTS: usize = 4;

/// A record of `role` for RIN (maker coin) and KMD (taker coin) from the builder of the terminal-report tests. The
/// builder repeats the peer's key and the node's own persistent key in other fields of the record; here the two
/// start-event fields get values that are found nowhere else in the record, so that a search of a whole answer for
/// the value of a redacted field finds that field only.
pub(super) fn stored_record(uuid: Uuid, role: Role, outcome: Outcome, ephemeral: bool) -> SavedSwap {
    let peer_key = "b2".repeat(32).parse().unwrap();
    let own_persistent_key = format!("02{}", "c3".repeat(32)).parse().unwrap();
    let mut swap = record(uuid, role, "RIN", "KMD", outcome, ephemeral);
    match &mut swap {
        SavedSwap::Maker(maker) => {
            if let Some(MakerSwapEvent::Started(data)) = maker.events.first_mut().map(|saved| &mut saved.event) {
                data.taker = peer_key;
                data.my_persistent_pub = own_persistent_key;
            }
        },
        SavedSwap::Taker(taker) => {
            if let Some(TakerSwapEvent::Started(data)) = taker.events.first_mut().map(|saved| &mut saved.event) {
                data.maker = peer_key;
                data.my_persistent_pub = own_persistent_key;
            }
        },
    }
    swap
}

/// Cuts the record to the events of a swap that still runs: the first [`RUNNING_EVENTS`] events, or, for the record
/// whose claim send and refund send failed, every event before the last one, so that the running swap holds its
/// send-failure events.
fn keep_running_events(swap: &mut SavedSwap, outcome: Outcome) {
    let kept = |events: usize| match outcome {
        Outcome::ClaimAndRefundSendFailure => events.saturating_sub(1),
        _ => RUNNING_EVENTS,
    };
    match swap {
        SavedSwap::Maker(maker) => maker.events.truncate(kept(maker.events.len())),
        SavedSwap::Taker(taker) => taker.events.truncate(kept(taker.events.len())),
    }
}

/// An entry of the running-swap registry: `active_swaps` lists its uuid.
pub(super) struct RunningSwap {
    pub(super) uuid: Uuid,
}

impl AtomicSwap for RunningSwap {
    fn locked_amount(&self) -> Vec<LockedAmount> { Vec::new() }

    fn uuid(&self) -> &Uuid { &self.uuid }

    fn maker_coin(&self) -> &str { "RIN" }

    fn taker_coin(&self) -> &str { "KMD" }
}

/// A node that holds one legacy record, in its record storage and in its swap index.
pub(super) struct Case {
    pub(super) node: TestNode,
    pub(super) uuid: Uuid,
    role: Role,
    ephemeral: bool,
    pub(super) stored: SavedSwap,
    pub(super) stored_json: Value,
    stored_file: Vec<u8>,
}

impl Case {
    pub(super) fn new(role: Role, outcome: Outcome, ephemeral: bool, running: bool) -> Case {
        let node = TestNode::new();
        let uuid = Uuid::new_v4();
        let mut stored = stored_record(uuid, role, outcome, ephemeral);
        if running {
            keep_running_events(&mut stored, outcome);
        }
        Case::from_record(node, uuid, role, ephemeral, stored)
    }

    /// A node that holds `stored`, a record of `role` with the uuid `uuid`.
    pub(super) fn from_record(node: TestNode, uuid: Uuid, role: Role, ephemeral: bool, stored: SavedSwap) -> Case {
        node.store_own_record(&stored);
        let info = stored.get_my_info().expect("the record starts with its start event");
        block_on(insert_new_swap_to_db(
            node.ctx.clone(),
            &info.my_coin,
            &info.other_coin,
            uuid,
            info.started_at,
        ))
        .unwrap();
        let stored_json = json::to_value(&stored).unwrap();
        let stored_file = std::fs::read(my_swap_file_path(&node.ctx, &uuid)).unwrap();
        Case {
            node,
            uuid,
            role,
            ephemeral,
            stored,
            stored_json,
            stored_file,
        }
    }

    pub(super) fn ctx(&self) -> MmArc { self.node.ctx.clone() }

    /// The record that an answer carries: the stored record with exactly the redaction set blanked.
    pub(super) fn redacted_json(&self) -> Value {
        with_redaction_set_blanked(&self.stored_json, self.role, self.ephemeral)
    }

    /// The redacted record as the versioned form carries it: `swap_type` names the role and `swap_data` is the
    /// record without its `type` member.
    fn redacted_versioned_json(&self) -> Value {
        let mut swap_data = self.redacted_json();
        swap_data.as_object_mut().unwrap().remove("type");
        let swap_type = match self.role {
            Role::Maker => "MakerV1",
            Role::Taker => "TakerV1",
        };
        json!({ "swap_type": swap_type, "swap_data": swap_data })
    }

    /// The stored value of every field of the redaction set, as the text that a serialized answer would carry it in:
    /// a hex text without its quotes, a key as the compact JSON array of its bytes. Each one is set in the stored
    /// record, differs from its blank value and is found exactly once in the stored record.
    pub(super) fn stored_values_of_the_redaction_set(&self) -> Vec<String> {
        let stored_start = &self.stored_json["events"][0]["event"]["data"];
        let redacted_start = &self.redacted_json()["events"][0]["event"]["data"];
        let stored_text = self.stored_json.to_string();
        let mut values = Vec::new();
        for field in redaction_set(self.role, self.ephemeral) {
            let stored_value = &stored_start[field];
            if stored_value.is_null() {
                // A swap that signed with the node's own key stores no per-swap peer-to-peer key.
                assert!(
                    field == "p2p_privkey" && !self.ephemeral,
                    "the stored record sets every field of the redaction set"
                );
                continue;
            }
            assert!(
                stored_value != &redacted_start[field],
                "the stored value of a redacted field is not its blank value"
            );
            let text = match stored_value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            assert!(
                stored_text.matches(text.as_str()).count() == 1,
                "the stored value of a redacted field is found once in the stored record"
            );
            values.push(text);
        }
        values
    }

    /// The bytes of the member `failed_tx` of each send-failure event of the stored record, as the text that a
    /// serialized answer would carry them in. Each one is found exactly once in the stored record.
    pub(super) fn stored_bytes_of_the_failed_sends(&self) -> Vec<String> {
        let stored_text = self.stored_json.to_string();
        let mut bytes = Vec::new();
        for (name, _, tx_hex) in failed_tx_members(&self.stored_json) {
            assert!(
                send_failure_events(self.role).contains(&name.as_str()),
                "the member is in a send-failure event of the role"
            );
            assert!(
                tx_hex.len() == 80 && stored_text.matches(tx_hex.as_str()).count() == 1,
                "the bytes of a failed send are found once in the stored record"
            );
            bytes.push(tx_hex);
        }
        bytes
    }

    /// The whole text of the answer holds no stored value of the redaction set and no bytes of a failed send.
    fn assert_answer_text_is_redacted(&self, body: &str) {
        let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        let values = self.stored_values_of_the_redaction_set();
        assert!(values.len() >= 3, "the redaction set has at least three stored values");
        for value in values {
            assert!(!compact.contains(value.as_str()), "the answer carries a redacted field");
        }
        for bytes in self.stored_bytes_of_the_failed_sends() {
            assert!(
                !compact.contains(bytes.as_str()),
                "the answer carries the bytes of a failed send"
            );
        }
        assert!(
            !compact.contains("signed_payment") && !compact.contains(&hex::encode(signed_payment())),
            "the answer carries the signed payment of the record"
        );
    }

    /// The node's own stored record is the one that was stored: loaded again, and byte by byte in its file.
    pub(super) fn assert_stored_record_is_unchanged(&self) {
        let loaded = block_on(SavedSwap::load_my_swap_from_db(&self.node.ctx, self.uuid))
            .unwrap()
            .expect("the node holds the record");
        assert!(
            json::to_value(&loaded).unwrap() == self.stored_json,
            "the stored record is unchanged"
        );
        assert!(
            std::fs::read(my_swap_file_path(&self.node.ctx, &self.uuid)).unwrap() == self.stored_file,
            "the file of the stored record is unchanged"
        );
    }

    /// A legacy answer carries the record with `my_info` and `recoverable` next to its members. Both are those of
    /// the stored record, and the rest is the redacted record.
    fn assert_legacy_status(&self, status: &Value) {
        let mut record = status.clone();
        let members = record.as_object_mut().expect("the status is an object");
        let my_info = members.remove("my_info");
        let recoverable = members.remove("recoverable");
        assert!(
            my_info == Some(json::to_value(self.stored.get_my_info()).unwrap()),
            "my_info is that of the stored record"
        );
        assert!(
            recoverable == Some(json!(self.stored.is_recoverable())),
            "recoverable is that of the stored record"
        );
        assert!(
            record == self.redacted_json(),
            "the answer carries the stored record with exactly the redaction set blanked"
        );
    }
}

/// The outcomes of the records of the table: see [`for_each_case`].
fn outcomes_of_the_table(running: bool) -> &'static [Outcome] {
    if running {
        &[Outcome::Success, Outcome::ClaimAndRefundSendFailure]
    } else {
        &[
            Outcome::Success,
            Outcome::PaymentStageFailure,
            Outcome::PaymentSendFailure,
            Outcome::ClaimAndRefundSendFailure,
        ]
    }
}

/// Runs `check` on a node for every role, with and without the per-swap peer-to-peer key. A finished record is
/// checked for a successful swap, for a swap that failed at the payment stage, for a swap whose payment send failed
/// and for a swap whose claim send and refund send failed; the last two hold the member `failed_tx` in the three
/// send-failure events of the role. With `running`, the record is that of a swap in progress (a successful course,
/// and a course whose claim send and refund send failed) and the swap is in the running-swap registry while `check`
/// runs.
fn for_each_case(running: bool, check: impl Fn(&Case)) {
    let outcomes = outcomes_of_the_table(running);
    for role in ROLES {
        for ephemeral in [true, false] {
            for outcome in outcomes {
                let case = Case::new(role, *outcome, ephemeral, running);
                let _running_swap = running.then(|| {
                    let swaps_ctx = SwapsContext::from_ctx(&case.node.ctx).unwrap();
                    swaps_ctx.register_running_swap(Arc::new(RunningSwap { uuid: case.uuid }))
                });
                check(&case);
                case.assert_stored_record_is_unchanged();
            }
        }
    }
}

/// T68 item 4, the table of the answers: the finished records of the table hold each of the six send-failure events
/// with the member, and the running records hold the claim and the refund events of each role with it. In the
/// record that an answer is compared with, the member of each such event keeps the id of the stored record and
/// holds no bytes.
#[test]
fn the_table_of_the_answers_holds_each_send_failure_event_with_the_member() {
    for running in [false, true] {
        let mut seen = Vec::new();
        for role in ROLES {
            for outcome in outcomes_of_the_table(running) {
                let case = Case::new(role, *outcome, false, running);
                let stored = failed_tx_members(&case.stored_json);
                let redacted = failed_tx_members(&case.redacted_json());
                assert!(
                    stored.len() == redacted.len() && case.stored_bytes_of_the_failed_sends().len() == stored.len(),
                    "the record of an answer holds the member in each event that the stored record holds it in"
                );
                for (stored, redacted) in stored.iter().zip(&redacted) {
                    assert!(
                        stored.0 == redacted.0 && stored.1 == redacted.1 && stored.1.len() == 64,
                        "the record of an answer keeps the id of the member in its event"
                    );
                    assert!(
                        stored.2.len() == 80 && redacted.2.is_empty(),
                        "the record of an answer holds no bytes of a failed send"
                    );
                    seen.push(stored.0.clone());
                }
            }
        }
        seen.sort();
        let mut expected: Vec<&str> = ROLES
            .into_iter()
            .flat_map(|role| {
                let names = send_failure_events(role);
                // A running record of the table holds the claim and the refund events.
                let first = if running { 1 } else { 0 };
                names[first..].to_vec()
            })
            .collect();
        expected.sort();
        assert!(
            seen == expected,
            "the table holds each send-failure event with the member"
        );
    }
}

/// The body of a legacy answer, as text.
pub(super) fn legacy_body(answer: Result<Response<Vec<u8>>, String>) -> String {
    let Ok(answer) = answer else {
        panic!("the legacy handler answers");
    };
    String::from_utf8(answer.into_body()).unwrap_or_else(|_| panic!("the answer is UTF-8"))
}

/// The body of a versioned answer, as text: the serialized result of the handler.
fn versioned_body<T: Serialize, E>(answer: Result<T, E>) -> String {
    let Ok(answer) = answer else {
        panic!("the versioned handler answers");
    };
    json::to_string(&answer).unwrap()
}

pub(super) fn parsed(body: &str) -> Value { json::from_str(body).unwrap_or_else(|_| panic!("the answer is JSON")) }

/// The only element of a list of an answer.
fn only<'a>(list: &'a Value, what: &str) -> &'a Value {
    let list = list.as_array().unwrap_or_else(|| panic!("{what}: a list"));
    assert!(list.len() == 1, "{what}: one element");
    &list[0]
}

/// The only member of a map of an answer, which is keyed by `uuid`.
fn only_status(statuses: &Value, uuid: Uuid) -> &Value {
    let statuses = statuses.as_object().expect("the statuses are an object");
    assert!(statuses.len() == 1, "the statuses hold one swap");
    statuses.get(&uuid.to_string()).expect("the status of the running swap")
}

// ---------------------------------------------------------------------------------------------------------
// The legacy form
// ---------------------------------------------------------------------------------------------------------

#[test]
fn legacy_my_swap_status_answers_the_redacted_record() {
    for_each_case(false, |case| {
        let request = json!({ "params": { "uuid": case.uuid } });
        let body = legacy_body(block_on(my_swap_status(case.ctx(), request)));

        case.assert_answer_text_is_redacted(&body);
        let answer = parsed(&body);
        assert!(
            answer.as_object().map(|members| members.len()) == Some(1),
            "the answer has the member result only"
        );
        case.assert_legacy_status(&answer["result"]);
    });
}

#[test]
fn legacy_my_recent_swaps_answers_the_redacted_records() {
    for_each_case(false, |case| {
        let body = legacy_body(block_on(my_recent_swaps_rpc(case.ctx(), json!({}))));

        case.assert_answer_text_is_redacted(&body);
        let answer = parsed(&body);
        assert!(answer["result"]["total"] == 1, "the list counts the stored swap");
        assert!(answer["result"]["found_records"] == 1, "the list found the stored swap");
        case.assert_legacy_status(only(&answer["result"]["swaps"], "swaps"));
    });
}

#[test]
fn legacy_active_swaps_with_status_answers_the_redacted_record() {
    for_each_case(true, |case| {
        let request = json!({ "include_status": true });
        let body = legacy_body(block_on(active_swaps_rpc(case.ctx(), request)));

        case.assert_answer_text_is_redacted(&body);
        let answer = parsed(&body);
        assert!(
            only(&answer["uuids"], "uuids") == &json!(case.uuid),
            "the running swap is listed"
        );
        assert!(
            only_status(&answer["statuses"], case.uuid) == &case.redacted_json(),
            "the answer carries the stored record with exactly the redaction set blanked"
        );
    });
}

// ---------------------------------------------------------------------------------------------------------
// The versioned form
// ---------------------------------------------------------------------------------------------------------

#[test]
fn versioned_my_swap_status_answers_the_redacted_record() {
    for_each_case(false, |case| {
        let request = json::from_value(json!({ "uuid": case.uuid })).unwrap();
        let body = versioned_body(block_on(swap_v2_rpcs::my_swap_status_rpc(case.ctx(), request)));

        case.assert_answer_text_is_redacted(&body);
        assert!(
            parsed(&body) == case.redacted_versioned_json(),
            "the answer carries the stored record with exactly the redaction set blanked"
        );
    });
}

#[test]
fn versioned_my_recent_swaps_answers_the_redacted_records() {
    for_each_case(false, |case| {
        let request = json::from_value(json!({})).unwrap();
        let body = versioned_body(block_on(swap_v2_rpcs::my_recent_swaps_rpc(case.ctx(), request)));

        case.assert_answer_text_is_redacted(&body);
        let answer = parsed(&body);
        assert!(answer["total"] == 1, "the list counts the stored swap");
        assert!(answer["found_records"] == 1, "the list found the stored swap");
        assert!(
            only(&answer["swaps"], "swaps") == &case.redacted_versioned_json(),
            "the answer carries the stored record with exactly the redaction set blanked"
        );
    });
}

#[test]
fn versioned_active_swaps_with_status_answers_the_redacted_record() {
    for_each_case(true, |case| {
        let request = json::from_value(json!({ "include_status": true })).unwrap();
        let body = versioned_body(block_on(swap_v2_rpcs::active_swaps_rpc(case.ctx(), request)));

        case.assert_answer_text_is_redacted(&body);
        let answer = parsed(&body);
        assert!(
            only(&answer["uuids"], "uuids") == &json!(case.uuid),
            "the running swap is listed"
        );
        assert!(
            only_status(&answer["statuses"], case.uuid) == &case.redacted_versioned_json(),
            "the answer carries the stored record with exactly the redaction set blanked"
        );
    });
}

// ---------------------------------------------------------------------------------------------------------
// The typed list inside the node, and the refusals
// ---------------------------------------------------------------------------------------------------------

/// The typed `my_recent_swaps` gives its caller inside the node (the simple market maker) the redacted records. What
/// that caller reads of a record is what the stored record gives: whether the swap finished with success, and
/// `my_info`.
#[test]
fn typed_my_recent_swaps_gives_the_redacted_records_with_the_stored_outcome_and_amounts() {
    for_each_case(false, |case| {
        let request = json::from_value(json!({})).unwrap();
        let Ok(answer) = block_on(my_recent_swaps(case.ctx(), request)) else {
            panic!("the typed list answers");
        };

        assert!(answer.swaps.len() == 1, "the list holds the stored swap");
        let swap = &answer.swaps[0];
        assert!(
            json::to_value(swap).unwrap() == case.redacted_json(),
            "the list carries the stored record with exactly the redaction set blanked"
        );
        assert!(
            swap.is_finished_and_success() == case.stored.is_finished_and_success(),
            "the outcome is that of the stored record"
        );
        assert!(
            json::to_value(swap.get_my_info()).unwrap() == json::to_value(case.stored.get_my_info()).unwrap(),
            "my_info is that of the stored record"
        );
    });
}

/// A swap that the node has no record of is refused as before, in both forms.
#[test]
fn a_swap_without_a_record_is_refused_as_before() {
    let node = TestNode::new();
    let uuid = Uuid::new_v4();

    let legacy = block_on(my_swap_status(node.ctx.clone(), json!({ "params": { "uuid": uuid } })));
    assert!(
        legacy.err().as_deref() == Some("swap data is not found"),
        "the legacy refusal text"
    );

    let request = json::from_value(json!({ "uuid": uuid })).unwrap();
    let Err(versioned) = block_on(swap_v2_rpcs::my_swap_status_rpc(node.ctx.clone(), request)) else {
        panic!("the versioned form refuses an unknown swap");
    };
    assert!(
        matches!(versioned.get_inner(), MySwapStatusError::NoSwapWithUuid(refused) if *refused == uuid),
        "the versioned refusal names the swap"
    );
}
