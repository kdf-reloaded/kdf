//! Tests of the LBRY and PIVX header readers (CRD ch.37 R37.5.2, R37.5.5, R37.5.6, R37.5.7) and of
//! the Qtum reader on real Runebase lists.
//!
//! The fixtures are real bytes served by public Electrum servers (see `test_data/README.md`). The
//! expected sizes, times and medians below are computed from the fixture bytes by the small
//! walkers of this file, not by the reader under test.

use super::*;
use crypto::dhash256;
use hex::FromHex;

const PIVX_FILES: [(&str, &str); 9] = [
    ("v3", include_str!("../test_data/pivx_100000_x11_v3.hex")),
    ("v3_to_v4", include_str!("../test_data/pivx_863780_x11_v3_to_v4.hex")),
    ("v4", include_str!("../test_data/pivx_1500000_x11_v4.hex")),
    ("v5", include_str!("../test_data/pivx_1900000_x11_v5.hex")),
    ("v6_to_v7", include_str!("../test_data/pivx_2153195_x11_v6_to_v7.hex")),
    ("v7", include_str!("../test_data/pivx_2400000_x11_v7.hex")),
    ("v7_to_v8", include_str!("../test_data/pivx_2700495_x11_v7_to_v8.hex")),
    ("v10_v11", include_str!("../test_data/pivx_3000000_x11_v10_v11.hex")),
    ("tip", include_str!("../test_data/pivx_5642858_x11_v11_tip.hex")),
];
const LBC_FILES: [&str; 4] = [
    include_str!("../test_data/lbc_1_x11.hex"),
    include_str!("../test_data/lbc_500000_x11.hex"),
    include_str!("../test_data/lbc_2000000_x11.hex"),
    include_str!("../test_data/lbc_2209626_x11_tip.hex"),
];
const RUNES_TIP: &str = include_str!("../test_data/runes_2953197_x11_qtum_tip.hex");
const RUNES_500K: &str = include_str!("../test_data/runes_500000_x11_qtum.hex");

fn fixture(hex: &str) -> Vec<u8> { hex.trim().from_hex().expect("fixture is valid hex") }

fn u32_at(bytes: &[u8], at: usize) -> u32 { u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) }

/// The size of the PIVX header at the start of `bytes`, from its version by the chapter's rule.
fn pivx_size(bytes: &[u8]) -> usize {
    match u32_at(bytes, 0) {
        4..=6 | 8.. => 112,
        _ => 80,
    }
}

/// Qtum header size at the start of `bytes`: 80 + 32 + 32 + 36, then a compact-size signature
/// (one-byte prefix in these fixtures).
fn qtum_size(bytes: &[u8]) -> usize {
    let sig_len_at = 180;
    assert!(bytes[sig_len_at] < 0xfd, "one-byte compact size");
    sig_len_at + 1 + usize::from(bytes[sig_len_at])
}

fn split(bytes: &[u8], size: fn(&[u8]) -> usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (head, tail) = rest.split_at(size(rest));
        out.push(head);
        rest = tail;
    }
    out
}

/// Time of a header: bytes 68..72 in std-80 based layouts, 100..104 after the LBRY claim-trie root.
fn time_of(header: &[u8], at: usize) -> u32 { u32_at(header, at) }

fn median_of(mut times: Vec<u32>) -> u32 {
    times.sort_unstable();
    times[times.len() / 2]
}

#[test]
fn pivx_every_era_window_reads_with_exact_sizes_and_bytes() {
    for (name, hex) in PIVX_FILES {
        let served = fixture(hex);
        let pieces = split(&served, pivx_size);
        assert_eq!(pieces.len(), 11, "{name}");
        let headers = read_header_list(layouts::PIVX, &served, 11, 0).unwrap();
        assert_eq!(headers.len(), 11, "{name}");
        for (header, piece) in headers.iter().zip(&pieces) {
            assert_eq!(
                &header.raw()[..],
                *piece,
                "{name}: re-encoding reproduces the served bytes"
            );
            assert_eq!(header.time, time_of(piece, 68), "{name}");
            // The 32-byte field follows the version: 112 bytes for 4 to 6 and 8 and above.
            assert_eq!(
                matches!(header.version, 4..=6 | 8..),
                header.raw().len() == 112,
                "{name}"
            );
            assert_eq!(
                header.hash(),
                dhash256(piece),
                "{name}: identity is dSHA256 of the served bytes"
            );
        }
        // Each header alone, too.
        for piece in &pieces {
            let one = read_header(layouts::PIVX, piece, 0).unwrap();
            assert_eq!(&one.raw()[..], *piece, "{name}");
        }
    }
}

