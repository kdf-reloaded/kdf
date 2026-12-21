//! The layouts one by one on real headers, the table, the driver, and standard headers whose version
//! value names another form (plan `docs/plans/utxo-header-layouts.md`, *Tests*; CRD ch.37 §37.5).
//!
//! The fixtures under `test_data/survey_2026-12-17/` are public chain headers from the Electrum survey of
//! 2026-12-17, as the servers of the coins file served them: `<file>_<coin>_<first height>_x11.hex` is
//! a `blockchain.block.headers` list of 11 headers, `<file>_<coin>_<height>_lone.hex` a single header.
//! The first word of the name is the file of `layouts/` the fixture is for.

use super::driver::{read_served, ServedHeader};
use super::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use super::layouts::{self, auxpow, bitcoin, LAYOUTS};
use super::{read_header, read_header_list, BlockHeader, BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use crypto::dhash256;
use hex::FromHex;
use primitives::hash::H256;
use serialization::Reader;
use std::sync::Mutex;

fn fixture(hex: &str) -> Vec<u8> { hex.trim().from_hex().expect("fixture is valid hex") }

fn layout(name: &str) -> &'static dyn HeaderLayout { layouts::by_name(name).expect("a layout of the table") }

/// Where the time field of a header sits: byte 68 in the standard 80 bytes, byte 100 behind a 32-byte
/// field before the time (the Equihash and proof-of-node forms, LBRY, Kerrigan's Equihash form).
const TIME_AT_68: usize = 68;
const TIME_AT_100: usize = 100;

fn time_at(served: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([served[at], served[at + 1], served[at + 2], served[at + 3]])
}

/// The double SHA-256 the layout's identity rule gives for `served`.
fn identity_hash(layout: &dyn HeaderLayout, served: &[u8]) -> Option<H256> {
    layout.identity(served).hashed_bytes(served).map(dhash256)
}

/// Reads a list fixture with `layout` from `start`, and checks what every layout must give: `count`
/// headers, each written back as exactly the bytes it was served as, the time at `time_offset(header)`
/// of its served bytes, the same headers from the public list reader, and, with `links`, each header's
/// identity hash as the next header's previous hash.
fn read_window<'a>(
    layout: &dyn HeaderLayout,
    bytes: &'a [u8],
    start: u64,
    time_offset: impl Fn(&BlockHeader) -> usize,
    links: bool,
) -> Vec<ServedHeader<'a>> {
    let read = read_served(layout, bytes, 11, start, true).expect("the window reads");
    assert_eq!(read.len(), 11);
    for (header, served) in &read {
        assert_eq!(&header.raw()[..], *served);
        assert_eq!(header.time, time_at(served, time_offset(header)));
    }
    let public: Vec<BlockHeader> = read.iter().map(|(header, _)| header.clone()).collect();
    assert_eq!(read_header_list(layout, bytes, 11, start).unwrap(), public);
    if links {
        for pair in read.windows(2) {
            let hash = identity_hash(layout, pair[0].1).expect("an identity is known");
            assert_eq!(pair[1].0.previous_header_hash, hash);
        }
    }
    read
}

/// Reads a single fixture with `layout` at `height` and checks it as [`read_window`] checks a header.
fn read_lone(layout: &dyn HeaderLayout, bytes: &[u8], height: u64, time_offset: usize) -> BlockHeader {
    let header = read_header(layout, bytes, height).expect("the header reads");
    assert_eq!(&header.raw()[..], bytes);
    assert_eq!(header.time, time_at(bytes, time_offset));
    header
}

/// Whether `header` was read as a plain 80-byte header: 80 bytes, compact bits and a 32-bit nonce.
fn read_as_plain(header: &BlockHeader) -> bool {
    header.raw().len() == 80
        && matches!(header.bits, BlockHeaderBits::Compact(_))
        && matches!(header.nonce, BlockHeaderNonce::U32(_))
}

/// The six fields of `header`, as a layout returns them.
fn fields_of(header: &BlockHeader) -> HeaderFields {
    HeaderFields {
        version: header.version,
        previous_header_hash: header.previous_header_hash,
        merkle_root_hash: header.merkle_root_hash,
        time: header.time,
        bits: header.bits.clone(),
        nonce: header.nonce.clone(),
    }
}

// ---- bitcoin.rs -------------------------------------------------------------------------------------

/// BTC 980566..=980576, public chain headers, Electrum survey 2026-12-17.
const BTC_LIST: &str = include_str!("../test_data/survey_2026-12-17/bitcoin_btc_980566_x11.hex");
/// BTC 980576, public chain header, Electrum survey 2026-12-17.
const BTC_LONE: &str = include_str!("../test_data/survey_2026-12-17/bitcoin_btc_980576_lone.hex");

#[test]
fn bitcoin_headers_are_80_bytes_without_extension() {
    let bytes = fixture(BTC_LIST);
    let read = read_window(layouts::default_layout(), &bytes, 980_566, |_| TIME_AT_68, true);
    for (header, served) in &read {
        assert_eq!(served.len(), 80);
        assert!(read_as_plain(header));
    }
    let lone = fixture(BTC_LONE);
    let header = read_lone(layouts::default_layout(), &lone, 980_576, TIME_AT_68);
    assert_eq!(header, read[10].0);
    // The form itself, as the retry and the other layouts call it.
    let mut reader = Reader::new(lone.as_slice());
    assert_eq!(bitcoin::read(&mut reader).unwrap(), fields_of(&header));
    assert!(reader.is_finished());
}

// ---- auxpow.rs --------------------------------------------------------------------------------------

/// DOGE 6502665..=6502675, public chain headers, Electrum survey 2026-12-17: every header carries its
/// merged-mining proof (645 to 893 bytes).
const DOGE_LIST: &str = include_str!("../test_data/survey_2026-12-17/auxpow_doge_6502665_x11.hex");
/// DOGE 6502675, public chain header, Electrum survey 2026-12-17.
const DOGE_LONE: &str = include_str!("../test_data/survey_2026-12-17/auxpow_doge_6502675_lone.hex");

#[test]
fn merged_mined_headers_carry_their_proof_and_link_by_their_first_80_bytes() {
    let bytes = fixture(DOGE_LIST);
    let detect = layouts::default_layout();
    let read = read_window(detect, &bytes, 6_502_665, |_| TIME_AT_68, true);
    for (header, served) in &read {
        assert!(served.len() > 80);
        assert!(auxpow::carries_proof(&header.raw()));
        assert_eq!(detect.identity(served), HeaderIdentity::MergedMiningBase);
        assert_eq!(identity_hash(detect, served), Some(dhash256(&served[..80])));
    }
    let lone = fixture(DOGE_LONE);
    let header = read_lone(detect, &lone, 6_502_675, TIME_AT_68);
    assert!(auxpow::carries_proof(&header.raw()));
    assert_eq!(detect.identity(&lone), HeaderIdentity::MergedMiningBase);
    // The Qtum layout reads the merged-mining form as the default does.
    assert_eq!(read_header(layout("QTUM"), &lone, 6_502_675).unwrap(), header);
    assert_eq!(layout("QTUM").identity(&lone), HeaderIdentity::MergedMiningBase);
}

