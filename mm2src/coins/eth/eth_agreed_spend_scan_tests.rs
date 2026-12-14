//! The log search of an EVM node that is asked on its own (CRD ch.17, status note of 2026-12-13 after R17.8.3a,
//! T17.8.14 to T17.8.18) and its progress text (CRD ch.39, status note of 2026-12-13 after R39.5.5), with the row of
//! T17.8.19 about that search (CRD ch.17, status note of 2026-12-14 after R17.8.2, item 5).
//!
//! The nodes are the scripted nodes of the swap-evidence tests. A test that needs a request to fail, to stay open
//! or to be refused puts a hook before the script of the node. Nothing reaches a network and no test waits for a
//! time to pass.

use super::*;
use crate::eth::eth_logs_window::{SpendEvent, SCANNED_INTERVALS_CAP, SCANNED_PAYMENTS_CAP};
use futures::future::Either;
use std::sync::atomic::AtomicUsize;

/// The start block [`Fixture::search`] gives the search.
const START: u64 = 80;

/// The tip of the nodes in most tests: the search covers the 10,000 blocks from [`START`] to it, ten windows.
const TIP: u64 = 10_079;

/// The windows a node is asked, in order, when its record is empty and the event lies in block 5,500.
const WINDOWS_TO_THE_MIDDLE: [(u64, u64); 9] = [
    (9_080, 10_079),
    (80, 1_079),
    (8_080, 9_079),
    (1_080, 2_079),
    (7_080, 8_079),
    (2_080, 3_079),
    (6_080, 7_079),
    (3_080, 4_079),
    (5_080, 6_079),
];

const TRUSTED_A: &str = "a.example:8545";

/// A fixture over `urls` whose nodes are all at the latest block `tip`.
fn fixture_at(urls: &[&str], policy: SwapEvidencePolicy, tip: u64) -> Fixture {
    let fx = Fixture::eth(urls, policy);
    for url in urls {
        fx.set(url, |node| node.tip = tip);
    }
    fx
}

fn payment_key(fx: &Fixture) -> PaymentKey { (fx.coin.swap_contract_address, fx.id.clone()) }

/// The blocks the record of the node `url` holds for the payment.
fn scanned(fx: &Fixture, url: &str) -> Vec<(u64, u64)> {
    let instance = fx
        .coin
        .web3_instances
        .iter()
        .find(|instance| instance.url == url)
        .expect("a node of the fixture");
    fx.coin
        .logs_window
        .node_scanned_intervals(&instance.scan_name(), &payment_key(fx))
}

/// The window of the node `url` when it is asked on its own.
fn node_window(fx: &Fixture, url: &str) -> u64 {
    let instance = fx
        .coin
        .web3_instances
        .iter()
        .find(|instance| instance.url == url)
        .expect("a node of the fixture");
    fx.coin.node_logs_window(&instance.scan_name())
}

fn progress(fx: &Fixture) -> Option<String> { fx.coin.agreed_spend_scan_progress(&fx.id) }

/// How many times the receipt of the payment was asked of the node `url`.
fn receipt_reads(fx: &Fixture, url: &str) -> usize {
    fx.asked(url)
        .iter()
        .filter(|method| method.as_str() == "eth_getTransactionReceipt")
        .count()
}

fn refused_connection() -> Option<Reply> { Some(Reply::Fail("connection refused".to_owned())) }

/// The block range of an `eth_getLogs` request.
fn range_of(call: &Call) -> (u64, u64) {
    let filter = &call.request["params"][0];
    (block_of(&filter["fromBlock"]), block_of(&filter["toBlock"]))
}

impl Fixture {
    /// `hook` answers a request in place of the node's script when it returns a reply.
    fn hook(&self, hook: impl Fn(&Call) -> Option<Reply> + Send + Sync + 'static) {
        *self.world.hook.lock().unwrap() = Some(Arc::new(hook));
    }

    fn unhook(&self) { *self.world.hook.lock().unwrap() = None; }

    /// Every request of `method` to the node `url` fails from now on.
    fn fail_method(&self, url: &str, method: &'static str) {
        let host = host_of(url);
        self.hook(move |call| {
            if call.host == host && call.method == method {
                refused_connection()
            } else {
                None
            }
        });
    }

