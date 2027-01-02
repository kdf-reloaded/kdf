//! The block walk of the ARRR spend questions (CRD ch.39 R39.11.5B, step 3a of the transaction-walk plan).
//!
//! Before the address-index path, the two spend questions (the one-shot search of R39.11.22 and the polls of
//! R39.11.21) walk the swap's block range over compact blocks, read every listed transaction with
//! `GetTransaction` and match it against the HTLC output (R39.11.5B.2 to R39.11.5B.4). The walk answers only
//! with a spend that proves itself: a claim whose secret hashes to the hash in the redeem script (CRD ch.51
//! R100), which no endpoint can be wrong about. Every other outcome is no answer, and the caller goes on to the
//! address index exactly as before: no spend found, a refund spend, a bound reached, a failed read or a failed
//! block check. The walk never answers "not spent"; that is step 3b.
//!
//! Every transaction read is kept in the walk cache (R39.11.5B.9), two tables in the compact-block database
//! file, so a later question, a restart and step 3b reuse it. The cache holds no transaction bytes: a stored
//! row that spends the watched output is fetched again before it answers.

use super::z_coin_wallet_db::ZCOIN_REORG_REWIND_DEPTH;
use super::z_lightwalletd::{p2sh_hash_of, spend_proves_itself, BlockListing, DetectionLog, LightwalletdBackend,
                            OutputRef};
use super::z_tx_read::read_tx;
use common::log;
use db_common::sqlite::rusqlite::{params, Connection, OpenFlags};
use prost_14::Message as _;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zcash_client_backend::proto::compact_formats::CompactBlock;
use zcash_primitives::transaction::Transaction as ZTransaction;

/// The most requests one question makes over all its endpoints together (R39.11.5B.10, narrowed to one bound per
/// question).
const WALK_MAX_REQUESTS: u32 = 1_024;
/// The longest one question's walk runs over all its endpoints together (R39.11.5B.10).
const WALK_MAX_TIME: Duration = Duration::from_secs(120);
/// How long a read or a write of the compact database waits for a lock held by another connection.
const WALK_DB_BUSY_WAIT: Duration = Duration::from_secs(5);
/// The most blocks one `GetBlockRange` request asks for (R39.11.5B.2).
const BLOCKS_PER_REQUEST: u64 = 1_000;
/// How many cached compact blocks are read and walked at a time.
const CACHE_CHUNK: u64 = 500;

/// R39.11.5B.9: the walk cache, two tables in the compact-block database file.
/// - `txwalk_blocks`: the block's hash and previous hash, by height. A block's row is written together with its
///   transactions' rows, and only once every listed transaction of the block is read.
/// - `txwalk_txs`: per listed transaction (height, index in the block), its identifier, and either NULL ("nothing
///   transparent") or the previous outputs its transparent inputs spend (`spends`: 36 bytes each, the
///   identifier in internal byte order and the output number, little endian, in input order) together with its
///   pay-to-script-hash outputs (`p2sh`: 4 bytes of output number, then the 20-byte script hash).
///
/// The wallet's schema check accepts a compact database with or without these tables.
pub(crate) const WALK_CACHE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS txwalk_blocks (
    height INTEGER PRIMARY KEY,
    hash BLOB NOT NULL,
    prev_hash BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS txwalk_txs (
    height INTEGER NOT NULL,
    idx INTEGER NOT NULL,
    txid BLOB NOT NULL,
    spends BLOB,
    p2sh BLOB,
    PRIMARY KEY (height, idx)
);
";

/// Deletes the walk rows above `height` from `conn`, the compact database's own connection; the walk rows go with
/// the blocks they describe (R39.11.5B.9). A database without the walk tables has nothing to delete.
pub(crate) fn delete_walk_rows_above(conn: &Connection, height: u64) -> Result<(), String> {
    delete_walk_rows_between(conn, height.saturating_add(1), u64::MAX)
}

fn delete_walk_rows_between(conn: &Connection, first: u64, last: u64) -> Result<(), String> {
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ('txwalk_blocks', 'txwalk_txs')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if tables == 0 {
        return Ok(());
    }
    let (first, last) = (db_height(first), db_height(last));
    for table in ["txwalk_txs", "txwalk_blocks"] {
        conn.execute(
            &format!("DELETE FROM {} WHERE height >= ?1 AND height <= ?2", table),
            params![first, last],
        )
        .map_err(|e| format!("Failed to clear the walk rows of {}: {}", table, e))?;
    }
    Ok(())
}

fn db_height(height: u64) -> i64 { i64::try_from(height).unwrap_or(i64::MAX) }

/// What the walk needs to know of the wallet, read once at the start of a question (R39.11.5B.2).
#[derive(Clone, Debug)]
pub(crate) struct WalkWallet {
    /// The compact-block database file, the wallet's and the walk cache's.
    pub(crate) compact_db: PathBuf,
    /// The heights the wallet scanned, from its birthday to its scanned height. Only inside them are the cached
    /// compact blocks used; every other height is fetched.
    pub(crate) synced: Option<(u64, u64)>,
}

/// The bounds of one question (R39.11.5B.10). A test sets smaller ones.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WalkLimits {
    pub(crate) requests: u32,
    pub(crate) time: Duration,
    pub(crate) db_busy: Duration,
}

