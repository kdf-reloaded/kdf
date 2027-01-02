//! T39.11.5B.3 and the cases of the review of the plan's step 2: the already-sent question answered from the wallet's
//! own scan, over a real wallet database and a scripted lightwalletd transport.
//!
//! "Not sent" is off in production (`MEMPOOL_DELIVERS` is empty), so the tests of its path inject a set that lists every
//! endpoint; the tests of the fast path for "sent" run under the production settings.

use super::*;
use crate::eth::alloy_compat::transport::test_support::{captured_log_lines_of_this_thread, install_log_capture};
use crate::node_health::FailureReason;
use crate::swap_evidence::SwapEvidencePolicy;
use crate::z_coin::z_coin_wallet_db::tests::{compact_block_with_received_notes, empty_sapling_tree_bytes, test_db_dir,
                                             test_extfvk, test_params_with_zip212};
use crate::z_coin::z_lightwalletd::tests::{info, test_addressing, FakeTransport, Script};
use crate::z_coin::z_lightwalletd::{AdmissionPolicy, EndpointError, RawTx};
use crate::z_coin::CheckPointBlockInfo;
use kdf_crypto::dhash160;
use std::sync::Arc;
use std::time::Instant;
use zcash_protocol::consensus::BranchId;

const NOTE_VALUE: u64 = 125_000_000;
/// The height of the block that pays the wallet its note: the wallet's birthday, and its highest scanned block.
const SCANNED: u64 = 11;
/// The start of the window in every test that does not choose its own.
const SEARCH_FROM: u64 = 11;
const SERVERS: [&str; 2] = ["a", "b"];
const NU5_BRANCH_ID: u32 = 0xC2D6_D0B4;

fn compact(len: usize) -> Vec<u8> {
    assert!(len < 0xfd);
    vec![len as u8]
}

/// A hand-assembled transparent-only version-5 transaction with one output of `out_script` and `out_value`.
fn transparent_tx(out_script: &[u8], out_value: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0x8000_0005u32.to_le_bytes());
    b.extend_from_slice(&0x26A7_270Au32.to_le_bytes());
    b.extend_from_slice(&NU5_BRANCH_ID.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&1_000_000u32.to_le_bytes());
    b.push(1);
    b.extend_from_slice(&[0x11; 32]);
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&compact(1));
    b.push(0x51);
    b.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
    b.push(1);
    b.extend_from_slice(&out_value.to_le_bytes());
    b.extend_from_slice(&compact(out_script.len()));
    b.extend_from_slice(out_script);
    b.extend_from_slice(&[0, 0, 0]);
    b
}

/// The script-pubkey of the HTLC of the questions in these tests.
fn htlc_script() -> Vec<u8> {
    let mut s = vec![0xa9, 0x14];
    s.extend_from_slice(dhash160(b"the redeem script of the HTLC").as_slice());
    s.push(0x87);
    s
}

/// A script that is not the HTLC's.
fn other_script() -> Vec<u8> {
    let mut s = htlc_script();
    s[5] ^= 0xff;
    s
}

/// A transaction paying the HTLC, and its identifier in internal byte order. `value` makes transactions distinct.
fn paying_tx(value: u64) -> (Vec<u8>, [u8; 32]) { tx_of(&htlc_script(), value) }

/// A transaction that does not pay the HTLC.
fn other_tx(value: u64) -> (Vec<u8>, [u8; 32]) { tx_of(&other_script(), value) }

fn tx_of(script: &[u8], value: u64) -> (Vec<u8>, [u8; 32]) {
    let raw = transparent_tx(script, value);
    let txid = *read_tx(&raw).expect("a readable transaction").txid().as_ref();
    (raw, txid)
}

/// A wallet database with one Sapling note of the wallet, scanned at height [`SCANNED`] (birthday [`SCANNED`]).
struct Wallet {
    history: ZCoinShieldedHistory,
}