    /// The `nth` log request of the node `url`, counted from 1, and every later one fail.
    fn fail_logs_from(&self, url: &str, nth: usize) {
        let host = host_of(url);
        let asked = AtomicUsize::new(0);
        self.hook(move |call| {
            if call.host != host || call.method != "eth_getLogs" {
                return None;
            }
            if asked.fetch_add(1, AtomicOrdering::SeqCst) + 1 < nth {
                return None;
            }
            refused_connection()
        });
    }

    /// The node `url` refuses a log request of more than 500 blocks whose first block is below `below`.
    fn refuse_wide_logs(&self, url: &str, below: u64) {
        let host = host_of(url);
        self.hook(move |call| {
            if call.host != host || call.method != "eth_getLogs" {
                return None;
            }
            let (from, to) = range_of(call);
            if to - from + 1 > 500 && from < below {
                return Some(Reply::Body(error_body(&call.request, -32005, "limit exceeded")));
            }
            None
        });
    }

    /// Runs the search and drops it, as a caller whose budget ends, while the `nth` log request of the node `url`,
    /// counted from 1, is open. The hook tells the test that the request arrived.
    fn search_dropped_at_log_request(&self, url: &str, nth: usize) {
        let (arrived, open_request) = futures::channel::oneshot::channel::<()>();
        let arrived = Mutex::new(Some(arrived));
        let (host, asked) = (host_of(url), AtomicUsize::new(0));
        self.hook(move |call| {
            if call.host != host || call.method != "eth_getLogs" {
                return None;
            }
            if asked.fetch_add(1, AtomicOrdering::SeqCst) + 1 < nth {
                return None;
            }
            if let Some(arrived) = arrived.lock().unwrap().take() {
                arrived.send(()).ok();
            }
            Some(Reply::Hang)
        });
        let payment = rlp::encode(&self.payment);
        let search = Box::pin(
            self.coin
                .search_for_swap_tx_spend(&payment, self.coin.swap_contract_address, START),
        );
        let ended = block_on(futures::future::select(search, open_request));
        assert!(
            matches!(ended, Either::Right(_)),
            "the search ended before its caller dropped it"
        );
    }

    /// The payment was refunded in `block` as every node of `urls` shows it.
    fn refunded_on(&self, urls: &[&str], block: u64) -> Spend {
        let refund = self.refund(block);
        for url in urls {
            self.spent_on(url, REFUNDED, &refund);
        }
        refund
    }
}

/// `ranges` cover the blocks `from` to `to` without a gap and without a block in two of them.
fn assert_covers_once(ranges: &[(u64, u64)], from: u64, to: u64) {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut next = from;
    for (lowest, highest) in sorted {
        assert_eq!(lowest, next, "a block was asked twice or left out");
        next = highest + 1;
    }
    assert_eq!(next, to + 1, "the windows do not end at the top of the range");
}

/// T17.8.14: with the event a few blocks above the payment and the tip sixty windows above it, the read returns
/// the claim, and the refund, after two log requests of a node: the newest window and the oldest one.
#[test]
fn t17_8_14_an_old_payment_is_found_within_four_log_requests_of_a_node() {
    for refund in [false, true] {
        let fx = fixture_at(&[A, B], listed(&[A, B]), 60_080);
        for url in [A, B] {
            fx.set(url, |node| node.receipt = Some((90, true)));
        }
        let expected = if refund {
            refunded(&fx.refunded_on(&[A, B], 95))
        } else {
            // A claim that does not carry the swap's secret: both nodes are read to the end.
            let claim = fx.claim(&OTHER_SECRET, 95);
            fx.spent_on(A, SPENT, &claim);
            fx.spent_on(B, SPENT, &claim);
            spent(&claim)
        };
        assert_eq!(fx.search(), Ok(expected));
        for url in [A, B] {
            assert!(
                fx.log_ranges(url).len() <= 4,
                "a node was asked for more than four windows"
            );
            assert_eq!(fx.log_ranges(url), [(59_081, 60_080), (80, 1_079)]);
        }
        fx.assert_failover_unused();
    }
}

/// The low end of a node that gave the payment's receipt is 12 blocks below the payment, so the first window
/// taken from the bottom holds the payment's block and the blocks right above it: an event 73 blocks above the
/// payment is found by the second log request.
#[test]
fn an_event_near_the_payment_is_found_by_the_first_window_from_the_bottom() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), 60_080);
    for url in [A, B] {
        fx.set(url, |node| node.receipt = Some((5_000, true)));
    }
    let refund = fx.refunded_on(&[A, B], 5_073);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    for url in [A, B] {
        assert_eq!(fx.log_ranges(url), [(59_081, 60_080), (4_988, 5_987)]);
    }
}