impl Default for WalkLimits {
    fn default() -> Self {
        WalkLimits {
            requests: WALK_MAX_REQUESTS,
            time: WALK_MAX_TIME,
            db_busy: WALK_DB_BUSY_WAIT,
        }
    }
}

/// The walk, then `otherwise` when it gave no answer: the caller's address-index path, unchanged (R39.11.5B.1).
pub(crate) async fn spend_walk_then<F, Fut>(
    backend: &LightwalletdBackend,
    wallet: &WalkWallet,
    output: &OutputRef,
    from_block: u64,
    log: &DetectionLog<'_>,
    limits: WalkLimits,
    otherwise: F,
) -> Result<Option<(ZTransaction, usize)>, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<(ZTransaction, usize)>, String>>,
{
    match walk_for_claim(backend, wallet, output, from_block, log, limits).await {
        Some(found) => Ok(Some(found)),
        None => otherwise().await,
    }
}

/// Walks the window from `from_block` to a fresh tip. `Some` only for a spend of `output` that proves itself;
/// `None` is no answer, whatever the reason.
pub(crate) async fn walk_for_claim(
    backend: &LightwalletdBackend,
    wallet: &WalkWallet,
    output: &OutputRef,
    from_block: u64,
    log: &DetectionLog<'_>,
    limits: WalkLimits,
) -> Option<(ZTransaction, usize)> {
    let started = Instant::now();
    let htlc_hash = p2sh_hash_of(&output.script_pubkey)?;
    let servers = match backend.admitted_ordered().await {
        Ok(servers) => servers,
        Err(e) => {
            log::debug!("{}: the block walk has no endpoint: {}", log.coin, e);
            return None;
        },
    };
    let tip = match backend.fresh_tip().await {
        Ok(tip) => tip.confirmation_height(),
        Err(e) => {
            log::debug!("{}: the block walk cannot read the tip: {}", log.coin, e);
            return None;
        },
    };
    let from = from_block.max(backend.sapling_activation_height()).max(1);
    if from > tip {
        return None;
    }
    let mut outpoint = Vec::with_capacity(36);
    outpoint.extend_from_slice(&output.txid);
    outpoint.extend_from_slice(&output.vout.to_le_bytes());
    let mut question = Question {
        backend,
        db: WalkDb {
            path: wallet.compact_db.clone(),
            busy: limits.db_busy,
        },
        output,
        outpoint,
        htlc_hash,
        log: *log,
        window: (from, tip),
        synced: wallet.synced,
        cache_heights: Vec::new(),
        budget: Budget {
            used: 0,
            limits,
            started,
        },
        stats: Stats::default(),
    };
    let mut asked = Vec::new();
    let mut verdict = "no endpoint finished the walk".to_owned();
    let mut answer = None;
    for server in servers {
        asked.push(backend.name(&server));
        match question.pass(&server).await {
            Ok(true) => {
                verdict = "walked the whole window and found no spend".to_owned();
                break;
            },
            Ok(false) => verdict = format!("{} could not walk the whole window", backend.name(&server)),
            Err(Halt::Found(tx, input_index)) => {
                verdict = "found a spend that proves itself".to_owned();
                answer = Some((*tx, input_index));
                break;
            },
            Err(Halt::OtherSpend) => {
                verdict = "the first spend does not prove itself".to_owned();
                break;
            },
            Err(Halt::Bound) => {
                verdict = "a bound was reached".to_owned();
                break;
            },
            Err(Halt::Undetermined(text)) => {
                log::debug!(
                    "{}: the block walk of {} is undetermined: {}",
                    log.coin,
                    backend.name(&server),
                    text
                );
                verdict = format!("{} was undetermined", backend.name(&server));
            },
        }
    }
    let stats = &question.stats;
    log.line(format!(
        "{}: block walk of {}..={}: listed {} transactions, read {}, fetched again {}, {} stored rows used, {} requests, \
         {} ms, endpoints {:?}: {}",
        log.coin,
        from,
        tip,
        stats.listed,
        stats.read,
        stats.refetched,
        stats.cached,
        question.budget.used,
        started.elapsed().as_millis(),
        asked,
        verdict
    ));
    answer
}

