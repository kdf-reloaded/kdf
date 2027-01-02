//! CRD ch.20 R-W1, the note of 2027-01-02 (T-W8 to T-W13): a Sia `withdraw` under an HD wallet honors `from`, on the
//! direct method and on `task::withdraw::init`, against a scripted walletd. No wait and no public network.
//!
//! Test messages are literal, and nothing below formats an address, a key, a transaction or an error text: the
//! checks compare values with `assert!` and a literal label, or compare labels and numbers.

use super::swap_evidence_read_tests::coin_with;
use super::*;
use crate::answer_stub::http_response;
use crate::hd_wallet::{HDAccountOps, HDAddressId, NewAccountIndex};
use crate::rpc_command::init_withdraw::{init_withdraw, withdraw_status, WithdrawCompatRpcStatus, WithdrawStatusRequest};
use crate::siacoin::sia_hd_wallet::{create_new_account, derive_address, derive_address_keypair,
                                    set_known_addresses_number, SiaHDAccount};
use crate::{HttpStatusCode, WithdrawError};
use common::block_on;
use crypto::{Bip44Chain, CryptoCtx, GlobalHDAccountArc, KeyPairPolicy};
use mm2_core::mm_ctx::MmCtxBuilder;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

/// The standard BIP39 test mnemonic. DO NOT use in production.
const TEST_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const SC: u128 = 1_000_000_000_000_000_000_000_000;
/// The rate walletd reports, in hastings per byte.
const FEE_RATE: &str = "1000000000000000";
const RECIPIENT: &str = "c34caa97740668de2bbdb7174572ed64c861342bf27e80313cbfa02e9251f52e30aad3892533";
/// The known external addresses of account 0 and of account 1.
const KNOWN_IN_ACCOUNT_0: u32 = 3;
const KNOWN_IN_ACCOUNT_1: u32 = 1;

/// The scripted walletd: the unspent outputs of each address, and what it was asked for.
struct Walletd {
    /// `(address, outputs)`, each output a listing entry as walletd gives it.
    outputs: Vec<(String, Vec<Json>)>,
    /// The requests after the connection probe, in order: `"fee"`, `"listing"`, `"other"`.
    steps: Vec<&'static str>,
    /// The address of each listing request, in order.
    listed: Vec<String>,
}

fn ok(body: &Json) -> Vec<u8> { http_response("200 OK", "application/json", body.to_string().as_bytes()) }

fn index(height: u64) -> Json { json!({ "height": height, "id": format!("{height:064x}") }) }

impl Walletd {
    fn answer(&mut self, request: &str) -> Vec<u8> {
        if request.starts_with("GET /api/txpool/fee ") {
            self.steps.push("fee");
            return ok(&json!(FEE_RATE));
        }
        if let Some(rest) = request.strip_prefix("GET /api/addresses/") {
            if let Some((address, _)) = rest.split_once("/outputs/siacoin") {
                self.steps.push("listing");
                self.listed.push(address.to_owned());
                let outputs = self
                    .outputs
                    .iter()
                    .find(|(owner, _)| owner == address)
                    .map(|(_, outputs)| outputs.clone())
                    .unwrap_or_default();
                return ok(&json!({ "basis": index(20), "outputs": outputs }));
            }
        }
        self.steps.push("other");
        http_response("404 Not Found", "text/plain", b"not scripted\n")
    }
}

/// The listing entry of the unspent output `n` of `address`.
fn output(n: u32, value: u128, address: &Address) -> Json {
    json!({
        "id": format!("{n:064x}"),
        "stateElement": { "leafIndex": u64::from(n), "merkleProof": [format!("{:064x}", n + 1000)] },
        "siacoinOutput": { "value": value.to_string(), "address": address.to_string() },
        "maturityHeight": 0,
    })
}

/// The identifier of output `n`, as the listing and a transaction input write it.
fn output_id(n: u32) -> Json { json!(format!("{n:064x}")) }

