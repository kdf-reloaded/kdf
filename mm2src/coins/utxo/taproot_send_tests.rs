//! CRD ch.38 R38.6.2a: a withdraw to a Taproot address, send only. A coin opts in with `segwit`, a `bech32_hrp` and
//! `taproot_send`; every other coin refuses such an address by name, and the paths that take no Taproot address
//! refuse it by name also on a coin that opts in. No network: the unspent list is mocked and the RPC client is never
//! asked.

use super::*;
use crate::qrc20::{CapabilityProbes, HistoryAbort, Qrc20Coin, Qrc20CoinFields};
use crate::utxo::qtum::{self, QtumCoin, QtumDelegationOps, QtumDelegationRequest};
use crate::{DelegationError, VerificationError, WithdrawError};
use keys::SegwitAddress;
use serialization::serialize;

/// The program of the Taproot vector of BIP-350, `bc1p0xlx…`.
const PROGRAM: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
const TAPROOT_BC: &str = "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0";
const TAPROOT_TB: &str = "tb1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vq47zagq";
const TAPROOT_BCRT: &str = "bcrt1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqc8gma6";
/// The invalid vector of BIP-350 with an unknown human-readable part.
const TAPROOT_TC: &str = "tc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vq5zuyut";

/// A Bitcoin-like coin `BTC` with prefix `bc`: a plain (not Zcash) version 2 transaction at 1,000 per kilobyte, a
/// legacy or a segwit sender, `segwit` on and `taproot_send` as given.
fn btc_fields(segwit_sender: bool, taproot_send: bool) -> UtxoCoinFields {
    btc_fields_with_hrp(segwit_sender, taproot_send, "bc")
}

fn btc_fields_with_hrp(segwit_sender: bool, taproot_send: bool, hrp: &str) -> UtxoCoinFields {
    let mut fields =
        utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(native_client_for_test()), None, segwit_sender);
    let conf = &mut fields.conf;
    conf.ticker = "BTC".to_owned();
    conf.pub_addr_prefix = 0;
    conf.p2sh_addr_prefix = 5;
    conf.bech32_hrp = Some(hrp.to_owned());
    conf.segwit = true;
    conf.taproot_send = taproot_send;
    conf.zcash = false;
    conf.overwintered = false;
    conf.tx_version = 2;
    conf.version_group_id = 0;
    conf.consensus_branch_id = 0;
    conf.sign_message_prefix = Some("Bitcoin Signed Message:\n".to_owned());
    if let DerivationMethod::Iguana(ref mut my_address) = fields.derivation_method {
        my_address.prefix = 0;
        my_address.hrp = segwit_sender.then(|| hrp.to_owned());
    }
    fields.tx_fee = TxFee::FixedPerKb(1000);
    fields
}

fn btc_coin(segwit_sender: bool, taproot_send: bool) -> UtxoStandardCoin {
    utxo_coin_from_fields(btc_fields(segwit_sender, taproot_send))
}

fn withdraw_req(to: &str) -> WithdrawRequest {
    WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: to.to_owned(),
        coin: "BTC".into(),
        max: false,
        fee: None,
    }
}

/// One unspent output of 10 coins of the sender.
fn mock_one_unspent() {
    UtxoStandardCoin::get_unspent_ordered_list.mock_safe(|coin, _| {
        let cache = block_on(coin.as_ref().recently_spent_outpoints.lock());
        let unspents = vec![UnspentInfo {
            outpoint: OutPoint {
                hash: 1.into(),
                index: 0,
            },
            value: 1_000_000_000,
            height: Default::default(),
            confirmation: UnspentConfirmation::NotKnown,
        }];
        MockResult::Return(Box::pin(futures::future::ok((unspents, cache))))
    });
}

fn invalid_address_text(error: WithdrawError) -> String {
    match error {
        WithdrawError::InvalidAddress(text) => text,
        other => panic!("expected an invalid-address error, got {other:?}"),
    }
}

/// The version 0 script-hash address of the same 32 bytes as the Taproot vector.
fn p2wsh_of_program() -> String {
    let mut hash = AddressHashEnum::default_witness_script_hash();
    hash.copy_from_slice(&hex::decode(PROGRAM).unwrap());
    SegwitAddress::new(&hash, "bc".to_owned()).to_string()
}

