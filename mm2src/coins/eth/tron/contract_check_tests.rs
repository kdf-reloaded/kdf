//! Tests of the swap contract's code check (CRD ch.21 R21.B2): a TRON coin that can trade starts swaps only when
//! two distinct hosts of its node list (or the one trusted node) return the reviewed build's code for the bound
//! contract. Every test binds its own contract address, since the kept outcomes are per process; the reviewed code
//! of a test is [`REVIEWED_CODE`], named for that address through the test support of the check.

use crate::eth::tron::activation::tron_coin_from_conf_and_request_with_switch;
use crate::eth::tron::contract_check::tests_support::set_reviewed_for;
use crate::eth::tron::test_node::{Reply, StubNode};
use crate::eth::tron::wallet_path_tests::NOW_BLOCK_BODY;
use crate::eth::tron::{Network, TronAddress};
use crate::eth::EthCoin;
use crate::CoinProtocol;
use common::block_on;
use ethereum_types::Address;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const REVIEWED_CODE: &str = "6001600101";
const OTHER_CODE: &str = "6080";
const PATH: &str = "/wallet/getcontractinfo";

fn priv_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    key[31] = 1;
    key
}

fn ctx() -> MmArc {
    MmCtxBuilder::new()
        .with_conf(json!({ "swap_evidence_allow_single_host": false }))
        .into_mm_arc()
}

/// What a stub node answers to `getcontractinfo`.
#[derive(Clone, Copy)]
enum Code {
    Is(&'static str),
    /// An address without a contract: the empty object.
    None,
    /// The node is down.
    Down,
}

/// A stub node on host `127.0.0.<host>` whose answer a test can change.
struct Node {
    stub: StubNode,
    code: Arc<Mutex<Code>>,
    /// Whether the node answers the readiness probe (its solidified head block).
    head: Arc<AtomicBool>,
}

impl Node {
    fn new(host: u8, code: Code) -> Node {
        let code = Arc::new(Mutex::new(code));
        let served = code.clone();
        let head = Arc::new(AtomicBool::new(true));
        let head_served = head.clone();
        let stub = StubNode::start_on(&format!("127.0.0.{host}"), move |path, _| {
            let code = *served.lock().unwrap();
            match (path, code) {
                ("/walletsolidity/getnowblock", _) if head_served.load(Ordering::SeqCst) => Reply::ok(NOW_BLOCK_BODY),
                (PATH, Code::Is(code)) => Reply::ok(
                    &json!({
                        "runtimecode": code,
                        "smart_contract": { "consume_user_resource_percent": 30, "origin_energy_limit": 10000000 },
                    })
                    .to_string(),
                ),
                (PATH, Code::None) => Reply::ok("{}"),
                _ => Reply::status(500, "down"),
            }
        });
        Node { stub, code, head }
    }

    fn set_head(&self, up: bool) { self.head.store(up, Ordering::SeqCst) }

    fn set(&self, code: Code) { *self.code.lock().unwrap() = code; }

