// utxo_common_read: reading a transaction of a version the shared UTXO parser does not build
// (CRD ch.39 D39.11.4V.3: ZIP 229 version 6 is read through the Zcash library reader).

use chain::{OpaqueTx, OutPoint, TransactionInput, TransactionOutput};
use keys::hash::H256;
use primitives::bytes::Bytes;
use zcash_primitives_v7::transaction::{coinbase::is_coinbase as is_v7_coinbase, Transaction as ZTransactionV7,
                                       TxVersion as TxVersionV7};
use zcash_protocol_v7::consensus::BranchId as BranchIdV7;

use super::UtxoTx;

/// The lowest overwintered transaction version that is read by the Zcash library reader first. The shared
/// parser reads the versions below it (up to 5) and keeps them; a switch to "every version 5 and 6 read
/// goes through the library" (the literal wording of D39.11.4V.3) is a change of this one value to 5.
pub(crate) const LIBRARY_READER_FROM_VERSION: u32 = 6;

/// The commitment format byte of a post-quantum output; the only format the version 7 transaction defines.
const V7_PQ_OUTPUT_FORMAT: u8 = 0;

/// The version number of an overwintered transaction header, or `None` for a transaction that is not
/// overwintered (or too short to tell).
fn overwintered_version(bytes: &[u8]) -> Option<u32> {
    let header = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    (header >> 31 == 1).then_some(header & 0x7FFF_FFFF)
}

/// Whether the Zcash library reader reads these bytes before the shared parser does.
pub(crate) fn library_reads_first(bytes: &[u8]) -> bool {
    overwintered_version(bytes).map_or(false, |version| version >= LIBRARY_READER_FROM_VERSION)
}

/// Reads a transaction into the shared `UtxoTx`.
///
/// The shared parser reads everything it has a layout for, and what it refuses stays refused with its own
/// error. Only an overwintered transaction of version [`LIBRARY_READER_FROM_VERSION`] or above is read by the
/// Zcash library instead. The library result is
/// carried as an [`OpaqueTx`] (the bytes as received and the library's transaction id) next to the
/// fields call sites read: inputs, outputs, lock time and expiry height. The branch-identifier argument
/// of the library reader only matters for versions below 5, so one fixed value reads the others.
///
/// Not for a site that signs or modifies the transaction: those keep calling `deserialize`, which
/// refuses a version above 5.
pub fn read_utxo_tx(bytes: &[u8]) -> Result<UtxoTx, serialization::Error> {
    if library_reads_first(bytes) {
        return read_with_library(bytes);
    }
    serialization::deserialize::<_, UtxoTx>(bytes)
}

/// Reads a version 6 or a ZIP 248 version 7 transaction with the newer of the two Zcash library copies, the one
/// that knows every consensus branch id a version 6 transaction is sent under (NU6.3, NU7 and NU8) and the version 7
/// format. The library reads the version and its version group id from the header and refuses every other
/// combination. The result keeps the bytes as received and the library's transaction id in an [`OpaqueTx`], and
/// the inputs, outputs, lock time, expiry height and branch id next to them.
///
/// Two parts exist in version 7 only. Post-quantum inputs and outputs follow the legacy ones; the version 6 layout
/// has no place for them, so a version 6 transaction has none. A version 7 coinbase transaction has no
/// transparent input: the library marks it by a coinbase bundle, and the block height is the expiry height. The
/// version 5 coinbase has one input with a null previous output, and that is the shape every other reader of
/// `UtxoTx` knows (`is_coinbase`, the history collector's skip of a null previous output), so a version 7 coinbase
/// is given that one marker input: null previous output, empty script, final sequence number. The bytes and the
/// transaction id are the received ones, so the marker is not part of them. A version 6 coinbase carries its null
/// input in the bytes and is read as it is.
fn read_with_library(bytes: &[u8]) -> Result<UtxoTx, serialization::Error> {
    // The library reader stops after the transaction; the shared parser refuses bytes behind it, so does this.
    let mut rest: &[u8] = bytes;
    let ztx = ZTransactionV7::read(&mut rest, BranchIdV7::Nu8)
        .map_err(|e| serialization::Error::Custom(format!("Zcash reader: {e}")))?;
    if !rest.is_empty() {
        return Err(serialization::Error::UnreadData);
    }
    let word = |range: std::ops::Range<usize>| -> Result<u32, serialization::Error> {
        let raw: [u8; 4] = bytes
            .get(range)
            .and_then(|slice| slice.try_into().ok())
            .ok_or(serialization::Error::UnexpectedEnd)?;
        Ok(u32::from_le_bytes(raw))
    };
    let version = word(0..4)? & 0x7FFF_FFFF;
    let version_group_id = word(4..8)?;

    let (mut inputs, outputs): (Vec<TransactionInput>, Vec<TransactionOutput>) = match ztx.transparent_bundle() {
        Some(bundle) => (
            bundle
                .vin()
                .iter()
                .map(|input| TransactionInput {
                    previous_output: OutPoint {
                        hash: H256::from(*input.prevout().hash()),
                        index: input.prevout().n(),
                    },
                    script_sig: Bytes::from(input.script_sig().0 .0.clone()),
                    sequence: input.sequence(),
                    script_witness: vec![],
                })
                // The post-quantum inputs follow the legacy ones. Their authorizing data is not a legacy script
                // and is not mapped, so the script is empty; the spent outpoint and the sequence number are kept.
                .chain(bundle.pq_inputs().iter().map(|input| TransactionInput {
                    previous_output: OutPoint {
                        hash: H256::from(*input.prevout().hash()),
                        index: input.prevout().n(),
                    },
                    script_sig: Bytes::default(),
                    sequence: input.sequence(),
                    script_witness: vec![],
                }))
                .collect(),
            bundle
                .vout()
                .iter()
                .map(|output| TransactionOutput {
                    value: u64::from(output.value()),
                    script_pubkey: Bytes::from(output.script_pubkey().0 .0.clone()),
                })
                // The post-quantum outputs follow the legacy ones, which is also their order in the shared
                // outpoint index space. A post-quantum output has no script. Its locking data is the format
                // byte, the scheme byte and the 32-byte commitment, in the order of the wire encoding after the
                // value, so that the script bytes identify what the output is locked to. The library accepts any
                // scheme byte; with the byte 0x20 these 34 bytes would read as a witness script hash script, but
                // consensus defines only the scheme 1, so a valid chain does not carry such an output.
                .chain(bundle.pq_outputs().iter().map(|output| {
                    let mut locking = Vec::with_capacity(2 + output.commitment().as_bytes().len());
                    locking.push(V7_PQ_OUTPUT_FORMAT);
                    locking.push(output.scheme().to_byte());
                    locking.extend_from_slice(output.commitment().as_bytes());
                    TransactionOutput {
                        value: u64::from(output.value()),
                        script_pubkey: Bytes::from(locking),
                    }
                }))
                .collect(),
        ),
        None => (vec![], vec![]),
    };
    if ztx.version() == TxVersionV7::V7 && inputs.is_empty() && is_v7_coinbase(&ztx) {
        inputs.push(TransactionInput {
            previous_output: OutPoint::null(),
            script_sig: Bytes::default(),
            sequence: u32::MAX,
            script_witness: vec![],
        });
    }

    Ok(UtxoTx {
        version: version as i32,
        overwintered: true,
        version_group_id,
        inputs,
        outputs,
        lock_time: ztx.lock_time(),
        expiry_height: u32::from(ztx.expiry_height()),
        zcash: true,
        consensus_branch_id: u32::from(ztx.consensus_branch_id()),
        opaque: Some(OpaqueTx {
            raw: Bytes::from(bytes.to_vec()),
            txid: H256::from(*ztx.txid().as_ref()),
        }),
        ..Default::default()
    })
}

