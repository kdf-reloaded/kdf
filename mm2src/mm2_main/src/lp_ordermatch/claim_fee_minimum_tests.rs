//! Plan `swap-minimum-for-claim-fee` on a node: the own maker orders follow the limits of their coins for the claim fee.
//! The limits come from a script, the clock of the state is moved, and what the node publishes is read from its P2P
//! channel. No wait and no network. The rules of the state alone are tested in `claim_fee_minimum`.

use super::maker_publication_tests::{node as peer_node, pubkey_of};
use super::tendermint_saved_orders::{add_maker, announceable, announced, conf_with_a_wallet_only_test_coin, count_of,
                                     is_reserved, life_of, mock_balance, request_for, Restart, TEST_COINS};
use super::*;
use crate::mm2::lp_ordermatch::claim_fee_minimum::{ESTIMATE_KEPT_MS, ORDER_PACE_MS, WAITING_ENDS_MS};
use crate::mm2::lp_ordermatch::new_protocol::OrdermatchMessage;
use coins::claim_fee_limit::{ClaimFeeLimit, ClaimFeeLimitSource};
use coins::{MarketCoinOps, SpendSafeAmountError};

/// What a coin answers when its limit is read.
#[derive(Clone, Copy)]
enum Answer {
    Limit(&'static str),
    NoEstimate(&'static str),
    Error,
    Silent,
}

/// The coins that have a limit, each with its answer. A coin that is not here has none.
type Script = Arc<Mutex<HashMap<&'static str, Answer>>>;

fn amount(amount: &str) -> MmNumber { MmNumber::from(amount.parse::<BigDecimal>().unwrap()) }

struct Lab {
    node: Restart,
    script: Script,
    /// The tickers whose balance was read.
    balance_reads: Arc<Mutex<Vec<String>>>,
    /// The tickers whose limit was read.
    limit_reads: Arc<Mutex<Vec<String>>>,
}

impl Lab {
    /// A node with the test coins active, of which those of `script` have a limit, and a spendable balance of 200.
    fn new(script: &[(&'static str, Answer)]) -> Lab { Lab::with_conf(script, json!({})) }

    fn with_conf(script: &[(&'static str, Answer)], conf: Json) -> Lab {
        let lab = Lab::inactive(script, conf);
        lab.node.activate(&TEST_COINS);
        lab
    }

    /// The same before any coin is active.
    fn inactive(script: &[(&'static str, Answer)], mut conf: Json) -> Lab {
        conf["coins"] = conf_with_a_wallet_only_test_coin();
        let balance_reads = mock_balance("200");
        TestCoin::get_receiver_trade_fee.mock_safe(|coin, _stage| {
            let fee = coins::TradeFee {
                coin: coin.ticker().to_owned(),
                amount: 0.into(),
                paid_from_trading_vol: false,
            };
            MockResult::Return(Box::new(futures01::future::ok(fee)))
        });
        let script: Script = Arc::new(Mutex::new(script.iter().copied().collect()));
        let shared = script.clone();
        TestCoin::claim_fee_limit_applies.mock_safe(move |coin, multiple| {
            MockResult::Return(multiple > 0 && shared.lock().unwrap().contains_key(coin.ticker()))
        });
        let limit_reads: Arc<Mutex<Vec<String>>> = Default::default();
        let (shared, reads) = (script.clone(), limit_reads.clone());
        TestCoin::claim_fee_limit.mock_safe(move |coin, multiple| {
            let answer = shared.lock().unwrap().get(coin.ticker()).copied();
            if answer.is_some() && multiple > 0 {
                reads.lock().unwrap().push(coin.ticker().to_owned());
            }
            let of = |limit: &str, source| {
                Ok(Some(ClaimFeeLimit {
                    limit: amount(limit),
                    source,
                }))
            };
            let answer = match answer.filter(|_| multiple > 0) {
                None => Ok(None),
                Some(Answer::Limit(limit)) => of(limit, ClaimFeeLimitSource::Estimate),
                Some(Answer::NoEstimate(limit)) => of(limit, ClaimFeeLimitSource::NoEstimate),
                Some(Answer::Error) => MmError::err(SpendSafeAmountError::EstimateUnavailable(
                    "server.example refused".to_owned(),
                )),
                Some(Answer::Silent) => return MockResult::Return(Box::pin(futures::future::pending())),
            };
            MockResult::Return(Box::pin(async move { answer }))
        });
        Lab {
            node: Restart::with_conf(conf),
            script,
            balance_reads,
            limit_reads,
        }
    }

    fn set(&self, ticker: &'static str, answer: Answer) { self.script.lock().unwrap().insert(ticker, answer); }

    fn octx(&self) -> Arc<OrdermatchContext> { self.node.octx() }

    fn pass_time(&self, ms: u64) { self.octx().claim_fee_minimum.lock().clock_ahead_ms += ms; }

    /// The round of the check loop.
    fn round(&self) { block_on(refresh_maker_pauses(&self.node.ctx, &self.octx())); }

    /// The step for the missing own orders.
    fn announce_missing(&self) { block_on(reconcile_missing_own_maker_orders(&self.node.ctx, &self.octx())); }

    /// The lines of the claim fee state, then those about orders kept after a failed read (`failed_read_keep`).
    fn lines(&self) -> Vec<String> {
        let mut lines = self.octx().claim_fee_minimum.lock().lines();
        lines.extend(self.octx().failed_read_keep.lock().lines());
        lines
    }

    /// The lines about the order.
    fn lines_of(&self, uuid: &Uuid) -> Vec<String> {
        let uuid = common::log::id_for_log(uuid).to_string();
        self.lines().into_iter().filter(|line| line.contains(&uuid)).collect()
    }

    /// The order in the own order book.
    fn in_book(&self, uuid: &Uuid) -> Option<OrderbookItem> { self.octx().orderbook.lock().find_order_by_uuid(uuid) }

    fn min_in_book(&self, uuid: &Uuid) -> Option<MmNumber> {
        self.in_book(uuid).map(|item| MmNumber::from(item.min_volume))
    }

    fn own(&self, uuid: &Uuid) -> Arc<AsyncMutex<MakerOrder>> {
        self.octx().maker_orders_ctx.lock().get_order(uuid).unwrap()
    }

    fn state_of(&self, uuid: &Uuid) -> MakerOrder { block_on(self.own(uuid).lock()).clone() }

    /// Adds the order and brings it to the peers as the loops do. What was published is returned.
    fn announce(&mut self, order: &MakerOrder) -> Vec<OrdermatchMessage> {
        add_maker(&self.node, order);
        self.announce_missing();
        self.round();
        self.announce_missing();
        self.octx().wait_trie_ops_flushed();
        self.node.published()
    }

    fn request(&self, request: TakerRequest) {
        block_on(process_taker_request(
            self.node.ctx.clone(),
            H256Json::default(),
            request,
        ));
    }

    fn update(&self, uuid: &Uuid, change: Json) -> Json {
        let mut request = json!({ "uuid": uuid });
        for (key, value) in change.as_object().unwrap() {
            request[key] = value.clone();
        }
        let request = json::from_value(request).unwrap();
        json::to_value(block_on(update_maker_order_core(self.node.ctx.clone(), request)).unwrap()).unwrap()
    }

    fn setprice(&self, volume: i32) -> Json { self.try_setprice(volume).unwrap() }

    fn try_setprice(&self, volume: i32) -> Result<Json, MmError<SetPriceError>> {
        let request = json::from_value(json!({
            "base": "BASE", "rel": "REL", "price": 1, "volume": volume, "min_volume": 1,
            "cancel_previous": false, "save_in_history": false
        }))
        .unwrap();
        block_on(set_price_core(self.node.ctx.clone(), request)).map(|answer| json::to_value(answer).unwrap())
    }

    /// The order in the answer of `my_orders`; `order_status` says the same.
    fn shown(&self, uuid: &Uuid) -> Json {
        let listed = block_on(my_orders_core(self.node.ctx.clone(), MyOrdersRequest {})).unwrap();
        let listed = json::to_value(&listed).unwrap()["maker_orders"][uuid.to_string()].clone();
        let request = json::from_value(json!({ "uuid": uuid })).unwrap();
        let status = block_on(order_status_core(self.node.ctx.clone(), request)).unwrap();
        assert_eq!(json::to_value(&status).unwrap()["order"], listed);
        listed
    }
}

fn order_of(volume: i32) -> MakerOrder {
    MakerOrder {
        max_base_vol: volume.into(),
        ..announceable("BASE", "REL")
    }
}

/// The minimum volumes of the created and the updated messages, in order; `None` for an update without one.
fn mins(published: &[OrdermatchMessage]) -> Vec<Option<MmNumber>> {
    published
        .iter()
        .filter_map(|message| match message {
            OrdermatchMessage::MakerOrderCreated(created) => Some(Some(created.min_volume.clone().into())),
            OrdermatchMessage::MakerOrderUpdated(updated) => Some(updated.new_min_volume()),
            _ => None,
        })
        .collect()
}

fn uuid_of(answer: &Json) -> Uuid { answer["uuid"].as_str().unwrap().parse().unwrap() }

/// A match of `order` for `volume` that has started no swap yet.
fn ongoing_match(order: &MakerOrder, volume: i32) -> MakerMatch {
    let request = request_for(order);
    MakerMatch {
        reserved: MakerReserved {
            base: order.base.clone(),
            rel: order.rel.clone(),
            base_amount: volume.into(),
            rel_amount: volume.into(),
            sender_pubkey: H256Json::default(),
            dest_pub_key: H256Json::default(),
            maker_order_uuid: order.uuid,
            taker_order_uuid: request.uuid,
            conf_settings: None,
            base_protocol_info: None,
            rel_protocol_info: None,
            swap_version: SwapVersion::default(),
        },
        request,
        connect: None,
        connected: None,
        last_updated: now_ms(),
    }
}

/// Test 4: the created and the updated message carry the limit where it is above the order's own minimum, the order and
/// its record in the storage keep their own one, and the answers show both.
#[test]
fn a_raised_minimum_is_published_and_the_order_keeps_its_own() {
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let order = order_of(100);
    lab.node.save(&[&order], &[]);
    let published = lab.announce(&order);
    assert_eq!(announced(&published), vec![order.uuid]);
    assert_eq!(mins(&published), vec![Some(5.into())]);

    // A moved limit: an update with the new minimum. A later message without one says nothing about it.
    lab.pass_time(ORDER_PACE_MS);
    lab.set("BASE", Answer::Limit("7.5"));
    lab.round();
    assert_eq!(mins(&lab.node.published()), vec![Some(amount("7.5"))]);
    assert_eq!(lab.min_in_book(&order.uuid), Some(amount("7.5")));
    lab.round();
    assert!(lab.node.published().is_empty(), "nothing has changed");
    let answer = lab.update(&order.uuid, json!({ "new_price": 2 }));
    assert_eq!(mins(&lab.node.published()), vec![None]);

    for shown in [answer, lab.shown(&order.uuid)] {
        assert_eq!(shown["min_base_vol"], json!("1"));
        assert_eq!(shown["published_min_base_vol"], json!("7.5"));
        assert_eq!(shown.get("paused"), None);
    }
    assert_eq!(lab.state_of(&order.uuid).min_base_vol, MmNumber::from(1));
    let stored = block_on(MyOrdersStorage::new(lab.node.ctx.clone()).load_active_maker_orders()).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].min_base_vol, MmNumber::from(1));
    let stored = std::fs::read_to_string(my_maker_order_file_path(&lab.node.ctx, &order.uuid)).unwrap();
    assert!(!stored.contains("published_min_base_vol"));
    // One line per change of the limit, none about the order.
    assert_eq!(lab.lines().len(), 2, "{:?}", lab.lines());
}

/// Test 4: the three places that cancel an order for its volume read its own minimum. An order that is partly filled
/// below the limit is hidden and stays; one below its own minimum is cancelled as without a limit.
#[test]
fn a_partly_filled_order_is_hidden_and_one_below_its_own_minimum_is_cancelled() {
    for (left, cancelled) in [(3, false), (1, false), (0, true)] {
        let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
        let order = order_of(100);
        lab.announce(&order);
        block_on(lab.own(&order.uuid).lock()).max_base_vol = left.into();
        block_on(check_balance_for_maker_orders(lab.node.ctx.clone(), &lab.octx()));
        lab.round();
        assert_eq!(
            lab.octx().maker_orders_ctx.lock().contains_key(&order.uuid),
            !cancelled,
            "{left}"
        );
        let life: &[&str] = if cancelled { &["cancelled"] } else { &[] };
        assert_eq!(life_of(&lab.node.published(), &order.uuid), life, "{left}");
        assert!(lab.in_book(&order.uuid).is_none(), "{left}");
        assert_eq!(lab.octx().claim_fee_minimum.lock().has_record(&order.uuid), !cancelled);
    }
}

/// Tests 4 and 5: a balance that supports less than the limit, but not less than the own minimum, hides the order: no
/// update with the smaller volume leaves. The other two places cancel by the own minimum only.
#[test]
fn a_balance_below_the_limit_hides_the_order() {
    for (balance, cancelled) in [("4", false), ("0.5", true)] {
        let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
        let order = order_of(100);
        lab.announce(&order);
        let handler = BalanceUpdateOrdermatchHandler::new(lab.node.ctx.clone());
        let coin = coins::MmCoinEnum::Test(TestCoin::new("BASE"));
        block_on(handler.balance_updated(&coin, &balance.parse().unwrap()));
        let published = lab.node.published();
        let life: &[&str] = if cancelled { &["cancelled"] } else { &[] };
        assert_eq!(life_of(&published, &order.uuid), life);
        assert_eq!(published.len(), life.len(), "no update leaves");
        assert!(lab.in_book(&order.uuid).is_none());
        assert_eq!(lab.octx().maker_orders_ctx.lock().contains_key(&order.uuid), !cancelled);
    }
}

/// Test 5: hiding takes the order out of the order book and the trie without a message and without an entry in the
/// cancellation guard, keeps its key among the own ones, and drops the message of the order that waits in the outbox.
/// The step for the missing orders leaves it alone without a balance read, a request for it gets no answer, and it can
/// still be cancelled, which is announced.
#[test]
fn a_hidden_order_is_out_of_the_book_and_only_that() {
    // The budget of the outbox is one message.
    let conf = json!({ "maker_update_coalescing": true, "maker_update_rate_max": 0.1 });
    for waits_in_the_outbox in [false, true] {
        let mut lab = Lab::with_conf(&[("BASE", Answer::Limit("5"))], conf.clone());
        if waits_in_the_outbox {
            let filler = announceable("OTHER", "REL");
            assert_eq!(lab.announce(&filler).len(), 1, "the budget is used up");
        }
        let key = SerializableSecp256k1Keypair::random();
        let pubkey = hex::encode(key.public_slice());
        let order = MakerOrder {
            // The outbox is one per key: the message of the order has to share that of the filler to wait.
            p2p_privkey: (!waits_in_the_outbox).then_some(key),
            ..order_of(10)
        };
        let published = lab.announce(&order);
        assert_eq!(announced(&published).len(), usize::from(!waits_in_the_outbox));
        let octx = lab.octx();
        let pubkey = match waits_in_the_outbox {
            true => hex::encode(lab.node.ctx.secp256k1_key_pair().public_slice()),
            false => pubkey,
        };
        let pending = || octx.maker_outbox.outboxes.lock().pending_of(&pubkey);
        assert_eq!(pending(), usize::from(waits_in_the_outbox));
        assert!(trie_value_of(&octx, &pubkey, "BASE:REL", &order.uuid).is_some());

        lab.pass_time(ORDER_PACE_MS);
        lab.set("BASE", Answer::Limit("11"));
        lab.round();
        octx.wait_trie_ops_flushed();
        assert!(lab.in_book(&order.uuid).is_none());
        assert_eq!(trie_value_of(&octx, &pubkey, "BASE:REL", &order.uuid), None);
        assert_eq!(pending(), 0, "the waiting message is dropped");
        assert!(lab.node.published().is_empty());
        {
            let orderbook = octx.orderbook.lock();
            assert!(!orderbook.recently_cancelled.contains_key(&(order.uuid, pubkey.clone())));
            assert_eq!(orderbook.my_p2p_pubkeys.contains(&pubkey), !waits_in_the_outbox);
        }
        assert_eq!(lab.lines_of(&order.uuid).len(), 1);

        lab.balance_reads.lock().unwrap().clear();
        for _ in 0..3 {
            lab.announce_missing();
        }
        assert!(lab.balance_reads.lock().unwrap().is_empty(), "the order costs no read");
        lab.request(request_for(&order));
        assert!(lab.node.published().is_empty(), "no answer");
        assert!(lab.state_of(&order.uuid).matches.is_empty());
        let shown = lab.shown(&order.uuid);
        assert_eq!(shown["paused"], json!(true));
        assert_eq!(
            shown["paused_reason"],
            json!("BASE: the order is hidden, its volume is below the least one for the claim fee, 11 BASE now")
        );
        assert_eq!(shown.get("published_min_base_vol"), None);

        block_on(cancel_order(lab.node.ctx.clone(), CancelOrderReq { uuid: order.uuid })).unwrap();
        assert_eq!(life_of(&lab.node.published(), &order.uuid), vec!["cancelled"]);
        assert!(!octx.claim_fee_minimum.lock().has_record(&order.uuid));
    }
}

/// The match of a request: the amount is compared with the effective minimum volume, not with the order's own, on either
/// side of the request; a request that the first order cannot take may match another one.
#[test]
fn a_request_below_the_effective_minimum_does_not_match() {
    let mut lab = Lab::new(&[("REL", Answer::Limit("5"))]);
    let order = order_of(100);
    lab.announce(&order);
    let of = |volume: &str, action| {
        let mut request = request_for(&order);
        if let TakerAction::Sell = action {
            std::mem::swap(&mut request.base, &mut request.rel);
        }
        request.base_amount = amount(volume);
        request.rel_amount = amount(volume);
        request.action = action;
        request
    };
    for volume in ["1", "4.99999999"] {
        for action in [TakerAction::Buy, TakerAction::Sell] {
            lab.request(of(volume, action));
            assert!(lab.node.published().is_empty(), "{volume}");
        }
    }
    lab.request(of("5", TakerAction::Sell));
    assert_eq!(count_of(&lab.node.published(), is_reserved), 1);

    // A hidden order beside one that is not: the request goes to the other, whichever comes first.
    let mut lab = Lab::new(&[("REL", Answer::Limit("5"))]);
    let (small, large) = (order_of(4), order_of(100));
    lab.announce(&small);
    lab.announce(&large);
    for _ in 0..8 {
        lab.request(of("5", TakerAction::Buy));
        assert_eq!(count_of(&lab.node.published(), is_reserved), 1);
    }
    assert!(lab.state_of(&small.uuid).matches.is_empty());
}

/// Test 6a: an update whose request names a minimum volume below the effective one, which has not changed: the message
/// carries the effective one, so peers do not fall back to the order's own.
#[test]
fn an_update_with_a_minimum_of_its_own_carries_the_effective_one() {
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let order = order_of(100);
    lab.announce(&order);
    let answer = lab.update(&order.uuid, json!({ "min_volume": 2 }));
    assert_eq!(mins(&lab.node.published()), vec![Some(5.into())]);
    assert_eq!(lab.min_in_book(&order.uuid), Some(5.into()));
    assert_eq!(answer["min_base_vol"], json!("2"));
    assert_eq!(answer["published_min_base_vol"], json!("5"));
    assert_eq!(lab.state_of(&order.uuid).min_base_vol, MmNumber::from(2));
    // Above the limit the own one counts.
    let answer = lab.update(&order.uuid, json!({ "min_volume": 6 }));
    assert_eq!(mins(&lab.node.published()), vec![Some(6.into())]);
    assert_eq!(answer.get("published_min_base_vol"), None);
}

/// Hides `order` of a volume of 10 by a limit that has just moved, and moves the limit back by less than a half. The
/// pace of the moved limits runs from now on.
fn hidden_a_moment_ago(lab: &mut Lab, order: &MakerOrder) {
    assert_eq!(announced(&lab.announce(order)), vec![order.uuid]);
    lab.pass_time(ORDER_PACE_MS);
    lab.set("BASE", Answer::Limit("12"));
    lab.round();
    assert!(lab.in_book(&order.uuid).is_none());
    assert!(lab.node.published().is_empty());
}

/// A hidden order that the round has decided to show again is matched only once the step for the missing own orders has
/// announced it: until then a peer may still hold an old copy of it, and a request for it gets no answer.
#[test]
fn an_order_left_to_the_missing_order_step_does_not_match_yet() {
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let order = order_of(10);
    hidden_a_moment_ago(&mut lab, &order);
    lab.pass_time(ORDER_PACE_MS);
    lab.set("BASE", Answer::Limit("5"));
    lab.round();
    assert!(lab.in_book(&order.uuid).is_none(), "not announced by the round");
    assert_eq!(lab.shown(&order.uuid).get("paused"), None, "no longer held back");
    lab.request(request_for(&order));
    assert!(lab.node.published().is_empty(), "no answer");
    assert!(lab.state_of(&order.uuid).matches.is_empty());

    lab.announce_missing();
    assert_eq!(life_of(&lab.node.published(), &order.uuid), vec!["created"]);
    lab.request(request_for(&order));
    assert_eq!(count_of(&lab.node.published(), is_reserved), 1);
}

/// Tests 6 and 6b: a hidden order that a change of its own makes large enough is announced without the pace of the moved
/// limits, by the step for the missing orders: a user's update, a released reservation.
#[test]
fn a_hidden_order_that_becomes_large_enough_is_announced_soon() {
    // An update. The round and the update announce nothing themselves.
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let order = order_of(10);
    hidden_a_moment_ago(&mut lab, &order);
    lab.update(&order.uuid, json!({ "new_price": 2 }));
    lab.announce_missing();
    assert!(lab.node.published().is_empty(), "still too small");
    let answer = lab.update(&order.uuid, json!({ "volume_delta": 5 }));
    assert_eq!(answer["published_min_base_vol"], json!("12"));
    assert!(
        lab.node.published().is_empty(),
        "no update for peers that do not hold it"
    );
    lab.round();
    assert!(lab.node.published().is_empty(), "nor does the round announce it");
    assert_eq!(lab.shown(&order.uuid).get("paused"), None);
    lab.announce_missing();
    let published = lab.node.published();
    assert_eq!(life_of(&published, &order.uuid), vec!["created"]);
    assert_eq!(mins(&published), vec![Some(12.into())]);
    assert_eq!(lab.lines_of(&order.uuid).len(), 2, "hidden, and no longer hidden");

    // A reservation that lapses.
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let order = order_of(10);
    lab.announce(&order);
    {
        let own = lab.own(&order.uuid);
        let mut own = block_on(own.lock());
        let mut order_match = ongoing_match(&order, 8);
        order_match.last_updated = 0;
        own.matches.insert(order_match.request.uuid, order_match);
        let mut message = MakerOrderUpdated::new(order.uuid);
        message.with_new_max_volume(own.available_amount().into());
        maker_order_updated_p2p_notify(lab.node.ctx.clone(), &own, message);
    }
    assert!(lab.in_book(&order.uuid).is_none());
    block_on(handle_timed_out_maker_matches(lab.node.ctx.clone(), &lab.octx()));
    lab.announce_missing();
    assert!(lab.node.published().is_empty(), "the next round judges it");
    lab.round();
    assert!(lab.node.published().is_empty());
    lab.announce_missing();
    assert_eq!(life_of(&lab.node.published(), &order.uuid), vec!["created"]);
}

/// Test 6b: after a restart the volume of an order is above what the balance supports. The round that learns the limit
/// announces nothing: the step for the missing orders does, with the volume the balance supports.
#[test]
fn after_a_restart_the_announced_volume_is_the_one_the_balance_supports() {
    let mut lab = Lab::inactive(&[("BASE", Answer::Limit("5"))], json!({}));
    let order = order_of(1000);
    lab.node.save(&[&order], &[]);
    block_on(orders_kick_start(&lab.node.ctx)).unwrap();
    lab.node.activate(&TEST_COINS);
    lab.announce_missing();
    assert!(
        lab.balance_reads.lock().unwrap().is_empty(),
        "a waiting order costs no read"
    );
    assert!(lab.node.published().is_empty());
    let shown = lab.shown(&order.uuid);
    assert_eq!(
        shown["paused_reason"],
        json!("BASE: the claim fee is not known yet; the order is announced once it is")
    );
    lab.round();
    assert!(lab.node.published().is_empty(), "the round only changes the state");
    lab.announce_missing();
    let published = lab.node.published();
    let [OrdermatchMessage::MakerOrderCreated(created)] = published.as_slice() else {
        panic!("one created message expected");
    };
    // The balance of 200 without the fee of the payment.
    assert_eq!(MmNumber::from(created.max_volume.clone()), amount("199.9"));
    assert_eq!(MmNumber::from(created.min_volume.clone()), MmNumber::from(5));
}

/// Test 9: after a restart an order of a coin that does not answer waits, and is published with its own minimum after
/// 30 minutes, with one warning. An order that was hidden is hidden again by the first reading.
#[test]
fn after_a_restart_orders_wait_for_the_first_reading() {
    for silent in [Answer::Error, Answer::Silent] {
        let mut lab = Lab::inactive(&[("BASE", silent)], json!({}));
        let order = order_of(10);
        lab.node.save(&[&order], &[]);
        block_on(orders_kick_start(&lab.node.ctx)).unwrap();
        lab.node.activate(&TEST_COINS);
        lab.round();
        lab.announce_missing();
        lab.pass_time(WAITING_ENDS_MS - 60_000);
        lab.round();
        lab.announce_missing();
        assert!(lab.node.published().is_empty());
        lab.request(request_for(&order));
        assert!(lab.node.published().is_empty(), "a waiting order does not match");

        lab.pass_time(60_000);
        lab.round();
        lab.announce_missing();
        assert_eq!(mins(&lab.node.published()), vec![Some(1.into())]);
        lab.round();
        assert_eq!(lab.lines().len(), 1, "one warning: {:?}", lab.lines());
        assert!(!lab.lines()[0].contains("server.example"));

        // The first reading then counts at once.
        lab.set("BASE", Answer::Limit("5"));
        lab.round();
        assert_eq!(mins(&lab.node.published()), vec![Some(5.into())]);
    }

    let mut lab = Lab::inactive(&[("BASE", Answer::Limit("11"))], json!({}));
    let order = order_of(10);
    lab.node.save(&[&order], &[]);
    block_on(orders_kick_start(&lab.node.ctx)).unwrap();
    lab.node.activate(&TEST_COINS);
    for _ in 0..3 {
        lab.announce_missing();
        lab.round();
    }
    assert!(lab.node.published().is_empty());
    assert_eq!(lab.lines_of(&order.uuid).len(), 1);
    assert_eq!(lab.state_of(&order.uuid), order);
}

/// After a restart, a coin whose fee cannot be read: its order waits for 30 minutes and is then to be announced with its
/// own minimum, but the step for the missing own orders cannot read its volume either, the fee of the payment failing.
/// The order is not cancelled for that: it stays listed and stored, gets no request, is logged once, and is announced
/// once the fee can be read. A balance below its own minimum still cancels it.
#[test]
fn an_order_whose_volume_cannot_be_read_after_waiting_is_not_cancelled() {
    for too_small in [false, true] {
        let mut lab = Lab::inactive(&[("BASE", Answer::Error)], json!({}));
        let order = order_of(10);
        lab.node.save(&[&order], &[]);
        block_on(orders_kick_start(&lab.node.ctx)).unwrap();
        lab.node.activate(&TEST_COINS);
        let fee_fails = Arc::new(Mutex::new(true));
        let shared = fee_fails.clone();
        TestCoin::get_sender_trade_fee.mock_safe(move |coin, _value, _stage| {
            let ticker = coin.ticker().to_owned();
            let answer = match (*shared.lock().unwrap(), too_small) {
                (false, _) => Ok(coins::TradeFee {
                    coin: ticker,
                    amount: MmNumber::from("0.1"),
                    paid_from_trading_vol: false,
                }),
                (true, false) => MmError::err(coins::TradePreimageError::Transport(
                    "server.example: no fee estimate".to_owned(),
                )),
                (true, true) => MmError::err(coins::TradePreimageError::NotSufficientBalance {
                    coin: ticker,
                    available: 0.into(),
                    required: 1.into(),
                }),
            };
            MockResult::Return(Box::pin(async move { answer }))
        });
        lab.round();
        lab.announce_missing();
        lab.pass_time(WAITING_ENDS_MS);
        for _ in 0..3 {
            lab.round();
            lab.announce_missing();
        }
        let listed = lab.octx().maker_orders_ctx.lock().contains_key(&order.uuid);
        let stored = block_on(MyOrdersStorage::new(lab.node.ctx.clone()).load_active_maker_orders()).unwrap();
        if too_small {
            assert!(!listed, "a balance below the own minimum cancels");
            assert!(stored.is_empty());
            continue;
        }
        assert!(listed, "not cancelled");
        assert_eq!(stored.len(), 1);
        let shown = lab.shown(&order.uuid);
        assert_eq!(shown["uuid"], json!(order.uuid));
        assert_eq!(shown["paused"], json!(true));
        assert_eq!(
            shown["paused_reason"],
            json!("not announced yet: its volume could not be read; it is tried again")
        );
        assert!(lab.node.published().is_empty());
        assert!(lab.in_book(&order.uuid).is_none());
        lab.request(request_for(&order));
        assert!(lab.node.published().is_empty(), "no answer");
        let lines = lab.lines_of(&order.uuid);
        assert_eq!(lines.len(), 1, "logged once: {lines:?}");
        assert!(!lines[0].contains("server.example"));

        *fee_fails.lock().unwrap() = false;
        lab.announce_missing();
        let published = lab.node.published();
        assert_eq!(life_of(&published, &order.uuid), vec!["created"]);
        assert_eq!(mins(&published), vec![Some(MmNumber::from(1))]);
        let shown = lab.shown(&order.uuid);
        assert_eq!((shown.get("paused"), shown.get("paused_reason")), (None, None));
    }
}

/// With `keep_order_on_failed_read` set to `false`, an order that the claim fee left to the step for the missing own
/// orders is still kept when its volume cannot be read (the claim fee state has no counterpart in the reference), while
/// an order of a coin without a limit is cancelled as in the reference.
#[test]
fn with_the_switch_off_an_order_left_to_the_step_by_the_claim_fee_is_still_kept() {
    let mut lab = Lab::inactive(
        &[("BASE", Answer::Error)],
        json!({ "keep_order_on_failed_read": false }),
    );
    let held = order_of(10);
    let plain = MakerOrder {
        base: "OTHER".to_owned(),
        ..order_of(10)
    };
    lab.node.save(&[&held, &plain], &[]);
    block_on(orders_kick_start(&lab.node.ctx)).unwrap();
    lab.node.activate(&TEST_COINS);
    TestCoin::get_sender_trade_fee.mock_safe(|_coin, _value, _stage| {
        let error = coins::TradePreimageError::Transport("server.example: no fee estimate".to_owned());
        MockResult::Return(Box::pin(async move { MmError::err(error) }))
    });
    lab.round();
    lab.announce_missing();
    let listed = |uuid: &Uuid| lab.octx().maker_orders_ctx.lock().contains_key(uuid);
    assert!(!listed(&plain.uuid), "an order without a limit is cancelled");
    assert!(listed(&held.uuid), "waiting");

    lab.pass_time(WAITING_ENDS_MS);
    for _ in 0..3 {
        lab.round();
        lab.announce_missing();
    }
    assert!(listed(&held.uuid), "not cancelled");
    let shown = lab.shown(&held.uuid);
    assert_eq!(
        shown["paused_reason"],
        json!("not announced yet: its volume could not be read; it is tried again")
    );
    assert!(lab.node.published().is_empty());
    assert_eq!(lab.lines_of(&held.uuid).len(), 1);
}

/// Test 8: when the limit is read, and what a missing answer changes: a coin is read when its limit is not known and
/// every 30 minutes; one that does not answer keeps its limit and is asked again in the next round; "no estimate" keeps
/// a known limit for two hours. A coin without own orders is not read.
#[test]
fn a_limit_is_read_every_thirty_minutes_and_kept_without_an_answer() {
    let mut lab = Lab::new(&[("BASE", Answer::Limit("9")), ("OTHER", Answer::Limit("9"))]);
    let order = order_of(10);
    lab.announce(&order);
    let reads = |lab: &Lab| std::mem::take(&mut *lab.limit_reads.lock().unwrap());
    assert_eq!(reads(&lab), vec!["BASE"]);
    lab.round();
    assert!(reads(&lab).is_empty(), "the reading is young");

    lab.pass_time(ORDER_PACE_MS);
    for silent in [Answer::Error, Answer::Silent] {
        lab.set("BASE", silent);
        lab.round();
        assert_eq!(reads(&lab), vec!["BASE"], "asked again in the next round");
        assert_eq!(lab.octx().claim_fee_minimum.lock().limit_of("BASE"), Some(9.into()));
    }
    lab.set("BASE", Answer::NoEstimate("2"));
    lab.round();
    lab.round();
    assert_eq!(reads(&lab), vec!["BASE"], "no estimate is an answer");
    assert_eq!(lab.octx().claim_fee_minimum.lock().limit_of("BASE"), Some(9.into()));
    assert!(lab.node.published().is_empty(), "nothing has changed");
    lab.pass_time(ESTIMATE_KEPT_MS);
    lab.round();
    assert_eq!(mins(&lab.node.published()), vec![Some(2.into())]);
}

/// Test 8: the round leaves alone an order with an ongoing match, one of a pair that is paused for another cause and one
/// of a pair that cannot trade.
#[test]
fn the_round_skips_matched_paused_and_untradable_orders() {
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let (matched, plain) = (order_of(10), order_of(10));
    lab.announce(&matched);
    lab.announce(&plain);
    let ongoing = ongoing_match(&matched, 1);
    let match_uuid = ongoing.request.uuid;
    block_on(lab.own(&matched.uuid).lock())
        .matches
        .insert(match_uuid, ongoing);
    lab.pass_time(ORDER_PACE_MS);
    lab.set("BASE", Answer::Limit("11"));
    let unready = Arc::new(Mutex::new(true));
    let shared = unready.clone();
    TestCoin::swap_evidence_ready.mock_safe(move |coin| {
        let answer = match *shared.lock().unwrap() && coin.ticker() == "REL" {
            true => Err("REL: swap evidence not available (too few hosts)".to_owned()),
            false => Ok(()),
        };
        MockResult::Return(Box::pin(async move { answer }))
    });
    lab.round();
    assert!(lab.in_book(&plain.uuid).is_some(), "its pair is paused");
    let reason = lab.shown(&plain.uuid)["paused_reason"].clone();
    assert_eq!(reason, json!("REL: swap evidence not available (too few hosts)"));

    // The end of the pause announces the orders again: the plain one is hidden then, like the volume that is left of the
    // matched one.
    *unready.lock().unwrap() = false;
    block_on(lab.own(&matched.uuid).lock()).max_base_vol = 12.into();
    lab.round();
    assert_eq!(announced(&lab.node.published()), vec![matched.uuid]);
    assert!(lab.in_book(&plain.uuid).is_none());

    lab.pass_time(2 * ORDER_PACE_MS);
    lab.set("BASE", Answer::Limit("13"));
    lab.round();
    assert!(lab.in_book(&matched.uuid).is_some(), "a match is going on");
    block_on(lab.own(&matched.uuid).lock()).matches.clear();
    lab.round();
    assert!(lab.in_book(&matched.uuid).is_none());

    let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
    let untradable = MakerOrder {
        rel: "WONLY".to_owned(),
        ..order_of(10)
    };
    assert!(lab.announce(&untradable).is_empty());
    assert!(!lab.octx().claim_fee_minimum.lock().has_record(&untradable.uuid));
    assert_eq!(lab.shown(&untradable.uuid).get("paused"), None);
}

/// `setprice` reads the limit itself: an order above it is announced with the raised minimum, and the answer is what
/// `my_orders` shows. Since part 1 of the plan an order below it is refused and leaves nothing behind, and so is an
/// order whose limit cannot be read (CRD ch.60 R60.6.7 item 6); the first is no longer saved as hidden, the second no
/// longer saved as waiting.
#[test]
fn setprice_answers_with_the_published_minimum_or_the_reason() {
    let mut lab = Lab::new(&[("BASE", Answer::Limit("5")), ("REL", Answer::Limit("8"))]);
    let large = lab.setprice(100);
    assert_eq!(large["min_base_vol"], json!("1"));
    assert_eq!(large["published_min_base_vol"], json!("8"));
    assert_eq!(large.get("paused"), None);
    assert_eq!(mins(&lab.node.published()), vec![Some(8.into())]);
    let shown = lab.shown(&uuid_of(&large));
    for member in ["paused", "paused_reason", "min_base_vol", "published_min_base_vol"] {
        assert_eq!(shown.get(member), large.get(member), "{member}");
    }
    let small = lab.try_setprice(7).unwrap_err();
    assert!(
        matches!(small.get_inner(), SetPriceError::ClaimFeeLimitVolume { coin, .. } if coin == "REL"),
        "{small}"
    );
    assert!(lab.node.published().is_empty());
    assert_eq!(lab.octx().maker_orders_ctx.lock().len(), 1);

    let mut lab = Lab::new(&[("BASE", Answer::Error)]);
    let unreadable = lab.try_setprice(100).unwrap_err();
    assert!(
        unreadable
            .to_string()
            .contains("Cannot check the BASE coin spend safety"),
        "{unreadable}"
    );
    assert!(lab.node.published().is_empty());
    assert_eq!(lab.octx().maker_orders_ctx.lock().len(), 0);
    lab.set("BASE", Answer::Limit("5"));
    lab.setprice(100);
    assert_eq!(mins(&lab.node.published()), vec![Some(5.into())]);
}

/// A taker order that becomes a maker order is judged like every other: below the limit it is not announced.
#[test]
fn a_converted_taker_order_is_judged_too() {
    for (limit, hidden) in [("5", false), ("11", true)] {
        let mut lab = Lab::new(&[("BASE", Answer::Limit(limit))]);
        // The limit of the coin is known from another order.
        lab.announce(&order_of(100));
        let order = order_of(10);
        let mut request = request_for(&order);
        // The maker order offers what the taker order sells.
        std::mem::swap(&mut request.base, &mut request.rel);
        request.conf_settings = order.conf_settings;
        let taker = TakerOrder {
            created_at: now_ms() - 60_000,
            request,
            matches: HashMap::new(),
            order_type: OrderType::GoodTillCancelled,
            min_volume: 1.into(),
            timeout: 30,
            save_in_history: false,
            base_orderbook_ticker: None,
            rel_orderbook_ticker: None,
            p2p_privkey: None,
            request_offers_swap_v2: false,
        };
        let uuid = taker.request.uuid;
        lab.node.save(&[], &[&taker]);
        block_on(lab.octx().my_taker_orders.lock()).insert(uuid, taker);
        block_on(handle_timed_out_taker_orders(lab.node.ctx.clone(), &lab.octx()));
        assert!(lab.octx().maker_orders_ctx.lock().contains_key(&uuid));
        assert_eq!(
            announced(&lab.node.published()),
            if hidden { vec![] } else { vec![uuid] }
        );
        assert_eq!(lab.shown(&uuid).get("paused").is_some(), hidden);
    }
}

/// Test 10: without a limit, by the multiple 0, by the switch `pre_trade_spend_check` or because the coin has none, every
/// message and answer is as before, and nothing is read or logged.
#[test]
fn without_a_limit_nothing_changes() {
    let limited: &[(&'static str, Answer)] = &[("BASE", Answer::Limit("50"))];
    for (script, conf) in [
        (&[][..], json!({})),
        (limited, json!({ "min_volume_claim_fee_multiple": 0 })),
        (limited, json!({ "pre_trade_spend_check": false })),
    ] {
        let mut lab = Lab::with_conf(script, conf.clone());
        let order = order_of(10);
        let published = lab.announce(&order);
        assert_eq!(announced(&published), vec![order.uuid], "{conf}");
        assert_eq!(mins(&published), vec![Some(1.into())]);
        let priced = lab.update(&order.uuid, json!({ "new_price": 2 }));
        let resized = lab.update(&order.uuid, json!({ "min_volume": 3 }));
        let new = lab.setprice(7);
        assert_eq!(mins(&lab.node.published()), vec![None, Some(3.into()), Some(1.into())]);
        for answer in [priced, resized, new, lab.shown(&order.uuid)] {
            for member in ["paused", "paused_reason", "published_min_base_vol"] {
                assert_eq!(answer.get(member), None, "{conf}: {member}");
            }
        }
        lab.pass_time(ORDER_PACE_MS);
        lab.round();
        lab.request(TakerRequest {
            base_amount: 3.into(),
            rel_amount: 6.into(),
            ..request_for(&order)
        });
        let published = lab.node.published();
        assert_eq!((published.len(), count_of(&published, is_reserved)), (1, 1), "{conf}");
        assert!(lab.limit_reads.lock().unwrap().is_empty());
        assert!(lab.lines().is_empty());
    }
}

/// The messages the node has published since the last call, as their bytes.
fn published_bytes(lab: &mut Lab) -> Vec<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Ok(cmd) = lab.node.p2p_rx.try_recv() {
        if let AdexBehaviourCmd::PublishMsg { msg, .. } | AdexBehaviourCmd::PublishMsgFrom { msg, .. } = cmd {
            bytes.push(msg);
        }
    }
    bytes
}

/// The keep-alive of the maker's node reaches `peer`, which asks the maker for the pairs whose root is another.
fn keep_alive_reaches(lab: &Lab, peer: &MmArc) {
    let (maker_octx, peer_octx) = (lab.octx(), OrdermatchContext::from_ctx(peer).unwrap());
    maker_octx.wait_trie_ops_flushed();
    peer_octx.wait_trie_ops_flushed();
    let pubkey = pubkey_of(&lab.node.ctx);
    let roots = {
        let trie_store = maker_octx.trie_store.lock();
        advertisable_roots(&trie_store.pubkeys_state[&pubkey].trie_roots)
    };
    let keep_alive = PubkeyKeepAlive {
        trie_roots: roots,
        timestamp: now_ms() / 1000,
    };
    let request = block_on(keep_alive_sync_request(
        &peer_octx,
        &pubkey,
        keep_alive,
        true,
        SyncRequestRoot::Held,
        TRIE_CATCH_UP_BOUND_MS,
        0,
    ));
    if let Some((OrdermatchRequest::SyncPubkeyOrderbookState { trie_roots, .. }, ..)) = request {
        let answer = process_sync_pubkey_orderbook_state(lab.node.ctx.clone(), pubkey.clone(), trie_roots)
            .unwrap()
            .unwrap();
        apply_sync_answer(&peer_octx, &pubkey, answer);
        peer_octx.wait_trie_ops_flushed();
    }
}

/// Tests 6 and 7: a second node holds the maker's order and drops it once the maker has hidden it: after the
/// synchronization when another order of the maker is on the pair, by the liveness of the pair when it was the last one.
/// When the maker shows it again, within the hour in which a cancelled order would not come back, the second node has it
/// again under the same uuid.
#[test]
fn a_second_node_follows_the_hiding_and_the_showing() {
    for with_another in [true, false] {
        let mut lab = Lab::new(&[("BASE", Answer::Limit("5"))]);
        let (peer, _peer_rx) = peer_node(json!({}));
        let peer_octx = OrdermatchContext::from_ctx(&peer).unwrap();
        let held = |uuid: &Uuid| peer_octx.orderbook.lock().find_order_by_uuid(uuid);
        let (order, another) = (order_of(10), order_of(100));
        let mut own = vec![&order];
        own.extend(with_another.then_some(&another));
        for order in &own {
            add_maker(&lab.node, order);
        }
        lab.announce_missing();
        lab.round();
        lab.announce_missing();
        for bytes in published_bytes(&mut lab) {
            assert!(block_on(process_msg(peer.clone(), vec![], "peer".into(), &bytes, true)));
        }
        for order in &own {
            assert!(held(&order.uuid).is_some());
        }

        lab.pass_time(ORDER_PACE_MS);
        lab.set("BASE", Answer::Limit("11"));
        lab.round();
        assert_eq!(
            published_bytes(&mut lab).len(),
            usize::from(with_another),
            "the raised minimum"
        );
        keep_alive_reaches(&lab, &peer);
        if !with_another {
            assert!(
                held(&order.uuid).is_some(),
                "the pair is not advertised, so nothing is compared"
            );
            let window = 90;
            let maker = pubkey_of(&lab.node.ctx);
            let is_heard = peer_octx.trie_store.lock().pubkeys_state.contains_key(&maker);
            assert!(is_heard, "the peer still hears from the maker");
            peer_octx.pair_liveness.age(&maker, "BASE:REL", window + 5);
            let pruned = prune_stale_pairs(&peer, &peer_octx, "own", window, now_ms() / 1000);
            assert_eq!(pruned.len(), 1);
        }
        assert!(held(&order.uuid).is_none(), "{with_another}");
        assert_eq!(held(&another.uuid).is_some(), with_another);

        lab.pass_time(ORDER_PACE_MS);
        lab.set("BASE", Answer::Limit("5"));
        lab.round();
        lab.announce_missing();
        for bytes in published_bytes(&mut lab) {
            assert!(block_on(process_msg(peer.clone(), vec![], "peer".into(), &bytes, true)));
        }
        let again = held(&order.uuid).expect("the order is back");
        assert_eq!(MmNumber::from(again.min_volume), MmNumber::from(5));
        assert_eq!(MmNumber::from(again.max_volume), MmNumber::from(10));
        keep_alive_reaches(&lab, &peer);
        assert!(held(&order.uuid).is_some());
    }
}

#[path = "claim_fee_refusal_tests.rs"]
mod claim_fee_refusal_tests;
