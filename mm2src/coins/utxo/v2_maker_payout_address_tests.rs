//! The address a version-two taker pays the maker at, at the level of the standard UTXO coin
//! ([`TakerCoinSwapOpsV2::maker_payout_address_v2`]). The maker sends its taker-coin address as its `Display` writes
//! it: base58 for the standard format, Bech32 for the segwit format and a cash address for the cash-address format.
//! The coin maps each back to the same payout script, takes only P2PKH and P2WPKH addresses of its own, and the
//! preimage it builds with the maker's address is the one the maker's check accepts.

use super::*;
use crate::utxo::utxo_common::{gen_taker_payment_spend_preimage, validate_taker_payment_spend_preimage};
use crate::utxo::utxo_standard_swap_v2::MAKER_PAYOUT_ADDRESS_REFUSED;
use crate::{DexFeeBurnDestination, GenTakerPaymentSpendArgs, TakerCoinSwapOpsV2,
            ValidateTakerPaymentSpendPreimageError};
use chain::TransactionOutput;
use keys::{AddressHashEnum, KeyPair, Public};
use mm2_net_config::net_config_or_panic;

const MAKER_SECRET_HASH: [u8; 32] = [0xbb; 32];
const TAKER_PAYMENT_TIME_LOCK: u64 = 0x6810_0000;
const TAKER_PAYMENT_VALUE: u64 = 100_000_000;
const SWAP_UNIQUE_DATA: &[u8] = b"v2 maker payout address tests";

fn maker_kp() -> KeyPair { key_pair_from_seed("v2 maker payout address maker").unwrap() }

/// A public key the UTXO mapping does not use.
fn unused_pub() -> Public { *maker_kp().public() }

/// The test coin of [`utxo_coin_fields_for_test`], in the segwit format when `is_segwit`, with the changes `adjust`
/// makes to its fields.
fn coin_with(is_segwit: bool, adjust: impl FnOnce(&mut UtxoCoinFields)) -> UtxoStandardCoin {
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(native_client_for_test()), None, is_segwit);
    adjust(&mut fields);
    utxo_coin_from_fields(fields)
}

/// The own address of `coin`, the address a maker of the coin sends.
fn own_address(coin: &UtxoStandardCoin) -> Address { block_on(coin.try_my_addr()).unwrap() }

/// A coin in the standard format with the one-byte P2PKH prefix 60.
fn p2pkh_coin() -> UtxoStandardCoin { coin_with(false, |_| ()) }

/// A coin with the two-byte prefixes of a transparent Zcash-family address (`t1...`).
fn t_addr_coin() -> UtxoStandardCoin {
    coin_with(false, |fields| {
        fields.conf.pub_addr_prefix = 0xb8;
        fields.conf.pub_t_addr_prefix = 0x1c;
        fields.conf.p2sh_addr_prefix = 0xbd;
        fields.conf.p2sh_t_addr_prefix = 0x1c;
        if let DerivationMethod::Iguana(ref mut address) = fields.derivation_method {
            address.prefix = 0xb8;
            address.t_addr_prefix = 0x1c;
        }
    })
}

/// A coin activated in the segwit format under the hrp `rck`.
fn segwit_coin() -> UtxoStandardCoin { coin_with(true, |_| ()) }

/// The cash-address format of the network `bitcoincash` with the prefixes of [`cash_address_coin`].
fn cash_format(network: &str) -> UtxoAddressFormat {
    UtxoAddressFormat::CashAddress {
        network: network.to_owned(),
        pub_addr_prefix: 0,
        p2sh_addr_prefix: 5,
    }
}

/// A standard UTXO coin whose coins-file entry and activation use the cash-address format of `bitcoincash`.
fn cash_address_coin() -> UtxoStandardCoin {
    coin_with(false, |fields| {
        fields.conf.pub_addr_prefix = 0;
        fields.conf.p2sh_addr_prefix = 5;
        fields.conf.default_address_format = cash_format("bitcoincash");
        if let DerivationMethod::Iguana(ref mut address) = fields.derivation_method {
            address.prefix = 0;
            address.addr_format = cash_format("bitcoincash");
        }
    })
}