/// Library-built transactions for the tests of this module and of the history collector.
#[cfg(test)]
pub(crate) mod test_support {
    use zcash_primitives::transaction::{Authorized, Transaction as ZTransaction, TransactionData, TxVersion};
    use zcash_protocol::consensus::{BlockHeight, BranchId};
    use zcash_protocol::value::Zatoshis;
    use zcash_script::script::Code;
    use zcash_transparent::address::Script;
    use zcash_transparent::bundle::{Authorized as TransparentAuthorized, Bundle, OutPoint, TxIn, TxOut};

    /// A transparent-only transaction built with the Zcash library: version 6 on the NU7 branch, or version 5 on
    /// the NU5 branch. `prevout` is `None` for a null (coinbase-style) input.
    pub(crate) fn transparent_tx(
        version: TxVersion,
        prevout: Option<([u8; 32], u32)>,
        script_sig: Vec<u8>,
        outputs: &[(u64, Vec<u8>)],
    ) -> ZTransaction {
        let (hash, index) = prevout.unwrap_or(([0u8; 32], u32::MAX));
        let bundle = Bundle {
            vin: vec![TxIn::from_parts(
                OutPoint::new(hash, index),
                Script(Code(script_sig)),
                u32::MAX,
            )],
            vout: outputs
                .iter()
                .map(|(value, script)| TxOut::new(Zatoshis::from_u64(*value).unwrap(), Script(Code(script.clone()))))
                .collect(),
            authorization: TransparentAuthorized,
        };
        let expiry = BlockHeight::from_u32(2_000_000);
        let data = if version == TxVersion::V6 {
            TransactionData::<Authorized>::from_parts_v6(BranchId::Nu7, 0, expiry, Some(bundle), None, None, None)
        } else {
            TransactionData::<Authorized>::from_parts(version, BranchId::Nu5, 0, expiry, Some(bundle), None, None, None)
        };
        data.freeze().unwrap()
    }

