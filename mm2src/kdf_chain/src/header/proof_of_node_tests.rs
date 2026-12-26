//! Tests of the proof-of-node header layout, version 100 (CRD ch.37 R37.5.12e (a), (b), (c), (e), (f), (g); (d), the
//! median-time query, is tested over a scripted server in the `coins` crate).
//!
//! The fixtures are bytes served by public Electrum servers of the Flux chain on 2026-12-17
//! (`blockchain.block.headers` / `blockchain.block.header`). The expected times and sizes are constants read from the
//! chain, and the expected hashes are taken over the served bytes here, not by the code under test.

use super::*;
use crypto::dhash256;
use hex::FromHex;

/// Heights 3221263 to 3221273, every header of version 100.
const WINDOW_V100: &str = include_str!("../test_data/pon_3221263_x11_v100.hex");
/// Heights 2019995 to 2020005: five version-4 headers, then six of version 100.
const WINDOW_CROSSING: &str = include_str!("../test_data/pon_2019995_x11_v4_to_v100.hex");
/// Height 2019999, the last version-4 header.
const LONE_V4: &str = include_str!("../test_data/pon_2019999_lone_v4.hex");
/// Height 2020000, the first version-100 header.
const LONE_V100: &str = include_str!("../test_data/pon_2020000_lone_v100.hex");

/// The bytes the identity hash of a proof-of-node header is taken over.
const HASHED_BYTES: usize = 144;

fn fixture(hex: &str) -> Vec<u8> { hex.trim().from_hex().expect("fixture is valid hex") }

/// The served bytes of each header of a list whose headers have the lengths `sizes`.
fn split<'a>(bytes: &'a [u8], sizes: &[usize]) -> Vec<&'a [u8]> {
    let mut rest = bytes;
    let pieces = sizes
        .iter()
        .map(|size| {
            let (head, tail) = rest.split_at(*size);
            rest = tail;
            head
        })
        .collect();
    assert!(rest.is_empty(), "the sizes cover the fixture");
    pieces
}

/// The chain's block hash of the served header `bytes`: without the block signature for version 100, the whole header
/// for version 4.
fn chain_hash(bytes: &[u8]) -> H256 {
    match bytes[0] {
        100 => dhash256(&bytes[..HASHED_BYTES]),
        4 => dhash256(bytes),
        other => panic!("unexpected version byte {other}"),
    }
}

/// Reads `served` as a list and checks sizes, times, re-encoding, hashes and the links between the headers.
fn assert_window(served: &[u8], sizes: [usize; 11], times: [u32; 11], v4_headers: usize) {
    let headers = read_header_list(layouts::DETECT, served, 11, 0).unwrap();
    assert_eq!(headers.iter().map(|h| h.time).collect::<Vec<_>>(), times);
    for (index, (header, piece)) in headers.iter().zip(split(served, &sizes)).enumerate() {
        let is_v4 = index < v4_headers;
        assert_eq!(header.version, if is_v4 { 4 } else { 100 }, "header {index}");
        // Version 4: the Equihash form, its solution after a one-byte length (52 bytes on this chain);
        // version 100: the proof-of-node form, its signature after a one-byte length. Either is the rest
        // of the header.
        if is_v4 {
            assert_eq!(usize::from(piece[140]), piece.len() - 141, "header {index}");
            assert!(matches!(header.nonce, BlockHeaderNonce::H256(_)), "header {index}");
        } else {
            assert_eq!(usize::from(piece[144]), piece.len() - 145, "header {index}");
            assert_eq!(header.nonce, BlockHeaderNonce::U32(0), "header {index}");
        }
        // Both forms have the 32-byte field before the time.
        assert_eq!(
            header.time,
            u32::from_le_bytes(piece[100..104].try_into().unwrap()),
            "header {index}"
        );
        assert_eq!(&header.raw()[..], piece, "header {index} re-encodes to its bytes");
        assert_eq!(header.hash(), chain_hash(piece), "header {index}");
        if index > 0 {
            assert_eq!(
                header.previous_header_hash,
                headers[index - 1].hash(),
                "header {index} names the header before it"
            );
        }
    }
}

/// R37.5.12e (a).
#[test]
fn a_window_of_version_100_headers_reads_at_its_true_boundaries() {
    let served = fixture(WINDOW_V100);
    assert_eq!(served.len(), 2372);
    assert_window(
        &served,
        [216, 216, 216, 215, 216, 216, 216, 216, 215, 215, 215],
        [
            1797536525, 1797536554, 1797536584, 1797536614, 1797536644, 1797536674, 1797536704, 1797536734, 1797536764,
            1797536794, 1797536824,
        ],
        0,
    );
}

