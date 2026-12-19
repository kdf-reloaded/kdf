//! The Qtum layout (`chain_variant` `"QTUM"`, and a `QTUM` or `QRC20` protocol coin without a header
//! key; CRD ch.37 §37.5.8): the forms of the default layout recognised by version, except the
//! proof-of-node form, and for the version value `0x20000000` the Qtum proof-of-stake header. It has no
//! retry as plain 80-byte headers.

use super::{bitcoin, detect};
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeader, MAX_BLOCK_SIG_DLGT_BYTES};
use serialization::Reader;
use std::io;

/// The version value of the Qtum proof-of-stake header.
pub(crate) const QTUM_BLOCK_HEADER_VERSION: u32 = 0x2000_0000;

/// The Qtum layout.
#[derive(Debug)]
pub(crate) struct Qtum;

impl HeaderLayout for Qtum {
    fn names(&self) -> &'static [&'static str] { &["QTUM"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<BlockHeader, serialization::Error> {
        detect::read_by_version(reader, true)
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity { detect::identity_by_version(served, true) }
}

/// The rest of a Qtum proof-of-stake header after its version field: the standard 80 bytes, the state
/// and UTXO roots, the stake outpoint and the block signature.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    let mut header = bitcoin::read_after_version(reader, version)?;
    header.hash_state_root = Some(reader.read()?);
    header.hash_utxo_root = Some(reader.read()?);
    header.prevout_stake = Some(reader.read()?);
    header.vch_block_sig_dlgt = Some(reader.read_list_max(MAX_BLOCK_SIG_DLGT_BYTES)?);
    Ok(header)
}