    /// The bytes of [`transparent_tx`] for version 6.
    pub(crate) fn v6_transparent_tx_bytes(
        prevout: Option<([u8; 32], u32)>,
        script_sig: Vec<u8>,
        outputs: &[(u64, Vec<u8>)],
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        transparent_tx(TxVersion::V6, prevout, script_sig, outputs)
            .write(&mut bytes)
            .unwrap();
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{transparent_tx, v6_transparent_tx_bytes};
    use super::*;
    use crate::utxo::utxo_common::{extract_secret, extract_secret_from_script_sigs};
    use kdf_crypto::dhash160;
    use script::{Builder, Opcode, SignatureVersion, TransactionInputSigner};
    use serialization::serialize;
    use zcash_primitives::transaction::TxVersion;
    use zcash_primitives_v7::transaction::{Authorized as AuthorizedV7, TransactionData as TransactionDataV7};
    use zcash_protocol::consensus::BranchId;
    use zcash_protocol_v7::consensus::BlockHeight as BlockHeightV7;
    use zcash_protocol_v7::value::{ZatBalance as ZatBalanceV7, Zatoshis as ZatoshisV7};

    // The empty NU7 version-6 transaction and its transaction id are the ones of the zcash_primitives 0.31.1
    // test `nu7_v6_encoding_and_digests_are_feature_independent` (src/transaction/tests.rs of that crate, licensed
    // MIT OR Apache-2.0): header, no transparent, Sapling, Orchard or Ironwood parts, expiry height 1.
    const EMPTY_V6: &str = "0600008098b684d8d90a19770000000001000000000000000000";
    const EMPTY_V6_TXID: &str = "78296c68a370c2e1f058d997c81c7b011c4562c52fc5ca2994ad59cd179fbe9e";

    const P2PKH: [u8; 25] = [
        0x76, 0xa9, 0x14, 0x05, 0xaa, 0xb5, 0x34, 0x21, 0x66, 0xf8, 0x59, 0x4b, 0xaf, 0x17, 0xa7, 0xd9, 0xbe, 0xf5,
        0xd5, 0x67, 0x44, 0x33, 0x27, 0x88, 0xac,
    ];

    #[test]
    fn the_threshold_routes_version_6_to_the_library_and_nothing_below() {
        let header = |version: u32, overwintered: bool| {
            let h = if overwintered { version | (1 << 31) } else { version };
            h.to_le_bytes().to_vec()
        };
        assert!(library_reads_first(&header(6, true)));
        assert!(library_reads_first(&header(7, true)));
        assert!(!library_reads_first(&header(5, true)));
        assert!(!library_reads_first(&header(4, true)));
        assert!(!library_reads_first(&header(6, false)));
        assert!(!library_reads_first(&[0x06, 0x00]));
    }

    #[test]
    fn a_malformed_version_5_is_refused_with_the_shared_error_and_not_retried() {
        let valid = transparent_tx(TxVersion::V5, Some(([9; 32], 0)), vec![0x51], &[(1, P2PKH.to_vec())]);
        let mut bytes = Vec::new();
        valid.write(&mut bytes).unwrap();
        bytes.truncate(bytes.len() - 3);
        let shared = serialization::deserialize::<_, UtxoTx>(bytes.as_slice()).unwrap_err();
        assert_eq!(read_utxo_tx(&bytes), Err(shared));
        // Version 4 behaves the same way.
        let v4 = [&[0x04, 0, 0, 0x80][..], &[0x85, 0x20, 0x2f, 0x89, 0x01]].concat();
        assert_eq!(
            read_utxo_tx(&v4),
            serialization::deserialize::<_, UtxoTx>(v4.as_slice())
        );
    }

    #[test]
    fn the_empty_version_6_vector_is_read_with_the_library_txid_and_its_own_bytes() {
        let bytes = hex::decode(EMPTY_V6).unwrap();
        let tx = read_utxo_tx(&bytes).expect("a version 6 transaction is read");
        assert_eq!((tx.version, tx.overwintered, tx.expiry_height), (6, true, 1));
        assert_eq!(tx.version_group_id, 0xD884_B698);
        assert_eq!(tx.consensus_branch_id, 0x7719_0ad9);
        assert!(tx.inputs.is_empty() && tx.outputs.is_empty());
        assert_eq!(hex::encode(tx.hash().take()), EMPTY_V6_TXID);
        assert_eq!(serialize(&tx).take(), bytes);
        // The shared parser alone still refuses it.
        assert!(serialization::deserialize::<_, UtxoTx>(bytes.as_slice()).is_err());
    }

    #[test]
    fn bytes_behind_a_version_6_transaction_and_a_cut_off_one_are_refused() {
        let mut bytes = hex::decode(EMPTY_V6).unwrap();
        for end in 0..bytes.len() {
            assert!(read_utxo_tx(&bytes[..end]).is_err(), "cut at {end}");
        }
        bytes.push(0);
        assert_eq!(read_utxo_tx(&bytes), Err(serialization::Error::UnreadData));
    }

    #[test]
    fn a_version_6_payment_is_read_for_validation_history_and_spend_detection() {
        let secret = [0x5au8; 32];
        let secret_hash = dhash160(&secret);
        let p2sh = {
            let mut script = vec![0xa9, 0x14];
            script.extend_from_slice(&[0x11; 20]);
            script.push(0x87);
            script
        };
        // A payment: one output to a script hash, one change output.
        let payment = v6_transparent_tx_bytes(Some(([7; 32], 1)), vec![0x51], &[
            (100_000, p2sh.clone()),
            (5_000, P2PKH.to_vec()),
        ]);
        let tx = read_utxo_tx(&payment).unwrap();
        assert_eq!(tx.outputs.len(), 2);
        assert_eq!(
            (tx.outputs[0].value, tx.outputs[0].script_pubkey.to_vec()),
            (100_000, p2sh)
        );
        assert_eq!(tx.inputs[0].previous_output.index, 1);
        assert_eq!(tx.expiry_height, 2_000_000);
        // What `validate_payment` compares with the bytes the backend returns, and the id it looks up.
        assert_eq!(serialize(&tx).take(), payment);
        let library = zcash_primitives::transaction::Transaction::read(payment.as_slice(), BranchId::Sapling).unwrap();
        assert_eq!(tx.hash().take(), *library.txid().as_ref());

        // A spend of it: the secret path of the swap input script reveals the secret.
        let script_sig = Builder::default()
            .push_data(&[0x30; 71])
            .push_data(&secret)
            .push_opcode(Opcode::OP_0)
            .push_data(&[0xac])
            .into_script()
            .to_bytes()
            .to_vec();
        let spend = v6_transparent_tx_bytes(Some((tx.hash().take(), 0)), script_sig, &[(90_000, P2PKH.to_vec())]);
        assert_eq!(extract_secret(&*secret_hash, &spend), Ok(secret.to_vec()));
        let spend_tx = read_utxo_tx(&spend).unwrap();
        assert_eq!(spend_tx.inputs[0].previous_output.hash, tx.hash());
        let scripts = spend_tx.inputs.iter().map(|input| input.script_sig.clone().into());
        assert_eq!(
            extract_secret_from_script_sigs(&*secret_hash, scripts),
            Ok(secret.to_vec())
        );
    }

    /// Version 5 stays on the shared parser; both readers agree on the transaction id and on the bytes, for the
    /// ZIP 244 vectors (see the header of that file for source and license) and for a library-built transaction.
    #[test]
    fn version_5_reads_the_same_under_both_readers() {
        let agree = |bytes: &[u8], what: &str| {
            let shared: UtxoTx = serialization::deserialize(bytes).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert!(shared.opaque.is_none(), "{what}: the shared parser reads version 5");
            let library = zcash_primitives::transaction::Transaction::read(bytes, BranchId::Sapling)
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(shared.hash().take(), *library.txid().as_ref(), "{what}: transaction id");
            let mut written = Vec::new();
            library.write(&mut written).unwrap();
            assert_eq!(serialize(&shared).take(), written, "{what}: bytes");
            // The entry point does not hand version 5 to the library.
            assert_eq!(read_utxo_tx(bytes).unwrap(), shared, "{what}: read_utxo_tx");
        };

        let vectors = include_str!("../../../kdf_chain/src/test_data/zip_0244_vectors.txt");
        let mut count = 0;
        for line in vectors.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let tx_hex = line.split(' ').next().unwrap();
            agree(&hex::decode(tx_hex).unwrap(), &format!("vector {count}"));
            count += 1;
        }
        assert_eq!(count, 10);

        let mut built = Vec::new();
        transparent_tx(TxVersion::V5, Some(([9; 32], 0)), vec![0x51], &[(
            12_345,
            P2PKH.to_vec(),
        )])
        .write(&mut built)
        .unwrap();
        agree(&built, "library-built");
    }

