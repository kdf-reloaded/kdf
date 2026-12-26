//! The Flux proof-of-node form (CRD ch.37 R37.5.12): version 100, previous hash, Merkle root, final
//! Sapling root, time, compact bits, the collateral outpoint and the block signature. It has no nonce.
//!
//! As a layout (`flux`; CRD ch.37 R37.5.14) a header of version 100 is read in this form and any other
//! header in the Equihash form, the form of the chain's headers before its change at block 2020000.
//! There is no retry as a plain 80-byte header.

use super::equihash;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields, MAX_BLOCK_SIG_DLGT_BYTES};
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use crate::transaction::OutPoint;
use primitives::hash::H256;
use serialization::Reader;
use std::io;

/// Flux proof-of-node header (CRD ch.37 R37.5.12a). Exactly this value: the chain's own rule is "100
/// or above", but a higher value says nothing about the family on another chain (every version-bits
/// value is higher too).
pub(crate) const PROOF_OF_NODE_VERSION: u32 = 100;

/// The Flux layout.
#[derive(Debug)]
pub(crate) struct Flux;

impl HeaderLayout for Flux {
    fn names(&self) -> &'static [&'static str] { &["flux"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version = reader.read()?;
        if version == PROOF_OF_NODE_VERSION {
            read_after_version(reader, version)
        } else {
            equihash::read_after_version(reader, version)
        }
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity {
        if is_proof_of_node(served) {
            HeaderIdentity::WithoutBlockSignature
        } else {
            HeaderIdentity::WholeHeader
        }
    }
}

/// The rest of a proof-of-node header after its version field. The collateral outpoint and the block
/// signature are read and not kept; the signature is not part of the bytes the identity hash is taken
/// over (R37.5.12c).
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<HeaderFields, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let _final_sapling_root: H256 = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let _collateral: OutPoint = reader.read()?;
    let _block_signature: Vec<u8> = reader.read_list_max(MAX_BLOCK_SIG_DLGT_BYTES)?;
    Ok(HeaderFields {
        version,
        previous_header_hash,
        merkle_root_hash,
        time,
        bits,
        // The layout has no nonce: the header's nonce reads as zero.
        nonce: BlockHeaderNonce::U32(0),
    })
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
