//! Equivalence of today's reader (the test-only copy in `legacy_for_equivalence`) and the layouts with
//! their driver, over public chain headers of the Electrum survey of 2026-12-17 (plan
//! `docs/plans/utxo-header-layouts.md`, *Tests*, first bullet), plus the linkage proof of the
//! merged-mining identity hash (CRD ch.37 R37.5.7).
//!
//! Ignored: it reads the survey from files outside the repository, named by environment variables:
//!
//! - `KDF_HEADER_SURVEY_HDR`: `hdr.json`, per coin the latest headers (`list`, `count`, `height`) and the
//!   tip (`tip`);
//! - `KDF_HEADER_SURVEY_HIST`: `hist.json`, per coin up to 31 single headers `[height, length, version,
//!   time, hex]` (the hex holds at most the first 200 bytes);
//! - `KDF_HEADER_SURVEY_COINS`: the coins file, for each coin's selection keys.
//!
//! Run: `cargo test -p kdf_chain --lib header_survey_equivalence -- --ignored --nocapture`.

use super::driver::{read_served, ServedHeader};
use super::layout::{HeaderIdentity, HeaderLayout};
use super::layouts;
use super::legacy_for_equivalence as legacy;
use super::BlockHeader;
use crypto::dhash256;
use hex::FromHex;
use serde_json::Value;
use serialization::{CoinVariant, Reader};
use std::collections::BTreeMap;

/// The range check of the time-only read (coins `header_time_only`, CRD ch.37 R37.5.10d).
const EARLIEST_PLAUSIBLE_TIME: u64 = 1_230_768_000;
const CLOCK_SLACK_SECS: u64 = 86_400;
/// Where the time-only read takes a header's time (R37.5.10a).
const TIME_OFFSET: usize = 68;

/// The structural fallback of the coins layer (CRD ch.37 R37.5.9e), in its order.
const OLD_CASCADE: [CoinVariant; 2] = [CoinVariant::Riecoin, CoinVariant::KawpowAuxpowMixed];
const NEW_CASCADE: [&str; 2] = ["riecoin", "kawpow_auxpow_mixed"];

const ALL_VARIANTS: [CoinVariant; 7] = [
    CoinVariant::Standard,
    CoinVariant::Qtum,
    CoinVariant::Riecoin,
    CoinVariant::KawpowAuxpowMixed,
    CoinVariant::Lbc,
    CoinVariant::Pivx,
    CoinVariant::Kerrigan,
];

/// A coin's layout as the coins layer selects it today (`HeaderReadPolicy::for_conf`), on both sides.
struct Selection {
    label: String,
    old: CoinVariant,
    new: &'static dyn HeaderLayout,
    /// The coin has no `header_layout` key and its family is `"BTC"` (the default node switch).
    fallback: bool,
}

/// Today's reader of a `chain_variant` value (coins `ChainVariant::reader`).
fn old_of_chain_variant(value: &str) -> CoinVariant {
    match value {
        "QTUM" => CoinVariant::Qtum,
        "LBC" => CoinVariant::Lbc,
        "PIVX" => CoinVariant::Pivx,
        "KRGN" => CoinVariant::Kerrigan,
        "BTC" | "PPC" | "RICK" | "MORTY" | "RVN" => CoinVariant::Standard,
        other => panic!("unknown chain_variant {other}"),
    }
}

