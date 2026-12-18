//! A send or a withdrawal works when the block scan commits to the wallet database while the transaction is
//! built (CRD ch.39, the note after R39.8.0ay).
//!
//! The harness is the one of the parent module: a real Light-mode `ZCoin` over a real `zcash_client_sqlite`
//! wallet database and the scripted lightwalletd transport, with the Ironwood upgrade active, so every
//! transaction is of version 6 and its Sapling proofs are verified. A scan commits twice: first the new chain
//! tip, then the blocks.
//!
//! A build reads the wallet database in four steps (the heights, the note selection, the anchor's root, the
//! paths of the notes), all inside one write transaction. A hook after a step starts a commit of the real scan,
//! or of the real rewind, on another thread: the commit waits for the file and lands after the build's
//! transaction. A second build of the same payment, when one is made, waits for that commit to land first. The
//! tests show that the build reads one state of the database, and that the transaction it makes is sound.
//!
//! The tests make real Sapling spend proofs and need the Sapling parameter files; where those are absent they
//! say so and return.

use super::internal_change::{ironwood_params, sapling_verifies};
use super::wallet_db_busy::{unmined_records, with_busy_pacing};
use super::*;
use crate::z_coin::z_coin_ops::{after_next_wallet_db_step, build_attempts, on_next_build_attempt, WalletDbStep};
use crate::z_coin::z_coin_wallet_db::open_wallet_db_for_writing;
use crate::z_coin::z_coin_wallet_db::tests::{compact_block_paying, compact_block_with_received_notes};
use crate::z_coin::z_tx_read::read_tx;
use crate::{WithdrawError, WithdrawRequest};
use std::sync::mpsc;
use std::thread::JoinHandle;
use zcash_client_backend::data_api::{WalletCommitmentTrees, WalletWrite};

/// An amount that one note of the fixture covers.
const ONE_NOTE_AMOUNT: u64 = 100_000_000;
/// An amount that takes two notes of the fixture.
const TWO_NOTES_AMOUNT: u64 = 200_000_000;
/// How many checkpoints the note commitment tree of the wallet library keeps.
const KEPT_CHECKPOINTS: u32 = 100;
/// The steps of a build that are followed by another read of the wallet database.
const BUILD_STEPS: [WalletDbStep; 4] = [
    WalletDbStep::HeightsRead,
    WalletDbStep::NotesSelected,
    WalletDbStep::AnchorRead,
    WalletDbStep::PathRead,
];

/// The two callers of a build from the wallet database.
#[derive(Clone, Copy, Debug)]
enum Way {
    /// `send_outputs`, which every swap transaction paid out of shielded notes goes through.
    Send,
    /// `withdraw`, which returns the transaction and broadcasts nothing.
    Withdrawal,
}

/// The wallet of the tests: `notes` notes of 1.25 ARRR, mined at height 11, which is the scanned tip. A send keeps
/// the bound of its wait of the coin's own pacing: a shorter bound would end before the pause of a repeated build
/// does, and the build could not be repeated at all.
fn wallet(notes: usize) -> Option<LightCoinFixture> {
    let send_bound_secs = SendPacing::default().in_flight_wait_secs;
    LightCoinFixture::with_notes_under(notes, send_bound_secs, ironwood_params(), FEE_SAT)
}

/// The block at `height` with one output that is not the wallet's, so the block changes the root of the note
/// commitment tree and gets a checkpoint. `branch` is 0 for the main chain and 0x80 for a chain that replaces
/// it above height 11.
fn foreign_block(fixture: &LightCoinFixture, height: u32, branch: u8) -> zcash_compact::CompactBlock {
    let hash_byte = |height: u32| {
        if height > NOTES_HEIGHT {
            height as u8 ^ branch
        } else {
            height as u8
        }
    };
    let ovk = sapling::keys::OutgoingViewingKey([7; 32]);
    let paid = [(fixture.to_addr, 1_000, 0, 1 + branch)];
    let mut block = compact_block_paying(u64::from(height), hash_byte(height), hash_byte(height - 1), ovk, &paid);
    block.vtx[0].txid = [[hash_byte(height); 16], [0xee; 16]].concat();
    block.chain_metadata = None;
    block
}

