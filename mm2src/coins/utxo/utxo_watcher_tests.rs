//! CRD ch.09 §9.10A items 1-4 and 6, §9.10B B2, B3 and B8: the watcher methods of the UTXO-standard, BCH and QTUM
//! families. Offline, over scripted Electrum servers and a scripted daemon on loopback addresses.

use super::*;
use crate::answer_stub::{http_response, serve};
use crate::swap_evidence::{self, is_undetermined};
use crate::utxo::bch::bch_coin_over_fields_for_test;
use crate::utxo::qtum::QtumCoin;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::{electrum_client_over_stub, NativeClientImpl, UtxoRpcClientEnum};
use crate::utxo::utxo_common::{self, dhash160, payment_script, read_utxo_tx};
use crate::utxo::utxo_standard::UtxoStandardCoin;
use crate::utxo::utxo_swap_evidence_tests::{adopted_fields, start_servers, txid_hex, Swap, SECRET, TIME_LOCK};
use crate::utxo::utxo_tests::{utxo_coin_fields_for_test, utxo_coin_from_fields};
use crate::{TransactionEnum, WatcherAnswer, WatcherOps, WatcherSearchCursor, WatcherSearchForSwapTxSpendInput,
            WatcherSearchMakerPaymentSpendInput, WatcherSpend, WatcherSpendSearch, WatcherTxIndex, WatcherTxIndexGap,
            WatcherValidatePaymentInput, WatcherValidateTakerFeeInput};
use chain::constants::SEQUENCE_FINAL;
use chain::{OutPoint, TransactionInput, TransactionOutput};
use common::block_on;
use crypto::privkey::key_pair_from_secret;
use futures::compat::Future01CompatExt;
use keys::{KeyPair, Public};
use script::{Builder, Opcode, Script, SignatureVersion, TransactionInputSigner, UnsignedTransactionInput};
use serde_json::{json, Value as Json};
use serialization::serialize;
use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};

const MAKER_LOCK: u32 = 1_700_000_000;
const TAKER_LOCK: u32 = 1_700_003_600;
const PAYMENT_VALUE: u64 = 100_000;
/// The node's minimum relay fee the scripted servers answer: 1,000 sat per kilobyte.
const RELAY_FEE: f64 = 0.00001;
/// The relay floor of a 496-byte spend at [`RELAY_FEE`].
const RELAY_FLOOR: u64 = 496;
const GET_TX: &str = "blockchain.transaction.get";

/// A key pair from a fixed secret, so that every signature of a test is the same on every run.
fn fixed_key(seed: u8) -> KeyPair { key_pair_from_secret(&[seed; 32]).unwrap() }

/// The coin families of the tests.
#[derive(Clone, Copy, Debug)]
enum Family {
    Utxo,
    Bch,
    Qtum,
}

/// Fields of a plain (non-Zcash) coin of `family` over `client`.
fn family_fields(family: Family, client: UtxoRpcClientEnum) -> UtxoCoinFields {
    let mut fields = utxo_coin_fields_for_test(client, None, false);
    fields.conf.overwintered = false;
    fields.conf.zcash = false;
    fields.conf.tx_version = 1;
    fields.conf.version_group_id = 0;
    fields.conf.consensus_branch_id = 0;
    fields.conf.tx_fee_volatility_percent = 10.;
    if let Family::Bch = family {
        fields.conf.fork_id = 0x40;
        fields.conf.signature_version = SignatureVersion::ForkId;
    }
    fields.conf.ticker = format!("{family:?}").to_uppercase();
    fields
}

/// An Electrum stub that answers the relay fee and a fee estimate of 0.0002 per kilobyte, and the client over it.
fn fee_server(script: impl FnOnce(&StubServer)) -> (UtxoRpcClientEnum, StubServer) {
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_result("blockchain.relayfee", json!(RELAY_FEE));
        server.set_result("blockchain.estimatefee", json!(0.0002));
        script(server);
    });
    (UtxoRpcClientEnum::Electrum(client), server)
}

/// A payment whose output 0 pays P2SH of `redeem` the value `value`.
fn payment_to(redeem: &[u8], value: u64) -> UtxoTx {
    let mut payment = UtxoTx::default();
    payment.version = 1;
    payment.inputs.push(TransactionInput {
        previous_output: OutPoint {
            hash: [3; 32].into(),
            index: 1,
        },
        script_sig: vec![1, 2, 3].into(),
        sequence: SEQUENCE_FINAL,
        script_witness: vec![],
    });
    payment.outputs.push(TransactionOutput {
        value,
        script_pubkey: Builder::build_p2sh(&dhash160(redeem).into()).to_bytes(),
    });
    payment
}

/// The pushes of the first input's scriptSig of `tx` (`None` for an instruction that pushes nothing, such as
/// `OP_1`).
fn first_script_sig(tx: &UtxoTx) -> Vec<Option<Vec<u8>>> {
    let script: Script = tx.inputs[0].script_sig.clone().into();
    script.iter().map(|i| i.unwrap().data.map(<[u8]>::to_vec)).collect()
}

fn opcodes(tx: &UtxoTx) -> Vec<Opcode> {
    let script: Script = tx.inputs[0].script_sig.clone().into();
    script.iter().map(|i| i.unwrap().opcode).collect()
}

/// Checks that the first push of `template`'s scriptSig is a `SIGHASH_ALL` signature (with the coin's fork id) by
/// `key` over the sighash of the coin's signature version.
fn assert_signed(fields: &UtxoCoinFields, template: &UtxoTx, prev_value: u64, redeem: &Script, key: &KeyPair) {
    let signer = TransactionInputSigner {
        lock_time: template.lock_time,
        version: template.version,
        n_time: template.n_time,
        posv_time: template.posv_time,
        overwintered: template.overwintered,
        inputs: vec![UnsignedTransactionInput {
            sequence: template.inputs[0].sequence,
            previous_output: template.inputs[0].previous_output,
            amount: prev_value,
            witness: Vec::new(),
            script_pubkey: Some(Builder::build_p2sh(&dhash160(redeem).into())),
        }],
        outputs: template.outputs.clone(),
        expiry_height: template.expiry_height,
        join_splits: vec![],
        shielded_spends: vec![],
        shielded_outputs: vec![],
        sapling_v5: Default::default(),
        orchard: Default::default(),
        value_balance: 0,
        version_group_id: template.version_group_id,
        consensus_branch_id: fields.conf.consensus_branch_id,
        zcash: template.zcash,
        str_d_zeel: template.str_d_zeel.clone(),
        hash_algo: fields.tx_hash_algo.into(),
        sighash_suffix: fields.conf.sighash_suffix,
        read_by_library: false,
    };
    let sighash_type = 1 | fields.conf.fork_id;
    let digest = signer
        .signature_hash(0, prev_value, redeem, fields.conf.signature_version, sighash_type)
        .unwrap();
    let signature = first_script_sig(template)[0].clone().unwrap();
    assert_eq!(
        *signature.last().unwrap() as u32,
        sighash_type,
        "SIGHASH_ALL with the fork id"
    );
    let der = signature[..signature.len() - 1].to_vec();
    assert!(
        key.public().verify(&digest, &der.into()).unwrap(),
        "the signature verifies"
    );
}

fn p2pkh_of(key: &KeyPair) -> Bytes { Builder::build_p2pkh(&key.public().address_hash().into()).to_bytes() }

fn tx_of(tx: TransactionEnum) -> UtxoTx { read_utxo_tx(&tx.tx_hex()).unwrap() }

/// Builds both templates on `coin` and checks their bytes; `fee` is the expected fee.
fn check_templates<C: WatcherOps + AsRef<UtxoCoinFields>>(coin: &C, fee: u64) {
    let fields = coin.as_ref();
    let my_key = *fields.priv_key_policy.key_pair().unwrap();
    let maker = fixed_key(0x21);
    let secret_hash = dhash160(&SECRET).to_vec();
    let my_secret = my_key.private().secret;

    // The claim template of the maker payment.
    let claim_redeem = payment_script(MAKER_LOCK, &secret_hash, maker.public(), my_key.public());
    let maker_payment = payment_to(&claim_redeem, PAYMENT_VALUE);
    let claim = block_on(
        coin.create_maker_payment_spend_preimage(
            &serialize(&maker_payment).take(),
            MAKER_LOCK,
            maker.public(),
            &secret_hash,
            my_secret.as_slice(),
            &[],
        )
        .compat(),
    )
    .map(tx_of)
    .expect("the claim template");
    assert_eq!(claim.lock_time, MAKER_LOCK, "the maker lock exactly");
    assert_eq!(claim.inputs.len(), 1);
    assert_eq!(claim.inputs[0].sequence, SEQUENCE_FINAL);
    assert_eq!(claim.inputs[0].previous_output, OutPoint {
        hash: maker_payment.hash(),
        index: 0
    });
    let pushes = first_script_sig(&claim);
    assert_eq!(pushes.len(), 2, "the signature and the redeem script only");
    assert_eq!(pushes[1].as_deref(), Some(&claim_redeem[..]));
    assert_eq!(claim.outputs.len(), 1);
    assert_eq!(claim.outputs[0].value, PAYMENT_VALUE - fee);
    assert_eq!(claim.outputs[0].script_pubkey, p2pkh_of(&my_key));
    assert_signed(fields, &claim, PAYMENT_VALUE, &claim_redeem, &my_key);

    // The refund template of the taker payment.
    let refund_redeem = payment_script(TAKER_LOCK, &secret_hash, my_key.public(), maker.public());
    let taker_payment = payment_to(&refund_redeem, PAYMENT_VALUE);
    let refund = block_on(
        coin.create_taker_payment_refund_preimage(
            &serialize(&taker_payment).take(),
            TAKER_LOCK,
            maker.public(),
            &secret_hash,
            my_secret.as_slice(),
            &[],
        )
        .compat(),
    )
    .map(tx_of)
    .expect("the refund template");
    assert_eq!(refund.lock_time, TAKER_LOCK, "the taker lock exactly");
    assert_eq!(refund.inputs.len(), 1);
    assert_eq!(refund.inputs[0].sequence, SEQUENCE_FINAL - 1);
    assert_eq!(refund.inputs[0].previous_output, OutPoint {
        hash: taker_payment.hash(),
        index: 0
    });
    let pushes = first_script_sig(&refund);
    assert_eq!(pushes.len(), 3, "the signature, OP_1 and the redeem script");
    assert_eq!(opcodes(&refund)[1], Opcode::OP_1);
    assert_eq!(pushes[2].as_deref(), Some(&refund_redeem[..]));
    assert_eq!(refund.outputs.len(), 1);
    assert_eq!(refund.outputs[0].value, PAYMENT_VALUE - fee);
    assert_eq!(refund.outputs[0].script_pubkey, p2pkh_of(&my_key));
    assert_signed(fields, &refund, PAYMENT_VALUE, &refund_redeem, &my_key);
}