/// R37.5.12e (b).
#[test]
fn a_window_across_the_change_from_version_4_reads_at_its_true_boundaries() {
    let served = fixture(WINDOW_CROSSING);
    assert_eq!(served.len(), 2257);
    assert_window(
        &served,
        [193, 193, 193, 193, 193, 215, 215, 216, 215, 215, 216],
        [
            1761414359, 1761414713, 1761415018, 1761415031, 1761415068, 1761415235, 1761415261, 1761415290, 1761415351,
            1761415412, 1761415440,
        ],
        5,
    );
}

/// R37.5.12e (c): each side of the change read alone; the two are linked.
#[test]
fn a_lone_header_on_each_side_of_the_change_round_trips() {
    let (before, after) = (fixture(LONE_V4), fixture(LONE_V100));
    let last_v4 = read_header(layouts::DETECT, &before, 0).unwrap();
    let first_v100 = read_header(layouts::DETECT, &after, 0).unwrap();
    assert_eq!((last_v4.version, first_v100.version), (4, 100));
    assert!(matches!(last_v4.nonce, BlockHeaderNonce::H256(_)));
    assert_eq!(&last_v4.raw()[..], &before[..]);
    assert_eq!(&first_v100.raw()[..], &after[..]);
    assert_eq!(first_v100.previous_header_hash, last_v4.hash());
    assert_eq!(first_v100.hash(), chain_hash(&after));

    // The fields sit where the layout puts them: the 32-byte field before the time, then the time and
    // the bits; after them the collateral outpoint (bytes 108 to 144) and the signature with its
    // one-byte length, which the layout reads to the end of the header.
    assert_eq!(first_v100.merkle_root_hash, H256::from(&after[36..68]));
    assert_eq!(first_v100.time, u32::from_le_bytes(after[100..104].try_into().unwrap()));
    assert_eq!(
        first_v100.bits,
        BlockHeaderBits::Compact(Compact::new(u32::from_le_bytes(after[104..108].try_into().unwrap())))
    );
    assert_eq!(first_v100.nonce, BlockHeaderNonce::U32(0), "the layout has no nonce");
    assert_eq!(usize::from(after[144]), after.len() - 145);
    let mut cut = after.clone();
    cut.pop();
    assert!(
        read_header(layouts::DETECT, &cut, 0).is_err(),
        "the signature is read whole"
    );
}

/// A standard 80-byte header; `fill` is every byte of its previous hash and Merkle root.
fn std80(version: u32, fill: u8, time: u32, nonce: u32) -> Vec<u8> {
    let mut bytes = version.to_le_bytes().to_vec();
    bytes.extend_from_slice(&[fill; 64]);
    bytes.extend_from_slice(&time.to_le_bytes());
    bytes.extend_from_slice(&0x1d00_ffffu32.to_le_bytes());
    bytes.extend_from_slice(&nonce.to_le_bytes());
    bytes
}

fn assert_std80(header: &BlockHeader, served: &[u8], nonce: u32) {
    assert_std80_fields(
        &HeaderFields {
            version: header.version,
            previous_header_hash: header.previous_header_hash,
            merkle_root_hash: header.merkle_root_hash,
            time: header.time,
            bits: header.bits.clone(),
            nonce: header.nonce.clone(),
        },
        served,
        nonce,
    );
    assert_eq!(header.raw().len(), 80);
    assert_eq!(&header.raw()[..], served, "the nonce is written back");
    assert_eq!(header.hash(), dhash256(served), "the hash covers all 80 bytes");
}

/// R37.5.12e (e): a standard chain on which a miner chose version 100, in one header or in all. Every fill byte is
/// tried, as some of them stand where the new layout has its signature length.
#[test]
fn standard_headers_of_version_100_are_read_as_80_bytes() {
    for fill in 0..=u8::MAX {
        let nonce = 0x0100_0000 | u32::from(fill);
        let lone = std80(100, fill, 1_700_000_000, nonce);
        let header = read_header(layouts::DETECT, &lone, 0).unwrap();
        assert_std80(&header, &lone, nonce);

        for count in [1, 2, 3, 11usize] {
            // `count` stands for "all of them".
            for chosen in 0..=count {
                let served: Vec<Vec<u8>> = (0..count)
                    .map(|index| {
                        let version = if chosen == count || chosen == index {
                            100
                        } else {
                            0x2000_0000
                        };
                        std80(version, fill, 1_700_000_000 + index as u32, index as u32)
                    })
                    .collect();
                let headers = read_header_list(layouts::DETECT, &served.concat(), count, 0).unwrap();
                assert_eq!(headers.len(), count);
                for (index, (header, bytes)) in headers.iter().zip(&served).enumerate() {
                    assert_eq!(header.time, 1_700_000_000 + index as u32);
                    assert_std80(header, bytes, index as u32);
                }
            }
        }
    }
}

