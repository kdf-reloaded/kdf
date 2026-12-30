//! CRD ch.60 R60.4.6 item 5 with the switch `keep_order_on_failed_read`: an own maker order whose volume the step for the
//! missing own orders cannot read is kept, not cancelled. The balance and the fee answers come from mocks, the step is
//! run by hand, and what the node publishes is read from its P2P channel. No wait and no network.

use super::tendermint_saved_orders::{add_maker, announceable, conf_with_a_wallet_only_test_coin, count_of,
                                     is_reserved, life_of, mock_balance, request_for, Restart, TEST_COINS};
use super::*;
use crate::mm2::lp_ordermatch::new_protocol::OrdermatchMessage;
use coins::swap_evidence::{not_ready_text, NotReadyKind};
use coins::{BalanceError, CoinBalance, MarketCoinOps, TradeFee, TradePreimageError};

/// What a read of the base coin answers.
#[derive(Clone, Copy, PartialEq)]
enum Read {
    Works,
    /// A server error, with a server's name in its text.
    Fails,
    /// The balance does not cover the fee (the fee read only).
    TooSmall,
}

/// The read that fails in a case.
#[derive(Clone, Copy, Debug)]
enum Failing {
    Fee,
    Balance,
}

const REASON: &str = "not announced yet: its volume could not be read; it is tried again";

struct Lab {
    node: Restart,
    balance: Arc<Mutex<Read>>,
    fee: Arc<Mutex<Read>>,
    spendable: Arc<Mutex<&'static str>>,
    order: MakerOrder,
}

impl Lab {
    /// A node restarted with one saved maker order of BASE/REL, a volume of 10 and a minimum of 1, and the test coins
    /// active; the spendable balance is 20 and the fee 0.1, both read.
    fn restarted(conf: Json) -> Lab { Lab::restarted_with(conf, announceable("BASE", "REL")) }