    fn reads(&self) -> usize { self.stub.bodies_for(PATH).len() }
}

fn contract(byte: u8) -> Address { Address::from([byte; 20]) }

/// Names [`REVIEWED_CODE`] as the reviewed build for the contract made of `byte`.
fn review(byte: u8) -> Address {
    let hash: [u8; 32] = Sha256::digest(&hex::decode(REVIEWED_CODE).unwrap()).into();
    set_reviewed_for(contract(byte), hash);
    contract(byte)
}

/// Activates a TRX coin bound to the contract made of `byte`, the swap switch forced on, with the extra request
/// members `extra`. The wallet must activate whatever the contract's code is.
fn activate_with(ctx: &MmArc, conf: &Json, nodes: &[&Node], byte: u8, extra: Json) -> EthCoin {
    activate_as("TRX", ctx, conf, nodes, byte, extra)
}

/// [`activate_with`] for the platform coin `ticker`, so that a test can run two networks in one process.
fn activate_as(ticker: &str, ctx: &MmArc, conf: &Json, nodes: &[&Node], byte: u8, extra: Json) -> EthCoin {
    let urls: Vec<String> = nodes.iter().map(|n| n.stub.url()).collect();
    let mut req = json!({
        "urls": urls,
        "swap_contract_address": format!("0x{}", hex::encode([byte; 20])),
    });
    for (key, value) in extra.as_object().expect("an object") {
        req[key] = value.clone();
    }
    block_on(tron_coin_from_conf_and_request_with_switch(
        ctx,
        ticker,
        conf,
        &req,
        &priv_key(),
        CoinProtocol::TRX { network: Network::Nile },
        true,
    ))
    .expect("the wallet activates whatever the contract's code is")
}

fn activate(nodes: &[&Node], byte: u8) -> EthCoin { activate_with(&ctx(), &json!({}), nodes, byte, json!({})) }

fn ready(coin: &EthCoin) -> Result<(), String> { block_on(coin.swap_contract_ready()) }

fn base58(byte: u8) -> String { TronAddress::from_evm_address(contract(byte)).to_base58() }

/// Test 1 of the package, written before the check existed: a coin bound to a contract whose code differs from the
/// reviewed build must not start swaps.
#[test]
fn a_contract_with_other_code_refuses_swaps() {
    let (a, b) = (Node::new(2, Code::Is(OTHER_CODE)), Node::new(3, Code::Is(OTHER_CODE)));
    // No reviewed code is named for this address: the real reviewed hash applies, which `6080` does not have.
    let coin = activate(&[&a, &b], 0x41);
    assert!(
        ready(&coin).is_err(),
        "swaps of a coin with an unreviewed swap contract are refused"
    );
}

/// R21.B2: two hosts that return the reviewed code verify the contract, and the answer is kept: a later readiness
/// call and a later activation of the same address read nothing more.
#[test]
fn two_hosts_with_the_reviewed_code_verify_the_contract_once_per_process() {
    let byte = 0x42;
    review(byte);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(REVIEWED_CODE)),
    );
    let coin = activate(&[&a, &b], byte);
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!((a.reads(), b.reads()), (1, 1), "read once at activation, then kept");
    // The energy settings are asked in the same answer, so no further request is made for them.
    let again = activate(&[&a, &b], byte);
    assert_eq!(ready(&again), Ok(()));
    assert_eq!(
        (a.reads(), b.reads()),
        (1, 1),
        "a later activation of a verified address reads nothing"
    );
}

/// R21.B2: two hosts that return other code refuse the swaps for good, naming the coin and the contract; the
/// refusal is not read again, also when the nodes later return the reviewed code.
#[test]
fn other_code_on_both_hosts_refuses_swaps_for_good() {
    let byte = 0x43;
    review(byte);
    let (a, b) = (Node::new(2, Code::Is(OTHER_CODE)), Node::new(3, Code::Is(OTHER_CODE)));
    let coin = activate(&[&a, &b], byte);
    let refused = ready(&coin).unwrap_err();
    assert!(refused.contains("TRX") && refused.contains(&base58(byte)), "{refused}");
    assert!(!refused.contains("not ready"), "a refusal is not a wait: {refused}");
    a.set(Code::Is(REVIEWED_CODE));
    b.set(Code::Is(REVIEWED_CODE));
    assert_eq!(ready(&coin), Err(refused), "no retry");
    assert_eq!((a.reads(), b.reads()), (1, 1));
}

/// R21.B2: an address that holds no contract is a code that differs.
#[test]
fn an_address_without_code_is_refused() {
    let byte = 0x44;
    review(byte);
    let (a, b) = (Node::new(2, Code::None), Node::new(3, Code::None));
    let coin = activate(&[&a, &b], byte);
    assert!(ready(&coin).unwrap_err().contains(&base58(byte)));
}

/// R21.B2: a host that fails leaves the contract not confirmed ("not ready"); the check is tried again at the next
/// call and succeeds once both hosts answer. The failing host is the second of the list, so that taking the first
/// host's answer as enough would verify the contract here.
#[test]
fn a_failing_host_leaves_the_contract_not_confirmed_until_both_answer() {
    let byte = 0x45;
    review(byte);
    let (a, b) = (Node::new(2, Code::Is(REVIEWED_CODE)), Node::new(3, Code::Down));
    let coin = activate(&[&a, &b], byte);
    let wait = ready(&coin).unwrap_err();
    assert!(wait.contains("not ready") && wait.contains("not verified"), "{wait}");
    assert!(wait.contains(&base58(byte)), "{wait}");
    b.set(Code::Is(REVIEWED_CODE));
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!(
        a.reads(),
        3,
        "read at activation, at the first call, and at the second, then kept"
    );
}

/// R21.B2: hosts that disagree leave the contract not confirmed, and nothing is kept: one host with the reviewed
/// code never outvotes the other.
#[test]
fn hosts_that_disagree_leave_the_contract_not_confirmed() {
    let byte = 0x46;
    review(byte);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(OTHER_CODE)),
    );
    let coin = activate(&[&a, &b], byte);
    assert!(ready(&coin).unwrap_err().contains("not ready"));
    b.set(Code::Is(REVIEWED_CODE));
    assert_eq!(ready(&coin), Ok(()), "the disagreement was not kept");
}

