//! Tests of the SPL legs of the legacy swap (CRD ch.40 §40.6D, T40.6D.5 to T40.6D.14, the SPL parts), classic Token
//! program only.
//!
//! The payment, claim and refund transactions of T40.6D.5 are public Solana devnet data of the swap program
//! `54mDjQz6jS9sggCV1P5GoUzqHaBEueGVZqmaMPLt2tDx` (the fixture's `program`, not Reloaded's deployment), captured by
//! JSON-RPC on 2027-01-02 into `test_fixtures/devnet_swap_spl.json` (see its `_source` member): the token payment
//! `2cjbXmbP...` and its claim `4dikYsQe...` (payment address `5oK7RtKM...`), the token payment `2hB4gNfz...` and its
//! refund `2auSqZwP...` (payment address `7xgRWwJM...`), all of the mint `4zMMC9sr...` (6 decimals) under the classic
//! Token program. The scripted node of `swap_sol_tests` serves them. Every answer a test alters or builds by hand is
//! marked "altered" or "hand-built" at the place; no captured transaction exists for those cases.
//!
//! No assertion message carries a key-derived value: values are compared with `assert!(a == b, "<fixed text>")`.

use super::solana_common_tests::generate_key_pair_from_iguana_seed;
use super::spl::{SplToken, SPL_TOKEN_ACCOUNT_LEN, TOKEN_2022_NOT_SUPPORTED, TOKEN_2022_PROGRAM_ID};
use super::swap_decode::{top_level_instructions, ResolvedInstruction};
use super::swap_program::{classic_token_account, create_classic_token_account, SolCall, SplTerms, SwapLeg,
                          DISC_RECEIVER_SPEND_LAMPORTS, MEMO_PROGRAM_ID};
use super::swap_sol::{swap_key_field, PAYMENT_ACCOUNT_SPACE};
use super::swap_sol_tests::{coin_over, error_text, fee_of, field, fixture_world, gate, key, node_over, program, rent,
                            sig_entry_at, two_node_coin, Acct, Stub, World, FEE_ADDRESS, PROGRAM, UUID, UUID_TEXT};
use super::*;
use crate::{CanRefundHtlc, DexFee, HtlcPubkeyError, NegotiateSwapContractAddrErr, SwapOps,
            Transaction as CoinTransaction, ValidateFeeArgs, ValidatePaymentInput};
use common::block_on;
use futures::compat::Future01CompatExt;
use serde_json::json;
use solana_message::{Instruction, Message};
use solana_transaction::versioned::VersionedTransaction;
use spl_token::solana_program::program_option::COption;
use spl_token::solana_program::program_pack::Pack;

const SPL_FIXTURES: &str = include_str!("test_fixtures/devnet_swap_spl.json");
const SPL_PAYMENT_1: &str = "2cjbXmbP6odEJKZN6rFF5pqHhw8wWmW7WmdnQYxWgQqxEGxyuwfrn4QkiGHAHLnoFPjnQWKTzDzBRJ97C6RWuZX9";
const SPL_CLAIM_1: &str = "4dikYsQevvz6KLp2F3NBJqNeWJDzGfVRjMWLDxuydcb1Gko4v6vZ6MnEiWJpGH2ksv5LyGVhEH4hCWxeAia8Kknd";
const SPL_PAYMENT_ADDRESS_1: &str = "5oK7RtKMPTA3i6ECDfTsxeQYgCgVMn8EWtAubWrumGTa";
const SPL_VAULT_1: &str = "2Fz5rWeW7qnMVTCkLVARCu2R5B4SbM5h9U6fFpQf7Xmy";
const SPL_PAYMENT_2: &str = "2hB4gNfz97gRFWPRKhSYXADtp1rcqC7SHGMQx7vn6hh126KGtevR4KyDR1GPYDBEYqvd3iusz4dZrie5sMkwRQfu";
const SPL_REFUND_2: &str = "2auSqZwP5dco2L2SEMowwa5ZPgkDRgvcH4o43cETgyvrH8zUmT912jKyZhoyJVzYnZ72QG323Kw268cTiWzijPo6";
const SPL_PAYMENT_ADDRESS_2: &str = "7xgRWwJMVVwWqHdUUB3WewVGH8JXEo57e7S3genfvEBZ";
const SPL_VAULT_2: &str = "5sX4ZfJWgdHdnLa53HgHnMabGarYcjjLum4cDE76iKFQ";
const MINT: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";
const DECIMALS: u8 = 6;
const ATA_PROGRAM: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";
/// The slot of a hand-built transaction: after both captured token payments, before the finalized slot.
const AFTER_SLOT: u64 = 523_685_500;

fn spl_fixtures() -> Json { serde_json::from_str(SPL_FIXTURES).expect("the fixture file parses") }

fn spl_answer(signature: &str) -> Json { spl_fixtures()["transactions"][signature].clone() }

fn spl_wire(signature: &str) -> Vec<u8> {
    base64::decode(spl_answer(signature)["transaction"][0].as_str().expect("wire")).expect("base64")
}

fn mint() -> Pubkey { key(MINT) }

fn units(amount: u64) -> BigDecimal { crate::solana::solana_common::units_to_amount(amount, DECIMALS) }

/// The token payment terms of the captured payment transaction `signature`, read from its program instruction.
fn captured_spl_terms(signature: &str) -> SplTerms {
    top_level_instructions(&spl_wire(signature))
        .expect("decodes")
        .iter()
        .filter(|ix| ix.program == program())
        .find_map(|ix| SplTerms::from_payment(ix, &mint()))
        .expect("a token payment instruction")
}

/// The first top-level instruction of `program_id` in the captured transaction `signature`: its account keys with
/// their signer and writable flags, and its data.
fn captured_ix(signature: &str, program_id: &Pubkey) -> (Vec<(Pubkey, bool, bool)>, Vec<u8>) {
    let tx: VersionedTransaction = bincode::deserialize(&spl_wire(signature)).expect("a transaction");
    let solana_message::VersionedMessage::Legacy(message) = &tx.message else {
        panic!("the captured transaction is a legacy one")
    };
    let ix = message
        .instructions
        .iter()
        .find(|ix| message.account_keys[usize::from(ix.program_id_index)] == *program_id)
        .expect("an instruction of the program");
    let accounts = ix
        .accounts
        .iter()
        .map(|index| {
            let index = usize::from(*index);
            (
                message.account_keys[index],
                message.is_signer(index),
                message.is_maybe_writable(index, None),
            )
        })
        .collect();
    (accounts, ix.data.clone())
}

fn ours(ix: &Instruction) -> (Vec<(Pubkey, bool, bool)>, Vec<u8>) {
    (
        ix.accounts
            .iter()
            .map(|m| (m.pubkey, m.is_signer, m.is_writable))
            .collect(),
        ix.data.clone(),
    )
}

/// The scripted chain of `swap_sol_tests` with the captured token transactions added.
fn spl_world() -> Arc<Mutex<World>> {
    let world = fixture_world();
    {
        let mut w = world.lock().expect("world");
        for (signature, answer) in spl_fixtures()["transactions"].as_object().expect("transactions") {
            w.transactions.insert(signature.clone(), answer.clone());
        }
    }
    world
}

fn token_of(platform: SolanaCoin, program_id: Pubkey) -> SplToken {
    SplToken::new(DECIMALS, "TKN".to_owned(), mint(), program_id, platform)
}

fn token(platform: SolanaCoin) -> SplToken { token_of(platform, spl_token::ID) }

/// The data of a classic token account (hand-built).
fn token_account_data(mint: &Pubkey, owner: &Pubkey, amount: u64, frozen: bool) -> Vec<u8> {
    let account = spl_token::state::Account {
        mint: *mint,
        owner: *owner,
        amount,
        delegate: COption::None,
        state: if frozen {
            spl_token::state::AccountState::Frozen
        } else {
            spl_token::state::AccountState::Initialized
        },
        is_native: COption::None,
        delegated_amount: 0,
        close_authority: COption::None,
    };
    let mut data = vec![0u8; spl_token::state::Account::LEN];
    spl_token::state::Account::pack(account, &mut data).expect("packs");
    data
}

/// Puts a classic token account of `owner` for `mint` at `address` into the world.
fn put_token_account(world: &Arc<Mutex<World>>, address: &Pubkey, owner: &Pubkey, amount: u64, frozen: bool) {
    world.lock().expect("world").accounts.insert(address.to_string(), Acct {
        lamports: rent(SPL_TOKEN_ACCOUNT_LEN),
        owner: spl_token::ID.to_string(),
        executable: false,
        data: token_account_data(&mint(), owner, amount, frozen),
    });
}

/// Puts an account of the System program that holds lamports and no data at `address` into the world (hand-built):
/// an account that is not a token account.
fn put_system_account(world: &Arc<Mutex<World>>, address: &Pubkey) {
    world.lock().expect("world").accounts.insert(address.to_string(), Acct {
        lamports: rent(0),
        owner: solana_sdk_ids::system_program::ID.to_string(),
        executable: false,
        data: Vec::new(),
    });
}

