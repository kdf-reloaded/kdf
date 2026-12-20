//! The Primecoin layout (`primecoin`; CRD ch.37 R37.5.2, R37.5.14): the standard 80-byte header followed
//! by the prime-chain multiplier as a length-prefixed byte string. A header's length follows the
//! multiplier's (observed 87 to 92 bytes), so a list is read header by header.
//!
//! Source: the chain's published node repository (Primecoin, MIT license, `master` as of 2026-12-20).
//! Its block header has the six standard fields followed by the multiplier, which is serialized as a
//! compact-size length and that many bytes (a little-endian magnitude with a sign byte). Its block hash
//! is the double SHA-256 of all of these, the multiplier with its length included, which is also the
//! rule that links every header of the surveyed lists to the one before it (R37.5.14a): the identity
//! is the whole header.

use super::bitcoin;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::HeaderFields;
use serialization::Reader;

/// Upper bound on the multiplier in bytes, in the manner of CRD ch.37 R37.5.6a. The chain refuses a
/// block whose header hash times the multiplier exceeds 2^2000, and the header hash is at least 2^255,
/// so a valid multiplier has fewer than 1745 bits (219 bytes with its sign byte).
const MAX_MULTIPLIER_BYTES: usize = 256;

/// The Primecoin layout.
#[derive(Debug)]
pub(crate) struct Primecoin;

impl HeaderLayout for Primecoin {
    fn names(&self) -> &'static [&'static str] { &["primecoin"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let fields = bitcoin::read(reader)?;
        let _multiplier: Vec<u8> = reader.read_list_max(MAX_MULTIPLIER_BYTES)?;
        Ok(fields)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}