/// T17.8.15: the windows alternate between the top and the bottom of the unscanned blocks, and an event in the
/// newest window is found by the first log request.
#[test]
fn t17_8_15_the_windows_are_taken_from_both_ends_in_turn() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 5_500);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), WINDOWS_TO_THE_MIDDLE);
    assert!(fx.asked(B).is_empty(), "a node beside the trusted one was asked");

    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 10_070);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), [(9_080, 10_079)]);
}

/// T17.8.16, a failed request: the windows a node was answered stay recorded, the next read of that node asks none
/// of them again except the newest 12 blocks, and the read of the other node is not shortened by them.
#[test]
fn t17_8_16_a_read_ended_by_a_failed_request_keeps_its_windows() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    let refund = fx.refunded_on(&[A, B], 5_500);
    fx.fail_logs_from(A, 4);
    assert_undetermined(&fx.search().unwrap_err(), "fewer than two nodes answered");
    // The fourth request of node A is the one that failed.
    assert_eq!(fx.log_ranges(A), WINDOWS_TO_THE_MIDDLE[..4]);
    assert_eq!(fx.log_ranges(B), WINDOWS_TO_THE_MIDDLE);
    assert_eq!(scanned(&fx, A), [(80, 1_079), (8_080, 10_067)]);
    assert_eq!(scanned(&fx, B), [(80, 4_079), (6_080, 10_067)]);

    fx.unhook();
    fx.forget_requests();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), [
        (10_068, 10_079),
        (1_080, 2_079),
        (7_080, 8_079),
        (2_080, 3_079),
        (6_080, 7_079),
        (3_080, 4_079),
        (5_080, 6_079)
    ]);
    assert_eq!(fx.log_ranges(B), [(10_068, 10_079), (4_080, 5_079), (5_080, 6_079)]);
}

/// T17.8.16, the caller's budget: a read that its caller drops while a log request is open keeps the windows it
/// was answered.
#[test]
fn t17_8_16_a_read_dropped_by_its_caller_keeps_its_windows() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 5_500);
    // The fourth log request of node A stays open, and the caller's budget ends while it is.
    fx.search_dropped_at_log_request(A, 4);
    assert_eq!(fx.log_ranges(A), WINDOWS_TO_THE_MIDDLE[..4]);
    assert_eq!(scanned(&fx, A), [(80, 1_079), (8_080, 10_067)]);

    fx.unhook();
    fx.forget_requests();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), [
        (10_068, 10_079),
        (1_080, 2_079),
        (7_080, 8_079),
        (2_080, 3_079),
        (6_080, 7_079),
        (3_080, 4_079),
        (5_080, 6_079)
    ]);
}

/// The record is kept per node: the trusted node fails halfway, and the node that is asked after it scans the
/// whole range of its own.
#[test]
fn the_record_of_one_node_does_not_shorten_the_read_of_another() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    fx.refunded_on(&[A, B], 5_500);
    fx.fail_logs_from(A, 4);
    assert_undetermined(&fx.search().unwrap_err(), "the trusted node did not answer");
    assert_eq!(fx.log_ranges(A), WINDOWS_TO_THE_MIDDLE[..4]);
    // Node B is asked once the trusted node has failed, with the record of node A in place.
    assert_eq!(fx.log_ranges(B), WINDOWS_TO_THE_MIDDLE);
    assert_eq!(scanned(&fx, A), [(80, 1_079), (8_080, 10_067)]);
    assert_eq!(scanned(&fx, B), [(80, 4_079), (6_080, 10_067)]);
}

/// T17.8.17: a node whose receipt read fails and a node that returns no receipt search from the start block and
/// return the event.
#[test]
fn t17_8_17_a_node_without_a_receipt_searches_from_the_start_block() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    let refund = fx.refunded_on(&[A, B], 95);
    // Node A fails the receipt read; node B, like every node of the fixture, returns no receipt.
    fx.fail_method(A, "eth_getTransactionReceipt");
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    for url in [A, B] {
        assert!(
            fx.asked(url).iter().any(|method| method == "eth_getTransactionReceipt"),
            "the receipt was not asked"
        );
        assert_eq!(fx.log_ranges(url), [(9_080, 10_079), (START, 1_079)]);
    }
}