/// The world with the payment account of `terms` (owned by the program) and its vault holding `held`.
fn paid_spl(world: &Arc<Mutex<World>>, terms: &SplTerms, held: u64, frozen: bool) {
    let (payment, _) = terms.payment_address(&program());
    world.lock().expect("world").accounts.insert(payment.to_string(), Acct {
        lamports: rent(PAYMENT_ACCOUNT_SPACE),
        owner: PROGRAM.to_owned(),
        executable: false,
        data: vec![0u8; PAYMENT_ACCOUNT_SPACE],
    });
    put_token_account(world, &terms.vault(&program()), &payment, held, frozen);
}

fn validate_spl(token: &SplToken, wire: Vec<u8>, terms: &SplTerms, amount: u64) -> Result<(), String> {
    block_on(
        token
            .validate_maker_payment(ValidatePaymentInput {
                payment_tx: wire,
                time_lock: terms.lock_time as u32,
                taker_pub: field(&terms.receiver),
                maker_pub: field(&terms.sender),
                secret_hash: terms.secret_hash.to_vec(),
                amount: units(amount),
                swap_contract_address: None,
                try_spv_proof_until: 0,
                confirmations: 1,
            })
            .compat(),
    )
}

/// A node answer for an unsigned hand-built transaction of `instructions` paid by `payer`; its signature is the
/// all-zero one.
fn hand_built_answer(instructions: &[Instruction], payer: &Pubkey) -> (String, Vec<u8>, Json) {
    let tx = Transaction::new_unsigned(Message::new(instructions, Some(payer)));
    let wire = bincode::serialize(&tx).expect("serializes");
    let keys = tx.message.account_keys.len();
    let answer = json!({
        "slot": AFTER_SLOT, "blockTime": 1,
        "transaction": [base64::encode(&wire), "base64"],
        "meta": { "err": null, "fee": 5000, "preBalances": vec![0u64; keys], "postBalances": vec![0u64; keys] }
    });
    (tx.signatures[0].to_string(), wire, answer)
}

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.5: the captured token transactions
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn t40_6d_5_spl_payment_instruction_address_and_vault_match_the_captured_payments() {
    for (signature, address, vault) in [
        (SPL_PAYMENT_1, SPL_PAYMENT_ADDRESS_1, SPL_VAULT_1),
        (SPL_PAYMENT_2, SPL_PAYMENT_ADDRESS_2, SPL_VAULT_2),
    ] {
        let terms = captured_spl_terms(signature);
        assert!(terms.mint == mint(), "the payment is of the captured mint");
        let (derived, _) = terms.payment_address(&program());
        assert!(
            derived == key(address),
            "the derived payment address is the captured one"
        );
        assert!(
            terms.vault(&program()) == key(vault),
            "the derived vault is the captured one"
        );
        let (captured_accounts, captured_data) = captured_ix(signature, &program());
        let (my_accounts, my_data) = ours(&terms.payment_instruction(&program()));
        assert!(my_data == captured_data, "the instruction data is byte-exact");
        assert!(
            my_accounts == captured_accounts,
            "the accounts, their order and flags are the captured ones"
        );
    }
}

#[test]
fn t40_6d_5_spl_claim_and_its_token_account_creation_match_the_captured_claim() {
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    let (captured_accounts, captured_data) = captured_ix(SPL_CLAIM_1, &program());
    // The claim belongs to the first payment: its `payment` account (position 4) is that payment's address.
    assert!(
        captured_accounts[4].0 == key(SPL_PAYMENT_ADDRESS_1),
        "the claim names the first payment's address"
    );
    let secret: [u8; 32] = captured_data[8..40].try_into().expect("a secret");
    assert!(
        kdf_crypto::sha256(&secret).to_vec() == terms.secret_hash,
        "the captured claim's secret hashes to the payment's hash"
    );
    let (my_accounts, my_data) = ours(&terms.spend_instruction(&program(), &secret));
    assert!(my_data == captured_data, "the claim's data is byte-exact");
    assert!(
        my_accounts == captured_accounts,
        "the claim's accounts and flags are the captured ones"
    );
    let (created_accounts, created_data) = captured_ix(SPL_CLAIM_1, &key(ATA_PROGRAM));
    let (my_created_accounts, my_created_data) =
        ours(&create_classic_token_account(&terms.receiver, &terms.receiver, &mint()));
    // The captured flags are the message's, merged over the transaction (the payer is the wallet there), so the keys
    // and the data are compared.
    let keys = |accounts: &[(Pubkey, bool, bool)]| accounts.iter().map(|(k, _, _)| *k).collect::<Vec<_>>();
    assert!(
        my_created_data == created_data && keys(&my_created_accounts) == keys(&created_accounts),
        "the receiver's token account creation is the captured one"
    );
}

#[test]
fn t40_6d_5_spl_refund_and_its_token_account_creation_match_the_captured_refund() {
    let terms = captured_spl_terms(SPL_PAYMENT_2);
    let (captured_accounts, captured_data) = captured_ix(SPL_REFUND_2, &program());
    assert!(
        captured_accounts[4].0 == key(SPL_PAYMENT_ADDRESS_2),
        "the refund names the second payment's address"
    );
    let (my_accounts, my_data) = ours(&terms.refund_instruction(&program()));
    assert!(my_data == captured_data, "the refund's data is byte-exact");
    assert!(
        my_accounts == captured_accounts,
        "the refund's accounts and flags are the captured ones"
    );
    let (created_accounts, created_data) = captured_ix(SPL_REFUND_2, &key(ATA_PROGRAM));
    let (my_created_accounts, my_created_data) =
        ours(&create_classic_token_account(&terms.sender, &terms.sender, &mint()));
    // The captured flags are the message's, merged over the transaction (the payer is the wallet there), so the keys
    // and the data are compared.
    let keys = |accounts: &[(Pubkey, bool, bool)]| accounts.iter().map(|(k, _, _)| *k).collect::<Vec<_>>();
    assert!(
        my_created_data == created_data && keys(&my_created_accounts) == keys(&created_accounts),
        "the sender's token account creation is the captured one"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.6: whole smallest units of the token
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn t40_6d_6_a_token_volume_with_more_decimals_than_the_token_is_refused() {
    let coin = token(coin_over(vec!["http://127.0.0.1:1".to_owned()]));
    let dec = |text: &str| BigDecimal::from_str(text).expect("a decimal");
    assert!(
        coin.check_swap_volume_units(&dec("0.000001")).is_ok(),
        "one smallest unit is accepted"
    );
    assert!(
        coin.check_swap_volume_units(&dec("12.5")).is_ok(),
        "12.5 tokens are accepted"
    );
    assert!(
        coin.check_swap_volume_units(&dec("0.0000001")).is_err(),
        "a tenth of the smallest unit is refused"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.7 and T40.6D.14: validation of the other side's token payment
// ---------------------------------------------------------------------------------------------------------------

/// Two agreeing nodes over a world where the captured first payment is paid in full.
fn valid_spl_world() -> (SplToken, Stub, Stub, Arc<Mutex<World>>, SplTerms) {
    let world = spl_world();
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    paid_spl(&world, &terms, terms.amount, false);
    let (coin, a, b) = two_node_coin(world.clone(), world.clone());
    (token(coin), a, b, world, terms)
}

#[test]
fn t40_6d_7_spl_a_valid_payment_is_accepted_at_the_boundary() {
    let (coin, a, b, _world, terms) = valid_spl_world();
    assert!(
        validate_spl(&coin, spl_wire(SPL_PAYMENT_1), &terms, terms.amount).is_ok(),
        "the payment is valid"
    );
    assert!(
        a.count("getTransaction") >= 1 && b.count("getTransaction") >= 1,
        "both nodes were asked"
    );
}

#[test]
fn t40_6d_7_spl_each_term_that_differs_is_refused_including_the_mint() {
    let (coin, _a, _b, _world, terms) = valid_spl_world();
    let mut other_hash = terms;
    other_hash.secret_hash[0] ^= 1;
    let mut other_lock = terms;
    other_lock.lock_time += 1;
    let mut other_sender = terms;
    other_sender.sender = terms.receiver;
    let mut other_receiver = terms;
    other_receiver.receiver = terms.sender;
    for (changed, amount) in [
        (other_hash, terms.amount),
        (other_lock, terms.amount),
        (other_sender, terms.amount),
        (other_receiver, terms.amount),
        (terms, terms.amount + 1),
    ] {
        assert!(
            validate_spl(&coin, spl_wire(SPL_PAYMENT_1), &changed, amount).is_err(),
            "a payment with another term is refused"
        );
    }
    // A token of another mint over the same platform.
    let other_mint = SplToken::new(
        DECIMALS,
        "OTHER".to_owned(),
        Pubkey::new_from_array([3u8; 32]),
        spl_token::ID,
        coin.platform_coin.clone(),
    );
    assert!(
        validate_spl(&other_mint, spl_wire(SPL_PAYMENT_1), &terms, terms.amount).is_err(),
        "a payment of another mint is refused"
    );
}

#[test]
fn t40_6d_7_spl_not_final_failed_missing_account_short_missing_and_frozen_vault_are_refused() {
    let (coin, _a, _b, world, terms) = valid_spl_world();
    let wire = spl_wire(SPL_PAYMENT_1);

    let saved = world
        .lock()
        .expect("world")
        .transactions
        .remove(SPL_PAYMENT_1)
        .expect("served");
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_err(),
        "a transaction that is not final is refused"
    );

    // Altered: the captured payment served as failed.
    let mut failed = saved.clone();
    failed["meta"]["err"] = json!({ "InstructionError": [2, "Custom"] });
    world
        .lock()
        .expect("world")
        .transactions
        .insert(SPL_PAYMENT_1.to_owned(), failed);
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_err(),
        "a failed transaction is refused"
    );
    world
        .lock()
        .expect("world")
        .transactions
        .insert(SPL_PAYMENT_1.to_owned(), saved);
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_ok(),
        "restored, the payment is valid"
    );

    // The payment account is missing.
    world.lock().expect("world").accounts.remove(SPL_PAYMENT_ADDRESS_1);
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_err(),
        "a missing payment account is refused"
    );

    // The payment account is owned by another program.
    paid_spl(&world, &terms, terms.amount, false);
    world
        .lock()
        .expect("world")
        .accounts
        .get_mut(SPL_PAYMENT_ADDRESS_1)
        .expect("account")
        .owner = "11111111111111111111111111111111".to_owned();
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_err(),
        "a payment account of another owner is refused"
    );

    // The vault holds one smallest unit less than the amount.
    paid_spl(&world, &terms, terms.amount - 1, false);
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_err(),
        "a short vault is refused"
    );

    // The vault is missing.
    paid_spl(&world, &terms, terms.amount, false);
    world.lock().expect("world").accounts.remove(SPL_VAULT_1);
    assert!(
        validate_spl(&coin, wire.clone(), &terms, terms.amount).is_err(),
        "a missing vault is refused"
    );

    // T40.6D.14: the vault is frozen.
    paid_spl(&world, &terms, terms.amount, true);
    assert!(
        validate_spl(&coin, wire, &terms, terms.amount).is_err(),
        "a frozen vault fails the validation"
    );
}

