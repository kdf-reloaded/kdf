//! Swap amounts are shown at the coin's decimals (see [`super::display_amounts`]): in the RPC answers that return a
//! legacy swap record, in the copy that the swap-status stream sends and in the text of a failed start. The saved
//! record, the loader and the typed `my_recent_swaps` keep the exact long form.
//!
//! The node of these tests has no active coin: the decimals come from the coins configuration (RIN: 8 through its
//! protocol, KMD: 6 through its `decimals` key), the way a swap of a coin that is not activated anymore is shown.

use super::swap_status_answer_tests::{legacy_body, parsed, Case};
use super::terminal_report_tests::{Outcome, Role, TestNode, ROLES};
use super::*;
use crate::mm2::lp_swap::display_amounts::DisplayDecimals;
use crate::mm2::lp_swap::maker_swap::{MakerSavedEvent, MakerSwapEvent};
use crate::mm2::lp_swap::swap_v2_rpcs;
use crate::mm2::lp_swap::taker_swap::{TakerSavedEvent, TakerSwapEvent};
use common::block_on;
use common::mm_number::{BigDecimal, BigRational, MmNumber};
use serde_json::{json, Value};

fn third() -> BigDecimal { MmNumber::from(BigRational::new(1.into(), 3.into())).to_decimal() }

fn two_thirds() -> BigDecimal { MmNumber::from(BigRational::new(2.into(), 3.into())).to_decimal() }

fn seventh() -> BigDecimal { MmNumber::from(BigRational::new(1.into(), 7.into())).to_decimal() }

fn fee(coin: &str, amount: BigDecimal) -> SavedTradeFee {
    SavedTradeFee {
        coin: coin.to_owned(),
        amount,
        paid_from_trading_vol: false,
    }
}

fn node() -> TestNode {
    TestNode::with_conf(json!({
        "coins": [
            {"coin": "RIN", "protocol": {"type": "UTXO"}},
            {"coin": "KMD", "decimals": 6, "protocol": {"type": "UTXO"}},
        ]
    }))
}

/// A record of `role` for RIN (maker coin, 8 decimals) and KMD (taker coin, 6 decimals) whose amounts and fees are
/// the long form of a fraction.
fn long_record(uuid: Uuid, role: Role, ephemeral: bool) -> SavedSwap {
    let mut swap = super::swap_status_answer_tests::stored_record(uuid, role, Outcome::Success, ephemeral);
    match &mut swap {
        SavedSwap::Maker(maker) => {
            maker.maker_amount = Some(third());
            maker.taker_amount = Some(two_thirds());
            if let Some(MakerSwapEvent::Started(data)) = maker.events.first_mut().map(|e| &mut e.event) {
                data.maker_amount = third();
                data.taker_amount = two_thirds();
                data.maker_payment_trade_fee = Some(fee("RIN", seventh()));
                data.taker_payment_spend_trade_fee = Some(fee("KMD", seventh()));
            }
        },
        SavedSwap::Taker(taker) => {
            taker.maker_amount = Some(third());
            taker.taker_amount = Some(two_thirds());
            if let Some(TakerSwapEvent::Started(data)) = taker.events.first_mut().map(|e| &mut e.event) {
                data.maker_amount = third();
                data.taker_amount = two_thirds();
                data.fee_to_send_taker_fee = Some(fee("KMD", seventh()));
                data.taker_payment_trade_fee = Some(fee("KMD", seventh()));
                data.maker_payment_spend_trade_fee = Some(fee("RIN", seventh()));
            }
        },
    }
    swap
}

fn long_case(role: Role) -> Case {
    let uuid = Uuid::new_v4();
    let stored = long_record(uuid, role, true);
    let case = Case::from_record(node(), uuid, role, true, stored);
    // the index of the swap list
    block_on(insert_new_swap_to_db(case.ctx(), "RIN", "KMD", uuid, 1_699_990_000)).ok();
    case
}

const LONG_THIRD: &str =
    "0.3333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333";

