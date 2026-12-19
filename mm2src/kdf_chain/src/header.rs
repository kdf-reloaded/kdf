//! Block header model spanning every coin variant supported by KDF.
//!
//! The base layout is the 80-byte Bitcoin header (version, prev-hash, merkle
//! root, time, bits, nonce). Every other field is an optional extension
//! conditioned on `version` and — for Qtum — on the runtime coin variant
//! threaded through the `Reader`.

use crypto::dhash256;
use hex::FromHex;
use primitives::bytes::Bytes;
use primitives::compact::Compact;
use primitives::hash::H256;
use primitives::U256;
use serialization::{deserialize, serialize, CoinVariant, Deserializable, Reader, Serializable, Stream};
use std::io;

use crate::raw_header::MIN_RAW_HEADER_SIZE;
use crate::transaction::{deserialize_tx, OutPoint, Transaction, TxType};

// Multi-coin block-version magic numbers.
/// AuxPoW (merged-mining) flag, bit 8 of the block version (CRD ch.37 R37.5.2). The chain ID
/// sits in the upper 16 bits; the rest of the version is chain-specific and changes over time,
/// so the flag is the only stable discriminator.
const AUX_POW_VERSION_BIT: u32 = 0x0000_0100;
const MTP_POW_VERSION: u32 = 0x2000_1000;
const PROG_POW_SWITCH_TIME: u32 = 1_635_228_000;
const QTUM_BLOCK_HEADER_VERSION: u32 = 536_870_912;
/// Ravencoin KAWPOW.
const KAWPOW_VERSION: u32 = 805_306_368;
/// Verus uses bit 16 of the version field to flag verus-blocks.
const VERUS_VERSION_BIT: u32 = 0x0001_0000;
/// Flux proof-of-node header (CRD ch.37 R37.5.12a). Exactly this value: the chain's own rule is "100 or above", but a
/// higher value says nothing about the family on another chain (every version-bits value is higher too).
const PROOF_OF_NODE_VERSION: u32 = 100;

/// Wire-level union for the nonce field — Bitcoin uses `u32`, Equihash uses
/// `H256`.
#[derive(Clone, Debug, PartialEq)]
pub enum BlockHeaderNonce {
    U32(u32),
    H256(H256),
}

impl Serializable for BlockHeaderNonce {
    fn serialize(&self, s: &mut Stream) {
        match self {
            BlockHeaderNonce::U32(n) => s.append(n),
            BlockHeaderNonce::H256(h) => s.append(h),
        };
    }
}

/// Wire-level union for the difficulty target — most chains use the compact
/// 32-bit packed form; Equihash chains use a raw `u32` target.
#[derive(Clone, Debug, PartialEq)]
pub enum BlockHeaderBits {
    Compact(Compact),
    U32(u32),
}

impl Serializable for BlockHeaderBits {
    fn serialize(&self, s: &mut Stream) {
        match self {
            BlockHeaderBits::Compact(c) => s.append(c),
            BlockHeaderBits::U32(n) => s.append(n),
        };
    }
}

/// Upper bound on the number of hashes in an AuxPoW merkle branch. `branch_side_mask` is an `i32`
/// holding one left/right bit per level, so a branch longer than 32 levels has levels the mask cannot
/// address; real branches are at most the depth of a block's transaction tree or of the
/// merged-mining slot tree (a few tens of levels at the very most).
const MAX_MERKLE_BRANCH_HASHES: usize = 32;
/// Upper bound on a header's Equihash/Verus `solution` in bytes (1 MiB). The largest known real
/// solutions are a few KiB (Equihash 200,9 is 1344 bytes; Verus adds merge-mining data); no chain
/// of this lineage allows a header larger than its block, and a `u8` list of this size is a trivial
/// allocation. The aim is only to refuse the multi-gigabyte lengths a hostile server can request.
const MAX_SOLUTION_BYTES: usize = 1 << 20;
/// Upper bound in bytes on the block signature a header carries. Two layouts use it: Qtum's
/// `vch_block_sig_dlgt`, a compact signature (65 bytes) plus, for delegated staking, the delegation fee
/// and delegation signature, i.e. about 130 bytes; and the block signature of a proof-of-node header
/// (CRD ch.37 R37.5.12), an encoded signature of about 70 bytes. 4096 leaves a wide margin for
/// variable-length encodings.
const MAX_BLOCK_SIG_DLGT_BYTES: usize = 4096;

/// Bits 8 to 11 of a Kerrigan header's version select the mining algorithm and with it the layout
/// (CRD ch.37 R37.5.11).
const KERRIGAN_ALGO_MASK: u32 = 0x0000_0F00;
/// X11: the standard 80-byte header.
const KERRIGAN_ALGO_X11: u32 = 0x0000;
/// KawPoW: the standard 80 bytes with the 32-bit nonce kept, then a 44-byte trailer (124 bytes).
const KERRIGAN_ALGO_KAWPOW: u32 = 0x0200;
/// Equihash(200,9): the Equihash form with a 1344-byte solution.
const KERRIGAN_ALGO_EQUIHASH_200_9: u32 = 0x0400;
/// Equihash(192,7): the Equihash form with a 400-byte solution.
const KERRIGAN_ALGO_EQUIHASH_192_7: u32 = 0x0600;
/// Upper bound on a Kerrigan Equihash solution in bytes: the chain's own wire bound. No exact
/// length is applied per algorithm.
const KERRIGAN_MAX_SOLUTION_BYTES: usize = 1400;

/// AuxPoW merkle proof branch (used by Doge/Syscoin merged mining).
#[derive(Clone, Debug, PartialEq, Serializable)]
pub struct MerkleBranch {
    branch_hashes: Vec<H256>,
    branch_side_mask: i32,
}

// Hand-written rather than derived: the derive reads every `Vec` field unbounded (and `Block`'s
// transaction list legitimately needs a far larger bound than a merkle branch).
impl Deserializable for MerkleBranch {
    fn deserialize<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error>
    where
        Self: Sized,
    {
        Ok(MerkleBranch {
            branch_hashes: reader.read_list_max(MAX_MERKLE_BRANCH_HASHES)?,
            branch_side_mask: reader.read()?,
        })
    }
}

/// AuxPoW container — wraps the parent-chain coinbase plus merkle proofs
/// linking it back into the auxiliary chain header.
/// <https://en.bitcoin.it/wiki/Merged_mining_specification#Merged_mining_coinbase>
#[derive(Clone, Debug, PartialEq)]
pub struct AuxPow {
    coinbase_tx: Transaction,
    parent_block_hash: H256,
    coinbase_branch: MerkleBranch,
    blockchain_branch: MerkleBranch,
    parent_block_header: Box<BlockHeader>,
}

impl Serializable for AuxPow {
    fn serialize(&self, s: &mut Stream) {
        s.append(&self.coinbase_tx);
        s.append(&self.parent_block_hash);
        s.append(&self.coinbase_branch);
        s.append(&self.blockchain_branch);
        s.append(self.parent_block_header.as_ref());
    }
}

