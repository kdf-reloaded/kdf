//! The default layout (CRD ch.37 R37.5.4, R37.5.6): each header's form is recognised by its own version
//! value (and, for Firo, its time), and headers that this does not read exactly are read again as plain
//! 80-byte ones when they were served as exactly 80 bytes each. It reads a coin without a header key
//! and the `chain_variant` values whose own rules are not built yet (`"BTC"`, `"PPC"`, `"RICK"`,
//! `"MORTY"`, `"RVN"`; CRD ch.37 §37.5.8).
//!
//! The retry exists because one version value can belong to more than one form: a chain whose blocks
//! signal only BIP9 bit 28 produces the KawPoW version value on standard headers, and a BIP9 chain may
//! signal bit 8, the merged-mining flag. The proof-of-node form needs at least 145 bytes, so a standard
//! header of version 100 is never taken for one (R37.5.12b).

use super::{auxpow, bitcoin, equihash, firo, flux, kawpow, qtum};
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::BlockHeader;
use serialization::Reader;
use std::io;

/// The default layout.
#[derive(Debug)]
pub(crate) struct Detect;

impl HeaderLayout for Detect {
    fn names(&self) -> &'static [&'static str] { &["BTC", "PPC", "RICK", "MORTY", "RVN"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<BlockHeader, serialization::Error> {
        read_by_version(reader, false)
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity { identity_by_version(served, false) }

    fn retries_as_plain(&self) -> bool { true }
}

/// Reads one header in the form its version value names. With `qtum` (the Qtum layout) the Qtum
/// extension is read for the Qtum version value and the proof-of-node form is never chosen.
///
/// The forms, by version value: 100 the proof-of-node form (not with `qtum`); 4 (Verus: 4 once bit 16
/// is cleared) the Equihash form; the merged-mining flag the merged-mining form; `0x20001000` one of
/// the Firo forms; `0x20000000` with `qtum` the Qtum form; `0x30000000` the KawPoW form; any other
/// value the standard 80-byte header.
pub(crate) fn read_by_version<T: io::Read>(
    reader: &mut Reader<T>,
    qtum: bool,
) -> Result<BlockHeader, serialization::Error> {
    let (version, is_verus) = equihash::unmask_verus(reader.read()?);
    if version == flux::PROOF_OF_NODE_VERSION && !qtum {
        return flux::read_after_version(reader, version);
    }
    if version == equihash::EQUIHASH_VERSION {
        return equihash::read_after_version(reader, version, is_verus);
    }
    if auxpow::has_flag(version) {
        return auxpow::read_after_version(reader, version);
    }
    if version == firo::MTP_POW_VERSION {
        return firo::read_after_version(reader, version);
    }
    if version == qtum::QTUM_BLOCK_HEADER_VERSION && qtum {
        return qtum::read_after_version(reader, version);
    }
    if version == kawpow::KAWPOW_VERSION {
        return kawpow::read_after_version(reader, version);
    }
    bitcoin::read_after_version(reader, version)
}

/// The identity of a header that [`read_by_version`] read from `served`: the 80-byte base of a
/// merged-mined header that carries its proof, the bytes before the block signature of a proof-of-node
/// header (not with `qtum`), otherwise the whole header.
pub(crate) fn identity_by_version(served: &[u8], qtum: bool) -> HeaderIdentity {
    if auxpow::carries_proof(served) {
        return HeaderIdentity::MergedMiningBase;
    }
    if !qtum && flux::is_proof_of_node(served) {
        return HeaderIdentity::WithoutBlockSignature;
    }
    HeaderIdentity::WholeHeader
}