/// The size the builder counts for `tx` from a sender of `format`: the transaction without its signatures, with the
/// signature allowance of [`utxo_common::tx_size_in_v_bytes`].
fn counted_size(format: &UtxoAddressFormat, tx: &UtxoTx) -> usize {
    let mut unsigned = tx.clone();
    for input in unsigned.inputs.iter_mut() {
        input.script_sig = Default::default();
        input.script_witness = Vec::new();
    }
    utxo_common::tx_size_in_v_bytes(format, &unsigned)
}

/// A withdraw of 1 coin to `to`: the transaction and its fee in base units.
fn withdraw_to(coin: &UtxoStandardCoin, to: &str) -> (UtxoTx, u64) {
    let details = coin.withdraw(withdraw_req(to)).wait().unwrap();
    let tx: UtxoTx = deserialize(details.tx_hex.as_slice()).unwrap();
    let fee = match details.fee_details {
        Some(TxFeeDetails::Utxo(fee)) => sat_from_big_decimal(&fee.amount, 8).unwrap(),
        other => panic!("expected a UTXO fee, got {other:?}"),
    };
    (tx, fee)
}

/// R38.6.2a items 4, 5 (a) and 9 with a legacy and a segwit sender: the output is `OP_1 <program>`, 43 bytes as an
/// output, and the size and the fee come from the built transaction, the same as for a version 0 script-hash output
/// of the same 32 bytes, which keeps its `OP_0` script. At 1,000 per kilobyte the fee is the counted size of the
/// transaction without its change output plus the builder's allowance of 34 bytes for the change output
/// (`P2PKH_OUTPUT_LEN`, R38.6.6b); a segwit sender's change output is 31 bytes, so its fee is 3 above the counted
/// size of the whole transaction, for every destination alike.
#[test]
fn withdraw_to_taproot_pays_op_1_with_the_fee_of_the_built_transaction() {
    mock_one_unspent();
    let taproot_script = format!("5120{PROGRAM}");
    let p2wsh_script = format!("0020{PROGRAM}");
    let p2wsh = p2wsh_of_program();

    // (sender is segwit, sender format, counted size without the change output, with it, fee)
    for (segwit_sender, format, without_change, whole, expected_fee) in [
        (false, UtxoAddressFormat::Standard, 201u64, 235u64, 235u64),
        (true, UtxoAddressFormat::Segwit, 122, 153, 156),
    ] {
        let coin = btc_coin(segwit_sender, true);

        let (tx, fee) = withdraw_to(&coin, TAPROOT_BC);
        assert_eq!(tx.outputs.len(), 2, "the payment and the change");
        assert_eq!(hex::encode(&tx.outputs[0].script_pubkey), taproot_script);
        assert_eq!(tx.outputs[0].value, 100_000_000);
        assert_eq!(serialize(&tx.outputs[0]).len(), 43);
        let mut payment_only = tx.clone();
        payment_only.outputs.truncate(1);
        let counted_without_change = counted_size(&format, &payment_only) as u64;
        assert_eq!(counted_without_change, without_change, "segwit sender: {segwit_sender}");
        assert_eq!(
            counted_size(&format, &tx) as u64,
            whole,
            "segwit sender: {segwit_sender}"
        );
        assert_eq!(
            fee,
            counted_without_change + P2PKH_OUTPUT_LEN,
            "segwit sender: {segwit_sender}"
        );
        assert_eq!(fee, expected_fee, "segwit sender: {segwit_sender}");

        // A version 0 address of the same 32 bytes: an `OP_0` script, the same size and the same fee.
        let (v0_tx, v0_fee) = withdraw_to(&coin, &p2wsh);
        assert_eq!(hex::encode(&v0_tx.outputs[0].script_pubkey), p2wsh_script);
        assert_eq!(serialize(&v0_tx.outputs[0]).len(), 43);
        assert_eq!(counted_size(&format, &v0_tx) as u64, whole);
        assert_eq!(v0_fee, fee);
    }
}