/// The fixed fee: 2,000 sat per kilobyte, unchanged, over 496 bytes.
const FIXED_FEE: u64 = 992;
/// The dynamic fee: the estimate of 20,000 sat per kilobyte raised by the 10% volatility, over 496 bytes.
const DYNAMIC_FEE: u64 = 10_912;

fn fields_with_fee(family: Family, client: UtxoRpcClientEnum, dynamic: bool) -> UtxoCoinFields {
    let mut fields = family_fields(family, client);
    fields.tx_fee = if dynamic {
        TxFee::Dynamic(EstimateFeeMethod::Standard)
    } else {
        TxFee::FixedPerKb(2000)
    };
    fields
}

/// T: the template bytes per family and fee kind.
#[test]
fn templates_are_pinned_per_family_and_fee_kind() {
    for dynamic in [false, true] {
        let fee = if dynamic { DYNAMIC_FEE } else { FIXED_FEE };
        let (client, _server) = fee_server(|_| {});
        check_templates(
            &utxo_coin_from_fields(fields_with_fee(Family::Utxo, client, dynamic)),
            fee,
        );
        let (client, _server) = fee_server(|_| {});
        check_templates(
            &bch_coin_over_fields_for_test(fields_with_fee(Family::Bch, client, dynamic)),
            fee,
        );
        let (client, _server) = fee_server(|_| {});
        check_templates(
            &QtumCoin::from(UtxoArc::new(fields_with_fee(Family::Qtum, client, dynamic))),
            fee,
        );
    }
}

/// The refund template of a payment of `value` under the fixed rate `rate` per kilobyte.
fn refund_template_at(rate: u64, value: u64) -> Result<UtxoTx, String> {
    let (client, _server) = fee_server(|_| {});
    let mut fields = family_fields(Family::Utxo, client);
    fields.tx_fee = TxFee::FixedPerKb(rate);
    assert!(!fields.conf.force_min_relay_fee);
    let coin = utxo_coin_from_fields(fields);
    let my_key = *coin.as_ref().priv_key_policy.key_pair().unwrap();
    let maker = fixed_key(0x21);
    let secret_hash = dhash160(&SECRET).to_vec();
    let redeem = payment_script(TAKER_LOCK, &secret_hash, my_key.public(), maker.public());
    block_on(
        coin.create_taker_payment_refund_preimage(
            &serialize(&payment_to(&redeem, value)).take(),
            TAKER_LOCK,
            maker.public(),
            &secret_hash,
            my_key.private().secret.as_slice(),
            &[],
        )
        .compat(),
    )
    .map(tx_of)
    .map_err(|e| format!("{e:?}"))
}

/// T: no template when the fee equals the output value; one below gives an output of one; the relay floor holds
/// without `force_min_relay_fee`.
#[test]
fn the_template_fee_rule_at_the_edges() {
    let error = refund_template_at(2000, FIXED_FEE).expect_err("the fee equals the value");
    assert!(
        error.contains("the fee of the template is not less than the payment's output value"),
        "{error}"
    );
    let template = refund_template_at(2000, FIXED_FEE + 1).expect("one more than the fee");
    assert_eq!(template.outputs[0].value, 1);
    // 100 sat per kilobyte is 49 for 496 bytes: the relay floor of 496 applies.
    let template = refund_template_at(100, PAYMENT_VALUE).expect("the floor template");
    assert_eq!(template.outputs[0].value, PAYMENT_VALUE - RELAY_FLOOR);
}

/// A claim template with the given scriptSig, its other fields fixed.
fn pinned_template(script_sig: Bytes) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.version = 1;
    tx.lock_time = MAKER_LOCK;
    tx.inputs.push(TransactionInput {
        previous_output: OutPoint {
            hash: [5; 32].into(),
            index: 0,
        },
        script_sig,
        sequence: SEQUENCE_FINAL,
        script_witness: vec![],
    });
    tx.outputs.push(TransactionOutput {
        value: 99_000,
        script_pubkey: vec![0x76; 25].into(),
    });
    tx
}

/// T: the secret goes between the signature and the redeem script, with `OP_0`; extra pushes are dropped; a
/// template with fewer than two pushes is refused.
#[test]
fn the_secret_is_inserted_into_the_claim_template() {
    let signature = [0x30; 71];
    let redeem = [0x63; 97];
    let template = pinned_template(Builder::default().push_data(&signature).push_data(&redeem).into_bytes());
    let claim =
        utxo_common::watcher_insert_secret_into_claim(&serialize(&template).take(), &SECRET).expect("the claim");
    let mut expected = template.clone();
    expected.inputs[0].script_sig = Builder::default()
        .push_data(&signature)
        .push_data(&SECRET)
        .push_opcode(Opcode::OP_0)
        .push_data(&redeem)
        .into_bytes();
    assert!(
        claim == serialize(&expected).take(),
        "the claim is the template with the secret"
    );

    let with_extra = pinned_template(
        Builder::default()
            .push_data(&signature)
            .push_data(&redeem)
            .push_data(&[9; 4])
            .into_bytes(),
    );
    let claim =
        utxo_common::watcher_insert_secret_into_claim(&serialize(&with_extra).take(), &SECRET).expect("the claim");
    assert!(claim == serialize(&expected).take(), "the extra push is dropped");

    let one_push = pinned_template(Builder::default().push_data(&signature).into_bytes());
    let error =
        utxo_common::watcher_insert_secret_into_claim(&serialize(&one_push).take(), &SECRET).expect_err("one push");
    assert_eq!(error, "the claim template's first scriptSig has fewer than two pushes");
}

/// T: the redeem script the watcher's search for a spend of the maker payment takes is the claim template's second
/// push, read by the same parser as the insertion of the secret; extra pushes do not change it.
#[test]
fn the_redeem_script_is_the_second_push_of_the_claim_template() {
    let signature = [0x30; 71];
    let redeem = [0x63; 97];
    for script_sig in [
        Builder::default().push_data(&signature).push_data(&redeem).into_bytes(),
        Builder::default()
            .push_data(&signature)
            .push_data(&redeem)
            .push_data(&[9; 4])
            .into_bytes(),
    ] {
        let template = serialize(&pinned_template(script_sig)).take();
        assert_eq!(
            utxo_common::watcher_claim_redeem_script(&template).unwrap(),
            redeem.to_vec()
        );
    }

    let one_push = serialize(&pinned_template(Builder::default().push_data(&signature).into_bytes())).take();
    assert_eq!(
        utxo_common::watcher_claim_redeem_script(&one_push).unwrap_err(),
        "the claim template's first scriptSig has fewer than two pushes"
    );
    assert_eq!(
        utxo_common::watcher_claim_redeem_script(&[1, 2, 3]).unwrap_err(),
        "the claim template is not a readable transaction"
    );
}

/// T (CRD ch.09 §9.10B, status note of 2026-12-27 on the two deadlines): the lock time the watcher takes its deadlines
/// from is the lock-time push of the maker payment's HTLC redeem script, as the crate's own script builder writes it,
/// also when read out of a claim template; a script of another shape gives an error that carries no byte of it.
#[test]
fn the_lock_time_is_read_from_the_htlc_redeem_script_of_the_claim_template() {
    let secret_hash = dhash160(&SECRET).to_vec();
    let (maker, taker) = (fixed_key(0x21), fixed_key(0x22));
    for lock_time in [MAKER_LOCK, TAKER_LOCK, 1, u32::MAX] {
        let redeem = payment_script(lock_time, &secret_hash, maker.public(), taker.public());
        assert_eq!(
            utxo_common::watcher_redeem_script_lock_time(&redeem).unwrap(),
            lock_time
        );
        let script_sig = Builder::default()
            .push_data(&[0x30; 71])
            .push_data(&redeem)
            .into_bytes();
        let template = serialize(&pinned_template(script_sig)).take();
        let read = utxo_common::watcher_claim_redeem_script(&template)
            .and_then(|script| utxo_common::watcher_redeem_script_lock_time(&script));
        assert_eq!(read, Ok(lock_time));
    }

    let not_htlc = "the redeem script does not begin with an HTLC lock-time branch";
    let lock = MAKER_LOCK.to_le_bytes();
    for script in [
        Builder::default().into_bytes(),
        Builder::default()
            .push_bytes(&lock)
            .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
            .into_bytes(),
        Builder::default()
            .push_opcode(Opcode::OP_IF)
            .push_bytes(&lock[..3])
            .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
            .into_bytes(),
        Builder::default()
            .push_opcode(Opcode::OP_IF)
            .push_bytes(&lock)
            .push_opcode(Opcode::OP_DROP)
            .into_bytes(),
        Builder::default()
            .push_opcode(Opcode::OP_IF)
            .push_bytes(&lock)
            .into_bytes(),
    ] {
        assert_eq!(
            utxo_common::watcher_redeem_script_lock_time(&script),
            Err(not_htlc.to_owned())
        );
    }
    // A push whose length runs past the end of the script cannot be read.
    assert_eq!(
        utxo_common::watcher_redeem_script_lock_time(&[Opcode::OP_IF as u8, 0x04, 0x01]),
        Err("the redeem script cannot be read".to_owned())
    );
}

/// The coinbase transaction of the Bitcoin genesis block and its displayed transaction id.
const GENESIS_TX: &str = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";
const GENESIS_TXID: &str = "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";

fn id_of(hex_id: &str) -> [u8; 32] { hex::decode(hex_id).unwrap().try_into().unwrap() }

