//! The LBRY layout (`chain_variant` `"LBC"`; CRD ch.37 R37.5.2, R37.5.5): 112 bytes, the claim-trie root
//! after the Merkle root, in every header whatever its version value. The layout is fixed, so a header
//! of another length is malformed: there is no retry as a plain 80-byte header (R37.5.6).

use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeader, BlockHeaderBits, BlockHeaderNonce};
use serialization::Reader;

/// The LBRY layout.
#[derive(Debug)]
pub(crate) struct Lbry;

impl HeaderLayout for Lbry {
    fn names(&self) -> &'static [&'static str] { &["LBC"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<BlockHeader, serialization::Error> {
        let version = reader.read()?;
        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;
        let claim_trie_root = reader.read()?;
        let time = reader.read()?;
        let bits = BlockHeaderBits::Compact(reader.read()?);
        let nonce = BlockHeaderNonce::U32(reader.read()?);
        let mut header = BlockHeader::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.claim_trie_root = Some(claim_trie_root);
        Ok(header)
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }
}
