//! The standard 80-byte header ("std-80", CRD ch.37 R37.5.2): version, previous hash, Merkle root,
//! time, compact bits and a 32-bit nonce. The base of most other layouts, the form of an AuxPoW parent
//! header, and the form of the driver's retry (R37.5.6).

use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use serialization::Reader;
use std::io;

/// Reads one standard 80-byte header, whatever its version value says.
pub(crate) fn read<T: io::Read>(reader: &mut Reader<T>) -> Result<HeaderFields, serialization::Error> {
    let version = reader.read()?;
    read_after_version(reader, version)
}

/// The rest of the standard 80-byte header, after its version field was read.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<HeaderFields, serialization::Error> {
    Ok(HeaderFields {
        version,
        previous_header_hash: reader.read()?,
        merkle_root_hash: reader.read()?,
        time: reader.read()?,
        bits: BlockHeaderBits::Compact(reader.read()?),
        nonce: BlockHeaderNonce::U32(reader.read()?),
    })
}
