//! The 120-byte KawPoW form (CRD ch.37 R37.5.2): version, previous hash, Merkle root, time, compact
//! bits, then height, 64-bit nonce and mix hash. There is no 32-bit nonce field.
//!
//! As a layout (`kawpow`; CRD ch.37 R37.5.14) every header is read in this form, whatever its version
//! value: the Sharecoin (SHC) chain carries it in every header from its genesis, with version values
//! other than `0x30000000` (the chain's published header definition: version, previous hash, Merkle
//! root, time, bits, height, 64-bit nonce and mix hash; Sharecoin node repository, MIT license, as of
//! 2026-12-20). There is no retry as a plain 80-byte header. The identity is the whole header: the
//! layout's choice of hashed bytes, not a statement of the chain's block hash (R37.5.14a).

use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use primitives::hash::H256;
use serialization::Reader;
use std::io;

/// The version value by which a header without a configured layout is read in the KawPoW form
/// (Ravencoin's).
pub(crate) const KAWPOW_VERSION: u32 = 0x3000_0000;

/// The KawPoW layout.
#[derive(Debug)]
pub(crate) struct Kawpow;

impl HeaderLayout for Kawpow {
    fn names(&self) -> &'static [&'static str] { &["kawpow"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version = reader.read()?;
        read_after_version(reader, version)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}

/// The rest of a KawPoW header after its version field.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<HeaderFields, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    // The trailer carries the nonce: the header's nonce reads as zero.
    let _height: u32 = reader.read()?;
    let _nonce_64: u64 = reader.read()?;
    let _mix_hash: H256 = reader.read()?;
    Ok(HeaderFields {
        version,
        previous_header_hash,
        merkle_root_hash,
        time,
        bits,
        nonce: BlockHeaderNonce::U32(0),
    })
}
