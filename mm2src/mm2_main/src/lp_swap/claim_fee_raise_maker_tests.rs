//! The raise of the fee of the maker's pending claim of the taker payment in `STAGE-CONFIRM-SPEND` (plan
//! `legacy-claim-finality-and-fee-raise`, part 3). The stub coin answers from the scripted chain of the claim stage;
//! `Chain::raises_fee` makes it a coin that raises the fee of a pending claim, and `Chain::raises` scripts what the
//! coin answers to each ask to replace the claim. What the EVM coin does with such an ask is tested in the coin.

use super::maker_swap_tests::SAVED_WITH_SENT_TAKER_PAYMENT_SPEND;
use super::*;
use crate::mm2::lp_swap::legacy_claim_wait::scripted::{advance, failed, ident, lines_at, named_rate_of, ops, pacing,
                                                       pending, refused_for_fee, replaced_by, script, start_clock,
                                                       times_of, tx, with_chain, Chain, Look, SECRET};
use crate::mm2::lp_swap::my_swaps_dir;
use crate::mm2::lp_swap::recovery_record::{load_attempts, record_claim_variant, RecoveryBroadcast, RecoveryEntry,
                                           RecoveryOrigin};
use crate::mm2::lp_swap::signature_refusal::take_refused_signature_lines;
use coins::utxo::utxo_common::SignatureRefusal;
use coins::{ClaimReplacement, MarketCoinOps, MmCoin, SwapOps, TestCoin};
use common::block_on;
use common::log::log_crate::Level;
use crypto::privkey::key_pair_from_seed;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::*;

const SEED: &str = "spice describe gravity federal blast come thank unfair canal monkey style afraid";

/// The maker's recorded claim of the taker payment.
const CLAIM: u32 = 1;

/// A maker swap in its confirm stage on a node of its own.
struct Maker {
    swap: MakerSwap,
    dir: std::path::PathBuf,
}

impl Drop for Maker {
    fn drop(&mut self) { std::fs::remove_dir_all(&self.dir).ok(); }
}

impl Maker {
    /// The maker's record holds its claim `tx(CLAIM)`, recorded at `sent_at`, and nothing confirmed. The taker payment
    /// can be refunded from `taker_lock` on; the stage's deadline is `deadline`.
    fn new(sent_at: u64, taker_lock: u64, deadline: u64) -> Maker {
        let dir = std::env::temp_dir().join(format!("kdf-claim-fee-raise-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "dbdir": dir.to_string_lossy() }))
            .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
            .into_mm_arc();
        let (tx_sender, rx) = futures::channel::mpsc::channel(10);
        crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&ctx);
        Box::leak(Box::new(rx));
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::tx_enum_from_bytes.mock_safe(|_, bytes| {
            // The lock time of a scripted transaction is its number; it is the last four bytes.
            let number = bytes.len().checked_sub(4).map(|at| {
                let mut last = [0; 4];
                last.copy_from_slice(&bytes[at..]);
                u32::from_le_bytes(last)
            });
            let read = number.map(tx).filter(|read| read.tx_hex() == bytes);
            MockResult::Return(read.ok_or_else(|| "not a transaction of the script".to_owned()))
        });
        let mut saved: MakerSavedSwap = json::from_str(SAVED_WITH_SENT_TAKER_PAYMENT_SPEND).unwrap();
        saved.uuid = Uuid::new_v4();
        for saved_event in saved.events.iter_mut() {
            match &mut saved_event.event {
                MakerSwapEvent::Started(data) => {
                    data.uuid = saved.uuid;
                    data.secret = H256Json::from(SECRET.as_slice());
                    data.secret_hash = None;
                    data.maker_payment_lock = deadline - 3700;
                },
                MakerSwapEvent::Negotiated(data) => data.taker_payment_locktime = taker_lock,
                MakerSwapEvent::TakerPaymentSpent(claim) => {
                    *claim = ident(&tx(CLAIM));
                    saved_event.timestamp = sent_at * 1000;
                },
                _ => (),
            }
        }
        let saved = crate::mm2::lp_swap::recorded_by_maker(saved, &ctx);
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let copy: MakerSavedSwap = json::from_value(json::to_value(&saved).unwrap()).unwrap();
        block_on(SavedSwap::Maker(copy).save_to_db(&ctx)).unwrap();
        let (swap, _) = MakerSwap::load_from_saved(
            ctx,
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            saved,
        )
        .unwrap();
        assert_eq!(swap.wait_refund_until(), deadline);
        assert_eq!(swap.taker_payment_lock.load(Ordering::Relaxed), taker_lock);
        Maker { swap, dir }
    }

    fn confirm(&self) -> (Option<MakerSwapCommand>, Vec<MakerSwapEvent>) {
        block_on(self.swap.confirm_taker_payment_spend(pacing())).unwrap()
    }

    fn entries(&self) -> Vec<RecoveryEntry> { block_on(load_attempts(&self.swap.ctx, &self.swap.uuid)).unwrap() }

    /// The transactions of the record's entries of origin `swap` that were taken by the nodes.
    fn variants_of_the_record(&self) -> Vec<Vec<u8>> {
        let entries = self.entries();
        let variants = entries
            .iter()
            .filter(|entry| entry.origin == RecoveryOrigin::Swap && entry.broadcast == RecoveryBroadcast::Accepted);
        variants
            .map(|entry| entry.tx_hex.clone().expect("a variant entry has its bytes").0)
            .collect()
    }

    fn uuid(&self) -> String { id_for_log(&self.swap.uuid) }
}

/// The variants given to each ask to replace the claim.
fn asked_variants() -> Vec<Vec<Vec<u8>>> { with_chain(|c| c.raise_args.iter().map(|args| args.0.clone()).collect()) }

/// The bytes of each read of the claim.
fn read_bytes() -> Vec<Vec<u8>> { with_chain(|c| c.read_args.iter().map(|args| args.0.clone()).collect()) }

fn hex_of(n: u32) -> Vec<u8> { tx(n).tx_hex() }

/// Every ask to replace comes right after a look.
fn every_raise_follows_a_look() {
    let ops = ops();
    for (at, op) in ops.iter().enumerate() {
        if op == "raise" {
            assert_eq!(ops[at - 1], "look", "a raise without a look before it: {ops:?}");
        }
    }
}

fn ended_at_the_deadline(answer: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
    assert!(
        matches!(answer.0, Some(MakerSwapCommand::RefundMakerPayment)),
        "{:?}",
        answer.0
    );
    match answer.1.as_slice() {
        [MakerSwapEvent::TakerPaymentSpendConfirmFailed(err), MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }] => {
            assert!(
                err.error.contains("!wait for taker payment spend confirmations"),
                "{}",
                err.error
            )
        },
        other => panic!("{other:?}"),
    }
}

