//! The Kerrigan layout (`chain_variant` `"KRGN"`; CRD ch.37 R37.5.11): the form of each header follows
//! the mining algorithm in bits 8 to 11 of its own version. The layout has no fixed length, so a header
//! that does not read exactly is malformed: there is no retry as a plain 80-byte header. The chain's
//! identity hash is not implemented (R37.5.11, D37.5.11.2).

use super::bitcoin;
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::{BlockHeaderBits, BlockHeaderNonce, HeaderFields};
use primitives::hash::H256;
use serialization::Reader;

/// Bits 8 to 11 of a Kerrigan header's version select the mining algorithm and with it the form.
const KERRIGAN_ALGO_MASK: u32 = 0x0000_0F00;
/// X11: the standard 80-byte header.
const KERRIGAN_ALGO_X11: u32 = 0x0000;
/// KawPoW: the standard 80 bytes with the 32-bit nonce kept, then a 44-byte trailer (124 bytes).
const KERRIGAN_ALGO_KAWPOW: u32 = 0x0200;
/// Equihash(200,9): the Equihash form with a 1344-byte solution.
const KERRIGAN_ALGO_EQUIHASH_200_9: u32 = 0x0400;
/// Equihash(192,7): the Equihash form with a 400-byte solution.
const KERRIGAN_ALGO_EQUIHASH_192_7: u32 = 0x0600;
/// Upper bound on a Kerrigan Equihash solution in bytes: the chain's own wire bound. No exact length is
/// applied per algorithm.
const KERRIGAN_MAX_SOLUTION_BYTES: usize = 1400;

/// The Kerrigan layout.
#[derive(Debug)]
pub(crate) struct Kerrigan;

impl HeaderLayout for Kerrigan {
    fn names(&self) -> &'static [&'static str] { &["KRGN"] }

    /// X11 is the standard 80 bytes. KawPoW is the standard 80 bytes, the 32-bit nonce included, then
    /// the 44-byte trailer. Both Equihash algorithms use one form: a 32-byte reserved field between the
    /// Merkle root and the time, compact bits, a 256-bit nonce and a length-prefixed solution of at
    /// most [`KERRIGAN_MAX_SOLUTION_BYTES`]. Any other value of the algorithm bits is an error naming
    /// the version.
    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version: u32 = reader.read()?;
        let algorithm = version & KERRIGAN_ALGO_MASK;
        match algorithm {
            KERRIGAN_ALGO_X11 | KERRIGAN_ALGO_KAWPOW => {
                let fields = bitcoin::read_after_version(reader, version)?;
                if algorithm == KERRIGAN_ALGO_KAWPOW {
                    // The trailer: block height, 64-bit nonce and mix hash.
                    let _height: u32 = reader.read()?;
                    let _nonce_64: u64 = reader.read()?;
                    let _mix_hash: H256 = reader.read()?;
                }
                Ok(fields)
            },
            KERRIGAN_ALGO_EQUIHASH_200_9 | KERRIGAN_ALGO_EQUIHASH_192_7 => {
                let previous_header_hash = reader.read()?;
                let merkle_root_hash = reader.read()?;
                let _reserved: H256 = reader.read()?;
                let time = reader.read()?;
                let bits = BlockHeaderBits::Compact(reader.read()?);
                let nonce = BlockHeaderNonce::H256(reader.read()?);
                let _solution: Vec<u8> = reader.read_list_max(KERRIGAN_MAX_SOLUTION_BYTES)?;
                Ok(HeaderFields {
                    version,
                    previous_header_hash,
                    merkle_root_hash,
                    time,
                    bits,
                    nonce,
                })
            },
            other => Err(serialization::Error::Custom(format!(
                "Kerrigan header version {version:#010x}: the algorithm bits (8 to 11) hold {:#x}, which the \
                 chain does not use",
                other >> 8
            ))),
        }
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::NotKnown }

    fn may_name_unknown_identity(&self) -> bool { true }
}