#[test]
fn pivx_boundary_windows_have_the_expected_size_mix() {
    let sizes = |hex: &str| -> Vec<usize> { split(&fixture(hex), pivx_size).iter().map(|p| p.len()).collect() };
    let (a, b, c) = (PIVX_FILES[1].1, PIVX_FILES[4].1, PIVX_FILES[6].1);
    assert_eq!(sizes(a), [vec![80; 7], vec![112; 4]].concat());
    assert_eq!(sizes(b), [vec![112; 5], vec![80; 6]].concat());
    assert_eq!(sizes(c), [vec![80; 5], vec![112; 6]].concat());
    // Versions as the README states them.
    let versions = |hex: &str| -> Vec<u32> { split(&fixture(hex), pivx_size).iter().map(|p| u32_at(p, 0)).collect() };
    assert_eq!(versions(a), [vec![3; 7], vec![4; 4]].concat());
    assert_eq!(versions(b), [vec![6; 5], vec![7; 6]].concat());
    assert_eq!(versions(c), [vec![7; 5], vec![8; 6]].concat());
}

#[test]
fn pivx_tip_window_median_is_the_median_of_the_eleven_times() {
    let served = fixture(PIVX_FILES[8].1);
    let times: Vec<u32> = split(&served, pivx_size).iter().map(|p| time_of(p, 68)).collect();
    let parsed: Vec<u32> = read_header_list(layouts::PIVX, &served, 11, 0)
        .unwrap()
        .iter()
        .map(|h| h.time)
        .collect();
    assert_eq!(parsed, times);
    assert_eq!(median_of(parsed), median_of(times));
}

#[test]
fn pivx_version_4_112_bytes_is_the_pivx_layout_not_equihash() {
    let served = fixture(PIVX_FILES[2].1);
    let first = &served[..112];
    assert_eq!(u32_at(first, 0), 4);
    let header = read_header(layouts::PIVX, first, 0).unwrap();
    // The standard 80 bytes with their time and 32-bit nonce, then the 32-byte field.
    assert_eq!(header.raw().len(), 112);
    assert_eq!(header.time, time_of(first, 68));
    assert_eq!(header.nonce, BlockHeaderNonce::U32(u32_at(first, 76)));
    assert!(matches!(header.bits, BlockHeaderBits::Compact(_)));
    assert_eq!(&header.raw()[..], first);
    // The default reader (no chain_variant) still reads version 4 as Equihash and so rejects it,
    // exactly as before.
    assert!(read_header(layouts::DETECT, first, 0).is_err());
    assert!(read_header_list(layouts::DETECT, &served, 11, 0).is_err());
}

#[test]
fn the_default_reader_is_unchanged_on_pivx_bytes() {
    // 80-byte eras read as standard headers; the 112-byte eras are rejected (version 4 is
    // Equihash-shaped; the others leave 32 bytes unread).
    for (name, ok) in [("v3", true), ("v7", true), ("v4", false), ("v5", false), ("tip", false)] {
        let hex = PIVX_FILES.iter().find(|(n, _)| *n == name).unwrap().1;
        let served = fixture(hex);
        assert_eq!(read_header_list(layouts::DETECT, &served, 11, 0).is_ok(), ok, "{name}");
    }
}

#[test]
fn pivx_rejects_malformed_lists_and_headers() {
    let served = fixture(PIVX_FILES[7].1); // 11 x 112
    let pivx = layouts::PIVX;
    let mut trailing = served.clone();
    trailing.push(0);
    assert!(read_header_list(pivx, &trailing, 11, 0).is_err());
    assert!(read_header_list(pivx, &served[..served.len() - 1], 11, 0).is_err());
    // One header short: bytes of 10, count 11, and the reverse.
    assert!(read_header_list(pivx, &served[..10 * 112], 11, 0).is_err());
    assert!(read_header_list(pivx, &served, 10, 0).is_err());
    assert!(read_header_list(pivx, &served, 12, 0).is_err());
    assert!(read_header_list(pivx, &[], 11, 0).is_err());
    // A version-7 header served with 112 bytes is not std-80 and is not 80 bytes: rejected.
    let v7 = fixture(PIVX_FILES[5].1);
    let mut padded = v7[..80].to_vec();
    padded.extend_from_slice(&[0u8; 32]);
    assert!(read_header(pivx, &padded, 0).is_err());
    // A 112-byte header cut to 100 bytes.
    assert!(read_header(pivx, &served[..100], 0).is_err());
    // Trailing byte on a lone header.
    assert!(read_header(pivx, &served[..113], 0).is_err());
}

#[test]
fn pivx_structural_guard_rereads_exactly_80_byte_input_as_std_80() {
    // R37.5.6 applies to the version-chosen trailing field: a version-4 header served as exactly
    // 80 bytes is read as std-80 (a stripped header), and a list of exactly count x 80 bytes is
    // re-read with every header as std-80.
    let served = fixture(PIVX_FILES[2].1);
    let short = &served[..80];
    let header = read_header(layouts::PIVX, short, 0).unwrap();
    assert_eq!(header.raw().len(), 80);
    assert_eq!(&header.raw()[..], short);
    let eighty: Vec<u8> = served.chunks(112).flat_map(|c| c[..80].to_vec()).collect();
    assert_eq!(eighty.len(), 11 * 80);
    let headers = read_header_list(layouts::PIVX, &eighty, 11, 0).unwrap();
    assert!(headers.iter().all(|h| h.version == 4 && h.raw().len() == 80));
    assert_eq!(reencode(&headers), eighty);
    // 79 or 81 bytes get no re-read.
    assert!(read_header(layouts::PIVX, &served[..79], 0).is_err());
    assert!(read_header(layouts::PIVX, &served[..81], 0).is_err());
}

