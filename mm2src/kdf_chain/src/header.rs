//! Block header model spanning every coin variant supported by KDF.
//!
//! A header keeps the bytes it was served as and the six fields every chain has: version, previous
//! hash, Merkle root, time, bits and nonce. Whatever else a header carries is read by the coin's
//! header layout (CRD ch.37 §37.5) and not kept: the layouts live in [`layouts`], one file each,
//! behind the [`layout::HeaderLayout`] interface, and [`driver`] reads single headers and lists
//! through them. Writing a header writes the bytes it was served as.

use crypto::dhash256;
use hex::FromHex;
use primitives::bytes::Bytes;
use primitives::compact::Compact;
use primitives::hash::H256;
use primitives::U256;
use serialization::{Serializable, Stream};

mod driver;
pub mod layout;
pub mod layouts;

pub use driver::{read_header, read_header_list};
use layout::HeaderIdentity;

/// Wire-level union for the nonce field — Bitcoin uses `u32`, Equihash uses
/// `H256`.
#[derive(Clone, Debug, PartialEq)]
pub enum BlockHeaderNonce {
    U32(u32),
    H256(H256),
}

impl Serializable for BlockHeaderNonce {
    fn serialize(&self, s: &mut Stream) {
        match self {
            BlockHeaderNonce::U32(n) => s.append(n),
            BlockHeaderNonce::H256(h) => s.append(h),
        };
    }
}

/// Wire-level union for the difficulty target — most chains use the compact
/// 32-bit packed form; Equihash chains use a raw `u32` target.
#[derive(Clone, Debug, PartialEq)]
pub enum BlockHeaderBits {
    Compact(Compact),
    U32(u32),
}

impl Serializable for BlockHeaderBits {
    fn serialize(&self, s: &mut Stream) {
        match self {
            BlockHeaderBits::Compact(c) => s.append(c),
            BlockHeaderBits::U32(n) => s.append(n),
        };
    }
}

/// Upper bound in bytes on the block signature a header carries. Two layouts use it: Qtum's
/// `vch_block_sig_dlgt`, a compact signature (65 bytes) plus, for delegated staking, the delegation fee
/// and delegation signature, i.e. about 130 bytes; and the block signature of a proof-of-node header
/// (CRD ch.37 R37.5.12), an encoded signature of about 70 bytes. 4096 leaves a wide margin for
/// variable-length encodings.
const MAX_BLOCK_SIG_DLGT_BYTES: usize = 4096;

/// The six fields a layout reads from every header, whatever else the header carries.
#[derive(Clone, Debug, PartialEq)]
pub struct HeaderFields {
    pub version: u32,
    pub previous_header_hash: H256,
    pub merkle_root_hash: H256,
    pub time: u32,
    pub bits: BlockHeaderBits,
    pub nonce: BlockHeaderNonce,
}

/// A block header: the six fields its layout read, and the bytes it was served as.
///
/// The fields are what the layout read from those bytes. Changing a field changes neither the bytes
/// ([`BlockHeader::raw`], the serialization) nor the hash; a header with other fields is read from other
/// bytes, or built with [`BlockHeader::from_fields`].
#[derive(Clone, Debug, PartialEq)]
pub struct BlockHeader {
    pub version: u32,
    pub previous_header_hash: H256,
    pub merkle_root_hash: H256,
    pub time: u32,
    pub bits: BlockHeaderBits,
    pub nonce: BlockHeaderNonce,
    /// The bytes the header was served as, exactly.
    served: Bytes,
    /// Which of the served bytes the layout that read the header names as its identity (CRD ch.37 R37.5.7,
    /// R37.5.12c).
    identity: HeaderIdentity,
}

impl BlockHeader {
    /// A header that a layout read from `served`, with the identity that layout names for those bytes.
    pub(crate) fn from_served(fields: HeaderFields, served: &[u8], identity: HeaderIdentity) -> Self {
        let HeaderFields {
            version,
            previous_header_hash,
            merkle_root_hash,
            time,
            bits,
            nonce,
        } = fields;
        BlockHeader {
            version,
            previous_header_hash,
            merkle_root_hash,
            time,
            bits,
            nonce,
            served: served.to_vec().into(),
            identity,
        }
    }