fn test_global_hd() -> GlobalHDAccountArc {
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let crypto_ctx = CryptoCtx::init_with_global_hd_account(ctx, TEST_MNEMONIC).expect("valid test mnemonic");
    match crypto_ctx.key_pair_policy() {
        KeyPairPolicy::GlobalHDAccount(global_hd) => global_hd.clone(),
        KeyPairPolicy::Iguana => panic!("expected a global-HD test context"),
    }
}

/// The two accounts of the fixture wallet, as they were when the coin was built.
struct Accounts {
    zero: SiaHDAccount,
    one: SiaHDAccount,
}

impl Accounts {
    fn address(&self, account: u32, address_id: u32) -> Address {
        let held = if account == 0 { &self.zero } else { &self.one };
        derive_address(held, Bip44Chain::External, address_id).unwrap().address
    }

    fn public_key(&self, account: u32, address_id: u32) -> PublicKey {
        let held = if account == 0 { &self.zero } else { &self.one };
        derive_address(held, Bip44Chain::External, address_id).unwrap().pubkey
    }
}

struct Fixture {
    coin: SiaCoin,
    walletd: Arc<StdMutex<Walletd>>,
    accounts: Accounts,
    /// The number of requests the scripted server had seen when the coin was built (the connection probe).
    baseline: usize,
    seen: Arc<std::sync::atomic::AtomicUsize>,
}

/// The output numbers of the fixture: account 0 address 0 holds a large output, address 1 two modest ones, address 2
/// one; account 1 address 0 holds one.
const OUT_A0: u32 = 1;
const OUT_A1_SMALL: u32 = 2;
const OUT_A1_BIG: u32 = 3;
const OUT_A2: u32 = 4;
const OUT_B0: u32 = 5;

/// An HD coin of account 0 (three known addresses) and account 1 (one), over a walletd that lists the outputs above.
/// The activation key is the one of the single-address path, as activation builds it.
fn hd_fixture() -> Fixture {
    let global_hd = test_global_hd();
    let wallet = SiaHDWallet::new(&global_hd, 20).expect("the wallet root derives");
    let mut held = Vec::new();
    for known in [KNOWN_IN_ACCOUNT_0, KNOWN_IN_ACCOUNT_1] {
        let mut account = block_on(create_new_account(&wallet, NewAccountIndex::LowestUnused)).unwrap();
        block_on(set_known_addresses_number(
            &wallet,
            &mut account,
            Bip44Chain::External,
            known,
        ))
        .unwrap();
        held.push(account.clone());
    }
    let one = held.remove(1);
    let zero = held.remove(0);
    let accounts = Accounts { zero, one };

    let outputs = vec![
        (accounts.address(0, 0).to_string(), vec![output(
            OUT_A0,
            100 * SC,
            &accounts.address(0, 0),
        )]),
        (accounts.address(0, 1).to_string(), vec![
            output(OUT_A1_SMALL, 2 * SC, &accounts.address(0, 1)),
            output(OUT_A1_BIG, 3 * SC, &accounts.address(0, 1)),
        ]),
        (accounts.address(0, 2).to_string(), vec![output(
            OUT_A2,
            7 * SC,
            &accounts.address(0, 2),
        )]),
        (accounts.address(1, 0).to_string(), vec![output(
            OUT_B0,
            11 * SC,
            &accounts.address(1, 0),
        )]),
    ];
    let walletd = Arc::new(StdMutex::new(Walletd {
        outputs,
        steps: Vec::new(),
        listed: Vec::new(),
    }));
    let answering = walletd.clone();
    let (mut coin, seen) = coin_with(crate::SwapEvidencePolicy::NotAdopted, move |request| {
        answering.lock().unwrap().answer(request)
    });
    let activation_key = global_hd
        .derive_ed25519_signing_key(&SINGLE_ADDRESS_MODE_PATH)
        .expect("the single-address path derives");
    let activation_keypair = SiaKeypair::from_private_bytes(activation_key.signing_key.as_bytes()).unwrap();
    coin.priv_key_policy = Arc::new(PrivKeyPolicy::KeyPair(activation_keypair));
    coin.derivation_method = Arc::new(DerivationMethod::HDWallet(wallet));
    let baseline = seen.load(AtomicOrdering::SeqCst);
    Fixture {
        coin,
        walletd,
        accounts,
        baseline,
        seen,
    }
}