fn wallet() -> Wallet {
    let params = test_params_with_zip212();
    let extfvk = test_extfvk(15);
    let checkpoint = CheckPointBlockInfo {
        height: (SCANNED - 1) as u32,
        hash: rpc::v1::types::H256([9u8; 32]),
        time: 10,
        sapling_tree: empty_sapling_tree_bytes().into(),
    };
    let history = ZCoinShieldedHistory::open_or_create(
        "ARRR",
        test_db_dir("already-sent"),
        params.clone(),
        &extfvk,
        Some(&checkpoint),
    )
    .unwrap();
    history
        .insert_compact_blocks_for_test(&[compact_block_with_received_notes(
            SCANNED,
            SCANNED as u8,
            9,
            &extfvk,
            &[(NOTE_VALUE, 68, 42)],
        )])
        .unwrap();
    assert_eq!(
        history
            .scan_cached_blocks_to_height(params, SCANNED, 1_000, 0, |_, _| {})
            .unwrap(),
        SCANNED
    );
    Wallet { history }
}

impl Wallet {
    fn conn(&self) -> Connection { Connection::open(self.history.wallet_db_path()).unwrap() }

    /// The row id and nullifier of the wallet's note.
    fn note(&self) -> (i64, [u8; 32]) {
        let (id, nf): (i64, Vec<u8>) = self
            .conn()
            .query_row("SELECT id, nf FROM sapling_received_notes LIMIT 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        (id, <[u8; 32]>::try_from(nf.as_slice()).unwrap())
    }

    /// Records a transaction that spends the wallet's note: the wallet's own send (`raw` held in full or not) or the
    /// spend the block scan found (`raw` is `None`), mined at `mined` or not mined.
    fn record_spend(&self, txid: [u8; 32], raw: Option<&[u8]>, mined: Option<u32>) {
        record_spend_in(&self.conn(), self.note().0, txid, raw, mined);
    }
}

fn record_spend_in(conn: &Connection, note_id: i64, txid: [u8; 32], raw: Option<&[u8]>, mined: Option<u32>) {
    conn.execute(
        "INSERT INTO transactions (txid, mined_height, raw, min_observed_height) VALUES (?1, ?2, ?3, ?4)",
        params![&txid[..], mined, raw, mined.unwrap_or(SCANNED as u32)],
    )
    .unwrap();
    let id_tx = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO sapling_received_note_spends (sapling_received_note_id, transaction_id) VALUES (?1, ?2)",
        params![note_id, id_tx],
    )
    .unwrap();
}

/// A scripted endpoint: healthy, its chain at `tip`, and an empty mempool.
fn endpoint(tip: u64) -> Script {
    let mut server_info = info(u32::from(BranchId::Canopy), tip);
    server_info.sapling_activation_height = 2;
    Script {
        info: Some(Ok(server_info)),
        tip_floor: Some(tip),
        mempool: Some(Ok(Vec::new())),
        ..Script::default()
    }
}

fn two_nodes() -> SwapEvidencePolicy {
    SwapEvidencePolicy::TwoNodes {
        hosts: vec!["a".to_owned(), "b".to_owned()],
    }
}

fn backend_of(transport: &Arc<FakeTransport>, names: &[&str], policy: SwapEvidencePolicy) -> LightwalletdBackend {
    LightwalletdBackend::new(
        transport.clone(),
        names.iter().map(|s| (*s).to_owned()).collect(),
        AdmissionPolicy::from_params(&test_params_with_zip212()),
        test_addressing(),
    )
    .with_swap_evidence(policy)
}

/// Endpoints `a` and `b`, both at `tip`.
fn rig(policy: SwapEvidencePolicy, tip: u64) -> (Arc<FakeTransport>, LightwalletdBackend) {
    let transport = Arc::new(FakeTransport::default());
    for server in SERVERS {
        transport.serve(server, endpoint(tip));
    }
    let backend = backend_of(&transport, &SERVERS, policy);
    (transport, backend)
}

/// Settings that list every configured endpoint as delivering its mempool: the gated path is on.
fn delivering(backend: &LightwalletdBackend) -> Settings {
    Settings {
        delivers: backend.configured_servers().iter().map(|s| backend.name(s)).collect(),
        endpoints: MempoolEndpoints::Configured,
        limit: Duration::from_millis(200),
        fetch_limit: OWN_FETCH_LIMIT,
        fetch_time: OWN_FETCH_TIME,
    }
}

async fn ask(settings: &Settings, wallet: &Wallet, backend: &LightwalletdBackend, search_from: u64) -> ScanAnswer {
    answer(settings, &wallet.history, backend, "ARRR", &htlc_script(), search_from).await
}