/// R38.6.2a item 3: `output_script` writes a version 1 program as `OP_1 <program>` also for an address of the
/// Standard format and for the P2PKH and P2SH script types; a legacy address keeps its P2PKH script and a version 0
/// segwit address its `OP_0` script.
#[test]
fn output_script_writes_a_v1_program_as_op_1_in_every_format() {
    let mut program = AddressHashEnum::WitnessV1Program(Default::default());
    program.copy_from_slice(&hex::decode(PROGRAM).unwrap());
    let standard_v1 = Address {
        prefix: 0,
        t_addr_prefix: 0,
        hrp: None,
        hash: program,
        checksum_type: ChecksumType::DSHA256,
        addr_format: UtxoAddressFormat::Standard,
    };
    for script_type in [ScriptType::P2PKH, ScriptType::P2SH] {
        assert_eq!(
            hex::encode(output_script(&standard_v1, script_type).to_bytes()),
            format!("5120{PROGRAM}"),
            "{script_type:?}"
        );
    }

    let legacy = btc_coin(false, true).as_ref().derivation_method.unwrap_iguana().clone();
    let legacy_hash = hex::encode(legacy.hash.to_vec());
    assert_eq!(
        hex::encode(output_script(&legacy, ScriptType::P2PKH).to_bytes()),
        format!("76a914{legacy_hash}88ac")
    );

    let p2wsh = Address::from_segwitaddress(&p2wsh_of_program(), ChecksumType::DSHA256, 0, 0).unwrap();
    assert_eq!(
        hex::encode(output_script(&p2wsh, ScriptType::P2PKH).to_bytes()),
        format!("0020{PROGRAM}")
    );
}

/// R38.6.2a item 5: the Taproot address under the test and regtest prefixes is paid by a coin of that prefix.
#[test]
fn withdraw_to_taproot_under_the_test_and_regtest_prefixes() {
    mock_one_unspent();
    for (hrp, address) in [("tb", TAPROOT_TB), ("bcrt", TAPROOT_BCRT)] {
        let coin = utxo_coin_from_fields(btc_fields_with_hrp(false, true, hrp));
        let (tx, _) = withdraw_to(&coin, address);
        assert_eq!(hex::encode(&tx.outputs[0].script_pubkey), format!("5120{PROGRAM}"));
        let validated = coin.validate_address(address);
        assert!(validated.is_valid, "{hrp}: {:?}", validated.reason);
    }
}

/// R38.6.2a item 5 (b): `validateaddress` of a coin that opts in answers that the address is valid.
#[test]
fn validate_address_takes_taproot_on_a_coin_that_opts_in() {
    let coin = btc_coin(false, true);
    let validated = coin.validate_address(TAPROOT_BC);
    assert!(validated.is_valid, "{:?}", validated.reason);
    assert_eq!(validated.reason, None);
}

/// R38.6.2a items 1 and 6: without the key, and with the key but without `segwit` or without a `bech32_hrp`, the
/// withdraw is refused with the invalid-address error and `validateaddress` answers not valid, both with the reason
/// that Taproot addresses are not enabled for the coin.
#[test]
fn a_coin_that_does_not_opt_in_refuses_taproot_by_name() {
    let without_key = btc_fields(false, false);
    let mut without_segwit = btc_fields(false, true);
    without_segwit.conf.segwit = false;
    let mut without_hrp = btc_fields(false, true);
    without_hrp.conf.bech32_hrp = None;

    for (case, fields) in [
        ("without the key", without_key),
        ("without segwit", without_segwit),
        ("without a bech32_hrp", without_hrp),
    ] {
        assert!(!fields.conf.sends_to_taproot(), "{case}");
        let coin = utxo_coin_from_fields(fields);

        let error = coin.withdraw(withdraw_req(TAPROOT_BC)).wait().unwrap_err().into_inner();
        let text = invalid_address_text(error);
        assert!(
            text.ends_with("Taproot addresses are not enabled for BTC"),
            "{case}: {text}"
        );

        let validated = coin.validate_address(TAPROOT_BC);
        assert!(!validated.is_valid, "{case}");
        let reason = validated.reason.unwrap();
        assert!(
            reason.ends_with("Taproot addresses are not enabled for BTC"),
            "{case}: {reason}"
        );
    }
}