/// Brief items 1, 3 (the stage side), 7 and 9: no raise before 600 s; one every 600 s while before the half point
/// between the send and the taker's refund time; one every 180 s from the half point on; none at or after the
/// deadline. Each read waits at most until the next raise, each raise follows a look, each replacement is read from
/// then on, is given with every variant before it, gets one entry of origin `swap` in the record and one info line
/// with the swap id; no event is written for it.
#[test]
fn the_maker_raises_on_the_schedule_until_its_deadline() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 20_000, entered + 13_700);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        ..Default::default()
    });
    let answer = maker.confirm();
    ended_at_the_deadline(&answer);

    let early = (1..=16).map(|n| entered + 600 * n);
    let late = (0..=20).map(|n| entered + 10_000 + 180 * n);
    let expected: Vec<u64> = early.chain(late).collect();
    assert_eq!(times_of("raise"), expected);
    every_raise_follows_a_look();
    assert_eq!(times_of("look"), expected, "a look only before a raise");
    assert!(times_of("send None").is_empty() && times_of("broadcast").is_empty());

    // Each read waits until the next raise, or the deadline after the last one.
    let limits: Vec<u64> = with_chain(|c| c.read_args.iter().map(|args| args.3).collect());
    let mut bounds = expected.clone();
    bounds.push(entered + 13_700);
    assert_eq!(limits, bounds);

    // The replacement of each raise is read from then on and given with the variants before it.
    let asked = asked_variants();
    let mut held = vec![hex_of(CLAIM)];
    for (n, variants) in asked.iter().enumerate() {
        assert_eq!(*variants, held);
        held.push(hex_of(2001 + n as u32));
    }
    // The first variant of each ask, which sets a token's default cap, is the recorded claim.
    let firsts = with_chain(|c| c.raise_firsts.clone());
    assert_eq!(firsts.len(), asked.len());
    assert!(firsts.iter().all(|first| *first == hex_of(CLAIM)));
    let reads = read_bytes();
    assert_eq!(reads[0], hex_of(CLAIM));
    for (n, bytes) in reads[1..].iter().enumerate() {
        assert_eq!(*bytes, hex_of(2001 + n as u32));
    }

    assert_eq!(maker.variants_of_the_record(), held[1..].to_vec());
    let replaced: Vec<String> = lines_at(Level::Info)
        .into_iter()
        .filter(|line| line.contains("it is replaced by"))
        .collect();
    assert_eq!(replaced.len(), expected.len());
    assert!(replaced
        .iter()
        .all(|line| line.starts_with(&format!("Swap {}:", maker.uuid()))));
    assert_eq!(maker.swap.r().taker_payment_spend, Some(ident(&tx(CLAIM))));
}