    /// A header built from its six fields, for a backend that serves the fields and not the bytes (the
    /// Electrum protocol 1.2 header). Its bytes are the six fields in order: version, previous hash,
    /// Merkle root, time, bits (4 bytes) and nonce (4 or 32 bytes); its hash is taken over all of them.
    pub fn from_fields(fields: HeaderFields) -> Self {
        let mut stream = Stream::new();
        stream
            .append(&fields.version)
            .append(&fields.previous_header_hash)
            .append(&fields.merkle_root_hash)
            .append(&fields.time)
            .append(&fields.bits)
            .append(&fields.nonce);
        let served = stream.out();
        BlockHeader::from_served(fields, &served, HeaderIdentity::WholeHeader)
    }

    /// Block hash = DSHA-256 over the served bytes.
    ///
    /// The identity hash is a double-SHA256 of the full header bytes for every family and every PIVX
    /// header version, matching the reference (CRD ch.37 R37.5.7); the chain's own pre-version-4 Quark
    /// hash is not used for identity. A merged-mined header is hashed whole as well, its merged-mining
    /// proof included.
    ///
    /// For a header read with the `Kerrigan` layout this is not the chain's block identity, which is an
    /// X11 hash over the first 80 bytes (X11 and KawPoW headers) or the first 140 bytes (Equihash
    /// headers). That layout serves the median-time-past and block-timestamp reads, which take the time
    /// field only; nothing on those paths uses this value (CRD ch.37 R37.5.11, D37.5.11.2).
    ///
    /// For a header read with the proof-of-node layout the hash is taken over the header without its block
    /// signature, length byte included, that is, over the first 144 bytes (CRD ch.37 R37.5.12c).
    pub fn hash(&self) -> H256 {
        let identity = match self.identity {
            // The 80-byte rule of R37.5.7 is not applied to this hash.
            HeaderIdentity::MergedMiningBase => HeaderIdentity::WholeHeader,
            identity => identity,
        };
        // `None` for a Kerrigan header, whose identity is not known: its hash is taken over the whole
        // header, as above. A proof-of-node header is never shorter than its 144 hashed bytes, as the
        // layout reads at least one byte (the signature length) after them.
        dhash256(identity.hashed_bytes(&self.served).unwrap_or(&self.served))
    }

    /// The bytes the header was served as.
    pub fn raw(&self) -> Bytes { self.served.clone() }

    /// Decodes the difficulty target. The compact form may contain a value
    /// that overflows 256 bits; in that case `Err(target)` carries the raw
    /// (truncated) value to let consumers report a meaningful error.
    pub fn target(&self) -> Result<U256, U256> {
        match self.bits {
            BlockHeaderBits::Compact(compact) => compact.to_u256(),
            BlockHeaderBits::U32(nb) => Ok(U256::from(nb)),
        }
    }
}

#[cfg(test)] mod kerrigan_tests;
#[cfg(test)] mod layout_tests;
#[cfg(test)] mod layouts_tests;
#[cfg(test)] mod pivx_lbc_tests;
#[cfg(test)] mod proof_of_node_tests;

impl From<&'static str> for BlockHeader {
    /// Reads one header from a hex constant with the default layout.
    ///
    /// # Panics
    ///
    /// When `s` is not hex or the default layout does not read it exactly.
    fn from(s: &'static str) -> Self {
        let bytes: Vec<u8> = s.from_hex().expect("valid hex");
        read_header(layouts::default_layout(), &bytes, 0).expect("valid header hex")
    }
}

impl Serializable for BlockHeader {
    /// Writes the bytes the header was served as.
    fn serialize(&self, s: &mut Stream) { s.append_slice(&self.served); }
}

#[cfg(test)]
mod tests {
    use super::layouts::auxpow::{self, AUX_POW_VERSION_BIT};
    use super::layouts::equihash::MAX_SOLUTION_BYTES;
    use super::layouts::kawpow::KAWPOW_VERSION;
    use super::layouts::qtum::QTUM_BLOCK_HEADER_VERSION;
    use super::*;
    use crate::raw_header::MIN_RAW_HEADER_SIZE;
    use serialization::Reader;

