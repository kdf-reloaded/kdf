//! Test-only copy of the header reader as it stood before the layouts moved into their own files
//! (plan `docs/plans/utxo-header-layouts.md`, work package L1). The equivalence test of
//! [`super::equivalence_tests`] reads the same served bytes with this copy and with the new driver and
//! requires the same result. Copied unchanged in substance: the inherent functions became free
//! functions with the same names, and the `Deserializable` body became [`read_inferred`]. Removed
//! together with that test once the old reader is gone.

use super::{AuxPow, BlockHeader, BlockHeaderBits, BlockHeaderNonce, KerriganKawpow, ProofOfNode,
            MAX_BLOCK_SIG_DLGT_BYTES};
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use crate::transaction::{deserialize_tx, TxType};
use primitives::hash::H256;
use serialization::{CoinVariant, Reader};
use std::io;

const AUX_POW_VERSION_BIT: u32 = 0x0000_0100;
const MTP_POW_VERSION: u32 = 0x2000_1000;
const PROG_POW_SWITCH_TIME: u32 = 1_635_228_000;
const QTUM_BLOCK_HEADER_VERSION: u32 = 536_870_912;
const KAWPOW_VERSION: u32 = 805_306_368;
const VERUS_VERSION_BIT: u32 = 0x0001_0000;
const PROOF_OF_NODE_VERSION: u32 = 100;
const MAX_SOLUTION_BYTES: usize = 1 << 20;
const KERRIGAN_ALGO_MASK: u32 = 0x0000_0F00;
const KERRIGAN_ALGO_X11: u32 = 0x0000;
const KERRIGAN_ALGO_KAWPOW: u32 = 0x0200;
const KERRIGAN_ALGO_EQUIHASH_200_9: u32 = 0x0400;
const KERRIGAN_ALGO_EQUIHASH_192_7: u32 = 0x0600;
const KERRIGAN_MAX_SOLUTION_BYTES: usize = 1400;

pub(super) fn from_served_bytes(bytes: &[u8], coin_variant: CoinVariant) -> Result<BlockHeader, serialization::Error> {
    match coin_variant {
        CoinVariant::Riecoin => return read_all(bytes, coin_variant, read_riecoin),
        CoinVariant::KawpowAuxpowMixed => {
            return match read_all(bytes, coin_variant, |reader| read_mixed(reader, true)) {
                Err(_) if bytes.len() == MIN_RAW_HEADER_SIZE => read_all(bytes, CoinVariant::Standard, read_standard),
                parsed => parsed,
            };
        },
        CoinVariant::Lbc => return read_all(bytes, coin_variant, read_lbc),
        CoinVariant::Kerrigan => return read_all(bytes, coin_variant, read_kerrigan),
        CoinVariant::Pivx => {
            return match read_all(bytes, coin_variant, read_pivx) {
                Err(_) if bytes.len() == MIN_RAW_HEADER_SIZE => read_all(bytes, CoinVariant::Standard, read_standard),
                parsed => parsed,
            };
        },
        CoinVariant::Standard | CoinVariant::Qtum => (),
    }
    let layout_inferred = !coin_variant.is_qtum();
    match read_all(bytes, coin_variant, read_inferred) {
        Err(_) if layout_inferred && bytes.len() == MIN_RAW_HEADER_SIZE => {
            read_all(bytes, CoinVariant::Standard, read_standard)
        },
        parsed => parsed,
    }
}

pub(super) fn list_from_served_bytes(
    bytes: &[u8],
    count: usize,
    coin_variant: CoinVariant,
) -> Result<Vec<BlockHeader>, serialization::Error> {
    match coin_variant {
        CoinVariant::Riecoin => {
            return read_all(bytes, coin_variant, |reader| {
                (0..count).map(|_| read_riecoin(reader)).collect()
            });
        },
        CoinVariant::KawpowAuxpowMixed => {
            let mixed = read_all(bytes, coin_variant, |reader| {
                (0..count).map(|_| read_mixed(reader, false)).collect()
            });
            return match mixed {
                Err(_) if count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
                    read_all(bytes, CoinVariant::Standard, |reader| {
                        (0..count).map(|_| read_standard(reader)).collect()
                    })
                },
                parsed => parsed,
            };
        },
        CoinVariant::Lbc => {
            return read_all(bytes, coin_variant, |reader| {
                (0..count).map(|_| read_lbc(reader)).collect()
            });
        },
        CoinVariant::Kerrigan => {
            return read_all(bytes, coin_variant, |reader| {
                (0..count).map(|_| read_kerrigan(reader)).collect()
            });
        },
        CoinVariant::Pivx => {
            let pivx = read_all(bytes, coin_variant, |reader| {
                (0..count).map(|_| read_pivx(reader)).collect()
            });
            return match pivx {
                Err(_) if count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
                    read_all(bytes, CoinVariant::Standard, |reader| {
                        (0..count).map(|_| read_standard(reader)).collect()
                    })
                },
                parsed => parsed,
            };
        },
        CoinVariant::Standard | CoinVariant::Qtum => (),
    }
    let layout_inferred = !coin_variant.is_qtum();
    match read_all(bytes, coin_variant, |reader| {
        (0..count).map(|_| read_inferred(reader)).collect()
    }) {
        Err(_) if layout_inferred && count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
            read_all(bytes, CoinVariant::Standard, |reader| {
                (0..count).map(|_| read_standard(reader)).collect()
            })
        },
        parsed => parsed,
    }
}

