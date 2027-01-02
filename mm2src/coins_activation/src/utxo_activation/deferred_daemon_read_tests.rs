//! A native coin activated with `require_local_daemon` false sends its daemon no request (plan
//! `native-daemon-descriptor-wallets`), through the task path `task::enable_utxo::init`.

use crate::standalone_coin::{init_standalone_coin, init_standalone_coin_status};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use common::block_on;
use crypto::CryptoCtx;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use serde_json::{json, Value as Json};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A daemon that counts every connection and closes it without an answer, as a daemon that is down does. Returns the
/// port and the count; its thread ends with the test process.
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

/// The node `ctx` with the coin `RIN` of a daemon at `port` in its coin list.
fn node(port: u16) -> MmArc { node_with(port, json!({})) }

/// [`node`] with `extra` keys merged into the coin entry.
fn node_with(port: u16, extra: Json) -> MmArc {
    let confpath = std::env::temp_dir().join(format!("kdf-deferred-read-{}-{port}.conf", std::process::id()));
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let mut entry = json!({
        "coin": "RIN", "asset": "RIN", "txfee": 1000, "decimals": 8, "mm2": 1,
        "confpath": confpath.to_str().unwrap(), "protocol": {"type": "UTXO"},
    });
    entry
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let ctx = MmCtxBuilder::new().with_conf(json!({ "coins": [entry] })).into_mm_arc();
    CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "deferred daemon read test passphrase").unwrap();
    ctx
}

/// [`node`] under a global-HD login, with an in-memory database for the wallet storage.
fn node_hd(port: u16) -> MmArc {
    let confpath = std::env::temp_dir().join(format!("kdf-deferred-read-hd-{}-{port}.conf", std::process::id()));
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({
            "enable_hd": true,
            "coins": [{
                "coin": "RIN", "asset": "RIN", "derivation_path": "m/44'/2'", "txfee": 1000, "decimals": 8, "mm2": 1,
                "confpath": confpath.to_str().unwrap(), "protocol": {"type": "UTXO"},
            }],
        }))
        .into_mm_arc();
    CryptoCtx::init_with_global_hd_account(
        ctx.clone(),
        "tank abandon bind salon remove wisdom net size aspect direct source fossil",
    )
    .unwrap();
    let connection = db_common::sqlite::rusqlite::Connection::open_in_memory().unwrap();
    let _ = ctx.sqlite_connection.pin(Arc::new(std::sync::Mutex::new(connection)));
    ctx
}