    // A mainnet NU8 version 7 coinbase transaction (block 3704570), as the chain serves it.
    const MAINNET_V7_COINBASE: &str =
        "0700008020a387879230e142fa863800030000040484fdffffffff0100147b7b02000000000500e880000000000000020000260001fcfb7b02000000001976a914626880df2ad8f35605e17dc8d2c18647d95cc42488ac000001004dfa86380085ba1a030000000002000f5e5f0000000000010a943f00000000002cf09f8cb8058f10b0cc00466f756e647279205a6361736820506f6f6c2023507269766163794d6174746572730000";
    const MAINNET_V7_COINBASE_TXID: &str = "cf43b40342abd14460b9f0b34cd3c0ce7f414880e4287bd6d06ca3748778727a";

    #[test]
    fn a_mainnet_version_7_coinbase_is_read_with_the_chain_txid() {
        let bytes = hex::decode(MAINNET_V7_COINBASE).unwrap();
        let tx = read_utxo_tx(&bytes).expect("a mainnet version 7 transaction is read");
        assert_eq!((tx.version, tx.overwintered, tx.zcash), (7, true, true));
        assert_eq!(tx.version_group_id, 0x8787_a320);
        assert_eq!(tx.consensus_branch_id, 0x42e1_3092);
        // The chain shows transaction ids byte-reversed.
        assert_eq!(tx.hash().reversed().to_string(), MAINNET_V7_COINBASE_TXID);
        // The bytes are the received ones, not a re-encoding of the converted fields.
        assert_eq!(serialize(&tx).take(), bytes);
        assert_eq!(tx.outputs.len(), 1);
        assert_eq!(tx.outputs[0].value, 41_679_868);
        assert_eq!(
            hex::encode(tx.outputs[0].script_pubkey.to_vec()),
            "76a914626880df2ad8f35605e17dc8d2c18647d95cc42488ac"
        );
        assert_eq!((tx.lock_time, tx.expiry_height), (0, 3_704_570));
        // The bytes carry no transparent input; a coinbase is given the one marker input of the version 5 shape.
        assert!(tx.is_coinbase());
        assert_eq!(tx.inputs.len(), 1);
        assert!(tx.inputs[0].previous_output.is_null());
        assert!(tx.inputs[0].script_sig.is_empty());
        assert_eq!(tx.inputs[0].sequence, u32::MAX);
    }