/// Why a pass over an endpoint stopped before the end of the window.
enum Halt {
    /// The answer: a spend that proves itself, with the index of its input.
    Found(Box<ZTransaction>, usize),
    /// The first spend of the output does not prove itself (a refund, or an input that proves nothing): no answer,
    /// and no look at later blocks, for an output is spent once.
    OtherSpend,
    /// The question's bound is reached.
    Bound,
    /// A read of this endpoint failed; the next endpoint continues.
    Undetermined(String),
}

#[derive(Default)]
struct Stats {
    listed: usize,
    read: usize,
    refetched: usize,
    cached: usize,
}

struct Budget {
    used: u32,
    limits: WalkLimits,
    started: Instant,
}

impl Budget {
    /// Counts one request, and says how long it may take.
    fn begin(&mut self) -> Result<Duration, Halt> {
        let elapsed = self.started.elapsed();
        if self.used >= self.limits.requests || elapsed >= self.limits.time {
            return Err(Halt::Bound);
        }
        self.used += 1;
        Ok(self.limits.time - elapsed)
    }
}

/// One block of the window as listed by the wallet's cache or by an endpoint.
#[derive(Clone, Debug)]
struct Listing {
    height: u64,
    hash: [u8; 32],
    prev_hash: [u8; 32],
    /// (identifier in internal byte order, index in the block), in block order.
    vtx: Vec<([u8; 32], u64)>,
}

fn listing_of<'a>(
    height: u64,
    hash: &[u8],
    prev_hash: &[u8],
    vtx: impl Iterator<Item = (&'a [u8], u64)>,
) -> Result<Listing, String> {
    let fixed = |bytes: &[u8], what: &str| -> Result<[u8; 32], String> {
        <[u8; 32]>::try_from(bytes).map_err(|_| format!("block {}: a {} of {} bytes", height, what, bytes.len()))
    };
    let mut listed: Vec<([u8; 32], u64)> = Vec::new();
    for (txid, index) in vtx {
        if listed.last().is_some_and(|(_, last)| *last >= index) {
            return Err(format!(
                "block {}: the transaction indexes do not strictly increase",
                height
            ));
        }
        listed.push((fixed(txid, "transaction identifier")?, index));
    }
    Ok(Listing {
        height,
        hash: fixed(hash, "block hash")?,
        prev_hash: fixed(prev_hash, "previous block hash")?,
        vtx: listed,
    })
}

fn listing_of_fetched(block: &BlockListing) -> Result<Listing, String> {
    listing_of(
        block.height,
        &block.hash,
        &block.prev_hash,
        block.vtx.iter().map(|(hash, index)| (hash.as_slice(), *index)),
    )
}

struct StoredBlock {
    height: u64,
    hash: [u8; 32],
    prev_hash: [u8; 32],
}

struct StoredTx {
    index: u64,
    txid: [u8; 32],
    spends: Option<Vec<u8>>,
}

/// What is stored of one transaction that was read.
struct TxRow {
    index: u64,
    txid: [u8; 32],
    spends: Option<Vec<u8>>,
    p2sh: Option<Vec<u8>>,
}

