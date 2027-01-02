//! CRD ch.52 T30: refunds of the node's own payment of a swap of version two sent on one host's answer (CRD ch.52,
//! the status note of 2026-12-22 after R34): the strict branches, the one more attempt at the bound of a refund
//! step, the entry and the abort of a refund sent on one answer, the kept transaction of a failed send, the
//! follow-up, and the member `recovered_later` of the answers.
//!
//! The stub coin does not have the operations of version two, so a refund step is not run whole: its reads are the
//! two-host read of the tests of the follow-up, its parts are the functions it calls, and its wiring is checked in its
//! source text.

use super::*;
use crate::mm2::lp_swap::legacy_claim_wait::scripted::{failed, tx};
use crate::mm2::lp_swap::maker_swap_v2::{MakerSwapDbRepr, SerializableKeypairBytes};
use crate::mm2::lp_swap::one_host_followup::{read_of_two_hosts, single_not_yet_pause_secs, single_not_yet_wait_ends,
                                             FollowUp, FollowUpPace, OneHostTry};
use crate::mm2::lp_swap::one_host_v2::{maker_completed, maker_follow_facts, on_funding_branch,
                                       one_more_attempt_at_bound, recovered_later_for_v2_answer,
                                       recovered_later_of_v2, refund_send_failed_on_one_host, refund_sent_on_one_host,
                                       strict, taker_completed, taker_follow_facts, v2_followup_candidate,
                                       v2_followup_candidates, v2_swap_failed, waited_on_single_not_yet,
                                       FailedRefundSend, V2FollowFacts};
use crate::mm2::lp_swap::recovery_record::{recorded_attempt, run_refund_on_one_host};
use crate::mm2::lp_swap::swap_v2_common::{CappedRead, FundingRefundBranch, StoredMakerNegotiationData,
                                          StoredTakerNegotiationData, StoredTx, TakerSwapStorage};
use crate::mm2::lp_swap::swap_v2_rpcs;
use crate::mm2::lp_swap::taker_swap::REOPEN_LOOKBACK_SECS;
use crate::mm2::lp_swap::taker_swap_v2::{TakerSwapDbRepr, TakerSwapEvent as TakerV2Event};
use crate::mm2::lp_swap::{RecoveredSwap, RecoveredSwapAction, RecoveryStages};
use crate::mm2::lp_swap::{MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE};
use coins::broadcast_watch::RecordedRebroadcast;
use coins::one_host_refund::{within, OneHostScope};
use coins::utxo::UtxoTx;
use coins::{MarketCoinOps, SwapOps, TestCoin, TransactionErr};
use futures::FutureExt;
use mocktopus::mocking::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
/// The lock duration of the stored swaps.
const LOCK: u64 = 2 * HOUR;
/// The clock of the follow-up in these tests, in seconds since the epoch.
const NOW: u64 = 1_800_000_000;
/// The number of the scripted refund of these tests.
const MY_REFUND: u32 = 72;
/// The text of the warning of a step or an attempt that took a single host's answer.
const ONE_HOST_WARNING: &str = "took the answer of one host";

fn fixed_now() -> u64 { NOW }

/// The pace of the follow-up in these tests: the fixed clock and a window of 30 days.
fn pace() -> FollowUpPace {
    FollowUpPace {
        round_secs: 15 * MINUTE,
        stop_poll_secs: 5.,
        window_secs: 30 * DAY,
        now_secs: fixed_now,
        sleep: |_| futures::future::ready(()).boxed(),
    }
}

fn warnings_with(uuid: &Uuid, words: &str) -> usize {
    logged_lines_naming(uuid)
        .into_iter()
        .filter(|line| line.contains(words))
        .count()
}

fn maker_negotiation() -> StoredMakerNegotiationData {
    StoredMakerNegotiationData {
        taker_secret_hash: BytesJson::from(vec![1; 20]),
        taker_coin_htlc_pub: BytesJson::from(vec![2; 33]),
        maker_coin_htlc_pub: BytesJson::from(vec![3; 33]),
        taker_coin_swap_contract: None,
        maker_coin_swap_contract: None,
        taker_payment_locktime: 1,
        taker_funding_locktime: 2,
        taker_coin_maker_address: None,
    }
}

fn taker_negotiation() -> StoredTakerNegotiationData {
    StoredTakerNegotiationData {
        maker_secret_hash: BytesJson::from(vec![1; 20]),
        maker_coin_htlc_pub: BytesJson::from(vec![2; 33]),
        taker_coin_htlc_pub: BytesJson::from(vec![3; 33]),
        maker_coin_swap_contract: None,
        taker_coin_swap_contract: None,
        maker_payment_locktime: 1,
        taker_coin_address: "0x0".into(),
    }
}

fn confirmations() -> SwapConfirmationsSettings {
    SwapConfirmationsSettings {
        maker_coin_confs: 1,
        maker_coin_nota: false,
        taker_coin_confs: 1,
        taker_coin_nota: false,
    }
}

/// A maker swap of version two whose own coin is `coin`, started at `started_at`, with `events`.
fn maker_repr(uuid: Uuid, coin: &str, started_at: u64, events: Vec<MakerV2Event>) -> MakerSwapDbRepr {
    MakerSwapDbRepr {
        maker_coin: coin.into(),
        maker_volume: MmNumber::from("10"),
        maker_secret: H256Json::from([0xABu8; 32]),
        // A stored record is read only when its secret hash is the hash of its secret (CRD ch.52 §52.10A).
        maker_secret_hash: crypto::secret_hash_algo::SecretHashAlgo::DHASH160
            .hash_secret(&[0xABu8; 32])
            .into(),
        secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::DHASH160,
        started_at,
        lock_duration: LOCK,
        taker_coin: "MARTY".into(),
        taker_volume: MmNumber::from("20"),
        taker_premium: MmNumber::from("0.1"),
        dex_fee_amount: MmNumber::from("0.01"),
        dex_fee_burn: MmNumber::from("0.005"),
        conf_settings: confirmations(),
        uuid,
        p2p_keypair: Some(SerializableKeypairBytes(vec![0xDE; 32])),
        events,
        taker_p2p_pub: BytesJson::from(vec![0x02; 33]),
        swap_version: 2,
    }
}

/// A taker swap of version two whose own coin is `coin`, started at `started_at`, with `events`.
fn taker_repr(uuid: Uuid, coin: &str, started_at: u64, events: Vec<TakerV2Event>) -> TakerSwapDbRepr {
    TakerSwapDbRepr {
        maker_coin: "MARTY".into(),
        maker_volume: MmNumber::from("10"),
        taker_secret: H256Json::from([0xCDu8; 32]),
        taker_secret_hash: crypto::secret_hash_algo::SecretHashAlgo::SHA256
            .hash_secret(&[0xCDu8; 32])
            .into(),
        secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::SHA256,
        started_at,
        lock_duration: LOCK,
        taker_coin: coin.into(),
        taker_volume: MmNumber::from("20"),
        taker_premium: MmNumber::from("0.1"),
        dex_fee_amount: MmNumber::from("0.01"),
        dex_fee_burn: MmNumber::from("0.005"),
        conf_settings: confirmations(),
        uuid,
        p2p_keypair: None,
        events,
        // A valid compressed point, as a stored record must hold (the maker's fixture uses the same bytes).
        maker_p2p_pub: BytesJson::from(vec![0x02; 33]),
        swap_version: 2,
    }
}

fn maker_refund_required() -> MakerV2Event {
    MakerV2Event::MakerPaymentRefundRequired {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
        reason: AbortReason::InternalError("the taker did not pay".to_owned()),
    }
}

fn taker_payment_refund_required() -> TakerV2Event {
    TakerV2Event::TakerPaymentRefundRequired {
        taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
        negotiation_data: taker_negotiation(),
        reason: AbortReason::InternalError("the maker did not spend".to_owned()),
    }
}

fn taker_funding_refund_required() -> TakerV2Event {
    TakerV2Event::TakerFundingRefundRequired {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: taker_negotiation(),
        taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
        reason: AbortReason::InternalError("the maker did not pay".to_owned()),
    }
}

/// The end of a maker step whose refund was sent on one host's answer.
fn maker_aborted() -> MakerV2Event {
    MakerV2Event::Aborted {
        reason: AbortReason::InternalError("the refund was sent on one host's answer".to_owned()),
    }
}

fn taker_aborted() -> TakerV2Event {
    TakerV2Event::Aborted {
        reason: AbortReason::TakerPaymentRefundFailed("the refund was sent on one host's answer".to_owned()),
    }
}

impl Node {
    /// Stores a maker swap of version two with `events`, finished when `finished`, and returns its uuid.
    fn store_maker(&self, coin: &str, started_at: u64, events: Vec<MakerV2Event>, finished: bool) -> Uuid {
        let uuid = Uuid::new_v4();
        let mut storage = MakerSwapStorage::new(self.ctx.clone());
        block_on(storage.store_repr(uuid, maker_repr(uuid, coin, started_at, Vec::new()))).unwrap();
        for event in events {
            block_on(storage.store_event(uuid, event)).unwrap();
        }
        if finished {
            block_on(storage.mark_finished(uuid)).unwrap();
        }
        uuid
    }

    /// Stores a taker swap of version two with `events`, finished when `finished`, and returns its uuid.
    fn store_taker(&self, coin: &str, started_at: u64, events: Vec<TakerV2Event>, finished: bool) -> Uuid {
        let uuid = Uuid::new_v4();
        let mut storage = TakerSwapStorage::new(self.ctx.clone());
        block_on(storage.store_repr(uuid, taker_repr(uuid, coin, started_at, Vec::new()))).unwrap();
        for event in events {
            block_on(storage.store_event(uuid, event)).unwrap();
        }
        if finished {
            block_on(storage.mark_finished(uuid)).unwrap();
        }
        uuid
    }

    /// The only entry of the record of `uuid`.
    fn the_entry(&self, uuid: &Uuid) -> RecoveryEntry {
        let entries = self.entries(uuid);
        let [entry] = entries.as_slice() else {
            panic!("the record does not hold exactly one entry");
        };
        entry.clone()
    }
}

/// The refund [`MY_REFUND`] as a coin's send gives it.
fn refund_tx() -> UtxoTx {
    UtxoTx {
        lock_time: MY_REFUND,
        ..Default::default()
    }
}

/// The refund [`MY_REFUND`] on `coin` as an attempt answers it.
fn my_refund(coin: &str) -> RecoveredSwap {
    RecoveredSwap {
        action: RecoveredSwapAction::RefundedMyPayment,
        coin: coin.to_owned(),
        transaction: tx(MY_REFUND),
    }
}