/// The trusted node A of `fx` shows the payment as refunded, or as claimed, in block 95; no other node shows it.
fn spend_on_the_trusted_node(fx: &Fixture, refund: bool) -> Option<FoundSwapTxSpend> {
    if refund {
        return refunded(&fx.refunded_on(&[A], 95));
    }
    // A claim that does not carry the swap's secret does not prove itself: it is taken on the trusted node's answer.
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    spent(&claim)
}

/// The search of `fx` returns `expected` on the answer of the trusted node A alone: the node was asked the payment's
/// receipt once, and its log requests start at the top window and reach down to the start block.
fn assert_the_trusted_node_searched_from_the_start_block(fx: &Fixture, expected: Option<FoundSwapTxSpend>) {
    assert_eq!(fx.search(), Ok(expected));
    assert_eq!(receipt_reads(fx, A), 1);
    assert_eq!(fx.log_ranges(A), [(9_080, 10_079), (START, 1_079)]);
    assert!(fx.asked(B).is_empty(), "a node beside the trusted one was asked");
    fx.assert_failover_unused();
}

/// T17.8.17 under a trusted node whose receipt read fails, by a request that fails and by an error the node answers:
/// the node searches from the start block and the event it shows, a refund and likewise a claim, is returned on its
/// answer alone.
#[test]
fn t17_8_17_a_trusted_node_whose_receipt_read_fails_searches_from_the_start_block() {
    for answers_an_error in [false, true] {
        for refund in [false, true] {
            let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
            let expected = spend_on_the_trusted_node(&fx, refund);
            let host = host_of(A);
            fx.hook(move |call| {
                if call.host != host || call.method != "eth_getTransactionReceipt" {
                    return None;
                }
                if answers_an_error {
                    Some(Reply::Body(error_body(&call.request, -32603, "internal error")))
                } else {
                    refused_connection()
                }
            });
            assert_the_trusted_node_searched_from_the_start_block(&fx, expected);
        }
    }
}

/// T17.8.17 under a trusted node that returns no receipt: the node searches from the start block and the event it
/// shows, a refund and likewise a claim, is returned on its answer alone.
#[test]
fn t17_8_17_a_trusted_node_without_a_receipt_searches_from_the_start_block() {
    for refund in [false, true] {
        // Node A, like every node of the fixture, returns no receipt of the payment.
        let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
        let expected = spend_on_the_trusted_node(&fx, refund);
        assert_the_trusted_node_searched_from_the_start_block(&fx, expected);
    }
}

/// A receipt block that a node gave is kept with its record: the next read of that node does not ask the receipt
/// again and has the same low end.
#[test]
fn a_receipt_block_is_read_once_per_node() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    fx.set(A, |node| node.receipt = Some((5_000, true)));
    let refund = fx.refunded_on(&[A], 5_500);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(receipt_reads(&fx, A), 1);
    assert_eq!(fx.log_ranges(A), [(9_080, 10_079), (4_988, 5_987)]);

    fx.forget_requests();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(receipt_reads(&fx, A), 0);
    assert_eq!(fx.log_ranges(A), [(10_068, 10_079), (4_988, 5_987)]);
}

/// T17.8.18: a node whose logs hold no event in the whole range fails the read with the text it had before; every
/// block was asked once; the scanned blocks and the receipt block of the record are cleared, so the next read reads
/// the receipt once more and asks the range again. The record stays: the progress text lists the node.
#[test]
fn t17_8_18_logs_without_the_event_fail_the_read_and_clear_the_scanned_blocks_and_the_receipt_block() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    // The contract shows the payment as claimed; the logs of the node hold no claim. The receipt of the payment
    // is in block 90, so the low end stays the start block.
    fx.set(A, |node| {
        node.receipt = Some((90, true));
        node.states.push((95, SPENT));
    });
    let err = fx.search().unwrap_err();
    assert_undetermined(&err, "the trusted node did not answer");
    assert!(
        err.contains(
            "the swap contract reports the payment as claimed at block 10079, but no ReceiverSpent log of it is in \
             blocks 80 to 10079"
        ),
        "the read did not fail with the text of a state without its log"
    );
    let ranges = fx.log_ranges(A);
    assert_eq!(ranges.len(), 10);
    assert_covers_once(&ranges, START, TIP);
    assert_eq!(ranges[..4], WINDOWS_TO_THE_MIDDLE[..4]);
    assert!(scanned(&fx, A).is_empty(), "the scanned blocks were not cleared");
    assert_eq!(receipt_reads(&fx, A), 1);
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 0 blocks scanned (last \
             failure: its logs hold no event of the payment); the coin's nodes have to serve event logs back to \
             block 80"
        )
    );

    fx.forget_requests();
    assert!(fx.search().is_err());
    assert_eq!(fx.log_ranges(A), ranges);
    assert_eq!(receipt_reads(&fx, A), 1);
}

