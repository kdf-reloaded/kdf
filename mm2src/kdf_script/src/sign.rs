// Transaction signature-hash computation.
//
// Implements three sighash modes:
//   * "original"  — pre-segwit Bitcoin (single-SHA256 over a
//     trimmed-down transaction; output is then DSHA256-folded
//     into the digest passed to ECDSA).
//   * "witness v0" — BIP-143 segwit / Bitcoin Cash (with optional
//     fork-id flag for replay protection).
//   * "overwintered" — ZIP-243 Zcash Sapling (BLAKE2b personalised
//     digest tree).
//   * "ZIP-244" — Zcash version 5 transactions (ZIP-225 layout): a
//     different BLAKE2b digest tree that also commits to the amounts and
//     scriptPubKeys of all inputs.
//
// The "legacy" and "witness v0" digests (and the fork-id form of the latter) can carry a
// per-coin sighash suffix (CRD ch.61): four little-endian bytes appended after the 4-byte
// sighash type, before the final hash. A zero suffix leaves every digest ordinary.
//
// Plus the legacy KDF "stake-input" extension (PoS chains with
// `nTime`) and KMD "Verus" version XOR — these don't change the
// sighash tree itself; they only change how the underlying transaction
// serializes, which is handled inside `kdf_chain`.

use crate::bytes::Bytes;
use crate::hash::{H256, H512};
use crate::{Builder, Script};
use blake2b_simd::Params as Blake2b;
use chain::zip244;
use chain::{JoinSplit, OrchardBundle, OutPoint, SaplingBundleV5, ShieldedOutput, ShieldedSpend, Transaction,
            TransactionInput, TransactionOutput, TxHashAlgo};
use crypto::{dhash256, sha256};
use keys::KeyPair;
use serde::Deserialize;
use serialization::Stream;
use std::collections::BTreeSet;
use std::fmt;

// --- ZIP-243 personalisation tags (16 bytes each, last 4 bytes
// optionally carry the consensus branch id at runtime) -------------

const PERS_PREVOUTS: &[u8] = b"ZcashPrevoutHash";
const PERS_SEQUENCE: &[u8] = b"ZcashSequencHash";
const PERS_OUTPUTS: &[u8] = b"ZcashOutputsHash";
const PERS_JOINSPLITS: &[u8] = b"ZcashJSplitsHash";
const PERS_SAPLING_SPENDS: &[u8] = b"ZcashSSpendsHash";
const PERS_SAPLING_OUTPUTS: &[u8] = b"ZcashSOutputHash";
const PERS_SIGHASH: &[u8] = b"ZcashSigHash";

// --- ZIP-244 personalisation tags of the transparent signature digest ---

const PERS_ZIP244_TRANSPARENT: &[u8] = b"ZTxIdTranspaHash";
const PERS_ZIP244_AMOUNTS: &[u8] = b"ZTxTrAmountsHash";
const PERS_ZIP244_SCRIPTS: &[u8] = b"ZTxTrScriptsHash";
const PERS_ZIP244_TXIN: &[u8] = b"Zcash___TxInHash";

// --- Sighash flag bits (Bitcoin script reference) -----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum SignatureVersion {
    #[serde(rename = "base")]
    Base,
    #[serde(rename = "witness_v0")]
    WitnessV0,
    #[serde(rename = "fork_id")]
    ForkId,
    /// Radiant's fork-id dialect (CRD ch.58 §58.3): BIP-143 plus an output-summaries digest.
    #[serde(rename = "fork_id_rxd")]
    ForkIdRxd,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SighashBase {
    All = 1,
    None = 2,
    Single = 3,
}

impl From<SighashBase> for u32 {
    fn from(b: SighashBase) -> u32 { b as u32 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sighash {
    pub base: SighashBase,
    pub anyone_can_pay: bool,
    pub fork_id: bool,
}

impl From<Sighash> for u32 {
    fn from(s: Sighash) -> u32 {
        let mut v = s.base as u32;
        if s.anyone_can_pay {
            v |= 0x80;
        }
        if s.fork_id {
            v |= 0x40;
        }
        v
    }
}

impl Sighash {
    pub fn new(base: SighashBase, anyone_can_pay: bool, fork_id: bool) -> Self {
        Sighash {
            base,
            anyone_can_pay,
            fork_id,
        }
    }

    /// `SCRIPT_VERIFY_STRICTENC` predicate: returns true iff the raw
    /// 32-bit value matches an exact (base | anyone_can_pay | fork_id)
    /// combination valid under the given signature version.
    pub fn is_defined(version: SignatureVersion, raw: u32) -> bool {
        let mask = match version {
            SignatureVersion::ForkId | SignatureVersion::ForkIdRxd => !(0x40 | 0x80),
            _ => !0x80,
        };
        matches!(raw & mask, 1..=3)
    }

    /// Decode flag bits permissively (accepts non-canonical inputs;
    /// callers wanting strict checking should call `is_defined` first).
    pub fn from_u32(version: SignatureVersion, raw: u32) -> Self {
        let base = match raw & 0x1f {
            2 => SighashBase::None,
            3 => SighashBase::Single,
            _ => SighashBase::All,
        };
        let anyone_can_pay = (raw & 0x80) != 0;
        let fork_id = matches!(version, SignatureVersion::ForkId | SignatureVersion::ForkIdRxd) && (raw & 0x40) != 0;
        Sighash {
            base,
            anyone_can_pay,
            fork_id,
        }
    }
}

/// Why a signature hash could not be computed. Two cases can fail. The Radiant dialect (CRD ch.58
/// R58.3.3): an output script in scope of the sighash base type that its reference walk cannot
/// accept leaves no digest, so no signature over such a transaction could verify. Each of those
/// variants names the index of the offending output in the transaction. And a Zcash transaction of
/// an overwintered version above 5: its layout is not built, so no digest is computed.
/// The version 5 digest (ZIP 244) can also fail, for a hash type it does not define, an input
/// without a spent scriptPubKey, an input index out of range or a `SIGHASH_SINGLE` input without
/// an output at its index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureHashError {
    /// The script cannot be decoded: an operand runs past its end, a push length is cut off or a
    /// reference opcode has fewer than 36 bytes behind it.
    UndecodableOutputScript { output_index: usize },
    /// A reference named by `OP_DISALLOWPUSHINPUTREF` is also pushed by `OP_PUSHINPUTREF` or
    /// `OP_PUSHINPUTREFSINGLETON` in the same script.
    DisallowedReferenceAlsoPushed { output_index: usize },
    /// The script contains more than one `OP_STATESEPARATOR`.
    MultipleStateSeparators { output_index: usize },
    /// An `OP_RETURN` comes before an `OP_STATESEPARATOR` in the script.
    ReturnBeforeStateSeparator { output_index: usize },
    /// An overwintered transaction of a version above 5. Only versions 3, 4 and 5 have a layout and a
    /// digest here.
    UnsupportedTransactionVersion { version: i32 },
    /// ZIP 244 commits to the scriptPubKey of every spent output; this input carries none.
    MissingSpentScriptPubkey { input_index: usize },
    /// ZIP 244 defines only `SIGHASH_ALL`, `SIGHASH_NONE` and `SIGHASH_SINGLE`, each with or without
    /// `SIGHASH_ANYONECANPAY`.
    UndefinedHashType { hash_type: u32 },
    /// The input index is not an input of the transaction.
    InputIndexOutOfRange { input_index: usize },
    /// `SIGHASH_SINGLE` needs an output with the same index as the input; ZIP 244 makes it invalid
    /// when there is none.
    SingleWithoutOutput { input_index: usize },
    /// The signer comes from a transaction an external reader read (a version 6 transaction); its layout is not
    /// built here, so there is no digest.
    ReadByLibrary,
}

impl fmt::Display for SignatureHashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignatureHashError::UndecodableOutputScript { output_index } => {
                write!(f, "output {output_index}: the script cannot be decoded")
            },
            SignatureHashError::DisallowedReferenceAlsoPushed { output_index } => write!(
                f,
                "output {output_index}: a reference that the script disallows is also pushed by it"
            ),
            SignatureHashError::MultipleStateSeparators { output_index } => {
                write!(f, "output {output_index}: the script has more than one state separator")
            },
            SignatureHashError::ReturnBeforeStateSeparator { output_index } => {
                write!(
                    f,
                    "output {output_index}: the script has OP_RETURN before a state separator"
                )
            },
            SignatureHashError::UnsupportedTransactionVersion { version } => {
                write!(f, "overwintered transaction version {version} has no signature digest")
            },
            SignatureHashError::MissingSpentScriptPubkey { input_index } => {
                write!(f, "input {input_index}: the spent output's scriptPubKey is not known")
            },
            SignatureHashError::UndefinedHashType { hash_type } => {
                write!(
                    f,
                    "hash type 0x{hash_type:x} is not defined for a version 5 transaction"
                )
            },
            SignatureHashError::InputIndexOutOfRange { input_index } => {
                write!(f, "input {input_index} is not an input of the transaction")
            },
            SignatureHashError::ReadByLibrary => {
                write!(
                    f,
                    "the transaction was read by the Zcash library and cannot be signed here"
                )
            },
            SignatureHashError::SingleWithoutOutput { input_index } => {
                write!(
                    f,
                    "input {input_index}: SIGHASH_SINGLE has no output at the input's index"
                )
            },
        }
    }
}

impl std::error::Error for SignatureHashError {}

// --- Signer-side input + transaction shape ------------------------

#[derive(Debug, Clone)]
pub struct UnsignedTransactionInput {
    pub previous_output: OutPoint,
    pub sequence: u32,
    pub amount: u64,
    pub witness: Vec<Vec<u8>>,
    /// The scriptPubKey of the output this input spends. Only the ZIP 244 digest of a Zcash version 5
    /// transaction reads it (it commits to the scriptPubKey of every input); every other version
    /// leaves it `None`. For a P2SH output this is the P2SH script itself, not the redeem script.
    pub script_pubkey: Option<Script>,
}

impl From<TransactionInput> for UnsignedTransactionInput {
    fn from(i: TransactionInput) -> Self {
        UnsignedTransactionInput {
            previous_output: i.previous_output,
            sequence: i.sequence,
            amount: 0,
            witness: i.script_witness.into_iter().map(Vec::from).collect(),
            script_pubkey: None,
        }
    }
}

#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy)]
pub enum SignerHashAlgo {
    SHA256,
    DSHA256,
}

