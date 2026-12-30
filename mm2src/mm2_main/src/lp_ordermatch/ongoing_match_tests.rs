//! CRD ch.60 R60.4.6 item 5 and ch.51 R100 for an own maker order with a match that has not connected: the match may
//! still time out and give its volume back, so the step for the missing own orders neither cancels nor announces the
//! order until the match connects or is dropped, and the end of a pause does not announce an order whose matches leave
//! less than its minimum. The answers of the coins come from mocks and the steps are run by hand, as in the tests of
//! the parent module.

use super::*;
use common::custom_futures::FutureTimerExt;
use std::future::Future;
use std::task::{Context, Poll};

/// The longest a test waits for a step it drives by hand.
const WAIT_LIMIT_SECS: f64 = 10.;

/// A match of `order` for `volume`, as an answer to a request leaves it: not connected, updated now.
fn ongoing_match(order: &MakerOrder, volume: i32) -> MakerMatch {
    let request = TakerRequest {
        base_amount: volume.into(),
        rel_amount: volume.into(),
        ..request_for(order)
    };
    MakerMatch {
        reserved: MakerReserved {
            base: order.base.clone(),
            rel: order.rel.clone(),
            base_amount: volume.into(),
            rel_amount: volume.into(),
            sender_pubkey: H256Json::default(),
            dest_pub_key: request.sender_pubkey,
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

/// Adds `order_match` to the order behind `order_mutex`, whose lock must be free.
fn insert_match(order_mutex: &Arc<AsyncMutex<MakerOrder>>, order_match: MakerMatch) {
    let mut order = order_mutex.try_lock().expect("the order's lock is free");
    order.matches.insert(order_match.request.uuid, order_match);
}

impl Lab {
    /// A request for the whole volume of the order, answered: the request is returned.
    fn reserve_all(&mut self) -> TakerRequest {
        let request = request_for(&self.order);
        block_on(process_taker_request(
            self.node.ctx.clone(),
            H256Json::default(),
            request.clone(),
        ));
        assert_eq!(count_of(&self.node.published(), is_reserved), 1);
        assert_eq!(self.state().available_amount(), MmNumber::from(0));
        assert!(self.state().has_ongoing_matches());
        request
    }

    /// Asserts that the step left the order as it was: listed and stored, out of the order book, not kept after a
    /// failed read, nothing logged about it and nothing published.
    fn assert_left_alone(&mut self, case: &str) {
        assert!(self.listed(), "not cancelled, {case}");
        assert!(self.stored(), "{case}");
        assert!(!self.in_book(), "not announced, {case}");
        assert!(!failed_read_keep::is_kept(&self.octx(), &self.uuid()), "{case}");
        assert!(self.lines().is_empty(), "no warning, {case}");
        assert!(self.node.published().is_empty(), "nothing is published, {case}");
    }
}

/// An announced order, fully reserved by a match that has not connected, and a pause of its pair that has ended. The end
/// of the pause announced nothing, and the order book keeps the copy announced before.
fn fully_reserved_after_a_pause() -> (Lab, TakerRequest) {
    let mut lab = Lab::restarted(json!({}));
    lab.pass();
    assert_eq!(life_of(&lab.node.published(), &lab.uuid()), vec!["created"]);
    let request = lab.reserve_all();

    lab.pause_and_resume();
    assert!(
        lab.node.published().is_empty(),
        "the end of the pause sends no created message"
    );
    assert!(lab.in_book(), "the order stays in the order book");
    assert_eq!(lab.book_volume(), MmNumber::from(10), "with its earlier copy");
    (lab, request)
}

/// Test 1.
#[test]
fn the_end_of_a_pause_does_not_announce_a_fully_reserved_order() { let _ = fully_reserved_after_a_pause(); }

/// Test 2: the fully reserved order out of the order book is neither cancelled nor announced while its match runs: with
/// a working read, with a balance too small (by the volume left, then by the fee read) and with a failed read.
fn the_step_leaves_the_order_while_its_match_runs() -> (Lab, TakerRequest) {
    let (mut lab, request) = fully_reserved_after_a_pause();
    lab.remove_from_book();
    lab.pass();
    lab.assert_left_alone("a working read");
    *lab.spendable.lock().unwrap() = "0.5";
    lab.pass();
    lab.assert_left_alone("a balance below the minimum");
    *lab.spendable.lock().unwrap() = "20";
    *lab.fee.lock().unwrap() = Read::TooSmall;
    lab.pass();
    lab.assert_left_alone("a fee above the balance");
    lab.fail(Failing::Fee);
    lab.pass();
    lab.assert_left_alone("a failed read");
    lab.reads_work();
    (lab, request)
}

/// Test 2.
#[test]
fn the_step_leaves_a_fully_reserved_order_while_its_match_runs() {
    let _ = the_step_leaves_the_order_while_its_match_runs();
}

/// Test 3: once the match has timed out, the next pass of the order loop announces the order as created, with the same
/// uuid and its whole volume.
#[test]
fn the_step_announces_the_order_once_its_match_timed_out() {
    let (mut lab, _) = the_step_leaves_the_order_while_its_match_runs();
    lab.age_matches();
    lab.order_loop_pass();
    lab.octx().wait_trie_ops_flushed();
    let created = created_of(&lab.node.published());
    assert_eq!(Uuid::from(created.uuid), lab.uuid());
    assert_eq!(MmNumber::from(created.max_volume), MmNumber::from(10));
    assert!(lab.in_book());
    assert!(lab.state().matches.is_empty());
}

/// Test 4: once the match has connected instead (its swap started, the order fully reserved), the next pass of the
/// order loop cancels the order, as before.
#[test]
fn the_step_cancels_the_order_once_its_match_connected() {
    let (mut lab, request) = the_step_leaves_the_order_while_its_match_runs();
    lp_connect_start_bob.mock_safe(|_, _, _, _| MockResult::Return(()));
    let connect = TakerConnect {
        sender_pubkey: request.sender_pubkey,
        dest_pub_key: H256Json::default(),
        taker_order_uuid: request.uuid,
        maker_order_uuid: lab.uuid(),
    };
    block_on(process_taker_connect(
        lab.node.ctx.clone(),
        request.sender_pubkey,
        test_connect_signer(),
        connect,
    ));
    let state = lab.state();
    assert!(state.matches[&request.uuid].connected.is_some());
    assert!(!state.has_ongoing_matches());
    assert_eq!(state.started_swaps, vec![request.uuid]);
    let _ = lab.node.published();

    lab.order_loop_pass();
    assert!(!lab.listed(), "cancelled");
    assert!(!lab.stored());
    assert!(life_of(&lab.node.published(), &lab.uuid()).is_empty(), "not announced");
}

/// Test 5: a partly reserved order whose available volume is still its minimum is announced by the end of a pause, as
/// before, with what it has left.
#[test]
fn the_end_of_a_pause_announces_an_order_left_with_its_minimum() {
    let order = MakerOrder {
        min_base_vol: 5.into(),
        ..announceable("BASE", "REL")
    };
    let mut lab = Lab::restarted_with(json!({}), order);
    lab.pass();
    assert_eq!(life_of(&lab.node.published(), &lab.uuid()), vec!["created"]);
    let request = TakerRequest {
        base_amount: 5.into(),
        rel_amount: 5.into(),
        ..request_for(&lab.order)
    };
    block_on(process_taker_request(
        lab.node.ctx.clone(),
        H256Json::default(),
        request,
    ));
    assert_eq!(count_of(&lab.node.published(), is_reserved), 1);
    let state = lab.state();
    assert_eq!(
        state.available_amount(),
        state.min_base_vol,
        "exactly the minimum is left"
    );
    assert!(state.has_ongoing_matches());

    lab.pause_and_resume();
    let created = created_of(&lab.node.published());
    assert_eq!(Uuid::from(created.uuid), lab.uuid());
    assert_eq!(MmNumber::from(created.max_volume), MmNumber::from(5));
    assert_eq!(MmNumber::from(created.min_volume), MmNumber::from(5));
    assert_eq!(lab.book_volume(), MmNumber::from(5));
}

/// Test 6, first case: a match that arrives during the reads of a pass. The order is judged on its locked state, so it
/// is not announced although the read leaves it its minimum.
#[test]
fn a_match_that_arrives_during_the_reads_keeps_the_order_unannounced() {
    let mut lab = Lab::restarted(json!({}));
    let order_mutex = lab.octx().maker_orders_ctx.lock().get_order(&lab.uuid()).unwrap();
    let order_match = ongoing_match(&lab.order, 5);
    let arrived = Arc::new(Mutex::new(Some(order_match)));
    let to_insert = arrived.clone();
    TestCoin::my_balance.mock_safe(move |_| {
        if let Some(order_match) = to_insert.lock().unwrap().take() {
            insert_match(&order_mutex, order_match);
        }
        let balance = CoinBalance::new("20".parse().unwrap());
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    lab.pass();
    assert!(arrived.lock().unwrap().is_none(), "the match arrived during the read");
    assert!(lab.state().has_ongoing_matches());
    lab.assert_left_alone("a match during the reads");
}

/// Test 6, second case: two orders that the step decides to cancel without lowering their volume, because the fee read
/// says the balance is too small. While the step waits for the lock of the second order, a taker's request matches the
/// first, which still offers its whole volume: the recheck before the cancellation keeps the first order. The second is
/// cancelled.
#[test]
fn a_match_that_arrives_before_the_recheck_keeps_the_order() {
    let mut lab = Lab::restarted(json!({}));
    let (ctx, octx) = (lab.node.ctx.clone(), lab.octx());
    let other = announceable("OTHER", "REL");
    lab.node.save(&[&other], &[]);
    add_maker(&lab.node, &other);
    *lab.fee.lock().unwrap() = Read::TooSmall;
    let mutex_of = |uuid: &Uuid| octx.maker_orders_ctx.lock().get_order(uuid).unwrap();
    let by_base: HashMap<String, (Uuid, Arc<AsyncMutex<MakerOrder>>)> = HashMap::from([
        ("BASE".to_owned(), (lab.uuid(), mutex_of(&lab.uuid()))),
        ("OTHER".to_owned(), (other.uuid, mutex_of(&other.uuid))),
    ]);

    // Each base coin is read once, in the order the step judges the orders. At the second read, the lock of the order
    // judged second is taken, and held until the test releases it.
    let read_order = Arc::new(Mutex::new(Vec::new()));
    let held = Arc::new(Mutex::new(None));
    let (reads, holder) = (read_order.clone(), held.clone());
    let locks = by_base.clone();
    TestCoin::my_balance.mock_safe(move |coin| {
        let mut reads = reads.lock().unwrap();
        reads.push(coin.ticker().to_owned());
        if reads.len() == 2 {
            let guard = locks[coin.ticker()]
                .1
                .try_lock_owned()
                .expect("the order's lock is free");
            *holder.lock().unwrap() = Some(guard);
        }
        let balance = CoinBalance::new("20".parse().unwrap());
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });

    // Both reads are done and the lock of the second order is held, so the step waits in its apply loop for that lock:
    // the first order has been judged, and the cancellations have not started.
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut step = Box::pin(reconcile_missing_own_maker_orders(&ctx, &octx));
    assert!(matches!(step.as_mut().poll(&mut cx), Poll::Pending));
    let read_order = read_order.lock().unwrap().clone();
    assert_eq!(read_order.len(), 2, "{read_order:?}");
    assert!(held.lock().unwrap().is_some());
    let (first_uuid, first_mutex) = by_base[&read_order[0]].clone();
    let (second_uuid, _) = by_base[&read_order[1]].clone();
    let first_order = {
        let first = first_mutex.try_lock().expect("the step does not hold the first order");
        assert_eq!(
            first.available_amount(),
            MmNumber::from(10),
            "the step did not lower it"
        );
        assert!(!first.has_ongoing_matches());
        first.clone()
    };

    // A request for 5, between the order's minimum of 1 and its available 10. It names the first order: a request that
    // any order may answer would wait for the lock of the second order, which the test holds.
    let request = TakerRequest {
        base_amount: 5.into(),
        rel_amount: 5.into(),
        match_by: MatchBy::Orders(HashSet::from([first_uuid])),
        ..request_for(&first_order)
    };
    block_on(Box::pin(process_taker_request(ctx.clone(), H256Json::default(), request)).timeout_secs(WAIT_LIMIT_SECS))
        .expect("the request is handled");
    assert_eq!(
        count_of(&lab.node.published(), is_reserved),
        1,
        "the request is answered"
    );
    assert!(first_mutex
        .try_lock()
        .expect("the request released the first order")
        .has_ongoing_matches());
    drop(held.lock().unwrap().take());
    block_on(step.timeout_secs(WAIT_LIMIT_SECS)).expect("the step finishes");

    let listed = |uuid: &Uuid| octx.maker_orders_ctx.lock().contains_key(uuid);
    assert!(listed(&first_uuid), "the first order is kept");
    assert!(!listed(&second_uuid), "the second order is cancelled");
}

/// Test 7: an order restored with a match that has not connected and is older than [`ORDER_MATCH_TIMEOUT`] is announced
/// by the first pass of the order loop: the loop drops the timed-out matches before the step for the missing own orders
/// runs.
#[test]
fn a_restored_order_with_a_stale_match_is_announced_by_the_first_pass() {
    let mut order = announceable("BASE", "REL");
    let mut stale = ongoing_match(&order, 10);
    stale.last_updated = now_ms() - (ORDER_MATCH_TIMEOUT + 1) * 1000;
    order.matches.insert(stale.request.uuid, stale);
    let mut lab = Lab::restarted_with(json!({}), order);
    assert!(lab.state().has_ongoing_matches(), "restored with its match");
    assert_eq!(lab.state().available_amount(), MmNumber::from(0));

    lab.order_loop_pass();
    lab.octx().wait_trie_ops_flushed();
    let created = created_of(&lab.node.published());
    assert_eq!(Uuid::from(created.uuid), lab.uuid());
    assert_eq!(MmNumber::from(created.max_volume), MmNumber::from(10));
    assert!(lab.in_book());
    assert!(lab.state().matches.is_empty());
}