/// After a read that scanned its whole range without the event, the low end is taken from the receipt the node
/// gives to the next read: a receipt that now names a lower block lowers it, and an event below the earlier low
/// end is returned.
#[test]
fn a_lower_receipt_block_after_a_pass_without_the_event_lowers_the_low_end() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    // The node gives the payment's receipt in block 5,000 and shows the payment as refunded; its logs hold no
    // refund from 12 blocks below the receipt upwards.
    fx.set(A, |node| {
        node.receipt = Some((5_000, true));
        node.states.push((95, REFUNDED));
    });
    let err = fx.search().unwrap_err();
    assert!(
        err.contains(
            "the swap contract reports the payment as refunded at block 10079, but no SenderRefunded log of it is in \
             blocks 4988 to 10079"
        ),
        "the read did not fail with the text of a state without its log"
    );
    assert_covers_once(&fx.log_ranges(A), 4_988, TIP);
    assert_eq!(receipt_reads(&fx, A), 1);
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 4988 to 10079 are searched, 5092 blocks; a.example:8545: 0 blocks scanned \
             (last failure: its logs hold no event of the payment); the coin's nodes have to serve event logs back \
             to block 4988"
        )
    );

    // The node now gives the receipt in block 3,000, and its logs hold the refund in block 3,050, below the
    // earlier low end.
    fx.forget_requests();
    fx.set(A, |node| node.receipt = Some((3_000, true)));
    let refund = fx.refunded_on(&[A], 3_050);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(receipt_reads(&fx, A), 1);
    assert_eq!(fx.log_ranges(A), [(9_080, 10_079), (2_988, 3_987)]);
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 2988 to 10079 are searched, 7092 blocks; a.example:8545: 988 blocks scanned; \
             the coin's nodes have to serve event logs back to block 2988"
        )
    );
}

/// T17.8.18: the record belongs to the event the state named; when the state names the other event, the blocks
/// scanned for the first one are asked again.
#[test]
fn t17_8_18_a_read_for_the_other_event_starts_the_record_anew() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    fx.set(A, |node| node.states.push((95, SPENT)));
    fx.fail_logs_from(A, 4);
    assert!(fx.search().is_err());
    assert_eq!(scanned(&fx, A), [(80, 1_079), (8_080, 10_067)]);

    fx.unhook();
    fx.forget_requests();
    let refund = fx.refunded_on(&[A], 5_500);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), WINDOWS_TO_THE_MIDDLE);
}

/// A window of the top end that the node refuses for its size is asked again in two halves: every block of the
/// window is asked once more, and the windows that follow have the size that was answered, which is the window of
/// the node and not `W` of the coin.
#[test]
fn a_window_from_the_top_that_has_to_shrink_is_asked_in_parts() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 5_500);
    fx.refuse_wide_logs(A, u64::MAX);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    let ranges = fx.log_ranges(A);
    assert_eq!(ranges[..5], [
        (9_080, 10_079),
        (9_080, 9_579),
        (9_580, 10_079),
        (80, 579),
        (8_580, 9_079)
    ]);
    assert_eq!(fx.coin.logs_window(), 1_000);
    assert_eq!(node_window(&fx, A), 500);
    // Without the refused request, the windows before the one with the event leave no gap at either end and no
    // block is in two of them.
    let (last, answered) = ranges[1..].split_last().expect("windows were asked");
    assert_eq!(*last, (5_080, 5_579));
    let top: Vec<(u64, u64)> = answered.iter().copied().filter(|(from, _)| *from > 5_579).collect();
    let bottom: Vec<(u64, u64)> = answered.iter().copied().filter(|(from, _)| *from < 5_080).collect();
    assert_eq!(top.len() + bottom.len(), answered.len());
    assert_covers_once(&top, 5_580, TIP);
    assert_covers_once(&bottom, START, 4_079);
}