fn select(coin: &Value) -> Selection {
    let protocol = &coin["protocol"];
    let header_layout = protocol.get("header_layout").and_then(Value::as_str);
    let chain_variant = protocol.get("chain_variant").and_then(Value::as_str);
    let protocol_type = protocol.get("type").and_then(Value::as_str);
    let (label, old, new) = if let Some(name) = header_layout {
        let old = CoinVariant::from_header_layout(name).expect("known header_layout");
        (
            format!("header_layout={name}"),
            old,
            layouts::by_name(name).expect("layout"),
        )
    } else if let Some(name) = chain_variant {
        let old = old_of_chain_variant(name);
        (
            format!("chain_variant={name}"),
            old,
            layouts::by_name(name).expect("layout"),
        )
    } else if matches!(protocol_type, Some("QTUM") | Some("QRC20")) {
        (
            "protocol=QTUM".to_owned(),
            CoinVariant::Qtum,
            layouts::by_name("QTUM").expect("layout"),
        )
    } else {
        ("default".to_owned(), CoinVariant::Standard, layouts::default_layout())
    };
    Selection {
        label,
        old,
        new,
        fallback: header_layout.is_none() && chain_variant.unwrap_or("BTC") == "BTC",
    }
}

/// The result of a read under a selection, the fallback included: which reader read it (0 the
/// selected one, 1 and 2 the cascade), or why nothing did.
#[derive(Debug)]
enum Outcome<T> {
    Read { by: usize, value: T },
    Rejected,
    Ambiguous,
}

fn with_fallback<T>(fallback: bool, read: impl Fn(usize) -> Option<T>) -> Outcome<T> {
    if let Some(value) = read(0) {
        return Outcome::Read { by: 0, value };
    }
    if !fallback {
        return Outcome::Rejected;
    }
    let mut fits: Vec<(usize, T)> = (1..=OLD_CASCADE.len())
        .filter_map(|i| read(i).map(|v| (i, v)))
        .collect();
    match fits.len() {
        0 => Outcome::Rejected,
        1 => {
            let (by, value) = fits.remove(0);
            Outcome::Read { by, value }
        },
        _ => Outcome::Ambiguous,
    }
}

fn kind<T>(outcome: &Outcome<T>) -> String {
    match outcome {
        Outcome::Read { by, .. } => format!("read by {by}"),
        Outcome::Rejected => "rejected".to_owned(),
        Outcome::Ambiguous => "ambiguous".to_owned(),
    }
}

#[derive(Default)]
struct CoinStats {
    headers: usize,
    truncated_singles: usize,
    identity_changed: usize,
    identity_not_known: usize,
    links_checked: usize,
    links_held: usize,
    links_held_by_todays_hash: usize,
    changed_without_successor: usize,
}

#[derive(Default)]
struct Totals {
    coins: usize,
    reads: usize,
    headers: usize,
    mismatches: Vec<String>,
    link_failures: Vec<String>,
    cross_reads: usize,
    cross_headers: usize,
    deserialize_reads: usize,
}

fn number(value: &Value) -> u64 {
    match value {
        Value::Number(n) => n.as_u64().expect("unsigned number"),
        Value::String(s) => s.parse().expect("number in a string"),
        other => panic!("not a number: {other}"),
    }
}

fn hex_bytes(value: &Value) -> Vec<u8> { value.as_str().expect("hex string").from_hex().expect("valid hex") }