async fn ask_in_production(wallet: &Wallet, backend: &LightwalletdBackend) -> ScanAnswer {
    ask(&Settings::production(), wallet, backend, SEARCH_FROM).await
}

fn is_no_answer(answer: &ScanAnswer) -> bool { matches!(answer, ScanAnswer::NoAnswer) }

fn is_not_sent(answer: &ScanAnswer) -> bool { matches!(answer, ScanAnswer::NotSent) }

fn sent_id(answer: &ScanAnswer) -> Option<[u8; 32]> {
    match answer {
        ScanAnswer::Sent(tx) => Some(*tx.txid().as_ref()),
        _ => None,
    }
}

fn mempool_calls(transport: &FakeTransport) -> usize { SERVERS.iter().map(|s| transport.called(s, "mempool")).sum() }

fn tip_calls(transport: &FakeTransport) -> usize { SERVERS.iter().map(|s| transport.called(s, "tip")).sum() }

fn address_calls(transport: &FakeTransport) -> usize {
    SERVERS
        .iter()
        .map(|s| {
            ["history", "utxos", "balance"]
                .iter()
                .map(|m| transport.called(s, m))
                .sum::<usize>()
        })
        .sum()
}

fn snapshots_taken() -> usize { SNAPSHOTS_TAKEN.with(|taken| taken.get()) }

// ---------------------------------------------------------------------------------------------------------------
// Sent
// ---------------------------------------------------------------------------------------------------------------

/// S1.
#[tokio::test]
async fn an_own_mined_transaction_held_in_full_that_pays_the_script_answers_sent_without_a_fetch() {
    let wallet = wallet();
    let (raw, txid) = paying_tx(1_000);
    wallet.record_spend(txid, Some(&raw), Some(12));
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);

    let answer = ask_in_production(&wallet, &backend).await;

    assert_eq!(sent_id(&answer), Some(txid), "the payment is the answer");
    assert_eq!(
        SERVERS.iter().map(|s| transport.called(s, "tx")).sum::<usize>(),
        0,
        "no GetTransaction is made"
    );
}

/// S2, first half.
#[tokio::test]
async fn a_spend_found_by_the_scan_only_is_fetched_and_answers_sent() {
    for policy in [SwapEvidencePolicy::NotAdopted, two_nodes()] {
        let wallet = wallet();
        let (raw, txid) = paying_tx(1_001);
        wallet.record_spend(txid, None, Some(12));
        let (transport, backend) = rig(policy, SCANNED);
        for server in SERVERS {
            transport.scripts.lock().get_mut(server).unwrap().transaction = Some(Ok(RawTx {
                data: raw.clone(),
                height: Some(12),
            }));
        }

        let answer = ask_in_production(&wallet, &backend).await;

        assert_eq!(sent_id(&answer), Some(txid), "the fetched payment is the answer");
        assert!(
            SERVERS.iter().map(|s| transport.called(s, "tx")).sum::<usize>() >= 1,
            "the bytes were fetched"
        );
    }
}

/// S2, second half: fetched bytes with another identifier, on both fetch paths.
#[tokio::test]
async fn fetched_bytes_with_another_identifier_give_no_answer_on_both_fetch_paths() {
    for policy in [SwapEvidencePolicy::NotAdopted, two_nodes()] {
        let wallet = wallet();
        let (_, asked_txid) = paying_tx(1_002);
        let (other_raw, _) = paying_tx(1_003);
        wallet.record_spend(asked_txid, None, Some(12));
        let (transport, backend) = rig(policy, SCANNED);
        for server in SERVERS {
            transport.scripts.lock().get_mut(server).unwrap().transaction = Some(Ok(RawTx {
                data: other_raw.clone(),
                height: Some(12),
            }));
        }

        let answer = ask_in_production(&wallet, &backend).await;

        assert!(
            is_no_answer(&answer),
            "bytes of another transaction are no payment, under either fetch path"
        );
    }
}

/// S3: under the injected set, where the answer would be "not sent".
#[tokio::test]
async fn an_own_payment_mined_below_the_window_is_not_counted() {
    let wallet = wallet();
    let (raw, txid) = paying_tx(1_004);
    wallet.record_spend(txid, Some(&raw), Some((SEARCH_FROM - 1) as u32));
    let (_, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);

    assert!(
        is_no_answer(&ask_in_production(&wallet, &backend).await),
        "production gives no answer"
    );
    let gated = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;
    assert!(
        is_not_sent(&gated),
        "the payment below the window's start did not count as sent"
    );
}

