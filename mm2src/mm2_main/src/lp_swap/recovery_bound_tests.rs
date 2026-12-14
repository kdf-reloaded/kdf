//! The error of the recovery's bound (CRD ch.39 R39.5.5 and its status note of 2026-12-13): what the error says
//! of a stage that never finished, over a stub coin. No coin is activated and no network is used. The bound is
//! short and the work never ends, so the bound is always what ends the call.

use super::{recover_within, HtlcDetectionParams, RecoveredSwap, RecoveryStage, RecoveryStages};
use coins::{MmCoinEnum, SwapOps, TestCoin};
use common::block_on;
use mocktopus::mocking::{MockResult, Mockable};
use std::sync::Arc;
use std::time::Duration;

const TIME_LOCK: u32 = 1_700_000_000;
const REFUND_PUB: [u8; 33] = [2; 33];
const SPEND_PUB: [u8; 33] = [3; 33];
const SECRET_HASH: [u8; 20] = [4; 20];

/// What a shielded coin's detection reports.
const DETECTION: &str = "a, PubkeyHash form, history of RPexample blocks 5..=9";

/// What the spend search of an EVM coin reports.
const SEARCH: &str = "the event logs of blocks 80 to 10079 are searched, 10000 blocks; a.example:8545: 7988 blocks \
                      scanned; b.example:8545: a log request failed; the coin's nodes have to serve event logs back \
                      to block 80";

/// The error of the bound for the search stage without an addition of the coin.
const SEARCH_STAGE: &str = "recover_funds_of_swap did not finish within 0 s: it was in the stage \"searching for a \
                            spend of the payment\" on coin RIN, payment (not found yet)";

/// The error of a recovery that entered `stage` on a stub coin, with the parameters of the payment's HTLC, and
/// never finished.
fn error_at_the_bound(stage: RecoveryStage) -> String {
    let coin = MmCoinEnum::Test(TestCoin::new("RIN"));
    let stages = Arc::new(RecoveryStages::default());
    let work = |stages: Arc<RecoveryStages>| async move {
        let detection = HtlcDetectionParams {
            time_lock: TIME_LOCK,
            first_pub: REFUND_PUB.to_vec(),
            second_pub: SPEND_PUB.to_vec(),
            secret_hash: SECRET_HASH.to_vec(),
        };
        stages.enter(stage, &coin, None, Some(detection));
        futures::future::pending::<Result<RecoveredSwap, String>>().await
    };
    block_on(recover_within(Duration::from_millis(20), stages, work)).unwrap_err()
}

/// The stub coin reports [`SEARCH`] for the payment the stage tracker holds, and nothing for any other.
fn the_coin_reports_its_spend_search() {
    TestCoin::spend_search_progress.mock_safe(|_, time_lock, first_pub, second_pub, secret_hash| {
        let of_the_stage =
            time_lock == TIME_LOCK && first_pub == REFUND_PUB && second_pub == SPEND_PUB && secret_hash == SECRET_HASH;
        MockResult::Return(of_the_stage.then(|| SEARCH.to_owned()))
    });
}

fn the_coin_reports_its_detection() {
    TestCoin::htlc_detection_progress.mock_safe(|_, _, _, _, _| MockResult::Return(Some(DETECTION.to_owned())));
}

/// The error of a spend-search stage carries what the coin's spend search has done, after the stage, the coin and
/// the payment. A search is not a send, so the error does not say that a transaction may have been broadcast.
#[test]
fn the_error_of_a_spend_search_stage_carries_the_progress_of_the_coins_search() {
    the_coin_reports_its_spend_search();
    assert_eq!(
        error_at_the_bound(RecoveryStage::SearchSpend),
        format!("{SEARCH_STAGE}; the progress of the spend search: {SEARCH}")
    );
}

/// The error of a shielded coin's stage is as it was: the coin reports its detection and no spend search.
#[test]
fn the_error_of_a_shielded_coins_stage_is_unchanged() {
    the_coin_reports_its_detection();
    assert_eq!(
        error_at_the_bound(RecoveryStage::SearchSpend),
        format!("{SEARCH_STAGE}; the HTLC detection was reading last: {DETECTION}")
    );
    assert_eq!(
        error_at_the_bound(RecoveryStage::CheckPaymentSent),
        format!(
            "recover_funds_of_swap did not finish within 0 s: it was in the stage \"checking whether this node's own \
             payment was sent\" on coin RIN, payment (not found yet); the HTLC detection was reading last: {DETECTION}"
        )
    );
}

/// A coin that reports nothing adds nothing.
#[test]
fn a_coin_without_a_report_adds_nothing_to_the_error() {
    assert_eq!(error_at_the_bound(RecoveryStage::SearchSpend), SEARCH_STAGE);
}

/// The progress of the spend search is added for the search stage only, and after the text of a detection.
#[test]
fn the_progress_of_the_spend_search_belongs_to_the_search_stage() {
    the_coin_reports_its_spend_search();
    assert_eq!(
        error_at_the_bound(RecoveryStage::CheckPaymentSent),
        "recover_funds_of_swap did not finish within 0 s: it was in the stage \"checking whether this node's own \
         payment was sent\" on coin RIN, payment (not found yet)"
    );
    assert_eq!(
        error_at_the_bound(RecoveryStage::RefundMyPayment),
        "recover_funds_of_swap did not finish within 0 s: it was in the stage \"refunding this node's payment\" on \
         coin RIN, payment (not found yet). The transaction may already have been broadcast: check the chain before \
         assuming the outcome"
    );

    the_coin_reports_its_detection();
    assert_eq!(
        error_at_the_bound(RecoveryStage::SearchSpend),
        format!(
            "{SEARCH_STAGE}; the HTLC detection was reading last: {DETECTION}; the progress of the spend search: \
             {SEARCH}"
        )
    );
}
