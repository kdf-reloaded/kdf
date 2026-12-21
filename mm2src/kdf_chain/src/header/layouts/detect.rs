//! The default layout (`detect`; CRD ch.37 R37.5.4, R37.5.6, R37.5.14): each header's form is recognised
//! by its own version value (and, for Firo, its time), and headers that this does not read exactly are
//! read again as plain 80-byte ones when they were served as exactly 80 bytes each. It reads a coin
//! without a header key (except the QTUM and QRC20 protocol types), and a coin that selects it by name.
//!
//! The retry exists because one version value can belong to more than one form: a chain whose blocks
//! signal only BIP9 bit 28 produces the KawPoW version value on standard headers, and a BIP9 chain may
//! signal bit 8, the merged-mining flag. The proof-of-node form needs at least 145 bytes, so a standard
//! header of version 100 is never taken for one (R37.5.12b).

use super::{auxpow, bitcoin, equihash, firo, flux, kawpow, qtum};
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::HeaderFields;
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use serialization::Reader;
use std::io;

/// The default layout.
#[derive(Debug)]
pub(crate) struct Detect;

impl HeaderLayout for Detect {
    fn names(&self) -> &'static [&'static str] { &["detect"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        read_by_version(reader, false)
    }

    fn identity(&self, served: &[u8]) -> HeaderIdentity { identity_by_version(served, false) }

    fn retries_as_plain(&self) -> bool { true }
}

/// A form of header the default layout recognises by version value (CRD ch.37 R37.5.2, R37.5.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HeaderForm {
    /// The standard 80-byte header.
    Standard,
    /// The standard 80 bytes followed by the merged-mining proof.
    MergedMining,
    /// The Equihash form, Verus included.
    Equihash,
    /// One of the two Firo forms (MTP or ProgPoW, by the header's time).
    Firo,
    /// The 120-byte KawPoW form.
    Kawpow,
    /// The proof-of-node form of version 100.
    ProofOfNode,
    /// The Qtum proof-of-stake form, which only the Qtum layout reads; the default never does.
    Qtum,
}

impl HeaderForm {
    /// A short name of the form, for log lines.
    pub fn name(self) -> &'static str {
        match self {
            HeaderForm::Standard => "standard 80-byte",
            HeaderForm::MergedMining => "merged-mining",
            HeaderForm::Equihash => "Equihash",
            HeaderForm::Firo => "Firo",
            HeaderForm::Kawpow => "KawPoW",
            HeaderForm::ProofOfNode => "proof-of-node",
            HeaderForm::Qtum => "Qtum",
        }
    }
}

/// The form a header of `version` (Verus bit already cleared) is read in. With `qtum` (the Qtum layout)
/// the Qtum form is chosen for the Qtum version value and the proof-of-node form is never chosen.
///
/// The forms, by version value: 100 the proof-of-node form (not with `qtum`); 4 (Verus: 4 once bit 16
/// is cleared) the Equihash form; the merged-mining flag the merged-mining form; `0x20001000` one of
/// the Firo forms; `0x20000000` with `qtum` the Qtum form; `0x30000000` the KawPoW form; any other
/// value the standard 80-byte header.
fn form_by_version(version: u32, qtum: bool) -> HeaderForm {
    if version == flux::PROOF_OF_NODE_VERSION && !qtum {
        HeaderForm::ProofOfNode
    } else if version == equihash::EQUIHASH_VERSION {
        HeaderForm::Equihash
    } else if auxpow::has_flag(version) {
        HeaderForm::MergedMining
    } else if version == firo::MTP_POW_VERSION {
        HeaderForm::Firo
    } else if version == qtum::QTUM_BLOCK_HEADER_VERSION && qtum {
        HeaderForm::Qtum
    } else if version == kawpow::KAWPOW_VERSION {
        HeaderForm::Kawpow
    } else {
        HeaderForm::Standard
    }
}

/// Reads one header in the form its version value names ([`form_by_version`]).
pub(crate) fn read_by_version<T: io::Read>(
    reader: &mut Reader<T>,
    qtum: bool,
) -> Result<HeaderFields, serialization::Error> {
    let version = equihash::unmask_verus(reader.read()?);
    match form_by_version(version, qtum) {
        HeaderForm::ProofOfNode => flux::read_after_version(reader, version),
        HeaderForm::Equihash => equihash::read_after_version(reader, version),
        HeaderForm::MergedMining => auxpow::read_after_version(reader, version),
        HeaderForm::Firo => firo::read_after_version(reader, version),
        HeaderForm::Qtum => qtum::read_after_version(reader, version),
        HeaderForm::Kawpow => kawpow::read_after_version(reader, version),
        HeaderForm::Standard => bitcoin::read_after_version(reader, version),
    }
}

/// The form in which the default layout read a header that was served as `served` (CRD ch.37
/// R37.5.14d). A header of exactly 80 bytes was read as the standard header (every other form is
/// longer, so a header of another form that was served as 80 bytes was read again as a standard one);
/// any longer header was read in the form its version value names.
pub fn form_read_by_default(served: &[u8]) -> HeaderForm {
    match served.get(..4) {
        Some(&[a, b, c, d]) if served.len() > MIN_RAW_HEADER_SIZE => {
            form_by_version(equihash::unmask_verus(u32::from_le_bytes([a, b, c, d])), false)
        },
        _ => HeaderForm::Standard,
    }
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