/// The script the maker's payout is paid to, as the preimage writes it.
fn payout_script(address: &Address) -> Script { output_script(address, ScriptType::P2PKH) }

/// The own address of `coin`, shown as a maker of the coin sends it, maps to an address with the same payout script.
fn assert_round_trip(coin: &UtxoStandardCoin, case: &str) {
    let own = own_address(coin);
    let shown = own.to_string();
    let mapped = coin.maker_payout_address_v2(&shown, &unused_pub());
    assert!(mapped.is_ok(), "{case}: the coin's own address is refused");
    assert!(
        mapped.is_ok_and(|mapped| payout_script(&mapped) == payout_script(&own)),
        "{case}: the mapped address pays another script"
    );
}

/// `value` is refused with the fixed text.
fn assert_refused(coin: &UtxoStandardCoin, value: &str, case: &str) {
    let refused = coin.maker_payout_address_v2(value, &unused_pub());
    assert!(
        refused == Err(MAKER_PAYOUT_ADDRESS_REFUSED),
        "{case}: the value is not refused with the fixed text"
    );
}

/// The address with the hash `hash` under the checksum of the test coins, with the prefixes, hrp and format given.
fn address(
    hash: AddressHashEnum,
    prefix: u8,
    t_addr_prefix: u8,
    hrp: Option<&str>,
    format: UtxoAddressFormat,
) -> Address {
    Address {
        prefix,
        t_addr_prefix,
        hrp: hrp.map(str::to_owned),
        hash,
        checksum_type: ChecksumType::DSHA256,
        addr_format: format,
    }
}

fn maker_hash() -> AddressHashEnum { maker_kp().public().address_hash().into() }

// Round trip per format ----------------------------------------------------------------------------------------

#[test]
fn v2_maker_payout_address_round_trips_a_p2pkh_address() {
    let coin = p2pkh_coin();
    assert!(
        own_address(&coin).addr_format.is_legacy(),
        "the P2PKH coin is not in the standard format"
    );
    assert_round_trip(&coin, "P2PKH");
}

#[test]
fn v2_maker_payout_address_round_trips_a_t_address() {
    let coin = t_addr_coin();
    assert!(
        own_address(&coin).to_string().starts_with("t1"),
        "the t-address coin does not show a t1 address"
    );
    assert_round_trip(&coin, "t-address");
}

#[test]
fn v2_maker_payout_address_round_trips_a_segwit_address() {
    let coin = segwit_coin();
    assert!(
        own_address(&coin).to_string().starts_with("rck1"),
        "the segwit coin does not show a Bech32 address"
    );
    assert_round_trip(&coin, "segwit");
}

#[test]
fn v2_maker_payout_address_round_trips_a_cash_address() {
    let coin = cash_address_coin();
    assert!(
        own_address(&coin).to_string().starts_with("bitcoincash:"),
        "the cash-address coin does not show a cash address"
    );
    assert_round_trip(&coin, "cash address");
}

/// A maker of a cash-address coin may run it in the legacy format: its base58 address is taken as well.
#[test]
fn v2_maker_payout_address_of_a_cash_address_coin_takes_its_legacy_address() {
    let coin = cash_address_coin();
    let legacy = address(maker_hash(), 0, 0, None, UtxoAddressFormat::Standard);
    let mapped = coin.maker_payout_address_v2(&legacy.to_string(), &unused_pub());
    assert!(
        mapped.is_ok_and(|mapped| payout_script(&mapped) == payout_script(&legacy)),
        "the legacy address of the cash-address coin is not taken"
    );
}

// Refused values -----------------------------------------------------------------------------------------------

