//! The Riecoin layout (`header_layout` `"riecoin"`; CRD ch.37 R37.5.9): 112 bytes, a 64-bit time and a
//! 256-bit nonce. A single fixed length, so no retry as a plain 80-byte header.

use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeader, BlockHeaderBits, BlockHeaderNonce};
use serialization::Reader;

/// The Riecoin layout.
#[derive(Debug)]
pub(crate) struct Riecoin;

impl HeaderLayout for Riecoin {
    fn names(&self) -> &'static [&'static str] { &["riecoin"] }

    /// Version, previous hash, Merkle root, 64-bit time, bits, 256-bit nonce. A time above the 32-bit
    /// range is an error, never truncated (R37.5.9c).
    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<BlockHeader, serialization::Error> {
        let version = reader.read()?;
        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;
        let time: u64 = reader.read()?;
        let time = u32::try_from(time)
            .map_err(|_| serialization::Error::Custom(format!("header time {time} is above the 32-bit range")))?;
        let bits = BlockHeaderBits::Compact(reader.read()?);
        let nonce = BlockHeaderNonce::H256(reader.read()?);
        let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.wide_time = true;
        Ok(header)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}
