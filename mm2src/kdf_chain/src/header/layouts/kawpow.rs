//! The 120-byte KawPoW form (CRD ch.37 R37.5.2): version, previous hash, Merkle root, time, compact
//! bits, then height, 64-bit nonce and mix hash. There is no 32-bit nonce field.

use crate::header::{BlockHeader, BlockHeaderBits, BlockHeaderNonce};
use serialization::Reader;
use std::io;

/// The version value by which a header without a configured layout is read in the KawPoW form
/// (Ravencoin's).
pub(crate) const KAWPOW_VERSION: u32 = 0x3000_0000;

/// The rest of a KawPoW header after its version field.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    // The trailer carries the nonce.
    let nonce = BlockHeaderNonce::U32(0);
    let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
    header.n_height = Some(reader.read()?);
    header.n_nonce_u64 = Some(reader.read()?);
    header.mix_hash = Some(reader.read()?);
    Ok(header)
}