fn tx_row(index: u64, txid: [u8; 32], tx: &ZTransaction) -> TxRow {
    let bundle = tx.transparent_bundle();
    let spends = bundle.map(|bundle| {
        bundle
            .vin
            .iter()
            .flat_map(|input| {
                let mut spent = input.prevout().hash().to_vec();
                spent.extend_from_slice(&input.prevout().n().to_le_bytes());
                spent
            })
            .collect()
    });
    let p2sh = bundle.map(|bundle| {
        bundle
            .vout
            .iter()
            .enumerate()
            .filter_map(|(n, out)| {
                p2sh_hash_of(&out.script_pubkey().0 .0).map(|hash| {
                    let mut row = (n as u32).to_le_bytes().to_vec();
                    row.extend_from_slice(&hash);
                    row
                })
            })
            .flatten()
            .collect()
    });
    TxRow {
        index,
        txid,
        spends,
        p2sh,
    }
}

/// The index of the input of `tx` that spends `output`, if any.
fn spend_input_of(tx: &ZTransaction, output: &OutputRef) -> Option<usize> {
    tx.transparent_bundle()?
        .vin
        .iter()
        .position(|input| *input.prevout().hash() == output.txid && input.prevout().n() == output.vout)
}

fn input_index_in(spends: &[u8], outpoint: &[u8]) -> Option<usize> {
    spends.chunks_exact(36).position(|spent| spent == outpoint)
}

/// The reads and writes of the compact database. Each opens its own connection, without the create flag, waits
/// for a lock only as long as `busy`, and makes sure the walk tables exist (R39.11.5B.9).
struct WalkDb {
    path: PathBuf,
    busy: Duration,
}