/// The block at `height` of the main chain that pays the wallet another note of 1.25 ARRR.
fn own_note_block(fixture: &LightCoinFixture, height: u32) -> zcash_compact::CompactBlock {
    #[allow(deprecated)]
    let extfvk = fixture.extsk.to_extended_full_viewing_key();
    let mut block =
        compact_block_with_received_notes(u64::from(height), height as u8, (height - 1) as u8, &extfvk, &[(
            NOTE_VALUE, 69, 43,
        )]);
    block.chain_metadata = None;
    block
}

/// The nullifier of the first note of the fixture.
fn first_note(fixture: &LightCoinFixture) -> [u8; 32] { received_note_nullifier(&fixture.extsk, 42, 0) }

/// The nullifier of the second note of the wallet, the one of [`own_note_block`] or of a wallet of two notes.
fn second_note(fixture: &LightCoinFixture) -> [u8; 32] { received_note_nullifier(&fixture.extsk, 43, 1) }

/// The chain grows by `blocks` up to `tip`: the endpoints report the new tip and the blocks are downloaded.
/// Returns the scan of those blocks, which has not run yet.
fn chain_grows(
    fixture: &mut LightCoinFixture,
    blocks: &[zcash_compact::CompactBlock],
    tip: u32,
) -> impl FnOnce() + Send + 'static {
    fixture.history().insert_compact_blocks_for_test(blocks).unwrap();
    fixture.set_tip(u64::from(tip));
    let coin = fixture.coin.clone();
    move || {
        let scanned = coin
            .scan_shielded_wallet_db_to_height(u64::from(tip), |_, _| {})
            .expect("the scan completes");
        assert_eq!(scanned, u64::from(tip), "the scan reaches the new tip");
    }
}

/// The first commit of a scan to `tip`: the new chain tip, without its blocks.
fn first_commit_of_a_scan(fixture: &LightCoinFixture, tip: u32) -> impl FnOnce() + Send + 'static {
    let path = fixture.history().wallet_db_path().to_path_buf();
    let params = fixture.params.clone();
    move || {
        open_wallet_db_for_writing(&path, params, WALLET_DB_WAIT)
            .unwrap()
            .update_chain_tip(BlockHeight::from_u32(tip))
            .expect("the chain tip is written");
    }
}

/// How long a commit of the tests waits for the file: the wait of the coin's own writers.
const WALLET_DB_WAIT: Duration = crate::z_coin::z_coin_wallet_db::WALLET_DB_BUSY_WAIT;

/// The amount of a payment that spends `notes` notes of the fixture, less some change.
fn amount_for(notes: usize) -> u64 {
    if notes == 1 {
        ONE_NOTE_AMOUNT
    } else {
        TWO_NOTES_AMOUNT
    }
}

/// The withdrawal request of `amount_sat` to the fixture's recipient.
fn withdraw_request(fixture: &LightCoinFixture, amount_sat: u64) -> WithdrawRequest {
    let to = encode_payment_address(fixture.params.hrp_sapling_payment_address(), &fixture.to_addr);
    let amount = sat(amount_sat).to_string();
    serde_json::from_value(json!({ "coin": "ARRR", "to": to, "amount": amount, "max": false })).unwrap()
}

/// Pays `amount_sat` to the fixture's recipient by `way`.
async fn pay(fixture: &LightCoinFixture, way: Way, amount_sat: u64) -> Result<ZTransaction, String> {
    match way {
        Way::Send => fixture.send(amount_sat).await.map_err(|e| format!("{e:?}")),
        Way::Withdrawal => {
            let details = fixture
                .coin
                .withdraw(withdraw_request(fixture, amount_sat))
                .compat()
                .await;
            details
                .map(|details| read_tx(&details.tx_hex.0).unwrap())
                .map_err(|e| format!("{e:?}"))
        },
    }
}

