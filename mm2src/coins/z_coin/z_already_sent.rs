//! The already-sent question answered from the wallet's own scan (CRD ch.39 R39.11.5B.1, R39.11.5B.8, T39.11.5B.3,
//! and the status note of 2027-01-02 after R39.11.5B.8).
//!
//! The source sits in `check_if_my_payment_sent` between the wallet's own send record and the address-index path.
//! It answers one of three things: [`ScanAnswer::Sent`] with the payment, [`ScanAnswer::NotSent`], or
//! [`ScanAnswer::NoAnswer`], after which the question goes on to the address-index path and then Electrum as before.
//!
//! - **Sent.** The wallet's own mined transactions in the window (those that spend a note of the wallet) are read;
//!   the first one that pays the HTLC script answers "sent".
//! - **Not sent is off in production.** It needs every endpoint's mempool, and it is only evidence from an
//!   endpoint whose delivery of mempool entries a live measurement has shown ([`MEMPOOL_DELIVERS`]). None is shown,
//!   so in production the source answers "sent" or gives no answer, and makes no mempool or tip read.
//! - **The gated path** (built and tested, switched on per endpoint by a later change) reads each endpoint's mempool
//!   and then its tip, all endpoints at the same time; then reads the wallet database once, in one read transaction,
//!   and judges the mempool transactions that carry a nullifier of an unspent wallet note.

use super::z_coin_wallet_db::{open_wallet_db_connection_for_reading, ZCoinShieldedHistory};
use super::z_lightwalletd::{LightwalletdBackend, MempoolTx};
use super::z_tx_read::{pays_script, read_tx, txid_display};
use common::log;
use db_common::sqlite::rusqlite::{params, Connection, OpenFlags};
use futures::future::join_all;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use zcash_primitives::transaction::Transaction as ZTransaction;

/// The answer of this source.
#[derive(Debug)]
pub(crate) enum ScanAnswer {
    /// The payment, found in the wallet's own scan.
    Sent(ZTransaction),
    /// The wallet's scan and every endpoint's mempool show no payment.
    NotSent,
    /// The source cannot tell; the question goes on to the next source.
    NoAnswer,
}

/// Which endpoints the mempool step must read (maintainer's decision of 2027-01-02).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MempoolEndpoints {
    /// The endpoints the admission returns, suspended ones included.
    Admitted,
    /// Every configured endpoint, admitted or not, suspended or not.
    Configured,
}

/// The endpoints the mempool step reads. Whichever set is chosen, an endpoint of it that is not read gives no answer.
pub(crate) const MEMPOOL_ENDPOINTS: MempoolEndpoints = MempoolEndpoints::Configured;

/// How long one endpoint's mempool read may take. The same value as `LIGHTWALLETD_MEMPOOL_POLL_LIMIT` of the
/// pending-receipt poll in `z_coin_wallet_db.rs`, which this module does not share: that constant is private to a
/// file another lane is changing.
pub(crate) const MEMPOOL_READ_LIMIT: Duration = Duration::from_secs(60);

/// The endpoints whose mempool delivery a live measurement has shown, each by its endpoint name (R39.11.29: scheme,
/// host and port, as `LightwalletdBackend::name` forms it), never the host alone. None is shown yet: the public
/// Pirate `lightwalletd` at commit 43b29b4229cc gives a mempool entry no transaction identifier, so its
/// `GetMempoolTx` streams nothing. "Not sent" is never answered while one endpoint of the read set is not listed here.
pub(crate) const MEMPOOL_DELIVERS: &[&str] = &[];

/// Whether the mempool of the endpoint named `name` is known to deliver its entries.
fn mempool_delivers(delivers: &[String], name: &str) -> bool { delivers.iter().any(|delivering| delivering == name) }

/// What the source reads and with which limits; a test injects its own.
pub(crate) struct Settings {
    /// The endpoint names whose mempool delivery is known.
    pub(crate) delivers: Vec<String>,
    pub(crate) endpoints: MempoolEndpoints,
    pub(crate) limit: Duration,
}

impl Settings {
    /// What production reads: the named constants, and no other source of them.
    pub(crate) fn production() -> Settings {
        Settings {
            delivers: MEMPOOL_DELIVERS.iter().map(|name| (*name).to_owned()).collect(),
            endpoints: MEMPOOL_ENDPOINTS,
            limit: MEMPOOL_READ_LIMIT,
        }
    }
}

