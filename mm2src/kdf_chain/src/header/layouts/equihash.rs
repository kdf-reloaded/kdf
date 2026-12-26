//! The Equihash form (CRD ch.37 R37.5.2), Verus included: version 4, previous hash, Merkle root, final
//! Sapling root, time, a 32-bit target, a 256-bit nonce and a length-prefixed solution.
//!
//! As a layout (`equihash`, `RICK`, `MORTY`; CRD ch.37 R37.5.14) every header is read in this form,
//! whatever its version value, a genesis header of version 1 included; a Verus version value is read
//! as under the default (bit 16 cleared). There is no retry as a plain 80-byte header.

use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use primitives::hash::H256;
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

/// The Equihash layout.
#[derive(Debug)]
pub(crate) struct Equihash;

impl HeaderLayout for Equihash {
    fn names(&self) -> &'static [&'static str] { &["equihash", "RICK", "MORTY"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version = unmask_verus(reader.read()?);
        read_after_version(reader, version)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}

/// The version value a header carries: a served version that equals 4 once bit 16 is toggled is a Verus
/// header, and its version is 4.
pub(crate) fn unmask_verus(served_version: u32) -> u32 {
    if (served_version ^ VERUS_VERSION_BIT) == EQUIHASH_VERSION {
        EQUIHASH_VERSION
    } else {
        served_version
    }
}

/// The rest of an Equihash header after its version field. `version` is the value read once the Verus
/// bit is cleared; the served bytes keep the version as it was served.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<HeaderFields, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let _final_sapling_root: H256 = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::U32(reader.read()?);
    let nonce = BlockHeaderNonce::H256(reader.read()?);
    let _solution: Vec<u8> = reader.read_list_max(MAX_SOLUTION_BYTES)?;
    Ok(HeaderFields {
        version,
        previous_header_hash,
        merkle_root_hash,
        time,
        bits,
        nonce,
    })
}