/// Firo ProgPoW header tail.
/// <https://github.com/firoorg/firo/blob/904984eecdc15df5de19bd34c70fd989847a2f08/src/primitives/block.h#L197>
#[derive(Clone, Debug, Deserializable, PartialEq, Serializable)]
pub struct ProgPow {
    n_height: u32,
    n_nonce_64: u64,
    mix_hash: H256,
}

/// Kerrigan KawPoW header tail: block height, 64-bit nonce and mix hash, written after the 32-bit
/// nonce (CRD ch.37 R37.5.11). Kept apart from `n_height`, `n_nonce_u64` and `mix_hash` because the
/// serializer omits the 32-bit nonce whenever `n_height` is set (the Ravencoin layout).
#[derive(Clone, Debug, Deserializable, PartialEq, Serializable)]
pub struct KerriganKawpow {
    pub height: u32,
    pub nonce64: u64,
    pub mix_hash: H256,
}

/// Tail of a Flux proof-of-node header, after the bits: the collateral outpoint and the block signature
/// (CRD ch.37 R37.5.12). The layout has no nonce. Definition: `src/primitives/block.h` of the public `fluxd`
/// repository.
#[derive(Clone, Debug, PartialEq)]
pub struct ProofOfNode {
    pub collateral: OutPoint,
    /// Not part of the bytes the identity hash is taken over (R37.5.12c).
    pub block_signature: Vec<u8>,
}

/// Firo MTP header tail.
/// <https://github.com/firoorg/firo/blob/75f72d061eb793c39148c6d3f3eb5595159fdca0/src/primitives/block.h#L159>
#[derive(Clone, Debug, Deserializable, PartialEq, Serializable)]
pub struct MtpPow {
    n_version_mtp: i32,
    mtp_hash_value: H256,
    reserved_0: H256,
    reserved_1: H256,
}

/// Universal block header. Only the first six fields are present on every
/// chain; the rest are coin-specific extensions populated by the
/// `Deserializable` impl based on `version` (and, for Qtum, the
/// `Reader::coin_variant()` hint).
#[derive(Clone, Debug, PartialEq)]
pub struct BlockHeader {
    pub version: u32,
    pub previous_header_hash: H256,
    pub merkle_root_hash: H256,
    pub hash_final_sapling_root: Option<H256>,
    pub time: u32,
    pub bits: BlockHeaderBits,
    pub nonce: BlockHeaderNonce,
    pub solution: Option<Vec<u8>>,
    pub aux_pow: Option<AuxPow>,
    pub prog_pow: Option<ProgPow>,
    pub mtp_pow: Option<MtpPow>,
    pub is_verus: bool,
    /// Qtum: <https://github.com/qtumproject/qtum/blob/2792457a6a7b7922bc33ba934c3ed47a3ff66bf9/src/primitives/block.h#L30>
    pub hash_state_root: Option<H256>,
    pub hash_utxo_root: Option<H256>,
    pub prevout_stake: Option<OutPoint>,
    pub vch_block_sig_dlgt: Option<Vec<u8>>,
    /// Ravencoin KAWPOW: <https://github.com/RavenProject/Ravencoin/blob/61c790447a5afe150d9892705ac421d595a2df60/src/primitives/block.h#L49>
    pub n_height: Option<u32>,
    pub n_nonce_u64: Option<u64>,
    pub mix_hash: Option<H256>,
    /// Riecoin: the time field is a 64-bit integer on the wire (`time` still holds the value, which
    /// is checked to fit 32 bits when read). Set only by the `Riecoin` layout (CRD ch.37 R37.5.9).
    pub wide_time: bool,
    /// LBRY: the claim-trie root, between the Merkle root and the time (CRD ch.37 R37.5.2). Set only
    /// by the `Lbc` layout.
    pub claim_trie_root: Option<H256>,
    /// PIVX: the 32-byte field after the nonce (zerocoin accumulator checkpoint for header versions
    /// 4-6, final Sapling root for 8 and above; CRD ch.37 R37.5.2). Kept apart from
    /// `hash_final_sapling_root`, which sits before the time in the Equihash layout. Set only by the
    /// `Pivx` layout.
    pub pivx_trailer: Option<H256>,
    /// Kerrigan KawPoW: the 44-byte trailer after the 32-bit nonce (CRD ch.37 R37.5.11). Set only by
    /// the `Kerrigan` layout, for headers whose version selects KawPoW.
    pub kerrigan_kawpow: Option<KerriganKawpow>,
    /// Flux proof-of-node: the collateral outpoint and the block signature (CRD ch.37 R37.5.12). Set only for a
    /// header read with that layout, whose nonce is then not on the wire and whose identity hash leaves the block
    /// signature out. A std-80 header of the same version value does not carry it.
    pub proof_of_node: Option<ProofOfNode>,
}

impl BlockHeader {
    /// Block hash = DSHA-256 over the canonical serialization.
    ///
    /// The identity hash is a double-SHA256 of the full header bytes for every family and every PIVX
    /// header version, matching the reference (CRD ch.37 R37.5.7); the chain's own pre-version-4 Quark
    /// hash is not used for identity.
    ///
    /// For a header read with the `Kerrigan` layout this is not the chain's block identity, which is an
    /// X11 hash over the first 80 bytes (X11 and KawPoW headers) or the first 140 bytes (Equihash
    /// headers). That layout serves the median-time-past and block-timestamp reads, which take the time
    /// field only; nothing on those paths uses this value (CRD ch.37 R37.5.11, D37.5.11.2).
    ///
    /// For a header read with the proof-of-node layout the hash is taken over the header without its block
    /// signature, length byte included, that is, over the first 144 bytes (CRD ch.37 R37.5.12c).
    pub fn hash(&self) -> H256 {
        let bytes = serialize(self);
        match &self.proof_of_node {
            Some(tail) => {
                // The signature is the last field written.
                let mut signature = Stream::new();
                signature.append_list(&tail.block_signature);
                dhash256(&bytes[..bytes.len() - signature.out().len()])
            },
            None => dhash256(&bytes),
        }
    }

    pub fn is_prog_pow(&self) -> bool { self.version == MTP_POW_VERSION && self.time >= PROG_POW_SWITCH_TIME }

    pub fn raw(&self) -> Bytes { serialize(self) }

    /// Decodes the difficulty target. The compact form may contain a value
    /// that overflows 256 bits; in that case `Err(target)` carries the raw
    /// (truncated) value to let consumers report a meaningful error.
    pub fn target(&self) -> Result<U256, U256> {
        match self.bits {
            BlockHeaderBits::Compact(compact) => compact.to_u256(),
            BlockHeaderBits::U32(nb) => Ok(U256::from(nb)),
        }
    }