/// R38.6.2a item 5: on a coin that opts in, a Taproot address of another prefix is refused by the check of the prefix,
/// as a version 0 address is; this covers the invalid BIP-350 vector with the unknown prefix `tc`.
#[test]
fn a_taproot_address_of_another_prefix_is_refused_by_the_prefix_check() {
    mock_one_unspent();
    let coin = btc_coin(false, true);
    for (address, hrp) in [(TAPROOT_TB, "tb"), (TAPROOT_BCRT, "bcrt"), (TAPROOT_TC, "tc")] {
        let expected = format!("Address hrp {hrp} is not a valid hrp for BTC");
        let error = coin.withdraw(withdraw_req(address)).wait().unwrap_err().into_inner();
        let text = invalid_address_text(error);
        assert!(text.ends_with(&expected), "{address}: {text}");

        let validated = coin.validate_address(address);
        assert!(!validated.is_valid, "{address}");
        assert!(validated.reason.unwrap().ends_with(&expected), "{address}");
    }
}

/// R38.6.2a items 2 and 6: the reasons of the decoder reach the caller of `withdraw` and `validateaddress`; a string
/// that is no address keeps its old answer. A version 0 address with the Bech32m checksum, accepted before, is
/// refused.
#[test]
fn the_witness_version_reasons_reach_the_caller() {
    let coin = btc_coin(false, true);
    let named = [
        (
            "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqh2y7hd",
            "a witness version 1 (Taproot) address must use the Bech32m checksum, but Bech32 was found",
        ),
        (
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kemeawh",
            "a witness version 0 address must use the Bech32 checksum, but Bech32m was found",
        ),
        (
            "bc1pw508d6qejxtdg4y5r3zarvary0c5xw7kw508d6qejxtdg4y5r3zarvary0c5xw7kt5nd6y",
            "a witness version 1 (Taproot) program must be 32 bytes long: length=40",
        ),
        (
            "bc1zw508d6qejxtdg4y5r3zarvaryvaxxpcs",
            "unsupported witness version 2 (only witness versions 0 and 1 are supported)",
        ),
        (
            "BC130XLXVLHEMJA6C4DQV22UAPCTQUPFHLXM9H8Z3K2E72Q4K9HCZ7VQ7ZWS8R",
            "invalid witness script version: 17",
        ),
    ];
    for (address, reason) in named {
        let expected = format!("Invalid address: {address}: {reason}");
        let error = coin.withdraw(withdraw_req(address)).wait().unwrap_err().into_inner();
        let text = invalid_address_text(error);
        assert!(text.ends_with(&expected), "{address}: {text}");
        let validated = coin.validate_address(address);
        assert!(!validated.is_valid, "{address}");
        assert!(validated.reason.unwrap().ends_with(&expected), "{address}");
    }

    // Not an address, and a malformed Bech32 string: the old text.
    for address in ["notanaddress", "bc1gmk9yu"] {
        let validated = coin.validate_address(address);
        assert!(!validated.is_valid);
        let reason = validated.reason.unwrap();
        assert!(reason.ends_with(&format!("Invalid address: {address}")), "{reason}");
    }
}

/// R38.6.2a item 7: `convertaddress` from a Taproot address is refused by name, in the UTXO form, also on a coin
/// that opts in.
#[test]
fn convert_address_refuses_taproot() {
    let coin = btc_coin(false, true);
    for format in [json!({"format": "segwit"}), json!({"format": "standard"})] {
        let error = coin.convert_to_address(TAPROOT_BC, format).unwrap_err();
        assert!(
            error.ends_with(&format!("A Taproot address cannot be converted: {TAPROOT_BC}")),
            "{error}"
        );
    }
}

/// R38.6.2a item 7: `convertaddress` of the Qtum form refuses a Taproot address by name, whatever the target format,
/// and a Taproot program is no contract address.
#[test]
fn qtum_convert_address_refuses_taproot() {
    let mut fields = btc_fields_with_hrp(false, true, "qc");
    fields.conf.ticker = "QTUM".to_owned();
    let coin = QtumCoin::from(UtxoArc::new(fields));
    let mut hash = AddressHashEnum::WitnessV1Program(Default::default());
    hash.copy_from_slice(&hex::decode(PROGRAM).unwrap());
    let taproot = SegwitAddress::new(&hash, "qc".to_owned()).to_string();

    for format in [json!({"format": "wallet"}), json!({"format": "contract"})] {
        let error = MmCoin::convert_to_address(&coin, &taproot, format).unwrap_err();
        assert!(
            error.ends_with(&format!("A Taproot address cannot be converted: {taproot}")),
            "{error}"
        );
    }

    let address = Address::from_segwitaddress(&taproot, ChecksumType::DSHA256, 0, 0).unwrap();
    let error = qtum::contract_addr_from_utxo_addr(address).unwrap_err().into_inner();
    assert_eq!(error.script_hash_type, "Taproot");
}