/// Myriad 3733417..=3733422 (`xmy_3733417_x6.hex`): merged mining decided per block.
const XMY_MIXED: &str = include_str!("../test_data/xmy_3733417_x6.hex");

#[test]
fn the_driver_records_the_served_bytes_of_each_header() {
    let bytes = fixture(XMY_MIXED);
    let detect = layouts::default_layout();
    let read = read_served(detect, &bytes, 6, 3_733_417, true).unwrap();
    let sizes: Vec<usize> = read.iter().map(|(_, served)| served.len()).collect();
    assert_eq!(sizes, [852, 80, 951, 80, 80, 887]);
    let mut at = 0;
    for (i, (header, served)) in read.iter().enumerate() {
        assert_eq!(*served, &bytes[at..at + served.len()]);
        at += served.len();
        let identity = detect.identity(served);
        // The proof was read where the flag is set: such a header is longer than its 80-byte base.
        assert_eq!(
            identity == HeaderIdentity::MergedMiningBase,
            header.version & 0x100 != 0
        );
        assert_eq!(identity == HeaderIdentity::MergedMiningBase, header.raw().len() > 80);
        if let Some((next, _)) = read.get(i + 1) {
            assert_eq!(next.previous_header_hash, identity_hash(detect, served).unwrap());
        }
    }
    assert_eq!(at, bytes.len());
}

// ---- equihash.rs ------------------------------------------------------------------------------------

/// KMD 5234056..=5234066, public chain headers, Electrum survey 2026-12-17.
const KMD_LIST: &str = include_str!("../test_data/survey_2026-12-17/equihash_kmd_5234056_x11.hex");
/// VRSC 4368849, public chain header, Electrum survey 2026-12-17: served version `0x00010004`.
const VRSC_LONE: &str = include_str!("../test_data/survey_2026-12-17/equihash_vrsc_4368849_lone.hex");

#[test]
fn equihash_headers_and_the_verus_version() {
    let bytes = fixture(KMD_LIST);
    let detect = layouts::default_layout();
    let read = read_window(detect, &bytes, 5_234_056, |_| TIME_AT_100, true);
    for (header, served) in &read {
        // 140 bytes, the solution's three-byte length (1344) and the solution.
        assert_eq!(served.len(), 1487);
        assert_eq!(&served[140..143], &[0xfd, 0x40, 0x05]);
        assert_eq!(header.version, 4);
        assert_eq!(time_at(served, 0), 4, "not a Verus version");
        assert!(matches!(header.bits, BlockHeaderBits::U32(_)));
        assert_eq!(header.nonce, BlockHeaderNonce::H256(H256::from(&served[108..140])));
        assert_eq!(detect.identity(served), HeaderIdentity::WholeHeader);
    }
    let lone = fixture(VRSC_LONE);
    let header = read_lone(detect, &lone, 4_368_849, TIME_AT_100);
    // The version reads as 4; the bytes keep the Verus version as it was served.
    assert_eq!(header.version, 4);
    assert_eq!(time_at(&lone, 0), 0x0001_0004);
    assert_eq!(time_at(&header.raw(), 0), 0x0001_0004);
}

// ---- firo.rs ----------------------------------------------------------------------------------------

/// FIRO 1431129..=1431139, public chain headers, Electrum survey 2026-12-17: the ProgPoW form.
const FIRO_LIST: &str = include_str!("../test_data/survey_2026-12-17/firo_firo_1431129_x11.hex");
/// FIRO 408896, public chain header, Electrum survey 2026-12-17: the MTP form, 180 bytes.
const FIRO_MTP_LONE: &str = include_str!("../test_data/survey_2026-12-17/firo_firo_408896_lone.hex");

#[test]
fn firo_forms_follow_the_time_of_the_header() {
    let bytes = fixture(FIRO_LIST);
    let detect = layouts::default_layout();
    let read = read_window(detect, &bytes, 1_431_129, |_| TIME_AT_68, true);
    for (header, served) in &read {
        // The ProgPoW form: 76 bytes and the 44-byte tail, which carries the nonce.
        assert_eq!(served.len(), 120);
        assert_eq!(header.version, 0x2000_1000);
        assert!(header.time >= layouts::firo::PROG_POW_SWITCH_TIME);
        assert_eq!(header.nonce, BlockHeaderNonce::U32(0));
    }
    let lone = fixture(FIRO_MTP_LONE);
    let header = read_lone(detect, &lone, 408_896, TIME_AT_68);
    // The MTP form: the standard 80 bytes, the 32-bit nonce included, and the 100-byte tail.
    assert_eq!(lone.len(), 180);
    assert_eq!(header.version, 0x2000_1000);
    assert!(header.time < layouts::firo::PROG_POW_SWITCH_TIME);
    assert_eq!(header.nonce, BlockHeaderNonce::U32(time_at(&lone, 76)));
}

// ---- flux.rs ----------------------------------------------------------------------------------------

/// FLUX 3221263..=3221273, public chain headers, Electrum survey 2026-12-17: proof-of-node, version 100
/// (the fixture of the proof-of-node tests, the same window).
const FLUX_LIST: &str = include_str!("../test_data/pon_3221263_x11_v100.hex");
/// FLUX 3221273, public chain header, Electrum survey 2026-12-17.
const FLUX_LONE: &str = include_str!("../test_data/survey_2026-12-17/flux_flux_3221273_lone.hex");

#[test]
fn proof_of_node_headers_link_by_their_bytes_before_the_signature() {
    let bytes = fixture(FLUX_LIST);
    let detect = layouts::default_layout();
    let read = read_window(detect, &bytes, 3_221_263, |_| TIME_AT_100, true);
    for (header, served) in &read {
        assert_eq!(header.version, 100);
        // The signature's one-byte length, then the signature: the rest of the header.
        assert_eq!(usize::from(served[144]), served.len() - 145);
        assert_eq!(detect.identity(served), HeaderIdentity::WithoutBlockSignature);
        // Today's hash takes the same bytes.
        assert_eq!(identity_hash(detect, served), Some(header.hash()));
    }
    let lone = fixture(FLUX_LONE);
    let header = read_lone(detect, &lone, 3_221_273, TIME_AT_100);
    assert_eq!(header, read[10].0);
}

// ---- kawpow.rs --------------------------------------------------------------------------------------

/// RVN 4672784..=4672794, public chain headers, Electrum survey 2026-12-17: 120 bytes each.
const RVN_LIST: &str = include_str!("../test_data/survey_2026-12-17/kawpow_rvn_4672784_x11.hex");
/// RVN 4672794, public chain header, Electrum survey 2026-12-17.
const RVN_LONE: &str = include_str!("../test_data/survey_2026-12-17/kawpow_rvn_4672794_lone.hex");
/// RVN 1168198, public chain header, Electrum survey 2026-12-17: before the chain's switch, 80 bytes
/// with the KawPoW version value `0x30000000`.
const RVN_PLAIN_LONE: &str = include_str!("../test_data/survey_2026-12-17/kawpow_rvn_1168198_lone.hex");

