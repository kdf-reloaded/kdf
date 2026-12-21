//! The activation check of the chain time (CRD ch.37 R37.5.15, tests R37.5.15i (a) to (f)) against scripted Electrum
//! servers. The coins are built through their builders, with the production timings; every stub answers at once,
//! except in the test of the bound, which builds its client with short timings. (g) is
//! `spv_settings_are_refused_for_a_layout_with_an_unknown_identity_under_either_key` in `utxo_tests.rs`.

use crate::qrc20::{qrc20_coin_from_conf_and_params, Qrc20ActivationParams};
use crate::utxo::header_layout_fallback::HeaderReadPolicy;
use crate::utxo::qtum::QtumCoinBuilder;
use crate::utxo::rpc_clients::electrum_stub_server::{StubBehavior, StubServer};
use crate::utxo::rpc_clients::{ChainTimeVerdict, ElectrumClient, ElectrumClientImpl, ElectrumPoolOptions,
                               ElectrumPoolTimings, ServerOrder};
use crate::utxo::utxo_builder::{UtxoArcBuilder, UtxoCoinBuildError, UtxoCoinBuilder};
use crate::utxo::utxo_standard::UtxoStandardCoin;
use crate::{PrivKeyBuildPolicy, UtxoActivationParams};
use common::{block_on, now_ms};
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mm2_err_handle::prelude::*;
use serde_json::{json, Value as Json};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TICKER: &str = "CHK";
const TIP: u64 = 800;
const LIST_REQUEST: &str = "blockchain.block.headers";
const HEADER_REQUEST: &str = "blockchain.block.header";
/// A plausible block time: after 2009 and before the node's clock.
const PLAUSIBLE: u32 = 1_700_000_000;

/// A header of `size` bytes whose first 80 bytes are the standard header (version 1, the time at byte 68), then a
/// trailer of filler bytes up to `size`.
fn header(time: u32, size: usize) -> String {
    let mut bytes = vec![0xA5u8; size];
    bytes[..4].copy_from_slice(&1u32.to_le_bytes());
    for (i, b) in bytes[4..68].iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    bytes[68..72].copy_from_slice(&time.to_le_bytes());
    bytes[72..76].copy_from_slice(&0x1d00ffffu32.to_le_bytes());
    bytes[76..80].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    hex::encode(bytes)
}

/// The chain of `server` up to [`TIP`]: the eleven headers of the window, the header of height `TIP - 10 + i` made by
/// `make(i)`.
fn show_window(server: &StubServer, make: impl Fn(u32) -> String) {
    for (i, height) in (TIP - 10..=TIP).enumerate() {
        server.set_chain_header(height, &make(i as u32));
    }
    server.set_tip(TIP);
}

/// Eleven standard 80-byte headers that the default layout reads.
fn show_standard(server: &StubServer) { show_window(server, |i| header(PLAUSIBLE + 600 * i, 80)) }

/// Eleven 84-byte headers, which no layout of an entry without a key reads and the even split does (step 2), each
/// with the time `time(i)`.
fn show_trailer(server: &StubServer, time: impl Fn(u32) -> u32) { show_window(server, |i| header(time(i), 84)) }

/// Eleven headers of 80 and 84 bytes: no layout reads the list and it cannot be split evenly, so it is read header by
/// header (step 3). With `singles` the server serves each header on its own too.
fn show_mixed(server: &StubServer, singles: bool) {
    let make = |i: u32| header(PLAUSIBLE + 600 * i, if i < 5 { 80 } else { 84 });
    show_window(server, make);
    if singles {
        for (i, height) in (TIP - 10..=TIP).enumerate() {
            server.set_block_header(height, &make(i as u32));
        }
    }
}

async fn start(count: usize) -> Vec<StubServer> {
    let mut servers = Vec::new();
    for host in ["127.0.0.1", "127.0.0.2", "127.0.0.3"].iter().take(count) {
        servers.push(StubServer::start_on(host, StubBehavior::Answer).await);
    }
    servers
}

fn electrum_params(servers: &[StubServer]) -> Json {
    let servers: Vec<Json> = servers.iter().map(|server| json!({ "url": server.addr() })).collect();
    json!({ "method": "electrum", "servers": servers })
}

fn ctx() -> MmArc { MmCtxBuilder::default().into_mm_arc() }

/// Builds the UTXO coin of the entry `conf` over `servers`, as an activation does.
fn build(conf: Json, servers: &[StubServer]) -> Result<UtxoStandardCoin, UtxoCoinBuildError> {
    let ctx = ctx();
    let params = UtxoActivationParams::from_legacy_req(&electrum_params(servers)).unwrap();
    let builder = UtxoArcBuilder::new(
        &ctx,
        TICKER,
        &conf,
        &params,
        PrivKeyBuildPolicy::IguanaPrivKey(keys::Secret::from([1u8; 32].as_slice())),
        UtxoStandardCoin::from,
    );
    block_on(builder.build()).map_err(MmError::into_inner)
}