/// R38.6.2a item 7: a message is not verified against a Taproot address, also on a coin that opts in; the own
/// address still verifies.
#[test]
fn message_verification_refuses_taproot() {
    let coin = btc_coin(false, true);
    let signature = coin.sign_message("taproot").unwrap();
    let error = coin
        .verify_message(&signature, "taproot", TAPROOT_BC)
        .unwrap_err()
        .into_inner();
    match error {
        VerificationError::AddressDecodingError(text) => {
            assert_eq!(text, "Message verification against a Taproot address is not supported")
        },
        other => panic!("expected an address error, got {other:?}"),
    }
    let my_address = coin.my_address().unwrap();
    assert!(coin.verify_message(&signature, "taproot", &my_address).unwrap());
}

/// R38.6.2a item 7: a QRC20 token withdraw and a delegation turn the destination into the 20-byte hash of a contract
/// call; both refuse a Taproot address by name, also when the coin opts in.
#[test]
fn contract_call_paths_refuse_taproot() {
    let token = Qrc20Coin(Arc::new(Qrc20CoinFields {
        utxo: btc_fields(false, true),
        platform: "QTUM".to_owned(),
        contract_address: Default::default(),
        swap_contract_address: Default::default(),
        fallback_swap_contract: None,
        history_abort: HistoryAbort::new(),
        capability_probes: CapabilityProbes::new(),
    }));
    let error = token
        .withdraw(withdraw_req(TAPROOT_BC))
        .wait()
        .unwrap_err()
        .into_inner();
    assert_eq!(
        invalid_address_text(error),
        "A QRC20 token withdraw cannot pay to a Taproot address"
    );

    let qtum = QtumCoin::from(UtxoArc::new(btc_fields(false, true)));
    let request = QtumDelegationRequest {
        address: TAPROOT_BC.to_owned(),
        fee: None,
    };
    match qtum.add_delegation(request).wait().unwrap_err().into_inner() {
        DelegationError::AddressError(text) => assert_eq!(text, "A delegation cannot be made to a Taproot address"),
        other => panic!("expected an address error, got {other:?}"),
    }
}

/// R38.6.2a item 7: a QRC20 token answers `validateaddress` of a Taproot address as not valid, by name, also when its
/// entry has `segwit`, a `bech32_hrp` and `taproot_send`; message verification refuses it by name too. A version 0
/// and a legacy address of the token are answered as before.
#[test]
fn a_qrc20_token_never_takes_a_taproot_address() {
    let token = |taproot_send: bool| {
        Qrc20Coin(Arc::new(Qrc20CoinFields {
            utxo: btc_fields(false, taproot_send),
            platform: "QTUM".to_owned(),
            contract_address: Default::default(),
            swap_contract_address: Default::default(),
            fallback_swap_contract: None,
            history_abort: HistoryAbort::new(),
            capability_probes: CapabilityProbes::new(),
        }))
    };

    let opted_in = token(true);
    assert!(opted_in.as_ref().conf.sends_to_taproot());
    let validated = opted_in.validate_address(TAPROOT_BC);
    assert!(!validated.is_valid);
    let reason = validated.reason.unwrap();
    assert!(
        reason.ends_with(&format!("A QRC20 token does not take a Taproot address: {TAPROOT_BC}")),
        "{reason}"
    );
    let signature = opted_in.sign_message("taproot").unwrap();
    match opted_in
        .verify_message(&signature, "taproot", TAPROOT_BC)
        .unwrap_err()
        .into_inner()
    {
        VerificationError::AddressDecodingError(text) => assert!(text.contains("Taproot"), "{text}"),
        other => panic!("expected an address error, got {other:?}"),
    }

    // Without the key the opt-in check answers first.
    let reason = token(false).validate_address(TAPROOT_BC).reason.unwrap();
    assert!(
        reason.ends_with("Taproot addresses are not enabled for BTC"),
        "{reason}"
    );

    // A version 0 and a legacy address of the token: valid, as before.
    let my_address = opted_in.as_ref().derivation_method.unwrap_iguana().clone();
    let p2wpkh = SegwitAddress::new(&my_address.hash, "bc".to_owned()).to_string();
    for address in [p2wpkh, my_address.to_string()] {
        let validated = opted_in.validate_address(&address);
        assert!(validated.is_valid, "{address}: {:?}", validated.reason);
    }
}