/// S4.
#[tokio::test]
async fn a_failed_fetch_gives_no_answer_never_not_sent() {
    let wallet = wallet();
    let (_, txid) = paying_tx(1_005);
    wallet.record_spend(txid, None, Some(12));
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    for server in SERVERS {
        transport.scripts.lock().get_mut(server).unwrap().transaction =
            Some(Err(EndpointError::Service("502 Bad Gateway".to_owned())));
    }

    assert!(is_no_answer(&ask_in_production(&wallet, &backend).await));
    let gated = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;
    assert!(
        is_no_answer(&gated),
        "an own transaction left unread is never \"not sent\""
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The fetch budget
// ---------------------------------------------------------------------------------------------------------------

/// The production settings with another fetch budget.
fn with_budget(fetch_limit: usize, fetch_time: Duration) -> Settings {
    Settings {
        fetch_limit,
        fetch_time,
        ..Settings::production()
    }
}

/// Records `txs` as spends the block scan found (no bytes held), mined at height 12 in this order, and scripts every
/// endpoint to serve the bytes of each.
fn record_without_bytes(wallet: &Wallet, transport: &FakeTransport, txs: &[(Vec<u8>, [u8; 32])]) {
    for (raw, txid) in txs {
        wallet.record_spend(*txid, None, Some(12));
        for server in SERVERS {
            transport
                .scripts
                .lock()
                .get_mut(server)
                .unwrap()
                .transactions_by_id
                .insert(
                    *txid,
                    Ok(RawTx {
                        data: raw.clone(),
                        height: Some(12),
                    }),
                );
        }
    }
}

fn tx_calls(transport: &FakeTransport) -> usize { SERVERS.iter().map(|s| transport.called(s, "tx")).sum() }

/// B1: the fetch count.
#[tokio::test]
async fn the_fetch_limit_ends_the_fetches_and_the_payment_behind_it_is_not_reported() {
    /// Three own transactions without bytes, the third one paying the script, asked under `fetch_limit`: the answer,
    /// the fetches that reached the transport, and the identifier of the payment.
    async fn asked_with(fetch_limit: usize) -> (ScanAnswer, usize, [u8; 32]) {
        let txs = [other_tx(4_000), other_tx(4_001), paying_tx(4_002)];
        let wallet = wallet();
        let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
        record_without_bytes(&wallet, &transport, &txs);
        let answer = ask(
            &with_budget(fetch_limit, OWN_FETCH_TIME),
            &wallet,
            &backend,
            SEARCH_FROM,
        )
        .await;
        (answer, tx_calls(&transport), txs[2].1)
    }
    let capturing = install_log_capture();

    let (answer, fetches, _) = asked_with(2).await;
    assert!(
        is_no_answer(&answer),
        "the payment behind the fetch limit is not read, so there is no answer"
    );
    assert_eq!(fetches, 2, "exactly the allowed fetches reached the transport");
    if capturing {
        let lines: Vec<String> = captured_log_lines_of_this_thread()
            .into_iter()
            .filter(|line| line.contains("ended at the limit of 2 fetches"))
            .collect();
        assert_eq!(lines.len(), 1, "one line reports the end of the fetches");
        assert!(lines[0].contains("DEBUG"), "the line is a debug line");
        assert!(lines[0].contains("ZCoin ARRR:"), "the line names the coin");
        assert!(lines[0].contains("(2 fetches in "), "the line counts the fetches");
        assert!(
            lines[0].ends_with("own transactions left unread: 1"),
            "the line counts the unread transactions"
        );
    }

    let (answer, fetches, payment) = asked_with(3).await;
    assert_eq!(
        sent_id(&answer),
        Some(payment),
        "with one more fetch allowed the payment is read"
    );
    assert_eq!(fetches, 3, "the three transactions were fetched");
}

/// B2: the time.
#[tokio::test]
async fn a_fetch_that_never_answers_is_cut_off_at_the_time_budget_and_no_other_fetch_starts() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    record_without_bytes(&wallet, &transport, &[paying_tx(4_010), paying_tx(4_011)]);
    for server in SERVERS {
        transport.scripts.lock().get_mut(server).unwrap().transaction_hold = true;
    }
    let budget = Duration::from_millis(200);

    // The held fetch never answers, so only the time budget can end the question. The outer bound is
    // far above the budget and only keeps a broken cut-off from hanging the test run.
    let began = Instant::now();
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        ask(&with_budget(OWN_FETCH_LIMIT, budget), &wallet, &backend, SEARCH_FROM),
    )
    .await
    .expect("the time budget did not cut the fetch off");
    let took = began.elapsed();

    assert!(is_no_answer(&answer), "a fetch that was cut off gives no answer");
    assert!(took >= budget, "the fetch had the whole time budget");
    assert_eq!(tx_calls(&transport), 1, "no fetch started after the time budget ended");
}