fn entry(protocol: Json) -> Json { json!({ "coin": TICKER, "protocol": protocol }) }

fn keyless() -> Json { entry(json!({ "type": "UTXO" })) }

/// The refusal text of R37.5.15c for `server`, which served `headers` headers as `bytes` bytes, under the layout
/// `selected`.
fn refusal(server: &StubServer, headers: usize, bytes: usize, selected: &str, clock: bool) -> String {
    let clock = if clock {
        " The block times lie later than this node's clock plus one day: the node's clock may be behind."
    } else {
        ""
    };
    format!(
        "{TICKER}: the chain time cannot be read: Electrum server {} served {headers} headers as {bytes} bytes, and \
         they give no valid block times, neither by the header layout {selected} nor by their size.{clock} The coin \
         entry needs the \"header_layout\" of its chain in its protocol object; without the chain time, swaps of this \
         coin could be neither claimed nor refunded.",
        server.addr()
    )
}

fn refusal_text(error: UtxoCoinBuildError) -> String {
    match error {
        UtxoCoinBuildError::ChainTimeUnreadable(text) => text,
        other => panic!("the coin must be refused for its chain time, not: {other}"),
    }
}

const NEITHER_KEY: &str = "\"detect\" (the coin entry has neither \"header_layout\" nor \"chain_variant\")";

// ---- (a) ----

/// A window the coin's layout reads activates the coin, from one list request and no single header.
#[test]
fn a_window_the_layout_reads_activates_the_coin() {
    let servers = block_on(start(1));
    show_standard(&servers[0]);
    build(keyless(), &servers).unwrap();
    assert!(servers[0].requests(LIST_REQUEST) >= 1);
    assert_eq!(servers[0].requests(HEADER_REQUEST), 0);
}

// ---- (b) ----

/// A window that only a time-only step reads activates the coin: the even split (step 2) and the read header by header
/// (step 3).
#[test]
fn a_window_only_a_time_only_step_reads_activates_the_coin() {
    let servers = block_on(start(1));
    show_trailer(&servers[0], |i| PLAUSIBLE + 600 * i);
    build(keyless(), &servers).unwrap();
    assert_eq!(
        servers[0].requests(HEADER_REQUEST),
        0,
        "step 2 asks for no single header"
    );

    let servers = block_on(start(1));
    show_mixed(&servers[0], true);
    build(keyless(), &servers).unwrap();
    assert!(servers[0].requests(HEADER_REQUEST) >= 11, "step 3 asks for each header");
}

// ---- (c) ----

/// Served bytes that no step reads refuse the coin with the text of R37.5.15c: times below 2009, and with the clock
/// clause only when the upper bound alone failed.
#[test]
fn served_bytes_no_step_reads_refuse_the_coin() {
    let far_ahead = (now_ms() / 1000) as u32 + 3 * 86_400;

    let servers = block_on(start(1));
    show_trailer(&servers[0], |_| 0);
    let error = build(keyless(), &servers).err().expect("refused");
    assert_eq!(refusal_text(error), refusal(&servers[0], 11, 924, NEITHER_KEY, false));

    // Only the upper bound failed: the clock clause.
    let servers = block_on(start(1));
    show_trailer(&servers[0], |i| far_ahead + i);
    let error = build(keyless(), &servers).err().expect("refused");
    assert_eq!(refusal_text(error), refusal(&servers[0], 11, 924, NEITHER_KEY, true));

    // Both bounds failed: no clock clause.
    let servers = block_on(start(1));
    show_trailer(&servers[0], |i| if i == 3 { 0 } else { far_ahead });
    let error = build(keyless(), &servers).err().expect("refused");
    assert_eq!(refusal_text(error), refusal(&servers[0], 11, 924, NEITHER_KEY, false));

    // The layout and the key it came from.
    for (protocol, selected) in [
        (
            json!({ "type": "UTXO", "chain_variant": "BTC" }),
            "\"BTC\" (selected by \"chain_variant\")",
        ),
        (
            json!({ "type": "UTXO", "chain_variant": "BTC", "header_layout": "equihash" }),
            "\"equihash\" (selected by \"header_layout\")",
        ),
    ] {
        let servers = block_on(start(1));
        show_trailer(&servers[0], |_| 0);
        let error = build(entry(protocol), &servers).err().expect("refused");
        assert_eq!(refusal_text(error), refusal(&servers[0], 11, 924, selected, false));
    }

    // Step 3 gets a header shorter than 80 bytes: an even window is read header by header.
    let servers = block_on(start(1));
    show_trailer(&servers[0], |i| PLAUSIBLE + 600 * i);
    servers[0].set_default_block_header(&"00".repeat(79));
    let mut conf = keyless();
    conf["mtp_block_count"] = json!(10);
    let error = build(conf, &servers).err().expect("refused");
    assert_eq!(refusal_text(error), refusal(&servers[0], 10, 840, NEITHER_KEY, false));
}