/// The former `deserialize::<BlockHeader>` over `bytes`, with a reader carrying `coin_variant`.
pub(super) fn deserialize(bytes: &[u8], coin_variant: CoinVariant) -> Result<BlockHeader, serialization::Error> {
    read_all(bytes, coin_variant, read_inferred)
}

fn read_standard<T: io::Read>(reader: &mut Reader<T>) -> Result<BlockHeader, serialization::Error> {
    let version = reader.read()?;
    read_standard_after_version(reader, version)
}

fn read_standard_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    Ok(plain(
        version,
        reader.read()?,
        reader.read()?,
        reader.read()?,
        BlockHeaderBits::Compact(reader.read()?),
        BlockHeaderNonce::U32(reader.read()?),
    ))
}

fn plain(
    version: u32,
    previous_header_hash: H256,
    merkle_root_hash: H256,
    time: u32,
    bits: BlockHeaderBits,
    nonce: BlockHeaderNonce,
) -> BlockHeader {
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

fn read_proof_of_node_after_version<T: io::Read>(
    reader: &mut Reader<T>,
    version: u32,
) -> Result<BlockHeader, serialization::Error> {
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let final_sapling_root = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let tail = ProofOfNode {
        collateral: reader.read()?,
        block_signature: reader.read_list_max(MAX_BLOCK_SIG_DLGT_BYTES)?,
    };
    let nonce = BlockHeaderNonce::U32(0);
    let mut header = plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
    header.hash_final_sapling_root = Some(final_sapling_root);
    header.proof_of_node = Some(tail);
    Ok(header)
}

fn read_riecoin<T: io::Read>(reader: &mut Reader<T>) -> Result<BlockHeader, serialization::Error> {
    let version = reader.read()?;
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let time: u64 = reader.read()?;
    let time = u32::try_from(time)
        .map_err(|_| serialization::Error::Custom(format!("header time {time} is above the 32-bit range")))?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let nonce = BlockHeaderNonce::H256(reader.read()?);
    let mut header = plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
    header.wide_time = true;
    Ok(header)
}

fn read_lbc<T: io::Read>(reader: &mut Reader<T>) -> Result<BlockHeader, serialization::Error> {
    let version = reader.read()?;
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let claim_trie_root = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let nonce = BlockHeaderNonce::U32(reader.read()?);
    let mut header = plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
    header.claim_trie_root = Some(claim_trie_root);
    Ok(header)
}

fn read_pivx<T: io::Read>(reader: &mut Reader<T>) -> Result<BlockHeader, serialization::Error> {
    let version: u32 = reader.read()?;
    let mut header = read_standard_after_version(reader, version)?;
    if matches!(version, 4..=6) || version >= 8 {
        header.pivx_trailer = Some(reader.read()?);
    }
    Ok(header)
}

fn read_kerrigan<T: io::Read>(reader: &mut Reader<T>) -> Result<BlockHeader, serialization::Error> {
    let version: u32 = reader.read()?;
    let algorithm = version & KERRIGAN_ALGO_MASK;
    match algorithm {
        KERRIGAN_ALGO_X11 | KERRIGAN_ALGO_KAWPOW => {
            let mut header = read_standard_after_version(reader, version)?;
            if algorithm == KERRIGAN_ALGO_KAWPOW {
                let trailer: KerriganKawpow = reader.read()?;
                header.kerrigan_kawpow = Some(trailer);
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
            let mut header = plain(version, previous_header_hash, merkle_root_hash, time, bits, nonce);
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

fn read_mixed<T: io::Read>(reader: &mut Reader<T>, allow_proof: bool) -> Result<BlockHeader, serialization::Error> {
    let version: u32 = reader.read()?;
    if version & AUX_POW_VERSION_BIT != 0 {
        let mut header = read_standard_after_version(reader, version)?;
        if allow_proof && !reader.is_finished() {
            header.aux_pow = Some(read_aux_pow(reader)?);
        }
        return Ok(header);
    }
    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;
    let time = reader.read()?;
    let bits = BlockHeaderBits::Compact(reader.read()?);
    let mut header = plain(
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

fn read_aux_pow<T: io::Read>(reader: &mut Reader<T>) -> Result<AuxPow, serialization::Error> {
    Ok(AuxPow {
        coinbase_tx: deserialize_tx(reader, TxType::StandardWithWitness)?,
        parent_block_hash: reader.read()?,
        coinbase_branch: reader.read()?,
        blockchain_branch: reader.read()?,
        parent_block_header: Box::new(read_standard(reader)?),
    })
}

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

/// The body of the former `Deserializable` impl of [`BlockHeader`].
fn read_inferred<T: io::Read>(reader: &mut Reader<T>) -> Result<BlockHeader, serialization::Error> {
    let mut version: u32 = reader.read()?;
    let is_verus = (version ^ VERUS_VERSION_BIT) == 4;
    if is_verus {
        version ^= VERUS_VERSION_BIT;
    }
    if version == PROOF_OF_NODE_VERSION && !reader.coin_variant().is_qtum() {
        return read_proof_of_node_after_version(reader, version);
    }

    let previous_header_hash = reader.read()?;
    let merkle_root_hash = reader.read()?;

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
