//! The wallet scan in the readiness check of a Light-mode shielded coin (maintainer decision of 2026-12-17 under
//! CRD ch.51 R100): while the wallet's scan is more than [`WALLET_SCAN_READY_MARGIN`] blocks behind the chain tip
//! it last committed, while its first scan pass has not finished, or while a sync error is recorded, the coin
//! starts no swap and pauses its orders. The check reads only memory.
//!
//! The coin-level tests use the harness of the parent module, with the swap evidence read from its two scripted
//! endpoints, and a real scan held between its two commits. They need the Sapling parameter files; where those
//! are absent they say so and return.

use super::send_during_scan::HeldScan;
use super::*;
use crate::swap_evidence::SwapEvidencePolicy;
use crate::utxo::utxo_swap_evidence_tests::OwnDaemonStub;
use crate::z_coin::{wallet_scan_change_line, wallet_scan_readiness, WalletScanState, WALLET_SCAN_READY_MARGIN};
use common::block_on;

/// The ticker of the coin of these tests, which no other test shares: the probe record of the readiness check
/// is kept per ticker for the whole process.
const TICKER: &str = "ARRRSCAN";

/// A wallet that has finished its first pass, has no sync error, and has scanned `scanned_through` of `known_tip`.
fn scan_at(known_tip: u64, scanned_through: u64) -> WalletScanState {
    WalletScanState {
        sync_failed: false,
        first_pass_done: true,
        known_tip,
        scanned_through,
    }
}

/// The text of a coin whose wallet scan is `blocks` blocks behind.
fn behind_text(ticker: &str, blocks: u64) -> String {
    format!("{ticker}: swap evidence not available (the wallet scan is {blocks} blocks behind the chain tip)")
}

#[test]
fn the_margin_is_three_blocks() {
    assert_eq!(WALLET_SCAN_READY_MARGIN, 3);
}

/// More than the margin behind is not ready, with the number of blocks in the text; up to the margin, a wallet
/// that has caught up, and a known tip below the scanned height (after a rewind) are ready.
#[test]
fn a_wallet_more_than_the_margin_behind_its_tip_is_not_ready() {
    assert_eq!(
        wallet_scan_readiness("ARRR", scan_at(104, 100)),
        Err(behind_text("ARRR", 4))
    );
    assert_eq!(
        wallet_scan_readiness("ARRR", scan_at(1_100, 100)),
        Err(behind_text("ARRR", 1_000))
    );
    for known_tip in [97, 100, 101, 103] {
        assert_eq!(
            wallet_scan_readiness("ARRR", scan_at(known_tip, 100)),
            Ok(()),
            "{known_tip}"
        );
    }
}

/// A wallet whose first pass has not finished is not ready, and a recorded sync error makes it not ready before
/// anything else, also when the scan is not behind.
#[test]
fn an_unfinished_first_pass_and_a_sync_error_are_not_ready() {
    let first_pass = WalletScanState {
        first_pass_done: false,
        ..scan_at(100, 100)
    };
    assert_eq!(
        wallet_scan_readiness("ARRR", first_pass),
        Err("ARRR: swap evidence not available (the wallet scan has not finished its first pass)".to_owned())
    );
    for scan in [scan_at(100, 100), first_pass, scan_at(200, 100)] {
        let failed = WalletScanState {
            sync_failed: true,
            ..scan
        };
        assert_eq!(
            wallet_scan_readiness("ARRR", failed),
            Err("ARRR: swap evidence not available (the last wallet sync failed)".to_owned())
        );
    }
}

/// One line for each change between ready and not ready, none for a check that changes nothing: a wallet that
/// falls behind, comes back within the margin and falls behind again gives three lines over seven checks.
#[test]
fn one_line_is_logged_per_change_and_none_per_check() {
    let checks = [
        scan_at(100, 100),
        scan_at(105, 100),
        scan_at(106, 100),
        scan_at(106, 103),
        scan_at(107, 104),
        scan_at(108, 104),
        scan_at(109, 104),
    ];
    let mut not_ready = false;
    let mut lines = Vec::new();
    for scan in checks {
        let readiness = wallet_scan_readiness("ARRR", scan);
        lines.extend(wallet_scan_change_line("ARRR", not_ready, &readiness));
        not_ready = readiness.is_err();
    }
    assert_eq!(lines, vec![
        format!(
            "{}; no new swap of the coin starts until the wallet scan is ready",
            behind_text("ARRR", 5)
        ),
        "ARRR: the wallet scan is ready again; new swaps of the coin can start".to_owned(),
        format!(
            "{}; no new swap of the coin starts until the wallet scan is ready",
            behind_text("ARRR", 4)
        ),
    ]);
}