/// T (N3): the 32-byte identifier is the displayed transaction id, the bytes the taker puts in the payload
/// (`Transaction::tx_hash`) and the raw-transaction lookup takes.
#[test]
fn the_identifier_is_the_displayed_transaction_id() {
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_params_result(GET_TX, json!([GENESIS_TXID, false]), json!(GENESIS_TX));
    });
    let coin = utxo_coin_from_fields(family_fields(Family::Utxo, UtxoRpcClientEnum::Electrum(client)));
    let found = block_on(coin.watcher_fetch_maker_payment(id_of(GENESIS_TXID))).unwrap();
    let tx = match found {
        WatcherAnswer::Passed(tx) => tx,
        other => panic!("found: {other:?}"),
    };
    assert_eq!(tx.tx_hash().0, id_of(GENESIS_TXID).to_vec(), "the payload's identifier");
    assert_eq!(server.request_params(GET_TX), vec![json!([GENESIS_TXID, false])]);
}

/// A verbose transaction answer of a server.
fn verbose(tx: &UtxoTx, confirmations: u32, rawconfirmations: Option<u32>, height: Option<u64>) -> Json {
    let mut answer = json!({
        "hex": hex::encode(serialize(tx).take()), "txid": txid_hex(tx), "version": 1, "locktime": tx.lock_time,
        "vin": [], "vout": [], "confirmations": confirmations,
    });
    if let Some(raw) = rawconfirmations {
        answer["rawconfirmations"] = json!(raw);
    }
    if let Some(height) = height {
        answer["height"] = json!(height);
    }
    answer
}

/// An input signed (P2PKH) by `key`.
fn signed_input(key: &KeyPair, seed: u8) -> TransactionInput {
    let mut signature = key.private().sign(&[seed; 32].into()).unwrap().to_vec();
    signature.push(1);
    TransactionInput {
        previous_output: OutPoint {
            hash: [seed; 32].into(),
            index: 0,
        },
        script_sig: Builder::default()
            .push_data(&signature)
            .push_data(&key.public().to_vec())
            .into_bytes(),
        sequence: SEQUENCE_FINAL,
        script_witness: vec![],
    }
}

fn dex_fee_pubkey(netid: u16) -> Vec<u8> {
    mm2_net_config::net_config_or_panic(netid)
        .dex_fee_addr_raw_pubkey()
        .to_vec()
}

const NOW: u64 = 1_700_000_000;
const LOCK_DURATION: u64 = 7_800;
const START_BLOCK: u64 = 100;

/// A fee transaction by `key`, paying the DEX fee key `fee_pubkey` at `fee_vout`.
fn fee_tx(key: &KeyPair, fee_pubkey: &[u8], fee_vout: usize, lock_time: u32) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.version = 1;
    tx.lock_time = lock_time;
    tx.inputs.push(signed_input(key, 0x31));
    let fee_script = Builder::build_p2pkh(&Public::from_slice(fee_pubkey).unwrap().address_hash().into()).to_bytes();
    let other = p2pkh_of(&fixed_key(0x41));
    let mut outputs = vec![(other.clone(), 1000), (other, 2000)];
    outputs[fee_vout].0 = fee_script;
    for (script_pubkey, value) in outputs {
        tx.outputs.push(TransactionOutput { value, script_pubkey });
    }
    tx
}

fn fee_check(server_answer: impl FnOnce(&StubServer), input: WatcherValidateTakerFeeInput) -> WatcherAnswer<()> {
    let (client, _server) = electrum_client_over_stub(server_answer);
    let coin = utxo_coin_from_fields(family_fields(Family::Utxo, UtxoRpcClientEnum::Electrum(client)));
    block_on(utxo_common::watcher_check_taker_fee(&coin, input, NOW)).unwrap()
}

fn fee_input(tx: &UtxoTx, sender: &KeyPair, fee_pubkey: Vec<u8>) -> WatcherValidateTakerFeeInput {
    WatcherValidateTakerFeeInput {
        taker_fee_hash: tx.hash().reversed().take(),
        sender_pubkey: sender.public().to_vec(),
        min_block_number: START_BLOCK,
        fee_addr: fee_pubkey,
        lock_duration: LOCK_DURATION,
    }
}

/// T: the fee check, each refusal, not found yet, and a pass, with the netid-8762 key against another network's.
#[test]
fn the_fee_check() {
    let taker = fixed_key(0x11);
    let key_8762 = dex_fee_pubkey(8762);
    let key_6133 = dex_fee_pubkey(6133);
    assert_ne!(key_8762, key_6133);
    let answer_with = |tx: &UtxoTx, height: Option<u64>| {
        let answer = verbose(tx, u32::from(height.is_some()), None, height);
        let txid = txid_hex(tx);
        move |server: &StubServer| server.set_params_result(GET_TX, json!([txid, true]), answer)
    };
    let good = fee_tx(&taker, &key_8762, 0, NOW as u32);

    let passed = fee_check(answer_with(&good, None), fee_input(&good, &taker, key_8762.clone()));
    assert_eq!(passed, WatcherAnswer::Passed(()));
    let passed = fee_check(
        answer_with(&good, Some(START_BLOCK + 1)),
        fee_input(&good, &taker, key_8762.clone()),
    );
    assert_eq!(passed, WatcherAnswer::Passed(()), "confirmed after the start block");

    let refused = |reason: &str| WatcherAnswer::Refused(reason.to_owned());
    let other_network = fee_check(answer_with(&good, None), fee_input(&good, &taker, key_6133.clone()));
    assert_eq!(
        other_network,
        refused("the fee output does not pay the DEX fee address")
    );

    let not_signed = fee_check(
        answer_with(&good, None),
        fee_input(&good, &fixed_key(0x12), key_8762.clone()),
    );
    assert_eq!(
        not_signed,
        refused("an input of the fee transaction is not signed by the taker's key")
    );

    let early = fee_check(
        answer_with(&good, Some(START_BLOCK)),
        fee_input(&good, &taker, key_8762.clone()),
    );
    assert_eq!(
        early,
        refused("the fee transaction was confirmed before the taker-coin start block")
    );

    let old = fee_tx(&taker, &key_8762, 0, (NOW - LOCK_DURATION - 1) as u32);
    let too_old = fee_check(answer_with(&old, None), fee_input(&old, &taker, key_8762.clone()));
    assert_eq!(
        too_old,
        refused("the fee transaction's lock time is older than the lock duration")
    );

    let wrong_position = fee_tx(&taker, &key_8762, 1, NOW as u32);
    let answer = fee_check(
        answer_with(&wrong_position, None),
        fee_input(&wrong_position, &taker, key_8762.clone()),
    );
    assert_eq!(answer, refused("the fee output does not pay the DEX fee address"));

    let not_found = fee_check(
        |server| server.set_error(GET_TX, "No such mempool or blockchain transaction"),
        fee_input(&good, &taker, key_8762.clone()),
    );
    assert_eq!(
        not_found,
        WatcherAnswer::NotYet("the transaction is not found yet".to_owned())
    );

    let unreadable = fee_check(
        |server| server.set_result(GET_TX, json!(5)),
        fee_input(&good, &taker, key_8762),
    );
    assert!(
        matches!(&unreadable, WatcherAnswer::Undetermined(e) if is_undetermined(e)),
        "{unreadable:?}"
    );
}

/// The taker and maker keys of the payment-check tests, and the secret hash.
struct PaymentSwap {
    taker: KeyPair,
    maker: KeyPair,
    secret_hash: Vec<u8>,
}

impl PaymentSwap {
    fn new() -> PaymentSwap {
        PaymentSwap {
            taker: fixed_key(0x11),
            maker: fixed_key(0x21),
            secret_hash: dhash160(&SECRET).to_vec(),
        }
    }

    fn redeem(&self) -> Script {
        payment_script(TAKER_LOCK, &self.secret_hash, self.taker.public(), self.maker.public())
    }

    /// A payment signed by `signer` that pays P2SH of `redeem` at output 0.
    fn payment(&self, signer: &KeyPair, redeem: &[u8]) -> UtxoTx {
        let mut tx = payment_to(redeem, PAYMENT_VALUE);
        tx.inputs[0] = signed_input(signer, 0x51);
        tx
    }

    /// A refund template whose first scriptSig ends with `redeem`.
    fn refund_template(&self, redeem: &[u8]) -> Vec<u8> {
        let tx = pinned_template(
            Builder::default()
                .push_data(&[0x30; 71])
                .push_opcode(Opcode::OP_1)
                .push_data(redeem)
                .into_bytes(),
        );
        serialize(&tx).take()
    }

    fn input(
        &self,
        payment: &UtxoTx,
        template: Vec<u8>,
        confirmations: u64,
        nota: bool,
    ) -> WatcherValidatePaymentInput {
        WatcherValidatePaymentInput {
            payment_tx_hash: payment.hash().reversed().take(),
            taker_payment_refund_preimage: template,
            time_lock: TAKER_LOCK,
            taker_pub: self.taker.public().to_vec(),
            maker_pub: self.maker.public().to_vec(),
            secret_hash: self.secret_hash.clone(),
            confirmations,
            requires_notarization: nota,
            min_block_number: START_BLOCK,
        }
    }
}

fn payment_check(
    server_answer: impl FnOnce(&StubServer),
    input: WatcherValidatePaymentInput,
) -> WatcherAnswer<TransactionEnum> {
    let (client, _server) = electrum_client_over_stub(server_answer);
    let coin = utxo_coin_from_fields(family_fields(Family::Utxo, UtxoRpcClientEnum::Electrum(client)));
    block_on(coin.watcher_validate_taker_payment(input).compat()).unwrap()
}

fn shown(tx: &UtxoTx, confirmations: u32, rawconfirmations: Option<u32>) -> impl FnOnce(&StubServer) {
    let answer = verbose(tx, confirmations, rawconfirmations, None);
    let txid = txid_hex(tx);
    move |server: &StubServer| server.set_params_result(GET_TX, json!([txid, true]), answer)
}