    fn restarted_with(mut conf: Json, order: MakerOrder) -> Lab {
        conf["coins"] = conf_with_a_wallet_only_test_coin();
        let _ = mock_balance("20");
        let (balance, fee, spendable) = (
            Arc::new(Mutex::new(Read::Works)),
            Arc::new(Mutex::new(Read::Works)),
            Arc::new(Mutex::new("20")),
        );
        let (read, amount) = (balance.clone(), spendable.clone());
        TestCoin::my_balance.mock_safe(move |_| {
            let answer = match *read.lock().unwrap() {
                Read::Works => Ok(CoinBalance::new(amount.lock().unwrap().parse().unwrap())),
                _ => Err(MmError::new(BalanceError::Transport("server.example: down".to_owned()))),
            };
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
        let read = fee.clone();
        TestCoin::get_sender_trade_fee.mock_safe(move |coin, _value, _stage| {
            let ticker = coin.ticker().to_owned();
            let answer = match *read.lock().unwrap() {
                Read::Works => Ok(TradeFee {
                    coin: ticker,
                    amount: MmNumber::from("0.1"),
                    paid_from_trading_vol: false,
                }),
                Read::Fails => MmError::err(TradePreimageError::Transport(
                    "server.example: no fee estimate".to_owned(),
                )),
                Read::TooSmall => MmError::err(TradePreimageError::NotSufficientBalance {
                    coin: ticker,
                    available: 0.into(),
                    required: 1.into(),
                }),
            };
            MockResult::Return(Box::pin(async move { answer }))
        });
        let node = Restart::with_conf(conf);
        node.save(&[&order], &[]);
        block_on(orders_kick_start(&node.ctx)).unwrap();
        node.activate(&TEST_COINS);
        Lab {
            node,
            balance,
            fee,
            spendable,
            order,
        }
    }

    fn uuid(&self) -> Uuid { self.order.uuid }

    fn octx(&self) -> Arc<OrdermatchContext> { self.node.octx() }

    fn fail(&self, failing: Failing) {
        match failing {
            Failing::Fee => *self.fee.lock().unwrap() = Read::Fails,
            Failing::Balance => *self.balance.lock().unwrap() = Read::Fails,
        }
    }

    fn reads_work(&self) {
        *self.fee.lock().unwrap() = Read::Works;
        *self.balance.lock().unwrap() = Read::Works;
    }

    /// One pass of the step for the missing own orders.
    fn pass(&self) { block_on(reconcile_missing_own_maker_orders(&self.node.ctx, &self.octx())); }

    /// The two steps of a pass of the order loop that this file is about, in the loop's order: the matches that timed
    /// out are dropped, then the step for the missing own orders runs.
    fn order_loop_pass(&self) {
        block_on(handle_timed_out_maker_matches(self.node.ctx.clone(), &self.octx()));
        self.pass();
    }

    /// Makes every match of the order older than [`ORDER_MATCH_TIMEOUT`].
    fn age_matches(&self) {
        let order = self.octx().maker_orders_ctx.lock().get_order(&self.uuid()).unwrap();
        let mut order = block_on(order.lock());
        for order_match in order.matches.values_mut() {
            order_match.last_updated = now_ms() - (ORDER_MATCH_TIMEOUT + 1) * 1000;
        }
    }

    /// Removes the order from the own order book, as the order book can lose it.
    fn remove_from_book(&self) {
        let octx = self.octx();
        let mut orderbook = octx.orderbook.lock();
        let (_, op) = orderbook.index_remove(self.uuid()).unwrap();
        orderbook.queue_trie_ops(&octx.trie_ops_tx, vec![op]);
    }

    /// The maximum volume of the order's entry in the own order book.
    fn book_volume(&self) -> MmNumber {
        let volume = self.octx().orderbook.lock().order_set[&self.uuid()].max_volume.clone();
        MmNumber::from(volume)
    }

    /// A pause of the pair BASE:REL, by the coin REL, and its end: two rounds of the check loop.
    fn pause_and_resume(&self) {
        let (ctx, octx) = (self.node.ctx.clone(), self.octx());
        let not_ready = mock_rel_readiness();
        block_on(refresh_maker_pauses(&ctx, &octx));
        assert!(pair_is_paused(&octx, "BASE:REL"));
        *not_ready.lock().unwrap() = false;
        block_on(refresh_maker_pauses(&ctx, &octx));
        assert!(!pair_is_paused(&octx, "BASE:REL"));
        octx.wait_trie_ops_flushed();
    }

    fn listed(&self) -> bool { self.octx().maker_orders_ctx.lock().contains_key(&self.uuid()) }

    fn stored(&self) -> bool {
        let stored = block_on(MyOrdersStorage::new(self.node.ctx.clone()).load_active_maker_orders()).unwrap();
        stored.iter().any(|order| order.uuid == self.uuid())
    }

    fn in_book(&self) -> bool { self.octx().orderbook.lock().order_set.contains_key(&self.uuid()) }

    fn state(&self) -> MakerOrder {
        let order = self.octx().maker_orders_ctx.lock().get_order(&self.uuid()).unwrap();
        let state = block_on(order.lock()).clone();
        state
    }

    /// The lines logged about kept orders that name this order.
    fn lines(&self) -> Vec<String> {
        let uuid = common::log::id_for_log(&self.uuid()).to_string();
        let lines = self.octx().failed_read_keep.lock().lines();
        lines.into_iter().filter(|line| line.contains(&uuid)).collect()
    }

    /// The order in the answer of `my_orders`; `order_status` says the same.
    fn shown(&self) -> Json {
        let listed = block_on(my_orders_core(self.node.ctx.clone(), MyOrdersRequest {})).unwrap();
        let listed = json::to_value(&listed).unwrap()["maker_orders"][self.uuid().to_string()].clone();
        let request = json::from_value(json!({ "uuid": self.uuid() })).unwrap();
        let status = block_on(order_status_core(self.node.ctx.clone(), request)).unwrap();
        assert_eq!(json::to_value(&status).unwrap()["order"], listed);
        listed
    }

    fn request(&self) {
        let request = request_for(&self.order);
        block_on(process_taker_request(
            self.node.ctx.clone(),
            H256Json::default(),
            request,
        ));
    }

    /// Asserts that the order is kept: listed and stored, out of the order book, shown with the reason, and without an
    /// answer to a request (another order may answer it).
    fn assert_kept(&mut self, case: &str) {
        assert!(self.listed(), "not cancelled, {case}");
        assert!(self.stored(), "{case}");
        assert!(!self.in_book(), "{case}");
        assert!(failed_read_keep::is_kept(&self.octx(), &self.uuid()), "{case}");
        let shown = self.shown();
        assert_eq!(shown["paused"], json!(true), "{case}");
        assert_eq!(shown["paused_reason"], json!(REASON), "{case}");
        assert!(self.node.published().is_empty(), "nothing is published, {case}");
        let (uuid, matches) = (self.uuid(), self.state().matches.len());
        self.request();
        let answers = self.node.published().into_iter().filter(|message| {
            matches!(message, OrdermatchMessage::MakerReserved(reserved) if Uuid::from(reserved.maker_order_uuid) == uuid)
        });
        assert_eq!(answers.count(), 0, "no answer to a request, {case}");
        assert_eq!(self.state().matches.len(), matches, "{case}");
    }
}

/// The coin REL is not ready while the flag is set, every other coin is.
fn mock_rel_readiness() -> Arc<Mutex<bool>> {
    let not_ready = Arc::new(Mutex::new(true));
    let shared = not_ready.clone();
    TestCoin::swap_evidence_ready.mock_safe(move |coin| {
        let result = match *shared.lock().unwrap() && coin.ticker() == "REL" {
            true => Err(not_ready_text("REL", NotReadyKind::TooFewHostsAnswering)),
            false => Ok(()),
        };
        MockResult::Return(Box::pin(async move { result }))
    });
    not_ready
}

/// The created message of the order among `published`, the only message expected.
fn created_of(published: &[OrdermatchMessage]) -> new_protocol::MakerOrderCreated {
    match published {
        [OrdermatchMessage::MakerOrderCreated(created)] => created.clone(),
        other => panic!("one created message expected, got {} messages", other.len()),
    }
}

/// Tests 1 and 2: a restored order whose fee read, or balance read, fails with a server error is neither cancelled nor
/// announced in three passes, is shown with the reason, gets no answer, and is logged once without the server's text.
/// Once the read works it is announced as created, with the same uuid, and matches.
fn a_restored_order_is_kept_while_its_volume_cannot_be_read(failing: Failing) {
    let case = format!("{failing:?}");
    let mut lab = Lab::restarted(json!({}));
    lab.fail(failing);
    for _ in 0..3 {
        lab.pass();
    }
    lab.assert_kept(&case);
    let lines = lab.lines();
    assert_eq!(lines.len(), 1, "one warning in three passes: {lines:?}");
    assert!(!lines[0].contains("server.example"), "{case}");

    lab.reads_work();
    lab.pass();
    lab.octx().wait_trie_ops_flushed();
    let created = created_of(&lab.node.published());
    assert_eq!(Uuid::from(created.uuid), lab.uuid(), "{case}");
    assert_eq!(MmNumber::from(created.max_volume), MmNumber::from(10), "{case}");
    assert_eq!(MmNumber::from(created.min_volume), MmNumber::from(1), "{case}");
    assert!(lab.in_book(), "{case}");
    assert!(!failed_read_keep::is_kept(&lab.octx(), &lab.uuid()), "{case}");
    let shown = lab.shown();
    assert_eq!(
        (shown.get("paused"), shown.get("paused_reason")),
        (None, None),
        "{case}"
    );
    lab.request();
    assert_eq!(count_of(&lab.node.published(), is_reserved), 1, "{case}");
    assert_eq!(lab.lines().len(), 1, "{case}");
}

/// Test 1.
#[test]
fn a_restored_order_whose_fee_cannot_be_read_is_kept() {
    a_restored_order_is_kept_while_its_volume_cannot_be_read(Failing::Fee);
}

/// Test 2.
#[test]
fn a_restored_order_whose_balance_cannot_be_read_is_kept() {
    a_restored_order_is_kept_while_its_volume_cannot_be_read(Failing::Balance);
}

/// Test 3: a balance too small cancels as before: the fee read says so, or the available volume is below the order's
/// minimum. The order was never announced, so nothing is published.
#[test]
fn a_balance_too_small_cancels_as_before() {
    for too_small_by_fee in [true, false] {
        let mut lab = Lab::restarted(json!({}));
        match too_small_by_fee {
            true => *lab.fee.lock().unwrap() = Read::TooSmall,
            false => *lab.spendable.lock().unwrap() = "0.5",
        }
        lab.pass();
        assert!(!lab.listed(), "{too_small_by_fee}");
        assert!(!lab.stored(), "{too_small_by_fee}");
        assert!(lab.node.published().is_empty(), "{too_small_by_fee}");
        assert!(lab.lines().is_empty(), "{too_small_by_fee}");
        assert!(!failed_read_keep::is_kept(&lab.octx(), &lab.uuid()));
    }
}

/// Test 4: with the switch `false` the order of test 1 is cancelled by the first pass, as in the reference. Only a JSON
/// `false` turns the switch off, any other value leaves it on.
#[test]
fn with_the_switch_off_a_failed_read_cancels() {
    for failing in [Failing::Fee, Failing::Balance] {
        let mut lab = Lab::restarted(json!({ "keep_order_on_failed_read": false }));
        lab.fail(failing);
        lab.pass();
        assert!(!lab.listed(), "{failing:?}");
        assert!(!lab.stored(), "{failing:?}");
        assert!(lab.node.published().is_empty(), "{failing:?}");
        assert!(lab.lines().is_empty(), "{failing:?}");
    }

    for (value, on) in [
        (None, true),
        (Some(json!(true)), true),
        (Some(json!(false)), false),
        (Some(json!("false")), true),
        (Some(json!(0)), true),
        (Some(json!(null)), true),
    ] {
        let conf = match &value {
            Some(value) => json!({ "keep_order_on_failed_read": value }),
            None => json!({}),
        };
        let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
        assert_eq!(
            failed_read_keep::keep_order_on_failed_read_enabled(&ctx),
            on,
            "{value:?}"
        );
    }
}

/// Test 5: the end of a pause does not announce an order fully reserved by a match, and the step for the missing own
/// orders leaves the order alone while the match has not connected, so a failed read does not keep it then. Once the
/// match has timed out, the order, which the order book has lost meanwhile, is kept after a failed read, as in test 1.
#[test]
fn a_fully_reserved_order_is_kept_after_a_failed_read_once_its_match_timed_out() {
    let mut lab = Lab::restarted(json!({}));
    lab.pass();
    assert_eq!(life_of(&lab.node.published(), &lab.uuid()), vec!["created"]);
    lab.request();
    assert_eq!(
        count_of(&lab.node.published(), is_reserved),
        1,
        "the whole volume is reserved"
    );
    assert_eq!(lab.state().available_amount(), MmNumber::from(0));

    lab.pause_and_resume();
    assert!(
        lab.node.published().is_empty(),
        "the end of the pause announces nothing"
    );
    assert!(lab.in_book());

    lab.remove_from_book();
    lab.fail(Failing::Fee);
    for _ in 0..3 {
        lab.pass();
    }
    assert!(lab.listed() && lab.stored() && !lab.in_book());
    assert!(!failed_read_keep::is_kept(&lab.octx(), &lab.uuid()));
    assert!(lab.lines().is_empty());
    assert!(lab.node.published().is_empty());

    lab.age_matches();
    lab.order_loop_pass();
    assert!(lab.state().matches.is_empty(), "the match timed out");
    lab.assert_kept("after the match timed out");
    assert_eq!(lab.lines().len(), 1);
}

/// Test 5a: a user's update, a balance that lowers the volume and a raised minimum change a kept order and publish
/// nothing; the announcement once the volume can be read is a created message with the new figures.
#[test]
fn a_kept_order_is_changed_without_a_message() {
    let mut lab = Lab::restarted(json!({}));
    let (ctx, octx) = (lab.node.ctx.clone(), lab.octx());
    lab.fail(Failing::Balance);
    lab.pass();
    lab.assert_kept("before the changes");

    let request = json::from_value(json!({ "uuid": lab.uuid(), "new_price": 2 })).unwrap();
    block_on(update_maker_order_core(ctx.clone(), request)).unwrap();
    assert!(lab.node.published().is_empty(), "the user's update");

    let handler = BalanceUpdateOrdermatchHandler::new(ctx.clone());
    let coin = coins::MmCoinEnum::Test(TestCoin::new("BASE"));
    block_on(handler.balance_updated(&coin, &"5".parse().unwrap()));
    assert!(lab.node.published().is_empty(), "the balance watch");

    octx.saved_floor_pending.lock().insert(lab.uuid());
    let raised = block_on(enforce_floor_on_saved_orders_with(&ctx, &octx, &|_| {
        Some(MmNumber::from(2))
    }));
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert!(lab.node.published().is_empty(), "the raised minimum");

    let state = lab.state();
    assert_eq!(
        (
            state.price.clone(),
            state.max_base_vol.clone(),
            state.min_base_vol.clone()
        ),
        (MmNumber::from(2), MmNumber::from("4.9"), MmNumber::from(2))
    );
    assert!(!lab.in_book());
    lab.assert_kept("after the changes");

    lab.reads_work();
    lab.pass();
    let created = created_of(&lab.node.published());
    assert_eq!(Uuid::from(created.uuid), lab.uuid());
    assert_eq!(MmNumber::from(created.price), MmNumber::from(2));
    assert_eq!(MmNumber::from(created.max_volume), MmNumber::from("4.9"));
    assert_eq!(MmNumber::from(created.min_volume), MmNumber::from(2));
}

/// Test 6: a kept order can be cancelled, and the cancellation is announced as for any order.
#[test]
fn a_kept_order_can_be_cancelled() {
    let mut lab = Lab::restarted(json!({}));
    lab.fail(Failing::Fee);
    lab.pass();
    lab.assert_kept("before the cancellation");
    block_on(cancel_order(lab.node.ctx.clone(), CancelOrderReq { uuid: lab.uuid() })).unwrap();
    assert_eq!(life_of(&lab.node.published(), &lab.uuid()), vec!["cancelled"]);
    assert!(!lab.listed());
    assert!(!lab.stored());
    assert!(!failed_read_keep::is_kept(&lab.octx(), &lab.uuid()));
}

/// The end of a pause does not announce a kept order: the step for the missing own orders reads it again first.
#[test]
fn the_end_of_a_pause_leaves_a_kept_order_to_the_step() {
    let mut lab = Lab::restarted(json!({}));
    let (ctx, octx) = (lab.node.ctx.clone(), lab.octx());
    lab.fail(Failing::Fee);
    lab.pass();
    lab.assert_kept("before the pause");
    // Another order of the pair, announced: the end of the pause announces it again.
    let other = announceable("BASE", "REL");
    add_maker(&lab.node, &other);
    {
        let own = octx.maker_orders_ctx.lock().get_order(&other.uuid).unwrap();
        let own = block_on(own.lock());
        maker_order_created_p2p_notify(ctx.clone(), &own, vec![], vec![]);
    }
    assert_eq!(life_of(&lab.node.published(), &other.uuid), vec!["created"]);

    let not_ready = mock_rel_readiness();
    block_on(refresh_maker_pauses(&ctx, &octx));
    *not_ready.lock().unwrap() = false;
    block_on(refresh_maker_pauses(&ctx, &octx));
    let published = lab.node.published();
    assert_eq!(
        life_of(&published, &other.uuid),
        vec!["created"],
        "the other order of the pair"
    );
    assert!(life_of(&published, &lab.uuid()).is_empty());
    lab.assert_kept("after the pause");
}

/// The step for the missing own orders and the end of a pause, for an order with a match that has not connected.
#[path = "ongoing_match_tests.rs"]
mod ongoing_match_tests;