/// The read of one refund step: a read of two hosts that say `answers`, in the scope of the step's next read.
fn step_read(one_host: &OneHostTry, answers: [Option<bool>; 2]) -> Result<bool, String> {
    block_on(within(one_host.scope_for_read(), read_of_two_hosts(answers)))
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 4:
/// the refund of the funding before its lock time reveals the taker's own secret and is never sent on one
/// answer, also inside a relaxing scope and inside an attempt of `recover_funds_of_swap`; the timelock refund is. The
/// reasons of the strict branch do not start the one more attempt at the bound.
#[test]
fn t52_30_the_funding_refund_before_its_lock_time_is_never_sent_on_one_answer() {
    let scope = OneHostScope::relaxing();
    let before_lock = block_on(within(
        scope.clone(),
        on_funding_branch(&FundingRefundBranch::Secret, read_of_two_hosts([Some(true), None])),
    ));
    assert!(
        before_lock.is_err(),
        "the branch before the lock time took one host's answer"
    );
    assert_eq!(scope.single_answers(), 0);
    let timelock = block_on(within(
        scope.clone(),
        on_funding_branch(&FundingRefundBranch::Timelock, read_of_two_hosts([Some(true), None])),
    ));
    assert_eq!(timelock, Ok(true));
    assert_eq!(scope.single_answers(), 1);

    let node = Node::new();
    for (branch, refunded) in [
        (FundingRefundBranch::Secret, false),
        (FundingRefundBranch::Timelock, true),
    ] {
        let uuid = Uuid::new_v4();
        let answer = block_on(recorded_attempt(
            &node.ctx,
            uuid,
            RecoveryStages::for_v2(),
            |_| async move {
                on_funding_branch(&branch, read_of_two_hosts([Some(true), None])).await?;
                Ok(my_refund("RIN"))
            },
        ));
        assert_eq!(answer.is_ok(), refunded);
        let entry = node.the_entry(&uuid);
        assert_eq!(entry.sent_on_one_host, refunded);
        assert_eq!(warnings_with(&uuid, ONE_HOST_WARNING), refunded as usize);
    }

    for (branch, one_more) in [
        (FundingRefundBranch::Secret, false),
        (FundingRefundBranch::Timelock, true),
    ] {
        let mut one_host = OneHostTry::new();
        let read = block_on(within(
            one_host.scope_for_read(),
            on_funding_branch(&branch, read_of_two_hosts([Some(true), None])),
        ));
        assert!(read.is_err());
        assert_eq!(one_more_attempt_at_bound(&mut one_host, true), one_more);
    }
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 3:
/// the maker's look at the taker payment stays strict inside a relaxing scope, and counts nothing in it.
#[test]
fn t52_30_the_makers_look_at_the_taker_payment_stays_strict() {
    let scope = OneHostScope::relaxing();
    let look = block_on(within(scope.clone(), strict(read_of_two_hosts([Some(true), None]))));
    assert!(look.is_err(), "the look took one host's answer");
    assert_eq!(scope.single_answers(), 0);
    let agreed = block_on(within(
        scope.clone(),
        strict(read_of_two_hosts([Some(true), Some(true)])),
    ));
    assert_eq!(agreed, Ok(true));

    // The reasons of the strict look do not start the one more attempt at the bound.
    let mut one_host = OneHostTry::new();
    let look = block_on(within(
        one_host.scope_for_read(),
        strict(read_of_two_hosts([Some(true), None])),
    ));
    assert!(look.is_err());
    assert!(!one_more_attempt_at_bound(&mut one_host, true));
}

/// CRD ch.52, the status note of 2026-12-22 after R34, items 1 and 5:
/// one more attempt at the bound, once, only when the reads of the last attempt waited for too few
/// answers; that attempt takes a single answer toward the send.
#[test]
fn t52_30_one_more_attempt_at_the_bound_only_after_too_few_answers() {
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(true), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    assert_eq!(step_read(&one_host, [Some(true), None]), Ok(true));
    assert!(
        !one_more_attempt_at_bound(&mut one_host, true),
        "a second one more attempt"
    );

    // A single answer against the send is not taken in the one more attempt either.
    let mut against = OneHostTry::new();
    assert!(step_read(&against, [Some(false), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut against, true));
    assert!(step_read(&against, [Some(false), None]).is_err());

    // An attempt that ended otherwise than unanswered, two hosts that disagree, and agreed reads start nothing.
    let mut otherwise = OneHostTry::new();
    assert!(step_read(&otherwise, [Some(true), None]).is_err());
    assert!(!one_more_attempt_at_bound(&mut otherwise, false));
    let mut disagree = OneHostTry::new();
    assert!(step_read(&disagree, [Some(true), Some(false)]).is_err());
    assert!(!one_more_attempt_at_bound(&mut disagree, true));
    let mut agreed = OneHostTry::new();
    assert_eq!(step_read(&agreed, [Some(true), Some(true)]), Ok(true));
    assert!(!one_more_attempt_at_bound(&mut agreed, true));
}

/// The text of the info line of a step that waits on one host's "not yet" of its refund gate.
const NOT_YET_WAIT: &str = "has not passed yet, by the answer of one host";

/// CRD ch.52, the status note of 2026-12-22 after R34, which keeps item 2 of the ch.51 §51.6G status note of
/// 2026-12-19: in the one more attempt, a read of the refund gate whose one answering host says "not yet" is a wait:
/// the step reads again in the relaxing scope, logs the wait once at info, and a later "open" of one host is taken.
/// Before the one more attempt, for two hosts that differ, for no answer at all and for a read that is not the gate,
/// nothing waits.
#[test]
fn t52_30_a_single_not_yet_of_the_gate_in_the_one_more_attempt_is_a_wait() {
    let node = Node::new();
    let uuid = Uuid::new_v4();
    // The lock time of the refunded payment, an hour before the clock of the test.
    let lock = NOW - HOUR;
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    assert_eq!(
        one_host.waits_on_single_not_yet(&uuid, "RIN", lock, NOW, 30.),
        None,
        "a wait before the one more attempt"
    );
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    for later in 0..3 {
        assert!(step_read(&one_host, [Some(false), None]).is_err());
        assert!(one_host
            .waits_on_single_not_yet(&uuid, "RIN", lock, NOW + later * HOUR, 30.)
            .is_some());
    }
    assert_eq!(warnings_with(&uuid, NOT_YET_WAIT), 1, "the wait is logged once at info");
    assert_eq!(step_read(&one_host, [Some(true), None]), Ok(true));
    assert!(one_host.took_single(&uuid, "RIN"));
    assert_eq!(
        one_host.waits_on_single_not_yet(&uuid, "RIN", lock, NOW + 3 * HOUR, 30.),
        None
    );

    for answers in [[Some(false), Some(true)], [None, None]] {
        let mut one_host = OneHostTry::new();
        assert!(step_read(&one_host, answers).is_err());
        one_more_attempt_at_bound(&mut one_host, true);
        assert!(step_read(&one_host, answers).is_err());
        assert_eq!(
            one_host.waits_on_single_not_yet(&uuid, "RIN", lock, NOW, 30.),
            None,
            "{answers:?} is a wait"
        );
    }

    // The wait is asked for the gate only; for any other read the step goes on as before, without a sleep.
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    for read in [
        CappedRead::TakerRefundLook,
        CappedRead::MakerRefundLook,
        CappedRead::FundingRefundSearch,
    ] {
        assert!(!read.is_gate());
        let waited = waited_on_single_not_yet(&node.ctx, &mut one_host, read, &uuid, "RIN", lock);
        assert!(!block_on(waited));
    }
    for gate in [
        CappedRead::TakerRefundGate,
        CappedRead::MakerRefundGate,
        CappedRead::FundingRefundGate,
    ] {
        assert!(gate.is_gate());
    }
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 2 of the ch.51 §51.6G status note kept, in the source of
/// the three refund steps: after an attempt whose read gave no answer, the wait on one host's "not yet" is asked before
/// the read counts toward the bound, with the lock time of the payment the step refunds. Once that wait has reached its
/// end, the read counts toward the bound, which has passed, and the step ends as at the end of its one more attempt.
#[test]
fn t52_30_each_refund_step_of_version_two_waits_on_a_single_not_yet() {
    let wait = |lock: &str| {
        format!(
            "let lock = sm.{lock}(); if waited_on_single_not_yet(&sm.ctx, &mut one_host, read, &sm.uuid, ticker, \
             lock).await {{ continue; }}"
        )
    };
    let after = "if let Some(reason) = wait_after_unanswered(";
    for lock in ["taker_funding_locktime", "taker_payment_locktime"] {
        let taker_wait = squeezed(&format!("{} {after}", wait(lock)));
        assert_eq!(taker_source().matches(&taker_wait).count(), 1, "{lock}");
    }
    let maker_wait = squeezed(&format!(
        "{} let bound = wait_after_unanswered(",
        wait("maker_payment_locktime")
    ));
    assert_eq!(maker_source().matches(&maker_wait).count(), 1);
    let at_bound = squeezed(
        "if one_more_attempt_at_bound(&mut one_host, plain_unanswered) { continue; } return \
         Self::change_state(Aborted::new(reason), sm).await;",
    );
    assert_eq!(taker_source().matches(&at_bound).count(), 1);
}

/// CRD ch.51 §51.6G, status note of 2026-12-19, item 2, as the maintainer decided its end: the wait of the one more
/// attempt on one host's "not yet" of the refund gate ends at and after 30 days after the lock time of the payment the
/// step refunds, and not before.
#[test]
fn t52_30_the_wait_on_a_single_not_yet_ends_30_days_after_the_lock_time() {
    assert_eq!(REOPEN_LOOKBACK_SECS, 30 * DAY);
    let lock = NOW - HOUR;
    assert!(!single_not_yet_wait_ends(lock, lock));
    assert!(!single_not_yet_wait_ends(lock, lock + 30 * DAY - 1));
    assert!(single_not_yet_wait_ends(lock, lock + 30 * DAY));
    assert!(single_not_yet_wait_ends(lock, lock + 30 * DAY + 1));
    assert!(single_not_yet_wait_ends(lock, lock + 300 * DAY));
}

/// The pauses of the wait on one host's "not yet": the first pause of the step's other waits on its gate, doubled with
/// each wait of the attempt, held at an hour, and never past the end of the wait.
#[test]
fn t52_30_the_pauses_of_the_wait_on_a_single_not_yet_double_up_to_an_hour() {
    let pauses: Vec<f64> = (1..=6).map(|round| single_not_yet_pause_secs(900., round)).collect();
    assert_eq!(pauses, [900., 1800., 3600., 3600., 3600., 3600.]);
    assert_eq!(single_not_yet_pause_secs(30., 1), 30.);
    assert_eq!(single_not_yet_pause_secs(30., 7), 1920.);
    assert_eq!(single_not_yet_pause_secs(30., 8), 3600.);
    assert_eq!(single_not_yet_pause_secs(30., u32::MAX), 3600.);

    // The rounds belong to the wait of the step and start at 1 with its first wait.
    let uuid = Uuid::new_v4();
    let lock = NOW - HOUR;
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    let mut waited = Vec::new();
    for later in 0..5 {
        assert!(step_read(&one_host, [Some(false), None]).is_err());
        waited.push(one_host.waits_on_single_not_yet(&uuid, "RIN", lock, NOW + later * HOUR, 900.));
    }
    assert_eq!(waited, [Some(900.), Some(1800.), Some(3600.), Some(3600.), Some(3600.)]);

    // The last pause ends at the end of the wait.
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    let near_the_end = lock + 30 * DAY - 100;
    assert_eq!(
        one_host.waits_on_single_not_yet(&uuid, "RIN", lock, near_the_end, 900.),
        Some(100.)
    );
}

/// The text of the info line of a step whose wait on one host's "not yet" reached its end.
const NOT_YET_END: &str = "ended 30 days after that lock time; the step ends as at the end of its one more attempt";

/// The wait on one host's "not yet" goes on while the clock passes the lock time by less than 30 days, also when the
/// one more attempt started long after the lock time, and ends at 30 days after it, with one info line and without
/// the text of a node: the step then goes on as without that wait, at its bound, which has passed, and no second one
/// more attempt starts, so the step ends Aborted as at the end of its one more attempt and sends nothing. A wait that
/// starts after the end ends at once: a restart does not move the end.
#[test]
fn t52_30_the_wait_on_a_single_not_yet_ends_the_step_30_days_after_the_lock_time() {
    let uuid = Uuid::new_v4();
    let lock = NOW - 30 * DAY + 2 * HOUR;
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    for now in [NOW, NOW + HOUR, NOW + 2 * HOUR - 1] {
        assert!(step_read(&one_host, [Some(false), None]).is_err());
        assert!(one_host.waits_on_single_not_yet(&uuid, "RIN", lock, now, 30.).is_some());
    }
    for now in [NOW + 2 * HOUR, NOW + 3 * HOUR] {
        assert!(step_read(&one_host, [Some(false), None]).is_err());
        assert_eq!(one_host.waits_on_single_not_yet(&uuid, "RIN", lock, now, 30.), None);
    }
    assert_eq!(warnings_with(&uuid, NOT_YET_END), 1, "the end is logged once at info");
    assert!(
        !one_more_attempt_at_bound(&mut one_host, true),
        "a second one more attempt"
    );
    assert!(!one_host.took_single(&uuid, "RIN"), "a single answer was taken");
    let end_line = logged_lines_naming(&uuid)
        .into_iter()
        .find(|line| line.contains(NOT_YET_END))
        .unwrap();
    assert!(!end_line.contains("no answer"), "{end_line}");

    // A one more attempt that starts after the end of the wait does not wait.
    let restarted = Uuid::new_v4();
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    assert!(step_read(&one_host, [Some(false), None]).is_err());
    let after_the_end = lock + 30 * DAY + DAY;
    assert_eq!(
        one_host.waits_on_single_not_yet(&restarted, "RIN", lock, after_the_end, 30.),
        None
    );
    assert_eq!(warnings_with(&restarted, NOT_YET_END), 1);
    assert_eq!(warnings_with(&restarted, NOT_YET_WAIT), 0);
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 5:
/// a refund sent in the one more attempt writes its entry (origin `swap`, `accepted`, with
/// `sent_on_one_host`), logs one warning, and its text names the refund; a refund on agreed reads writes nothing.
#[test]
fn t52_30_a_refund_sent_on_one_answer_writes_its_entry_and_names_it_in_the_abort() {
    let node = Node::new();
    let uuid = Uuid::new_v4();
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(true), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    assert_eq!(step_read(&one_host, [Some(true), None]), Ok(true));

    let text = block_on(refund_sent_on_one_host(
        &node.ctx,
        &uuid,
        "RIN",
        &mut one_host,
        &refund_tx(),
    ));

    let expected = format!(
        "the refund on RIN was sent on one host's answer and waits for its confirmation by agreed reads; transaction \
         {:02x}",
        tx(MY_REFUND).tx_hash()
    );
    assert_eq!(text, Some(expected));
    let entry = node.the_entry(&uuid);
    assert_eq!(entry.origin, RecoveryOrigin::Swap);
    assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
    assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
    assert_eq!(entry.coin.as_deref(), Some("RIN"));
    assert!(entry.sent_on_one_host);
    assert_eq!(entry.confirmed_at, None);
    assert!(
        entry.tx_hash == Some(tx(MY_REFUND).tx_hash()),
        "not the hash of the refund"
    );
    assert_eq!(warnings_with(&uuid, ONE_HOST_WARNING), 1);
    assert!(one_host.took_single(&uuid, "RIN"));
    assert_eq!(warnings_with(&uuid, ONE_HOST_WARNING), 1, "a second warning");

    let agreed_uuid = Uuid::new_v4();
    let mut agreed = OneHostTry::new();
    assert_eq!(step_read(&agreed, [Some(true), Some(true)]), Ok(true));
    let text = block_on(refund_sent_on_one_host(
        &node.ctx,
        &agreed_uuid,
        "RIN",
        &mut agreed,
        &refund_tx(),
    ));
    assert_eq!(text, None);
    assert!(node.entries(&agreed_uuid).is_empty());
    assert_eq!(warnings_with(&agreed_uuid, ONE_HOST_WARNING), 0);
}

/// The error of a failed refund send hands its kept transaction to the entry of the attempt (`unknown`); an error
/// that keeps none gives an entry without a transaction.
#[test]
fn t52_30_a_failed_refund_send_keeps_its_transaction_in_the_entry() {
    let node = Node::new();
    let kept = TransactionErr::TxRecoverable(tx(MY_REFUND), "no server answered the broadcast".to_owned());
    let plain = TransactionErr::Plain("the refund could not be signed".to_owned());
    for (error, holds) in [(kept, true), (plain, false)] {
        let uuid = Uuid::new_v4();
        let answer = block_on(recorded_attempt(
            &node.ctx,
            uuid,
            RecoveryStages::for_v2(),
            |stages| async move {
                let failed = FailedRefundSend::of(&error, AbortReason::TakerPaymentRefundFailed);
                failed.note_in(&stages, "RIN");
                Err::<RecoveredSwap, String>(failed.reason.to_string())
            },
        ));
        assert!(answer.is_err());
        let entry = node.the_entry(&uuid);
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("RIN"));
        assert_eq!(entry.tx_hash.is_some(), holds);
        if holds {
            assert!(
                entry.tx_hash == Some(tx(MY_REFUND).tx_hash()),
                "not the hash of the refund"
            );
            assert!(
                entry.tx_hex.as_ref().map(|hex| &hex.0) == Some(&tx(MY_REFUND).tx_hex()),
                "not the bytes of the refund"
            );
        }
    }
}

/// Whether the follow-up was told of a new entry of `uuid`.
fn noted_for_followup(node: &Node, uuid: &Uuid) -> bool {
    let swaps_ctx = SwapsContext::from_ctx(&node.ctx).unwrap();
    let noted = swaps_ctx.one_host_refunds.lock().unwrap().contains(uuid);
    noted
}

/// A failed refund send in a step whose read took a single host's answer writes the run's entry as a legacy run does:
/// origin `swap`, `unknown`, with `sent_on_one_host`, the kept transaction and the text of the abort reason, noted for
/// the follow-up, with one warning. Without a kept transaction nothing is written; a failed send on agreed reads
/// writes nothing.
#[test]
fn t52_30_a_failed_refund_send_after_one_answer_writes_the_runs_entry() {
    let node = Node::new();
    let kept_error = || TransactionErr::TxRecoverable(tx(MY_REFUND), "no server answered the broadcast".to_owned());
    let single_try = || {
        let mut one_host = OneHostTry::new();
        assert!(step_read(&one_host, [Some(true), None]).is_err());
        assert!(one_more_attempt_at_bound(&mut one_host, true));
        assert_eq!(step_read(&one_host, [Some(true), None]), Ok(true));
        one_host
    };

    let uuid = Uuid::new_v4();
    let mut one_host = single_try();
    let failed = FailedRefundSend::of(&kept_error(), AbortReason::TakerPaymentRefundFailed);
    block_on(refund_send_failed_on_one_host(
        &node.ctx,
        &uuid,
        "RIN",
        &mut one_host,
        &failed,
    ));
    let entry = node.the_entry(&uuid);
    assert_eq!(entry.origin, RecoveryOrigin::Swap);
    assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
    assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
    assert_eq!(entry.coin.as_deref(), Some("RIN"));
    assert!(entry.sent_on_one_host);
    assert_eq!(entry.confirmed_at, None);
    assert!(
        entry.tx_hash == Some(tx(MY_REFUND).tx_hash()),
        "not the hash of the refund"
    );
    assert_eq!(entry.error, Some(failed.reason.to_string()));
    assert!(noted_for_followup(&node, &uuid), "the follow-up was not told");
    assert_eq!(warnings_with(&uuid, ONE_HOST_WARNING), 1);

    let plain_uuid = Uuid::new_v4();
    let mut plain_try = single_try();
    let plain = FailedRefundSend::of(
        &TransactionErr::Plain("the refund could not be signed".to_owned()),
        AbortReason::TakerPaymentRefundFailed,
    );
    block_on(refund_send_failed_on_one_host(
        &node.ctx,
        &plain_uuid,
        "RIN",
        &mut plain_try,
        &plain,
    ));
    assert!(node.entries(&plain_uuid).is_empty());
    assert!(!noted_for_followup(&node, &plain_uuid));
    assert_eq!(warnings_with(&plain_uuid, ONE_HOST_WARNING), 1);

    let agreed_uuid = Uuid::new_v4();
    let mut agreed = OneHostTry::new();
    assert_eq!(step_read(&agreed, [Some(true), Some(true)]), Ok(true));
    let failed = FailedRefundSend::of(&kept_error(), AbortReason::TakerPaymentRefundFailed);
    block_on(refund_send_failed_on_one_host(
        &node.ctx,
        &agreed_uuid,
        "RIN",
        &mut agreed,
        &failed,
    ));
    assert!(node.entries(&agreed_uuid).is_empty());
    assert!(!noted_for_followup(&node, &agreed_uuid));
    assert_eq!(warnings_with(&agreed_uuid, ONE_HOST_WARNING), 0);
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 7:
/// the facts of the follow-up of a swap of version two: the ticker of the own payment, the lock time of the
/// refunded payment, and whether the swap failed by its last event.
#[test]
fn t52_30_the_follow_facts_of_a_swap_of_version_two() {
    let uuid = Uuid::new_v4();
    let started = NOW - DAY;
    let maker = |events| maker_follow_facts(&maker_repr(uuid, "RIN", started, events));
    assert_eq!(maker(vec![maker_refund_required(), maker_aborted()]), V2FollowFacts {
        ticker: "RIN".to_owned(),
        lock: started + 2 * LOCK,
        failed: true,
        claim_ticker: "MARTY".to_owned(),
        claim_lock: started + 2 * LOCK,
    });
    assert!(maker(Vec::new()).failed);
    assert!(!maker(vec![MakerV2Event::Completed]).failed);

    let taker = |events| taker_follow_facts(&taker_repr(uuid, "KMD", started, events));
    let payment = taker(vec![taker_payment_refund_required(), taker_aborted()]);
    assert_eq!(payment, V2FollowFacts {
        ticker: "KMD".to_owned(),
        lock: started + LOCK,
        failed: true,
        claim_ticker: "MARTY".to_owned(),
        claim_lock: started + 2 * LOCK,
    });
    assert_eq!(taker(vec![taker_funding_refund_required()]).lock, started + 3 * LOCK);
    assert_eq!(
        taker(vec![taker_funding_refund_required()]).claim_lock,
        started + 2 * LOCK
    );
    assert_eq!(taker(Vec::new()).lock, started + 3 * LOCK);
    let both = taker(vec![taker_funding_refund_required(), taker_payment_refund_required()]);
    assert_eq!(both.lock, started + LOCK, "the last refund-required event decides");
    assert!(!taker(vec![TakerV2Event::Completed]).failed);

    let facts = |lock, claim_lock, failed| V2FollowFacts {
        ticker: "RIN".to_owned(),
        lock,
        failed,
        claim_ticker: "KMD".to_owned(),
        claim_lock,
    };
    let old = NOW - 30 * DAY - 1;
    assert!(v2_followup_candidate(&facts(NOW - 30 * DAY, old, true), NOW, 30 * DAY));
    assert!(!v2_followup_candidate(&facts(old, old, true), NOW, 30 * DAY));
    assert!(!v2_followup_candidate(&facts(NOW, NOW, false), NOW, 30 * DAY));
    // A pending claim counts from the lock time of the maker payment.
    assert!(v2_followup_candidate(&facts(old, NOW - 30 * DAY, true), NOW, 30 * DAY));

    assert!(v2_swap_failed(true, false));
    assert!(!v2_swap_failed(true, true));
    assert!(!v2_swap_failed(false, false));
    assert!(maker_completed(Some(&MakerV2Event::Completed)));
    assert!(!maker_completed(Some(&maker_aborted())));
    assert!(!maker_completed(None));
    assert!(taker_completed(Some(&TakerV2Event::Completed)));
    assert!(!taker_completed(Some(&taker_aborted())));
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 7:
/// at the start of the node the follow-up looks at the finished swaps of version two that failed and whose
/// refunded payment has its lock time within the window; not at a swap that completed, that is not finished, or whose
/// lock time is older.
#[test]
fn t52_30_the_followup_finds_the_failed_swaps_of_version_two_at_start() {
    let node = Node::new();
    let recent = NOW - DAY;
    let old = NOW - 40 * DAY;
    let maker = node.store_maker("RIN", recent, vec![maker_refund_required(), maker_aborted()], true);
    let taker = node.store_taker(
        "KMD",
        recent,
        vec![taker_payment_refund_required(), taker_aborted()],
        true,
    );
    node.store_maker("RIN", recent, vec![MakerV2Event::Completed], true);
    node.store_maker("RIN", recent, vec![maker_refund_required()], false);
    node.store_taker("KMD", old, vec![taker_payment_refund_required(), taker_aborted()], true);
    node.save_legacy(Role::Maker);

    let mut found = block_on(v2_followup_candidates(&node.ctx, NOW, 30 * DAY));
    found.sort();
    let mut expected = vec![maker, taker];
    expected.sort();
    assert_eq!(found, expected);
}

/// Counts the broadcasts of recorded bytes; each is accepted.
fn rebroadcasts_counted() -> &'static AtomicUsize {
    let rebroadcasts: &'static AtomicUsize = Box::leak(Box::default());
    TestCoin::legacy_htlc_spend_is_covered.mock_safe(|_| MockResult::Return(true));
    TestCoin::rebroadcast_recorded_spend.mock_safe(move |_, _| {
        rebroadcasts.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::pin(futures::future::ready(RecordedRebroadcast::Accepted)))
    });
    rebroadcasts
}

/// The bytes and the number of confirmations of each read of a refund's confirmation.
type ConfirmationReads = Rc<RefCell<Vec<(Vec<u8>, u64)>>>;

/// The reads of a refund's confirmation answer `answers` in order, then "not confirmed yet"; the answer holds the
/// bytes and the number of confirmations of each read.
fn confirmation_reads(answers: Vec<Result<(), String>>) -> ConfirmationReads {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let seen = asked.clone();
    let answers = RefCell::new(VecDeque::from(answers));
    TestCoin::wait_for_confirmations.mock_safe(move |_, bytes, count, _, _, _| {
        seen.borrow_mut().push((bytes.to_vec(), count));
        let answer = answers
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err("Waited too long for the transaction to be confirmed".to_owned()));
        MockResult::Return(Box::new(futures01::future::result(answer)))
    });
    asked
}

/// A node with the stub coins and a finished maker swap of version two on RIN whose step sent the refund
/// [`MY_REFUND`] on one host's answer; its maker payment has its lock time `age` seconds before the clock.
fn sent_on_one_host(age: u64) -> (Node, Uuid) {
    let node = Node::with_coins();
    let started = NOW - age - 2 * LOCK;
    let uuid = node.store_maker("RIN", started, vec![maker_refund_required(), maker_aborted()], true);
    let entry = run_refund_on_one_host("RIN", &refund_tx());
    block_on(record_attempt(&node.ctx, &uuid, entry));
    (node, uuid)
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 7:
/// the follow-up confirms a refund of version two only on the agreed read of its own confirmation, at one
/// confirmation; while it is not shown confirmed, the recorded bytes are broadcast again. Once confirmed, the swap is
/// left.
#[test]
fn t52_30_the_followup_confirms_a_refund_of_version_two_only_on_its_confirmation() {
    let (node, uuid) = sent_on_one_host(HOUR);
    let reads = confirmation_reads(vec![
        Err("Waited too long for the transaction to be confirmed".to_owned()),
        Ok(()),
    ]);
    let rebroadcasts = rebroadcasts_counted();
    let mut follow_up = FollowUp::new(pace(), vec![uuid]);

    block_on(follow_up.round(&node.ctx));
    assert_eq!(node.the_entry(&uuid).confirmed_at, None);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 1);
    assert!(follow_up.follows(&uuid));
    // The line says only what is known of a refund of version two; the text of a legacy refund is not used.
    let not_confirmed = "is not shown confirmed yet; its recorded bytes were broadcast again";
    assert_eq!(warnings_with(&uuid, not_confirmed), 1);
    assert_eq!(warnings_with(&uuid, "no host knows the refund"), 0);

    block_on(follow_up.round(&node.ctx));
    assert!(node.the_entry(&uuid).confirmed_at.is_some());
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 1);
    assert_eq!(*reads.borrow(), vec![(tx(MY_REFUND).tx_hex(), 1); 2]);

    block_on(follow_up.round(&node.ctx));
    assert!(!follow_up.follows(&uuid));
    assert_eq!(reads.borrow().len(), 2);
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 7:
/// a refund of version two that was mined and failed gets one warning and is left alone.
#[test]
fn t52_30_the_followup_leaves_a_mined_and_failed_refund_of_version_two_alone() {
    let (node, uuid) = sent_on_one_host(HOUR);
    let reads = confirmation_reads(vec![failed(&tx(MY_REFUND))]);
    let rebroadcasts = rebroadcasts_counted();
    let mut follow_up = FollowUp::new(pace(), vec![uuid]);

    for _ in 0..3 {
        block_on(follow_up.round(&node.ctx));
    }

    assert_eq!(warnings_with(&uuid, "was mined and failed"), 1);
    assert_eq!(reads.borrow().len(), 1);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0);
    assert_eq!(node.the_entry(&uuid).confirmed_at, None);
    assert!(!follow_up.follows(&uuid));
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 7:
/// a swap of version two whose refunded payment has its lock time more than the window ago is not looked at
/// again; one whose coin is not enabled is waited for; a refund the run noted is looked at without a restart.
#[test]
fn t52_30_the_followup_skips_a_swap_of_version_two_past_its_window_and_waits_for_its_coin() {
    let (node, uuid) = sent_on_one_host(31 * DAY);
    let reads = confirmation_reads(Vec::new());
    let mut follow_up = FollowUp::new(pace(), vec![uuid]);
    block_on(follow_up.round(&node.ctx));
    assert!(!follow_up.follows(&uuid));
    assert!(reads.borrow().is_empty());

    let other = node.store_maker("DOC", NOW - HOUR - 2 * LOCK, vec![maker_aborted()], true);
    block_on(record_attempt(
        &node.ctx,
        &other,
        run_refund_on_one_host("DOC", &refund_tx()),
    ));
    let mut follow_up = FollowUp::new(pace(), vec![other]);
    block_on(follow_up.round(&node.ctx));
    assert!(follow_up.follows(&other));
    assert!(reads.borrow().is_empty());

    // The step of a run notes its refund for the follow-up.
    let noted = node.store_maker("RIN", NOW - HOUR - 2 * LOCK, vec![maker_aborted()], true);
    let mut one_host = OneHostTry::new();
    assert!(step_read(&one_host, [Some(true), None]).is_err());
    assert!(one_more_attempt_at_bound(&mut one_host, true));
    assert_eq!(step_read(&one_host, [Some(true), None]), Ok(true));
    assert!(block_on(refund_sent_on_one_host(
        &node.ctx,
        &noted,
        "RIN",
        &mut one_host,
        &refund_tx()
    ))
    .is_some());
    let mut follow_up = FollowUp::new(pace(), Vec::new());
    block_on(follow_up.round(&node.ctx));
    assert!(follow_up.follows(&noted));
    assert_eq!(reads.borrow().len(), 1);
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8:
/// `recovered_later` of a swap of version two takes a refund sent on one host's answer only once it has
/// `confirmed_at`.
#[test]
fn t52_30_recovered_later_of_version_two_takes_a_one_host_refund_only_once_confirmed() {
    let mut entry = run_refund_on_one_host("RIN", &refund_tx());
    assert_eq!(
        recovered_later_of_v2(std::slice::from_ref(&entry), TAKER_SWAP_V2_TYPE),
        None
    );
    entry.confirmed_at = Some(1_800_000_100_000);
    let later =
        recovered_later_of_v2(std::slice::from_ref(&entry), TAKER_SWAP_V2_TYPE).expect("the confirmed refund is taken");
    assert_eq!(later.action, RecoveredSwapAction::RefundedMyPayment);
    assert_eq!(later.coin, "RIN");
    assert_eq!(later.confirmed_at, Some(1_800_000_100_000));
}

/// What the answers that carry the swap `uuid` show as `recovered_later`, in a fixed order: the versioned
/// `my_swap_status`, `my_recent_swaps` (the swap among its swaps) and `my_swap_recovery_status`.
fn shown(node: &Node, uuid: &Uuid) -> Vec<Json> {
    let answer = block_on(swap_v2_rpcs::my_swap_status_rpc(
        node.ctx.clone(),
        json::from_value(json!({ "uuid": uuid })).unwrap(),
    ));
    let status = json::to_value(answer.ok().expect("the handler answers")).unwrap();
    let answer = block_on(swap_v2_rpcs::my_recent_swaps_rpc(
        node.ctx.clone(),
        json::from_value(json!({ "limit": 100 })).unwrap(),
    ));
    let recent = json::to_value(answer.ok().expect("the handler answers")).unwrap();
    let in_recent = recent["swaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|swap| swap["swap_data"]["uuid"] == json!(uuid))
        .expect("the swap is among the recent swaps")["swap_data"]["recovered_later"]
        .clone();
    let recovery = json::to_value(node.status(uuid).unwrap()).unwrap();
    vec![
        status["swap_data"]["recovered_later"].clone(),
        in_recent,
        recovery["recovered_later"].clone(),
    ]
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8:
/// a finished swap of version two that failed (its last event is `Aborted` or a refunded end) shows the
/// confirmed refund as `recovered_later` in every answer that carries it; a swap that completed, and one that is not
/// finished, show no member.
#[test]
fn t52_30_the_answers_of_a_failed_swap_of_version_two_carry_recovered_later() {
    let node = Node::new();
    let refunded = MakerV2Event::MakerPaymentRefunded {
        maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
        maker_payment_refund: StoredTx::with_fixed_hash(vec![0x01]),
        reason: AbortReason::InternalError("the taker did not pay".to_owned()),
    };
    let swaps = [
        (
            node.store_maker("DOC", NOW, vec![maker_refund_required(), maker_aborted()], true),
            true,
        ),
        (
            node.store_maker("DOC", NOW, vec![maker_refund_required(), refunded], true),
            true,
        ),
        (
            node.store_taker("KMD", NOW, vec![taker_payment_refund_required(), taker_aborted()], true),
            true,
        ),
        (node.store_maker("DOC", NOW, vec![MakerV2Event::Completed], true), false),
        (node.store_taker("KMD", NOW, vec![TakerV2Event::Completed], true), false),
        (
            node.store_maker("DOC", NOW, vec![maker_refund_required(), maker_aborted()], false),
            false,
        ),
    ];
    for (uuid, _) in swaps.iter() {
        let mut entry = run_refund_on_one_host("DOC", &refund_tx());
        entry.confirmed_at = Some(1_800_000_100_000);
        block_on(record_attempt(&node.ctx, uuid, entry));
    }

    for (place, (uuid, carries)) in swaps.iter().enumerate() {
        for (answer, member) in shown(&node, uuid).into_iter().enumerate() {
            if *carries {
                assert_eq!(member["action"], "RefundedMyPayment", "swap {place}, answer {answer}");
                assert_eq!(
                    member["confirmed_at"], 1_800_000_100_000u64,
                    "swap {place}, answer {answer}"
                );
            } else {
                assert!(member.is_null(), "swap {place}, answer {answer}");
            }
        }
    }

    // An unconfirmed refund sent on one host's answer is not shown.
    let unconfirmed = node.store_maker("DOC", NOW, vec![maker_refund_required(), maker_aborted()], true);
    block_on(record_attempt(
        &node.ctx,
        &unconfirmed,
        run_refund_on_one_host("DOC", &refund_tx()),
    ));
    assert!(shown(&node, &unconfirmed).iter().all(Json::is_null));
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8:
/// a record that cannot be read gives no member and one log line; the record of a swap that did not fail is
/// not read.
#[test]
fn t52_30_an_unreadable_record_gives_no_member_and_one_log_line() {
    let node = Node::new();
    let uuid = node.store_maker("DOC", NOW, vec![maker_refund_required(), maker_aborted()], true);
    let path = node.record_path(&uuid);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"not a record").unwrap();

    assert_eq!(
        block_on(recovered_later_for_v2_answer(
            &node.ctx,
            &uuid,
            MAKER_SWAP_V2_TYPE,
            false
        )),
        None
    );
    assert!(logged_lines_naming(&uuid).is_empty());
    assert_eq!(
        block_on(recovered_later_for_v2_answer(
            &node.ctx,
            &uuid,
            MAKER_SWAP_V2_TYPE,
            true
        )),
        None
    );
    assert_eq!(
        warnings_with(
            &uuid,
            "the recovery record could not be read, so the answer has no member recovered_later"
        ),
        1
    );
}

/// The claim of the maker payment of these tests, as the lock time of its transaction.
const MY_CLAIM: u32 = 73;

/// The claim [`MY_CLAIM`] as a coin's send gives it.
fn claim_tx() -> UtxoTx {
    UtxoTx {
        lock_time: MY_CLAIM,
        ..Default::default()
    }
}

/// The entry of the claim [`MY_CLAIM`] on `coin` as an attempt of `recover_funds_of_swap` writes it (`accepted`),
/// with `confirmed_at`.
fn claim_entry(coin: &str, confirmed_at: Option<u64>) -> RecoveryEntry {
    let mut entry = run_refund_on_one_host(coin, &claim_tx());
    entry.action = Some(RecoveredSwapAction::SpentOtherPayment);
    entry.sent_on_one_host = false;
    entry.confirmed_at = confirmed_at;
    entry
}

/// The entry of the refund [`MY_REFUND`] on `coin` sent on agreed reads (`accepted`).
fn refund_entry(coin: &str) -> RecoveryEntry {
    let mut entry = run_refund_on_one_host(coin, &refund_tx());
    entry.sent_on_one_host = false;
    entry
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8: a claim of a swap of version two counts only once it
/// has `confirmed_at`. A record with a claim that holds a transaction shows no refund: an unconfirmed claim after an
/// accepted refund gives no member, and a confirmed one is the member. Without such a claim, refunds are taken as
/// before.
#[test]
fn t52_30_recovered_later_of_version_two_takes_a_claim_only_once_confirmed() {
    let claim = claim_entry("RIN", None);
    assert_eq!(
        recovered_later_of_v2(std::slice::from_ref(&claim), TAKER_SWAP_V2_TYPE),
        None
    );
    let refund = refund_entry("KMD");
    assert_eq!(
        recovered_later_of_v2(&[refund.clone(), claim.clone()], TAKER_SWAP_V2_TYPE),
        None,
        "a refund was shown next to an unconfirmed claim"
    );

    let confirmed = claim_entry("RIN", Some(1_800_000_200_000));
    for attempts in [vec![confirmed.clone()], vec![refund.clone(), confirmed.clone()]] {
        let later = recovered_later_of_v2(&attempts, TAKER_SWAP_V2_TYPE).expect("the confirmed claim is taken");
        assert_eq!(later.action, RecoveredSwapAction::SpentOtherPayment);
        assert_eq!(later.coin, "RIN");
        assert_eq!(later.confirmed_at, Some(1_800_000_200_000));
        assert!(later.tx_hash == tx(MY_CLAIM).tx_hash(), "not the hash of the claim");
    }

    let later = recovered_later_of_v2(std::slice::from_ref(&refund), TAKER_SWAP_V2_TYPE).expect("the refund is taken");
    assert_eq!(later.action, RecoveredSwapAction::RefundedMyPayment);
    // A claim entry without a transaction does not hide the refund.
    let mut without_tx = claim_entry("RIN", None);
    without_tx.tx_hash = None;
    without_tx.tx_hex = None;
    let later = recovered_later_of_v2(&[refund, without_tx], TAKER_SWAP_V2_TYPE).expect("the refund is taken");
    assert_eq!(later.action, RecoveredSwapAction::RefundedMyPayment);
}

impl Node {
    /// Stores a taker swap of version two on the maker coin `maker_coin` and the taker coin `taker_coin`, finished
    /// and failed with `events`, and returns its uuid.
    fn store_taker_on(&self, maker_coin: &str, taker_coin: &str, started_at: u64, events: Vec<TakerV2Event>) -> Uuid {
        let uuid = Uuid::new_v4();
        let mut repr = taker_repr(uuid, taker_coin, started_at, Vec::new());
        repr.maker_coin = maker_coin.to_owned();
        let mut storage = TakerSwapStorage::new(self.ctx.clone());
        block_on(storage.store_repr(uuid, repr)).unwrap();
        for event in events {
            block_on(storage.store_event(uuid, event)).unwrap();
        }
        block_on(storage.mark_finished(uuid)).unwrap();
        uuid
    }
}

/// A node with the stub coins and a failed taker swap of version two on the maker coin RIN and the taker coin KMD
/// whose recovery sent the claim [`MY_CLAIM`]; its maker payment has its lock time `age` seconds before the clock.
fn claim_pending(age: u64) -> (Node, Uuid) {
    let node = Node::with_coins();
    let started = NOW - age - 2 * LOCK;
    let uuid = node.store_taker_on("RIN", "KMD", started, vec![
        taker_payment_refund_required(),
        taker_aborted(),
    ]);
    block_on(record_attempt(&node.ctx, &uuid, claim_entry("RIN", None)));
    (node, uuid)
}

/// The reads of a confirmation when one host shows the transaction confirmed and the other does not answer: a read
/// gives "confirmed" only when it may take one host's answer, inside a relaxing scope at the time it is polled;
/// otherwise it is undetermined for too few answers. Counts the reads.
fn one_host_confirmation() -> &'static AtomicUsize {
    let reads: &'static AtomicUsize = Box::leak(Box::default());
    TestCoin::wait_for_confirmations.mock_safe(move |_, _, _, _, _, _| {
        reads.fetch_add(1, Ordering::SeqCst);
        let read = futures01::future::lazy(|| match coins::one_host_refund::relaxes() {
            true => Ok(()),
            false => Err("too few hosts answered: 1 of 2".to_owned()),
        });
        MockResult::Return(Box::new(read))
    });
    reads
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8: the follow-up confirms a claim of version two only by
/// the agreed read of its own confirmation; one host's answer alone writes nothing, and nothing is broadcast for a
/// claim. Once confirmed, the claim is the member `recovered_later`, and the swap is left.
#[test]
fn t52_30_the_followup_confirms_a_claim_of_version_two_only_by_agreed_reads() {
    let (node, uuid) = claim_pending(HOUR);
    let one_host = one_host_confirmation();
    let rebroadcasts = rebroadcasts_counted();
    let mut follow_up = FollowUp::new(pace(), vec![uuid]);
    for round in 1..=2 {
        block_on(follow_up.round(&node.ctx));
        assert_eq!(one_host.load(Ordering::SeqCst), round);
        assert_eq!(
            node.the_entry(&uuid).confirmed_at,
            None,
            "one host's answer confirmed the claim"
        );
        assert!(follow_up.follows(&uuid));
    }
    assert_eq!(recovered_later_of_v2(&node.entries(&uuid), TAKER_SWAP_V2_TYPE), None);

    let reads = confirmation_reads(vec![Ok(())]);
    block_on(follow_up.round(&node.ctx));
    let entry = node.the_entry(&uuid);
    assert!(entry.confirmed_at.is_some());
    assert_eq!(entry.broadcast, RecoveryBroadcast::Found);
    assert_eq!(*reads.borrow(), vec![(tx(MY_CLAIM).tx_hex(), 1)]);
    assert_eq!(warnings_with(&uuid, "is confirmed by agreed reads"), 1);
    let later = recovered_later_of_v2(&node.entries(&uuid), TAKER_SWAP_V2_TYPE).expect("the confirmed claim is taken");
    assert_eq!(later.action, RecoveredSwapAction::SpentOtherPayment);

    block_on(follow_up.round(&node.ctx));
    assert!(!follow_up.follows(&uuid));
    assert_eq!(reads.borrow().len(), 1);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0, "a claim was broadcast");
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8: a claim of version two that was mined and failed gets
/// one warning, is left alone and never counts.
#[test]
fn t52_30_the_followup_leaves_a_mined_and_failed_claim_of_version_two_alone() {
    let (node, uuid) = claim_pending(HOUR);
    let reads = confirmation_reads(vec![failed(&tx(MY_CLAIM))]);
    let rebroadcasts = rebroadcasts_counted();
    let mut follow_up = FollowUp::new(pace(), vec![uuid]);
    for _ in 0..3 {
        block_on(follow_up.round(&node.ctx));
    }
    assert_eq!(
        warnings_with(&uuid, "was mined and failed; it did not take the payment"),
        1
    );
    assert_eq!(reads.borrow().len(), 1);
    assert_eq!(node.the_entry(&uuid).confirmed_at, None);
    assert_eq!(recovered_later_of_v2(&node.entries(&uuid), TAKER_SWAP_V2_TYPE), None);
    assert!(!follow_up.follows(&uuid));
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0, "a claim was broadcast");
}

/// CRD ch.52, the status note of 2026-12-22 after R34, items 7 and 8: each check of a swap of version two has its
/// own window and waits for its own coin. A claim past the window of the maker payment is not read; a refund past its
/// own window is not read while the claim is; a claim is read while the taker coin is not enabled, and a refund while
/// the maker coin is not. A claim of a legacy swap is not read.
#[test]
fn t52_30_each_check_of_version_two_has_its_own_window_and_coin() {
    let node = Node::with_coins();
    let reads = confirmation_reads(Vec::new());
    let rebroadcasts = rebroadcasts_counted();
    let claim = tx(MY_CLAIM).tx_hex();
    let refund = tx(MY_REFUND).tx_hex();
    let payment_refund = || vec![taker_payment_refund_required(), taker_aborted()];
    let swap = |maker_coin: &str, taker_coin: &str, started: u64, events: Vec<TakerV2Event>| {
        let uuid = node.store_taker_on(maker_coin, taker_coin, started, events);
        block_on(record_attempt(
            &node.ctx,
            &uuid,
            run_refund_on_one_host(taker_coin, &refund_tx()),
        ));
        block_on(record_attempt(&node.ctx, &uuid, claim_entry(maker_coin, None)));
        uuid
    };
    let looked_at = |uuid: Uuid| {
        let before = reads.borrow().len();
        let mut follow_up = FollowUp::new(pace(), vec![uuid]);
        block_on(follow_up.round(&node.ctx));
        let read: Vec<Vec<u8>> = reads.borrow()[before..]
            .iter()
            .map(|(bytes, _)| bytes.clone())
            .collect();
        (follow_up.follows(&uuid), read)
    };

    // Both windows past.
    let past = swap("RIN", "KMD", NOW - 31 * DAY - 2 * LOCK, payment_refund());
    assert_eq!(looked_at(past), (false, Vec::new()));
    // The refund of the taker payment counts from one lock duration, the claim from two.
    let claim_open = swap("RIN", "KMD", NOW - 30 * DAY - 2 * LOCK + MINUTE, payment_refund());
    assert_eq!(looked_at(claim_open), (true, vec![claim.clone()]));
    // The refund of the funding counts from three lock durations.
    let funding = vec![taker_funding_refund_required(), taker_aborted()];
    let refund_open = swap("RIN", "KMD", NOW - 30 * DAY - 3 * LOCK + MINUTE, funding);
    assert_eq!(looked_at(refund_open), (true, vec![refund.clone()]));
    // Each check waits for its own coin.
    let taker_coin_off = swap("RIN", "DOC", NOW - HOUR - 2 * LOCK, payment_refund());
    assert_eq!(looked_at(taker_coin_off), (true, vec![claim]));
    let maker_coin_off = swap("MARTY", "KMD", NOW - HOUR - 2 * LOCK, payment_refund());
    assert_eq!(looked_at(maker_coin_off), (true, vec![refund]));

    let legacy = node.save_legacy(Role::Taker);
    block_on(record_attempt(&node.ctx, &legacy, claim_entry("RIN", None)));
    assert_eq!(looked_at(legacy), (false, Vec::new()));
    assert_eq!(
        rebroadcasts.load(Ordering::SeqCst),
        2,
        "only the two refunds are broadcast again"
    );
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8: an attempt of `recover_funds_of_swap` of version two
/// whose entry is a claim notes the swap for the follow-up; a refund on agreed reads is not noted.
#[test]
fn t52_30_a_recovery_of_version_two_notes_its_claim_for_the_followup() {
    let node = Node::new();
    let uuid = Uuid::new_v4();
    let answer = block_on(recorded_attempt(
        &node.ctx,
        uuid,
        RecoveryStages::for_v2(),
        |_| async move {
            Ok(RecoveredSwap {
                action: RecoveredSwapAction::SpentOtherPayment,
                coin: "RIN".to_owned(),
                transaction: tx(MY_CLAIM),
            })
        },
    ));
    assert!(answer.is_ok());
    let entry = node.the_entry(&uuid);
    assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
    assert!(entry.tx_hex.is_some());
    assert_eq!(entry.confirmed_at, None);
    assert!(
        noted_for_followup(&node, &uuid),
        "the follow-up was not told of the claim"
    );

    let refunded = Uuid::new_v4();
    let answer = block_on(recorded_attempt(
        &node.ctx,
        refunded,
        RecoveryStages::for_v2(),
        |_| async move { Ok(my_refund("RIN")) },
    ));
    assert!(answer.is_ok());
    assert!(!noted_for_followup(&node, &refunded));
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8: an attempt of `recover_funds_of_swap` of a legacy swap
/// whose entry is a claim not confirmed yet does not note the swap for the follow-up, which reads claims of swaps of
/// version two only.
#[test]
fn t52_30_a_recovery_of_a_legacy_swap_does_not_note_its_claim_for_the_followup() {
    let node = Node::new();
    let uuid = Uuid::new_v4();
    let answer = block_on(recorded_attempt(
        &node.ctx,
        uuid,
        RecoveryStages::for_legacy(Vec::new()),
        |_| async move {
            Ok(RecoveredSwap {
                action: RecoveredSwapAction::SpentOtherPayment,
                coin: "RIN".to_owned(),
                transaction: tx(MY_CLAIM),
            })
        },
    ));
    assert!(answer.is_ok());
    let entry = node.the_entry(&uuid);
    assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
    assert!(entry.tx_hex.is_some());
    assert_eq!(entry.confirmed_at, None);
    assert!(!entry.sent_on_one_host);
    assert!(
        !noted_for_followup(&node, &uuid),
        "the claim of a legacy swap was noted"
    );
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8: a failed swap of version two whose claim window is open
/// is a candidate at the start of the node also when the window of its refunded payment is past; a completed one is
/// not.
#[test]
fn t52_30_a_failed_swap_of_version_two_with_a_pending_claim_is_a_candidate() {
    let node = Node::new();
    let started = NOW - 30 * DAY - 2 * LOCK + MINUTE;
    let failed = node.store_taker(
        "KMD",
        started,
        vec![taker_payment_refund_required(), taker_aborted()],
        true,
    );
    block_on(record_attempt(&node.ctx, &failed, claim_entry("MARTY", None)));
    let completed = node.store_taker("KMD", started, vec![TakerV2Event::Completed], true);
    block_on(record_attempt(&node.ctx, &completed, claim_entry("MARTY", None)));
    assert_eq!(block_on(v2_followup_candidates(&node.ctx, NOW, 30 * DAY)), vec![failed]);
}

/// `source` without its white space, so that a check of its text does not rest on its layout.
fn squeezed(source: &str) -> String {
    let text: String = source.chars().filter(|c| !c.is_whitespace()).collect();
    // A trailing comma that the formatter adds to a call laid out over several lines.
    text.replace(",)", ")")
}

fn taker_source() -> String { squeezed(include_str!("taker_swap_v2.rs")) }

fn maker_source() -> String { squeezed(include_str!("maker_swap_v2.rs")) }

/// CRD ch.52, the status note of 2026-12-22 after R34, item 8, as changed by claim care by chain time, step A2: the
/// maker's recovery of version two now ends with a claim in one place only, the broadcast of its recorded claim at the
/// 30-day end of the care, so the claim filter of version two ([`recovered_later_of_v2`]) depends on the role. In the
/// source: the maker's recovery answers the refund of the maker payment and that one claim, it notes no failed send
/// itself, and the trace of the attempt is used only by the refund's failed send, which notes a refund.
#[test]
fn t52_30_the_makers_recovery_of_version_two_claims_only_at_the_end_of_the_claim_care() {
    let maker = maker_source();
    assert_eq!(maker.matches("RecoveredSwapAction::SpentOtherPayment").count(), 1);
    assert!(maker.contains(&squeezed(
        "ClaimRecovery::Broadcast(Ok(_)) => Ok(super::RecoveredSwap {
            action: super::RecoveredSwapAction::SpentOtherPayment,"
    )));
    assert_eq!(maker.matches("RecoveredSwapAction::").count(), 2);
    assert_eq!(maker.matches("RecoveredSwap{").count(), 2);
    assert!(maker.contains(&squeezed(
        "MakerRefundAttempt::Refunded(refund_tx) => Ok(super::RecoveredSwap {
            action: super::RecoveredSwapAction::RefundedMyPayment,"
    )));
    assert_eq!(maker.matches("send_failed(").count(), 0);
    assert!(maker.contains("failed.note_in(trace,sm.maker_coin.ticker());"));
    assert_eq!(maker.matches("failed.note_in(").count(), 1);
    let v2 = squeezed(include_str!("one_host_v2.rs"));
    assert!(v2.contains("trace.send_failed(RecoveredSwapAction::RefundedMyPayment,ticker,self.kept.clone());"));
}

/// The claim filter of version two by role (claim care by chain time, step A2): a maker record with a claim that is
/// not confirmed and then a refund shows the refund, as the maker refunds only after its claim lost; a maker record
/// with a confirmed claim shows the claim; the taker's rule is unchanged, and an unconfirmed claim hides its refunds.
#[test]
fn t52_30_the_claim_filter_of_version_two_depends_on_the_role() {
    let claim = claim_entry("RIN", None);
    let refund = refund_entry("KMD");
    let confirmed = claim_entry("RIN", Some(1_800_000_200_000));

    let later = recovered_later_of_v2(&[claim.clone(), refund.clone()], MAKER_SWAP_V2_TYPE)
        .expect("the maker's refund after a lost claim is taken");
    assert_eq!(later.action, RecoveredSwapAction::RefundedMyPayment);
    assert_eq!(later.coin, "KMD");
    assert_eq!(
        recovered_later_of_v2(std::slice::from_ref(&claim), MAKER_SWAP_V2_TYPE),
        None
    );
    for attempts in [vec![confirmed.clone()], vec![confirmed.clone(), refund.clone()]] {
        let later = recovered_later_of_v2(&attempts, MAKER_SWAP_V2_TYPE).expect("the confirmed claim is taken");
        assert_eq!(later.action, RecoveredSwapAction::SpentOtherPayment);
        assert_eq!(later.confirmed_at, Some(1_800_000_200_000));
    }

    assert_eq!(
        recovered_later_of_v2(&[claim.clone(), refund.clone()], TAKER_SWAP_V2_TYPE),
        None,
        "the taker's refund was shown next to an unconfirmed claim"
    );
    let later = recovered_later_of_v2(&[confirmed, refund.clone()], TAKER_SWAP_V2_TYPE).expect("the confirmed claim");
    assert_eq!(later.action, RecoveredSwapAction::SpentOtherPayment);
    // Without a claim both roles take the refund.
    for swap_type in [MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE] {
        let later = recovered_later_of_v2(std::slice::from_ref(&refund), swap_type).expect("the refund is taken");
        assert_eq!(later.action, RecoveredSwapAction::RefundedMyPayment);
    }
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 4,
/// in the source of the step: the branch of the funding refund is decided before the attempt's first read,
/// and the attempt runs on it.
#[test]
fn t52_30_the_branch_of_the_funding_refund_is_decided_before_its_first_read() {
    let taker = taker_source();
    let attempt = squeezed(
        "pub(super) async fn refund_attempt(&self, sm: &TakerSwapStateMachine<M, T>) -> FundingRefundAttempt<T::Tx> {
            let branch = funding_refund_branch(now_ms() / 1000, sm.taker_funding_locktime());
            on_funding_branch(&branch, self.refund_attempt_on(sm, &branch)).await
        }",
    );
    assert!(
        taker.contains(&attempt),
        "the funding refund attempt does not decide its branch first"
    );
    assert_eq!(taker.matches("funding_refund_branch(").count(), 1);
}

/// CRD ch.52, the status note of 2026-12-22 after R34, item 3,
/// in the source of the step: the maker's look at the taker payment runs strict.
#[test]
fn t52_30_the_makers_look_is_strict_in_its_source() {
    let maker = maker_source();
    let look = squeezed(
        "let look = sm
            .taker_coin
            .find_taker_payment_spend_tx(taker_payment_tx, taker_coin_start_block, wait_until);
        match strict(look).await {",
    );
    assert!(maker.contains(&look), "the maker's look does not run strict");
}

/// CRD ch.52, the status note of 2026-12-22 after R34, items 1 and 5,
/// in the source of the three refund steps: each attempt runs in the scope of the step, a refund sent
/// on one answer ends the step with its existing abort reason, a failed send writes the run's entry after one answer,
/// and the bound allows the one more attempt.
#[test]
fn t52_30_each_refund_step_of_version_two_is_wired_for_one_answer() {
    let taker = taker_source();
    let maker = maker_source();
    let sent = |reason: &str| {
        squeezed(&format!(
            "let sent = refund_sent_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &refund_tx).await;
             if let Some(text) = sent {{ {reason} return Self::change_state(Aborted::new(reason), sm).await; }}"
        ))
    };
    assert!(taker.contains(&sent("let reason = AbortReason::TakerFundingRefundFailed(text);")));
    assert!(taker.contains(&sent("let reason = AbortReason::TakerPaymentRefundFailed(text);")));
    let maker_sent = squeezed(
        "let sent = refund_sent_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &refund_tx).await;
         if let Some(text) = sent {
             return Self::change_state(Aborted::new(AbortReason::InternalError(text)), sm).await;
         }",
    );
    assert!(maker.contains(&maker_sent));

    // A failed send writes the run's entry when a read took one host's answer, then aborts with the send's error.
    let send_failed = |variant: &str, coin: &str| {
        squeezed(&format!(
            "{variant}::SendFailed(failed) => {{
                 let ticker = sm.{coin}.ticker();
                 refund_send_failed_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &failed).await;
                 return Self::change_state(Aborted::new(failed.reason), sm).await;
             }}"
        ))
    };
    assert!(taker.contains(&send_failed("FundingRefundAttempt", "taker_coin")));
    assert!(taker.contains(&send_failed("TakerRefundAttempt", "taker_coin")));
    assert!(maker.contains(&send_failed("MakerRefundAttempt", "maker_coin")));

    for (source, attempt) in [
        (&taker, "within(one_host.scope_for_read(), self.refund_attempt(sm))"),
        (
            &taker,
            "within(one_host.scope_for_read(), self.refund_attempt(sm, claim_inputs.as_ref()))",
        ),
        (
            &maker,
            "within(one_host.scope_for_read(), self.refund_attempt(sm, &claim_step))",
        ),
    ] {
        assert!(
            source.contains(&squeezed(attempt)),
            "an attempt outside the scope of its step"
        );
    }

    let bound = |unanswered: &str| {
        squeezed(&format!(
            "if one_more_attempt_at_bound(&mut one_host, {unanswered}) {{ continue; }}"
        ))
    };
    assert_eq!(taker.matches(&bound("true")).count(), 1);
    assert_eq!(taker.matches(&bound("plain_unanswered")).count(), 1);
    assert_eq!(maker.matches(&bound("plain_unanswered")).count(), 1);
    // Only the plain unanswered attempt sets it.
    assert_eq!(taker.matches("plain_unanswered=true;").count(), 1);
    assert_eq!(maker.matches("plain_unanswered=true;").count(), 1);
}

// The recovery of a swap whose read outside a refund step ended at its bound
// (docs/plans/v2-recovery-of-capped-endings.md).
//
// The gate is the one `recover_funds_of_swap` uses, run on the saved events; the refund step it builds is the one the
// existing endings run, and its reads are the two-host reads above, inside the attempt the call records.

use crate::mm2::lp_swap::evidence_wait::{recovery_unanswered_text, Read};
use crate::mm2::lp_swap::maker_swap_v2::{claim_step_from_history, recoverable_maker_refund, ClaimStep};
use crate::mm2::lp_swap::swap_v2_common::{judge_look, undetermined_cap_reason, Look, StoredTxPreimage};
use crate::mm2::lp_swap::taker_swap_v2::{claim_inputs_from_history, recoverable_taker_refund, RecoverableTakerRefund};
use coins::eth::EthCoin;

fn preimage() -> StoredTxPreimage {
    StoredTxPreimage {
        preimage: BytesJson::from(vec![0xC1]),
        signature: BytesJson::from(vec![0xC2]),
    }
}

/// The taker's two states that search for the maker's claim of the taker payment.
fn taker_payment_sent_states() -> [TakerV2Event; 2] {
    let sent = |skipped: bool| {
        let (taker_payment, maker_payment) = (
            StoredTx::with_fixed_hash(vec![0xBB]),
            StoredTx::with_fixed_hash(vec![0xAA]),
        );
        if skipped {
            TakerV2Event::TakerPaymentSentPreimageSendingSkipped {
                maker_coin_start_block: 1,
                taker_coin_start_block: 2,
                negotiation_data: taker_negotiation(),
                taker_payment,
                maker_payment,
            }
        } else {
            TakerV2Event::TakerPaymentSent {
                maker_coin_start_block: 1,
                taker_coin_start_block: 2,
                negotiation_data: taker_negotiation(),
                taker_payment,
                maker_payment,
            }
        }
    };
    [sent(false), sent(true)]
}

/// The taker's state that reads the confirmation of the maker payment.
fn maker_payment_received() -> TakerV2Event {
    TakerV2Event::MakerPaymentAndFundingSpendPreimgReceived {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: taker_negotiation(),
        taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
        funding_spend_preimage: preimage(),
        maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
    }
}

/// The maker's state that searches for the spend of the taker funding.
fn maker_payment_sent() -> MakerV2Event {
    MakerV2Event::MakerPaymentSentFundingSpendGenerated {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
        taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
        funding_spend_preimage: preimage(),
        taker_funding_premium: None,
    }
}

/// The maker's two states that read the confirmation of the taker payment.
fn taker_payment_received_states() -> [MakerV2Event; 2] {
    let (maker_payment, taker_payment) = (
        StoredTx::with_fixed_hash(vec![0xAA]),
        StoredTx::with_fixed_hash(vec![0xEE]),
    );
    [
        MakerV2Event::TakerPaymentReceived {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            maker_payment: maker_payment.clone(),
            taker_payment: taker_payment.clone(),
        },
        MakerV2Event::TakerPaymentReceivedPreimageSkipped {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            maker_payment,
            taker_payment,
        },
    ]
}

/// The undetermined error of a read as a coin reports it.
fn undetermined_read() -> String { coins::swap_evidence::undetermined("the nodes disagree", &["a.test", "b.test"]) }

/// The `Aborted` event a taker run writes when its read `read` on `ticker` ended at its bound.
fn taker_bound(read: CappedRead, ticker: &str) -> TakerV2Event {
    TakerV2Event::Aborted {
        reason: undetermined_cap_reason(read, ticker, &undetermined_read()),
    }
}

/// The `Aborted` event a maker run writes when its read `read` on `ticker` ended at its bound.
fn maker_bound(read: CappedRead, ticker: &str) -> MakerV2Event {
    MakerV2Event::Aborted {
        reason: undetermined_cap_reason(read, ticker, &undetermined_read()),
    }
}

/// One attempt of the refund of the taker payment on KMD as the recovery makes it, over two scripted hosts: the refund
/// gate reads `gate`, then the look for the maker's claim reads `look` (an answer `true` is a determined "not spent").
/// `claim` is a claim the look found instead, with whether its secret matches the hash. The answer is the recovery's:
/// the refund, the claim of the maker payment on MARTY, or the "not determined" text of the read.
async fn taker_payment_attempt(
    gate: [Option<bool>; 2],
    look: [Option<bool>; 2],
    claim: Option<bool>,
) -> Result<RecoveredSwap, String> {
    let unanswered =
        |read: CappedRead, text: &str| recovery_unanswered_text("KMD", read.read_kind(), text, "taker payment");
    match read_of_two_hosts(gate).await {
        Ok(true) => (),
        Ok(false) => return Err("too early".to_owned()),
        Err(text) => return Err(unanswered(CappedRead::TakerRefundGate, &text)),
    }
    let found = match claim {
        Some(matches) => Ok(Some((matches, ()))),
        None => read_of_two_hosts(look)
            .await
            .map(|not_spent| (!not_spent).then_some((false, ()))),
    };
    match judge_look(found, false) {
        Look::RefundGoesOn => Ok(my_refund("KMD")),
        Look::Claimed(()) => Ok(RecoveredSwap {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: "MARTY".to_owned(),
            transaction: tx(MY_CLAIM),
        }),
        Look::Unanswered(text) => Err(unanswered(CappedRead::TakerRefundLook, &text)),
    }
}

/// One attempt of the refund of the taker funding on KMD as the recovery makes it on `branch`, over two scripted hosts:
/// the search for the spend of the funding reads `search` (an answer `true` is a determined "not spent").
async fn taker_funding_attempt(
    branch: FundingRefundBranch,
    search: [Option<bool>; 2],
) -> Result<RecoveredSwap, String> {
    match on_funding_branch(&branch, read_of_two_hosts(search)).await {
        Ok(true) => Ok(my_refund("KMD")),
        Ok(false) => Err("the taker funding is spent".to_owned()),
        Err(text) => Err(recovery_unanswered_text(
            "KMD",
            CappedRead::FundingRefundSearch.read_kind(),
            &text,
            "taker funding",
        )),
    }
}

/// One attempt of the refund of the maker payment on RIN as the recovery makes it for `claim_step`, over two scripted
/// hosts: the refund gate reads `gate`, then, for a swap that reached the claim step, the strict look at the taker
/// payment on MARTY reads `look` (an answer `true` is a determined "not spent").
async fn maker_payment_attempt(
    claim_step: &ClaimStep,
    gate: [Option<bool>; 2],
    look: [Option<bool>; 2],
) -> Result<RecoveredSwap, String> {
    match read_of_two_hosts(gate).await {
        Ok(true) => (),
        Ok(false) => return Err("too early".to_owned()),
        Err(text) => return Err(recovery_unanswered_text("RIN", Read::Gate, &text, "maker payment")),
    }
    match claim_step {
        ClaimStep::NotReached => (),
        ClaimStep::Unknown => return Err("history lacks inputs".to_owned()),
        ClaimStep::Reached { .. } => {
            let found = strict(read_of_two_hosts(look))
                .await
                .map(|not_spent| (!not_spent).then_some((false, ())));
            match judge_look(found, true) {
                Look::RefundGoesOn => (),
                Look::Claimed(()) => return Err("claimed".to_owned()),
                Look::Unanswered(text) => {
                    return Err(recovery_unanswered_text("MARTY", Read::Look, &text, "maker payment"))
                },
            }
        },
    }
    Ok(my_refund("RIN"))
}

/// Runs `attempt` as `recover_funds_of_swap` runs an attempt of a swap of version two and answers its answer and the
/// entry it wrote.
fn recorded<Fut>(node: &Node, uuid: Uuid, attempt: Fut) -> (Result<RecoveredSwap, String>, RecoveryEntry)
where
    Fut: std::future::Future<Output = Result<RecoveredSwap, String>>,
{
    let answer = block_on(recorded_attempt(&node.ctx, uuid, RecoveryStages::for_v2(), |_| attempt));
    let entry = node.entries(&uuid).last().cloned().expect("the attempt wrote no entry");
    (answer, entry)
}

/// The taker's search for the maker's claim of the taker payment ended at its bound, in either state: the recovery
/// builds the refund of the taker payment from the saved events, with the inputs of its look. Both hosts undetermined,
/// or two hosts that disagree, build no refund and answer the "not determined" text; one host back refunds the taker
/// payment, with `sent_on_one_host` and noted for the follow-up; a found claim whose secret matches the hash claims the
/// maker payment.
#[test]
fn a_taker_payment_left_at_the_bound_of_the_claim_search_is_refunded_or_claimed_by_the_recovery() {
    let node = Node::new();
    let started = NOW - DAY;
    let agreed = [Some(true), Some(true)];
    for sent in taker_payment_sent_states() {
        let events = vec![sent, taker_bound(CappedRead::TakerPaymentSpendSearch, "KMD")];
        match recoverable_taker_refund::<EthCoin, EthCoin>(&events) {
            Some(RecoverableTakerRefund::Payment(step)) => {
                assert_eq!(step.taker_payment, StoredTx::with_fixed_hash(vec![0xBB]));
                assert!(matches!(step.reason, AbortReason::MakerDidNotSpendInTime(_)));
            },
            _ => panic!("the recovery does not build the refund of the taker payment"),
        }
        assert!(
            claim_inputs_from_history(&events).is_some(),
            "the look lacks its inputs"
        );

        for look in [[None, None], [Some(true), Some(false)]] {
            let uuid = node.store_taker("KMD", started, events.clone(), true);
            let (answer, entry) = recorded(&node, uuid, taker_payment_attempt(agreed, look, None));
            let text = answer.expect_err("a refund on undetermined reads");
            assert!(text.contains("did not give an answer the refund may rest on"), "{text}");
            assert!(text.contains("the taker payment is not refunded"), "{text}");
            assert_eq!(entry.action, None);
            assert!(!entry.sent_on_one_host);
            assert!(!noted_for_followup(&node, &uuid));
        }

        let uuid = node.store_taker("KMD", started, events.clone(), true);
        let (answer, entry) = recorded(&node, uuid, taker_payment_attempt(agreed, [Some(true), None], None));
        let refunded = answer.expect("one host back refunds the taker payment");
        assert_eq!(refunded.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("KMD"));
        assert!(entry.sent_on_one_host);
        assert!(noted_for_followup(&node, &uuid), "the follow-up was not told");
        assert_eq!(warnings_with(&uuid, ONE_HOST_WARNING), 1);

        let uuid = node.store_taker("KMD", started, events.clone(), true);
        let (answer, entry) = recorded(&node, uuid, taker_payment_attempt(agreed, [None, None], Some(true)));
        assert_eq!(
            answer.expect("a matching claim claims the maker payment").action,
            RecoveredSwapAction::SpentOtherPayment
        );
        assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
        assert!(!entry.sent_on_one_host);
        assert!(noted_for_followup(&node, &uuid), "the claim was not noted");

        // A found spend whose secret does not match the hash builds nothing.
        let uuid = node.store_taker("KMD", started, events.clone(), true);
        let (answer, _) = recorded(&node, uuid, taker_payment_attempt(agreed, agreed, Some(false)));
        assert!(answer.is_err());
    }
}

/// The taker's read of the maker payment's confirmation ended at its bound: the recovery builds the refund of the
/// taker funding. That bound lies after the funding lock time, so the refund is the timelock one, and one host back
/// refunds the funding with `sent_on_one_host`; the refund that reveals the secret would never be sent on one answer.
#[test]
fn a_taker_funding_left_at_the_bound_of_the_maker_payment_confirmation_is_refunded_by_the_recovery() {
    let node = Node::new();
    let events = vec![
        maker_payment_received(),
        taker_bound(CappedRead::MakerPaymentConfirmation, "MARTY"),
    ];
    match recoverable_taker_refund::<EthCoin, EthCoin>(&events) {
        Some(RecoverableTakerRefund::Funding(step)) => {
            assert_eq!(step.taker_funding, StoredTx::with_fixed_hash(vec![0xCC]));
            assert_eq!((step.maker_coin_start_block, step.taker_coin_start_block), (1, 2));
        },
        _ => panic!("the recovery does not build the refund of the taker funding"),
    }
    let uuid = node.store_taker("KMD", NOW - DAY, events.clone(), true);
    let (answer, entry) = recorded(
        &node,
        uuid,
        taker_funding_attempt(FundingRefundBranch::Timelock, [Some(true), None]),
    );
    assert_eq!(
        answer.expect("one host back refunds the funding").action,
        RecoveredSwapAction::RefundedMyPayment
    );
    assert!(entry.sent_on_one_host);
    assert!(noted_for_followup(&node, &uuid));

    let uuid = node.store_taker("KMD", NOW - DAY, events, true);
    let (answer, entry) = recorded(
        &node,
        uuid,
        taker_funding_attempt(FundingRefundBranch::Secret, [Some(true), None]),
    );
    assert!(
        answer.is_err(),
        "the refund that reveals the secret was sent on one answer"
    );
    assert!(!entry.sent_on_one_host);
}

/// The maker's search for the spend of the taker funding, or its read of the taker payment's confirmation in either
/// state, ended at its bound: the recovery builds the refund of the maker payment. After the search the swap did not
/// reach the claim step and the refund needs no look; after the confirmation read the strict look at the taker payment
/// runs first and keeps two agreeing hosts. One host back on the gate refunds the maker payment with
/// `sent_on_one_host`.
#[test]
fn a_maker_payment_left_at_the_bound_of_a_read_outside_its_refund_step_is_refunded_by_the_recovery() {
    let node = Node::new();
    let [received, received_skipped] = taker_payment_received_states();
    let endings = [
        (maker_payment_sent(), CappedRead::FundingSpendSearch, false),
        (received, CappedRead::TakerPaymentConfirmation, true),
        (received_skipped, CappedRead::TakerPaymentConfirmation, true),
    ];
    for (state, read, look_runs) in endings {
        let events = vec![state, maker_bound(read, "MARTY")];
        let step = recoverable_maker_refund::<EthCoin, EthCoin>(&events)
            .expect("the recovery does not build the refund of the maker payment");
        assert_eq!(step.maker_payment, StoredTx::with_fixed_hash(vec![0xAA]));
        let claim_step = claim_step_from_history(&events);
        match (&claim_step, look_runs) {
            (ClaimStep::NotReached, false) => (),
            (ClaimStep::Reached { taker_payment }, true) => {
                assert_eq!(taker_payment, &StoredTx::with_fixed_hash(vec![0xEE]))
            },
            _ => panic!("{claim_step:?} for {read:?}"),
        }

        let uuid = node.store_maker("RIN", NOW - DAY, events.clone(), true);
        let attempt = maker_payment_attempt(&claim_step, [Some(true), None], [Some(true), Some(true)]);
        let (answer, entry) = recorded(&node, uuid, attempt);
        assert_eq!(
            answer
                .expect("one host back on the gate refunds the maker payment")
                .action,
            RecoveredSwapAction::RefundedMyPayment
        );
        assert_eq!(entry.coin.as_deref(), Some("RIN"));
        assert!(entry.sent_on_one_host);
        assert!(noted_for_followup(&node, &uuid));

        // The look at the taker payment does not take one host's answer.
        let uuid = node.store_maker("RIN", NOW - DAY, events, true);
        let attempt = maker_payment_attempt(&claim_step, [Some(true), Some(true)], [Some(true), None]);
        let (answer, entry) = recorded(&node, uuid, attempt);
        assert_eq!(answer.is_ok(), !look_runs, "{read:?}");
        assert!(!entry.sent_on_one_host);
    }
}

/// The record of a taker swap that ended at the bound of the search for the maker's claim, stored and read back as the
/// node reads it, is shown as recoverable; the same state followed by `Aborted` with another reason is not.
#[test]
fn a_stored_record_that_ended_at_the_bound_of_the_claim_search_is_shown_as_recoverable() {
    let node = Node::new();
    for sent in taker_payment_sent_states() {
        let ended = vec![sent.clone(), taker_bound(CappedRead::TakerPaymentSpendSearch, "KMD")];
        let uuid = node.store_taker("KMD", NOW - DAY, ended, true);
        let stored = block_on(TakerSwapStorage::new(node.ctx.clone()).get_repr(uuid)).unwrap();
        assert!(recoverable_taker_refund::<EthCoin, EthCoin>(&stored.events).is_some());
        assert!(node.status(&uuid).unwrap().recoverable);

        let other = vec![sent, TakerV2Event::Aborted {
            reason: AbortReason::InternalError("another cause".to_owned()),
        }];
        let uuid = node.store_taker("KMD", NOW - DAY, other, true);
        assert!(!node.status(&uuid).unwrap().recoverable);
    }
}

/// The recovery runs the refund step the gate builds: the taker's gate decides the step, the refund of the taker
/// payment is the one attempt of that step, and the refund of the funding goes on to it only when the funding became
/// the taker payment.
#[test]
fn the_recovery_runs_the_refund_step_the_gate_builds() {
    let taker = taker_source();
    assert!(taker.contains(&squeezed(
        "let step: RecoverableTakerRefund<M, T> = match recoverable_taker_refund(&repr.events) {"
    )));
    assert!(taker.contains(&squeezed(
        "RecoverableTakerRefund::Funding(state) => match state.refund_attempt(&sm).await {"
    )));
    assert_eq!(
        taker
            .matches(&squeezed("payment_state.refund_attempt(&sm, claim_inputs.as_ref())"))
            .count(),
        1
    );
    let maker = maker_source();
    assert!(maker.contains(&squeezed(
        "let state: MakerPaymentRefundRequired<M, T> = match recoverable_maker_refund(&repr.events) {"
    )));
}

/// A node whose coins config holds MARTY, the claimed coin of the stored records (the taker coin of
/// [`maker_repr`], the maker coin of [`taker_repr`]), with `protocol`; `None` holds no entry for it.
fn node_with_marty(protocol: Option<Json>) -> Node {
    let dbdir = std::env::temp_dir().join(format!("kdf-recovery-status-{}", Uuid::new_v4()));
    let coins: Vec<Json> = protocol
        .into_iter()
        .map(|protocol| json!({ "coin": "MARTY", "protocol": protocol }))
        .collect();
    let builder = mm2_core::mm_ctx::MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy(), "coins": coins }));
    let ctx = builder.into_mm_arc();
    let _ = ctx.sqlite_connection.pin(std::sync::Arc::new(std::sync::Mutex::new(
        db_common::sqlite::rusqlite::Connection::open_in_memory().unwrap(),
    )));
    block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
    std::fs::create_dir_all(crate::mm2::lp_swap::my_swaps_dir(&ctx)).unwrap();
    Node { ctx, dbdir }
}

/// The maker's 30-day end of the claim's care: `TakerPaymentSpent`, then `Aborted` with the text of that end.
fn maker_claim_care_limit_events() -> Vec<MakerV2Event> {
    use crate::mm2::lp_swap::swap_v2_common::{maker_own_claim_not_confirmed_reason, own_claim_name};
    vec![
        MakerV2Event::TakerPaymentSpent {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
            taker_payment_spend: StoredTx::with_fixed_hash(vec![0xEF]),
            negotiation_data: maker_negotiation(),
        },
        MakerV2Event::Aborted {
            reason: maker_own_claim_not_confirmed_reason(&own_claim_name("MARTY", Ok("ef".to_owned()))),
        },
    ]
}

/// The taker's end of the claim's care: `MakerPaymentSpent`, then `Aborted` with `reason`.
fn taker_claim_care_events(reason: AbortReason) -> Vec<TakerV2Event> {
    vec![
        TakerV2Event::MakerPaymentSpent {
            maker_coin_start_block: 7,
            taker_coin_start_block: 8,
            maker_payment_spend: StoredTx::with_fixed_hash(vec![0xAB]),
            negotiation_data: taker_negotiation(),
            taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            maker_payment: Some(StoredTx::with_fixed_hash(vec![0xAA])),
            taker_payment_spend: Some(StoredTx::with_fixed_hash(vec![0xBC])),
        },
        TakerV2Event::Aborted { reason },
    ]
}

fn taker_at_limit_reason() -> AbortReason {
    use crate::mm2::lp_swap::swap_v2_common::{own_claim_name, taker_own_claim_not_confirmed_reason};
    taker_own_claim_not_confirmed_reason(&own_claim_name("MARTY", Ok("ab".to_owned())))
}

fn taker_lost_reason() -> AbortReason {
    use crate::mm2::lp_swap::v2_claim_care::{taker_care_next, TakerCareNext, V2ClaimCareEnd};
    let end = V2ClaimCareEnd::Lost {
        claim: BytesJson::from(vec![0xAB]),
        refund: "ac".to_owned(),
    };
    match taker_care_next(end, "MARTY", |_| Ok("ab".to_owned())) {
        TakerCareNext::Aborted(reason) => reason,
        TakerCareNext::Completed => panic!("the Lost end aborts"),
    }
}

/// Claim care by chain time, step A2 (plan decision 18): `my_swap_recovery_status` shows the 30-day end of either
/// role's claim care as recoverable when the claimed coin's config entry is of protocol type "UTXO", with the coin
/// not enabled, as `recover_funds_of_swap` acts on it; an ETH entry or no entry is not, and the taker's Lost end never
/// is.
#[test]
fn the_status_shows_the_30_day_end_of_the_claim_care_as_recoverable_on_a_utxo_claimed_coin() {
    let utxo = Some(json!({ "type": "UTXO" }));
    let eth = Some(json!({ "type": "ETH", "protocol_data": { "chain_id": 1 } }));
    for (protocol, shown) in [(utxo.clone(), true), (eth, false), (None, false)] {
        let node = node_with_marty(protocol.clone());
        let maker = node.store_maker("RIN", NOW - DAY, maker_claim_care_limit_events(), true);
        assert_eq!(node.status(&maker).unwrap().recoverable, shown, "maker, {protocol:?}");
        let taker = node.store_taker("RIN", NOW - DAY, taker_claim_care_events(taker_at_limit_reason()), true);
        assert_eq!(node.status(&taker).unwrap().recoverable, shown, "taker, {protocol:?}");
    }
    let node = node_with_marty(utxo);
    let lost = node.store_taker("RIN", NOW - DAY, taker_claim_care_events(taker_lost_reason()), true);
    assert!(!node.status(&lost).unwrap().recoverable, "the taker's Lost end");
    // Another text after the same events is not the 30-day end.
    let other = node.store_taker(
        "RIN",
        NOW - DAY,
        taker_claim_care_events(AbortReason::MakerPaymentSpendNotConfirmedInTime(
            "another cause".to_owned(),
        )),
        true,
    );
    assert!(!node.status(&other).unwrap().recoverable);
}