/// Brief item 5a: a claim sent at or after the half point gets its first raise 180 s after its send.
#[test]
fn a_claim_sent_after_the_half_point_is_first_raised_after_180_s() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100, entered + 1_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        ..Default::default()
    });
    ended_at_the_deadline(&maker.confirm());
    assert_eq!(times_of("raise"), [180, 360, 540, 720, 900].map(|secs| entered + secs));
}

/// Brief items 2 and 6: an unanswered look sends nothing and keeps the schedule; a look that finds the current claim
/// mined sends nothing, and the claim is read on; one that finds an older variant mined adopts it, and the count is
/// read on it, not on the newest variant; when a reorganization takes it out again, the raises go on from the variants
/// held.
#[test]
fn a_look_before_each_raise_decides_whether_a_replacement_is_asked_for() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        looks: [
            Look::Nothing,
            Look::Unanswered,
            Look::Nothing,
            Look::Spent(tx(2001)),
            Look::Spent(tx(2001)),
            Look::Nothing,
        ]
        .into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 4_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, events) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert!(matches!(events.as_slice(), [
        MakerSwapEvent::TakerPaymentSpendConfirmed
    ]));
    assert_eq!(
        times_of("look"),
        [600, 1200, 1800, 2400, 3000, 3600].map(|s| entered + s)
    );
    assert_eq!(times_of("raise"), [600, 1800, 3600].map(|s| entered + s));
    assert_eq!(asked_variants(), [
        vec![hex_of(CLAIM)],
        vec![hex_of(CLAIM), hex_of(2001)],
        vec![hex_of(CLAIM), hex_of(2001), hex_of(2002)],
    ]);
    // The reads: the claim, its first replacement twice, the second replacement, the adopted first replacement
    // twice, and the third replacement after the reorganization.
    assert_eq!(read_bytes(), [
        hex_of(CLAIM),
        hex_of(2001),
        hex_of(2001),
        hex_of(2002),
        hex_of(2001),
        hex_of(2001),
        hex_of(2003)
    ]);
    let undetermined: Vec<String> = with_chain(|c| c.lines.clone())
        .into_iter()
        .filter(|(_, line)| line.contains("before a raise of the claim's fee gave no answer"))
        .map(|(level, line)| {
            assert_eq!(level, Level::Debug);
            line
        })
        .collect();
    assert_eq!(undetermined.len(), 1);
    assert!(undetermined[0].starts_with(&format!("Swap {}:", maker.uuid())));
}

/// Brief item 2: a look that finds the taker's refund ends the stage at once, and nothing is asked of the coin.
#[test]
fn a_refund_found_before_a_raise_ends_the_stage() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        looks: [Look::Refunded(tx(9))].into(),
        ..Default::default()
    });
    let (next, events) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::RefundMakerPayment)));
    match events.as_slice() {
        [MakerSwapEvent::TakerPaymentSpendConfirmFailed(err), MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }] => {
            assert!(err.error.contains("refunded the taker payment"), "{}", err.error)
        },
        other => panic!("{other:?}"),
    }
    assert_eq!(ops(), ["read", "look"]);
}

/// Brief item 4, with the raise at the cap of 2026-12-23 (items g and h, maker): on a coin whose claim is not a UTXO
/// transaction, an answer at the cap writes one warning with the swap id and sends nothing, and the next scheduled
/// raise asks the coin again; its replacement is recorded and read from then on. The looks go on, so an older variant
/// that is mined is still adopted. Later answers at the cap write no second warning.
#[test]
fn at_the_cap_the_next_raise_is_asked_and_the_looks_go_on() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    let at_cap = || ClaimReplacement::AtCap { node_answered: false };
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [replaced_by(tx(2001)), at_cap(), replaced_by(tx(2002)), at_cap()].into(),
        looks: [
            Look::Nothing,
            Look::Nothing,
            Look::Nothing,
            Look::Nothing,
            Look::Spent(tx(CLAIM)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(CLAIM).tx_hex() && now > entered + 2_600 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [600, 1200, 1800, 2400].map(|s| entered + s));
    assert_eq!(times_of("look"), [600, 1200, 1800, 2400, 3000].map(|s| entered + s));
    every_raise_follows_a_look();
    assert_eq!(asked_variants()[2], [hex_of(CLAIM), hex_of(2001)]);
    assert_eq!(asked_variants()[3], [hex_of(CLAIM), hex_of(2001), hex_of(2002)]);
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with(&format!("Swap {}:", maker.uuid())));
    assert!(warnings[0].contains("more than the cap"), "{}", warnings[0]);
    assert_eq!(maker.variants_of_the_record(), [hex_of(2001), hex_of(2002)]);
    assert_eq!(read_bytes().last(), Some(&hex_of(CLAIM)));
}