/// R38.6.2a item 8: a hardware wallet does not pay to a Taproot address, also on a coin that opts in; nothing is
/// listed before the refusal. A Taproot output is not handed to the device on any other signing path either.
#[test]
fn a_hardware_wallet_refuses_taproot() {
    let mut fields = btc_fields(false, true);
    fields.priv_key_policy = PrivKeyPolicy::Trezor;
    let coin = utxo_coin_from_fields(fields);
    UtxoStandardCoin::get_unspent_ordered_list.mock_safe(|_, _| panic!("no unspent output is listed"));
    match coin.withdraw(withdraw_req(TAPROOT_BC)).wait().unwrap_err().into_inner() {
        WithdrawError::UnsupportedError(text) => assert_eq!(
            text,
            "A withdraw from a hardware wallet to a Taproot address is not supported yet"
        ),
        other => panic!("expected the hardware-wallet refusal, got {other:?}"),
    }

    let coin = btc_coin(false, true);
    let sender = ActiveUtxoAddress {
        address: coin.as_ref().derivation_method.unwrap_iguana().clone(),
        pubkey: None,
        derivation_path: None,
    };
    let output = TransactionOutput {
        value: 1000,
        script_pubkey: hex::decode(format!("5120{PROGRAM}")).unwrap().into(),
    };
    let error = trezor_output_info_for_output(&coin, &output, &sender)
        .err()
        .expect("the Taproot output is refused");
    assert_eq!(
        error,
        "hardware_wallet:unsupported_script_signing_mode: Trezor signing of an output to a Taproot address is not supported"
    );
}

/// R38.6.2a item 10: on a coin with a `bech32_hrp`, a Taproot output has its Bech32m address in the history, whether
/// or not the coin opts in; on a coin without one it has no address and nothing panics.
#[test]
fn history_shows_the_address_of_a_taproot_output() {
    let script = Script::from(hex::decode(format!("5120{PROGRAM}")).unwrap());
    for taproot_send in [true, false] {
        let coin = btc_coin(false, taproot_send);
        let addresses = coin.addresses_from_script(&script).unwrap();
        assert_eq!(addresses.len(), 1);
        assert!(addresses[0].hash.is_witness_v1_program());
        assert_eq!(addresses[0].display_address().unwrap(), TAPROOT_BC);
    }

    let mut fields = btc_fields(false, false);
    fields.conf.bech32_hrp = None;
    let coin = utxo_coin_from_fields(fields);
    assert!(coin.addresses_from_script(&script).unwrap().is_empty());
    // The other outputs keep their addresses on that coin.
    let p2pkh = Builder::build_p2pkh(&coin.as_ref().derivation_method.unwrap_iguana().hash);
    assert_eq!(coin.addresses_from_script(&p2pkh).unwrap().len(), 1);
}

/// R38.6.2a item 1: the key is read from the coins file, `false` when absent.
#[test]
fn the_key_is_read_from_the_coins_file() {
    let read = |entry: Json| {
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        UtxoConfBuilder::new(&entry, &params, "BTC").build().unwrap()
    };
    let base = json!({"coin": "BTC", "segwit": true, "bech32_hrp": "bc", "protocol": {"type": "UTXO"}});
    assert!(!read(base.clone()).taproot_send);
    let mut with_key = base.clone();
    with_key["taproot_send"] = json!(true);
    let conf = read(with_key);
    assert!(conf.taproot_send);
    assert!(conf.sends_to_taproot());
    let mut off = base;
    off["taproot_send"] = json!(false);
    assert!(!read(off).sends_to_taproot());
}