/// B3: the fast path and the recheck of the gated path share one budget.
#[tokio::test]
async fn a_budget_used_up_by_the_fast_path_leaves_the_recheck_no_fetch_and_the_answer_is_never_not_sent() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    record_without_bytes(&wallet, &transport, &[other_tx(4_020), other_tx(4_021)]);
    let settings = Settings {
        fetch_limit: 1,
        ..delivering(&backend)
    };

    let answer = ask(&settings, &wallet, &backend, SEARCH_FROM).await;

    assert!(
        !is_not_sent(&answer),
        "an own transaction the budget left unread is never \"not sent\""
    );
    assert!(is_no_answer(&answer), "the budget left a transaction unread");
    assert_eq!(mempool_calls(&transport), 2, "the gated path was taken");
    assert_eq!(
        tx_calls(&transport),
        1,
        "the fast path made the one allowed fetch and the recheck made none"
    );
}

/// B4: bytes the wallet holds cost no fetch.
#[tokio::test]
async fn held_bytes_are_read_with_no_fetch_allowed() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    // The first own transaction has no bytes; the budget allows no fetch of it. The second one is held in full.
    record_without_bytes(&wallet, &transport, &[other_tx(4_030)]);
    let (raw, txid) = paying_tx(4_031);
    wallet.record_spend(txid, Some(&raw), Some(12));

    let answer = ask(&with_budget(0, OWN_FETCH_TIME), &wallet, &backend, SEARCH_FROM).await;

    assert_eq!(sent_id(&answer), Some(txid), "the held payment is the answer");
    assert_eq!(tx_calls(&transport), 0, "no fetch was made");
}

// ---------------------------------------------------------------------------------------------------------------
// Not sent is off
// ---------------------------------------------------------------------------------------------------------------

/// Z1.
#[tokio::test]
async fn with_the_production_set_no_mempool_tip_or_snapshot_is_read() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    let before = snapshots_taken();

    let answer = ask_in_production(&wallet, &backend).await;

    assert!(is_no_answer(&answer), "no payer in the fast path gives no answer");
    assert_eq!(mempool_calls(&transport), 0, "no mempool read");
    assert_eq!(tip_calls(&transport), 0, "no tip read of this source");
    assert_eq!(snapshots_taken(), before, "no snapshot");
    assert!(MEMPOOL_DELIVERS.is_empty(), "the production set is empty");
}

/// Z2.
#[tokio::test]
async fn with_one_endpoint_missing_from_the_set_no_mempool_is_read() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    let mut settings = delivering(&backend);
    settings.delivers.pop();
    let before = snapshots_taken();

    let answer = ask(&settings, &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
    assert_eq!(mempool_calls(&transport), 0, "no mempool read");
    assert_eq!(snapshots_taken(), before, "no snapshot");
}

// ---------------------------------------------------------------------------------------------------------------
// Not sent (the gated path)
// ---------------------------------------------------------------------------------------------------------------

/// N1.
#[tokio::test]
async fn when_every_condition_holds_the_answer_is_not_sent_and_no_address_is_asked() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_not_sent(&answer));
    assert_eq!(mempool_calls(&transport), 2, "each endpoint's mempool was read once");
    assert_eq!(tip_calls(&transport), 2, "each endpoint's tip was read once");
    assert_eq!(address_calls(&transport), 0, "no address read");
}

/// N2: the scanned height is below the highest tip.
#[tokio::test]
async fn a_scanned_height_below_the_tip_gives_no_answer() {
    let wallet = wallet();
    let (_, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED + 1);

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
}