/// The raise at the cap, item i2, maker: on a coin whose claim is not a UTXO transaction and that answers at the cap on
/// every raise, each scheduled raise follows a look and asks the coin again, nothing is broadcast and no new claim is
/// sent, and one warning is written in the run.
#[test]
fn a_maker_coin_that_stays_at_the_cap_is_asked_on_every_raise_and_warned_about_once() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_raise: Some(Box::new(|_, _| ClaimReplacement::AtCap { node_answered: false })),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    let expected = [600, 1200, 1800, 2400].map(|s| entered + s);
    assert_eq!(times_of("raise"), expected);
    assert_eq!(times_of("look"), expected);
    every_raise_follows_a_look();
    assert!(
        times_of("broadcast").is_empty() && times_of("send None").is_empty(),
        "{:?}",
        ops()
    );
    assert!(maker.variants_of_the_record().is_empty());
    assert!(with_chain(|c| c.raise_args.iter().all(|args| args.1.is_none())));
    assert_eq!(lines_at(Level::Warn).len(), 1, "{:?}", lines_at(Level::Warn));
}

/// The raise at the cap, items h and j, maker (review N1): an answer at the cap clears the floor that a refusal for the
/// fee set, so the ask after it starts again from the pending variant. A version at the cap that the nodes refuse is
/// therefore asked for on every second scheduled raise: refused, at the cap with the refused floor, then without a
/// floor again, until one is sent.
#[test]
fn at_the_cap_the_floor_is_cleared_and_a_refused_version_is_asked_for_every_second_raise() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    let at_cap = || ClaimReplacement::AtCap { node_answered: false };
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [
            refused_for_fee(tx(3001)),
            at_cap(),
            refused_for_fee(tx(3002)),
            at_cap(),
            replaced_by(tx(2001)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(2001).tx_hex() && now > entered + 3_000 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [600, 1200, 1800, 2400, 3000].map(|s| entered + s));
    let floors: Vec<Option<Vec<u8>>> = with_chain(|c| c.raise_args.iter().map(|args| args.1.clone()).collect());
    assert_eq!(floors, [None, Some(hex_of(3001)), None, Some(hex_of(3002)), None]);
    assert_eq!(maker.variants_of_the_record(), [hex_of(2001)]);
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// Brief item 8 (the stage side): a replacement the nodes refused for its fee changes nothing and keeps the schedule,
/// and the next ask is raised from the refused fee; a replacement that was not sent changes nothing and leaves no
/// floor; a variant that the coin found mined is read from then on, and nothing is written for it.
#[test]
fn a_refused_replacement_is_the_floor_of_the_next_ask() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [
            refused_for_fee(tx(3001)),
            replaced_by(tx(2001)),
            ClaimReplacement::NotSent("the nodes answer that the nonce is too low".to_owned()),
            refused_for_fee(tx(3002)),
            ClaimReplacement::NotSent("the nonce of the claim could not be read".to_owned()),
            ClaimReplacement::Mined(tx(CLAIM)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(CLAIM).tx_hex() && now > entered + 3_000 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    let floors: Vec<Option<Vec<u8>>> = with_chain(|c| c.raise_args.iter().map(|args| args.1.clone()).collect());
    assert_eq!(floors, [
        None,
        Some(hex_of(3001)),
        None,
        None,
        Some(hex_of(3002)),
        Some(hex_of(3002))
    ]);
    assert_eq!(
        times_of("raise"),
        [600, 1200, 1800, 2400, 3000, 3600].map(|s| entered + s)
    );
    assert_eq!(maker.variants_of_the_record(), [hex_of(2001)]);
    assert!(lines_at(Level::Warn).is_empty(), "{:?}", lines_at(Level::Warn));
    assert_eq!(read_bytes().last(), Some(&hex_of(CLAIM)));
}

/// Brief item 5 (the stage side): when the coin answers that another transaction may hold the claim's nonce, a new
/// claim is sent through the ordinary send, written to the record as a variant, read from then on, and first raised
/// after 600 s, with every variant held.
#[test]
fn a_taken_nonce_gets_a_fresh_claim_through_the_ordinary_send() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [ClaimReplacement::NonceTaken].into(),
        sends: [Ok(tx(4001))].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_300 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(ops()[..4].to_vec(), ["read", "look", "raise", "send None"]);
    assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s));
    assert_eq!(asked_variants()[1], [hex_of(CLAIM), hex_of(4001)]);
    assert_eq!(read_bytes()[1], hex_of(4001));
    assert_eq!(maker.variants_of_the_record(), [hex_of(4001), hex_of(2002)]);
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with(&format!("Swap {}:", maker.uuid())));
}

