//! The interface every block header layout implements (CRD ch.37 §37.5; plan
//! `docs/plans/utxo-header-layouts.md`, *Design*). The [`super::driver`] reads single headers and
//! lists through it; the layouts live in [`super::layouts`], one file each.

use super::HeaderFields;
use serialization::Reader;
use std::fmt;

/// What a layout knows about the header it reads, besides its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderContext {
    /// The block height of the header: the requested height of a single header, or the start height of
    /// a list plus the header's position in it.
    pub height: u64,
    /// Whether the header is part of a list. Some servers strip the merged-mining proof in a list but
    /// not from a single header.
    pub in_list: bool,
}

/// Which bytes of a served header its identity hash (double SHA-256) is taken over (CRD ch.37
/// R37.5.7, R37.5.12c).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderIdentity {
    /// The whole header as served.
    WholeHeader,
    /// The 80-byte base of a merged-mined header, without its proof (R37.5.7).
    MergedMiningBase,
    /// A proof-of-node header without its block signature, length byte included: the first 144
    /// bytes (R37.5.12c).
    WithoutBlockSignature,
    /// The chain's identity hash is not implemented for this layout (Kerrigan, R37.5.11).
    NotKnown,
}

/// Bytes of a merged-mined header's base: the standard 80-byte header.
const MERGED_MINING_BASE_LEN: usize = 80;
/// Bytes of a proof-of-node header before its block signature (R37.5.12c).
const PROOF_OF_NODE_SIGNED_LEN: usize = 144;

impl HeaderIdentity {
    /// The bytes of `served` that are hashed, or `None` when the identity is not known or `served` is
    /// shorter than the rule needs.
    pub fn hashed_bytes(self, served: &[u8]) -> Option<&[u8]> {
        match self {
            HeaderIdentity::WholeHeader => Some(served),
            HeaderIdentity::MergedMiningBase => served.get(..MERGED_MINING_BASE_LEN),
            HeaderIdentity::WithoutBlockSignature => served.get(..PROOF_OF_NODE_SIGNED_LEN),
            HeaderIdentity::NotKnown => None,
        }
    }
}

/// One block header layout. A coin's selection is a reference to one entry of the table
/// [`super::layouts::LAYOUTS`]; its `Debug` form names the layout.
pub trait HeaderLayout: Sync + fmt::Debug {
    /// Every name a coin entry may use to select the layout, the preferred one first.
    fn names(&self) -> &'static [&'static str];

    /// Reads one header from `reader`, which is positioned at the header's first byte, and returns its six
    /// fields. Whatever else the header carries is read and checked here, and not kept; the driver records
    /// the bytes the header was served as.
    ///
    /// # Errors
    ///
    /// The codec error of the first field that cannot be read, or a [`serialization::Error::Custom`]
    /// for a value the layout refuses.
    fn read(&self, reader: &mut Reader<&[u8]>, ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error>;

    /// Which bytes of `served`, the bytes of one header this layout read, its identity hash is taken
    /// over. Layouts that choose a form per header (by the version field) choose the identity the
    /// same way, so the served bytes are passed in.
    fn identity(&self, served: &[u8]) -> HeaderIdentity;

    /// Whether the driver reads the headers again as plain 80-byte ones when this layout does not
    /// read them exactly and the served bytes are exactly 80 per header (CRD ch.37 R37.5.6).
    fn retries_as_plain(&self) -> bool { false }
}

/// Two layouts are the same entry of the table when they have the same names: each name belongs to
/// one entry only.
impl PartialEq for dyn HeaderLayout {
    fn eq(&self, other: &Self) -> bool { self.names() == other.names() }
}

impl Eq for dyn HeaderLayout {}