/// The source, as `check_if_my_payment_sent` asks it.
pub(crate) async fn answer_from_wallet_scan(
    history: &ZCoinShieldedHistory,
    backend: &LightwalletdBackend,
    ticker: &str,
    script_pubkey: &[u8],
    search_from_block: u64,
) -> ScanAnswer {
    answer(
        &Settings::production(),
        history,
        backend,
        ticker,
        script_pubkey,
        search_from_block,
    )
    .await
}

/// One of the wallet's own transactions in the window: mined at or above the window's start and spending a note of
/// the wallet. `raw` is `None` for one the block scan found but the wallet did not record.
struct OwnTx {
    txid: [u8; 32],
    mined_height: u64,
    raw: Option<Vec<u8>>,
}

/// A mempool transaction that carries a nullifier of an unspent wallet note, with the bytes the wallet holds of it.
struct Hit {
    txid: [u8; 32],
    raw: Option<Vec<u8>>,
}

/// What one read transaction on the wallet database shows.
struct Snapshot {
    scanned_height: Option<u64>,
    birthday: Option<u64>,
    own: Vec<OwnTx>,
    other_pool_notes: bool,
    hits: Vec<Hit>,
}

/// One endpoint's mempool and then its tip.
struct EndpointRead {
    server: String,
    mempool: Vec<MempoolTx>,
    tip: u64,
}

#[cfg(test)]
thread_local! {
    /// How many snapshots the calling thread has taken; a test reads it.
    static SNAPSHOTS_TAKEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) async fn answer(
    settings: &Settings,
    history: &ZCoinShieldedHistory,
    backend: &LightwalletdBackend,
    ticker: &str,
    script_pubkey: &[u8],
    search_from_block: u64,
) -> ScanAnswer {
    // Item 1: the fast path, which only finds "sent". The connection is closed before anything is awaited.
    let own = match read_window(history.wallet_db_path(), search_from_block) {
        Ok(own) => own,
        Err(e) => {
            log::warn!(
                "ZCoin {}: the wallet's own transactions could not be read for the already-sent question ({}); \
                 asking the next source",
                ticker,
                e
            );
            return ScanAnswer::NoAnswer;
        },
    };
    let mut read_ok = HashSet::new();
    let (payer, _) = read_own(backend, &own, script_pubkey, &mut read_ok).await;
    if let Some((tx, mined_height)) = payer {
        log_sent(ticker, &tx, mined_height);
        return ScanAnswer::Sent(tx);
    }

    // Items 1a and 2: the endpoints to read, and whether every one of them is known to deliver its mempool.
    let servers = match settings.endpoints {
        MempoolEndpoints::Configured => backend.configured_servers().to_vec(),
        MempoolEndpoints::Admitted => match backend.admitted().await {
            Ok(servers) => servers,
            Err(e) => {
                log::debug!(
                    "ZCoin {}: the admitted endpoints could not be listed for the mempool read: {}",
                    ticker,
                    e
                );
                return ScanAnswer::NoAnswer;
            },
        },
    };
    if servers.is_empty() {
        log::debug!(
            "ZCoin {}: no endpoint to read the mempool of; asking the next source",
            ticker
        );
        return ScanAnswer::NoAnswer;
    }
    if servers
        .iter()
        .any(|server| !mempool_delivers(&settings.delivers, &backend.name(server)))
    {
        log::debug!(
            "ZCoin {}: an endpoint of the mempool read set is not known to deliver its mempool; \
             the wallet's scan gives no \"not sent\" answer",
            ticker
        );
        return ScanAnswer::NoAnswer;
    }

    // Item 3: each endpoint's mempool, then its own tip, all endpoints at the same time.
    let reads = join_all(
        servers
            .iter()
            .map(|server| read_endpoint(backend, ticker, server, settings.limit)),
    )
    .await;
    let mut endpoint_reads = Vec::with_capacity(reads.len());
    for read in reads {
        match read {
            Some(read) => endpoint_reads.push(read),
            // Item 4: a failed read ends it.
            None => return ScanAnswer::NoAnswer,
        }
    }
    let Some(tip) = endpoint_reads.iter().map(|read| read.tip).max() else {
        return ScanAnswer::NoAnswer;
    };
    let mempool: Vec<&MempoolTx> = endpoint_reads.iter().flat_map(|read| read.mempool.iter()).collect();

    // Item 5: one snapshot, after all tips.
    let snapshot = match take_snapshot(history.wallet_db_path(), search_from_block, &mempool) {
        Ok(snapshot) => snapshot,
        Err(e) => {
            log::warn!(
                "ZCoin {}: the wallet database could not be read for the already-sent question ({}); \
                 asking the next source",
                ticker,
                e
            );
            return ScanAnswer::NoAnswer;
        },
    };
    // N7: a tip above the scan keeps the answer at "no answer"; the line makes it visible.
    if let Some(scanned) = snapshot.scanned_height {
        for read in endpoint_reads.iter().filter(|read| read.tip > scanned) {
            log::info!(
                "ZCoin {}: endpoint {} reports tip {} above the wallet's scanned height {}",
                ticker,
                backend.name(&read.server),
                read.tip,
                scanned
            );
        }
    }
    let (payer, all_read) = read_own(backend, &snapshot.own, script_pubkey, &mut read_ok).await;
    if let Some((tx, mined_height)) = payer {
        log_sent(ticker, &tx, mined_height);
        return ScanAnswer::Sent(tx);
    }
    if !all_read {
        return ScanAnswer::NoAnswer;
    }

    // Item 6: the mempool transactions that carry a nullifier of an unspent wallet note.
    let mut undecided = false;
    let mut kept: Option<Vec<ZTransaction>> = None;
    for hit in &snapshot.hits {
        match judge_hit(history, ticker, script_pubkey, hit, &mut kept) {
            Judgement::Pays(tx) => {
                log::info!(
                    "ZCoin {}: the wallet's own send {} in the mempool answers the already-sent question: payment",
                    ticker,
                    hex::encode(txid_display(&tx).0)
                );
                return ScanAnswer::Sent(tx);
            },
            Judgement::OtherSend => {},
            Judgement::Undecided => undecided = true,
        }
    }
    if undecided {
        return ScanAnswer::NoAnswer;
    }

    // Item 7: every condition of "not sent".
    let (Some(birthday), Some(scanned)) = (snapshot.birthday, snapshot.scanned_height) else {
        return ScanAnswer::NoAnswer;
    };
    if birthday > search_from_block || scanned < tip || snapshot.other_pool_notes {
        return ScanAnswer::NoAnswer;
    }
    log::info!(
        "ZCoin {}: the wallet's scan answers the already-sent question: not sent (birthday {}, scanned height {}, \
         tip {}, {} endpoints read, endpoint set {:?})",
        ticker,
        birthday,
        scanned,
        tip,
        endpoint_reads.len(),
        settings.endpoints
    );
    ScanAnswer::NotSent
}