/// Brief item 7: a restart starts from the newest variant of the record, gives every variant to the next ask, and
/// keeps the schedule of that variant's send; when an older variant was mined, the look adopts it.
#[test]
fn a_restart_starts_from_the_newest_variant_of_the_record() {
    let entered = start_clock();
    let maker = Maker::new(entered - 1_000, entered + 100_000, entered + 10_000);
    for n in [2001, 2002] {
        block_on(record_claim_variant(
            &maker.swap.ctx,
            &maker.swap.uuid,
            "ticker",
            &tx(n),
        ));
    }
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [replaced_by(tx(2003))].into(),
        looks: [Look::Nothing, Look::Spent(tx(2001))].into(),
        then_read: Some(Box::new(|_, bytes| match bytes == tx(2001).tx_hex() {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    let reads = read_bytes();
    assert_eq!(reads[0], hex_of(2002), "the newest variant is read first");
    // The newest variant was written a moment ago, after the stage was entered: its first raise is 600 s on.
    assert_eq!(times_of("raise"), [entered + 600]);
    assert_eq!(asked_variants(), [vec![hex_of(CLAIM), hex_of(2002)]]);
    // After a restart the first variant of the claim is still the recorded claim, not the first one of the record.
    assert_eq!(with_chain(|c| c.raise_firsts.clone()), [hex_of(CLAIM)]);
    assert_eq!(reads.last(), Some(&hex_of(2001)));
    let started = lines_at(Level::Info);
    assert!(
        started
            .iter()
            .any(|line| line.starts_with(&format!("Swap {}:", maker.uuid()))
                && line.contains("of the recovery record is the newest variant")),
        "{started:?}"
    );
}

/// Review F1, maker: on a coin that raises, the resend after a claim that was mined and failed (R130) is written to
/// the record as a variant, so a restart starts from it.
#[test]
fn a_restart_starts_from_a_claim_resent_after_a_failed_one() {
    let entered = start_clock();
    let maker = Maker::new(entered - 1, entered + 100_000, entered + 300);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        reads: [failed(&tx(CLAIM))].into(),
        read_advances: [10].into(),
        sends: [Ok(tx(4001))].into(),
        ..Default::default()
    });
    ended_at_the_deadline(&maker.confirm());
    let ops = ops();
    assert_eq!(ops[..2].to_vec(), ["read", "look"]);
    assert!(ops[2].starts_with("send "), "{ops:?}");
    assert!(times_of("raise").is_empty());
    assert_eq!(read_bytes(), [hex_of(CLAIM), hex_of(4001)]);
    assert_eq!(maker.variants_of_the_record(), [hex_of(4001)]);

    start_clock();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        reads: [Ok(())].into(),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(read_bytes(), [hex_of(4001)], "the restart starts from the resent claim");
}

/// Brief item 8b: the record keeps at most 40 variant entries; the oldest give way.
#[test]
fn the_record_keeps_the_newest_variants() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    for n in 0..45 {
        block_on(record_claim_variant(
            &maker.swap.ctx,
            &maker.swap.uuid,
            "ticker",
            &tx(5000 + n),
        ));
    }
    // The same transaction is not written twice.
    block_on(record_claim_variant(
        &maker.swap.ctx,
        &maker.swap.uuid,
        "ticker",
        &tx(5044),
    ));
    let kept: Vec<Vec<u8>> = (5..45).map(|n| hex_of(5000 + n)).collect();
    assert_eq!(maker.variants_of_the_record(), kept);
}

/// Brief item 9: on a coin that does not raise the fee of a pending claim, nothing is asked, a read waits until the
/// deadline, and nothing is looked at, as before.
#[test]
fn a_coin_that_does_not_raise_behaves_as_before() {
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        reads_last: true,
        ..Default::default()
    });
    ended_at_the_deadline(&maker.confirm());
    assert_eq!(ops(), ["read"]);
    assert_eq!(with_chain(|c| c.read_args[0].3), entered + 10_000);
    assert!(maker.entries().is_empty());
}

/// A stage entered late, past its first raise time, raises at once and then on the schedule; a stage whose deadline
/// has passed raises nothing.
#[test]
fn a_late_stage_raises_at_once_and_none_after_the_deadline() {
    let entered = start_clock();
    let maker = Maker::new(entered - 5_000, entered + 100_000, entered + 1_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        ..Default::default()
    });
    ended_at_the_deadline(&maker.confirm());
    assert_eq!(times_of("raise"), [entered, entered + 600]);

    start_clock();
    advance(2_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        ..Default::default()
    });
    ended_at_the_deadline(&maker.confirm());
    assert!(times_of("raise").is_empty());
}