impl From<TxHashAlgo> for SignerHashAlgo {
    fn from(a: TxHashAlgo) -> Self {
        match a {
            TxHashAlgo::DSHA256 => SignerHashAlgo::DSHA256,
            TxHashAlgo::SHA256 => SignerHashAlgo::SHA256,
        }
    }
}
impl From<SignerHashAlgo> for TxHashAlgo {
    fn from(a: SignerHashAlgo) -> Self {
        match a {
            SignerHashAlgo::DSHA256 => TxHashAlgo::DSHA256,
            SignerHashAlgo::SHA256 => TxHashAlgo::SHA256,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransactionInputSigner {
    pub version: i32,
    pub n_time: Option<u32>,
    /// The PoSV time (`Transaction::posv_time`): carried into the built transaction, after its lock time, but
    /// left out of the legacy signature-hash preimage (CRD ch.38 R38.6.1, status note of 2026-12-09).
    pub posv_time: Option<u32>,
    pub overwintered: bool,
    pub version_group_id: u32,
    pub consensus_branch_id: u32,
    pub expiry_height: u32,
    pub value_balance: i64,
    pub inputs: Vec<UnsignedTransactionInput>,
    pub outputs: Vec<TransactionOutput>,
    pub lock_time: u32,
    pub join_splits: Vec<JoinSplit>,
    pub shielded_spends: Vec<ShieldedSpend>,
    pub shielded_outputs: Vec<ShieldedOutput>,
    /// The Sapling part of a version 5 transaction (ZIP 244 hashes it into the signature digest).
    /// Empty for every other version.
    pub sapling_v5: SaplingBundleV5,
    /// The Orchard part of a version 5 transaction. Empty for every other version.
    pub orchard: OrchardBundle,
    pub zcash: bool,
    pub str_d_zeel: Option<String>,
    pub hash_algo: SignerHashAlgo,
    /// The coin's resolved sighash suffix (CRD ch.61 R61.2.1): appended, little-endian, to the
    /// legacy and BIP-143 preimages after the sighash type. Zero appends nothing. There is
    /// deliberately no `Default` and no `From<Transaction>`: every constructor of a signer has to
    /// state the suffix (R61.4.2), so that a signing site cannot silently omit it.
    pub sighash_suffix: u32,
    /// The transaction this signer was made from was read by an external reader (`Transaction::opaque` was set):
    /// its fields are a view of bytes this crate does not build, so every digest entry refuses it.
    pub read_by_library: bool,
}

impl TransactionInputSigner {
    /// Signer for an already-built transaction (e.g. a decoded raw transaction or a counterparty
    /// preimage). The suffix is the signing coin's own resolved one, never a value taken from
    /// the transaction or the peer.
    pub fn from_transaction(t: Transaction, sighash_suffix: u32) -> Self {
        TransactionInputSigner {
            version: t.version,
            n_time: t.n_time,
            posv_time: t.posv_time,
            overwintered: t.overwintered,
            version_group_id: t.version_group_id,
            consensus_branch_id: t.consensus_branch_id,
            expiry_height: t.expiry_height,
            value_balance: t.value_balance,
            inputs: t.inputs.into_iter().map(Into::into).collect(),
            outputs: t.outputs,
            lock_time: t.lock_time,
            join_splits: t.join_splits,
            shielded_spends: t.shielded_spends,
            shielded_outputs: t.shielded_outputs,
            sapling_v5: t.sapling_v5,
            orchard: t.orchard,
            zcash: t.zcash,
            str_d_zeel: t.str_d_zeel,
            hash_algo: t.tx_hash_algo.into(),
            sighash_suffix,
            read_by_library: t.opaque.is_some(),
        }
    }

    /// The consensus branch id the built transaction carries: only the version 5 layout has the
    /// field (ZIP 225), every other version leaves it zero, like a parsed transaction does.
    pub fn transaction_branch_id(&self) -> u32 {
        if self.overwintered && self.version == 5 {
            self.consensus_branch_id
        } else {
            0
        }
    }
}

impl From<TransactionInputSigner> for Transaction {
    fn from(s: TransactionInputSigner) -> Self {
        let consensus_branch_id = s.transaction_branch_id();
        let inputs = s
            .inputs
            .iter()
            .map(|i| TransactionInput {
                previous_output: i.previous_output,
                script_sig: Bytes::default(),
                sequence: i.sequence,
                script_witness: vec![],
            })
            .collect();
        Transaction {
            version: s.version,
            n_time: s.n_time,
            posv_time: s.posv_time,
            overwintered: s.overwintered,
            version_group_id: s.version_group_id,
            expiry_height: s.expiry_height,
            value_balance: s.value_balance,
            inputs,
            outputs: s.outputs,
            lock_time: s.lock_time,
            join_splits: s.join_splits,
            shielded_spends: s.shielded_spends,
            shielded_outputs: s.shielded_outputs,
            zcash: s.zcash,
            binding_sig: H512::default(),
            join_split_pubkey: H256::default(),
            join_split_sig: H512::default(),
            str_d_zeel: s.str_d_zeel,
            tx_hash_algo: s.hash_algo.into(),
            consensus_branch_id,
            sapling_v5: s.sapling_v5,
            orchard: s.orchard,
            opaque: None,
            extra_payload: None,
        }
    }
}

impl TransactionInputSigner {
    /// Compute the digest that ECDSA will sign for one input. This is the one routine every
    /// signing and verifying site goes through (CRD ch.61 R61.4.2); the signer's
    /// `sighash_suffix` enters here.
    ///
    /// A Zcash version 5 transaction (overwintered, version 5) gets the ZIP 244 digest whatever the
    /// signature version: it commits to the amounts and the spent scriptPubKeys recorded in
    /// `inputs`, so `input_amount` and `script_pubkey` are not read for it (for a P2SH input the
    /// redeem script is not hashed at all). `sighashtype` must then be one of the six values ZIP 244
    /// defines.
    ///
    /// # Errors
    ///
    /// The Radiant dialect with the fork-id bit set can fail, for an output script in scope of
    /// the sighash base type that its reference walk rejects (CRD ch.58 R58.3.3). An overwintered
    /// transaction of a version above 5 always fails: its layout is not built. A version 5
    /// transaction fails for the reasons of [`SignatureHashError`] that name ZIP 244. Every other
    /// version and flag combination returns `Ok`.
    pub fn signature_hash(
        &self,
        input_index: usize,
        input_amount: u64,
        script_pubkey: &Script,
        sigversion: SignatureVersion,
        sighashtype: u32,
    ) -> Result<H256, SignatureHashError> {
        if self.read_by_library {
            return Err(SignatureHashError::ReadByLibrary);
        }
        if self.overwintered && self.version >= 5 {
            if self.version != 5 {
                return Err(SignatureHashError::UnsupportedTransactionVersion { version: self.version });
            }
            return self.sighash_zip244(Some(input_index), sighashtype);
        }
        let sighash = Sighash::from_u32(sigversion, sighashtype);
        // The Radiant dialect has its own digest and takes no suffix; configuration refuses the
        // combination (R61.3.3), so this zero is unreachable from a resolved coin configuration.
        let suffix = match sigversion {
            SignatureVersion::ForkIdRxd => 0,
            _ => self.sighash_suffix,
        };
        match sigversion {
            SignatureVersion::ForkId if sighash.fork_id => {
                Ok(self.sighash_fork_id(input_index, input_amount, script_pubkey, sighashtype, sighash, suffix))
            },
            SignatureVersion::ForkIdRxd if sighash.fork_id => {
                self.sighash_fork_id_rxd(input_index, input_amount, script_pubkey, sighashtype, sighash)
            },
            SignatureVersion::Base | SignatureVersion::ForkId | SignatureVersion::ForkIdRxd => {
                Ok(self.sighash_legacy(input_index, script_pubkey, sighashtype, sighash, suffix))
            },
            SignatureVersion::WitnessV0 => {
                Ok(self.sighash_witness_v0(input_index, input_amount, script_pubkey, sighashtype, sighash, suffix))
            },
        }
    }

    /// Sign one input; returns the signed `TransactionInput` ready to
    /// drop into the corresponding slot of the final transaction.
    ///
    /// # Errors
    ///
    /// The error of [`TransactionInputSigner::signature_hash`].
    pub fn signed_input(
        &self,
        keypair: &KeyPair,
        input_index: usize,
        input_amount: u64,
        script_pubkey: &Script,
        sigversion: SignatureVersion,
        sighash: u32,
    ) -> Result<TransactionInput, SignatureHashError> {
        let digest = self.signature_hash(input_index, input_amount, script_pubkey, sigversion, sighash)?;
        let mut sig: Vec<u8> = keypair.private().sign(&digest).expect("ECDSA signing").into();
        sig.push(sighash as u8);
        let script_sig = Builder::default().push_data(&sig).into_script();
        let unsigned = &self.inputs[input_index];
        Ok(TransactionInput {
            previous_output: unsigned.previous_output,
            sequence: unsigned.sequence,
            script_sig: script_sig.to_bytes(),
            script_witness: vec![],
        })
    }

    // --- Legacy (pre-segwit) sighash -----------------------------

    pub fn signature_hash_original(
        &self,
        input_index: usize,
        script_pubkey: &Script,
        sighashtype: u32,
        sighash: Sighash,
    ) -> H256 {
        self.sighash_legacy(input_index, script_pubkey, sighashtype, sighash, self.sighash_suffix)
    }

    fn sighash_legacy(
        &self,
        input_index: usize,
        script_pubkey: &Script,
        sighashtype: u32,
        sighash: Sighash,
        suffix: u32,
    ) -> H256 {
        // Out-of-range input index → SIGHASH_ONE_BUG (digest is 0x01...01 little-endian) per Bitcoin Core.
        if input_index >= self.inputs.len() {
            return 1u8.into();
        }
        if sighash.base == SighashBase::Single && input_index >= self.outputs.len() {
            return single_out_of_range_digest(sighashtype, suffix);
        }
        // Zcash sapling diverts to a completely different algorithm.
        if self.version >= 3 && self.overwintered {
            return self
                .sighash_overwintered(input_index, script_pubkey, sighashtype, sighash)
                .expect("overwintered sighash");
        }

        let script_pubkey = script_pubkey.without_separators();

        // Build the trimmed transaction view that gets serialised + hashed.
        let inputs: Vec<TransactionInput> = if sighash.anyone_can_pay {
            // Only the input we are signing remains — its scriptSig is replaced with the prevout's scriptPubKey.
            let i = &self.inputs[input_index];
            vec![TransactionInput {
                previous_output: i.previous_output,
                script_sig: script_pubkey.to_bytes(),
                sequence: i.sequence,
                script_witness: vec![],
            }]
        } else {
            self.inputs
                .iter()
                .enumerate()
                .map(|(n, i)| TransactionInput {
                    previous_output: i.previous_output,
                    script_sig: if n == input_index {
                        script_pubkey.to_bytes()
                    } else {
                        Bytes::default()
                    },
                    sequence: match sighash.base {
                        SighashBase::Single | SighashBase::None if n != input_index => 0,
                        _ => i.sequence,
                    },
                    script_witness: vec![],
                })
                .collect()
        };

        let outputs: Vec<TransactionOutput> = match sighash.base {
            SighashBase::All => self.outputs.clone(),
            SighashBase::None => Vec::new(),
            SighashBase::Single => self
                .outputs
                .iter()
                .take(input_index + 1)
                .enumerate()
                .map(|(n, o)| {
                    if n == input_index {
                        o.clone()
                    } else {
                        TransactionOutput::default()
                    }
                })
                .collect(),
        };

        let tx = Transaction {
            version: self.version,
            n_time: self.n_time,
            // The PoSV time is outside the legacy preimage (CRD ch.38 R38.6.1, status note of 2026-12-09).
            posv_time: None,
            inputs,
            outputs,
            lock_time: self.lock_time,
            zcash: self.zcash,
            str_d_zeel: self.str_d_zeel.clone(),
            tx_hash_algo: self.hash_algo.into(),
            // Sapling fields are zeroed for the legacy preimage.
            overwintered: false,
            version_group_id: 0,
            expiry_height: 0,
            value_balance: 0,
            join_splits: vec![],
            shielded_spends: vec![],
            shielded_outputs: vec![],
            binding_sig: H512::default(),
            join_split_pubkey: H256::default(),
            join_split_sig: H512::default(),
            consensus_branch_id: 0,
            sapling_v5: SaplingBundleV5::default(),
            orchard: OrchardBundle::default(),
            opaque: None,
            extra_payload: None,
        };

        let mut s = Stream::default();
        s.append(&tx).append(&sighashtype);
        if suffix != 0 {
            s.append(&suffix);
        }
        match self.hash_algo {
            SignerHashAlgo::DSHA256 => dhash256(&s.out()),
            SignerHashAlgo::SHA256 => sha256(&s.out()),
        }
    }

    // --- Segwit / BIP-143 sighash ---------------------------------

    fn sighash_witness_v0(
        &self,
        input_index: usize,
        input_amount: u64,
        script_pubkey: &Script,
        sighashtype: u32,
        sighash: Sighash,
        suffix: u32,
    ) -> H256 {
        let prev = hash_prevouts(sighash, &self.inputs);
        let seq = hash_sequence(sighash, &self.inputs);
        let outs = hash_outputs(sighash, input_index, &self.outputs);
        let i = &self.inputs[input_index];

        let mut s = Stream::default();
        s.append(&self.version)
            .append(&prev)
            .append(&seq)
            .append(&i.previous_output)
            .append_list(script_pubkey)
            .append(&input_amount)
            .append(&i.sequence)
            .append(&outs)
            .append(&self.lock_time)
            .append(&sighashtype); // includes the high 24 bits as fork-id (zero for BCH 0-byte forkid).
        if suffix != 0 {
            s.append(&suffix);
        }
        dhash256(&s.out())
    }

    // --- BCH / fork-id sighash (BIP-143 with the fork-id bit set) -

    fn sighash_fork_id(
        &self,
        input_index: usize,
        input_amount: u64,
        script_pubkey: &Script,
        sighashtype: u32,
        sighash: Sighash,
        suffix: u32,
    ) -> H256 {
        if input_index >= self.inputs.len() {
            return 1u8.into();
        }
        if sighash.base == SighashBase::Single && input_index >= self.outputs.len() {
            return single_out_of_range_digest(sighashtype, suffix);
        }
        self.sighash_witness_v0(input_index, input_amount, script_pubkey, sighashtype, sighash, suffix)
    }

    // --- Radiant fork-id sighash (CRD ch.58 §58.3) ---------------

    /// BIP-143 preimage with one extra field, the output-summaries digest, between the input's
    /// sequence and the outputs digest.
    fn sighash_fork_id_rxd(
        &self,
        input_index: usize,
        input_amount: u64,
        script_pubkey: &Script,
        sighashtype: u32,
        sighash: Sighash,
    ) -> Result<H256, SignatureHashError> {
        // Degenerate indices agree with the other fork-id dialect (R58.3.4).
        if input_index >= self.inputs.len() {
            return Ok(1u8.into());
        }
        if sighash.base == SighashBase::Single && input_index >= self.outputs.len() {
            return Ok(1u8.into());
        }
        let prev = hash_prevouts(sighash, &self.inputs);
        let seq = hash_sequence(sighash, &self.inputs);
        let summaries = hash_output_summaries(sighash, input_index, &self.outputs)?;
        let outs = hash_outputs(sighash, input_index, &self.outputs);
        let i = &self.inputs[input_index];

        let mut s = Stream::default();
        s.append(&self.version)
            .append(&prev)
            .append(&seq)
            .append(&i.previous_output)
            .append_list(script_pubkey)
            .append(&input_amount)
            .append(&i.sequence)
            .append(&summaries)
            .append(&outs)
            .append(&self.lock_time)
            .append(&sighashtype);
        Ok(dhash256(&s.out()))
    }

    // --- ZIP-243 Zcash Sapling sighash ----------------------------

    /// ZIP-243 (Sapling) — implemented for SIGHASH_ALL only, which is
    /// the only mode KDF ever uses.
    pub fn signature_hash_overwintered(
        &self,
        input_index: usize,
        script_pubkey: &Script,
        sighashtype: u32,
        sighash: Sighash,
    ) -> Result<H256, String> {
        if self.read_by_library {
            return Err(SignatureHashError::ReadByLibrary.to_string());
        }
        if self.version >= 5 {
            return Err(format!(
                "the ZIP-243 digest does not apply to version {}; use `signature_hash`",
                self.version
            ));
        }
        self.sighash_overwintered(input_index, script_pubkey, sighashtype, sighash)
    }

    fn sighash_overwintered(
        &self,
        input_index: usize,
        script_pubkey: &Script,
        sighashtype: u32,
        _sighash: Sighash,
    ) -> Result<H256, String> {
        let mut s = Stream::new();

        // Build personalisation: "ZcashSigHash" + LE consensus_branch_id.
        let mut personal = PERS_SIGHASH.to_vec();
        if self.version >= 3 {
            personal.extend_from_slice(&self.consensus_branch_id.to_le_bytes());
        }

        // Block 1: header + version_group_id.
        let header = self.version | if self.overwintered { 1 << 31 } else { 0 };
        s.append(&header).append(&self.version_group_id);

        // Block 2: hashed prevouts.
        let mut prev_s = Stream::new();
        for i in &self.inputs {
            prev_s.append(&i.previous_output);
        }
        s.append(&blake2b_personal(&prev_s.out(), PERS_PREVOUTS));

        // Block 3: hashed sequences.
        let mut seq_s = Stream::new();
        for i in &self.inputs {
            seq_s.append(&i.sequence);
        }
        s.append(&blake2b_personal(&seq_s.out(), PERS_SEQUENCE));

        // Block 4: hashed outputs.
        let mut out_s = Stream::new();
        for o in &self.outputs {
            out_s.append(o);
        }
        s.append(&blake2b_personal(&out_s.out(), PERS_OUTPUTS));

        // Block 5: joinSplits (empty subtree → 32 zero bytes).
        if self.join_splits.is_empty() {
            s.append(&H256::default());
        } else {
            let mut js = Stream::new();
            for j in &self.join_splits {
                js.append(j);
            }
            s.append(&blake2b_personal(&js.out(), PERS_JOINSPLITS));
        }

        // Block 6: sapling spend descriptions (cv | anchor | nullifier | rk | zkproof, no spendAuthSig).
        if self.shielded_spends.is_empty() {
            s.append(&H256::default());
        } else {
            let mut sp = Stream::new();
            for spend in &self.shielded_spends {
                sp.append(&spend.cv)
                    .append(&spend.anchor)
                    .append(&spend.nullifier)
                    .append(&spend.rk)
                    .append(&spend.zkproof);
            }
            s.append(&blake2b_personal(&sp.out(), PERS_SAPLING_SPENDS));
        }

        // Block 7: sapling output descriptions.
        if self.shielded_outputs.is_empty() {
            s.append(&H256::default());
        } else {
            let mut so = Stream::new();
            for o in &self.shielded_outputs {
                so.append(o);
            }
            s.append(&blake2b_personal(&so.out(), PERS_SAPLING_OUTPUTS));
        }

        // Block 8: locktime, expiry, value_balance, sighashtype.
        s.append(&self.lock_time)
            .append(&self.expiry_height)
            .append(&self.value_balance)
            .append(&sighashtype);

        // Block 9: signed-input descriptor — prevout, scriptcode, value, sequence.
        let i = &self.inputs[input_index];
        s.append(&i.previous_output)
            .append(&script_pubkey.to_bytes())
            .append(&i.amount)
            .append(&i.sequence);

        Ok(blake2b_personal(&s.out(), &personal))
    }

    // --- ZIP-244 Zcash version 5 digest ---------------------------

    /// The ZIP 244 signature digest (S) of a version 5 transaction: for the transparent input
    /// `input_index` with `hash_type`, or, for `None`, the digest a Sapling spend or an Orchard
    /// action signs (`SIGHASH_ALL`, no transparent input). A coinbase transaction, or one without
    /// transparent inputs, has the transparent part of its transaction id instead (S.2).
    fn sighash_zip244(&self, input_index: Option<usize>, hash_type: u32) -> Result<H256, SignatureHashError> {
        if let Some(index) = input_index {
            if index >= self.inputs.len() {
                return Err(SignatureHashError::InputIndexOutOfRange { input_index: index });
            }
        }
        let prevouts: Vec<OutPoint> = self.inputs.iter().map(|i| i.previous_output).collect();
        let sequences: Vec<u32> = self.inputs.iter().map(|i| i.sequence).collect();

        let header = zip244::header_digest(
            zip244::header_word(self.version),
            self.version_group_id,
            self.consensus_branch_id,
            self.lock_time,
            self.expiry_height,
        );

        let is_coinbase = self.inputs.len() == 1 && self.inputs[0].previous_output.is_null();
        let transparent = if self.inputs.is_empty() || is_coinbase {
            zip244::transparent_digest(&prevouts, &sequences, &self.outputs)
        } else {
            self.zip244_transparent_sig_digest(&prevouts, &sequences, input_index, hash_type)?
        };

        Ok(zip244::root_digest(
            self.consensus_branch_id,
            &header,
            &transparent,
            &zip244::sapling_digest(&self.sapling_v5),
            &zip244::orchard_digest(&self.orchard),
        ))
    }

    /// ZIP 244 S.2: the transparent signature digest of a transaction that has transparent inputs.
    fn zip244_transparent_sig_digest(
        &self,
        prevouts: &[OutPoint],
        sequences: &[u32],
        input_index: Option<usize>,
        hash_type: u32,
    ) -> Result<H256, SignatureHashError> {
        // S.2a: a transparent input signs one of six hash types; a shielded signature is SIGHASH_ALL.
        let hash_type = match input_index {
            Some(_) => hash_type,
            None => 0x01,
        };
        if !matches!(hash_type, 0x01 | 0x02 | 0x03 | 0x81 | 0x82 | 0x83) {
            return Err(SignatureHashError::UndefinedHashType { hash_type });
        }
        let anyone_can_pay = hash_type & 0x80 != 0;
        let base = hash_type & 0x1f;
        if let Some(index) = input_index {
            if base == 0x03 && index >= self.outputs.len() {
                return Err(SignatureHashError::SingleWithoutOutput { input_index: index });
            }
        }

        // The scriptPubKey of every spent output must be known, also under ANYONECANPAY.
        let mut spent_scripts = Vec::with_capacity(self.inputs.len());
        for (n, input) in self.inputs.iter().enumerate() {
            match &input.script_pubkey {
                Some(script) => spent_scripts.push(script.to_bytes()),
                None => return Err(SignatureHashError::MissingSpentScriptPubkey { input_index: n }),
            }
        }

        // S.2b, S.2e: outpoints and sequences, or nothing under ANYONECANPAY.
        let (prevouts_sig, sequence_sig) = if anyone_can_pay {
            (zip244::prevouts_digest(&[]), zip244::sequence_digest(&[]))
        } else {
            (zip244::prevouts_digest(prevouts), zip244::sequence_digest(sequences))
        };

        // S.2c, S.2d: the amounts and the scriptPubKeys (with their length prefixes) of all inputs.
        let mut amounts = Stream::default();
        let mut scripts = Stream::default();
        if !anyone_can_pay {
            for (input, script) in self.inputs.iter().zip(&spent_scripts) {
                amounts.append(&input.amount);
                scripts.append(script);
            }
        }
        let amounts_sig = blake2b_personal(&amounts.out(), PERS_ZIP244_AMOUNTS);
        let scripts_sig = blake2b_personal(&scripts.out(), PERS_ZIP244_SCRIPTS);

        // S.2f: all outputs, only the one at the input's index, or none.
        let outputs_sig = match (base, input_index) {
            (0x01, _) => zip244::outputs_digest(&self.outputs),
            (0x03, Some(index)) => zip244::outputs_digest(&self.outputs[index..=index]),
            _ => zip244::outputs_digest(&[]),
        };

        // S.2g: the input being signed (outpoint, amount, scriptPubKey, sequence); nothing for a
        // shielded signature.
        let mut txin = Stream::default();
        if let Some(index) = input_index {
            let input = &self.inputs[index];
            txin.append(&input.previous_output)
                .append(&input.amount)
                .append(&spent_scripts[index])
                .append(&input.sequence);
        }
        let txin_sig = blake2b_personal(&txin.out(), PERS_ZIP244_TXIN);

        let mut s = Stream::default();
        s.append(&(hash_type as u8))
            .append(&prevouts_sig)
            .append(&amounts_sig)
            .append(&scripts_sig)
            .append(&sequence_sig)
            .append(&outputs_sig)
            .append(&txin_sig);
        Ok(blake2b_personal(&s.out(), PERS_ZIP244_TRANSPARENT))
    }
}

/// Digest of a `SIGHASH_SINGLE` input whose index has no output. Ordinarily the bare constant 1;
/// with a non-zero suffix the double SHA-256 of the 32-byte little-endian 1, the 4-byte sighash
/// type and the 4-byte suffix (CRD ch.61 R61.2.3).
fn single_out_of_range_digest(sighashtype: u32, suffix: u32) -> H256 {
    let one: H256 = 1u8.into();
    if suffix == 0 {
        return one;
    }
    let mut s = Stream::default();
    s.append(&one).append(&sighashtype).append(&suffix);
    // The double SHA-256 is deliberate (R61.2.3), as for every other digest here.
    dhash256(&s.out())
}

// --- BIP-143 sub-hashes -------------------------------------------

fn hash_prevouts(sh: Sighash, inputs: &[UnsignedTransactionInput]) -> H256 {
    if sh.anyone_can_pay {
        return 0u8.into();
    }
    let mut s = Stream::default();
    for i in inputs {
        s.append(&i.previous_output);
    }
    dhash256(&s.out())
}

fn hash_sequence(sh: Sighash, inputs: &[UnsignedTransactionInput]) -> H256 {
    if sh.anyone_can_pay || sh.base != SighashBase::All {
        return 0u8.into();
    }
    let mut s = Stream::default();
    for i in inputs {
        s.append(&i.sequence);
    }
    dhash256(&s.out())
}

fn hash_outputs(sh: Sighash, input_index: usize, outputs: &[TransactionOutput]) -> H256 {
    match sh.base {
        SighashBase::All => {
            let mut s = Stream::default();
            for o in outputs {
                s.append(o);
            }
            dhash256(&s.out())
        },
        SighashBase::Single if input_index < outputs.len() => {
            let mut s = Stream::default();
            s.append(&outputs[input_index]);
            dhash256(&s.out())
        },
        _ => 0u8.into(),
    }
}

/// Radiant output-summaries digest (R58.3.2): double-SHA256 over a 76-byte summary per output in
/// scope, or 32 zero bytes when the base type selects none. Only outputs in scope are walked, so
/// only they can fail; the error names the lowest-indexed output that does (R58.3.3).
fn hash_output_summaries(
    sh: Sighash,
    input_index: usize,
    outputs: &[TransactionOutput],
) -> Result<H256, SignatureHashError> {
    let mut s = Stream::default();
    match sh.base {
        SighashBase::All => {
            for (index, o) in outputs.iter().enumerate() {
                append_output_summary(&mut s, o, index)?;
            }
        },
        SighashBase::Single if input_index < outputs.len() => {
            append_output_summary(&mut s, &outputs[input_index], input_index)?
        },
        _ => return Ok(0u8.into()),
    }
    Ok(dhash256(&s.out()))
}

fn append_output_summary(
    s: &mut Stream,
    output: &TransactionOutput,
    output_index: usize,
) -> Result<(), SignatureHashError> {
    let refs = extract_push_refs(&output.script_pubkey, output_index)?;
    s.append(&output.value).append(&dhash256(&output.script_pubkey));
    // The count is the number of distinct references; a script cannot hold 2^32 of them, and the
    // width is the 4-byte field of the summary layout.
    s.append(&(refs.len() as u32));
    if refs.is_empty() {
        // Not dsha256 of the empty string (R58.3.3).
        s.append(&H256::default());
    } else {
        let mut concatenated = Vec::with_capacity(refs.len() * REF_LEN);
        for r in &refs {
            concatenated.extend_from_slice(r);
        }
        s.append(&dhash256(&concatenated));
    }
    Ok(())
}

const REF_LEN: usize = 36;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_PUSHINPUTREF: u8 = 0xd0;
const OP_REQUIREINPUTREF: u8 = 0xd1;
const OP_DISALLOWPUSHINPUTREF: u8 = 0xd2;
const OP_DISALLOWPUSHINPUTREFSIBLING: u8 = 0xd3;
const OP_PUSHINPUTREFSINGLETON: u8 = 0xd8;
const OP_STATESEPARATOR: u8 = 0xbd;
const OP_RETURN: u8 = 0x6a;

/// Distinct references pushed by a script, ascending by their 36 bytes (R58.3.3). Only
/// `OP_PUSHINPUTREF` and `OP_PUSHINPUTREFSINGLETON` contribute. The walk is fatal, not tolerant:
/// it returns the error of the first of the four cases of R58.3.3 that it meets in byte order,
/// naming `output_index`. A conflict between a disallowed and a pushed reference is met at the
/// second of the two operations.
fn extract_push_refs(script: &[u8], output_index: usize) -> Result<BTreeSet<[u8; REF_LEN]>, SignatureHashError> {
    let undecodable = || SignatureHashError::UndecodableOutputScript { output_index };
    let mut refs = BTreeSet::new();
    let mut disallowed = BTreeSet::new();
    let mut seen_return = false;
    let mut seen_separator = false;
    let mut pc = 0usize;
    while let Some(&op) = script.get(pc) {
        pc += 1;
        let (header, data_len) = match op {
            0x01..=0x4b => (0, Some(usize::from(op))),
            OP_PUSHDATA1 => (1, read_le_len(script, pc, 1)),
            OP_PUSHDATA2 => (2, read_le_len(script, pc, 2)),
            OP_PUSHDATA4 => (4, read_le_len(script, pc, 4)),
            OP_PUSHINPUTREF
            | OP_REQUIREINPUTREF
            | OP_DISALLOWPUSHINPUTREF
            | OP_DISALLOWPUSHINPUTREFSIBLING
            | OP_PUSHINPUTREFSINGLETON => (0, Some(REF_LEN)),
            _ => (0, Some(0)),
        };
        let operand = data_len
            .and_then(|len| pc.checked_add(header)?.checked_add(len).map(|end| (pc + header, end)))
            .and_then(|(start, end)| script.get(start..end).map(|bytes| (end, bytes)));
        let Some((end, bytes)) = operand else {
            return Err(undecodable());
        };
        match op {
            OP_PUSHINPUTREF | OP_PUSHINPUTREFSINGLETON => {
                let r = <[u8; REF_LEN]>::try_from(bytes).map_err(|_| undecodable())?;
                if disallowed.contains(&r) {
                    return Err(SignatureHashError::DisallowedReferenceAlsoPushed { output_index });
                }
                refs.insert(r);
            },
            OP_DISALLOWPUSHINPUTREF => {
                let r = <[u8; REF_LEN]>::try_from(bytes).map_err(|_| undecodable())?;
                if refs.contains(&r) {
                    return Err(SignatureHashError::DisallowedReferenceAlsoPushed { output_index });
                }
                disallowed.insert(r);
            },
            OP_STATESEPARATOR => {
                if seen_separator {
                    return Err(SignatureHashError::MultipleStateSeparators { output_index });
                }
                if seen_return {
                    return Err(SignatureHashError::ReturnBeforeStateSeparator { output_index });
                }
                seen_separator = true;
            },
            OP_RETURN => seen_return = true,
            _ => (),
        }
        pc = end;
    }
    Ok(refs)
}

/// Little-endian length of `width` bytes at `pos`; `None` when it is cut off or does not fit `usize`.
fn read_le_len(script: &[u8], pos: usize, width: usize) -> Option<usize> {
    let bytes = script.get(pos..pos.checked_add(width)?)?;
    let mut value = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        value |= u64::from(*b) << (8 * i);
    }
    usize::try_from(value).ok()
}

fn blake2b_personal(input: &[u8], personal: &[u8]) -> H256 {
    let bytes = Blake2b::new()
        .hash_length(32)
        .personal(personal)
        .to_state()
        .update(input)
        .finalize();
    H256::from(bytes.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{blake2b_personal, Sighash, SighashBase, SignatureVersion, SignerHashAlgo, TransactionInputSigner,
                UnsignedTransactionInput};
    use crate::bytes::Bytes;
    use crate::hash::{H160, H256};
    use crate::script::Script;
    use chain::{OutPoint, Transaction, TransactionOutput};
    use keys::{Address, AddressHashEnum, Private};

    // Reference vectors lifted from public Bitcoin docs:
    //   * http://www.righto.com/2014/02/bitcoins-hard-way-using-raw-bitcoin.html
    //   * https://github.com/zcash/zips/blob/master/zip-0243.rst (Sapling test vectors)

    #[test]
    fn legacy_sighash_matches_bitcoin_reference() {
        let _priv: Private = "5HusYj2b2x4nroApgfvaSfKYZhRbKFH41bVyPooymbC6KfgSXdD".into();
        let prev_tx = H256::from_reversed_str("81b4c832d70cb56ff957589752eb4125a4cab78a25a8fc52d6a09e5bd4404d48");
        let to: Address = "1KKKK6N21XKo48zWKuQKXdvSsCf95ibHFa".into();
        let prev_script_pubkey: Script = "76a914df3bd30160e6c6145baaf2c88a8844c13a00d1d588ac".into();
        let cur_output: Bytes = "76a914c8e90996c7c6080ee06284600c684ed904d14c5c88ac".into();
        let value = 91_234u64;
        let want: H256 = "5fda68729a6312e17e641e9a49fac2a4a6a680126610af573caab270d232f850".into();

        let mut to_hash = H160::default();
        if let AddressHashEnum::AddressHash(h) = to.hash {
            to_hash = h;
        }
        assert_eq!(&cur_output[3..23], &*to_hash);

        let signer = TransactionInputSigner {
            version: 1,
            n_time: None,
            posv_time: None,
            overwintered: false,
            version_group_id: 0,
            consensus_branch_id: 0,
            expiry_height: 0,
            value_balance: 0,
            lock_time: 0,
            inputs: vec![UnsignedTransactionInput {
                sequence: 0xffff_ffff,
                previous_output: OutPoint {
                    index: 0,
                    hash: prev_tx,
                },
                amount: 0,
                witness: vec![Vec::new()],
                script_pubkey: None,
            }],
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: cur_output,
            }],
            join_splits: vec![],
            shielded_spends: vec![],
            shielded_outputs: vec![],
            sapling_v5: Default::default(),
            orchard: Default::default(),
            zcash: false,
            str_d_zeel: None,
            hash_algo: SignerHashAlgo::DSHA256,
            sighash_suffix: 0,
            read_by_library: false,
        };
        let got = signer
            .signature_hash(
                0,
                0,
                &prev_script_pubkey,
                SignatureVersion::Base,
                SighashBase::All.into(),
            )
            .expect("signature hash");
        assert_eq!(got, want);
    }

    #[test]
    fn sighash_flag_validation() {
        for (v, raw, ok) in [
            (SignatureVersion::Base, 0xFFFF_FF82, false),
            (SignatureVersion::Base, 0x0000_0182, false),
            (SignatureVersion::Base, 0x0000_0080, false),
            (SignatureVersion::Base, 0x0000_0001, true),
            (SignatureVersion::Base, 0x0000_0082, true),
            (SignatureVersion::Base, 0x0000_0003, true),
            (SignatureVersion::ForkId, 0xFFFF_FFC2, false),
            (SignatureVersion::ForkId, 0x0000_01C2, false),
            (SignatureVersion::ForkId, 0x0000_0081, true),
            (SignatureVersion::ForkId, 0x0000_00C2, true),
            (SignatureVersion::ForkId, 0x0000_0043, true),
        ] {
            assert_eq!(Sighash::is_defined(v, raw), ok, "v={:?} raw=0x{:08x}", v, raw);
        }
    }

    #[test]
    fn blake2b_personal_zip243_anchor() {
        let h = blake2b_personal(b"", b"ZcashPrevoutHash");
        assert_eq!(
            H256::from("d53a633bbecf82fe9e9484d8a0e727c73bb9e68c96e72dec30144f6a84afa136"),
            h
        );
    }

    #[test]
    fn sapling_sighash_zip243_vector_1() {
        let tx: Transaction = "0400008085202f8901a8c685478265f4c14dada651969c45a65e1aeb8cd6791f2f5bb6a1d9952104d9010000006b483045022100a61e5d557568c2ddc1d9b03a7173c6ce7c996c4daecab007ac8f34bee01e6b9702204d38fdc0bcf2728a69fde78462a10fb45a9baa27873e6a5fc45fb5c76764202a01210365ffea3efa3908918a8b8627724af852fc9b86d7375b103ab0543cf418bcaa7ffeffffff02005a6202000000001976a9148132712c3ff19f3a151234616777420a6d7ef22688ac8b959800000000001976a9145453e4698f02a38abdaa521cd1ff2dee6fac187188ac29b0040048b004000000000000000000000000".into();
        let mut signer = TransactionInputSigner::from_transaction(tx, 0);
        signer.inputs[0].amount = 50_000_000;
        signer.consensus_branch_id = 0x76b8_09bb;

        let sh = Sighash::from_u32(SignatureVersion::Base, 1);
        let got = signer
            .signature_hash_overwintered(
                0,
                &Script::from("1976a914507173527b4c3318a2aecd793bf1cfed705950cf88ac"),
                1,
                sh,
            )
            .unwrap();
        assert_eq!(
            H256::from("f27411aa9bd02879181c763a80bdb6f9ea9158f0de71757e7e12ed17760ebe3f"),
            got
        );
    }

    #[test]
    fn sapling_sighash_dispatch_via_signature_hash() {
        let tx: Transaction = "0400008085202f89012c07a03638d9cf4d2cc837784b3b06aa9a5c8b819f7cb0d373bf711108f4c0f2010000006b483045022100fceec7ffa2686377fa2e13d43aa1d8836c3b5ace5292dd2f65a75befec2660bd02205dc000c13a89975bf3fe85aa9c891fcdea6eb25bd5459ad204fe2946d22e49c3012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff0240420f00000000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac7c288800000000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac00000000000000000000000000000000000000".into();
        let mut signer = TransactionInputSigner::from_transaction(tx, 0);
        signer.inputs[0].amount = 9_924_260;
        signer.consensus_branch_id = 0x76b8_09bb;
        let got = signer
            .signature_hash(
                0,
                0,
                &Script::from("76a91405aab5342166f8594baf17a7d9bef5d56744332788ac"),
                SignatureVersion::Base,
                1,
            )
            .expect("signature hash");
        assert_eq!(
            H256::from("047da0d9932545770fc570122c4451b53fadad219650008e5026162e957a46f9"),
            got
        );
    }
}

#[cfg(test)]
mod rxd_tests {
    use super::{append_output_summary, extract_push_refs, hash_output_summaries, hash_outputs, hash_prevouts,
                hash_sequence, Sighash, SignatureHashError, SignatureVersion, TransactionInputSigner};
    use crate::bytes::Bytes;
    use crate::hash::H256;
    use crate::script::Script;
    use chain::{Transaction, TransactionOutput};
    use crypto::dhash256;
    use keys::{Public, Signature};
    use serialization::Stream;