/// The members that the legacy answer shows cut, and nothing else of the record: the record in the answer is the
/// stored record with the redaction set blanked and these members cut.
fn assert_shown_record(status: &Value, case: &Case, role: Role) {
    assert_eq!(status["maker_amount"], "0.33333333", "top-level maker amount");
    assert_eq!(status["taker_amount"], "0.666666", "top-level taker amount");
    let start = &status["events"][0]["event"]["data"];
    assert_eq!(start["maker_amount"], "0.33333333");
    assert_eq!(start["taker_amount"], "0.666666");
    let fees: Vec<&Value> = [
        "maker_payment_trade_fee",
        "taker_payment_spend_trade_fee",
        "fee_to_send_taker_fee",
        "taker_payment_trade_fee",
        "maker_payment_spend_trade_fee",
    ]
    .iter()
    .map(|k| &start[*k])
    .filter(|v| !v.is_null())
    .collect();
    assert!(!fees.is_empty());
    for f in fees {
        let want = if f["coin"] == "RIN" { "0.14285714" } else { "0.142857" };
        assert_eq!(f["amount"], want);
    }
    let my_side = match role {
        Role::Maker => "maker_amount",
        Role::Taker => "taker_amount",
    };
    assert_eq!(
        status["my_info"]["my_amount"],
        status["events"][0]["event"]["data"][my_side]
    );
    // The node's own stored record, its file and the loader are the exact form.
    case.assert_stored_record_is_unchanged();
    let stored_start = &case.stored_json["events"][0]["event"]["data"];
    assert_eq!(stored_start["maker_amount"], LONG_THIRD);
}

#[test]
fn legacy_answers_show_the_amounts_at_the_coins_decimals() {
    for role in ROLES {
        let case = long_case(role);
        // my_swap_status
        let body = legacy_body(block_on(my_swap_status(
            case.ctx(),
            json!({ "params": { "uuid": case.uuid } }),
        )));
        assert!(body.len() < 20_000);
        assert_shown_record(&parsed(&body)["result"], &case, role);
        // my_recent_swaps
        let body = legacy_body(block_on(my_recent_swaps_rpc(case.ctx(), json!({}))));
        let answer = parsed(&body);
        assert_shown_record(&answer["result"]["swaps"][0], &case, role);
    }
}

#[test]
fn versioned_answers_show_the_amounts_at_the_coins_decimals() {
    for role in ROLES {
        let case = long_case(role);
        let request = json::from_value(json!({ "uuid": case.uuid })).unwrap();
        let Ok(answer) = block_on(swap_v2_rpcs::my_swap_status_rpc(case.ctx(), request)) else {
            panic!("the versioned handler answers");
        };
        let answer = json::to_value(&answer).unwrap();
        let data = &answer["swap_data"];
        assert_eq!(data["maker_amount"], "0.33333333");
        assert_eq!(data["events"][0]["event"]["data"]["taker_amount"], "0.666666");
        case.assert_stored_record_is_unchanged();
    }
}

#[test]
fn the_loader_and_the_typed_core_keep_the_exact_form() {
    for role in ROLES {
        let case = long_case(role);
        let loaded = block_on(SavedSwap::load_my_swap_secrets_hidden(&case.ctx(), case.uuid))
            .unwrap()
            .unwrap();
        let info = loaded.get_my_info().unwrap();
        let (mine, other) = match role {
            Role::Maker => (third(), two_thirds()),
            Role::Taker => (two_thirds(), third()),
        };
        assert_eq!(info.my_amount, mine);
        assert_eq!(info.other_amount, other);
        let loaded = json::to_value(&loaded).unwrap();
        assert_eq!(loaded["maker_amount"], LONG_THIRD);
        // the typed core that the market maker reads
        let request: MyRecentSwapsReq = json::from_value(json!({})).unwrap();
        let recent = block_on(my_recent_swaps(case.ctx(), request)).unwrap();
        let info = recent.swaps[0].get_my_info().unwrap();
        assert_eq!(info.my_amount, mine);
        assert_eq!(info.other_amount, other);
    }
}

#[test]
fn the_stream_copy_is_cut_and_the_event_that_the_swap_applies_is_not() {
    let decimals = DisplayDecimals::from_pairs(&[("RIN", 8), ("KMD", 6)]);
    let uuid = Uuid::new_v4();
    for role in ROLES {
        match long_record(uuid, role, false) {
            SavedSwap::Maker(maker) => {
                let applied = maker.events[0].event.clone();
                let mut shown = applied.clone();
                shown.round_for_display(&decimals);
                let (MakerSwapEvent::Started(a), MakerSwapEvent::Started(s)) = (&applied, &shown) else {
                    panic!("start event");
                };
                assert_eq!(a.maker_amount, third());
                assert_eq!(s.maker_amount.to_string(), "0.33333333");
                assert_eq!(s.taker_amount.to_string(), "0.666666");
                assert_eq!(
                    s.maker_payment_trade_fee.as_ref().unwrap().amount.to_string(),
                    "0.14285714"
                );
                assert_eq!(a.maker_payment_trade_fee.as_ref().unwrap().amount, seventh());
                // every other event is unchanged
                let mut other = MakerSwapEvent::Finished;
                other.round_for_display(&decimals);
                assert!(matches!(other, MakerSwapEvent::Finished));
            },
            SavedSwap::Taker(taker) => {
                let applied = taker.events[0].event.clone();
                let mut shown = applied.clone();
                shown.round_for_display(&decimals);
                let (TakerSwapEvent::Started(a), TakerSwapEvent::Started(s)) = (&applied, &shown) else {
                    panic!("start event");
                };
                assert_eq!(a.taker_amount, two_thirds());
                assert_eq!(s.taker_amount.to_string(), "0.666666");
                assert_eq!(
                    s.maker_payment_spend_trade_fee.as_ref().unwrap().amount.to_string(),
                    "0.14285714"
                );
                assert_eq!(s.fee_to_send_taker_fee.as_ref().unwrap().amount.to_string(), "0.142857");
            },
        }
    }
}