/// The roots of the wallet's note commitment tree at each checkpoint it keeps now.
fn checkpoint_roots(fixture: &LightCoinFixture) -> BTreeSet<[u8; 32]> {
    let path = fixture.history().wallet_db_path();
    let heights: Vec<u32> = {
        let conn = db_common::sqlite::rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT checkpoint_id FROM sapling_tree_checkpoints")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    let mut wallet_db = open_wallet_db_for_writing(path, fixture.params.clone(), WALLET_DB_WAIT).unwrap();
    heights
        .into_iter()
        .filter_map(|height| {
            wallet_db
                .with_sapling_tree_mut(|tree| tree.root_at_checkpoint_id(&BlockHeight::from_u32(height)))
                .unwrap_or_else(|_| panic!("the tree is readable"))
                .map(|root| root.to_bytes())
        })
        .collect()
}

/// Every proof and signature of `tx` verifies, its spends are those of `notes`, and its anchor is one of `roots`:
/// a root the wallet's tree had at a checkpoint before or after the commit.
fn assert_sound(fixture: &LightCoinFixture, tx: &ZTransaction, notes: &[[u8; 32]], roots: &BTreeSet<[u8; 32]>) {
    assert!(sapling_verifies(fixture, tx), "the proofs and the signatures verify");
    assert_eq!(nullifiers(tx), notes.iter().copied().collect(), "the notes it spends");
    let anchor = tx.sapling_bundle().unwrap().shielded_spends()[0].anchor().to_bytes();
    assert!(
        roots.contains(&anchor),
        "the anchor is a root of the chain the wallet has scanned"
    );
}

/// A payment that failed before its broadcast left nothing behind.
fn assert_left_no_trace(fixture: &LightCoinFixture, balance: u64) {
    assert_eq!(fixture.broadcasts(), 0, "nothing reached the backend");
    assert_eq!(unmined_records(fixture), 0, "nothing was recorded as sent");
    assert!(fixture.in_flight().is_empty(), "no spend is tracked");
    assert_eq!(fixture.wallet_balance(), balance, "the balance is unchanged");
    assert!(
        fixture.coin.shielded_wallet_db_scan_complete(),
        "the wallet is still reported as scanned"
    );
}

/// A commit that a build starts on another thread from inside its transaction.
#[derive(Clone, Default)]
struct CommitDuringTheBuild {
    started: Arc<AtomicBool>,
    thread: Arc<parking_lot::Mutex<Option<JoinHandle<()>>>>,
}

impl CommitDuringTheBuild {
    /// Waits until the commit has landed, when it has not yet.
    fn land(&self) {
        let thread = self.thread.lock().take();
        if let Some(thread) = thread {
            thread.join().expect("the commit lands");
        }
    }

    /// Checks that the build started the commit, and waits until it has landed.
    fn assert_landed(&self) {
        assert!(
            self.started.load(AtomicOrdering::SeqCst),
            "the build started the commit inside its transaction"
        );
        self.land();
    }
}

/// Starts `commit` on another thread right after `step` of the next build from the fixture's wallet database,
/// inside the build's transaction: the commit waits for the file and lands after the transaction. A second
/// build, when the payment makes one, waits for the commit to land before it opens the database.
fn commit_during_the_next_build(
    fixture: &LightCoinFixture,
    step: WalletDbStep,
    commit: impl FnOnce() + Send + 'static,
) -> CommitDuringTheBuild {
    let during = CommitDuringTheBuild::default();
    let path = fixture.history().wallet_db_path().to_path_buf();
    let starter = during.clone();
    after_next_wallet_db_step(&path, step, move || {
        starter.started.store(true, AtomicOrdering::SeqCst);
        *starter.thread.lock() = Some(std::thread::spawn(commit));
    });
    let (lander, hook_path) = (during.clone(), path.clone());
    on_next_build_attempt(&path, move || on_next_build_attempt(&hook_path, move || lander.land()));
    during
}

/// Pays the value of `notes`, less some change, by `way`, with `commit` started right after `step` of the build.
/// A payment that works is checked to be sound. Returns the outcome.
async fn pay_with_a_commit_after(
    fixture: &LightCoinFixture,
    way: Way,
    step: WalletDbStep,
    notes: &[[u8; 32]],
    commit: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let mut roots = checkpoint_roots(fixture);
    let during = commit_during_the_next_build(fixture, step, commit);
    let paid = pay(fixture, way, amount_for(notes.len())).await;
    during.assert_landed();
    roots.extend(checkpoint_roots(fixture));
    if let Ok(tx) = &paid {
        assert_sound(fixture, tx, notes, &roots);
    }
    paid.map(|_| ())
}

/// A real scan of new blocks that has committed the new chain tip and waits, before its blocks, until the test
/// lets it go on.
pub(super) struct HeldScan {
    go_on: mpsc::Sender<()>,
    /// Receives once the scan has ended; taken by the one who waits for that.
    done: Arc<parking_lot::Mutex<Option<mpsc::Receiver<()>>>>,
    thread: JoinHandle<Result<u64, String>>,
    tip: u32,
}

impl HeldScan {
    /// Starts the scan of a new block at height 12 with an output that is not the wallet's, and returns once the
    /// scan has committed the new chain tip.
    fn start(fixture: &mut LightCoinFixture) -> HeldScan {
        let block = foreign_block(fixture, 12, 0);
        Self::start_with(fixture, &[block], 12)
    }

    /// Starts the scan of `blocks` up to `tip`, and returns once the scan has committed the new chain tip.
    pub(super) fn start_with(
        fixture: &mut LightCoinFixture,
        blocks: &[zcash_compact::CompactBlock],
        tip: u32,
    ) -> HeldScan {
        fixture.history().insert_compact_blocks_for_test(blocks).unwrap();
        fixture.set_tip(u64::from(tip));

        let (tip_committed, wait_for_the_tip) = mpsc::channel();
        let (go_on, wait_to_go_on) = mpsc::channel();
        let (scan_done, done) = mpsc::channel();
        let coin = fixture.coin.clone();
        let thread = std::thread::spawn(move || {
            let mut held = false;
            let scanned = coin.scan_shielded_wallet_db_to_height(u64::from(tip), |scanned, target| {
                // The first report of a scan is made after its first commit and before the blocks.
                if scanned < target && !held {
                    held = true;
                    tip_committed.send(()).unwrap();
                    wait_to_go_on.recv().unwrap();
                }
            });
            scan_done.send(()).unwrap();
            scanned
        });
        wait_for_the_tip.recv().unwrap();
        HeldScan {
            go_on,
            done: Arc::new(parking_lot::Mutex::new(Some(done))),
            thread,
            tip,
        }
    }

    /// Lets the scan go on and waits until it has committed its blocks.
    pub(super) fn finish(self) {
        // The scan may have been let go already.
        let _ = self.go_on.send(());
        assert_eq!(
            self.thread.join().unwrap(),
            Ok(u64::from(self.tip)),
            "the scan completes"
        );
    }
}

/// Pays what one note covers while a real scan of one block stands between its two commits: the new chain tip
/// is committed, the block is not. The scan goes on when the payment makes a second build, which waits until the
/// scan is done. Returns the outcome and how many builds the payment made.
async fn pay_between_the_two_commits_of_a_scan(way: Way) -> Option<(Result<(), String>, usize)> {
    let mut fixture = wallet(1)?;
    let path = fixture.history().wallet_db_path().to_path_buf();
    let held = HeldScan::start(&mut fixture);

    let (go_on, done) = (held.go_on.clone(), held.done.clone());
    let hook_path = path.clone();
    on_next_build_attempt(&path, move || {
        on_next_build_attempt(&hook_path, move || {
            go_on.send(()).unwrap();
            if let Some(done) = done.lock().take() {
                done.recv().unwrap();
            }
        });
    });

    let builds_before = build_attempts(&path);
    let mut roots = checkpoint_roots(&fixture);
    let paid = pay(&fixture, way, ONE_NOTE_AMOUNT).await;
    let builds = build_attempts(&path) - builds_before;
    held.finish();
    roots.extend(checkpoint_roots(&fixture));
    if let Ok(tx) = &paid {
        assert_sound(&fixture, tx, &[first_note(&fixture)], &roots);
    }
    Some((paid.map(|_| ()), builds))
}

/// The scan has committed the new chain tip and not the blocks when the build starts; the blocks, with the
/// note the payment needs besides the older one, are committed after the heights are read.
async fn pay_when_a_needed_note_arrives(way: Way) -> Option<Result<(), String>> {
    let mut fixture = wallet(1)?;
    let blocks = [own_note_block(&fixture, 12), foreign_block(&fixture, 13, 0)];
    let scan = chain_grows(&mut fixture, &blocks, 13);
    first_commit_of_a_scan(&fixture, 13)();
    let notes = [first_note(&fixture), second_note(&fixture)];
    Some(pay_with_a_commit_after(&fixture, way, WalletDbStep::HeightsRead, &notes, scan).await)
}

/// One commit of `count` blocks, each with a checkpoint, after `step` of a build that spends two notes.
async fn pay_when_many_blocks_arrive(way: Way, step: WalletDbStep, count: u32) -> Option<Result<(), String>> {
    let mut fixture = wallet(2)?;
    let tip = NOTES_HEIGHT + count;
    let blocks: Vec<_> = (NOTES_HEIGHT + 1..=tip)
        .map(|height| foreign_block(&fixture, height, 0))
        .collect();
    let scan = chain_grows(&mut fixture, &blocks, tip);
    let notes = [first_note(&fixture), second_note(&fixture)];
    Some(pay_with_a_commit_after(&fixture, way, step, &notes, scan).await)
}

/// A rewind from height 14 to height 12, which is above both notes of the wallet, after `step` of a build that
/// spends them.
async fn pay_when_the_wallet_is_rewound(way: Way, step: WalletDbStep) -> Option<Result<(), String>> {
    let mut fixture = wallet(2)?;
    let blocks: Vec<_> = (12..=14).map(|height| foreign_block(&fixture, height, 0)).collect();
    chain_grows(&mut fixture, &blocks, 14)();
    let history = fixture.history().clone();
    let rewind = move || {
        assert_eq!(
            history.truncate_wallet_to_height_for_test(12),
            Ok(12),
            "the wallet is rewound"
        );
    };
    let notes = [first_note(&fixture), second_note(&fixture)];
    Some(pay_with_a_commit_after(&fixture, way, step, &notes, rewind).await)
}

/// The new chain tip is committed, and its block is not, after `step` of a build that spends two notes. The
/// scan of the block is finished after the payment.
async fn pay_when_only_the_tip_is_committed(way: Way, step: WalletDbStep) -> Option<Result<(), String>> {
    let mut fixture = wallet(2)?;
    let blocks = [foreign_block(&fixture, 12, 0)];
    let scan = chain_grows(&mut fixture, &blocks, 12);
    let first_commit = first_commit_of_a_scan(&fixture, 12);
    let notes = [first_note(&fixture), second_note(&fixture)];
    let paid = pay_with_a_commit_after(&fixture, way, step, &notes, first_commit).await;
    scan();
    Some(paid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_a_note_it_needs_is_committed_after_the_heights_are_read() {
    let Some(paid) = pay_when_a_needed_note_arrives(Way::Send).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_works_when_a_note_it_needs_is_committed_after_the_heights_are_read() {
    let Some(paid) = pay_when_a_needed_note_arrives(Way::Withdrawal).await else {
        return;
    };
    paid.expect("the withdrawal works");
}

/// The note that arrives is not needed, because the older one covers the amount: the older one is spent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_works_when_a_note_it_does_not_need_is_committed_after_the_heights_are_read() {
    for way in [Way::Send, Way::Withdrawal] {
        let Some(mut fixture) = wallet(1) else { return };
        let blocks = [own_note_block(&fixture, 12), foreign_block(&fixture, 13, 0)];
        let scan = chain_grows(&mut fixture, &blocks, 13);
        first_commit_of_a_scan(&fixture, 13)();
        let notes = [first_note(&fixture)];
        pay_with_a_commit_after(&fixture, way, WalletDbStep::HeightsRead, &notes, scan)
            .await
            .expect("the payment works");
    }
}

/// The send finds nothing to spend between the two commits of the scan, waits, and works once the scan has
/// committed its block: it is built twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_between_the_two_commits_of_a_scan() {
    let Some((paid, builds)) = pay_between_the_two_commits_of_a_scan(Way::Send).await else {
        return;
    };
    paid.expect("the send works");
    assert_eq!(builds, 2, "the send is built again once the scan is done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_works_between_the_two_commits_of_a_scan() {
    let Some((paid, builds)) = pay_between_the_two_commits_of_a_scan(Way::Withdrawal).await else {
        return;
    };
    paid.expect("the withdrawal works");
    assert_eq!(builds, 2, "the withdrawal is built again once the scan is done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_only_the_tip_is_committed_after_the_heights_are_read() {
    let Some(paid) = pay_when_only_the_tip_is_committed(Way::Send, WalletDbStep::HeightsRead).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_only_the_tip_is_committed_after_the_selection() {
    for step in &BUILD_STEPS[1..] {
        let Some(paid) = pay_when_only_the_tip_is_committed(Way::Send, *step).await else {
            return;
        };
        paid.expect("the send works");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_its_anchor_is_pruned_after_the_heights_are_read() {
    let step = WalletDbStep::HeightsRead;
    let Some(paid) = pay_when_many_blocks_arrive(Way::Send, step, KEPT_CHECKPOINTS).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_its_anchor_is_pruned_before_the_anchor_is_read() {
    let step = WalletDbStep::NotesSelected;
    let Some(paid) = pay_when_many_blocks_arrive(Way::Send, step, KEPT_CHECKPOINTS).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_its_anchor_is_pruned_before_the_paths_are_read() {
    let step = WalletDbStep::AnchorRead;
    let Some(paid) = pay_when_many_blocks_arrive(Way::Send, step, KEPT_CHECKPOINTS).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_its_anchor_is_pruned_between_two_paths() {
    let step = WalletDbStep::PathRead;
    let Some(paid) = pay_when_many_blocks_arrive(Way::Send, step, KEPT_CHECKPOINTS).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_works_when_its_anchor_is_pruned_before_the_anchor_is_read() {
    let step = WalletDbStep::NotesSelected;
    let Some(paid) = pay_when_many_blocks_arrive(Way::Withdrawal, step, KEPT_CHECKPOINTS).await else {
        return;
    };
    paid.expect("the withdrawal works");
}

/// One block fewer, and the checkpoint of the anchor is still kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_its_anchor_becomes_the_oldest_kept_checkpoint() {
    for step in BUILD_STEPS {
        let Some(paid) = pay_when_many_blocks_arrive(Way::Send, step, KEPT_CHECKPOINTS - 1).await else {
            return;
        };
        paid.expect("the send works");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_the_wallet_is_rewound_after_the_heights_are_read() {
    let Some(paid) = pay_when_the_wallet_is_rewound(Way::Send, WalletDbStep::HeightsRead).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_the_wallet_is_rewound_before_the_anchor_is_read() {
    let Some(paid) = pay_when_the_wallet_is_rewound(Way::Send, WalletDbStep::NotesSelected).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_the_wallet_is_rewound_before_the_paths_are_read() {
    let Some(paid) = pay_when_the_wallet_is_rewound(Way::Send, WalletDbStep::AnchorRead).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_the_wallet_is_rewound_between_two_paths() {
    let Some(paid) = pay_when_the_wallet_is_rewound(Way::Send, WalletDbStep::PathRead).await else {
        return;
    };
    paid.expect("the send works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_works_when_the_wallet_is_rewound_before_the_anchor_is_read() {
    let Some(paid) = pay_when_the_wallet_is_rewound(Way::Withdrawal, WalletDbStep::NotesSelected).await else {
        return;
    };
    paid.expect("the withdrawal works");
}

/// The wallet is rewound and scans other blocks up to the same height after the anchor is read: the checkpoint of
/// the anchor height then exists again, with another root. The build's paths lead to its anchor, and the send
/// works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_other_blocks_replace_the_anchor_before_the_paths_are_read() {
    let Some(mut fixture) = wallet(1) else { return };
    let blocks = [foreign_block(&fixture, 12, 0), foreign_block(&fixture, 13, 0)];
    chain_grows(&mut fixture, &blocks, 13)();
    let other_blocks = [foreign_block(&fixture, 12, 0x80), foreign_block(&fixture, 13, 0x80)];
    let coin = fixture.coin.clone();
    let reorganization = move || {
        let history = &coin.z_fields.shielded_history;
        assert_eq!(
            history.truncate_wallet_to_height_for_test(11),
            Ok(11),
            "the wallet is rewound"
        );
        history.insert_compact_blocks_for_test(&other_blocks).unwrap();
        assert_eq!(
            coin.scan_shielded_wallet_db_to_height(13, |_, _| {}),
            Ok(13),
            "the other blocks are scanned"
        );
    };
    let notes = [first_note(&fixture)];
    pay_with_a_commit_after(&fixture, Way::Send, WalletDbStep::AnchorRead, &notes, reorganization)
        .await
        .expect("the send works");
}

/// One block without a note of the wallet is scanned after every step of the build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_works_when_one_block_is_scanned_after_any_step() {
    for step in BUILD_STEPS {
        let Some(paid) = pay_when_many_blocks_arrive(Way::Send, step, 1).await else {
            return;
        };
        paid.expect("the send works");
    }
}

/// As the test above, for a withdrawal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_works_when_one_block_is_scanned_after_any_step() {
    for step in BUILD_STEPS {
        let Some(paid) = pay_when_many_blocks_arrive(Way::Withdrawal, step, 1).await else {
            return;
        };
        paid.expect("the withdrawal works");
    }
}

/// The required amount of a payment of `amount_sat` that pays the fixture's fee.
fn required(amount_sat: u64) -> BigDecimal { sat(amount_sat + FEE_SAT) }

/// The text of the still-scanning error of a payment of `amount_sat` from a wallet that found nothing to spend and
/// waited `waited_secs`.
fn still_scanning_text(amount_sat: u64, waited_secs: u64) -> String {
    format!(
        "Only {} ARRR was found spendable and at least {} is required; the wallet was still scanning new blocks, so \
         the spendable balance may be higher once the scan is done (waited {waited_secs} s)",
        sat(0),
        required(amount_sat)
    )
}

/// The still-scanning error of `error` with its fields checked for a payment of `amount_sat` from a wallet that
/// found nothing to spend; returns the time it names.
fn still_scanning_waited(error: &GenTxError, amount_sat: u64) -> u64 {
    match error {
        GenTxError::ShieldedWalletStillScanning {
            coin,
            available,
            required: needed,
            waited_secs,
        } => {
            assert_eq!(coin, "ARRR");
            assert_eq!(*available, sat(0), "nothing was found spendable");
            assert_eq!(*needed, required(amount_sat), "the amount required");
            assert_eq!(
                error.to_string(),
                still_scanning_text(amount_sat, *waited_secs),
                "the text of the error"
            );
            *waited_secs
        },
        other => panic!("the still-scanning error was expected, got {other:?}"),
    }
}

/// The budget of the repeat in the tests where the scan does not finish within it.
const SHORT_BUDGET: Duration = Duration::from_secs(1);

/// The fixture of [`wallet`] with one note, whose repeat of a build pauses 100 ms and ends after [`SHORT_BUDGET`].
fn wallet_with_a_short_budget() -> Option<LightCoinFixture> {
    let fixture = wallet(1)?;
    Some(with_busy_pacing(
        fixture,
        WALLET_DB_WAIT,
        Duration::from_millis(100),
        SHORT_BUDGET,
    ))
}

/// The scan stays between its two commits for longer than the budget of the repeat: the send ends with the
/// still-scanning error, which names what was found, the amount required and the time waited. Nothing was
/// broadcast or recorded, and the same send works once the scan is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_ends_with_the_still_scanning_error_when_the_scan_outlasts_the_budget() {
    let Some(mut fixture) = wallet_with_a_short_budget() else {
        return;
    };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let held = HeldScan::start(&mut fixture);

    let builds_before = build_attempts(&path);
    let err = fixture.send(ONE_NOTE_AMOUNT).await.expect_err("the send ends");
    assert!(build_attempts(&path) - builds_before > 1, "the build was repeated");
    let waited = match err.get_inner() {
        SendOutputsErr::GenTxError(error) => still_scanning_waited(error, ONE_NOTE_AMOUNT),
        other => panic!("the still-scanning error was expected, got {other:?}"),
    };
    assert!(waited >= SHORT_BUDGET.as_secs(), "the send waited the budget");
    assert_left_no_trace(&fixture, NOTE_VALUE);

    held.finish();
    let sent = fixture
        .send(ONE_NOTE_AMOUNT)
        .await
        .expect("the send works once the scan is done");
    assert_eq!(nullifiers(&sent), BTreeSet::from([first_note(&fixture)]));
}

/// As the test above, for a withdrawal: the request ends with the internal error that carries the text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_ends_with_the_still_scanning_error_when_the_scan_outlasts_the_budget() {
    let Some(mut fixture) = wallet_with_a_short_budget() else {
        return;
    };
    let held = HeldScan::start(&mut fixture);

    let err = fixture
        .coin
        .withdraw(withdraw_request(&fixture, ONE_NOTE_AMOUNT))
        .compat()
        .await
        .expect_err("the withdrawal ends");
    match err.get_inner() {
        WithdrawError::InternalError(text) => {
            let waited = text
                .rsplit("(waited ")
                .next()
                .and_then(|tail| tail.strip_suffix(" s)"))
                .and_then(|secs| secs.parse::<u64>().ok())
                .expect("the text names the time waited");
            assert!(waited >= SHORT_BUDGET.as_secs(), "the withdrawal waited the budget");
            assert_eq!(
                *text,
                still_scanning_text(ONE_NOTE_AMOUNT, waited),
                "the text of the error"
            );
        },
        other => panic!("an internal error was expected, got {other:?}"),
    }
    assert_left_no_trace(&fixture, NOTE_VALUE);

    held.finish();
    pay(&fixture, Way::Withdrawal, ONE_NOTE_AMOUNT)
        .await
        .expect("the withdrawal works once the scan is done");
}

/// A wallet that is not behind its tip and lacks the amount fails at once with the insufficient balance, in one
/// build, for a send and for a withdrawal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_shortfall_without_a_scan_fails_at_once() {
    for way in [Way::Send, Way::Withdrawal] {
        let Some(fixture) = wallet(1) else { return };
        let path = fixture.history().wallet_db_path().to_path_buf();
        let builds_before = build_attempts(&path);
        match way {
            Way::Send => {
                let err = fixture.send(TWO_NOTES_AMOUNT).await.expect_err("the send fails");
                match err.get_inner() {
                    SendOutputsErr::GenTxError(GenTxError::InsufficientBalance {
                        available,
                        required: needed,
                        ..
                    }) => {
                        assert_eq!(*available, sat(NOTE_VALUE), "the balance found");
                        assert_eq!(*needed, required(TWO_NOTES_AMOUNT), "the amount required");
                    },
                    other => panic!("the insufficient balance was expected, got {other:?}"),
                }
            },
            Way::Withdrawal => {
                let err = fixture
                    .coin
                    .withdraw(withdraw_request(&fixture, TWO_NOTES_AMOUNT))
                    .compat()
                    .await
                    .expect_err("the withdrawal fails");
                match err.get_inner() {
                    WithdrawError::NotSufficientBalance {
                        available,
                        required: needed,
                        ..
                    } => {
                        assert_eq!(*available, sat(NOTE_VALUE), "the balance found");
                        assert_eq!(*needed, required(TWO_NOTES_AMOUNT), "the amount required");
                    },
                    other => panic!("the insufficient balance was expected, got {other:?}"),
                }
            },
        }
        assert_eq!(build_attempts(&path) - builds_before, 1, "the build is not repeated");
        assert_left_no_trace(&fixture, NOTE_VALUE);
    }
}