/// N2: one endpoint's mempool read fails.
#[tokio::test]
async fn a_failed_mempool_read_of_one_endpoint_gives_no_answer() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    transport.scripts.lock().get_mut("b").unwrap().mempool =
        Some(Err(EndpointError::Service("502 Bad Gateway".to_owned())));

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
}

/// N2: the endpoint whose mempool read fails is suspended; it is read all the same and gives no answer.
#[tokio::test]
async fn a_suspended_endpoint_that_cannot_be_read_gives_no_answer() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    let began = common::now_float();
    backend.exchange_ended(
        "b",
        began,
        Err(&EndpointError::Transport(FailureReason::Unreachable, "down".to_owned())),
    );
    assert!(backend.is_suspended("b"), "the endpoint is suspended");
    transport.scripts.lock().get_mut("b").unwrap().mempool = None;

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
    assert_eq!(
        transport.called("b", "mempool"),
        1,
        "a suspended endpoint is read under the configured set"
    );
}

/// N2: one endpoint's tip read fails.
#[tokio::test]
async fn a_failed_tip_read_of_one_endpoint_gives_no_answer() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    transport.scripts.lock().get_mut("a").unwrap().tip_floor = None;

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
}

/// N2: a mempool transaction spends an unspent note of the wallet and the wallet holds no bytes of it.
#[tokio::test]
async fn a_mempool_spend_of_a_wallet_note_with_no_bytes_held_gives_no_answer() {
    let wallet = wallet();
    let (_, nf) = wallet.note();
    let (_, unknown_txid) = paying_tx(1_006);
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    transport.scripts.lock().get_mut("a").unwrap().mempool = Some(Ok(vec![MempoolTx {
        txid: unknown_txid,
        spends: vec![nf],
    }]));

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(
        is_no_answer(&answer),
        "an unrecorded spend of the wallet's note may be the payment"
    );
}

/// N2: the wallet's sync start is above the window's start.
#[tokio::test]
async fn a_birthday_above_the_window_start_gives_no_answer() {
    let wallet = wallet();
    let (_, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);

    let answer = ask(&delivering(&backend), &wallet, &backend, SCANNED - 1).await;

    assert!(
        is_no_answer(&answer),
        "a wallet that starts after the window cannot know of a payment in it"
    );
}

/// N2: a received note outside the Sapling pool, end to end.
#[tokio::test]
async fn a_note_outside_the_sapling_pool_gives_no_answer() {
    let wallet = wallet();
    {
        // The table of another pool, as a database with such a note would hold it; the columns do not matter here.
        let conn = wallet.conn();
        conn.execute_batch(
            "DROP TABLE orchard_received_notes;
             CREATE TABLE orchard_received_notes (id INTEGER PRIMARY KEY);
             INSERT INTO orchard_received_notes (id) VALUES (1);",
        )
        .unwrap();
    }
    let (_, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
}

/// N2: the guard function itself.
#[test]
fn the_guard_sees_a_row_in_the_table_of_another_pool_and_only_then() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE sapling_received_notes (id INTEGER PRIMARY KEY);
         INSERT INTO sapling_received_notes (id) VALUES (1);
         CREATE TABLE ironwood_received_notes (id INTEGER PRIMARY KEY);",
    )
    .unwrap();
    assert!(
        !other_pool_notes(&conn).unwrap(),
        "Sapling notes and an empty table of another pool"
    );

    conn.execute("INSERT INTO ironwood_received_notes (id) VALUES (1)", [])
        .unwrap();
    assert!(other_pool_notes(&conn).unwrap(), "a note of another pool");
}

/// N3.
#[tokio::test]
async fn an_own_send_in_the_mempool_that_does_not_pay_the_script_is_ignored_and_one_that_pays_answers_sent() {
    let wallet = wallet();
    let (_, nf) = wallet.note();
    let (other_raw, other_id) = other_tx(2_000);
    let (paying_raw, paying_id) = paying_tx(2_001);
    // Two recorded, unmined sends of the same note.
    wallet.record_spend(other_id, Some(&other_raw), None);
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    transport.scripts.lock().get_mut("a").unwrap().mempool = Some(Ok(vec![MempoolTx {
        txid: other_id,
        spends: vec![nf],
    }]));

    let ignored = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;
    assert!(
        is_not_sent(&ignored),
        "an own send that does not pay the script is ignored"
    );

    wallet.record_spend(paying_id, Some(&paying_raw), None);
    transport.scripts.lock().get_mut("a").unwrap().mempool = Some(Ok(vec![MempoolTx {
        txid: paying_id,
        spends: vec![nf],
    }]));
    let paying = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;
    assert_eq!(
        sent_id(&paying),
        Some(paying_id),
        "the same kind of send paying the script is the payment"
    );
}

