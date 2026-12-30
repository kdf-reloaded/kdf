//! The PIVX layout (`chain_variant` `"PIVX"`; CRD ch.37 R37.5.2, R37.5.5): the standard 80 bytes, then a
//! 32-byte field only for header versions 4, 5, 6 and 8 and above; versions 7 and 3 and below are
//! 80 bytes. The field is chosen by the header's own version, a choice the retry as plain 80-byte
//! headers of R37.5.6 covers.

use super::bitcoin;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::HeaderFields;
use primitives::hash::H256;
use serialization::Reader;

/// The PIVX layout.
#[derive(Debug)]
pub(crate) struct Pivx;

impl HeaderLayout for Pivx {
    fn names(&self) -> &'static [&'static str] { &["PIVX"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version: u32 = reader.read()?;
        let fields = bitcoin::read_after_version(reader, version)?;
        if matches!(version, 4..=6) || version >= 8 {
            // The zerocoin accumulator checkpoint (versions 4 to 6) or the final Sapling root (8 and above).
            let _trailer: H256 = reader.read()?;
        }
        Ok(fields)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }

    fn retries_as_plain(&self) -> bool { true }
}
