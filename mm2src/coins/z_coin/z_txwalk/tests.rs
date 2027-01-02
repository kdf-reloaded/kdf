//! T39.11.5B.1, the rows of step 3a (the block walk answers only with a spend that proves itself). Everything
//! runs against the scripted transport of `z_lightwalletd::tests` and a real compact-block database file: no
//! network.

use super::super::z_coin_wallet_db::tests::{empty_compact_block, empty_sapling_tree_bytes, test_db_dir, test_extfvk,
                                            test_params_with_zip212};
use super::super::z_coin_wallet_db::ZCoinShieldedHistory;
use super::super::z_lightwalletd::tests::{backend_over, info, FakeTransport, Script};
use super::super::z_lightwalletd::{EndpointError, RawTx, WalletBranchState, WalletBranchStore};
use super::super::z_tx_read::{extract_secret, txid_display};
use super::super::CheckPointBlockInfo;
use super::*;
use crate::eth::alloy_compat::transport::test_support::{captured_log_lines_of_this_thread, install_log_capture};
use kdf_crypto::dhash160;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use zcash_client_backend::proto::compact_formats::{CompactBlock as WireBlock, CompactTx as WireTx};
use zcash_protocol::consensus::BranchId;

const IRONWOOD_BRANCH: u32 = 0x37a5_165b;
/// The first height of the test chains.
const H0: u64 = 4_167_000;
const LOG: DetectionLog<'static> = DetectionLog {
    coin: "ARRR",
    polling: false,
};

// ---------------------------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------------------------

fn compact(len: usize) -> Vec<u8> {
    assert!(len < 0xfd);
    vec![len as u8]
}

/// A version-4 transaction with only transparent parts.
fn transparent_tx(inputs: &[([u8; 32], u32, Vec<u8>)], outputs: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0x8000_0004u32.to_le_bytes());
    b.extend_from_slice(&0x892F_2085u32.to_le_bytes());
    b.extend_from_slice(&compact(inputs.len()));
    for (txid, index, script) in inputs {
        b.extend_from_slice(txid);
        b.extend_from_slice(&index.to_le_bytes());
        b.extend_from_slice(&compact(script.len()));
        b.extend_from_slice(script);
        b.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
    }
    b.extend_from_slice(&compact(outputs.len()));
    for (value, script) in outputs {
        b.extend_from_slice(&value.to_le_bytes());
        b.extend_from_slice(&compact(script.len()));
        b.extend_from_slice(script);
    }
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&1_000_000u32.to_le_bytes());
    b.extend_from_slice(&0i64.to_le_bytes());
    b.extend_from_slice(&[0, 0, 0]);
    b
}

fn txid_of(bytes: &[u8]) -> [u8; 32] { *read_tx(bytes).unwrap().txid().as_ref() }

/// A transaction that has nothing to do with any HTLC, distinct per `n`.
fn filler(n: u32) -> Vec<u8> {
    let mut previous = [0x77u8; 32];
    previous[..4].copy_from_slice(&n.to_le_bytes());
    transparent_tx(&[(previous, 0, vec![0x51])], &[(1_000 + u64::from(n), vec![0x51])])
}

/// An HTLC whose redeem script carries the hash of `secret`, with its funding, a claim and a refund.
struct Htlc {
    secret: [u8; 32],
    htlc_hash: [u8; 20],
    script: Vec<u8>,
    funding: Vec<u8>,
    claim: Vec<u8>,
    refund: Vec<u8>,
}

impl Htlc {
    fn new(secret: [u8; 32]) -> Self {
        // OP_HASH160 <hash of the secret> OP_EQUALVERIFY, then bytes that stand in for the rest of the script.
        let mut redeem = vec![0xa9, 0x14];
        redeem.extend_from_slice(dhash160(&secret).as_slice());
        redeem.push(0x88);
        redeem.extend_from_slice(&[0x5a; 40]);
        let htlc_hash: [u8; 20] = dhash160(&redeem).as_slice().try_into().unwrap();
        let script = p2sh_script(&htlc_hash);
        let funding = transparent_tx(&[], &[(100_000 + u64::from(secret[0]), script.clone())]);
        let funding_id = txid_of(&funding);
        let mut claim_sig = vec![0x01, 0xaa, 0x20];
        claim_sig.extend_from_slice(&secret);
        claim_sig.push(0x00);
        claim_sig.push(redeem.len() as u8);
        claim_sig.extend_from_slice(&redeem);
        // A second, unrelated input first, so the matching input is not index 0.
        let claim = transparent_tx(&[([0x33; 32], 1, vec![0x51]), (funding_id, 0, claim_sig)], &[]);
        let mut refund_sig = vec![0x01, 0xaa, 0x51];
        refund_sig.push(redeem.len() as u8);
        refund_sig.extend_from_slice(&redeem);
        let refund = transparent_tx(&[(funding_id, 0, refund_sig)], &[(99_000, vec![0x51])]);
        Htlc {
            secret,
            htlc_hash,
            script,
            funding,
            claim,
            refund,
        }
    }

    fn output(&self) -> OutputRef {
        OutputRef {
            txid: txid_of(&self.funding),
            vout: 0,
            script_pubkey: self.script.clone(),
        }
    }
}

fn p2sh_script(hash: &[u8; 20]) -> Vec<u8> {
    let mut script = vec![0xa9, 0x14];
    script.extend_from_slice(hash);
    script.push(0x87);
    script
}