fn load(var: &str) -> Value {
    let path = std::env::var(var).unwrap_or_else(|_| panic!("set {var} (see the module documentation)"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Compares one read of the old and the new side, header by header. `layout` is the new side's layout
/// that read it; `linkage` is set for a list, whose headers are consecutive.
#[allow(clippy::too_many_arguments)]
fn compare(
    what: &str,
    old: &Outcome<Vec<BlockHeader>>,
    new: &Outcome<Vec<ServedHeader<'_>>>,
    new_layout_of: impl Fn(usize) -> &'static dyn HeaderLayout,
    linkage: bool,
    stats: &mut CoinStats,
    totals: &mut Totals,
) {
    totals.reads += 1;
    let (old_by, old_headers, new_by, new_headers) = match (old, new) {
        (Outcome::Read { by: a, value: x }, Outcome::Read { by: b, value: y }) => (*a, x, *b, y),
        (Outcome::Rejected, Outcome::Rejected) | (Outcome::Ambiguous, Outcome::Ambiguous) => return,
        _ => {
            totals
                .mismatches
                .push(format!("{what}: old {}, new {}", kind(old), kind(new)));
            return;
        },
    };
    if old_by != new_by || old_headers.len() != new_headers.len() {
        totals.mismatches.push(format!(
            "{what}: old read by {old_by} gave {} headers, new read by {new_by} gave {}",
            old_headers.len(),
            new_headers.len()
        ));
        return;
    }
    let layout = new_layout_of(new_by);
    for (i, (old_header, (new_header, served))) in old_headers.iter().zip(new_headers).enumerate() {
        stats.headers += 1;
        totals.headers += 1;
        let at = format!("{what} #{i}");
        let fields = [
            ("version", old_header.version == new_header.version),
            (
                "previous hash",
                old_header.previous_header_hash == new_header.previous_header_hash,
            ),
            (
                "Merkle root",
                old_header.merkle_root_hash == new_header.merkle_root_hash,
            ),
            ("time", old_header.time == new_header.time),
            ("bits", old_header.bits == new_header.bits),
            ("nonce", old_header.nonce == new_header.nonce),
            ("hash", old_header.hash() == new_header.hash()),
            ("every field", old_header == new_header),
            ("served bytes", &old_header.raw()[..] == *served),
        ];
        for (name, same) in fields {
            if !same {
                totals.mismatches.push(format!("{at}: {name} differs"));
            }
        }
        let todays_hash = old_header.hash();
        let identity = layout.identity(served);
        let consistent = match identity {
            HeaderIdentity::MergedMiningBase => old_header.aux_pow.is_some(),
            HeaderIdentity::WithoutBlockSignature => old_header.proof_of_node.is_some(),
            HeaderIdentity::WholeHeader => old_header.aux_pow.is_none() && old_header.proof_of_node.is_none(),
            HeaderIdentity::NotKnown => true,
        };
        if !consistent {
            totals
                .mismatches
                .push(format!("{at}: identity {identity:?} does not match the form read"));
        }
        match identity.hashed_bytes(served).map(dhash256) {
            None => stats.identity_not_known += 1,
            Some(hash) if identity == HeaderIdentity::MergedMiningBase => {
                stats.identity_changed += 1;
                if !linkage {
                    continue;
                }
                match new_headers.get(i + 1) {
                    None => stats.changed_without_successor += 1,
                    Some((next, _)) => {
                        stats.links_checked += 1;
                        if next.previous_header_hash == hash {
                            stats.links_held += 1;
                        } else {
                            totals.link_failures.push(at.clone());
                        }
                        if next.previous_header_hash == todays_hash {
                            stats.links_held_by_todays_hash += 1;
                        }
                    },
                }
            },
            Some(hash) => {
                if hash != todays_hash {
                    totals
                        .mismatches
                        .push(format!("{at}: identity {identity:?} gives another hash than today's"));
                }
            },
        }
    }
}

fn read_old_list(bytes: &[u8], count: usize, sel: &Selection) -> Outcome<Vec<BlockHeader>> {
    with_fallback(sel.fallback, |i| {
        let variant = if i == 0 { sel.old } else { OLD_CASCADE[i - 1] };
        legacy::list_from_served_bytes(bytes, count, variant).ok()
    })
}

fn read_old_one(bytes: &[u8], sel: &Selection) -> Outcome<Vec<BlockHeader>> {
    with_fallback(sel.fallback, |i| {
        let variant = if i == 0 { sel.old } else { OLD_CASCADE[i - 1] };
        legacy::from_served_bytes(bytes, variant)
            .ok()
            .map(|header| vec![header])
    })
}

fn new_layout(sel: &Selection, i: usize) -> &'static dyn HeaderLayout {
    if i == 0 {
        sel.new
    } else {
        layouts::by_name(NEW_CASCADE[i - 1]).expect("cascade layout")
    }
}

fn read_new<'a>(
    bytes: &'a [u8],
    count: usize,
    height: u64,
    in_list: bool,
    sel: &Selection,
) -> Outcome<Vec<ServedHeader<'a>>> {
    with_fallback(sel.fallback, |i| {
        read_served(new_layout(sel, i), bytes, count, height, in_list).ok()
    })
}

