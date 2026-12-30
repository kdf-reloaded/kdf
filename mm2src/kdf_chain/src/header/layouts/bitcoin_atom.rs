//! The Bitcoin Atom layout (`bitcoin_atom`; CRD ch.37 R37.5.10 chain facts, R37.5.14): the standard
//! 80-byte header below the chain's fork height, and from it the standard 80 bytes followed by a
//! four-byte flags word. The form follows the height of the header, not its bytes.
//!
//! Source: the chain's published node repository (Bitcoin Atom, MIT license, `master` as of
//! 2026-12-20). Its block header has the six standard fields followed by a 32-bit flags word, which
//! its network form carries; its main network starts the new format at block 505888. Its block hash is
//! the double SHA-256 of the six standard fields, followed, for a proof-of-stake block (flags bit 0),
//! by a four-byte word holding only that bit. The public servers of the chain serve 80 bytes per
//! header up to block 505887 and 84 bytes from block 505888 (CRD ch.37 R37.5.10).
//!
//! Identity (R37.5.14a): the first 80 bytes link every header of the surveyed lists to the one
//! before it and are the chain's hash of a proof-of-work block, so they are the identity of a header
//! whose flags word has bit 0 clear, and of a header without the word. The hash of a proof-of-stake
//! header covers four bytes that are not served as such, so its identity is "not known".

use super::bitcoin;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::HeaderFields;
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use serialization::Reader;

/// The first block of the chain's main network whose header carries the flags word.
pub(crate) const FLAGS_WORD_FROM_HEIGHT: u64 = 505_888;
/// The flags word's proof-of-stake bit.
const PROOF_OF_STAKE_FLAG: u32 = 1;

/// The Bitcoin Atom layout.
#[derive(Debug)]
pub(crate) struct BitcoinAtom;

impl HeaderLayout for BitcoinAtom {
    fn names(&self) -> &'static [&'static str] { &["bitcoin_atom"] }

    fn read(&self, reader: &mut Reader<&[u8]>, ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let fields = bitcoin::read(reader)?;
        if ctx.height >= FLAGS_WORD_FROM_HEIGHT {
            let _flags: u32 = reader.read()?;
        }
        Ok(fields)
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity {
        match served.get(MIN_RAW_HEADER_SIZE..) {
            Some(&[a, b, c, d]) if u32::from_le_bytes([a, b, c, d]) & PROOF_OF_STAKE_FLAG != 0 => {
                HeaderIdentity::NotKnown
            },
            _ => HeaderIdentity::StandardBase,
        }
    }

    /// A proof-of-stake header has the identity "not known" (R37.5.14a).
    fn may_name_unknown_identity(&self) -> bool { true }
}