    // Provenance of the two vectors below: Radiant mainnet transactions the network accepted, fetched
    // 2026-10-25 over the Electrum protocol from electrumx.radiant4people.com:50012. They are
    // public-network artefacts (CRD ch.01 R6). Transaction 10fa6331... is in block 475700 (two P2PKH
    // inputs, outputs push no reference); e9da468d... is in block 475790 (outputs push references in
    // non-ascending script order, with reference opcode bytes hidden inside PUSHDATA1 payloads).
    // The expected digests were computed by an independent hand recomputation from CRD ch.58 and
    // each input's own signature was checked against them.
    const TX1_ID: &str = "10fa6331635fadede304b279cc3f823a65f54a2f592e9c157d7fea6229232521";
    const TX1: &str = "0200000002b0150c136eb6286b0187dc55149b8e6ff26e61af26edbd47caff2e80b965848e010000006a4730440220681d0dabcf9aa083498008cebdcf926d546b56f6c5e676cd3034b9d12452b9a5022038fee529a1d781341b4bec1819ce1e067917c7a3ad2d7bb67454efef96bfdfab412102f1997e7a56d2834d89cf697dd5eb12d228ae3d5a17fdb1c6bcd900b10b5667f4feffffff422f344c8333e920065ced52aea84cd694207f1f6402e8389548c780117a42d9000000006a4730440220266d67624ebb35211961782cb09635f7438bf8a7d616758dc80b4a28093f062402201d16a23728fc67a22ed1c4958bf677281eb1aec93273a01fc526983c62bafd624121021968e5df52efdca3d8ec45c0b838dc132786e89a4c38850ed959f7bf64abc2d6feffffff0270c98900000000001976a91462bcbeed7ef54873c1cefd70fd98af889a020f1288ac8066ab13000000001976a91414514f1c96e1f7c613eec0a49867b029b32fc74f88ac33420700";
    const TX2_ID: &str = "e9da468db4109e5bc3d99edeb82b73d6547642906f37612675095e1b22b9a0fc";
    const TX2: &str = "010000000274a8bfddb4354218bd46e2640f2c5982125fc7525dd256b03b2aa80b40ff07b6000000004c08e2f9b67a00000000204ef39d426cdf48cb61667696d6f28b7c119f5df6c3b5a93cbee21c6ede1b858e201c4df8b93c52c246f6882b7846f16806ff945d5b1f3a7bd74d017ac23179890900ffffffff74a8bfddb4354218bd46e2640f2c5982125fc7525dd256b03b2aa80b40ff07b6030000006b4830450221008e14e1be55fa5d35bb97510e6ae7c83197343026aadc0dbe01705f1ee654efce02202b6fe57a6823e1ce6c002bf80e4ae506a4ecae9ce8b6ed3013453293ba66465f4121022a85db076c6f842c0d054787a459fa9d69441f454bb536ff386287836ad7bc70ffffffff040100000000000000fd5c0203628000d825a683246cf86b74c3ec2336b7c55ce57e0b082d4cc73561dfda2b979db49ebf01000000d025a683246cf86b74c3ec2336b7c55ce57e0b082d4cc73561dfda2b979db49ebf000000000350340301645152013c041b6edd6a08f8ffffffffffff0fbdc0c859797ea85d795d797ea87e5e7a7eeebc01147f77587f040000000088817600a26951797ca269c5527994537994011e967654a06375546876548f9f6375548f687600a0637600a0638c7c7608ffffffffffffff3fa0637508ffffffffffffff7f678d687c687600a0638c7c7608ffffffffffffff3fa0637508ffffffffffffff7f678d687c687600a0638c7c7608ffffffffffffff3fa0637508ffffffffffffff7f678d687c687600a0638c7c7608ffffffffffffff3fa0637508ffffffffffffff7f678d687c68756776009f638f7600a0638c7c8e7c687600a0638c7c8e7c687600a0638c7c8e7c687600a0638c7c8e7c68756775686876519f637551686b75757575577ae500a069567ae600a06901d053797e0cdec0e9aa76e378e4a269e69d7eaa76e47b9d547a818b76537a9c537ade789181547ae6939d636c755279cd01d853797e016a7e886778de519d7676009c63750100677660a163015093518067827c7e68684c54d825a683246cf86b74c3ec2336b7c55ce57e0b082d4cc73561dfda2b979db49ebf01000000d025a683246cf86b74c3ec2336b7c55ce57e0b082d4cc73561dfda2b979db49ebf000000000350340301645152013c7ec55480547c7e7e6c76009c63750100677660a163015093518067827c7e68687e5379ec78885379eac0e9885379cc519d75686d755164000000000000004b76a914ff606b3e464c18478976f141057249e24c51055a88acbdd025a683246cf86b74c3ec2336b7c55ce57e0b082d4cc73561dfda2b979db49ebf00000000dec0e9aa76e378e4a269e69d0000000000000000086a036d7367020035c4e4ac85150000001976a9147a3e2126ae59d36dfb0650b06f53484cac95e3c888ac1b6edd6a";

