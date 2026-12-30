//! The member `recovered_later` of a legacy swap that ended as failed and got its money later: the answers of the
//! node's own RPC calls that carry the swap show it, `active_swaps` and the swap-status report to the network do not,
//! and the member `maker_payment_settled` of a taker record is not in the report either.

use super::recovery_record::{logged_lines_naming, record_attempt, record_confirmed_claim, RecoveryBroadcast,
                             RecoveryEntry, RecoveryOrigin};
use super::recovery_status::{SwapRecoveryStatusOptions, SwapRecoveryStatusRequest};
use super::swap_status_answer_tests::{legacy_body, parsed, stored_record, Case, RunningSwap};
use super::terminal_report_tests::{Outcome, Role, TestNode};
use super::*;
use crate::mm2::lp_swap::{swap_recovery_status, swap_recovery_status_core, swap_v2_rpcs, MakerPaymentSettled,
                          MakerPaymentSettlement};
use common::block_on;
use serde_json::{json, Value};

/// The time the claim of these tests was seen confirmed, in milliseconds.
const CONFIRMED_AT: u64 = 1_700_000_100_000;

fn claim() -> TransactionIdentifier {
    TransactionIdentifier {
        tx_hex: BytesJson::from(vec![0x51; 40]),
        tx_hash: BytesJson::from(vec![0x52; 32]),
        chain_refund: None,
    }
}

/// A node with a finished taker swap whose claim failed; with `claimed`, the recovery record holds its claim, seen
/// confirmed.
fn failed_taker(claimed: bool) -> Case {
    let uuid = Uuid::new_v4();
    let stored = stored_record(uuid, Role::Taker, Outcome::ClaimAndRefundSendFailure, false);
    let case = Case::from_record(TestNode::new(), uuid, Role::Taker, false, stored);
    if claimed {
        block_on(record_confirmed_claim(
            &case.node.ctx,
            &uuid,
            "RIN",
            &claim(),
            CONFIRMED_AT,
        ));
    }
    case
}

fn expected() -> Value {
    json!({
        "action": "SpentOtherPayment",
        "coin": "RIN",
        "tx_hash": "52".repeat(32),
        "timestamp": CONFIRMED_AT,
        "confirmed_at": CONFIRMED_AT,
    })
}

/// What each answer that carries the swap shows as `recovered_later`, in a fixed order: the legacy `my_swap_status`,
/// `my_recent_swaps` and `my_swap_recovery_status`, then the versioned `my_swap_status`, `my_recent_swaps` and
/// `my_swap_recovery_status`.
fn shown(case: &Case) -> Vec<Value> {
    let by_uuid = json!({ "params": { "uuid": case.uuid } });
    let legacy = |answer: Result<Response<Vec<u8>>, String>| parsed(&legacy_body(answer));
    let status = legacy(block_on(my_swap_status(case.ctx(), by_uuid.clone())));
    let recent = legacy(block_on(my_recent_swaps_rpc(case.ctx(), json!({}))));
    let recovery = legacy(block_on(swap_recovery_status(case.ctx(), by_uuid)));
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
    let request = SwapRecoveryStatusRequest {
        uuid: case.uuid,
        options: SwapRecoveryStatusOptions::default(),
    };
    let recovery_v2 = json::to_value(block_on(swap_recovery_status_core(case.ctx(), request)).unwrap()).unwrap();
    vec![
        status["result"]["recovered_later"].clone(),
        recent["result"]["swaps"][0]["recovered_later"].clone(),
        recovery["result"]["recovered_later"].clone(),
        status_v2["swap_data"]["recovered_later"].clone(),
        recent_v2["swaps"][0]["swap_data"]["recovered_later"].clone(),
        recovery_v2["recovered_later"].clone(),
    ]
}

#[test]
fn every_answer_that_carries_a_failed_swap_shows_what_it_got_later() {
    let case = failed_taker(true);
    for (place, member) in shown(&case).into_iter().enumerate() {
        assert_eq!(member, expected(), "answer {place}");
    }
    case.assert_stored_record_is_unchanged();
}

