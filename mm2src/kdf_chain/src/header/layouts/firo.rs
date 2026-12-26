//! The two Firo forms (CRD ch.37 R37.5.2), both with the version value `0x20001000`: before the switch
//! time the standard 80 bytes and the MTP tail, at or after it the ProgPoW form, whose nonce sits in
//! its tail.
//!
//! As a layout (`firo`; CRD ch.37 R37.5.14) a header of version `0x20001000` is read in the Firo form
//! its time names (R37.5.5), and any other header as std-80, as under the default; a header of that
//! version served as 80 bytes is read by the retry as plain 80-byte headers (R37.5.6).

use super::bitcoin;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use primitives::hash::H256;
use serialization::Reader;
use std::io;

/// The version value of both Firo forms.
pub(crate) const MTP_POW_VERSION: u32 = 0x2000_1000;
/// The block time from which a Firo header has the ProgPoW form.
pub(crate) const PROG_POW_SWITCH_TIME: u32 = 1_635_228_000;

/// The Firo layout.
#[derive(Debug)]
pub(crate) struct Firo;

impl HeaderLayout for Firo {
    fn names(&self) -> &'static [&'static str] { &["firo"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version = reader.read()?;
        if version == MTP_POW_VERSION {
            read_after_version(reader, version)
        } else {
            bitcoin::read_after_version(reader, version)
        }
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }

    fn retries_as_plain(&self) -> bool { true }
}

/// The rest of a Firo header after its version field; the form follows the header's own time.
pub(crate) fn read_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<HeaderFields, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let nonce = if time >= PROG_POW_SWITCH_TIME {
        // The ProgPoW tail (height, 64-bit nonce, mix hash) carries the nonce: there is no 32-bit nonce
        // field, and the header's nonce reads as zero.
        let _height: u32 = reader.read()?;
        let _nonce_64: u64 = reader.read()?;
        let _mix_hash: H256 = reader.read()?;
        BlockHeaderNonce::U32(0)
    } else {
        let nonce = BlockHeaderNonce::U32(reader.read()?);
        // The MTP tail: MTP version, MTP hash and two reserved hashes.
        let _version_mtp: i32 = reader.read()?;
        let _mtp_hash_value: H256 = reader.read()?;
        let _reserved_0: H256 = reader.read()?;
        let _reserved_1: H256 = reader.read()?;
        nonce
    };
    Ok(HeaderFields {
        version,
        previous_header_hash,
        merkle_root_hash,
        time,
        bits,
        nonce,
    })
}