/// R37.5.12a: exactly 100, not "100 or above": the same bytes under the neighbors of the value, and under values that
/// version-bits chains use, are not read with the new layout.
#[test]
fn only_the_version_value_100_selects_the_layout() {
    for version in [99u32, 101, 0x2000_0000, 0x2000_0064, u32::MAX] {
        let mut served = fixture(LONE_V100);
        served[..4].copy_from_slice(&version.to_le_bytes());
        assert!(
            read_header(layouts::DETECT, &served, 0).is_err(),
            "version {version:#x}"
        );
        let std = std80(version, 0x11, 1_700_000_000, 7);
        assert_std80(&read_header(layouts::DETECT, &std, 0).unwrap(), &std, 7);
    }
}

/// R37.5.12e (f).
#[test]
fn a_cut_list_a_spare_byte_and_an_oversized_signature_are_rejected() {
    for hex in [WINDOW_V100, WINDOW_CROSSING] {
        let served = fixture(hex);
        let read = |bytes: &[u8], count| read_header_list(layouts::DETECT, bytes, count, 0);
        assert!(read(&served[..served.len() - 1], 11).is_err(), "one byte short");
        assert!(read(&served[..served.len() - 215], 11).is_err(), "one header short");
        assert!(read(&served, 10).is_err(), "one header too many");
        let mut longer = served;
        longer.push(0);
        assert_eq!(read(&longer, 11), Err(serialization::Error::UnreadData));
    }

    let with_signature = |len: u16| {
        let mut bytes = fixture(LONE_V100)[..HASHED_BYTES].to_vec();
        bytes.push(0xfd);
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(&vec![0x30; usize::from(len)]);
        bytes
    };
    let at_the_bound = with_signature(4096);
    let header = read_header(layouts::DETECT, &at_the_bound, 0).unwrap();
    assert_eq!(&header.raw()[..], &at_the_bound[..]);
    assert_eq!(header.hash(), dhash256(&at_the_bound[..HASHED_BYTES]));
    assert_eq!(
        read_header(layouts::DETECT, &with_signature(4097), 0),
        Err(serialization::Error::MalformedData)
    );
}

/// R37.5.12e (g): the families with a reader of their own, and the parent header inside an AuxPoW proof.
#[test]
fn the_other_readers_do_not_take_the_layout() {
    let lone = fixture(LONE_V100);
    let window = fixture(WINDOW_V100);
    for variant in [
        layouts::QTUM,
        layouts::RIECOIN,
        layouts::KAWPOW_AUXPOW_MIXED,
        layouts::LBRY,
        layouts::PIVX,
        layouts::KERRIGAN,
    ] {
        assert!(read_header(variant, &lone, 0).is_err(), "{variant:?}");
        assert!(read_header_list(variant, &window, 11, 0).is_err(), "{variant:?}");
    }
    // A Qtum-family header of version 100 is the standard 80 bytes, as before.
    let std = std80(100, 0x22, 1_700_000_000, 9);
    assert_std80(&read_header(layouts::QTUM, &std, 0).unwrap(), &std, 9);

    // The parent of a merged-mined header: the proof ends with it, so a longer reading would fail.
    let mut merged = std80(0x0062_0104, 0x33, 1_700_000_001, 3);
    // Minimal parent coinbase: version, one input, one empty output, lock time.
    merged.extend_from_slice(&1u32.to_le_bytes());
    merged.push(1);
    merged.extend_from_slice(&[0; 32]);
    merged.extend_from_slice(&u32::MAX.to_le_bytes());
    merged.push(0);
    merged.extend_from_slice(&u32::MAX.to_le_bytes());
    merged.push(1);
    merged.extend_from_slice(&[0; 8 + 1 + 4]);
    merged.extend_from_slice(&[0x12; 32]); // parent block hash
    merged.extend_from_slice(&[0; 2 * (1 + 4)]); // two empty Merkle branches
    merged.extend_from_slice(&std);
    let header = read_header(layouts::DETECT, &merged, 0).unwrap();
    assert_eq!(&header.raw()[..], &merged[..]);
    let mut reader = serialization::Reader::new(&merged[80..]);
    let parent = layouts::auxpow::read_proof(&mut reader).expect("the AuxPoW proof");
    assert!(reader.is_finished(), "the proof ends with the parent's 80 bytes");
    assert_std80_fields(&parent, &std, 9);
}

/// The fields of a standard 80-byte header read from `served`.
fn assert_std80_fields(fields: &HeaderFields, served: &[u8], nonce: u32) {
    assert_eq!(fields.version, u32::from_le_bytes(served[..4].try_into().unwrap()));
    assert_eq!(fields.time, u32::from_le_bytes(served[68..72].try_into().unwrap()));
    assert_eq!(fields.nonce, BlockHeaderNonce::U32(nonce));
    assert!(matches!(fields.bits, BlockHeaderBits::Compact(_)));
}