#[test]
fn kawpow_headers_and_a_plain_header_of_the_same_version() {
    let bytes = fixture(RVN_LIST);
    let rvn = layout("RVN");
    let read = read_window(rvn, &bytes, 4_672_784, |_| TIME_AT_68, false);
    for (i, (header, served)) in read.iter().enumerate() {
        // The 120-byte form: the chain's own height field after the bits, then the 64-bit nonce and the
        // mix hash.
        assert_eq!(served.len(), 120);
        assert_eq!(header.version, 0x3000_0000);
        assert_eq!(time_at(served, 76), 4_672_784 + i as u32);
        assert_eq!(header.nonce, BlockHeaderNonce::U32(0));
    }
    let lone = fixture(RVN_LONE);
    assert_eq!(read_lone(rvn, &lone, 4_672_794, TIME_AT_68), read[10].0);
    let plain = fixture(RVN_PLAIN_LONE);
    let header = read_lone(rvn, &plain, 1_168_198, TIME_AT_68);
    assert_eq!(header.version, 0x3000_0000);
    assert!(read_as_plain(&header));
}

// ---- kerrigan.rs ------------------------------------------------------------------------------------

/// KRGN 207291..=207301, public chain headers, Electrum survey 2026-12-17: Equihash(200,9),
/// Equihash(192,7) and KawPoW headers interleaved.
const KRGN_LIST: &str = include_str!("../test_data/survey_2026-12-17/kerrigan_krgn_207291_x11.hex");
/// KRGN 207301, public chain header, Electrum survey 2026-12-17.
const KRGN_LONE: &str = include_str!("../test_data/survey_2026-12-17/kerrigan_krgn_207301_lone.hex");

/// The Equihash form, the only one longer than 124 bytes, has the time behind its reserved field.
fn kerrigan_time_offset(header: &BlockHeader) -> usize {
    if header.raw().len() > 124 {
        TIME_AT_100
    } else {
        TIME_AT_68
    }
}

#[test]
fn kerrigan_forms_follow_the_algorithm_bits() {
    let bytes = fixture(KRGN_LIST);
    let krgn = layout("KRGN");
    let read = read_window(krgn, &bytes, 207_291, kerrigan_time_offset, false);
    let sizes: Vec<usize> = read.iter().map(|(_, served)| served.len()).collect();
    assert_eq!(sizes, [1487, 543, 1487, 124, 1487, 124, 124, 1487, 543, 543, 1487]);
    for (header, served) in &read {
        assert_eq!(krgn.identity(served), HeaderIdentity::NotKnown);
        // The KawPoW algorithm (bits 8 to 11 hold 2) is the 124-byte form.
        assert_eq!(header.version & 0x0F00 == 0x0200, served.len() == 124);
    }
    let lone = fixture(KRGN_LONE);
    assert_eq!(read_lone(krgn, &lone, 207_301, TIME_AT_100), read[10].0);
}

// ---- lbry.rs ----------------------------------------------------------------------------------------

/// LBC 2247585..=2247595, public chain headers, Electrum survey 2026-12-17.
const LBC_LIST: &str = include_str!("../test_data/survey_2026-12-17/lbry_lbc_2247585_x11.hex");
/// LBC 2247595, public chain header, Electrum survey 2026-12-17.
const LBC_LONE: &str = include_str!("../test_data/survey_2026-12-17/lbry_lbc_2247595_lone.hex");

#[test]
fn lbry_headers_carry_the_claim_trie_root() {
    let bytes = fixture(LBC_LIST);
    let lbc = layout("LBC");
    let read = read_window(lbc, &bytes, 2_247_585, |_| TIME_AT_100, true);
    for (header, served) in &read {
        // The claim-trie root between the Merkle root and the time.
        assert_eq!(served.len(), 112);
        assert_eq!(header.merkle_root_hash, H256::from(&served[36..68]));
        assert_eq!(header.time, time_at(served, TIME_AT_100));
    }
    let lone = fixture(LBC_LONE);
    assert_eq!(read_lone(lbc, &lone, 2_247_595, TIME_AT_100), read[10].0);
}

// ---- pivx.rs ----------------------------------------------------------------------------------------

/// PIVX 5716904..=5716914, public chain headers, Electrum survey 2026-12-17: version 11, 112 bytes.
const PIVX_LIST: &str = include_str!("../test_data/survey_2026-12-17/pivx_pivx_5716904_x11.hex");
/// PIVX 5716914, public chain header, Electrum survey 2026-12-17.
const PIVX_LONE: &str = include_str!("../test_data/survey_2026-12-17/pivx_pivx_5716914_lone.hex");

#[test]
fn pivx_headers_carry_the_field_after_the_nonce() {
    let bytes = fixture(PIVX_LIST);
    let pivx = layout("PIVX");
    let read = read_window(pivx, &bytes, 5_716_904, |_| TIME_AT_68, true);
    for (header, served) in &read {
        // The standard 80 bytes, the nonce included, then the 32-byte field.
        assert_eq!(served.len(), 112);
        assert_eq!(header.version, 11);
        assert_eq!(header.nonce, BlockHeaderNonce::U32(time_at(served, 76)));
    }
    let lone = fixture(PIVX_LONE);
    assert_eq!(read_lone(pivx, &lone, 5_716_914, TIME_AT_68), read[10].0);
}

// ---- qtum.rs ----------------------------------------------------------------------------------------

/// QTUM 6400344..=6400354, public chain headers, Electrum survey 2026-12-17.
const QTUM_LIST: &str = include_str!("../test_data/survey_2026-12-17/qtum_qtum_6400344_x11.hex");
/// QTUM 6400354, public chain header, Electrum survey 2026-12-17.
const QTUM_LONE: &str = include_str!("../test_data/survey_2026-12-17/qtum_qtum_6400354_lone.hex");

#[test]
fn qtum_headers_carry_the_stake_fields() {
    let bytes = fixture(QTUM_LIST);
    let qtum = layout("QTUM");
    let read = read_window(qtum, &bytes, 6_400_344, |_| TIME_AT_68, true);
    for (header, served) in &read {
        // The standard 80 bytes, the state and UTXO roots, the stake outpoint, then the signature's
        // one-byte length and the signature: the rest of the header.
        assert_eq!(header.version, 0x2000_0000);
        assert_eq!(usize::from(served[180]), served.len() - 181);
    }
    let lone = fixture(QTUM_LONE);
    assert_eq!(read_lone(qtum, &lone, 6_400_354, TIME_AT_68), read[10].0);
    // The default layout has no Qtum form: the bytes after the standard 80 are left over.
    assert!(read_header(layouts::default_layout(), &lone, 6_400_354).is_err());
}

// ---- riecoin.rs -------------------------------------------------------------------------------------

/// RIC 2689846..=2689856, public chain headers, Electrum survey 2026-12-17.
const RIC_LIST: &str = include_str!("../test_data/survey_2026-12-17/riecoin_ric_2689846_x11.hex");
/// RIC 2689856, public chain header, Electrum survey 2026-12-17.
const RIC_LONE: &str = include_str!("../test_data/survey_2026-12-17/riecoin_ric_2689856_lone.hex");