fn log_sent(ticker: &str, tx: &ZTransaction, mined_height: u64) {
    log::info!(
        "ZCoin {}: the wallet's own scan answers the already-sent question: payment {} (mined at height {}); \
         no address query made",
        ticker,
        hex::encode(txid_display(tx).0),
        mined_height
    );
}

/// One endpoint's mempool and then, after that read has ended, its own tip. `None` is a failed read.
async fn read_endpoint(
    backend: &LightwalletdBackend,
    ticker: &str,
    server: &str,
    limit: Duration,
) -> Option<EndpointRead> {
    let name = backend.name(server);
    let mempool = match backend.server_mempool(server, limit).await {
        Ok(mempool) => mempool,
        Err(e) => {
            if e.timed_out {
                log::info!(
                    "ZCoin {}: endpoint {} did not end its mempool read within {:?}",
                    ticker,
                    name,
                    limit
                );
            } else {
                log::debug!(
                    "ZCoin {}: the mempool of endpoint {} could not be read: {}",
                    ticker,
                    name,
                    e.text
                );
            }
            return None;
        },
    };
    match backend.server_tip(server).await {
        Ok(tip) => Some(EndpointRead {
            server: server.to_owned(),
            mempool,
            tip,
        }),
        Err(text) => {
            log::debug!("ZCoin {}: endpoint {}: {}", ticker, name, text);
            None
        },
    }
}