#[test]
fn v2_maker_payout_address_refuses_a_p2sh_address() {
    let coin = p2pkh_coin();
    let p2sh = address(
        maker_hash(),
        coin.as_ref().conf.p2sh_addr_prefix,
        0,
        None,
        UtxoAddressFormat::Standard,
    );
    assert_refused(&coin, &p2sh.to_string(), "P2SH base58");

    let coin = cash_address_coin();
    let p2sh = address(maker_hash(), 5, 0, None, cash_format("bitcoincash"));
    assert_refused(&coin, &p2sh.to_string(), "P2SH cash address");
}

#[test]
fn v2_maker_payout_address_refuses_another_coins_prefix() {
    let coin = p2pkh_coin();
    let other = address(maker_hash(), 0, 0, None, UtxoAddressFormat::Standard);
    assert_refused(&coin, &other.to_string(), "base58 with another prefix");

    // The one-byte form of the t-address coin's prefix lacks its t-address prefix.
    let coin = t_addr_coin();
    let short = address(maker_hash(), 0xb8, 0, None, UtxoAddressFormat::Standard);
    assert_refused(&coin, &short.to_string(), "base58 without the t-address prefix");
}

#[test]
fn v2_maker_payout_address_refuses_a_witness_program_other_than_p2wpkh() {
    let coin = segwit_coin();
    let p2wsh = address(
        AddressHashEnum::WitnessScriptHash([7; 32].into()),
        60,
        0,
        Some(TEST_COIN_HRP),
        UtxoAddressFormat::Segwit,
    );
    assert_refused(&coin, &p2wsh.to_string(), "P2WSH");
    let taproot = address(
        AddressHashEnum::WitnessV1Program([7; 32].into()),
        60,
        0,
        Some(TEST_COIN_HRP),
        UtxoAddressFormat::Segwit,
    );
    assert_refused(&coin, &taproot.to_string(), "Taproot");
}

#[test]
fn v2_maker_payout_address_refuses_another_hrp() {
    let coin = segwit_coin();
    let other = address(maker_hash(), 60, 0, Some("bc"), UtxoAddressFormat::Segwit);
    assert_refused(&coin, &other.to_string(), "Bech32 under another hrp");

    // A coin without an hrp takes no Bech32 address.
    let coin = p2pkh_coin();
    let own_hrp = address(maker_hash(), 60, 0, Some(TEST_COIN_HRP), UtxoAddressFormat::Segwit);
    assert_refused(&coin, &own_hrp.to_string(), "Bech32 on a coin without an hrp");

    let coin = cash_address_coin();
    let other = address(maker_hash(), 0, 0, None, cash_format("bchtest"));
    assert_refused(&coin, &other.to_string(), "cash address under another prefix");
}

#[test]
fn v2_maker_payout_address_refuses_an_empty_or_garbage_value() {
    for coin in [p2pkh_coin(), t_addr_coin(), segwit_coin(), cash_address_coin()] {
        assert_refused(&coin, "", "empty");
        assert_refused(&coin, "not an address", "garbage");
        assert_refused(&coin, "0x0", "an EVM-like value");
    }
}

// The preimage with the maker's address ------------------------------------------------------------------------

fn synthetic_taker_payment_tx() -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.version = 4;
    tx.outputs.push(TransactionOutput {
        value: TAKER_PAYMENT_VALUE,
        script_pubkey: vec![0xaa; 23].into(),
    });
    tx
}