#[test]
fn t40_6d_7_spl_a_token_2022_program_in_the_instruction_is_refused() {
    let world = spl_world();
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    paid_spl(&world, &terms, terms.amount, false);
    let (platform, _a, _b) = two_node_coin(world.clone(), world.clone());
    let coin = token(platform);
    // Hand-built: the payment instruction of the captured terms, once as built and once with the Token-2022 program in
    // its token program account (no captured Token-2022 payment exists).
    let classic = terms.payment_instruction(&program());
    let mut token_2022 = classic.clone();
    token_2022.accounts[6].pubkey = TOKEN_2022_PROGRAM_ID;
    for (instruction, valid) in [(classic, true), (token_2022, false)] {
        let (signature, wire, answer) = hand_built_answer(&[instruction], &terms.sender);
        world.lock().expect("world").transactions.insert(signature, answer);
        assert!(
            validate_spl(&coin, wire, &terms, terms.amount).is_ok() == valid,
            "only the classic Token program makes a valid payment"
        );
    }
}

#[test]
fn t40_6d_7_spl_doctored_peer_bytes_and_another_programs_instruction_are_refused() {
    let (coin, _a, _b, _world, terms) = valid_spl_world();
    // Altered: the peer's bytes keep the first signature but carry another last byte.
    let mut peer = spl_wire(SPL_PAYMENT_1);
    let last = peer.len() - 1;
    peer[last] ^= 0xff;
    assert!(
        validate_spl(&coin, peer, &terms, terms.amount).is_err(),
        "bytes that differ from the node's for the signature are refused"
    );
    coin.platform_coin
        .set_swap_state_for_test(SwapProgramState::Tradable(key("11111111111111111111111111111112")));
    assert!(
        validate_spl(&coin, spl_wire(SPL_PAYMENT_1), &terms, terms.amount).is_err(),
        "the payment instruction of another program is refused"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.9: the spend search of a token payment
// ---------------------------------------------------------------------------------------------------------------

fn spl_spend_search(coin: &SplToken, signature: &str, terms: &SplTerms) -> Result<Option<FoundSwapTxSpend>, String> {
    block_on(coin.search_for_swap_tx_spend_my(
        terms.lock_time as u32,
        &[],
        &[],
        &terms.secret_hash,
        &spl_wire(signature),
        0,
        &None,
    ))
}

fn listed(world: &Arc<Mutex<World>>, address: &str, entries: &[(&str, bool)]) {
    let slot_of = |signature: &str| spl_answer(signature)["slot"].as_u64().unwrap_or(AFTER_SLOT);
    world.lock().expect("world").signatures.insert(
        address.to_owned(),
        entries
            .iter()
            .map(|(signature, failed)| sig_entry_at(signature, slot_of(signature), *failed))
            .collect(),
    );
}

fn spl_two_agreeing(world: &Arc<Mutex<World>>) -> (SplToken, Stub, Stub) {
    let (coin, a, b) = two_node_coin(world.clone(), world.clone());
    (token(coin), a, b)
}

#[test]
fn t40_6d_9_spl_a_top_level_claim_gives_the_secret_and_the_account_must_be_gone() {
    let world = spl_world();
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    listed(&world, SPL_PAYMENT_ADDRESS_1, &[
        (SPL_CLAIM_1, false),
        (SPL_PAYMENT_1, false),
    ]);
    let (coin, _a, _b) = spl_two_agreeing(&world);
    match spl_spend_search(&coin, SPL_PAYMENT_1, &terms).expect("determined") {
        Some(FoundSwapTxSpend::Spent(tx)) => {
            assert!(
                tx.tx_hex() == spl_wire(SPL_CLAIM_1),
                "the claim transaction is returned"
            );
            let secret = coin
                .extract_secret(&terms.secret_hash, &tx.tx_hex())
                .expect("the secret");
            assert!(
                kdf_crypto::sha256(&secret).to_vec() == terms.secret_hash,
                "the secret hashes to the agreed hash"
            );
            let from_node = block_on(coin.extract_secret_from_spend(&terms.secret_hash, &tx.tx_hex())).expect("secret");
            assert!(from_node == secret, "the node-read secret is the same");
            assert!(
                coin.extract_secret(&[9u8; 32], &tx.tx_hex()).is_err(),
                "a secret of another hash is refused"
            );
        },
        _ => panic!("a claim is found"),
    }
    // The payment account still exists: not spent.
    paid_spl(&world, &terms, terms.amount, false);
    assert!(
        spl_spend_search(&coin, SPL_PAYMENT_1, &terms)
            .expect("determined")
            .is_none(),
        "not spent while the account exists"
    );
}

#[test]
fn t40_6d_9_spl_a_refund_is_a_refund() {
    let world = spl_world();
    let terms = captured_spl_terms(SPL_PAYMENT_2);
    listed(&world, SPL_PAYMENT_ADDRESS_2, &[
        (SPL_REFUND_2, false),
        (SPL_PAYMENT_2, false),
    ]);
    let (coin, _a, _b) = spl_two_agreeing(&world);
    assert!(
        matches!(
            spl_spend_search(&coin, SPL_PAYMENT_2, &terms).expect("determined"),
            Some(FoundSwapTxSpend::Refunded(_))
        ),
        "the refund is found as a refund"
    );
}

#[test]
fn t40_6d_9_spl_a_wrong_secret_a_failed_claim_and_look_alikes_are_none() {
    let world = spl_world();
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    listed(&world, SPL_PAYMENT_ADDRESS_1, &[
        (SPL_CLAIM_1, false),
        (SPL_PAYMENT_1, false),
    ]);
    let (coin, _a, _b) = spl_two_agreeing(&world);

    // Altered: the captured claim served with one byte of its secret changed.
    let saved = world.lock().expect("world").transactions[SPL_CLAIM_1].clone();
    let mut wire = spl_wire(SPL_CLAIM_1);
    let claim_data = captured_ix(SPL_CLAIM_1, &program()).1;
    let at = wire
        .windows(claim_data.len())
        .position(|w| w == claim_data.as_slice())
        .expect("the data in the wire");
    wire[at + 8] ^= 1;
    let mut wrong = saved.clone();
    wrong["transaction"][0] = json!(base64::encode(&wire));
    world
        .lock()
        .expect("world")
        .transactions
        .insert(SPL_CLAIM_1.to_owned(), wrong);
    assert!(
        spl_spend_search(&coin, SPL_PAYMENT_1, &terms)
            .expect("determined")
            .is_none(),
        "a wrong secret is not a claim"
    );

    // Altered: the captured claim served as failed.
    let mut failed = saved.clone();
    failed["meta"]["err"] = json!({ "InstructionError": [3, "Custom"] });
    world
        .lock()
        .expect("world")
        .transactions
        .insert(SPL_CLAIM_1.to_owned(), failed);
    assert!(
        spl_spend_search(&coin, SPL_PAYMENT_1, &terms)
            .expect("determined")
            .is_none(),
        "a failed claim is neither"
    );
    world
        .lock()
        .expect("world")
        .transactions
        .insert(SPL_CLAIM_1.to_owned(), saved);

    // The program for another payment address: the history of that address holds the claim of this payment.
    let mut other_amount = terms;
    other_amount.amount += 1;
    let (address, _) = other_amount.payment_address(&program());
    listed(&world, &address.to_string(), &[(SPL_CLAIM_1, false)]);
    let (found, _) = block_on(
        coin.platform_coin
            .search_spend(&program(), &other_amount, SPL_PAYMENT_1, None),
    )
    .expect("determined");
    assert!(found.is_none(), "a claim of another payment address is neither");

    // Hand-built: a SOL claim instruction of the same program, with this payment's address at the token position (4)
    // and the captured claim's arguments; it is not a token instruction.
    let (accounts, data) = captured_ix(SPL_CLAIM_1, &program());
    let mut sol_data = DISC_RECEIVER_SPEND_LAMPORTS.to_vec();
    sol_data.extend_from_slice(&data[8..]);
    assert!(
        matches!(SolCall::parse(&sol_data), Some(SolCall::Spend { .. })),
        "the look-alike is a SOL claim"
    );
    let look_alike = Instruction {
        program_id: program(),
        accounts: accounts
            .iter()
            .map(|(k, s, w)| solana_message::AccountMeta {
                pubkey: *k,
                is_signer: *s,
                is_writable: *w,
            })
            .collect(),
        data: sol_data,
    };
    let (signature, _, answer) = hand_built_answer(&[look_alike], &accounts[0].0);
    world
        .lock()
        .expect("world")
        .transactions
        .insert(signature.clone(), answer);
    listed(&world, SPL_PAYMENT_ADDRESS_1, &[
        (&signature, false),
        (SPL_PAYMENT_1, false),
    ]);
    assert!(
        spl_spend_search(&coin, SPL_PAYMENT_1, &terms)
            .expect("determined")
            .is_none(),
        "a SOL instruction does not count as a token one"
    );
}

#[test]
fn t40_6d_9_spl_a_claim_that_is_an_inner_instruction_gives_the_secret() {
    let world = spl_world();
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    let (accounts, data) = captured_ix(SPL_CLAIM_1, &program());
    // Hand-built: a transaction of another program whose inner instruction is the captured claim (no captured claim
    // is an inner instruction). Unsigned, so its signature is the all-zero one.
    let outer = Pubkey::new_from_array([9u8; 32]);
    let outer_ix = Instruction {
        program_id: outer,
        accounts: accounts
            .iter()
            .map(|(k, s, w)| solana_message::AccountMeta {
                pubkey: *k,
                is_signer: *s,
                is_writable: *w,
            })
            .collect(),
        data: vec![1],
    };
    let message = Message::new(&[outer_ix], Some(&accounts[0].0));
    let tx = Transaction::new_unsigned(message.clone());
    let wire = bincode::serialize(&tx).expect("serializes");
    let signature = tx.signatures[0].to_string();
    let index_of = |k: &Pubkey| message.account_keys.iter().position(|x| x == k).expect("a key");
    let program_index = message.account_keys.len();
    let answer = json!({
        "slot": AFTER_SLOT, "blockTime": 1,
        "transaction": [base64::encode(&wire), "base64"],
        "meta": { "err": null, "fee": 5000, "preBalances": vec![0u64; program_index + 1],
            "postBalances": vec![0u64; program_index + 1],
            "loadedAddresses": { "writable": [], "readonly": [PROGRAM] },
            "innerInstructions": [{ "index": 0, "instructions": [{
                "programIdIndex": program_index,
                "accounts": accounts.iter().map(|(k, _, _)| index_of(k)).collect::<Vec<_>>(),
                "data": data.to_base58() }] }] }
    });
    world
        .lock()
        .expect("world")
        .transactions
        .insert(signature.clone(), answer);
    listed(&world, SPL_PAYMENT_ADDRESS_1, &[
        (&signature, false),
        (SPL_PAYMENT_1, false),
    ]);
    let (coin, _a, _b) = spl_two_agreeing(&world);
    match spl_spend_search(&coin, SPL_PAYMENT_1, &terms).expect("determined") {
        Some(FoundSwapTxSpend::Spent(found)) => {
            let secret = block_on(coin.extract_secret_from_spend(&terms.secret_hash, &found.tx_hex())).expect("secret");
            assert!(
                kdf_crypto::sha256(&secret).to_vec() == terms.secret_hash,
                "the inner claim gives the secret"
            );
            assert!(
                coin.extract_secret(&terms.secret_hash, &found.tx_hex()).is_err(),
                "the bytes alone show no claim"
            );
        },
        _ => panic!("an inner claim is found"),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.12 and T40.6D.14: the token payment's send and the freeze check
// ---------------------------------------------------------------------------------------------------------------

fn one_node_token() -> (SplToken, Stub, Arc<Mutex<World>>) {
    let world = spl_world();
    let stub = node_over(world.clone());
    (token(coin_over(vec![stub.url.clone()])), stub, world)
}

/// The terms of a token payment this coin sends to the captured receiver.
fn my_terms(coin: &SplToken) -> SplTerms {
    SplTerms {
        sender: coin.platform_coin.key_pair.pubkey(),
        ..captured_spl_terms(SPL_PAYMENT_1)
    }
}

fn send_spl_payment(coin: &SplToken, terms: &SplTerms) -> Result<TransactionEnum, TransactionErr> {
    block_on(
        coin.send_maker_payment(
            terms.lock_time as u32,
            &field(&terms.sender),
            &field(&terms.receiver),
            &terms.secret_hash,
            units(terms.amount),
            &None,
        )
        .compat(),
    )
}

#[test]
fn t40_6d_12_spl_a_payment_is_sent_once_and_a_failed_read_sends_nothing() {
    let (coin, stub, world) = one_node_token();
    let terms = my_terms(&coin);

    world
        .lock()
        .expect("world")
        .fail
        .insert("getSignaturesForAddress".to_owned());
    assert!(
        send_spl_payment(&coin, &terms).is_err(),
        "an undetermined read is an error"
    );
    assert!(stub.count("sendTransaction") == 0, "nothing was sent on a failed read");
    world.lock().expect("world").fail.clear();

    let sent = send_spl_payment(&coin, &terms).expect("sent");
    assert!(stub.count("sendTransaction") == 1, "one transaction was sent");
    let TransactionEnum::SolanaTransaction(sent) = sent else {
        panic!("a Solana transaction")
    };
    let instructions = top_level_instructions(&sent.tx_hex()).expect("decodes");
    assert!(
        instructions.len() == 1 && ours_resolved(&instructions[0]) == ours(&terms.payment_instruction(&program())).1,
        "the transaction is the token payment instruction"
    );

    // The payment is now on the chain: a second send with the same terms returns it and pays nothing.
    let (address, _) = terms.payment_address(&program());
    {
        let mut w = world.lock().expect("world");
        // Hand-built answer for the transaction this coin sent.
        w.transactions.insert(
            sent.signature().to_owned(),
            json!({ "slot": 1, "blockTime": 1, "transaction": [base64::encode(&sent.tx_hex()), "base64"],
                "meta": { "err": null, "fee": 5000, "preBalances": [], "postBalances": [] } }),
        );
        w.signatures
            .insert(address.to_string(), vec![sig_entry_at(sent.signature(), 1, false)]);
    }
    let again = send_spl_payment(&coin, &terms).expect("found");
    assert!(
        stub.count("sendTransaction") == 1,
        "the repeated send paid nothing more"
    );
    assert!(
        again.tx_hash() == TransactionEnum::SolanaTransaction(sent).tx_hash(),
        "the existing payment is returned"
    );
}

fn ours_resolved(ix: &ResolvedInstruction) -> Vec<u8> { ix.data.clone() }

#[test]
fn t40_6d_14_spl_a_frozen_own_or_counterparty_account_refuses_the_start_check_and_the_payment() {
    for (own_frozen, text) in [(true, "own"), (false, "counterparty")] {
        let (coin, stub, world) = one_node_token();
        let terms = my_terms(&coin);
        let own = classic_token_account(&terms.sender, &mint());
        let other = classic_token_account(&terms.receiver, &mint());
        put_token_account(&world, &own, &terms.sender, 1_000_000, own_frozen);
        put_token_account(&world, &other, &terms.receiver, 0, !own_frozen);
        let checked = block_on(coin.check_swap_token_accounts(&field(&terms.receiver)));
        assert!(
            matches!(&checked, Err(e) if e.contains(text) && e.contains("frozen")),
            "the start check names the frozen account"
        );
        let sent = send_spl_payment(&coin, &terms);
        assert!(
            error_text(sent).contains(text),
            "the payment is refused, naming the frozen account"
        );
        assert!(stub.count("sendTransaction") == 0, "nothing was sent");
    }
}

#[test]
fn t40_6d_14_spl_a_missing_counterparty_account_passes_and_a_failed_read_refuses() {
    let (coin, _stub, world) = one_node_token();
    let terms = my_terms(&coin);
    put_token_account(
        &world,
        &classic_token_account(&terms.sender, &mint()),
        &terms.sender,
        1_000_000,
        false,
    );
    assert!(
        block_on(coin.check_swap_token_accounts(&field(&terms.receiver))).is_ok(),
        "a counterparty without a token account passes"
    );
    world.lock().expect("world").fail.insert("getAccountInfo".to_owned());
    assert!(
        block_on(coin.check_swap_token_accounts(&field(&terms.receiver))).is_err(),
        "a read still failing at the deadline refuses"
    );
}

#[test]
fn the_freeze_check_retries_a_failed_read_within_the_deadline() {
    let (coin, stub, world) = one_node_token();
    let terms = my_terms(&coin);
    world
        .lock()
        .expect("world")
        .fail_once
        .insert("getAccountInfo".to_owned());
    assert!(
        block_on(coin.check_swap_token_accounts(&field(&terms.receiver))).is_ok(),
        "a read that fails once and then succeeds passes"
    );
    assert!(stub.count("getAccountInfo") >= 3, "the read was tried again");
    // The read after the failure answers a frozen account: that state is the answer.
    put_token_account(
        &world,
        &classic_token_account(&terms.receiver, &mint()),
        &terms.receiver,
        0,
        true,
    );
    world
        .lock()
        .expect("world")
        .fail_once
        .insert("getAccountInfo".to_owned());
    assert!(
        matches!(block_on(coin.check_swap_token_accounts(&field(&terms.receiver))), Err(e) if e.contains("frozen")),
        "the frozen state read after a failure refuses"
    );
}

#[test]
fn an_account_that_is_not_a_token_account_at_the_own_or_the_counterpartys_address_passes_the_freeze_check() {
    for (at_own, at_other) in [(true, false), (false, true), (true, true)] {
        let (coin, _stub, world) = one_node_token();
        let terms = my_terms(&coin);
        if at_own {
            put_system_account(&world, &classic_token_account(&terms.sender, &mint()));
        }
        if at_other {
            put_system_account(&world, &classic_token_account(&terms.receiver, &mint()));
        }
        assert!(
            block_on(coin.check_swap_token_accounts(&field(&terms.receiver))).is_ok(),
            "an account that is not a token account counts as missing, and a missing account is not frozen"
        );
    }
    // A frozen token account next to it still refuses.
    let (coin, _stub, world) = one_node_token();
    let terms = my_terms(&coin);
    put_system_account(&world, &classic_token_account(&terms.sender, &mint()));
    put_token_account(
        &world,
        &classic_token_account(&terms.receiver, &mint()),
        &terms.receiver,
        0,
        true,
    );
    assert!(
        matches!(
            block_on(coin.check_swap_token_accounts(&field(&terms.receiver))),
            Err(e) if e.contains("counterparty") && e.contains("frozen")
        ),
        "a frozen token account still refuses"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// R40.6D.10: the claim and the refund create a missing token account
// ---------------------------------------------------------------------------------------------------------------

/// A token payment to `coin` by the captured sender, as unsigned wire bytes (hand-built: the captured receiver's key
/// is not the coin's), with the captured claim's secret.
fn spl_claim_fixture(coin: &SplToken) -> (SplTerms, Vec<u8>, [u8; 32]) {
    let captured = captured_spl_terms(SPL_PAYMENT_1);
    let terms = SplTerms {
        receiver: coin.platform_coin.key_pair.pubkey(),
        lock_time: 1_795_021_693,
        amount: 10_000,
        ..captured
    };
    let payment = Transaction::new_unsigned(Message::new(
        &[terms.payment_instruction(&program())],
        Some(&terms.sender),
    ));
    let wire = bincode::serialize(&payment).expect("serializes");
    let secret: [u8; 32] = captured_ix(SPL_CLAIM_1, &program()).1[8..40]
        .try_into()
        .expect("a secret");
    (terms, wire, secret)
}

fn is_creation_of(ix: &ResolvedInstruction, wallet: &Pubkey) -> bool {
    ix.program == key(ATA_PROGRAM)
        && ix.data == [1]
        && ix.accounts.get(1) == Some(&classic_token_account(wallet, &mint()))
}

#[test]
fn the_claim_creates_the_receivers_token_account_only_when_it_is_missing() {
    let (probe, _stub, _) = one_node_token();
    let (terms, wire, secret) = spl_claim_fixture(&probe);
    let me = terms.receiver;
    for present in [false, true] {
        let world = spl_world();
        paid_spl(&world, &terms, terms.amount, false);
        if present {
            put_token_account(&world, &classic_token_account(&me, &mint()), &me, 0, false);
        }
        let (coin, a, _b) = spl_two_agreeing(&world);
        for maker in [true, false] {
            let sent = if maker {
                block_on(
                    coin.send_maker_spends_taker_payment(
                        &wire,
                        terms.lock_time as u32,
                        &field(&terms.sender),
                        &secret,
                        &[],
                        &None,
                    )
                    .compat(),
                )
            } else {
                block_on(
                    coin.send_taker_spends_maker_payment(
                        &wire,
                        terms.lock_time as u32,
                        &field(&terms.sender),
                        &secret,
                        &[],
                        &None,
                    )
                    .compat(),
                )
            };
            let TransactionEnum::SolanaTransaction(sent) = sent.expect("sent") else {
                panic!("a Solana transaction")
            };
            let instructions = top_level_instructions(&sent.tx_hex()).expect("decodes");
            let claim = instructions.last().expect("an instruction");
            assert!(
                claim.data == terms.spend_instruction(&program(), &secret).data,
                "the claim instruction is last"
            );
            let created = instructions.iter().any(|ix| is_creation_of(ix, &me));
            assert!(
                created == !present,
                "the creation is there only when the account is missing"
            );
            assert!(
                instructions.len() == if present { 1 } else { 2 },
                "nothing else is in the claim"
            );
        }
        assert!(a.count("sendTransaction") == 2, "both claims were sent");
    }
}

#[test]
fn the_refund_creates_the_senders_token_account_only_when_it_is_missing() {
    for present in [false, true] {
        let (coin, stub, world) = one_node_token();
        let terms = SplTerms {
            lock_time: 1_795_021_693,
            ..my_terms(&coin)
        };
        let me = terms.sender;
        if present {
            put_token_account(&world, &classic_token_account(&me, &mint()), &me, 0, false);
        }
        let own = Transaction::new_unsigned(Message::new(&[terms.payment_instruction(&program())], Some(&me)));
        let refunded = block_on(
            coin.send_maker_refunds_payment(
                &bincode::serialize(&own).expect("serializes"),
                terms.lock_time as u32,
                &field(&terms.receiver),
                &terms.secret_hash,
                &[],
                &None,
            )
            .compat(),
        );
        let TransactionEnum::SolanaTransaction(refunded) = refunded.expect("sent") else {
            panic!("a Solana transaction")
        };
        let instructions = top_level_instructions(&refunded.tx_hex()).expect("decodes");
        assert!(
            instructions.last().map(|ix| ix.data.clone()) == Some(terms.refund_instruction(&program()).data),
            "the refund instruction is last"
        );
        assert!(
            instructions.iter().any(|ix| is_creation_of(ix, &me)) == !present,
            "the creation is there only when the account is missing"
        );
        assert!(
            instructions.len() == if present { 1 } else { 2 },
            "with the account present the refund carries no creation"
        );
        assert!(stub.count("sendTransaction") == 1, "one refund was sent");
    }
}

#[test]
fn the_claim_creates_the_receivers_token_account_when_the_account_there_is_not_a_token_account() {
    let (probe, _stub, _) = one_node_token();
    let (terms, wire, secret) = spl_claim_fixture(&probe);
    let me = terms.receiver;
    let world = spl_world();
    paid_spl(&world, &terms, terms.amount, false);
    put_system_account(&world, &classic_token_account(&me, &mint()));
    let (coin, a, _b) = spl_two_agreeing(&world);
    for maker in [true, false] {
        let sent = if maker {
            block_on(
                coin.send_maker_spends_taker_payment(
                    &wire,
                    terms.lock_time as u32,
                    &field(&terms.sender),
                    &secret,
                    &[],
                    &None,
                )
                .compat(),
            )
        } else {
            block_on(
                coin.send_taker_spends_maker_payment(
                    &wire,
                    terms.lock_time as u32,
                    &field(&terms.sender),
                    &secret,
                    &[],
                    &None,
                )
                .compat(),
            )
        };
        let TransactionEnum::SolanaTransaction(sent) = sent.expect("sent") else {
            panic!("a Solana transaction")
        };
        let instructions = top_level_instructions(&sent.tx_hex()).expect("decodes");
        assert!(
            instructions.len() == 2 && is_creation_of(&instructions[0], &me),
            "the claim first creates the token account: an account that is not a token account counts as missing"
        );
        assert!(
            instructions[1].data == terms.spend_instruction(&program(), &secret).data,
            "the claim instruction is last"
        );
    }
    assert!(a.count("sendTransaction") == 2, "both claims were sent");

    // The receiver's fee answer and the receiving side's admission figure price the creation's rent.
    let claim = 5000 + rent(SPL_TOKEN_ACCOUNT_LEN);
    let receiver = block_on(coin.get_receiver_trade_fee(FeeApproxStage::WithoutApprox).compat()).expect("a fee");
    assert!(
        receiver.coin == "SOL" && receiver.amount == MmNumber::from(lamports_to_sol(claim)),
        "the receiver's fee answer includes the rent of its token account"
    );
    assert!(
        block_on(coin.swap_admission_lamports(SwapSide::Receiver)).expect("a figure") == claim,
        "the receiving side's admission figure includes the rent of its token account"
    );
}

#[test]
fn the_refund_creates_the_senders_token_account_when_the_account_there_is_not_a_token_account() {
    let (coin, stub, world) = one_node_token();
    let terms = SplTerms {
        lock_time: 1_795_021_693,
        ..my_terms(&coin)
    };
    let me = terms.sender;
    put_system_account(&world, &classic_token_account(&me, &mint()));
    let own = Transaction::new_unsigned(Message::new(&[terms.payment_instruction(&program())], Some(&me)));
    let refunded = block_on(
        coin.send_maker_refunds_payment(
            &bincode::serialize(&own).expect("serializes"),
            terms.lock_time as u32,
            &field(&terms.receiver),
            &terms.secret_hash,
            &[],
            &None,
        )
        .compat(),
    );
    let TransactionEnum::SolanaTransaction(refunded) = refunded.expect("sent") else {
        panic!("a Solana transaction")
    };
    let instructions = top_level_instructions(&refunded.tx_hex()).expect("decodes");
    assert!(
        instructions.len() == 2 && is_creation_of(&instructions[0], &me),
        "the refund first creates the token account: an account that is not a token account counts as missing"
    );
    assert!(
        instructions[1].data == terms.refund_instruction(&program()).data,
        "the refund instruction is last"
    );
    assert!(stub.count("sendTransaction") == 1, "one refund was sent");
}

#[test]
fn t40_6d_8_spl_the_refund_gate_is_the_platforms() {
    let world = spl_world();
    world.lock().expect("world").block_time = Some(1_795_000_000);
    let (platform, _a, _b) = two_node_coin(world.clone(), world.clone());
    let coin = token(platform.clone());
    assert!(
        matches!(
            block_on(coin.can_refund_htlc(1_795_000_100).compat()),
            Ok(CanRefundHtlc::HaveToWait(100))
        ),
        "the token waits by the cluster's time"
    );
    assert!(
        matches!(gate(&platform, 1_795_000_000), CanRefundHtlc::CanRefundNow),
        "the platform's gate opens at the lock"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.10: the dex fee of a token
// ---------------------------------------------------------------------------------------------------------------

fn fee_owner() -> Pubkey { Pubkey::new_from_array(FEE_ADDRESS) }

fn is_transfer_checked(ix: &ResolvedInstruction) -> Option<u64> {
    if ix.program != spl_token::ID {
        return None;
    }
    match spl_token::instruction::TokenInstruction::unpack(&ix.data) {
        Ok(spl_token::instruction::TokenInstruction::TransferChecked { amount, decimals }) if decimals == DECIMALS => {
            Some(amount)
        },
        _ => None,
    }
}

#[test]
fn t40_6d_10_spl_the_fee_with_and_without_the_fee_addresss_token_account() {
    for present in [false, true] {
        let (coin, stub, world) = one_node_token();
        if present {
            put_token_account(
                &world,
                &classic_token_account(&fee_owner(), &mint()),
                &fee_owner(),
                0,
                false,
            );
        }
        // 0.0000015 tokens are 1.5 smallest units: the fee is rounded up to 2.
        let sent = block_on(coin.send_taker_fee(&fee_of("0.0000015"), &FEE_ADDRESS, &UUID).compat()).expect("sent");
        assert!(stub.count("sendTransaction") == 1, "one transaction was sent");
        let TransactionEnum::SolanaTransaction(sent) = sent else {
            panic!("a Solana transaction")
        };
        let instructions = top_level_instructions(&sent.tx_hex()).expect("decodes");
        let me = coin.platform_coin.key_pair.pubkey();
        assert!(
            instructions.iter().any(|ix| is_creation_of(ix, &fee_owner())) == !present,
            "the fee address's token account is created only when it is missing"
        );
        let transfer = instructions
            .iter()
            .find(|ix| is_transfer_checked(ix).is_some())
            .expect("a checked transfer");
        assert!(
            is_transfer_checked(transfer) == Some(2),
            "the fee rounded up to the smallest unit"
        );
        assert!(
            transfer.accounts
                == vec![
                    classic_token_account(&me, &mint()),
                    mint(),
                    classic_token_account(&fee_owner(), &mint()),
                    me
                ],
            "from the taker's token account to the fee address's, the taker's key the authority"
        );
        let memo = instructions
            .iter()
            .find(|ix| ix.program == MEMO_PROGRAM_ID)
            .expect("a memo");
        assert!(memo.data == UUID_TEXT.as_bytes(), "the memo is the uuid's text");
        assert!(
            instructions.len() == if present { 2 } else { 3 },
            "nothing else is in the fee transaction"
        );
    }
}

#[test]
fn the_fee_creates_the_fee_addresss_token_account_when_the_account_there_is_not_a_token_account() {
    let (coin, stub, world) = one_node_token();
    coin.platform_coin.set_dex_fee_owner_for_test(Some(fee_owner()));
    put_system_account(&world, &classic_token_account(&fee_owner(), &mint()));
    let sent = block_on(coin.send_taker_fee(&fee_of("0.0000015"), &FEE_ADDRESS, &UUID).compat()).expect("sent");
    assert!(stub.count("sendTransaction") == 1, "one transaction was sent");
    let TransactionEnum::SolanaTransaction(sent) = sent else {
        panic!("a Solana transaction")
    };
    let instructions = top_level_instructions(&sent.tx_hex()).expect("decodes");
    assert!(
        instructions.len() == 3 && is_creation_of(&instructions[0], &fee_owner()),
        "the fee first creates the token account: an account that is not a token account counts as missing"
    );
    assert!(
        is_transfer_checked(&instructions[1]) == Some(2) && instructions[2].program == MEMO_PROGRAM_ID,
        "the transfer and the memo follow the creation"
    );

    // The taker-fee answer and the taker's admission figure price the creation's rent.
    let token_account = rent(SPL_TOKEN_ACCOUNT_LEN);
    let fee_tx = 5000 + token_account;
    let taker = block_on(coin.get_fee_to_send_taker_fee(1.into(), FeeApproxStage::WithoutApprox)).expect("a fee");
    assert!(
        taker.coin == "SOL" && taker.amount == MmNumber::from(lamports_to_sol(fee_tx)),
        "the taker-fee answer includes the rent of the fee address's token account"
    );
    let sending = 5000 + rent(PAYMENT_ACCOUNT_SPACE) + token_account + 5000 + token_account + rent(0);
    assert!(
        block_on(coin.swap_admission_lamports(SwapSide::Sender { taker_fee: true })).expect("a figure")
            == sending + fee_tx,
        "the taker's admission figure includes the rent of the fee address's token account"
    );
}

/// Hand-built: a signed fee transaction of `instructions`, paid by `payer` and signed by `signers` too (no captured
/// token dex-fee transaction exists), as the node's answer for its signature.
fn spl_fee_answer(instructions: &[Instruction], payer: &Keypair, signers: &[&Keypair], failed: bool) -> (String, Json) {
    let message = Message::new(instructions, Some(&payer.pubkey()));
    let mut tx = Transaction::new_unsigned(message);
    let mut all: Vec<&Keypair> = vec![payer];
    all.extend_from_slice(signers);
    tx.try_sign(&all, solana_hash::Hash::default()).expect("signs");
    let wire = bincode::serialize(&tx).expect("serializes");
    let keys = tx.message.account_keys.len();
    let answer = json!({
        "slot": 5, "blockTime": 1,
        "transaction": [base64::encode(&wire), "base64"],
        "meta": { "err": if failed { json!({"InstructionError": [0, "Custom"]}) } else { Json::Null }, "fee": 5000,
            "preBalances": vec![0u64; keys], "postBalances": vec![0u64; keys] }
    });
    (tx.signatures[0].to_string(), answer)
}

fn checked(authority: &Pubkey, mint: &Pubkey, destination: &Pubkey, amount: u64) -> Instruction {
    spl_token::instruction::transfer_checked(
        &spl_token::ID,
        &classic_token_account(authority, mint),
        mint,
        destination,
        authority,
        &[],
        amount,
        DECIMALS,
    )
    .expect("a transfer")
}

fn validate_spl_fee_of(coin: &SplToken, world: &Arc<Mutex<World>>, answer: (String, Json), min_block: u64) -> bool {
    let (signature, answer) = answer;
    world
        .lock()
        .expect("world")
        .transactions
        .insert(signature, answer.clone());
    let wire = base64::decode(answer["transaction"][0].as_str().expect("wire")).expect("base64");
    let tx = TransactionEnum::from(SolanaSwapTx::from_wire(&wire).expect("a transaction"));
    let dex_fee = fee_of("0.0078");
    block_on(
        coin.validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: &swap_key_field(&generate_key_pair_from_iguana_seed("a taker".to_owned()).pubkey()),
            fee_addr: &FEE_ADDRESS,
            dex_fee: &dex_fee,
            min_block_number: min_block,
            uuid: &UUID,
        })
        .compat(),
    )
    .is_ok()
}

#[test]
fn t40_6d_10_spl_the_fee_validation_checks_amount_sender_authority_destination_mint_memo_and_height() {
    let (coin, _stub, world) = one_node_token();
    let taker = generate_key_pair_from_iguana_seed("a taker".to_owned());
    let other = generate_key_pair_from_iguana_seed("another payer".to_owned());
    let me = taker.pubkey();
    let to = classic_token_account(&fee_owner(), &mint());
    let memo = || memo_instruction(UUID_TEXT);
    // 0.0078 tokens are 7800 smallest units.
    let good = || spl_fee_answer(&[checked(&me, &mint(), &to, 7_800), memo()], &taker, &[], false);
    assert!(
        validate_spl_fee_of(&coin, &world, good(), 1_000_000),
        "a valid fee (at the start height)"
    );
    let with_creation = spl_fee_answer(
        &[
            create_classic_token_account(&me, &fee_owner(), &mint()),
            checked(&me, &mint(), &to, 7_800),
            memo(),
        ],
        &taker,
        &[],
        false,
    );
    assert!(
        validate_spl_fee_of(&coin, &world, with_creation, 1_000_000),
        "a valid fee that creates the fee address's token account"
    );
    let refused = [
        (
            spl_fee_answer(&[checked(&me, &mint(), &to, 7_799), memo()], &taker, &[], false),
            "a fee below the expected amount",
        ),
        (
            spl_fee_answer(
                &[checked(&other.pubkey(), &mint(), &to, 7_800), memo()],
                &other,
                &[],
                false,
            ),
            "a fee paid by another key",
        ),
        (
            spl_fee_answer(
                &[checked(&other.pubkey(), &mint(), &to, 7_800), memo()],
                &taker,
                &[&other],
                false,
            ),
            "a fee whose authority is another key",
        ),
        (
            spl_fee_answer(
                &[
                    checked(
                        &me,
                        &mint(),
                        &classic_token_account(&Pubkey::new_from_array([5u8; 32]), &mint()),
                        7_800,
                    ),
                    memo(),
                ],
                &taker,
                &[],
                false,
            ),
            "a fee to another destination",
        ),
        (
            spl_fee_answer(
                &[checked(&me, &Pubkey::new_from_array([3u8; 32]), &to, 7_800), memo()],
                &taker,
                &[],
                false,
            ),
            "a fee of another mint",
        ),
        (
            spl_fee_answer(
                &[
                    checked(&me, &mint(), &to, 7_800),
                    memo_instruction("00000000-0000-0000-0000-000000000000"),
                ],
                &taker,
                &[],
                false,
            ),
            "the fee of another swap (other memo)",
        ),
        (
            spl_fee_answer(
                &[
                    spl_token::instruction::transfer(
                        &spl_token::ID,
                        &classic_token_account(&me, &mint()),
                        &to,
                        &me,
                        &[],
                        7_800,
                    )
                    .expect("a transfer"),
                    memo(),
                ],
                &taker,
                &[],
                false,
            ),
            "a plain Transfer instead of TransferChecked",
        ),
        (
            spl_fee_answer(
                &[
                    checked(&me, &mint(), &to, 3_900),
                    checked(&me, &mint(), &to, 3_900),
                    memo(),
                ],
                &taker,
                &[],
                false,
            ),
            "two transfers whose sum reaches the amount but neither alone",
        ),
        (
            spl_fee_answer(&[checked(&me, &mint(), &to, 7_800), memo()], &taker, &[], true),
            "a failed fee transaction",
        ),
    ];
    for (answer, _case) in refused {
        assert!(
            !validate_spl_fee_of(&coin, &world, answer, 1_000_000),
            "a fee that breaks one rule is refused"
        );
    }
    assert!(
        !validate_spl_fee_of(&coin, &world, good(), 1_000_001),
        "a transfer from before the swap's start is refused"
    );
}

#[test]
fn t40_6d_10_spl_a_fee_from_another_token_account_than_the_takers_is_refused() {
    let (coin, _stub, world) = one_node_token();
    let taker = generate_key_pair_from_iguana_seed("a taker".to_owned());
    let me = taker.pubkey();
    let to = classic_token_account(&fee_owner(), &mint());
    let from = |source: &Pubkey| {
        spl_token::instruction::transfer_checked(&spl_token::ID, source, &mint(), &to, &me, &[], 7_800, DECIMALS)
            .expect("a transfer")
    };
    let answer = |source: &Pubkey| spl_fee_answer(&[from(source), memo_instruction(UUID_TEXT)], &taker, &[], false);
    assert!(
        validate_spl_fee_of(&coin, &world, answer(&classic_token_account(&me, &mint())), 1_000_000),
        "the fee from the taker's own token account is valid"
    );
    let other_wallet = generate_key_pair_from_iguana_seed("another payer".to_owned()).pubkey();
    for source in [
        classic_token_account(&other_wallet, &mint()),
        Pubkey::new_from_array([7u8; 32]),
    ] {
        assert!(
            !validate_spl_fee_of(&coin, &world, answer(&source), 1_000_000),
            "a fee from another token account, the taker's key the authority, is refused"
        );
    }
}

fn memo_instruction(text: &str) -> Instruction { super::swap_program::memo_instruction(text) }

// ---------------------------------------------------------------------------------------------------------------
// T40.6D.11: the fee answers and the admission of a token leg
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn t40_6d_11_spl_the_fee_answers_and_the_admission_figures() {
    let sol = |lamports: u64| MmNumber::from(lamports_to_sol(lamports));
    let deposits = rent(PAYMENT_ACCOUNT_SPACE) + rent(SPL_TOKEN_ACCOUNT_LEN);
    let token_account = rent(SPL_TOKEN_ACCOUNT_LEN);
    let reserve = rent(0);
    for (own_account, fee_account) in [(false, false), (true, true), (false, true), (true, false)] {
        let (coin, _stub, world) = one_node_token();
        coin.platform_coin.set_dex_fee_owner_for_test(Some(fee_owner()));
        let me = coin.platform_coin.key_pair.pubkey();
        if own_account {
            put_token_account(&world, &classic_token_account(&me, &mint()), &me, 0, false);
        }
        if fee_account {
            put_token_account(
                &world,
                &classic_token_account(&fee_owner(), &mint()),
                &fee_owner(),
                0,
                false,
            );
        }
        let sender =
            block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
                .expect("a fee");
        assert!(
            sender.coin == "SOL" && sender.amount == sol(5000 + deposits),
            "the payment's fee plus the payment account's and the vault's rents, in SOL"
        );
        assert!(!sender.paid_from_trading_vol, "not paid from the trading volume");
        let per_swap = block_on(coin.get_trade_fee().compat()).expect("a fee");
        assert!(per_swap.amount == sol(5000 + deposits), "the fee of one token payment");
        let claim = 5000 + if own_account { 0 } else { token_account };
        let receiver = block_on(coin.get_receiver_trade_fee(FeeApproxStage::WithoutApprox).compat()).expect("a fee");
        assert!(
            receiver.coin == "SOL" && receiver.amount == sol(claim),
            "the claim's fee, plus the rent of the receiver's token account when it has none"
        );
        let fee_tx = 5000 + if fee_account { 0 } else { token_account };
        let taker = block_on(coin.get_fee_to_send_taker_fee(1.into(), FeeApproxStage::WithoutApprox)).expect("a fee");
        assert!(
            taker.coin == "SOL" && taker.amount == sol(fee_tx),
            "the fee transaction's fee, plus the rent of the fee address's token account when it is missing"
        );

        let admission = |side| block_on(coin.swap_admission_lamports(side)).expect("a figure");
        // The sending side: the payment's fee and deposits, one refund, the rent of the token account the refund may
        // recreate, and the wallet's own minimum.
        let sending = 5000 + deposits + 5000 + token_account + reserve;
        assert!(
            admission(SwapSide::Sender { taker_fee: false }) == sending,
            "the sending side includes the rent of one classic token account"
        );
        assert!(
            admission(SwapSide::Sender { taker_fee: true }) == sending + fee_tx,
            "the taker adds the fee transaction's figures"
        );
        assert!(admission(SwapSide::Receiver) == claim, "the receiving side");
    }
    // Without the network's fee address the taker fee's answer is an error, not a guess.
    let (coin, _stub, _) = one_node_token();
    assert!(
        block_on(coin.get_fee_to_send_taker_fee(1.into(), FeeApproxStage::WithoutApprox)).is_err(),
        "the fee address must be known"
    );
}

#[test]
fn the_dex_fee_owner_is_the_networks_ed25519_key() {
    let coin = coin_over(vec!["http://127.0.0.1:1".to_owned()]);
    for netid in [8762u16, 6133] {
        coin.set_dex_fee_owner_for_netid(netid);
        let expected = mm2_net_config::net_config_for(netid)
            .and_then(|config| hex::decode(config.dex_fee_pubkey_ed25519()).ok())
            .expect("a configured key");
        assert!(
            coin.dex_fee_owner().map(|owner| owner.to_bytes().to_vec()) == Some(expected),
            "the fee owner is the network's ed25519 dex-fee key"
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// D40.6B.4 (a), R40.6D.2: a Token-2022 token and a wallet-only platform
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn every_swap_and_trade_fee_method_of_a_token_2022_token_refuses_without_a_node_call() {
    let (platform, stub, _world) = {
        let world = spl_world();
        let stub = node_over(world.clone());
        (coin_over(vec![stub.url.clone()]), stub, world)
    };
    platform.set_dex_fee_owner_for_test(Some(fee_owner()));
    let coin = token_of(platform, TOKEN_2022_PROGRAM_ID);
    let terms = captured_spl_terms(SPL_PAYMENT_1);
    let wire = spl_wire(SPL_PAYMENT_1);
    let (h, s, r) = (terms.secret_hash.to_vec(), field(&terms.sender), field(&terms.receiver));
    let refused = |text: String| text.contains(TOKEN_2022_NOT_SUPPORTED);
    let tx_refused = |result: Result<TransactionEnum, TransactionErr>| refused(error_text(result));
    let lock = terms.lock_time as u32;
    let input = || ValidatePaymentInput {
        payment_tx: wire.clone(),
        time_lock: lock,
        taker_pub: r.clone(),
        maker_pub: s.clone(),
        secret_hash: h.clone(),
        amount: units(terms.amount),
        swap_contract_address: None,
        try_spv_proof_until: 0,
        confirmations: 1,
    };
    let fee_tx = TransactionEnum::from(SolanaSwapTx::from_wire(&wire).expect("a transaction"));
    let dex_fee = fee_of("0.0078");
    let answers = [
        tx_refused(block_on(coin.send_taker_fee(&dex_fee, &FEE_ADDRESS, &UUID).compat())),
        tx_refused(block_on(
            coin.send_maker_payment(lock, &s, &r, &h, units(1), &None).compat(),
        )),
        tx_refused(block_on(
            coin.send_taker_payment(lock, &s, &r, &h, units(1), &None).compat(),
        )),
        tx_refused(block_on(
            coin.send_maker_spends_taker_payment(&wire, lock, &s, &[1u8; 32], &[], &None)
                .compat(),
        )),
        tx_refused(block_on(
            coin.send_taker_spends_maker_payment(&wire, lock, &s, &[1u8; 32], &[], &None)
                .compat(),
        )),
        tx_refused(block_on(
            coin.send_taker_refunds_payment(&wire, lock, &r, &h, &[], &None)
                .compat(),
        )),
        tx_refused(block_on(
            coin.send_maker_refunds_payment(&wire, lock, &r, &h, &[], &None)
                .compat(),
        )),
        refused(
            block_on(
                coin.validate_fee(ValidateFeeArgs {
                    fee_tx: &fee_tx,
                    expected_sender: &s,
                    fee_addr: &FEE_ADDRESS,
                    dex_fee: &dex_fee,
                    min_block_number: 0,
                    uuid: &UUID,
                })
                .compat(),
            )
            .expect_err("refused"),
        ),
        refused(block_on(coin.validate_maker_payment(input()).compat()).expect_err("refused")),
        refused(block_on(coin.validate_taker_payment(input()).compat()).expect_err("refused")),
        refused(block_on(coin.check_if_my_payment_sent(lock, &s, &r, &h, 0, &None).compat()).expect_err("refused")),
        refused(
            block_on(
                coin.check_if_my_payment_sent_for_amount(lock, &s, &r, &h, 0, &None, &units(1))
                    .compat(),
            )
            .expect_err("refused"),
        ),
        refused(block_on(coin.search_for_swap_tx_spend_my(lock, &s, &r, &h, &wire, 0, &None)).expect_err("refused")),
        refused(block_on(coin.search_for_swap_tx_spend_other(lock, &s, &r, &h, &wire, 0, &None)).expect_err("refused")),
        refused(coin.extract_secret(&h, &wire).expect_err("refused")),
        refused(block_on(coin.extract_secret_from_spend(&h, &wire)).expect_err("refused")),
        refused(block_on(coin.can_refund_htlc(1).compat()).expect_err("refused")),
        matches!(
            coin.negotiate_swap_contract_addr(Some(program().as_ref()))
                .map_err(|e| e.into_inner()),
            Err(NegotiateSwapContractAddrErr::NoSwapContract)
        ),
        matches!(
            coin.derive_htlc_pubkey(&keys::Public::Compressed(Default::default())).map_err(|e| e.into_inner()),
            Err(HtlcPubkeyError::NotAvailable(text)) if refused(text.clone())
        ),
        matches!(
            coin.validate_other_pubkey(&r).map_err(|e| e.into_inner()),
            Err(HtlcPubkeyError::NotAvailable(text)) if refused(text.clone())
        ),
        refused(coin.check_swap_volume_units(&units(1)).expect_err("refused")),
        refused(block_on(coin.get_trade_fee().compat()).expect_err("refused")),
        refused(
            block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
                .expect_err("refused")
                .to_string(),
        ),
        refused(
            block_on(coin.get_receiver_trade_fee(FeeApproxStage::WithoutApprox).compat())
                .expect_err("refused")
                .to_string(),
        ),
        refused(
            block_on(coin.get_fee_to_send_taker_fee(1.into(), FeeApproxStage::WithoutApprox))
                .expect_err("refused")
                .to_string(),
        ),
        coin.swap_contract_address().is_none(),
        refused(block_on(coin.swap_admission_lamports(SwapSide::Receiver)).expect_err("refused")),
        refused(block_on(coin.check_swap_token_accounts(&r)).expect_err("refused")),
        refused(block_on(coin.wait_for_confirmations(&wire, 1, false, 0, 1).compat()).expect_err("refused")),
        refused(
            block_on(coin.wait_for_tx_spend(&wire, 0, 0, &None).compat())
                .map(|_| ())
                .map_err(|e| e.get_plain_text_format())
                .expect_err("refused"),
        ),
        refused(coin.tx_enum_from_bytes(&wire).expect_err("refused")),
    ];
    assert!(answers.iter().all(|refused| *refused), "every method refuses the token");
    assert!(stub.log.lock().expect("log").is_empty(), "no node was contacted");
}

#[test]
fn an_spl_operation_of_a_wallet_only_platform_answers_the_platforms_reason() {
    let (coin, stub, _world) = one_node_token();
    coin.platform_coin
        .set_swap_state_for_test(SwapProgramState::WalletOnly(WalletOnlyReason::NoProgramConfigured));
    let reason = format!("SOL cannot trade: {}", WalletOnlyReason::NoProgramConfigured);
    let terms = my_terms(&coin);
    assert!(
        error_text(send_spl_payment(&coin, &terms)).contains(&reason),
        "the payment answers the platform's reason"
    );
    assert!(
        block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
            .expect_err("refused")
            .to_string()
            .contains(&reason),
        "the fee answer names the platform's reason"
    );
    assert!(
        block_on(coin.check_swap_token_accounts(&field(&terms.receiver)))
            .expect_err("refused")
            .contains(&reason),
        "the start check names the platform's reason"
    );
    assert!(
        matches!(
            coin.negotiate_swap_contract_addr(Some(program().as_ref()))
                .map_err(|e| e.into_inner()),
            Err(NegotiateSwapContractAddrErr::NoSwapContract)
        ),
        "no contract to negotiate"
    );
    assert!(coin.swap_contract_address().is_none(), "no contract address");
    assert!(stub.count("sendTransaction") == 0, "nothing was sent");
}

#[test]
fn the_contract_field_and_the_key_field_of_a_token_are_its_platforms() {
    let (coin, _stub, _world) = one_node_token();
    assert!(
        coin.swap_contract_address() == coin.platform_coin.swap_contract_address(),
        "the token's contract is the platform's program"
    );
    assert!(
        coin.negotiate_swap_contract_addr(Some(program().as_ref())).is_ok(),
        "the platform's program is accepted"
    );
    assert!(
        coin.negotiate_swap_contract_addr(Some(&[1u8; 32])).is_err(),
        "another program ends the negotiation"
    );
    let node_key = keys::Public::Compressed(Default::default());
    let mine = coin.derive_htlc_pubkey(&node_key).expect("a field");
    assert!(
        mine == swap_key_field(&coin.platform_coin.key_pair.pubkey()),
        "the key field is the platform's key"
    );
    assert!(coin.validate_other_pubkey(&mine).is_err(), "the own key is refused");
    assert!(
        coin.validate_other_pubkey(&field(&captured_spl_terms(SPL_PAYMENT_1).receiver))
            .is_ok(),
        "a counterparty key is accepted"
    );
    assert!(
        coin.tx_enum_from_bytes(&spl_wire(SPL_PAYMENT_1)).is_ok(),
        "a Solana transaction decodes"
    );
}