// ---------------------------------------------------------------------------------------------
// A scripted chain
// ---------------------------------------------------------------------------------------------

/// The chain the scripted endpoints serve: blocks `first..=last`, each listing the transactions of `txs`.
#[derive(Clone)]
struct Chain {
    first: u64,
    last: u64,
    txs: BTreeMap<u64, Vec<Vec<u8>>>,
    /// Blocks above this height belong to the other branch, whose hashes differ.
    fork: Option<u64>,
}

fn hash_of(branch: u8, height: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update([branch]);
    hasher.update(height.to_le_bytes());
    hasher.finalize().into()
}

impl Chain {
    /// `per_block` unrelated transactions in every block; `extra` are listed after them.
    fn new(first: u64, last: u64, per_block: usize, extra: &[(u64, Vec<u8>)]) -> Self {
        let mut txs: BTreeMap<u64, Vec<Vec<u8>>> = BTreeMap::new();
        let mut n = 0;
        for height in first..=last {
            let block = txs.entry(height).or_default();
            for _ in 0..per_block {
                block.push(filler(n));
                n += 1;
            }
        }
        for (height, tx) in extra {
            txs.entry(*height).or_default().push(tx.clone());
        }
        Chain {
            first,
            last,
            txs,
            fork: None,
        }
    }

    fn hash(&self, height: u64) -> [u8; 32] { hash_of(u8::from(self.fork.is_some_and(|fork| height > fork)), height) }