/// A QTUM coin is checked as well; an entry with neither key reads the Qtum layout of its protocol type.
#[test]
fn a_qtum_coin_is_checked() {
    let servers = block_on(start(1));
    show_trailer(&servers[0], |_| 0);
    let ctx = ctx();
    let conf = json!({ "coin": TICKER, "protocol": { "type": "QTUM" } });
    let params = UtxoActivationParams::from_legacy_req(&electrum_params(&servers)).unwrap();
    let builder = QtumCoinBuilder::new(
        &ctx,
        TICKER,
        &conf,
        &params,
        PrivKeyBuildPolicy::IguanaPrivKey(keys::Secret::from([1u8; 32].as_slice())),
    );
    let error = block_on(builder.build()).err().expect("refused").into_inner();
    let selected = "\"QTUM\" (the coin entry has neither \"header_layout\" nor \"chain_variant\")";
    assert_eq!(refusal_text(error), refusal(&servers[0], 11, 924, selected, false));
}

// ---- (d) ----

/// A server that does not answer the header requests, or fails while step 3 fetches a header, gives no verdict: the
/// coin activates.
#[test]
fn no_answer_gives_no_verdict_and_the_coin_activates() {
    // The window request fails.
    let servers = block_on(start(1));
    show_trailer(&servers[0], |_| 0);
    servers[0].set_error(LIST_REQUEST, "no headers here");
    build(keyless(), &servers).unwrap();

    // The answer is not a header list.
    let servers = block_on(start(1));
    servers[0].set_tip(TIP);
    servers[0].set_result(LIST_REQUEST, json!("not a list"));
    build(keyless(), &servers).unwrap();

    // A header of step 3 cannot be fetched.
    let servers = block_on(start(1));
    show_mixed(&servers[0], false);
    servers[0].set_error(HEADER_REQUEST, "no single headers here");
    build(keyless(), &servers).unwrap();
    assert!(servers[0].requests(HEADER_REQUEST) >= 1, "step 3 was reached");
}

/// A server that does not answer within the bound of the check counts as no answer: the check ends at the bound, the
/// call budget of the pool, and gives no verdict.
#[test]
fn a_server_silent_past_the_bound_gives_no_verdict() {
    let server = block_on(StubServer::start(StubBehavior::BlackHoleRequests));
    let mut client = ElectrumClientImpl::new(TICKER.to_owned(), vec![]);
    client.configure_pool(ElectrumPoolOptions {
        min_connected: 1,
        max_connected: None,
        client_name: Some("checker".to_owned()),
        timings: ElectrumPoolTimings {
            request: Duration::from_secs(20),
            call_budget: Duration::from_millis(500),
            ..ElectrumPoolTimings::default()
        },
        order: ServerOrder::Listed,
        spread_reads: false,
        listed_order_for_spends: false,
        near_factor: 0.,
        near_offset_ms: 0.,
        block_interval: None,
        tip_checks: false,
    });
    let _ = client.add_servers(&[server.request()]);
    let client = Arc::new(client);
    block_on(client.activation_probe()).unwrap();
    let client = ElectrumClient(client);
    let started = Instant::now();
    let verdict = block_on(client.activation_chain_time(NonZeroU64::new(11).unwrap(), &HeaderReadPolicy::standard()));
    let took = started.elapsed();
    assert_eq!(verdict, ChainTimeVerdict::NoVerdict);
    assert!(took >= Duration::from_millis(400), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
}

// ---- (e) ----

/// One server reads the time and another serves bytes no step reads: the coin activates, in either order.
#[test]
fn one_server_reads_and_another_is_unreadable_the_coin_activates() {
    for readable_first in [true, false] {
        let servers = block_on(start(2));
        let (readable, unreadable) = match readable_first {
            true => (&servers[0], &servers[1]),
            false => (&servers[1], &servers[0]),
        };
        show_standard(readable);
        show_trailer(unreadable, |_| 0);
        build(keyless(), &servers).unwrap();
    }
}

// ---- (f) ----

/// A QRC20 token is not checked: it activates over servers whose headers give no time, and asks for no header list.
#[test]
fn a_token_is_not_checked() {
    let servers = block_on(start(1));
    show_trailer(&servers[0], |_| 0);
    let ctx = ctx();
    let conf = json!({
        "coin": "QRC20CHK",
        "decimals": 8,
        "protocol": {
            "type": "QRC20",
            "protocol_data": {
                "platform": "QTUMCHK",
                "contract_address": "0xd362e096e873eb7907e205fadc6175c6fec7bc44",
            },
        },
    });
    let mut params = electrum_params(&servers);
    params["swap_contract_address"] = json!("0xba8b71f3544b93e2f681f996da519a98ace0107a");
    let params = Qrc20ActivationParams::from_legacy_req(&params).unwrap();
    block_on(qrc20_coin_from_conf_and_params(
        &ctx,
        "QRC20CHK",
        "QTUMCHK",
        &conf,
        &params,
        &[1; 32],
        Default::default(),
    ))
    .unwrap();
    assert_eq!(servers[0].requests(LIST_REQUEST), 0);
}