#[test]
fn riecoin_headers_have_a_64_bit_time() {
    let bytes = fixture(RIC_LIST);
    let ric = layout("riecoin");
    let read = read_window(ric, &bytes, 2_689_846, |_| TIME_AT_68, true);
    for (header, served) in &read {
        // The 64-bit time, then the bits and the 256-bit nonce.
        assert_eq!(served.len(), 112);
        assert_eq!(&served[72..76], &[0, 0, 0, 0]);
        assert_eq!(header.nonce, BlockHeaderNonce::H256(H256::from(&served[80..112])));
    }
    let lone = fixture(RIC_LONE);
    assert_eq!(read_lone(ric, &lone, 2_689_856, TIME_AT_68), read[10].0);
}

// ---- kawpow_auxpow_mixed.rs -------------------------------------------------------------------------

/// MEWC 2190139..=2190149, public chain headers, Electrum survey 2026-12-17: native headers, 120 bytes.
const MEWC_LIST: &str = include_str!("../test_data/survey_2026-12-17/kawpow_auxpow_mixed_mewc_2190139_x11.hex");
/// MEWC 2190149, public chain header, Electrum survey 2026-12-17.
const MEWC_LONE: &str = include_str!("../test_data/survey_2026-12-17/kawpow_auxpow_mixed_mewc_2190149_lone.hex");
/// MEWC 1955490, public chain header, Electrum survey 2026-12-17: merged-mined, served as 80 bytes.
const MEWC_MERGED_LONE: &str = include_str!("../test_data/survey_2026-12-17/kawpow_auxpow_mixed_mewc_1955490_lone.hex");

#[test]
fn mixed_layout_reads_native_and_merged_mined_headers() {
    let bytes = fixture(MEWC_LIST);
    let mixed = layout("kawpow_auxpow_mixed");
    let read = read_window(mixed, &bytes, 2_190_139, |_| TIME_AT_68, false);
    for (header, served) in &read {
        assert_eq!(served.len(), 120);
        assert_eq!(header.version & 0x100, 0);
        assert_eq!(header.nonce, BlockHeaderNonce::U32(0), "the trailer carries the nonce");
        assert_eq!(mixed.identity(served), HeaderIdentity::WholeHeader);
    }
    let lone = fixture(MEWC_LONE);
    assert_eq!(read_lone(mixed, &lone, 2_190_149, TIME_AT_68), read[10].0);
    let merged = fixture(MEWC_MERGED_LONE);
    let header = read_lone(mixed, &merged, 1_955_490, TIME_AT_68);
    assert_ne!(header.version & layouts::auxpow::AUX_POW_VERSION_BIT, 0);
    assert!(read_as_plain(&header));
    // Served without its proof: the 80 bytes are the whole header and its base alike.
    assert_eq!(mixed.identity(&merged), HeaderIdentity::WholeHeader);
}

// ---- detect.rs --------------------------------------------------------------------------------------

/// NAV 10970030..=10970040, public chain headers, Electrum survey 2026-12-17: 80-byte headers whose
/// version value `0x7bf5ffff` carries the merged-mining flag.
const NAV_LIST: &str = include_str!("../test_data/survey_2026-12-17/detect_nav_10970030_x11.hex");
/// NAV 10970040, public chain header, Electrum survey 2026-12-17.
const NAV_LONE: &str = include_str!("../test_data/survey_2026-12-17/detect_nav_10970040_lone.hex");
/// BCH 912006, public chain header, Electrum survey 2026-12-17: 80 bytes with the version `0x30000000`.
const BCH_LONE: &str = include_str!("../test_data/survey_2026-12-17/detect_bch_912006_lone.hex");

#[test]
fn detect_reads_plain_headers_again_when_their_version_names_another_form() {
    let bytes = fixture(NAV_LIST);
    let detect = layouts::default_layout();
    assert!(detect.retries_as_plain());
    let read = read_window(detect, &bytes, 10_970_030, |_| TIME_AT_68, true);
    for (header, served) in &read {
        assert_eq!(served.len(), 80);
        assert_ne!(header.version & layouts::auxpow::AUX_POW_VERSION_BIT, 0);
        assert!(read_as_plain(header));
        assert_eq!(detect.identity(served), HeaderIdentity::WholeHeader);
    }
    let lone = fixture(NAV_LONE);
    assert_eq!(read_lone(detect, &lone, 10_970_040, TIME_AT_68), read[10].0);
    let bch = fixture(BCH_LONE);
    let header = read_lone(detect, &bch, 912_006, TIME_AT_68);
    assert_eq!(header.version, 0x3000_0000);
    assert!(read_as_plain(&header));
}

// ---- special versions on plain headers --------------------------------------------------------------

/// A standard 80-byte header. `nonce` is the header's proof-of-work nonce field, an arbitrary constant
/// here; it is not a cryptographic nonce and protects nothing.
fn standard_header(version: u32, prev: H256, time: u32, nonce: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(80);
    bytes.extend_from_slice(&version.to_le_bytes());
    bytes.extend_from_slice(&prev[..]);
    bytes.extend_from_slice(&[0x5a; 32]);
    bytes.extend_from_slice(&time.to_le_bytes());
    bytes.extend_from_slice(&0x1d00_ffffu32.to_le_bytes());
    bytes.extend_from_slice(&nonce.to_le_bytes());
    bytes
}

#[test]
fn special_versions_on_plain_headers_are_read_as_80_bytes() {
    // KawPoW, Firo (before and after the ProgPoW time), Verus and the merged-mining flag.
    let cases = [
        (0x3000_0000, 1_700_000_000),
        (0x2000_1000, 1_600_000_000),
        (0x2000_1000, 1_700_000_000),
        (0x0001_0004, 1_700_000_000),
        (0x2000_0100, 1_700_000_000),
    ];
    let detect = layouts::default_layout();
    for (version, time) in cases {
        let lone = standard_header(version, H256::default(), time, 7);
        let header = read_header(detect, &lone, 500).unwrap();
        assert_eq!(header.version, version, "{version:#x}");
        assert_eq!(header.nonce, BlockHeaderNonce::U32(7), "{version:#x}");
        assert!(read_as_plain(&header), "{version:#x}");
        assert_eq!(&header.raw()[..], &lone[..], "{version:#x}");

        let mut prev = H256::default();
        let mut list = Vec::new();
        for i in 0..11u32 {
            let header = standard_header(version, prev, time + i, i);
            prev = dhash256(&header);
            list.extend(header);
        }
        let read = read_served(detect, &list, 11, 500, true).unwrap();
        for (i, (header, served)) in read.iter().enumerate() {
            assert_eq!(served.len(), 80, "{version:#x}");
            assert_eq!(header.nonce, BlockHeaderNonce::U32(i as u32), "{version:#x}");
            assert!(read_as_plain(header), "{version:#x}");
            assert_eq!(&header.raw()[..], *served, "{version:#x}");
        }
    }
}

// ---- the layouts of the names of CRD ch.37 §37.5.14 -------------------------------------------------