/// The maker's taker coin as a UTXO coin with `claim_replaceable` (plan part 4): the stub coin's claim is a UTXO
/// transaction, so R138 broadcasts its bytes again, and `Chain::raises_fee` makes it raise.
fn utxo_coin() { TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true)); }

/// The bytes of each broadcast of R138.
fn broadcast_bytes() -> Vec<Vec<u8>> { with_chain(|c| c.broadcasts.clone()) }

/// Plan part 4, test 5 (mutation e): on a gated UTXO coin a due raise runs in the place of the broadcast of R138 that
/// is due at the same moment, and each replacement moves the next broadcast an interval on.
#[test]
fn on_a_utxo_coin_a_due_raise_runs_in_the_place_of_the_broadcast() {
    utxo_coin();
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_500 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [600, 1200, 1800, 2400].map(|s| entered + s));
    every_raise_follows_a_look();
    assert!(times_of("broadcast").is_empty(), "{:?}", ops());
    assert_eq!(maker.variants_of_the_record(), [2001, 2002, 2003, 2004].map(hex_of));
}

/// Plan part 4, test 5: a read ends at the earlier of the next raise and the next broadcast of R138, and the two take
/// turns when their times differ.
#[test]
fn on_a_utxo_coin_reads_end_at_the_earlier_of_the_raise_and_the_broadcast() {
    utxo_coin();
    let entered = start_clock();
    // The claim was sent 300 s before the stage was entered: the raises come at 300 s, 900 s, ..., the broadcasts at
    // 600 s, 1200 s, ...
    let maker = Maker::new(entered - 300, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_raise: Some(Box::new(|_, _| {
            ClaimReplacement::NotSent("the state of a variant of the claim could not be read".to_owned())
        })),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [300, 900, 1500].map(|s| entered + s));
    assert_eq!(times_of("broadcast"), [600, 1200, 1800].map(|s| entered + s));
    let limits: Vec<u64> = with_chain(|c| c.read_args.iter().map(|args| args.3).collect());
    assert_eq!(limits, [300, 600, 900, 1200, 1500, 1800, 2100].map(|s| entered + s));
}

/// Plan part 4: on a UTXO coin a look also sees the pending claim in a memory pool. A look before a raise that finds a
/// variant held goes on to the raise, and one that finds an older spend with the swap's secret adopts it, holds it as
/// a variant, and also goes on to the raise; the coin answers when a variant is mined.
#[test]
fn on_a_utxo_coin_a_look_that_sees_a_pending_variant_goes_on_to_the_raise() {
    utxo_coin();
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        looks: [Look::Spent(tx(CLAIM)), Look::Spent(tx(2001)), Look::Spent(tx(3001))].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [600, 1200, 1800].map(|s| entered + s));
    assert_eq!(asked_variants(), [
        vec![hex_of(CLAIM)],
        vec![hex_of(CLAIM), hex_of(2001)],
        vec![hex_of(CLAIM), hex_of(2001), hex_of(3001), hex_of(2002)],
    ]);
    let adopted: Vec<String> = lines_at(Level::Info)
        .into_iter()
        .filter(|line| line.contains(&format!("{:02x}", tx(3001).tx_hash())))
        .collect();
    assert!(!adopted.is_empty());
}

/// Plan part 4, tests 1a, 4 and 5: a variant whose output another transaction of the node spends, or a claim that
/// cannot be replaced, ends the raises of the run with one info line with the swap id; the broadcasts of R138 and their
/// looks go on, and send the newest variant, also after a look adopted an older one.
#[test]
fn on_a_utxo_coin_a_raise_that_stops_leaves_the_broadcasts_to_r138() {
    for (stop, phrase) in [
        (
            ClaimReplacement::OutputSpent,
            "is spent by another transaction of the node",
        ),
        (
            ClaimReplacement::NotReplaceable { node_answered: false },
            "cannot be replaced",
        ),
    ] {
        utxo_coin();
        let entered = start_clock();
        let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
        script(Chain {
            raises_fee: true,
            reads_last: true,
            raises: [replaced_by(tx(2001)), stop].into(),
            looks: [Look::Nothing, Look::Nothing, Look::Nothing, Look::Spent(tx(CLAIM))].into(),
            then_read: Some(Box::new(move |now, _| match now >= entered + 3_000 {
                true => Ok(()),
                false => pending(),
            })),
            ..Default::default()
        });
        let (next, _) = maker.confirm();
        assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
        assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s), "{phrase}");
        assert_eq!(
            times_of("look"),
            [600, 1200, 1200, 1800, 2400].map(|s| entered + s),
            "{phrase}"
        );
        // The look at 1800 s adopts the recorded claim, and nothing is broadcast then.
        assert_eq!(times_of("broadcast"), [1200, 2400].map(|s| entered + s), "{phrase}");
        assert_eq!(broadcast_bytes(), [hex_of(2001), hex_of(2001)], "{phrase}");
        assert_eq!(read_bytes().last(), Some(&hex_of(CLAIM)), "{phrase}");
        let stopped: Vec<String> = lines_at(Level::Info)
            .into_iter()
            .filter(|line| line.contains(phrase))
            .collect();
        assert_eq!(stopped.len(), 1, "{phrase}: {stopped:?}");
        assert!(
            stopped[0].starts_with(&format!("Swap {}:", maker.uuid())),
            "{}",
            stopped[0]
        );
        assert!(lines_at(Level::Warn).is_empty(), "{:?}", lines_at(Level::Warn));
    }
}