    /// Parses one header from exactly the bytes a chain backend served for it.
    ///
    /// The layout is chosen as the [`Deserializable`] impl chooses it, and the
    /// parse must consume `bytes` exactly. Outside the Qtum variant most
    /// layouts are inferred from the version value alone, and one version value
    /// can belong to more than one family: a chain whose blocks signal only
    /// BIP9 bit 28 produces the KAWPOW version value on standard headers. So
    /// when that inferred parse does not fit and exactly 80 bytes were served,
    /// the header is read with the standard 80-byte layout (CRD ch.37 R37.5.6).
    /// The same holds for version 100, the proof-of-node layout (R37.5.12b): it
    /// needs at least 145 bytes, so a standard header of that version is never
    /// taken for one.
    ///
    /// # Errors
    ///
    /// Returns the codec error of the inferred parse when neither reading
    /// consumes `bytes` exactly.
    pub fn from_served_bytes(bytes: &[u8], coin_variant: CoinVariant) -> Result<Self, serialization::Error> {
        // The layouts a coin selects by configuration (R37.5.9) are read by their own readers. Of
        // them only the mixed layout infers anything per header, and only that one has the
        // exactly-80-byte fallback; the Riecoin layout has a single fixed length.
        match coin_variant {
            CoinVariant::Riecoin => return read_all(bytes, coin_variant, BlockHeader::read_riecoin),
            CoinVariant::KawpowAuxpowMixed => {
                return match read_all(bytes, coin_variant, |reader| BlockHeader::read_mixed(reader, true)) {
                    Err(_) if bytes.len() == MIN_RAW_HEADER_SIZE => {
                        read_all(bytes, CoinVariant::Standard, BlockHeader::read_standard)
                    },
                    parsed => parsed,
                };
            },
            // LBRY fixes its layout unconditionally: a header of any other length is malformed, so
            // there is no std-80 re-read (R37.5.6).
            CoinVariant::Lbc => return read_all(bytes, coin_variant, BlockHeader::read_lbc),
            // Kerrigan takes each header's layout from its own version and has no fixed length, so a
            // header that does not read exactly is malformed: there is no std-80 re-read (R37.5.11).
            CoinVariant::Kerrigan => return read_all(bytes, coin_variant, BlockHeader::read_kerrigan),
            // The trailing field is chosen by the header's own version, a within-family choice that
            // the guard of R37.5.6 covers.
            CoinVariant::Pivx => {
                return match read_all(bytes, coin_variant, BlockHeader::read_pivx) {
                    Err(_) if bytes.len() == MIN_RAW_HEADER_SIZE => {
                        read_all(bytes, CoinVariant::Standard, BlockHeader::read_standard)
                    },
                    parsed => parsed,
                };
            },
            CoinVariant::Standard | CoinVariant::Qtum => (),
        }
        let layout_inferred = !coin_variant.is_qtum();
        match read_all(bytes, coin_variant, |reader| reader.read()) {
            Err(_) if layout_inferred && bytes.len() == MIN_RAW_HEADER_SIZE => {
                read_all(bytes, CoinVariant::Standard, BlockHeader::read_standard)
            },
            parsed => parsed,
        }
    }