/// A new failed-start record holds the text with the rounded figures, one string for the log, the answer and the
/// record, and its amount fields hold the exact form. An old record keeps the long text it was saved with.
#[test]
fn a_failed_start_record_holds_the_rounded_text_and_the_exact_amounts() {
    let err = CheckBalanceError::not_sufficient_balance_shown(
        "RIN",
        8,
        &MmNumber::from(BigRational::new(1.into(), 3.into())),
        &MmNumber::from(BigRational::new(1.into(), 3.into())),
        &MmNumber::from(BigRational::new(0.into(), 1.into())),
    );
    let text = ERRL!("{}", err);
    assert!(text.contains("required at least 0.33333334"), "{text}");
    assert!(text.len() < 200, "{text}");

    let uuid = Uuid::new_v4();
    let mut record = long_record(uuid, Role::Maker, false);
    let SavedSwap::Maker(maker) = &mut record else {
        panic!("maker")
    };
    maker.events.truncate(1);
    maker.events.push(MakerSavedEvent {
        timestamp: 1,
        event: MakerSwapEvent::StartFailed(text.clone().into()),
    });
    let saved = json::to_value(&record).unwrap();
    assert_eq!(saved["events"][1]["event"]["data"]["error"].as_str().unwrap(), text);
    assert_eq!(saved["events"][0]["event"]["data"]["maker_amount"], LONG_THIRD);
    assert_eq!(saved["maker_amount"], LONG_THIRD);

    // An old record keeps its long text: it is not rewritten by the loader or the answers.
    let old_text = format!("Not enough RIN for swap: available {LONG_THIRD}, required at least {LONG_THIRD}");
    if let SavedSwap::Maker(maker) = &mut record {
        maker.events[1] = MakerSavedEvent {
            timestamp: 1,
            event: MakerSwapEvent::StartFailed(old_text.clone().into()),
        };
    }
    let case = Case::from_record(node(), uuid, Role::Maker, false, record);
    let body = legacy_body(block_on(my_swap_status(
        case.ctx(),
        json!({ "params": { "uuid": uuid } }),
    )));
    let answer = parsed(&body);
    assert_eq!(
        answer["result"]["events"][1]["event"]["data"]["error"]
            .as_str()
            .unwrap(),
        old_text
    );
    case.assert_stored_record_is_unchanged();
}

#[test]
fn a_taker_failed_start_event_record_round_trips() {
    // the saved event type has the same shape for the taker
    let event = TakerSavedEvent {
        timestamp: 1,
        event: TakerSwapEvent::StartFailed("text".to_owned().into()),
    };
    assert_eq!(json::to_value(&event).unwrap()["event"]["type"], "StartFailed");
}

#[test]
fn inactive_coin_decimals_come_from_the_configuration() {
    let node = TestNode::with_conf(json!({
        "coins": [
            {"coin": "EVMP", "protocol": {"type": "ETH"}},
            {"coin": "EVMK", "decimals": 9, "protocol": {"type": "ETH"}},
            {"coin": "TOK", "protocol": {"type": "ERC20", "protocol_data": {"platform": "EVMP"}}},
            {"coin": "UTX", "protocol": {"type": "UTXO"}},
        ]
    }));
    let decimals = |ticker| display_amounts::decimals_from_conf(&node.ctx, ticker);
    assert_eq!(decimals("EVMP"), Some(18));
    assert_eq!(decimals("EVMK"), Some(9));
    assert_eq!(decimals("TOK"), None);
    assert_eq!(decimals("UTX"), Some(8));
}