/// The step 2 of the time-only read (coins `header_time_only::even_split` and `check_times`): the
/// stride and whether every time at byte 68 passes the range check.
fn time_only_step2(bytes: &[u8], count: usize, now: u64) -> Option<(usize, bool)> {
    if count.is_multiple_of(2) || !bytes.len().is_multiple_of(count) {
        return None;
    }
    let stride = bytes.len() / count;
    if !(80..=4096).contains(&stride) {
        return None;
    }
    let plausible = (0..count).all(|i| {
        let at = i * stride + TIME_OFFSET;
        let time = u64::from(u32::from_le_bytes([
            bytes[at],
            bytes[at + 1],
            bytes[at + 2],
            bytes[at + 3],
        ]));
        time >= EARLIEST_PLAUSIBLE_TIME && time <= now + CLOCK_SLACK_SECS
    });
    Some((stride, plausible))
}

/// The `deserialize::<BlockHeader>` path (default layout without the retry; Qtum with the Qtum variant).
fn compare_deserialize(what: &str, bytes: &[u8], totals: &mut Totals) {
    for variant in [CoinVariant::Standard, CoinVariant::Qtum] {
        totals.deserialize_reads += 1;
        let old = legacy::deserialize(bytes, variant).ok();
        let mut reader = Reader::new_with_coin_variant(bytes, variant);
        let new = reader.read::<BlockHeader>().ok().filter(|_| reader.is_finished());
        if old != new {
            totals
                .mismatches
                .push(format!("{what}: deserialize with {variant:?} differs"));
        }
    }
}