fn reencode(headers: &[BlockHeader]) -> Vec<u8> { headers.iter().flat_map(|h| h.raw().to_vec()).collect() }

#[test]
fn lbc_windows_read_unconditionally_at_112_bytes() {
    for hex in LBC_FILES {
        let served = fixture(hex);
        assert_eq!(served.len(), 11 * 112);
        let headers = read_header_list(layouts::LBRY, &served, 11, 0).unwrap();
        for (header, piece) in headers.iter().zip(served.chunks(112)) {
            assert_eq!(header.version, 0x2000_0000);
            // The claim-trie root sits after the Merkle root, so the time follows it at byte 100.
            assert_eq!(header.merkle_root_hash.as_slice(), &piece[36..68]);
            assert_eq!(header.time, time_of(piece, 100));
            assert_eq!(header.nonce, BlockHeaderNonce::U32(u32_at(piece, 108)));
            assert_eq!(&header.raw()[..], piece);
            assert_eq!(header.hash(), dhash256(piece));
            // Not read as Qtum, AuxPoW, KawPoW or Firo by its version value: 112 bytes exactly.
            assert_eq!(header.raw().len(), 112);
        }
        let one = read_header(layouts::LBRY, &served[..112], 0).unwrap();
        assert_eq!(&one.raw()[..], &served[..112]);
    }
}

#[test]
fn lbc_tip_window_median_is_the_median_of_the_eleven_times() {
    let served = fixture(LBC_FILES[3]);
    let times: Vec<u32> = served.chunks(112).map(|p| time_of(p, 100)).collect();
    let parsed: Vec<u32> = read_header_list(layouts::LBRY, &served, 11, 0)
        .unwrap()
        .iter()
        .map(|h| h.time)
        .collect();
    assert_eq!(parsed, times);
    assert_eq!(median_of(parsed), median_of(times));
}

#[test]
fn lbc_has_no_std_80_reread_and_rejects_malformed_input() {
    // R37.5.6: the guard does not apply to a layout the family fixes unconditionally.
    let served = fixture(LBC_FILES[0]);
    let lbc = layouts::LBRY;
    let eighty: Vec<u8> = served.chunks(112).flat_map(|c| c[..80].to_vec()).collect();
    assert!(read_header_list(lbc, &eighty, 11, 0).is_err());
    assert!(read_header(lbc, &served[..80], 0).is_err());
    let mut trailing = served.clone();
    trailing.push(0);
    assert!(read_header_list(lbc, &trailing, 11, 0).is_err());
    assert!(read_header_list(lbc, &served[..served.len() - 1], 11, 0).is_err());
    assert!(read_header_list(lbc, &served[..10 * 112], 11, 0).is_err());
    assert!(read_header_list(lbc, &served, 10, 0).is_err());
    assert!(read_header_list(lbc, &served, 12, 0).is_err());
    assert!(read_header(lbc, &served[..113], 0).is_err());
}

#[test]
fn qtum_reads_the_real_runebase_lists_exactly() {
    for (hex, size, tip) in [(RUNES_TIP, 246, true), (RUNES_500K, 251, false)] {
        let served = fixture(hex);
        assert_eq!(served.len(), 11 * size, "tip={tip}");
        let pieces = split(&served, qtum_size);
        assert_eq!(pieces.len(), 11);
        assert!(pieces.iter().all(|p| p.len() == size));
        let headers = read_header_list(layouts::QTUM, &served, 11, 0)
            .unwrap_or_else(|e| panic!("the Qtum reader rejects the Runebase list (tip={tip}): {e:?}"));
        let times: Vec<u32> = pieces.iter().map(|p| time_of(p, 68)).collect();
        assert_eq!(headers.iter().map(|h| h.time).collect::<Vec<_>>(), times);
        assert_eq!(reencode(&headers), served, "exact byte consumption and re-encoding");
        assert_eq!(median_of(headers.iter().map(|h| h.time).collect()), median_of(times));
        // Read in the Qtum form: the standard 80 bytes, the two roots, the stake outpoint and the
        // signature with its length.
        assert!(headers
            .iter()
            .all(|h| h.version == 0x2000_0000 && h.raw().len() == size));
        let one = read_header(layouts::QTUM, pieces[0], 0).unwrap();
        assert_eq!(&one.raw()[..], pieces[0]);
        // Wrong count or a trailing byte is rejected whole.
        assert!(read_header_list(layouts::QTUM, &served, 10, 0).is_err());
        let mut trailing = served.clone();
        trailing.push(0);
        assert!(read_header_list(layouts::QTUM, &trailing, 11, 0).is_err());
    }
}