    struct RxdInput {
        index: usize,
        prev_script: &'static str,
        value: u64,
        digest: &'static str,
    }

    const TX1_INPUTS: &[RxdInput] = &[
        RxdInput {
            index: 0,
            prev_script: "76a9142d9b8aee74718e1c2093516291f38758e410e57d88ac",
            value: 284000000,
            digest: "10299a1f5c52f50fdd24d63d2f489ced66d62392c3a6a7521e72e46eb36f9e70",
        },
        RxdInput {
            index: 1,
            prev_script: "76a914d7bd0bb458d1b05e7c9313bd78beeb406bb9097d88ac",
            value: 58750000,
            digest: "c75df96bf6805c18497d0d59d2e4cba458ac9cc41941db160e60e33530df0bdb",
        },
    ];
    const TX2_INPUTS: &[RxdInput] = &[RxdInput {
        index: 1,
        prev_script: "76a9147a3e2126ae59d36dfb0650b06f53484cac95e3c888ac",
        value: 92447776300,
        digest: "0a49d668be3371153f289706073caeed9245a6d10fefb6c4a247245eb937beb6",
    }];

    fn signer_of(tx_hex: &'static str) -> (Transaction, TransactionInputSigner) {
        let tx: Transaction = tx_hex.into();
        let signer = TransactionInputSigner::from_transaction(tx.clone(), 0);
        (tx, signer)
    }