/// R21.B2: the trusted node of `swap_evidence_node` counts alone, as in the other agreed reads.
#[test]
fn a_trusted_node_counts_alone() {
    let byte = 0x47;
    review(byte);
    let (a, b) = (Node::new(2, Code::Is(REVIEWED_CODE)), Node::new(3, Code::Down));
    let coin = activate_with(
        &ctx(),
        &json!({}),
        &[&a, &b],
        byte,
        json!({ "swap_evidence_node": a.stub.url() }),
    );
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!(b.reads(), 0, "the other host is not asked");
}

/// R21.B2: with `swap_evidence_allow_single_host` off (as `ctx()` sets it), a coin with a single host and no trusted
/// node cannot confirm the contract.
#[test]
fn one_host_with_the_single_host_switch_off_does_not_confirm() {
    let byte = 0x48;
    review(byte);
    let a = Node::new(2, Code::Is(REVIEWED_CODE));
    let coin = activate(&[&a], byte);
    assert!(ready(&coin).unwrap_err().contains("not ready"));
}

/// R21.B2: with the default config (`swap_evidence_allow_single_host` left at true) the one host of a coin counts as
/// the trusted node, so its answer alone verifies the contract.
#[test]
fn one_host_with_the_default_config_counts_as_the_trusted_node() {
    let byte = 0x54;
    review(byte);
    let a = Node::new(2, Code::Is(REVIEWED_CODE));
    let default_ctx = MmCtxBuilder::new().with_conf(json!({})).into_mm_arc();
    let coin = activate_as("TRXSOLO", &default_ctx, &json!({}), &[&a], byte, json!({}));
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!(a.reads(), 1, "read once at activation, then kept");
}

/// R21.B2: the fallback contract is checked the same way, and one that differs refuses the coin's swaps.
#[test]
fn the_fallback_contract_is_checked_the_same_way() {
    let (primary, fallback) = (0x49, 0x4a);
    review(primary);
    review(fallback);
    let fallback_hex = format!("0x{}", hex::encode([fallback; 20]));
    // One server code per path is all a stub gives, so the same nodes serve both contracts: the code is the
    // reviewed one, and the fallback is judged against another hash.
    let other: [u8; 32] = Sha256::digest(b"other").into();
    set_reviewed_for(contract(fallback), other);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(REVIEWED_CODE)),
    );
    let coin = activate_with(
        &ctx(),
        &json!({}),
        &[&a, &b],
        primary,
        json!({ "fallback_swap_contract": fallback_hex }),
    );
    let refused = ready(&coin).unwrap_err();
    assert!(
        refused.contains(&base58(fallback)) && !refused.contains("not ready"),
        "{refused}"
    );
    assert_eq!((a.reads(), b.reads()), (2, 2), "both contracts are read once");
}

/// R21.B2: the fallback contract verified as well leaves the coin ready.
#[test]
fn both_contracts_verified_leave_the_coin_ready() {
    let (primary, fallback) = (0x4b, 0x4c);
    review(primary);
    review(fallback);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(REVIEWED_CODE)),
    );
    let coin = activate_with(
        &ctx(),
        &json!({}),
        &[&a, &b],
        primary,
        json!({ "fallback_swap_contract": format!("0x{}", hex::encode([fallback; 20])) }),
    );
    assert_eq!(ready(&coin), Ok(()));
}

/// R21.B2: a wallet-only coin binds no contract, and nothing is read; the same holds while the swap switch is off.
#[test]
fn a_wallet_only_coin_reads_nothing() {
    let (a, b) = (Node::new(2, Code::Is(OTHER_CODE)), Node::new(3, Code::Is(OTHER_CODE)));
    let coin = activate_with(&ctx(), &json!({ "wallet_only": true }), &[&a, &b], 0x4d, json!({}));
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!((a.reads(), b.reads()), (0, 0));

    let urls = [a.stub.url(), b.stub.url()];
    let off = block_on(tron_coin_from_conf_and_request_with_switch(
        &ctx(),
        "TRX",
        &json!({}),
        &json!({ "urls": urls }),
        &priv_key(),
        CoinProtocol::TRX { network: Network::Nile },
        false,
    ))
    .expect("activates");
    assert_eq!(ready(&off), Ok(()));
    assert_eq!((a.reads(), b.reads()), (0, 0));
}

/// The reviewed hash constant is 32 bytes of hex.
#[test]
fn the_reviewed_hash_is_32_bytes_of_hex() {
    let bytes = hex::decode(crate::eth::tron::contract_check::REVIEWED_SWAP_CONTRACT_SHA256).unwrap();
    assert_eq!(bytes.len(), 32);
}