/// Plan part 4, test 8: the record entries and the restart from the newest variant work on a UTXO coin; the broadcast
/// of R138 after the restart sends the newest variant.
#[test]
fn on_a_utxo_coin_a_restart_starts_from_the_newest_variant() {
    utxo_coin();
    let entered = start_clock();
    let maker = Maker::new(entered - 1_000, entered + 100_000, entered + 10_000);
    for n in [2001, 2002] {
        block_on(record_claim_variant(
            &maker.swap.ctx,
            &maker.swap.uuid,
            "ticker",
            &tx(n),
        ));
    }
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_raise: Some(Box::new(|_, _| ClaimReplacement::AtCap { node_answered: false })),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_300 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(read_bytes()[0], hex_of(2002));
    assert_eq!(asked_variants(), vec![vec![hex_of(CLAIM), hex_of(2002)]; 2]);
    assert_eq!(times_of("raise"), [entered + 600, entered + 1200]);
    assert_eq!(times_of("broadcast"), [entered + 600, entered + 1200]);
    assert!(broadcast_bytes().iter().all(|bytes| *bytes == hex_of(2002)));
}

/// Fix F3, maker (mutation m): the minimum the servers name when they refuse a broadcast of R138 is a floor of the next
/// scheduled raise, and so is the one named by the refusal of a replacement; a replacement that was sent clears it.
#[test]
fn on_a_utxo_coin_the_named_minimum_reaches_the_next_raise_of_the_maker() {
    const REFUSAL: &str = "node.example:50002: min relay fee not met, 200 < 1000";
    utxo_coin();
    let entered = start_clock();
    // The raises come at 300 s, 900 s, ..., the broadcasts at 600 s, 1200 s, ...
    let maker = Maker::new(entered - 300, entered + 100_000, entered + 10_000);
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some(REFUSAL.to_owned()),
        raises: [
            ClaimReplacement::NotSent("the state of a variant of the claim could not be read".to_owned()),
            ClaimReplacement::RefusedForFee {
                tx: tx(3001),
                named_min_rate: Some(77_000),
            },
            replaced_by(tx(2001)),
        ]
        .into(),
        then_raise: Some(Box::new(|_, _| {
            ClaimReplacement::NotSent("no server took it".to_owned())
        })),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_400 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    // The refused broadcast at 600 s names a minimum; the refused raise at 900 s names another, which the refused
    // broadcast at 1200 s replaces; the raise at 1500 s was sent, and the broadcast due then moved to 2100 s.
    assert_eq!(times_of("raise"), [300, 900, 1500, 2100].map(|s| entered + s));
    let named = Some(named_rate_of(REFUSAL, &tx(CLAIM)));
    assert_eq!(with_chain(|c| c.raise_rates.clone()), [None, named, named, None]);
}

/// Fixes F1c and F1d, maker (mutation p): on a UTXO coin the cap does not end the raises of the run: each raise due
/// asks the coin again, the broadcasts of R138 go on in between at their pace, and a later raise goes through. The
/// warning is written once.
#[test]
fn on_a_utxo_coin_the_cap_leaves_the_raises_and_the_broadcasts_of_the_maker() {
    utxo_coin();
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    let at_cap = || ClaimReplacement::AtCap { node_answered: false };
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some("node.example:50002: min relay fee not met, 200 < 1000".to_owned()),
        raises: [at_cap(), at_cap(), at_cap(), replaced_by(tx(2001))].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_500 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [600, 1200, 1800, 2400].map(|s| entered + s));
    assert_eq!(times_of("broadcast"), [600, 1200, 1800].map(|s| entered + s));
    assert_eq!(maker.variants_of_the_record(), [hex_of(2001)]);
    assert!(times_of("send None").is_empty());
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with(&format!("Swap {}:", maker.uuid())));
}