/// Runs `task::enable_utxo::init` for `RIN` with `activation_params` and returns the final status as JSON.
fn activate(ctx: &MmArc, activation_params: Json) -> Json {
    let request = serde_json::from_value(json!({"ticker": "RIN", "activation_params": activation_params})).unwrap();
    let started = block_on(init_standalone_coin::<UtxoStandardCoin>(ctx.clone(), request)).unwrap();
    for _ in 0..600 {
        let status_request =
            serde_json::from_value(json!({"task_id": started.task_id, "forget_if_finished": false})).unwrap();
        let status = block_on(init_standalone_coin_status::<UtxoStandardCoin>(
            ctx.clone(),
            status_request,
        ))
        .map_err(|e| e.to_string())
        .unwrap();
        let status = serde_json::to_value(&status).unwrap();
        if status["status"] == "Ok" || status["status"] == "Error" {
            return status;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the activation did not finish");
}

/// `enable_utxo` with `require_local_daemon` false and the daemon down succeeds, without a request to the daemon, and
/// the response keeps its shape: block 0, a zero wallet balance of the own address, and `daemon_read_deferred`.
#[test]
fn enable_utxo_with_a_deferred_read_sends_the_daemon_no_request() {
    let (port, connections) = recording_dead_daemon();
    let ctx = node(port);
    let status = activate(&ctx, json!({"mode": {"rpc": "Native"}, "require_local_daemon": false}));
    assert_eq!(status["status"], "Ok", "expected equal: status[\"status\"] == \"Ok\"");
    let details = &status["details"];
    assert_eq!(
        details["current_block"],
        json!(0),
        "expected equal: details[\"current_block\"] == json!(0)"
    );
    assert_eq!(
        details["daemon_read_deferred"],
        json!(true),
        "expected equal: details[\"daemon_read_deferred\"] == json!(true)"
    );
    assert_eq!(
        details["wallet_balance"]["wallet_type"],
        json!("Iguana"),
        "expected equal: details[\"wallet_balance\"][\"wallet_type\"] == json!(\"Iguana\")"
    );
    let address = details["wallet_balance"]["address"].as_str().unwrap();
    assert!(!address.is_empty());
    assert_eq!(
        details["wallet_balance"]["balance"]["RIN"],
        json!({"spendable": "0", "unspendable": "0"}), "expected equal: details[\"wallet_balance\"][\"balance\"][\"RIN\"] == json!({{\"spendable\": \"0\", \"unspenda...");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "expected equal: connections.load(Ordering::SeqCst) == 0"
    );
    // The coin stays registered.
    assert!(block_on(coins::lp_coinfind_registered(&ctx, "RIN")).unwrap().is_some());
}

/// With `require_local_daemon` true (the default) the activation asks the daemon: a dead daemon fails it, and no
/// response carries `daemon_read_deferred`.
#[test]
fn enable_utxo_with_the_default_asks_the_daemon() {
    for params in [
        json!({"mode": {"rpc": "Native"}}),
        json!({"mode": {"rpc": "Native"}, "require_local_daemon": true}),
    ] {
        let (port, connections) = recording_dead_daemon();
        let ctx = node(port);
        let status = activate(&ctx, params);
        assert_eq!(
            status["status"], "Error",
            "expected equal: status[\"status\"] == \"Error\""
        );
        assert!(
            connections.load(Ordering::SeqCst) > 0,
            "expected: connections.load(Ordering::SeqCst) > 0"
        );
        assert!(
            status["details"].get("daemon_read_deferred").is_none(),
            "expected: status[\"details\"].get(\"daemon_read_deferred\").is_none()"
        );
    }
}

/// A coin with a dynamic fee (`txfee: 0`) activates with the daemon down and asks it nothing: the fee method is
/// detected by the first fee use, which then reaches the daemon.
#[test]
fn a_dynamic_fee_is_detected_at_its_first_use_not_at_activation() {
    use coins::utxo::UtxoTxGenerationOps;
    let (port, connections) = recording_dead_daemon();
    let ctx = node_with(port, json!({"txfee": 0}));
    let status = activate(&ctx, json!({"mode": {"rpc": "Native"}, "require_local_daemon": false}));
    assert_eq!(status["status"], "Ok", "expected equal: status[\"status\"] == \"Ok\"");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "expected equal: connections.load(Ordering::SeqCst) == 0"
    );
    let coin = block_on(coins::lp_coinfind_registered(&ctx, "RIN")).unwrap().unwrap();
    let coins::MmCoinEnum::UtxoCoin(coin) = coin else {
        panic!("not a UTXO coin")
    };
    // The daemon is down: the first use fails, and it did reach the daemon.
    assert!(block_on(coin.get_tx_fee()).is_err());
    assert!(
        connections.load(Ordering::SeqCst) > 0,
        "expected: connections.load(Ordering::SeqCst) > 0"
    );
}

/// A software HD coin activated with the daemon down creates its account and lists the activated address at zero,
/// without a request to the daemon.
#[test]
fn an_hd_coin_with_a_deferred_read_creates_its_account_and_asks_nothing() {
    let (port, connections) = recording_dead_daemon();
    let ctx = node_hd(port);
    let status = activate(&ctx, json!({"mode": {"rpc": "Native"}, "require_local_daemon": false}));
    assert_eq!(status["status"], "Ok", "expected equal: status[\"status\"] == \"Ok\"");
    let details = &status["details"];
    assert_eq!(
        details["daemon_read_deferred"],
        json!(true),
        "expected equal: details[\"daemon_read_deferred\"] == json!(true)"
    );
    assert_eq!(
        details["wallet_balance"]["wallet_type"],
        json!("HD"),
        "expected equal: details[\"wallet_balance\"][\"wallet_type\"] == json!(\"HD\")"
    );
    let accounts = details["wallet_balance"]["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 1, "expected equal: accounts.len() == 1");
    assert_eq!(
        accounts[0]["account_index"],
        json!(0),
        "expected equal: accounts[0][\"account_index\"] == json!(0)"
    );
    let addresses = accounts[0]["addresses"].as_array().unwrap();
    assert_eq!(addresses.len(), 1, "expected equal: addresses.len() == 1");
    assert_eq!(
        addresses[0]["balance"]["RIN"],
        json!({"spendable": "0", "unspendable": "0"}),
        "expected equal: addresses[0][\"balance\"][\"RIN\"] == json!({{\"spendable\": \"0\", \"unspendable\": \"0\"}})"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "expected equal: connections.load(Ordering::SeqCst) == 0"
    );
    // The account exists in the wallet of the coin.
    let coin = block_on(coins::lp_coinfind_registered(&ctx, "RIN")).unwrap().unwrap();
    let coins::MmCoinEnum::UtxoCoin(coin) = coin else {
        panic!("not a UTXO coin")
    };
    use coins::hd_wallet::HDWalletOps;
    let hd_wallet = coin.as_ref().derivation_method.hd_wallet_or_err().unwrap();
    assert!(block_on(hd_wallet.get_accounts()).contains_key(&0));
}
