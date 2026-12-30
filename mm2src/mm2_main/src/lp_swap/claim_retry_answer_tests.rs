//! The member `claim_retry` of a taker record in the answers of the node's own RPC calls and in the swap-status report
//! to the network: every answer that carries the record shows it, the report does not hold it.

use super::swap_status_answer_tests::{legacy_body, parsed, stored_record, Case, RunningSwap};
use super::terminal_report_tests::{Outcome, Role, TestNode, ROLES};
use super::*;
use crate::mm2::lp_swap::claim_retry::ClaimRetry;
use crate::mm2::lp_swap::{swap_recovery_status, swap_v2_rpcs};
use common::block_on;
use serde_json::{json, Value};

fn retry() -> ClaimRetry {
    ClaimRetry {
        attempts: 5,
        first_failed_at: 1_700_000_000,
        last_tried_at: 1_700_000_500,
        next_try_at: 1_700_000_800,
        last_error: "every asked node refused the transaction".to_owned(),
    }
}

/// A node whose running swap holds the state of its tries.
fn case_with_tries() -> Case {
    let uuid = Uuid::new_v4();
    let mut stored = stored_record(uuid, Role::Taker, Outcome::ClaimAndRefundSendFailure, false);
    if let SavedSwap::Taker(taker) = &mut stored {
        // Up to the maker's spend of the taker payment.
        taker.events.truncate(8);
        taker.claim_retry = Some(retry());
    }
    Case::from_record(TestNode::new(), uuid, Role::Taker, false, stored)
}

#[test]
fn every_answer_that_carries_the_record_shows_the_tries() {
    let case = case_with_tries();
    let swaps_ctx = SwapsContext::from_ctx(&case.node.ctx).unwrap();
    let _running = swaps_ctx.register_running_swap(Arc::new(RunningSwap { uuid: case.uuid }));
    let uuid = case.uuid.to_string();
    let by_uuid = json!({ "params": { "uuid": case.uuid } });
    let with_status = json!({ "include_status": true });

    let legacy = |answer: Result<Response<Vec<u8>>, String>| parsed(&legacy_body(answer));
    let status = legacy(block_on(my_swap_status(case.ctx(), by_uuid.clone())));
    let recent = legacy(block_on(my_recent_swaps_rpc(case.ctx(), json!({}))));
    let active = legacy(block_on(active_swaps_rpc(case.ctx(), with_status.clone())));
    let recovery = legacy(block_on(swap_recovery_status(case.ctx(), by_uuid)));

    let request = |value: &Value| json::from_value(value.clone()).unwrap();
    let answer = block_on(swap_v2_rpcs::my_swap_status_rpc(
        case.ctx(),
        json::from_value(json!({ "uuid": case.uuid })).unwrap(),
    ));
    let status_v2 = json::to_value(answer.ok().expect("the handler answers")).unwrap();
    let answer = block_on(swap_v2_rpcs::my_recent_swaps_rpc(
        case.ctx(),
        json::from_value(json!({})).unwrap(),
    ));
    let recent_v2 = json::to_value(answer.ok().expect("the handler answers")).unwrap();
    let answer = block_on(swap_v2_rpcs::active_swaps_rpc(case.ctx(), request(&with_status)));
    let active_v2 = json::to_value(answer.ok().expect("the handler answers")).unwrap();

    let expected = json::to_value(retry()).unwrap();
    for (place, shown) in [
        &status["result"]["claim_retry"],
        &recent["result"]["swaps"][0]["claim_retry"],
        &active["statuses"][&uuid]["claim_retry"],
        &recovery["result"]["claim_retry"],
        &status_v2["swap_data"]["claim_retry"],
        &recent_v2["swaps"][0]["swap_data"]["claim_retry"],
        &active_v2["statuses"][&uuid]["swap_data"]["claim_retry"],
    ]
    .into_iter()
    .enumerate()
    {
        assert!(*shown == expected, "answer {place} does not show the tries");
    }
    case.assert_stored_record_is_unchanged();
}

/// The report, which is also the copy of the node's own statistics store, has no such member, and the stored record
/// keeps it. Without tries no answer has the member.
#[test]
fn the_report_to_the_network_does_not_hold_the_tries() {
    let case = case_with_tries();
    let report = block_on(load_redacted_my_swap(&case.node.ctx, case.uuid)).unwrap();
    let report = json::to_value(&report).unwrap();
    assert!(
        report.get("claim_retry").is_none(),
        "the report holds the tries of the node"
    );
    let mut rest = case.redacted_json();
    rest.as_object_mut().unwrap().remove("claim_retry");
    assert!(
        rest["events"].as_array().map(Vec::len) == report["events"].as_array().map(Vec::len),
        "the report lost more than the tries"
    );
    case.assert_stored_record_is_unchanged();

    for role in ROLES {
        let case = Case::new(role, Outcome::Success, false, false);
        let request = json!({ "params": { "uuid": case.uuid } });
        for body in [
            legacy_body(block_on(my_swap_status(case.ctx(), request.clone()))),
            legacy_body(block_on(swap_recovery_status(case.ctx(), request))),
        ] {
            assert!(!body.contains("claim_retry"), "a record without tries shows the member");
        }
    }
}