    // The vectors "MIXED" and "COINBASE" of zcash-test-vectors, ZIP 248 post-quantum set, as imported into
    // zcash_primitives 0.32.1 (src/transaction/tests/data/zip_0248/zakura_pq/zip_0248_pq.rs).
    const PQ_MIXED: &str = "0700008020a387879230e14264000000020000e803000000000000050018fcffffffffffff010000e801010101010101010101010101010101010101010101010101010101010101010100000000ffffffff022c010000000000000152c800000000000000015302020202020202020202020202020202020202020202020202020202020202020205000000feffffff0303030303030303030303030303030303030303030303030303030303030303010000000000000002900100000000000000011111111111111111111111111111111111111111111111111111111111111111580200000000000000012222222222222222222222222222222222222222222222222222222222222222b6c62d00010000110100015101000502aabb01510100020151";
    // The transaction id of "MIXED" in the library's byte order (the chain shows it reversed).
    const PQ_MIXED_TXID: &str = "bf2c40320aa50fbe578818378378c6a59cdc23f5051b77bb119f3d5b08b7227c";
    const PQ_COINBASE: &str = "0700008020a387879230e142c1c62d00020000a0eacdf7ffffffff010060153208000000000200002e00000001601532080000000000017777777777777777777777777777777777777777777777777777777777777777010018c1c62d00902f5009000000000100301a1e0100000000000000";

    #[test]
    fn the_post_quantum_parts_of_a_version_7_transaction_follow_the_legacy_ones() {
        let bytes = hex::decode(PQ_MIXED).unwrap();
        let tx = read_utxo_tx(&bytes).expect("a version 7 transaction with post-quantum parts is read");
        assert_eq!(hex::encode(tx.hash().take()), PQ_MIXED_TXID);
        assert_eq!(serialize(&tx).take(), bytes);

        // One legacy input and two post-quantum inputs, in this order.
        assert_eq!(tx.inputs.len(), 3);
        assert_eq!(tx.inputs[0].previous_output.hash, H256::from([0x01; 32]));
        assert_eq!(tx.inputs[0].previous_output.index, 0);
        assert_eq!(tx.inputs[0].sequence, u32::MAX);
        let pq_inputs = [(0x02u8, 5u32, 0xffff_fffeu32), (0x03, 1, 0)];
        for (input, (fill, index, sequence)) in tx.inputs[1..].iter().zip(pq_inputs) {
            assert_eq!(input.previous_output.hash, H256::from([fill; 32]));
            assert_eq!(input.previous_output.index, index);
            assert_eq!(input.sequence, sequence);
            assert!(input.script_sig.is_empty());
            assert!(input.script_witness.is_empty());
        }
        // The marker input is for a coinbase without inputs only.
        assert!(!tx.is_coinbase());

        // Two legacy outputs, then two post-quantum outputs: format 0, scheme 1, the 32-byte commitment.
        assert_eq!(tx.outputs.len(), 4);
        assert_eq!((tx.outputs[0].value, tx.outputs[1].value), (300, 200));
        assert_eq!(tx.outputs[0].script_pubkey.to_vec(), vec![0x52]);
        assert_eq!(tx.outputs[1].script_pubkey.to_vec(), vec![0x53]);
        for (output, (value, fill)) in tx.outputs[2..].iter().zip([(400u64, 0x11u8), (600, 0x22)]) {
            assert_eq!(output.value, value);
            let locking = [vec![0u8, 1], vec![fill; 32]].concat();
            assert_eq!(output.script_pubkey.to_vec(), locking);
            // The history and address code reads no address and no standard type out of it.
            let script = script::Script::from(locking);
            assert_eq!(script.script_type(), script::ScriptType::NonStandard);
            assert!(script.extract_destinations().unwrap().is_empty());
        }
    }

    #[test]
    fn a_version_7_coinbase_with_only_a_post_quantum_output_has_the_marker_input() {
        let bytes = hex::decode(PQ_COINBASE).unwrap();
        let tx = read_utxo_tx(&bytes).expect("a version 7 coinbase with a post-quantum output is read");
        assert!(tx.is_coinbase());
        assert_eq!(tx.inputs.len(), 1);
        assert_eq!(tx.outputs.len(), 1);
        assert_eq!(tx.outputs[0].script_pubkey.len(), 34);
        assert_eq!(serialize(&tx).take(), bytes);
    }

    #[test]
    fn a_version_7_transaction_with_another_version_group_id_is_not_read() {
        let mut bytes = hex::decode(MAINNET_V7_COINBASE).unwrap();
        bytes[4] ^= 0x01;
        assert!(read_utxo_tx(&bytes).is_err());
        // Cut short or followed by more bytes, a mainnet version 7 transaction is refused as well.
        let valid = hex::decode(MAINNET_V7_COINBASE).unwrap();
        for end in 0..valid.len() {
            assert!(read_utxo_tx(&valid[..end]).is_err(), "cut at {end}");
        }
        let mut longer = valid;
        longer.push(0);
        assert_eq!(read_utxo_tx(&longer), Err(serialization::Error::UnreadData));
    }