/// A kept own send answers when it pays the script; one that does not is never found and leaves no answer.
#[tokio::test]
async fn a_kept_own_send_that_pays_the_script_answers_sent_and_an_unfindable_one_gives_no_answer() {
    let wallet = wallet();
    let (_, nf) = wallet.note();
    let (paying_raw, paying_id) = paying_tx(2_002);
    let (other_raw, other_id) = other_tx(2_003);
    wallet
        .history
        .keep_own_send(&paying_id, 1_000_000, &paying_raw)
        .unwrap();
    wallet.history.keep_own_send(&other_id, 1_000_000, &other_raw).unwrap();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);

    transport.scripts.lock().get_mut("a").unwrap().mempool = Some(Ok(vec![MempoolTx {
        txid: paying_id,
        spends: vec![nf],
    }]));
    let paying = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;
    assert_eq!(
        sent_id(&paying),
        Some(paying_id),
        "the kept send that pays the script is the payment"
    );

    transport.scripts.lock().get_mut("a").unwrap().mempool = Some(Ok(vec![MempoolTx {
        txid: other_id,
        spends: vec![nf],
    }]));
    let other = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;
    assert!(
        is_no_answer(&other),
        "the reader of kept sends does not return one that does not pay the script"
    );
}

/// N4.
#[tokio::test]
async fn the_highest_tip_counts() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    transport.scripts.lock().get_mut("b").unwrap().tip_floor = Some(SCANNED + 1);

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer), "one endpoint above the scanned height is enough");
}

// ---------------------------------------------------------------------------------------------------------------
// The review's cases and the wiring
// ---------------------------------------------------------------------------------------------------------------

/// F2: a block holding the payment is scanned into the wallet database while the mempool is read.
#[tokio::test]
async fn a_payment_scanned_in_while_the_mempool_is_read_is_never_not_sent() {
    let wallet = wallet();
    let (raw, txid) = paying_tx(3_000);
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    let path = wallet.history.wallet_db_path().to_path_buf();
    let note_id = wallet.note().0;
    let observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let conn = Connection::open(&path).unwrap();
        // The payment is recorded once; later mempool reads of the same test find it there.
        let held: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM transactions WHERE txid = ?1",
                params![&txid[..]],
                |row| row.get(0),
            )
            .unwrap();
        if held == 0 {
            record_spend_in(&conn, note_id, txid, Some(&raw), Some(12));
        }
    });
    *transport.on_mempool.lock() = Some(observer);

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(
        !is_not_sent(&answer),
        "a payment that appeared before the snapshot is never \"not sent\""
    );
    assert_eq!(sent_id(&answer), Some(txid), "the snapshot finds the payment");
}

/// E1.
#[tokio::test]
async fn the_switch_reads_every_configured_endpoint_or_only_the_admitted_ones() {
    assert_eq!(
        MEMPOOL_ENDPOINTS,
        MempoolEndpoints::Configured,
        "the default is every configured endpoint"
    );

    let transport = Arc::new(FakeTransport::default());
    transport.serve("a", endpoint(SCANNED));
    transport.serve("b", endpoint(SCANNED));
    // `c` is on another consensus branch than the two others, so the admission leaves it out; its mempool cannot be read.
    let mut off_branch = endpoint(SCANNED);
    off_branch.info = Some(Ok(info(u32::from(BranchId::Sapling), SCANNED)));
    off_branch.mempool = None;
    transport.serve("c", off_branch);
    let backend = backend_of(&transport, &["a", "b", "c"], SwapEvidencePolicy::NotAdopted);
    assert_eq!(
        backend.admitted().await.unwrap(),
        vec!["a".to_owned(), "b".to_owned()],
        "`c` is not admitted"
    );
    let wallet = wallet();

    let configured = delivering(&backend);
    assert!(is_no_answer(&ask(&configured, &wallet, &backend, SEARCH_FROM).await));
    assert_eq!(
        transport.called("c", "mempool"),
        1,
        "the configured endpoint that is not admitted is read"
    );

    let admitted = Settings {
        endpoints: MempoolEndpoints::Admitted,
        ..delivering(&backend)
    };
    assert!(is_not_sent(&ask(&admitted, &wallet, &backend, SEARCH_FROM).await));
    assert_eq!(
        transport.called("c", "mempool"),
        1,
        "the endpoint that is not admitted is not asked again"
    );
}

