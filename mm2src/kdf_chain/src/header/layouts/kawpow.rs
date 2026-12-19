//! The 120-byte KawPoW form (CRD ch.37 R37.5.2): version, previous hash, Merkle root, time, compact
//! bits, then height, 64-bit nonce and mix hash. There is no 32-bit nonce field.

use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use primitives::hash::H256;
use serialization::Reader;
use std::io;

/// The version value by which a header without a configured layout is read in the KawPoW form
/// (Ravencoin's).
pub(crate) const KAWPOW_VERSION: u32 = 0x3000_0000;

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
