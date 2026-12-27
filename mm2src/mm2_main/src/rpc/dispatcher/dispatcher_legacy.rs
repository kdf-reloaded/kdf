use super::PUBLIC_METHODS;
use common::request_caller::{with_caller, RequestCaller};
use common::HyRes;
use futures::compat::Future01CompatExt;
use futures::{Future as Future03, FutureExt, TryFutureExt};
use http::Response;
use mm2_core::mm_ctx::MmArc;
use serde_json::{self as json, Value as Json};
use std::net::SocketAddr;

use super::lp_commands_legacy::*;
use crate::mm2::lp_ordermatch::{best_orders_rpc, buy, cancel_all_orders_rpc, cancel_order_rpc, my_orders,
                                order_status, orderbook_depth_rpc, orderbook_rpc, orders_history_by_filter, sell,
                                set_price, update_maker_order_rpc};
use crate::mm2::lp_swap::{active_swaps_rpc, all_swaps_uuids_by_filter, ban_pubkey_rpc, coins_needed_for_kick_start,
                          import_swaps, list_banned_pubkeys_rpc, max_taker_vol, my_recent_swaps_rpc, my_swap_status,
                          recover_funds_of_swap, stats_swap_status, swap_recovery_status, unban_pubkeys_rpc,
                          SWAP_RECOVERY_STATUS_METHOD};
use crate::mm2::rpc::legacy_adapter::{legacy_bare, legacy_result};
use crate::mm2::rpc::rate_limiter::{process_rate_limit, RateLimitContext};
use coins::{get_enabled_coins, get_trade_fee, my_tx_history, show_priv_key};

/// Result of `fn dispatcher`.
pub enum DispatcherRes {
    /// `fn dispatcher` has found a Rust handler for the RPC "method".
    Match(HyRes),
    /// No handler found by `fn dispatcher`. Returning the `Json` request in order for it to be handled elsewhere.
    NoMatch(Json),
}

async fn auth(json: &Json, ctx: &MmArc, client: &SocketAddr) -> Result<(), String> {
    if !PUBLIC_METHODS.contains(&json["method"].as_str()) {
        if !json["userpass"].is_string() {
            return Err("Userpass is not set!".to_string());
        }

        if json["userpass"] != ctx.conf["rpc_password"] {
            return Err(format!("{}", process_rate_limit(ctx, client).await));
        }
    }
    Ok(())
}

/// Using async/await (futures 0.3) in `dispatcher`
/// will pave the way for porting the remaining system threading code to async/await green threads.
///
/// On `wasm32` the boxed future is single-threaded (no real threads in the
/// browser); requiring `Send` here would propagate `Send`-bounds onto every
/// transitive dependency (e.g. alloy's non-`Send` `RpcCall`). Drop the bound
/// for wasm32, mirroring the cfg-conditional `HyRes` definition in `common`.
#[cfg(not(target_arch = "wasm32"))]
fn hyres(handler: impl Future03<Output = Result<Response<Vec<u8>>, String>> + Send + 'static) -> HyRes {
    Box::new(handler.boxed().compat())
}
#[cfg(target_arch = "wasm32")]
fn hyres(handler: impl Future03<Output = Result<Response<Vec<u8>>, String>> + 'static) -> HyRes {
    Box::new(handler.boxed_local().compat())
}