    fn bytes_of(hex: &'static str) -> Vec<u8> { Bytes::from(hex).to_vec() }

    /// `[len][signature || sighash type][len][pubkey]` from a P2PKH scriptSig.
    fn sig_and_pubkey(script_sig: &[u8]) -> (Signature, Public) {
        let sig_len = script_sig[0] as usize;
        let sig = &script_sig[1..1 + sig_len];
        let pk_len = script_sig[1 + sig_len] as usize;
        let pk = &script_sig[2 + sig_len..2 + sig_len + pk_len];
        assert_eq!(script_sig.len(), 2 + sig_len + pk_len);
        assert_eq!(sig[sig_len - 1], 0x41);
        (Signature::from(&sig[..sig_len - 1]), Public::from_slice(pk).unwrap())
    }

    fn verifies(tx: &Transaction, index: usize, digest: &H256) -> bool {
        let (sig, pk) = sig_and_pubkey(&tx.inputs[index].script_sig);
        pk.verify(digest, &sig).unwrap()
    }

    fn check_vectors(tx_hex: &'static str, inputs: &[RxdInput]) {
        let (tx, signer) = signer_of(tx_hex);
        for i in inputs {
            let digest = signer
                .signature_hash(
                    i.index,
                    i.value,
                    &Script::from(i.prev_script),
                    SignatureVersion::ForkIdRxd,
                    0x41,
                )
                .expect("signature hash");
            assert_eq!(&digest[..], &bytes_of(i.digest)[..], "input {}", i.index);
            assert!(verifies(&tx, i.index, &digest), "input {} signature", i.index);
        }
    }

    #[test]
    fn t3_mainnet_vector_zero_reference_outputs() { check_vectors(TX1, TX1_INPUTS); }

    #[test]
    fn t3_mainnet_vector_reference_bearing_outputs() { check_vectors(TX2, TX2_INPUTS); }

    /// Preimage with the output-summaries field placed by `place`: before the outputs digest (the
    /// dialect), after the lock time, or omitted (the plain fork-id BIP-143 form).
    fn preimage_digest(signer: &TransactionInputSigner, i: &RxdInput, place: Option<bool>) -> H256 {
        let sh = Sighash::from_u32(SignatureVersion::ForkIdRxd, 0x41);
        let inp = &signer.inputs[i.index];
        // Only appended when the field is placed, so a transaction a Radiant walk would refuse can
        // still be hashed in the plain form.
        let summaries = if place.is_some() {
            hash_output_summaries(sh, i.index, &signer.outputs).expect("output summaries")
        } else {
            H256::default()
        };
        let mut s = Stream::default();
        s.append(&signer.version)
            .append(&hash_prevouts(sh, &signer.inputs))
            .append(&hash_sequence(sh, &signer.inputs))
            .append(&inp.previous_output)
            .append_list(&Script::from(i.prev_script))
            .append(&i.value)
            .append(&inp.sequence);
        if place == Some(true) {
            s.append(&summaries);
        }
        s.append(&hash_outputs(sh, i.index, &signer.outputs))
            .append(&signer.lock_time);
        if place == Some(false) {
            s.append(&summaries);
        }
        s.append(&0x41u32);
        dhash256(&s.out())
    }

    #[test]
    fn t4_field_8_position_matters() {
        for (tx_hex, inputs) in [(TX1, TX1_INPUTS), (TX2, TX2_INPUTS)] {
            let (tx, signer) = signer_of(tx_hex);
            for i in inputs {
                // The hand-built preimage with field 8 in place reproduces the vector (so the helper is sound).
                let right = preimage_digest(&signer, i, Some(true));
                assert_eq!(&right[..], &bytes_of(i.digest)[..]);
                assert!(verifies(&tx, i.index, &right));
                let after_lock_time = preimage_digest(&signer, i, Some(false));
                assert_ne!(after_lock_time, right);
                assert!(
                    !verifies(&tx, i.index, &after_lock_time),
                    "field 8 after lock time must not verify"
                );
                let omitted = preimage_digest(&signer, i, None);
                assert_ne!(omitted, right);
                assert!(!verifies(&tx, i.index, &omitted), "no field 8 must not verify");
                // ... and the omitted form is exactly the existing fork-id result.
                let fork_id = signer
                    .signature_hash(
                        i.index,
                        i.value,
                        &Script::from(i.prev_script),
                        SignatureVersion::ForkId,
                        0x41,
                    )
                    .expect("signature hash");
                assert_eq!(fork_id, omitted);
            }
        }
    }

    #[test]
    fn t2_gate_routing_and_strict_encoding() {
        let (_, signer) = signer_of(TX1);
        let i = &TX1_INPUTS[0];
        let script = Script::from(i.prev_script);
        let digest = |v, raw| {
            signer
                .signature_hash(i.index, i.value, &script, v, raw)
                .expect("signature hash")
        };
        // Bit 0x40 set: the Radiant dialect, which differs from the plain fork-id digest.
        assert_eq!(&digest(SignatureVersion::ForkIdRxd, 0x41)[..], &bytes_of(i.digest)[..]);
        assert_ne!(
            digest(SignatureVersion::ForkIdRxd, 0x41),
            digest(SignatureVersion::ForkId, 0x41)
        );
        // Bit clear: both fork-id values fall back to the base algorithm.
        assert_eq!(
            digest(SignatureVersion::ForkIdRxd, 0x01),
            digest(SignatureVersion::Base, 0x01)
        );
        assert_eq!(
            digest(SignatureVersion::ForkIdRxd, 0x01),
            digest(SignatureVersion::ForkId, 0x01)
        );

        for raw in [0x41u32, 0x43, 0x81, 0xC2, 0x01, 0x02, 0x03, 0xC3] {
            assert!(Sighash::is_defined(SignatureVersion::ForkIdRxd, raw), "0x{raw:x}");
        }
        for raw in [
            0x00u32,
            0x04,
            0x1F | 0x40,
            0x0000_0141,
            0x0000_01C2,
            0xFFFF_FFC2,
            0x40,
            0x80,
            0xC0,
        ] {
            assert!(!Sighash::is_defined(SignatureVersion::ForkIdRxd, raw), "0x{raw:x}");
        }
        assert!(Sighash::from_u32(SignatureVersion::ForkIdRxd, 0x41).fork_id);
        assert!(!Sighash::from_u32(SignatureVersion::ForkIdRxd, 0x01).fork_id);
        assert!(!Sighash::from_u32(SignatureVersion::WitnessV0, 0x41).fork_id);
    }

    #[test]
    fn t5_zero_reference_summary() {
        let script = bytes_of("76a91462bcbeed7ef54873c1cefd70fd98af889a020f1288ac");
        let output = TransactionOutput {
            value: 0x0102_0304_0506_0708,
            script_pubkey: Bytes::from(script.clone()),
        };
        let mut s = Stream::default();
        append_output_summary(&mut s, &output, 0).expect("output summary");
        let got = s.out().to_vec();
        assert_eq!(got.len(), 76);
        let mut want = 0x0102_0304_0506_0708u64.to_le_bytes().to_vec();
        want.extend_from_slice(&dhash256(&script)[..]);
        want.extend_from_slice(&0u32.to_le_bytes());
        want.extend_from_slice(&[0u8; 32]);
        assert_eq!(got, want);
        assert_ne!(&got[44..], &dhash256(b"")[..]);
    }

    // T6 is synthetic: no on-chain vector exercises duplicate references or the skipped opcodes
    // 0xd1-0xd3 (the mainnet vector covers ordering and embedded opcode bytes only).
    fn push36(op: u8, fill: u8) -> Vec<u8> {
        let mut v = vec![op];
        v.extend_from_slice(&[fill; 36]);
        v
    }

    #[test]
    fn t6_reference_extraction() {
        let mut script = Vec::new();
        script.extend(push36(0xd8, 0x30)); // singleton
        script.extend(push36(0xd0, 0x10));
        script.extend(push36(0xd1, 0x01)); // require: skipped
        script.extend(push36(0xd2, 0x02)); // disallow push: skipped
        script.extend(push36(0xd3, 0x03)); // disallow sibling: skipped
        script.extend(push36(0xd0, 0x20));
        script.extend(push36(0xd0, 0x10)); // duplicate of an earlier reference
                                           // Direct data push whose payload looks like a reference push.
        script.push(37);
        script.extend(push36(0xd0, 0x05));
        // PUSHDATA1 payload with the same shape.
        script.extend([0x4c, 37]);
        script.extend(push36(0xd8, 0x06));
        script.extend([0x76, 0xa9, 0x88, 0xac]);

        let refs: Vec<_> = extract_push_refs(&script, 0)
            .expect("valid script")
            .into_iter()
            .collect();
        assert_eq!(refs, vec![[0x10u8; 36], [0x20u8; 36], [0x30u8; 36]]);

        // The truncation clause is inverted by D5: see `rxd_d5_truncated_output_script_is_undecodable`.
        assert!(extract_push_refs(&[], 0).expect("empty script").is_empty());
    }

    // D5 (CRD ch.58 R58.3.3): the four fatal cases. All scripts are synthetic.
    fn with_output_script(signer: &TransactionInputSigner, index: usize, script: Vec<u8>) -> TransactionInputSigner {
        let mut signer = signer.clone();
        signer.outputs[index].script_pubkey = Bytes::from(script);
        signer
    }

    fn rxd_hash(signer: &TransactionInputSigner, input: &RxdInput, raw: u32) -> Result<H256, SignatureHashError> {
        signer.signature_hash(
            input.index,
            input.value,
            &Script::from(input.prev_script),
            SignatureVersion::ForkIdRxd,
            raw,
        )
    }

    #[test]
    fn rxd_d5_truncated_output_script_is_undecodable() {
        let (_, signer) = signer_of(TX1);
        let mut cut_after_reference = push36(0xd0, 0x10);
        cut_after_reference.extend(push36(0xd0, 0x40)[..20].to_vec());
        let truncated: Vec<Vec<u8>> = vec![
            vec![0x05, 0x01],                         // direct push runs past the end
            vec![0x4c],                               // PUSHDATA1 without its length byte
            vec![0x4c, 0x02, 0xaa],                   // PUSHDATA1 payload cut short
            vec![0x4d, 0x01],                         // PUSHDATA2 length cut off
            vec![0x4e, 0xff, 0xff, 0xff, 0xff, 0xaa], // PUSHDATA4 length that cannot fit
            push36(0xd0, 0x50)[..36].to_vec(),        // reference opcode with 35 bytes behind it
            push36(0xd1, 0x50)[..1].to_vec(),         // a skipped reference opcode needs 36 bytes too
            cut_after_reference,                      // references seen before the cut do not help
        ];
        for script in truncated {
            let bad = with_output_script(&signer, 1, script.clone());
            let err = rxd_hash(&bad, &TX1_INPUTS[0], 0x41).expect_err("truncated script");
            assert_eq!(err, SignatureHashError::UndecodableOutputScript { output_index: 1 });
            assert_eq!(err.to_string(), "output 1: the script cannot be decoded");
            assert_eq!(
                extract_push_refs(&script, 5),
                Err(SignatureHashError::UndecodableOutputScript { output_index: 5 })
            );
        }
    }

    #[test]
    fn rxd_d5_disallowed_reference_that_is_also_pushed_is_fatal() {
        for (first, second) in [(0xd2u8, 0xd0u8), (0xd0, 0xd2), (0xd2, 0xd8), (0xd8, 0xd2)] {
            let mut script = push36(first, 0x11);
            script.extend([0x76, 0xa9]);
            script.extend(push36(second, 0x11));
            let err = extract_push_refs(&script, 3).expect_err("conflict");
            assert_eq!(err, SignatureHashError::DisallowedReferenceAlsoPushed {
                output_index: 3
            });
            assert_eq!(
                err.to_string(),
                "output 3: a reference that the script disallows is also pushed by it"
            );
        }
        let (_, signer) = signer_of(TX1);
        let mut script = push36(0xd2, 0x11);
        script.extend(push36(0xd0, 0x11));
        let bad = with_output_script(&signer, 0, script);
        assert_eq!(
            rxd_hash(&bad, &TX1_INPUTS[0], 0x41),
            Err(SignatureHashError::DisallowedReferenceAlsoPushed { output_index: 0 })
        );
    }

    #[test]
    fn rxd_d5_more_than_one_state_separator_is_fatal() {
        for script in [vec![0xbd, 0xbd], vec![0xbd, 0x76, 0xa9, 0xbd], vec![
            0xbd, 0x02, 0xbd, 0xbd, 0xbd,
        ]] {
            assert_eq!(
                extract_push_refs(&script, 2),
                Err(SignatureHashError::MultipleStateSeparators { output_index: 2 })
            );
        }
        assert_eq!(
            SignatureHashError::MultipleStateSeparators { output_index: 2 }.to_string(),
            "output 2: the script has more than one state separator"
        );
        let (_, signer) = signer_of(TX1);
        let bad = with_output_script(&signer, 1, vec![0xbd, 0xbd]);
        assert_eq!(
            rxd_hash(&bad, &TX1_INPUTS[0], 0x41),
            Err(SignatureHashError::MultipleStateSeparators { output_index: 1 })
        );
    }

    #[test]
    fn rxd_d5_return_before_state_separator_is_fatal() {
        // The script `OP_RETURN ... OP_STATESEPARATOR`; the last has a second separator after the first.
        for script in [vec![0x6a, 0xbd], vec![0x6a, 0x01, 0xff, 0xbd], vec![0x6a, 0xbd, 0xbd]] {
            assert_eq!(
                extract_push_refs(&script, 4),
                Err(SignatureHashError::ReturnBeforeStateSeparator { output_index: 4 })
            );
        }
        assert_eq!(
            SignatureHashError::ReturnBeforeStateSeparator { output_index: 4 }.to_string(),
            "output 4: the script has OP_RETURN before a state separator"
        );
        let (_, signer) = signer_of(TX1);
        let bad = with_output_script(&signer, 0, vec![0x6a, 0xbd]);
        assert_eq!(
            rxd_hash(&bad, &TX1_INPUTS[0], 0x41),
            Err(SignatureHashError::ReturnBeforeStateSeparator { output_index: 0 })
        );
    }

    #[test]
    fn rxd_d5_valid_scripts_near_the_fatal_cases_are_accepted() {
        let a = [0x11u8; 36];
        let b = [0x22u8; 36];
        let mut disallow_a_push_b = push36(0xd2, 0x11);
        disallow_a_push_b.extend(push36(0xd0, 0x22));
        let mut push_b_disallow_a = push36(0xd8, 0x22);
        push_b_disallow_a.extend(push36(0xd2, 0x11));
        // The other reference opcodes that name a reference do not conflict with a push of it.
        let mut skipped_kinds = push36(0xd1, 0x11);
        skipped_kinds.extend(push36(0xd3, 0x11));
        skipped_kinds.extend(push36(0xd0, 0x11));
        let cases: Vec<(Vec<u8>, Vec<[u8; 36]>)> = vec![
            (vec![0xbd], vec![]),       // one separator
            (vec![0xbd, 0x6a], vec![]), // OP_RETURN after the separator
            (vec![0xbd, 0x6a, 0x02, 0xaa, 0xbb], vec![]),
            (vec![0x6a], vec![]),                   // OP_RETURN alone
            (vec![0x6a, 0x6a, 0x01, 0xff], vec![]), // two OP_RETURN, no separator
            (vec![0x02, 0x6a, 0xbd], vec![]),       // the bytes are push data, not opcodes
            (vec![0x4c, 0x02, 0xbd, 0xbd, 0x6a], vec![]),
            (disallow_a_push_b, vec![b]), // a different reference than the disallowed one
            (push_b_disallow_a, vec![b]),
            (skipped_kinds, vec![a]),
        ];
        for (script, want) in cases {
            let refs: Vec<_> = extract_push_refs(&script, 0)
                .expect("valid script")
                .into_iter()
                .collect();
            assert_eq!(refs, want, "script {:02x?}", script);
        }
        // ... and a transaction carrying such an output still has a digest.
        let (_, signer) = signer_of(TX1);
        let ok = with_output_script(&signer, 1, vec![0xbd, 0x6a]);
        assert!(rxd_hash(&ok, &TX1_INPUTS[0], 0x41).is_ok());
    }

    #[test]
    fn rxd_d5_first_case_in_byte_order_and_first_output_are_reported() {
        let mut conflict_then_truncation = push36(0xd0, 0x11);
        conflict_then_truncation.extend(push36(0xd2, 0x11));
        conflict_then_truncation.push(0x4c);
        for (script, want) in [
            (vec![0xbd, 0xbd, 0x4c], SignatureHashError::MultipleStateSeparators {
                output_index: 0,
            }),
            (vec![0x6a, 0xbd, 0xbd], SignatureHashError::ReturnBeforeStateSeparator {
                output_index: 0,
            }),
            (
                vec![0x4c, 0xff, 0xbd, 0xbd],
                SignatureHashError::UndecodableOutputScript { output_index: 0 },
            ),
            (
                conflict_then_truncation,
                SignatureHashError::DisallowedReferenceAlsoPushed { output_index: 0 },
            ),
        ] {
            assert_eq!(extract_push_refs(&script, 0), Err(want));
        }
        // Base all: the lowest-indexed offending output is named, whatever its case.
        let (_, signer) = signer_of(TX1);
        let both = with_output_script(&with_output_script(&signer, 1, vec![0xbd, 0xbd]), 0, vec![0x4c]);
        assert_eq!(
            rxd_hash(&both, &TX1_INPUTS[0], 0x41),
            Err(SignatureHashError::UndecodableOutputScript { output_index: 0 })
        );
        let second = with_output_script(&signer, 1, vec![0xbd, 0xbd]);
        assert_eq!(
            rxd_hash(&second, &TX1_INPUTS[0], 0x41),
            Err(SignatureHashError::MultipleStateSeparators { output_index: 1 })
        );
    }

    #[test]
    fn rxd_d5_outputs_out_of_scope_of_the_base_type_are_never_walked() {
        let (_, signer) = signer_of(TX1);
        assert_eq!(signer.outputs.len(), 2);
        let bad_both = with_output_script(&with_output_script(&signer, 0, vec![0x4c]), 1, vec![0x6a, 0xbd]);
        let bad_second = with_output_script(&signer, 1, vec![0x6a, 0xbd]);

        // Base none walks no output: no error, and the digest does not depend on the outputs at all.
        for raw in [0x42u32, 0xc2] {
            for input in TX1_INPUTS {
                let got = rxd_hash(&bad_both, input, raw).expect("base none");
                assert_eq!(got, rxd_hash(&signer, input, raw).expect("base none"));
            }
        }
        // Base single walks only the output at the input's index.
        let ok = rxd_hash(&bad_second, &TX1_INPUTS[0], 0x43).expect("output 0 is the only one in scope");
        assert_eq!(ok, rxd_hash(&signer, &TX1_INPUTS[0], 0x43).expect("single"));
        assert_eq!(
            rxd_hash(&bad_second, &TX1_INPUTS[1], 0x43),
            Err(SignatureHashError::ReturnBeforeStateSeparator { output_index: 1 })
        );
        assert_eq!(
            rxd_hash(&bad_both, &TX1_INPUTS[0], 0x43),
            Err(SignatureHashError::UndecodableOutputScript { output_index: 0 })
        );
        // Base single with no output at the input's index is the sentinel, with no walk and no error.
        let mut one_output = bad_both.clone();
        one_output.outputs.truncate(1);
        let sentinel: H256 = 1u8.into();
        assert_eq!(rxd_hash(&one_output, &TX1_INPUTS[1], 0x43), Ok(sentinel));
        // Base all walks every output.
        assert!(rxd_hash(&bad_second, &TX1_INPUTS[0], 0x41).is_err());
    }

    #[test]
    fn rxd_d5_other_dialects_hash_malformed_output_scripts_as_before() {
        let (_, signer) = signer_of(TX1);
        let i = &TX1_INPUTS[0];
        let script = Script::from(i.prev_script);
        for bad_script in [vec![0x4c], vec![0xbd, 0xbd], vec![0x6a, 0xbd]] {
            let bad = with_output_script(&with_output_script(&signer, 0, bad_script.clone()), 1, bad_script);
            let digest = |v, raw| {
                bad.signature_hash(i.index, i.value, &script, v, raw)
                    .expect("not Radiant")
            };
            // The fork-id form is the plain BIP-143 preimage, built here without field 8.
            let plain = preimage_digest(&bad, i, None);
            assert_eq!(digest(SignatureVersion::ForkId, 0x41), plain);
            assert_eq!(digest(SignatureVersion::WitnessV0, 0x41), plain);
            // The Radiant value without the fork-id bit is the base algorithm.
            assert_eq!(
                digest(SignatureVersion::ForkIdRxd, 0x01),
                digest(SignatureVersion::Base, 0x01)
            );
            assert_ne!(digest(SignatureVersion::Base, 0x01), plain);
            // The same digest as the transaction with well-formed outputs only where the outputs do not enter.
            assert_eq!(
                digest(SignatureVersion::ForkId, 0x42),
                signer
                    .signature_hash(i.index, i.value, &script, SignatureVersion::ForkId, 0x42)
                    .expect("not Radiant")
            );
        }
    }

    #[test]
    fn t7_degenerate_indices_yield_the_sentinel() {
        let (_, mut signer) = signer_of(TX2);
        let i = &TX2_INPUTS[0];
        let script = Script::from(i.prev_script);
        let sentinel: H256 = 1u8.into();
        for v in [SignatureVersion::ForkId, SignatureVersion::ForkIdRxd] {
            assert_eq!(
                signer
                    .signature_hash(7, i.value, &script, v, 0x41)
                    .expect("signature hash"),
                sentinel
            );
            let mut s = signer.clone();
            s.outputs.truncate(1);
            assert_eq!(
                s.signature_hash(i.index, i.value, &script, v, 0x43)
                    .expect("signature hash"),
                sentinel
            );
        }
        // Single with an in-range output index is not degenerate.
        assert_ne!(
            signer
                .signature_hash(0, i.value, &script, SignatureVersion::ForkIdRxd, 0x43)
                .expect("signature hash"),
            sentinel
        );
        signer.outputs.clear();
        assert_eq!(
            signer
                .signature_hash(0, i.value, &script, SignatureVersion::ForkIdRxd, 0x43)
                .expect("signature hash"),
            sentinel
        );
        assert_ne!(
            signer
                .signature_hash(0, i.value, &script, SignatureVersion::ForkIdRxd, 0x41)
                .expect("signature hash"),
            sentinel
        );
    }

    #[test]
    fn t8_transaction_hash_is_double_sha256() {
        for (raw, id) in [(TX1, TX1_ID), (TX2, TX2_ID)] {
            let tx: Transaction = raw.into();
            let serialized = bytes_of(raw);
            assert_eq!(tx.hash(), H256::from_reversed_str(id));
            assert_eq!(tx.hash(), dhash256(&serialized));
        }
    }
}

#[cfg(test)]
mod suffix_tests {
    use super::{SignatureVersion, TransactionInputSigner};
    use crate::hash::H256;
    use crate::script::Script;
    use chain::Transaction;
    use crypto::dhash256;
    use keys::{Public, Signature};

