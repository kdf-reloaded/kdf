//! The two Firo forms (CRD ch.37 R37.5.2), both with the version value `0x20001000`: before the switch
//! time the standard 80 bytes and the MTP tail, at or after it the ProgPoW form, whose nonce sits in
//! its tail.

use crate::header::{BlockHeader, BlockHeaderBits, BlockHeaderNonce};
use serialization::Reader;
use std::io;

/// The version value of both Firo forms.
pub(crate) const MTP_POW_VERSION: u32 = 0x2000_1000;
/// The block time from which a Firo header has the ProgPoW form.
pub(crate) const PROG_POW_SWITCH_TIME: u32 = 1_635_228_000;

/// The rest of a Firo header after its version field; the form follows the header's own time.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    if time >= PROG_POW_SWITCH_TIME {
        // The ProgPoW tail carries the nonce: there is no 32-bit nonce field.
        let nonce = BlockHeaderNonce::U32(0);
        let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.prog_pow = Some(reader.read()?);
        Ok(header)
    } else {
        let nonce = BlockHeaderNonce::U32(reader.read()?);
        let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.mtp_pow = Some(reader.read()?);
        Ok(header)
    }
}