/// The dispatcher, with full control over the HTTP result and the way we run the `Future` producing it.
///
/// Invoked both directly from the HTTP endpoint handler below and in a delayed fashion from `lp_command_q_loop`.
///
/// Returns `None` if the requested "method" wasn't found among the ported RPC methods and has to be handled elsewhere.
pub fn dispatcher(req: Json, ctx: MmArc) -> DispatcherRes {
    let method = match req["method"].clone() {
        Json::String(method) => method,
        _ => return DispatcherRes::NoMatch(req),
    };
    DispatcherRes::Match(match &method[..] {
        // Sorted alphanumerically (on the first latter) for readability.
        // "autoprice" => lp_autoprice (ctx, req),
        "active_swaps" => hyres(active_swaps_rpc(ctx, req)),
        "all_swaps_uuids_by_filter" => hyres(all_swaps_uuids_by_filter(ctx, req)),
        "ban_pubkey" => hyres(ban_pubkey_rpc(ctx, req)),
        "best_orders" => hyres(best_orders_rpc(ctx, req)),
        "buy" => hyres(buy(ctx, req)),
        "cancel_all_orders" => hyres(cancel_all_orders_rpc(ctx, req)),
        "cancel_order" => hyres(cancel_order_rpc(ctx, req)),
        "coins_needed_for_kick_start" => hyres(coins_needed_for_kick_start(ctx)),
        "convertaddress" => hyres(into_legacy::convert_address(ctx, req)),
        "convert_utxo_address" => hyres(into_legacy::convert_utxo_address(ctx, req)),
        "disable_coin" => hyres(disable_coin(ctx, req)),
        "electrum" => hyres(electrum(ctx, req)),
        // The node requests of these two count under their callers (CRD ch.35, status note of 2026-12-26 after T35.67,
        // item 2).
        "enable" => hyres(with_caller(RequestCaller::Activation, enable(ctx, req))),
        "get_enabled_coins" => hyres(get_enabled_coins(ctx)),
        "get_gossip_mesh" => hyres(get_gossip_mesh(ctx)),
        "get_gossip_peer_topics" => hyres(get_gossip_peer_topics(ctx)),
        "get_gossip_topic_peers" => hyres(get_gossip_topic_peers(ctx)),
        "get_my_peer_id" => hyres(get_my_peer_id(ctx)),
        "get_directly_connected_peers" => hyres(get_peers_info(ctx)),
        "get_relay_mesh" => hyres(get_relay_mesh(ctx)),
        "get_trade_fee" => hyres(get_trade_fee(ctx, req)),
        // "fundvalue" => lp_fundvalue (ctx, req, false),
        "help" => help(),
        "import_swaps" => spawn_highload_future(move || hyres(import_swaps(ctx, req))),
        "kmd_rewards_info" => hyres(into_legacy::kmd_rewards_info(ctx)),
        // "inventory" => inventory (ctx, req),
        "list_banned_pubkeys" => hyres(list_banned_pubkeys_rpc(ctx)),
        "max_taker_vol" => hyres(max_taker_vol(ctx, req)),
        "metrics" => hyres(metrics(ctx)),
        "min_trading_vol" => hyres(min_trading_vol(ctx, req)),
        "my_balance" => hyres(my_balance(ctx, req)),
        "my_orders" => hyres(my_orders(ctx)),
        "my_recent_swaps" => hyres(my_recent_swaps_rpc(ctx, req)),
        "my_swap_status" => hyres(my_swap_status(ctx, req)),
        "my_tx_history" => hyres(my_tx_history(ctx, req)),
        "orders_history_by_filter" => hyres(orders_history_by_filter(ctx, req)),
        "order_status" => hyres(order_status(ctx, req)),
        "orderbook" => hyres(orderbook_rpc(ctx, req)),
        "orderbook_depth" => hyres(orderbook_depth_rpc(ctx, req)),
        "peer_connection_healthcheck" => hyres(peer_connection_healthcheck(ctx, req)),
        #[cfg(feature = "sim-panic-rpc")]
        "sim_panic" => hyres(sim_panic(req)),
        "recover_funds_of_swap" => {
            spawn_highload_future(move || hyres(with_caller(RequestCaller::Swap, recover_funds_of_swap(ctx, req))))
        },
        "sell" => hyres(sell(ctx, req)),
        "show_priv_key" => hyres(show_priv_key(ctx, req)),
        "send_raw_transaction" => hyres(into_legacy::send_raw_transaction(ctx, req)),
        "set_required_confirmations" => hyres(into_legacy::set_required_confirmations(ctx, req)),
        "set_requires_notarization" => hyres(into_legacy::set_requires_notarization(ctx, req)),
        "setprice" => hyres(set_price(ctx, req)),
        "stats_swap_status" => hyres(stats_swap_status(ctx, req)),
        "stop" => hyres(stop(ctx)),
        SWAP_RECOVERY_STATUS_METHOD => hyres(with_caller(RequestCaller::Swap, swap_recovery_status(ctx, req))),
        "trade_preimage" => hyres(into_legacy::trade_preimage(ctx, req)),
        "unban_pubkeys" => hyres(unban_pubkeys_rpc(ctx, req)),
        "update_maker_order" => hyres(update_maker_order_rpc(ctx, req)),
        "validateaddress" => hyres(into_legacy::validate_address(ctx, req)),
        "version" => hyres(version(ctx)),
        "withdraw" => hyres(into_legacy::withdraw(ctx, req)),
        _ => return DispatcherRes::NoMatch(req),
    })
}