/// The same for a window of the bottom end.
#[test]
fn a_window_from_the_bottom_that_has_to_shrink_is_asked_in_parts() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 5_500);
    fx.refuse_wide_logs(A, 5_000);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    let ranges = fx.log_ranges(A);
    assert_eq!(ranges[..5], [
        (9_080, 10_079),
        (80, 1_079),
        (80, 579),
        (580, 1_079),
        (8_580, 9_079)
    ]);
    assert_eq!(fx.coin.logs_window(), 1_000);
    assert_eq!(node_window(&fx, A), 500);
    let answered: Vec<(u64, u64)> = ranges.iter().copied().filter(|range| *range != (80, 1_079)).collect();
    let (last, answered) = answered.split_last().expect("windows were asked");
    assert_eq!(*last, (5_080, 5_579));
    let top: Vec<(u64, u64)> = answered.iter().copied().filter(|(from, _)| *from > 5_579).collect();
    let bottom: Vec<(u64, u64)> = answered.iter().copied().filter(|(from, _)| *from < 5_080).collect();
    assert_eq!(top.len() + bottom.len(), answered.len());
    assert_covers_once(&top, 5_580, TIP);
    assert_covers_once(&bottom, START, 4_579);
}

/// T17.8.19, the search of a node's record: two nodes are asked on their own, and node A refuses a range above 500
/// blocks. The search of node A cuts its windows by the window of node A, at both ends in turn, and records them in
/// that size; the search of node B cuts by `W`, which is unchanged.
#[test]
fn t17_8_19_the_search_of_a_nodes_record_cuts_its_windows_by_the_window_of_that_node() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    let refund = fx.refunded_on(&[A, B], 5_500);
    fx.refuse_wide_logs(A, u64::MAX);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.coin.logs_window(), 1_000);
    assert_eq!(node_window(&fx, A), 500);
    assert_eq!(node_window(&fx, B), 1_000);
    assert_eq!(fx.log_ranges(B), WINDOWS_TO_THE_MIDDLE);

    // Node A: the first window, of `W` blocks, is refused and asked again in two halves. Every window after it has
    // 500 blocks, taken from the bottom and from the top in turn, down to the one that holds the event.
    let ranges = fx.log_ranges(A);
    assert_eq!(ranges[..7], [
        (9_080, 10_079),
        (9_080, 9_579),
        (9_580, 10_079),
        (80, 579),
        (8_580, 9_079),
        (580, 1_079),
        (8_080, 8_579)
    ]);
    assert!(
        ranges[1..].iter().all(|(from, to)| to - from + 1 == 500),
        "a window of node A after the refused one has another size than the window of the node"
    );
    assert_eq!(ranges.last(), Some(&(5_080, 5_579)));
    assert_eq!(scanned(&fx, A), [(80, 4_079), (5_580, 10_067)]);
    assert_eq!(scanned(&fx, B), [(80, 4_079), (6_080, 10_067)]);

    // The next read of each node cuts what its record does not hold by the same windows, and node A is not refused.
    fx.forget_requests();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), [(10_068, 10_079), (4_080, 4_579), (5_080, 5_579)]);
    assert_eq!(fx.log_ranges(B), [(10_068, 10_079), (4_080, 5_079), (5_080, 6_079)]);
    assert_eq!(fx.coin.logs_window(), 1_000);
}

/// The newest 12 blocks below the tip a node showed are never recorded, so an event that a replaced block of them
/// carries is found by the first log request of the next read.
#[test]
fn the_newest_blocks_are_not_recorded_and_an_event_in_them_is_found_by_the_next_read() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    // The contract shows the claim; the logs of the node do not hold it yet.
    fx.set(A, |node| node.states.push((10_075, SPENT)));
    fx.fail_logs_from(A, 3);
    assert!(fx.search().is_err());
    assert_eq!(scanned(&fx, A), [(80, 1_079), (9_080, 10_067)]);

    fx.unhook();
    fx.forget_requests();
    let claim = fx.claim(&SECRET, 10_075);
    fx.spent_on(A, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));
    assert_eq!(fx.log_ranges(A), [(10_068, 10_079)]);
}