/// T: the payment check, each refusal, not yet, an undetermined read, and a pass that returns the payment.
#[test]
fn the_payment_check() {
    let swap = PaymentSwap::new();
    let redeem = swap.redeem();
    let payment = swap.payment(&swap.taker, &redeem);
    let template = swap.refund_template(&redeem);

    match payment_check(
        shown(&payment, 1, None),
        swap.input(&payment, template.clone(), 1, false),
    ) {
        WatcherAnswer::Passed(tx) => assert!(tx.tx_hex() == serialize(&payment).take(), "the fetched payment"),
        other => panic!("passed: {other:?}"),
    }

    let refused = |reason: &str| WatcherAnswer::Refused(reason.to_owned());
    let other_redeem = payment_script(TAKER_LOCK, &swap.secret_hash, swap.maker.public(), swap.taker.public());
    let wrong_output = swap.payment(&swap.taker, &other_redeem);
    let answer = payment_check(
        shown(&wrong_output, 1, None),
        swap.input(&wrong_output, template.clone(), 1, false),
    );
    assert_eq!(
        answer,
        refused("output 0 of the payment does not pay the expected HTLC")
    );

    let answer = payment_check(
        shown(&payment, 1, None),
        swap.input(&payment, swap.refund_template(&other_redeem), 1, false),
    );
    assert_eq!(
        answer,
        refused("the refund template does not carry the payment's redeem script")
    );

    let by_maker = swap.payment(&swap.maker, &redeem);
    let answer = payment_check(
        shown(&by_maker, 1, None),
        swap.input(&by_maker, template.clone(), 1, false),
    );
    assert_eq!(
        answer,
        refused("an input of the payment is not signed by the taker's key")
    );

    let answer = payment_check(
        |server| server.set_error(GET_TX, "No such mempool or blockchain transaction"),
        swap.input(&payment, template.clone(), 1, false),
    );
    assert_eq!(
        answer,
        WatcherAnswer::NotYet("the transaction is not found yet".to_owned())
    );
    // Any other error answer of the server is undetermined, without the server's text.
    let answer = payment_check(
        |server| server.set_error(GET_TX, "daemon error: Loading block index..."),
        swap.input(&payment, template.clone(), 1, false),
    );
    assert_eq!(
        answer,
        WatcherAnswer::Undetermined(swap_evidence::undetermined("the read of the transaction failed", &[]))
    );

    // Five confirmations requested: one is required.
    let answer = payment_check(
        shown(&payment, 0, None),
        swap.input(&payment, template.clone(), 5, false),
    );
    assert_eq!(
        answer,
        WatcherAnswer::NotYet("the payment is not confirmed yet".to_owned())
    );
    let answer = payment_check(
        shown(&payment, 1, None),
        swap.input(&payment, template.clone(), 5, false),
    );
    assert!(matches!(answer, WatcherAnswer::Passed(_)), "{answer:?}");
    // None requested: none required.
    let answer = payment_check(
        shown(&payment, 0, None),
        swap.input(&payment, template.clone(), 0, false),
    );
    assert!(matches!(answer, WatcherAnswer::Passed(_)), "{answer:?}");

    // Notarization: the raw count is there, the notarized count is not.
    let answer = payment_check(
        shown(&payment, 0, Some(1)),
        swap.input(&payment, template.clone(), 1, true),
    );
    assert_eq!(
        answer,
        WatcherAnswer::NotYet("the payment is not notarized yet".to_owned())
    );
    let answer = payment_check(
        shown(&payment, 0, Some(1)),
        swap.input(&payment, template.clone(), 1, false),
    );
    assert!(matches!(answer, WatcherAnswer::Passed(_)), "not required: {answer:?}");
    let answer = payment_check(
        shown(&payment, 1, Some(1)),
        swap.input(&payment, template.clone(), 1, true),
    );
    assert!(matches!(answer, WatcherAnswer::Passed(_)), "notarized: {answer:?}");

    // Notarization required with no confirmation requested: still enforced.
    for raw in [None, Some(1)] {
        let answer = payment_check(shown(&payment, 0, raw), swap.input(&payment, template.clone(), 0, true));
        assert_eq!(
            answer,
            WatcherAnswer::NotYet("the payment is not notarized yet".to_owned())
        );
    }
    let answer = payment_check(
        shown(&payment, 1, Some(1)),
        swap.input(&payment, template.clone(), 0, true),
    );
    assert!(
        matches!(answer, WatcherAnswer::Passed(_)),
        "notarized with none requested: {answer:?}"
    );

    let answer = payment_check(
        |server| server.set_result(GET_TX, json!(5)),
        swap.input(&payment, template, 1, false),
    );
    assert!(
        matches!(&answer, WatcherAnswer::Undetermined(e) if is_undetermined(e)),
        "{answer:?}"
    );
}

// ---------- the spend searches over Electrum ----------

/// The scripthash history and transactions a server shows: the payment and, when there is one, the spend.
fn show_history(server: &StubServer, payment: &UtxoTx, spend: Option<&UtxoTx>) {
    let mut history = vec![json!({"tx_hash": txid_hex(payment), "height": 100})];
    server.set_params_result(
        GET_TX,
        json!([txid_hex(payment), false]),
        json!(hex::encode(serialize(payment).take())),
    );
    if let Some(spend) = spend {
        history.push(json!({"tx_hash": txid_hex(spend), "height": 101}));
        server.set_params_result(
            GET_TX,
            json!([txid_hex(spend), false]),
            json!(hex::encode(serialize(spend).take())),
        );
    }
    server.set_result("blockchain.scripthash.get_history", json!(history));
}

/// A spend of the payment of `swap` whose branch item is a three-byte push of `0x02` bytes, which the script engine
/// reads as true: the refund branch (CRD ch.51, status note of 2026-12-30 at the end of §51.6E).
fn refund_with_a_three_byte_branch_item(swap: &Swap) -> UtxoTx {
    let mut spend = swap.spend(None);
    spend.inputs[0].script_sig = Builder::default()
        .push_bytes(&[1; 9])
        .push_bytes(&[2; 3])
        .push_data(&swap.redeem())
        .into_bytes();
    spend
}

fn taker_search_input<'a>(
    swap: &'a Swap,
    tx: &'a [u8],
    cursor: Option<WatcherSearchCursor>,
) -> WatcherSearchForSwapTxSpendInput<'a> {
    WatcherSearchForSwapTxSpendInput {
        time_lock: TIME_LOCK,
        taker_pub: &swap.my_pub,
        maker_pub: &swap.other_pub,
        secret_hash: &swap.secret_hash,
        tx,
        search_from_block: START_BLOCK,
        cursor,
    }
}

/// T: the taker-payment spend search over two agreeing Electrum servers: claim, refund (also by another true branch
/// item), not spent, undetermined, and a payment that does not pay the HTLC.
#[test]
fn the_taker_payment_spend_search_over_electrum() {
    block_on(async {
        let servers = start_servers(2).await;
        let swap = Swap::new();
        let coin = utxo_coin_from_fields(adopted_fields(&[&servers[0], &servers[1]], None));
        let tx = serialize(&swap.payment).take();
        let show = |first: Option<&UtxoTx>, second: Option<&UtxoTx>| {
            show_history(&servers[0], &swap.payment, first);
            show_history(&servers[1], &swap.payment, second);
        };
        let search = || coin.watcher_search_for_swap_tx_spend(taker_search_input(&swap, &tx, None));

        let claim = swap.spend(Some(SECRET));
        show(Some(&claim), Some(&claim));
        let found = search().await.unwrap();
        assert!(matches!(found.spend, WatcherSpend::Claimed(_)), "the expected spend");
        assert_eq!(found.cursor, None);

        let refund = swap.spend(None);
        show(Some(&refund), Some(&refund));
        assert!(matches!(search().await.unwrap().spend, WatcherSpend::Refunded(_)));

        let other_true_item = refund_with_a_three_byte_branch_item(&swap);
        show(Some(&other_true_item), Some(&other_true_item));
        assert!(
            matches!(search().await.unwrap().spend, WatcherSpend::Refunded(_)),
            "another true branch item is a refund"
        );

        show(None, None);
        assert!(
            search().await.unwrap().spend == WatcherSpend::NotSpent,
            "the expected spend"
        );

        show(Some(&refund), None);
        let found = search().await.unwrap();
        assert!(
            matches!(&found.spend, WatcherSpend::Undetermined(e) if is_undetermined(e)),
            "the expected spend"
        );

        // The keys the other way round do not reproduce the HTLC.
        let mut swapped = taker_search_input(&swap, &tx, None);
        swapped.taker_pub = &swap.other_pub;
        swapped.maker_pub = &swap.my_pub;
        let found = coin.watcher_search_for_swap_tx_spend(swapped).await.unwrap();
        assert!(
            found.spend == WatcherSpend::Refused("output 0 of the payment does not pay the expected HTLC".to_owned()),
            "the expected spend"
        );
    });
}

/// T: the maker-payment fetch over Electrum: found, not yet and undetermined.
#[test]
fn the_maker_payment_fetch() {
    let swap = Swap::new();
    let fetch = |script: &dyn Fn(&StubServer)| {
        let (client, _server) = electrum_client_over_stub(|server| script(server));
        let coin = utxo_coin_from_fields(family_fields(Family::Utxo, UtxoRpcClientEnum::Electrum(client)));
        block_on(coin.watcher_fetch_maker_payment(swap.payment.hash().reversed().take())).unwrap()
    };
    let found = fetch(&|server| show_history(server, &swap.payment, None));
    assert!(
        matches!(&found, WatcherAnswer::Passed(tx) if tx.tx_hex() == serialize(&swap.payment).take()),
        "the expected spend"
    );
    let not_yet = fetch(&|server| server.set_error(GET_TX, "No such mempool or blockchain transaction"));
    assert_eq!(
        not_yet,
        WatcherAnswer::NotYet("the transaction is not found yet".to_owned())
    );
    for phrase in [
        "No such mempool or blockchain transaction. Use gettransaction for wallet transactions.",
        "daemon error: No information available about transaction",
        "No such mempool transaction. Use -txindex to enable blockchain transaction queries.",
        "NO INFORMATION AVAILABLE ABOUT TRANSACTION",
    ] {
        let not_yet = fetch(&|server| server.set_error(GET_TX, phrase));
        assert_eq!(
            not_yet,
            WatcherAnswer::NotYet("the transaction is not found yet".to_owned()),
            "{phrase}"
        );
    }
    let other_error = fetch(&|server| server.set_error(GET_TX, "excessive resource usage"));
    assert_eq!(
        other_error,
        WatcherAnswer::Undetermined(swap_evidence::undetermined("the read of the transaction failed", &[]))
    );
    let undetermined = fetch(&|server| server.set_result(GET_TX, json!(5)));
    assert!(
        matches!(&undetermined, WatcherAnswer::Undetermined(e) if is_undetermined(e)),
        "{undetermined:?}"
    );
}