/// The coin of `fixture`, named [`TICKER`], whose swap evidence is read from the fixture's two endpoints, as a
/// coin of the family that agrees two nodes. It shares the fixture's wallet and its scan state.
fn two_node_coin(fixture: &LightCoinFixture) -> ZCoin {
    let UtxoRpcClientEnum::LightWalletD(client) = &fixture.coin.as_ref().rpc_client else {
        panic!("the fixture's coin is a Light-mode coin");
    };
    let mut utxo = utxo_coin_fields_for_test(UtxoRpcClientEnum::LightWalletD(client.clone()), None, false);
    utxo.conf.ticker = TICKER.to_owned();
    utxo.decimals = 8;
    utxo.swap_evidence = SwapEvidencePolicy::TwoNodes {
        hosts: SERVERS.iter().map(|server| (*server).to_owned()).collect(),
    };
    ZCoin {
        utxo_arc: UtxoArc::new(utxo),
        z_fields: fixture.coin.z_fields.clone(),
    }
}

/// The fixture's endpoints are admitted, which counts each as answering for the readiness window.
async fn admit_endpoints(fixture: &LightCoinFixture) {
    let UtxoRpcClientEnum::LightWalletD(client) = &fixture.coin.as_ref().rpc_client else {
        panic!("the fixture's coin is a Light-mode coin");
    };
    client.0.chain_tip().await.expect("the endpoints are admitted");
}

/// Empty blocks from the block after the scanned one up to `tip`.
fn empty_blocks(fixture: &LightCoinFixture, tip: u32) -> Vec<zcash_compact::CompactBlock> {
    let from = fixture.history().scanned_height().unwrap().unwrap();
    (from + 1..=u64::from(tip))
        .map(|height| {
            let mut block = empty_compact_block(height, height as u8, (height - 1) as u8);
            block.chain_metadata = None;
            block
        })
        .collect()
}

/// The readiness of `coin` for a swap start and for the maker's pause.
async fn both_views(coin: &ZCoin) -> [Result<(), String>; 2] {
    [
        coin.swap_evidence_ready().await,
        coin.swap_evidence_ready_for_pause().await,
    ]
}

/// A real scan stands between its two commits, four blocks above the scanned height: the coin is not ready for a
/// swap start nor for the maker's pause, and is ready again once the scan has committed its blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_four_blocks_behind_is_not_ready_until_the_scan_is_done() {
    let Some(mut fixture) = LightCoinFixture::new() else {
        return;
    };
    admit_endpoints(&fixture).await;
    let coin = two_node_coin(&fixture);
    assert_eq!(both_views(&coin).await, [Ok(()), Ok(())], "a scanned wallet is ready");

    let tip = NOTES_HEIGHT + 4;
    let blocks = empty_blocks(&fixture, tip);
    let held = HeldScan::start_with(&mut fixture, &blocks, tip);
    let not_ready = Err(behind_text(TICKER, 4));
    assert_eq!(both_views(&coin).await, [not_ready.clone(), not_ready]);
    assert!(
        coin.z_fields.wallet_scan_not_ready.load(AtomicOrdering::Relaxed),
        "the change to not ready is noted"
    );

    held.finish();
    assert_eq!(both_views(&coin).await, [Ok(()), Ok(())], "ready once the scan is done");
    assert!(
        !coin.z_fields.wallet_scan_not_ready.load(AtomicOrdering::Relaxed),
        "the change to ready is noted"
    );
}

/// A real scan three blocks above the scanned height, and one that commits a single new block within its pass,
/// leave the coin ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_within_the_margin_is_ready() {
    let Some(mut fixture) = LightCoinFixture::new() else {
        return;
    };
    admit_endpoints(&fixture).await;
    let coin = two_node_coin(&fixture);
    for tip in [NOTES_HEIGHT + 3, NOTES_HEIGHT + 4] {
        let blocks = empty_blocks(&fixture, tip);
        let held = HeldScan::start_with(&mut fixture, &blocks, tip);
        assert_eq!(both_views(&coin).await, [Ok(()), Ok(())], "{tip}");
        held.finish();
    }
}