#[test]
#[ignore]
fn header_survey_equivalence() {
    let hdr = load("KDF_HEADER_SURVEY_HDR");
    let hist = load("KDF_HEADER_SURVEY_HIST");
    let coins: BTreeMap<String, Value> = load("KDF_HEADER_SURVEY_COINS")
        .as_array()
        .expect("coins array")
        .iter()
        .map(|coin| (coin["coin"].as_str().expect("ticker").to_owned(), coin.clone()))
        .collect();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs();

    let mut totals = Totals::default();
    let mut time_only = Vec::new();
    let mut linkage_rows = Vec::new();
    for (ticker, survey) in hdr.as_object().expect("hdr object") {
        if survey.get("err").is_some() {
            continue;
        }
        let coin = coins
            .get(ticker)
            .unwrap_or_else(|| panic!("{ticker} is not in the coins file"));
        let sel = select(coin);
        totals.coins += 1;
        let mut stats = CoinStats::default();

        // The list of the latest headers, under the coin's selection with the fallback.
        let list = hex_bytes(&survey["list"]);
        let count = number(&survey["count"]) as usize;
        let tip_height = number(&survey["height"]);
        let start = (tip_height + 1).saturating_sub(count as u64);
        let old = read_old_list(&list, count, &sel);
        let new = read_new(&list, count, start, true, &sel);
        let list_kind = kind(&old);
        let what = format!("{ticker} list from {start}");
        compare(
            &what,
            &old,
            &new,
            |i| new_layout(&sel, i),
            true,
            &mut stats,
            &mut totals,
        );
        if !matches!(old, Outcome::Read { .. }) {
            time_only.push(format!(
                "{ticker} ({}): list {list_kind}, {} bytes for {count}; step 2: {:?}",
                sel.label,
                list.len(),
                time_only_step2(&list, count, now)
            ));
        }

        // The tip and the history singles.
        let mut singles = vec![(tip_height, hex_bytes(&survey["tip"]), false)];
        if let Some(rows) = hist.get(ticker).and_then(Value::as_array) {
            for row in rows {
                let row = row.as_array().expect("history row");
                let bytes = hex_bytes(&row[4]);
                let truncated = number(&row[1]) as usize > bytes.len();
                singles.push((number(&row[0]), bytes, truncated));
            }
        }
        for (height, bytes, truncated) in &singles {
            if *truncated {
                stats.truncated_singles += 1;
            }
            let what = format!("{ticker} single at {height}");
            let old = read_old_one(bytes, &sel);
            let new = read_new(bytes, 1, *height, false, &sel);
            compare(
                &what,
                &old,
                &new,
                |i| new_layout(&sel, i),
                false,
                &mut stats,
                &mut totals,
            );
            compare_deserialize(&what, bytes, &mut totals);
        }

        // Every layout of the table over the same bytes, without the fallback.
        for variant in ALL_VARIANTS {
            let pinned = Selection {
                label: format!("{variant:?}"),
                old: variant,
                new: layouts::for_variant(variant),
                fallback: false,
            };
            let mut scratch = CoinStats::default();
            let mut cross = Totals::default();
            let old = read_old_list(&list, count, &pinned);
            let new = read_new(&list, count, start, true, &pinned);
            let what = format!("{ticker} list as {}", pinned.label);
            compare(
                &what,
                &old,
                &new,
                |i| new_layout(&pinned, i),
                true,
                &mut scratch,
                &mut cross,
            );
            for (height, bytes, _) in &singles {
                let what = format!("{ticker} single at {height} as {}", pinned.label);
                let old = read_old_one(bytes, &pinned);
                let new = read_new(bytes, 1, *height, false, &pinned);
                compare(
                    &what,
                    &old,
                    &new,
                    |i| new_layout(&pinned, i),
                    false,
                    &mut scratch,
                    &mut cross,
                );
            }
            totals.cross_reads += cross.reads;
            totals.cross_headers += cross.headers;
            totals.mismatches.extend(cross.mismatches);
            totals.link_failures.extend(cross.link_failures);
        }

        println!(
            "{ticker:<10} {:<22} list {:<10} headers {:>3} singles {:>2} (truncated {:>2}) identity changed {:>2} \
             not known {:>2}",
            sel.label,
            list_kind,
            stats.headers,
            singles.len(),
            stats.truncated_singles,
            stats.identity_changed,
            stats.identity_not_known,
        );
        if stats.identity_changed > 0 {
            linkage_rows.push(format!(
                "{ticker}: merged-mining links checked {}, held {}, held by today's hash {}, changed headers \
                 without a successor {}",
                stats.links_checked, stats.links_held, stats.links_held_by_todays_hash, stats.changed_without_successor
            ));
        }
    }

    println!("\nTime-only read needed (selected read fails on both sides):");
    for row in &time_only {
        println!("  {row}");
    }
    println!("\nMerged-mining identity (first 80 bytes) linkage:");
    for row in &linkage_rows {
        println!("  {row}");
    }
    println!(
        "\ncoins {}, reads under the selection {}, headers compared {}; reads over every layout {}, headers {}; \
         deserialize reads {}; mismatches {}; link failures {}",
        totals.coins,
        totals.reads,
        totals.headers,
        totals.cross_reads,
        totals.cross_headers,
        totals.deserialize_reads,
        totals.mismatches.len(),
        totals.link_failures.len()
    );
    for mismatch in totals.mismatches.iter().take(50) {
        println!("  MISMATCH {mismatch}");
    }
    // A coin whose links do not hold keeps today's hash: reported, not failed here (the brief of L1).
    let mut failing: BTreeMap<&str, usize> = BTreeMap::new();
    for failure in &totals.link_failures {
        let ticker = failure.split(' ').next().unwrap_or_default();
        *failing.entry(ticker).or_default() += 1;
    }
    for (ticker, failures) in &failing {
        println!("  LINKS DO NOT HOLD for {ticker}: {failures} failed links (selection and every layout)");
    }
    assert!(totals.mismatches.is_empty(), "{} mismatches", totals.mismatches.len());
}