    /// Parses `count` consecutive headers from the concatenated bytes a chain
    /// backend served for them (for example the `hex` of an Electrum
    /// `blockchain.block.headers` response).
    ///
    /// The list must end exactly at the end of `bytes`; a list that runs out
    /// early or leaves trailing bytes is rejected whole, never truncated. The
    /// standard-layout fallback of [`BlockHeader::from_served_bytes`] applies
    /// to the whole list when `bytes` is exactly `count` standard headers long.
    /// The proof-of-node layout (version 100, CRD ch.37 R37.5.12) is chosen header
    /// by header like the other inferred layouts, so a list that crosses the change
    /// to it is read at its true boundaries; it can never consume a list of
    /// standard headers exactly, so such a list always reaches the fallback.
    ///
    /// # Errors
    ///
    /// Returns the codec error of the inferred parse when neither reading
    /// yields exactly `count` headers ending at the end of `bytes`.
    pub fn list_from_served_bytes(
        bytes: &[u8],
        count: usize,
        coin_variant: CoinVariant,
    ) -> Result<Vec<Self>, serialization::Error> {
        match coin_variant {
            CoinVariant::Riecoin => {
                return read_all(bytes, coin_variant, |reader| {
                    (0..count).map(|_| BlockHeader::read_riecoin(reader)).collect()
                });
            },
            CoinVariant::KawpowAuxpowMixed => {
                // Each header's layout, and so its length, comes from its own version field, so the
                // list is read at its true boundaries. A merged-mined header is exactly 80 bytes
                // here (the servers strip the proof, R37.5.9b).
                let mixed = read_all(bytes, coin_variant, |reader| {
                    (0..count).map(|_| BlockHeader::read_mixed(reader, false)).collect()
                });
                return match mixed {
                    Err(_) if count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
                        read_all(bytes, CoinVariant::Standard, |reader| {
                            (0..count).map(|_| BlockHeader::read_standard(reader)).collect()
                        })
                    },
                    parsed => parsed,
                };
            },
            CoinVariant::Lbc => {
                return read_all(bytes, coin_variant, |reader| {
                    (0..count).map(|_| BlockHeader::read_lbc(reader)).collect()
                });
            },
            CoinVariant::Kerrigan => {
                // Each header's layout, and so its length, comes from its own version field, so the
                // list is read header by header at the true boundaries, and must end exactly at the
                // end of `bytes` (R37.5.11.2). No std-80 re-read.
                return read_all(bytes, coin_variant, |reader| {
                    (0..count).map(|_| BlockHeader::read_kerrigan(reader)).collect()
                });
            },
            CoinVariant::Pivx => {
                // Each header's length comes from its own version field, so the list is read at its
                // true boundaries.
                let pivx = read_all(bytes, coin_variant, |reader| {
                    (0..count).map(|_| BlockHeader::read_pivx(reader)).collect()
                });
                return match pivx {
                    Err(_) if count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
                        read_all(bytes, CoinVariant::Standard, |reader| {
                            (0..count).map(|_| BlockHeader::read_standard(reader)).collect()
                        })
                    },
                    parsed => parsed,
                };
            },
            CoinVariant::Standard | CoinVariant::Qtum => (),
        }
        let layout_inferred = !coin_variant.is_qtum();
        match read_all(bytes, coin_variant, |reader| {
            (0..count).map(|_| reader.read()).collect()
        }) {
            Err(_) if layout_inferred && count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
                read_all(bytes, CoinVariant::Standard, |reader| {
                    (0..count).map(|_| BlockHeader::read_standard(reader)).collect()
                })
            },
            parsed => parsed,
        }
    }

    /// Reads the standard 80-byte layout, whatever the version value says.
    fn read_standard<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error> {
        let version = reader.read()?;
        Self::read_standard_after_version(reader, version)
    }

    /// The rest of the standard 80-byte layout, after its version field was read.
    fn read_standard_after_version<T: io::Read>(
        reader: &mut Reader<T>,
        version: u32,
    ) -> Result<Self, serialization::Error> {
        Ok(Self::plain(
            version,
            reader.read()?,
            reader.read()?,
            reader.read()?,
            BlockHeaderBits::Compact(reader.read()?),
            BlockHeaderNonce::U32(reader.read()?),
        ))
    }

    /// A header with the six base fields and no extension.
    fn plain(
        version: u32,
        previous_header_hash: H256,
        merkle_root_hash: H256,
        time: u32,
        bits: BlockHeaderBits,
        nonce: BlockHeaderNonce,
    ) -> Self {
        BlockHeader {
            version,
            previous_header_hash,
            merkle_root_hash,
            hash_final_sapling_root: None,
            time,
            bits,
            nonce,
            solution: None,
            aux_pow: None,
            prog_pow: None,
            mtp_pow: None,
            is_verus: false,
            hash_state_root: None,
            hash_utxo_root: None,
            prevout_stake: None,
            vch_block_sig_dlgt: None,
            n_height: None,
            n_nonce_u64: None,
            mix_hash: None,
            wide_time: false,
            claim_trie_root: None,
            pivx_trailer: None,
            kerrigan_kawpow: None,
            proof_of_node: None,
        }
    }

    /// Reads the rest of a proof-of-node header, after its version field was read: previous hash, Merkle root,
    /// final Sapling root, time, compact bits, collateral outpoint and block signature (CRD ch.37 R37.5.12).
    fn read_proof_of_node_after_version<T: io::Read>(
        reader: &mut Reader<T>,
        version: u32,
    ) -> Result<Self, serialization::Error> {
        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;
        let final_sapling_root = reader.read()?;
        let time = reader.read()?;
        let bits = BlockHeaderBits::Compact(reader.read()?);
        let tail = ProofOfNode {
            collateral: reader.read()?,
            block_signature: reader.read_list_max(MAX_BLOCK_SIG_DLGT_BYTES)?,
        };
        // The layout has no nonce: the field is not written back while `proof_of_node` is set.
        let nonce = BlockHeaderNonce::U32(0);
        let mut header = Self::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.hash_final_sapling_root = Some(final_sapling_root);
        header.proof_of_node = Some(tail);
        Ok(header)
    }

    /// Reads the 112-byte Riecoin layout: version, previous hash, Merkle root, 64-bit time, bits,
    /// 256-bit nonce (CRD ch.37 R37.5.9). A time above the 32-bit range is an error, never
    /// truncated (R37.5.9c).
    fn read_riecoin<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error> {
        let version = reader.read()?;
        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;
        let time: u64 = reader.read()?;
        let time = u32::try_from(time)
            .map_err(|_| serialization::Error::Custom(format!("header time {time} is above the 32-bit range")))?;
        let bits = BlockHeaderBits::Compact(reader.read()?);
        let nonce = BlockHeaderNonce::H256(reader.read()?);
        let mut header = Self::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.wide_time = true;
        Ok(header)
    }

    /// Reads the 112-byte LBRY layout: the claim-trie root follows the Merkle root, in every header
    /// whatever its version value (CRD ch.37 R37.5.2, R37.5.5).
    fn read_lbc<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error> {
        let version = reader.read()?;
        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;
        let claim_trie_root = reader.read()?;
        let time = reader.read()?;
        let bits = BlockHeaderBits::Compact(reader.read()?);
        let nonce = BlockHeaderNonce::U32(reader.read()?);
        let mut header = Self::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
        header.claim_trie_root = Some(claim_trie_root);
        Ok(header)
    }

    /// Reads one PIVX header: std-80, then a 32-byte field only for header versions 4, 5, 6 and 8 and
    /// above; versions 7 and 3 and below are std-80 (CRD ch.37 R37.5.2, R37.5.5).
    fn read_pivx<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error> {
        let version: u32 = reader.read()?;
        let mut header = Self::read_standard_after_version(reader, version)?;
        if matches!(version, 4..=6) || version >= 8 {
            header.pivx_trailer = Some(reader.read()?);
        }
        Ok(header)
    }

    /// Reads one Kerrigan header: the layout follows bits 8 to 11 of the header's own version (CRD
    /// ch.37 R37.5.11). X11 is the standard 80 bytes. KawPoW is the standard 80 bytes, the 32-bit
    /// nonce included, then the 44-byte trailer. Both Equihash algorithms use one form: a 32-byte
    /// reserved field between the Merkle root and the time, compact bits, a 256-bit nonce and a
    /// length-prefixed solution of at most [`KERRIGAN_MAX_SOLUTION_BYTES`]. Any other value of the
    /// algorithm bits is an error naming the version.
    fn read_kerrigan<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error> {
        let version: u32 = reader.read()?;
        let algorithm = version & KERRIGAN_ALGO_MASK;
        match algorithm {
            KERRIGAN_ALGO_X11 | KERRIGAN_ALGO_KAWPOW => {
                let mut header = Self::read_standard_after_version(reader, version)?;
                if algorithm == KERRIGAN_ALGO_KAWPOW {
                    header.kerrigan_kawpow = Some(reader.read()?);
                }
                Ok(header)
            },
            KERRIGAN_ALGO_EQUIHASH_200_9 | KERRIGAN_ALGO_EQUIHASH_192_7 => {
                let previous_header_hash = reader.read()?;
                let merkle_root_hash = reader.read()?;
                let reserved: H256 = reader.read()?;
                let time = reader.read()?;
                let bits = BlockHeaderBits::Compact(reader.read()?);
                let nonce = BlockHeaderNonce::H256(reader.read()?);
                let solution: Vec<u8> = reader.read_list_max(KERRIGAN_MAX_SOLUTION_BYTES)?;
                let mut header = Self::plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
                header.hash_final_sapling_root = Some(reserved);
                header.solution = Some(solution);
                Ok(header)
            },
            other => Err(serialization::Error::Custom(format!(
                "Kerrigan header version {version:#010x}: the algorithm bits (8 to 11) hold {:#x}, which the \
                 chain does not use",
                other >> 8
            ))),
        }
    }

    /// Reads one header of the mixed KawPoW/merged-mined layout, choosing by the header's own
    /// version field (CRD ch.37 R37.5.9b): AuxPoW flag bit 8 set -> the standard 80 bytes; clear ->
    /// the 120-byte KawPoW layout (height, 64-bit nonce and mix hash after the bits), whatever the
    /// other version bits. With `allow_proof` (a lone header) a merged-mined header's AuxPoW proof
    /// follows its 80 bytes when the server did not strip it; in a list it never does.
    fn read_mixed<T: io::Read>(reader: &mut Reader<T>, allow_proof: bool) -> Result<Self, serialization::Error> {
        let version: u32 = reader.read()?;
        if version & AUX_POW_VERSION_BIT != 0 {
            let mut header = Self::read_standard_after_version(reader, version)?;
            if allow_proof && !reader.is_finished() {
                header.aux_pow = Some(read_aux_pow(reader)?);
            }
            return Ok(header);
        }
        // Native header: the trailer carries the nonce, so there is no 32-bit nonce slot.
        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;
        let time = reader.read()?;
        let bits = BlockHeaderBits::Compact(reader.read()?);
        let mut header = Self::plain(
            version,
            previous_header_hash,
            merkle_root_hash,
            time,
            bits,
            BlockHeaderNonce::U32(0),
        );
        header.n_height = Some(reader.read()?);
        header.n_nonce_u64 = Some(reader.read()?);
        header.mix_hash = Some(reader.read()?);
        Ok(header)
    }
}

