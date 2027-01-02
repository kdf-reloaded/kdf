//! `enable_bch_with_tokens` for a native BCH coin with `require_local_daemon` false sends the daemon no request (plan
//! `native-daemon-descriptor-wallets`).

use crate::platform_coin_with_tokens::enable_platform_coin_with_tokens;
use coins::utxo::bch::BchCoin;
use common::block_on;
use crypto::CryptoCtx;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use serde_json::{json, Value as Json};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const TOKEN_ID: &str = "4de69e374a8ed21cbddd47f2338cc0f479dc58daa2bbe11cd604ca488eca0ddf";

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

fn node(port: u16) -> MmArc {
    let confpath = std::env::temp_dir().join(format!("kdf-deferred-bch-{}-{port}.conf", std::process::id()));
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({
            "coins": [
                {
                    "coin": "BCH", "asset": "BCH", "txfee": 1000, "decimals": 8, "mm2": 1,
                    "confpath": confpath.to_str().unwrap(),
                    "protocol": {"type": "BCH", "protocol_data": {"slp_prefix": "simpleledger"}},
                },
                {
                    "coin": "ASLP", "decimals": 4,
                    "protocol": {"type": "SLPTOKEN",
                                 "protocol_data": {"platform": "BCH", "token_id": TOKEN_ID, "decimals": 4}},
                },
            ],
        }))
        .into_mm_arc();
    CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "deferred daemon read test passphrase").unwrap();
    ctx
}

fn activate(ctx: &MmArc, extra: Json) -> Result<Json, String> {
    let mut request = json!({
        "ticker": "BCH",
        "mode": {"rpc": "Native"},
        "bchd_urls": ["https://bchd.example:8335"],
        "slp_tokens_requests": [{"ticker": "ASLP"}],
    });
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let request = serde_json::from_value(request).unwrap();
    let result =
        block_on(enable_platform_coin_with_tokens::<BchCoin>(ctx.clone(), request)).map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(result).unwrap())
}

/// With `require_local_daemon` false and the daemon down, the activation succeeds, sends the daemon no request, and
/// answers block 0 with zero balances (get_balances true) or the tickers (false), and `daemon_read_deferred`.
#[test]
fn enable_bch_with_tokens_with_a_deferred_read_sends_the_daemon_no_request() {
    for get_balances in [true, false] {
        let (port, connections) = recording_dead_daemon();
        let ctx = node(port);
        let result = activate(
            &ctx,
            json!({"require_local_daemon": false, "get_balances": get_balances}),
        )
        .unwrap();
        assert_eq!(
            result["current_block"],
            json!(0),
            "expected equal: result[\"current_block\"] == json!(0)"
        );
        assert_eq!(
            result["daemon_read_deferred"],
            json!(true),
            "expected equal: result[\"daemon_read_deferred\"] == json!(true)"
        );
        let bch = result["bch_addresses_infos"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone();
        let slp = result["slp_addresses_infos"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone();
        if get_balances {
            assert_eq!(
                bch["balances"],
                json!({"spendable": "0", "unspendable": "0"}),
                "expected equal: bch[\"balances\"] == json!({{\"spendable\": \"0\", \"unspendable\": \"0\"}})"
            );
            assert_eq!(
                slp["balances"],
                json!({"ASLP": {"spendable": "0", "unspendable": "0"}}), "expected equal: slp[\"balances\"] == json!({{\"ASLP\": {{\"spendable\": \"0\", \"unspendable\": \"0\"}}}})");
        } else {
            assert!(
                bch.get("balances").is_none(),
                "expected: bch.get(\"balances\").is_none()"
            );
            assert_eq!(
                slp["tickers"],
                json!(["ASLP"]),
                "expected equal: slp[\"tickers\"] == json!([\"ASLP\"])"
            );
        }
        assert_eq!(
            connections.load(Ordering::SeqCst),
            0,
            "expected equal: connections.load(Ordering::SeqCst) == 0"
        );
        // The platform and its token stay registered.
        assert!(block_on(coins::lp_coinfind_registered(&ctx, "BCH")).unwrap().is_some());
        assert!(block_on(coins::lp_coinfind_registered(&ctx, "ASLP")).unwrap().is_some());
    }
}

/// With `require_local_daemon` true (the default) the activation asks the daemon and the key is absent.
#[test]
fn enable_bch_with_tokens_with_the_default_asks_the_daemon() {
    for extra in [json!({}), json!({"require_local_daemon": true})] {
        let (port, connections) = recording_dead_daemon();
        let ctx = node(port);
        let result = activate(&ctx, extra);
        assert!(
            connections.load(Ordering::SeqCst) > 0,
            "expected: connections.load(Ordering::SeqCst) > 0"
        );
        // The daemon is down, so an activation that asked it fails, and no response carries the flag.
        assert!(result.is_err(), "expected: result.is_err()");
    }
}