    // CRD ch.61 vectors. Provenance: public Bitcoin II mainnet chain data (CRD ch.01 R6); the
    // digests are the chapter's independent recomputation, and the signature of each transaction
    // was checked against them.
    const BC2_SUFFIX: u32 = 0x0132_4342;

    // T1: transaction 51f4c719...9e2d (height 63,161), input 0 spends output 0 of 298537c9...9adf.
    const T1_TX: &str = "02000000000101df9a1b78185400bdc1913c49cdc34efc5dffe25e8d764bec5110afffc93785290000000000fdffffff02d8d08e3100000000160014e304ff42ba9589959243c887be147c5bc47cd74372c99a3b0000000016001499fbb767396212563f9e77128db1b631cb8b0e940247304402201b7dc4092c3ad3eee587954b3c075c1ffe0cc68196b090e892d1b686c60d724902207c5f0aed3a963afd2f354e74b5ad17a78cb927e581534f2d8ad6a20ab1f527c90121037a546b1f10a5f957c25aad9126a0b12126c8fb76e9290e8aaff371e6ae580ed3b7f60000";
    const T1_AMOUNT: u64 = 1_831_443_160;
    const T1_SCRIPT_CODE: &str = "76a914b453f05463845d0b65b37fdabfeb690dd84f13f788ac";
    const T1_ORDINARY: &str = "442acbd928298e2fe85992269a1f13128f8a511004b91014925bb37795ca9259";
    const T1_SUFFIXED: &str = "5184d4521d634bb457f7c03b86a9ecb2bd215195d344c128f7085a39dc4dbe50";