/// The four dex-fee forms of the version-two taker-payment spend.
fn dex_fees() -> [(&'static str, DexFee); 4] {
    let net_cfg = net_config_or_panic(6133);
    [
        ("Standard", DexFee::Standard(MmNumber::from("0.01"))),
        ("WithBurn OP_RETURN", DexFee::WithBurn {
            fee_amount: MmNumber::from("0.0075"),
            burn_amount: MmNumber::from("0.0025"),
            burn_destination: DexFeeBurnDestination::KmdOpReturn,
        }),
        ("WithBurn pre-burn account", DexFee::WithBurn {
            fee_amount: MmNumber::from("0.0075"),
            burn_amount: MmNumber::from("0.0025"),
            burn_destination: DexFeeBurnDestination::PreBurnAccount {
                burn_pubkey: net_cfg.burn_addr_raw_pubkey().to_vec(),
            },
        }),
        ("NoFee", DexFee::NoFee),
    ]
}

/// The spend arguments of the tests with the maker's payout at `maker_address`.
fn spend_args<'a>(
    taker_tx: &'a UtxoTx,
    maker_pub: &'a Public,
    maker_address: &'a Address,
    taker_pub: &'a Public,
    dex_fee: &'a DexFee,
) -> GenTakerPaymentSpendArgs<'a, UtxoStandardCoin> {
    GenTakerPaymentSpendArgs {
        taker_tx,
        time_lock: TAKER_PAYMENT_TIME_LOCK,
        maker_secret_hash: &MAKER_SECRET_HASH,
        maker_pub,
        maker_address,
        taker_pub,
        dex_fee,
        premium_amount: 0u64.into(),
        trading_amount: 1u64.into(),
        dex_fee_addr_raw_pubkey: net_config_or_panic(6133).dex_fee_addr_raw_pubkey(),
    }
}

/// For each dex-fee form, the preimage the taker builds with the maker's address, mapped from the maker's shown
/// address, is accepted by the maker's check with that address. For the forms whose preimage carries the maker's
/// output, a preimage built with the taker's own address is refused by that check (the regression).
#[test]
fn v2_maker_payout_address_preimage_is_accepted_by_the_makers_check() {
    let coin = p2pkh_coin();
    let taker_tx = synthetic_taker_payment_tx();
    let taker_pub = *coin.as_ref().priv_key_policy.key_pair_or_err().unwrap().public();
    let maker_pub = *maker_kp().public();
    let makers_own = address(maker_hash(), 60, 0, None, UtxoAddressFormat::Standard);
    let Ok(maker_address) = coin.maker_payout_address_v2(&makers_own.to_string(), &maker_pub) else {
        panic!("the maker's shown address is refused");
    };
    let takers_own = own_address(&coin);
    assert!(
        payout_script(&takers_own) != payout_script(&maker_address),
        "the maker's and the taker's addresses pay the same script"
    );

    for (case, dex_fee) in dex_fees() {
        let makers_args = spend_args(&taker_tx, &maker_pub, &maker_address, &taker_pub, &dex_fee);
        let preimage = block_on(gen_taker_payment_spend_preimage(&coin, &makers_args, SWAP_UNIQUE_DATA));
        let Ok(preimage) = preimage else {
            panic!("{case}: the preimage with the maker's address is not built");
        };
        let checked = block_on(validate_taker_payment_spend_preimage(&coin, &makers_args, &preimage));
        assert!(
            checked.is_ok(),
            "{case}: the maker refuses the preimage with its address"
        );

        let carries_maker_output = !matches!(dex_fee, DexFee::Standard(_));
        let takers_args = spend_args(&taker_tx, &maker_pub, &takers_own, &taker_pub, &dex_fee);
        let wrong = block_on(gen_taker_payment_spend_preimage(&coin, &takers_args, SWAP_UNIQUE_DATA));
        let Ok(wrong) = wrong else {
            panic!("{case}: the preimage with the taker's address is not built");
        };
        let checked = block_on(validate_taker_payment_spend_preimage(&coin, &makers_args, &wrong));
        if carries_maker_output {
            assert!(
                matches!(
                    checked.map_err(|e| e.into_inner()),
                    Err(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(_))
                ),
                "{case}: the maker accepts a preimage that pays the taker's own address"
            );
        } else {
            assert!(
                checked.is_ok(),
                "{case}: the Standard preimage, which carries no maker output, is refused"
            );
        }
    }
}
