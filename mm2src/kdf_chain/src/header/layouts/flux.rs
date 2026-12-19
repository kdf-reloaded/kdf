//! The Flux proof-of-node form (CRD ch.37 R37.5.12): version 100, previous hash, Merkle root, final
//! Sapling root, time, compact bits, the collateral outpoint and the block signature. It has no nonce.

use crate::header::{BlockHeader, BlockHeaderBits, BlockHeaderNonce, ProofOfNode, MAX_BLOCK_SIG_DLGT_BYTES};
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use serialization::Reader;
use std::io;

/// Flux proof-of-node header (CRD ch.37 R37.5.12a). Exactly this value: the chain's own rule is "100
/// or above", but a higher value says nothing about the family on another chain (every version-bits
/// value is higher too).
pub(crate) const PROOF_OF_NODE_VERSION: u32 = 100;

/// The rest of a proof-of-node header after its version field.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let final_sapling_root = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let tail = ProofOfNode {
        collateral: reader.read()?,
        block_signature: reader.read_list_max(MAX_BLOCK_SIG_DLGT_BYTES)?,
    };
    // The layout has no nonce: the field is not written back while `proof_of_node` is set.
    let nonce = BlockHeaderNonce::U32(0);
    let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
    header.hash_final_sapling_root = Some(final_sapling_root);
    header.proof_of_node = Some(tail);
    Ok(header)
}

/// Whether `served`, the bytes of one header read by a layout that recognises the proof-of-node form,
/// was read in that form: version 100 and longer than 80 bytes. The form needs at least 145 bytes, so
/// a standard header of that version, read as such (R37.5.6), is never taken for one.
pub(crate) fn is_proof_of_node(served: &[u8]) -> bool {
    match served.get(..4) {
        Some(&[a, b, c, d]) => {
            served.len() > MIN_RAW_HEADER_SIZE && u32::from_le_bytes([a, b, c, d]) == PROOF_OF_NODE_VERSION
        },
        _ => false,
    }
}