/// Reads an AuxPoW proof: parent coinbase, parent hash, the two merkle branches and the parent
/// header, which is std-80 by definition (CRD ch.37 §37.5.4). The parent coinbase is always a
/// standard Bitcoin (witness) tx. Reading the parent with the version-inferred layout would let a
/// hostile server nest AuxPoW headers without limit and overflow the stack. The one reader of the
/// proof layout, shared by the `Deserializable` impl and `read_mixed`.
fn read_aux_pow<T: io::Read>(reader: &mut Reader<T>) -> Result<AuxPow, serialization::Error> {
    Ok(AuxPow {
        coinbase_tx: deserialize_tx(reader, TxType::StandardWithWitness)?,
        parent_block_hash: reader.read()?,
        coinbase_branch: reader.read()?,
        blockchain_branch: reader.read()?,
        parent_block_header: Box::new(BlockHeader::read_standard(reader)?),
    })
}

/// Runs `read` over `bytes` and requires that it consumed every byte.
fn read_all<'a, R, F>(bytes: &'a [u8], coin_variant: CoinVariant, read: F) -> Result<R, serialization::Error>
where
    F: FnOnce(&mut Reader<&'a [u8]>) -> Result<R, serialization::Error>,
{
    let mut reader = Reader::new_with_coin_variant(bytes, coin_variant);
    let value = read(&mut reader)?;
    if reader.is_finished() {
        Ok(value)
    } else {
        Err(serialization::Error::UnreadData)
    }
}

#[cfg(test)] mod kerrigan_tests;
#[cfg(test)] mod layout_tests;
#[cfg(test)] mod pivx_lbc_tests;
#[cfg(test)] mod proof_of_node_tests;

impl From<&'static str> for BlockHeader {
    fn from(s: &'static str) -> Self {
        let bytes: Vec<u8> = s.from_hex().expect("valid hex");
        deserialize(bytes.as_slice()).expect("valid header hex")
    }
}

impl Serializable for BlockHeader {
    fn serialize(&self, s: &mut Stream) {
        // Verus stores the version with bit 16 toggled on the wire.
        if self.is_verus {
            s.append(&(self.version ^ VERUS_VERSION_BIT));
        } else {
            s.append(&self.version);
        }
        s.append(&self.previous_header_hash);
        s.append(&self.merkle_root_hash);
        if let Some(root) = &self.claim_trie_root {
            s.append(root);
        }
        if let Some(h) = &self.hash_final_sapling_root {
            s.append(h);
        }
        if self.wide_time {
            s.append(&u64::from(self.time));
        } else {
            s.append(&self.time);
        }
        s.append(&self.bits);
        // KAWPOW and ProgPoW emit the nonce in their dedicated trailers. Decide
        // on the trailer actually carried, not on the version value: a
        // standard header whose version equals one of those families' values
        // still has its 4-byte nonce, including a nonce of zero. The proof-of-node
        // layout has no nonce at all.
        if self.n_height.is_none() && self.prog_pow.is_none() && self.proof_of_node.is_none() {
            s.append(&self.nonce);
        }
        // The Kerrigan KawPoW trailer follows the 32-bit nonce, which that layout keeps.
        if let Some(trailer) = &self.kerrigan_kawpow {
            s.append(trailer);
        }
        if let Some(field) = &self.pivx_trailer {
            s.append(field);
        }
        if let Some(sol) = &self.solution {
            s.append_list(sol);
        }
        if let Some(pow) = &self.aux_pow {
            s.append(pow);
        }
        if let Some(pow) = &self.prog_pow {
            s.append(pow);
        }
        if let Some(pow) = &self.mtp_pow {
            s.append(pow);
        }
        if let Some(root) = &self.hash_state_root {
            s.append(root);
        }
        if let Some(root) = &self.hash_utxo_root {
            s.append(root);
        }
        if let Some(prevout) = &self.prevout_stake {
            s.append(prevout);
        }
        if let Some(vec) = &self.vch_block_sig_dlgt {
            s.append_list(vec);
        }
        if let Some(n_height) = &self.n_height {
            s.append(n_height);
        }
        if let Some(n_nonce_u64) = &self.n_nonce_u64 {
            s.append(n_nonce_u64);
        }
        if let Some(mix_hash) = &self.mix_hash {
            s.append(mix_hash);
        }
        // Follows the bits, as none of the fields above belongs to this layout. The signature stays last: `hash`
        // leaves it out.
        if let Some(tail) = &self.proof_of_node {
            s.append(&tail.collateral);
            s.append_list(&tail.block_signature);
        }
    }
}