/// A copy of `served`, a header whose version field is the first four bytes, with the version `version`.
fn with_version(served: &[u8], version: u32) -> Vec<u8> {
    let mut bytes = served.to_vec();
    bytes[..4].copy_from_slice(&version.to_le_bytes());
    bytes
}

#[test]
fn btc_and_ppc_read_plain_headers_whatever_their_version() {
    // R37.5.14g (c): the versions the default would take for another form, and the merged-mining flag.
    let cases = [
        (0x3000_0000, 1_700_000_000),
        (0x2000_1000, 1_600_000_000),
        (0x2000_1000, 1_700_000_000),
        (0x0001_0004, 1_700_000_000),
        (4, 1_700_000_000),
        (0x2000_0100, 1_700_000_000),
    ];
    for name in ["BTC", "PPC"] {
        let standard = layout(name);
        assert!(!standard.retries_as_plain(), "{name}");
        for (version, time) in cases {
            let lone = standard_header(version, H256::default(), time, 7);
            let header = read_header(standard, &lone, 500).unwrap();
            assert_eq!(header.version, version, "{name} {version:#x}");
            assert_eq!(header.nonce, BlockHeaderNonce::U32(7), "{name} {version:#x}");
            assert!(read_as_plain(&header), "{name} {version:#x}");

            let mut prev = H256::default();
            let mut list = Vec::new();
            for i in 0..11u32 {
                let header = standard_header(version, prev, time + i, i);
                prev = dhash256(&header);
                list.extend(header);
            }
            let read = read_served(standard, &list, 11, 500, true).unwrap();
            for (i, (header, served)) in read.iter().enumerate() {
                assert_eq!(served.len(), 80, "{name} {version:#x}");
                assert_eq!(header.nonce, BlockHeaderNonce::U32(i as u32), "{name} {version:#x}");
                assert_eq!(identity_hash(standard, served), Some(dhash256(served)));
            }
        }
        // Real headers: plain ones, and plain ones with the merged-mining flag.
        read_window(standard, &fixture(BTC_LIST), 980_566, |_| TIME_AT_68, true);
        read_window(standard, &fixture(NAV_LIST), 10_970_030, |_| TIME_AT_68, true);
        // Never another form: a merged-mined, an Equihash and a KawPoW list are not read.
        for (list, start) in [(DOGE_LIST, 6_502_665), (KMD_LIST, 5_234_056), (RVN_LIST, 4_672_784)] {
            assert!(read_header_list(standard, &fixture(list), 11, start).is_err(), "{name}");
        }
    }
}

#[test]
fn rick_and_morty_read_the_equihash_form_whatever_the_version() {
    // R37.5.14g (c): an Equihash header with version 1, as a genesis header carries it.
    let kmd = fixture(KMD_LIST);
    let genesis_like = with_version(&kmd[..1487], 1);
    for name in ["equihash", "RICK", "MORTY"] {
        let equihash = layout(name);
        assert!(!equihash.retries_as_plain(), "{name}");
        let header = read_lone(equihash, &genesis_like, 0, TIME_AT_100);
        assert_eq!(header.version, 1, "{name}");
        assert!(matches!(header.nonce, BlockHeaderNonce::H256(_)), "{name}");
        read_window(equihash, &kmd, 5_234_056, |_| TIME_AT_100, true);
        // The Verus version reads as under the default.
        let vrsc = fixture(VRSC_LONE);
        assert_eq!(
            read_lone(equihash, &vrsc, 4_368_849, TIME_AT_100),
            read_header(layouts::default_layout(), &vrsc, 4_368_849).unwrap()
        );
        // A plain header is not read.
        assert!(read_header(equihash, &fixture(BTC_LONE), 980_576).is_err(), "{name}");
    }
    // The default takes version 1 for a plain header, so it does not read this one.
    assert!(read_header(layouts::default_layout(), &genesis_like, 0).is_err());
}

#[test]
fn auxpow_reads_merged_mined_and_plain_headers_as_the_default_does() {
    let auxpow = layout("auxpow");
    let detect = layouts::default_layout();
    for (list, start, links) in [
        (DOGE_LIST, 6_502_665, true),
        (NAV_LIST, 10_970_030, true),
        (BTC_LIST, 980_566, true),
    ] {
        let bytes = fixture(list);
        let read = read_window(auxpow, &bytes, start, |_| TIME_AT_68, links);
        let by_default = read_served(detect, &bytes, 11, start, true).unwrap();
        for ((header, served), (default_header, _)) in read.iter().zip(&by_default) {
            assert_eq!(header, default_header);
            assert_eq!(header.hash(), default_header.hash());
            assert_eq!(auxpow.identity(served), detect.identity(served));
        }
    }
    // A merged-mined header served without its proof is read as a plain one.
    let stripped = fixture(MEWC_MERGED_LONE);
    assert!(read_as_plain(&read_lone(auxpow, &stripped, 1_955_490, TIME_AT_68)));
    // Not another form.
    assert!(read_header_list(auxpow, &fixture(KMD_LIST), 11, 5_234_056).is_err());
}

#[test]
fn firo_reads_its_forms_and_plain_headers() {
    let firo = layout("firo");
    let list = fixture(FIRO_LIST);
    let read = read_window(firo, &list, 1_431_129, |_| TIME_AT_68, false);
    assert!(read.iter().all(|(_, served)| served.len() == 120));
    let mtp = fixture(FIRO_MTP_LONE);
    assert_eq!(
        read_lone(firo, &mtp, 408_896, TIME_AT_68),
        read_header(layouts::default_layout(), &mtp, 408_896).unwrap()
    );
    read_window(firo, &fixture(BTC_LIST), 980_566, |_| TIME_AT_68, true);
    // The merged-mining flag is not a Firo signal: a merged-mined list is not read.
    assert!(read_header_list(firo, &fixture(DOGE_LIST), 11, 6_502_665).is_err());
}

/// FLUX 2019995..=2020005, public chain headers: five version-4 headers, then six of version 100.
const FLUX_ACROSS: &str = include_str!("../test_data/pon_2019995_x11_v4_to_v100.hex");

#[test]
fn flux_reads_proof_of_node_and_equihash_headers() {
    let flux = layout("flux");
    assert!(!flux.retries_as_plain());
    for (list, start) in [(FLUX_LIST, 3_221_263), (FLUX_ACROSS, 2_019_995)] {
        let bytes = fixture(list);
        let read = read_window(flux, &bytes, start, |_| TIME_AT_100, true);
        let by_default = read_served(layouts::default_layout(), &bytes, 11, start, true).unwrap();
        for ((header, _), (default_header, _)) in read.iter().zip(&by_default) {
            assert_eq!(header, default_header);
            assert_eq!(header.hash(), default_header.hash());
        }
    }
    read_window(flux, &fixture(KMD_LIST), 5_234_056, |_| TIME_AT_100, true);
    assert!(read_header(flux, &fixture(BTC_LONE), 980_576).is_err());
}