    #[test]
    fn only_a_version_and_group_id_pair_the_library_defines_is_read() {
        // A version 7 body under another version number, and a version 6 body under the version 7 group id.
        let with_header = |hex_body: &str, version: u32, group: u32| {
            let mut bytes = hex::decode(hex_body).unwrap();
            bytes[..4].copy_from_slice(&(version | (1 << 31)).to_le_bytes());
            bytes[4..8].copy_from_slice(&group.to_le_bytes());
            bytes
        };
        assert!(read_utxo_tx(&with_header(MAINNET_V7_COINBASE, 7, 0x8787_A320)).is_ok());
        assert!(read_utxo_tx(&with_header(MAINNET_V7_COINBASE, 6, 0x8787_A320)).is_err());
        assert!(read_utxo_tx(&with_header(MAINNET_V7_COINBASE, 8, 0x8787_A320)).is_err());
        assert!(read_utxo_tx(&with_header(MAINNET_V7_COINBASE, 7, 0x7461_6368)).is_err());
        assert!(read_utxo_tx(&with_header(EMPTY_V6, 6, 0xD884_B698)).is_ok());
        assert!(read_utxo_tx(&with_header(EMPTY_V6, 6, 0x8787_A320)).is_err());
        assert!(read_utxo_tx(&with_header(EMPTY_V6, 7, 0xD884_B698)).is_err());
    }

    // A mainnet version 6 payment on the NU8 branch (block 3721962), as the chain serves it.
    const MAINNET_V6_NU8: &str = "0600008098b684d89230e1420000000061cb3800010047f422197495ef0a06f8e3d19e2e266f11ae4ecbec14d0ca583cfb30e63d82010000006b48304502210095e364497f29bfc131d1f84d75979ec25b129d93e7ce8e8e47af37f3319a11b502203a8f32b04301d1f0ceb53c6be8fec7cf7d4161c950ff2f4e9e0ad0fd5f3d41fe01210216d2e5aea585789dfde4aaddfdff7419a1768754fc029cd5de752642db10886cffffffff01a0fd0200000000001976a91493700b2e08232d0d464df191909e49b7e9ef9bee88ac00000000";
    const MAINNET_V6_NU8_TXID: &str = "94b768c17a37041a282f6ea13482f4a53b3dcca5c8fd27657ed1f939b5e84352";
    // A mainnet version 7 payment that is not a coinbase (block 3721959); output 1 of it is spent by the payment above.
    const MAINNET_V7_PAYMENT: &str = "0700008020a387879230e1425fcb3800020000d007000000000000050030f8ffffffffffff01000074013c33edd8d6761473ac76d44fe32e75034f1631c2383b0bbcc4eeb31b84b1029900000000ffffffff02a0860100000000001976a91493700b2e08232d0d464df191909e49b7e9ef9bee88ac70050300000000001976a91494fa622f61c4360777f5e0b1842c17a2cce5b19388ac0000000000000100006e01006b483045022100e67eb51a837d03e518414d326303c665a3de09baeffd2ec6545abfa34be62e9c02203afd9ddb52a9358661ef889299b0c796f1444aec5417587d2e17941b394e440101210216d2e5aea585789dfde4aaddfdff7419a1768754fc029cd5de752642db10886c";
    const MAINNET_V7_PAYMENT_TXID: &str = "823de630fb3c58cad014eccb4eae116f262e9ed1e3f8060aef95741922f44700";

    fn p2pkh_hex(key_hash: &str) -> String { format!("76a914{key_hash}88ac") }

    #[test]
    fn a_mainnet_version_6_payment_on_the_nu8_branch_is_read_with_the_chain_txid() {
        let bytes = hex::decode(MAINNET_V6_NU8).unwrap();
        let tx = read_utxo_tx(&bytes).expect("a version 6 transaction on the NU8 branch is read");
        assert_eq!((tx.version, tx.overwintered, tx.zcash), (6, true, true));
        assert_eq!(tx.version_group_id, 0xD884_B698);
        assert_eq!(tx.consensus_branch_id, 0x42E1_3092);
        assert_eq!(tx.hash().reversed().to_string(), MAINNET_V6_NU8_TXID);
        assert_eq!(serialize(&tx).take(), bytes);
        assert_eq!((tx.lock_time, tx.expiry_height), (0, 3_722_081));
        assert_eq!(tx.inputs.len(), 1);
        assert_eq!(
            tx.inputs[0].previous_output.hash.reversed().to_string(),
            MAINNET_V7_PAYMENT_TXID
        );
        assert_eq!(tx.inputs[0].previous_output.index, 1);
        assert_eq!(tx.outputs.len(), 1);
        assert_eq!(tx.outputs[0].value, 196_000);
        assert_eq!(
            hex::encode(tx.outputs[0].script_pubkey.to_vec()),
            p2pkh_hex("93700b2e08232d0d464df191909e49b7e9ef9bee")
        );
        assert!(!tx.is_coinbase());
        // The older library copy does not know the NU8 branch id, and the shared parser has no version 6 layout.
        assert!(zcash_primitives::transaction::Transaction::read(bytes.as_slice(), BranchId::Sapling).is_err());
        assert!(serialization::deserialize::<_, UtxoTx>(bytes.as_slice()).is_err());
        // The signer refuses it as every other transaction the library read.
        let signer = TransactionInputSigner::from_transaction(tx, 0);
        let script_code = script::Script::from(Bytes::default());
        let result = signer.signature_hash(0, 1, &script_code, SignatureVersion::Base, 1);
        assert_eq!(result, Err(script::SignatureHashError::ReadByLibrary));
    }

