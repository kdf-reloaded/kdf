//! Plan `swap-minimum-for-claim-fee`, part 1, on a node: new orders below the least volume for the claim fee of their
//! coins are refused, updates never are, and the pre-trade check of CRD ch.60 R60.6.7 compares the whole volume of a taker
//! order and the effective minimum of a maker order where a limit applies. The limits come from the script of the parent
//! module; the coins have the floor 0.0001 and the 8 decimals of a UTXO coin.

use super::*;
use crate::mm2::lp_swap::trade_preimage_rpc;
use coins::request_fee_scope::{memoize, FeeReadKind};
use std::fmt::Display;

/// A floor of 0.0001 and 8 decimals for every test coin, no fee for the dex fee, and the safe amounts of `safe` (CRD
/// ch.60 R60.6.7 item 2); a coin that is not there is not covered by the pre-trade check.
fn coins_like_utxo(safe: &'static [(&'static str, &'static str)]) {
    TestCoin::min_trading_vol.mock_safe(|_| MockResult::Return(amount("0.0001")));
    TestCoin::decimals.mock_safe(|_| MockResult::Return(8));
    TestCoin::spend_safe_amount.mock_safe(move |coin| {
        let safe_amount = safe_amount_of(safe, coin.ticker());
        MockResult::Return(Box::pin(async move { Ok(safe_amount) }))
    });
    TestCoin::get_fee_to_send_taker_fee.mock_safe(|coin, _amount, _stage| {
        let fee = coins::TradeFee {
            coin: coin.ticker().to_owned(),
            amount: 0.into(),
            paid_from_trading_vol: false,
        };
        MockResult::Return(Box::pin(async move { Ok(fee) }))
    });
}

fn safe_amount_of(safe: &[(&str, &str)], ticker: &str) -> Option<MmNumber> {
    safe.iter()
        .find(|(coin, _)| *coin == ticker)
        .map(|(_, safe_amount)| amount(safe_amount))
}