/// E2.
#[tokio::test]
async fn the_endpoints_are_read_at_the_same_time() {
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    for server in SERVERS {
        transport.scripts.lock().get_mut(server).unwrap().mempool_hold = true;
    }
    let mut settings = delivering(&backend);
    settings.limit = Duration::from_millis(400);

    let began = Instant::now();
    let answer = ask(&settings, &wallet, &backend, SEARCH_FROM).await;
    let took = began.elapsed();

    assert!(
        is_no_answer(&answer),
        "an endpoint that holds its stream to the limit is not read"
    );
    assert!(took >= settings.limit, "each read took its limit");
    assert!(
        took < settings.limit * 2,
        "the two reads took about one limit in total, not two"
    );
}

/// L1 (N7).
#[tokio::test]
async fn an_endpoint_whose_tip_is_above_the_scan_is_named_in_one_info_line() {
    let capturing = install_log_capture();
    let wallet = wallet();
    let (transport, backend) = rig(SwapEvidencePolicy::NotAdopted, SCANNED);
    transport.scripts.lock().get_mut("b").unwrap().tip_floor = Some(SCANNED + 5);

    let answer = ask(&delivering(&backend), &wallet, &backend, SEARCH_FROM).await;

    assert!(is_no_answer(&answer));
    if capturing {
        let name = backend.name("b");
        let lines: Vec<String> = captured_log_lines_of_this_thread()
            .into_iter()
            .filter(|line| line.contains("above the wallet's scanned height"))
            .collect();
        assert_eq!(lines.len(), 1, "one line for the one endpoint above the scan");
        assert!(lines[0].contains("INFO"), "the line is an info line");
        assert!(lines[0].contains(&name), "the line names the endpoint");
        assert!(lines[0].contains(&format!("{}", SCANNED + 5)), "the line gives the tip");
        assert!(
            !lines[0].contains(&backend.name("a")),
            "the endpoint at the scan is not named"
        );
    }
}

/// H1.
#[test]
fn the_snapshot_reads_the_same_heights_as_the_wallet_methods() {
    let scanned_wallet = wallet();
    let fresh_wallet = {
        let extfvk = test_extfvk(16);
        let checkpoint = CheckPointBlockInfo {
            height: 20,
            hash: rpc::v1::types::H256([9u8; 32]),
            time: 10,
            sapling_tree: empty_sapling_tree_bytes().into(),
        };
        Wallet {
            history: ZCoinShieldedHistory::open_or_create(
                "ARRR",
                test_db_dir("already-sent-fresh"),
                test_params_with_zip212(),
                &extfvk,
                Some(&checkpoint),
            )
            .unwrap(),
        }
    };
    for wallet in [&scanned_wallet, &fresh_wallet] {
        let conn = wallet.conn();
        let (scanned, birthday) = heights(&conn).unwrap();
        assert_eq!(scanned, wallet.history.scanned_height().unwrap(), "the scanned height");
        assert_eq!(
            birthday,
            wallet.history.wallet_sync_start_height().unwrap(),
            "the birthday"
        );
        assert!(scanned.is_some() && birthday.is_some(), "the fixtures hold both");
    }
}

/// The settings production reads are the named constants.
#[test]
fn the_production_settings_are_the_named_constants() {
    let settings = Settings::production();
    assert!(settings.delivers.is_empty());
    assert_eq!(settings.endpoints, MempoolEndpoints::Configured);
    assert_eq!(settings.limit, Duration::from_secs(60));
    assert_eq!(settings.fetch_limit, 1_024);
    assert_eq!(settings.fetch_time, Duration::from_secs(120));
}