    /// The transaction identifiers listed at `height`, with the index each is listed under (they have gaps).
    fn listed(&self, height: u64) -> Vec<([u8; 32], u64)> {
        self.txs
            .get(&height)
            .map(|txs| {
                txs.iter()
                    .enumerate()
                    .map(|(i, tx)| (txid_of(tx), 3 * i as u64 + 1))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn listing(&self, height: u64) -> BlockListing {
        BlockListing {
            height,
            hash: self.hash(height).to_vec(),
            prev_hash: self.hash(height - 1).to_vec(),
            vtx: self
                .listed(height)
                .into_iter()
                .map(|(id, index)| (id.to_vec(), index))
                .collect(),
        }
    }

    fn compact_block(&self, height: u64, with_actions: bool) -> WireBlock {
        let listing = self.listing(height);
        WireBlock {
            height,
            hash: listing.hash,
            prev_hash: listing.prev_hash,
            vtx: listing
                .vtx
                .into_iter()
                .map(|(txid, index)| WireTx {
                    index,
                    txid,
                    ironwood_actions: if with_actions {
                        vec![Default::default()]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn script(&self) -> Script {
        let mut script = Script {
            info: Some(Ok(info(IRONWOOD_BRANCH, self.last))),
            tip_floor: Some(self.last),
            ..Script::default()
        };
        self.serve_into(&mut script);
        script
    }

    fn serve_into(&self, script: &mut Script) {
        for height in self.first..=self.last {
            script.blocks.insert(height, self.listing(height));
            for tx in self.txs.get(&height).into_iter().flatten() {
                script.transactions.insert(
                    txid_of(tx),
                    Ok(RawTx {
                        data: tx.clone(),
                        height: Some(height),
                    }),
                );
            }
        }
    }

    fn total_listed(&self) -> usize { self.txs.values().map(Vec::len).sum() }
}

struct Bound;
impl WalletBranchStore for Bound {
    fn state(&self) -> Result<WalletBranchState, String> {
        Ok(WalletBranchState {
            has_scanned_state: true,
            recorded: Some(IRONWOOD_BRANCH),
        })
    }

    fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
}

/// The scripted endpoints, a compact database file, and a backend over the endpoints.
struct Env {
    transport: Arc<FakeTransport>,
    backend: LightwalletdBackend,
    db: PathBuf,
}

const SERVERS: [&str; 2] = ["a", "b"];

impl Env {
    fn new(label: &str, chain: &Chain) -> Env {
        let dir = test_db_dir(label);
        let db = dir.join("compact.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE compactblocks (height INTEGER PRIMARY KEY, data BLOB NOT NULL);")
            .unwrap();
        let transport = Arc::new(FakeTransport::default());
        for server in SERVERS {
            transport.serve(server, chain.script());
        }
        Env {
            backend: Self::backend_of(&transport),
            transport,
            db,
        }
    }

    fn backend_of(transport: &Arc<FakeTransport>) -> LightwalletdBackend {
        let backend = backend_over(transport, &SERVERS);
        backend.bind_wallet(Arc::new(Bound));
        backend
    }

    /// The same compact database and the same endpoints, as after a restart: no memory of the last question.
    fn restarted(&self, chain: &Chain) -> Env {
        let transport = Arc::new(FakeTransport::default());
        for server in SERVERS {
            transport.serve(server, chain.script());
        }
        Env {
            backend: Self::backend_of(&transport),
            transport,
            db: self.db.clone(),
        }
    }

    fn put_cache(&self, chain: &Chain, first: u64, last: u64, with_actions: bool) {
        let conn = Connection::open(&self.db).unwrap();
        for height in first..=last {
            conn.execute(
                "INSERT OR REPLACE INTO compactblocks (height, data) VALUES (?1, ?2)",
                params![height as i64, chain.compact_block(height, with_actions).encode_to_vec()],
            )
            .unwrap();
        }
    }

    fn wallet(&self, synced: Option<(u64, u64)>) -> WalkWallet {
        WalkWallet {
            compact_db: self.db.clone(),
            synced,
        }
    }

    async fn walk(&self, htlc: &Htlc, from: u64, synced: Option<(u64, u64)>) -> Option<(ZTransaction, usize)> {
        self.walk_with(htlc, from, synced, limits()).await
    }

    async fn walk_with(
        &self,
        htlc: &Htlc,
        from: u64,
        synced: Option<(u64, u64)>,
        limits: WalkLimits,
    ) -> Option<(ZTransaction, usize)> {
        walk_for_claim(&self.backend, &self.wallet(synced), &htlc.output(), from, &LOG, limits).await
    }

    fn asked(&self, server: &str) -> Vec<[u8; 32]> {
        self.transport
            .asked_txids
            .lock()
            .iter()
            .filter(|(s, _)| s == server)
            .map(|(_, id)| *id)
            .collect()
    }

    fn ranges(&self, server: &str) -> Vec<(u64, u64)> {
        self.transport
            .block_ranges
            .lock()
            .iter()
            .filter(|(s, _, _)| s == server)
            .map(|(_, a, b)| (*a, *b))
            .collect()
    }

    /// (walk block rows, walk transaction rows) stored.
    fn stored(&self) -> (i64, i64) {
        let conn = Connection::open(&self.db).unwrap();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
                .unwrap_or(0)
        };
        (count("txwalk_blocks"), count("txwalk_txs"))
    }

    fn stored_hash(&self, height: u64) -> Option<Vec<u8>> {
        Connection::open(&self.db)
            .unwrap()
            .query_row(
                "SELECT hash FROM txwalk_blocks WHERE height = ?1",
                params![height as i64],
                |row| row.get(0),
            )
            .ok()
    }

    fn compact_rows(&self) -> Vec<(i64, Vec<u8>)> {
        let conn = Connection::open(&self.db).unwrap();
        let mut statement = conn
            .prepare("SELECT height, data FROM compactblocks ORDER BY height")
            .unwrap();
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        rows.map(Result::unwrap).collect()
    }
}

fn limits() -> WalkLimits {
    WalkLimits {
        db_busy: Duration::from_millis(100),
        ..WalkLimits::default()
    }
}

fn txid_bytes(tx: &ZTransaction) -> [u8; 32] { *tx.txid().as_ref() }

/// A chain of `blocks` blocks from `H0`, three unrelated transactions each, and `extra` listed after them.
fn small_chain(blocks: u64, extra: &[(u64, Vec<u8>)]) -> Chain { Chain::new(H0, H0 + blocks - 1, 3, extra) }

// ---------------------------------------------------------------------------------------------
// The walk
// ---------------------------------------------------------------------------------------------

/// W1: a self-proving claim listed in a cached block is found and returned; its secret is read by the callers'
/// path. No request is made beyond the `GetTransaction` reads.
#[tokio::test]
async fn w1_a_claim_listed_in_a_cached_block_is_found_and_reveals_its_secret() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(60, &[(H0 + 40, htlc.claim.clone())]);
    let env = Env::new("txwalk-w1", &chain);
    env.put_cache(&chain, H0, H0 + 59, false);

    let (tx, input_index) = env
        .walk(&htlc, H0, Some((H0, H0 + 59)))
        .await
        .expect("the claim proves itself");

    assert_eq!(txid_bytes(&tx), txid_of(&htlc.claim), "the answer is the claim");
    assert_eq!(input_index, 1, "the input that spends the HTLC output");
    assert_eq!(
        extract_secret(dhash160(&htlc.secret).as_slice(), &htlc.claim).unwrap(),
        htlc.secret.to_vec(),
        "the callers' path reads the secret"
    );
    assert!(
        env.ranges("a").is_empty() && env.ranges("b").is_empty(),
        "no block request is made"
    );
    assert_eq!(
        env.asked("a").len(),
        3 * 40 + 4,
        "every listed transaction up to the claim is read once, and nothing else"
    );
    assert!(env.asked("b").is_empty(), "one endpoint answered");
}

/// W2: a refund spend listed in a cached block gives no answer, and today's path is then asked. Later blocks are
/// not walked: an output is spent once.
#[tokio::test]
async fn w2_a_refund_spend_gives_no_answer_and_the_index_path_is_asked() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(60, &[(H0 + 20, htlc.refund.clone()), (H0 + 50, htlc.claim.clone())]);
    let env = Env::new("txwalk-w2", &chain);
    env.put_cache(&chain, H0, H0 + 59, false);

    let index_path_asked = AtomicBool::new(false);
    let answer = spend_walk_then(
        &env.backend,
        &env.wallet(Some((H0, H0 + 59))),
        &htlc.output(),
        H0,
        &LOG,
        limits(),
        || async {
            index_path_asked.store(true, Ordering::SeqCst);
            Ok(None)
        },
    )
    .await
    .unwrap();

    assert!(answer.is_none(), "a refund is no answer of the walk");
    assert!(
        index_path_asked.load(Ordering::SeqCst),
        "the address-index path is asked next"
    );
    assert!(
        !env.asked("a").contains(&txid_of(&htlc.claim)),
        "the walk does not look past the first spend"
    );
    assert!(env.asked("b").is_empty());
}

/// W3: a window with gaps in the transaction indexes and no spend gives no answer, and every listed transaction
/// was read and stored.
#[tokio::test]
async fn w3_a_window_with_index_gaps_and_no_spend_gives_no_answer_and_stores_every_transaction() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(30, &[]);
    let env = Env::new("txwalk-w3", &chain);
    env.put_cache(&chain, H0, H0 + 29, false);

    assert!(env.walk(&htlc, H0, Some((H0, H0 + 29))).await.is_none());

    assert_eq!(env.asked("a").len(), chain.total_listed());
    assert!(
        env.asked("b").is_empty(),
        "a walked window is the endpoint's answer: the next endpoint is not asked"
    );
    assert_eq!(env.stored(), (30, chain.total_listed() as i64));
}

// ---------------------------------------------------------------------------------------------
// Failures and blocks outside the cache
// ---------------------------------------------------------------------------------------------

/// W4: a failed, mismatching or undecodable transaction read leaves the endpoint undetermined. The next endpoint
/// continues, reusing the rows already stored, and finds the claim.
#[tokio::test]
async fn w4_a_bad_transaction_read_leaves_the_endpoint_undetermined_and_the_next_one_continues() {
    let failures: [(&str, Result<RawTx, EndpointError>); 3] = [
        (
            "a failed request",
            Err(EndpointError::Service("502 Bad Gateway".to_owned())),
        ),
        (
            "a mismatching identifier",
            Ok(RawTx {
                data: filler(900_000),
                height: Some(H0),
            }),
        ),
        (
            "an undecodable transaction",
            Ok(RawTx {
                data: vec![1, 2, 3],
                height: Some(H0),
            }),
        ),
    ];
    for (what, failure) in failures {
        let htlc = Htlc::new([9; 32]);
        let chain = small_chain(30, &[(H0 + 25, htlc.claim.clone())]);
        let env = Env::new("txwalk-w4", &chain);
        env.put_cache(&chain, H0, H0 + 29, false);
        // Endpoint a fails on the first transaction of block 10.
        let broken = chain.listed(H0 + 10)[0].0;
        env.transport
            .scripts
            .lock()
            .get_mut("a")
            .unwrap()
            .transactions
            .insert(broken, failure);

        let found = env.walk(&htlc, H0, Some((H0, H0 + 29))).await;

        assert!(found.is_some(), "{what}: the next endpoint finds the claim");
        let read_by_a: Vec<[u8; 32]> = env.asked("a");
        assert_eq!(
            read_by_a.last(),
            Some(&broken),
            "{what}: endpoint a stopped at the bad read"
        );
        let asked_by_b = env.asked("b");
        assert!(
            !asked_by_b
                .iter()
                .any(|id| read_by_a[..read_by_a.len() - 1].contains(id)),
            "{what}: endpoint b reuses the rows endpoint a stored"
        );
        assert!(
            asked_by_b.contains(&broken),
            "{what}: endpoint b reads the transaction a could not"
        );
    }
}

/// W5: blocks fetched outside the cache that do not link (a broken previous hash, a missing height, or a top
/// block that does not link to the lowest cached block) are not used, and nothing of them is stored.
#[tokio::test]
async fn w5_fetched_blocks_that_do_not_link_are_not_used_and_nothing_of_them_is_stored() {
    let htlc = Htlc::new([9; 32]);
    let synced = (H0 + 40, H0 + 59);
    // Cases: what is broken in the fetched blocks below the cache.
    for case in [
        "a broken previous hash",
        "a missing height",
        "a top block that does not link to the cache",
    ] {
        let chain = small_chain(60, &[(H0 + 10, htlc.claim.clone())]);
        let env = Env::new("txwalk-w5", &chain);
        env.put_cache(&chain, synced.0, synced.1, false);
        for server in SERVERS {
            let mut scripts = env.transport.scripts.lock();
            let script = scripts.get_mut(server).unwrap();
            match case {
                "a broken previous hash" => script.blocks.get_mut(&(H0 + 20)).unwrap().prev_hash = vec![0xee; 32],
                "a missing height" => {
                    script.blocks.remove(&(H0 + 20));
                },
                _ => script.blocks.get_mut(&(H0 + 39)).unwrap().hash = vec![0xdd; 32],
            }
        }

        assert!(
            env.walk(&htlc, H0, Some(synced)).await.is_none(),
            "{case}: the claim is not found"
        );

        let (blocks, _) = env.stored();
        assert_eq!(blocks, 20, "{case}: only the 20 cached blocks are stored");
        for height in H0..H0 + 40 {
            assert!(
                env.stored_hash(height).is_none(),
                "{case}: nothing of height {height} is stored"
            );
        }
        assert!(
            !env.asked("a").contains(&txid_of(&htlc.claim)),
            "{case}: the transactions of unchecked blocks are not read"
        );
    }
}

/// A fetched block whose transaction indexes do not strictly increase fails its check: the blocks are not used
/// and nothing of them is stored.
#[tokio::test]
async fn a_fetched_block_whose_transaction_indexes_do_not_increase_is_not_used() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(30, &[(H0 + 25, htlc.claim.clone())]);
    let env = Env::new("txwalk-index-order", &chain);
    for server in SERVERS {
        let mut scripts = env.transport.scripts.lock();
        let listing = scripts.get_mut(server).unwrap().blocks.get_mut(&(H0 + 10)).unwrap();
        listing.vtx[1].1 = listing.vtx[0].1;
    }

    assert!(
        env.walk(&htlc, H0, None).await.is_none(),
        "the claim is not found over an unchecked block"
    );

    assert_eq!(env.stored(), (0, 0), "nothing of the window is stored");
    assert!(env.asked("a").is_empty(), "no transaction of the window is read");
}

/// W6: a recovery of a swap older than the cache walks the fetched range and finds a claim there, with one
/// request per 1,000 blocks.
#[tokio::test]
async fn w6_a_recovery_older_than_the_cache_walks_the_fetched_range_in_requests_of_a_thousand_blocks() {
    let htlc = Htlc::new([9; 32]);
    let chain = Chain::new(H0, H0 + 1_800, 0, &[(H0 + 1_300, htlc.claim.clone())]);
    let env = Env::new("txwalk-w6", &chain);
    // The wallet scanned only the last 300 heights before the tip.
    let synced = (H0 + 1_500, H0 + 1_800);
    env.put_cache(&chain, synced.0, synced.1, false);

    let found = env.walk(&htlc, H0, Some(synced)).await;

    assert!(found.is_some(), "the claim sits in the fetched range");
    assert_eq!(
        env.ranges("a"),
        vec![(H0, H0 + 999), (H0 + 1_000, H0 + 1_499)],
        "one request per 1,000 blocks, and none for the cached heights"
    );
}

// ---------------------------------------------------------------------------------------------
// Bounds, the cache and reorganizations
// ---------------------------------------------------------------------------------------------

/// W7: the request bound stops a walk with no answer; the next call resumes from the stored rows and finds the
/// claim with fewer requests than a walk from scratch needs.
#[tokio::test]
async fn w7_the_request_bound_stops_a_walk_and_the_next_call_resumes_from_the_stored_rows() {
    let htlc = Htlc::new([9; 32]);
    let chain = Chain::new(H0, H0 + 19, 1, &[]);
    let mut chain = chain;
    chain.txs.get_mut(&(H0 + 9)).unwrap().push(htlc.claim.clone());
    chain.txs.get_mut(&(H0 + 9)).unwrap().swap(0, 1); // the claim is the first transaction of block 10
    let env = Env::new("txwalk-w7", &chain);
    env.put_cache(&chain, H0, H0 + 19, false);
    let bounded = WalkLimits {
        requests: 5,
        ..limits()
    };

    assert!(env.walk_with(&htlc, H0, Some((H0, H0 + 19)), bounded).await.is_none());
    assert_eq!(env.asked("a").len(), 5, "the bound stops the walk after five requests");
    assert!(
        env.asked("b").is_empty(),
        "a bound reached is not an endpoint failing: no other endpoint continues"
    );
    assert_eq!(env.stored().0, 5, "the five blocks read are stored");

    assert!(env.walk_with(&htlc, H0, Some((H0, H0 + 19)), bounded).await.is_some());
    // Blocks 1 to 5 are stored; 6 to 9 hold one transaction each, block 10 lists the claim first.
    assert_eq!(
        env.asked("a").len(),
        5 + 5,
        "the second call reads only what the first did not"
    );
}

/// W8: a restart (a new walk over the same compact database file) reuses the stored rows: no `GetTransaction` is
/// made for rows that match nothing.
#[tokio::test]
async fn w8_a_restart_reuses_the_stored_rows_and_reads_nothing_again() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(20, &[]);
    let env = Env::new("txwalk-w8", &chain);
    env.put_cache(&chain, H0, H0 + 19, false);
    assert!(env.walk(&htlc, H0, Some((H0, H0 + 19))).await.is_none());
    assert_eq!(env.asked("a").len(), chain.total_listed());

    let restarted = env.restarted(&chain);
    assert!(restarted.walk(&htlc, H0, Some((H0, H0 + 19))).await.is_none());

    assert!(
        restarted.asked("a").is_empty() && restarted.asked("b").is_empty(),
        "nothing is read again"
    );
    assert!(restarted.ranges("a").is_empty());
}

/// W8b: after a restart, a stored row that spends the watched output is fetched again, one `GetTransaction`,
/// and answers with the claim. A failed refetch gives no answer from that endpoint, and a second endpoint's
/// refetch answers.
#[tokio::test]
async fn w8b_a_stored_row_that_spends_the_output_is_fetched_again_before_it_answers() {
    let htlc = Htlc::new([9; 32]);
    let decoy = Htlc::new([4; 32]);
    let chain = small_chain(20, &[(H0 + 12, htlc.claim.clone())]);
    let env = Env::new("txwalk-w8b", &chain);
    env.put_cache(&chain, H0, H0 + 19, false);
    // A question about another output walks the whole window and stores the claim's row as it goes.
    assert!(env.walk(&decoy, H0, Some((H0, H0 + 19))).await.is_none());
    assert_eq!(env.stored(), (20, chain.total_listed() as i64));

    let restarted = env.restarted(&chain);
    let (tx, input_index) = restarted
        .walk(&htlc, H0, Some((H0, H0 + 19)))
        .await
        .expect("the stored row answers");
    assert_eq!((txid_bytes(&tx), input_index), (txid_of(&htlc.claim), 1));
    assert_eq!(
        restarted.asked("a"),
        vec![txid_of(&htlc.claim)],
        "one GetTransaction, for the claim"
    );

    // The refetch fails on the first endpoint: it gives no answer, and the second endpoint's refetch does.
    let failing = env.restarted(&chain);
    failing
        .transport
        .scripts
        .lock()
        .get_mut("a")
        .unwrap()
        .transactions
        .insert(
            txid_of(&htlc.claim),
            Err(EndpointError::Service("502 Bad Gateway".to_owned())),
        );
    assert!(failing.walk(&htlc, H0, Some((H0, H0 + 19))).await.is_some());
    assert_eq!(failing.asked("a"), vec![txid_of(&htlc.claim)]);
    assert_eq!(failing.asked("b"), vec![txid_of(&htlc.claim)]);
}

/// W9: the walk rows go with the blocks. `delete_cached_blocks_above` (reached through the reset an activation
/// makes, which deletes the top window of the cache) removes the walk rows above the height and the next poll
/// walks the new blocks; a discard of the compact database removes all walk rows.
#[tokio::test]
async fn w9_the_walk_rows_go_with_the_compact_blocks() {
    let checkpoint = CheckPointBlockInfo {
        height: 42,
        hash: rpc::v1::types::H256([9u8; 32]),
        time: 1234,
        sapling_tree: empty_sapling_tree_bytes().into(),
    };
    let history = ZCoinShieldedHistory::open_or_create(
        "ARRR",
        test_db_dir("txwalk-w9"),
        test_params_with_zip212(),
        &test_extfvk(8),
        Some(&checkpoint),
    )
    .unwrap();
    let blocks: Vec<_> = (43..=300u64).map(|h| empty_compact_block(h, 1, 1)).collect();
    history.insert_compact_blocks_for_test(&blocks).unwrap();
    let db = WalkDb {
        path: history.compact_blocks_path().to_path_buf(),
        busy: Duration::from_millis(100),
    };
    for height in 43..=300u64 {
        let block = Listing {
            height,
            hash: [1; 32],
            prev_hash: [1; 32],
            vtx: Vec::new(),
        };
        db.store_block(&block, &[]).unwrap();
    }
    let heights = || -> Vec<i64> {
        let conn = Connection::open(history.compact_blocks_path()).unwrap();
        let mut statement = conn
            .prepare("SELECT height FROM txwalk_blocks ORDER BY height")
            .unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    assert_eq!(heights().len(), 258);

    // The reset deletes the compact blocks above the top window (99 blocks) of the cache, and the walk rows with them.
    assert!(
        history.apply_activation_start_for_test(10_000, Some(50), 0).unwrap(),
        "the wallet was reset"
    );
    assert_eq!(
        heights(),
        (43..=201).collect::<Vec<i64>>(),
        "the walk rows above the window are gone"
    );

    // A discard of the compact database takes every walk row with it.
    history.rebuild_wallet_at_empty_anchor_for_test(42, [3; 32]).unwrap();
    let conn = Connection::open(history.compact_blocks_path()).unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'txwalk%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "a discarded compact database holds no walk tables");
}

/// W9, the poll: after the walk rows above a height are deleted, the next poll walks the new blocks.
#[tokio::test]
async fn w9_the_next_poll_walks_the_blocks_whose_rows_were_deleted() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(40, &[]);
    let env = Env::new("txwalk-w9-poll", &chain);
    assert!(env.walk(&htlc, H0, None).await.is_none());
    assert_eq!(env.stored().0, 40);

    delete_walk_rows_above(&Connection::open(&env.db).unwrap(), H0 + 29).unwrap();
    assert_eq!(env.stored().0, 30);
    let restarted = env.restarted(&chain);
    assert!(restarted.walk(&htlc, H0, None).await.is_none());

    assert_eq!(restarted.stored().0, 40);
    assert_eq!(
        restarted.asked("a").len(),
        10 * 3,
        "only the deleted blocks are read again"
    );
}

/// The wallet accepts a compact database that holds the walk tables when it is opened again.
#[tokio::test]
async fn the_wallet_reopens_a_compact_database_that_holds_the_walk_tables() {
    let dir = test_db_dir("txwalk-reopen");
    let history =
        ZCoinShieldedHistory::open_or_create("ARRR", dir.clone(), test_params_with_zip212(), &test_extfvk(7), None)
            .unwrap();
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(5, &[]);
    let transport = Arc::new(FakeTransport::default());
    for server in SERVERS {
        transport.serve(server, chain.script());
    }
    let env = Env {
        backend: Env::backend_of(&transport),
        transport,
        db: history.compact_blocks_path().to_path_buf(),
    };
    assert!(env.walk(&htlc, H0, None).await.is_none());
    assert_eq!(env.stored().0, 5, "the walk tables hold rows");
    drop(history);

    ZCoinShieldedHistory::open_or_create("ARRR", dir, test_params_with_zip212(), &test_extfvk(7), None)
        .expect("the compact database with the walk tables is recognized");
}

/// W10: a fetched-outside block that no longer links drops its rows above the fork, and the new blocks are walked.
/// A break deeper than the reorganization depth drops the window's fetched rows, and the window is walked again.
#[tokio::test]
async fn w10_a_fetched_block_that_no_longer_links_drops_its_rows_above_the_fork() {
    let htlc = Htlc::new([9; 32]);
    for (blocks, fork_at) in [(60u64, 50u64), (150, 10)] {
        let old = Chain::new(H0, H0 + blocks - 1, 1, &[]);
        let env = Env::new("txwalk-w10", &old);
        assert!(env.walk(&htlc, H0, None).await.is_none());
        assert_eq!(env.stored().0, blocks as i64);
        let old_hash_at = |h: u64| hash_of(0, h).to_vec();
        assert_eq!(env.stored_hash(H0 + blocks - 1), Some(old_hash_at(H0 + blocks - 1)));

        // The chain reorganizes above `fork_at`; the claim is mined in the new branch, near its top.
        let mut new = Chain::new(H0, H0 + blocks - 1, 1, &[(H0 + blocks - 2, htlc.claim.clone())]);
        new.fork = Some(H0 + fork_at);
        for height in H0..=H0 + fork_at {
            new.txs.insert(height, old.txs[&height].clone());
        }
        let restarted = env.restarted(&new);

        let found = restarted.walk(&htlc, H0, None).await;

        assert!(
            found.is_some(),
            "{blocks} blocks: the new blocks are walked and the claim found"
        );
        assert_eq!(
            restarted.stored_hash(H0 + blocks - 3),
            Some(new.hash(H0 + blocks - 3).to_vec())
        );
        assert_eq!(
            restarted.stored_hash(H0 + fork_at),
            Some(old_hash_at(H0 + fork_at)),
            "the common part is kept"
        );
        let read: Vec<[u8; 32]> = restarted.asked("a");
        if fork_at > 20 {
            assert!(
                !read.iter().any(|id| old.txs[&H0].iter().any(|tx| txid_of(tx) == *id)),
                "{blocks} blocks: the blocks below the fork are not read again"
            );
        }
        let reread_above_fork = (fork_at + 1..=blocks - 2).all(|h| {
            let id = txid_of(&new.txs[&(H0 + h)][0]);
            read.contains(&id)
        });
        assert!(
            reread_above_fork,
            "{blocks} blocks: every new block above the fork is read"
        );
    }
}

/// W11: a claim that pays only Ironwood outputs (listed with actions and no Sapling parts) is found, both when it
/// is listed by the wallet's cache and when an endpoint lists it.
#[tokio::test]
async fn w11_a_claim_listed_with_ironwood_actions_only_is_found() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(30, &[(H0 + 20, htlc.claim.clone())]);
    let env = Env::new("txwalk-w11", &chain);
    env.put_cache(&chain, H0, H0 + 29, true);
    assert!(
        env.walk(&htlc, H0, Some((H0, H0 + 29))).await.is_some(),
        "listed by the cache"
    );

    let fetched = Env::new("txwalk-w11-fetched", &chain);
    assert!(fetched.walk(&htlc, H0, None).await.is_some(), "listed by an endpoint");
}

/// W12: the Zcash reader reads the fixture (version 6: transparent inputs, no transparent output, only Ironwood
/// actions), re-serializes it byte for byte, and computes the chain's identifier.
#[test]
fn w12_the_reader_reads_a_version_6_transaction_with_transparent_inputs_and_only_ironwood_actions() {
    let hex_text = include_str!("../test-fixtures/arrr-ironwood-only-tinputs-1c29e170.hex");
    let bytes = hex::decode(hex_text.trim()).unwrap();
    assert_eq!(bytes.len(), 10_493);
    let tx = read_tx(&bytes).unwrap();

    assert_eq!(tx.version(), zcash_primitives::transaction::TxVersion::V6);
    assert_eq!(tx.consensus_branch_id(), BranchId::Nu6_3);
    let transparent = tx.transparent_bundle().expect("a transparent bundle");
    assert_eq!(transparent.vin.len(), 9);
    assert!(transparent.vout.is_empty());
    assert!(tx.sapling_bundle().is_none());
    assert!(!tx.ironwood_bundle().expect("an Ironwood bundle").actions().is_empty());
    let mut again = Vec::new();
    tx.write(&mut again).unwrap();
    assert_eq!(again, bytes, "the transaction re-serializes byte for byte");
    assert_eq!(
        hex::encode(txid_display(&tx).0),
        "1c29e1704882fd2acf8db4d726f6d8f438d3639c481e3f0148ecc9ef231e21a2"
    );
}

/// W13: the polls of a spend wait find a claim mined in a block that arrives after the first poll, and each later
/// poll reads only the new block.
#[tokio::test]
async fn w13_a_later_poll_reads_only_the_new_block() {
    let htlc = Htlc::new([9; 32]);
    let before = small_chain(40, &[]);
    let env = Env::new("txwalk-w13", &before);
    assert!(env.walk(&htlc, H0, None).await.is_none());
    assert_eq!(env.ranges("a"), vec![(H0, H0 + 39)]);
    let read_first = env.asked("a").len();

    // A block arrives with the claim.
    let after = Chain::new(H0, H0 + 40, 3, &[(H0 + 40, htlc.claim.clone())]);
    for server in SERVERS {
        after.serve_into(env.transport.scripts.lock().get_mut(server).unwrap());
        env.transport.scripts.lock().get_mut(server).unwrap().tip_floor = Some(H0 + 40);
    }
    let found = env.walk(&htlc, H0, None).await;

    assert!(found.is_some(), "the poll finds the claim");
    assert_eq!(
        env.ranges("a").last(),
        Some(&(H0 + 39, H0 + 40)),
        "only the top stored block and the new one"
    );
    assert_eq!(
        env.asked("a").len() - read_first,
        3 + 1,
        "the new block's transactions are read, no others"
    );
}

// ---------------------------------------------------------------------------------------------
// Cache range and bounds
// ---------------------------------------------------------------------------------------------

/// W14: a cached row above the wallet's scanned height, or below its birthday, is not used: that height is
/// fetched. Stored rows of the walk's own that belong to a different block are replaced. The walk never writes or
/// replaces the wallet's `compactblocks` rows.
#[tokio::test]
async fn w14_cached_rows_outside_the_synced_range_are_not_used_and_the_wallets_rows_are_not_touched() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(200, &[(H0 + 150, htlc.claim.clone())]);
    let env = Env::new("txwalk-w14", &chain);
    // The cache holds rows below the birthday and above the scanned height; they are of another branch, and
    // list transactions no endpoint serves.
    let mut other = chain.clone();
    other.fork = Some(H0 - 1);
    other.txs = other
        .txs
        .iter()
        .map(|(h, txs)| (*h, txs.iter().map(|_| filler(5_000_000 + *h as u32)).collect()))
        .collect();
    env.put_cache(&other, H0, H0 + 199, false);
    env.put_cache(&chain, H0 + 40, H0 + 99, false);
    let wallet_rows = env.compact_rows();
    // A stored row of the walk's own for a fetched height, of a different block.
    {
        let conn = env.wallet(None).compact_db;
        let conn = Connection::open(conn).unwrap();
        conn.execute_batch(WALK_CACHE_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO txwalk_blocks (height, hash, prev_hash) VALUES (?1, ?2, ?3)",
            params![(H0 + 120) as i64, vec![0xabu8; 32], vec![0xcdu8; 32]],
        )
        .unwrap();
    }