    #[test]
    fn a_mainnet_version_7_payment_is_read_with_the_chain_txid_its_input_and_both_outputs() {
        let bytes = hex::decode(MAINNET_V7_PAYMENT).unwrap();
        let tx = read_utxo_tx(&bytes).expect("a mainnet version 7 payment is read");
        assert_eq!((tx.version, tx.overwintered, tx.zcash), (7, true, true));
        assert_eq!(tx.version_group_id, 0x8787_A320);
        assert_eq!(tx.consensus_branch_id, 0x42E1_3092);
        assert_eq!(tx.hash().reversed().to_string(), MAINNET_V7_PAYMENT_TXID);
        assert_eq!(serialize(&tx).take(), bytes);
        assert_eq!(tx.expiry_height, 3_722_079);
        assert_eq!(tx.inputs.len(), 1);
        assert_eq!(
            tx.inputs[0].previous_output.hash.reversed().to_string(),
            "9902b1841bb3eec4bc0b3b38c231164f03752ee34fd476ac731476d6d8ed333c"
        );
        assert_eq!(tx.inputs[0].previous_output.index, 0);
        assert!(!tx.inputs[0].script_sig.is_empty());
        assert!(!tx.is_coinbase());
        assert_eq!(tx.outputs.len(), 2);
        assert_eq!(tx.outputs[0].value, 100_000);
        assert_eq!(
            hex::encode(tx.outputs[0].script_pubkey.to_vec()),
            p2pkh_hex("93700b2e08232d0d464df191909e49b7e9ef9bee")
        );
        assert_eq!(tx.outputs[1].value, 198_000);
        assert_eq!(
            hex::encode(tx.outputs[1].script_pubkey.to_vec()),
            p2pkh_hex("94fa622f61c4360777f5e0b1842c17a2cce5b193")
        );
    }

    /// Every consensus branch of the newer library, by an exhaustive match: a branch added in a later release of
    /// the library does not compile here until it is listed, and so is not missed by the matrix below.
    fn every_branch_of_the_newer_library() -> Vec<BranchIdV7> {
        use BranchIdV7::*;
        let all = [
            Sprout, Overwinter, Sapling, Blossom, Heartwood, Canopy, Nu5, Nu6, Nu6_1, Nu6_2, Nu6_3, Nu7, Nu8,
        ];
        for branch in all {
            match branch {
                Sprout | Overwinter | Sapling | Blossom | Heartwood | Canopy | Nu5 | Nu6 | Nu6_1 | Nu6_2 | Nu6_3
                | Nu7 | Nu8 => {},
            }
        }
        all.to_vec()
    }

    /// The input value of [`newer_library_tx`]; its two outputs pay 100,000 and 45,000, so the fee is 5,000.
    const MATRIX_INPUT_VALUE: u64 = 150_000;

    /// A transparent-only transaction built with the newer library: one input (output 2 of `[9; 32]`), two P2PKH
    /// outputs. The transparent bundle is the one of a version 5 transaction of the older library, read back by the
    /// newer one.
    fn newer_library_tx(version: TxVersionV7, branch: BranchIdV7) -> ZTransactionV7 {
        let mut v5 = Vec::new();
        transparent_tx(TxVersion::V5, Some(([9; 32], 2)), vec![0x51], &[
            (100_000, P2PKH.to_vec()),
            (45_000, P2PKH.to_vec()),
        ])
        .write(&mut v5)
        .unwrap();
        let bundle = ZTransactionV7::read(v5.as_slice(), BranchIdV7::Nu5)
            .unwrap()
            .transparent_bundle()
            .cloned();
        assert!(bundle.is_some());
        let expiry = BlockHeightV7::from_u32(3_800_000);
        let data = match version {
            TxVersionV7::V5 => {
                TransactionDataV7::<AuthorizedV7>::from_parts(version, branch, 0, expiry, bundle, None, None, None)
                    .unwrap()
            },
            TxVersionV7::V6 => {
                TransactionDataV7::<AuthorizedV7>::from_parts_v6(branch, 0, expiry, bundle, None, None, None)
            },
            TxVersionV7::V7 => TransactionDataV7::<AuthorizedV7>::from_parts_v7(
                branch,
                0,
                expiry,
                ZatBalanceV7::from_i64(5_000).unwrap(),
                |_| Some(ZatoshisV7::from_u64(MATRIX_INPUT_VALUE).unwrap()),
                ZatoshisV7::ZERO,
                ZatoshisV7::from_u64(5_000).unwrap(),
                bundle,
                None,
                None,
                None,
            )
            .unwrap(),
            other => panic!("not in the matrix: {other:?}"),
        };
        data.freeze().unwrap()
    }

