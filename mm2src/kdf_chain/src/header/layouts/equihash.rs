//! The Equihash form (CRD ch.37 R37.5.2), Verus included: version 4, previous hash, Merkle root, final
//! Sapling root, time, a 32-bit target, a 256-bit nonce and a length-prefixed solution.

use crate::header::{BlockHeader, BlockHeaderBits, BlockHeaderNonce};
use serialization::Reader;
use std::io;

/// The version value of the Equihash form.
pub(crate) const EQUIHASH_VERSION: u32 = 4;
/// Verus serves the version with bit 16 set; the value read is 4 once the bit is cleared.
pub(crate) const VERUS_VERSION_BIT: u32 = 0x0001_0000;
/// Upper bound on a header's Equihash/Verus `solution` in bytes (1 MiB). The largest known real
/// solutions are a few KiB (Equihash 200,9 is 1344 bytes; Verus adds merge-mining data); no chain of
/// this lineage allows a header larger than its block, and a `u8` list of this size is a trivial
/// allocation. The aim is only to refuse the multi-gigabyte lengths a hostile server can request.
pub(crate) const MAX_SOLUTION_BYTES: usize = 1 << 20;

/// The version value a header carries and whether it is a Verus header: a served version that equals 4
/// once bit 16 is toggled is Verus, and its version is 4.
pub(crate) fn unmask_verus(served_version: u32) -> (u32, bool) {
    if (served_version ^ VERUS_VERSION_BIT) == EQUIHASH_VERSION {
        (served_version ^ VERUS_VERSION_BIT, true)
    } else {
        (served_version, false)
    }
}

/// The rest of an Equihash header after its version field. `is_verus` is recorded so that the header
/// is written back with the version it was served with.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
    is_verus: bool,
) -> Result<BlockHeader, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let final_sapling_root = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::U32(reader.read()?);
    let nonce = BlockHeaderNonce::H256(reader.read()?);
    let solution = reader.read_list_max(MAX_SOLUTION_BYTES)?;
    let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
    header.hash_final_sapling_root = Some(final_sapling_root);
    header.solution = Some(solution);
    header.is_verus = is_verus;
    Ok(header)
}