fn maker_search_input<'a>(payment: &'a [u8], redeem: &'a [u8]) -> WatcherSearchMakerPaymentSpendInput<'a> {
    WatcherSearchMakerPaymentSpendInput {
        maker_payment_tx: payment,
        redeem_script: redeem,
        search_from_block: START_BLOCK,
        cursor: None,
    }
}

/// T: the maker-payment spend search over two agreeing Electrum servers: claim, refund, not spent, undetermined,
/// and a payment that does not pay the redeem script.
#[test]
fn the_maker_payment_spend_search_over_electrum() {
    block_on(async {
        let servers = start_servers(2).await;
        let swap = Swap::new();
        let coin = utxo_coin_from_fields(adopted_fields(&[&servers[0], &servers[1]], None));
        let tx = serialize(&swap.payment).take();
        let redeem = swap.redeem();
        let show = |first: Option<&UtxoTx>, second: Option<&UtxoTx>| {
            show_history(&servers[0], &swap.payment, first);
            show_history(&servers[1], &swap.payment, second);
        };
        let search = || coin.watcher_search_for_maker_payment_spend(maker_search_input(&tx, &redeem));

        let claim = swap.spend(Some(SECRET));
        show(Some(&claim), Some(&claim));
        assert!(matches!(search().await.unwrap().spend, WatcherSpend::Claimed(_)));
        let refund = swap.spend(None);
        show(Some(&refund), Some(&refund));
        assert!(matches!(search().await.unwrap().spend, WatcherSpend::Refunded(_)));
        show(None, None);
        assert!(
            search().await.unwrap().spend == WatcherSpend::NotSpent,
            "the expected spend"
        );
        show(Some(&refund), None);
        let found = search().await.unwrap();
        assert!(
            matches!(&found.spend, WatcherSpend::Undetermined(e) if is_undetermined(e)),
            "the expected spend"
        );

        let other_redeem = [0x51; 20];
        let found = coin
            .watcher_search_for_maker_payment_spend(maker_search_input(&tx, &other_redeem))
            .await
            .unwrap();
        assert!(
            found.spend
                == WatcherSpend::Refused("output 0 of the maker payment does not pay the redeem script".to_owned()),
            "the expected spend"
        );
    });
}

// ---------- the spend search on the coin's own daemon ----------

/// How a scripted daemon answers `getblock`.
#[derive(Clone, Copy, PartialEq)]
enum BlockAnswers {
    /// Verbosity 2 with each transaction's hex.
    Decoded,
    /// Verbosity 2 without the hex: the transaction is read with the block hash.
    DecodedWithoutHex,
    /// No verbosity 2; verbosity 1 (the transaction ids).
    IdsOnly,
    /// Neither.
    Neither,
}