/// SHC 88666..=88676, public chain headers, Electrum survey 2026-12-17: the 120-byte KawPoW form with the
/// version `0x20000000`.
const SHC_LIST: &str = include_str!("../test_data/survey_2026-12-17/kawpow_shc_88666_x11.hex");
/// SHC 0, the genesis header, Electrum survey 2026-12-17: the KawPoW form with version 1.
const SHC_GENESIS: &str = include_str!("../test_data/survey_2026-12-17/kawpow_shc_0_lone.hex");

#[test]
fn kawpow_reads_the_form_whatever_the_version_and_rvn_only_by_version() {
    // R37.5.14g (b).
    let kawpow = layout("kawpow");
    assert!(!kawpow.retries_as_plain());
    let bytes = fixture(SHC_LIST);
    let read = read_window(kawpow, &bytes, 88_666, |_| TIME_AT_68, true);
    for (i, (header, served)) in read.iter().enumerate() {
        assert_eq!(served.len(), 120);
        assert_eq!(header.version, 0x2000_0000);
        // The chain's own height field after the bits.
        assert_eq!(time_at(served, 76), 88_666 + i as u32);
        assert_eq!(header.nonce, BlockHeaderNonce::U32(0));
        assert_eq!(kawpow.identity(served), HeaderIdentity::WholeHeader);
    }
    let genesis = fixture(SHC_GENESIS);
    assert_eq!(read_lone(kawpow, &genesis, 0, TIME_AT_68).version, 1);
    // The same headers under `RVN` and under the default: the version is not the KawPoW one.
    for other in [layout("RVN"), layouts::default_layout()] {
        assert!(read_header_list(other, &bytes, 11, 88_666).is_err(), "{other:?}");
        assert!(read_header(other, &genesis, 0).is_err(), "{other:?}");
    }
    // The Ravencoin headers read alike under both, and a plain header only under `RVN`.
    let rvn = fixture(RVN_LIST);
    assert_eq!(
        read_header_list(kawpow, &rvn, 11, 4_672_784).unwrap(),
        read_header_list(layout("RVN"), &rvn, 11, 4_672_784).unwrap()
    );
    assert!(read_header(kawpow, &fixture(RVN_PLAIN_LONE), 1_168_198).is_err());
}

/// BCA 505883..=505893, public chain headers, fetched 2026-12-20 (see the README): five 80-byte headers,
/// then from the chain's fork height 505888 six 84-byte headers with the flags word.
const BCA_ACROSS: &str = include_str!("../test_data/bca_505883_x11_80_to_84.hex");

#[test]
fn bitcoin_atom_reads_by_height_across_the_fork() {
    // R37.5.14g (b).
    let atom = layout("bitcoin_atom");
    assert!(!atom.retries_as_plain());
    let bytes = fixture(BCA_ACROSS);
    assert_eq!(bytes.len(), 5 * 80 + 6 * 84);
    let read = read_window(atom, &bytes, 505_883, |_| TIME_AT_68, true);
    for (i, (header, served)) in read.iter().enumerate() {
        let height = 505_883 + i as u64;
        assert_eq!(served.len(), if height < 505_888 { 80 } else { 84 }, "{height}");
        assert!(matches!(header.nonce, BlockHeaderNonce::U32(_)));
        assert_eq!(atom.identity(served), HeaderIdentity::StandardBase, "{height}");
        assert_eq!(header.hash(), dhash256(&served[..80]), "{height}");
    }
    // A single header on each side of the fork.
    assert_eq!(read_lone(atom, &bytes[320..400], 505_887, TIME_AT_68), read[4].0);
    assert_eq!(read_lone(atom, &bytes[400..484], 505_888, TIME_AT_68), read[5].0);
    // The height decides, not the bytes: the same bytes at other heights are not read.
    assert!(read_header_list(atom, &bytes, 11, 505_884).is_err());
    assert!(read_header_list(atom, &bytes, 11, 505_882).is_err());
    assert!(read_header(atom, &bytes[400..484], 505_887).is_err());
    // A proof-of-stake header (flags bit 0): the chain hashes four bytes that are not served as such.
    let mut stake = bytes[400..484].to_vec();
    stake[80] |= 1;
    assert_eq!(atom.identity(&stake), HeaderIdentity::NotKnown);
    // The other layouts do not read the list.
    for other in [layouts::default_layout(), layout("BTC")] {
        assert!(read_header_list(other, &bytes, 11, 505_883).is_err(), "{other:?}");
    }
}

/// XPM 7146503..=7146513, public chain headers, Electrum survey 2026-12-17: 88 to 90 bytes each.
const XPM_LIST: &str = include_str!("../test_data/survey_2026-12-17/primecoin_xpm_7146503_x11.hex");
/// XPM 7146513, public chain header, Electrum survey 2026-12-17: 89 bytes.
const XPM_LONE: &str = include_str!("../test_data/survey_2026-12-17/primecoin_xpm_7146513_lone.hex");
/// XPM 510465, public chain header, Electrum survey 2026-12-17: 92 bytes, version 2.
const XPM_OLD_LONE: &str = include_str!("../test_data/survey_2026-12-17/primecoin_xpm_510465_lone.hex");

#[test]
fn primecoin_reads_headers_of_varying_length() {
    // R37.5.14g (b).
    let primecoin = layout("primecoin");
    assert!(!primecoin.retries_as_plain());
    let bytes = fixture(XPM_LIST);
    let read = read_window(primecoin, &bytes, 7_146_503, |_| TIME_AT_68, true);
    let mut lengths: Vec<usize> = read.iter().map(|(_, served)| served.len()).collect();
    for (_, served) in &read {
        // The multiplier's one-byte length, then the multiplier: the rest of the header.
        assert_eq!(usize::from(served[80]), served.len() - 81);
        assert_eq!(primecoin.identity(served), HeaderIdentity::WholeHeader);
    }
    lengths.sort_unstable();
    lengths.dedup();
    assert!(lengths.len() > 1, "the list mixes header lengths");
    let lone = fixture(XPM_LONE);
    assert_eq!(read_lone(primecoin, &lone, 7_146_513, TIME_AT_68), read[10].0);
    let old = fixture(XPM_OLD_LONE);
    assert_eq!(old.len(), 92);
    assert_eq!(read_lone(primecoin, &old, 510_465, TIME_AT_68).version, 2);
    // A multiplier length above the bound is a parse error, never an allocation.
    let mut oversized = lone[..80].to_vec();
    oversized.extend_from_slice(&[0xfd, 0x01, 0x01]);
    oversized.extend_from_slice(&[0x5a; 257]);
    assert!(read_header(primecoin, &oversized, 7_146_513).is_err());
    // A cut list and a list with a spare byte are rejected.
    assert!(read_header_list(primecoin, &bytes[..bytes.len() - 1], 11, 7_146_503).is_err());
    let mut spare = bytes.clone();
    spare.push(0);
    assert!(read_header_list(primecoin, &spare, 11, 7_146_503).is_err());
    // The default reads 80 bytes per header and does not end at the end of the list.
    assert!(read_header_list(layouts::default_layout(), &bytes, 11, 7_146_503).is_err());
}

// ---- the table --------------------------------------------------------------------------------------