/// The caps of the memory of scanned blocks hold for the records of nodes: the least recently used payment is
/// forgotten first, with the records of all its nodes, and that only costs a rescan; a node keeps a bounded
/// number of intervals per payment.
#[test]
fn the_caps_hold_for_the_records_of_nodes() {
    let window = LogsWindow::default();
    let key = |id: u64| -> PaymentKey { (Address::zero(), id.to_be_bytes().to_vec()) };
    let payments = SCANNED_PAYMENTS_CAP as u64 + 5;
    for id in 0..payments {
        for node in ["a", "b"] {
            window.begin_node_scan(node, &key(id), SpendEvent::Claim, 0);
            window.mark_node_scanned(node, &key(id), 100, 200, 1_000);
        }
    }
    assert_eq!(window.node_remembered_payments(), SCANNED_PAYMENTS_CAP);
    for node in ["a", "b"] {
        assert!(
            window.node_scanned_intervals(node, &key(0)).is_empty(),
            "the least recently used payment was kept"
        );
    }
    assert!(
        window.node_scans_of(&key(0).1).is_empty(),
        "a forgotten payment has a record"
    );
    // Forgetting only costs a rescan: the whole range is unscanned again.
    assert_eq!(
        window.next_node_window("a", &key(0), (100, 200), 1_000, true),
        Some((100, 200))
    );
    let newest = key(payments - 1);
    for node in ["a", "b"] {
        assert_eq!(window.node_scanned_intervals(node, &newest), [(100, 200)]);
    }

    for i in 0..(SCANNED_INTERVALS_CAP as u64 + 10) {
        let from = 1_000 + i * 1_000;
        window.mark_node_scanned("a", &newest, from, from + 10 + i, 10_000_000);
    }
    assert_eq!(window.node_scanned_intervals("a", &newest).len(), SCANNED_INTERVALS_CAP);
    assert_eq!(window.node_scanned_intervals("b", &newest), [(100, 200)]);
}

/// Each of the four kinds of a failed request is kept as the node's last failure and named by its fixed words in
/// the progress text, after the blocks the node has scanned, and a read without a failure clears it.
#[test]
fn the_kind_of_the_last_failure_is_kept_and_a_read_without_a_failure_clears_it() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 5_500);
    assert_eq!(progress(&fx), None);
    let cases = [
        (
            "eth_getBlockByNumber",
            "the event logs are searched back to block 80; a.example:8545: 0 blocks scanned (last failure: its \
             latest block was not read); the coin's nodes have to serve event logs back to block 80",
        ),
        (
            "eth_call",
            "the event logs are searched back to block 80; a.example:8545: 0 blocks scanned (last failure: the \
             payment's state was not read); the coin's nodes have to serve event logs back to block 80",
        ),
        (
            "eth_getLogs",
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 0 blocks scanned (last \
             failure: a log request failed); the coin's nodes have to serve event logs back to block 80",
        ),
        (
            "eth_getTransactionByHash",
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 7988 blocks scanned \
             (last failure: the transaction of the event was not read); the coin's nodes have to serve event logs \
             back to block 80",
        ),
    ];
    for (method, text) in cases {
        fx.fail_method(A, method);
        assert_undetermined(&fx.search().unwrap_err(), "the trusted node did not answer");
        assert_eq!(progress(&fx).as_deref(), Some(text));
    }

    fx.unhook();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 8988 blocks scanned; \
             the coin's nodes have to serve event logs back to block 80"
        )
    );
}

/// The progress text of two nodes that scan, and of one node that scans beside one whose last read failed: each
/// node is listed with the blocks it has scanned, the second one with the kind of its last failure after them.
#[test]
fn the_progress_text_lists_each_node_with_its_count_and_its_last_failure() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    let refund = fx.refunded_on(&[A, B], 5_500);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 7988 blocks scanned; \
             b.example:8545: 7988 blocks scanned; the coin's nodes have to serve event logs back to block 80"
        )
    );

    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    fx.refunded_on(&[A, B], 5_500);
    fx.fail_logs_from(B, 4);
    assert!(fx.search().is_err());
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 7988 blocks scanned; \
             b.example:8545: 2988 blocks scanned (last failure: a log request failed); the coin's nodes have to \
             serve event logs back to block 80"
        )
    );
}

/// A node whose earlier read failed and whose next read is under way is listed with the blocks it has scanned so
/// far and with the kind of that failure.
#[test]
fn a_node_with_scanned_blocks_and_a_kept_failure_is_listed_with_both() {
    let fx = fixture_at(&[A, B], trusting(TRUSTED_A, &[A, B]), TIP);
    fx.refunded_on(&[A], 5_500);
    fx.fail_logs_from(A, 2);
    assert!(fx.search().is_err());
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 988 blocks scanned \
             (last failure: a log request failed); the coin's nodes have to serve event logs back to block 80"
        )
    );

    // The next read of the node is dropped by its caller while its fourth log request is open: three more windows
    // were answered, and the kind of the earlier failure is still the last one.
    fx.search_dropped_at_log_request(A, 4);
    assert_eq!(scanned(&fx, A), [(80, 1_079), (8_080, 10_067)]);
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 2988 blocks scanned \
             (last failure: a log request failed); the coin's nodes have to serve event logs back to block 80"
        )
    );
}