/// R21.B2: an address verified on one network is not verified on another. The same address on a platform of another
/// network (another platform ticker) is read again, while the first network keeps its kept outcome.
#[test]
fn a_verified_address_is_not_verified_on_another_network() {
    let byte = 0x4e;
    review(byte);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(REVIEWED_CODE)),
    );
    let mainnet = activate_as("TRX", &ctx(), &json!({}), &[&a, &b], byte, json!({}));
    assert_eq!(ready(&mainnet), Ok(()));
    assert_eq!((a.reads(), b.reads()), (1, 1));

    let (c, d) = (
        Node::new(4, Code::Is(REVIEWED_CODE)),
        Node::new(5, Code::Is(REVIEWED_CODE)),
    );
    let nile = activate_as("TRXT", &ctx(), &json!({}), &[&c, &d], byte, json!({}));
    assert_eq!(
        (c.reads(), d.reads()),
        (1, 1),
        "read again on the other network, not taken from the map"
    );
    assert_eq!(ready(&nile), Ok(()));
    assert_eq!(ready(&mainnet), Ok(()));
    assert_eq!(
        (a.reads(), b.reads(), c.reads(), d.reads()),
        (1, 1, 1, 1),
        "each network keeps its own outcome"
    );
}

/// The readiness check of the coin, the entry point a swap start asks (CRD ch.51 R100).
fn swap_ready(coin: &EthCoin) -> Result<(), String> { block_on(crate::MmCoin::swap_evidence_ready(coin)) }

/// R21.B2 wired into readiness: hosts that answer the head and return the reviewed code leave the coin ready.
#[test]
fn readiness_passes_when_the_contract_is_verified() {
    let byte = 0x50;
    review(byte);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(REVIEWED_CODE)),
    );
    let coin = activate_as("TRXWIRA", &ctx(), &json!({}), &[&a, &b], byte, json!({}));
    assert_eq!(swap_ready(&coin), Ok(()));
}

/// R21.B2 wired into readiness: a contract whose code differs makes the coin not ready, with the differs reason.
#[test]
fn readiness_refuses_when_the_contract_code_differs() {
    let byte = 0x51;
    review(byte);
    let (a, b) = (Node::new(2, Code::Is(OTHER_CODE)), Node::new(3, Code::Is(OTHER_CODE)));
    let coin = activate_as("TRXWIRB", &ctx(), &json!({}), &[&a, &b], byte, json!({}));
    let refused = swap_ready(&coin).unwrap_err();
    assert!(
        refused.contains("TRXWIRB") && refused.contains(&base58(byte)),
        "{refused}"
    );
    assert!(
        refused.contains("refused") && !refused.contains("not ready"),
        "{refused}"
    );
}

/// R21.B2 wired into readiness: hosts that answer the head but split on the code, or fail the contract read, leave
/// the coin not ready (undetermined), and it is ready once both answer.
#[test]
fn readiness_waits_when_the_contract_read_is_split_or_fails() {
    let byte = 0x52;
    review(byte);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(OTHER_CODE)),
    );
    let coin = activate_as("TRXWIRC", &ctx(), &json!({}), &[&a, &b], byte, json!({}));
    let wait = swap_ready(&coin).unwrap_err();
    assert!(wait.contains("not ready") && wait.contains(&base58(byte)), "{wait}");
    b.set(Code::Down);
    assert!(swap_ready(&coin).unwrap_err().contains("not ready"));
    b.set(Code::Is(REVIEWED_CODE));
    assert_eq!(swap_ready(&coin), Ok(()));
}

/// R21.B2 wired into readiness: the hosts come first. A coin whose hosts do not answer the head answers the hosts'
/// reason, and no contract read is made by the readiness check.
#[test]
fn readiness_answers_the_host_reason_first_and_reads_no_contract() {
    let byte = 0x53;
    review(byte);
    let (a, b) = (
        Node::new(2, Code::Is(REVIEWED_CODE)),
        Node::new(3, Code::Is(REVIEWED_CODE)),
    );
    a.set_head(false);
    b.set_head(false);
    let coin = activate_as("TRXWIRD", &ctx(), &json!({}), &[&a, &b], byte, json!({}));
    let reads_after_activation = (a.reads(), b.reads());
    assert_eq!(
        swap_ready(&coin),
        Err(crate::swap_evidence::not_ready_text(
            "TRXWIRD",
            crate::swap_evidence::NotReadyKind::TooFewHostsAnswering
        ))
    );
    assert_eq!(
        (a.reads(), b.reads()),
        reads_after_activation,
        "no contract read by readiness"
    );
}