/// Every name of the table (CRD ch.37 R37.5.14) and the entry it selects, in table order, each entry's
/// preferred name first.
const TABLE: [(&str, &dyn HeaderLayout); 19] = [
    ("detect", layouts::DETECT),
    ("BTC", layouts::BITCOIN),
    ("PPC", layouts::BITCOIN),
    ("equihash", layouts::EQUIHASH),
    ("RICK", layouts::EQUIHASH),
    ("MORTY", layouts::EQUIHASH),
    ("auxpow", layouts::AUXPOW),
    ("firo", layouts::FIRO),
    ("flux", layouts::FLUX),
    ("RVN", layouts::KAWPOW_BY_VERSION),
    ("kawpow", layouts::KAWPOW),
    ("QTUM", layouts::QTUM),
    ("LBC", layouts::LBRY),
    ("PIVX", layouts::PIVX),
    ("KRGN", layouts::KERRIGAN),
    ("riecoin", layouts::RIECOIN),
    ("kawpow_auxpow_mixed", layouts::KAWPOW_AUXPOW_MIXED),
    ("bitcoin_atom", layouts::BITCOIN_ATOM),
    ("primecoin", layouts::PRIMECOIN),
];

#[test]
fn every_name_is_unique_across_the_table() {
    let mut names: Vec<&str> = LAYOUTS
        .iter()
        .flat_map(|layout| layout.names().iter().copied())
        .collect();
    let all = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), all);
    assert!(LAYOUTS.iter().all(|layout| !layout.names().is_empty()));
}

#[test]
fn every_name_selects_its_entry_and_no_other_name_selects_one() {
    // An entry is known by its names, which are unique.
    for (value, entry) in TABLE {
        assert_eq!(layout(value).names(), entry.names(), "{value}");
    }
    assert_eq!(layouts::default_layout().names(), layouts::DETECT.names());
    // The table holds exactly these names, in this order.
    let listed: Vec<&str> = TABLE.iter().map(|(value, _)| *value).collect();
    assert_eq!(layouts::names().collect::<Vec<_>>(), listed);
    // Each entry once, its preferred name first.
    let preferred: Vec<&str> = LAYOUTS.iter().map(|layout| layout.names()[0]).collect();
    assert_eq!(preferred, [
        "detect",
        "BTC",
        "equihash",
        "auxpow",
        "firo",
        "flux",
        "RVN",
        "kawpow",
        "QTUM",
        "LBC",
        "PIVX",
        "KRGN",
        "riecoin",
        "kawpow_auxpow_mixed",
        "bitcoin_atom",
        "primecoin"
    ]);
    // The comparison is exact and case-sensitive.
    for unknown in [
        "btc",
        "Riecoin",
        "Detect",
        "AUXPOW",
        "Equihash",
        "rvn",
        "KawPoW",
        "bitcoin-atom",
        "BCA",
        "XPM",
        "",
    ] {
        assert!(layouts::by_name(unknown).is_none(), "{unknown}");
    }
}

#[test]
fn the_retry_as_plain_headers_belongs_to_the_layouts_that_choose_a_form_by_version() {
    // CRD ch.37 R37.5.14, the table's last column; PIVX and the mixed layout keep theirs.
    let retrying: Vec<&str> = LAYOUTS
        .iter()
        .filter(|layout| layout.retries_as_plain())
        .map(|layout| layout.names()[0])
        .collect();
    assert_eq!(retrying, [
        "detect",
        "auxpow",
        "firo",
        "RVN",
        "PIVX",
        "kawpow_auxpow_mixed"
    ]);
}

// ---- the driver -------------------------------------------------------------------------------------

/// A layout that reads standard headers and records the context of every read.
#[derive(Debug)]
struct Recording(Mutex<Vec<HeaderContext>>);

impl HeaderLayout for Recording {
    fn names(&self) -> &'static [&'static str] { &[] }

    fn read(&self, reader: &mut Reader<&[u8]>, ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        self.0.lock().unwrap().push(*ctx);
        bitcoin::read(reader)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}

#[test]
fn the_driver_passes_each_header_its_height_and_whether_it_is_in_a_list() {
    let list = fixture(BTC_LIST);
    let recording = Recording(Mutex::new(Vec::new()));
    read_header_list(&recording, &list, 11, 980_566).unwrap();
    let seen = std::mem::take(&mut *recording.0.lock().unwrap());
    let heights: Vec<u64> = seen.iter().map(|ctx| ctx.height).collect();
    assert_eq!(heights, (980_566..=980_576).collect::<Vec<u64>>());
    assert!(seen.iter().all(|ctx| ctx.in_list));

    read_header(&recording, &list[800..], 980_576).unwrap();
    assert_eq!(*recording.0.lock().unwrap(), [HeaderContext {
        height: 980_576,
        in_list: false
    }]);

    // A list whose last height does not fit 64 bits is refused, not wrapped.
    assert!(read_header_list(&recording, &list, 11, u64::MAX - 5).is_err());
}

#[test]
fn the_driver_rejects_lists_that_do_not_end_at_the_end_of_the_served_bytes() {
    for (name, bytes) in [("LBC", fixture(LBC_LIST)), ("BTC", fixture(BTC_LIST))] {
        let layout = layout(name);
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(
            read_header_list(layout, &longer, 11, 0),
            Err(serialization::Error::UnreadData),
            "{name}"
        );
        assert!(
            read_header_list(layout, &bytes[..bytes.len() - 1], 11, 0).is_err(),
            "{name}"
        );
        assert!(read_header_list(layout, &bytes, 10, 0).is_err(), "{name}");
        assert!(read_header_list(layout, &bytes, 12, 0).is_err(), "{name}");
        // The last header with one byte more.
        let last = longer.len() - bytes.len() / 11 - 1;
        assert!(read_header(layout, &longer[last..], 0).is_err(), "{name}");
        assert!(
            read_header(layout, &longer[last..longer.len() - 1], 0).is_ok(),
            "{name}"
        );
    }
}

// ---- the identity hash ------------------------------------------------------------------------------

/// Reads a list fixture with `layout` from `start` and returns its headers with their served bytes.
fn read_list(layout: &dyn HeaderLayout, hex: &str, count: usize, start: u64) -> Vec<(BlockHeader, Vec<u8>)> {
    let bytes = fixture(hex);
    read_served(layout, &bytes, count, start, true)
        .expect("the list reads")
        .into_iter()
        .map(|(header, served)| (header, served.to_vec()))
        .collect()
}

/// Asserts that each header of `read` names the hash of its predecessor as its previous hash.
fn assert_linked_by_hash(read: &[(BlockHeader, Vec<u8>)], coin: &str) {
    for pair in read.windows(2) {
        assert_eq!(pair[1].0.previous_header_hash, pair[0].0.hash(), "{coin}");
    }
}