/// A node whose logs of the whole range hold no event of the payment stays in the progress text, with no scanned
/// block and that outcome as its last failure; a later read of the node that returns the event clears it.
#[test]
fn the_progress_text_lists_a_node_whose_logs_hold_no_event() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    // Both nodes show the payment as refunded; the logs of node A hold no refund.
    fx.set(A, |node| node.states.push((95, REFUNDED)));
    let refund = fx.refunded_on(&[B], 5_500);
    assert!(fx.search().is_err());
    assert_eq!(fx.log_ranges(A).len(), 10);
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 0 blocks scanned (last \
             failure: its logs hold no event of the payment); b.example:8545: 7988 blocks scanned; the coin's nodes \
             have to serve event logs back to block 80"
        )
    );

    fx.spent_on(A, REFUNDED, &refund);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 7988 blocks scanned; \
             b.example:8545: 8988 blocks scanned; the coin's nodes have to serve event logs back to block 80"
        )
    );
}

/// Nodes with different low ends: a node that gave the payment's receipt scans from 12 blocks below it, a node
/// without a receipt from the start block. The text names the lowest low end, and the higher one with its node.
#[test]
fn the_progress_text_names_the_low_end_of_a_node_that_differs() {
    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    fx.set(A, |node| node.receipt = Some((5_000, true)));
    let refund = fx.refunded_on(&[A, B], 5_500);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), [(9_080, 10_079), (4_988, 5_987)]);
    assert_eq!(
        progress(&fx).as_deref(),
        Some(
            "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 988 blocks scanned \
             from block 4988; b.example:8545: 7988 blocks scanned; the coin's nodes have to serve event logs back \
             to block 80"
        )
    );
}

/// A node whose address carries a credential, a path and a query is named by host and port only.
#[test]
fn the_progress_text_names_a_node_by_host_and_port_only() {
    const KEYED: &str = "http://reader:hunter2@c.example:8545/v3/PROJECTKEY?token=QUERYTOKEN";
    let fx = fixture_at(&[KEYED, B], listed(&[KEYED, B]), TIP);
    fx.refunded_on(&[KEYED, B], 5_500);
    fx.fail_logs_from(KEYED, 4);
    assert!(fx.search().is_err());
    let text = progress(&fx).expect("the nodes have a record");
    assert!(
        text == "the event logs of blocks 80 to 10079 are searched, 10000 blocks; c.example:8545: 2988 blocks \
                 scanned (last failure: a log request failed); b.example:8545: 7988 blocks scanned; the coin's \
                 nodes have to serve event logs back to block 80",
        "the progress text is not the expected one"
    );
    for part in [
        "reader",
        "hunter2",
        "PROJECTKEY",
        "QUERYTOKEN",
        "/v3",
        "token",
        "http",
        "?",
        "@",
    ] {
        assert!(
            !text.contains(part),
            "the progress text carries a part of a node's address"
        );
    }
}

/// What the agreed read decides is unchanged: a claim that carries the swap's secret is taken from one node, a
/// refund needs two nodes, and "not spent" is answered without a log request.
#[test]
fn the_agreed_outcome_is_unchanged() {
    let fx = fixture_at(&[A, B, C], listed(&[A, B, C]), TIP);
    let claim = fx.claim(&SECRET, 5_500);
    fx.spent_on(A, SPENT, &claim);
    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    assert_eq!(fx.search(), Ok(spent(&claim)));

    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    let refund = fx.refunded_on(&[A], 5_500);
    assert_undetermined(&fx.search().unwrap_err(), "the nodes disagree");
    fx.spent_on(B, REFUNDED, &refund);
    assert_eq!(fx.search(), Ok(refunded(&refund)));

    let fx = fixture_at(&[A, B], listed(&[A, B]), TIP);
    assert_eq!(fx.search(), Ok(None));
    for url in [A, B] {
        assert!(
            fx.log_ranges(url).is_empty(),
            "a log request was made for a payment that is not spent"
        );
    }
    assert_eq!(progress(&fx), None);
    fx.assert_failover_unused();
}