/// `active_swaps` does not carry the member, the report to the network holds neither it nor `maker_payment_settled`,
/// and the stored record keeps `maker_payment_settled`.
#[test]
fn active_swaps_and_the_report_do_not_hold_it() {
    let uuid = Uuid::new_v4();
    let mut stored = stored_record(uuid, Role::Taker, Outcome::ClaimAndRefundSendFailure, false);
    if let SavedSwap::Taker(taker) = &mut stored {
        taker.maker_payment_settled = Some(MakerPaymentSettled {
            result: MakerPaymentSettlement::Claimed,
            at: CONFIRMED_AT,
        });
    }
    let case = Case::from_record(TestNode::new(), uuid, Role::Taker, false, stored);
    block_on(record_confirmed_claim(
        &case.node.ctx,
        &uuid,
        "RIN",
        &claim(),
        CONFIRMED_AT,
    ));
    let swaps_ctx = SwapsContext::from_ctx(&case.node.ctx).unwrap();
    let _running = swaps_ctx.register_running_swap(Arc::new(RunningSwap { uuid }));
    let with_status = json!({ "include_status": true });
    let active = parsed(&legacy_body(block_on(active_swaps_rpc(
        case.ctx(),
        with_status.clone(),
    ))));
    let answer = block_on(swap_v2_rpcs::active_swaps_rpc(
        case.ctx(),
        json::from_value(with_status).unwrap(),
    ));
    let active_v2 = json::to_value(answer.ok().expect("the handler answers")).unwrap();
    let uuid_text = uuid.to_string();
    assert!(active["statuses"][&uuid_text].is_object(), "{active}");
    assert!(active["statuses"][&uuid_text].get("recovered_later").is_none());
    assert!(
        active_v2["statuses"][&uuid_text]["swap_data"].is_object(),
        "{active_v2}"
    );
    assert!(active_v2["statuses"][&uuid_text]["swap_data"]
        .get("recovered_later")
        .is_none());
    // The node's own answer shows how the maker payment was settled.
    let status = parsed(&legacy_body(block_on(my_swap_status(
        case.ctx(),
        json!({ "params": { "uuid": uuid } }),
    ))));
    assert_eq!(
        status["result"]["maker_payment_settled"],
        json!({ "result": "claimed", "at": CONFIRMED_AT })
    );

    let report = json::to_value(block_on(load_redacted_my_swap(&case.node.ctx, uuid)).unwrap()).unwrap();
    assert!(report.get("recovered_later").is_none());
    assert!(report.get("maker_payment_settled").is_none());
    case.assert_stored_record_is_unchanged();
}

/// Without such an entry, for a swap that succeeded, and for a swap that is not finished, no answer has the member,
/// not even as `null`.
#[test]
fn the_member_is_absent_otherwise() {
    let without_entry = failed_taker(false);
    let succeeded = Case::new(Role::Taker, Outcome::Success, false, false);
    block_on(record_confirmed_claim(
        &succeeded.node.ctx,
        &succeeded.uuid,
        "RIN",
        &claim(),
        CONFIRMED_AT,
    ));
    let running = Case::new(Role::Taker, Outcome::ClaimAndRefundSendFailure, false, true);
    block_on(record_confirmed_claim(
        &running.node.ctx,
        &running.uuid,
        "RIN",
        &claim(),
        CONFIRMED_AT,
    ));
    for (name, case) in [
        ("without entry", without_entry),
        ("succeeded", succeeded),
        ("not finished", running),
    ] {
        for (place, member) in shown(&case).into_iter().enumerate() {
            assert_eq!(member, Value::Null, "{name}: answer {place}");
        }
        let body = legacy_body(block_on(my_swap_status(
            case.ctx(),
            json!({ "params": { "uuid": case.uuid } }),
        )));
        assert!(!body.contains("recovered_later"), "{name}: {body}");
    }
}

/// The member of a maker swap that failed: its refund, found by a manual recovery, without `confirmed_at`.
#[test]
fn a_failed_maker_swap_shows_its_manual_refund() {
    let uuid = Uuid::new_v4();
    let stored = stored_record(uuid, Role::Maker, Outcome::ClaimAndRefundSendFailure, false);
    let case = Case::from_record(TestNode::new(), uuid, Role::Maker, false, stored);
    let refund = RecoveryEntry {
        started_at: 1_700_000_000_000,
        ended_at: 1_700_000_000_500,
        stage: Some(RecoveryStage::RefundMyPayment),
        broadcast: RecoveryBroadcast::Accepted,
        action: Some(RecoveredSwapAction::RefundedMyPayment),
        coin: Some("RIN".to_owned()),
        tx_hash: Some(BytesJson::from(vec![0x61; 32])),
        tx_hex: Some(BytesJson::from(vec![0x62; 40])),
        refused_before: Vec::new(),
        error: None,
        repeats: 1,
        origin: RecoveryOrigin::Recovery,
        confirmed_at: None,
        sent_on_one_host: false,
    };
    block_on(record_attempt(&case.node.ctx, &uuid, refund));
    let expected = json!({
        "action": "RefundedMyPayment",
        "coin": "RIN",
        "tx_hash": "61".repeat(32),
        "timestamp": 1_700_000_000_500u64,
    });
    for (place, member) in shown(&case).into_iter().enumerate() {
        assert_eq!(member, expected, "answer {place}");
    }
}

/// A recovery record that cannot be read: `my_swap_status` and `my_recent_swaps` answer without the member and log
/// one line each.
#[test]
fn an_unreadable_record_gives_the_answer_without_the_member() {
    let case = failed_taker(true);
    let file = case
        .node
        .ctx
        .dbdir()
        .join("SWAPS")
        .join("RECOVERY")
        .join(format!("{}.json", case.uuid));
    std::fs::write(file, "{").unwrap();
    let by_uuid = json!({ "params": { "uuid": case.uuid } });
    let status = parsed(&legacy_body(block_on(my_swap_status(case.ctx(), by_uuid))));
    assert!(status["result"].is_object());
    assert!(status["result"].get("recovered_later").is_none());
    let recent = parsed(&legacy_body(block_on(my_recent_swaps_rpc(case.ctx(), json!({})))));
    assert_eq!(recent["result"]["swaps"].as_array().map(Vec::len), Some(1));
    assert!(recent["result"]["swaps"][0].get("recovered_later").is_none());
    let lines: Vec<String> = logged_lines_naming(&case.uuid)
        .into_iter()
        .filter(|line| line.contains("so the answer has no member recovered_later"))
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
}
