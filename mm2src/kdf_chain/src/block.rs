//! Block container and merkle helpers.

use hex::FromHex;
use primitives::hash::H256;
use serialization::{deserialize, Deserializable, Reader};
use std::io;

use crate::header::layouts::detect;
use crate::header::{BlockHeader, HeaderFields};
use crate::merkle::merkle_root;
use crate::repr::RepresentH256;
use crate::transaction::Transaction;

/// Bitcoin-style block: a header followed by a list of transactions.
///
/// The wire layout (header || varint count || txs) is provided by the
/// `Serializable` derive — the same format used by every UTXO chain KDF
/// supports.
#[derive(Debug, Clone, PartialEq, Serializable)]
pub struct Block {
    pub block_header: BlockHeader,
    pub transactions: Vec<Transaction>,
}

impl Block {
    pub fn new(header: BlockHeader, transactions: Vec<Transaction>) -> Self {
        Block {
            block_header: header,
            transactions,
        }
    }

    /// Standard merkle root over all transaction txids.
    pub fn merkle_root(&self) -> H256 {
        let txids: Vec<H256> = self.transactions.iter().map(Transaction::hash).collect();
        merkle_root(&txids)
    }

    /// SegWit witness merkle root. The coinbase entry is replaced with a
    /// zero hash per BIP-141; all other entries use `witness_hash`.
    pub fn witness_merkle_root(&self) -> H256 {
        let hashes = match self.transactions.split_first() {
            None => Vec::new(),
            Some((_, rest)) => {
                let mut acc = Vec::with_capacity(self.transactions.len());
                acc.push(H256::from(0));
                acc.extend(rest.iter().map(Transaction::witness_hash));
                acc
            },
        };
        merkle_root(&hashes)
    }

    pub fn transactions(&self) -> &[Transaction] { &self.transactions }

    pub fn header(&self) -> &BlockHeader { &self.block_header }

    pub fn hash(&self) -> H256 { self.block_header.hash() }
}

/// A block's header read in the form its version value names, as the default layout reads it.
struct HeaderByVersion(HeaderFields);

impl Deserializable for HeaderByVersion {
    fn deserialize<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error>
    where
        Self: Sized,
    {
        detect::read_by_version(reader, false).map(HeaderByVersion)
    }
}

impl Deserializable for Block {
    /// Reads the header in the form its version value names, as the default layout does, without the
    /// retry as a plain 80-byte header, then the transactions. The header keeps the bytes it was read from.
    fn deserialize<T: io::Read>(reader: &mut Reader<T>) -> Result<Self, serialization::Error>
    where
        Self: Sized,
    {
        let mut served = Vec::new();
        let HeaderByVersion(fields) = reader.read_with_proxy(|bytes| served.extend_from_slice(bytes))?;
        let identity = detect::identity_by_version(&served, false);
        Ok(Block {
            block_header: BlockHeader::from_served(fields, &served, identity),
            transactions: reader.read_list()?,
        })
    }
}

impl RepresentH256 for Block {
    fn h256(&self) -> H256 { self.hash() }
}

impl From<&'static str> for Block {
    fn from(s: &'static str) -> Self {
        let bytes: Vec<u8> = s.from_hex().expect("valid hex");
        deserialize(bytes.as_slice()).expect("valid block hex")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::dhash256;
    use serialization::serialize;

    /// A standard 80-byte header followed by one minimal transaction: version, one input, one empty
    /// output, lock time.
    fn block_bytes(version: u32) -> Vec<u8> {
        let mut bytes = version.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0x11; 64]); // previous hash and Merkle root
        bytes.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        bytes.extend_from_slice(&0x1d00_ffffu32.to_le_bytes());
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.push(1); // one transaction
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0; 32]);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&[0; 8 + 1 + 4]);
        bytes
    }

    #[test]
    fn a_block_keeps_the_bytes_of_its_header() {
        let bytes = block_bytes(0x2000_0000);
        let block: Block = deserialize(bytes.as_slice()).unwrap();
        assert_eq!(&block.header().raw()[..], &bytes[..80]);
        assert_eq!(block.header().time, 1_700_000_000);
        assert_eq!(block.hash(), dhash256(&bytes[..80]));
        assert_eq!(block.transactions().len(), 1);
        assert_eq!(&serialize(&block)[..], &bytes[..]);
    }

    #[test]
    fn a_block_of_a_proof_of_node_header_keeps_that_layout_s_hash() {
        // Flux height 2020000, the first version-100 header, with the block's transaction list of the test
        // above in place of the real one.
        let header: Vec<u8> = include_str!("test_data/pon_2020000_lone_v100.hex")
            .trim()
            .from_hex()
            .unwrap();
        let mut bytes = header.clone();
        bytes.extend_from_slice(&block_bytes(0x2000_0000)[80..]);
        let block: Block = deserialize(bytes.as_slice()).unwrap();
        assert_eq!(&block.header().raw()[..], &header[..]);
        assert_eq!(block.hash(), dhash256(&header[..144]));
        assert_eq!(&serialize(&block)[..], &bytes[..]);
    }
}