/// The transactions of the wallet database that spend a note of the wallet and are mined at or above `search_from`.
fn own_transactions(conn: &Connection, search_from: u64) -> Result<Vec<OwnTx>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT t.txid, t.mined_height, t.raw FROM transactions t
             WHERE t.mined_height IS NOT NULL AND t.mined_height >= ?1
               AND EXISTS (SELECT 1 FROM sapling_received_note_spends s WHERE s.transaction_id = t.id_tx)
             ORDER BY t.id_tx",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![i64::try_from(search_from).unwrap_or(i64::MAX)], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut own = Vec::new();
    for row in rows {
        let (txid, mined_height, raw) = row.map_err(|e| e.to_string())?;
        own.push(OwnTx {
            txid: <[u8; 32]>::try_from(txid.as_slice())
                .map_err(|_| "a transaction identifier of the wallet database is not 32 bytes".to_owned())?,
            mined_height: u64::try_from(mined_height).map_err(|_| "a negative mined height".to_owned())?,
            raw,
        });
    }
    Ok(own)
}

/// [`own_transactions`] on its own read-only connection (item 1).
fn read_window(path: &Path, search_from: u64) -> Result<Vec<OwnTx>, String> {
    let conn =
        open_wallet_db_connection_for_reading(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    own_transactions(&conn, search_from)
}

/// The transaction `own` stands for, from the bytes the wallet holds or, when it holds none, from the servers. The
/// parsed transaction must carry the identifier that was asked for, on either path.
async fn own_transaction(backend: &LightwalletdBackend, own: &OwnTx) -> Result<ZTransaction, String> {
    let bytes = match &own.raw {
        Some(raw) => raw.clone(),
        None => {
            let fetched = if backend.reads_agree() {
                backend.own_payment_agreed(own.txid).await
            } else {
                backend.transaction(own.txid).await.map_err(|e| e.to_string())
            };
            fetched
                .map_err(|e| format!("its bytes could not be fetched: {}", e))?
                .data
        },
    };
    let tx = read_tx(&bytes)?;
    if *tx.txid().as_ref() != own.txid {
        return Err("the bytes carry another transaction identifier".to_owned());
    }
    Ok(tx)
}

/// Reads `own` in order. The first transaction that pays `script_pubkey` is returned with its mined height, at once.
/// The second value is whether every transaction read so far was read; a transaction in `read_ok` was read before and
/// is not read again. One that could not be read is remembered by nobody: it stays "unread".
async fn read_own(
    backend: &LightwalletdBackend,
    own: &[OwnTx],
    script_pubkey: &[u8],
    read_ok: &mut HashSet<[u8; 32]>,
) -> (Option<(ZTransaction, u64)>, bool) {
    let mut all_read = true;
    for tx in own {
        if read_ok.contains(&tx.txid) {
            continue;
        }
        match own_transaction(backend, tx).await {
            Ok(parsed) => {
                if pays_script(&parsed, script_pubkey) {
                    return (Some((parsed, tx.mined_height)), all_read);
                }
                read_ok.insert(tx.txid);
            },
            Err(e) => {
                log::debug!(
                    "ZCoin: the wallet's own transaction {} could not be read for the already-sent question: {}",
                    hex::encode(txid_display_bytes(&tx.txid)),
                    e
                );
                all_read = false;
            },
        }
    }
    (None, all_read)
}

/// `txid` (internal byte order) in display order.
fn txid_display_bytes(txid: &[u8; 32]) -> [u8; 32] {
    let mut display = *txid;
    display.reverse();
    display
}

/// The wallet database at `path`, read once, in one read transaction (item 5).
fn take_snapshot(path: &Path, search_from: u64, mempool: &[&MempoolTx]) -> Result<Snapshot, String> {
    #[cfg(test)]
    SNAPSHOTS_TAKEN.with(|taken| taken.set(taken.get() + 1));
    let conn =
        open_wallet_db_connection_for_reading(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    let read = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let (scanned_height, birthday) = heights(&read)?;
    let own = own_transactions(&read, search_from)?;
    let other_pool_notes = other_pool_notes(&read)?;

    // The nullifiers of every received note that no mined transaction spends. A note spent only by an unmined
    // recorded send counts as unspent.
    let mut stmt = read
        .prepare(
            "SELECT rn.nf FROM sapling_received_notes rn
             WHERE rn.nf IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM sapling_received_note_spends s
                   JOIN transactions t ON t.id_tx = s.transaction_id
                   WHERE s.sapling_received_note_id = rn.id AND t.mined_height IS NOT NULL)",
        )
        .map_err(|e| e.to_string())?;
    let mut unspent = HashSet::new();
    for row in stmt
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .map_err(|e| e.to_string())?
    {
        let nf = row.map_err(|e| e.to_string())?;
        unspent.insert(
            <[u8; 32]>::try_from(nf.as_slice())
                .map_err(|_| "a nullifier of the wallet database is not 32 bytes".to_owned())?,
        );
    }
    drop(stmt);

    let mut hits = Vec::new();
    for tx in mempool
        .iter()
        .filter(|tx| tx.spends.iter().any(|nf| unspent.contains(nf)))
    {
        let raw: Option<Vec<u8>> = match read.query_row(
            "SELECT raw FROM transactions WHERE txid = ?1",
            params![&tx.txid[..]],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        ) {
            Ok(raw) => raw,
            Err(db_common::sqlite::rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.to_string()),
        };
        hits.push(Hit { txid: tx.txid, raw });
    }
    drop(read);
    Ok(Snapshot {
        scanned_height,
        birthday,
        own,
        other_pool_notes,
        hits,
    })
}

/// The highest scanned height, with the meaning of `ZCoinShieldedHistory::scanned_height` (the highest stored block,
/// or the birthday minus one while none is), and the birthday, with the meaning of `wallet_sync_start_height`.
fn heights(conn: &Connection) -> Result<(Option<u64>, Option<u64>), String> {
    let birthday: Option<i64> = conn
        .query_row("SELECT MIN(birthday_height) FROM accounts", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    let highest_block: Option<i64> = conn
        .query_row("SELECT MAX(height) FROM blocks", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    let to_height = |h: i64| u64::try_from(h).map_err(|_| "a negative height in the wallet database".to_owned());
    let birthday = birthday.map(to_height).transpose()?;
    let scanned = match highest_block {
        Some(height) => Some(to_height(height)?),
        None => birthday.map(|b| b.saturating_sub(1)),
    };
    Ok((scanned, birthday))
}

/// Whether the wallet holds a received note outside the Sapling pool. A compact mempool transaction carries only
/// Sapling nullifiers (R39.8.0bb), so the spend of such a note would be invisible to this source.
///
/// Every received-note table other than Sapling's is looked at, by name. The ARRR Ironwood wallet core
/// (`docs/plans/arrr-native-and-ironwood-pool.md`) is the step that must extend this rule once the wallet holds
/// notes of its pool and a compact mempool transaction can show their spends.
fn other_pool_notes(conn: &Connection) -> Result<bool, String> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name LIKE '%\\_received\\_notes' ESCAPE '\\' AND name <> 'sapling_received_notes'",
        )
        .map_err(|e| e.to_string())?;
    let tables = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    for table in tables {
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let has_rows: bool = conn
            .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {})", quoted), [], |row| {
                row.get(0)
            })
            .map_err(|e| e.to_string())?;
        if has_rows {
            return Ok(true);
        }
    }
    Ok(false)
}