/// A node whose coins have the limits of `script`, with the coins of [`coins_like_utxo`]. `conf` is merged into the
/// node's configuration, which names a supported network, as the dex fee of a taker order needs.
fn lab_with(script: &[(&'static str, Answer)], safe: &'static [(&'static str, &'static str)], conf: Json) -> Lab {
    let mut full = json!({ "netid": mm2_net_config::SUPPORTED_NETIDS[0] });
    for (key, value) in conf.as_object().unwrap() {
        full[key] = value.clone();
    }
    let lab = Lab::with_conf(script, full);
    coins_like_utxo(safe);
    lab
}

fn with_defaults(mut body: Json, defaults: Json) -> Json {
    for (key, value) in defaults.as_object().unwrap() {
        if body.get(key).is_none() {
            body[key] = value.clone();
        }
    }
    body
}

impl Lab {
    /// `setprice` of `body`, which names at least the price and the volume, on BASE/REL.
    fn place(&self, body: Json) -> Result<Json, MmError<SetPriceError>> {
        let defaults = json!({ "base": "BASE", "rel": "REL", "cancel_previous": false, "save_in_history": false });
        let request = json::from_value(with_defaults(body, defaults)).unwrap();
        block_on(set_price_core(self.node.ctx.clone(), request)).map(|answer| json::to_value(answer).unwrap())
    }

    /// `buy` or `sell` of `body` on BASE/REL: `None` when the order is placed.
    fn take(&self, method: &str, body: Json) -> Option<Refused> {
        let defaults = json!({ "base": "BASE", "rel": "REL", "save_in_history": false });
        let request: TakerOrderReq = json::from_value(with_defaults(body, defaults)).unwrap();
        let result = match method {
            "buy" => block_on(buy_core(self.node.ctx.clone(), request)),
            "sell" => block_on(sell_core(self.node.ctx.clone(), request)),
            method => unreachable!("not a taker method: {method}"),
        };
        refused(result)
    }

    /// `trade_preimage` of `body` on BASE/REL for `method`: `None` when it answers.
    fn preview(&self, method: &str, body: Json) -> Option<Refused> {
        let defaults = json!({ "base": "BASE", "rel": "REL", "swap_method": method });
        let request = json::from_value(with_defaults(body, defaults)).unwrap();
        refused(block_on(trade_preimage_rpc(self.node.ctx.clone(), request)))
    }

    fn try_update(&self, uuid: &Uuid, change: Json) -> Result<Json, MmError<UpdateMakerOrderError>> {
        let request = json::from_value(with_defaults(change, json!({ "uuid": uuid }))).unwrap();
        block_on(update_maker_order_core(self.node.ctx.clone(), request)).map(|answer| json::to_value(answer).unwrap())
    }
}

/// What a refusal says: its token, and the coin, the volume and the threshold of its data.
#[derive(Debug, PartialEq)]
struct Refusal {
    token: String,
    coin: String,
    volume: BigDecimal,
    threshold: BigDecimal,
}

fn refusal(token: &str, coin: &str, volume: &str, threshold: &str) -> Refusal {
    Refusal {
        token: token.to_owned(),
        coin: coin.to_owned(),
        volume: volume.parse().unwrap(),
        threshold: threshold.parse().unwrap(),
    }
}

/// The refusal for a volume, as the answer of every call carries it.
fn too_low(coin: &str, volume: &str, threshold: &str) -> Refusal { refusal("VolumeTooLow", coin, volume, threshold) }

fn refusal_of<E: serde::Serialize + Display + NotMmError>(error: &MmError<E>) -> Refusal {
    let answer = json::to_value(error.get_inner()).unwrap();
    let data = &answer["error_data"];
    let number = |key: &str| json::from_value::<BigDecimal>(data[key].clone()).unwrap_or_default();
    Refusal {
        token: answer["error_type"].as_str().unwrap_or_default().to_owned(),
        coin: data["coin"].as_str().unwrap_or_default().to_owned(),
        volume: number("volume"),
        threshold: number("threshold"),
    }
}

/// A call that was refused: what its answer says, and its text.
#[derive(Debug)]
struct Refused {
    refusal: Refusal,
    text: String,
}

fn refused<T, E: serde::Serialize + Display + NotMmError>(result: Result<T, MmError<E>>) -> Option<Refused> {
    result.err().map(|error| Refused {
        refusal: refusal_of(&error),
        text: error.get_inner().to_string(),
    })
}

/// The outcome of a call: `None` when it was accepted.
fn outcome<T, E: serde::Serialize + Display + NotMmError>(result: Result<T, MmError<E>>) -> Option<Refusal> {
    refused(result).map(|refused| refused.refusal)
}

fn refusal_in(refused: Option<Refused>) -> Option<Refusal> { refused.map(|refused| refused.refusal) }

/// The four calls that place an order, or preview one, for a volume at a price: `setprice`, the maker preview, `buy`,
/// `sell` and the two taker previews.
fn new_order_outcomes(lab: &Lab, price: &str, volume: &str) -> Vec<(&'static str, Option<Refusal>)> {
    let body = json!({ "price": price, "volume": volume });
    let maker = with_defaults(body.clone(), json!({ "min_volume": "0.001" }));
    vec![
        ("setprice", outcome(lab.place(maker))),
        ("maker preview", refusal_in(lab.preview("setprice", body.clone()))),
        ("buy", refusal_in(lab.take("buy", body.clone()))),
        ("sell", refusal_in(lab.take("sell", body.clone()))),
        ("buy preview", refusal_in(lab.preview("buy", body.clone()))),
        ("sell preview", refusal_in(lab.preview("sell", body))),
    ]
}

fn assert_every_call(lab: &Lab, price: &str, volume: &str, expected: &Option<Refusal>) {
    for (call, outcome) in new_order_outcomes(lab, price, volume) {
        assert_eq!(&outcome, expected, "{call} of {volume} at {price}");
    }
}

/// Test 1: each call refuses a whole volume just below the limit and accepts one at it and above it, on the base leg
/// and on the rel leg, whose limit is divided by the price. The refusal names the coin of the leg that sets the limit,
/// the volume of that leg truncated and that coin's own limit rounded up, at its decimals. An update is never refused.
#[test]
fn each_call_refuses_a_volume_below_the_limit_on_either_leg() {
    let lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    assert_every_call(&lab, "1", "4.99999999", &Some(too_low("BASE", "4.99999999", "5")));
    assert_every_call(&lab, "1", "5", &None);
    assert_every_call(&lab, "1", "6", &None);

    // The rel leg: 8 REL at the price 2 is 4 BASE. The volume is the rel volume, the threshold the rel coin's own limit.
    let lab = lab_with(&[("REL", Answer::Limit("8"))], &[], json!({}));
    assert_every_call(&lab, "2", "3.99999999", &Some(too_low("REL", "7.99999998", "8")));
    assert_every_call(&lab, "2", "4", &None);
    assert_every_call(&lab, "2", "5", &None);
    // At the price 3 the least base volume is 8/3; the rel volume of 2.666666666 is truncated, the threshold stays 8.
    assert_every_call(&lab, "3", "2.666666666", &Some(too_low("REL", "7.99999999", "8")));
    assert_every_call(&lab, "3", "2.66666667", &None);

    // Both legs: the larger one sets the limit.
    let lab = lab_with(
        &[("BASE", Answer::Limit("5")), ("REL", Answer::Limit("8"))],
        &[],
        json!({}),
    );
    assert_every_call(&lab, "1", "7", &Some(too_low("REL", "7", "8")));
    assert_every_call(&lab, "4", "3", &Some(too_low("BASE", "3", "5")));
    assert_every_call(&lab, "4", "5", &None);

    // An update is never refused for the limit, whatever it leaves.
    let lab = lab_with(&[("REL", Answer::Limit("8"))], &[], json!({}));
    let uuid = uuid_of(
        &lab.place(json!({ "price": "2", "volume": "10", "min_volume": "1" }))
            .unwrap(),
    );
    for change in [
        json!({ "new_price": "0.79999999" }),
        json!({ "new_price": "0.8" }),
        json!({ "new_price": "2" }),
        json!({ "volume_delta": "-6.00000001" }),
        json!({ "volume_delta": "1" }),
    ] {
        assert!(lab.try_update(&uuid, change.clone()).is_ok(), "{change}");
    }
}

/// The text of the refusal for the limit (review note N1): such a payment can be claimed, so the text is not that of
/// CRD ch.60 R60.6.7.
fn claim_fee_text(refusal: &Refusal) -> String {
    format!(
        "The volume {} of the {} coin is too low, required at least {}: below that, the network fee to claim the payment \
         would take too large a part of it",
        refusal.volume, refusal.coin, refusal.threshold
    )
}

/// Today's text of the refusal of R60.6.7 on `setprice`, `buy` and `sell`.
fn spend_unsafe_text(refusal: &Refusal) -> String {
    format!(
        "The volume {} of the {} coin is too low, required at least {}: a payment of that size could not be spent or \
         refunded",
        refusal.volume, refusal.coin, refusal.threshold
    )
}

/// Today's text of the refusal of R60.6.7 on the previews, that of their volume refusals.
fn preview_volume_text(refusal: &Refusal) -> String {
    format!(
        "The volume {} of the {} coin less than minimum transaction amount {}",
        refusal.volume, refusal.coin, refusal.threshold
    )
}

/// The refusals of the six calls that place an order, or preview one, for `volume` at `price`; a maker order carries no
/// minimum volume of its own.
fn new_order_refusals(lab: &Lab, price: &str, volume: &str) -> Vec<(&'static str, Option<Refused>)> {
    let body = json!({ "price": price, "volume": volume });
    vec![
        ("setprice", refused(lab.place(body.clone()))),
        ("maker preview", lab.preview("setprice", body.clone())),
        ("buy", lab.take("buy", body.clone())),
        ("sell", lab.take("sell", body.clone())),
        ("buy preview", lab.preview("buy", body.clone())),
        ("sell preview", lab.preview("sell", body)),
    ]
}

/// Review note N1: every call that refuses for the limit answers with the text of the limit, with the token, the data
/// of today's refusal (the status is checked with the conversions); an update is never refused for it (test 1). The
/// refusal of R60.6.7 on a coin without a limit keeps its text.
#[test]
fn the_limit_refusal_has_its_own_text_and_todays_keeps_its_own() {
    let lab = lab_with(&[("REL", Answer::Limit("8"))], &[], json!({}));
    for (call, refused) in new_order_refusals(&lab, "2", "3.99999999") {
        let refused = refused.unwrap_or_else(|| panic!("{call} is refused"));
        assert_eq!(refused.refusal, too_low("REL", "7.99999998", "8"), "{call}");
        assert_eq!(refused.text, claim_fee_text(&refused.refusal), "{call}");
    }

    // A coin without a limit whose safe amount is above the smallest trade: R60.6.7 refuses, with its own text.
    let lab = lab_with(&[], &[("BASE", "0.0001092")], json!({}));
    for (call, refused) in new_order_refusals(&lab, "1", "0.0001") {
        let refused = refused.unwrap_or_else(|| panic!("{call} is refused"));
        assert_eq!(refused.refusal, too_low("BASE", "0.0001", "0.0001092"), "{call}");
        let today = match call.ends_with("preview") {
            true => preview_volume_text(&refused.refusal),
            false => spend_unsafe_text(&refused.refusal),
        };
        assert_eq!(refused.text, today, "{call}");
    }
}

/// Mutation (a) and decision 2: a taker order is compared by its whole volume, not by its smallest trade, so a taker
/// order whose own minimum is below the limit is accepted when its volume is not.
#[test]
fn a_taker_order_with_a_small_minimum_is_judged_by_its_volume() {
    let lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    for method in ["buy", "sell"] {
        let body = json!({ "price": "1", "volume": "6", "min_volume": "1" });
        assert!(lab.take(method, body).is_none(), "{method}");
    }
}

/// Test 2: a BTC-like taker order without a minimum of its own, whose whole volume is above the limit, is accepted at a
/// fee where today's check with the default minimum (0.0001, below `S` = 0.0001092, about 20 sat/vB) refuses it. Without
/// a limit (multiple 0) it is refused as before. Mutation (d) for the taker side.
#[test]
fn a_btc_like_taker_order_above_the_limit_is_accepted_at_a_high_fee() {
    const SAFE: &[(&str, &str)] = &[("BASE", "0.0001092")];
    let lab = lab_with(&[("BASE", Answer::Limit("0.004"))], SAFE, json!({}));
    for method in ["buy", "sell"] {
        let body = json!({ "price": "1", "volume": "0.01" });
        assert_eq!(refusal_in(lab.take(method, body.clone())), None, "{method}");
        assert_eq!(refusal_in(lab.preview(method, body)), None, "{method} preview");
        let body = json!({ "price": "1", "volume": "0.00399999" });
        let expected = Some(too_low("BASE", "0.00399999", "0.004"));
        assert_eq!(refusal_in(lab.take(method, body)), expected, "{method}");
    }

    let lab = lab_with(
        &[("BASE", Answer::Limit("0.004"))],
        SAFE,
        json!({ "min_volume_claim_fee_multiple": 0 }),
    );
    let expected = Some(too_low("BASE", "0.0001", "0.0001092"));
    for method in ["buy", "sell"] {
        let body = json!({ "price": "1", "volume": "0.01" });
        assert_eq!(refusal_in(lab.take(method, body.clone())), expected, "{method}");
        assert_eq!(refusal_in(lab.preview(method, body)), expected, "{method} preview");
    }
}

/// Test 3 and mutation (b): a `setprice` whose minimum volume is below the limit is accepted; the order keeps the
/// minimum as given and is published at the limit.
#[test]
fn a_setprice_with_a_minimum_below_the_limit_is_accepted_and_published_at_the_limit() {
    let mut lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    let answer = lab
        .place(json!({ "price": "1", "volume": "100", "min_volume": "1" }))
        .unwrap();
    let uuid = uuid_of(&answer);
    assert_eq!(answer["min_base_vol"], json!("1"));
    assert_eq!(answer["published_min_base_vol"], json!("5"));
    assert_eq!(lab.state_of(&uuid).min_base_vol, MmNumber::from(1));
    assert_eq!(mins(&lab.node.published()), vec![Some(5.into())]);
}

/// Test 4 and mutation (c): after a rise of the fee, a price-only update and one with a low minimum volume are accepted
/// and published at the new limit; one that leaves the volume below the limit is accepted and hides the order.
#[test]
fn updates_after_a_rise_of_the_fee_are_accepted() {
    let mut lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    let uuid = uuid_of(
        &lab.place(json!({ "price": "1", "volume": "10", "min_volume": "1" }))
            .unwrap(),
    );
    assert_eq!(mins(&lab.node.published()), vec![Some(5.into())]);
    lab.set("BASE", Answer::Limit("8"));

    let priced = lab.try_update(&uuid, json!({ "new_price": "2" })).unwrap();
    assert_eq!(priced["published_min_base_vol"], json!("8"));
    assert_eq!(mins(&lab.node.published()), vec![Some(8.into())]);
    let small_min = lab.try_update(&uuid, json!({ "min_volume": "2" })).unwrap();
    assert_eq!(small_min["min_base_vol"], json!("2"));
    assert_eq!(small_min["published_min_base_vol"], json!("8"));
    assert_eq!(mins(&lab.node.published()), vec![Some(8.into())]);

    lab.try_update(&uuid, json!({ "volume_delta": "-4" })).unwrap();
    assert_eq!(lab.state_of(&uuid).max_base_vol, MmNumber::from(6));
    assert!(lab.node.published().is_empty());
    assert_eq!(lab.in_book(&uuid), None);
    let reason = lab.shown(&uuid)["paused_reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(reason.contains("the order is hidden"), "{reason}");
}

/// Test 5: a `max` order, and its preview, are refused once the balance is read, when the volume the balance gives is
/// below the limit; a larger balance is accepted.
#[test]
fn a_max_order_with_a_balance_below_the_limit_is_refused_after_the_balance_read() {
    let lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    let balance = Arc::new(Mutex::new("3"));
    let (shared, reads) = (balance.clone(), Arc::new(Mutex::new(0)));
    let counted = reads.clone();
    TestCoin::my_balance.mock_safe(move |_| {
        *counted.lock().unwrap() += 1;
        let balance = coins::CoinBalance::new(shared.lock().unwrap().parse().unwrap());
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    let max = json!({ "price": "1", "volume": "0", "max": true });

    let placed = lab.place(max.clone()).unwrap_err();
    assert!(*reads.lock().unwrap() > 0, "refused after the balance read");
    let placed = refusal_of(&placed);
    assert_eq!((placed.coin.as_str(), placed.threshold.clone()), ("BASE", 5.into()));
    assert!(placed.volume < 3.into(), "{placed:?}");
    *reads.lock().unwrap() = 0;
    let previewed = lab.preview("setprice", max.clone()).unwrap().refusal;
    assert!(*reads.lock().unwrap() > 0, "refused after the balance read");
    assert_eq!(previewed, placed);

    *balance.lock().unwrap() = "10";
    assert!(lab.place(max.clone()).is_ok());
    assert!(lab.preview("setprice", max).is_none());
}

/// Test 6 and mutation (f): the default minimum of R60.6.8 is not raised to the limit in the order, and the limit gets no
/// factor 10: the order keeps ten times `S`, and is published at the limit.
#[test]
fn the_default_minimum_is_not_stored_as_the_limit() {
    let mut lab = lab_with(&[("BASE", Answer::Limit("0.004"))], &[("BASE", "0.0001092")], json!({}));
    let answer = lab.place(json!({ "price": "1", "volume": "1" })).unwrap();
    assert_eq!(answer["min_base_vol"], json!("0.001092"));
    assert_eq!(answer["published_min_base_vol"], json!("0.004"));
    assert_eq!(lab.state_of(&uuid_of(&answer)).min_base_vol, amount("0.001092"));
    assert_eq!(mins(&lab.node.published()), vec![Some(amount("0.004"))]);
}

/// Decision 3 and mutation (d) for the maker side: where a limit applies, today's check compares the effective minimum,
/// so an order whose own minimum is below `S` is accepted when the limit is not; without a limit it is refused as before.
#[test]
fn todays_check_sees_the_effective_minimum_of_a_maker_order() {
    const SAFE: &[(&str, &str)] = &[("BASE", "0.0001092")];
    let order = json!({ "price": "1", "volume": "1", "min_volume": "0.0001" });
    let update = json!({ "min_volume": "0.0001" });
    let lab = lab_with(&[("BASE", Answer::Limit("0.004"))], SAFE, json!({}));
    let answer = lab.place(order.clone()).unwrap();
    assert_eq!(answer["min_base_vol"], json!("0.0001"));
    assert!(lab.try_update(&uuid_of(&answer), update.clone()).is_ok());

    let lab = lab_with(
        &[("BASE", Answer::Limit("0.004"))],
        SAFE,
        json!({ "min_volume_claim_fee_multiple": 0 }),
    );
    let expected = Some(too_low("BASE", "0.0001", "0.0001092"));
    assert_eq!(outcome(lab.place(order)), expected);
    let uuid = uuid_of(
        &lab.place(json!({ "price": "1", "volume": "1", "min_volume": "0.0002" }))
            .unwrap(),
    );
    assert_eq!(outcome(lab.try_update(&uuid, update)), expected);
}

/// Test 7 and mutation (i): a limit that cannot be read refuses every call with the error of R60.6.7 item 6, the update
/// too. A server without an estimate is no error: the limit of the default rate is used, or the known limit stays. A
/// reading above half of the known limit leaves the known one, which then refuses.
#[test]
fn an_unreadable_limit_refuses_and_no_estimate_uses_the_default_or_the_known_limit() {
    let lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    let uuid = uuid_of(
        &lab.place(json!({ "price": "1", "volume": "10", "min_volume": "1" }))
            .unwrap(),
    );
    lab.set("BASE", Answer::Error);
    let unreadable = |refused: Option<Refused>| {
        let text = refused.map(|refused| refused.text).unwrap_or_default();
        assert!(text.contains("Cannot check the BASE coin spend safety"), "{text}");
    };
    let body = json!({ "price": "1", "volume": "10", "min_volume": "1" });
    unreadable(refused(lab.place(body.clone())));
    unreadable(lab.preview("setprice", body.clone()));
    for method in ["buy", "sell"] {
        unreadable(lab.take(method, body.clone()));
        unreadable(lab.preview(method, body.clone()));
    }
    unreadable(refused(lab.try_update(&uuid, json!({ "new_price": "2" }))));

    // No estimate without a known limit: the limit of the default rate.
    let lab = lab_with(&[("BASE", Answer::NoEstimate("2"))], &[], json!({}));
    assert_every_call(&lab, "1", "1.99999999", &Some(too_low("BASE", "1.99999999", "2")));
    assert_every_call(&lab, "1", "2", &None);

    // No estimate, or an estimate above half of it, after a known limit: the known limit.
    for later in [Answer::NoEstimate("2"), Answer::Limit("6")] {
        let lab = lab_with(&[("BASE", Answer::Limit("10"))], &[], json!({}));
        assert!(lab
            .place(json!({ "price": "1", "volume": "20", "min_volume": "1" }))
            .is_ok());
        lab.set("BASE", later);
        assert_every_call(&lab, "1", "8", &Some(too_low("BASE", "8", "10")));
    }
}

/// Test 8: with the multiple 0, for a coin without a limit (a fixed-fee coin without its own value) and with
/// `pre_trade_spend_check` false, every call is as without the rule: nothing below the "limit" is refused, and no limit
/// is read.
#[test]
fn without_a_limit_every_call_is_as_before() {
    let limited: &[(&'static str, Answer)] = &[("BASE", Answer::Limit("50"))];
    for (script, conf) in [
        (&[][..], json!({})),
        (limited, json!({ "min_volume_claim_fee_multiple": 0 })),
        (limited, json!({ "pre_trade_spend_check": false })),
    ] {
        let lab = lab_with(script, &[], conf.clone());
        assert_every_call(&lab, "1", "1", &None);
        let uuid = uuid_of(
            &lab.place(json!({ "price": "1", "volume": "1", "min_volume": "1" }))
                .unwrap(),
        );
        assert!(lab.try_update(&uuid, json!({ "new_price": "2" })).is_ok(), "{conf}");
        assert!(lab.limit_reads.lock().unwrap().is_empty(), "{conf}");
    }
}

/// Mutation (j): the rule runs before the order builder, so a volume below both the builder's floor and the limit gets
/// the refusal for the limit.
#[test]
fn the_limit_is_judged_before_the_order_builder() {
    let lab = lab_with(&[("BASE", Answer::Limit("5"))], &[], json!({}));
    let expected = Some(too_low("BASE", "0.00001", "5"));
    let placed = lab.place(json!({ "price": "1", "volume": "0.00001", "min_volume": "0.00001" }));
    assert_eq!(outcome(placed), expected);
    for method in ["buy", "sell"] {
        let body = json!({ "price": "1", "volume": "0.00001" });
        assert_eq!(refusal_in(lab.take(method, body)), expected, "{method}");
    }
    let zero = json!({ "price": "1", "volume": "0" });
    assert_eq!(
        refusal_in(lab.preview("setprice", zero)),
        Some(too_low("BASE", "0", "5"))
    );
}

/// Test 10: with a multiple of 5 the effective minimum can be below the claim fee plus dust, and today's check still
/// refuses the maker order, with its own refusal. The market-making bot tells the two refusals apart.
#[test]
fn todays_check_still_refuses_below_the_claim_fee_plus_dust() {
    let lab = lab_with(
        &[("BASE", Answer::Limit("0.00005"))],
        &[("BASE", "0.0001092")],
        json!({ "min_volume_claim_fee_multiple": 5 }),
    );
    let order = |volume: &str| -> SetPriceReq {
        json::from_value(json!({
            "base": "BASE", "rel": "REL", "price": "1", "volume": volume, "min_volume": "0.0001",
            "cancel_previous": false, "save_in_history": false
        }))
        .unwrap()
    };
    let error = block_on(set_price_core(lab.node.ctx.clone(), order("1")))
        .err()
        .unwrap();
    assert!(
        matches!(error.get_inner(), SetPriceError::SpendUnsafeVolume { .. }),
        "{error}"
    );
    assert_eq!(refusal_of(&error), too_low("BASE", "0.0001", "0.0001092"));
    let for_bot = block_on(create_maker_order_for_bot(&lab.node.ctx, order("1")))
        .err()
        .unwrap();
    assert!(!for_bot.below_claim_fee_limit, "{}", for_bot.text);

    let error = block_on(set_price_core(lab.node.ctx.clone(), order("0.00004")))
        .err()
        .unwrap();
    assert!(
        matches!(error.get_inner(), SetPriceError::ClaimFeeLimitVolume { .. }),
        "{error}"
    );
    let for_bot = block_on(create_maker_order_for_bot(&lab.node.ctx, order("0.00004")))
        .err()
        .unwrap();
    assert!(for_bot.below_claim_fee_limit, "{}", for_bot.text);
    // Each answers with its own text (review note N1).
    assert!(
        for_bot.text.contains("is too low, required at least 0.00005"),
        "{}",
        for_bot.text
    );
}

/// Test 11 and mutation (g): each request reads the fee of each coin once, the limit included. The coins read their
/// safe amount and their limit from one fee estimate, through the fee scope of the request, as the coin layer does; the
/// node's short cache is off, so every request has to fetch the estimate itself.
#[test]
fn each_request_reads_the_fee_of_each_coin_once() {
    let lab = lab_with(
        &[("BASE", Answer::Limit("5")), ("REL", Answer::Limit("8"))],
        &[],
        json!({ "fee_estimate_cache_secs": 0 }),
    );
    let fetches: Arc<Mutex<HashMap<String, usize>>> = Default::default();
    let fetch = {
        let fetches = fetches.clone();
        move |ticker: String| {
            let fetches = fetches.clone();
            async move {
                memoize::<u64, (), _>(FeeReadKind::UtxoFeeEstimate, &ticker.clone(), async move {
                    *fetches.lock().unwrap().entry(ticker).or_default() += 1;
                    Ok(7)
                })
                .await
                .unwrap();
            }
        }
    };
    let read = fetch.clone();
    TestCoin::spend_safe_amount.mock_safe(move |coin| {
        let read = read(coin.ticker().to_owned());
        MockResult::Return(Box::pin(async move {
            read.await;
            Ok(Some(amount("0.0001")))
        }))
    });
    let script = lab.script.clone();
    TestCoin::claim_fee_limit.mock_safe(move |coin, _multiple| {
        let read = fetch(coin.ticker().to_owned());
        let limit = match script.lock().unwrap().get(coin.ticker()) {
            Some(Answer::Limit(limit)) => Some(amount(limit)),
            _ => None,
        };
        MockResult::Return(Box::pin(async move {
            read.await;
            Ok(limit.map(|limit| ClaimFeeLimit {
                limit,
                source: ClaimFeeLimitSource::Estimate,
            }))
        }))
    });

    let once_each = |request: &str| {
        let counted = std::mem::take(&mut *fetches.lock().unwrap());
        assert_eq!(counted.get("BASE"), Some(&1), "{request}: {counted:?}");
        assert_eq!(counted.get("REL"), Some(&1), "{request}: {counted:?}");
    };
    let body = json!({ "price": "1", "volume": "10" });
    let uuid = uuid_of(&lab.place(body.clone()).unwrap());
    once_each("setprice");
    assert!(lab.preview("setprice", body.clone()).is_none());
    once_each("maker preview");
    for method in ["buy", "sell"] {
        assert!(lab.take(method, body.clone()).is_none());
        once_each(method);
        assert!(lab.preview(method, body.clone()).is_none());
        once_each(&format!("{method} preview"));
    }
    lab.try_update(&uuid, json!({ "new_price": "2" })).unwrap();
    once_each("update_maker_order");
}