#[test]
fn merged_mined_headers_hash_their_first_80_bytes_and_link_by_that_hash() {
    let detect = layouts::default_layout();
    // DOGE: every header of the list and the single header carry their proof.
    let read = read_list(detect, DOGE_LIST, 11, 6_502_665);
    for (header, served) in &read {
        assert!(served.len() > 80);
        assert_eq!(header.identity(), HeaderIdentity::MergedMiningBase);
        assert_eq!(header.hash(), dhash256(&served[..80]));
        assert_ne!(header.hash(), dhash256(served));
    }
    assert_linked_by_hash(&read, "DOGE");
    let lone = fixture(DOGE_LONE);
    // The same rule under every layout that reads the proof: the default, Qtum's and the mixed one.
    for layout in [detect, layout("QTUM"), layout("kawpow_auxpow_mixed")] {
        let header = read_header(layout, &lone, 6_502_675).unwrap();
        assert_eq!(header.raw().len(), lone.len(), "{layout:?}");
        assert_eq!(header.identity(), HeaderIdentity::MergedMiningBase, "{layout:?}");
        assert_eq!(header.hash(), dhash256(&lone[..80]), "{layout:?}");
        assert_eq!(header.hash(), read[10].0.hash(), "{layout:?}");
    }
    // XMY: merged mining decided per block; the plain and the merged-mined headers link alike.
    let read = read_list(detect, XMY_MIXED, 6, 3_733_417);
    for (header, served) in &read {
        assert_eq!(header.hash(), dhash256(&served[..80]));
    }
    assert_linked_by_hash(&read, "XMY");
}

#[test]
fn a_merged_mined_header_has_one_hash_with_and_without_its_proof() {
    // The mixed layout reads the proof of a single header but never in a list, where servers strip it;
    // either way the block's hash is the hash of the same 80 bytes.
    let mixed = layout("kawpow_auxpow_mixed");
    let lone = fixture(DOGE_LONE);
    let with_proof = read_header(mixed, &lone, 6_502_675).unwrap();
    let without_proof = read_header(mixed, &lone[..80], 6_502_675).unwrap();
    assert_eq!(without_proof.identity(), HeaderIdentity::WholeHeader);
    assert_eq!(with_proof.hash(), without_proof.hash());
}

#[test]
fn raw_header_digest_follows_the_identity_the_caller_passes() {
    let detect = layouts::default_layout();
    let doge = read_header(detect, &fixture(DOGE_LONE), 6_502_675).unwrap();
    let flux = read_header(detect, &fixture(FLUX_LONE), 3_221_273).unwrap();
    let krgn = read_header(layout("KRGN"), &fixture(KRGN_LONE), 207_301).unwrap();
    let btc = read_header(detect, &fixture(BTC_LONE), 980_576).unwrap();
    for header in [&doge, &flux, &krgn, &btc] {
        let raw = crate::RawBlockHeader::from(header.clone());
        assert_eq!(raw.digest(header.identity()), header.hash(), "{header:?}");
    }
    // The identity comes from the caller, not from the bytes: the same bytes under another identity
    // hash differently.
    let raw = crate::RawBlockHeader::from(doge.clone());
    assert_eq!(raw.digest(HeaderIdentity::WholeHeader), dhash256(&doge.raw()));
    assert_ne!(raw.digest(HeaderIdentity::WholeHeader), doge.hash());
    let raw = crate::RawBlockHeader::from(flux.clone());
    assert_eq!(flux.identity(), HeaderIdentity::WithoutBlockSignature);
    assert_eq!(raw.digest(flux.identity()), dhash256(&flux.raw()[..144]));
    assert_ne!(raw.digest(HeaderIdentity::WholeHeader), flux.hash());
}

/// Every layout family other than merged mining keeps the hash it had before the merged-mining rule:
/// the whole header (Kerrigan's "not known" included), the first 144 bytes of a proof-of-node header.
/// Where the chain's block hash is that double SHA-256, the list links by it.
#[test]
fn the_other_layout_families_keep_their_hash() {
    let detect = layouts::default_layout();
    let whole: [(&str, &dyn HeaderLayout, &str, u64, bool); 11] = [
        ("BTC", detect, BTC_LIST, 980_566, true),
        ("KMD", detect, KMD_LIST, 5_234_056, true),
        ("FIRO", detect, FIRO_LIST, 1_431_129, true),
        ("NAV", detect, NAV_LIST, 10_970_030, true),
        ("RVN", layout("RVN"), RVN_LIST, 4_672_784, false),
        ("KRGN", layout("KRGN"), KRGN_LIST, 207_291, false),
        ("LBC", layout("LBC"), LBC_LIST, 2_247_585, true),
        ("PIVX", layout("PIVX"), PIVX_LIST, 5_716_904, true),
        ("QTUM", layout("QTUM"), QTUM_LIST, 6_400_344, true),
        ("RIC", layout("riecoin"), RIC_LIST, 2_689_846, true),
        ("MEWC", layout("kawpow_auxpow_mixed"), MEWC_LIST, 2_190_139, false),
    ];
    for (coin, layout, hex, start, links) in whole {
        let read = read_list(layout, hex, 11, start);
        for (header, served) in &read {
            assert_ne!(header.identity(), HeaderIdentity::MergedMiningBase, "{coin}");
            assert_ne!(header.identity(), HeaderIdentity::WithoutBlockSignature, "{coin}");
            assert_eq!(header.hash(), dhash256(served), "{coin}");
        }
        if links {
            assert_linked_by_hash(&read, coin);
        }
    }
    let read = read_list(detect, FLUX_LIST, 11, 3_221_263);
    for (header, served) in &read {
        assert_eq!(header.identity(), HeaderIdentity::WithoutBlockSignature);
        assert_eq!(header.hash(), dhash256(&served[..144]));
    }
    assert_linked_by_hash(&read, "FLUX");
}

#[test]
fn assigning_a_field_changes_neither_the_bytes_nor_the_hash() {
    for (layout, hex, height) in [
        (layouts::default_layout(), DOGE_LONE, 6_502_675),
        (layouts::default_layout(), FLUX_LONE, 3_221_273),
        (layouts::default_layout(), BTC_LONE, 980_576),
    ] {
        let served = fixture(hex);
        let read = read_header(layout, &served, height).unwrap();
        let mut header = read.clone();
        header.version ^= 1;
        header.previous_header_hash = H256::default();
        header.merkle_root_hash = H256::default();
        header.time += 1;
        header.bits = BlockHeaderBits::U32(0);
        header.nonce = BlockHeaderNonce::U32(1);
        assert_eq!(&header.raw()[..], &served[..]);
        assert_eq!(header.hash(), read.hash());
        assert_eq!(header.identity(), read.identity());
        // The fields are part of the comparison: the changed header is not the header read.
        assert_ne!(header, read);
    }
}

/// CRD ch.37 R37.5.15f: the layouts that can name the identity "not known" for a header they read are Kerrigan (every
/// header) and Bitcoin Atom (a proof-of-stake header); no other layout of the table says so.
#[test]
fn only_kerrigan_and_bitcoin_atom_may_name_an_unknown_identity() {
    let saying_so: Vec<&str> = LAYOUTS
        .iter()
        .filter(|layout| layout.may_name_unknown_identity())
        .map(|layout| layout.names()[0])
        .collect();
    assert_eq!(saying_so, vec!["KRGN", "bitcoin_atom"]);
}
