//! A QRC20 token read through its own daemon with `require_local_daemon` false asks the daemon nothing at activation
//! (plan `native-daemon-descriptor-wallets`).

use super::*;
use common::block_on;
use crypto::CryptoCtx;
use mm2_core::mm_ctx::MmCtxBuilder;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};

const TOKEN_CONTRACT: &str = "d362e096e873eb7907e205fadc6175c6fec7bc44";
const SWAP_CONTRACT: &str = "ba8b71f3544b93e2f681f996da519a98ace0107a";
const PRIV_KEY: [u8; 32] = [
    3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72, 172,
    110, 180, 13, 123, 179, 10, 49,
];

/// A daemon that counts every connection and closes it without an answer, as a daemon that is down does.
fn recording_dead_daemon() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, connections)
}

fn build(entry_extra: Json, require_local_daemon: bool) -> (Result<Qrc20Coin, String>, Arc<AtomicUsize>) {
    let (port, connections) = recording_dead_daemon();
    let confpath = std::env::temp_dir().join(format!("kdf-deferred-qrc20-{}-{port}.conf", std::process::id()));
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let ctx = MmCtxBuilder::new().into_mm_arc();
    CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "deferred daemon read test passphrase").unwrap();
    let mut conf = json!({
        "coin": "QRC20",
        "required_confirmations": 0,
        "pubtype": 120,
        "p2shtype": 110,
        "wiftype": 128,
        "mm2": 1,
        "mature_confirmations": 2000,
        "dust": 72800,
        "confpath": confpath.to_str().unwrap(),
    });
    conf.as_object_mut()
        .unwrap()
        .extend(entry_extra.as_object().unwrap().clone());
    let req = json!({
        "method": "enable",
        "swap_contract_address": format!("0x{SWAP_CONTRACT}"),
        "require_local_daemon": require_local_daemon,
    });
    let params = Qrc20ActivationParams::from_legacy_req(&req).unwrap();
    let contract_address = H160::from_slice(&hex::decode(TOKEN_CONTRACT).unwrap());
    let coin = block_on(qrc20_coin_from_conf_and_params(
        &ctx,
        "QRC20",
        "QTUM",
        &conf,
        &params,
        &PRIV_KEY,
        contract_address,
    ));
    (coin, connections)
}

/// The decimals of the token are a plain field of the built coin, so an entry without them cannot wait for a first read:
/// it is refused at activation, with a text that names the key and no server, and the daemon is not asked.
#[test]
fn a_token_entry_without_decimals_is_refused_when_the_daemon_is_not_asked() {
    let (coin, connections) = build(json!({}), false);
    let error = coin.err().expect("the entry must be refused");
    assert!(error.contains("`decimals`"), "expected: error.contains(\"`decimals`\")");
    assert!(
        error.contains("require_local_daemon"),
        "expected: error.contains(\"require_local_daemon\")"
    );
    assert!(
        !error.contains("127.0.0.1") && !error.contains("http"),
        "expected: !error.contains(\"127.0.0.1\") && !error.contains(\"http\")"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "expected equal: connections.load(Ordering::SeqCst) == 0"
    );
}

/// An entry with `decimals` and a dynamic fee (`txfee: 0`) builds without asking the daemon.
#[test]
fn a_token_entry_with_decimals_and_a_dynamic_fee_is_built_without_asking_the_daemon() {
    let (coin, connections) = build(json!({"decimals": 8, "txfee": 0}), false);
    assert!(coin.is_ok(), "expected: coin.is_ok()");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "expected equal: connections.load(Ordering::SeqCst) == 0"
    );
}

/// With `require_local_daemon` true the build asks the daemon for the decimals of an entry without them.
#[test]
fn a_token_entry_without_decimals_asks_the_daemon_by_default() {
    let (coin, connections) = build(json!({}), true);
    assert!(coin.is_err());
    assert!(
        connections.load(Ordering::SeqCst) > 0,
        "expected: connections.load(Ordering::SeqCst) > 0"
    );
}