struct DaemonState {
    /// Whether `gettxout` shows every output unspent.
    unspent: bool,
    /// The outputs (transaction id, index) `gettxout` shows unspent besides.
    unspent_outputs: HashSet<(String, u64)>,
    /// The height of `blocks[0]`.
    base: u64,
    /// The hash and the transactions of each block.
    blocks: Vec<(String, Vec<UtxoTx>)>,
    answers: BlockAnswers,
    /// Heights whose block is pruned (both verbosities refused with the daemon's pruned error).
    pruned: HashSet<u64>,
    /// Heights whose block read fails in transport (an HTTP error without a JSON body).
    failing: HashSet<u64>,
    mempool: Vec<UtxoTx>,
    /// Transaction ids `getrawmempool` lists first that the daemon no longer knows (they left the mempool).
    listed_only: Vec<String>,
    /// The error a lookup of a transaction by its identifier alone answers, when set.
    lookup_error: Option<(i64, &'static str)>,
    /// Whether `getrawtransaction` refuses the block-hash argument (a daemon older than Bitcoin Core 0.16).
    rejects_block_hash: bool,
    has_spending_prevout: bool,
    /// The answer to `getindexinfo`.
    index_info: DaemonAnswer,
    /// Whether a mined transaction is served by its identifier alone (a transaction index).
    has_txindex: bool,
    calls: Vec<String>,
}

fn block_hash_at(height: u64, fork: u8) -> String { format!("{fork:02x}{height:062x}") }

/// A scripted daemon: `base` is the height of the first block, `tip` the last.
struct Daemon(Arc<StdMutex<DaemonState>>);

impl Daemon {
    fn new(base: u64, tip: u64) -> Daemon {
        Daemon(Arc::new(StdMutex::new(DaemonState {
            unspent: false,
            unspent_outputs: HashSet::new(),
            base,
            blocks: (base..=tip).map(|h| (block_hash_at(h, 0), vec![])).collect(),
            answers: BlockAnswers::Decoded,
            pruned: HashSet::new(),
            failing: HashSet::new(),
            mempool: vec![],
            listed_only: vec![],
            lookup_error: None,
            rejects_block_hash: false,
            has_spending_prevout: true,
            index_info: Err(Some((-32601, "Method not found"))),
            has_txindex: false,
            calls: vec![],
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, DaemonState> { self.0.lock().unwrap() }

    fn put(&self, height: u64, tx: UtxoTx) {
        let mut state = self.state();
        let index = (height - state.base) as usize;
        state.blocks[index].1.push(tx);
    }

    fn take_calls(&self) -> Vec<String> { std::mem::take(&mut self.state().calls) }

    fn coin(&self) -> UtxoStandardCoin {
        let state = self.0.clone();
        let port = serve(move |request| {
            let body = request.split("\r\n\r\n").nth(1).unwrap();
            let call: Json = serde_json::from_str(body).unwrap();
            let mut state = state.lock().unwrap();
            let answer = answer(&mut state, call["method"].as_str().unwrap(), &call["params"]);
            match answer {
                Ok(result) => {
                    let body = json!({"result": result, "error": null, "id": call["id"]});
                    http_response("200 OK", "application/json", body.to_string().as_bytes())
                },
                Err(Some((code, message))) => {
                    let body = json!({"result": null, "error": {"code": code, "message": message}, "id": call["id"]});
                    http_response(
                        "500 Internal Server Error",
                        "application/json",
                        body.to_string().as_bytes(),
                    )
                },
                Err(None) => http_response("500 Internal Server Error", "text/plain", b""),
            }
        });
        let client = NativeClient(Arc::new(NativeClientImpl {
            uri: format!("http://127.0.0.1:{port}"),
            ..Default::default()
        }));
        utxo_coin_from_fields(family_fields(Family::Utxo, UtxoRpcClientEnum::Native(client)))
    }
}

fn tx_hex_of(tx: &UtxoTx) -> String { hex::encode(serialize(tx).take()) }

fn decoded(tx: &UtxoTx, with_hex: bool) -> Json {
    let vin: Vec<Json> = tx
        .inputs
        .iter()
        .map(|input| json!({"txid": format!("{:?}", input.previous_output.hash.reversed()), "vout": input.previous_output.index}))
        .collect();
    let vout: Vec<Json> = tx
        .outputs
        .iter()
        .enumerate()
        .map(|(n, output)| json!({"n": n, "value": output.value}))
        .collect();
    let mut answer = json!({"txid": txid_hex(tx), "vin": vin, "vout": vout});
    if with_hex {
        answer["hex"] = json!(tx_hex_of(tx));
    }
    answer
}

type DaemonAnswer = Result<Json, Option<(i64, &'static str)>>;

fn answer(state: &mut DaemonState, method: &str, params: &Json) -> DaemonAnswer {
    state.calls.push(format!("{method} {params}"));
    let not_found = Err(Some((-5, "No such mempool or blockchain transaction")));
    let height_of = |state: &DaemonState, hash: &Json| {
        state
            .blocks
            .iter()
            .position(|(h, _)| json!(h) == *hash)
            .map(|index| state.base + index as u64)
    };
    match method {
        "gettxout" => Ok(
            if state.unspent
                || state
                    .unspent_outputs
                    .contains(&(params[0].as_str().unwrap().to_owned(), params[1].as_u64().unwrap()))
            {
                json!({"value": 0.001})
            } else {
                Json::Null
            },
        ),
        "getblockcount" => Ok(json!(state.base + state.blocks.len() as u64 - 1)),
        "getblockhash" => {
            let height = params[0].as_u64().unwrap();
            match height
                .checked_sub(state.base)
                .and_then(|i| state.blocks.get(i as usize))
            {
                Some((hash, _)) => Ok(json!(hash)),
                None => Err(Some((-8, "Block height out of range"))),
            }
        },
        "getblock" => {
            let height = height_of(state, &params[0]).expect("a known block");
            if state.failing.contains(&height) {
                return Err(None);
            }
            if state.pruned.contains(&height) {
                return Err(Some((-1, "Block not available (pruned data)")));
            }
            let (hash, txs) = &state.blocks[(height - state.base) as usize];
            match (params[1].clone(), state.answers) {
                (verbosity, BlockAnswers::Decoded | BlockAnswers::DecodedWithoutHex) if verbosity == json!(2) => {
                    let with_hex = state.answers == BlockAnswers::Decoded;
                    let txs: Vec<Json> = txs.iter().map(|tx| decoded(tx, with_hex)).collect();
                    Ok(json!({"hash": hash, "tx": txs}))
                },
                (verbosity, BlockAnswers::IdsOnly) if verbosity == json!(true) => {
                    let ids: Vec<String> = txs.iter().map(txid_hex).collect();
                    Ok(json!({
                        "hash": hash, "confirmations": 1, "size": 1, "version": 1, "merkleroot": "00".repeat(32),
                        "tx": ids, "time": 1, "bits": "1d00ffff", "difficulty": 1.0, "chainwork": "00".repeat(32),
                    }))
                },
                _ => Err(Some((-8, "Verbosity value out of range"))),
            }
        },
        "getrawtransaction" => {
            if state.rejects_block_hash && params.get(2).is_some() {
                return Err(Some((-1, "getrawtransaction \"txid\" ( verbose )")));
            }
            let txid = params[0].clone();
            let found = match params.get(2) {
                Some(block_hash) => height_of(state, block_hash).and_then(|height| {
                    state.blocks[(height - state.base) as usize]
                        .1
                        .iter()
                        .find(|tx| json!(txid_hex(tx)) == txid)
                        .cloned()
                }),
                None if state.lookup_error.is_some() => return Err(state.lookup_error),
                // Without a transaction index only the mempool is served.
                None => {
                    let mined = state.blocks.iter().flat_map(|(_, txs)| txs.iter());
                    let served = state.mempool.iter().chain(mined.filter(|_| state.has_txindex));
                    served.into_iter().find(|tx| json!(txid_hex(tx)) == txid).cloned()
                },
            };
            match found {
                Some(tx) => Ok(json!(tx_hex_of(&tx))),
                None => not_found,
            }
        },
        "gettxspendingprevout" => {
            if !state.has_spending_prevout {
                return Err(Some((-32601, "Method not found")));
            }
            let outpoint = &params[0][0];
            let spender = state.mempool.iter().find(|tx| {
                tx.inputs.iter().any(|input| {
                    json!(format!("{:?}", input.previous_output.hash.reversed())) == outpoint["txid"]
                        && json!(input.previous_output.index) == outpoint["vout"]
                })
            });
            let mut entry = json!({"txid": outpoint["txid"], "vout": outpoint["vout"]});
            if let Some(spender) = spender {
                entry["spendingtxid"] = json!(txid_hex(spender));
            }
            Ok(json!([entry]))
        },
        "getindexinfo" => state.index_info.clone(),
        "getrawmempool" => {
            let listed = state
                .listed_only
                .iter()
                .cloned()
                .chain(state.mempool.iter().map(txid_hex));
            Ok(json!(listed.collect::<Vec<_>>()))
        },
        _ => Err(Some((-32601, "Method not found"))),
    }
}

fn native_search(
    coin: &UtxoStandardCoin,
    swap: &Swap,
    cursor: Option<WatcherSearchCursor>,
) -> Result<WatcherSpendSearch, String> {
    let tx = serialize(&swap.payment).take();
    block_on(coin.watcher_search_for_swap_tx_spend(taker_search_input(&swap, &tx, cursor)))
}

fn getblock_calls(calls: &[String]) -> Vec<&String> { calls.iter().filter(|c| c.starts_with("getblock ")).collect() }

/// T: an output `gettxout` shows unspent is not spent, and nothing else is read.
#[test]
fn native_unspent_by_gettxout() {
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 2);
    daemon.state().unspent = true;
    let coin = daemon.coin();
    let found = native_search(&coin, &Swap::new(), None).unwrap();
    assert!(found.spend == WatcherSpend::NotSpent, "the expected spend");
    assert_eq!(daemon.take_calls().len(), 1, "gettxout only");
}

/// T: a claim mined at the start block, before the job started, is found; the claim and the refund read with and
/// without the transaction's hex.
#[test]
fn native_claim_mined_before_the_job_started_is_found() {
    for answers in [BlockAnswers::Decoded, BlockAnswers::DecodedWithoutHex] {
        let swap = Swap::new();
        let daemon = Daemon::new(START_BLOCK, START_BLOCK + 3);
        daemon.state().answers = answers;
        daemon.put(START_BLOCK, swap.spend(Some(SECRET)));
        let coin = daemon.coin();
        let found = native_search(&coin, &swap, None).unwrap();
        assert!(matches!(found.spend, WatcherSpend::Claimed(_)), "the expected spend");
        assert_eq!(found.cursor, None, "the found block is not taken as read");
    }
}

/// T: a spend in the mempool is found, through `gettxspendingprevout` and without it.
#[test]
fn native_spend_in_the_mempool_is_found() {
    for has_spending_prevout in [true, false] {
        let swap = Swap::new();
        let daemon = Daemon::new(START_BLOCK, START_BLOCK + 1);
        daemon.state().has_spending_prevout = has_spending_prevout;
        // An unrelated transaction first, then the refund.
        daemon.state().mempool = vec![swap.payment.clone(), swap.spend(None)];
        let coin = daemon.coin();
        let found = native_search(&coin, &swap, None).unwrap();
        assert!(matches!(found.spend, WatcherSpend::Refunded(_)), "the expected spend");
        let calls = daemon.take_calls();
        assert_eq!(
            calls.iter().any(|c| c.starts_with("getrawmempool")),
            !has_spending_prevout,
            "{calls:?}"
        );
    }
}

/// T: `gettxout` shows the output spent and no spend is found: not yet, never not spent; the next search reads
/// only the new blocks and finds the spend there.
#[test]
fn native_second_search_reads_only_new_blocks() {
    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 2);
    let coin = daemon.coin();
    let first = native_search(&coin, &swap, None).unwrap();
    assert!(
        first.spend == WatcherSpend::NotYet("the payment output is spent and its spend is not readable yet".to_owned()),
        "the expected spend"
    );
    let cursor = first.cursor.expect("the position read");
    assert_eq!(cursor.next_height, START_BLOCK + 3);
    assert_eq!(getblock_calls(&daemon.take_calls()).len(), 3);

    {
        let mut state = daemon.state();
        let next = START_BLOCK + 3;
        state.blocks.push((block_hash_at(next, 0), vec![swap.spend(None)]));
    }
    let second = native_search(&coin, &swap, Some(cursor)).unwrap();
    assert!(matches!(second.spend, WatcherSpend::Refunded(_)), "the expected spend");
    let calls = daemon.take_calls();
    let reads = getblock_calls(&calls);
    assert_eq!(reads.len(), 1, "{calls:?}");
    assert!(reads[0].contains(&block_hash_at(START_BLOCK + 3, 0)), "{calls:?}");
}

/// T: a block whose read fails, and a pruned block, are undetermined; so is a daemon that serves neither verbosity.
#[test]
fn native_unreadable_blocks_are_undetermined() {
    let swap = Swap::new();
    for case in ["failing", "pruned", "neither"] {
        let daemon = Daemon::new(START_BLOCK, START_BLOCK + 2);
        match case {
            "failing" => {
                daemon.state().failing.insert(START_BLOCK + 1);
            },
            "pruned" => {
                daemon.state().pruned.insert(START_BLOCK + 1);
            },
            _ => daemon.state().answers = BlockAnswers::Neither,
        }
        daemon.put(START_BLOCK + 2, swap.spend(Some(SECRET)));
        let coin = daemon.coin();
        let found = native_search(&coin, &swap, None).unwrap();
        assert!(
            matches!(&found.spend, WatcherSpend::Undetermined(e) if is_undetermined(e)),
            "{case}: {:?}",
            found.spend
        );
        let expected_next = if case == "neither" { None } else { Some(START_BLOCK + 1) };
        assert_eq!(
            found.cursor.map(|c| c.next_height),
            expected_next,
            "{case}: the blocks read before"
        );
    }
}

/// T: a daemon without verbosity 2 is read through the transaction ids and the block hash.
#[test]
fn native_daemon_without_verbosity_two_uses_the_fallback() {
    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 1);
    daemon.state().answers = BlockAnswers::IdsOnly;
    daemon.put(START_BLOCK + 1, swap.spend(Some(SECRET)));
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(matches!(found.spend, WatcherSpend::Claimed(_)), "the expected spend");
    let calls = daemon.take_calls();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("getblock ") && c.ends_with(",true]")),
        "{calls:?}"
    );
    assert!(calls
        .iter()
        .any(|c| c.starts_with("getrawtransaction ") && c.contains(&block_hash_at(START_BLOCK + 1, 0))));
}

/// T: a daemon without verbosity 2 that refuses the block-hash argument, with a transaction index: the block scan
/// reads each transaction by its identifier and finds the spend.
#[test]
fn native_daemon_without_the_block_hash_argument_finds_the_spend() {
    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 1);
    {
        let mut state = daemon.state();
        state.answers = BlockAnswers::IdsOnly;
        state.rejects_block_hash = true;
        state.has_txindex = true;
    }
    daemon.put(START_BLOCK + 1, swap.payment.clone());
    daemon.put(START_BLOCK + 1, swap.spend(Some(SECRET)));
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(matches!(found.spend, WatcherSpend::Claimed(_)), "the expected spend");
}

/// T: a spend whose branch item is another value that reads true is a refund on the daemon too (CRD ch.51, status
/// note of 2026-12-30 at the end of §51.6E).
#[test]
fn native_spend_with_another_true_branch_item_is_a_refund() {
    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK);
    daemon.put(START_BLOCK, refund_with_a_three_byte_branch_item(&swap));
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(matches!(found.spend, WatcherSpend::Refunded(_)), "the expected spend");
}

/// (u8) T: a claim whose branch item is a one-byte zero push is a claim for the watcher: in the taker-payment search
/// and in the maker-payment search (which has no secret hash) over two agreeing Electrum servers, and on the daemon
/// (CRD ch.51, status note of 2026-12-30 at the end of §51.6E).
#[test]
fn a_claim_with_a_one_byte_zero_branch_item_is_a_claim_for_the_watcher() {
    block_on(async {
        let servers = start_servers(2).await;
        let swap = Swap::new();
        let coin = utxo_coin_from_fields(adopted_fields(&[&servers[0], &servers[1]], None));
        let tx = serialize(&swap.payment).take();
        let redeem = swap.redeem();
        let claim = swap.claim_with_a_one_byte_zero_branch_item();
        show_history(&servers[0], &swap.payment, Some(&claim));
        show_history(&servers[1], &swap.payment, Some(&claim));
        let taker = coin
            .watcher_search_for_swap_tx_spend(taker_search_input(&swap, &tx, None))
            .await
            .unwrap();
        assert!(
            matches!(taker.spend, WatcherSpend::Claimed(_)),
            "the taker payment search"
        );
        let maker = coin
            .watcher_search_for_maker_payment_spend(maker_search_input(&tx, &redeem))
            .await
            .unwrap();
        assert!(
            matches!(maker.spend, WatcherSpend::Claimed(_)),
            "the maker payment search"
        );
    });

    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK);
    daemon.put(START_BLOCK, swap.claim_with_a_one_byte_zero_branch_item());
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(matches!(found.spend, WatcherSpend::Claimed(_)), "the daemon search");
}