    let found = env.walk(&htlc, H0, Some((H0 + 40, H0 + 99))).await;

    assert!(
        found.is_some(),
        "the claim sits above the scanned height and is fetched"
    );
    assert_eq!(
        env.ranges("a"),
        vec![(H0, H0 + 39), (H0 + 100, H0 + 199)],
        "the heights outside the synced range are fetched"
    );
    assert_eq!(
        env.compact_rows(),
        wallet_rows,
        "the wallet's compactblocks rows are untouched"
    );
    assert_eq!(
        env.stored_hash(H0 + 120),
        Some(chain.hash(H0 + 120).to_vec()),
        "the stale row is replaced"
    );
    let decoys: Vec<[u8; 32]> = other.txs.values().flatten().map(|tx| txid_of(tx)).collect();
    assert!(
        !env.asked("a").iter().any(|id| decoys.contains(id)),
        "no transaction of an unused cached row is read"
    );
}

/// W15: two endpoints that each fail slowly stop at the one question bound in total.
#[tokio::test]
async fn w15_two_slow_failing_endpoints_stop_at_one_bound_for_the_question() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(10, &[]);
    let env = Env::new("txwalk-w15", &chain);
    env.put_cache(&chain, H0, H0 + 9, false);
    for server in SERVERS {
        let mut scripts = env.transport.scripts.lock();
        let script = scripts.get_mut(server).unwrap();
        script.transactions.clear();
        script.transaction = Some(Err(EndpointError::Service("502 Bad Gateway".to_owned())));
        script.walk_delay = Some(Duration::from_millis(400));
    }
    let bounded = WalkLimits {
        time: Duration::from_millis(600),
        ..limits()
    };

    let started = Instant::now();
    assert!(env.walk_with(&htlc, H0, Some((H0, H0 + 9)), bounded).await.is_none());

    // Two endpoints that each took their own 600 ms would take 800 ms here.
    assert!(
        started.elapsed() < Duration::from_millis(750),
        "the bound is for the question, not per endpoint"
    );
    assert_eq!(env.asked("a").len(), 1, "the first endpoint fails on its first read");
    assert!(
        env.asked("b").len() <= 1,
        "the second endpoint is cut off by the question's bound"
    );
}

