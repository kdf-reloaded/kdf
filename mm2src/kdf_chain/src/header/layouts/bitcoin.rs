//! The standard 80-byte header ("std-80", CRD ch.37 R37.5.2): version, previous hash, Merkle root,
//! time, compact bits and a 32-bit nonce. The base of most other layouts, the form of an AuxPoW parent
//! header, and the form of the driver's retry (R37.5.6).
//!
//! As a layout (`BTC`, `PPC`; CRD ch.37 R37.5.3, R37.5.14) every header is read in this form, whatever
//! its version value. The form has one length, so the retry as plain 80-byte headers is not needed.

use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use serialization::Reader;
use std::io;

/// The standard layout: std-80 only.
#[derive(Debug)]
pub(crate) struct Bitcoin;

impl HeaderLayout for Bitcoin {
    fn names(&self) -> &'static [&'static str] { &["BTC", "PPC"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        read(reader)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}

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