    #[test]
    fn every_version_and_branch_pair_the_newer_library_calls_valid_is_read() {
        use BranchIdV7::*;
        let matrix: [(TxVersionV7, u32, &[(BranchIdV7, u32)]); 3] = [
            (TxVersionV7::V5, 5, &[
                (Nu5, 0xC2D6_D0B4),
                (Nu6, 0xC8E7_1055),
                (Nu6_1, 0x4DEC_4DF0),
                (Nu6_2, 0x5437_F330),
                (Nu6_3, 0x37A5_165B),
                (Nu7, 0x7719_0AD9),
                (Nu8, 0x42E1_3092),
            ]),
            (TxVersionV7::V6, 6, &[
                (Nu6_3, 0x37A5_165B),
                (Nu7, 0x7719_0AD9),
                (Nu8, 0x42E1_3092),
            ]),
            (TxVersionV7::V7, 7, &[(Nu8, 0x42E1_3092)]),
        ];
        let branches = every_branch_of_the_newer_library();
        // The matrix is exactly what the library calls valid, and version 7 is exactly where the branch says so.
        for (version, _, rows) in &matrix {
            let valid: Vec<BranchIdV7> = branches
                .iter()
                .copied()
                .filter(|b| version.valid_in_branch(*b))
                .collect();
            let listed: Vec<BranchIdV7> = rows.iter().map(|(branch, _)| *branch).collect();
            assert_eq!(valid, listed, "{version:?}");
        }
        let v7_branches: Vec<BranchIdV7> = branches
            .iter()
            .copied()
            .filter(|b| b.supports_v7_transactions())
            .collect();
        assert_eq!(v7_branches, vec![Nu8]);

        for (version, number, rows) in &matrix {
            for (branch, id) in rows.iter() {
                let what = format!("version {number} on {branch:?}");
                assert_eq!(u32::from(*branch), *id, "{what}: branch id");
                let built = newer_library_tx(*version, *branch);
                let mut bytes = Vec::new();
                built.write(&mut bytes).unwrap();

                let tx = read_utxo_tx(&bytes).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert_eq!(tx.version, *number as i32, "{what}: version");
                assert_eq!(tx.consensus_branch_id, *id, "{what}: branch id read");
                assert_eq!(tx.hash().take(), *built.txid().as_ref(), "{what}: transaction id");
                assert_eq!(serialize(&tx).take(), bytes, "{what}: bytes");
                assert_eq!(tx.expiry_height, 3_800_000, "{what}: expiry height");
                assert_eq!(tx.inputs.len(), 1, "{what}: inputs");
                assert_eq!(
                    tx.inputs[0].previous_output.hash,
                    H256::from([9; 32]),
                    "{what}: spent output"
                );
                assert_eq!(tx.inputs[0].previous_output.index, 2, "{what}: spent output index");
                let values: Vec<u64> = tx.outputs.iter().map(|output| output.value).collect();
                assert_eq!(values, vec![100_000, 45_000], "{what}: outputs");
                // Version 5 stays on the shared parser; the others are read by the library.
                assert_eq!(tx.opaque.is_none(), *number == 5, "{what}: reader");

                if *number == 6 {
                    // What the older library copy read before: the same transaction id, branch id and fields for
                    // the branches it knows, and a refusal of the NU8 branch id.
                    let older = zcash_primitives::transaction::Transaction::read(bytes.as_slice(), BranchId::Sapling);
                    if *branch == Nu8 {
                        assert!(older.is_err(), "{what}: the older library copy refuses it");
                    } else {
                        let older = older.unwrap_or_else(|e| panic!("{what}: {e}"));
                        assert_eq!(tx.hash().take(), *older.txid().as_ref(), "{what}: older transaction id");
                        assert_eq!(tx.consensus_branch_id, u32::from(older.consensus_branch_id()), "{what}");
                        assert_eq!(tx.lock_time, older.lock_time(), "{what}: lock time");
                        assert_eq!(tx.expiry_height, u32::from(older.expiry_height()), "{what}");
                        let older_values: Vec<u64> = older
                            .transparent_bundle()
                            .unwrap()
                            .vout
                            .iter()
                            .map(|output| u64::from(output.value()))
                            .collect();
                        assert_eq!(values, older_values, "{what}: older outputs");
                    }
                }
            }
        }
    }

    #[test]
    fn a_version_6_transaction_with_a_branch_id_no_library_knows_is_refused() {
        // The placeholder of the unstable NuTachyon branch (not compiled in) and an arbitrary value.
        for unknown in [0xFFFF_FFFCu32, 0x1234_5678] {
            let mut bytes = hex::decode(EMPTY_V6).unwrap();
            bytes[8..12].copy_from_slice(&unknown.to_le_bytes());
            match read_utxo_tx(&bytes) {
                Err(serialization::Error::Custom(message)) => {
                    assert!(message.starts_with("Zcash reader: "), "{unknown:#x}: {message}")
                },
                other => panic!("{unknown:#x}: {other:?}"),
            }
        }
    }

    /// A transaction read by the library is never signed: the signer refuses it by its own error.
    #[test]
    fn the_signer_refuses_a_transaction_the_library_read() {
        let bytes = v6_transparent_tx_bytes(Some(([7; 32], 0)), vec![0x51], &[(1_000, P2PKH.to_vec())]);
        let tx = read_utxo_tx(&bytes).unwrap();
        let signer = TransactionInputSigner::from_transaction(tx, 0);
        let result = signer.signature_hash(
            0,
            1_000,
            &script::Script::from(Bytes::default()),
            SignatureVersion::Base,
            1,
        );
        // The refusal is explicit, before and independent of the version check.
        assert_eq!(result, Err(script::SignatureHashError::ReadByLibrary));
    }
}