/// T: a reorganization below the carried position is noticed by the carried block's hash, and the search reads
/// again from the start block, so a spend mined below the position is found.
#[test]
fn native_reorganization_below_the_cursor_still_finds_the_spend() {
    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 3);
    let coin = daemon.coin();
    let first = native_search(&coin, &swap, None).unwrap();
    let cursor = first.cursor.expect("the position read");
    {
        let mut state = daemon.state();
        // Blocks from START_BLOCK + 1 on are replaced, and the spend is mined in the new START_BLOCK + 1.
        for height in START_BLOCK + 1..=START_BLOCK + 3 {
            let index = (height - state.base) as usize;
            state.blocks[index] = (block_hash_at(height, 1), vec![]);
        }
        let index = 1;
        state.blocks[index].1.push(swap.spend(Some(SECRET)));
    }
    daemon.take_calls();
    let second = native_search(&coin, &swap, Some(cursor)).unwrap();
    assert!(matches!(second.spend, WatcherSpend::Claimed(_)), "the expected spend");
    let calls = daemon.take_calls();
    assert!(
        getblock_calls(&calls)[0].contains(&block_hash_at(START_BLOCK, 0)),
        "read again from the start block: {calls:?}"
    );
}

/// T: the maker-payment search on the daemon refuses a payment whose output 0 does not pay the redeem script, and
/// asks the daemon nothing; with the right redeem script it finds the claim.
#[test]
fn native_maker_payment_search() {
    let swap = Swap::new();
    let daemon = Daemon::new(START_BLOCK, START_BLOCK);
    daemon.put(START_BLOCK, swap.spend(Some(SECRET)));
    let coin = daemon.coin();
    let tx = serialize(&swap.payment).take();
    let other_redeem = [0x51; 20];
    let found = block_on(coin.watcher_search_for_maker_payment_spend(maker_search_input(&tx, &other_redeem))).unwrap();
    assert!(
        found.spend == WatcherSpend::Refused("output 0 of the maker payment does not pay the redeem script".to_owned()),
        "the expected spend"
    );
    assert!(daemon.take_calls().is_empty());
    let redeem = swap.redeem();
    let found = block_on(coin.watcher_search_for_maker_payment_spend(maker_search_input(&tx, &redeem))).unwrap();
    assert!(matches!(found.spend, WatcherSpend::Claimed(_)), "the expected spend");
}

/// T: the payment fetches on the daemon: its not-found answer is not yet; any other error answer (a daemon still
/// loading its block index) is undetermined, without the daemon's text.
#[test]
fn native_fetch_errors() {
    let swap = PaymentSwap::new();
    let redeem = swap.redeem();
    let payment = swap.payment(&swap.taker, &redeem);
    let template = swap.refund_template(&redeem);
    let not_yet = WatcherAnswer::NotYet("the transaction is not found yet".to_owned());
    let undetermined =
        WatcherAnswer::Undetermined(swap_evidence::undetermined("the read of the transaction failed", &[]));
    for (error, expected) in [
        ((-5, "No such mempool or blockchain transaction"), not_yet),
        ((-28, "Loading block index..."), undetermined),
    ] {
        let daemon = Daemon::new(START_BLOCK, START_BLOCK);
        daemon.state().lookup_error = Some(error);
        let coin = daemon.coin();
        let taker = block_on(
            coin.watcher_validate_taker_payment(swap.input(&payment, template.clone(), 1, false))
                .compat(),
        )
        .unwrap();
        assert_eq!(taker, expected, "the taker payment, {error:?}");
        let maker = block_on(coin.watcher_fetch_maker_payment(payment.hash().reversed().take())).unwrap();
        assert_eq!(maker, expected, "the maker payment, {error:?}");
    }
}

/// T: a listed mempool transaction that the daemon no longer knows is skipped and the spend is still found among
/// the others; a spending transaction that `gettxspendingprevout` names and that is no longer known is not yet; any
/// other failed read is undetermined.
#[test]
fn native_mempool_transaction_that_left_is_skipped() {
    let swap = Swap::new();
    let left = "ab".repeat(32);
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 1);
    {
        let mut state = daemon.state();
        state.has_spending_prevout = false;
        state.listed_only = vec![left.clone()];
        state.mempool = vec![swap.payment.clone(), swap.spend(None)];
    }
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(matches!(found.spend, WatcherSpend::Refunded(_)), "the expected spend");
    assert!(daemon
        .take_calls()
        .contains(&format!("getrawtransaction [\"{left}\",0]")));

    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 1);
    {
        let mut state = daemon.state();
        state.mempool = vec![swap.spend(None)];
        state.lookup_error = Some((-5, "No such mempool or blockchain transaction"));
    }
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(
        found.spend == WatcherSpend::NotYet("the payment output is spent and its spend is not readable yet".to_owned()),
        "the expected spend"
    );

    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 1);
    {
        let mut state = daemon.state();
        state.has_spending_prevout = false;
        state.listed_only = vec![left];
        state.mempool = vec![swap.spend(None)];
        state.lookup_error = Some((-28, "Loading block index..."));
    }
    let coin = daemon.coin();
    let found = native_search(&coin, &swap, None).unwrap();
    assert!(
        matches!(&found.spend, WatcherSpend::Undetermined(e) if is_undetermined(e)),
        "the expected spend"
    );
}

/// A coin of the family that holds its private key opts in to watching (CRD ch.09 §9.10B B1).
#[test]
fn the_families_answer_the_watcher_methods_and_opt_in() {
    let (client, _server) = fee_server(|_| {});
    let coin = utxo_coin_from_fields(family_fields(Family::Utxo, client));
    assert!(coin.is_supported_by_watchers());
}

// ---------- the transaction-index detection ----------

const DETECTED_AT: u64 = 1_700_000_000;

fn detect(coin: &UtxoStandardCoin, now: u64) -> WatcherTxIndex {
    block_on(utxo_common::watcher_tx_index_at(coin.as_ref(), now))
}

/// T: `getindexinfo` decides where the daemon has it: a synced index is kept; an index not synced, an answer without
/// `txindex` and a transport failure are not.
#[test]
fn tx_index_by_getindexinfo() {
    let cases: Vec<(DaemonAnswer, WatcherTxIndex)> = vec![
        (
            Ok(json!({"txindex": {"synced": true, "best_block_height": 5}})),
            WatcherTxIndex::Kept,
        ),
        (
            Ok(json!({"txindex": {"synced": false, "best_block_height": 2}})),
            WatcherTxIndex::NotKept(WatcherTxIndexGap::IndexNotSynced),
        ),
        (
            Ok(json!({"basicblockfilterindex": {"synced": true, "best_block_height": 5}})),
            WatcherTxIndex::NotKept(WatcherTxIndexGap::NoIndex),
        ),
        (Err(None), WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed)),
    ];
    for (index_info, expected) in cases {
        let daemon = Daemon::new(START_BLOCK, START_BLOCK + 20);
        daemon.state().index_info = index_info;
        let coin = daemon.coin();
        assert_eq!(detect(&coin, DETECTED_AT), expected);
        assert_eq!(daemon.take_calls().len(), 1, "getindexinfo only");
    }
}

/// A transaction with `outputs` outputs, told apart from the others by `seed`.
fn probe_tx(seed: u8, outputs: usize) -> UtxoTx {
    let mut tx = payment_to(&[seed], 1_000);
    tx.inputs[0].previous_output.hash = [seed; 32].into();
    for _ in 1..outputs {
        tx.outputs.push(tx.outputs[0].clone());
    }
    tx
}

/// The probe's lookup of `tx` by its identifier alone.
fn lookup_of(tx: &UtxoTx) -> String { format!("getrawtransaction [\"{}\",0]", txid_hex(tx)) }

/// The probe's `gettxout` of output `n` of `tx` against the chain state alone.
fn chain_txout_of(tx: &UtxoTx, n: usize) -> String { format!("gettxout [\"{}\",{n},false]", txid_hex(tx)) }

/// Every lookup of a transaction by its identifier alone among `calls`.
fn lookups(calls: &[String]) -> Vec<&String> {
    calls
        .iter()
        .filter(|c| c.starts_with("getrawtransaction ") && c.ends_with(",0]"))
        .collect()
}

/// T: a daemon without `getindexinfo` is probed with a lookup by identifier alone of a transaction mined
/// [`utxo_common::WATCHER_TX_INDEX_PROBE_DEPTH`] blocks below the tip whose outputs are all spent: served is kept,
/// refused (-5) is not. The immature coinbase of that block is never tried. With verbosity 2, and on a daemon without
/// verbosity 2 that refuses the block-hash argument: there the candidate is read by its identifier alone, and its
/// refusal answers "no index" at once.
#[test]
fn tx_index_by_the_lookup_probe() {
    let tip = START_BLOCK + 20;
    let probed = tip - utxo_common::WATCHER_TX_INDEX_PROBE_DEPTH;
    let coinbase = probe_tx(1, 1);
    let candidate = probe_tx(2, 1);
    for answers in [BlockAnswers::Decoded, BlockAnswers::IdsOnly] {
        for (has_txindex, expected) in [
            (true, WatcherTxIndex::Kept),
            (false, WatcherTxIndex::NotKept(WatcherTxIndexGap::NoIndex)),
        ] {
            let daemon = Daemon::new(START_BLOCK, tip);
            let old_daemon = answers == BlockAnswers::IdsOnly;
            {
                let mut state = daemon.state();
                state.answers = answers;
                state.has_txindex = has_txindex;
                state.rejects_block_hash = old_daemon;
            }
            daemon.put(probed, coinbase.clone());
            daemon.put(probed, candidate.clone());
            let coin = daemon.coin();
            assert_eq!(detect(&coin, DETECTED_AT), expected);
            let calls = daemon.take_calls();
            // On the old daemon the candidate is read by its identifier, then (with an index) looked up again.
            let reads = if old_daemon && has_txindex { 2 } else { 1 };
            assert_eq!(lookups(&calls), vec![&lookup_of(&candidate); reads], "{calls:?}");
            assert_eq!(
                calls.contains(&chain_txout_of(&candidate, 0)),
                !(old_daemon && !has_txindex),
                "{calls:?}"
            );
            assert!(
                !calls
                    .iter()
                    .any(|c| c.starts_with("getrawtransaction ") && c.contains(",0,\"")),
                "no read with a block hash: {calls:?}"
            );
            assert!(!calls.contains(&chain_txout_of(&coinbase, 0)), "{calls:?}");
            assert!(calls.contains(&format!("getblockhash [{probed}]")), "{calls:?}");
        }
    }
    assert_eq!(
        WatcherTxIndexGap::NoIndex.reason(),
        "the coin's daemon keeps no transaction index"
    );
}

