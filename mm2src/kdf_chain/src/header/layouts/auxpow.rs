//! The merged-mining (AuxPoW) form (CRD ch.37 R37.5.2): the standard 80-byte header followed by the
//! merged-mining proof. The proof reader is shared by every layout that reads merged-mined headers.

use super::bitcoin;
use crate::header::{AuxPow, BlockHeader};
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use crate::transaction::{deserialize_tx, TxType};
use serialization::Reader;
use std::io;

/// AuxPoW (merged-mining) flag, bit 8 of the block version (CRD ch.37 R37.5.2). The chain ID sits in
/// the upper 16 bits; the rest of the version is chain-specific and changes over time, so the flag is
/// the only stable discriminator.
pub(crate) const AUX_POW_VERSION_BIT: u32 = 0x0000_0100;

/// Whether `version` carries the merged-mining flag.
pub(crate) fn has_flag(version: u32) -> bool { version & AUX_POW_VERSION_BIT != 0 }

/// The rest of a merged-mined header after its version field: the standard 80 bytes, then the proof.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    let mut header = bitcoin::read_after_version(reader, version)?;
    header.aux_pow = Some(read_proof(reader)?);
    Ok(header)
}

/// Reads an AuxPoW proof: parent coinbase, parent hash, the two merkle branches and the parent header,
/// which is std-80 by definition (CRD ch.37 §37.5.4). The parent coinbase is always a standard Bitcoin
/// (witness) tx. Reading the parent with a version-inferred layout would let a hostile server nest
/// AuxPoW headers without limit and overflow the stack.
pub(crate) fn read_proof<T: io::Read>(reader: &mut Reader<T>) -> Result<AuxPow, serialization::Error> {
    Ok(AuxPow {
        coinbase_tx: deserialize_tx(reader, TxType::StandardWithWitness)?,
        parent_block_hash: reader.read()?,
        coinbase_branch: reader.read()?,
        blockchain_branch: reader.read()?,
        parent_block_header: Box::new(bitcoin::read(reader)?),
    })
}

/// Whether `served`, the bytes of one header read by a layout that reads merged-mined headers, carries
/// the merged-mining proof: the flag is set and the header is longer than its 80-byte base. A header
/// with the flag that was served without its proof (as some servers do in lists), or read as a plain
/// 80-byte header (R37.5.6), is exactly 80 bytes.
pub(crate) fn carries_proof(served: &[u8]) -> bool {
    match served.get(..4) {
        Some(&[a, b, c, d]) => served.len() > MIN_RAW_HEADER_SIZE && has_flag(u32::from_le_bytes([a, b, c, d])),
        _ => false,
    }
}