    // T3: transaction 873a39fd...3a5f (block 59,500), input 0 spends output 1 of fffe1282...2ab8
    // (50 BC2, P2PKH).
    const T3_TX_HEX: &str = "0200000001b82a9e93358d16bd4f72fa7d20f93cc66e955ef762561520092632168212feff010000006a47304402206c0ff4447390e781fb6c7dc672e613c40ba5022b7eb8da879482037cbdb90bc102204cca745ac02220a00cf3155931632016cd83458d1f7a4de73d2b1d5dd717480f0121026322de337226f79b389060c4144eb88df269b578316919202bffbcf88eda2e3afdffffff0144f1052a01000000160014565aefe7f8efe6d0a28b7478804046cfe9b1bfcd6be80000";
    const T3_AMOUNT: u64 = 5_000_000_000;
    const T3_SCRIPT_CODE: &str = "76a914d7b5db7d8660300f994e346e293bf02db5f1441288ac";
    const T3_ORDINARY: &str = "3f028ee0539f39083a83e40e497dc58aae31ade92184ceb4dc12ea0ac0d9692c";
    const T3_SUFFIXED: &str = "ebbbb47f628fd0d218a931747d43d8e6725c39a25891ab81841629111595868a";

    fn t1_signer(suffix: u32) -> TransactionInputSigner {
        let tx: Transaction = T1_TX.into();
        let mut signer = TransactionInputSigner::from_transaction(tx, suffix);
        signer.inputs[0].amount = T1_AMOUNT;
        signer
    }

    fn t1_digest(suffix: u32, version: SignatureVersion, sighashtype: u32) -> H256 {
        t1_signer(suffix)
            .signature_hash(0, T1_AMOUNT, &Script::from(T1_SCRIPT_CODE), version, sighashtype)
            .expect("signature hash")
    }

    /// The signature and public key of T1's witness `[signature || type][pubkey]`; the signed
    /// sighash-type byte is the ordinary `0x01` (R61.2.4).
    fn t1_signature_verifies(digest: &H256) -> bool {
        let tx: Transaction = T1_TX.into();
        let witness = &tx.inputs[0].script_witness;
        assert_eq!(witness.len(), 2);
        let sig_with_type = witness[0].to_vec();
        assert_eq!(sig_with_type.last().copied(), Some(0x01));
        let sig = Signature::from(&sig_with_type[..sig_with_type.len() - 1]);
        let pubkey = Public::from_slice(witness[1].as_ref()).unwrap();
        pubkey.verify(digest, &sig).unwrap()
    }

    #[test]
    fn t1_mined_segwit_vector_verifies_only_under_the_suffix_digest() {
        let ordinary = t1_digest(0, SignatureVersion::WitnessV0, 1);
        let suffixed = t1_digest(BC2_SUFFIX, SignatureVersion::WitnessV0, 1);
        assert_eq!(ordinary, H256::from(T1_ORDINARY));
        assert_eq!(suffixed, H256::from(T1_SUFFIXED));
        assert!(!t1_signature_verifies(&ordinary), "the ordinary digest must not verify");
        assert!(t1_signature_verifies(&suffixed), "the suffix digest must verify");
    }

    #[test]
    fn t2_zero_suffix_is_the_ordinary_digest() {
        // The first row of T1 for every version that shares the BIP-143 preimage: the fork-id form
        // (same sighash type) gives the witness-v0 digest, with and without the suffix.
        assert_eq!(t1_digest(0, SignatureVersion::WitnessV0, 1), H256::from(T1_ORDINARY));
        for suffix in [0, BC2_SUFFIX] {
            assert_eq!(
                t1_digest(suffix, SignatureVersion::ForkId, 0x41),
                t1_digest(suffix, SignatureVersion::WitnessV0, 0x41),
                "suffix 0x{suffix:08x}"
            );
        }
        // Zero is "append nothing": the preimage differs from the suffixed one in length, so the
        // digests differ in every version.
        for (version, sighashtype) in [
            (SignatureVersion::WitnessV0, 1),
            (SignatureVersion::ForkId, 0x41),
            (SignatureVersion::Base, 1),
        ] {
            assert_ne!(
                t1_digest(0, version, sighashtype),
                t1_digest(BC2_SUFFIX, version, sighashtype),
                "{version:?}"
            );
        }
        // The legacy zero-suffix digest is pinned by `legacy_sighash_matches_bitcoin_reference`.
    }

    #[test]
    fn the_radiant_dialect_ignores_the_suffix() {
        assert_eq!(
            t1_digest(0, SignatureVersion::ForkIdRxd, 0x41),
            t1_digest(BC2_SUFFIX, SignatureVersion::ForkIdRxd, 0x41)
        );
    }

    /// `P2PKH` scriptSig `[len][signature || type][len][pubkey]`: the signature without its type
    /// byte and the public key.
    fn p2pkh_signature_and_pubkey(script_sig: &[u8]) -> (Signature, Public) {
        let sig_len = script_sig[0] as usize;
        let sig_with_type = &script_sig[1..1 + sig_len];
        let pk_len = script_sig[1 + sig_len] as usize;
        let pubkey = &script_sig[2 + sig_len..2 + sig_len + pk_len];
        assert_eq!(script_sig.len(), 2 + sig_len + pk_len);
        assert_eq!(sig_with_type[sig_len - 1], 0x01);
        (
            Signature::from(&sig_with_type[..sig_len - 1]),
            Public::from_slice(pubkey).unwrap(),
        )
    }

    #[test]
    fn t3_mined_legacy_vector_verifies_only_under_the_suffix_digest() {
        let tx: Transaction = T3_TX_HEX.into();
        let (sig, pubkey) = p2pkh_signature_and_pubkey(&tx.inputs[0].script_sig);
        let digest = |suffix: u32| {
            let mut signer = TransactionInputSigner::from_transaction(tx.clone(), suffix);
            signer.inputs[0].amount = T3_AMOUNT;
            signer
                .signature_hash(0, T3_AMOUNT, &Script::from(T3_SCRIPT_CODE), SignatureVersion::Base, 1)
                .expect("signature hash")
        };
        let ordinary = digest(0);
        let suffixed = digest(BC2_SUFFIX);
        assert_eq!(ordinary, H256::from(T3_ORDINARY));
        assert_eq!(suffixed, H256::from(T3_SUFFIXED));
        assert!(
            !pubkey.verify(&ordinary, &sig).unwrap(),
            "the ordinary digest must not verify"
        );
        assert!(pubkey.verify(&suffixed, &sig).unwrap(), "the suffix digest must verify");
    }

    #[test]
    fn t4_out_of_range_single_digest() {
        let one: H256 = 1u8.into();
        let expected_with_suffix = |sighashtype: u32| {
            let mut preimage = one.to_vec();
            preimage.extend_from_slice(&sighashtype.to_le_bytes());
            preimage.extend_from_slice(&BC2_SUFFIX.to_le_bytes());
            dhash256(&preimage)
        };
        for (version, sighashtype) in [(SignatureVersion::Base, 3u32), (SignatureVersion::ForkId, 0x43)] {
            // Input 0 exists, output 0 does not.
            let mut with_suffix = t1_signer(BC2_SUFFIX);
            with_suffix.outputs.clear();
            let mut without_suffix = t1_signer(0);
            without_suffix.outputs.clear();
            let script = Script::from(T1_SCRIPT_CODE);

            let got = with_suffix
                .signature_hash(0, T1_AMOUNT, &script, version, sighashtype)
                .expect("signature hash");
            assert_eq!(got, expected_with_suffix(sighashtype), "{version:?}");
            assert_ne!(got, one, "{version:?}: the bare constant must not be returned");

            let got = without_suffix
                .signature_hash(0, T1_AMOUNT, &script, version, sighashtype)
                .expect("signature hash");
            assert_eq!(got, one, "{version:?}");
        }
    }

    /// The byte order of the constant, pinned from a literal array and not from `H256::from(1u8)`: the 32-byte
    /// little-endian 1, then the sighash type and the suffix, each little-endian (R61.2.3).
    #[test]
    fn t4_out_of_range_single_digest_from_literal_bytes() {
        let mut preimage = [0u8; 40];
        preimage[0] = 0x01; // 01 00 .. 00 (32 bytes)
        preimage[32..36].copy_from_slice(&[0x03, 0x00, 0x00, 0x00]); // sighash type 3
        preimage[36..40].copy_from_slice(&[0x42, 0x43, 0x32, 0x01]); // suffix 0x01324342
        let expected = dhash256(&preimage);

        let mut signer = t1_signer(BC2_SUFFIX);
        signer.outputs.clear();
        let script = Script::from(T1_SCRIPT_CODE);
        assert_eq!(
            signer
                .signature_hash(0, T1_AMOUNT, &script, SignatureVersion::Base, 3)
                .expect("signature hash"),
            expected
        );
        // With a zero suffix the digest is the bare constant, again from literal bytes.
        let mut constant = [0u8; 32];
        constant[0] = 0x01;
        signer.sighash_suffix = 0;
        assert_eq!(
            &signer
                .signature_hash(0, T1_AMOUNT, &script, SignatureVersion::Base, 3)
                .expect("signature hash")[..],
            &constant[..]
        );
    }
}

/// ZIP 244 signature digests of version 5 Zcash transactions (ZIP 225 layout).
#[cfg(test)]
mod zip244_tests {
    use super::{SignatureHashError, SignatureVersion, TransactionInputSigner};
    use crate::bytes::Bytes;
    use crate::hash::H256;
    use crate::script::Script;
    use chain::Transaction;
    use serialization::deserialize;

    /// The ZIP 244 hash types, each paired with the vector field that carries its digest.
    const HASH_TYPES: [u32; 6] = [0x01, 0x02, 0x03, 0x81, 0x82, 0x83];

    /// One line of the ZIP 244 test vectors (see the file header for the source and license).
    struct Vector {
        tx: Bytes,
        amounts: Vec<u64>,
        script_pubkeys: Vec<Vec<u8>>,
        transparent_input: Option<usize>,
        sighash_shielded: H256,
        /// The digests for `HASH_TYPES`, in that order; `None` where the vector has none.
        sighashes: Vec<Option<H256>>,
    }

    fn vectors() -> Vec<Vector> {
        let optional_digest = |field: &str| match field {
            "-" => None,
            hex => Some(hex.parse::<H256>().expect("a digest is 64 hex digits")),
        };
        include_str!("../../kdf_chain/src/test_data/zip_0244_vectors.txt")
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
            .map(|line| {
                let fields: Vec<&str> = line.split(' ').collect();
                assert_eq!(fields.len(), 12, "a vector line has twelve fields");
                Vector {
                    tx: fields[0].parse().expect("the transaction is hex"),
                    amounts: match fields[2] {
                        "-" => vec![],
                        list => list.split(',').map(|a| a.parse().expect("an amount")).collect(),
                    },
                    script_pubkeys: match fields[3] {
                        "-" => vec![],
                        list => list
                            .split(',')
                            .map(|s| match s {
                                "." => vec![],
                                hex => Vec::from(hex.parse::<Bytes>().expect("a script is hex")),
                            })
                            .collect(),
                    },
                    transparent_input: match fields[4] {
                        "-" => None,
                        index => Some(index.parse().expect("an input index")),
                    },
                    sighash_shielded: fields[5].parse().expect("a digest is 64 hex digits"),
                    sighashes: fields[6..12].iter().map(|field| optional_digest(field)).collect(),
                }
            })
            .collect()
    }

    /// A signer for the vector's transaction with the spent amounts and scriptPubKeys of its
    /// transparent inputs filled in (a coinbase vector has none to fill).
    fn signer_for(vector: &Vector) -> TransactionInputSigner {
        let tx: Transaction = deserialize(&vector.tx[..]).expect("a vector transaction parses");
        let mut signer = TransactionInputSigner::from_transaction(tx, 0);
        if !vector.amounts.is_empty() {
            assert_eq!(vector.amounts.len(), signer.inputs.len());
            for (n, input) in signer.inputs.iter_mut().enumerate() {
                input.amount = vector.amounts[n];
                input.script_pubkey = Some(Script::from(vector.script_pubkeys[n].clone()));
            }
        }
        signer
    }