/// T: a candidate with an unspent output is skipped and a deeper one is used; within a block the transactions with
/// fewer outputs are tried first.
#[test]
fn tx_index_probe_skips_transactions_with_unspent_outputs() {
    let tip = START_BLOCK + 20;
    let probed = tip - utxo_common::WATCHER_TX_INDEX_PROBE_DEPTH;
    let two_outputs = probe_tx(2, 2);
    let one_output = probe_tx(3, 1);
    let deeper = probe_tx(5, 1);
    let daemon = Daemon::new(START_BLOCK, tip);
    {
        let mut state = daemon.state();
        state.has_txindex = true;
        state.unspent_outputs.insert((txid_hex(&two_outputs), 1));
        state.unspent_outputs.insert((txid_hex(&one_output), 0));
    }
    daemon.put(probed, probe_tx(1, 1));
    daemon.put(probed, two_outputs.clone());
    daemon.put(probed, one_output.clone());
    daemon.put(probed - 1, probe_tx(4, 1));
    daemon.put(probed - 1, deeper.clone());
    let coin = daemon.coin();
    assert_eq!(detect(&coin, DETECTED_AT), WatcherTxIndex::Kept);
    let calls = daemon.take_calls();
    assert_eq!(lookups(&calls), vec![&lookup_of(&deeper)], "{calls:?}");
    let position = |call: String| calls.iter().position(|c| *c == call).expect("the call");
    assert!(position(chain_txout_of(&one_output, 0)) < position(chain_txout_of(&two_outputs, 0)));
    assert!(position(chain_txout_of(&two_outputs, 1)) < position(chain_txout_of(&deeper, 0)));
}

/// T: a coinbase counts only when it is more than 100 blocks deep: a chain whose blocks hold only immature
/// coinbases has no candidate, and a spent mature coinbase is accepted.
#[test]
fn tx_index_probe_takes_only_a_mature_coinbase() {
    let tip = 300;
    let immature: Vec<UtxoTx> = (10..=100u64).map(|depth| probe_tx(depth as u8, 1)).collect();
    let mature = probe_tx(201, 1);
    for with_mature in [false, true] {
        let daemon = Daemon::new(1, tip);
        daemon.state().has_txindex = true;
        for (depth, tx) in (10..=100u64).zip(&immature) {
            daemon.put(tip - depth, tx.clone());
        }
        if with_mature {
            daemon.put(tip - 101, mature.clone());
        }
        let coin = daemon.coin();
        let expected = match with_mature {
            true => WatcherTxIndex::Kept,
            false => WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed),
        };
        assert_eq!(detect(&coin, DETECTED_AT), expected);
        let calls = daemon.take_calls();
        let txouts: Vec<&String> = calls.iter().filter(|c| c.starts_with("gettxout ")).collect();
        match with_mature {
            true => {
                assert_eq!(txouts, vec![&chain_txout_of(&mature, 0)], "only the mature coinbase");
                assert_eq!(lookups(&calls), vec![&lookup_of(&mature)]);
            },
            false => {
                assert!(txouts.is_empty(), "{txouts:?}");
                assert!(lookups(&calls).is_empty(), "{calls:?}");
            },
        }
    }
}

/// T: no candidate within the depth fails: the search reads [`utxo_common::WATCHER_TX_INDEX_PROBE_SPAN`] blocks
/// and no deeper.
#[test]
fn tx_index_probe_without_a_candidate_within_its_depth_fails() {
    let tip = 300;
    let deepest = tip - utxo_common::WATCHER_TX_INDEX_PROBE_DEPTH - (utxo_common::WATCHER_TX_INDEX_PROBE_SPAN - 1);
    let daemon = Daemon::new(1, tip);
    daemon.state().has_txindex = true;
    daemon.put(deepest - 1, probe_tx(1, 1));
    daemon.put(deepest - 1, probe_tx(2, 1));
    let coin = daemon.coin();
    assert_eq!(
        detect(&coin, DETECTED_AT),
        WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed)
    );
    let calls = daemon.take_calls();
    assert!(calls.contains(&format!("getblockhash [{deepest}]")), "{calls:?}");
    assert!(!calls.contains(&format!("getblockhash [{}]", deepest - 1)), "{calls:?}");
    assert!(lookups(&calls).is_empty(), "{calls:?}");
}

/// T: the probe stops when its budget of daemon calls is spent before it finds a candidate, and fails.
#[test]
fn tx_index_probe_stops_at_its_budget() {
    let tip = 300;
    let daemon = Daemon::new(1, tip);
    {
        let mut state = daemon.state();
        state.has_txindex = true;
        state.unspent = true;
    }
    for height in 1..=tip {
        for seed in 0..3 {
            daemon.put(height, probe_tx(seed, 1));
        }
    }
    let coin = daemon.coin();
    assert_eq!(
        detect(&coin, DETECTED_AT),
        WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed)
    );
    let calls = daemon.take_calls();
    // `getindexinfo` and `getblockcount`, then the search's budget.
    assert_eq!(
        calls.len() as u32,
        2 + utxo_common::WATCHER_TX_INDEX_PROBE_BUDGET,
        "{:?}",
        &calls[calls.len() - 3..]
    );
    assert!(lookups(&calls).is_empty());
}

/// T: the answer is kept for its time and asked again after it, so a "no" turns into a "yes" once the daemon has
/// built its index.
#[test]
fn tx_index_answer_is_cached_for_its_time() {
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 20);
    daemon.state().index_info = Ok(json!({"txindex": {"synced": false, "best_block_height": 2}}));
    let coin = daemon.coin();
    let not_synced = WatcherTxIndex::NotKept(WatcherTxIndexGap::IndexNotSynced);
    assert_eq!(detect(&coin, DETECTED_AT), not_synced);
    assert_eq!(daemon.take_calls().len(), 1);

    daemon.state().index_info = Ok(json!({"txindex": {"synced": true, "best_block_height": 20}}));
    let later = DETECTED_AT + utxo_common::WATCHER_TX_INDEX_CACHE_SECS - 1;
    assert_eq!(detect(&coin, later), not_synced, "the kept answer");
    assert!(daemon.take_calls().is_empty(), "no daemon call within the time");

    let after = DETECTED_AT + utxo_common::WATCHER_TX_INDEX_CACHE_SECS;
    assert_eq!(detect(&coin, after), WatcherTxIndex::Kept);
    assert_eq!(daemon.take_calls().len(), 1, "asked again after the time");
}

/// T: a failed detection is kept for the shorter time only.
#[test]
fn tx_index_failed_detection_is_asked_again_sooner() {
    let daemon = Daemon::new(START_BLOCK, START_BLOCK + 20);
    daemon.state().index_info = Err(None);
    let coin = daemon.coin();
    let failed = WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed);
    assert_eq!(detect(&coin, DETECTED_AT), failed);
    assert_eq!(daemon.take_calls().len(), 1);

    daemon.state().index_info = Ok(json!({"txindex": {"synced": true, "best_block_height": 20}}));
    let later = DETECTED_AT + utxo_common::WATCHER_TX_INDEX_FAILED_CACHE_SECS - 1;
    assert_eq!(detect(&coin, later), failed, "the kept answer");
    assert!(daemon.take_calls().is_empty(), "no daemon call within the time");

    let after = DETECTED_AT + utxo_common::WATCHER_TX_INDEX_FAILED_CACHE_SECS;
    assert_eq!(detect(&coin, after), WatcherTxIndex::Kept);
    assert_eq!(daemon.take_calls().len(), 1, "asked again after the shorter time");
}

/// T: a probe that finds no candidate within its span is kept for the longer time, not asked again after the
/// shorter one.
#[test]
fn tx_index_no_candidate_is_kept_for_the_longer_time() {
    let daemon = Daemon::new(1, 30);
    let coin = daemon.coin();
    let failed = WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed);
    assert_eq!(detect(&coin, DETECTED_AT), failed);
    assert!(daemon.take_calls().len() > 2, "the search ran");

    let later = DETECTED_AT + utxo_common::WATCHER_TX_INDEX_CACHE_SECS - 1;
    assert!(later >= DETECTED_AT + utxo_common::WATCHER_TX_INDEX_FAILED_CACHE_SECS);
    assert_eq!(detect(&coin, later), failed, "the kept answer");
    assert!(daemon.take_calls().is_empty(), "no daemon call within the longer time");

    let after = DETECTED_AT + utxo_common::WATCHER_TX_INDEX_CACHE_SECS;
    assert_eq!(detect(&coin, after), failed);
    assert!(!daemon.take_calls().is_empty(), "asked again after the longer time");
}

/// T: a coin read through Electrum serves the lookups without a call.
#[test]
fn tx_index_over_electrum_without_a_call() {
    let (client, server) = electrum_client_over_stub(|_| {});
    let coin = utxo_coin_from_fields(family_fields(Family::Utxo, UtxoRpcClientEnum::Electrum(client)));
    let before = server.request_messages().len();
    assert_eq!(block_on(coin.watcher_tx_index()), WatcherTxIndex::Kept);
    assert_eq!(server.request_messages().len(), before, "no request");
}