impl WalkDb {
    fn open(&self) -> Result<Connection, String> {
        let conn = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| format!("the compact database cannot be opened: {}", e))?;
        conn.busy_timeout(self.busy).map_err(|e| e.to_string())?;
        conn.execute_batch(WALK_CACHE_SCHEMA).map_err(|e| e.to_string())?;
        Ok(conn)
    }

    /// The heights in `first..=last` that the wallet's cache holds a block for, ascending.
    fn cache_heights(&self, first: u64, last: u64) -> Result<Vec<u64>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare("SELECT height FROM compactblocks WHERE height BETWEEN ?1 AND ?2 ORDER BY height")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(params![db_height(first), db_height(last)], |row| row.get::<_, i64>(0))
            .map_err(|e| e.to_string())?;
        rows.map(|row| row.map(|h| h as u64).map_err(|e| e.to_string()))
            .collect()
    }

    /// The listings of the cached blocks of `first..=last`, and how many rows could not be listed.
    fn cache_listings(&self, first: u64, last: u64) -> Result<(Vec<Listing>, usize), String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare("SELECT height, data FROM compactblocks WHERE height BETWEEN ?1 AND ?2 ORDER BY height")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(params![db_height(first), db_height(last)], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let (mut listings, mut bad) = (Vec::new(), 0);
        for row in rows {
            let (height, data) = row.map_err(|e| e.to_string())?;
            match cached_listing(height as u64, &data) {
                Ok(listing) => listings.push(listing),
                Err(e) => {
                    log::debug!("the cached compact block of height {} is not listed: {}", height, e);
                    bad += 1;
                },
            }
        }
        Ok((listings, bad))
    }

    fn cache_block(&self, height: u64) -> Result<Listing, String> {
        self.cache_listings(height, height)?
            .0
            .pop()
            .ok_or_else(|| format!("the cache holds no usable block of height {}", height))
    }

    fn stored_blocks(&self, first: u64, last: u64) -> Result<Vec<StoredBlock>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare("SELECT height, hash, prev_hash FROM txwalk_blocks WHERE height BETWEEN ?1 AND ?2 ORDER BY height")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(params![db_height(first), db_height(last)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut blocks = Vec::new();
        for row in rows {
            let (height, hash, prev_hash) = row.map_err(|e| e.to_string())?;
            if let (Ok(hash), Ok(prev_hash)) = (<[u8; 32]>::try_from(hash), <[u8; 32]>::try_from(prev_hash)) {
                blocks.push(StoredBlock {
                    height: height as u64,
                    hash,
                    prev_hash,
                });
            }
        }
        Ok(blocks)
    }

    fn stored_txs(&self, first: u64, last: u64) -> Result<HashMap<u64, Vec<StoredTx>>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare(
                "SELECT height, idx, txid, spends FROM txwalk_txs WHERE height BETWEEN ?1 AND ?2 ORDER BY height, idx",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(params![db_height(first), db_height(last)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut txs: HashMap<u64, Vec<StoredTx>> = HashMap::new();
        for row in rows {
            let (height, index, txid, spends) = row.map_err(|e| e.to_string())?;
            if let Ok(txid) = <[u8; 32]>::try_from(txid) {
                txs.entry(height as u64).or_default().push(StoredTx {
                    index: index as u64,
                    txid,
                    spends,
                });
            }
        }
        Ok(txs)
    }

    /// The first stored transaction of `first..=last` in height and block order that spends `outpoint`.
    fn stored_candidate(&self, first: u64, last: u64, outpoint: &[u8]) -> Result<Option<[u8; 32]>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare(
                "SELECT txid, spends FROM txwalk_txs WHERE height BETWEEN ?1 AND ?2 AND spends IS NOT NULL \
                 AND instr(spends, ?3) > 0 ORDER BY height, idx",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(params![db_height(first), db_height(last), outpoint], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (txid, spends) = row.map_err(|e| e.to_string())?;
            if let (Ok(txid), Some(_)) = (<[u8; 32]>::try_from(txid), input_index_in(&spends, outpoint)) {
                return Ok(Some(txid));
            }
        }
        Ok(None)
    }

    /// Replaces the rows of `block` in one database transaction (R39.11.5B.9).
    fn store_block(&self, block: &Listing, rows: &[TxRow]) -> Result<(), String> {
        let mut conn = self.open()?;
        let transaction = conn.transaction().map_err(|e| e.to_string())?;
        let height = db_height(block.height);
        transaction
            .execute("DELETE FROM txwalk_txs WHERE height = ?1", params![height])
            .map_err(|e| e.to_string())?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO txwalk_blocks (height, hash, prev_hash) VALUES (?1, ?2, ?3)",
                params![height, block.hash.as_slice(), block.prev_hash.as_slice()],
            )
            .map_err(|e| e.to_string())?;
        for row in rows {
            transaction
                .execute(
                    "INSERT INTO txwalk_txs (height, idx, txid, spends, p2sh) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![height, db_height(row.index), row.txid.as_slice(), row.spends, row.p2sh],
                )
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().map_err(|e| e.to_string())
    }

    fn delete_between(&self, first: u64, last: u64) -> Result<(), String> {
        delete_walk_rows_between(&self.open()?, first, last)
    }
}

/// The listing of a compact block as the wallet's cache holds it.
fn cached_listing(height: u64, data: &[u8]) -> Result<Listing, String> {
    let block = CompactBlock::decode(data).map_err(|e| e.to_string())?;
    if block.height != height {
        return Err(format!("the row of height {} holds block {}", height, block.height));
    }
    listing_of(
        height,
        &block.hash,
        &block.prev_hash,
        block.vtx.iter().map(|tx| (tx.txid.as_slice(), tx.index)),
    )
}

/// One question's walk, over its endpoints in turn.
struct Question<'a> {
    backend: &'a LightwalletdBackend,
    db: WalkDb,
    output: &'a OutputRef,
    /// The watched output as the 36 bytes the walk cache stores.
    outpoint: Vec<u8>,
    htlc_hash: [u8; 20],
    log: DetectionLog<'a>,
    window: (u64, u64),
    synced: Option<(u64, u64)>,
    /// The heights of the window whose cached compact block is used, ascending.
    cache_heights: Vec<u64>,
    budget: Budget,
    stats: Stats,
}

impl Question<'_> {
    /// One pass over the window on `server`. `Ok(true)`: every height was walked and nothing spends the output.
    /// `Ok(false)`: some heights were not walked (a block check failed).
    async fn pass(&mut self, server: &str) -> Result<bool, Halt> {
        let (from, tip) = self.window;
        self.cache_heights = match self.synced {
            Some((birthday, scanned)) if birthday.max(from) <= scanned.min(tip) => self
                .db
                .cache_heights(birthday.max(from), scanned.min(tip))
                .unwrap_or_else(|e| {
                    log::debug!("{}: the cached compact blocks cannot be listed: {}", self.log.coin, e);
                    Vec::new()
                }),
            _ => Vec::new(),
        };
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for &height in &self.cache_heights {
            match runs.last_mut() {
                Some((_, last)) if *last + 1 == height => *last = height,
                _ => runs.push((height, height)),
            }
        }
        let mut complete = true;
        let mut next = from;
        for (first, last) in runs {
            if next < first {
                complete &= self.outside(server, next, first - 1).await?;
            }
            complete &= self.cached_run(server, first, last).await?;
            next = last + 1;
        }
        if next <= tip {
            complete &= self.outside(server, next, tip).await?;
        }
        Ok(complete)
    }

    /// The heights `first..=last`, which the cache holds a block for, in chunks.
    async fn cached_run(&mut self, server: &str, first: u64, last: u64) -> Result<bool, Halt> {
        let mut complete = true;
        let mut at = first;
        while at <= last {
            let end = (at + CACHE_CHUNK - 1).min(last);
            match self.db.cache_listings(at, end) {
                Ok((listings, bad)) => {
                    complete &= bad == 0 && listings.len() as u64 == end - at + 1;
                    self.walk_blocks(server, &listings).await?;
                },
                Err(e) => {
                    log::debug!("{}: the cached compact blocks cannot be read: {}", self.log.coin, e);
                    complete = false;
                },
            }
            at = end + 1;
        }
        Ok(complete)
    }

    /// The heights `first..=last`, which are fetched. `Ok(false)` when the fetched blocks failed a check and
    /// are not used (R39.11.5B.2).
    async fn outside(&mut self, server: &str, first: u64, last: u64) -> Result<bool, Halt> {
        let stored = self.db.stored_blocks(first, last).unwrap_or_else(|e| {
            log::debug!("{}: the stored blocks cannot be read: {}", self.log.coin, e);
            Vec::new()
        });
        // The stored rows that run from `first` without a break, each linked to the one below, are walked: the
        // fetch starts at their top block, which checks them all at once.
        let mut kept = 0;
        while kept < stored.len() {
            let linked = if kept == 0 {
                stored[0].height == first
            } else {
                stored[kept].height == stored[kept - 1].height + 1 && stored[kept].prev_hash == stored[kept - 1].hash
            };
            if !linked {
                break;
            }
            kept += 1;
        }
        let top = kept.checked_sub(1).map(|i| &stored[i]);
        let start = top.map_or(first, |top| top.height);
        let Some(mut fetched) = self.fetch_checked(server, start, last, top.is_none()).await? else {
            return Ok(false);
        };
        let Some(top) = top else {
            self.walk_blocks(server, &fetched).await?;
            return Ok(true);
        };
        if fetched[0].hash == top.hash {
            self.stored_prefix(server, first, top.height).await?;
            fetched.remove(0);
            self.walk_blocks(server, &fetched).await?;
            return Ok(true);
        }
        // The block above the stored run is no longer the chain's: follow it down, block by block, at most the
        // wallet's own rewind depth below the top of the stored run (R39.11.5B.11).
        let floor = first.max(top.height.saturating_sub(ZCOIN_REORG_REWIND_DEPTH));
        let mut below = Vec::new();
        if top.height > first {
            match self.fetch_checked(server, floor, top.height - 1, false).await? {
                Some(blocks) if blocks.last().is_some_and(|b| b.hash == fetched[0].prev_hash) => below = blocks,
                _ => return Ok(false),
            }
        }
        let fork = below
            .iter()
            .rev()
            .find(|block| stored.iter().any(|s| s.height == block.height && s.hash == block.hash))
            .map(|block| block.height);
        match fork {
            Some(fork) => {
                self.forget(fork + 1, last);
                self.stored_prefix(server, first, fork).await?;
                below.retain(|block| block.height > fork);
                below.extend(fetched);
                self.walk_blocks(server, &below).await?;
                Ok(true)
            },
            None => {
                // A deeper break: the window's fetched rows are dropped and the window is walked again.
                self.forget(first, last);
                if floor == first {
                    below.extend(fetched);
                    self.walk_blocks(server, &below).await?;
                    return Ok(true);
                }
                let Some(all) = self.fetch_checked(server, first, last, true).await? else {
                    return Ok(false);
                };
                self.walk_blocks(server, &all).await?;
                Ok(true)
            },
        }
    }

    /// Drops the walk rows of `first..=last`; a failure is logged and the walk goes on, for a row of another
    /// block is replaced when its block is walked.
    fn forget(&self, first: u64, last: u64) {
        if let Err(e) = self.db.delete_between(first, last) {
            log::debug!("{}: stale walk rows could not be dropped: {}", self.log.coin, e);
        }
    }

    /// Looks for the spend of the output in the stored rows of `first..=top`, which were walked before.
    async fn stored_prefix(&mut self, server: &str, first: u64, top: u64) -> Result<(), Halt> {
        match self.db.stored_candidate(first, top, &self.outpoint) {
            Ok(Some(txid)) => {
                self.stats.cached += 1;
                Err(self.judge_stored(server, txid).await)
            },
            Ok(None) => Ok(()),
            Err(e) => {
                log::debug!("{}: the stored rows cannot be searched: {}", self.log.coin, e);
                Ok(())
            },
        }
    }

    /// The blocks `start..=end` from `server`, at most 1,000 to a request, and checked (R39.11.5B.2): the exact
    /// heights in order, each block linked to the one below it, and the ends linked to the cached blocks they
    /// meet. `None` when a check fails: the blocks are not used and nothing of them is stored.
    async fn fetch_checked(
        &mut self,
        server: &str,
        start: u64,
        end: u64,
        check_bottom: bool,
    ) -> Result<Option<Vec<Listing>>, Halt> {
        let mut blocks: Vec<Listing> = Vec::new();
        let mut at = start;
        while at <= end {
            let to = (at + BLOCKS_PER_REQUEST - 1).min(end);
            let remaining = self.budget.begin()?;
            let answer = tokio::time::timeout(remaining, self.backend.server_block_range(server, at, to))
                .await
                .map_err(|_| Halt::Bound)?
                .map_err(|e| self.undetermined(server, "GetBlockRange", &e.to_string()))?;
            let exact = answer.len() as u64 == to - at + 1
                && answer.iter().zip(at..).all(|(block, height)| block.height == height);
            if !exact {
                self.refused(server, format!("heights {}..={} are not the ones asked for", at, to));
                return Ok(None);
            }
            for block in &answer {
                match listing_of_fetched(block) {
                    Ok(listing) => blocks.push(listing),
                    Err(e) => {
                        self.refused(server, e);
                        return Ok(None);
                    },
                }
            }
            at = to + 1;
        }
        if blocks.windows(2).any(|pair| pair[1].prev_hash != pair[0].hash) {
            self.refused(server, format!("heights {}..={} do not link", start, end));
            return Ok(None);
        }
        let cached = |height: u64| self.cache_heights.binary_search(&height).is_ok();
        if check_bottom && start > 0 && cached(start - 1) {
            let links = self
                .db
                .cache_block(start - 1)
                .is_ok_and(|below| below.hash == blocks[0].prev_hash);
            if !links {
                self.refused(
                    server,
                    format!("height {} does not link to the cached block below it", start),
                );
                return Ok(None);
            }
        }
        if cached(end + 1) {
            let links = self
                .db
                .cache_block(end + 1)
                .is_ok_and(|above| above.prev_hash == blocks[blocks.len() - 1].hash);
            if !links {
                self.refused(
                    server,
                    format!("height {} does not link to the cached block above it", end),
                );
                return Ok(None);
            }
        }
        Ok(Some(blocks))
    }

    fn refused(&self, server: &str, text: String) {
        log::debug!(
            "{}: the blocks of {} fail a check and are not used: {}",
            self.log.coin,
            self.backend.name(server),
            text
        );
    }

    fn undetermined(&self, server: &str, what: &str, error: &str) -> Halt {
        Halt::Undetermined(format!(
            "{} of {} failed: {}",
            what,
            self.backend.name(server),
            self.backend.scrub(error, server)
        ))
    }

    /// Walks the blocks in order: a block with stored rows of the same hash is answered from them, any other is
    /// read, listed transaction by listed transaction, and stored once all are read.
    async fn walk_blocks(&mut self, server: &str, blocks: &[Listing]) -> Result<(), Halt> {
        for chunk in blocks.chunks(CACHE_CHUNK as usize) {
            self.walk_chunk(server, chunk).await?;
        }
        Ok(())
    }

    async fn walk_chunk(&mut self, server: &str, blocks: &[Listing]) -> Result<(), Halt> {
        let (Some(first), Some(last)) = (blocks.first(), blocks.last()) else {
            return Ok(());
        };
        let (first, last) = (first.height, last.height);
        let stored_blocks: HashMap<u64, StoredBlock> = self
            .db
            .stored_blocks(first, last)
            .unwrap_or_else(|e| {
                log::debug!("{}: the stored blocks cannot be read: {}", self.log.coin, e);
                Vec::new()
            })
            .into_iter()
            .map(|block| (block.height, block))
            .collect();
        let stored_txs = self.db.stored_txs(first, last).unwrap_or_else(|e| {
            log::debug!("{}: the stored transactions cannot be read: {}", self.log.coin, e);
            HashMap::new()
        });
        for block in blocks {
            self.stats.listed += block.vtx.len();
            let rows: &[StoredTx] = stored_txs.get(&block.height).map(Vec::as_slice).unwrap_or(&[]);
            let stored = stored_blocks
                .get(&block.height)
                .is_some_and(|stored| stored.hash == block.hash)
                && rows.len() == block.vtx.len()
                && rows
                    .iter()
                    .zip(&block.vtx)
                    .all(|(row, (txid, index))| row.txid == *txid && row.index == *index);
            if stored {
                self.stats.cached += rows.len();
                if let Some(row) = rows.iter().find(|row| {
                    row.spends
                        .as_deref()
                        .and_then(|s| input_index_in(s, &self.outpoint))
                        .is_some()
                }) {
                    return Err(self.judge_stored(server, row.txid).await);
                }
                continue;
            }
            let mut read = Vec::with_capacity(block.vtx.len());
            for (txid, index) in &block.vtx {
                let tx = self.read_listed(server, *txid).await?;
                self.stats.read += 1;
                if let Some(input_index) = spend_input_of(&tx, self.output) {
                    return Err(self.judge(tx, input_index));
                }
                read.push(tx_row(*index, *txid, &tx));
            }
            if let Err(e) = self.db.store_block(block, &read) {
                log::debug!("{}: block {} could not be stored: {}", self.log.coin, block.height, e);
            }
        }
        Ok(())
    }

    /// `GetTransaction` of a listed transaction, decoded with the Zcash reader and checked against its identifier
    /// (R39.11.5B.3).
    async fn read_listed(&mut self, server: &str, txid: [u8; 32]) -> Result<ZTransaction, Halt> {
        let remaining = self.budget.begin()?;
        let raw = tokio::time::timeout(remaining, self.backend.server_transaction(server, txid))
            .await
            .map_err(|_| Halt::Bound)?
            .map_err(|e| self.undetermined(server, "GetTransaction", &e.to_string()))?;
        let tx = read_tx(&raw.data).map_err(|e| self.undetermined(server, "GetTransaction", &e))?;
        let computed: [u8; 32] = *tx.txid().as_ref();
        if computed != txid {
            return Err(self.undetermined(
                server,
                "GetTransaction",
                "the transaction has another identifier than asked",
            ));
        }
        Ok(tx)
    }

    /// A stored row spends the output: the transaction is fetched again, for the cache holds no bytes, and judged
    /// (R39.11.5B.4).
    async fn judge_stored(&mut self, server: &str, txid: [u8; 32]) -> Halt {
        let tx = match self.read_listed(server, txid).await {
            Ok(tx) => tx,
            Err(halt) => return halt,
        };
        self.stats.refetched += 1;
        match spend_input_of(&tx, self.output) {
            Some(input_index) => self.judge(tx, input_index),
            None => self.undetermined(
                server,
                "GetTransaction",
                "the transaction does not spend the output a stored row says",
            ),
        }
    }

    /// The first spend of the output: an answer only when it proves itself (CRD ch.51 R100).
    fn judge(&self, tx: ZTransaction, input_index: usize) -> Halt {
        if spend_proves_itself(&tx, input_index, &self.htlc_hash) {
            Halt::Found(Box::new(tx), input_index)
        } else {
            self.log.line(format!(
                "{}: the first spend of the HTLC output does not prove itself; the block walk gives no answer",
                self.log.coin
            ));
            Halt::OtherSpend
        }
    }
}

/// The wallet's facts for a walk: its compact database and the heights it scanned.
pub(crate) fn wallet_of(compact_db: &Path, birthday: Option<u64>, scanned: Option<u64>) -> WalkWallet {
    WalkWallet {
        compact_db: compact_db.to_path_buf(),
        synced: birthday.zip(scanned).filter(|(birthday, scanned)| birthday <= scanned),
    }
}

#[cfg(test)] mod tests;