impl Fixture {
    fn steps(&self) -> Vec<&'static str> { self.walletd.lock().unwrap().steps.clone() }

    fn listed(&self) -> Vec<String> { self.walletd.lock().unwrap().listed.clone() }

    /// Whether walletd has seen no request since the coin was built.
    fn saw_no_request(&self) -> bool {
        self.seen.load(AtomicOrdering::SeqCst) == self.baseline && self.steps().is_empty()
    }

    /// The direct method.
    fn withdraw(&self, request: Json) -> Result<TransactionDetails, MmError<WithdrawError>> {
        let request: WithdrawRequest = serde_json::from_value(request).expect("a well-formed request");
        block_on(direct_withdraw(&self.coin, request))
    }

    /// `task::withdraw::init` and the status polls, through the coin registry of a fresh context.
    fn task_withdraw(&self, request: Json) -> Result<TransactionDetails, WithdrawError> {
        let request: WithdrawRequest = serde_json::from_value(request).expect("a well-formed request");
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let coins_ctx = crate::CoinsContext::from_ctx(&ctx).unwrap();
        block_on(coins_ctx.add_coin(crate::MmCoinEnum::SiaCoin(self.coin.clone()))).unwrap();
        let init = block_on(init_withdraw(ctx.clone(), request)).unwrap();
        let started = Instant::now();
        loop {
            let status = block_on(withdraw_status(ctx.clone(), WithdrawStatusRequest {
                task_id: init.task_id,
                forget_if_finished: false,
            }))
            .unwrap_or_else(|_| panic!("the status of the task is known"));
            match status {
                WithdrawCompatRpcStatus::Ok(details) => return Ok(details),
                WithdrawCompatRpcStatus::Error(error) => return Err(error),
                _ => (),
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the task withdraw did not finish"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The direct `withdraw` of the coin, as the RPC layer calls it.
async fn direct_withdraw(
    coin: &SiaCoin,
    request: WithdrawRequest,
) -> Result<TransactionDetails, MmError<WithdrawError>> {
    use futures::compat::Future01CompatExt;
    MmCoin::withdraw(coin, request).compat().await
}

/// A request in the wire form of `withdraw`, with the `from` member when given.
fn request(from: Option<Json>, amount: &str, max: bool) -> Json {
    let mut request = json!({ "coin": "SC", "to": RECIPIENT, "amount": amount, "max": max });
    if let Some(from) = from {
        request["from"] = from;
    }
    request
}

fn by_id(account_id: u32, chain: &str, address_id: u32) -> Json {
    json!({ "account_id": account_id, "chain": chain, "address_id": address_id })
}

fn by_path(path: &str) -> Json { json!({ "derivation_path": path }) }

/// The transaction a completed withdrawal carries, read from the hex carrier.
fn tx_of(details: &TransactionDetails) -> V2Transaction { serde_json::from_slice(&details.tx_hex.0).unwrap() }

fn input_ids(tx: &V2Transaction) -> Vec<Json> {
    tx.siacoin_inputs
        .iter()
        .map(|input| serde_json::to_value(&input.parent).unwrap()["id"].clone())
        .collect()
}

/// Whether every input of `tx` is satisfied by the public key `key` alone, with one signature of `key` over the
/// signing hash of `tx`.
fn signed_by_only(tx: &V2Transaction, key: &PublicKey) -> bool {
    let hash = tx.input_sig_hash();
    let policy = serde_json::to_value(SpendPolicy::PublicKey(key.clone())).unwrap();
    !tx.siacoin_inputs.is_empty()
        && tx.siacoin_inputs.iter().all(|input| {
            let signatures = &input.satisfied_policy.signatures;
            serde_json::to_value(&input.satisfied_policy.policy).unwrap() == policy
                && signatures.len() == 1
                && key.verify(&hash.0, &signatures[0]).is_ok()
        })
}

/// The label of a refusal, and the account it names when it names one.
fn refusal_of(error: &WithdrawError) -> (&'static str, Option<u32>) {
    match error {
        WithdrawError::UnexpectedFromAddress(_) => ("UnexpectedFromAddress", None),
        WithdrawError::UnknownAccount { account_id } => ("UnknownAccount", Some(*account_id)),
        _ => ("other error", None),
    }
}

fn assert_refused(f: &Fixture, from: Json, expected: (&'static str, Option<u32>)) {
    let error = f
        .withdraw(request(Some(from.clone()), "1", false))
        .unwrap_err()
        .into_inner();
    assert_eq!(refusal_of(&error), expected);
    assert_eq!(error.status_code().as_u16(), 400, "a refusal of a selector is a 400");
    assert!(f.saw_no_request(), "a refused selector asks walletd nothing");

    // The task route answers the same variant in the status of the task, and asks walletd nothing either.
    let error = f.task_withdraw(request(Some(from), "1", false)).unwrap_err();
    assert_eq!(refusal_of(&error), expected);
    assert!(
        f.saw_no_request(),
        "a refused selector of the task route asks walletd nothing"
    );
}

/// T-W8: the address-id selector at index 1 of account 0 is the sender on both routes: its outputs only, the change
/// to it, its key signs, and `from` of the result is it.
#[test]
fn t_w8_address_id_selector_spends_from_the_selected_address() {
    let f = hd_fixture();
    let address_1 = f.accounts.address(0, 1);
    let key_1 = f.accounts.public_key(0, 1);
    let key_0 = f.accounts.public_key(0, 0);

    for route in ["direct", "task"] {
        let body = request(Some(by_id(0, "External", 1)), "4", false);
        let details = if route == "direct" {
            f.withdraw(body).unwrap()
        } else {
            f.task_withdraw(body).unwrap()
        };
        let tx = tx_of(&details);

        // 4 SC needs both outputs of address 1 (3 SC and 2 SC); nothing of address 0 or 2.
        let mut ids = input_ids(&tx);
        ids.sort_by_key(|id| id.to_string());
        assert!(
            ids == vec![output_id(OUT_A1_SMALL), output_id(OUT_A1_BIG)],
            "the inputs are the outputs of the selected address only"
        );
        assert_eq!(tx.siacoin_outputs.len(), 2, "one payment and one change output");
        assert!(tx.siacoin_outputs[0].address.to_string() == RECIPIENT);
        assert!(
            tx.siacoin_outputs[1].address == address_1,
            "the change returns to the selected address"
        );
        assert_eq!(
            tx.siacoin_outputs[0].value.0 + tx.siacoin_outputs[1].value.0 + tx.miner_fee.0,
            5 * SC,
            "the outputs and the fee are the inputs"
        );
        assert!(signed_by_only(&tx, &key_1), "the key of the selected address signs");
        assert!(!signed_by_only(&tx, &key_0), "the activation key does not sign");
        assert!(
            details.from == vec![address_1.to_string()],
            "from of the result is the selected address"
        );
    }
    assert!(
        f.listed().iter().all(|a| *a == address_1.to_string()),
        "only the selected address is listed"
    );
    assert_eq!(f.steps().iter().filter(|s| **s == "listing").count(), 2);
}

/// T-W9: the derivation-path selector for the same address is the same transaction as the address-id selector.
#[test]
fn t_w9_derivation_path_selector_is_the_same_transaction() {
    let f = hd_fixture();

    let by_id_tx = f.withdraw(request(Some(by_id(0, "External", 1)), "4", false)).unwrap();
    let by_path_tx = f
        .withdraw(request(Some(by_path("m/44'/1991'/0'/0'/1'")), "4", false))
        .unwrap();
    let by_path_task = f
        .task_withdraw(request(Some(by_path("m/44'/1991'/0'/0'/1'")), "4", false))
        .unwrap();

    assert!(
        by_id_tx.tx_hex == by_path_tx.tx_hex,
        "both forms build the same transaction"
    );
    assert!(
        by_id_tx.tx_hex == by_path_task.tx_hex,
        "the task route builds the same transaction"
    );
    assert!(by_id_tx.from == by_path_tx.from && by_id_tx.from == by_path_task.from);
}

/// T-W10: `max` from address 1 spends exactly the outputs of address 1, with no change.
#[test]
fn t_w10_max_spends_the_whole_balance_of_the_selected_address() {
    let f = hd_fixture();
    let key_1 = f.accounts.public_key(0, 1);

    let details = f.withdraw(request(Some(by_id(0, "External", 1)), "0", true)).unwrap();
    let tx = tx_of(&details);

    let mut ids = input_ids(&tx);
    ids.sort_by_key(|id| id.to_string());
    assert!(
        ids == vec![output_id(OUT_A1_SMALL), output_id(OUT_A1_BIG)],
        "max spends every output of the selected address and no other"
    );
    assert_eq!(tx.siacoin_outputs.len(), 1, "max leaves no change output");
    assert_eq!(
        tx.siacoin_outputs[0].value.0 + tx.miner_fee.0,
        5 * SC,
        "max spends the whole balance of the address"
    );
    assert!(signed_by_only(&tx, &key_1), "the key of the selected address signs");
}

/// The transaction of a request without `from`, built by the code before this change on the same fixture: the bytes of
/// the withdrawal of 4 SC by the activated address, recorded with the fixture of [`hd_fixture`] before `from` was
/// resolved. (Any change of the fixture's outputs, rate or keys changes it.)
const GOLDEN_NO_FROM_TX_HEX: &str = concat!(
    "7b22736961636f696e496e70757473223a5b7b22706172656e74223a7b226964223a22303030303030303030303030303030",
    "3030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303122",
    "2c227374617465456c656d656e74223a7b226c656166496e646578223a312c226d65726b6c6550726f6f66223a5b22303030",
    "3030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030",
    "3030303030303030336539225d7d2c22736961636f696e4f7574707574223a7b2276616c7565223a22313030303030303030",
    "303030303030303030303030303030303030222c2261646472657373223a2262636230633466336532326666613139356138",
    "6361313235636262326231326161646139363631613930613065303232383336386163363062623962396232323637363939",
    "37326165343731227d2c226d61747572697479486569676874223a307d2c22736174697366696564506f6c696379223a7b22",
    "706f6c696379223a7b2274797065223a22706b222c22706f6c696379223a22656432353531393a6134333662626135653764",
    "3866323063313231636632656439396530363330303433386161363838306261303939663265336631333465323565313333",
    "396132227d2c227369676e617475726573223a5b226232623637656139313062316432613161323064373533626633343730",
    "3736613163363035323035346339376638383235303663376363316233383866656562643335653961626361636537646535",
    "6132326333373039376332363132306630656165316261356138333939666164626636313036623032643262356230303622",
    "5d7d7d5d2c22736961636f696e4f757470757473223a5b7b2276616c7565223a223430303030303030303030303030303030",
    "3030303030303030222c2261646472657373223a226333346361613937373430363638646532626264623731373435373265",
    "6436346338363133343262663237653830333133636266613032653932353166353265333061616433383932353333227d2c",
    "7b2276616c7565223a223935393939393939373833303030303030303030303030303030222c2261646472657373223a2262",
    "6362306334663365323266666131393561386361313235636262326231326161646139363631613930613065303232383336",
    "38616336306262396239623232363736393937326165343731227d5d2c226d696e6572466565223a22323137303030303030",
    "303030303030303030227d",
);

/// T-W11: a request without `from` is answered as before: the activated address (account 0, external, index 0), its
/// key, and a transaction equal to the one the code before this change built on the same fixture.
#[test]
fn t_w11_absent_from_keeps_the_activated_address() {
    let f = hd_fixture();
    let address_0 = f.accounts.address(0, 0);

    let details = f.withdraw(request(None, "4", false)).unwrap();
    let task = f.task_withdraw(request(None, "4", false)).unwrap();

    let tx = tx_of(&details);
    assert!(
        input_ids(&tx) == vec![output_id(OUT_A0)],
        "the outputs of the activated address are spent"
    );
    assert!(
        details.from == vec![address_0.to_string()],
        "from is the activated address"
    );
    assert!(tx.siacoin_outputs[1].address == address_0, "the change returns to it");
    assert!(
        signed_by_only(&tx, &f.accounts.public_key(0, 0)),
        "the activation key signs"
    );
    assert!(details.tx_hex == task.tx_hex, "both routes build the same transaction");
    assert!(
        hex::encode(&details.tx_hex.0) == GOLDEN_NO_FROM_TX_HEX,
        "the transaction equals the one built before the change"
    );
    assert!(f.listed().iter().all(|a| *a == address_0.to_string()));
}

/// T-W12: a selector that does not resolve is refused before any request to walletd, with the variants and the HTTP
/// code of the UTXO and EVM routes, on both routes.
#[test]
fn t_w12_unresolved_selectors_are_refused_before_any_request() {
    let f = hd_fixture();
    let unexpected = ("UnexpectedFromAddress", None);

    // An account the wallet does not hold.
    assert_refused(&f, by_id(2, "External", 0), ("UnknownAccount", Some(2)));
    assert_refused(&f, by_path("m/44'/1991'/5'/0'/0'"), ("UnknownAccount", Some(5)));
    // An index at or above the known count of the chain: the count, and far above it.
    assert_refused(&f, by_id(0, "External", KNOWN_IN_ACCOUNT_0), unexpected);
    assert_refused(&f, by_id(1, "External", KNOWN_IN_ACCOUNT_1), unexpected);
    assert_refused(&f, by_id(0, "External", 1_000_000), unexpected);
    assert_refused(&f, by_path("m/44'/1991'/0'/0'/3'"), unexpected);
    // The internal chain, which Siacoin does not have.
    assert_refused(&f, by_id(0, "Internal", 0), unexpected);
    assert_refused(&f, by_path("m/44'/1991'/0'/1'/0'"), unexpected);
    // A path that is not a Sia address path: another coin type, another length, a level that is not hardened, another
    // purpose, a chain value that is neither, and text that is no path.
    for path in [
        "m/44'/141'/0'/0'/1'",
        "m/44'/1991'/0'/0'",
        "m/44'/1991'/0'/0'/1'/2'",
        "m/44'/1991'/0'/0/1",
        "m/44'/1991'/0'/0'/1",
        "m/49'/1991'/0'/0'/1'",
        "m/44'/1991'/0'/2'/1'",
        "not a path",
    ] {
        assert_refused(&f, by_path(path), unexpected);
    }
    assert!(f.saw_no_request());
}

/// T-W13: under a single-key login `from` is accepted and ignored, as at the reference: the activated address is the
/// sender whatever the selector names, with no refusal.
#[test]
fn t_w13_single_key_ignores_from() {
    let f = hd_fixture();
    // The same coin under a single-key derivation: the login's address only.
    let mut coin = f.coin.clone();
    let key = SiaKeypair::from_private_bytes(&[2u8; 32]).unwrap();
    let address = key.public().address();
    coin.priv_key_policy = Arc::new(PrivKeyPolicy::KeyPair(key));
    coin.derivation_method = Arc::new(DerivationMethod::Iguana(address.clone()));
    let walletd = f.walletd.clone();
    walletd.lock().unwrap().outputs = vec![(address.to_string(), vec![output(OUT_A0, 100 * SC, &address)])];
    let single = Fixture { coin, ..f };

    let without = single.withdraw(request(None, "4", false)).unwrap();
    for from in [
        by_id(0, "External", 1),
        by_id(7, "Internal", 99),
        by_path("m/44'/1991'/0'/0'/1'"),
        by_path("not a path"),
    ] {
        let with = single.withdraw(request(Some(from.clone()), "4", false)).unwrap();
        assert!(with.tx_hex == without.tx_hex, "from changes nothing for a single key");
        assert!(with.from == vec![address.to_string()]);
        let task = single.task_withdraw(request(Some(from), "4", false)).unwrap();
        assert!(task.tx_hex == without.tx_hex, "from changes nothing on the task route");
    }
}

/// The key the wallet gives for an address is the key of the address it reports: the public key of
/// `derive_address_keypair` is the one `derive_address` reports, and the address derives from it.
#[test]
fn the_per_address_key_belongs_to_the_reported_address() {
    let f = hd_fixture();
    for (account, held) in [(0u32, &f.accounts.zero), (1, &f.accounts.one)] {
        for address_id in 0..3 {
            let reported = derive_address(held, Bip44Chain::External, address_id).unwrap();
            let key = derive_address_keypair(held, Bip44Chain::External, address_id).unwrap();
            assert!(
                key.public() == reported.pubkey,
                "the key is the key of the reported address"
            );
            assert!(key.public().address() == reported.address);
            assert_eq!(held.account_id(), account);
        }
    }
    let held = &f.accounts.zero;
    assert!(
        derive_address_keypair(held, Bip44Chain::Internal, 0).is_err(),
        "Siacoin has no internal chain"
    );
    let first = derive_address_keypair(held, Bip44Chain::External, 0).unwrap();
    let second = derive_address_keypair(held, Bip44Chain::External, 1).unwrap();
    assert!(first.public() != second.public(), "two addresses have two keys");
}

/// A wallet that holds no account refuses every selector with `UnknownAccount`, and the activated address is still
/// what a request without `from` spends from (the coin's account 0 is not created by activation).
#[test]
fn a_wallet_without_accounts_still_serves_absent_from() {
    let f = hd_fixture();
    let global_hd = test_global_hd();
    let empty = SiaHDWallet::new(&global_hd, 20).unwrap();
    let mut coin = f.coin.clone();
    coin.derivation_method = Arc::new(DerivationMethod::HDWallet(empty));
    let empty_fixture = Fixture { coin, ..f };

    assert!(empty_fixture.withdraw(request(None, "4", false)).is_ok());
    let error = empty_fixture
        .withdraw(request(Some(by_id(0, "External", 0)), "4", false))
        .unwrap_err()
        .into_inner();
    assert_eq!(refusal_of(&error), ("UnknownAccount", Some(0)));
}

/// The `from` selectors deserialize from the wire forms the HD methods report.
#[test]
fn both_selector_forms_deserialize_from_the_wire() {
    let by_id: WithdrawRequest = serde_json::from_value(request(Some(by_id(1, "External", 0)), "1", false)).unwrap();
    assert!(matches!(
        by_id.from,
        Some(crate::WithdrawFrom::AddressId(HDAddressId {
            account_id: 1,
            chain: Bip44Chain::External,
            address_id: 0
        }))
    ));
    let by_path: WithdrawRequest =
        serde_json::from_value(request(Some(by_path("m/44'/1991'/0'/0'/1'")), "1", false)).unwrap();
    assert!(matches!(by_path.from, Some(crate::WithdrawFrom::DerivationPath { .. })));
}