/// There is no need to spawn the future in WASM
/// because the `dispatcher` function is called in a spawned future already.
#[cfg(target_arch = "wasm32")]
fn spawn_highload_future<F>(f: F) -> HyRes
where
    F: FnOnce() -> HyRes + 'static,
{
    f()
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_highload_future<F>(f: F) -> HyRes
where
    F: FnOnce() -> HyRes + Send + 'static,
{
    // `f()` only constructs the handler's future (lazy, cheap -- see the two
    // call sites below); `common::async_blocking` moves both that
    // construction and actually driving it to completion onto tokio's
    // dedicated blocking thread pool, off the async reactor, so a slow RPC
    // (import_swaps, recover_funds_of_swap) can't stall other concurrent
    // requests -- the same guarantee the previous implementation gave.
    //
    // This replaces a `futures_cpupool::CpuPool`-based implementation
    // (`common::wio::CPUPOOL`, this function's only call site in the whole
    // workspace), which is where a real heap-corruption crash traced to: a
    // Windows Application Verifier page-heap catch (STATUS_VERIFIER_STOP,
    // later reproduced as a clean access violation once full-memory dumps
    // were captured) landed squarely inside
    // `core::ptr::drop_glue<futures_cpupool::MySender<...>>`, in the middle
    // of a heap-free call chain (AVrfpHeapFree / AVrfpDphPlaceOnDelayFree /
    // RtlpFreeHeap) -- a bug in that crate's own task-teardown path, not in
    // anything this function's callers do. futures-cpupool is unmaintained
    // (last released 2018, long superseded by real async-runtime blocking
    // pools); the fix removes the dependency rather than working around it.
    let fut = async move { common::async_blocking(move || common::block_on(f().compat())).await };
    Box::new(fut.boxed().compat())
}

/// How a request that carries no `mmrpc` key left the legacy path.
pub enum LegacyOutcome {
    /// The legacy handler answered.
    Answered(Response<Vec<u8>>),
    /// The legacy checks passed and the legacy method table has no entry for the request's `method`, including a
    /// missing or non-string `method` (CRD ch.43 R43.1A.1a). The untouched request body is handed back so that the
    /// caller can retry it once on the versioned surface.
    NoLegacyMethod(Json),
}

pub async fn process_single_request(
    ctx: MmArc,
    req: Json,
    client: SocketAddr,
    local_only: bool,
) -> Result<LegacyOutcome, String> {
    // https://github.com/artemii235/SuperNET/issues/368
    if local_only && !client.ip().is_loopback() && !PUBLIC_METHODS.contains(&req["method"].as_str()) {
        return ERR!("Selected method can be called from localhost only!");
    }
    let rate_limit_ctx = RateLimitContext::from_ctx(&ctx).unwrap();
    if rate_limit_ctx.is_banned(client.ip()).await {
        return ERR!("Your ip is banned.");
    }
    try_s!(auth(&req, &ctx, &client).await);

    let handler = match dispatcher(req, ctx.clone()) {
        DispatcherRes::Match(handler) => handler,
        DispatcherRes::NoMatch(req) => return Ok(LegacyOutcome::NoLegacyMethod(req)),
    };
    Ok(LegacyOutcome::Answered(try_s!(handler.compat().await)))
}

/// The set of functions that convert the result of the updated handlers into the legacy format.
mod into_legacy {
    use super::*;
    use crate::mm2::lp_swap;

    pub async fn withdraw(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let params = try_s!(json::from_value(req));
        let result = try_s!(coins::withdraw(ctx, params).await);
        let body = try_s!(json::to_vec(&result));
        Ok(try_s!(Response::builder().body(body)))
    }

    pub async fn trade_preimage(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let params = try_s!(json::from_value(req));
        let result = try_s!(lp_swap::trade_preimage_rpc(ctx, params).await);
        let res = json!({ "result": result });
        let body = try_s!(json::to_vec(&res));
        Ok(try_s!(Response::builder().body(body)))
    }

    // The wallet and coin methods of group D (plan `mmrpc-v2-completion`, phase 3) keep their legacy answers: each
    // decodes the inline body as the legacy handler did, calls the typed core and renders `{"result": ...}` (or the
    // bare object of `send_raw_transaction`). A failure is the legacy error text of the core's error.

    pub async fn convert_address(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let req: coins::ConvertAddressReq = try_s!(json::from_value(req));
        legacy_result(coins::convert_address_core(ctx, req).await)
    }

    pub async fn convert_utxo_address(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let req: coins::ConvertUtxoAddressReq = try_s!(json::from_value(req));
        legacy_result(coins::convert_utxo_address_core(ctx, req).await)
    }

    pub async fn kmd_rewards_info(ctx: MmArc) -> Result<Response<Vec<u8>>, String> {
        legacy_result(coins::kmd_rewards_info_core(ctx, coins::KmdRewardsInfoRequest {}).await)
    }

    /// The legacy body is the bare `{"tx_hash": ...}`. A request without a string `coin` keeps the legacy text; the
    /// carriers are handed to the core as the request spelled them.
    pub async fn send_raw_transaction(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let coin = try_s!(req["coin"].as_str().ok_or("No 'coin' field")).to_owned();
        let request = coins::SendRawTransactionReq {
            coin,
            tx_hex: req.get("tx_hex").cloned(),
            tx_json: req.get("tx_json").cloned(),
        };
        legacy_bare(coins::send_raw_transaction_core(ctx, request).await)
    }

    pub async fn set_required_confirmations(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let req: coins::ConfirmationsReq = try_s!(json::from_value(req));
        legacy_result(coins::set_required_confirmations_core(ctx, req).await)
    }

    pub async fn set_requires_notarization(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let req: coins::RequiresNotaReq = try_s!(json::from_value(req));
        legacy_result(coins::set_requires_notarization_core(ctx, req).await)
    }

    pub async fn validate_address(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
        let req: coins::ValidateAddressReq = try_s!(json::from_value(req));
        legacy_result(coins::validate_address_core(ctx, req).await)
    }
}

/// Regression coverage for `spawn_highload_future`'s tokio-`spawn_blocking`
/// based implementation, which replaced a `futures_cpupool::CpuPool` one --
/// a real heap-corruption crash traced to a bug in that crate's own
/// task-teardown path (see the doc comment on `spawn_highload_future`).
/// These pin down the observable contract callers (`import_swaps`,
/// `recover_funds_of_swap`) actually rely on: the success value, the error
/// value, and that a panic in `f` still surfaces as a panic to whoever
/// drives the returned `HyRes`, exactly as `futures_cpupool::CpuFuture`
/// documented and provided.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod spawn_highload_future_tests {
    use super::*;

    #[test]
    fn test_spawn_highload_future_returns_the_success_value() {
        let handler: HyRes = Box::new(futures01::future::ok(
            Response::builder().status(200).body(b"ok".to_vec()).unwrap(),
        ));
        let response = common::block_on(spawn_highload_future(move || handler).compat()).unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.body(), b"ok");
    }

    #[test]
    fn test_spawn_highload_future_returns_the_error_value() {
        let handler: HyRes = Box::new(futures01::future::err("computed error".to_owned()));
        let error = common::block_on(spawn_highload_future(move || handler).compat()).unwrap_err();
        assert_eq!(error, "computed error");
    }

    /// CRD ch.51 R103, T45: once started, the handler runs to its end on the blocking pool when whoever waits for the
    /// answer stops waiting. `recover_funds_of_swap` writes its record entry inside the handler, so the entry is
    /// written as well.
    #[test]
    fn test_spawn_highload_future_runs_the_handler_to_its_end_when_the_caller_stops_waiting() {
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let handler = async move {
            started_tx.send(()).map_err(|e| e.to_string())?;
            release_rx.await.map_err(|e| e.to_string())?;
            done_tx.send(()).map_err(|e| e.to_string())?;
            Response::builder().body(Vec::new()).map_err(|e| e.to_string())
        };
        let mut answer = Box::pin(spawn_highload_future(move || hyres(handler)).compat());
        let first_poll_pending = common::block_on(async { answer.as_mut().now_or_never().is_none() });
        assert!(first_poll_pending);
        started_rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        drop(answer);
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
    }

    #[test]
    #[should_panic(expected = "f panicked")]
    fn test_spawn_highload_future_propagates_a_panic_in_f() {
        let _ = common::block_on(spawn_highload_future(|| -> HyRes { panic!("f panicked") }).compat());
    }
}