impl Deserializable for BlockHeader {
    fn deserialize<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error>
    where
        Self: Sized,
    {
        let mut version: u32 = reader.read()?;
        // Verus quirk: real version after toggling bit 16 is exactly 4.
        let is_verus = (version ^ VERUS_VERSION_BIT) == 4;
        if is_verus {
            version ^= VERUS_VERSION_BIT;
        }
        if version == PROOF_OF_NODE_VERSION && !reader.coin_variant().is_qtum() {
            return BlockHeader::read_proof_of_node_after_version(reader, version);
        }

        let previous_header_hash = reader.read()?;
        let merkle_root_hash = reader.read()?;

        // Sapling chains (Equihash family) inject the final sapling root for v4.
        let hash_final_sapling_root = if version == 4 { Some(reader.read()?) } else { None };
        let time = reader.read()?;
        let bits = if version == 4 {
            BlockHeaderBits::U32(reader.read()?)
        } else {
            BlockHeaderBits::Compact(reader.read()?)
        };
        let nonce = if version == 4 {
            BlockHeaderNonce::H256(reader.read()?)
        } else if version == KAWPOW_VERSION || (version == MTP_POW_VERSION && time >= PROG_POW_SWITCH_TIME) {
            // KAWPOW and ProgPoW carry the nonce in their dedicated trailer
            // sections instead of the standard 4-byte slot.
            BlockHeaderNonce::U32(0)
        } else {
            BlockHeaderNonce::U32(reader.read()?)
        };
        let solution = if version == 4 {
            Some(reader.read_list_max(MAX_SOLUTION_BYTES)?)
        } else {
            None
        };

        let aux_pow = if version & AUX_POW_VERSION_BIT != 0 {
            // The parent header inside is std-80 by definition (CRD ch.37 §37.5.4); see `read_aux_pow`.
            Some(read_aux_pow(reader)?)
        } else {
            None
        };

        let prog_pow = if version == MTP_POW_VERSION && time >= PROG_POW_SWITCH_TIME {
            Some(reader.read()?)
        } else {
            None
        };
        let mtp_pow = if version == MTP_POW_VERSION && time < PROG_POW_SWITCH_TIME && prog_pow.is_none() {
            Some(reader.read()?)
        } else {
            None
        };

        // Qtum's PoS-stake fields share their version magic with several other
        // chains, so they are gated on the runtime coin-variant hint.
        let (hash_state_root, hash_utxo_root, prevout_stake, vch_block_sig_dlgt) =
            if version == QTUM_BLOCK_HEADER_VERSION && reader.coin_variant().is_qtum() {
                (
                    Some(reader.read()?),
                    Some(reader.read()?),
                    Some(reader.read()?),
                    Some(reader.read_list_max(MAX_BLOCK_SIG_DLGT_BYTES)?),
                )
            } else {
                (None, None, None, None)
            };

        let (n_height, n_nonce_u64, mix_hash) = if version == KAWPOW_VERSION {
            (Some(reader.read()?), Some(reader.read()?), Some(reader.read()?))
        } else {
            (None, None, None)
        };

        Ok(BlockHeader {
            version,
            previous_header_hash,
            merkle_root_hash,
            hash_final_sapling_root,
            time,
            bits,
            nonce,
            solution,
            aux_pow,
            prog_pow,
            mtp_pow,
            is_verus,
            hash_state_root,
            hash_utxo_root,
            prevout_stake,
            vch_block_sig_dlgt,
            n_height,
            n_nonce_u64,
            mix_hash,
            wide_time: false,
            claim_trie_root: None,
            pivx_trailer: None,
            kerrigan_kawpow: None,
            proof_of_node: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Version value of a BIP9 block signalling only bit 28 (top bits `001`
    /// plus `1 << 28`), as mined on Bitcoin Core regtest while its test
    /// deployment is started or locked in. Equal to `KAWPOW_VERSION`.
    const BIT28_VERSION: u32 = 0x3000_0000;

    /// Dogecoin's block version (AuxPoW flag set, chain ID 0x0062).
    const DOGE_VERSION: u32 = 0x0062_0104;

    /// Test fixture. `nonce` is the header's proof-of-work nonce field, an arbitrary constant here; it is not a
    /// cryptographic nonce and protects nothing.
    fn standard_header(version: u32, prev: H256, time: u32, nonce: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MIN_RAW_HEADER_SIZE);
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&prev[..]);
        bytes.extend_from_slice(&[0x5a; 32]);
        bytes.extend_from_slice(&time.to_le_bytes());
        bytes.extend_from_slice(&0x207f_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&nonce.to_le_bytes());
        bytes
    }

    fn kawpow_header(prev: H256, time: u32, height: u32, nonce_64: u64) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(120);
        bytes.extend_from_slice(&KAWPOW_VERSION.to_le_bytes());
        bytes.extend_from_slice(&prev[..]);
        bytes.extend_from_slice(&[0x5a; 32]);
        bytes.extend_from_slice(&time.to_le_bytes());
        bytes.extend_from_slice(&0x1b00_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&nonce_64.to_le_bytes());
        bytes.extend_from_slice(&[0xc3; 32]);
        bytes
    }

    /// Builds a linked chain of standard headers with the given versions;
    /// every other nonce is zero, as regtest mining commonly yields.
    fn standard_chain(versions: &[u32]) -> Vec<Vec<u8>> {
        let mut prev = H256::default();
        versions
            .iter()
            .enumerate()
            .map(|(i, version)| {
                let nonce = if i % 2 == 0 { 0 } else { i as u32 };
                let header = standard_header(*version, prev, 1_700_000_000 + i as u32, nonce);
                prev = dhash256(&header);
                header
            })
            .collect()
    }

    fn assert_standard_list(served: &[Vec<u8>], parsed: &[BlockHeader]) {
        assert_eq!(parsed.len(), served.len());
        for (i, (bytes, header)) in served.iter().zip(parsed).enumerate() {
            assert!(header.n_height.is_none() && header.n_nonce_u64.is_none() && header.mix_hash.is_none());
            assert_eq!(header.time, 1_700_000_000 + i as u32);
            let nonce = if i % 2 == 0 { 0 } else { i as u32 };
            assert_eq!(header.nonce, BlockHeaderNonce::U32(nonce));
            assert_eq!(&header.raw()[..], &bytes[..]);
            assert_eq!(header.hash(), dhash256(bytes));
            if i > 0 {
                assert_eq!(header.previous_header_hash, parsed[i - 1].hash());
            }
        }
    }

    #[test]
    fn bit28_standard_header_list_reads_as_80_byte_headers() {
        // The coin is not configured as a KAWPOW chain, and the server serves
        // eleven standard headers (a median-time-past window) whose version
        // equals the KAWPOW value.
        let served = standard_chain(&[BIT28_VERSION; 11]);
        let hex = served.concat();

        let parsed = BlockHeader::list_from_served_bytes(&hex, served.len(), CoinVariant::Standard).unwrap();

        assert_standard_list(&served, &parsed);
        assert!(parsed.iter().all(|header| header.version == BIT28_VERSION));
    }

    #[test]
    fn standard_header_list_across_bit28_activation_reads_as_80_byte_headers() {
        // Signalling starts mid-window, then the deployment activates.
        let mut versions = vec![0x2000_0000; 3];
        versions.extend([BIT28_VERSION; 5]);
        versions.extend([0x2000_0000; 3]);
        let served = standard_chain(&versions);

        let parsed =
            BlockHeader::list_from_served_bytes(&served.concat(), served.len(), CoinVariant::Standard).unwrap();

        assert_standard_list(&served, &parsed);
    }

    #[test]
    fn bit28_standard_header_with_zero_nonce_round_trips() {
        let served = standard_header(BIT28_VERSION, H256::default(), 1_700_000_000, 0);

        let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();

        assert_eq!(header.nonce, BlockHeaderNonce::U32(0));
        assert!(header.n_height.is_none());
        assert_eq!(&header.raw()[..], &served[..]);
        assert_eq!(header.hash(), dhash256(&served));
        // A stored copy (the re-encoded bytes) reads back to the same header.
        assert_eq!(
            BlockHeader::from_served_bytes(&header.raw(), CoinVariant::Standard).unwrap(),
            header
        );
    }

    #[test]
    fn kawpow_header_list_keeps_kawpow_layout() {
        // KAWPOW headers are still recognised by their version value; until
        // the header family can be configured per coin (CRD ch.37 §37.9 D1)
        // that is how a KAWPOW coin's 120-byte headers are read.
        let first = kawpow_header(H256::default(), 1_700_000_000, 2_000_000, 0x0123_4567_89ab_cdef);
        let second = kawpow_header(dhash256(&first), 1_700_000_060, 2_000_001, 0);
        let served = [first, second];

        let parsed = BlockHeader::list_from_served_bytes(&served.concat(), 2, CoinVariant::Standard).unwrap();

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].n_height, Some(2_000_000));
        assert_eq!(parsed[0].n_nonce_u64, Some(0x0123_4567_89ab_cdef));
        assert_eq!(parsed[0].mix_hash, Some(H256::from([0xc3; 32])));
        assert_eq!(parsed[1].n_height, Some(2_000_001));
        assert_eq!(parsed[1].n_nonce_u64, Some(0));
        assert_eq!(parsed[1].time, 1_700_000_060);
        for (bytes, header) in served.iter().zip(&parsed) {
            assert_eq!(header.version, KAWPOW_VERSION);
            assert_eq!(&header.raw()[..], &bytes[..]);
        }
        let single = BlockHeader::from_served_bytes(&served[1], CoinVariant::Standard).unwrap();
        assert_eq!(single, parsed[1]);
    }

    #[test]
    fn header_list_with_trailing_bytes_is_rejected() {
        let served = standard_chain(&[0x2000_0000; 2]);
        let mut hex = served.concat();
        hex.push(0);

        assert_eq!(
            BlockHeader::list_from_served_bytes(&hex, 2, CoinVariant::Standard),
            Err(serialization::Error::UnreadData)
        );
        assert!(BlockHeader::list_from_served_bytes(&hex[..hex.len() - 2], 2, CoinVariant::Standard).is_err());
    }

    // ---- length bounds on lists read from header bytes ----------------------------------------

    /// Compact-integer encoding of `n`.
    fn compact(n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        match n {
            0..=0xfc => out.push(n as u8),
            0xfd..=0xffff => {
                out.push(0xfd);
                out.extend_from_slice(&(n as u16).to_le_bytes());
            },
            0x1_0000..=0xffff_ffff => {
                out.push(0xfe);
                out.extend_from_slice(&(n as u32).to_le_bytes());
            },
            _ => {
                out.push(0xff);
                out.extend_from_slice(&n.to_le_bytes());
            },
        }
        out
    }

    /// A version-4 (Equihash) header up to, and including, the solution length prefix.
    fn v4_header_with_solution_len(len: u64) -> Vec<u8> {
        let mut bytes = 4u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0x11; 32]); // previous hash
        bytes.extend_from_slice(&[0x22; 32]); // merkle root
        bytes.extend_from_slice(&[0x33; 32]); // final sapling root
        bytes.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        bytes.extend_from_slice(&0x1f07_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&[0x44; 32]); // 256-bit nonce
        bytes.extend_from_slice(&compact(len));
        bytes
    }

    #[test]
    fn oversized_solution_length_is_an_error_not_a_panic() {
        for len in [u64::MAX, u64::MAX / 2, 1 << 40, MAX_SOLUTION_BYTES as u64 + 1] {
            let bytes = v4_header_with_solution_len(len);
            assert_eq!(
                BlockHeader::from_served_bytes(&bytes, CoinVariant::Standard),
                Err(serialization::Error::MalformedData),
                "solution length {len}"
            );
        }
    }

    #[test]
    fn solution_at_the_bound_is_not_rejected_for_its_length() {
        // The bound itself passes the length check; here the data then runs out.
        let bytes = v4_header_with_solution_len(MAX_SOLUTION_BYTES as u64);
        assert_eq!(
            BlockHeader::from_served_bytes(&bytes, CoinVariant::Standard),
            Err(serialization::Error::UnexpectedEnd)
        );
    }

    #[test]
    fn equihash_solution_of_real_size_round_trips() {
        let mut bytes = v4_header_with_solution_len(1344);
        bytes.extend_from_slice(&[0x55; 1344]);
        let header = BlockHeader::from_served_bytes(&bytes, CoinVariant::Standard).unwrap();
        assert_eq!(header.solution.as_ref().map(Vec::len), Some(1344));
    }

    #[test]
    fn hostile_header_list_falls_back_to_std80_instead_of_panicking() {
        // Header 1 has version 4, so the inferred parse runs past its own 80 bytes and takes the
        // solution length from header 2's merkle-root bytes (offset 140 overall), which are 0xff.
        let mut served = standard_header(4, H256::default(), 1_700_000_000, 0);
        let mut second = standard_header(0x2000_0000, H256::default(), 1_700_000_001, 0);
        second[36..68].fill(0xff);
        served.extend_from_slice(&second);

        let parsed = BlockHeader::list_from_served_bytes(&served, 2, CoinVariant::Standard).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().all(|h| h.solution.is_none()));
        assert_eq!(parsed[0].version, 4);
    }

    #[test]
    fn oversized_qtum_block_sig_length_is_an_error_not_a_panic() {
        let mut bytes = standard_header(QTUM_BLOCK_HEADER_VERSION, H256::default(), 1_700_000_000, 0);
        bytes.extend_from_slice(&[0x66; 32]); // hash_state_root
        bytes.extend_from_slice(&[0x77; 32]); // hash_utxo_root
        bytes.extend_from_slice(&[0x88; 36]); // prevout_stake (32-byte hash + 4-byte index)
        for len in [u64::MAX, MAX_BLOCK_SIG_DLGT_BYTES as u64 + 1] {
            let mut with_len = bytes.clone();
            with_len.extend_from_slice(&compact(len));
            assert_eq!(
                BlockHeader::from_served_bytes(&with_len, CoinVariant::Qtum),
                Err(serialization::Error::MalformedData),
                "signature length {len}"
            );
        }
    }

    #[test]
    fn oversized_merkle_branch_is_an_error_not_a_panic() {
        for len in [u64::MAX, u64::MAX / 2, MAX_MERKLE_BRANCH_HASHES as u64 + 1] {
            assert_eq!(
                deserialize::<_, MerkleBranch>(compact(len).as_slice()),
                Err(serialization::Error::MalformedData),
                "branch length {len}"
            );
        }
    }

    #[test]
    fn merkle_branch_at_the_bound_round_trips() {
        let branch = MerkleBranch {
            branch_hashes: vec![H256::from([0x99; 32]); MAX_MERKLE_BRANCH_HASHES],
            branch_side_mask: 5,
        };
        let bytes = serialize(&branch);
        assert_eq!(deserialize::<_, MerkleBranch>(bytes.as_ref()), Ok(branch));
    }

    /// One AuxPoW-flagged header (std-80 base plus a minimal proof) whose parent header is `parent`.
    fn auxpow_header_around(parent: &[u8]) -> Vec<u8> {
        let mut bytes = standard_header(DOGE_VERSION, H256::default(), 1_700_000_000, 0);
        // Minimal coinbase transaction: version, one input, one empty output, lock time.
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0u8; 32]);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.push(0); // empty script
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.push(1); // one output: zero value, empty script
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&[0x12; 32]); // parent block hash
        for _ in 0..2 {
            bytes.push(0); // empty merkle branch
            bytes.extend_from_slice(&0i32.to_le_bytes());
        }
        bytes.extend_from_slice(parent);
        bytes
    }

    #[test]
    fn auxpow_parent_header_is_read_as_std80() {
        // A parent whose version value collides with the AuxPoW flag is still just 80 bytes.
        let parent = standard_header(DOGE_VERSION, H256::default(), 1_699_999_999, 7);
        let served = auxpow_header_around(&parent);
        let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();
        let aux = header.aux_pow.expect("AuxPoW proof is parsed");
        assert!(aux.parent_block_header.aux_pow.is_none());
        assert_eq!(aux.parent_block_header.time, 1_699_999_999);
    }

    #[test]
    fn deeply_nested_auxpow_is_an_error_not_a_stack_overflow() {
        // Each level is the same bytes (an AuxPoW header ending where its parent begins), so the
        // nesting is the level repeated, then a final plain parent.
        let level = auxpow_header_around(&[]);
        let mut served = level.repeat(20_000);
        served.extend_from_slice(&standard_header(0x2000_0000, H256::default(), 1_700_000_000, 0));
        assert!(BlockHeader::from_served_bytes(&served, CoinVariant::Standard).is_err());
    }

    /// Parses a hex fixture from `test_data/`, recorded from a public Electrum server.
    fn fixture(hex: &str) -> Vec<u8> { hex.trim().from_hex().expect("fixture is valid hex") }

    // Real served bytes, recorded 2026-10-24 over Electrum protocol 1.4 with
    // `blockchain.block.headers` (no checkpoint), so AuxPoW proofs are included.

    /// Syscoin height 2,331,301: 1,218 bytes, version `0x20100180`. The version is not the
    /// `0x20100100` the reader once matched exactly; only the AuxPoW flag identifies the layout.
    const SYS_CURRENT: &str = include_str!("test_data/sys_2331301_v20100180.hex");
    /// Syscoin heights 2,331,290..=2,331,300: 11 headers, 13,041 bytes, all version `0x20100180`.
    const SYS_CURRENT_LIST: &str = include_str!("test_data/sys_2331290_x11_v20100180.hex");
    /// Syscoin height 1,200,000: 961 bytes, version `0x20100100` (the era the old constant covered).
    const SYS_OLDER_ERA: &str = include_str!("test_data/sys_1200000_v20100100.hex");
    /// Dogecoin height 6,428,700: 924 bytes, version `0x00620104`.
    const DOGE_CONTROL: &str = include_str!("test_data/doge_6428700_v00620104.hex");
    /// Myriad heights 3,733,417..=3,733,422: six headers, 2,930 bytes; multi-algo, so AuxPoW is
    /// per block. Lengths 852/80/951/80/80/887; versions `205a0300 205a0c00 205a0100 205a0c00
    /// 205a0a00 205a0100`.
    const XMY_MIXED: &str = include_str!("test_data/xmy_3733417_x6.hex");
    /// One 80-byte tip header per line (`COIN height hex`) of BTC, LTC, BCH, DASH, DGB, GRS, MONA,
    /// VTC and AVN, each fetched with `blockchain.block.header` on 2026-10-24.
    const STD80_TIPS: &str = include_str!("test_data/std80_tips_2026-10-24.txt");

    #[test]
    fn sys_current_header_is_auxpow_by_flag_bit() {
        let served = fixture(SYS_CURRENT);
        assert_eq!(served.len(), 1_218);
        let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();
        assert_eq!(header.version, 0x2010_0180);
        assert!(header.aux_pow.is_some());
        assert_eq!(&header.raw()[..], &served[..]);
    }

    #[test]
    fn sys_current_list_of_eleven_parses_through_the_mtp_path() {
        let served = fixture(SYS_CURRENT_LIST);
        assert_eq!(served.len(), 13_041);
        let headers = BlockHeader::list_from_served_bytes(&served, 11, CoinVariant::Standard).unwrap();
        assert_eq!(headers.len(), 11);
        assert!(headers.iter().all(|h| h.version == 0x2010_0180 && h.aux_pow.is_some()));
        let reencoded: Vec<u8> = headers.iter().flat_map(|h| h.raw().to_vec()).collect();
        assert_eq!(reencoded, served);
        // A list that stops short, or leaves trailing bytes, is still rejected whole.
        assert!(BlockHeader::list_from_served_bytes(&served, 10, CoinVariant::Standard).is_err());
        assert!(BlockHeader::list_from_served_bytes(&served, 12, CoinVariant::Standard).is_err());
    }

    #[test]
    fn sys_older_era_header_still_parses() {
        let served = fixture(SYS_OLDER_ERA);
        assert_eq!(served.len(), 961);
        let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();
        assert_eq!(header.version, 0x2010_0100);
        assert!(header.aux_pow.is_some());
        assert_eq!(&header.raw()[..], &served[..]);
    }

    #[test]
    fn doge_control_header_still_parses() {
        let served = fixture(DOGE_CONTROL);
        assert_eq!(served.len(), 924);
        let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();
        assert_eq!(header.version, DOGE_VERSION);
        assert!(header.aux_pow.is_some());
        assert_eq!(&header.raw()[..], &served[..]);
    }

    #[test]
    fn xmy_multi_algo_list_decides_auxpow_per_block() {
        let served = fixture(XMY_MIXED);
        assert_eq!(served.len(), 2_930);
        let headers = BlockHeader::list_from_served_bytes(&served, 6, CoinVariant::Standard).unwrap();
        let versions: Vec<u32> = headers.iter().map(|h| h.version).collect();
        assert_eq!(versions, [
            0x205a_0300,
            0x205a_0c00,
            0x205a_0100,
            0x205a_0c00,
            0x205a_0a00,
            0x205a_0100
        ]);
        let lens: Vec<usize> = headers.iter().map(|h| h.raw().len()).collect();
        assert_eq!(lens, [852, 80, 951, 80, 80, 887]);
        for h in &headers {
            assert_eq!(h.aux_pow.is_some(), h.version & AUX_POW_VERSION_BIT != 0);
        }
        let reencoded: Vec<u8> = headers.iter().flat_map(|h| h.raw().to_vec()).collect();
        assert_eq!(reencoded, served);
    }

    #[test]
    fn real_std80_chain_tips_do_not_carry_the_auxpow_flag() {
        let mut coins = 0;
        for line in STD80_TIPS.lines() {
            let mut parts = line.split_whitespace();
            let (coin, _height, hex) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
            let served = fixture(hex);
            assert_eq!(served.len(), 80, "{coin}");
            let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();
            assert_eq!(header.version & AUX_POW_VERSION_BIT, 0, "{coin}");
            assert!(header.aux_pow.is_none(), "{coin}");
            assert_eq!(&header.raw()[..], &served[..], "{coin}");
            coins += 1;
        }
        assert_eq!(coins, 9);
    }

    #[test]
    fn std80_header_with_the_flag_bit_set_falls_back_to_std80() {
        // A BIP9-style chain may signal deployment bit 8; the proof then fails to parse and the
        // exact-80-byte fallback of R37.5.6 applies.
        let served = standard_header(0x2000_0100, H256::default(), 1_700_000_000, 5);
        let header = BlockHeader::from_served_bytes(&served, CoinVariant::Standard).unwrap();
        assert!(header.aux_pow.is_none());
        assert_eq!(&header.raw()[..], &served[..]);
        let list: Vec<u8> = served.iter().chain(served.iter()).copied().collect();
        assert_eq!(
            BlockHeader::list_from_served_bytes(&list, 2, CoinVariant::Standard)
                .unwrap()
                .len(),
            2
        );
    }
}
