//! The merged-mining (AuxPoW) form (CRD ch.37 R37.5.2): the standard 80-byte header followed by the
//! merged-mining proof. The proof reader is shared by every layout that reads merged-mined headers.
//!
//! As a layout (`auxpow`; CRD ch.37 R37.5.14) a header with the merged-mining flag is read in this
//! form, as under the default, and any other header as std-80. A header with the flag that the server
//! served without its proof is read by the retry as plain 80-byte headers (R37.5.6).

use super::bitcoin;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::HeaderFields;
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use crate::transaction::{deserialize_tx, TxType};
use primitives::hash::H256;
use serialization::{Deserializable, Reader};
use std::io;

/// AuxPoW (merged-mining) flag, bit 8 of the block version (CRD ch.37 R37.5.2). The chain ID sits in
/// the upper 16 bits; the rest of the version is chain-specific and changes over time, so the flag is
/// the only stable discriminator.
pub(crate) const AUX_POW_VERSION_BIT: u32 = 0x0000_0100;

/// Upper bound on the number of hashes in an AuxPoW merkle branch. `branch_side_mask` is an `i32`
/// holding one left/right bit per level, so a branch longer than 32 levels has levels the mask cannot
/// address; real branches are at most the depth of a block's transaction tree or of the
/// merged-mining slot tree (a few tens of levels at the very most).
const MAX_MERKLE_BRANCH_HASHES: usize = 32;

/// AuxPoW merkle proof branch (used by Doge/Syscoin merged mining).
#[derive(Clone, Debug, PartialEq, Serializable)]
struct MerkleBranch {
    branch_hashes: Vec<H256>,
    branch_side_mask: i32,
}

// Hand-written rather than derived: the derive reads every `Vec` field unbounded (and `Block`'s
// transaction list legitimately needs a far larger bound than a merkle branch).
impl Deserializable for MerkleBranch {
    fn deserialize<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error>
    where
        Self: Sized,
    {
        Ok(MerkleBranch {
            branch_hashes: reader.read_list_max(MAX_MERKLE_BRANCH_HASHES)?,
            branch_side_mask: reader.read()?,
        })
    }
}

/// The merged-mining layout.
#[derive(Debug)]
pub(crate) struct Auxpow;

impl HeaderLayout for Auxpow {
    fn names(&self) -> &'static [&'static str] { &["auxpow"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version = reader.read()?;
        if has_flag(version) {
            read_after_version(reader, version)
        } else {
            bitcoin::read_after_version(reader, version)
        }
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity {
        if carries_proof(served) {
            HeaderIdentity::MergedMiningBase
        } else {
            HeaderIdentity::WholeHeader
        }
    }

    fn retries_as_plain(&self) -> bool { true }
}

/// Whether `version` carries the merged-mining flag.
pub(crate) fn has_flag(version: u32) -> bool { version & AUX_POW_VERSION_BIT != 0 }

/// The rest of a merged-mined header after its version field: the standard 80 bytes, then the proof.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<HeaderFields, serialization::Error> {
    let fields = bitcoin::read_after_version(reader, version)?;
    read_proof(reader)?;
    Ok(fields)
}

/// Reads an AuxPoW proof: parent coinbase, parent hash, the two merkle branches and the parent header,
/// which is std-80 by definition (CRD ch.37 §37.5.4). The parent coinbase is always a standard Bitcoin
/// (witness) tx. Reading the parent with a version-inferred layout would let a hostile server nest
/// AuxPoW headers without limit and overflow the stack. Returns the parent header's fields; the header
/// that carries the proof does not keep them.
pub(crate) fn read_proof<T: io::Read>(reader: &mut Reader<T>) -> Result<HeaderFields, serialization::Error> {
    let _coinbase_tx = deserialize_tx(reader, TxType::StandardWithWitness)?;
    let _parent_block_hash: H256 = reader.read()?;
    let _coinbase_branch: MerkleBranch = reader.read()?;
    let _blockchain_branch: MerkleBranch = reader.read()?;
    bitcoin::read(reader)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serialization::{deserialize, serialize};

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

    #[test]
    fn oversized_merkle_branch_is_an_error_not_a_panic() {
        for len in [u64::MAX, u64::MAX / 2, MAX_MERKLE_BRANCH_HASHES as u64 + 1] {
            assert_eq!(
                deserialize::<_, MerkleBranch>(compact(len).as_slice()),
                Err(serialization::Error::MalformedData),
                "branch length {len}"
            );
        }
    }

    #[test]
    fn merkle_branch_at_the_bound_round_trips() {
        let branch = MerkleBranch {
            branch_hashes: vec![H256::from([0x99; 32]); MAX_MERKLE_BRANCH_HASHES],
            branch_side_mask: 5,
        };
        let bytes = serialize(&branch);
        assert_eq!(deserialize::<_, MerkleBranch>(bytes.as_ref()), Ok(branch));
    }
}