    fn digest(signer: &TransactionInputSigner, input: usize, hash_type: u32) -> Result<H256, SignatureHashError> {
        // The scriptCode and amount arguments are not read for a version 5 transaction; pass values
        // that would change any digest that read them.
        signer.signature_hash(
            input,
            u64::MAX,
            &Script::from(vec![0x51]),
            SignatureVersion::Base,
            hash_type,
        )
    }

    #[test]
    fn vectors_are_all_there() {
        assert_eq!(vectors().len(), 10);
    }

    #[test]
    fn shielded_signature_digest_matches_every_vector() {
        for (n, vector) in vectors().iter().enumerate() {
            let signer = signer_for(vector);
            let got = signer.sighash_zip244(None, 0x01).expect("a shielded digest");
            assert_eq!(
                got, vector.sighash_shielded,
                "vector {n}: the shielded signature digest"
            );
        }
    }

    #[test]
    fn transparent_signature_digests_match_every_vector() {
        for (n, vector) in vectors().iter().enumerate() {
            let signer = signer_for(vector);
            let Some(input) = vector.transparent_input else {
                assert!(
                    vector.sighashes.iter().all(Option::is_none),
                    "vector {n}: without a transparent input there are no transparent digests"
                );
                continue;
            };
            for (hash_type, want) in HASH_TYPES.iter().zip(&vector.sighashes) {
                match want {
                    Some(want) => assert_eq!(
                        digest(&signer, input, *hash_type).expect("a transparent digest"),
                        *want,
                        "vector {n}: hash type 0x{hash_type:02x} of input {input}"
                    ),
                    None => assert_eq!(
                        digest(&signer, input, *hash_type),
                        Err(SignatureHashError::SingleWithoutOutput { input_index: input }),
                        "vector {n}: SIGHASH_SINGLE of input {input} has no output at its index"
                    ),
                }
            }
        }
    }

    /// The first vector with at least two transparent inputs and an output for each of them.
    fn two_input_signer() -> TransactionInputSigner {
        let vector = vectors()
            .into_iter()
            .find(|v| v.amounts.len() >= 2 && v.transparent_input == Some(0))
            .expect("a vector with two transparent inputs");
        signer_for(&vector)
    }

    #[test]
    fn spent_script_of_the_signed_input_is_hashed_not_the_script_code() {
        // ZIP 244 S.2g commits to the spent output's scriptPubKey. For a P2SH input that is the P2SH
        // script, so the redeem script a caller passes as the script code changes nothing.
        let signer = two_input_signer();
        let sign = |script_code: &[u8]| {
            signer
                .signature_hash(0, 0, &Script::from(script_code.to_vec()), SignatureVersion::Base, 0x01)
                .expect("a digest")
        };
        assert_eq!(
            sign(&[0x51]),
            sign(&[0x6a, 0x6a]),
            "the script code is not an input of the digest"
        );

        let mut changed = signer.clone();
        changed.inputs[0].script_pubkey = Some(Script::from(vec![0xa9, 0x14]));
        assert_ne!(
            digest(&signer, 0, 0x01),
            digest(&changed, 0, 0x01),
            "the spent scriptPubKey of the signed input is an input of the digest"
        );
    }

    #[test]
    fn other_inputs_amounts_and_scripts_matter_unless_anyone_can_pay() {
        let signer = two_input_signer();
        let mut changed = signer.clone();
        changed.inputs[1].amount += 1;
        assert_ne!(digest(&signer, 0, 0x01), digest(&changed, 0, 0x01));
        assert_eq!(digest(&signer, 0, 0x81), digest(&changed, 0, 0x81));

        let mut changed = signer.clone();
        changed.inputs[1].script_pubkey = Some(Script::from(vec![0x00, 0x14]));
        assert_ne!(digest(&signer, 0, 0x01), digest(&changed, 0, 0x01));
        assert_eq!(digest(&signer, 0, 0x81), digest(&changed, 0, 0x81));
    }

    #[test]
    fn digest_takes_the_branch_id_from_the_signer() {
        let signer = two_input_signer();
        assert_eq!(
            signer.consensus_branch_id, 0xc2d6_d0b4,
            "the vectors carry their own branch id"
        );
        let mut other = signer.clone();
        other.consensus_branch_id = 0x77190ad9;
        assert_ne!(digest(&signer, 0, 0x01), digest(&other, 0, 0x01));
    }

    #[test]
    fn every_input_needs_its_spent_script() {
        let mut signer = two_input_signer();
        signer.inputs[1].script_pubkey = None;
        assert_eq!(
            digest(&signer, 0, 0x01),
            Err(SignatureHashError::MissingSpentScriptPubkey { input_index: 1 })
        );
        // Also under ANYONECANPAY, which hashes only the signed input's script.
        assert_eq!(
            digest(&signer, 0, 0x81),
            Err(SignatureHashError::MissingSpentScriptPubkey { input_index: 1 })
        );
    }

    #[test]
    fn undefined_hash_types_and_indices_are_refused() {
        let signer = two_input_signer();
        for hash_type in [0x00, 0x04, 0x41, 0x84, 0xc1, 0x101] {
            assert_eq!(
                digest(&signer, 0, hash_type),
                Err(SignatureHashError::UndefinedHashType { hash_type }),
                "hash type 0x{hash_type:x}"
            );
        }
        let past_the_end = signer.inputs.len();
        assert_eq!(
            digest(&signer, past_the_end, 0x01),
            Err(SignatureHashError::InputIndexOutOfRange {
                input_index: past_the_end
            })
        );
    }

    #[test]
    fn versions_above_five_have_no_digest() {
        let mut signer = two_input_signer();
        signer.version = 6;
        assert_eq!(
            digest(&signer, 0, 0x01),
            Err(SignatureHashError::UnsupportedTransactionVersion { version: 6 })
        );
        assert!(signer
            .signature_hash_overwintered(
                0,
                &Script::from(vec![0x51]),
                0x01,
                super::Sighash::from_u32(SignatureVersion::Base, 1)
            )
            .is_err());
    }

    #[test]
    fn built_transaction_carries_the_branch_id_only_for_version_five() {
        let signer = two_input_signer();
        let tx = Transaction::from(signer.clone());
        assert_eq!(tx.consensus_branch_id, 0xc2d6_d0b4);
        assert_eq!(tx.sapling_v5, signer.sapling_v5);
        assert_eq!(tx.orchard, signer.orchard);

        let mut v4 = signer;
        v4.version = 4;
        assert_eq!(Transaction::from(v4).consensus_branch_id, 0);
    }
}

#[cfg(test)]
mod posv_tests {
    use super::{SignatureVersion, TransactionInputSigner};
    use crate::script::Script;
    use chain::Transaction;
    use crypto::dhash256;
    use keys::{Public, Signature};
    use serialization::{serialize, Stream};

    // PoSV layout (CRD ch.38 R38.6.1, status note of 2026-12-09): the time follows the lock time and is part of
    // the transaction id, but not of the legacy signature-hash preimage. Public chain data fetched from the
    // coins' public Electrum servers: one coinstake each of RDD (block 6735222) and POT (block 4068727), and
    // the transaction whose output its input 0 spends (a pay-to-public-key output).
    struct PosvCase {
        what: &'static str,
        spending: &'static str,
        prev: &'static str,
        prev_vout: usize,
    }

    const CASES: [PosvCase; 2] = [
        PosvCase {
            what: "RDD coinstake 7cdcda3a",
            spending: "0200000001912686d5c931ebc65be40dcc650e7b1746882ce7b10dba690696cecb5b6127ea01000000484730440220785db5dbbfeda2f32cdcd085fca4a45ef2c5cfc6fa6ddebd4a77232a9ff75c400220179c2d0eaab66d1e320e51776c7163243f66eee47e9c30d041dd04af9e4a671101ffffffff0300000000000000000004de179b5dae0000232102bab2fae38803fc0774d9c679c069755fdd27869b3e52ef31ce22bbfe25ea794dacc82e2f0d02000000232103c8fc5c87f00bcc32b5ce5c036957f8befeff05bf4d88d2dcde720249f78d9313ac00000000435b1d6b",
            prev: "0200000001e76ce8a3265be4a61c57940daf68c49ae1dd27e678ff365552bd9895172b95c7010000004847304402201cab2e16c676e46ce2cd776e5102565d20c7021d48a8161179d0bce89bd4b0150220630e7af74f733304a7ad3b55899a443d1503f779a5fe7807f76b5b8d75d219df01ffffffff030000000000000000000c44790346ae0000232102bab2fae38803fc0774d9c679c069755fdd27869b3e52ef31ce22bbfe25ea794dac6273a64b08000000232103c8fc5c87f00bcc32b5ce5c036957f8befeff05bf4d88d2dcde720249f78d9313ac000000000399146b",
            prev_vout: 1,
        },
        PosvCase {
            what: "POT coinstake e2220d2d",
            spending: "0400000001c01667a0fcf5f1e30a330fbeac0f5a0ae345b30a1c0c43ec15859175dfacc61e0100000049483045022100bd382d3e9a7a3ed6cf06311bb87cd0d50977e6e2b628e826967a8eb374cf42a30220138ef3a75ceb20712e5d9866687503019c9eaa7af67911c7d4a559e8a128f94701ffffffff02000000000000000000487b02800c0000002321031f0b0b5e007e11493add8a59465c5b2690900de381de0048099e8e02814da5fdac00000000f02bee6a",
            prev: "0400000001b295cec10fdfba25a4791298208f76cb1ac2a0c74316bb0ab016281b0dc4940b0100000048473044022065f17ccbaff75806327bb6633be2716e5417c003e452dec0c91159931fcb74c20220425a1891abd58f67cf2b8a68587b27a6f62741e5c1cb3a24e6eaae6038ef71b401ffffffff020000000000000000009e04dd7c0c0000002321031f0b0b5e007e11493add8a59465c5b2690900de381de0048099e8e02814da5fdac0000000030cee56a",
            prev_vout: 1,
        },
    ];

    /// The legacy preimage written out by hand: the transaction with every input script empty except input 0,
    /// which carries the spent script, then the sighash type; with or without the PoSV time.
    fn hand_digest(tx: &Transaction, script_code: &Script, sighash_type: u32, with_time: bool) -> [u8; 32] {
        let mut copy = tx.clone();
        for (n, input) in copy.inputs.iter_mut().enumerate() {
            input.script_sig = if n == 0 {
                script_code.to_bytes()
            } else {
                Default::default()
            };
        }
        if !with_time {
            copy.posv_time = None;
        }
        let mut s = Stream::default();
        s.append(&copy).append(&sighash_type);
        *dhash256(&s.out())
    }

    /// The input-0 signature of each chain coinstake verifies against the legacy signature hash the signer
    /// computes, which leaves the PoSV time out; with the time in the preimage it does not verify.
    #[test]
    fn posv_coinstake_signatures_verify_against_the_preimage_without_the_time() {
        for case in CASES {
            let what = case.what;
            let tx = Transaction::from(case.spending);
            let time = tx.posv_time.unwrap_or_else(|| panic!("{what}: the PoSV time is read"));
            let prev = Transaction::from(case.prev);
            assert!(prev.posv_time.is_some(), "{what}: the previous transaction is PoSV too");
            assert_eq!(tx.inputs[0].previous_output.hash, prev.hash(), "{what}");
            assert_eq!(tx.inputs[0].previous_output.index as usize, case.prev_vout, "{what}");
            let spent = &prev.outputs[case.prev_vout];
            let script_code: Script = spent.script_pubkey.clone().into();

            // Pay-to-public-key: <33-byte key> OP_CHECKSIG; the input script is one push of signature + type.
            let spk: &[u8] = &spent.script_pubkey;
            assert_eq!((spk.len(), spk[0], spk[34]), (35, 0x21, 0xac), "{what}");
            let public = Public::from_slice(&spk[1..34]).unwrap();
            let script_sig: &[u8] = &tx.inputs[0].script_sig;
            assert_eq!(script_sig[0] as usize, script_sig.len() - 1, "{what}");
            let (der, sighash_type) = script_sig[1..].split_at(script_sig.len() - 2);
            assert_eq!(sighash_type, [0x01], "{what}: SIGHASH_ALL");
            let signature = Signature::from(der.to_vec());

            let signer = TransactionInputSigner::from_transaction(tx.clone(), 0);
            assert_eq!(signer.posv_time, Some(time), "{what}: the signer carries the time");
            let digest = signer
                .signature_hash(0, spent.value, &script_code, SignatureVersion::Base, 1)
                .unwrap();
            assert!(
                public.verify(&digest, &signature).unwrap(),
                "{what}: verifies without the time"
            );
            assert_eq!(*digest, hand_digest(&tx, &script_code, 1, false), "{what}");

            let with_time = hand_digest(&tx, &script_code, 1, true);
            assert_ne!(*digest, with_time, "{what}");
            assert!(
                !public.verify(&with_time.into(), &signature).unwrap(),
                "{what}: does not verify with the time"
            );

            // The transaction built from the signer writes the time back after the lock time.
            let built = Transaction::from(signer);
            assert_eq!(built.posv_time, Some(time), "{what}");
            let mut unsigned = tx.clone();
            for input in unsigned.inputs.iter_mut() {
                input.script_sig = Default::default();
            }
            assert_eq!(serialize(&built), serialize(&unsigned), "{what}");
        }
    }
}