    /// Version value of a BIP9 block signalling only bit 28 (top bits `001`
    /// plus `1 << 28`), as mined on Bitcoin Core regtest while its test
    /// deployment is started or locked in. Equal to `KAWPOW_VERSION`.
    const BIT28_VERSION: u32 = 0x3000_0000;

    /// Dogecoin's block version (AuxPoW flag set, chain ID 0x0062).
    const DOGE_VERSION: u32 = 0x0062_0104;

    /// Test fixture. `nonce` is the header's proof-of-work nonce field, an arbitrary constant here; it is not a
    /// cryptographic nonce and protects nothing.
    fn standard_header(version: u32, prev: H256, time: u32, nonce: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MIN_RAW_HEADER_SIZE);
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&prev[..]);
        bytes.extend_from_slice(&[0x5a; 32]);
        bytes.extend_from_slice(&time.to_le_bytes());
        bytes.extend_from_slice(&0x207f_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&nonce.to_le_bytes());
        bytes
    }

    fn kawpow_header(prev: H256, time: u32, height: u32, nonce_64: u64) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(120);
        bytes.extend_from_slice(&KAWPOW_VERSION.to_le_bytes());
        bytes.extend_from_slice(&prev[..]);
        bytes.extend_from_slice(&[0x5a; 32]);
        bytes.extend_from_slice(&time.to_le_bytes());
        bytes.extend_from_slice(&0x1b00_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&nonce_64.to_le_bytes());
        bytes.extend_from_slice(&[0xc3; 32]);
        bytes
    }

    /// Builds a linked chain of standard headers with the given versions;
    /// every other nonce is zero, as regtest mining commonly yields.
    fn standard_chain(versions: &[u32]) -> Vec<Vec<u8>> {
        let mut prev = H256::default();
        versions
            .iter()
            .enumerate()
            .map(|(i, version)| {
                let nonce = if i % 2 == 0 { 0 } else { i as u32 };
                let header = standard_header(*version, prev, 1_700_000_000 + i as u32, nonce);
                prev = dhash256(&header);
                header
            })
            .collect()
    }

    fn assert_standard_list(served: &[Vec<u8>], parsed: &[BlockHeader]) {
        assert_eq!(parsed.len(), served.len());
        for (i, (bytes, header)) in served.iter().zip(parsed).enumerate() {
            // Read as 80 bytes, not as the 120-byte KawPoW form.
            assert_eq!(header.raw().len(), MIN_RAW_HEADER_SIZE);
            assert_eq!(header.time, 1_700_000_000 + i as u32);
            let nonce = if i % 2 == 0 { 0 } else { i as u32 };
            assert_eq!(header.nonce, BlockHeaderNonce::U32(nonce));
            assert_eq!(&header.raw()[..], &bytes[..]);
            assert_eq!(header.hash(), dhash256(bytes));
            if i > 0 {
                assert_eq!(header.previous_header_hash, parsed[i - 1].hash());
            }
        }
    }

    #[test]
    fn bit28_standard_header_list_reads_as_80_byte_headers() {
        // The coin is not configured as a KAWPOW chain, and the server serves
        // eleven standard headers (a median-time-past window) whose version
        // equals the KAWPOW value.
        let served = standard_chain(&[BIT28_VERSION; 11]);
        let hex = served.concat();

        let parsed = read_header_list(layouts::DETECT, &hex, served.len(), 0).unwrap();

        assert_standard_list(&served, &parsed);
        assert!(parsed.iter().all(|header| header.version == BIT28_VERSION));
    }

    #[test]
    fn standard_header_list_across_bit28_activation_reads_as_80_byte_headers() {
        // Signalling starts mid-window, then the deployment activates.
        let mut versions = vec![0x2000_0000; 3];
        versions.extend([BIT28_VERSION; 5]);
        versions.extend([0x2000_0000; 3]);
        let served = standard_chain(&versions);

        let parsed = read_header_list(layouts::DETECT, &served.concat(), served.len(), 0).unwrap();

        assert_standard_list(&served, &parsed);
    }

    #[test]
    fn bit28_standard_header_with_zero_nonce_round_trips() {
        let served = standard_header(BIT28_VERSION, H256::default(), 1_700_000_000, 0);

        let header = read_header(layouts::DETECT, &served, 0).unwrap();

        assert_eq!(header.nonce, BlockHeaderNonce::U32(0));
        assert_eq!(header.raw().len(), MIN_RAW_HEADER_SIZE);
        assert_eq!(&header.raw()[..], &served[..]);
        assert_eq!(header.hash(), dhash256(&served));
        // A stored copy (the re-encoded bytes) reads back to the same header.
        assert_eq!(read_header(layouts::DETECT, &header.raw(), 0).unwrap(), header);
    }

    #[test]
    fn kawpow_header_list_keeps_kawpow_layout() {
        // KAWPOW headers are still recognised by their version value; until
        // the header family can be configured per coin (CRD ch.37 §37.9 D1)
        // that is how a KAWPOW coin's 120-byte headers are read.
        let first = kawpow_header(H256::default(), 1_700_000_000, 2_000_000, 0x0123_4567_89ab_cdef);
        let second = kawpow_header(dhash256(&first), 1_700_000_060, 2_000_001, 0);
        let served = [first, second];

        let parsed = read_header_list(layouts::DETECT, &served.concat(), 2, 0).unwrap();

        assert_eq!(parsed.len(), 2);
        // Each header took its 120 bytes: the height, the 64-bit nonce and the mix hash after the bits.
        let trailer = |header: &BlockHeader| -> (u32, u64, H256) {
            let raw = header.raw();
            (
                u32::from_le_bytes(raw[76..80].try_into().unwrap()),
                u64::from_le_bytes(raw[80..88].try_into().unwrap()),
                H256::from(&raw[88..120]),
            )
        };
        assert_eq!(
            trailer(&parsed[0]),
            (2_000_000, 0x0123_4567_89ab_cdef, H256::from([0xc3; 32]))
        );
        assert_eq!(trailer(&parsed[1]), (2_000_001, 0, H256::from([0xc3; 32])));
        assert_eq!(parsed[1].time, 1_700_000_060);
        for (bytes, header) in served.iter().zip(&parsed) {
            assert_eq!(header.version, KAWPOW_VERSION);
            assert_eq!(header.raw().len(), 120);
            // The trailer carries the nonce; the header's nonce reads as zero.
            assert_eq!(header.nonce, BlockHeaderNonce::U32(0));
            assert_eq!(&header.raw()[..], &bytes[..]);
        }
        let single = read_header(layouts::DETECT, &served[1], 0).unwrap();
        assert_eq!(single, parsed[1]);
    }

    #[test]
    fn header_list_with_trailing_bytes_is_rejected() {
        let served = standard_chain(&[0x2000_0000; 2]);
        let mut hex = served.concat();
        hex.push(0);

        assert_eq!(
            read_header_list(layouts::DETECT, &hex, 2, 0),
            Err(serialization::Error::UnreadData)
        );
        assert!(read_header_list(layouts::DETECT, &hex[..hex.len() - 2], 2, 0).is_err());
    }

    // ---- length bounds on lists read from header bytes ----------------------------------------

    /// Compact-integer encoding of `n`.
    fn compact(n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        match n {
            0..=0xfc => out.push(n as u8),
            0xfd..=0xffff => {
                out.push(0xfd);
                out.extend_from_slice(&(n as u16).to_le_bytes());
            },
            0x1_0000..=0xffff_ffff => {
                out.push(0xfe);
                out.extend_from_slice(&(n as u32).to_le_bytes());
            },
            _ => {
                out.push(0xff);
                out.extend_from_slice(&n.to_le_bytes());
            },
        }
        out
    }

    /// A version-4 (Equihash) header up to, and including, the solution length prefix.
    fn v4_header_with_solution_len(len: u64) -> Vec<u8> {
        let mut bytes = 4u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0x11; 32]); // previous hash
        bytes.extend_from_slice(&[0x22; 32]); // merkle root
        bytes.extend_from_slice(&[0x33; 32]); // final sapling root
        bytes.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        bytes.extend_from_slice(&0x1f07_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&[0x44; 32]); // 256-bit nonce
        bytes.extend_from_slice(&compact(len));
        bytes
    }

    #[test]
    fn oversized_solution_length_is_an_error_not_a_panic() {
        for len in [u64::MAX, u64::MAX / 2, 1 << 40, MAX_SOLUTION_BYTES as u64 + 1] {
            let bytes = v4_header_with_solution_len(len);
            assert_eq!(
                read_header(layouts::DETECT, &bytes, 0),
                Err(serialization::Error::MalformedData),
                "solution length {len}"
            );
        }
    }

    #[test]
    fn solution_at_the_bound_is_not_rejected_for_its_length() {
        // The bound itself passes the length check; here the data then runs out.
        let bytes = v4_header_with_solution_len(MAX_SOLUTION_BYTES as u64);
        assert_eq!(
            read_header(layouts::DETECT, &bytes, 0),
            Err(serialization::Error::UnexpectedEnd)
        );
    }

    #[test]
    fn equihash_solution_of_real_size_round_trips() {
        let mut bytes = v4_header_with_solution_len(1344);
        bytes.extend_from_slice(&[0x55; 1344]);
        let header = read_header(layouts::DETECT, &bytes, 0).unwrap();
        // The solution, after its three-byte length, is the rest of the header.
        assert_eq!(header.raw().len(), 140 + 3 + 1344);
        assert_eq!(&header.raw()[..], &bytes[..]);
    }

    #[test]
    fn hostile_header_list_falls_back_to_std80_instead_of_panicking() {
        // Header 1 has version 4, so the inferred parse runs past its own 80 bytes and takes the
        // solution length from header 2's merkle-root bytes (offset 140 overall), which are 0xff.
        let mut served = standard_header(4, H256::default(), 1_700_000_000, 0);
        let mut second = standard_header(0x2000_0000, H256::default(), 1_700_000_001, 0);
        second[36..68].fill(0xff);
        served.extend_from_slice(&second);

        let parsed = read_header_list(layouts::DETECT, &served, 2, 0).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().all(|h| h.raw().len() == MIN_RAW_HEADER_SIZE));
        assert_eq!(parsed[0].version, 4);
    }

    #[test]
    fn oversized_qtum_block_sig_length_is_an_error_not_a_panic() {
        let mut bytes = standard_header(QTUM_BLOCK_HEADER_VERSION, H256::default(), 1_700_000_000, 0);
        bytes.extend_from_slice(&[0x66; 32]); // hash_state_root
        bytes.extend_from_slice(&[0x77; 32]); // hash_utxo_root
        bytes.extend_from_slice(&[0x88; 36]); // prevout_stake (32-byte hash + 4-byte index)
        for len in [u64::MAX, MAX_BLOCK_SIG_DLGT_BYTES as u64 + 1] {
            let mut with_len = bytes.clone();
            with_len.extend_from_slice(&compact(len));
            assert_eq!(
                read_header(layouts::QTUM, &with_len, 0),
                Err(serialization::Error::MalformedData),
                "signature length {len}"
            );
        }
    }

    /// One AuxPoW-flagged header (std-80 base plus a minimal proof) whose parent header is `parent`.
    fn auxpow_header_around(parent: &[u8]) -> Vec<u8> {
        let mut bytes = standard_header(DOGE_VERSION, H256::default(), 1_700_000_000, 0);
        // Minimal coinbase transaction: version, one input, one empty output, lock time.
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0u8; 32]);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.push(0); // empty script
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.push(1); // one output: zero value, empty script
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&[0x12; 32]); // parent block hash
        for _ in 0..2 {
            bytes.push(0); // empty merkle branch
            bytes.extend_from_slice(&0i32.to_le_bytes());
        }
        bytes.extend_from_slice(parent);
        bytes
    }

    #[test]
    fn auxpow_parent_header_is_read_as_std80() {
        // A parent whose version value collides with the AuxPoW flag is still just 80 bytes.
        let parent = standard_header(DOGE_VERSION, H256::default(), 1_699_999_999, 7);
        let served = auxpow_header_around(&parent);
        let header = read_header(layouts::DETECT, &served, 0).unwrap();
        assert!(auxpow::carries_proof(&header.raw()));
        assert_eq!(&header.raw()[..], &served[..]);
        // The proof reader takes the parent as 80 bytes, and the proof ends with them.
        let mut reader = Reader::new(&served[MIN_RAW_HEADER_SIZE..]);
        let parent_fields = auxpow::read_proof(&mut reader).unwrap();
        assert!(reader.is_finished());
        assert_eq!(parent_fields.version, DOGE_VERSION);
        assert_eq!(parent_fields.time, 1_699_999_999);
        assert_eq!(parent_fields.nonce, BlockHeaderNonce::U32(7));
    }

    #[test]
    fn deeply_nested_auxpow_is_an_error_not_a_stack_overflow() {
        // Each level is the same bytes (an AuxPoW header ending where its parent begins), so the
        // nesting is the level repeated, then a final plain parent.
        let level = auxpow_header_around(&[]);
        let mut served = level.repeat(20_000);
        served.extend_from_slice(&standard_header(0x2000_0000, H256::default(), 1_700_000_000, 0));
        assert!(read_header(layouts::DETECT, &served, 0).is_err());
    }

    /// Parses a hex fixture from `test_data/`, recorded from a public Electrum server.
    fn fixture(hex: &str) -> Vec<u8> { hex.trim().from_hex().expect("fixture is valid hex") }

    // Real served bytes, recorded 2026-10-24 over Electrum protocol 1.4 with
    // `blockchain.block.headers` (no checkpoint), so AuxPoW proofs are included.

    /// Syscoin height 2,331,301: 1,218 bytes, version `0x20100180`. The version is not the
    /// `0x20100100` the reader once matched exactly; only the AuxPoW flag identifies the layout.
    const SYS_CURRENT: &str = include_str!("test_data/sys_2331301_v20100180.hex");
    /// Syscoin heights 2,331,290..=2,331,300: 11 headers, 13,041 bytes, all version `0x20100180`.
    const SYS_CURRENT_LIST: &str = include_str!("test_data/sys_2331290_x11_v20100180.hex");
    /// Syscoin height 1,200,000: 961 bytes, version `0x20100100` (the era the old constant covered).
    const SYS_OLDER_ERA: &str = include_str!("test_data/sys_1200000_v20100100.hex");
    /// Dogecoin height 6,428,700: 924 bytes, version `0x00620104`.
    const DOGE_CONTROL: &str = include_str!("test_data/doge_6428700_v00620104.hex");
    /// Myriad heights 3,733,417..=3,733,422: six headers, 2,930 bytes; multi-algo, so AuxPoW is
    /// per block. Lengths 852/80/951/80/80/887; versions `205a0300 205a0c00 205a0100 205a0c00
    /// 205a0a00 205a0100`.
    const XMY_MIXED: &str = include_str!("test_data/xmy_3733417_x6.hex");
    /// One 80-byte tip header per line (`COIN height hex`) of BTC, LTC, BCH, DASH, DGB, GRS, MONA,
    /// VTC and AVN, each fetched with `blockchain.block.header` on 2026-10-24.
    const STD80_TIPS: &str = include_str!("test_data/std80_tips_2026-10-24.txt");

    #[test]
    fn sys_current_header_is_auxpow_by_flag_bit() {
        let served = fixture(SYS_CURRENT);
        assert_eq!(served.len(), 1_218);
        let header = read_header(layouts::DETECT, &served, 0).unwrap();
        assert_eq!(header.version, 0x2010_0180);
        assert!(auxpow::carries_proof(&header.raw()));
        assert_eq!(&header.raw()[..], &served[..]);
    }

    #[test]
    fn sys_current_list_of_eleven_parses_through_the_mtp_path() {
        let served = fixture(SYS_CURRENT_LIST);
        assert_eq!(served.len(), 13_041);
        let headers = read_header_list(layouts::DETECT, &served, 11, 0).unwrap();
        assert_eq!(headers.len(), 11);
        assert!(headers
            .iter()
            .all(|h| h.version == 0x2010_0180 && auxpow::carries_proof(&h.raw())));
        let reencoded: Vec<u8> = headers.iter().flat_map(|h| h.raw().to_vec()).collect();
        assert_eq!(reencoded, served);
        // A list that stops short, or leaves trailing bytes, is still rejected whole.
        assert!(read_header_list(layouts::DETECT, &served, 10, 0).is_err());
        assert!(read_header_list(layouts::DETECT, &served, 12, 0).is_err());
    }

    #[test]
    fn sys_older_era_header_still_parses() {
        let served = fixture(SYS_OLDER_ERA);
        assert_eq!(served.len(), 961);
        let header = read_header(layouts::DETECT, &served, 0).unwrap();
        assert_eq!(header.version, 0x2010_0100);
        assert!(auxpow::carries_proof(&header.raw()));
        assert_eq!(&header.raw()[..], &served[..]);
    }

    #[test]
    fn doge_control_header_still_parses() {
        let served = fixture(DOGE_CONTROL);
        assert_eq!(served.len(), 924);
        let header = read_header(layouts::DETECT, &served, 0).unwrap();
        assert_eq!(header.version, DOGE_VERSION);
        assert!(auxpow::carries_proof(&header.raw()));
        assert_eq!(&header.raw()[..], &served[..]);
    }

    #[test]
    fn xmy_multi_algo_list_decides_auxpow_per_block() {
        let served = fixture(XMY_MIXED);
        assert_eq!(served.len(), 2_930);
        let headers = read_header_list(layouts::DETECT, &served, 6, 0).unwrap();
        let versions: Vec<u32> = headers.iter().map(|h| h.version).collect();
        assert_eq!(versions, [
            0x205a_0300,
            0x205a_0c00,
            0x205a_0100,
            0x205a_0c00,
            0x205a_0a00,
            0x205a_0100
        ]);
        let lens: Vec<usize> = headers.iter().map(|h| h.raw().len()).collect();
        assert_eq!(lens, [852, 80, 951, 80, 80, 887]);
        for h in &headers {
            assert_eq!(auxpow::carries_proof(&h.raw()), h.version & AUX_POW_VERSION_BIT != 0);
        }
        let reencoded: Vec<u8> = headers.iter().flat_map(|h| h.raw().to_vec()).collect();
        assert_eq!(reencoded, served);
    }

    #[test]
    fn real_std80_chain_tips_do_not_carry_the_auxpow_flag() {
        let mut coins = 0;
        for line in STD80_TIPS.lines() {
            let mut parts = line.split_whitespace();
            let (coin, _height, hex) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
            let served = fixture(hex);
            assert_eq!(served.len(), 80, "{coin}");
            let header = read_header(layouts::DETECT, &served, 0).unwrap();
            assert_eq!(header.version & AUX_POW_VERSION_BIT, 0, "{coin}");
            assert!(!auxpow::carries_proof(&header.raw()), "{coin}");
            assert_eq!(&header.raw()[..], &served[..], "{coin}");
            coins += 1;
        }
        assert_eq!(coins, 9);
    }

    #[test]
    fn std80_header_with_the_flag_bit_set_falls_back_to_std80() {
        // A BIP9-style chain may signal deployment bit 8; the proof then fails to parse and the
        // exact-80-byte fallback of R37.5.6 applies.
        let served = standard_header(0x2000_0100, H256::default(), 1_700_000_000, 5);
        let header = read_header(layouts::DETECT, &served, 0).unwrap();
        assert_eq!(header.raw().len(), MIN_RAW_HEADER_SIZE);
        assert_eq!(&header.raw()[..], &served[..]);
        let list: Vec<u8> = served.iter().chain(served.iter()).copied().collect();
        assert_eq!(read_header_list(layouts::DETECT, &list, 2, 0).unwrap().len(), 2);
    }
}
