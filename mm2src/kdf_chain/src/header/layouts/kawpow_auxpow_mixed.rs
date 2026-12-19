//! The mixed KawPoW and merged-mined layout (`header_layout` `"kawpow_auxpow_mixed"`; CRD ch.37
//! R37.5.9b): each header's form is chosen by its own version field. With the merged-mining flag the
//! standard 80 bytes, followed in a single header by the merged-mining proof when the server did not
//! strip it; in a list it never follows. Without the flag the 120-byte KawPoW form, whatever the other
//! version bits.

use super::{auxpow, bitcoin, kawpow};
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::BlockHeader;
use serialization::Reader;

/// The mixed KawPoW and merged-mined layout.
#[derive(Debug)]
pub(crate) struct KawpowAuxpowMixed;

impl HeaderLayout for KawpowAuxpowMixed {
    fn names(&self) -> &'static [&'static str] { &["kawpow_auxpow_mixed"] }

    fn read(&self, reader: &mut Reader<&[u8]>, ctx: &HeaderContext) -> Result<BlockHeader, serialization::Error> {
        let version: u32 = reader.read()?;
        if auxpow::has_flag(version) {
            let mut header = bitcoin::read_after_version(reader, version)?;
            if !ctx.in_list && !reader.is_finished() {
                header.aux_pow = Some(auxpow::read_proof(reader)?);
            }
            return Ok(header);
        }
        kawpow::read_after_version(reader, version)
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity {
        if auxpow::carries_proof(served) {
            HeaderIdentity::MergedMiningBase
        } else {
            HeaderIdentity::WholeHeader
        }
    }

    fn retries_as_plain(&self) -> bool { true }
}