/// W16: a store into a compact database file that is missing or locked is logged, and the question still answers.
/// No file is created.
#[tokio::test]
async fn w16_a_missing_or_locked_compact_database_is_logged_and_the_question_still_answers() {
    let capturing = install_log_capture();
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(20, &[(H0 + 15, htlc.claim.clone())]);

    // Missing: the walk fetches every height, stores nothing and creates no file.
    let env = Env::new("txwalk-w16-missing", &chain);
    std::fs::remove_file(&env.db).unwrap();
    assert!(
        env.walk(&htlc, H0, None).await.is_some(),
        "the question answers without the file"
    );
    assert!(!env.db.exists(), "the walk creates no compact database");

    // Locked: another connection holds the file exclusively.
    let env = Env::new("txwalk-w16-locked", &chain);
    let holder = Connection::open(&env.db).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    assert!(
        env.walk(&htlc, H0, None).await.is_some(),
        "the question answers while the file is locked"
    );
    holder.execute_batch("ROLLBACK;").unwrap();

    if capturing {
        let lines = captured_log_lines_of_this_thread().join("\n");
        assert!(
            lines.contains("the compact database cannot be opened"),
            "the missing file is logged"
        );
        assert!(lines.contains("database is locked"), "the locked file is logged");
    }
}

/// The walk is asked for a spend only of a pay-to-script-hash output, and gives no answer otherwise.
#[tokio::test]
async fn an_output_that_is_not_pay_to_script_hash_gets_no_walk() {
    let htlc = Htlc::new([9; 32]);
    let chain = small_chain(5, &[]);
    let env = Env::new("txwalk-p2pkh", &chain);
    let mut output = htlc.output();
    output.script_pubkey = vec![0x76, 0xa9];

    let found = walk_for_claim(&env.backend, &env.wallet(None), &output, H0, &LOG, limits()).await;

    assert!(found.is_none());
    assert!(env.transport.block_ranges.lock().is_empty());
}