enum Judgement {
    /// The transaction pays the script.
    Pays(ZTransaction),
    /// The transaction is an own send that does not pay the script.
    OtherSend,
    /// The wallet holds no bytes of it that can be read.
    Undecided,
}

/// Judges one mempool transaction that spends a note of the wallet (item 6).
///
/// The bytes the wallet database holds are read first. When it holds none, the own sends kept outside it are
/// consulted; that reader filters by script, so it returns a kept send only when that pays the script, and a kept
/// send that does not is never found and leaves the question undecided, which is safe.
fn judge_hit(
    history: &ZCoinShieldedHistory,
    ticker: &str,
    script_pubkey: &[u8],
    hit: &Hit,
    kept: &mut Option<Vec<ZTransaction>>,
) -> Judgement {
    if let Some(raw) = &hit.raw {
        return match read_tx(raw) {
            Ok(tx) if *tx.txid().as_ref() == hit.txid => {
                if pays_script(&tx, script_pubkey) {
                    Judgement::Pays(tx)
                } else {
                    Judgement::OtherSend
                }
            },
            _ => Judgement::Undecided,
        };
    }
    let kept = kept.get_or_insert_with(|| match history.kept_own_sends_containing_in_any_store(script_pubkey) {
        Ok(raws) => raws.iter().filter_map(|raw| read_tx(raw).ok()).collect(),
        Err(e) => {
            log::warn!(
                "ZCoin {}: the own sends kept outside the wallet database could not be read ({})",
                ticker,
                e
            );
            Vec::new()
        },
    });
    match kept.iter().find(|tx| *tx.txid().as_ref() == hit.txid) {
        Some(tx) if pays_script(tx, script_pubkey) => Judgement::Pays(tx.clone()),
        _ => Judgement::Undecided,
    }
}

#[cfg(test)] mod tests;