// ---- CRD ch.51 T92 (§51.6M, status note of 2026-12-30): the refusal for the signatures of a broadcast again and of a
// fee raise ----

/// A refusal of a broadcast for the signature type, inside the text of the server.
const SIGNATURE_TYPE_REFUSAL: &str =
    "node.example:50002: the transaction was rejected: old-style-sig-fork-id (code 16)";
/// A refusal of a broadcast of no group of the note.
const PLAIN_REFUSAL: &str = "node.example:50002: the transaction was rejected: bad-txns-in-belowout (code 16)";

/// The line at the error level of the maker's step `step` for a refusal of the group `refusal`.
fn maker_line(maker: &Maker, step: &str, refusal: SignatureRefusal) -> String {
    format!(
        "Swap {} (maker {step}, ticker): {}",
        maker.uuid(),
        refusal.phrase("ticker")
    )
}

/// T92 items 1 to 3, maker (mutations s2, s3 and s4): in one run three broadcasts of R138 and three replacements refused
/// for their signatures write one line of each step, the raise first; neither the broadcasts nor the raises stop.
#[test]
fn t92_the_maker_writes_one_line_per_step_in_a_run() {
    utxo_coin();
    let entered = start_clock();
    // The raises come at 300 s, 900 s, ..., the broadcasts at 600 s, 1200 s, ...
    let maker = Maker::new(entered - 300, entered + 100_000, entered + 10_000);
    take_refused_signature_lines();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some(SIGNATURE_TYPE_REFUSAL.to_owned()),
        then_raise: Some(Box::new(|_, _| ClaimReplacement::RefusedForSignatures {
            refusal: SignatureRefusal::Signature,
            fee_floor: None,
            named_min_rate: None,
        })),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let (next, _) = maker.confirm();
    assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
    assert_eq!(times_of("raise"), [300, 900, 1500].map(|s| entered + s));
    assert_eq!(times_of("broadcast"), [600, 1200, 1800].map(|s| entered + s));
    let lines = take_refused_signature_lines();
    assert!(
        lines
            == [
                maker_line(&maker, "claim fee raise", SignatureRefusal::Signature),
                maker_line(&maker, "claim broadcast", SignatureRefusal::SignatureType),
            ],
        "the lines are not one of each step"
    );
    for line in &lines {
        for part in ["node.example", "50002", "sig-fork-id", "code 16"] {
            assert!(!line.contains(part), "a line holds a part of the server text");
        }
    }
    assert!(maker.variants_of_the_record().is_empty());
}

/// What a run of the maker's stage on a UTXO coin without raises did when the servers refuse every broadcast of R138
/// with `refusal`: the operations with their times from the entry, the end of the stage, the record's entries and the
/// lines at the error level.
fn r138_run_of_the_maker(refusal: &str) -> (Vec<String>, String, Vec<RecoveryEntry>, Vec<String>) {
    utxo_coin();
    let entered = start_clock();
    let maker = Maker::new(entered, entered + 100_000, entered + 10_000);
    take_refused_signature_lines();
    script(Chain {
        reads_last: true,
        broadcast_refusal: Some(refusal.to_owned()),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let end = format!("{:?}", maker.confirm());
    let ops: Vec<String> = with_chain(|c| {
        c.ops
            .iter()
            .zip(&c.op_times)
            .map(|(op, at)| format!("{op} {}", at - entered))
            .collect()
    });
    (ops, end, maker.entries(), take_refused_signature_lines())
}

/// T92 item 1, maker (mutation s2): the broadcasts of R138 refused for their signature type write one line in the run,
/// and otherwise the run is the one of the same script with a refusal of no group: the same operations at the same
/// times, the same end and events, and no entry of the record. That refusal writes no line.
#[test]
fn t92_a_maker_broadcast_refused_for_its_signatures_changes_nothing_but_the_line() {
    let (ops, end, entries, lines) = r138_run_of_the_maker(SIGNATURE_TYPE_REFUSAL);
    let (plain_ops, plain_end, plain_entries, plain_lines) = r138_run_of_the_maker(PLAIN_REFUSAL);
    assert_eq!(lines.len(), 1, "the refused broadcasts are not named once");
    assert!(lines[0].contains("(maker claim broadcast, ticker): "));
    assert!(plain_lines.is_empty(), "a refusal of no group is named");
    assert_eq!(ops.iter().filter(|op| op.starts_with("broadcast")).count(), 3);
    assert_eq!(ops, plain_ops);
    assert_eq!(end, plain_end);
    assert!(end.contains("TakerPaymentSpendConfirmed"), "{end}");
    assert!(entries.is_empty() && plain_entries.is_empty());
}