/// The coin is not ready while its first scan pass has not finished and while a sync error is recorded, and
/// ready again when that is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_first_pass_and_a_sync_error_make_the_coin_not_ready() {
    let Some(fixture) = LightCoinFixture::new() else {
        return;
    };
    admit_endpoints(&fixture).await;
    let coin = two_node_coin(&fixture);

    coin.z_fields
        .wallet_db_scan_complete
        .store(false, AtomicOrdering::Relaxed);
    let first_pass = Err(format!(
        "{TICKER}: swap evidence not available (the wallet scan has not finished its first pass)"
    ));
    assert_eq!(both_views(&coin).await, [first_pass.clone(), first_pass]);
    coin.z_fields
        .wallet_db_scan_complete
        .store(true, AtomicOrdering::Relaxed);
    assert_eq!(both_views(&coin).await, [Ok(()), Ok(())]);

    coin.set_shielded_sync_error("compact block fetch to height 12 failed: the endpoints did not answer");
    let failed = Err(format!(
        "{TICKER}: swap evidence not available (the last wallet sync failed)"
    ));
    assert_eq!(both_views(&coin).await, [failed.clone(), failed]);
    coin.clear_shielded_sync_error();
    assert_eq!(both_views(&coin).await, [Ok(()), Ok(())]);
}

/// The check reads no wallet database: while another connection holds the database exclusively, so that no
/// connection can even read it, the check of a scanned wallet answers that the coin is ready, and of a wallet four
/// blocks behind that it is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_answers_while_the_wallet_database_is_held_exclusively() {
    let Some(mut fixture) = LightCoinFixture::new() else {
        return;
    };
    admit_endpoints(&fixture).await;
    let coin = two_node_coin(&fixture);
    let path = fixture.history().wallet_db_path().to_path_buf();
    let holder = db_common::sqlite::rusqlite::Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let reader = db_common::sqlite::rusqlite::Connection::open(&path).unwrap();
    assert!(
        reader
            .query_row("SELECT COUNT(*) FROM blocks", [], |row| row.get::<_, i64>(0))
            .is_err(),
        "no other connection can read the database"
    );
    assert_eq!(both_views(&coin).await, [Ok(()), Ok(())], "a scanned wallet is ready");
    holder.execute_batch("COMMIT").unwrap();

    let tip = NOTES_HEIGHT + 4;
    let blocks = empty_blocks(&fixture, tip);
    let held = HeldScan::start_with(&mut fixture, &blocks, tip);
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let not_ready = Err(behind_text(TICKER, 4));
    assert_eq!(both_views(&coin).await, [not_ready.clone(), not_ready]);
    holder.execute_batch("COMMIT").unwrap();
    held.finish();
}

/// A coin read through the operator's own daemon builds from the full node's notes and is judged by the daemon
/// alone: a wallet scan far behind, not finished and with a sync error leaves it ready while the daemon answers.
#[test]
fn a_coin_read_through_its_own_daemon_has_no_wallet_scan_condition() {
    let Some(fixture) = LightCoinFixture::new() else {
        return;
    };
    let daemon = OwnDaemonStub::start();
    let mut utxo = utxo_coin_fields_for_test(daemon.client(), None, false);
    utxo.conf.ticker = "ARRRDAEMON".to_owned();
    utxo.swap_evidence = SwapEvidencePolicy::OwnDaemon;
    let coin = ZCoin {
        utxo_arc: UtxoArc::new(utxo),
        z_fields: fixture.coin.z_fields.clone(),
    };
    coin.z_fields
        .wallet_db_scan_complete
        .store(false, AtomicOrdering::Relaxed);
    coin.set_shielded_sync_error("the scan failed");

    assert_eq!(block_on(both_views(&coin)), [Ok(()), Ok(())]);
}

/// A coin read through the operator's own daemon builds its claims and refunds from the chain time of that daemon: it
/// is not ready while the daemon answers and shows no block to read the time from.
#[test]
fn a_coin_read_through_its_own_daemon_needs_the_chain_time() {
    let Some(fixture) = LightCoinFixture::new() else {
        return;
    };
    let daemon = OwnDaemonStub::start();
    daemon.set_readable(false);
    let mut utxo = utxo_coin_fields_for_test(daemon.client(), None, false);
    utxo.conf.ticker = "ARRRDAEMON2".to_owned();
    utxo.swap_evidence = SwapEvidencePolicy::OwnDaemon;
    let coin = ZCoin {
        utxo_arc: UtxoArc::new(utxo),
        z_fields: fixture.coin.z_fields.clone(),
    };
    assert_eq!(
        block_on(coin.swap_evidence_ready()),
        Err("ARRRDAEMON2: swap evidence not available (the chain time cannot be read)".to_owned())
    );
}
