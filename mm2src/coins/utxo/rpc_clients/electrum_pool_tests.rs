//! Tests of the Electrum connection pool against scripted stub servers (CRD ch.38 T38.6.4.1 - T38.6.4.13-R).
//!
//! The pool is built with millisecond timings, so no test waits real seconds. The production figures are
//! pinned in `electrum_pool::budget_tests`; the lengths of the holds are tested in `node_health` with a clock stub.

use super::electrum_measure::{OutOfDate, NEAR_OFFSET_DEFAULT_MS};
use super::electrum_pool::{parse_server_order, ConnectFor, ElectrumPoolOptions, ElectrumPoolTimings, OpenedByCall,
                           ProbeEnd, ProbeFailure, ServerOrder, ServerStateSnapshot};
use super::electrum_stub_server::{StubBehavior, StubServer};
use super::*;
use crate::node_health::NodeHoldSettings;
use crate::utxo::UtxoRpcMode;
use common::block_on;
use common::executor::Timer;
use futures::channel::mpsc as futures_mpsc;
use serde_json::json;
use std::sync::atomic::AtomicU64 as TestCounter;
use std::time::Instant;

const TICKER: &str = "RIN";
const CLIENT_NAME: &str = "stub-test";

fn ms(n: u64) -> Duration { Duration::from_millis(n) }

/// The production figures divided by about fifty, with the cadences that tests drive by hand pushed out.
fn test_timings() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        establishment: ms(400),
        request: ms(400),
        idle_cutoff: ms(30_000),
        ping_interval: ms(30_000),
        maintenance_interval: ms(30_000),
        short_repass: ms(30),
        holds: NodeHoldSettings {
            start: ms(300),
            cap: ms(72_000),
            slow_down: ms(6_000),
        },
        call_budget: ms(3_000),
        budget_reserve: ms(100),
        round_floor: ms(100),
        probe_round: ms(100),
        probe_pause: ms(40),
        remeasure_limit: ms(600),
        remeasure_cap: ms(7_200),
        activation_window: ms(300),
        activation_recheck: ms(1_000),
        compare_limit: ms(60_000),
        confirm_floor: ms(200),
        poor_demotion: ms(900),
        stale_floor: ms(300),
        stuck_floor: ms(300),
        latency_floor: ms(300),
        slow_floor: ms(60),
        out_of_date_warn_delay: ms(250),
        // The retry gaps follow `short_repass` (1 s and 1 s in production); the rest is divided by fifty.
        retry_gap_base: ms(30),
        retry_gap_cap: ms(1_800),
        settled_after: ms(600),
        keeps_failing_warn_gap: ms(6_000),
        keeps_failing_warn_cap: ms(72_000),
        // Only the tests of the agreed check during a confirmation wait shorten it; a wait of the other tests never
        // runs this long.
        wait_agreed_check: ms(300_000),
    }
}

/// `timings` with the first hold `start`, the longest hold `cap` and the least hold after a resource refusal.
fn with_holds(
    timings: ElectrumPoolTimings,
    start: Duration,
    cap: Duration,
    slow_down: Duration,
) -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        holds: NodeHoldSettings { start, cap, slow_down },
        ..timings
    }
}

/// `timings` with activation rounds of at most `round`, `pause` after each other.
fn with_rounds(timings: ElectrumPoolTimings, round: Duration, pause: Duration) -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        probe_round: round,
        probe_pause: pause,
        ..timings
    }
}

fn pool_client(
    servers: &[&StubServer],
    min_connected: usize,
    max_connected: Option<usize>,
    timings: ElectrumPoolTimings,
) -> Arc<ElectrumClientImpl> {
    pool_client_of(
        servers.iter().map(|server| server.request()).collect(),
        min_connected,
        max_connected,
        timings,
    )
}

fn pool_client_of(
    requests: Vec<ElectrumRpcRequest>,
    min_connected: usize,
    max_connected: Option<usize>,
    timings: ElectrumPoolTimings,
) -> Arc<ElectrumClientImpl> {
    pool_client_ordered(requests, min_connected, max_connected, timings, ServerOrder::Listed)
}

/// The pool of the listed `requests`, ranked by `order` (R38.6.4b-R). Every other helper ranks by the listed order.
fn pool_client_ordered(
    requests: Vec<ElectrumRpcRequest>,
    min_connected: usize,
    max_connected: Option<usize>,
    timings: ElectrumPoolTimings,
    order: ServerOrder,
) -> Arc<ElectrumClientImpl> {
    // These tests are about the priority order; the spreading has its own tests.
    pool_client_configured(requests, min_connected, max_connected, timings, order, false)
}

/// Like [`pool_client_ordered`], with `electrum_spread_reads` (R38.6.4a item 5) set as given. The near factor is
/// `0`: the tests that use this are about the turn over every maintained session, whatever the latencies are.
fn pool_client_configured(
    requests: Vec<ElectrumRpcRequest>,
    min_connected: usize,
    max_connected: Option<usize>,
    timings: ElectrumPoolTimings,
    order: ServerOrder,
    spread_reads: bool,
) -> Arc<ElectrumClientImpl> {
    pool_client_spreading(
        requests,
        min_connected,
        max_connected,
        timings,
        order,
        spread_reads,
        0.,
        NEAR_OFFSET_DEFAULT_MS,
    )
}

/// Like [`pool_client_configured`], with `electrum_spread_near_factor` and `electrum_spread_near_offset_ms`
/// (R38.6.4a item 8) set as given.
fn pool_client_spreading(
    requests: Vec<ElectrumRpcRequest>,
    min_connected: usize,
    max_connected: Option<usize>,
    timings: ElectrumPoolTimings,
    order: ServerOrder,
    spread_reads: bool,
    near_factor: f64,
    near_offset_ms: f64,
) -> Arc<ElectrumClientImpl> {
    let mut client = ElectrumClientImpl::new(TICKER.into(), vec![]);
    client.configure_pool(ElectrumPoolOptions {
        min_connected,
        max_connected,
        client_name: Some(CLIENT_NAME.into()),
        timings,
        order,
        spread_reads,
        listed_order_for_spends: false,
        near_factor,
        near_offset_ms,
        block_interval: None,
        // These tests are about the priority order, the spreading and the measured order of R38.6.4a and R38.6.4l;
        // the tip checks of R38.6.4o have their own tests and would add a header request to every join.
        tip_checks: false,
    });
    // A server that cannot be used stays in the pool as removed; the tests look at the snapshot.
    let _ = client.add_servers(&requests);
    Arc::new(client)
}

fn rpc_item(method: &str, params: Vec<Json>) -> JsonRpcRequest {
    static IDS: TestCounter = TestCounter::new(1_000_000);
    JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: format!("t{}", IDS.fetch_add(1, AtomicOrdering::Relaxed)),
        method: method.into(),
        params,
    }
}

fn rpc(method: &str, params: Vec<Json>) -> JsonRpcRequestEnum { JsonRpcRequestEnum::Single(rpc_item(method, params)) }

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "timed out waiting for {what}"
        );
        Timer::sleep(0.01).await;
    }
}

fn snap(client: &ElectrumClientImpl, rank: usize) -> ServerStateSnapshot { client.pool_snapshot()[rank].clone() }

fn maintained(client: &ElectrumClientImpl) -> Vec<usize> {
    client
        .pool_snapshot()
        .iter()
        .filter(|server| server.maintained)
        .map(|server| server.rank)
        .collect()
}

/// Asks the pool and returns the address of the server that answered.
async fn ask(client: &ElectrumClientImpl, method: &str) -> Result<String, String> {
    let budget = client.pool.timings.call_budget;
    client
        .pool
        .route(rpc(method, vec![]), budget)
        .await
        .map(|(addr, _)| addr.0)
}

fn seconds_until(moment: Option<f64>) -> f64 { moment.map_or(0., |moment| moment - now_float()) }

/// Spawns the pool's maintenance loop (and no ping loop).
fn start(client: &Arc<ElectrumClientImpl>) { client.start_pool(false); }

/// How much sooner than its gap a dial may come in the timing tests of the status note of 2026-12-12 before R38.6.4g:
/// the rounding of the timers only. The gap runs from a failure, which comes after the accept it is measured from.
const EARLY: f64 = 0.003;

/// How much later than its gap (beyond half the gap again) a dial may come on a loaded host.
const LATE: f64 = 0.25;

/// Waits until `server` has accepted `count` connections, for at most `limit`.
async fn wait_for_accepts(server: &StubServer, count: usize, limit: Duration) {
    let started = Instant::now();
    while server.accepted() < count {
        assert!(
            started.elapsed() < limit,
            "timed out waiting for {count} accepted connections, {} so far",
            server.accepted()
        );
        Timer::sleep(0.005).await;
    }
}

/// The moment `instant`, which has passed, in seconds since the epoch as `now_float` counts them.
fn epoch_of(instant: Instant) -> f64 { now_float() - instant.elapsed().as_secs_f64() }

#[test]
fn t38_6_4_1_bounds_and_validation() {
    let servers = |count: usize| -> Vec<ElectrumRpcRequest> {
        (0..count)
            .map(|i| ElectrumRpcRequest {
                url: format!("127.0.0.1:{}", 40_000 + i),
                protocol: Default::default(),
                disable_cert_verification: false,
                spki_sha256: None,
                timeout_sec: None,
            })
            .collect()
    };
    let mode = |min_connected, max_connected| UtxoRpcMode::Electrum {
        servers: servers(2),
        min_connected,
        max_connected,
    };
    // A floor of zero and a floor above the ceiling are unusable settings.
    assert!(mode(Some(0), None).electrum_connection_settings_error().is_some());
    assert!(mode(Some(3), Some(2)).electrum_connection_settings_error().is_some());
    // A ceiling above the list length, and a floor above the list length, are accepted (R38.6.4b item 3).
    assert!(mode(None, Some(10)).electrum_connection_settings_error().is_none());
    assert!(mode(Some(5), None).electrum_connection_settings_error().is_none());

    block_on(async {
        // The ceiling above the list length behaves as the list length.
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 1, Some(10), test_timings());
        assert_eq!(client.pool.ceiling(), 2);
        start(&client);
        wait_until("both servers maintained", || maintained(&client) == vec![0, 1]).await;
        assert_eq!(client.count_connected().await, 2);

        // A floor above the list length activates, keeps every reachable server, and runs on the regular cadence.
        let (c, d) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Down).await,
        );
        let timings = test_timings();
        let client = pool_client(&[&c, &d], 5, None, timings.clone());
        start(&client);
        wait_until("the reachable server maintained", || maintained(&client) == vec![0]).await;
        assert_eq!(client.pool.next_pass_delay(), timings.maintenance_interval);
        // The coin is usable.
        assert_eq!(ask(&client, "server.ping").await.unwrap(), c.addr());
    });
}

#[test]
fn t38_6_4_2_priority_maintenance_by_trigger() {
    block_on(async {
        let (s1, s2, s3) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&s1, &s2, &s3], 1, Some(2), test_timings());
        start(&client);
        wait_until("servers 2 and 3 maintained", || maintained(&client) == vec![1, 2]).await;
        assert!(snap(&client, 0).candidate);

        s1.set_behavior(StubBehavior::Answer).await;
        // The pass skips a suspended server that the floor does not need, so the suspension has to lapse.
        wait_until("the suspension of server 1 to lapse", || {
            snap(&client, 0).suspended_until.is_none()
        })
        .await;
        client.pool.trigger();
        wait_until("servers 1 and 2 maintained", || maintained(&client) == vec![0, 1]).await;
        let demoted = snap(&client, 2);
        assert!(!demoted.maintained && demoted.candidate && !demoted.connected);
    });
}

#[test]
fn t38_6_4_2_priority_maintenance_on_the_regular_cadence() {
    block_on(async {
        let (s1, s2, s3) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let timings = ElectrumPoolTimings {
            maintenance_interval: ms(150),
            ..test_timings()
        };
        let client = pool_client(&[&s1, &s2, &s3], 1, Some(2), timings);
        start(&client);
        wait_until("servers 2 and 3 maintained", || maintained(&client) == vec![1, 2]).await;

        s1.set_behavior(StubBehavior::Answer).await;
        // No trigger: a pass on the cadence finds the recovered server once its suspension lapsed.
        wait_until("servers 1 and 2 maintained", || maintained(&client) == vec![0, 1]).await;
        assert!(!snap(&client, 2).maintained);
    });
}

#[test]
fn t38_6_4_3_floor_refill_from_the_remaining_candidate() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        ];
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 2, Some(2), test_timings());
        start(&client);
        wait_until("servers 1 and 2 maintained", || maintained(&client) == vec![0, 1]).await;

        // A maintained connection drops: the set falls below the floor and a pass refills it at once.
        servers[0].kill_connections();
        wait_until("the set refilled from server 3", || maintained(&client) == vec![1, 2]).await;
        assert!(snap(&client, 0).suspended_until.is_some() || snap(&client, 0).candidate);
    });
}

/// T38.6.4.3 as amended by the status note of 2026-12-12 before R38.6.4g (items (c) and (d)): the pass below the floor
/// repeats, but each repeat waits for the retry gap of the remaining candidate, which doubles with each failure in a row
/// from the short pause on.
#[test]
fn t38_6_4_3_a_pass_below_the_floor_repeats_on_the_short_pause() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let timings = test_timings();
        let unit = timings.retry_gap_base.as_secs_f64();
        let client = pool_client(&[&a, &b], 2, Some(2), timings);
        start(&client);
        wait_until("both servers maintained", || maintained(&client) == vec![0, 1]).await;

        // Server A stays reachable at the socket but refuses to serve: no candidate can refill the set.
        let attempts_then = a.accepted();
        a.set_behavior(StubBehavior::RefuseAfter(0)).await;
        let dropped = Instant::now();
        a.kill_connections();
        wait_until("the set to fall to server B", || maintained(&client) == vec![1]).await;
        // The pass repeats: the drop was the first failure of the row, so the repeats come 1 unit after it and then 2,
        // 4 and 8 units after each other.
        wait_for_accepts(&a, attempts_then + 4, Duration::from_secs(8)).await;
        let times = a.accept_times();
        let first = times[attempts_then].duration_since(dropped).as_secs_f64();
        assert!(first >= unit - EARLY, "the first repeat after {first:.3} s");
        for (k, pair) in times[attempts_then..attempts_then + 4].windows(2).enumerate() {
            let interval = pair[1].duration_since(pair[0]).as_secs_f64();
            let gap = unit * 2f64.powi(k as i32 + 1);
            assert!(
                interval >= gap - EARLY,
                "repeat {k} after {interval:.3} s, its gap is {gap:.3} s"
            );
            assert!(
                interval <= 1.5 * gap + LATE,
                "repeat {k} after {interval:.3} s, its gap is {gap:.3} s"
            );
        }
        // The coin stays usable over the remaining connection.
        assert_eq!(ask(&client, "server.ping").await.unwrap(), b.addr());
        assert_eq!(maintained(&client), vec![1]);
    });
}

#[test]
fn t38_6_4_4_suspension_doubles_and_resets() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        // A suspension doubles only while three servers are free of a hold. The third server is down: it never joins
        // the maintained set, and it counts while its own suspension does not run.
        let c = StubServer::start(StubBehavior::Down).await;
        let timings = test_timings();
        let base = timings.holds.start.as_secs_f64();
        let client = pool_client(&[&a, &b, &c], 1, Some(2), timings);
        assert_eq!(client.pool.usable_count(), 3);
        // Passes are run by hand.
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![1]);

        // First failure: 20 s (scaled), once.
        let first = snap(&client, 0);
        assert_eq!(first.suspension_level, 1);
        let left = seconds_until(first.suspended_until);
        assert!(left > 0. && left <= base, "first suspension: {left}");

        // A pass during the suspension skips the server: the floor is met without it.
        let attempts = a.accepted();
        client.pool.run_pass().await;
        assert_eq!(a.accepted(), attempts);

        // After the suspension lapsed the server is tried and fails again: twice as long.
        wait_until("the first suspensions to lapse", || {
            snap(&client, 0).suspended_until.is_none() && snap(&client, 2).suspended_until.is_none()
        })
        .await;
        client.pool.run_pass().await;
        assert_eq!(a.accepted(), attempts + 1);
        let second = snap(&client, 0);
        assert_eq!(second.suspension_level, 2);
        let left = seconds_until(second.suspended_until);
        assert!(left > base && left <= 2. * base, "second suspension: {left}");

        // Reachable again. The established connection alone does not reset the server (status note of 2026-12-12
        // before R38.6.4g, item (a)) ...
        a.set_behavior(StubBehavior::Answer).await;
        wait_until("the second suspension to lapse", || {
            snap(&client, 0).suspended_until.is_none()
        })
        .await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
        assert_eq!(snap(&client, 0).suspension_level, 2);

        // ... a connection that has been open for `settled_after` does, so its disconnection suspends the server for
        // the base time again.
        Timer::sleep(client.pool.timings.settled_after.as_secs_f64() + 0.05).await;
        assert!(snap(&client, 0).maintained);
        a.kill_connections();
        wait_until("server A to be dropped", || !snap(&client, 0).maintained).await;
        let dropped = snap(&client, 0);
        assert_eq!(dropped.suspension_level, 1);
        let left = seconds_until(dropped.suspended_until);
        assert!(left > 0. && left <= base, "suspension after a disconnection: {left}");
    });
}

#[test]
fn t38_6_4_4_a_suspended_server_is_connected_when_the_floor_needs_it() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let timings = ElectrumPoolTimings {
            holds: NodeHoldSettings {
                start: ms(1_000),
                cap: ms(72_000),
                slow_down: ms(6_000),
            },
            ..test_timings()
        };
        let gap = timings.retry_gap_base.as_secs_f64();
        let client = pool_client(&[&server], 1, None, timings);
        start(&client);
        wait_until("the server maintained", || maintained(&client) == vec![0]).await;

        let dropped = Instant::now();
        server.kill_connections();
        wait_until("the server maintained again", || {
            maintained(&client) == vec![0] && server.accepted() >= 2
        })
        .await;
        // It did not wait for the one-second suspension to lapse.
        assert!(dropped.elapsed() < ms(800), "{:?}", dropped.elapsed());
        // It waited for the retry gap of the first failure in a row, which runs from the drop (status note of
        // 2026-12-12 before R38.6.4g, item (c)).
        let reconnected = server.accept_times()[1];
        let failed_at = snap(&client, 0).failed_at;
        assert!(
            epoch_of(reconnected) >= failed_at + gap - EARLY,
            "reconnected {:.3} s after the drop",
            epoch_of(reconnected) - failed_at
        );
    });
}

#[test]
fn t38_6_4_4_a_directed_request_connects_a_suspended_server() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        b.set_result("blockchain.block.header", json!("00"));
        let client = pool_client(&[&a, &b], 1, Some(1), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);

        // Server B joined and left once (a directed request). The release does not suspend it (CRD ch.38, status
        // note of 2026-12-14 before R38.6.4g); a failed attempt does.
        let request = rpc("blockchain.block.header", vec![json!(5)]);
        client.pool.route_directed(request.clone(), &b.addr()).await.unwrap();
        wait_until("server B released", || !snap(&client, 1).connected).await;
        assert!(snap(&client, 1).suspended_until.is_none());
        b.set_behavior(StubBehavior::Down).await;
        client
            .pool
            .route_directed(request.clone(), &b.addr())
            .await
            .unwrap_err();
        assert!(snap(&client, 1).suspended_until.is_some());
        b.set_behavior(StubBehavior::Answer).await;

        // Suspension governs maintenance only: the directed request connects it anyway.
        let (addr, _) = client.pool.route_directed(request, &b.addr()).await.unwrap();
        assert_eq!(addr.0, b.addr());
        assert_eq!(b.requests("blockchain.block.header"), 2);
        assert_eq!(b.accepted(), 2);
    });
}

#[test]
fn t38_6_4_5_permanent_removal() {
    block_on(async {
        let good = StubServer::start(StubBehavior::Answer).await;
        let rejecting = StubServer::start(StubBehavior::BadVersion).await;
        let ws = ElectrumRpcRequest {
            url: "127.0.0.1:1".into(),
            protocol: ElectrumProtocol::WS,
            disable_cert_verification: false,
            spki_sha256: None,
            timeout_sec: None,
        };
        let unparseable = ElectrumRpcRequest {
            url: "not-an-address".into(),
            protocol: Default::default(),
            disable_cert_verification: false,
            spki_sha256: None,
            timeout_sec: None,
        };
        let unresolvable = ElectrumRpcRequest {
            url: "no-such-host.invalid:50001".into(),
            protocol: Default::default(),
            disable_cert_verification: false,
            spki_sha256: None,
            timeout_sec: None,
        };
        // A TLS address needs a host name; an IP literal has none.
        let tls_without_a_name = ElectrumRpcRequest {
            url: "127.0.0.1:50002".into(),
            protocol: ElectrumProtocol::SSL,
            disable_cert_verification: false,
            spki_sha256: None,
            timeout_sec: None,
        };
        let client = pool_client_of(
            vec![
                unparseable,
                ws,
                tls_without_a_name,
                rejecting.request(),
                unresolvable,
                good.request(),
            ],
            2,
            None,
            test_timings(),
        );
        // The unusable entries leave the pool at once.
        let snapshot = client.pool_snapshot();
        assert!(snapshot[0].removed && snapshot[1].removed && snapshot[2].removed);

        client.pool.run_pass().await;
        let snapshot = client.pool_snapshot();
        // The server that rejects the versions is left out by the first pass: it is not removed (status note of
        // 2026-12-15 before R38.6.4g, item (d)), and it does not count toward the floor.
        assert!(!snapshot[3].removed && !snapshot[3].candidate, "{:?}", snapshot[3]);
        assert_eq!(client.count_connections().await, 2);
        // The server whose name does not resolve is suspended and stays.
        assert!(
            !snapshot[4].removed && snapshot[4].suspended_until.is_some(),
            "{:?}",
            snapshot[4]
        );
        assert_eq!(maintained(&client), vec![5]);
        // The floor of 2 can be met by the two remaining servers, so passes repeat on the short pause.
        assert_eq!(client.pool.next_pass_delay(), client.pool.timings.short_repass);
    });
}

#[test]
fn t38_6_4_5_a_pool_without_a_usable_server_fails_every_request() {
    block_on(async {
        let ws = ElectrumRpcRequest {
            url: "127.0.0.1:1".into(),
            protocol: ElectrumProtocol::WS,
            disable_cert_verification: false,
            spki_sha256: None,
            timeout_sec: None,
        };
        let client = pool_client_of(vec![ws], 1, None, test_timings());
        assert_eq!(client.count_connections().await, 0);
        let error = ask(&client, "server.ping").await.unwrap_err();
        assert!(error.contains(TICKER), "{error}");
    });
}

#[test]
fn t38_6_4_6_establishment_is_bounded_by_timeout_sec_and_suspends() {
    block_on(async {
        let silent = StubServer::start(StubBehavior::Silent).await;
        let mut request = silent.request();
        request.timeout_sec = Some(0.25);
        let client = pool_client_of(vec![request], 1, None, test_timings());

        let started = Instant::now();
        let error = client
            .pool
            .route_directed(rpc("blockchain.block.header", vec![json!(1)]), &silent.addr())
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed >= ms(240) && elapsed < ms(390), "{elapsed:?}: {error}");
        assert!(error.contains(&silent.addr()) && error.contains(TICKER), "{error}");
        let state = snap(&client, 0);
        assert!(!state.connected && state.suspended_until.is_some());
        assert_eq!(silent.requests("blockchain.block.header"), 0);
    });
}

#[test]
fn t38_6_4_6_establishment_defaults_to_twenty_seconds_scaled() {
    block_on(async {
        let silent = StubServer::start(StubBehavior::Silent).await;
        let client = pool_client(&[&silent], 1, None, test_timings());
        let started = Instant::now();
        client
            .pool
            .route_directed(rpc("blockchain.block.header", vec![json!(1)]), &silent.addr())
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed >= ms(390) && elapsed < ms(700), "{elapsed:?}");
    });
}

#[test]
fn t38_6_4_6_a_request_over_a_connected_server_fails_at_the_request_bound() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&server], 1, None, test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);

        server.set_behavior(StubBehavior::BlackHoleRequests).await;
        let started = Instant::now();
        let error = ask(&client, "blockchain.block.header").await.unwrap_err();
        let elapsed = started.elapsed();
        // The maintained attempt and the retry over the pool each take the request bound.
        assert!(elapsed >= ms(380) && elapsed < ms(1_500), "{elapsed:?}: {error}");
        assert!(error.contains(&server.addr()), "{error}");
        // The connection was closed on the failure, so the server was suspended.
        assert!(server.requests("blockchain.block.header") >= 1);
        assert!(snap(&client, 0).suspension_level >= 1);
    });
}

#[test]
fn t38_6_4_6_a_silent_connection_is_closed_after_the_idle_cutoff_and_not_earlier() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let timings = ElectrumPoolTimings {
            idle_cutoff: ms(700),
            ..test_timings()
        };
        let client = pool_client(&[&server], 1, None, timings);
        let started = Instant::now();
        client.pool.run_pass().await;
        assert!(snap(&client, 0).maintained);

        Timer::sleep(0.4).await;
        assert!(snap(&client, 0).connected, "closed after {:?}", started.elapsed());
        wait_until("the idle connection to be closed", || !snap(&client, 0).connected).await;
        assert!(started.elapsed() >= ms(690), "closed after {:?}", started.elapsed());
        let state = snap(&client, 0);
        assert!(!state.maintained && state.suspended_until.is_some());
    });
}

#[test]
fn t38_6_4_6_pings_go_to_maintained_connections_only() {
    block_on(async {
        let (s1, s2, s3) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let timings = ElectrumPoolTimings {
            ping_interval: ms(100),
            ..test_timings()
        };
        let client = pool_client(&[&s1, &s2, &s3], 1, Some(2), timings);
        client.start_pool(true);
        wait_until("servers 2 and 3 maintained", || maintained(&client) == vec![1, 2]).await;
        wait_until("pings on both", || {
            s2.requests("server.ping") >= 2 && s3.requests("server.ping") >= 2
        })
        .await;

        // Server 1 recovers and takes server 3's place; server 3 is demoted and no longer pinged.
        s1.set_behavior(StubBehavior::Answer).await;
        wait_until("the suspension of server 1 to lapse", || {
            snap(&client, 0).suspended_until.is_none()
        })
        .await;
        client.pool.trigger();
        wait_until("servers 1 and 2 maintained", || maintained(&client) == vec![0, 1]).await;
        Timer::sleep(0.15).await;
        let pings_of_the_demoted = s3.requests("server.ping");
        let pings_of_the_first = s1.requests("server.ping");
        // The maintained server is pinged three more times, which takes at least three intervals; the demoted one
        // must have had none of those turns. The wait is for that state, not for a time that stands for it.
        wait_until("three more pings of the first server", || {
            s1.requests("server.ping") >= pings_of_the_first + 3
        })
        .await;
        assert_eq!(s3.requests("server.ping"), pings_of_the_demoted);
    });
}

#[test]
fn t38_6_4_7_a_failing_server_leaves_the_set_and_the_next_one_answers() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 1, Some(2), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);

        a.set_behavior(StubBehavior::BlackHoleRequests).await;
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), b.addr());
        assert_eq!(a.requests("blockchain.block.header"), 1);
        let state = snap(&client, 0);
        assert!(!state.maintained && !state.connected && state.suspended_until.is_some());
        assert_eq!(maintained(&client), vec![1]);

        // The priority is kept for the servers still maintained: the next request does not touch A.
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), b.addr());
        assert_eq!(a.requests("blockchain.block.header"), 1);
    });
}

#[test]
fn t38_6_4_7_a_failure_below_the_floor_triggers_a_pass() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let timings = test_timings();
        let gap = timings.retry_gap_base.as_secs_f64();
        let client = pool_client(&[&a, &b], 2, Some(2), timings);
        start(&client);
        wait_until("both maintained", || maintained(&client) == vec![0, 1]).await;
        assert_eq!(a.accepted(), 1);

        a.set_behavior(StubBehavior::BlackHoleRequests).await;
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), b.addr());
        // The set fell below the floor, so a pass reconnects the failed server (suspension notwithstanding) ...
        wait_until("a pass to reconnect server A", || a.accepted() >= 2).await;
        wait_until("both maintained again", || maintained(&client) == vec![0, 1]).await;
        // ... once the retry gap of its failure has lapsed (status note of 2026-12-12 before R38.6.4g, item (c)).
        let state = snap(&client, 0);
        assert_eq!(state.suspension_level, 1, "{state:?}");
        let reconnected = epoch_of(a.accept_times()[1]);
        assert!(
            reconnected >= state.failed_at + gap - EARLY,
            "reconnected {:.3} s after the failure",
            reconnected - state.failed_at
        );
    });
}

#[test]
fn t38_6_4_7_when_every_maintained_server_fails_the_pool_answers_and_the_extra_connection_is_released() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        ];
        let [a, b, c] = &servers;
        let client = pool_client(&[a, b, c], 1, Some(2), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
        assert_eq!(c.accepted(), 0);

        a.set_behavior(StubBehavior::BlackHoleRequests).await;
        b.set_behavior(StubBehavior::BlackHoleRequests).await;
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), c.addr());
        // C was connected for the request and released afterwards; it never joined the set. The release does not
        // suspend it (CRD ch.38, status note of 2026-12-14 before R38.6.4g).
        assert_eq!(c.accepted(), 1);
        wait_until("server C to be released", || !snap(&client, 2).connected).await;
        let state = snap(&client, 2);
        assert!(!state.maintained && state.suspended_until.is_none() && state.suspension_level == 1);
        // The failed servers left the set, which never exceeded the ceiling.
        assert!(maintained(&client).len() <= client.pool.ceiling());
        assert_eq!(maintained(&client), Vec::<usize>::new());
    });
}

#[test]
fn t38_6_4_7_a_ping_failing_everywhere_does_not_touch_the_other_servers() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        ];
        let [a, b, c] = &servers;
        let client = pool_client(&[a, b, c], 1, Some(2), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);

        a.set_behavior(StubBehavior::Silent).await;
        b.set_behavior(StubBehavior::Silent).await;
        let ping = rpc("server.ping", vec![]);
        let error = client.pool.route(ping, ms(3_000)).await.unwrap_err();
        assert!(error.contains(&a.addr()) && error.contains(&b.addr()), "{error}");
        // Both failed pings closed their connections; the pool was not retried for it.
        assert_eq!(c.accepted(), 0);
        assert_eq!(maintained(&client), Vec::<usize>::new());
    });
}

#[test]
fn t38_6_4_8_a_directed_request_connects_a_server_outside_the_set_and_releases_it() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        b.set_result("blockchain.block.header", json!("00"));
        let client = pool_client(&[&a, &b], 1, Some(1), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        assert_eq!(b.accepted(), 0);

        let (addr, _) = client
            .pool
            .route_directed(rpc("blockchain.block.header", vec![json!(5)]), &b.addr())
            .await
            .unwrap();
        assert_eq!(addr.0, b.addr());
        assert_eq!(b.accepted(), 1);
        wait_until("the directed connection to be released", || !snap(&client, 1).connected).await;
        assert!(!snap(&client, 1).maintained);

        // The version negotiation never opens a connection.
        let version = rpc("server.version", vec![json!("x"), json!(["1.2", "1.4"])]);
        let error = client.pool.route_directed(version, &b.addr()).await.unwrap_err();
        assert!(error.contains(&b.addr()) && error.contains(TICKER), "{error}");
        assert_eq!(b.accepted(), 1);

        // A server outside the pool fails without a connection attempt.
        let error = client
            .pool
            .route_directed(rpc("blockchain.block.header", vec![json!(5)]), "127.0.0.1:9")
            .await
            .unwrap_err();
        assert!(error.contains("127.0.0.1:9") && error.contains(TICKER), "{error}");
        assert_eq!((a.accepted(), b.accepted()), (1, 1));
    });
}

#[test]
fn t38_6_4_9_a_subscription_is_placed_again_on_a_remaining_connection() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 1, Some(2), test_timings());
        start(&client);
        wait_until("both maintained", || maintained(&client) == vec![0, 1]).await;

        let script_hash = "5a11e2e1bd0ac1b0a6f1f3a1c0aa0001".to_owned();
        let (watcher_tx, mut watcher_rx) = futures_mpsc::unbounded();
        watch_scripthash(script_hash.clone(), watcher_tx);
        ElectrumClient(client.clone())
            .subscribe_scripthash(ElectrumOwner::new_unique(), script_hash.clone())
            .await
            .unwrap();
        assert_eq!(
            (
                a.requests(BLOCKCHAIN_SCRIPTHASH_SUB_ID),
                b.requests(BLOCKCHAIN_SCRIPTHASH_SUB_ID)
            ),
            (1, 0)
        );

        // The connection carrying the subscription ends.
        a.kill_connections();
        wait_until("the subscription placed on server B", || {
            b.requests(BLOCKCHAIN_SCRIPTHASH_SUB_ID) >= 1
        })
        .await;
        assert_eq!(
            b.last_request(BLOCKCHAIN_SCRIPTHASH_SUB_ID).unwrap()["params"],
            json!([script_hash])
        );

        // A later notification reaches the same watcher.
        b.notify(BLOCKCHAIN_SCRIPTHASH_SUB_ID, json!([script_hash, "status"]));
        let woken = common::executor::Timer::sleep(5.);
        let notified = futures::future::select(Box::pin(watcher_rx.next()), Box::pin(woken)).await;
        match notified {
            futures::future::Either::Left((Some(hash), _)) => assert_eq!(hash, script_hash),
            _ => panic!("the watcher was not woken"),
        }
        unwatch_scripthash(&script_hash);
    });
}

#[test]
fn t38_6_4_9_with_no_connection_left_the_subscription_waits_for_one() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&server], 1, None, test_timings());
        start(&client);
        wait_until("the server maintained", || maintained(&client) == vec![0]).await;

        let script_hash = "5a11e2e1bd0ac1b0a6f1f3a1c0aa0002".to_owned();
        ElectrumClient(client.clone())
            .subscribe_scripthash(ElectrumOwner::new_unique(), script_hash.clone())
            .await
            .unwrap();
        assert_eq!(server.requests(BLOCKCHAIN_SCRIPTHASH_SUB_ID), 1);

        // The only connection ends; the pass reconnects the server and the subscription follows.
        server.kill_connections();
        wait_until("the subscription placed again", || {
            server.requests(BLOCKCHAIN_SCRIPTHASH_SUB_ID) >= 2
        })
        .await;
        assert!(server.accepted() >= 2);
        unwatch_scripthash(&script_hash);
    });
}

#[test]
fn t38_6_4_10_the_failure_names_the_coin_and_every_server_tried() {
    block_on(async {
        let down = StubServer::start(StubBehavior::Down).await;
        let silent = StubServer::start(StubBehavior::Silent).await;
        let refusing = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let client = pool_client(&[&down, &silent, &refusing], 1, None, test_timings());
        client.pool.run_pass().await;

        let error = ask(&client, "blockchain.block.header").await.unwrap_err();
        assert!(error.contains(TICKER), "{error}");
        for server in [&down, &silent, &refusing] {
            let addr = server.addr();
            assert_eq!(error.matches(&format!("{addr}: ")).count(), 1, "{addr} in {error}");
        }
    });
}

#[test]
fn t38_6_4_11_every_server_gets_its_turn_within_the_call_budget() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        ];
        let timings = ElectrumPoolTimings {
            call_budget: ms(1_200),
            ..test_timings()
        };
        let client = pool_client(&[&servers[0], &servers[1], &servers[2], &servers[3]], 1, None, timings);
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1, 2, 3]);
        for server in &servers[..3] {
            server.set_behavior(StubBehavior::BlackHoleRequests).await;
        }

        let started = Instant::now();
        let answered = ask(&client, "blockchain.block.header").await.unwrap();
        assert_eq!(answered, servers[3].addr());
        assert!(started.elapsed() < ms(1_200), "{:?}", started.elapsed());
        for server in &servers[..3] {
            assert_eq!(server.requests("blockchain.block.header"), 1);
        }
    });
}

#[test]
fn t38_6_4_11_a_tight_budget_ends_the_call_and_names_both_servers() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 1, None, test_timings());
        client.pool.run_pass().await;
        a.set_behavior(StubBehavior::BlackHoleRequests).await;
        b.set_behavior(StubBehavior::BlackHoleRequests).await;

        let budget = ms(600);
        let started = Instant::now();
        let error = client
            .pool
            .route(rpc("blockchain.block.header", vec![]), budget)
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed < budget + ms(150), "{elapsed:?}");
        assert!(elapsed >= ms(300), "{elapsed:?}");
        assert!(
            error.contains(&a.addr()) && error.contains(&b.addr()) && error.contains(TICKER),
            "{error}"
        );
    });
}

#[test]
fn the_wallet_maintainers_case_dead_servers_first_and_a_live_one_last() {
    block_on(async {
        let dead = StubServer::start(StubBehavior::Down).await;
        let silent = StubServer::start(StubBehavior::Silent).await;
        let live = StubServer::start(StubBehavior::Answer).await;
        live.set_result("blockchain.headers.subscribe", json!({"height": 777, "hex": "00"}));
        let client = pool_client(&[&dead, &silent, &live], 1, Some(1), test_timings());

        // The activation probe finds the live server in the time of its own connection, without waiting
        // for the silent server, and the block-height query that follows is answered at once.
        let started = Instant::now();
        client.activation_probe().await.unwrap();
        assert_eq!(maintained(&client), vec![2]);
        start(&client);
        let height = ElectrumClient(client.clone()).get_block_count().compat().await.unwrap();
        assert_eq!(height, 777);
        assert!(started.elapsed() < ms(350), "{:?}", started.elapsed());
        assert_eq!(maintained(&client), vec![2]);
    });
}

/// Waits until the activation probe has ended: every server of the pool is either maintained, or has no
/// connection and has ended its attempt: it is removed, or it has a failure in a row (a failed attempt, a demotion or
/// a release, which no longer suspends: CRD ch.38, status note of 2026-12-14 before R38.6.4g).
async fn wait_for_probe_end(client: &ElectrumClientImpl) {
    // A connection joins the set as it is made, so "every server maintained or released" no longer tells the end.
    wait_until("the probe to end", || client.pool.probe_ended()).await;
    wait_until("the probe to end", || {
        client
            .pool_snapshot()
            .iter()
            .all(|server| server.maintained || (!server.connected && (server.removed || server.suspension_level > 0)))
    })
    .await;
}

/// Waits until the probe has released every connection it does not keep: each server is maintained or not connected.
/// Unlike [`wait_for_probe_end`] it does not need a released server to be suspended still, which suits tests with a
/// short suspension.
async fn wait_for_probe_released(client: &ElectrumClientImpl) {
    wait_until("the probe to end", || client.pool.probe_ended()).await;
    wait_until("the probe to release its connections", || {
        client
            .pool_snapshot()
            .iter()
            .all(|server| server.maintained || !server.connected)
    })
    .await;
}

/// T38.6.4.12-R: three servers, `max_connected` 1, the first two silent, the third live: the build returns
/// after the third server's establishment, well inside one round budget, and the third server is maintained.
#[test]
fn t38_6_4_12_r_the_probe_returns_after_the_live_servers_establishment() {
    block_on(async {
        let (a, b, c) = (
            StubServer::start(StubBehavior::Silent).await,
            StubServer::start(StubBehavior::Silent).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        // The silent servers' attempts last 4 s, so the build, which ends at the live server's establishment, ends
        // long before them on a host that is slow by a second or two, and the state shows it: their attempts are
        // still held when the build returns.
        let timings = ElectrumPoolTimings {
            establishment: ms(4_000),
            call_budget: ms(10_000),
            ..test_timings()
        };
        let round = super::electrum_pool::round_budget(
            timings.call_budget,
            3,
            timings.establishment + timings.request,
            &timings,
        );
        let client = pool_client(&[&a, &b, &c], 1, Some(1), timings);

        let started = Instant::now();
        client.activation_probe().await.unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < round, "{elapsed:?} against the round budget {round:?}");
        assert!(!client.pool.probe_ended(), "the build waited for the silent servers");
        assert!(snap(&client, 0).suspended_until.is_none() && snap(&client, 1).suspended_until.is_none());
        assert_eq!(maintained(&client), vec![2]);

        // The silent servers run out their establishment bound in the background and are suspended;
        // the set never exceeds the ceiling.
        wait_for_probe_end(&client).await;
        assert_eq!(maintained(&client), vec![2]);
        assert!(snap(&client, 0).suspended_until.is_some() && snap(&client, 1).suspended_until.is_some());
    });
}

/// T38.6.4.12-R: every server live, `max_connected` 1: after the probe exactly one server is maintained, the
/// highest-ranked of those that connected, and the others are released and suspended.
#[test]
fn t38_6_4_12_r_with_every_server_live_the_highest_ranked_stays() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        ];
        // The highest-ranked server connects last: the two others are not served until the test lets them go, the
        // lowest-ranked first. The bounds on an attempt are wide, so that the hold is not cut by a bound.
        let timings = ElectrumPoolTimings {
            establishment: ms(5_000),
            call_budget: ms(15_000),
            ..test_timings()
        };
        servers[0].hold_new_connections(true);
        servers[1].hold_new_connections(true);
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 1, Some(1), timings.clone());

        client.activation_probe().await.unwrap();
        assert_eq!(maintained(&client), vec![2]);
        servers[1].hold_new_connections(false);
        wait_until("the second server to replace the third", || {
            maintained(&client) == vec![1]
        })
        .await;
        servers[0].hold_new_connections(false);
        wait_for_probe_end(&client).await;
        assert_eq!(maintained(&client), vec![0]);
        for rank in [1, 2] {
            let state = snap(&client, rank);
            assert!(
                !state.maintained && !state.connected && !state.removed && state.suspended_until.is_some(),
                "{state:?}"
            );
        }
        assert!(snap(&client, 0).suspended_until.is_none());
        // A server that connected after the first success but did not outrank the member is released at once.
        servers[1].hold_new_connections(true);
        let client_two = pool_client(&[&servers[2], &servers[1]], 1, Some(1), timings);
        client_two.activation_probe().await.unwrap();
        assert_eq!(maintained(&client_two), vec![0]);
        servers[1].hold_new_connections(false);
        wait_for_probe_end(&client_two).await;
        assert_eq!(maintained(&client_two), vec![0]);
    });
}

/// T38.6.4.12-R: a server whose attempt failed is suspended, one that rejects the version range is left out (status note
/// of 2026-12-15 before R38.6.4g, item (d)).
#[test]
fn t38_6_4_12_r_failed_attempts_suspend_and_a_rejected_version_leaves_out() {
    block_on(async {
        let down = StubServer::start(StubBehavior::Down).await;
        let rejecting = StubServer::start(StubBehavior::BadVersion).await;
        let live = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&down, &rejecting, &live], 1, Some(1), test_timings());

        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        let down = snap(&client, 0);
        assert!(!down.removed && down.suspended_until.is_some(), "{down:?}");
        let rejecting = snap(&client, 1);
        assert!(!rejecting.removed && !rejecting.candidate, "{rejecting:?}");
        assert_eq!(maintained(&client), vec![2]);
    });
}

/// T38.6.4.12-R: with every server dead the build fails within the call budget, naming the coin and each
/// `host:port`.
#[test]
fn t38_6_4_12_r_with_every_server_dead_the_probe_fails_naming_each_server() {
    block_on(async {
        let (down, silent, refusing) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Silent).await,
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
        );
        let timings = test_timings();
        let budget = timings.call_budget;
        let client = pool_client(&[&down, &silent, &refusing], 1, Some(1), timings);

        let started = Instant::now();
        let error = client.activation_probe().await.unwrap_err();
        assert!(started.elapsed() < budget, "{:?}", started.elapsed());
        assert!(error.contains(TICKER), "{error}");
        for server in [&down, &silent, &refusing] {
            let addr = server.addr();
            assert_eq!(error.matches(&format!("{addr}: ")).count(), 1, "{addr} in {error}");
        }
        assert!(maintained(&client).is_empty());
    });
}

/// T38.6.4.12-R: the build never waits longer than the call budget, also when the establishment bound is longer.
#[test]
fn t38_6_4_12_r_the_probe_never_waits_longer_than_the_call_budget() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Silent).await,
            StubServer::start(StubBehavior::Silent).await,
        );
        let timings = ElectrumPoolTimings {
            establishment: ms(5_000),
            call_budget: ms(500),
            ..test_timings()
        };
        let client = pool_client(&[&a, &b], 1, None, timings);

        let started = Instant::now();
        let error = client.activation_probe().await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed >= ms(450) && elapsed < ms(800), "{elapsed:?}");
        assert!(
            error.contains(TICKER) && error.contains(&a.addr()) && error.contains(&b.addr()),
            "{error}"
        );
        // A connection that would be established after the call ended is released at once, not maintained.
        assert!(maintained(&client).is_empty());
    });
}

#[test]
fn a_json_rpc_error_answer_ends_the_request_and_closes_nothing() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::JsonRpcError).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 1, Some(2), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);

        let error = ElectrumClient(client.clone())
            .scripthash_get_balance("aabb")
            .compat()
            .await
            .unwrap_err();
        match &error.error {
            JsonRpcErrorType::Response(addr, answer) => {
                assert_eq!(addr.0, a.addr());
                assert_eq!(answer["message"], json!("stub error"));
            },
            other => panic!("expected the server's answer, got {other:?}"),
        }
        // The next server was not asked, and no connection was closed.
        assert_eq!(b.ordinary_requests(), 0);
        assert_eq!(maintained(&client), vec![0, 1]);
        assert_eq!((a.accepted(), b.accepted()), (1, 1));
    });
}

#[test]
fn the_requests_on_the_wire_are_the_same_as_before() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        server.set_result("blockchain.headers.subscribe", json!({"height": 5, "hex": "00"}));
        let client = pool_client(&[&server], 1, None, test_timings());
        client.pool.run_pass().await;

        let version = server.last_request("server.version").unwrap();
        assert_eq!(version["jsonrpc"], json!("2.0"));
        assert_eq!(version["params"], json!([CLIENT_NAME, ["1.2", "1.4"]]));
        client.pool.ping_maintained().await;
        let ping = server.last_request("server.ping").unwrap();
        assert_eq!(
            (ping["jsonrpc"].clone(), ping["params"].clone()),
            (json!("2.0"), json!([]))
        );
        assert_eq!(server.requests("server.version"), 1);
        ElectrumClient(client.clone()).get_block_count().compat().await.unwrap();
        let headers = server.last_request("blockchain.headers.subscribe").unwrap();
        assert_eq!(headers["params"], json!([]));
    });
}

/// Every field of a JSON-RPC response has a default, so the parser has to try the notification form first;
/// otherwise a notification is taken for an answer with an empty id and dropped (R38.6.5, R38.6.4h).
#[test]
fn a_subscription_notification_is_not_taken_for_a_response() {
    block_on(async {
        let hash = "5a11e2e1bd0ac1b0a6f1f3a1c0aa0099".to_owned();
        let (tx, mut rx) = futures_mpsc::unbounded();
        watch_scripthash(hash.clone(), tx);
        let pending: JsonRpcPendingRequestsShared = Arc::new(AsyncMutex::new(Default::default()));
        let notification =
            json!({"jsonrpc": "2.0", "method": BLOCKCHAIN_SCRIPTHASH_SUB_ID, "params": [hash, "status"]});
        super::electrum_rpc_client::electrum_process_json_for_test(notification, &pending).await;
        assert_eq!(rx.try_recv().ok(), Some(hash.clone()));
        unwatch_scripthash(&hash);

        // An answer still reaches the request waiting for it.
        let (answer_tx, answer_rx) = async_oneshot::channel();
        pending.lock().await.insert(JsonRpcId::Single("42".into()), answer_tx);
        let answer = json!({"jsonrpc": "2.0", "id": "42", "result": 7});
        super::electrum_rpc_client::electrum_process_json_for_test(answer, &pending).await;
        match answer_rx.await.unwrap() {
            JsonRpcResponseEnum::Single(single) => assert_eq!(single.result, json!(7)),
            JsonRpcResponseEnum::Batch(_) => panic!("a batch answer to a single request"),
        }
    });
}

/// R38.6.4e item 1: two attempts to establish the same server's connection do not both connect; the second waits.
#[test]
fn t38_6_4_6_two_concurrent_attempts_make_one_connection() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        server.set_accept_delay(ms(150));
        let client = pool_client(&[&server], 1, None, test_timings());
        let slot = client.pool.slots()[0].clone();

        let (first, second) = futures::join!(
            client.pool.ensure_connected(&slot, None, ConnectFor::Pass),
            client.pool.ensure_connected(&slot, None, ConnectFor::Pass)
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first.0.id(), second.0.id());
        // Exactly one of the two opened it.
        assert_ne!(first.1, second.1);
        assert_eq!(server.accepted(), 1);
        assert_eq!(server.requests("server.version"), 1);
    });
}

/// The establishment is a task of its own, so a caller polled by an executor with no Tokio reactor (a
/// plain `futures` executor, as some tests and callers use) still connects.
#[test]
fn a_request_polled_outside_the_tokio_runtime_still_connects() {
    let server = block_on(StubServer::start(StubBehavior::Answer));
    server.set_result("blockchain.headers.subscribe", json!({"height": 9, "hex": "00"}));
    let client = pool_client(&[&server], 1, None, test_timings());
    let height = futures::executor::block_on(ElectrumClient(client.clone()).get_block_count().compat()).unwrap();
    assert_eq!(height, 9);
}

/// A caller that stops waiting does not leave a half-built connection behind: the attempt finishes and the
/// connection it made is released with the call that asked for it.
#[test]
fn a_connection_made_after_the_call_ended_is_released() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        b.set_accept_delay(ms(250));
        b.set_result("blockchain.block.header", json!("00"));
        let client = pool_client(&[&a, &b], 1, Some(1), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);

        // A server answered, so the call ended while B was still being connected for it.
        a.set_result("blockchain.block.header", json!("00"));
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), a.addr());
        let slot = client.pool.slots()[1].clone();
        let opened = OpenedByCall::default();
        let attempt = client.pool.ensure_connected(&slot, Some(&opened), ConnectFor::Call);
        let abandoned = futures::future::select(Box::pin(attempt), Box::pin(Timer::sleep(0.05))).await;
        assert!(matches!(abandoned, futures::future::Either::Right(_)));
        client.pool.release_opened_for_test(&opened);

        // The release starts B's row with its first failure and does not suspend it (CRD ch.38, status note of
        // 2026-12-14 before R38.6.4g).
        wait_until("the late connection to be released", || {
            let state = snap(&client, 1);
            b.accepted() >= 1 && !state.connected && state.suspension_level == 1
        })
        .await;
        assert!(snap(&client, 1).suspended_until.is_none());
        assert!(!snap(&client, 1).maintained);
    });
}

/// The readiness probe before a swap starts (CRD ch.51 R100) releases the connection it opened to a server outside
/// the maintained set also when a shorter bound around it drops it first: while its ping goes unanswered, and when
/// the connection is established only after that bound.
#[test]
fn a_readiness_probe_dropped_by_an_outer_bound_releases_its_connection() {
    use common::custom_futures::FutureTimerExt;

    fn open_sessions(client: &ElectrumClientImpl) -> usize {
        client.pool_snapshot().iter().filter(|server| server.connected).count()
    }

    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 1, Some(1), test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        assert_eq!((open_sessions(&client), b.open_connections()), (1, 0));
        let b_addr = b.addr();

        // The connection is made and the ping is not answered before the bound around the probe ends it.
        b.set_reply_delay("server.ping", ms(10_000));
        let probe = Box::pin(client.pool.probe_server(&b_addr, Duration::from_secs(3)));
        assert!(probe.timeout_secs(0.3).await.is_err(), "the outer bound ends the probe");
        assert_eq!(b.accepted(), 1);
        wait_until("the connection of the dropped probe to be released", || {
            open_sessions(&client) == 1 && !snap(&client, 1).connected && b.open_connections() == 0
        })
        .await;

        // The connection is established only after the bound around the probe has ended it.
        b.set_reply_delay("server.ping", ms(0));
        b.set_accept_delay(ms(250));
        let probe = Box::pin(client.pool.probe_server(&b_addr, Duration::from_secs(3)));
        assert!(
            probe.timeout_secs(0.05).await.is_err(),
            "the outer bound ends the probe"
        );
        wait_until("the late connection of the dropped probe to be released", || {
            b.requests("server.version") >= 2 && !snap(&client, 1).connected && b.open_connections() == 0
        })
        .await;
        Timer::sleep(0.2).await;
        assert_eq!(b.accepted(), 2);
        assert_eq!((open_sessions(&client), b.open_connections()), (1, 0));
        assert!(!snap(&client, 1).maintained);
        assert_eq!(maintained(&client), vec![0]);
    });
}

#[test]
fn a_down_stub_keeps_its_port_reserved_and_refuses_connections() {
    block_on(async {
        let down = StubServer::start(StubBehavior::Down).await;
        let port = down.addr().rsplit(':').next().unwrap().parse::<u16>().unwrap();

        // Nobody else can take the port while the stub lives, and connecting to it is refused.
        let taken = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
        assert_eq!(taken.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
        let refused = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
        assert_eq!(refused.unwrap_err().kind(), std::io::ErrorKind::ConnectionRefused);

        // Switching to a live behavior listens on the same port.
        down.set_behavior(StubBehavior::Answer).await;
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok());

        // Switching back keeps the port closed to connections and unavailable to others.
        down.set_behavior(StubBehavior::Down).await;
        let refused = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
        assert_eq!(refused.unwrap_err().kind(), std::io::ErrorKind::ConnectionRefused);
        let taken = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
        assert_eq!(taken.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);

        // Dropping the stub frees the port.
        drop(down);
        assert!(tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_ok());
    });
}

// ---- T38.6.4.13-R: the server order drawn at activation ---------------------------------------------

/// The injected draw of these tests: rank 0 is the listed server 2, rank 1 the listed server 0, rank 2 the
/// listed server 1.
fn drawn() -> ServerOrder { ServerOrder::Fixed(vec![2, 0, 1]) }

fn three_servers(
    servers: &[StubServer; 3],
    max_connected: Option<usize>,
    order: ServerOrder,
) -> Arc<ElectrumClientImpl> {
    pool_client_ordered(
        servers.iter().map(|server| server.request()).collect(),
        1,
        max_connected,
        test_timings(),
        order,
    )
}

async fn three_answering() -> [StubServer; 3] {
    [
        StubServer::start(StubBehavior::Answer).await,
        StubServer::start(StubBehavior::Answer).await,
        StubServer::start(StubBehavior::Answer).await,
    ]
}

fn ranked_addrs(client: &ElectrumClientImpl) -> Vec<String> {
    client
        .pool_snapshot()
        .iter()
        .map(|server| server.addr.clone())
        .collect()
}

/// R38.6.4b-R item 1: the rank is the position in the drawn order; the maintained set and the routing follow it.
#[test]
fn t38_6_4_13_r_the_maintained_set_and_the_routing_follow_the_drawn_order() {
    block_on(async {
        let servers = three_answering().await;
        let client = three_servers(&servers, Some(2), drawn());
        assert_eq!(ranked_addrs(&client), vec![
            servers[2].addr(),
            servers[0].addr(),
            servers[1].addr()
        ]);

        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
        assert_eq!(snap(&client, 0).addr, servers[2].addr());
        assert_eq!(snap(&client, 1).addr, servers[0].addr());
        assert!(!snap(&client, 2).connected);
        assert_eq!(ask(&client, "server.ping").await.unwrap(), servers[2].addr());
    });
}

/// R38.6.4f: the retry visits the servers in the drawn order.
#[test]
fn t38_6_4_13_r_the_retry_visits_the_servers_in_the_drawn_order() {
    block_on(async {
        let servers = three_answering().await;
        let timings = ElectrumPoolTimings {
            call_budget: ms(1_200),
            ..test_timings()
        };
        let client = pool_client_ordered(
            servers.iter().map(|server| server.request()).collect(),
            1,
            None,
            timings,
            drawn(),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1, 2]);
        // Rank 0 (listed server 2) swallows the request: rank 1 (listed server 0) answers, rank 2 is not asked.
        servers[2].set_behavior(StubBehavior::BlackHoleRequests).await;
        assert_eq!(
            ask(&client, "blockchain.block.header").await.unwrap(),
            servers[0].addr()
        );
        assert_eq!(servers[2].requests("blockchain.block.header"), 1);
        assert_eq!(servers[0].requests("blockchain.block.header"), 1);
        assert_eq!(servers[1].requests("blockchain.block.header"), 0);
    });
}

/// R38.6.4c: a recovered server outranking the lowest-ranked member displaces it, by the drawn order.
#[test]
fn t38_6_4_13_r_displacement_follows_the_drawn_order() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Down).await,
        ];
        let client = three_servers(&servers, Some(1), drawn());
        start(&client);
        // Rank 0 (listed server 2) is down: rank 1 (listed server 0) is maintained.
        wait_until("rank 1 maintained", || maintained(&client) == vec![1]).await;

        servers[2].set_behavior(StubBehavior::Answer).await;
        wait_until("the suspension of rank 0 to lapse", || {
            snap(&client, 0).suspended_until.is_none()
        })
        .await;
        client.pool.trigger();
        wait_until("rank 0 displaces rank 1", || maintained(&client) == vec![0]).await;
        assert_eq!(snap(&client, 0).addr, servers[2].addr());
    });
}

/// R38.6.4k-R item 3: the probe keeps the highest-ranked server of those that connected, by the drawn order.
#[test]
fn t38_6_4_13_r_the_probe_keeps_the_highest_ranked_by_the_drawn_order() {
    block_on(async {
        let servers = three_answering().await;
        // Rank 0 (listed server 2) connects last, rank 1 (listed server 0) after rank 2 (listed server 1).
        servers[2].set_accept_delay(ms(120));
        servers[0].set_accept_delay(ms(60));
        let client = three_servers(&servers, Some(1), drawn());
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        assert_eq!(maintained(&client), vec![0]);
        assert_eq!(snap(&client, 0).addr, servers[2].addr());
    });
}

/// R38.6.4b-R item 3: with the switch at listed the listed order is the priority.
#[test]
fn t38_6_4_13_r_with_the_switch_at_listed_the_listed_order_is_kept() {
    block_on(async {
        let servers = three_answering().await;
        let client = three_servers(&servers, Some(2), ServerOrder::Listed);
        assert_eq!(ranked_addrs(&client), vec![
            servers[0].addr(),
            servers[1].addr(),
            servers[2].addr()
        ]);
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
        assert_eq!(ask(&client, "server.ping").await.unwrap(), servers[0].addr());
    });
}

/// R38.6.4b-R item 1 (default changed to `mixed` on 2026-11-14): an absent key is `mixed`, `random` and `listed`
/// are recognized, `mixed` and `measured` are recognized (R38.6.4l), anything else is `mixed` with one warning
/// naming the switch and the value.
#[test]
fn t38_6_4_13_r_the_switch_parses_as_stated() {
    let order_of = |conf: Json| parse_server_order(&conf);
    for conf in [json!({}), json!({ "electrum_server_order": null })] {
        let (order, warning) = order_of(conf.clone());
        assert!(matches!(order, ServerOrder::Mixed), "{conf}");
        assert_eq!(warning, None, "{conf}");
    }
    let (order, warning) = order_of(json!({ "electrum_server_order": "random" }));
    assert!(matches!(order, ServerOrder::Random));
    assert_eq!(warning, None);
    let (order, warning) = order_of(json!({ "electrum_server_order": "listed" }));
    assert!(matches!(order, ServerOrder::Listed));
    assert_eq!(warning, None);
    // The measured values are recognized (R38.6.4b-R item 3, T38.6.4l.1).
    let (order, warning) = order_of(json!({ "electrum_server_order": "mixed" }));
    assert!(matches!(order, ServerOrder::Mixed));
    assert_eq!(warning, None);
    let (order, warning) = order_of(json!({ "electrum_server_order": "measured" }));
    assert!(matches!(order, ServerOrder::Measured));
    assert_eq!(warning, None);

    for (value, shown) in [
        (json!("Mixed"), "Mixed"),
        (json!("Listed"), "Listed"),
        (json!(true), "true"),
        (json!(1), "1"),
    ] {
        let (order, warning) = order_of(json!({ "electrum_server_order": value }));
        assert!(matches!(order, ServerOrder::Mixed), "{value}");
        assert_eq!(
            warning.as_deref(),
            Some(format!("electrum_server_order \"{shown}\" is not recognized; using \"mixed\"").as_str()),
            "{value}"
        );
    }
}

/// R38.6.4b-R item 2: two activations draw independently, and a draw keeps every server exactly once.
#[test]
fn t38_6_4_13_r_two_draws_with_different_seeds_differ() {
    use rand::rngs::SmallRng;
    use rand::SeedableRng;
    let listed: Vec<usize> = (0..8).collect();
    let draw = |seed: u64| ServerOrder::shuffle_with(listed.clone(), &mut SmallRng::seed_from_u64(seed));
    let (first, second) = (draw(1), draw(2));
    assert_ne!(first, second);
    for order in [&first, &second] {
        let mut sorted = (*order).clone();
        sorted.sort_unstable();
        assert_eq!(sorted, listed);
    }
    // The same seed draws the same order: the draw is the only source of difference.
    assert_eq!(draw(1), first);

    // The shuffled pool holds every listed server once.
    block_on(async {
        let servers = three_answering().await;
        let client = three_servers(&servers, None, ServerOrder::Random);
        let mut ranked = ranked_addrs(&client);
        ranked.sort();
        let mut expected: Vec<String> = servers.iter().map(|server| server.addr()).collect();
        expected.sort();
        assert_eq!(ranked, expected);
    });
}

/// R38.6.4b-R: over many draws with the real random source each server comes first about equally often.
#[test]
fn t38_6_4_13_r_each_server_comes_first_about_equally_often() {
    let mut rng = common::small_rng();
    let mut first = [0usize; 3];
    for _ in 0..900 {
        first[ServerOrder::shuffle_with(vec![0usize, 1, 2], &mut rng)[0]] += 1;
    }
    for (server, count) in first.iter().enumerate() {
        assert!(
            (200..=400).contains(count),
            "server {server} came first {count} times of 900: {first:?}"
        );
    }
}

// ---- CRD ch.38 R38.6.4a: spreading read-only queries over the maintained sessions ------------------------------------

/// Three answering servers ranked in the listed order, all in the maintained set, with spreading as given.
async fn three_maintained(spread_reads: bool) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    let servers = three_answering().await;
    let client = pool_client_configured(
        servers.iter().map(|server| server.request()).collect(),
        1,
        None,
        test_timings(),
        ServerOrder::Listed,
        spread_reads,
    );
    client.pool.run_pass().await;
    assert_eq!(maintained(&client), vec![0, 1, 2]);
    (servers, client)
}

/// Routes `request` and returns the address of the server that answered.
async fn route_to(client: &ElectrumClientImpl, request: JsonRpcRequestEnum) -> Result<String, String> {
    let budget = client.pool.timings.call_budget;
    client.pool.route(request, budget).await.map(|(addr, _)| addr.0)
}

fn batch_of(methods: &[&str]) -> JsonRpcRequestEnum {
    JsonRpcRequestEnum::new_batch(methods.iter().map(|m| rpc_item(m, vec![json!("aa")])).collect())
}

/// How many request messages each server got that are not the connection's own traffic.
fn messages_per_server(servers: &[StubServer; 3]) -> Vec<usize> {
    servers.iter().map(|server| server.request_messages().len()).collect()
}

/// Every method this client sends that is a read-only query in the sense of R38.6.4a item 1 is on the list, and
/// nothing else is: a broadcast, every subscription but the one-shot tip read, the ping and the negotiation. The three
/// Qtum contract reads joined the list for Reloaded (D38.6.4Q.2 status note, item 3); before that
/// `blockchain.contract.call` was among the methods that are not on it.
#[test]
fn t38_6_4_14_the_read_only_methods_are_the_closed_list_of_the_chapter() {
    use super::electrum_pool::is_read_only;
    for method in [
        "blockchain.scripthash.get_balance",
        "blockchain.scripthash.listunspent",
        "blockchain.scripthash.get_history",
        "blockchain.block.header",
        "blockchain.block.headers",
        "blockchain.headers.subscribe",
        "blockchain.transaction.get",
        "blockchain.estimatefee",
        "blockchain.relayfee",
        "blockchain.contract.call",
        "blockchain.contract.event.get_history",
        "blochchain.transaction.get_receipt",
    ] {
        assert!(is_read_only(&rpc(method, vec![])), "{method}");
    }
    for method in [
        "blockchain.transaction.broadcast",
        "blockchain.scripthash.subscribe",
        "blockchain.contract.event.subscribe",
        "server.ping",
        "server.version",
        "blockchain.transaction.get_merkle",
        // The correctly spelled name is not the server's and is never sent (R38.6.4Q.8 item 3).
        "blockchain.transaction.get_receipt",
        "blockchain.token.get_info",
        "not.a.method",
    ] {
        assert!(!is_read_only(&rpc(method, vec![])), "{method}");
    }
    // A batch is read-only only if every element is.
    assert!(is_read_only(&batch_of(&[
        "blockchain.scripthash.get_balance",
        "blockchain.scripthash.listunspent"
    ])));
    assert!(!is_read_only(&batch_of(&[
        "blockchain.scripthash.get_balance",
        "blockchain.transaction.broadcast"
    ])));
    assert!(!is_read_only(&batch_of(&[])));
}

#[test]
fn t38_6_4_14_reads_go_round_the_maintained_sessions_in_turn() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        let mut answered = Vec::new();
        for _ in 0..7 {
            answered.push(ask(&client, "blockchain.block.header").await.unwrap());
        }
        let addr = |i: usize| servers[i].addr();
        assert_eq!(answered, vec![
            addr(0),
            addr(1),
            addr(2),
            addr(0),
            addr(1),
            addr(2),
            addr(0)
        ]);
        assert_eq!(messages_per_server(&servers), vec![3, 2, 2]);
    });
}

#[test]
fn t38_6_4_14_the_other_read_methods_spread_too() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        for method in [
            "blockchain.scripthash.get_balance",
            "blockchain.scripthash.listunspent",
            "blockchain.scripthash.get_history",
            "blockchain.headers.subscribe",
            "blockchain.transaction.get",
            "blockchain.estimatefee",
        ] {
            let answered = ask(&client, method).await.unwrap();
            let turn = (0..3).find(|i| servers[*i].addr() == answered).unwrap();
            assert_eq!(servers[turn].requests(method), 1, "{method}");
        }
        // Six reads over three sessions: two each.
        assert_eq!(messages_per_server(&servers), vec![2, 2, 2]);
    });
}

const CONTRACT_CALL: &str = "blockchain.contract.call";
const CONTRACT_HISTORY: &str = "blockchain.contract.event.get_history";
const CONTRACT_RECEIPT: &str = "blochchain.transaction.get_receipt";
const CONTRACT_READS: [&str; 3] = [CONTRACT_CALL, CONTRACT_HISTORY, CONTRACT_RECEIPT];

/// D38.6.4Q.2 status note, item 3: the three contract reads take turns among the maintained sessions like the other
/// read-only queries (they were routed by priority before).
#[test]
fn t38_6_4q_2_the_contract_reads_spread_over_the_maintained_sessions_in_turn() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        let mut answered = Vec::new();
        for method in CONTRACT_READS.iter().chain(CONTRACT_READS.iter()) {
            answered.push(ask(&client, method).await.unwrap());
        }
        let addr = |i: usize| servers[i].addr();
        assert_eq!(answered, vec![addr(0), addr(1), addr(2), addr(0), addr(1), addr(2)]);
    });
}

/// D38.6.4Q.2 status note, item 1: a JSON-RPC error answer to one of the three contract reads moves the request on to
/// the next session, and neither closes the session nor demotes the server.
#[test]
fn t38_6_4q_2_an_error_answer_to_a_contract_read_moves_on_and_closes_nothing() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for method in CONTRACT_READS {
            servers[0].set_error_object(method, json!({"code": -32603, "message": "internal error"}));
            let answered = ask(&client, method).await.unwrap();
            assert_eq!(answered, servers[1].addr(), "{method}");
            assert_eq!(
                servers[0].requests(method),
                1,
                "{method}: asked once, in the maintained pass"
            );
            assert_eq!(servers[1].requests(method), 1, "{method}");
            assert_eq!(servers[2].requests(method), 0, "{method}");
        }
        // The first server's session is still open and it is still maintained, in its rank.
        assert_eq!(servers[0].open_connections(), 1);
        assert_eq!(servers[0].accepted(), 1);
        assert_eq!(maintained(&client), vec![0, 1, 2]);
        // The error is not remembered: a server that recovers takes the next request.
        for method in CONTRACT_READS {
            servers[0].clear_error(method);
            assert_eq!(ask(&client, method).await.unwrap(), servers[0].addr(), "{method}");
        }
    });
}

/// The exact error object `{"code": 1, "message": "history too large"}` is final: it comes back at once and no other
/// server is asked. The same message with another code moves on.
#[test]
fn t38_6_4q_2_history_too_large_is_final_and_an_unreadable_answer_is_final() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(CONTRACT_HISTORY, json!({"code": 1, "message": "history too large"}));
        let budget = client.pool.timings.call_budget;
        let (addr, response) = client.pool.route(rpc(CONTRACT_HISTORY, vec![]), budget).await.unwrap();
        assert_eq!(addr.0, servers[0].addr());
        let JsonRpcResponseEnum::Single(single) = response else {
            panic!("a single answer")
        };
        assert_eq!(single.error, json!({"code": 1, "message": "history too large"}));
        assert_eq!(
            servers[1].requests(CONTRACT_HISTORY) + servers[2].requests(CONTRACT_HISTORY),
            0
        );

        servers[0].set_error_object(CONTRACT_HISTORY, json!({"code": -1, "message": "history too large"}));
        assert_eq!(ask(&client, CONTRACT_HISTORY).await.unwrap(), servers[1].addr());

        // An answer that cannot be read as the expected shape is not judged by the pool: it is the answer.
        servers[0].clear_error(CONTRACT_CALL);
        servers[0].set_result(CONTRACT_CALL, json!("not what the caller expects"));
        assert_eq!(ask(&client, CONTRACT_CALL).await.unwrap(), servers[0].addr());
        assert_eq!(servers[1].requests(CONTRACT_CALL), 0);
    });
}

/// The error object of ElectrumX 2.0.x, `{"code": 10001, "message": "history too large"}`, is final like the one with
/// the code 1: it comes back at once and no other server is asked. Another message with the code 10001 moves on.
#[test]
fn t38_6_4q_2_history_too_large_with_the_code_10001_is_final() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(CONTRACT_HISTORY, json!({"code": 10001, "message": "history too large"}));
        let budget = client.pool.timings.call_budget;
        let (addr, response) = client.pool.route(rpc(CONTRACT_HISTORY, vec![]), budget).await.unwrap();
        assert_eq!(addr.0, servers[0].addr());
        let JsonRpcResponseEnum::Single(single) = response else {
            panic!("a single answer")
        };
        assert_eq!(single.error, json!({"code": 10001, "message": "history too large"}));
        assert_eq!(
            servers[1].requests(CONTRACT_HISTORY) + servers[2].requests(CONTRACT_HISTORY),
            0
        );

        servers[0].set_error_object(CONTRACT_HISTORY, json!({"code": 10001, "message": "another message"}));
        assert_eq!(ask(&client, CONTRACT_HISTORY).await.unwrap(), servers[1].addr());
    });
}

/// The UTXO transaction history: a history request answered `history too large`, with the code 1 or with the code
/// 10001 of ElectrumX 2.0.x, stops the retrieval; the same message with another code, and another message with the
/// code 10001, are errors after which the request is repeated.
#[test]
fn the_utxo_history_request_stops_at_history_too_large_with_either_code() {
    use crate::utxo::utxo_common::request_tx_history;
    use crate::utxo::utxo_tests::{utxo_coin_fields_for_test, utxo_coin_from_fields};
    use crate::utxo::RequestTxHistoryResult;
    use mm2_core::mm_ctx::MmCtxBuilder;

    block_on(async {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let server = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&server], 1, None, test_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        let rpc_client = UtxoRpcClientEnum::Electrum(ElectrumClient(client.clone()));
        let coin = utxo_coin_from_fields(utxo_coin_fields_for_test(rpc_client, None, false));

        for code in [1, 10001] {
            server.set_error_object(GET_HISTORY, json!({"code": code, "message": "history too large"}));
            assert!(
                matches!(
                    request_tx_history(&coin, ctx.metrics.clone()).await,
                    RequestTxHistoryResult::HistoryTooLarge
                ),
                "the retrieval stops at history too large"
            );
        }
        for error in [
            json!({"code": 2, "message": "history too large"}),
            json!({"code": 10001, "message": "another message"}),
        ] {
            server.set_error_object(GET_HISTORY, error);
            assert!(
                matches!(
                    request_tx_history(&coin, ctx.metrics.clone()).await,
                    RequestTxHistoryResult::Retry { .. }
                ),
                "any other error answer is a retry"
            );
        }
        assert_eq!(server.requests(GET_HISTORY), 4);
    });
}

/// The contract-event history states of the usable servers: one never probed and one whose first probe runs are not
/// asked yet, one whose probe got an error failed, one that answered the read served it. A cancelled probe leaves the
/// record as it was, a failed server stays failed while a new probe of it runs, and a later answer moves it to served.
#[test]
fn the_contract_history_servers_are_served_failed_or_not_yet_asked() {
    block_on(async {
        let mut servers = Vec::new();
        for _ in 0..5 {
            let server = StubServer::start(StubBehavior::Answer).await;
            server.set_result(CONTRACT_HISTORY, json!([]));
            servers.push(server);
        }
        let refs: Vec<&StubServer> = servers.iter().collect();
        let client = pool_client(&refs, 1, None, test_timings());
        let pool = &client.pool;
        let addr = |i: usize| servers[i].addr();
        let none: Vec<(String, ProbeFailure)> = Vec::new();

        // Server 4 serves the read.
        pool.route_directed(rpc(CONTRACT_HISTORY, vec![]), &addr(4))
            .await
            .unwrap();
        // Server 1 is being probed; server 2's probe got an error; server 3's probe was cancelled; server 0 was never
        // probed.
        for i in 1..=3 {
            assert_eq!(
                pool.claim_contract_history_probes(now_float(), 0., 0., Some(&addr(i))),
                vec![addr(i)]
            );
        }
        pool.end_contract_history_probe(&addr(2), now_float(), ProbeEnd::Failed(ProbeFailure::NoAnswerInTime));
        pool.end_contract_history_probe(&addr(3), now_float(), ProbeEnd::Unmarked);
        assert_eq!(
            pool.contract_history_servers(),
            (vec![addr(4)], vec![(addr(2), ProbeFailure::NoAnswerInTime)], vec![
                addr(0),
                addr(1),
                addr(3)
            ])
        );

        // The failed server stays failed while a new probe of it runs, and its error leaves it failed.
        assert_eq!(
            pool.claim_contract_history_probes(now_float(), 0., 0., Some(&addr(2))),
            vec![addr(2)]
        );
        assert_eq!(
            pool.contract_history_servers(),
            (vec![addr(4)], vec![(addr(2), ProbeFailure::NoAnswerInTime)], vec![
                addr(0),
                addr(1),
                addr(3)
            ])
        );
        pool.end_contract_history_probe(&addr(2), now_float(), ProbeEnd::Failed(ProbeFailure::NoAnswerInTime));
        assert_eq!(
            pool.contract_history_servers(),
            (vec![addr(4)], vec![(addr(2), ProbeFailure::NoAnswerInTime)], vec![
                addr(0),
                addr(1),
                addr(3)
            ])
        );

        // A new probe of the failed server that gets the history moves it to served.
        assert_eq!(
            pool.claim_contract_history_probes(now_float(), 0., 0., Some(&addr(2))),
            vec![addr(2)]
        );
        assert_eq!(pool.contract_history_servers().1, vec![(
            addr(2),
            ProbeFailure::NoAnswerInTime
        )]);
        pool.route_directed(rpc(CONTRACT_HISTORY, vec![]), &addr(2))
            .await
            .unwrap();
        pool.end_contract_history_probe(&addr(2), now_float(), ProbeEnd::Unmarked);
        assert_eq!(
            pool.contract_history_servers(),
            (vec![addr(2), addr(4)], none, vec![addr(0), addr(1), addr(3)])
        );
    });
}

/// The gap before a server is probed again is the short one, or the long one when every try of its last failed series
/// was answered with an error; a served answer clears the long one, and a failed series of another kind replaces it.
#[test]
fn a_refused_server_is_probed_again_only_after_the_long_gap() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        server.set_result(CONTRACT_HISTORY, json!([]));
        let client = pool_client(&[&server], 1, None, test_timings());
        let pool = &client.pool;
        let addr = server.addr();
        let claim = |now: f64| pool.claim_contract_history_probes(now, 60., 3600., Some(&addr));

        // A series that failed without an answer: due again after the short gap, not before.
        assert_eq!(claim(0.), vec![addr.clone()]);
        pool.end_contract_history_probe(&addr, 10., ProbeEnd::Failed(ProbeFailure::NoAnswerInTime));
        assert!(claim(69.).is_empty());
        assert_eq!(claim(70.), vec![addr.clone()]);

        // A series answered with an error every time: due after the long gap only.
        pool.end_contract_history_probe(&addr, 100., ProbeEnd::Refused);
        assert!(claim(160.).is_empty());
        assert!(claim(3699.).is_empty());
        assert_eq!(claim(3700.), vec![addr.clone()]);

        // A later series of another kind (a mixed one) takes the short gap back.
        pool.end_contract_history_probe(&addr, 4000., ProbeEnd::Failed(ProbeFailure::NoAnswerInTime));
        assert!(claim(4059.).is_empty());
        assert_eq!(claim(4060.), vec![addr.clone()]);

        // A cancelled probe leaves the record, long gap included, as it was.
        pool.end_contract_history_probe(&addr, 5000., ProbeEnd::Refused);
        assert_eq!(claim(8600.), vec![addr.clone()]);
        pool.end_contract_history_probe(&addr, 8600., ProbeEnd::Unmarked);
        assert!(claim(8700.).is_empty());
        assert_eq!(claim(12200.), vec![addr.clone()]);
        pool.end_contract_history_probe(&addr, 12200., ProbeEnd::Unmarked);

        // A served answer of an ordinary request clears the failure and the long gap.
        pool.route_directed(rpc(CONTRACT_HISTORY, vec![]), &addr).await.unwrap();
        assert_eq!(
            pool.contract_history_servers(),
            (vec![addr.clone()], Vec::new(), Vec::new())
        );
        assert!(claim(100_000.).is_empty());
    });
}

/// A failed series records the kind of its last try; a refused one is an error answer; a served answer clears it; a
/// later series replaces it.
#[test]
fn the_kind_of_a_failed_probe_is_recorded_replaced_and_cleared() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        server.set_result(CONTRACT_HISTORY, json!([]));
        let client = pool_client(&[&server], 1, None, test_timings());
        let pool = &client.pool;
        let addr = server.addr();
        let kinds = [
            ProbeFailure::ErrorAnswer,
            ProbeFailure::NoAnswerInTime,
            ProbeFailure::ConnectionFailed,
            ProbeFailure::Unreadable,
        ];
        for kind in kinds {
            assert_eq!(
                pool.claim_contract_history_probes(now_float(), 0., 0., Some(&addr)),
                vec![addr.clone()]
            );
            pool.end_contract_history_probe(&addr, now_float(), ProbeEnd::Failed(kind));
            assert_eq!(pool.contract_history_servers().1, vec![(addr.clone(), kind)]);
        }
        pool.claim_contract_history_probes(now_float(), 0., 0., Some(&addr));
        pool.end_contract_history_probe(&addr, now_float(), ProbeEnd::Refused);
        assert_eq!(pool.contract_history_servers().1, vec![(
            addr.clone(),
            ProbeFailure::EveryErrorAnswer
        )]);
        pool.route_directed(rpc(CONTRACT_HISTORY, vec![]), &addr).await.unwrap();
        assert_eq!(
            pool.contract_history_servers(),
            (vec![addr.clone()], Vec::new(), Vec::new())
        );
    });
}

/// The INFO line of the probes is due at the first result and when a list changes, not when the lists are the same.
#[test]
fn the_contract_history_lists_are_logged_at_the_first_result_and_when_they_change() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&server], 1, None, test_timings());
        let pool = &client.pool;
        let lists_of = |served: &[&str], failed: &[&str], kind: ProbeFailure| {
            (
                served.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                failed.iter().map(|s| (s.to_string(), kind)).collect::<Vec<_>>(),
                Vec::<String>::new(),
            )
        };
        let lists = |served: &[&str], failed: &[&str]| lists_of(served, failed, ProbeFailure::NoAnswerInTime);
        assert!(pool.contract_history_lists_changed(&lists(&[], &[])));
        assert!(!pool.contract_history_lists_changed(&lists(&[], &[])));
        assert!(pool.contract_history_lists_changed(&lists(&["a"], &[])));
        assert!(!pool.contract_history_lists_changed(&lists(&["a"], &[])));
        assert!(pool.contract_history_lists_changed(&lists(&[], &["a"])));
        // The same host failed in the same way is the same lists; failed in another way, changed lists.
        assert!(!pool.contract_history_lists_changed(&lists(&[], &["a"])));
        assert!(pool.contract_history_lists_changed(&lists_of(&[], &["a"], ProbeFailure::ConnectionFailed)));
        assert!(!pool.contract_history_lists_changed(&lists_of(&[], &["a"], ProbeFailure::ConnectionFailed)));
    });
}

/// Every server answers an error: the request fails as R38.6.4i binds, naming each server and its error, every session
/// stays open, and each server is asked exactly once: a server that answered with an error is not asked again in the
/// retry (D38.6.4Q.2 status note, item 1). The failure text says that every server answered with an error answer.
#[test]
fn t38_6_4q_2_every_server_answering_an_error_fails_the_request_naming_each_server() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for (i, server) in servers.iter().enumerate() {
            server.set_error_object(
                CONTRACT_CALL,
                json!({"code": -32603, "message": format!("internal {i}")}),
            );
        }
        let error = ask(&client, CONTRACT_CALL).await.unwrap_err();
        for (i, server) in servers.iter().enumerate() {
            assert!(error.contains(&server.addr()), "{error}");
            assert!(error.contains(&format!("internal {i}")), "{error}");
            assert_eq!(server.requests(CONTRACT_CALL), 1, "server {i} is asked once");
        }
        let ticker = error.split(':').next().unwrap();
        assert!(
            super::electrum_pool::every_server_answered_an_error(ticker, &error),
            "{error}"
        );
        assert!(servers.iter().all(|server| server.open_connections() == 1));
        assert_eq!(maintained(&client), vec![0, 1, 2]);
    });
}

/// A server that fails by transport among the servers that answered with an error: the failure does not say that every
/// server answered with an error answer, and the servers that did are asked once.
#[test]
fn t38_6_4q_2_a_server_that_is_down_among_erroring_ones_makes_the_failure_a_transport_failure() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for server in [&servers[0], &servers[2]] {
            server.set_error_object(CONTRACT_CALL, json!({"code": -32603, "message": "internal error"}));
        }
        servers[1].set_behavior(StubBehavior::Down).await;
        wait_until("the second session to end", || maintained(&client) == vec![0, 2]).await;

        let error = ask(&client, CONTRACT_CALL).await.unwrap_err();
        let ticker = error.split(':').next().unwrap();
        assert!(
            !super::electrum_pool::every_server_answered_an_error(ticker, &error),
            "{error}"
        );
        assert!(error.contains(&servers[1].addr()), "{error}");
        assert_eq!(
            (servers[0].requests(CONTRACT_CALL), servers[2].requests(CONTRACT_CALL)),
            (1, 1)
        );
    });
}

/// A server's own error message may contain the headline text of the marker, even the whole prefix of a marked failure;
/// in a mixed failure (one server down) the check must still say `false`: only the pool's own headline, at the start of
/// the text and after the ticker, marks a failure.
#[test]
fn t38_6_4q_2_an_error_message_that_contains_the_marker_text_does_not_mark_a_mixed_failure() {
    use super::electrum_pool::{every_server_answered_an_error, EVERY_SERVER_ANSWERED_AN_ERROR};
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[2].set_behavior(StubBehavior::Down).await;
        wait_until("the third session to end", || maintained(&client) == vec![0, 1]).await;

        // First the headline alone in the message, then the whole marked prefix (ticker taken from a first failure).
        servers[0].set_error_object(
            CONTRACT_CALL,
            json!({"code": -32603, "message": EVERY_SERVER_ANSWERED_AN_ERROR}),
        );
        servers[1].set_error_object(
            CONTRACT_CALL,
            json!({"code": -32603, "message": EVERY_SERVER_ANSWERED_AN_ERROR}),
        );
        let error = ask(&client, CONTRACT_CALL).await.unwrap_err();
        let ticker = error.split(':').next().unwrap().to_owned();
        assert!(error.contains(EVERY_SERVER_ANSWERED_AN_ERROR), "{error}");
        assert!(!every_server_answered_an_error(&ticker, &error), "{error}");

        let spoof = format!("{ticker}: {EVERY_SERVER_ANSWERED_AN_ERROR} (3): x");
        for server in [&servers[0], &servers[1]] {
            server.set_error_object(CONTRACT_CALL, json!({"code": -32603, "message": spoof}));
        }
        let error = ask(&client, CONTRACT_CALL).await.unwrap_err();
        assert!(error.contains(&spoof), "{error}");
        assert!(!every_server_answered_an_error(&ticker, &error), "{error}");
    });
}

/// Every server is down: transport failures only, so not an all-error-answer failure.
#[test]
fn t38_6_4q_2_every_server_down_is_not_an_all_error_answer_failure() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for server in &servers {
            server.set_behavior(StubBehavior::Down).await;
        }
        let error = ask(&client, CONTRACT_CALL).await.unwrap_err();
        let ticker = error.split(':').next().unwrap();
        assert!(
            !super::electrum_pool::every_server_answered_an_error(ticker, &error),
            "{error}"
        );
    });
}

/// Every other method keeps its behavior: an error answer ends the request, nothing moves on. (The code is an ordinary
/// one: an "internal error" answer, code -32603, moves a read-only request on, see
/// `an_internal_error_answer_moves_a_read_only_request_on`.)
#[test]
fn t38_6_4q_2_an_error_answer_to_any_other_method_still_ends_the_request() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for method in ["blockchain.transaction.get", "blockchain.contract.event.subscribe"] {
            servers[0].set_error_object(method, ordinary_error());
            assert_eq!(ask(&client, method).await.unwrap(), servers[0].addr(), "{method}");
            assert_eq!(servers[1].requests(method) + servers[2].requests(method), 0, "{method}");
        }
    });
}

#[test]
fn t38_6_4_14_a_broadcast_a_subscription_and_a_ping_keep_the_priority_routing() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        let first = servers[0].addr();
        // A read first, so that the turn has moved on; the others must not follow it.
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), first);
        for _ in 0..3 {
            assert_eq!(ask(&client, "blockchain.transaction.broadcast").await.unwrap(), first);
            assert_eq!(
                route_to(&client, rpc("blockchain.scripthash.subscribe", vec![json!("aa")]))
                    .await
                    .unwrap(),
                first
            );
            assert_eq!(
                route_to(&client, rpc("blockchain.contract.event.subscribe", vec![]))
                    .await
                    .unwrap(),
                first
            );
        }
        assert_eq!(servers[0].requests("blockchain.transaction.broadcast"), 3);
        assert_eq!(servers[0].requests("blockchain.scripthash.subscribe"), 3);
        assert_eq!(servers[1].ordinary_requests() + servers[2].ordinary_requests(), 0);

        // The ping goes over every maintained session at once, as before.
        assert_eq!(ask(&client, "server.ping").await.unwrap(), first);
        assert!(servers.iter().all(|server| server.requests("server.ping") == 1));

        // Those did not move the turn: the next read is the second server's.
        assert_eq!(
            ask(&client, "blockchain.block.header").await.unwrap(),
            servers[1].addr()
        );
    });
}

#[test]
fn t38_6_4_14_a_batch_of_reads_spreads_and_a_batch_with_a_non_read_does_not() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        let reads = ["blockchain.scripthash.get_balance", "blockchain.scripthash.listunspent"];
        let mut answered = Vec::new();
        for _ in 0..3 {
            answered.push(route_to(&client, batch_of(&reads)).await.unwrap());
        }
        assert_eq!(answered, servers.iter().map(StubServer::addr).collect::<Vec<_>>());

        // A batch with one broadcast in it keeps the priority routing, three times over.
        let mixed = ["blockchain.scripthash.get_balance", "blockchain.transaction.broadcast"];
        for _ in 0..3 {
            assert_eq!(route_to(&client, batch_of(&mixed)).await.unwrap(), servers[0].addr());
        }
        assert_eq!(messages_per_server(&servers), vec![4, 1, 1]);
    });
}

#[test]
fn t38_6_4_14_a_read_whose_session_fails_falls_back_to_the_other_sessions() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        assert_eq!(
            ask(&client, "blockchain.block.header").await.unwrap(),
            servers[0].addr()
        );

        // The second session is next in turn and never answers: the read goes on to the third.
        servers[1].set_behavior(StubBehavior::BlackHoleRequests).await;
        let started = Instant::now();
        assert_eq!(
            ask(&client, "blockchain.block.header").await.unwrap(),
            servers[2].addr()
        );
        assert!(started.elapsed() < ms(3_000), "{:?}", started.elapsed());
        assert_eq!(servers[1].requests("blockchain.block.header"), 1);
        assert!(!snap(&client, 1).maintained, "the failed session is closed and demoted");
    });
    block_on(async {
        // The turn is the second session's, and the second and the third are dead: the read comes round to
        // the first, one attempt at a time, within the call budget (R38.6.4j keeps its arithmetic).
        let (servers, client) = three_maintained(true).await;
        assert_eq!(
            ask(&client, "blockchain.block.header").await.unwrap(),
            servers[0].addr()
        );
        servers[1].set_behavior(StubBehavior::BlackHoleRequests).await;
        servers[2].set_behavior(StubBehavior::BlackHoleRequests).await;
        let started = Instant::now();
        let answered = ask(&client, "blockchain.block.header").await.unwrap();
        assert_eq!(answered, servers[0].addr());
        assert!(
            started.elapsed() < client.pool.timings.call_budget,
            "{:?}",
            started.elapsed()
        );
        assert_eq!(servers[1].requests("blockchain.block.header"), 1);
        assert_eq!(servers[2].requests("blockchain.block.header"), 1);
    });
}

#[test]
fn t38_6_4_14_with_spreading_off_every_read_goes_to_the_first_ranked_server() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for _ in 0..6 {
            assert_eq!(
                ask(&client, "blockchain.block.header").await.unwrap(),
                servers[0].addr()
            );
        }
        assert_eq!(
            route_to(&client, batch_of(&["blockchain.scripthash.get_balance"]))
                .await
                .unwrap(),
            servers[0].addr()
        );
        assert_eq!(messages_per_server(&servers), vec![7, 0, 0]);
    });
}

#[test]
fn t38_6_4_14_a_directed_request_is_not_affected() {
    block_on(async {
        let (servers, client) = three_maintained(true).await;
        for _ in 0..3 {
            let (addr, _) = client
                .pool
                .route_directed(rpc("blockchain.block.header", vec![]), &servers[2].addr())
                .await
                .unwrap();
            assert_eq!(addr.0, servers[2].addr());
        }
        assert_eq!(messages_per_server(&servers), vec![0, 0, 3]);
        // Nor did it use the turn of the spread reads.
        assert_eq!(
            ask(&client, "blockchain.block.header").await.unwrap(),
            servers[0].addr()
        );
    });
}

#[test]
fn t38_6_4_14_the_switch_in_mm2_json_defaults_to_on_and_false_turns_it_off() {
    use super::electrum_pool::parse_spread_reads;
    assert_eq!(parse_spread_reads(&json!({})), (true, None));
    assert_eq!(
        parse_spread_reads(&json!({"electrum_spread_reads": true})),
        (true, None)
    );
    assert_eq!(
        parse_spread_reads(&json!({"electrum_spread_reads": false})),
        (false, None)
    );
    // Not a boolean: spreading stays on and one warning names the key.
    let (spread, warning) = parse_spread_reads(&json!({"electrum_spread_reads": "false"}));
    assert!(spread);
    assert!(warning.unwrap().contains("electrum_spread_reads"));
    // The pool option defaults to on.
    assert!(ElectrumPoolOptions::default().spread_reads);
}

// ---- CRD ch.38 R38.6.4a, amendment of 2026-11-15: the QTUM family's unspent lists are not spread -------------------

const LIST_UNSPENT: &str = "blockchain.scripthash.listunspent";

/// Three answering servers ranked by `order`, all maintained, spreading on and the unspent lists and broadcasts taking
/// the listed order or not as `listed_order_for_spends` says (`true` is the QTUM family's setting). The servers are
/// returned in the listed order. The tip checks are off.
async fn three_maintained_listing_ranked(
    listed_order_for_spends: bool,
    order: ServerOrder,
) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    let servers = three_answering().await;
    let refs: Vec<&StubServer> = servers.iter().collect();
    let client = checked_pool(
        &refs,
        PoolSetup {
            listed_order_for_spends,
            order,
            tip_checks: false,
            ..PoolSetup::new("QGUARD")
        },
        roomy(),
        script_draw(&[], 0.5),
    );
    client.pool.run_pass().await;
    assert_eq!(maintained(&client), vec![0, 1, 2]);
    (servers, client)
}

/// [`three_maintained_listing_ranked`] with the listed order as the rank.
async fn three_maintained_listing(listed_order_for_spends: bool) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    three_maintained_listing_ranked(listed_order_for_spends, ServerOrder::Listed).await
}

/// T38.6.4a.10 (1): with the guard on, unspent lists in a row all start at the first-ranked session and do not move
/// the turn: the other reads still take turns, and the first of them after the lists is the first session's.
#[test]
fn t38_6_4a_10_guarded_unspent_lists_start_at_the_first_session_and_do_not_move_the_turn() {
    block_on(async {
        let (servers, client) = three_maintained_listing(true).await;
        for _ in 0..6 {
            assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), servers[0].addr());
        }
        assert_eq!(servers[0].requests(LIST_UNSPENT), 6);
        // The turn is untouched: balance reads start at the first session, then the second and the third.
        let mut answered = Vec::new();
        for _ in 0..4 {
            answered.push(ask(&client, "blockchain.scripthash.get_balance").await.unwrap());
        }
        let addr = |i: usize| servers[i].addr();
        assert_eq!(answered, vec![addr(0), addr(1), addr(2), addr(0)]);
        // Lists between the reads neither take a turn nor give one.
        assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), addr(0));
        assert_eq!(
            ask(&client, "blockchain.scripthash.get_balance").await.unwrap(),
            addr(1)
        );
        assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), addr(0));
        assert_eq!(
            ask(&client, "blockchain.scripthash.get_balance").await.unwrap(),
            addr(2)
        );
        // The other read methods of the closed list still spread.
        assert_eq!(ask(&client, "blockchain.block.header").await.unwrap(), addr(0));
        assert_eq!(ask(&client, "blockchain.transaction.get").await.unwrap(), addr(1));
    });
}

/// T38.6.4a.10 (2): with the guard on, a batch that carries an unspent list keeps the priority order, whatever else
/// is in it; a batch of other reads spreads; the batch does not move the turn.
#[test]
fn t38_6_4a_10_a_guarded_batch_with_an_unspent_list_keeps_the_priority_order() {
    block_on(async {
        let (servers, client) = three_maintained_listing(true).await;
        let with_list = ["blockchain.scripthash.get_balance", LIST_UNSPENT];
        for _ in 0..4 {
            assert_eq!(
                route_to(&client, batch_of(&with_list)).await.unwrap(),
                servers[0].addr()
            );
        }
        assert_eq!(
            route_to(&client, batch_of(&[LIST_UNSPENT])).await.unwrap(),
            servers[0].addr()
        );
        // A batch of reads that carries no list spreads, from the untouched turn.
        let others = ["blockchain.scripthash.get_balance", "blockchain.scripthash.get_history"];
        let mut answered = Vec::new();
        for _ in 0..3 {
            answered.push(route_to(&client, batch_of(&others)).await.unwrap());
        }
        assert_eq!(answered, servers.iter().map(StubServer::addr).collect::<Vec<_>>());
    });
}

/// T38.6.4a.10 (3): with the guard on and an out-of-date session ranked first, the list starts at the first
/// up-to-date session and the out-of-date one comes last (R38.6.4o item 5): it answers only when the others fail.
/// The other reads still take turns over the up-to-date sessions.
#[test]
fn t38_6_4a_10_a_guarded_unspent_list_skips_an_out_of_date_session_and_keeps_it_as_the_last_resort() {
    block_on(async {
        const H: u64 = 2_000;
        let (stale, good_a, good_b) = (stub_at(5, H - 1_000).await, stub_at(5, H).await, stub_at(5, H).await);
        let client = checked_pool(
            &[&stale, &good_a, &good_b],
            PoolSetup {
                listed_order_for_spends: true,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("QGUARDOOD")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&stale, &good_a, &good_b]).await;
        assert_eq!(view_of(&client, &stale).out_of_date, Some("behind"));
        for _ in 0..5 {
            assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), good_a.addr());
        }
        assert_eq!(stale.requests(LIST_UNSPENT), 0);
        // The other reads spread over the two up-to-date sessions, the stale one taking none.
        let answered = answered_by(&client, 6).await;
        assert!(
            answered.contains(&good_a.addr()) && answered.contains(&good_b.addr()),
            "{answered:?}"
        );
        assert!(answered.iter().all(|addr| *addr != stale.addr()), "{answered:?}");
        // The up-to-date sessions failing, the stale one is the last resort for the list.
        good_a.set_behavior(StubBehavior::Down).await;
        good_b.set_behavior(StubBehavior::Down).await;
        assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), stale.addr());
    });
}

/// T38.6.4a.10 (4): with the guard off (the default, every coin but the QTUM family), unspent lists take turns; the
/// existing `t38_6_4_14_the_other_read_methods_spread_too` covers it too, and this pins it with the option named.
#[test]
fn t38_6_4a_10_unguarded_unspent_lists_take_turns() {
    assert!(!ElectrumPoolOptions::default().listed_order_for_spends);
    block_on(async {
        let (servers, client) = three_maintained_listing(false).await;
        let mut answered = Vec::new();
        for _ in 0..4 {
            answered.push(ask(&client, LIST_UNSPENT).await.unwrap());
        }
        let addr = |i: usize| servers[i].addr();
        assert_eq!(answered, vec![addr(0), addr(1), addr(2), addr(0)]);
        let mut batches = Vec::new();
        for _ in 0..3 {
            batches.push(route_to(&client, batch_of(&[LIST_UNSPENT])).await.unwrap());
        }
        assert_eq!(batches, vec![addr(1), addr(2), addr(0)]);
    });
}

/// T38.6.4a.10 (5): the coins-file `protocol.type` decides: `QTUM` and `QRC20` turn the listed order for unspent lists
/// and broadcasts on, every other coin keeps its routing.
#[test]
fn t38_6_4a_10_the_coins_file_protocol_type_decides_the_guard() {
    use super::electrum_pool::electrum_listed_order_for_spends;
    assert!(electrum_listed_order_for_spends(
        &json!({"coin": "QTUM", "protocol": {"type": "QTUM"}})
    ));
    assert!(electrum_listed_order_for_spends(&json!({
        "coin": "QTUM-USDT",
        "protocol": {"type": "QRC20", "protocol_data": {"platform": "QTUM", "contract_address": "0x00"}}
    })));
    assert!(!electrum_listed_order_for_spends(
        &json!({"coin": "RIN", "protocol": {"type": "UTXO"}})
    ));
    assert!(!electrum_listed_order_for_spends(&json!({"coin": "RIN"})));
    assert!(!electrum_listed_order_for_spends(
        &json!({"coin": "BCH", "protocol": {"type": "BCH"}})
    ));
    assert!(!electrum_listed_order_for_spends(
        &json!({"coin": "ETH", "protocol": {"type": "ETH"}})
    ));
    // The type is read as written: a lower-case spelling is not the QTUM family's.
    assert!(!electrum_listed_order_for_spends(
        &json!({"protocol": {"type": "qtum"}})
    ));
}

/// T38.6.4a.10 (5, wiring): the builder that every Electrum coin activation goes through sets the option from the coin's
/// `protocol.type`: a QTUM and a QRC20 instance start their unspent lists at the first session every time, an ordinary
/// UTXO instance spreads them over the sessions in turn.
#[test]
fn t38_6_4a_10_the_builder_sets_the_guard_from_the_coin_conf() {
    use crate::utxo::utxo_builder::build_electrum_client;
    use crate::utxo::ElectrumBuilderArgs;
    use mm2_core::mm_ctx::MmCtxBuilder;
    block_on(async {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let confs = [
            (json!({"coin": "QTUM", "protocol": {"type": "QTUM"}}), false),
            (
                json!({"coin": "QTUM-USDT", "protocol": {"type": "QRC20", "protocol_data": {"platform": "QTUM"}}}),
                false,
            ),
            (json!({"coin": "RIN", "protocol": {"type": "UTXO"}}), true),
            (json!({"coin": "RIN2"}), true),
        ];
        for (conf, spread) in confs {
            let servers = [good_stub().await, good_stub().await];
            let args = ElectrumBuilderArgs {
                spawn_ping: false,
                negotiate_version: true,
                collect_metrics: false,
            };
            let requests = servers.iter().map(StubServer::request).collect();
            let client = build_electrum_client(
                &ctx,
                conf["coin"].as_str().unwrap(),
                &conf,
                args,
                requests,
                Some(2),
                None,
            )
            .await
            .unwrap();
            let mut answered = Vec::new();
            for _ in 0..4 {
                answered.push(ask(&client.0, LIST_UNSPENT).await.unwrap());
            }
            let distinct: std::collections::HashSet<&String> = answered.iter().collect();
            assert_eq!(distinct.len() > 1, spread, "{conf}: {answered:?}");
        }
    });
}

const BROADCAST: &str = "blockchain.transaction.broadcast";

/// T38.6.4a.10 (6): a QTUM-family pool whose rank (2, 0, 1) differs from the list order starts every unspent list (alone
/// or in a batch) and every broadcast at the first listed session, and does not move the turn; the other reads keep
/// taking turns over the ranked sessions.
#[test]
fn t38_6_4a_10_a_listed_order_pool_starts_listings_and_broadcasts_at_the_first_listed_session() {
    block_on(async {
        let (servers, client) = three_maintained_listing_ranked(true, drawn()).await;
        // Rank 0 is the listed server 2: the pool's priority differs from the list.
        assert_eq!(ranked_addrs(&client)[0], servers[2].addr());
        let first = servers[0].addr();
        for _ in 0..3 {
            assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), first);
            assert_eq!(ask(&client, BROADCAST).await.unwrap(), first);
            assert_eq!(
                route_to(&client, batch_of(&["blockchain.scripthash.get_balance", LIST_UNSPENT]))
                    .await
                    .unwrap(),
                first
            );
        }
        assert_eq!(servers[0].requests(LIST_UNSPENT), 6);
        assert_eq!(servers[0].requests(BROADCAST), 3);
        assert_eq!(servers[2].requests(LIST_UNSPENT) + servers[2].requests(BROADCAST), 0);
        // The turn is untouched; the other reads start at the first-ranked session (listed 2) and take turns.
        let mut answered = Vec::new();
        for _ in 0..3 {
            answered.push(ask(&client, "blockchain.scripthash.get_balance").await.unwrap());
        }
        assert_eq!(answered, vec![servers[2].addr(), servers[0].addr(), servers[1].addr()]);
    });
}

/// T38.6.4a.10 (7): the same pool with the first listed session out of date: listings and broadcasts start at the first
/// up-to-date session in the list order and the out-of-date one is the last resort (R38.6.4o item 5).
#[test]
fn t38_6_4a_10_a_listed_order_pool_with_the_first_listed_session_out_of_date_starts_at_the_next_listed_one() {
    block_on(async {
        const H: u64 = 2_000;
        let (stale, good_a, good_b) = (stub_at(5, H - 1_000).await, stub_at(5, H).await, stub_at(5, H).await);
        // Rank 0 is the listed server 2 (`good_b`), rank 1 the stale listed server 0, rank 2 `good_a`.
        let client = checked_pool(
            &[&stale, &good_a, &good_b],
            PoolSetup {
                listed_order_for_spends: true,
                order: drawn(),
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("QGUARDLIST")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&stale, &good_a, &good_b]).await;
        assert_eq!(view_of(&client, &stale).out_of_date, Some("behind"));
        for _ in 0..3 {
            assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), good_a.addr());
            assert_eq!(ask(&client, BROADCAST).await.unwrap(), good_a.addr());
        }
        assert_eq!(stale.requests(LIST_UNSPENT) + stale.requests(BROADCAST), 0);
        // The first listed up-to-date session failing, the second listed one answers; the stale one is last.
        good_a.set_behavior(StubBehavior::Down).await;
        assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), good_b.addr());
        assert_eq!(ask(&client, BROADCAST).await.unwrap(), good_b.addr());
        good_b.set_behavior(StubBehavior::Down).await;
        assert_eq!(ask(&client, LIST_UNSPENT).await.unwrap(), stale.addr());
        assert_eq!(ask(&client, BROADCAST).await.unwrap(), stale.addr());
    });
}

/// T38.6.4a.10 (8): two QTUM-family pools over the same servers with different ranks (stand-ins for QTUM and a token):
/// the first session a listing tries in one is the first session a broadcast tries in the other.
#[test]
fn t38_6_4a_10_two_listed_order_pools_with_different_ranks_start_a_listing_and_a_broadcast_at_the_same_server() {
    block_on(async {
        let servers = three_answering().await;
        let refs: Vec<&StubServer> = servers.iter().collect();
        let pool = |ticker: &'static str, order: ServerOrder| {
            checked_pool(
                &refs,
                PoolSetup {
                    listed_order_for_spends: true,
                    order,
                    tip_checks: false,
                    ..PoolSetup::new(ticker)
                },
                test_timings(),
                script_draw(&[], 0.5),
            )
        };
        let platform = pool("QTUMP", ServerOrder::Fixed(vec![2, 0, 1]));
        let token = pool("QTOKEN", ServerOrder::Fixed(vec![1, 2, 0]));
        platform.pool.run_pass().await;
        token.pool.run_pass().await;
        assert_ne!(ranked_addrs(&platform), ranked_addrs(&token));
        let sent = ask(&token, BROADCAST).await.unwrap();
        assert_eq!(ask(&platform, LIST_UNSPENT).await.unwrap(), sent);
        let sent = ask(&platform, BROADCAST).await.unwrap();
        assert_eq!(ask(&token, LIST_UNSPENT).await.unwrap(), sent);
        assert_eq!(sent, servers[0].addr());
    });
}

/// T38.6.4a.10 (9): a coin outside the QTUM family whose rank differs from the list order keeps its routing: a broadcast
/// goes to the first-ranked session and unspent lists take turns from it.
#[test]
fn t38_6_4a_10_a_pool_without_the_option_follows_its_rank_for_listings_and_broadcasts() {
    block_on(async {
        let (servers, client) = three_maintained_listing_ranked(false, drawn()).await;
        for _ in 0..3 {
            assert_eq!(ask(&client, BROADCAST).await.unwrap(), servers[2].addr());
        }
        let mut answered = Vec::new();
        for _ in 0..4 {
            answered.push(ask(&client, LIST_UNSPENT).await.unwrap());
        }
        let addr = |i: usize| servers[i].addr();
        assert_eq!(answered, vec![addr(2), addr(0), addr(1), addr(2)]);
    });
}

// ---- CRD ch.38 R38.6.4a items 6-8: reads over the near sessions ------------------------------------------------------

/// The factor the pool tests of the near sessions set, as the chapter's cases state it. It is set on purpose and is
/// not the default of the switch, which is the constant `NEAR_FACTOR_DEFAULT` (D38.6.4a.1).
const TEST_NEAR_FACTOR: f64 = 2.;
const READ: &str = "blockchain.block.header";
/// The delays are real wall-clock waits, wide enough that scheduling jitter on a loaded machine cannot move a
/// stub across the limit: the near stubs stay within a factor of two of each other with 50 ms to spare, the far
/// one is eight times the fast ones.
const FAST_MS: u64 = 50;
const SLOW_MS: u64 = 400;

fn near_timings() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        request: ms(2_000),
        call_budget: ms(10_000),
        ..lenient()
    }
}

/// Three answering stubs, listed in this order, whose reads and pings take `delays` (milliseconds); the pool ranks
/// them by `order`, spreads reads as `spread_reads` says with the near factor `factor` and the default offset, and
/// has all three maintained.
async fn near_pool(
    delays: [u64; 3],
    order: ServerOrder,
    spread_reads: bool,
    factor: f64,
    timings: ElectrumPoolTimings,
) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    near_pool_at(delays, order, spread_reads, factor, NEAR_OFFSET_DEFAULT_MS, timings).await
}

/// Like [`near_pool`], with the near offset `offset_ms` as well.
async fn near_pool_at(
    delays: [u64; 3],
    order: ServerOrder,
    spread_reads: bool,
    factor: f64,
    offset_ms: f64,
    timings: ElectrumPoolTimings,
) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    let servers = three_answering().await;
    for (server, delay) in servers.iter().zip(delays) {
        server.set_reply_delay(READ, ms(delay));
        server.set_reply_delay("server.ping", ms(delay));
    }
    let client = pool_client_spreading(
        servers.iter().map(|server| server.request()).collect(),
        1,
        None,
        timings,
        order,
        spread_reads,
        factor,
        offset_ms,
    );
    client.pool.run_pass().await;
    assert_eq!(maintained(&client).len(), 3);
    (servers, client)
}

/// One ping over every maintained session gives each its first sample, whatever the delays are.
async fn warm_up(servers: &[StubServer; 3], client: &ElectrumClientImpl) {
    client.pool.ping_maintained().await;
    for server in servers {
        assert_eq!(server.requests(READ), 0);
        assert_eq!(snap_of(client, server).samples, 1);
    }
}

/// T38.6.4a.2: with two fast stubs and a far one, each with a sample, 30 reads in a row are all answered by the two
/// fast ones, in turn.
#[test]
fn t38_6_4a_2_reads_avoid_a_far_session() {
    block_on(async {
        let (servers, client) = near_pool(
            [FAST_MS, FAST_MS, SLOW_MS],
            ServerOrder::Listed,
            true,
            TEST_NEAR_FACTOR,
            near_timings(),
        )
        .await;
        warm_up(&servers, &client).await;
        let mut answered = Vec::new();
        for _ in 0..30 {
            answered.push(ask(&client, READ).await.unwrap());
        }
        let count = |server: &StubServer| answered.iter().filter(|addr| **addr == server.addr()).count();
        assert_eq!(count(&servers[2]), 0, "{answered:?}");
        assert!((14..=16).contains(&count(&servers[0])), "{answered:?}");
        assert!((14..=16).contains(&count(&servers[1])), "{answered:?}");
        // The far one was not asked at all: the warm-up is a ping.
        assert_eq!(servers[2].requests(READ), 0);
        // The turn goes to the near sessions one after the other.
        assert!(answered.windows(2).all(|pair| pair[0] != pair[1]), "{answered:?}");
    });
}

/// T38.6.4a.8: with two maintained stubs, a fast one and a far one, each with a sample, the floor of two near
/// sessions keeps both in turn: 30 reads in a row are answered by both, 15 within one each.
#[test]
fn t38_6_4a_8_two_sessions_keep_both_in_turn() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        ];
        for (server, delay) in servers.iter().zip([FAST_MS, SLOW_MS]) {
            server.set_reply_delay(READ, ms(delay));
            server.set_reply_delay("server.ping", ms(delay));
        }
        let client = pool_client_spreading(
            servers.iter().map(|server| server.request()).collect(),
            1,
            None,
            near_timings(),
            ServerOrder::Listed,
            true,
            TEST_NEAR_FACTOR,
            NEAR_OFFSET_DEFAULT_MS,
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client).len(), 2);
        // One ping over both gives each its first sample, whatever the delays are.
        client.pool.ping_maintained().await;
        for server in &servers {
            assert_eq!(snap_of(&client, server).samples, 1);
        }
        let mut answered = Vec::new();
        for _ in 0..30 {
            answered.push(ask(&client, READ).await.unwrap());
        }
        let count = |server: &StubServer| answered.iter().filter(|addr| **addr == server.addr()).count();
        assert!((14..=16).contains(&count(&servers[0])), "{answered:?}");
        assert!((14..=16).contains(&count(&servers[1])), "{answered:?}");
        // The turn goes to the two sessions one after the other.
        assert!(answered.windows(2).all(|pair| pair[0] != pair[1]), "{answered:?}");
    });
}

/// T38.6.4a.3: a far session is still a fallback: with both near stubs failing the read, the far one answers it,
/// after the near ones were tried.
#[test]
fn t38_6_4a_3_a_far_session_is_still_a_fallback() {
    block_on(async {
        let (servers, client) = near_pool(
            [FAST_MS, FAST_MS, SLOW_MS],
            ServerOrder::Listed,
            true,
            TEST_NEAR_FACTOR,
            near_timings(),
        )
        .await;
        warm_up(&servers, &client).await;
        servers[0].set_behavior(StubBehavior::BlackHoleRequests).await;
        servers[1].set_behavior(StubBehavior::BlackHoleRequests).await;
        assert_eq!(ask(&client, READ).await.unwrap(), servers[2].addr());
        // Both near sessions were asked first (the failed ones are closed and demoted), the far one last.
        assert_eq!(servers[0].requests(READ), 1);
        assert_eq!(servers[1].requests(READ), 1);
        assert_eq!(servers[2].requests(READ), 1);
        assert!(!snap(&client, 0).maintained && !snap(&client, 1).maintained);
    });
}

/// T38.6.4a.4: a recovered session comes back: once the slow stub answers fast and the pings have moved its
/// smoothed latency within the limit, it answers reads again, and not before.
#[test]
fn t38_6_4a_4_a_recovered_session_comes_back() {
    block_on(async {
        let timings = ElectrumPoolTimings {
            ping_interval: ms(100),
            ..near_timings()
        };
        let (servers, client) = near_pool(
            [FAST_MS, FAST_MS, SLOW_MS],
            ServerOrder::Listed,
            true,
            TEST_NEAR_FACTOR,
            timings,
        )
        .await;
        warm_up(&servers, &client).await;
        for _ in 0..4 {
            assert_ne!(ask(&client, READ).await.unwrap(), servers[2].addr());
        }

        // The stub recovers. Its figure is still the old one, so the first read after that avoids it too.
        servers[2].set_reply_delay(READ, ms(FAST_MS));
        servers[2].set_reply_delay("server.ping", ms(FAST_MS));
        assert_ne!(ask(&client, READ).await.unwrap(), servers[2].addr());
        client.start_pool(true);

        let started = Instant::now();
        let mut avoided = 0;
        loop {
            let answer = ask(&client, READ).await.unwrap();
            if answer == servers[2].addr() {
                break;
            }
            avoided += 1;
            assert!(started.elapsed() < ms(20_000), "the recovered session never came back");
            Timer::sleep(0.06).await;
        }
        // It took several pings to move the average, so some reads went to the fast ones first (a small
        // allowance for the order the answers and the samples arrive in) ...
        assert!(avoided >= 3, "{avoided}");
        // ... and by the time it answered, its figure was within the limit.
        let figures: Vec<f64> = servers
            .iter()
            .map(|server| snap_of(&client, server).smoothed_ms.unwrap())
            .collect();
        let fastest = figures.iter().copied().fold(f64::INFINITY, f64::min);
        let limit = (TEST_NEAR_FACTOR * fastest).max(fastest + NEAR_OFFSET_DEFAULT_MS);
        assert!(figures[2] <= limit + 20., "{figures:?}");
    });
}

/// T38.6.4a.5: under `listed` and under `random`, requests and pings give each maintained session a smoothed
/// latency. The tip checks are off here (R38.6.4o item 11): with them on, a header request goes out on joining under
/// every order (R38.6.4o item 3), which is not a sample (T38.6.4l.1, T38.6.4o.3).
#[test]
fn t38_6_4a_5_samples_under_random_and_listed() {
    block_on(async {
        for order in [ServerOrder::Listed, ServerOrder::Random] {
            let (servers, client) = near_pool([5, 5, 5], order.clone(), true, TEST_NEAR_FACTOR, near_timings()).await;
            // Joining through the pass sent no header request and left no figure.
            for server in &servers {
                assert_eq!(server.requests(HEADERS), 0, "{order:?}");
                assert_eq!(snap_of(&client, server).samples, 0, "{order:?}");
                assert_eq!(snap_of(&client, server).smoothed_ms, None, "{order:?}");
            }
            // A ping over every maintained session gives each a first sample ...
            warm_up(&servers, &client).await;
            assert!(servers
                .iter()
                .all(|server| snap_of(&client, server).smoothed_ms.is_some()));
            // ... and another ping gives each another.
            client.pool.ping_maintained().await;
            for server in &servers {
                assert_eq!(snap_of(&client, server).samples, 2, "{order:?}");
                // The warm-up was a ping, and this is the second.
                assert_eq!(server.requests("server.ping"), 2, "{order:?}");
            }
            // Still no header request anywhere, no round, nothing judged.
            Timer::sleep(0.2).await;
            for server in &servers {
                assert_eq!(server.requests(HEADERS), 0, "{order:?}");
                assert!(
                    !methods_received(server).iter().any(|method| method == HEADERS),
                    "{order:?}"
                );
            }
            assert!(client.pool.remeasure_rounds().is_empty(), "{order:?}");
            assert!(client.pool_snapshot().iter().all(|state| !state.poor), "{order:?}");
        }

        // With the default `electrum_tip_checks` (true) exactly one header request goes out on joining, under both
        // orders (R38.6.4o item 3); its answer is the first sample (R38.6.4a item 7), and nothing is judged.
        for order in [ServerOrder::Listed, ServerOrder::Random] {
            let servers = [stub_at(5, 100).await, stub_at(5, 100).await, stub_at(5, 100).await];
            let client = checked_pool(
                &[&servers[0], &servers[1], &servers[2]],
                PoolSetup {
                    order: order.clone(),
                    ..PoolSetup::new(TICKER)
                },
                near_timings(),
                script_draw(&[], 0.5),
            );
            client.pool.run_pass().await;
            wait_until("the header requests", || {
                servers.iter().all(|server| server.requests(HEADERS) == 1)
            })
            .await;
            Timer::sleep(0.2).await;
            for server in &servers {
                assert_eq!(server.requests(HEADERS), 1, "{order:?}");
                assert_eq!(snap_of(&client, server).samples, 1, "{order:?}");
            }
            assert!(client.pool.remeasure_rounds().is_empty(), "{order:?}");
        }
    });
}

/// T38.6.4a.6: the values of `electrum_spread_near_factor`.
#[test]
fn t38_6_4a_6_the_near_factor_switch_parses_as_stated() {
    use super::electrum_measure::{near_sessions, NEAR_FACTOR_DEFAULT};
    use super::electrum_pool::parse_spread_near_factor;
    // Absent: the default, no warning.
    assert_eq!(parse_spread_near_factor(&json!({})), (NEAR_FACTOR_DEFAULT, None));
    assert_eq!(
        parse_spread_near_factor(&json!({"electrum_spread_reads": false})),
        (NEAR_FACTOR_DEFAULT, None)
    );
    // A non-negative number is used as it is.
    for (value, expected) in [
        (json!(0), 0.),
        (json!(0.0), 0.),
        (json!(0.5), 0.5),
        (json!(1), 1.),
        (json!(2), 2.),
        (json!(3.5), 3.5),
    ] {
        assert_eq!(
            parse_spread_near_factor(&json!({ "electrum_spread_near_factor": value })),
            (expected, None),
            "{value}"
        );
    }
    // `0` makes every maintained session near, and `0.5` means `1`.
    let figures = [Some(25.), Some(27.), Some(32.), Some(108.), Some(230.), Some(266.)];
    assert_eq!(near_sessions(&figures, 0., NEAR_OFFSET_DEFAULT_MS), vec![true; 6]);
    assert_eq!(
        near_sessions(&figures, 0.5, NEAR_OFFSET_DEFAULT_MS),
        near_sessions(&figures, 1., NEAR_OFFSET_DEFAULT_MS)
    );
    // Anything else: the default, with one warning that names the key and the value.
    for (value, shown) in [
        (json!("2"), "\"2\""),
        (json!("fast"), "\"fast\""),
        (json!(-1), "-1"),
        (json!(-0.5), "-0.5"),
        (json!(null), "null"),
        (json!(true), "true"),
        (json!([2]), "[2]"),
    ] {
        let (factor, warning) = parse_spread_near_factor(&json!({ "electrum_spread_near_factor": value }));
        assert_eq!(factor, NEAR_FACTOR_DEFAULT, "{value}");
        let warning = warning.unwrap_or_else(|| panic!("no warning for {value}"));
        assert!(warning.contains("electrum_spread_near_factor"), "{warning}");
        assert!(warning.contains(shown), "{warning}");
    }
    // The pool option defaults to the constant.
    assert_eq!(ElectrumPoolOptions::default().near_factor, NEAR_FACTOR_DEFAULT);
}

/// T38.6.4a.6: the values of `electrum_spread_near_offset_ms`.
#[test]
fn t38_6_4a_6_the_near_offset_switch_parses_as_stated() {
    use super::electrum_pool::parse_spread_near_offset_ms;
    // Absent: the default, no warning; the other switches do not count.
    assert_eq!(parse_spread_near_offset_ms(&json!({})), (NEAR_OFFSET_DEFAULT_MS, None));
    assert_eq!(
        parse_spread_near_offset_ms(&json!({"electrum_spread_near_factor": 3})),
        (NEAR_OFFSET_DEFAULT_MS, None)
    );
    // A non-negative number is used as it is: `0` leaves the factor to decide, `50` admits 50 ms.
    for (value, expected) in [
        (json!(0), 0.),
        (json!(0.0), 0.),
        (json!(50), 50.),
        (json!(12.5), 12.5),
        (json!(1000), 1000.),
    ] {
        assert_eq!(
            parse_spread_near_offset_ms(&json!({ "electrum_spread_near_offset_ms": value })),
            (expected, None),
            "{value}"
        );
    }
    // Anything else: the default, with one warning that names the key and the value.
    for (value, shown) in [
        (json!("50"), "\"50\""),
        (json!("fast"), "\"fast\""),
        (json!(-1), "-1"),
        (json!(-0.5), "-0.5"),
        (json!(null), "null"),
        (json!(true), "true"),
        (json!([50]), "[50]"),
        (json!({"ms": 50}), "{\"ms\":50}"),
    ] {
        let (offset, warning) = parse_spread_near_offset_ms(&json!({ "electrum_spread_near_offset_ms": value }));
        assert_eq!(offset, NEAR_OFFSET_DEFAULT_MS, "{value}");
        let warning = warning.unwrap_or_else(|| panic!("no warning for {value}"));
        assert!(warning.contains("electrum_spread_near_offset_ms"), "{warning}");
        assert!(warning.contains(shown), "{warning}");
    }
    // The pool option defaults to the constant.
    assert_eq!(ElectrumPoolOptions::default().near_offset_ms, NEAR_OFFSET_DEFAULT_MS);
}

/// T38.6.4a.6: the offset reaches the pool: with the factor at 2 and an offset wide enough, the far session
/// is near and takes its turn.
#[test]
fn t38_6_4a_6_a_wide_offset_gives_every_session_its_turn() {
    block_on(async {
        let (servers, client) = near_pool_at(
            [FAST_MS, FAST_MS, SLOW_MS],
            ServerOrder::Listed,
            true,
            TEST_NEAR_FACTOR,
            10_000.,
            near_timings(),
        )
        .await;
        warm_up(&servers, &client).await;
        for _ in 0..9 {
            ask(&client, READ).await.unwrap();
        }
        assert_eq!(
            servers.iter().map(|server| server.requests(READ)).collect::<Vec<_>>(),
            vec![3, 3, 3]
        );
    });
}

/// T38.6.4a.6: the factor reaches the pool: `0` makes the far session near, so it takes its turn.
#[test]
fn t38_6_4a_6_a_factor_of_zero_gives_every_session_its_turn() {
    block_on(async {
        let (servers, client) = near_pool(
            [FAST_MS, FAST_MS, SLOW_MS],
            ServerOrder::Listed,
            true,
            0.,
            near_timings(),
        )
        .await;
        for _ in 0..9 {
            ask(&client, READ).await.unwrap();
        }
        assert_eq!(
            servers.iter().map(|server| server.requests(READ)).collect::<Vec<_>>(),
            vec![3, 3, 3]
        );
    });
}

/// T38.6.4a.6: with `electrum_spread_reads` `false`, reads follow the priority order whatever the factor.
#[test]
fn t38_6_4a_6_with_spreading_off_the_factor_has_no_effect() {
    block_on(async {
        for factor in [0., TEST_NEAR_FACTOR] {
            let (servers, client) = near_pool(
                [FAST_MS, FAST_MS, SLOW_MS],
                ServerOrder::Listed,
                false,
                factor,
                near_timings(),
            )
            .await;
            for _ in 0..6 {
                assert_eq!(ask(&client, READ).await.unwrap(), servers[0].addr(), "factor {factor}");
            }
            assert_eq!(servers[1].ordinary_requests() + servers[2].ordinary_requests(), 0);
        }
    });
}

/// T38.6.4a.7: writes keep their routing: with the far stub first in priority, a broadcast and the subscriptions go
/// to it, while the reads avoid it.
#[test]
fn t38_6_4a_7_writes_keep_their_routing() {
    block_on(async {
        let (servers, client) = near_pool(
            [SLOW_MS, FAST_MS, FAST_MS],
            ServerOrder::Listed,
            true,
            TEST_NEAR_FACTOR,
            near_timings(),
        )
        .await;
        warm_up(&servers, &client).await;
        // Every ordinary request is a sample (R38.6.4a item 7), the writes included: the far stub is as slow
        // for them as for the reads, so they do not bring it near.
        for method in [
            "blockchain.transaction.broadcast",
            "blockchain.scripthash.subscribe",
            "blockchain.contract.event.subscribe",
        ] {
            servers[0].set_reply_delay(method, ms(SLOW_MS));
        }
        let first = servers[0].addr();
        for _ in 0..3 {
            assert_eq!(ask(&client, "blockchain.transaction.broadcast").await.unwrap(), first);
        }
        assert_eq!(
            route_to(&client, rpc("blockchain.scripthash.subscribe", vec![json!("aa")]))
                .await
                .unwrap(),
            first
        );
        assert_eq!(
            route_to(&client, rpc("blockchain.contract.event.subscribe", vec![]))
                .await
                .unwrap(),
            first
        );
        assert_eq!(servers[0].requests("blockchain.transaction.broadcast"), 3);
        assert_eq!(servers[0].requests("blockchain.scripthash.subscribe"), 1);
        assert_eq!(servers[1].ordinary_requests() + servers[2].ordinary_requests(), 0);
        // The reads still avoid it.
        for _ in 0..6 {
            assert_ne!(ask(&client, READ).await.unwrap(), first);
        }
        assert_eq!(servers[0].requests(READ), 0);
    });
}

// ---- CRD ch.38 R38.6.4l: the measured server order ---------------------------------------------------------------

const HEADERS: &str = "blockchain.headers.subscribe";

/// A random source for the pool: first `numbers`, then `fallback` for ever. A draw of 0.99 leaves a shuffle as
/// it is, and a draw of 0 takes the first of the places left.
fn script_draw(numbers: &[f64], fallback: f64) -> impl FnMut() -> f64 + Send + 'static {
    let mut numbers = numbers.to_vec().into_iter();
    move || numbers.next().unwrap_or(fallback)
}

/// The numbers that leave the first shuffle of `servers` servers in the listed order.
fn identity(servers: usize) -> Vec<f64> { vec![0.99; servers.saturating_sub(1)] }

/// A pool over `servers` with a measured (or other) `order`, whose random choices come from `draw`. The tip checks of
/// R38.6.4o are off, so that these tests stay about R38.6.4l as it was before them.
fn measured_pool(
    servers: &[&StubServer],
    max_connected: Option<usize>,
    order: ServerOrder,
    timings: ElectrumPoolTimings,
    block_interval: Option<Duration>,
    draw: impl FnMut() -> f64 + Send + 'static,
) -> Arc<ElectrumClientImpl> {
    checked_pool(
        servers,
        PoolSetup {
            max_connected,
            order,
            block_interval,
            spread_reads: false,
            tip_checks: false,
            ..PoolSetup::new(TICKER)
        },
        timings,
        draw,
    )
}

/// How a pool of the tests of R38.6.4l and R38.6.4o is set up.
struct PoolSetup {
    ticker: &'static str,
    max_connected: Option<usize>,
    order: ServerOrder,
    /// Whether read-only queries are spread (R38.6.4a item 5).
    spread_reads: bool,
    /// Whether unspent lists and broadcasts take the listed order (R38.6.4a, amendment of 2026-11-15); `true` is the
    /// QTUM family's.
    listed_order_for_spends: bool,
    near_factor: f64,
    block_interval: Option<Duration>,
    /// The `electrum_tip_checks` switch (R38.6.4o item 11).
    tip_checks: bool,
}

impl PoolSetup {
    /// The listed order, spreading over every maintained session, the tip checks on and no `avg_blocktime`.
    fn new(ticker: &'static str) -> PoolSetup {
        PoolSetup {
            ticker,
            max_connected: None,
            order: ServerOrder::Listed,
            spread_reads: true,
            listed_order_for_spends: false,
            near_factor: 0.,
            block_interval: None,
            tip_checks: true,
        }
    }
}

/// A pool over `servers` as `setup` says, whose random choices come from `draw`.
fn checked_pool(
    servers: &[&StubServer],
    setup: PoolSetup,
    timings: ElectrumPoolTimings,
    draw: impl FnMut() -> f64 + Send + 'static,
) -> Arc<ElectrumClientImpl> {
    let mut client = ElectrumClientImpl::new(setup.ticker.into(), vec![]);
    client.configure_pool(ElectrumPoolOptions {
        min_connected: 1,
        max_connected: setup.max_connected,
        client_name: Some(CLIENT_NAME.into()),
        timings,
        order: setup.order,
        spread_reads: setup.spread_reads,
        listed_order_for_spends: setup.listed_order_for_spends,
        near_factor: setup.near_factor,
        near_offset_ms: NEAR_OFFSET_DEFAULT_MS,
        block_interval: setup.block_interval,
        tip_checks: setup.tip_checks,
    });
    client.pool.set_draw_for_test(draw);
    let requests: Vec<ElectrumRpcRequest> = servers.iter().map(|server| server.request()).collect();
    let _ = client.add_servers(&requests);
    Arc::new(client)
}

/// Runs the activation probe of `client` to its end and starts the pool's background tasks.
async fn activate_and_start(client: &Arc<ElectrumClientImpl>) {
    client.activation_probe().await.unwrap();
    wait_for_probe_end(client).await;
    client.start_pool(false);
}

fn snap_of(client: &ElectrumClientImpl, server: &StubServer) -> ServerStateSnapshot {
    client
        .pool_snapshot()
        .into_iter()
        .find(|state| state.addr == server.addr())
        .expect("the server is in the pool")
}

fn rank_of(client: &ElectrumClientImpl) -> Vec<String> { ranked_addrs(client) }

/// The methods a stub received, in order, of every message.
fn methods_received(server: &StubServer) -> Vec<String> {
    server
        .messages()
        .iter()
        .flat_map(|message| match message {
            Json::Array(batch) => batch.clone(),
            single => vec![single.clone()],
        })
        .map(|request| request["method"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The test timings with a stale limit that never strikes: for the tests that are not about P1 of a lone
/// connection, whose stub never pushes a header.
fn quiet_timings() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        stale_floor: ms(60_000),
        stuck_floor: ms(60_000),
        ..test_timings()
    }
}

/// Timings for the tests whose latencies are real wall-clock delays: the bounds are wide enough that a loaded
/// machine cannot make a request time out, push a server over the latency limit or let a poor mark lapse early,
/// so the tests compare delays that differ by hundreds of milliseconds and cannot flip on scheduling jitter.
fn lenient() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        establishment: ms(5_000),
        request: ms(6_000),
        call_budget: ms(15_000),
        // The first suspension after a failure or a demotion. A release does not suspend; the retry gap of 1 s holds
        // after it (status note of 2026-12-14 before R38.6.4g, item (a)).
        holds: NodeHoldSettings {
            start: ms(2_000),
            cap: ms(8_000),
            slow_down: ms(6_000),
        },
        latency_floor: ms(10_000),
        poor_demotion: ms(4_000),
        ..quiet_timings()
    }
}

/// The test timings with the bounds on one attempt and one call widened, for the tests whose servers all answer at
/// once: the bounds only end a wait that would otherwise be for ever, so a host that is slow by seconds cannot make a
/// request run out of its bound and drop a session the test counts on. The tests of a server that does not answer
/// keep the short bounds.
fn roomy() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        establishment: ms(5_000),
        request: ms(6_000),
        call_budget: ms(15_000),
        ..test_timings()
    }
}

/// Runs `asks` requests of `method` at once and waits for all of them.
async fn ask_together(client: &ElectrumClientImpl, method: &str, asks: usize) {
    let answers = futures::future::join_all((0..asks).map(|_| ask(client, method))).await;
    for answer in answers {
        answer.unwrap();
    }
}

async fn stub_at(delay: u64, tip: u64) -> StubServer {
    let server = StubServer::start(StubBehavior::Answer).await;
    server.set_reply_delay(HEADERS, ms(delay));
    server.set_tip(tip);
    server
}

/// T38.6.4l.1: under `random` and `listed` no stub gets a header request as part of its probe attempt, each gets
/// exactly one after it joins the maintained set (R38.6.4o item 3), and no re-measure round and no trigger runs.
#[test]
fn t38_6_4l_1_random_and_listed_measure_nothing() {
    block_on(async {
        for order in [ServerOrder::Random, ServerOrder::Listed] {
            let servers = [stub_at(5, 100).await, stub_at(5, 100).await, stub_at(5, 100).await];
            let client = checked_pool(
                &[&servers[0], &servers[1], &servers[2]],
                PoolSetup {
                    order: order.clone(),
                    spread_reads: false,
                    ..PoolSetup::new(TICKER)
                },
                test_timings(),
                script_draw(&[], 0.5),
            );
            activate_and_start(&client).await;
            // The header request on joining is sent after the connection is maintained; the reads come after it.
            wait_until("the header request of each stub on joining", || {
                servers.iter().all(|server| server.requests(HEADERS) >= 1)
            })
            .await;
            // A slow request is a sample of the smoothed latency (R38.6.4a item 7), but nothing is judged by it
            // and a re-measure round does not run.
            servers[0].set_reply_delay("blockchain.block.header", ms(150));
            for _ in 0..6 {
                ask(&client, "blockchain.block.header").await.unwrap();
            }
            client.pool.run_remeasure_round().await;
            Timer::sleep(0.2).await;
            // The one header request of each stub is the one on joining, right after `server.version`.
            for server in &servers {
                assert_eq!(server.requests(HEADERS), 1, "{order:?}");
                assert_eq!(methods_received(server)[..2], ["server.version", HEADERS], "{order:?}");
            }
            assert!(client.pool.remeasure_rounds().is_empty(), "{order:?}");
            // The six reads went to the first-ranked server and are six samples (the delay of one server only
            // is not the point: the rank, under `random`, is a draw); the answer to each stub's header request on
            // joining is a sample too (R38.6.4a item 7), three more.
            assert_eq!(
                client.pool_snapshot().iter().map(|state| state.samples).sum::<u32>(),
                9,
                "{order:?}"
            );
            assert!(client.pool_snapshot().iter().all(|state| !state.poor));
        }
    });
}

/// T38.6.4l.2: each stub gets exactly one header request in the probe, right after `server.version`; the figures
/// are the stubs' reply delays and tips; a stub that does not answer has no measurement.
#[test]
fn t38_6_4l_2_the_activation_round_measures_each_server_once() {
    block_on(async {
        let (a, b) = (stub_at(100, 100).await, stub_at(400, 100).await);
        let c = StubServer::start(StubBehavior::BlackHoleRequests).await;
        let client = measured_pool(
            &[&a, &b, &c],
            None,
            ServerOrder::Mixed,
            ElectrumPoolTimings {
                request: ms(1_500),
                ..lenient()
            },
            None,
            // The first shuffle leaves the listed order; the weighted draw then takes the first place left.
            script_draw(&[0.99, 0.99, 0., 0., 0.], 0.),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        for server in [&a, &b, &c] {
            assert_eq!(server.requests(HEADERS), 1);
            assert_eq!(methods_received(server)[..2], ["server.version", HEADERS]);
        }
        let (sa, sb, sc) = (snap_of(&client, &a), snap_of(&client, &b), snap_of(&client, &c));
        // The figure is the reply delay plus the round trip, which a loaded machine can stretch: it is never below
        // the delay and, being answered, below the request bound.
        let in_range = |ms_measured: Option<f64>, delay: f64| {
            ms_measured.map_or(false, |measured| measured >= delay && measured < 1_500.)
        };
        assert!(in_range(sa.activation_ms, 100.), "{sa:?}");
        assert!(in_range(sb.activation_ms, 400.), "{sb:?}");
        assert_eq!(sc.activation_ms, None, "{sc:?}");
        assert_eq!((sa.height, sb.height), (Some(100), Some(100)));
        // The rank: the measured servers first, the silent one after them.
        assert_eq!(rank_of(&client), vec![a.addr(), b.addr(), c.addr()]);
    });
}

/// T38.6.4l.3 and T38.6.4l.6: with tips at H, H - 1 and H - 2 the third server ranks last; the measured rank
/// takes effect only when the probe ends, and the set, the routing and the displacement follow it afterwards.
#[test]
fn t38_6_4l_6_the_measured_rank_takes_effect_when_the_probe_ends() {
    block_on(async {
        // Listed: s0 answers its header request last (800 ms), s1 after 300 ms, s2 after 10 ms.
        let servers = [stub_at(800, 100).await, stub_at(300, 100).await, stub_at(10, 100).await];
        let client = measured_pool(
            &[&servers[0], &servers[1], &servers[2]],
            Some(1),
            ServerOrder::Measured,
            lenient(),
            None,
            script_draw(&identity(3), 0.5),
        );
        let listed: Vec<String> = servers.iter().map(|server| server.addr()).collect();
        let started = Instant::now();
        client.activation_probe().await.unwrap();
        // The build returns on the first establishment, long before the slowest header answer, and the rank is
        // still the uniform draw.
        assert!(started.elapsed() < ms(800), "{:?}", started.elapsed());
        assert_eq!(rank_of(&client), listed);
        assert_eq!(snap_of(&client, &servers[0]).activation_ms, None);

        wait_for_probe_end(&client).await;
        assert!(started.elapsed() >= ms(800), "the probe ended before the last answer");
        let measured_rank = vec![servers[2].addr(), servers[1].addr(), servers[0].addr()];
        assert_eq!(rank_of(&client), measured_rank);
        // The probe kept the highest-ranked server of the uniform draw (s0); the measured rank reaches the set through
        // the next pass, once the retry gaps of the servers the probe released (s1 and s2) have lapsed. The pool starts
        // only then: a pass that runs while only one of them is free of its gap joins that one first, and the
        // better-ranked one displaces it afterwards, which is by the rules but is not what this test counts.
        assert_eq!(snap_of(&client, &servers[0]).maintained, true);
        wait_until_free(&client, &servers[1]).await;
        wait_until_free(&client, &servers[2]).await;
        client.start_pool(false);
        client.pool.trigger();
        wait_until("the best server displaces the first", || maintained(&client) == vec![0]).await;
        assert_eq!(snap(&client, 0).addr, servers[2].addr());
        assert_eq!(ask(&client, "server.ping").await.unwrap(), servers[2].addr());

        // A re-activation measures again.
        let again = measured_pool(
            &[&servers[0], &servers[1], &servers[2]],
            Some(1),
            ServerOrder::Measured,
            lenient(),
            None,
            script_draw(&identity(3), 0.5),
        );
        again.activation_probe().await.unwrap();
        wait_for_probe_end(&again).await;
        // One request per server for each activation round; the best server also joined the first pool through
        // a maintenance pass with no header request sent over it, so it sent one more on joining (T38.6.4l.15).
        for (index, server) in servers.iter().enumerate() {
            assert_eq!(
                server.requests(HEADERS),
                if index == 2 { 3 } else { 2 },
                "server {index}"
            );
        }
    });
}

/// T38.6.4l.3: with tips at H, H and H - 2 the third server (the fastest) is not eligible and ranks after every
/// eligible one; with tips at H, H - 1 and H - 2 the agreed tip is H - 1 and all three are eligible, so the fastest
/// ranks first.
#[test]
fn t38_6_4l_3_a_server_two_blocks_behind_the_agreed_tip_ranks_last() {
    block_on(async {
        // The lagging server is the fastest.
        let servers = [stub_at(200, 100).await, stub_at(200, 100).await, stub_at(5, 98).await];
        let client = measured_pool(
            &[&servers[0], &servers[1], &servers[2]],
            None,
            ServerOrder::Measured,
            lenient(),
            None,
            script_draw(&identity(3), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        let rank = rank_of(&client);
        assert_eq!(rank[2], servers[2].addr(), "{rank:?}");
        assert!(rank[..2].contains(&servers[0].addr()) && rank[..2].contains(&servers[1].addr()));

        // H, H - 1 and H - 2: all three are eligible, so the fastest ranks first.
        let servers = [stub_at(200, 100).await, stub_at(200, 99).await, stub_at(5, 98).await];
        let client = measured_pool(
            &[&servers[0], &servers[1], &servers[2]],
            None,
            ServerOrder::Measured,
            lenient(),
            None,
            script_draw(&identity(3), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        assert_eq!(rank_of(&client)[0], servers[2].addr());
    });
}

/// T38.6.4l.7: with two maintained connections, a connection two blocks behind triggers on its second
/// notification; one block behind never does.
#[test]
fn t38_6_4l_7_p1_with_two_maintained_connections() {
    block_on(async {
        let (a, b) = (stub_at(5, 100).await, stub_at(5, 100).await);
        let client = measured_pool(
            &[&a, &b],
            None,
            ServerOrder::Measured,
            test_timings(),
            None,
            script_draw(&identity(2), 0.5),
        );
        activate_and_start(&client).await;
        assert_eq!(maintained(&client).len(), 2);

        // One block behind: never.
        for _ in 0..4 {
            b.push_header(99);
        }
        Timer::sleep(0.15).await;
        assert!(!snap_of(&client, &b).poor);

        // Two blocks behind: one notification does not trigger, two consecutive ones do.
        b.push_header(98);
        Timer::sleep(0.15).await;
        assert!(!snap_of(&client, &b).poor);
        b.push_header(98);
        wait_until("the lagging connection to be marked poor", || snap_of(&client, &b).poor).await;
        assert!(!snap_of(&client, &a).poor);
        // It stays maintained and keeps answering.
        assert_eq!(maintained(&client).len(), 2);
    });
}

/// T38.6.4l.7: a notification that is not lagging resets the count of consecutive ones.
#[test]
fn t38_6_4l_7_a_notification_in_between_resets_the_count() {
    block_on(async {
        let (a, b) = (stub_at(5, 100).await, stub_at(5, 100).await);
        let client = measured_pool(
            &[&a, &b],
            None,
            ServerOrder::Measured,
            test_timings(),
            None,
            script_draw(&identity(2), 0.5),
        );
        activate_and_start(&client).await;
        for height in [98, 100, 98, 100, 98] {
            b.push_header(height);
            Timer::sleep(0.05).await;
        }
        Timer::sleep(0.1).await;
        assert!(!snap_of(&client, &b).poor);
    });
}

/// T38.6.4l.15: under `mixed` and `measured`, a server that joins through an ordinary maintenance pass, with no
/// measuring connection, gets exactly one header request right after joining, and P1 then covers it. Under `random`
/// the same join sends one too unless `electrum_tip_checks` is off (R38.6.4o item 3, item 11, T38.6.4o.3 and
/// T38.6.4o.11), which is the setting of the last part of this test.
#[test]
fn t38_6_4l_15_a_connection_joining_through_a_pass_sends_a_header_request() {
    block_on(async {
        for order in [ServerOrder::Mixed, ServerOrder::Measured] {
            let (a, b) = (stub_at(5, 100).await, stub_at(5, 100).await);
            let client = measured_pool(
                &[&a, &b],
                None,
                order.clone(),
                quiet_timings(),
                None,
                script_draw(&identity(2), 0.5),
            );
            // No activation probe: both servers join through the first maintenance pass.
            client.start_pool(false);
            wait_until("both servers to join", || maintained(&client).len() == 2).await;
            wait_until("both header requests to be answered", || {
                snap_of(&client, &a).height == Some(100) && snap_of(&client, &b).height == Some(100)
            })
            .await;
            // Exactly one, right after `server.version`, and no measuring connection.
            Timer::sleep(0.2).await;
            for server in [&a, &b] {
                assert_eq!(server.requests(HEADERS), 1, "{order:?}");
                assert_eq!(methods_received(server)[..2], ["server.version", HEADERS], "{order:?}");
                assert_eq!(server.accepted(), 1, "{order:?}");
            }
            // Its answer is the first sample of the smoothed latency (R38.6.4a item 7), and no re-measure round ran.
            assert!(client.pool_snapshot().iter().all(|state| state.samples == 1));
            assert!(client.pool.remeasure_rounds().is_empty());

            // P1 covers the joined connection: two consecutive notifications 2 blocks behind trigger it.
            b.push_header(98);
            Timer::sleep(0.15).await;
            assert!(!snap_of(&client, &b).poor, "{order:?}");
            b.push_header(98);
            wait_until("the lagging connection to be marked poor", || snap_of(&client, &b).poor).await;
            assert!(!snap_of(&client, &a).poor, "{order:?}");
        }

        // Under `random` with the tip checks off the same join sends no header request.
        let (a, b) = (stub_at(5, 100).await, stub_at(5, 100).await);
        let client = measured_pool(
            &[&a, &b],
            None,
            ServerOrder::Random,
            quiet_timings(),
            None,
            script_draw(&[], 0.5),
        );
        client.start_pool(false);
        wait_until("both servers to join", || maintained(&client).len() == 2).await;
        Timer::sleep(0.3).await;
        assert_eq!(a.requests(HEADERS) + b.requests(HEADERS), 0);

        // With the default `electrum_tip_checks` the same join sends one request each, but no trigger runs
        // (R38.6.4l item 1, R38.6.4o items 3 and 11): a lagging notification marks nothing poor.
        let (a, b) = (stub_at(5, 100).await, stub_at(5, 100).await);
        let client = checked_pool(
            &[&a, &b],
            PoolSetup {
                order: ServerOrder::Random,
                ..PoolSetup::new("L15DEFAULT")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        client.start_pool(false);
        wait_until("both servers to join", || maintained(&client).len() == 2).await;
        wait_until("both header requests to be answered", || {
            snap_of(&client, &a).height == Some(100) && snap_of(&client, &b).height == Some(100)
        })
        .await;
        assert_eq!((a.requests(HEADERS), b.requests(HEADERS)), (1, 1));
        b.push_header(98);
        b.push_header(98);
        Timer::sleep(0.3).await;
        assert!(client.pool_snapshot().iter().all(|state| !state.poor));
        assert!(client.pool.remeasure_rounds().is_empty());
    });
}

/// T38.6.4l.8: with one maintained connection, no header notification for longer than the limit triggers; a
/// notification restarts the count; the limit grows with the coin's block interval.
///
/// The limit is a second or more, and every "not yet" check applies only while the time since the event it counts
/// from is under the limit, which the test measures itself: a machine too loaded to keep to the schedule skips a
/// check, it cannot fail one. The "stale only after the limit" checks are lower bounds and need no guard.
#[test]
fn t38_6_4l_8_p1_with_one_maintained_connection() {
    block_on(async {
        // No block interval: the limit is the floor (1 s in this test).
        let floor = ms(1_000);
        let a = stub_at(5, 100).await;
        let client = measured_pool(
            &[&a],
            None,
            ServerOrder::Measured,
            ElectrumPoolTimings {
                stale_floor: floor,
                ..lenient()
            },
            None,
            script_draw(&[], 0.5),
        );
        let started = Instant::now();
        activate_and_start(&client).await;
        // A notification every 0.3 s for two limits: each one restarts the count, so the connection never turns
        // stale although it has been maintained for longer than the limit.
        let mut last_push = started;
        let mut kept_schedule = true;
        while started.elapsed() < floor * 2 {
            Timer::sleep(0.3).await;
            let poor = snap_of(&client, &a).poor;
            if last_push.elapsed() < floor {
                assert!(!poor, "{:?}", last_push.elapsed());
            } else {
                kept_schedule = false;
                break;
            }
            last_push = Instant::now();
            a.push_header(101);
        }
        if kept_schedule {
            // No notification any more: stale only after the limit, counted from the last notification (which
            // arrived after `last_push` was taken).
            wait_until("the lone connection to turn stale", || snap_of(&client, &a).poor).await;
            assert!(last_push.elapsed() >= floor, "{:?}", last_push.elapsed());
            assert_eq!(maintained(&client).len(), 1);
        }

        // A block interval of 400 ms makes the limit 1.2 s, above the 0.6 s floor.
        let limit = ms(1_200);
        let b = stub_at(5, 100).await;
        let client = measured_pool(
            &[&b],
            None,
            ServerOrder::Measured,
            ElectrumPoolTimings {
                stale_floor: ms(600),
                ..lenient()
            },
            Some(ms(400)),
            script_draw(&[], 0.5),
        );
        let started = Instant::now();
        activate_and_start(&client).await;
        // Past the floor and short of the limit: not stale.
        Timer::sleep(0.9).await;
        let poor = snap_of(&client, &b).poor;
        if started.elapsed() < limit {
            assert!(!poor, "{:?}", started.elapsed());
        }
        wait_until("the connection to turn stale", || snap_of(&client, &b).poor).await;
        assert!(started.elapsed() >= limit, "{:?}", started.elapsed());
    });
}

/// T38.6.4l.8: a maintained connection over which no header notification can arrive never triggers P1.
#[test]
fn t38_6_4l_8_a_connection_without_notifications_never_turns_stale() {
    block_on(async {
        // No tip: the header answer has no height, so nothing is measured and nothing is pushed.
        let a = StubServer::start(StubBehavior::Answer).await;
        let client = measured_pool(
            &[&a],
            None,
            ServerOrder::Measured,
            quiet_timings(),
            None,
            script_draw(&[], 0.5),
        );
        activate_and_start(&client).await;
        Timer::sleep(1.0).await;
        assert!(!snap_of(&client, &a).poor);
        assert!(client.pool.remeasure_rounds().is_empty());
    });
}

/// T38.6.4l.9 and T38.6.4l.10: P2 needs five samples; the connection stays maintained and keeps answering; a
/// further trigger restarts the poor-demotion mark.
#[test]
fn t38_6_4l_9_p2_needs_five_slow_samples() {
    block_on(async {
        // The server's own reference latency is its few-millisecond activation round; the samples take 1.2 s, a
        // slowness no scheduling jitter in the reference can hide.
        let a = stub_at(10, 100).await;
        let client = measured_pool(
            &[&a],
            None,
            ServerOrder::Measured,
            lenient(),
            None,
            script_draw(&[], 0.5),
        );
        activate_and_start(&client).await;
        a.set_reply_delay("blockchain.block.header", ms(1_200));
        // The answer to the activation header request is the first sample (R38.6.4a item 7), so three slow samples
        // (asked at once, so they take as long as one) make four: not enough.
        assert_eq!(snap_of(&client, &a).samples, 1);
        ask_together(&client, "blockchain.block.header", 3).await;
        wait_until("four samples", || snap_of(&client, &a).samples == 4).await;
        let state = snap_of(&client, &a);
        assert!(!state.poor, "{state:?}");
        // The fifth makes it poor.
        ask(&client, "blockchain.block.header").await.unwrap();
        wait_until("the slow connection to be marked poor", || snap_of(&client, &a).poor).await;
        let first = snap_of(&client, &a);
        // The average started at the few milliseconds of the header answer and moved towards 1.2 s.
        assert!(first.smoothed_ms.unwrap() > 500.);

        // It stays maintained and keeps answering (T38.6.4l.10); a further slow sample restarts the mark.
        assert_eq!(maintained(&client), vec![0]);
        ask(&client, "blockchain.block.header").await.unwrap();
        wait_until("the mark to restart", || {
            snap_of(&client, &a).poor_until > first.poor_until
        })
        .await;
        assert_eq!(maintained(&client), vec![0]);
    });
}

/// T38.6.4l.11: no stub outside the maintained set gets a header request while nothing triggers, however many
/// maintenance passes run.
#[test]
fn t38_6_4l_11_nothing_measures_on_a_schedule() {
    block_on(async {
        let servers = [stub_at(5, 100).await, stub_at(150, 100).await, stub_at(300, 100).await];
        let timings = ElectrumPoolTimings {
            maintenance_interval: ms(80),
            ..lenient()
        };
        let client = measured_pool(
            &[&servers[0], &servers[1], &servers[2]],
            Some(1),
            ServerOrder::Measured,
            timings,
            None,
            script_draw(&identity(3), 0.5),
        );
        activate_and_start(&client).await;
        // The set the probe formed may still move to the measured rank through a maintenance pass, and the server
        // that joins that way sends its one header request on joining (T38.6.4l.15). Let that settle first.
        wait_until("the best server to be maintained and to have answered", || {
            maintained(&client) == vec![0] && snap(&client, 0).height.is_some()
        })
        .await;
        let counts: Vec<usize> = servers.iter().map(|server| server.requests(HEADERS)).collect();
        for (server, count) in servers.iter().zip(&counts) {
            if snap_of(&client, server).maintained {
                assert!((1..=2).contains(count), "{count}");
            } else {
                // Only the activation round's request.
                assert_eq!(*count, 1);
            }
        }
        Timer::sleep(1.5).await;
        let after: Vec<usize> = servers.iter().map(|server| server.requests(HEADERS)).collect();
        assert_eq!(after, counts);
        assert!(client.pool.remeasure_rounds().is_empty());
    });
}

/// Four servers answering their header request in 20, 270, 520 and 770 ms, ranked in that order, with the first
/// two maintained (`max_connected` 2), the second made slow so that it is triggered. The latencies differ by
/// a quarter of a second, so that scheduling jitter on a loaded machine cannot reorder them.
async fn replacement_scenario(order: ServerOrder, draw: Vec<f64>) -> ([StubServer; 4], Arc<ElectrumClientImpl>) {
    let servers = [
        stub_at(20, 100).await,
        stub_at(270, 100).await,
        stub_at(520, 100).await,
        stub_at(770, 100).await,
    ];
    let client = measured_pool(
        &[&servers[0], &servers[1], &servers[2], &servers[3]],
        Some(2),
        order,
        lenient(),
        None,
        script_draw(&draw, 0.99),
    );
    client.activation_probe().await.unwrap();
    wait_for_probe_end(&client).await;
    assert_eq!(maintained(&client), vec![0, 1]);
    assert_eq!(
        rank_of(&client),
        servers.iter().map(|server| server.addr()).collect::<Vec<_>>()
    );
    wait_until("the released servers to leave their suspension", || {
        client
            .pool_snapshot()
            .iter()
            .all(|state| state.suspended_until.is_none())
    })
    .await;
    client.start_pool(false);
    (servers, client)
}

/// Makes the second server slow: five pings, sent at once, that take 3 s each, far above four times its
/// 270 ms activation latency.
async fn make_second_server_slow(servers: &[StubServer; 4], client: &Arc<ElectrumClientImpl>) {
    servers[1].set_reply_delay("server.ping", ms(3_000));
    futures::future::join_all((0..5).map(|_| client.pool.ping_maintained())).await;
}

/// T38.6.4l.12: with rank A, B, C, D, A and B maintained and B triggered, a draw choosing D leaves A and D
/// maintained and the rank A, D, C, B; D joins over its measuring connection and C's is released.
#[test]
fn t38_6_4l_12_the_replacement_takes_the_poor_servers_place() {
    block_on(async {
        // The first shuffle leaves the order; the activation round takes the first place left each time; the
        // replacement draw (0.99) chooses the last of the two candidates.
        let (servers, client) =
            replacement_scenario(ServerOrder::Mixed, vec![0.99, 0.99, 0.99, 0., 0., 0., 0., 0.99]).await;
        // A watched script hash exists while the servers are measured (T38.6.4l.14).
        ElectrumClient(client.clone())
            .subscribe_scripthash(ElectrumOwner::new_unique(), "aa".to_owned())
            .await
            .unwrap();
        make_second_server_slow(&servers, &client).await;

        wait_until("the replacement to join", || snap_of(&client, &servers[3]).maintained).await;
        wait_until("the poor server to leave", || !snap_of(&client, &servers[1]).maintained).await;
        assert_eq!(rank_of(&client), vec![
            servers[0].addr(),
            servers[3].addr(),
            servers[2].addr(),
            servers[1].addr()
        ]);
        assert!(snap_of(&client, &servers[0]).maintained);
        assert!(!snap_of(&client, &servers[2]).maintained);
        // D joined over its measuring connection, without a second one; C's measuring connection is gone.
        assert_eq!(servers[3].accepted(), 2);
        assert_eq!(servers[3].open_connections(), 1);
        assert_eq!(servers[2].accepted(), 2);
        wait_until("the measuring connection of C to close", || {
            servers[2].open_connections() == 0
        })
        .await;
        assert_eq!(client.pool.remeasure_rounds().len(), 1);

        // T38.6.4l.14: C was measured twice and did not join: version negotiation and the header request alone.
        for method in methods_received(&servers[2]) {
            assert!(method == "server.version" || method == HEADERS, "{method}");
        }
    });
}

/// T38.6.4l.12: under `measured` the candidate of highest quality is chosen.
#[test]
fn t38_6_4l_12_under_measured_the_best_candidate_is_chosen() {
    block_on(async {
        let (servers, client) = replacement_scenario(ServerOrder::Measured, identity(4)).await;
        // In the round the last candidate answers fastest.
        servers[3].set_reply_delay(HEADERS, ms(20));
        servers[2].set_reply_delay(HEADERS, ms(400));
        make_second_server_slow(&servers, &client).await;
        wait_until("the replacement to join", || snap_of(&client, &servers[3]).maintained).await;
        wait_until("the poor server to leave", || !snap_of(&client, &servers[1]).maintained).await;
        assert_eq!(rank_of(&client), vec![
            servers[0].addr(),
            servers[3].addr(),
            servers[2].addr(),
            servers[1].addr()
        ]);
    });
}

/// T38.6.4l.13 and T38.6.4l.11: with every candidate two or more blocks behind the agreed tip, the poor server stays
/// maintained, the rank is unchanged, and the next round starts no earlier than the limit later. The agreed tip is
/// the second-highest height (R38.6.4o item 2), so two maintained connections at 100 make the candidates at 95 lag.
#[test]
fn t38_6_4l_13_without_an_eligible_candidate_the_poor_server_stays() {
    block_on(async {
        // `a` is the fastest and the one that is made slow; `d` is the other maintained connection.
        let a = stub_at(10, 100).await;
        let d = stub_at(100, 100).await;
        let (b, c) = (stub_at(10, 95).await, stub_at(10, 95).await);
        // A re-measure limit of 2 s: the second round starts that long after the first, long after the first
        // round's connections were made, so the counts below are not read while a round is under way.
        let client = measured_pool(
            &[&a, &d, &b, &c],
            Some(2),
            ServerOrder::Measured,
            ElectrumPoolTimings {
                remeasure_limit: ms(2_000),
                ..lenient()
            },
            None,
            script_draw(&identity(4), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        let rank = rank_of(&client);
        assert_eq!(rank[..2], [a.addr(), d.addr()]);
        wait_until("the released servers to leave their suspension", || {
            snap_of(&client, &b).suspended_until.is_none() && snap_of(&client, &c).suspended_until.is_none()
        })
        .await;
        client.start_pool(false);
        a.set_reply_delay("blockchain.block.header", ms(1_200));
        ask_together(&client, "blockchain.block.header", 5).await;
        wait_until("two rounds", || client.pool.remeasure_rounds().len() >= 2).await;
        let rounds = client.pool.remeasure_rounds();
        // Two triggers close together start their rounds at least the limit (2 s) apart.
        assert!(rounds[1] - rounds[0] >= 2.0 - 0.01, "{rounds:?}");
        assert_eq!(rank_of(&client), rank);
        assert_eq!(maintained(&client), vec![0, 1]);
        assert!(snap_of(&client, &a).poor);
        // Each round makes one measuring connection per candidate, and no more.
        wait_until("the second round's connections", || {
            b.accepted() >= 1 + rounds.len() && c.accepted() >= 1 + rounds.len()
        })
        .await;
        assert_eq!(b.accepted(), 1 + rounds.len());
        assert_eq!(c.accepted(), 1 + rounds.len());
        // Nothing but the negotiation and the header request travelled over them.
        for server in [&b, &c] {
            for method in methods_received(server) {
                assert!(method == "server.version" || method == HEADERS, "{method}");
            }
        }
    });
}

/// T38.6.9.1 (R38.6.9a, native build): a server whose address carries userinfo, a path or a query is named by
/// `host:port` or by the placeholder and its list position, and no text or debug form carries more.
#[test]
fn t38_6_9_1_servers_are_named_host_and_port_only() {
    use crate::node_url::UNNAMED_SERVER;
    const SECRETS: [&str; 4] = ["user", "secret", "/ws/", "token"];
    block_on(async {
        let down = StubServer::start(StubBehavior::Down).await;
        let down_request = down.request();
        let listed = vec![
            ElectrumRpcRequest {
                url: "user:secret@127.0.0.1:50002".to_owned(),
                ..down_request.clone()
            },
            ElectrumRpcRequest {
                url: "tcp://127.0.0.1:50002/ws/x?token=y".to_owned(),
                ..down_request.clone()
            },
            ElectrumRpcRequest {
                url: "secret".to_owned(),
                ..down_request.clone()
            },
            down_request.clone(),
        ];
        let mut client = ElectrumClientImpl::new(TICKER.into(), vec![]);
        client.configure_pool(ElectrumPoolOptions {
            client_name: Some(CLIENT_NAME.into()),
            timings: test_timings(),
            ..Default::default()
        });
        let removed = client.add_servers(&listed);
        assert_eq!(removed.len(), 3, "three of the four addresses are unusable");
        let names: Vec<&str> = removed.iter().map(|(name, _)| name.as_str()).collect();
        assert!(
            names[..2].iter().all(|name| *name == "127.0.0.1:50002"),
            "reducible addresses are named host:port: {names:?}"
        );
        assert_eq!(names[2], format!("{UNNAMED_SERVER} #3"));
        let client = Arc::new(client);
        let failure = client.activation_probe().await.unwrap_err();
        let texts: Vec<String> = removed
            .iter()
            .map(|(name, reason)| format!("{name}: {reason}"))
            .chain([failure, format!("{:?}", listed), format!("{:?}", client)])
            .collect();
        for text in &texts {
            for secret in SECRETS {
                assert!(!text.contains(secret), "a credential part reaches a text");
            }
        }
        assert!(
            texts[texts.len() - 3].contains(&down.addr()),
            "the refusing server is named host:port"
        );
    });
}

// ---- CRD ch.38 T38.6.4.15: refused servers are named at activation ------------------------------------------------

/// The reason of an `SSL` server given by an IP address (status note of 2026-12-12 after R38.6.4k-R, item (a)).
const SSL_BY_IP: &str = "an SSL server must be given by its host name, not by an IP address";

/// Whether `text` carries a source position of the form `file:line]`.
fn has_source_position(text: &str) -> bool {
    text.match_indices(']').any(|(end, _)| {
        let before = &text[..end];
        let digits = before.len() - before.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        digits > 0 && before[..before.len() - digits].ends_with(':')
    })
}

/// Builds the client of `servers` through the builder every activation goes through and returns its failure text.
async fn build_failure(servers: Vec<ElectrumRpcRequest>) -> String {
    use crate::utxo::utxo_builder::build_electrum_client;
    use crate::utxo::ElectrumBuilderArgs;
    use mm2_core::mm_ctx::MmCtxBuilder;
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let args = ElectrumBuilderArgs {
        spawn_ping: false,
        negotiate_version: true,
        collect_metrics: false,
    };
    let conf = json!({ "coin": TICKER });
    build_electrum_client(&ctx, TICKER, &conf, args, servers, None, None)
        .await
        .err()
        .expect("the build fails")
        .into_inner()
        .to_string()
}

/// T38.6.4.15 (a): an activation whose only server is an `SSL` server with an IP literal as its host fails without a
/// connection attempt, naming the ticker, the server as `host:port` and the plain reason.
#[test]
fn t38_6_4_15_a_an_ssl_server_given_by_an_ip_address_fails_the_build_without_a_connection() {
    block_on(async {
        let stub = StubServer::start(StubBehavior::Answer).await;
        let request = ElectrumRpcRequest {
            protocol: ElectrumProtocol::SSL,
            ..stub.request()
        };
        let failure = build_failure(vec![request]).await;
        assert_eq!(
            failure,
            format!(
                "No usable Electrum servers for {TICKER}: every listed server was refused (1): {}: {SSL_BY_IP}",
                stub.addr()
            )
        );
        assert!(!has_source_position(&failure), "{failure}");
        Timer::sleep(0.2).await;
        assert_eq!(stub.accepted(), 0, "a refused server is never connected");
    });
}

/// T38.6.4.15 (b): an activation with an empty server list fails with the text for an empty list.
#[test]
fn t38_6_4_15_b_an_empty_server_list_fails_the_build_with_its_own_text() {
    block_on(async {
        assert_eq!(
            build_failure(Vec::new()).await,
            format!("No usable Electrum servers for {TICKER}: none are listed.")
        );
    });
}

/// The three refused servers of T38.6.4.15 (c) in the listed order: an `SSL` server given by an IP address, an address
/// that cannot be reduced to a host and a port, and a browser transport on a native build.
fn three_refused() -> Vec<ElectrumRpcRequest> {
    let entry = |url: &str, protocol| ElectrumRpcRequest {
        url: url.to_owned(),
        protocol,
        disable_cert_verification: false,
        spki_sha256: None,
        timeout_sec: None,
    };
    vec![
        entry("127.0.0.1:50002", ElectrumProtocol::SSL),
        entry("secret-word", ElectrumProtocol::TCP),
        entry("ws.example:443", ElectrumProtocol::WSS),
    ]
}

/// T38.6.4.15 (c): with several refused servers and an injected draw that reverses their order, the failure names them
/// in the listed order; the unparsable address is named by the placeholder with its list position, and nothing of its
/// configured string appears.
#[test]
fn t38_6_4_15_c_refused_servers_are_named_in_the_listed_order_whatever_the_draw() {
    use crate::node_url::UNNAMED_SERVER;
    use crate::utxo::utxo_builder::UtxoCoinBuildError;
    let listed = three_refused();
    let mut client = ElectrumClientImpl::new(TICKER.into(), vec![]);
    client.configure_pool(ElectrumPoolOptions {
        client_name: Some(CLIENT_NAME.into()),
        timings: test_timings(),
        order: ServerOrder::Fixed(vec![2, 1, 0]),
        ..Default::default()
    });
    let refused = client.add_servers(&listed);
    let reversed: Vec<String> = listed.iter().rev().map(|request| request.url.clone()).collect();
    assert_eq!(ranked_addrs(&client), reversed, "the draw reverses the listed order");
    let unnamed = format!("{UNNAMED_SERVER} #2");
    assert_eq!(refused, vec![
        ("127.0.0.1:50002".to_owned(), SSL_BY_IP.to_owned()),
        (unnamed.clone(), "the address is not a host:port address".to_owned()),
        (
            "ws.example:443".to_owned(),
            "'ws' and 'wss' are browser-only Electrum protocols and cannot be used by a native node. Use 'TCP' or 'SSL'"
                .to_owned()
        ),
    ]);
    let failure = UtxoCoinBuildError::NoUsableElectrumServers {
        ticker: TICKER.to_owned(),
        refused,
    }
    .to_string();
    assert_eq!(
        failure,
        format!(
            "No usable Electrum servers for {TICKER}: every listed server was refused (3): 127.0.0.1:50002: \
             {SSL_BY_IP}; {unnamed}: the address is not a host:port address; ws.example:443: 'ws' and 'wss' are \
             browser-only Electrum protocols and cannot be used by a native node. Use 'TCP' or 'SSL'"
        )
    );
    assert!(!failure.contains("secret"), "{failure}");
}

/// T38.6.4.15 (c), through the builder: the failure of the build names the refused servers in the listed order.
#[test]
fn t38_6_4_15_c_the_build_names_the_refused_servers_in_the_listed_order() {
    use crate::node_url::UNNAMED_SERVER;
    block_on(async {
        let failure = build_failure(three_refused()).await;
        let unnamed = format!("{UNNAMED_SERVER} #2");
        let at = |part: &str| {
            failure
                .find(part)
                .unwrap_or_else(|| panic!("{part} is not named: {failure}"))
        };
        assert!(failure.starts_with(&format!(
            "No usable Electrum servers for {TICKER}: every listed server was refused (3): 127.0.0.1:50002: {SSL_BY_IP}; "
        )));
        assert!(
            at("127.0.0.1:50002") < at(&unnamed) && at(&unnamed) < at("ws.example:443"),
            "{failure}"
        );
        assert!(!failure.contains("secret"), "{failure}");
    });
}

/// T38.6.4.15 (d): with one refused server and one server that refuses every connection, the probe's failure names the
/// second with its failure and then the first under `not used`; a server the probe removed for its version range is a
/// server tried and is not named again; without a refused server the text has no such part.
#[test]
fn t38_6_4_15_d_a_failed_probe_names_the_refused_servers_under_not_used() {
    block_on(async {
        let down = StubServer::start(StubBehavior::Down).await;
        let refused = ElectrumRpcRequest {
            url: "127.0.0.1:50002".to_owned(),
            protocol: ElectrumProtocol::SSL,
            ..down.request()
        };
        let not_used = format!("; not used (1): 127.0.0.1:50002: {SSL_BY_IP}");
        let tried = format!("{TICKER}: no Electrum server could be connected (1): {}: ", down.addr());

        let client = pool_client_of(vec![refused.clone(), down.request()], 1, None, test_timings());
        let failure = client.activation_probe().await.expect_err("no server connects");
        assert!(failure.starts_with(&tried), "{failure}");
        assert!(failure.ends_with(&not_used), "{failure}");
        assert_eq!(failure.matches("not used").count(), 1, "{failure}");
        assert!(!has_source_position(&failure), "{failure}");

        // Without a refused server, nothing follows the servers tried.
        let client = pool_client_of(vec![down.request()], 1, None, test_timings());
        let plain = client.activation_probe().await.expect_err("no server connects");
        assert!(plain.starts_with(&tried), "{plain}");
        assert!(!plain.contains("not used"), "{plain}");
        assert_eq!(failure, format!("{plain}{not_used}"));

        // A server removed during the probe (it rejects the version range) is named once, among the servers tried.
        let bad_version = StubServer::start(StubBehavior::BadVersion).await;
        let client = pool_client_of(vec![bad_version.request(), refused], 1, None, test_timings());
        let failure = client.activation_probe().await.expect_err("no server connects");
        assert!(
            failure.starts_with(&format!(
                "{TICKER}: no Electrum server could be connected (1): {}: ",
                bad_version.addr()
            )),
            "{failure}"
        );
        assert!(failure.ends_with(&not_used), "{failure}");
        assert_eq!(failure.matches(&bad_version.addr()).count(), 1, "{failure}");
    });
}

// ---- CRD ch.38 R38.6.4o: server staleness -----------------------------------------------------------------------

/// The WARN lines of the pool of `ticker` logged so far, in order. Empty when another logger owns the process, in
/// which case a test must not assert that a line is present (see `install_log_capture`).
fn warn_lines(ticker: &str) -> Vec<String> {
    use crate::eth::alloy_compat::transport::test_support::captured_log_lines;
    let prefix = format!("WARN {ticker}: ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.starts_with(&prefix))
        .collect()
}

/// The ERROR lines of the pool of `ticker` logged so far, in order; empty under the same condition as [`warn_lines`].
fn error_lines(ticker: &str) -> Vec<String> {
    use crate::eth::alloy_compat::transport::test_support::captured_log_lines;
    let prefix = format!("ERROR {ticker}: ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.starts_with(&prefix))
        .collect()
}

/// Joins every server of `client` through a maintenance pass and waits until each connection has its height, which
/// is the answer to the header request it sends on joining (R38.6.4o item 3).
async fn join_with_heights(client: &Arc<ElectrumClientImpl>, servers: &[&StubServer]) {
    client.pool.run_pass().await;
    wait_until("every connection to have a height", || {
        servers.iter().all(|server| snap_of(client, server).height.is_some())
    })
    .await;
}

/// The tips the maintained connections report are known without a request: each distinct height once, ascending, and a
/// pushed header changes them.
#[test]
fn the_reported_tips_follow_the_pushed_headers() {
    block_on(async {
        let (a, b, c) = (stub_at(5, 101).await, stub_at(5, 100).await, stub_at(5, 101).await);
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup::new(TICKER),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        assert_eq!(client.pool.reported_tips(), Vec::<u64>::new(), "no connection yet");
        join_with_heights(&client, &[&a, &b, &c]).await;
        assert_eq!(client.pool.reported_tips(), vec![100, 101]);
        let asked = [&a, &b, &c].map(|server| server.requests(HEADERS));
        b.set_tip(101);
        wait_until("the pushed header", || client.pool.reported_tips() == vec![101]).await;
        assert_eq!([&a, &b, &c].map(|server| server.requests(HEADERS)), asked);
    });
}

/// What `electrum_servers` says of `server`'s entry.
fn view_of(client: &ElectrumClientImpl, server: &StubServer) -> super::electrum_pool::ElectrumServerView {
    client
        .servers_view()
        .servers
        .into_iter()
        .find(|view| view.server == server.addr())
        .expect("the server is in the pool")
}

/// The servers that answered `asks` read-only queries in a row.
async fn answered_by(client: &ElectrumClientImpl, asks: usize) -> Vec<String> {
    let mut answered = Vec::new();
    for _ in 0..asks {
        answered.push(ask(client, READ).await.unwrap());
    }
    answered
}

/// T38.6.4o.3: under `random`, with a coin whose tolerance is 3 blocks, each stub gets exactly one header request
/// after joining; a stub 4 blocks behind is out of date as behind after its first answer, takes no read, and is
/// named in one WARN line; when it notifies the tip it is up to date again, with one WARN line, and takes reads
/// again. A stub 3 blocks behind is never out of date.
#[test]
fn t38_6_4o_3_a_connection_behind_is_out_of_date_at_once_and_reversibly() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "OOD3";
        let (a, b, c) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H - 4).await);
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        assert_eq!(client.servers_view().tolerance_blocks, 3);
        join_with_heights(&client, &[&a, &b, &c]).await;
        for server in [&a, &b, &c] {
            assert_eq!(server.requests(HEADERS), 1);
        }
        let behind = view_of(&client, &c);
        assert_eq!(behind.out_of_date, Some("behind"), "{behind:?}");
        assert_eq!((behind.height, behind.lag), (Some(H - 4), Some(4)));
        assert_eq!(client.servers_view().agreed_tip, Some(H));

        // 30 reads are answered by the first two only.
        let answered = answered_by(&client, 30).await;
        assert!(answered.iter().all(|addr| *addr != c.addr()), "{answered:?}");
        assert!(answered.contains(&a.addr()) && answered.contains(&b.addr()));
        assert_eq!(c.requests(READ), 0);
        if capturing {
            // The state is instant, the line waits for the warn delay and is then logged once, without a new event.
            wait_until("the behind line", || !warn_lines(ticker).is_empty()).await;
            assert_eq!(warn_lines(ticker), vec![format!(
                "WARN {ticker}: Electrum server {} is at {}, 4 blocks behind the other servers (their tip is {H})",
                c.addr(),
                H - 4
            )]);
        }

        // It notifies the tip: up to date again, one more line, and it takes reads again.
        c.set_tip(H);
        wait_until("the stub to be up to date again", || {
            view_of(&client, &c).out_of_date.is_none()
        })
        .await;
        let answered = answered_by(&client, 30).await;
        assert!(answered.contains(&c.addr()), "{answered:?}");
        if capturing {
            let lines = warn_lines(ticker);
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(
                lines[1],
                format!("WARN {ticker}: Electrum server {} is up to date again", c.addr())
            );
        }

        // 3 blocks behind is within the tolerance: never out of date, nothing logged.
        let ticker = "OOD3B";
        let (a, b, d) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H - 3).await);
        let client = checked_pool(
            &[&a, &b, &d],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b, &d]).await;
        answered_by(&client, 10).await;
        assert!(client
            .servers_view()
            .servers
            .iter()
            .all(|view| view.out_of_date.is_none()));
        assert!(warn_lines(ticker).is_empty());
    });
}

/// R38.6.4o item 9, decision LHL (a): a behind state that clears before the warn delay logs nothing at all, neither
/// the behind line nor "up to date again", although the state itself is instant and orders reads as out of date.
#[test]
fn t38_6_4o_9_a_short_behind_episode_logs_nothing() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "OOD9S";
        let (a, b, c) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H - 4).await);
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            ElectrumPoolTimings {
                out_of_date_warn_delay: ms(60_000),
                ..quiet_timings()
            },
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b, &c]).await;
        // Instant: out of date at once, reads skip it.
        assert_eq!(view_of(&client, &c).out_of_date, Some("behind"));
        let answered = answered_by(&client, 20).await;
        assert!(answered.iter().all(|addr| *addr != c.addr()), "{answered:?}");
        c.set_tip(H);
        wait_until("the stub to be up to date again", || {
            view_of(&client, &c).out_of_date.is_none()
        })
        .await;
        if capturing {
            assert!(warn_lines(ticker).is_empty(), "{:?}", warn_lines(ticker));
        }
    });
}

/// R38.6.4o item 9: a lasting ahead state is logged once after the warn delay without any further event, and one
/// "up to date again" follows when it clears.
#[test]
fn t38_6_4o_9_a_lasting_ahead_episode_logs_once_and_clears_once() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "OOD9A";
        let (a, b, c) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H + 10).await);
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b, &c]).await;
        assert_eq!(view_of(&client, &c).out_of_date, Some("ahead"));
        if capturing {
            // Nothing happens to the pool now: the delayed re-check logs the line.
            wait_until("the ahead line", || !warn_lines(ticker).is_empty()).await;
            Timer::sleep(0.5).await;
            assert_eq!(warn_lines(ticker), vec![format!(
                "WARN {ticker}: Electrum server {} is at {}, 10 blocks ahead of the other servers (their tip is {H})",
                c.addr(),
                H + 10
            )]);
        }
        a.set_tip(H + 10);
        b.set_tip(H + 10);
        wait_until("the stub to be up to date again", || {
            view_of(&client, &c).out_of_date.is_none()
        })
        .await;
        if capturing {
            // The capture of the log may trail the state by a moment.
            let again = format!("WARN {ticker}: Electrum server {} is up to date again", c.addr());
            wait_until("the up to date line", || warn_lines(ticker).len() >= 2).await;
            let lines = warn_lines(ticker);
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(lines[1], again);
        }
    });
}

/// T38.6.4o.4 (the field case): under the defaults, with two maintained stubs at H and H - 1000, the stale one listed
/// first, every read and every broadcast goes to the stub at H, although the floor of two near sessions would
/// otherwise keep both in turn.
#[test]
fn t38_6_4o_4_two_servers_one_far_behind() {
    use super::electrum_measure::NEAR_FACTOR_DEFAULT;
    block_on(async {
        let (stale, good) = (stub_at(5, 2_000 - 1_000).await, stub_at(5, 2_000).await);
        let client = checked_pool(
            &[&stale, &good],
            PoolSetup {
                near_factor: NEAR_FACTOR_DEFAULT,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("OOD4")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&stale, &good]).await;
        assert_eq!(view_of(&client, &stale).out_of_date, Some("behind"));
        // The reads, with a sample on each session so that the near decision has its figures.
        client.pool.ping_maintained().await;
        let answered = answered_by(&client, 20).await;
        assert!(answered.iter().all(|addr| *addr == good.addr()), "{answered:?}");
        assert_eq!(stale.requests(READ), 0);
        // The broadcasts follow the priority order, which puts the stale stub first, but not an out-of-date one.
        for _ in 0..5 {
            let broadcast = rpc("blockchain.transaction.broadcast", vec![json!("aa")]);
            assert_eq!(route_to(&client, broadcast).await.unwrap(), good.addr());
        }
        assert_eq!(stale.requests("blockchain.transaction.broadcast"), 0);
        assert_eq!(good.requests("blockchain.transaction.broadcast"), 5);

        // It is still a fallback: with the good stub failing a read, the stale one answers.
        good.set_behavior(StubBehavior::Down).await;
        assert_eq!(ask(&client, READ).await.unwrap(), stale.addr());
    });
}

/// T38.6.4o.5: with three maintained stubs and the stuck period shortened, two stubs notifying new tips and one
/// silent, the silent one becomes out of date as stuck after the period and not before, and leaves the read turn; when
/// it reaches the tip it is up to date again. With every stub silent for longer than the period none is stuck. With a
/// single maintained stub item 4 does not apply.
#[test]
fn t38_6_4o_5_a_silent_connection_is_stuck_while_another_one_hears_news() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let ticker = "OOD5";
        let period = ms(600);
        // A block interval of 100 ms: the tolerance is the cap of 20 blocks, so the silent stub never lags that far
        // behind in the time of the test, and the stuck period is the larger of 2 intervals and the floor: 600 ms.
        let block_interval = Some(ms(100));
        let timings = ElectrumPoolTimings {
            stale_floor: period,
            stuck_floor: period,
            ..quiet_timings()
        };
        let (a, b, c) = (
            stub_at(5, 1_000).await,
            stub_at(5, 1_000).await,
            stub_at(5, 1_000).await,
        );
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval,
                ..PoolSetup::new(ticker)
            },
            timings.clone(),
            script_draw(&[], 0.5),
        );
        let before = Instant::now();
        join_with_heights(&client, &[&a, &b, &c]).await;
        let mut height = 1_000;
        let stuck_after = loop {
            assert!(before.elapsed() < Duration::from_secs(8), "the stub never became stuck");
            height += 1;
            a.set_tip(height);
            b.set_tip(height);
            Timer::sleep(0.1).await;
            let state = view_of(&client, &c).out_of_date;
            // Read the clock after the state: a state read before the period cannot be stuck.
            let elapsed = before.elapsed();
            if state == Some("stuck") {
                break elapsed;
            }
            if elapsed < period {
                assert_eq!(state, None, "{elapsed:?}");
            }
        };
        assert!(stuck_after >= period, "{stuck_after:?}");
        assert!(view_of(&client, &a).out_of_date.is_none() && view_of(&client, &b).out_of_date.is_none());
        let answered = answered_by(&client, 20).await;
        assert!(answered.iter().all(|addr| *addr != c.addr()), "{answered:?}");
        assert_eq!(c.requests(READ), 0);
        if capturing {
            let lines = warn_lines(ticker);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].starts_with(&format!(
                    "WARN {ticker}: Electrum server {} has not reported block ",
                    c.addr()
                )) && lines[0].contains(", which another server reported ")
                    && lines[0].ends_with(" s ago"),
                "{lines:?}"
            );
        }

        // It reaches the tip: up to date again, one more line.
        height += 1;
        a.set_tip(height);
        b.set_tip(height);
        c.set_tip(height);
        wait_until("the silent stub to be up to date again", || {
            view_of(&client, &c).out_of_date.is_none()
        })
        .await;
        if capturing {
            // The capture of the log may trail the state by a moment.
            wait_until("the up to date line", || warn_lines(ticker).len() >= 2).await;
            let lines = warn_lines(ticker);
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(
                lines[1],
                format!("WARN {ticker}: Electrum server {} is up to date again", c.addr())
            );
        }

        // Every stub silent for longer than the period: the chain may have stopped, none is stuck.
        let (a, b, c) = (
            stub_at(5, 1_000).await,
            stub_at(5, 1_000).await,
            stub_at(5, 1_000).await,
        );
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                block_interval,
                ..PoolSetup::new("OOD5B")
            },
            timings.clone(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b, &c]).await;
        Timer::sleep(0.9).await;
        answered_by(&client, 6).await;
        assert!(client
            .servers_view()
            .servers
            .iter()
            .all(|view| view.out_of_date.is_none()));
        assert!(warn_lines("OOD5B").is_empty());

        // A single maintained stub: item 4 does not apply, however long it is silent.
        let lone = stub_at(5, 1_000).await;
        let client = checked_pool(
            &[&lone],
            PoolSetup {
                block_interval,
                ..PoolSetup::new("OOD5C")
            },
            timings,
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&lone]).await;
        Timer::sleep(0.9).await;
        answered_by(&client, 2).await;
        assert_eq!(view_of(&client, &lone).out_of_date, None);
    });
}

/// The stuck period of a coin with the given `avg_blocktime` under [`quiet_timings`] (R38.6.4o item 4, amendment of
/// 2026-11-15): the larger of 2 intervals and the floor, the fallback without an interval. The floors of the quiet
/// timings are a minute, so the figures are the larger of 2 intervals and 60 s, and a minute without an interval.
fn stuck_secs(interval_secs: Option<u64>) -> f64 { interval_secs.map_or(60., |secs| (2 * secs).max(60) as f64) }

/// Two maintained stubs at `H`, over a coin with the given block interval, ready for the stuck tests.
async fn two_stubs_at(
    ticker: &'static str,
    interval_secs: Option<u64>,
) -> (Arc<ElectrumClientImpl>, StubServer, StubServer) {
    let (a, b) = (stub_at(5, 1_000).await, stub_at(5, 1_000).await);
    let client = checked_pool(
        &[&a, &b],
        PoolSetup {
            block_interval: interval_secs.map(Duration::from_secs),
            ..PoolSetup::new(ticker)
        },
        quiet_timings(),
        script_draw(&[], 0.5),
    );
    join_with_heights(&client, &[&a, &b]).await;
    (client, a, b)
}

/// The moment the pool first saw `height` reported, once it has.
async fn first_report_of(client: &ElectrumClientImpl, height: u64) -> f64 {
    wait_until("the height to be reported", || {
        client.pool.first_reports_for_test().contains_key(&height)
    })
    .await;
    client.pool.first_reports_for_test()[&height]
}

/// T38.6.4o.stuck.1 (amended 2026-11-15, item 4): a connection that does not reach a height another one reported is stuck
/// after the period counted from that first report, not before; the poor mark follows; the next check is at that
/// moment. Under every `avg_blocktime`: 600 s gives 1200 s, 60 s and 15 s the floor, none the fallback.
#[test]
fn t38_6_4o_stuck_1_a_server_that_never_delivers_is_stuck_after_the_period() {
    block_on(async {
        const H: u64 = 1_000;
        for (ticker, interval) in [
            ("STK600", Some(600)),
            ("STK60", Some(60)),
            ("STK15", Some(15)),
            ("STKNO", None),
        ] {
            let period = stuck_secs(interval);
            let (client, a, b) = two_stubs_at(ticker, interval).await;
            // Nobody has advanced: nobody is stuck, however late the time, and no check is due.
            assert_eq!(client.pool.out_of_date_at_for_test(now_float() + 3_600.), vec![
                None, None
            ]);
            assert_eq!(client.pool.next_stale_check(now_float()), None);

            a.set_tip(H + 1);
            let t0 = first_report_of(&client, H + 1).await;
            let judged = |at: f64| client.pool.out_of_date_at_for_test(at);
            assert_eq!(judged(t0 + period - 1.), vec![None, None], "{ticker}");
            assert_eq!(judged(t0 + period + 1.)[0], None, "{ticker}");
            assert!(
                matches!(judged(t0 + period + 1.)[1], Some(OutOfDate::Stuck { height, .. }) if height == H + 1),
                "{ticker}: {:?}",
                judged(t0 + period + 1.)
            );
            // The poor mark follows: not before the period, on B after it.
            assert!(!client.pool.mark_poor_connections(t0 + period - 1.), "{ticker}");
            assert_eq!(snap_of(&client, &b).poor_until, 0.);
            assert!(client.pool.mark_poor_connections(t0 + period + 1.), "{ticker}");
            assert!(snap_of(&client, &b).poor_until > 0., "{ticker}");
            assert_eq!(snap_of(&client, &a).poor_until, 0., "{ticker}");
            // The next check is the moment B turns stuck.
            assert_eq!(client.pool.next_stale_check(t0 + 1.), Some(t0 + period), "{ticker}");
            assert_eq!(client.pool.next_stale_check(t0 + period + 1.), None, "{ticker}");

            // B reaches the height: nothing is stuck, the record holds nothing at or below it.
            b.set_tip(H + 1);
            wait_until("B to reach the height", || snap_of(&client, &b).height == Some(H + 1)).await;
            wait_until("the record to be pruned", || {
                client.pool.first_reports_for_test().is_empty()
            })
            .await;
            assert_eq!(judged(t0 + 3_600.), vec![None, None], "{ticker}");
            assert_eq!(client.pool.next_stale_check(t0 + 1.), None, "{ticker}");
        }
    });
}

/// T38.6.4o.stuck.2 (amended 2026-11-15, item 4), the field case: the second server reports a new block seconds after the
/// first, after a long silence. It is never stuck, not before its report and not after it, and never marked poor,
/// with an `avg_blocktime` of 600 s and with one of 60 s whose blocks really come every 15 minutes.
#[test]
fn t38_6_4o_stuck_2_a_slow_block_does_not_make_the_second_server_stuck() {
    block_on(async {
        const H: u64 = 1_000;
        for (ticker, interval) in [("SLOW600", Some(600)), ("SLOW60", Some(60))] {
            let (client, a, b) = two_stubs_at(ticker, interval).await;
            a.set_tip(H + 1);
            let t0 = first_report_of(&client, H + 1).await;
            // B is 3 s, then 5 s late: before its report it is not stuck, and nothing is marked.
            for late in [3., 5.] {
                assert_eq!(
                    client.pool.out_of_date_at_for_test(t0 + late),
                    vec![None, None],
                    "{ticker}"
                );
                assert!(!client.pool.mark_poor_connections(t0 + late), "{ticker}");
            }
            b.set_tip(H + 1);
            wait_until("B to reach the height", || snap_of(&client, &b).height == Some(H + 1)).await;
            // After its report, at any time: not stuck, not marked, no check due.
            for at in [t0 + 5., t0 + 60., t0 + 900.] {
                assert_eq!(client.pool.out_of_date_at_for_test(at), vec![None, None], "{ticker}");
                assert!(!client.pool.mark_poor_connections(at), "{ticker}");
            }
            assert_eq!(snap_of(&client, &a).poor_until + snap_of(&client, &b).poor_until, 0.);
            assert_eq!(client.pool.next_stale_check(t0 + 1.), None, "{ticker}");
        }
    });
}

/// T38.6.4o.stuck.3 (amended 2026-11-15, item 4): a connection that keeps notifying its own height without reaching the
/// reported one is stuck after the period, counted from the first report; and behind still wins over stuck.
#[test]
fn t38_6_4o_stuck_3_notifying_without_advancing_is_stuck_and_behind_wins() {
    block_on(async {
        const H: u64 = 1_000;
        let (client, a, b) = two_stubs_at("STKN", Some(60)).await;
        a.set_tip(H + 1);
        let t0 = first_report_of(&client, H + 1).await;
        for _ in 0..3 {
            b.set_tip(H);
            Timer::sleep(0.05).await;
        }
        assert_eq!(client.pool.first_reports_for_test().get(&(H + 1)), Some(&t0));
        // The period of a 60 s coin under the quiet timings is 120 s.
        assert_eq!(client.pool.out_of_date_at_for_test(t0 + 119.), vec![None, None]);
        assert!(client.pool.out_of_date_at_for_test(t0 + 121.)[1].is_some());

        // Behind (T = 3 for a 60 s coin) wins over stuck.
        let (client, a, b) = two_stubs_at("STKB", Some(60)).await;
        a.set_tip(H + 4);
        let t0 = first_report_of(&client, H + 4).await;
        assert_eq!(client.pool.out_of_date_at_for_test(t0 + 1_000.), vec![
            None,
            Some(OutOfDate::Behind { lag: 4, tip: H + 4 })
        ]);
        let _ = b;
    });
}

/// T38.6.4o.stuck.4 (amended 2026-11-15, item 4): a server that stays far behind (behind wins over stuck and stays
/// maintained) does not blind the stuck rule once the chain has moved on by more heights than the record may hold.
/// Three stubs, one frozen 500 blocks back; the other two follow 300 new heights, then one reports a block the other
/// does not reach. That one is stuck after the period, the frozen one is behind, and the record stays within 2T + 1.
#[test]
fn t38_6_4o_stuck_4_a_frozen_server_does_not_hide_a_stalled_one() {
    block_on(async {
        const H: u64 = 1_000;
        let (frozen, a, b) = (stub_at(5, H - 500).await, stub_at(5, H).await, stub_at(5, H).await);
        let client = checked_pool(
            &[&frozen, &a, &b],
            PoolSetup {
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("STKF")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&frozen, &a, &b]).await;
        for step in 1..=300u64 {
            a.set_tip(H + step);
            b.set_tip(H + step);
            wait_until("both live connections to follow", || {
                snap_of(&client, &a).height == Some(H + step) && snap_of(&client, &b).height == Some(H + step)
            })
            .await;
            assert!(client.pool.first_reports_for_test().len() <= 7);
        }
        a.set_tip(H + 301);
        let t0 = first_report_of(&client, H + 301).await;
        assert!(client.pool.first_reports_for_test().len() <= 7);
        // The period of a 60 s coin under the quiet timings is 120 s.
        let judged = |at: f64| client.pool.out_of_date_at_for_test(at);
        let count = |states: &[Option<OutOfDate>], matcher: fn(&Option<OutOfDate>) -> bool| {
            states.iter().filter(|state| matcher(state)).count()
        };
        let is_stuck = |state: &Option<OutOfDate>| matches!(state, Some(OutOfDate::Stuck { .. }));
        let is_behind = |state: &Option<OutOfDate>| matches!(state, Some(OutOfDate::Behind { .. }));
        let before = judged(t0 + 119.);
        assert_eq!(
            (count(&before, is_stuck), count(&before, is_behind)),
            (0, 1),
            "{before:?}"
        );
        let after = judged(t0 + 121.);
        assert_eq!((count(&after, is_stuck), count(&after, is_behind)), (1, 1), "{after:?}");
        assert!(
            after
                .iter()
                .any(|state| matches!(state, Some(OutOfDate::Stuck { height, .. }) if *height == H + 301)),
            "{after:?}"
        );
        // A check is due by the moment the stalled one turns stuck (the frozen one may add earlier, harmless, wake-ups).
        assert!(client.pool.next_stale_check(t0 + 1.).is_some_and(|at| at <= t0 + 120.));
    });
}

/// T38.6.4o.6 (a liar does not steer): under `measured`, with three stubs at H + 1,000,000, H and H, the two at H are
/// eligible and rank before the liar, which is not eligible; no connection at H is out of date. With the three
/// maintained under `random` the liar is out of date as ahead, takes no reads and is named in one WARN line; a stub at
/// H + T stays up to date.
#[test]
fn t38_6_4o_6_a_far_ahead_server_is_kept_out_of_the_reads() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 700_000;
        // The liar answers fastest, so that it would rank first if it were eligible.
        let liar = stub_at(20, H + 1_000_000).await;
        let (x, y) = (stub_at(150, H).await, stub_at(250, H).await);
        let client = checked_pool(
            &[&liar, &x, &y],
            PoolSetup {
                order: ServerOrder::Measured,
                spread_reads: false,
                ..PoolSetup::new("LIAR")
            },
            lenient(),
            script_draw(&identity(3), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        assert_eq!(rank_of(&client), vec![x.addr(), y.addr(), liar.addr()]);
        assert_eq!(client.servers_view().agreed_tip, Some(H));
        assert_eq!(view_of(&client, &x).out_of_date, None);
        assert_eq!(view_of(&client, &y).out_of_date, None);
        assert_eq!(view_of(&client, &liar).out_of_date, Some("ahead"));

        // Under `random`, with the tolerance of 3 blocks: the liar takes no reads and is named once.
        let ticker = "LIAR2";
        // The liar answers its header request last: while only it and one honest stub have a height, the honest one
        // is judged against the higher of the two (R38.6.4o item 2), which is not what this test is about.
        let liar = stub_at(200, H + 1_000_000).await;
        let (x, y) = (stub_at(5, H).await, stub_at(5, H).await);
        let client = checked_pool(
            &[&liar, &x, &y],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&liar, &x, &y]).await;
        let view = view_of(&client, &liar);
        assert_eq!(
            (view.out_of_date, view.lag),
            (Some("ahead"), Some(-1_000_000)),
            "{view:?}"
        );
        let answered = answered_by(&client, 30).await;
        assert!(answered.iter().all(|addr| *addr != liar.addr()), "{answered:?}");
        assert_eq!(liar.requests(READ), 0);
        if capturing {
            wait_until("the ahead line", || !warn_lines(ticker).is_empty()).await;
            assert_eq!(warn_lines(ticker), vec![format!(
                "WARN {ticker}: Electrum server {} is at {}, 1000000 blocks ahead of the other servers (their tip is {H})",
                liar.addr(),
                H + 1_000_000
            )]);
        }

        // A server at H + T (T = 3) stays up to date and takes reads.
        let ticker = "LIAR3";
        let near = stub_at(5, H + 3).await;
        let (x, y) = (stub_at(5, H).await, stub_at(5, H).await);
        let client = checked_pool(
            &[&near, &x, &y],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&near, &x, &y]).await;
        assert_eq!(view_of(&client, &near).out_of_date, None);
        assert!(answered_by(&client, 30).await.contains(&near.addr()));
        assert!(warn_lines(ticker).is_empty());
    });
}

/// T38.6.4o.11 (the parts about the header request and the read turn): with `electrum_tip_checks` off under
/// `random`, no stub receives a header request after joining and a stub 1000 blocks behind stays in the read turn; a
/// value that is not a boolean is taken as `true` with one warning, and an absent key and `null` log nothing.
#[test]
fn t38_6_4o_11_the_switch_turns_the_checks_off() {
    use super::electrum_pool::parse_tip_checks;
    assert_eq!(parse_tip_checks(&json!({})), (true, None));
    assert_eq!(parse_tip_checks(&json!({"electrum_tip_checks": null})), (true, None));
    assert_eq!(parse_tip_checks(&json!({"electrum_tip_checks": true})), (true, None));
    assert_eq!(parse_tip_checks(&json!({"electrum_tip_checks": false})), (false, None));
    for bad in [json!("false"), json!(0), json!(1), json!([]), json!({})] {
        let (checks, warning) = parse_tip_checks(&json!({ "electrum_tip_checks": bad }));
        assert!(checks, "{bad}: a value that is not a boolean is taken as true");
        let warning = warning.unwrap_or_default();
        assert!(warning.contains("electrum_tip_checks"), "{bad}: {warning}");
    }

    block_on(async {
        let (stale, good) = (stub_at(5, 1_000).await, stub_at(5, 2_000).await);
        let client = checked_pool(
            &[&stale, &good],
            PoolSetup {
                order: ServerOrder::Random,
                tip_checks: false,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("OOD11")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client).len(), 2);
        Timer::sleep(0.2).await;
        assert_eq!(stale.requests(HEADERS) + good.requests(HEADERS), 0);
        // With no height known, nothing is out of date; the stale stub keeps its share of the reads.
        let answered = answered_by(&client, 20).await;
        assert!(answered.contains(&stale.addr()), "{answered:?}");
        assert!(client
            .servers_view()
            .servers
            .iter()
            .all(|view| view.out_of_date.is_none()));
    });
}

/// A verbose transaction with `confirmations`, as `blockchain.transaction.get` answers it.
fn verbose_tx(confirmations: u32) -> Json {
    json!({
        "hex": "00",
        "txid": "00".repeat(32),
        "version": 1,
        "locktime": 0,
        "vin": [],
        "vout": [],
        "confirmations": confirmations,
    })
}

/// A wait for one confirmation of a transaction that polls every second.
async fn wait_for_one_confirmation(client: &ElectrumClient) -> Result<(), String> {
    let wait_until = now_ms() / 1000 + 60;
    client
        .wait_for_confirmations_on_one_server(H256Json::default(), 0, 1, false, wait_until, 1)
        .await
}

const TX_GET: &str = "blockchain.transaction.get";

/// T38.6.4o.7: with two maintained stubs, A first in priority order answering 0 confirmations and B answering 3, a
/// wait for 1 confirmation does not end while A keeps answering, whatever the read counter, and every transaction
/// request of the wait reaches A. When A starts to fail the wait goes on with B and ends on its answer. With A out of
/// date the wait chooses B from the start.
#[test]
fn t38_6_4o_7_the_confirmation_wait_sticks_to_one_server() {
    use futures::future::{select, Either};
    block_on(async {
        const H: u64 = 1_000;
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new("WAIT7"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b]).await;
        let electrum = ElectrumClient(client.clone());
        // Move the read counter on: whatever its value, the wait polls A.
        for _ in 0..3 {
            ask(&client, READ).await.unwrap();
        }
        let mut wait = Box::pin(wait_for_one_confirmation(&electrum));
        match select(wait.as_mut(), Box::pin(Timer::sleep(2.5))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while A answers 0 confirmations"),
            Either::Right(_) => (),
        }
        assert!(a.requests(TX_GET) >= 2, "{}", a.requests(TX_GET));
        assert_eq!(b.requests(TX_GET), 0);

        // A starts to fail: the wait goes on with B and ends on its answer.
        a.set_behavior(StubBehavior::Down).await;
        wait.await.unwrap();
        assert!(b.requests(TX_GET) >= 1);

        // With A out of date, the wait chooses B from the start. (The coin's tolerance is one block.)
        let (stale, good) = (stub_at(5, H - 1_000).await, stub_at(5, H).await);
        stale.set_result(TX_GET, verbose_tx(0));
        good.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&stale, &good],
            PoolSetup::new("WAIT7B"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&stale, &good]).await;
        wait_for_one_confirmation(&ElectrumClient(client.clone()))
            .await
            .unwrap();
        assert_eq!(stale.requests(TX_GET), 0);
        assert_eq!(good.requests(TX_GET), 1);
    });
}

/// T38.6.4o.11 (the part about the confirmation wait): with `electrum_tip_checks` off the wait polls the first
/// maintained connection in priority order, even one that is far behind.
#[test]
fn t38_6_4o_11_with_the_checks_off_the_wait_polls_the_first_connection() {
    block_on(async {
        let (first, second) = (stub_at(5, 1_000).await, stub_at(5, 2_000).await);
        first.set_result(TX_GET, verbose_tx(3));
        second.set_result(TX_GET, verbose_tx(0));
        let client = checked_pool(
            &[&first, &second],
            PoolSetup {
                tip_checks: false,
                ..PoolSetup::new("WAIT11")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client).len(), 2);
        wait_for_one_confirmation(&ElectrumClient(client.clone()))
            .await
            .unwrap();
        assert_eq!(first.requests(TX_GET), 1);
        assert_eq!(second.requests(TX_GET), 0);
    });
}

/// The INFO lines of the pool of `ticker` logged so far, in order; empty under the same condition as [`warn_lines`].
fn info_lines(ticker: &str) -> Vec<String> {
    use crate::eth::alloy_compat::transport::test_support::captured_log_lines;
    let prefix = format!("INFO {ticker}: ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.starts_with(&prefix))
        .collect()
}

/// A wait for one confirmation that gives up `secs` seconds from now and polls every second.
async fn wait_for_one_confirmation_for(client: &ElectrumClient, secs: u64) -> Result<(), String> {
    let wait_until = now_ms() / 1000 + secs;
    client
        .wait_for_confirmations_on_one_server(H256Json::default(), 0, 1, false, wait_until, 1)
        .await
}

/// T38.6.4o.23: with two maintained stubs, A chosen first and answering 0 confirmations and B answering 3, a wait for
/// 1 confirmation stays on A while A is up to date (T38.6.4o.7); when A turns out of date the wait continues on B and
/// ends on its answer, with one INFO line naming A, B and the reason. With the tip checks off the wait stays on A.
#[test]
fn t38_6_4o_23_the_wait_leaves_a_server_that_turns_out_of_date() {
    use futures::future::{select, Either};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new("WAIT23"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b]).await;
        let electrum = ElectrumClient(client.clone());
        let mut wait = Box::pin(wait_for_one_confirmation(&electrum));
        // While A is up to date the wait stays on A.
        match select(wait.as_mut(), Box::pin(Timer::sleep(2.5))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while A answers 0 confirmations"),
            Either::Right(_) => (),
        }
        assert!(a.requests(TX_GET) >= 2, "{}", a.requests(TX_GET));
        assert_eq!(b.requests(TX_GET), 0);
        assert!(info_lines("WAIT23").iter().all(|line| !line.contains("moves from")));

        // B reaches a height far above A's: A is out of date (behind), and the wait goes on with B.
        b.set_tip(H + 10);
        wait_until("A to be out of date", || {
            view_of(&client, &a).out_of_date == Some("behind")
        })
        .await;
        wait.await.unwrap();
        assert!(b.requests(TX_GET) >= 1);
        if capturing {
            let moves: Vec<String> = info_lines("WAIT23")
                .into_iter()
                .filter(|line| line.contains("moves from"))
                .collect();
            assert_eq!(moves.len(), 1, "{moves:?}");
            let line = &moves[0];
            let (from, to) = (line.find(&a.addr()).unwrap(), line.find(&b.addr()).unwrap());
            assert!(from < to, "{line}");
            assert!(line.contains("out of date"), "{line}");
        }

        // A fails in transport first and the wait moves to B; when B turns out of date while A is up to date
        // again, the wait returns to A (which failed earlier) and ends on its answer.
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(0));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new("WAIT23C"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b]).await;
        // A receives the request of the wait, does not answer it, and goes down while it is open. So the request itself
        // fails in transport. Had A answered it, the wait could see first that A is not kept connected any more.
        a.set_behavior(StubBehavior::BlackHoleRequests).await;
        let electrum = ElectrumClient(client.clone());
        let mut wait = Box::pin(wait_for_one_confirmation(&electrum));
        let mut observer = Box::pin(async {
            wait_until("the wait to poll A", || a.requests(TX_GET) >= 1).await;
            a.set_behavior(StubBehavior::Down).await;
            wait_until("the wait to poll B", || b.requests(TX_GET) >= 1).await;
            a.set_result(TX_GET, verbose_tx(3));
            a.set_behavior(StubBehavior::Answer).await;
            // A is suspended after its failure: pass again until it has joined once more.
            for _ in 0..40 {
                client.pool.run_pass().await;
                if a.accepted() >= 2 {
                    break;
                }
                Timer::sleep(0.2).await;
            }
            join_with_heights(&client, &[&a, &b]).await;
            a.set_tip(H + 10);
            wait_until("B to be out of date", || {
                view_of(&client, &b).out_of_date == Some("behind")
            })
            .await;
        });
        match futures::future::select(wait.as_mut(), observer.as_mut()).await {
            Either::Left((result, _)) => panic!("the wait ended early: {result:?}"),
            Either::Right(_) => (),
        }
        wait.await.unwrap();
        assert!(a.requests(TX_GET) >= 1, "{}", a.requests(TX_GET));
        if capturing {
            let moves: Vec<String> = info_lines("WAIT23C")
                .into_iter()
                .filter(|line| line.contains("moves from"))
                .collect();
            assert_eq!(moves.len(), 2, "{moves:?}");
            assert!(moves[0].contains("request failed"), "{}", moves[0]);
            assert!(moves[1].contains("out of date"), "{}", moves[1]);
            assert!(
                moves[1].find(&b.addr()).unwrap() < moves[1].find(&a.addr()).unwrap(),
                "{}",
                moves[1]
            );
        }

        // With the tip checks off no server is out of date: the wait stays on A until its deadline.
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup {
                tip_checks: false,
                ..PoolSetup::new("WAIT23B")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client).len(), 2);
        b.set_tip(H + 10);
        let result = wait_for_one_confirmation_for(&ElectrumClient(client.clone()), 3).await;
        assert!(result.unwrap_err().contains("Waited too long"));
        assert!(a.requests(TX_GET) >= 2);
        assert_eq!(b.requests(TX_GET), 0);
    });
}

/// T38.6.4o.24: with two maintained stubs, A chosen first and B answering 3 confirmations, a wait for 1 confirmation
/// that gets three error answers in a row from A continues on B and ends on its answer, with one INFO line. Two error
/// answers and then an answer keep the wait on A, and the count starts again. With the tip checks off error answers
/// keep the wait on A until its deadline.
#[test]
fn t38_6_4o_24_the_wait_leaves_a_server_that_answers_errors() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        // Three error answers in a row.
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_error(TX_GET, "boom");
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new("WAIT24"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b]).await;
        wait_for_one_confirmation(&ElectrumClient(client.clone()))
            .await
            .unwrap();
        assert_eq!(a.requests(TX_GET), 3);
        assert!(b.requests(TX_GET) >= 1);
        if capturing {
            let moves: Vec<String> = info_lines("WAIT24")
                .into_iter()
                .filter(|line| line.contains("moves from"))
                .collect();
            assert_eq!(moves.len(), 1, "{moves:?}");
            let line = &moves[0];
            assert!(line.find(&a.addr()).unwrap() < line.find(&b.addr()).unwrap(), "{line}");
            assert!(line.contains("three error answers in a row"), "{line}");
        }

        // Two errors, then an answer, then two more errors: the count starts again, the wait stays on A.
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_error(TX_GET, "boom");
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new("WAIT24B"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b]).await;
        let electrum = ElectrumClient(client.clone());
        let mut wait = Box::pin(wait_for_one_confirmation(&electrum));
        let mut observer = Box::pin(async {
            wait_until("two error answers", || a.requests(TX_GET) >= 2).await;
            a.clear_error(TX_GET);
            a.set_result(TX_GET, verbose_tx(0));
            wait_until("an answer of 0 confirmations", || a.requests(TX_GET) >= 3).await;
            a.set_error(TX_GET, "boom");
            wait_until("two more error answers", || a.requests(TX_GET) >= 5).await;
            assert_eq!(b.requests(TX_GET), 0, "the count started again after the answer");
            a.clear_error(TX_GET);
            a.set_result(TX_GET, verbose_tx(1));
        });
        match futures::future::select(wait.as_mut(), observer.as_mut()).await {
            futures::future::Either::Left((result, _)) => panic!("the wait ended early: {result:?}"),
            futures::future::Either::Right(_) => (),
        }
        wait.await.unwrap();
        assert_eq!(b.requests(TX_GET), 0);

        // With the tip checks off error answers keep the wait on A until its deadline.
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_error(TX_GET, "boom");
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup {
                tip_checks: false,
                ..PoolSetup::new("WAIT24C")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client).len(), 2);
        let result = wait_for_one_confirmation_for(&ElectrumClient(client.clone()), 5).await;
        assert!(result.unwrap_err().contains("Waited too long"));
        assert!(a.requests(TX_GET) >= 4, "{}", a.requests(TX_GET));
        assert_eq!(b.requests(TX_GET), 0);
    });
}

// ---- CRD ch.38 R38.6.4o item 6, status note of 2026-12-14: cases (iii) and (iv) --------------------------------

/// The reason a confirmation wait gives when it leaves a server that is not a maintained connection (case (iii)).
const NOT_KEPT_CONNECTED: &str = "not kept connected";

/// The lines of the pool of `ticker` that say a confirmation wait moved from one server to another, in order.
fn wait_moves(ticker: &str) -> Vec<String> {
    info_lines(ticker)
        .into_iter()
        .filter(|line| line.contains("moves from"))
        .collect()
}

/// Waits until neither the suspension nor the retry gap of `server` runs, so that a pass considers it.
async fn wait_until_free(client: &ElectrumClientImpl, server: &StubServer) {
    wait_until("the server to be free of its suspension and its gap", || {
        let state = snap_of(client, server);
        state.suspended_until.is_none() && state.retry_gap_until.is_none()
    })
    .await;
}

/// T38.6.4o.30, first part: a wait that started on A, the only maintained connection, continues on B after the first
/// poll that follows the moment at which B is maintained and A is not (here: B joins and A, the lowest-ranked member
/// above the ceiling, is demoted), and ends on B's answer, with one INFO line naming A, B and the reason. No request
/// is added: B receives the one request that ends the wait, and A no further one. With the tip checks off the wait
/// moves as well.
#[test]
fn t38_6_4o_30_the_wait_leaves_a_server_that_is_not_maintained() {
    use futures::future::{select, Either};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        for (tip_checks, ticker) in [(true, "WAIT30"), (false, "WAIT30B")] {
            // B is listed first and outranks A. It is down while the first pass runs, so A is the only maintained
            // connection when the wait starts.
            let (b, a) = (stub_at(5, H).await, stub_at(5, H).await);
            a.set_result(TX_GET, verbose_tx(0));
            b.set_result(TX_GET, verbose_tx(3));
            b.set_behavior(StubBehavior::Down).await;
            let client = checked_pool(
                &[&b, &a],
                PoolSetup {
                    max_connected: Some(1),
                    tip_checks,
                    ..PoolSetup::new(ticker)
                },
                quiet_timings(),
                script_draw(&[], 0.5),
            );
            client.pool.run_pass().await;
            assert_eq!(maintained(&client), vec![1], "tip checks {tip_checks}");
            let electrum = ElectrumClient(client.clone());
            let mut wait = Box::pin(wait_for_one_confirmation_for(&electrum, 8));
            let mut observer = Box::pin(async {
                wait_until("the wait to poll A", || a.requests(TX_GET) >= 1).await;
                b.set_behavior(StubBehavior::Answer).await;
                wait_until_free(&client, &b).await;
                client.pool.run_pass().await;
                assert_eq!(maintained(&client), vec![0], "tip checks {tip_checks}");
            });
            match select(wait.as_mut(), observer.as_mut()).await {
                Either::Left((result, _)) => panic!("tip checks {tip_checks}: the wait ended early: {result:?}"),
                Either::Right(_) => (),
            }
            let polls_of_a = a.requests(TX_GET);
            assert_eq!(b.requests(TX_GET), 0, "tip checks {tip_checks}");
            wait.await.unwrap();
            assert_eq!(b.requests(TX_GET), 1, "tip checks {tip_checks}");
            assert!(
                a.requests(TX_GET) <= polls_of_a + 1,
                "tip checks {tip_checks}: A was polled {} times, {polls_of_a} before B joined",
                a.requests(TX_GET)
            );
            if capturing {
                let moves = wait_moves(ticker);
                assert_eq!(moves.len(), 1, "{moves:?}");
                let line = &moves[0];
                assert!(line.find(&a.addr()).unwrap() < line.find(&b.addr()).unwrap(), "{line}");
                assert!(line.ends_with(&format!(": {NOT_KEPT_CONNECTED}")), "{line}");
            }
        }
    });
}

/// T38.6.4o.30, second part: while no connection is maintained the wait stays on its server, A, whose connection a
/// directed request opens and releases at each poll; B, which answers 3 confirmations, is never asked.
#[test]
fn t38_6_4o_30_without_a_maintained_connection_the_wait_stays() {
    use futures::future::{select, Either};
    block_on(async {
        const H: u64 = 1_000;
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(3));
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new("WAIT30C"),
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        let electrum = ElectrumClient(client.clone());
        let mut wait = Box::pin(wait_for_one_confirmation_for(&electrum, 30));
        match select(wait.as_mut(), Box::pin(Timer::sleep(2.5))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while A answers 0 confirmations"),
            Either::Right(_) => (),
        }
        assert!(a.requests(TX_GET) >= 2, "{}", a.requests(TX_GET));
        assert!(maintained(&client).is_empty());
        assert_eq!(b.requests(TX_GET), 0);
    });
}

/// T38.6.4o.30, third part: B, the first server, fails during the wait, which moves to A, a server that is not
/// maintained. When B is maintained again and is the only up-to-date maintained connection, the wait takes B after its
/// next poll of A, although B failed earlier in this wait, and ends on B's answer.
#[test]
fn t38_6_4o_30_the_wait_takes_a_maintained_server_that_failed_earlier() {
    use futures::future::{select, Either};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "WAIT30D";
        let (b, a) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(0));
        let client = checked_pool(
            &[&b, &a],
            PoolSetup {
                max_connected: Some(1),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&b]).await;
        assert_eq!(maintained(&client), vec![0]);
        let electrum = ElectrumClient(client.clone());
        let mut wait = Box::pin(wait_for_one_confirmation_for(&electrum, 10));
        let mut observer = Box::pin(async {
            wait_until("the wait to poll B", || b.requests(TX_GET) >= 1).await;
            b.set_behavior(StubBehavior::Down).await;
            wait_until("the wait to poll A", || a.requests(TX_GET) >= 1).await;
            b.set_result(TX_GET, verbose_tx(3));
            b.set_behavior(StubBehavior::Answer).await;
            wait_until_free(&client, &b).await;
            client.pool.run_pass().await;
            assert_eq!(maintained(&client), vec![0]);
        });
        match select(wait.as_mut(), observer.as_mut()).await {
            Either::Left((result, _)) => panic!("the wait ended early: {result:?}"),
            Either::Right(_) => (),
        }
        wait.await.unwrap();
        if capturing {
            let moves = wait_moves(ticker);
            assert_eq!(moves.len(), 2, "{moves:?}");
            assert!(moves[0].ends_with(": request failed"), "{}", moves[0]);
            assert!(
                moves[1].find(&a.addr()).unwrap() < moves[1].find(&b.addr()).unwrap(),
                "{}",
                moves[1]
            );
            assert!(moves[1].ends_with(&format!(": {NOT_KEPT_CONNECTED}")), "{}", moves[1]);
        }
    });
}

/// A stub on the loopback address `host` at the tip `tip`: the agreed reads of CRD ch.51 R100 count hosts, so the
/// servers of a pair must be on different addresses.
async fn stub_on(host: &str, tip: u64) -> StubServer {
    let server = StubServer::start_on(host, StubBehavior::Answer).await;
    server.set_reply_delay(HEADERS, ms(5));
    server.set_tip(tip);
    server
}

/// A transaction of one input and one output, serialized: the confirmation wait reads its id from it.
fn waited_tx() -> Vec<u8> {
    let mut tx = UtxoTx::default();
    tx.version = 1;
    tx.inputs.push(chain::TransactionInput {
        previous_output: OutPoint {
            hash: Default::default(),
            index: 0,
        },
        script_sig: vec![1, 2, 3].into(),
        sequence: 0,
        script_witness: vec![],
    });
    tx.outputs.push(chain::TransactionOutput {
        value: 100_000,
        script_pubkey: vec![0xaa; 23].into(),
    });
    serialize(&tx).take()
}

/// The two-server policy of CRD ch.51 R100 over the loopback hosts of these tests.
fn two_node_policy() -> crate::swap_evidence::SwapEvidencePolicy {
    crate::swap_evidence::SwapEvidencePolicy::TwoNodes {
        hosts: ["127.0.0.1", "127.0.0.2", "127.0.0.3"]
            .iter()
            .map(|host| (*host).to_owned())
            .collect(),
    }
}

/// The wait of a coin over `client` for one confirmation of [`waited_tx`], with its decision taken under `policy` (CRD
/// ch.51 R100); it polls every second and gives up `secs` seconds from now.
async fn agreed_wait(
    client: &Arc<ElectrumClientImpl>,
    policy: &crate::swap_evidence::SwapEvidencePolicy,
    secs: u64,
) -> Result<(), String> {
    agreed_wait_of(None, client, policy, secs).await
}

/// [`agreed_wait`] of a coin named `ticker` (the test coin's name when `None`), so that the lines the wait writes under
/// the coin's name can be told apart from those of other tests.
async fn agreed_wait_of(
    ticker: Option<&str>,
    client: &Arc<ElectrumClientImpl>,
    policy: &crate::swap_evidence::SwapEvidencePolicy,
    secs: u64,
) -> Result<(), String> {
    let mut fields = crate::utxo::utxo_tests::utxo_coin_fields_for_test(
        UtxoRpcClientEnum::Electrum(ElectrumClient(client.clone())),
        None,
        false,
    );
    if let Some(ticker) = ticker {
        fields.conf.ticker = ticker.to_owned();
    }
    let wait_until = now_ms() / 1000 + secs;
    crate::utxo::utxo_common::wait_for_confirmations(&fields, &waited_tx(), 1, false, wait_until, 1, policy)
        .compat()
        .await
}

/// The timings of the tests of the agreed check during a confirmation wait: the check is asked every 300 ms.
fn check_timings() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        wait_agreed_check: ms(300),
        ..quiet_timings()
    }
}

/// A pool over B, C and A, listed in this order, in which A is the only maintained connection: B and C are down while
/// the first pass runs and answer again after it. A answers 0 confirmations, B and C answer `pair_answers`.
async fn only_a_maintained(
    ticker: &'static str,
    tip_checks: bool,
    timings: ElectrumPoolTimings,
    pair_answers: u32,
) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    const H: u64 = 1_000;
    let (b, c, a) = (
        stub_on("127.0.0.2", H).await,
        stub_on("127.0.0.3", H).await,
        stub_on("127.0.0.1", H).await,
    );
    a.set_result(TX_GET, verbose_tx(0));
    for server in [&b, &c] {
        server.set_result(TX_GET, verbose_tx(pair_answers));
        server.set_behavior(StubBehavior::Down).await;
    }
    let client = checked_pool(
        &[&b, &c, &a],
        PoolSetup {
            max_connected: Some(1),
            tip_checks,
            ..PoolSetup::new(ticker)
        },
        timings,
        script_draw(&[], 0.5),
    );
    if tip_checks {
        join_with_heights(&client, &[&a]).await;
    } else {
        client.pool.run_pass().await;
    }
    assert_eq!(maintained(&client), vec![2]);
    for server in [&b, &c] {
        server.set_behavior(StubBehavior::Answer).await;
    }
    ([b, c, a], client)
}

/// T38.6.4o.31 (a): A is the only maintained connection and answers 0 confirmations; B and C, not maintained, answer 3
/// and are the pair of the agreed check (they come first in the pool's order). The wait ends as confirmed at the first
/// check during the wait, long before its deadline, and B and C each received one transaction request. One INFO line
/// of the coin says that the wait ended by the agreed check during the wait.
#[test]
fn t38_6_4o_31_a_the_agreed_check_during_the_wait_ends_it() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let timings = check_timings();
        let interval = timings.wait_agreed_check.as_secs_f64();
        let ([b, c, a], client) = only_a_maintained("AGREE31A", true, timings, 3).await;
        let started = Instant::now();
        agreed_wait_of(Some("AGREE31A"), &client, &two_node_policy(), 6)
            .await
            .unwrap();
        if capturing {
            assert_eq!(
                ended_by_the_check_lines("AGREE31A").len(),
                1,
                "{:?}",
                info_lines("AGREE31A")
            );
        }
        let took = started.elapsed().as_secs_f64();
        assert!(
            took >= interval - EARLY && took < interval + 0.9,
            "the wait ended after {took:.3} s; the check is asked after {interval} s"
        );
        assert_eq!(b.requests(TX_GET), 1);
        assert_eq!(c.requests(TX_GET), 1);
        assert_eq!(a.requests(TX_GET), 1, "the wait polled A once before the check");
    });
}

/// The INFO lines of the coin `ticker` that say its wait ended by the agreed check during the wait (T38.6.4o.31 (a)).
fn ended_by_the_check_lines(ticker: &str) -> Vec<String> {
    info_lines(ticker)
        .into_iter()
        .filter(|line| line.ends_with("ended by the agreed check during the wait"))
        .collect()
}

/// T38.6.4o.30, the choice of case (iii) over the maintained connections and their states: while none is up to date
/// the wait stays on its server; otherwise it takes the first up-to-date one that has not failed during the wait, and
/// when every up-to-date one has, the first up-to-date one. With two or more heights item 4 always leaves one
/// maintained connection up to date, so the first case is shown on the choice itself.
#[test]
fn t38_6_4o_30_the_choice_of_a_maintained_connection() {
    use super::electrum_pool::first_up_to_date_wait_server;
    let list = |entries: &[(&str, bool)]| -> Vec<(String, bool)> {
        entries
            .iter()
            .map(|(addr, fresh)| ((*addr).to_owned(), *fresh))
            .collect()
    };
    let failed = |addrs: &[&str]| -> Vec<String> { addrs.iter().map(|addr| (*addr).to_owned()).collect() };
    assert_eq!(first_up_to_date_wait_server(&[], &[]), None);
    assert_eq!(
        first_up_to_date_wait_server(&list(&[("b", false), ("c", false)]), &[]),
        None
    );
    assert_eq!(
        first_up_to_date_wait_server(&list(&[("b", false), ("c", true)]), &[]),
        Some("c".to_owned())
    );
    assert_eq!(
        first_up_to_date_wait_server(&list(&[("b", true), ("c", true)]), &failed(&["b"])),
        Some("c".to_owned())
    );
    assert_eq!(
        first_up_to_date_wait_server(&list(&[("b", true), ("c", true)]), &failed(&["b", "c"])),
        Some("b".to_owned())
    );
    assert_eq!(
        first_up_to_date_wait_server(&list(&[("b", false), ("c", true)]), &failed(&["c"])),
        Some("c".to_owned())
    );
}

/// The lines above DEBUG that name `server`, from every thread.
fn loud_lines_naming(server: &StubServer) -> Vec<String> {
    use crate::eth::alloy_compat::transport::test_support::captured_log_lines;
    let addr = server.addr();
    captured_log_lines()
        .into_iter()
        .filter(|line| !line.starts_with("DEBUG ") && !line.starts_with("TRACE ") && line.contains(&addr))
        .collect()
}

/// A pool over A, B and C, listed in this order and all three maintained. Only A reports a height: B and C answer the
/// header request with nothing a height can be read from, so fewer than two maintained connections report a height
/// and the agreed check during a wait is asked. The pair of the check is A and B. A answers 0 confirmations.
async fn three_maintained_one_height(
    ticker: &'static str,
    timings: ElectrumPoolTimings,
) -> ([StubServer; 3], Arc<ElectrumClientImpl>) {
    let a = stub_on("127.0.0.1", 1_000).await;
    let (b, c) = (
        StubServer::start_on("127.0.0.2", StubBehavior::Answer).await,
        StubServer::start_on("127.0.0.3", StubBehavior::Answer).await,
    );
    a.set_result(TX_GET, verbose_tx(0));
    let client = checked_pool(
        &[&a, &b, &c],
        PoolSetup {
            max_connected: Some(3),
            ..PoolSetup::new(ticker)
        },
        timings,
        script_draw(&[], 0.5),
    );
    join_with_heights(&client, &[&a]).await;
    assert_eq!(maintained(&client), vec![0, 1, 2]);
    wait_until("B and C to have answered their header request", || {
        b.requests(HEADERS) >= 1 && c.requests(HEADERS) >= 1
    })
    .await;
    assert!(snap_of(&client, &b).height.is_none() && snap_of(&client, &c).height.is_none());
    ([a, b, c], client)
}

/// T38.6.4o.31 (b): with two maintained connections that report a height and are up to date, no check is asked during
/// the wait: D, the second server of the pair, and B, a server that is not maintained, receive no transaction request
/// while the wait polls A over several intervals of the check. When A then shows the confirmations, the wait ends on
/// its own server's answer, and no line says that it ended by the agreed check during the wait.
#[test]
fn t38_6_4o_31_b_no_check_while_two_up_to_date_connections_are_maintained() {
    use futures::future::{select, Either};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let (a, d, b) = (
            stub_on("127.0.0.1", H).await,
            stub_on("127.0.0.4", H).await,
            stub_on("127.0.0.2", H).await,
        );
        a.set_result(TX_GET, verbose_tx(0));
        d.set_result(TX_GET, verbose_tx(3));
        b.set_result(TX_GET, verbose_tx(3));
        b.set_behavior(StubBehavior::Down).await;
        let timings = check_timings();
        let interval = timings.wait_agreed_check.as_secs_f64();
        let client = checked_pool(
            &[&a, &d, &b],
            PoolSetup {
                max_connected: Some(2),
                ..PoolSetup::new("AGREE31B")
            },
            timings,
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &d]).await;
        assert_eq!(maintained(&client), vec![0, 1]);
        b.set_behavior(StubBehavior::Answer).await;
        let policy = two_node_policy();
        let mut wait = Box::pin(agreed_wait_of(Some("AGREE31B"), &client, &policy, 30));
        match select(wait.as_mut(), Box::pin(Timer::sleep(5. * interval))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while A answers 0 confirmations"),
            Either::Right(_) => (),
        }
        assert!(a.requests(TX_GET) >= 1);
        assert_eq!(d.requests(TX_GET), 0, "a check was asked");
        assert_eq!(b.requests(TX_GET), 0, "a check was asked");
        a.set_result(TX_GET, verbose_tx(3));
        wait.await.unwrap();
        if capturing {
            assert_eq!(ended_by_the_check_lines("AGREE31B"), Vec::<String>::new());
        }
    });
}

/// T38.6.4o.31 (c): a check whose pair disagrees and a check whose requests fail leave the wait running and write no
/// line above DEBUG. The wait then ends as it ended before: on its own server's answer followed by the agreed check,
/// or at its deadline with the marker of an undetermined read.
#[test]
fn t38_6_4o_31_c_a_check_that_decides_nothing_changes_nothing() {
    use futures::future::{select, Either};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let timings = check_timings();
        let interval = timings.wait_agreed_check.as_secs_f64();
        let policy = two_node_policy();

        // A is polled, so the pair of the check during the wait is B and C. The pair disagrees (B 3, C 0): the wait
        // goes on; when A shows the confirmations the agreed check after it (A and B) ends the wait.
        let ([a, b, c], client) = three_maintained_one_height("AGREE31C", timings.clone()).await;
        b.set_result(TX_GET, verbose_tx(3));
        c.set_result(TX_GET, verbose_tx(0));
        let (loud_b, loud_c) = (loud_lines_naming(&b), loud_lines_naming(&c));
        let mut wait = Box::pin(agreed_wait_of(Some("AGREE31C"), &client, &policy, 30));
        match select(wait.as_mut(), Box::pin(Timer::sleep(4.5 * interval))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while the pair disagrees"),
            Either::Right(_) => (),
        }
        assert!(b.requests(TX_GET) >= 3, "{}", b.requests(TX_GET));
        assert!(c.requests(TX_GET) >= 3, "{}", c.requests(TX_GET));
        if capturing {
            assert_eq!(loud_lines_naming(&b), loud_b);
            assert_eq!(loud_lines_naming(&c), loud_c);
        }
        a.set_result(TX_GET, verbose_tx(3));
        wait.await.unwrap();
        if capturing {
            // The wait ended on its own server's answer, not by the check during the wait.
            assert_eq!(ended_by_the_check_lines("AGREE31C"), Vec::<String>::new());
        }

        // The requests of the check fail (B and C answer errors, so only A answers): undetermined at every check; the
        // wait runs to its deadline and ends with the marker, as before.
        let ([_a, b, c], client) = three_maintained_one_height("AGREE31D", timings).await;
        b.set_error(TX_GET, "boom");
        c.set_error(TX_GET, "boom");
        let (loud_b, loud_c) = (loud_lines_naming(&b), loud_lines_naming(&c));
        let started = Instant::now();
        let error = agreed_wait_of(Some("AGREE31D"), &client, &policy, 2).await.unwrap_err();
        assert!(started.elapsed().as_secs_f64() >= 1.5, "{:?}", started.elapsed());
        assert!(crate::swap_evidence::is_undetermined(&error), "{error}");
        assert!(b.requests(TX_GET) >= 3, "{}", b.requests(TX_GET));
        if capturing {
            assert_eq!(loud_lines_naming(&b), loud_b);
            assert_eq!(loud_lines_naming(&c), loud_c);
            // A wait that ends at its deadline writes no line of an end by the check.
            assert_eq!(ended_by_the_check_lines("AGREE31D"), Vec::<String>::new());
        }
    });
}

/// T38.6.4o.31 (d): while B, a server of the pair, does not answer the check's request, the polls of the wait keep
/// their pace (one per second) and none of them fails.
#[test]
fn t38_6_4o_31_d_the_polls_keep_their_pace_while_a_check_hangs() {
    use futures::future::{select, Either};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let timings = ElectrumPoolTimings {
            request: ms(4_500),
            call_budget: ms(15_000),
            ..check_timings()
        };
        // A is polled, so the pair of the check is B and C.
        let ([a, b, c], client) = three_maintained_one_height("AGREE31E", timings).await;
        b.hold_replies(TX_GET, true);
        let policy = two_node_policy();
        let mut wait = Box::pin(agreed_wait(&client, &policy, 30));
        match select(wait.as_mut(), Box::pin(Timer::sleep(3.6))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?}"),
            Either::Right(_) => (),
        }
        assert_eq!(b.requests(TX_GET), 1, "one check is in flight");
        assert_eq!(c.requests(TX_GET), 1, "the check asked C as well");
        // The polls at 0, 1, 2 and 3 s.
        assert!(a.requests(TX_GET) >= 4, "{}", a.requests(TX_GET));
        if capturing {
            assert!(wait_moves("AGREE31E").is_empty(), "{:?}", wait_moves("AGREE31E"));
        }
        b.hold_replies(TX_GET, false);
    });
}

/// T38.6.4o.31 (e): with the tip checks off the check is asked at every interval, also with two maintained connections.
#[test]
fn t38_6_4o_31_e_with_the_checks_off_the_check_is_asked_every_interval() {
    use futures::future::{select, Either};
    block_on(async {
        const H: u64 = 1_000;
        let (a, b) = (stub_on("127.0.0.1", H).await, stub_on("127.0.0.2", H).await);
        a.set_result(TX_GET, verbose_tx(0));
        b.set_result(TX_GET, verbose_tx(3));
        let timings = check_timings();
        let interval = timings.wait_agreed_check.as_secs_f64();
        let client = checked_pool(
            &[&a, &b],
            PoolSetup {
                max_connected: Some(2),
                tip_checks: false,
                ..PoolSetup::new("AGREE31F")
            },
            timings,
            script_draw(&[], 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
        let policy = two_node_policy();
        let mut wait = Box::pin(agreed_wait(&client, &policy, 30));
        match select(wait.as_mut(), Box::pin(Timer::sleep(5.5 * interval))).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while the pair disagrees"),
            Either::Right(_) => (),
        }
        assert!(b.requests(TX_GET) >= 4, "{}", b.requests(TX_GET));
    });
}

/// T38.6.4o.31 (f): a coin whose confirmation read is not agreed under R100 sends no request beyond the polls of the
/// wait: B and C are neither connected nor asked.
#[test]
fn t38_6_4o_31_f_a_coin_without_an_agreed_read_asks_no_check() {
    block_on(async {
        let ([b, c, a], client) = only_a_maintained("AGREE31G", true, check_timings(), 3).await;
        let accepted = (b.accepted(), c.accepted());
        let error = agreed_wait(&client, &crate::swap_evidence::SwapEvidencePolicy::NotAdopted, 2)
            .await
            .unwrap_err();
        assert!(error.contains("Waited too long"), "{error}");
        assert!(a.requests(TX_GET) >= 2);
        assert_eq!((b.accepted(), c.accepted()), accepted);
        assert_eq!(b.requests(TX_GET) + c.requests(TX_GET), 0);
    });
}

/// A pool over A on 127.0.0.1, then one server on each of `hosts`, in this order, in which A is the only maintained
/// connection: the others are down while the first pass runs and answer again after it. A answers 0 confirmations.
async fn a_first_and_the_only_maintained(
    ticker: &'static str,
    hosts: &[&str],
    timings: ElectrumPoolTimings,
) -> (StubServer, Vec<StubServer>, Arc<ElectrumClientImpl>) {
    const H: u64 = 1_000;
    let a = stub_on("127.0.0.1", H).await;
    a.set_result(TX_GET, verbose_tx(0));
    let mut others = Vec::new();
    for host in hosts {
        let other = stub_on(host, H).await;
        other.set_behavior(StubBehavior::Down).await;
        others.push(other);
    }
    let mut listed = vec![&a];
    listed.extend(others.iter());
    let client = checked_pool(
        &listed,
        PoolSetup {
            max_connected: Some(1),
            ..PoolSetup::new(ticker)
        },
        timings,
        script_draw(&[], 0.5),
    );
    join_with_heights(&client, &[&a]).await;
    assert_eq!(maintained(&client), vec![0]);
    for other in &others {
        other.set_behavior(StubBehavior::Answer).await;
    }
    (a, others, client)
}

/// T38.6.4o.31 (g), the servers the check during the wait may ask: without the polled server's host when at least two
/// other hosts are left, hosts counted as R100 counts them (two ports of one host are one host); otherwise all.
#[test]
fn t38_6_4o_31_g_the_servers_beside_the_polled_one() {
    use crate::utxo::utxo_common::servers_beside_the_polled_one;
    let list = |nodes: &[&str]| -> Vec<String> { nodes.iter().map(|node| (*node).to_owned()).collect() };
    let nodes = list(&["a.test:1", "a.test:2", "B.test:1", "c.test:1"]);
    assert_eq!(
        servers_beside_the_polled_one(&nodes, "a.test:1"),
        Some(list(&["B.test:1", "c.test:1"]))
    );
    assert_eq!(
        servers_beside_the_polled_one(&nodes, "b.test:1"),
        Some(list(&["a.test:1", "a.test:2", "c.test:1"]))
    );
    // One other host, on two ports: fewer than two other hosts.
    let nodes = list(&["a.test:1", "b.test:1", "b.test:2"]);
    assert_eq!(servers_beside_the_polled_one(&nodes, "a.test:1"), None);
    assert_eq!(servers_beside_the_polled_one(&list(&["a.test:1"]), "a.test:1"), None);
    // A polled server that is not in the list leaves nothing out.
    assert_eq!(
        servers_beside_the_polled_one(&list(&["a.test:1", "b.test:1"]), "x.test:1"),
        Some(list(&["a.test:1", "b.test:1"]))
    );
}

/// T38.6.4o.31 (g): A, first in priority order, is the only maintained connection, is polled by the wait and answers 0
/// confirmations. With B and C on two other hosts answering 3, the check during the wait asks B and C, not A, and ends
/// the wait. With A and B only, the check asks both and decides nothing. With C failing, the check asks B and C only
/// (A is not asked in C's place) and decides nothing, and the check at the deadline asks the pair of R100, A and B: its
/// undetermined read names A.
#[test]
fn t38_6_4o_31_g_the_check_during_the_wait_leaves_the_polled_server_out() {
    use futures::future::{select, Either};
    block_on(async {
        // The bounds of a request are wide, so that on a loaded host no server fails for a late answer.
        let timings = ElectrumPoolTimings {
            establishment: ms(5_000),
            request: ms(5_000),
            call_budget: ms(15_000),
            ..check_timings()
        };
        let interval = timings.wait_agreed_check.as_secs_f64();
        let policy = two_node_policy();
        // The most polls of a wait that began at `started`: one at once and one after each second. The tenth allows for
        // timers that fire early.
        let most_polls = |started: Instant| 1 + (started.elapsed().as_secs_f64() + 0.1) as usize;

        // Two other hosts that answer 3: the first check asks them and ends the wait.
        let (a, others, client) =
            a_first_and_the_only_maintained("AGREE31H", &["127.0.0.2", "127.0.0.3"], timings.clone()).await;
        let (b, c) = (&others[0], &others[1]);
        b.set_result(TX_GET, verbose_tx(3));
        c.set_result(TX_GET, verbose_tx(3));
        let started = Instant::now();
        agreed_wait(&client, &policy, 6).await.unwrap();
        let took = started.elapsed().as_secs_f64();
        assert!(
            took >= interval - EARLY && took < interval + 0.9,
            "the wait ended after {took:.3} s; the check is asked after {interval} s"
        );
        assert_eq!((b.requests(TX_GET), c.requests(TX_GET)), (1, 1));
        let (asked, polls) = (a.requests(TX_GET), most_polls(started));
        assert!(
            (1..=polls).contains(&asked),
            "A received the polls only, at most {polls}: {asked}"
        );

        // One other host: the check asks A and B as R100 says, and the pair disagrees.
        let (a, others, client) = a_first_and_the_only_maintained("AGREE31I", &["127.0.0.2"], timings.clone()).await;
        let b = &others[0];
        b.set_result(TX_GET, verbose_tx(3));
        let mut wait = Box::pin(agreed_wait(&client, &policy, 30));
        let three_checks = wait_until("three checks", || b.requests(TX_GET) >= 3);
        match select(wait.as_mut(), Box::pin(three_checks)).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} while the pair disagrees"),
            Either::Right(_) => (),
        }
        let asked = b.requests(TX_GET);
        assert!(asked >= 3, "{asked}");
        // A received the first poll and the checks, the last of which may still be on its way to A.
        assert!(a.requests(TX_GET) >= asked, "A {} B {asked}", a.requests(TX_GET));
        drop(wait);

        // Two other hosts, C failing: undetermined during the wait without asking A; at the deadline A and B.
        let (a, others, client) =
            a_first_and_the_only_maintained("AGREE31J", &["127.0.0.2", "127.0.0.3"], timings).await;
        let (b, c) = (&others[0], &others[1]);
        b.set_result(TX_GET, verbose_tx(3));
        c.set_error(TX_GET, "boom");
        let started = Instant::now();
        let mut wait = Box::pin(agreed_wait(&client, &policy, 30));
        let three_checks = wait_until("three checks", || b.requests(TX_GET) >= 3 && c.requests(TX_GET) >= 3);
        match select(wait.as_mut(), Box::pin(three_checks)).await {
            Either::Left((result, _)) => panic!("the wait ended on {result:?} during the window"),
            Either::Right(_) => (),
        }
        assert!(
            b.requests(TX_GET) >= 3 && c.requests(TX_GET) >= 3,
            "{} {}",
            b.requests(TX_GET),
            c.requests(TX_GET)
        );
        let (asked, polls) = (a.requests(TX_GET), most_polls(started));
        assert!(asked <= polls, "only the polls, at most {polls}: {asked}");
        drop(wait);
        // The deadline, reached by a wait of its own, so that the checks above have all the time they need.
        let error = agreed_wait(&client, &policy, 1).await.unwrap_err();
        assert!(crate::swap_evidence::is_undetermined(&error), "{error}");
        assert!(error.contains(&a.addr()), "the check at the deadline asked A: {error}");
    });
}

/// CRD ch.51 R31a, status note of 2026-11-21: the search for the spend of an output on every usable server. With
/// three stubs, one that fails every request, one whose history of the HTLC script is empty and one that holds the
/// spend, the spend is found; with every server failing or empty nothing is found. Each stub receives only directed
/// requests of its own, and the search names the server that found the spend in one INFO line.
///
/// The search ends with the first spend found and drops the requests to the other servers, so the server that holds
/// the spend answers only when the two others have received their request. No time limit of the pool decides the
/// result: they only end a run that hangs.
#[test]
fn r31a_the_search_for_a_spend_asks_every_server() {
    use chain::{OutPoint, TransactionInput, TransactionOutput};
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let payment_hash = H256::from([0x11; 32]);
        let script_pubkey = vec![0xa9, 0x14, 0x22, 0x33];
        let script_hash = hex::encode(electrum_script_hash(&script_pubkey));
        let spend = UtxoTx {
            inputs: vec![TransactionInput {
                previous_output: OutPoint {
                    hash: payment_hash,
                    index: 0,
                },
                script_sig: vec![0x51].into(),
                sequence: 0xffff_ffff,
                script_witness: vec![],
            }],
            outputs: vec![TransactionOutput {
                value: 1,
                script_pubkey: vec![0x51].into(),
            }],
            ..UtxoTx::default()
        };
        let history = json!([{"tx_hash": "aa".repeat(32), "height": 5}, {"tx_hash": "bb".repeat(32), "height": 6}]);
        let spend_hex = json!(hex::encode(serialize(&spend).take()));
        let found = |info: SpentOutputInfo| Some(info.spending_tx.hash());
        let timings = ElectrumPoolTimings {
            establishment: ms(60_000),
            request: ms(60_000),
            call_budget: ms(180_000),
            ..quiet_timings()
        };

        let (failing, empty, holding) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H).await);
        failing.set_error(GET_HISTORY, "history too large");
        empty.set_scripthash_result(GET_HISTORY, &script_hash, json!([]));
        holding.set_scripthash_result(GET_HISTORY, &script_hash, history.clone());
        holding.set_result(TX_GET, spend_hex.clone());
        let client = checked_pool(
            &[&failing, &empty, &holding],
            PoolSetup::new("R31A"),
            timings.clone(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&failing, &empty, &holding]).await;
        let electrum = ElectrumClient(client.clone());
        holding.hold_replies(GET_HISTORY, true);
        let search = electrum.find_output_spend_on_every_server(payment_hash, &script_pubkey, 0, found);
        let release = async {
            wait_until("the two other servers to be asked", || {
                failing.requests(GET_HISTORY) > 0 && empty.requests(GET_HISTORY) > 0
            })
            .await;
            holding.hold_replies(GET_HISTORY, false);
        };
        let (answer, ()) = futures::join!(search, release);
        assert_eq!(answer, Some(spend.hash()));
        for server in [&failing, &empty, &holding] {
            assert_eq!(server.requests(GET_HISTORY), 1, "{}", server.addr());
        }
        assert_eq!(failing.requests(TX_GET) + empty.requests(TX_GET), 0);
        if capturing {
            let lines: Vec<String> = info_lines("R31A")
                .into_iter()
                .filter(|line| line.contains("found the spend"))
                .collect();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains(&holding.addr()), "{}", lines[0]);
        }

        // Every server failing, or with nothing in its history, finds nothing.
        let (down, empty) = (stub_at(5, H).await, stub_at(5, H).await);
        down.set_error(GET_HISTORY, "history too large");
        empty.set_scripthash_result(GET_HISTORY, &script_hash, json!([]));
        let client = checked_pool(&[&down, &empty], PoolSetup::new("R31B"), timings, script_draw(&[], 0.5));
        join_with_heights(&client, &[&down, &empty]).await;
        let answer = ElectrumClient(client.clone())
            .find_output_spend_on_every_server(payment_hash, &script_pubkey, 0, found)
            .await;
        assert_eq!(answer, None);
        assert_eq!(down.requests(GET_HISTORY) + empty.requests(GET_HISTORY), 2);
    });
}

/// T38.6.4o.9 (the backoff): with `max_connected` 1, two listed stubs and every candidate not eligible, successive
/// re-measure rounds start 5, 10, 20, 40, 60 and 60 time units apart (the timings are scaled: the unit is 60 ms and the
/// cap 12 units). When the poor condition clears the next round waits the base again.
#[test]
fn t38_6_4o_9_rounds_without_a_replacement_back_off_and_the_poor_condition_resets_them() {
    block_on(async {
        // A is the only maintained server and goes silent, which makes a lone connection poor after the stale
        // floor. B is ten blocks behind it, so no round ever finds an eligible replacement.
        let a = stub_at(5, 100).await;
        let b = stub_at(5, 90).await;
        let unit = 0.06;
        let timings = ElectrumPoolTimings {
            stale_floor: ms(150),
            remeasure_limit: ms(60),
            remeasure_cap: ms(720),
            poor_demotion: ms(5_000),
            holds: NodeHoldSettings {
                start: ms(30),
                cap: ms(60),
                slow_down: ms(6_000),
            },
            ..lenient()
        };
        let client = checked_pool(
            &[&a, &b],
            PoolSetup {
                max_connected: Some(1),
                order: ServerOrder::Measured,
                spread_reads: false,
                ..PoolSetup::new("BACKOFF9")
            },
            timings,
            script_draw(&identity(2), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_released(&client).await;
        client.start_pool(false);
        assert_eq!(maintained(&client), vec![0]);
        wait_until("seven rounds", || client.pool.remeasure_rounds().len() >= 7).await;
        let rounds = client.pool.remeasure_rounds();
        let gaps: Vec<f64> = rounds.windows(2).map(|pair| pair[1] - pair[0]).collect();
        for (gap, units) in gaps.iter().zip([1., 2., 4., 8., 12., 12.]) {
            let expected = units * unit;
            assert!(*gap >= expected - 0.005, "{gaps:?} against {units} units");
            assert!(*gap <= expected + 0.5, "{gaps:?} against {units} units");
        }
        // The poor condition clears: A notifies a new tip right after a round started. The next round waits the
        // base again once the connection is silent for the stale floor, instead of the 12 units it was at.
        let seen = rounds.len();
        wait_until("another round", || client.pool.remeasure_rounds().len() > seen).await;
        a.push_header(101);
        wait_until("the round after the reset", || {
            client.pool.remeasure_rounds().len() > seen + 1
        })
        .await;
        let rounds = client.pool.remeasure_rounds();
        let gap = rounds[seen + 1] - rounds[seen];
        assert!(gap >= unit - 0.005 && gap < 12. * unit - 0.1, "{gap}");
    });
}

/// T38.6.4o.9 (the width): a round connects at most 4 servers at a time. Six candidates take half a second to accept,
/// so the fifth and sixth are not started before one of the first four has finished.
#[test]
fn t38_6_4o_9_a_round_connects_at_most_four_servers_at_a_time() {
    block_on(async {
        // A answers fastest, so that it keeps the first rank and stays the maintained server; the six candidates answer
        // alike and slower.
        let a = stub_at(5, 100).await;
        let candidates = [
            stub_at(100, 100).await,
            stub_at(100, 100).await,
            stub_at(100, 100).await,
            stub_at(100, 100).await,
            stub_at(100, 100).await,
            stub_at(100, 100).await,
        ];
        let timings = ElectrumPoolTimings {
            stale_floor: ms(300),
            holds: NodeHoldSettings {
                start: ms(30),
                cap: ms(60),
                slow_down: ms(6_000),
            },
            ..lenient()
        };
        let all: Vec<&StubServer> = std::iter::once(&a).chain(candidates.iter()).collect();
        let client = checked_pool(
            &all,
            PoolSetup {
                max_connected: Some(1),
                order: ServerOrder::Measured,
                spread_reads: false,
                ..PoolSetup::new("WIDTH9")
            },
            timings,
            script_draw(&identity(7), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_released(&client).await;
        client.start_pool(false);
        // The candidates take a connection and serve it only when let go, so that an attempt of the round cannot end
        // before the test has looked: the fifth and sixth have no free place for as long as the hold lasts (the
        // establishment bound of `lenient` is 5 s).
        for candidate in &candidates {
            candidate.hold_new_connections(true);
        }
        // A goes silent: the lone connection turns poor after the stale floor and a round starts.
        wait_until("the first round", || !client.pool.remeasure_rounds().is_empty()).await;
        let in_flight = || candidates.iter().filter(|candidate| candidate.accepted() >= 2).count();
        wait_until("four connections of the round to be in flight", || in_flight() >= 4).await;
        // The width is the limit: give a fifth attempt the chance to start, and see that it does not.
        Timer::sleep(0.2).await;
        assert_eq!(
            in_flight(),
            4,
            "four connections of the round are in flight, not all six"
        );
        for candidate in &candidates {
            candidate.hold_new_connections(false);
        }
        wait_until("every candidate to be measured", || {
            candidates.iter().all(|candidate| candidate.accepted() >= 2)
        })
        .await;
    });
}

/// T38.6.4o.10: the view lists every server of the pool in the coin's rank with host-only labels, the tolerance, the
/// agreed tip, each height and lag, and `behind` for a stub more than the tolerance behind. It sends no request to
/// any stub.
#[test]
fn t38_6_4o_10_the_view_lists_the_pool_and_sends_nothing() {
    block_on(async {
        const H: u64 = 1_000;
        let (a, b, c) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H - 10).await);
        let d = StubServer::start(StubBehavior::Down).await;
        let client = checked_pool(
            &[&a, &b, &c, &d],
            PoolSetup {
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("VIEW10")
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b, &c]).await;
        client.pool.ping_maintained().await;
        let stubs = [&a, &b, &c, &d];
        let sent = || stubs.iter().map(|stub| stub.messages().len()).collect::<Vec<_>>();
        let before = sent();
        let view = client.servers_view();
        assert_eq!(sent(), before, "the view sends nothing to any server");

        assert_eq!(view.coin, "VIEW10");
        assert_eq!(view.server_order, "listed");
        assert_eq!(view.tolerance_blocks, 3);
        assert_eq!(view.agreed_tip, Some(H));
        let labels: Vec<&str> = view.servers.iter().map(|server| server.server.as_str()).collect();
        assert_eq!(labels, [a.addr(), b.addr(), c.addr(), d.addr()]);
        assert_eq!(view.servers.iter().map(|server| server.rank).collect::<Vec<_>>(), vec![
            0, 1, 2, 3
        ]);
        assert_eq!(
            view.servers.iter().map(|server| server.height).collect::<Vec<_>>(),
            vec![Some(H), Some(H), Some(H - 10), None]
        );
        assert_eq!(view.servers.iter().map(|server| server.lag).collect::<Vec<_>>(), vec![
            Some(0),
            Some(0),
            Some(10),
            None
        ]);
        assert_eq!(
            view.servers.iter().map(|server| server.out_of_date).collect::<Vec<_>>(),
            vec![None, None, Some("behind"), None]
        );
        assert_eq!(
            view.servers.iter().map(|server| server.maintained).collect::<Vec<_>>(),
            vec![true, true, true, false]
        );
        // The up-to-date maintained servers are near; the one behind and the one that is not maintained are not.
        assert_eq!(view.servers.iter().map(|server| server.near).collect::<Vec<_>>(), vec![
            true, true, false, false
        ]);
        assert!(view.servers[..3].iter().all(|server| server.latency_ms.is_some()));
        assert!(view.servers[3].latency_ms.is_none());
        assert!(view
            .servers
            .iter()
            .all(|server| !server.poor_demoted && !server.removed));

        // The wire form of the chapter.
        let wire = serde_json::to_value(&view).unwrap();
        assert_eq!(wire["coin"], "VIEW10");
        assert_eq!(wire["tolerance_blocks"], 3);
        assert_eq!(wire["agreed_tip"], H);
        assert_eq!(wire["servers"][2]["out_of_date"], "behind");
        assert!(wire["servers"][0]["out_of_date"].is_null());
        assert!(wire["servers"][3]["height"].is_null() && wire["servers"][3]["lag"].is_null());
    });
}

// ---- CRD ch.38 field fix: a dead and a refusing server at activation (plan step 0) ------------------------------

const BALANCE: &str = "blockchain.scripthash.get_balance";
const SCRIPT_HASH: &str = "00000000000000000000000000000000000000000000000000000000000000aa";

/// A good stub that answers its header request and a balance.
async fn good_stub() -> StubServer {
    let good = stub_at(5, 100).await;
    good.set_result(BALANCE, json!({"confirmed": 7, "unconfirmed": 0}));
    good
}

/// T38.6.4.14: with three stubs, one that never completes a connection (it accepts the TCP connection and never
/// answers: a listener that never accepts cannot be told from it in-process, and an address that black-holes depends
/// on the network of the host), one that refuses every connection at once and one good one, `max_connected` 2 and a
/// draw that ranks the good stub last, under `mixed` and `random`: when the build returns the maintained set holds the
/// good stub, and a balance read with the caller's budget (20 s, scaled to 10 s) is answered by it within that
/// budget, in each of 20 runs.
#[test]
fn t38_6_4_14_a_dead_and_a_refusing_server_at_activation() {
    block_on(async {
        let (dead, refusing) = (
            StubServer::start(StubBehavior::Silent).await,
            StubServer::start(StubBehavior::Down).await,
        );
        let good = good_stub().await;
        // The caller's budget is 10 s and the dead stub's attempt would last 20 s, so a build or a read that waited
        // for the dead stub would run out of the budget, and a slow host (by seconds) cannot make a good answer miss it.
        let budget = ms(10_000);
        let timings = ElectrumPoolTimings {
            establishment: ms(20_000),
            request: ms(6_000),
            call_budget: ms(30_000),
            ..test_timings()
        };
        for order in [ServerOrder::Mixed, ServerOrder::Fixed(vec![0, 1, 2])] {
            for run in 0..20 {
                let client = checked_pool(
                    &[&dead, &refusing, &good],
                    PoolSetup {
                        max_connected: Some(2),
                        order: order.clone(),
                        ..PoolSetup::new(TICKER)
                    },
                    timings.clone(),
                    // The first shuffle leaves the listed order: the good stub ranks last.
                    script_draw(&identity(3), 0.5),
                );
                assert_eq!(
                    ranked_addrs(&client).last(),
                    Some(&good.addr()),
                    "{order:?} run {run}: the good stub ranks last"
                );
                let started = Instant::now();
                client.activation_probe().await.unwrap();
                assert!(
                    snap_of(&client, &good).maintained,
                    "{order:?} run {run}: the set holds the good stub when the build returns"
                );
                client.start_pool(false);
                let electrum = ElectrumClient(client.clone());
                let balance = with_call_budget(budget, electrum.scripthash_get_balance(SCRIPT_HASH).compat())
                    .await
                    .unwrap();
                assert_eq!(balance.confirmed, 7, "{order:?} run {run}");
                assert!(
                    started.elapsed() < budget,
                    "{order:?} run {run}: {:?}",
                    started.elapsed()
                );
            }
        }
        assert!(good.requests(BALANCE) >= 40);
        assert_eq!(dead.requests(BALANCE) + refusing.requests(BALANCE), 0);
    });
}

/// R38.6.4k-R item 3 (the regression behind T38.6.4.14): under `mixed` and `measured` the maintained set is not empty
/// when `activation_probe` returns, although every header answer is still on its way.
#[test]
fn t38_6_4l_2_the_set_is_not_empty_when_the_build_returns_under_a_measured_order() {
    block_on(async {
        for order in [ServerOrder::Mixed, ServerOrder::Measured] {
            let servers = [
                stub_at(300, 100).await,
                stub_at(300, 100).await,
                stub_at(300, 100).await,
            ];
            let client = measured_pool(
                &[&servers[0], &servers[1], &servers[2]],
                Some(2),
                order.clone(),
                lenient(),
                None,
                script_draw(&identity(3), 0.5),
            );
            let started = Instant::now();
            client.activation_probe().await.unwrap();
            assert!(
                started.elapsed() < ms(300),
                "{order:?}: the build waited for a header answer"
            );
            assert!(!maintained(&client).is_empty(), "{order:?}: the set is empty");
            // Each stub still gets exactly one header request: the probe's, not one on joining as well.
            wait_for_probe_end(&client).await;
            for server in &servers {
                assert_eq!(server.requests(HEADERS), 1, "{order:?}");
            }
            // The kept connections were measured: a server that joined at establishment has its answer as a sample.
            assert!(maintained(&client).len() <= 2);
            for server in &servers {
                let state = snap_of(&client, server);
                assert!(state.activation_ms.is_some(), "{order:?}: {state:?}");
                if state.maintained {
                    assert_eq!(state.samples, 1, "{order:?}: {state:?}");
                }
            }
        }
    });
}

/// T38.6.4j.1: with an empty maintained set, `max_connected` 2 and three servers in the visiting order dead (never
/// answers), refusing (fails at once) and good, the good server is asked as soon as the refusing one has failed, not
/// after the dead one's attempt ends, and answers the request.
#[test]
fn t38_6_4j_1_the_retry_is_a_sliding_window() {
    block_on(async {
        let dead = StubServer::start(StubBehavior::Silent).await;
        let refusing = StubServer::start(StubBehavior::Down).await;
        let good = good_stub().await;
        let client = checked_pool(
            &[&dead, &refusing, &good],
            PoolSetup {
                max_connected: Some(2),
                tip_checks: false,
                ..PoolSetup::new(TICKER)
            },
            // The dead server's attempt would end at the establishment bound, 20 s away: a slow host cannot bring the
            // good answer past it.
            ElectrumPoolTimings {
                establishment: ms(20_000),
                request: ms(6_000),
                call_budget: ms(30_000),
                ..test_timings()
            },
            script_draw(&[], 0.5),
        );
        assert!(maintained(&client).is_empty());
        let started = Instant::now();
        let answered = ask(&client, READ).await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(answered, good.addr());
        // The good server answered while the dead one's attempt was still held: the retry did not wait for it, which a
        // failed attempt (a suspension) would show.
        assert!(snap_of(&client, &dead).suspended_until.is_none());
        assert!(elapsed < ms(10_000), "{elapsed:?}");

        // Every server is named once when all of them fail (R38.6.4i), and the call ends within its budget.
        good.set_behavior(StubBehavior::Down).await;
        let client = checked_pool(
            &[&dead, &refusing, &good],
            PoolSetup {
                max_connected: Some(2),
                tip_checks: false,
                ..PoolSetup::new(TICKER)
            },
            ElectrumPoolTimings {
                call_budget: ms(4_000),
                ..test_timings()
            },
            script_draw(&[], 0.5),
        );
        let started = Instant::now();
        let failure = ask(&client, READ).await.unwrap_err();
        assert!(started.elapsed() < ms(4_000), "{:?}", started.elapsed());
        for stub in [&dead, &refusing, &good] {
            assert_eq!(failure.matches(&stub.addr()).count(), 1, "{failure}");
        }
    });
}

/// T38.6.4a.9: with two maintained stubs, one with a smoothed latency and one joined whose header request on joining
/// is not answered yet, every read-only query goes to the first; once the second answers its header request it has a
/// figure and is judged by the limit and the floor of two as usual.
#[test]
fn t38_6_4a_9_a_session_that_has_answered_nothing_takes_no_read() {
    block_on(async {
        let (first, second) = (stub_at(5, 100).await, stub_at(800, 100).await);
        let client = checked_pool(
            &[&first, &second],
            PoolSetup {
                near_factor: super::electrum_measure::NEAR_FACTOR_DEFAULT,
                ..PoolSetup::new("NOFIGURE")
            },
            lenient(),
            script_draw(&[], 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client).len(), 2);
        wait_until("the first stub's figure", || snap_of(&client, &first).samples == 1).await;
        // The second stub's header request is still unanswered: no figure, no height.
        let state = snap_of(&client, &second);
        assert_eq!((state.samples, state.height), (0, None), "{state:?}");
        let answered = answered_by(&client, 10).await;
        assert!(answered.iter().all(|addr| *addr == first.addr()), "{answered:?}");
        assert_eq!(second.requests(READ), 0);

        // The answer is a sample, so the second stub has a figure at once. It is far, but with two maintained
        // sessions the floor of two keeps both near: reads take turns again.
        wait_until("the second stub's figure", || snap_of(&client, &second).samples == 1).await;
        let figure = snap_of(&client, &second).smoothed_ms.unwrap();
        assert!(figure >= 800., "{figure}");
        let answered = answered_by(&client, 10).await;
        assert!(answered.contains(&second.addr()), "{answered:?}");
    });
}

// ---- CRD ch.38 R38.6.4o item 12-13: a disagreement about the chain -----------------------------------------------

/// The activation of a pool as the builder runs it: the probe, then the judgment of item 12.
async fn activate_judged(client: &Arc<ElectrumClientImpl>) -> Result<(), String> {
    client.activation_probe().await?;
    client.judge_activation().await
}

/// A pool of `servers` with the tip checks on, in the listed order, for the tests of the disagreement.
///
/// The activation window is 5 s: with every stub answering, the judgment ends when the last header has come and the
/// comparisons have ended, so the window is only the upper bound of that wait, and a slow host does not make the
/// judgment end before a stub has answered. The tests of a stub that does not answer have their own pool.
fn agreement_pool(ticker: &'static str, servers: &[&StubServer], tip_checks: bool) -> Arc<ElectrumClientImpl> {
    checked_pool(
        servers,
        PoolSetup {
            tip_checks,
            ..PoolSetup::new(ticker)
        },
        ElectrumPoolTimings {
            activation_window: ms(5_000),
            ..roomy()
        },
        script_draw(&[], 0.5),
    )
}

/// T38.6.4o.6: with three stubs at H + 1,000,000, H and H the activation fails with the error of item 12 naming all
/// three; a stub at H + T does not fail it; with the tip checks off the first case activates.
#[test]
fn t38_6_4o_6_a_far_ahead_server_fails_the_activation() {
    block_on(async {
        const H: u64 = 700_000;
        let (liar, x, y) = (
            stub_at(5, H + 1_000_000).await,
            stub_at(5, H).await,
            stub_at(5, H).await,
        );
        for stub in [&liar, &x, &y] {
            stub.set_default_block_header("aa");
        }
        let client = agreement_pool("FARAHEAD", &[&liar, &x, &y], true);
        let error = activate_judged(&client).await.unwrap_err();
        let expected = format!(
            "FARAHEAD: the Electrum servers disagree about the chain ({} at {}, {} at {}, {} at {}; tolerance 1 blocks; a server stayed more than 1 blocks ahead for 1 s). The node cannot tell which one is right; check the servers or remove the wrong ones from the coin's list",
            liar.addr(),
            H + 1_000_000,
            x.addr(),
            H,
            y.addr(),
            H
        );
        assert_eq!(error, expected);

        // A stub at H + T (T = 1 without avg_blocktime) does not fail it.
        let (near, x, y) = (stub_at(5, H + 1).await, stub_at(5, H).await, stub_at(5, H).await);
        for stub in [&near, &x, &y] {
            stub.set_default_block_header("aa");
        }
        activate_judged(&agreement_pool("NEARAHEAD", &[&near, &x, &y], true))
            .await
            .unwrap();

        // With the tip checks off the first case activates.
        let (liar, x, y) = (
            stub_at(5, H + 1_000_000).await,
            stub_at(5, H).await,
            stub_at(5, H).await,
        );
        activate_judged(&agreement_pool("CHECKSOFF", &[&liar, &x, &y], false))
            .await
            .unwrap();
    });
}

/// T38.6.4o.8: with three stubs at one height, two answering the same header at H - T and one other bytes there, the
/// activation fails; with three that differ only in the header at H and agree at H - T it succeeds and no stub is
/// excluded for it.
#[test]
fn t38_6_4o_8_different_headers_fail_the_activation_only_below_the_tip() {
    block_on(async {
        const H: u64 = 1_000;
        let stubs = [stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H).await];
        stubs[0].set_block_header(H - 1, "bb");
        stubs[1].set_block_header(H - 1, "aa");
        stubs[2].set_block_header(H - 1, "aa");
        let error = activate_judged(&agreement_pool("DIFFBELOW", &[&stubs[0], &stubs[1], &stubs[2]], true))
            .await
            .unwrap_err();
        assert!(
            error.starts_with("DIFFBELOW: the Electrum servers disagree about the chain ("),
            "{error}"
        );

        let stubs = [stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H).await];
        for (stub, tip_header) in stubs.iter().zip(["aa", "bb", "cc"]) {
            stub.set_default_block_header("dd");
            stub.set_header_hex(tip_header);
        }
        let client = agreement_pool("DIFFTIP", &[&stubs[0], &stubs[1], &stubs[2]], true);
        activate_judged(&client).await.unwrap();
        assert!(client.chain_disagreement().is_none());
    });
}

/// T38.6.4o.12: with two stubs at H and H - 1000 that answer the same header at H - 1000 - T the activation succeeds,
/// every read goes to the higher stub and the lower is out of date as behind; with different headers there it fails.
#[test]
fn t38_6_4o_12_two_servers_stale_or_diverged() {
    block_on(async {
        const H: u64 = 5_000;
        let (high, low) = (stub_at(5, H).await, stub_at(5, H - 1_000).await);
        high.set_default_block_header("aa");
        low.set_default_block_header("aa");
        let client = agreement_pool("TWOSTALE", &[&low, &high], true);
        activate_judged(&client).await.unwrap();
        client.pool.run_pass().await;
        wait_until("the heights", || {
            snap_of(&client, &high).height.is_some() && snap_of(&client, &low).height.is_some()
        })
        .await;
        let answered = answered_by(&client, 10).await;
        assert!(answered.iter().all(|addr| *addr == high.addr()), "{answered:?}");
        assert_eq!(view_of(&client, &low).out_of_date, Some("behind"));

        let (high, low) = (stub_at(5, H).await, stub_at(5, H - 1_000).await);
        high.set_default_block_header("aa");
        low.set_default_block_header("bb");
        let error = activate_judged(&agreement_pool("TWODIVERGED", &[&low, &high], true))
            .await
            .unwrap_err();
        assert!(error.contains(&high.addr()) && error.contains(&low.addr()), "{error}");
    });
}

/// T38.6.4o.13: with three stubs, one of them silent, the activation judges the other two and returns within the
/// window of its first connection, and the silent stub is not named in the error.
///
/// The silent stub's own attempt is made to last far longer than the window (20 s against 1 s), so a host that is
/// slow by seconds cannot move one end past the other. The activation must not wait for it: it ends while the
/// attempt is still held, which is the state looked at, and a long way inside the end of that attempt.
#[test]
fn t38_6_4o_13_the_activation_window_does_not_wait_for_a_silent_server() {
    block_on(async {
        const H: u64 = 1_000;
        let timings = ElectrumPoolTimings {
            activation_window: ms(1_000),
            establishment: ms(20_000),
            call_budget: ms(20_000),
            ..test_timings()
        };
        let pool = |ticker: &'static str, servers: &[&StubServer]| {
            checked_pool(
                servers,
                PoolSetup {
                    tip_checks: true,
                    ..PoolSetup::new(ticker)
                },
                timings.clone(),
                script_draw(&[], 0.5),
            )
        };
        let silent = StubServer::start(StubBehavior::Silent).await;
        let (x, y) = (stub_at(5, H).await, stub_at(5, H).await);
        x.set_default_block_header("aa");
        y.set_default_block_header("bb");
        let client = pool("WINDOW", &[&silent, &x, &y]);
        let started = Instant::now();
        let error = activate_judged(&client).await.unwrap_err();
        // The silent stub's attempt is still held: the activation did not wait for it to end.
        assert!(
            !client.pool.probe_ended(),
            "the activation waited for the silent server"
        );
        assert!(started.elapsed() < ms(10_000), "{:?}", started.elapsed());
        assert!(error.contains(&x.addr()) && error.contains(&y.addr()), "{error}");
        assert!(!error.contains(&silent.addr()), "{error}");

        // Agreeing servers activate in the same time.
        y.set_default_block_header("aa");
        let client = pool("WINDOW2", &[&silent, &x, &y]);
        let started = Instant::now();
        activate_judged(&client).await.unwrap();
        assert!(
            !client.pool.probe_ended(),
            "the activation waited for the silent server"
        );
        assert!(started.elapsed() < ms(10_000), "{:?}", started.elapsed());
    });
}

/// T38.6.4o.14: with three maintained stubs at H, when one moves to H + T + 1 the coin enters the disagreement state
/// with one ERROR line and `electrum_servers` shows it; when the others reach that height it ends with one WARN line.
#[test]
fn t38_6_4o_14_the_disagreement_state_after_activation() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "DISAGREE";
        let stubs = [stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H).await];
        for stub in &stubs {
            stub.set_default_block_header("aa");
        }
        let client = agreement_pool(ticker, &[&stubs[0], &stubs[1], &stubs[2]], true);
        activate_judged(&client).await.unwrap();
        client.pool.run_pass().await;
        wait_until("the heights", || {
            stubs.iter().all(|s| snap_of(&client, s).height.is_some())
        })
        .await;
        assert!(client.chain_disagreement().is_none());

        stubs[0].set_tip(H + 2);
        wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;
        let error = client.chain_disagreement().unwrap();
        assert!(
            error.starts_with(&format!("{ticker}: the Electrum servers disagree about the chain (")),
            "{error}"
        );
        assert!(
            error.contains("New orders, swaps and withdrawals are refused until they agree again"),
            "{error}"
        );
        assert_eq!(client.servers_view().chain_disagreement, Some(error.clone()));
        if capturing {
            use crate::eth::alloy_compat::transport::test_support::captured_log_lines;
            let errors: Vec<String> = captured_log_lines()
                .into_iter()
                .filter(|line| line.starts_with(&format!("ERROR {ticker}: ")))
                .collect();
            assert_eq!(errors, vec![format!("ERROR {error}")]);
        }
        // Balance and other reads keep working.
        ask(&client, READ).await.unwrap();

        stubs[1].set_tip(H + 2);
        stubs[2].set_tip(H + 2);
        wait_until("the end of the state", || client.chain_disagreement().is_none()).await;
        assert!(client.servers_view().chain_disagreement.is_none());
        if capturing {
            let agree = format!("WARN {ticker}: the Electrum servers agree about the chain again");
            // The capture of the log may trail the line by a moment.
            wait_until("the log line", || warn_lines(ticker).iter().any(|line| *line == agree)).await;
            let lines = warn_lines(ticker);
            assert_eq!(lines.iter().filter(|line| **line == agree).count(), 1, "{lines:?}");
        }
    });
}

/// T38.6.4o.15: a coin activated with two servers, and with one, logs the WARN of item 13 once; with three it does
/// not, and it is logged whatever the switch says.
#[test]
fn t38_6_4o_15_fewer_than_three_servers_are_flagged() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let stubs = [stub_at(5, 100).await, stub_at(5, 100).await, stub_at(5, 100).await];
        for (ticker, count, tip_checks) in [("FEWTWO", 2, true), ("FEWONE", 1, false), ("FEWTHREE", 3, true)] {
            let servers: Vec<&StubServer> = stubs.iter().take(count).collect();
            let client = agreement_pool(ticker, &servers, tip_checks);
            client.activation_probe().await.unwrap();
            if capturing {
                let lines = warn_lines(ticker);
                if count < 3 {
                    assert_eq!(lines, vec![format!(
                        "WARN {ticker}: only {count} Electrum servers are listed; with fewer than three the node cannot always tell a stale server from one on another chain"
                    )]);
                } else {
                    assert!(lines.is_empty(), "{lines:?}");
                }
            }
        }
    });
}

/// T38.6.4o.16: two servers compared once are not compared again within the limit unless one of their heights moved
/// by more than T.
#[test]
fn t38_6_4o_16_a_pair_is_compared_at_most_once_per_limit() {
    block_on(async {
        const H: u64 = 5_000;
        let (high, low) = (stub_at(5, H).await, stub_at(5, H - 1_000).await);
        high.set_default_block_header("aa");
        low.set_default_block_header("aa");
        let client = agreement_pool("LIMIT", &[&low, &high], true);
        activate_judged(&client).await.unwrap();
        assert_eq!(
            (
                high.requests("blockchain.block.header"),
                low.requests("blockchain.block.header")
            ),
            (1, 1)
        );
        // Judged again at once: the pair was compared a moment ago, nothing moved.
        client.judge_activation().await.unwrap();
        assert_eq!(
            (
                high.requests("blockchain.block.header"),
                low.requests("blockchain.block.header")
            ),
            (1, 1)
        );
        // One height moves by more than T: compared again.
        client.pool.run_pass().await;
        wait_until("the heights", || {
            snap_of(&client, &high).height.is_some() && snap_of(&client, &low).height.is_some()
        })
        .await;
        high.set_tip(H + 10);
        wait_until("the new height", || snap_of(&client, &high).height == Some(H + 10)).await;
        client.judge_activation().await.unwrap();
        assert_eq!(
            (
                high.requests("blockchain.block.header"),
                low.requests("blockchain.block.header")
            ),
            (2, 2)
        );
    });
}

/// T38.6.4o item 7 (notifications): two maintained stubs that report the same height with different header bytes start a
/// comparison once both are T above it. If they agree at that height there is no state; if they differ there the coin
/// enters the disagreement state.
#[test]
fn t38_6_4o_7_different_headers_in_notifications_start_a_comparison() {
    block_on(async {
        const H: u64 = 1_000;
        for (ticker, diverge) in [("NOTIFYAGREE", false), ("NOTIFYDIVERGE", true)] {
            let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
            // The tips differ in their bytes; below the tip the two either agree or not.
            a.set_header_hex("aa");
            b.set_header_hex("bb");
            a.set_default_block_header("dd");
            b.set_default_block_header("dd");
            if diverge {
                a.set_block_header(H, "e1");
                b.set_block_header(H, "e2");
            }
            let client = agreement_pool(ticker, &[&a, &b], true);
            client.start_pool(false);
            wait_until("the heights", || {
                snap_of(&client, &a).height.is_some() && snap_of(&client, &b).height.is_some()
            })
            .await;
            // A race at the tip is no state, and nothing is compared before both are T above the height.
            assert!(client.chain_disagreement().is_none());
            assert_eq!(
                a.requests("blockchain.block.header") + b.requests("blockchain.block.header"),
                0
            );
            // Both move on: the pair is compared at H.
            a.set_tip(H + 2);
            b.set_tip(H + 2);
            if diverge {
                wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;
            } else {
                wait_until("the comparison", || a.requests("blockchain.block.header") >= 1).await;
                Timer::sleep(0.2).await;
                assert!(client.chain_disagreement().is_none());
            }
        }
    });
}

/// A header of `base` (one byte repeated over the 80 bytes of the base header) followed by `tail` (bytes after it, as
/// a merged-mining proof carries them), in hex.
fn header_with_tail(base: u8, tail: &[u8]) -> String {
    let mut bytes = vec![base; super::electrum_measure::BASE_HEADER_LEN];
    bytes.extend_from_slice(tail);
    hex::encode(bytes)
}

/// T38.6.4o.17 (items 7 and 12, merged-mining headers): two servers that answer the same 80-byte base header with
/// different bytes after it, in their tip notifications and below the tip, name the same block. The activation
/// succeeds, the comparison that the different tip bytes start finds no difference, and the coin never enters the
/// disagreement state; with two servers far apart the higher one is used. A difference inside the 80 bytes still
/// enters the state.
#[test]
fn t38_6_4o_17_merged_mining_proof_bytes_are_not_a_different_chain() {
    block_on(async {
        const H: u64 = 1_000;
        let proof_a = header_with_tail(0x11, &[0xab; 20]);
        let proof_b = header_with_tail(0x11, &[0xcd; 38]);
        for (ticker, base_b, diverge) in [("AUXSAME", 0x11u8, false), ("AUXBASEDIFF", 0x12u8, true)] {
            let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
            let other = header_with_tail(base_b, &[0xcd; 38]);
            // The tips carry the same block with different proof bytes, as do the headers below the tip.
            a.set_header_hex(&proof_a);
            b.set_header_hex(&proof_b);
            a.set_default_block_header(&proof_a);
            b.set_default_block_header(if diverge { &other } else { &proof_b });
            let client = agreement_pool(ticker, &[&a, &b], true);
            if diverge {
                // The comparison at activation already finds the different base header.
                let error = activate_judged(&client).await.unwrap_err();
                assert!(error.contains(&a.addr()) && error.contains(&b.addr()), "{error}");
                continue;
            }
            activate_judged(&client).await.unwrap();
            client.start_pool(false);
            wait_until("the heights", || {
                snap_of(&client, &a).height.is_some() && snap_of(&client, &b).height.is_some()
            })
            .await;
            assert!(client.chain_disagreement().is_none());
            // Both move on past T: a pair noted from different tip bytes would be compared now; none is noted, and a
            // comparison that runs finds the same block.
            a.set_tip(H + 2);
            b.set_tip(H + 2);
            wait_until("the new heights", || {
                snap_of(&client, &a).height == Some(H + 2) && snap_of(&client, &b).height == Some(H + 2)
            })
            .await;
            Timer::sleep(0.3).await;
            assert!(client.chain_disagreement().is_none());
            assert!(client.servers_view().chain_disagreement.is_none());
        }

        // Two servers far apart with different proof bytes below the tip: a stale server on the same chain.
        let (high, low) = (stub_at(5, H + 1_000).await, stub_at(5, H).await);
        high.set_default_block_header(&proof_a);
        low.set_default_block_header(&proof_b);
        let client = agreement_pool("AUXSTALE", &[&low, &high], true);
        activate_judged(&client).await.unwrap();
        assert!(high.requests("blockchain.block.header") >= 1 && low.requests("blockchain.block.header") >= 1);
        assert!(client.chain_disagreement().is_none());
    });
}

/// T38.6.4o.19 (D38.6.4o.15): after activation, a server far ahead for less than the confirmation period puts the coin
/// into no disagreement state and logs no ERROR line; one that stays far ahead puts it into the state only once the
/// period has passed.
#[test]
fn t38_6_4o_19_a_short_lead_is_no_disagreement() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "BURST";
        let stubs = [stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H).await];
        for stub in &stubs {
            stub.set_default_block_header("aa");
        }
        // The confirmation period is long enough that a burst of a tenth of it cannot grow into a lasting lead because
        // the host is slow: the period is 1.5 s, the burst 0.1 s.
        let client = checked_pool(
            &[&stubs[0], &stubs[1], &stubs[2]],
            PoolSetup::new(ticker),
            ElectrumPoolTimings {
                confirm_floor: ms(1_500),
                ..test_timings()
            },
            script_draw(&[], 0.5),
        );
        activate_judged(&client).await.unwrap();
        client.pool.run_pass().await;
        wait_until("the heights", || {
            stubs.iter().all(|stub| snap_of(&client, stub).height.is_some())
        })
        .await;
        let period = client.pool.confirm_period();
        assert!((period - 1.5).abs() < 1e-9, "{period}");

        // A burst: one server leads by more than T for less than the period, then the others catch up.
        stubs[0].set_tip(H + 5);
        wait_until("the lead", || snap_of(&client, &stubs[0]).height == Some(H + 5)).await;
        let started = Instant::now();
        while started.elapsed() < ms(100) {
            assert!(client.chain_disagreement().is_none());
            Timer::sleep(0.01).await;
        }
        stubs[1].set_tip(H + 5);
        stubs[2].set_tip(H + 5);
        wait_until("the others", || {
            stubs.iter().all(|stub| snap_of(&client, stub).height == Some(H + 5))
        })
        .await;
        Timer::sleep(0.3).await;
        assert!(client.chain_disagreement().is_none());
        assert!(client.servers_view().chain_disagreement.is_none());

        // A lead that lasts: the state begins only after the period.
        stubs[0].set_tip(H + 10);
        wait_until("the second lead", || snap_of(&client, &stubs[0]).height == Some(H + 10)).await;
        let started = Instant::now();
        assert!(client.chain_disagreement().is_none());
        wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;
        assert!(started.elapsed() >= ms(1_125), "{:?}", started.elapsed());
        if capturing {
            let errors = error_lines(ticker);
            assert_eq!(errors.len(), 1, "{errors:?}");
        }
    });
}

/// T38.6.4o.20 (D38.6.4o.15): after activation, two servers found at different headers that agree when they are
/// compared again after the confirmation period put the coin into no disagreement state; a difference that is still
/// there then does, and not before the period has passed.
#[test]
fn t38_6_4o_20_a_divergence_is_confirmed_by_a_second_comparison() {
    block_on(async {
        const H: u64 = 1_000;
        for (ticker, lasting) in [("REORGSHORT", false), ("REORGLASTS", true)] {
            let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
            a.set_header_hex("aa");
            b.set_header_hex("bb");
            for stub in [&a, &b] {
                stub.set_default_block_header("dd");
            }
            a.set_block_header(H, "e1");
            b.set_block_header(H, "e2");
            let client = agreement_pool(ticker, &[&a, &b], true);
            client.start_pool(false);
            wait_until("the heights", || {
                snap_of(&client, &a).height.is_some() && snap_of(&client, &b).height.is_some()
            })
            .await;
            a.set_tip(H + 2);
            b.set_tip(H + 2);
            // The first comparison finds the difference: no state yet, and a wake is scheduled for the end of the
            // pair's period.
            wait_until("the difference", || {
                assert!(client.chain_disagreement().is_none());
                client.pool.confirm_wakes() >= 1
            })
            .await;
            let found = Instant::now();
            let asked = a.requests("blockchain.block.header");
            if !lasting {
                // A short reorg: the servers agree at H before the second look.
                a.set_block_header(H, "5a5e");
                b.set_block_header(H, "5a5e");
                wait_until("the second comparison", || {
                    a.requests("blockchain.block.header") > asked
                })
                .await;
                Timer::sleep(0.2).await;
                assert!(client.chain_disagreement().is_none());
                continue;
            }
            wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;
            assert!(found.elapsed() >= ms(100), "{:?}", found.elapsed());
            assert!(a.requests("blockchain.block.header") > asked);
        }
    });
}

/// T38.6.4o.22 (D38.6.4o.15): when the re-comparison that would confirm a divergence goes unanswered,
/// the pair stays unconfirmed, the coin enters no state, and no further wake is scheduled for the past period end.
#[test]
fn t38_6_4o_22_an_unanswered_second_comparison_schedules_no_repeated_wakes() {
    block_on(async {
        const H: u64 = 1_000;
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_header_hex("aa");
        b.set_header_hex("bb");
        for stub in [&a, &b] {
            stub.set_default_block_header("dd");
        }
        a.set_block_header(H, "e1");
        b.set_block_header(H, "e2");
        let client = agreement_pool("NOANSWER", &[&a, &b], true);
        client.start_pool(false);
        wait_until("the heights", || {
            snap_of(&client, &a).height.is_some() && snap_of(&client, &b).height.is_some()
        })
        .await;
        a.set_tip(H + 2);
        b.set_tip(H + 2);
        // The first comparison finds the difference: the pair waits for its confirmation, and a wake is scheduled for
        // the end of its period.
        wait_until("the difference", || {
            assert!(client.chain_disagreement().is_none());
            client.pool.confirm_wakes() >= 1
        })
        .await;
        // From now on one server answers the header request with an error: the second comparison is not judged.
        b.set_error("blockchain.block.header", "unavailable");
        let asked = b.requests("blockchain.block.header");
        wait_until("the second comparison", || {
            b.requests("blockchain.block.header") > asked
        })
        .await;
        // A failed request can close the connection; join both again, so that the pair is judged while it is past its
        // period end and unanswered.
        client.pool.run_pass().await;
        wait_until("both connections again", || {
            snap_of(&client, &a).height == Some(H + 2) && snap_of(&client, &b).height == Some(H + 2)
        })
        .await;
        let wakes = client.pool.confirm_wakes();
        // Keep looking at the state well past the period end, as orders and withdrawals would.
        let period = client.pool.confirm_period();
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs_f64(period + 0.5) {
            assert!(client.chain_disagreement().is_none());
            Timer::sleep(0.01).await;
        }
        assert!(
            client.pool.confirm_wakes() <= wakes + 1,
            "{} wakes after {wakes}",
            client.pool.confirm_wakes()
        );
        assert!(client.servers_view().chain_disagreement.is_none());
    });
}

/// T38.6.4o.21 (D38.6.4o.15): the confirmation period is two block times and at least the floor of 60 s.
#[test]
fn t38_6_4o_21_the_confirmation_period() {
    let stub_free = |block_interval: Option<Duration>| {
        let client = checked_pool(
            &[],
            PoolSetup {
                block_interval,
                ..PoolSetup::new("PERIOD")
            },
            ElectrumPoolTimings::default(),
            script_draw(&[], 0.5),
        );
        client.pool.confirm_period()
    };
    assert_eq!(stub_free(None), 60.);
    assert_eq!(stub_free(Some(Duration::from_secs(10))), 60.);
    assert_eq!(stub_free(Some(Duration::from_secs(60))), 120.);
    assert_eq!(stub_free(Some(Duration::from_secs(600))), 1200.);
}

/// R38.6.4o item 12 (the window): a comparison that is slower than the activation window is not dropped. The
/// activation judges at the window's end without it, the comparison finishes and records its result, and a later due
/// comparison still runs (the running count is back at 0).
#[test]
fn t38_6_4o_12_a_comparison_slower_than_the_window_is_not_dropped() {
    block_on(async {
        const H: u64 = 5_000;
        let (high, low) = (stub_at(5, H).await, stub_at(5, H - 1_000).await);
        for stub in [&high, &low] {
            stub.set_default_block_header("aa");
            stub.set_reply_delay("blockchain.block.header", ms(700));
        }
        // The request bound is wider than the comparison, so its answer is not cut off.
        let client = checked_pool(
            &[&low, &high],
            PoolSetup::new("SLOWCMP"),
            ElectrumPoolTimings {
                request: ms(2_000),
                ..test_timings()
            },
            script_draw(&[], 0.5),
        );
        let started = Instant::now();
        // The window is 300 ms; the comparison takes 700 ms.
        activate_judged(&client).await.unwrap();
        assert!(started.elapsed() < ms(600), "{:?}", started.elapsed());
        assert_eq!(client.pool.comparisons_running(), 1);
        wait_until("the late comparison", || client.pool.comparisons_running() == 0).await;
        // Its result was recorded: judged again, nothing is sent.
        client.judge_activation().await.unwrap();
        let counts = |s: &StubServer| s.requests("blockchain.block.header");
        assert_eq!((counts(&high), counts(&low)), (1, 1));
        // A later due comparison still runs: one height moves by more than T.
        high.set_tip(H + 10);
        wait_until("the new height", || snap_of(&client, &high).height == Some(H + 10)).await;
        client.judge_activation().await.unwrap();
        wait_until("the second comparison", || {
            counts(&high) == 2 && client.pool.comparisons_running() == 0
        })
        .await;
        assert_eq!(counts(&low), 2);
    });
}

/// R38.6.4o item 12 (the state ends): a pair found to differ is compared again at the same height once the limit has
/// passed, so when the fork has resolved the state ends, with one WARN line.
#[test]
fn t38_6_4o_12_a_resolved_fork_ends_the_state() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "FORKEND";
        let (a, b) = (stub_at(5, H).await, stub_at(5, H).await);
        a.set_header_hex("aa");
        b.set_header_hex("bb");
        for stub in [&a, &b] {
            stub.set_default_block_header("dd");
        }
        a.set_block_header(H, "e1");
        b.set_block_header(H, "e2");
        let client = checked_pool(
            &[&a, &b],
            PoolSetup::new(ticker),
            ElectrumPoolTimings {
                compare_limit: ms(300),
                ..test_timings()
            },
            script_draw(&[], 0.5),
        );
        client.start_pool(false);
        wait_until("the heights", || {
            snap_of(&client, &a).height.is_some() && snap_of(&client, &b).height.is_some()
        })
        .await;
        a.set_tip(H + 2);
        b.set_tip(H + 2);
        wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;

        // The fork resolves: both answer the same header at H. After the limit the pair is compared again.
        a.set_block_header(H, "5a5e");
        b.set_block_header(H, "5a5e");
        wait_until("the end of the state", || client.chain_disagreement().is_none()).await;
        if capturing {
            let agree = format!("WARN {ticker}: the Electrum servers agree about the chain again");
            let lines = warn_lines(ticker);
            assert_eq!(lines.iter().filter(|line| **line == agree).count(), 1, "{lines:?}");
        }
    });
}

// ---- CRD ch.38 §38.5C: the listing a history collector may judge by ------------------------------------------------

const GET_HISTORY: &str = "blockchain.scripthash.get_history";

/// The decision over injected inputs: only an up-to-date maintained server on a coin whose servers agree gives its tip.
#[test]
fn t38_5c_listing_tip_decision_over_injected_inputs() {
    use super::electrum_pool::qualifying_listing_tip;
    assert_eq!(qualifying_listing_tip(false, Some(true), Some(7)), Some(7));
    // An out-of-date server.
    assert_eq!(qualifying_listing_tip(false, Some(false), Some(7)), None);
    // A server that is not a maintained connection was not judged.
    assert_eq!(qualifying_listing_tip(false, None, Some(7)), None);
    // The disagreement state, whatever the server.
    assert_eq!(qualifying_listing_tip(true, Some(true), Some(7)), None);
    // No tip known.
    assert_eq!(qualifying_listing_tip(false, Some(true), None), None);
}

/// A listing answered by the only connected server carries its tip, and a second one after a new block carries the
/// next tip: two listings one block apart, which the absence rule needs.
#[test]
fn t38_5c_one_connected_server_gives_its_tip_for_each_listing() {
    block_on(async {
        const H: u64 = 1_000;
        let server = stub_at(5, H).await;
        server.set_result(GET_HISTORY, json!([]));
        let client = agreement_pool("LST1", &[&server], true);
        join_with_heights(&client, &[&server]).await;
        let client = ElectrumClient(client);

        let (_, first) = client.scripthash_get_history_for_absence("aa").await.unwrap();
        assert_eq!(first, Some(H));
        server.push_header(H + 1);
        wait_until("the new tip", || snap_of(&client, &server).height == Some(H + 1)).await;
        let (_, second) = client.scripthash_get_history_for_absence("aa").await.unwrap();
        assert_eq!(second, Some(H + 1));

        // The rule: absent from both listings, one block apart, removes.
        let hash = H256Json::from([9u8; 32]);
        let listed = std::collections::HashSet::new();
        let mut marks = crate::history_absence::AbsenceMarks::default();
        assert!(marks.judge(first.unwrap(), &listed, vec![hash]).is_empty());
        assert_eq!(marks.judge(second.unwrap(), &listed, vec![hash]), vec![hash]);
    });
}

/// A listing from an out-of-date server carries no tip, and the same server carries one again when it is up to date.
#[test]
fn t38_5c_a_listing_from_an_out_of_date_server_carries_no_tip() {
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "LST2";
        let (a, b, c) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H - 4).await);
        for server in [&a, &b, &c] {
            server.set_result(GET_HISTORY, json!([]));
        }
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new(ticker)
            },
            quiet_timings(),
            script_draw(&[], 0.5),
        );
        join_with_heights(&client, &[&a, &b, &c]).await;
        assert_eq!(view_of(&client, &c).out_of_date, Some("behind"));

        assert_eq!(client.pool.listing_tip_of(&a.addr()), Some(H));
        assert_eq!(client.pool.listing_tip_of(&c.addr()), None);

        // Asked through the client, the listing is answered by an up-to-date server (the out-of-date one is tried last).
        let client_api = ElectrumClient(client.clone());
        for _ in 0..10 {
            let (_, tip) = client_api.scripthash_get_history_for_absence("aa").await.unwrap();
            assert_eq!(tip, Some(H));
        }
        assert_eq!(c.requests(GET_HISTORY), 0);

        c.set_tip(H);
        wait_until("the stub to be up to date again", || {
            view_of(&client, &c).out_of_date.is_none()
        })
        .await;
        assert_eq!(client.pool.listing_tip_of(&c.addr()), Some(H));
    });
}

/// No listing carries a tip while the coin is in the disagreement state, and one does again after it ends.
#[test]
fn t38_5c_no_listing_carries_a_tip_in_the_disagreement_state() {
    block_on(async {
        const H: u64 = 1_000;
        let stubs = [stub_at(5, H).await, stub_at(5, H).await, stub_at(5, H).await];
        for stub in &stubs {
            stub.set_default_block_header("aa");
            stub.set_result(GET_HISTORY, json!([]));
        }
        let client = agreement_pool("LST3", &[&stubs[0], &stubs[1], &stubs[2]], true);
        activate_judged(&client).await.unwrap();
        client.pool.run_pass().await;
        wait_until("the heights", || {
            stubs.iter().all(|s| snap_of(&client, s).height.is_some())
        })
        .await;
        let api = ElectrumClient(client.clone());
        assert_eq!(api.scripthash_get_history_for_absence("aa").await.unwrap().1, Some(H));

        stubs[0].set_tip(H + 2);
        wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;
        assert_eq!(api.scripthash_get_history_for_absence("aa").await.unwrap().1, None);

        stubs[1].set_tip(H + 2);
        stubs[2].set_tip(H + 2);
        wait_until("the end of the state", || client.chain_disagreement().is_none()).await;
        assert_eq!(
            api.scripthash_get_history_for_absence("aa").await.unwrap().1,
            Some(H + 2)
        );
    });
}

// ---- CRD ch.38 R38.6.4o item 12, status note of 2026-12-02: the re-check at activation -----------------------------

/// A pool of `servers` (listed order, tip checks on, T = 1) whose re-check bound is `recheck`.
fn recheck_pool(ticker: &'static str, servers: &[&StubServer], recheck: Duration) -> Arc<ElectrumClientImpl> {
    checked_pool(
        servers,
        PoolSetup::new(ticker),
        ElectrumPoolTimings {
            activation_recheck: recheck,
            // Every stub answers, so the window is only the upper bound of the wait for the first judgment (see
            // `agreement_pool`).
            activation_window: ms(5_000),
            ..roomy()
        },
        script_draw(&[], 0.5),
    )
}

/// Three stubs on one chain: the first `lead` blocks above `H`, the others at `H`; every header at a height is the same
/// bytes on all of them.
async fn far_ahead_stubs(lead: u64) -> [StubServer; 3] {
    const H: u64 = 1_000;
    let stubs = [stub_at(5, H + lead).await, stub_at(5, H).await, stub_at(5, H).await];
    for stub in &stubs {
        stub.set_default_block_header("aa");
    }
    stubs
}

/// T38.6.4o.25: with three stubs on one chain, two at H and one at H + T + 2, the two reaching H + T + 2 after the
/// first judgment lets the activation succeed well before the bound; the far-ahead stub was asked for the header at
/// H - T.
#[test]
fn t38_6_4o_25_a_lead_that_ends_lets_the_activation_pass() {
    block_on(async {
        const H: u64 = 1_000;
        let [far, x, y] = far_ahead_stubs(3).await;
        let client = recheck_pool("RECHECK25", &[&far, &x, &y], Duration::from_secs(10));
        let started = Instant::now();
        let moved = std::sync::atomic::AtomicBool::new(false);
        let observer = async {
            wait_until("the far server to be asked for the header at H - T", || {
                far.request_params(BLOCK_HEADER).contains(&json!([H - 1]))
            })
            .await;
            // The first judgment is made when the comparison has ended; the pause lets the judgment, which looks
            // every 10 ms, come to its end before the others move.
            wait_until("the comparison to end", || {
                client.pool.probe_ended() && client.pool.comparisons_running() == 0
            })
            .await;
            Timer::sleep(0.3).await;
            x.set_tip(H + 3);
            y.set_tip(H + 3);
            moved.store(true, AtomicOrdering::SeqCst);
        };
        let activation = async {
            let result = activate_judged(&client).await;
            (result, moved.load(AtomicOrdering::SeqCst))
        };
        let ((result, moved_when_done), _) = futures::future::join(activation, observer).await;
        result.unwrap();
        // The activation did not end at the first judgment: it waited for the lead to end.
        assert!(moved_when_done, "the activation did not wait for the lead to end");
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(client.chain_disagreement().is_none());
    });
}

/// T38.6.4o.26: with the same stubs and the two staying at H, the activation fails when the bound has passed and not
/// before, with the activation error whose parenthesis ends with the stayed-ahead clause.
#[test]
fn t38_6_4o_26_a_lead_that_stays_fails_the_activation_at_the_bound() {
    block_on(async {
        const H: u64 = 1_000;
        let [far, x, y] = far_ahead_stubs(3).await;
        let client = recheck_pool("RECHECK26", &[&far, &x, &y], Duration::from_secs(1));
        client.activation_probe().await.unwrap();
        let started = Instant::now();
        let error = client.judge_activation().await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(1),
            "failed before the bound: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        assert_eq!(
            error,
            format!(
                "RECHECK26: the Electrum servers disagree about the chain ({} at {}, {} at {}, {} at {}; tolerance 1 blocks; a server stayed more than 1 blocks ahead for 1 s). The node cannot tell which one is right; check the servers or remove the wrong ones from the coin's list",
                far.addr(),
                H + 3,
                x.addr(),
                H,
                y.addr(),
                H
            )
        );
    });
}

/// T38.6.4o.27: with the same heights and the far-ahead stub answering another header at H - T, the activation fails
/// before the bound with the activation error as it was.
#[test]
fn t38_6_4o_27_a_far_ahead_server_on_another_chain_fails_at_once() {
    block_on(async {
        const H: u64 = 1_000;
        let [far, x, y] = far_ahead_stubs(3).await;
        far.set_block_header(H - 1, "bb");
        let client = recheck_pool("RECHECK27", &[&far, &x, &y], Duration::from_secs(10));
        let started = Instant::now();
        let error = activate_judged(&client).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert_eq!(
            error,
            format!(
                "RECHECK27: the Electrum servers disagree about the chain ({} at {}, {} at {}, {} at {}; tolerance 1 blocks). The node cannot tell which one is right; check the servers or remove the wrong ones from the coin's list",
                far.addr(),
                H + 3,
                x.addr(),
                H,
                y.addr(),
                H
            )
        );
    });
}

/// T38.6.4o.28: with two stubs on one chain more than T apart the activation succeeds as before, with no re-check;
/// with three stubs within T of each other it takes no longer than before.
#[test]
fn t38_6_4o_28_the_recheck_leaves_the_other_judgments_alone() {
    block_on(async {
        const H: u64 = 5_000;
        let (high, low) = (stub_at(5, H).await, stub_at(5, H - 1_000).await);
        high.set_default_block_header("aa");
        low.set_default_block_header("aa");
        let started = Instant::now();
        activate_judged(&recheck_pool("RECHECK28A", &[&low, &high], Duration::from_secs(10)))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());

        let stubs = far_ahead_stubs(1).await;
        let started = Instant::now();
        activate_judged(&recheck_pool(
            "RECHECK28B",
            &[&stubs[0], &stubs[1], &stubs[2]],
            Duration::from_secs(10),
        ))
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    });
}

/// The far-ahead stub loses its connection during the re-check: with fewer than three heights no server is far ahead,
/// and the activation goes on.
#[test]
fn t38_6_4o_28_a_far_ahead_server_that_goes_away_lets_the_activation_go_on() {
    block_on(async {
        const H: u64 = 1_000;
        let [far, x, y] = far_ahead_stubs(3).await;
        let client = recheck_pool("RECHECK28C", &[&far, &x, &y], Duration::from_secs(10));
        let started = Instant::now();
        let observer = async {
            wait_until("the far server to be asked for the header at H - T", || {
                far.request_params(BLOCK_HEADER).contains(&json!([H - 1]))
            })
            .await;
            Timer::sleep(0.3).await;
            far.kill_connections();
        };
        let (result, _) = futures::future::join(activate_judged(&client), observer).await;
        result.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    });
}

/// T38.6.4o.29: the behind and ahead lines of a measurement round name the server's own height, the lag or lead and the
/// agreed tip. (The lines of a change of state are asserted by the tests of item 9.)
#[test]
fn t38_6_4o_29_the_lines_of_a_measurement_round_name_both_heights() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        for (ticker, own, word, count) in [("LINE29B", H - 4, "behind", 4), ("LINE29A", H + 10, "ahead", 10)] {
            let (a, b, c) = (stub_at(5, H).await, stub_at(5, H).await, stub_at(5, own).await);
            let client = checked_pool(
                &[&a, &b, &c],
                PoolSetup {
                    order: ServerOrder::Measured,
                    block_interval: Some(Duration::from_secs(60)),
                    ..PoolSetup::new(ticker)
                },
                quiet_timings(),
                script_draw(&[], 0.5),
            );
            client.activation_probe().await.unwrap();
            wait_for_probe_end(&client).await;
            if capturing {
                let expected = format!(
                    "WARN {ticker}: Electrum server {} is at {own}, {count} blocks {word} the other servers (their tip is {H})",
                    c.addr(),
                    word = if word == "behind" { "behind" } else { "ahead of" },
                );
                assert!(warn_lines(ticker).contains(&expected), "{:?}", warn_lines(ticker));
            }
        }
    });
}

// ---- CRD ch.38 §38.5C, D38.5C.2 status note, amendment of 2026-11-18: the chain view ----------------------------------

/// The method the chain view asks with, one request for each height (status note of 2026-12-02).
const BLOCK_HEADER: &str = "blockchain.block.header";
/// The method the chain view no longer uses.
const BLOCK_HEADERS: &str = "blockchain.block.headers";

/// An 80-byte header of the chain `tag` at `height` (hex); two chains differ at every height.
fn chain_hdr(tag: u8, height: u64) -> String {
    let mut bytes = vec![0u8; 80];
    bytes[0] = tag;
    bytes[1..9].copy_from_slice(&height.to_le_bytes());
    hex::encode(bytes)
}

/// Sets the header (hex) of `height` for the notifications, `blockchain.block.headers` and `blockchain.block.header` of
/// `server` alike (the stub answers a single header from its own table).
fn set_chain_both(server: &StubServer, height: u64, hex: &str) {
    server.set_chain_header(height, hex);
    server.set_block_header(height, hex);
}

/// Makes `server` serve the chain `tag` from `from` to `to`, both included.
fn serve_chain(server: &StubServer, tag: u8, from: u64, to: u64) {
    for height in from..=to {
        set_chain_both(&server, height, &chain_hdr(tag, height));
    }
}

/// How many chain-changed events `rx` holds; they are taken.
fn events_in(rx: &mut futures_mpsc::UnboundedReceiver<()>) -> usize {
    let mut events = 0;
    while rx.try_recv().is_ok() {
        events += 1;
    }
    events
}

/// A stub at `tip` serving the chain 1 from `tip` to `tip + 40`.
async fn chain_stub(tip: u64) -> StubServer {
    let server = stub_at(5, tip).await;
    serve_chain(&server, 1, tip.saturating_sub(10), tip + 40);
    server
}

fn chain_client(
    ticker: &'static str,
    servers: &[&StubServer],
    timings: ElectrumPoolTimings,
) -> Arc<ElectrumClientImpl> {
    checked_pool(
        servers,
        PoolSetup {
            // T = 1, so the view holds 4 heights.
            ..PoolSetup::new(ticker)
        },
        timings,
        script_draw(&[], 0.5),
    )
}

/// Pushes the tip `height` and waits until the check of the chain view has ended and the view's highest height is
/// `highest`.
async fn push_tip_and_settle(client: &Arc<ElectrumClientImpl>, server: &StubServer, height: u64, highest: u64) {
    server.set_tip(height);
    wait_until("the chain view to take the tip", || {
        client.pool.chain_check_idle_for_test()
            && client.pool.chain_view_for_test().keys().next_back() == Some(&highest)
    })
    .await;
}

/// A chain that only grows, one block at a time and with gaps: no event, no WARN, and exactly one header request per
/// new height.
#[test]
fn t38_5c_chain_view_a_chain_that_only_grows_gives_no_event() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "CHV1";
        let server = chain_stub(H).await;
        let client = chain_client(ticker, &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&server]).await;
        wait_until("the view to take the first header", || {
            client.pool.chain_view_for_test().len() == 1
        })
        .await;
        assert_eq!(server.requests(BLOCK_HEADER), 0, "the first header needs no request");

        for n in 1..=10u64 {
            push_tip_and_settle(&client, &server, H + n, H + n).await;
            assert_eq!(server.requests(BLOCK_HEADER) as u64, n, "one request per new height");
        }
        // The view holds the last 2T + 2 = 4 heights.
        let heights: Vec<u64> = client.pool.chain_view_for_test().keys().copied().collect();
        assert_eq!(heights, vec![H + 7, H + 8, H + 9, H + 10]);
        // A gap: the tip jumps by three; one request for each height between, in one batch.
        push_tip_and_settle(&client, &server, H + 13, H + 13).await;
        assert_eq!(server.requests(BLOCK_HEADER), 13);
        assert_eq!(server.request_params(BLOCK_HEADER)[10..].to_vec(), vec![
            json!([H + 10]),
            json!([H + 11]),
            json!([H + 12])
        ]);
        // The same tip again, and a lower one, cost nothing.
        server.push_header(H + 13);
        server.push_header(H + 12);
        Timer::sleep(0.1).await;
        assert_eq!(server.requests(BLOCK_HEADER), 13);
        assert_eq!(server.requests(BLOCK_HEADERS), 0);

        assert_eq!(events_in(&mut events), 0);
        if capturing {
            assert!(warn_lines(ticker).is_empty(), "{:?}", warn_lines(ticker));
        }
    });
}

/// A two-block reorganization at the tip: one event, one WARN naming the lowest height that differs, and the view
/// holds the new chain. A race back and forth between the two chains is reported at every change.
#[test]
fn t38_5c_chain_view_a_reorganization_gives_one_event_and_one_warn() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "CHV2";
        let server = chain_stub(H).await;
        let client = chain_client(ticker, &[&server], quiet_timings());
        let mut first = client.pool.subscribe_chain_changes();
        let mut second = client.pool.subscribe_chain_changes();
        let dropped = client.pool.subscribe_chain_changes();
        drop(dropped);
        join_with_heights(&client, &[&server]).await;
        wait_until("the view to take the first header", || {
            client.pool.chain_view_for_test().len() == 1
        })
        .await;
        for n in 1..=10u64 {
            push_tip_and_settle(&client, &server, H + n, H + n).await;
        }
        assert_eq!(events_in(&mut first), 0);

        // The server replaces the heights H + 9 and H + 10 and then pushes H + 11.
        for height in [H + 9, H + 10, H + 11] {
            set_chain_both(&server, height, &chain_hdr(2, height));
        }
        push_tip_and_settle(&client, &server, H + 11, H + 11).await;
        assert_eq!(events_in(&mut first), 1);
        assert_eq!(events_in(&mut second), 1);
        let view = client.pool.chain_view_for_test();
        assert_eq!(view.keys().copied().collect::<Vec<_>>(), vec![
            H + 8,
            H + 9,
            H + 10,
            H + 11
        ]);
        assert_eq!(view[&(H + 8)], hex::decode(chain_hdr(1, H + 8)).unwrap());
        for height in [H + 9, H + 10, H + 11] {
            assert_eq!(view[&height], hex::decode(chain_hdr(2, height)).unwrap());
        }
        // One request for the height between, then four over the whole view.
        assert_eq!(server.requests(BLOCK_HEADER), 10 + 1 + 4);
        assert_eq!(
            server.request_params(BLOCK_HEADER)[11..].to_vec(),
            (H + 7..=H + 10).map(|height| json!([height])).collect::<Vec<_>>(),
            "the whole view: the heights H + 7 to H + 10 (the lowest height the view held)"
        );
        assert_eq!(server.requests(BLOCK_HEADERS), 0);
        let warns = |ticker| warn_lines(ticker);
        if capturing {
            assert_eq!(warns(ticker), vec![format!(
                "WARN {ticker}: the Electrum servers report a reorganization of the chain from height {}",
                H + 9
            )]);
        }

        // The chain 1 comes back, and then the chain 2 again: each change is an event and a WARN of its own.
        for height in [H + 9, H + 10, H + 11, H + 12] {
            set_chain_both(&server, height, &chain_hdr(1, height));
        }
        push_tip_and_settle(&client, &server, H + 12, H + 12).await;
        assert_eq!(events_in(&mut first), 1);
        for height in [H + 9, H + 10, H + 11, H + 12, H + 13] {
            set_chain_both(&server, height, &chain_hdr(2, height));
        }
        push_tip_and_settle(&client, &server, H + 13, H + 13).await;
        assert_eq!(events_in(&mut first), 1);
        assert_eq!(events_in(&mut second), 2);
        let view = client.pool.chain_view_for_test();
        assert_eq!(view.keys().copied().collect::<Vec<_>>(), vec![
            H + 10,
            H + 11,
            H + 12,
            H + 13
        ]);
        if capturing {
            let from = format!(
                "WARN {ticker}: the Electrum servers report a reorganization of the chain from height {}",
                H + 9
            );
            // The view then held H + 9 as its lowest height, so the third change is reported "at or below" it.
            let at_or_below = format!(
                "WARN {ticker}: the Electrum servers report a reorganization of the chain at or below height {}",
                H + 9
            );
            assert_eq!(warns(ticker), vec![from.clone(), from, at_or_below]);
        }
    });
}

/// One change that two connections report gives one event and one WARN.
#[test]
fn t38_5c_chain_view_one_change_reported_by_two_connections_gives_one_warn() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "CHV2B";
        let (a, b) = (chain_stub(H).await, chain_stub(H).await);
        let client = chain_client(ticker, &[&a, &b], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&a, &b]).await;
        wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;
        // Both connections have taken a tip before the next one is pushed. The view takes a tip from the first
        // connection that reports it, so waiting for the view alone would let the other connection fall two blocks
        // behind on a loaded machine, and the pool would then rightly log it as behind and as up to date again.
        let both_report = |height: u64| {
            [&a, &b]
                .iter()
                .all(|server| snap_of(&client, server).height == Some(height))
        };
        for n in 1..=3u64 {
            a.set_tip(H + n);
            b.set_tip(H + n);
            wait_until("both connections and the view to take the tip", || {
                both_report(H + n)
                    && client.pool.chain_check_idle_for_test()
                    && client.pool.chain_view_for_test().keys().next_back() == Some(&(H + n))
            })
            .await;
        }
        assert_eq!(events_in(&mut events), 0);

        // Both servers serve the chain 2 from H + 3 and push the new tip.
        for server in [&a, &b] {
            serve_chain(server, 2, H + 3, H + 4);
        }
        a.set_tip(H + 4);
        b.set_tip(H + 4);
        wait_until("the view to take the new chain", || {
            client.pool.chain_view_for_test().get(&(H + 4)) == Some(&hex::decode(chain_hdr(2, H + 4)).unwrap())
        })
        .await;
        // Both reports have arrived: the second connection's too, however late it comes on a loaded machine. The
        // pause after it is spare time for a check that the second report might start; it cannot fail the test.
        wait_until("both connections to report the new tip", || both_report(H + 4)).await;
        Timer::sleep(0.3).await;
        wait_until("the checks to end", || client.pool.chain_check_idle_for_test()).await;
        assert_eq!(events_in(&mut events), 1);
        if capturing {
            assert_eq!(warn_lines(ticker), vec![format!(
                "WARN {ticker}: the Electrum servers report a reorganization of the chain from height {}",
                H + 3
            )]);
        }
    });
}

/// A change at the bottom of the view is reported as "at or below".
#[test]
fn t38_5c_chain_view_a_difference_at_the_bottom_is_reported_as_at_or_below() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "CHV3";
        let server = chain_stub(H).await;
        let client = chain_client(ticker, &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&server]).await;
        wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;
        for n in 1..=3u64 {
            push_tip_and_settle(&client, &server, H + n, H + n).await;
        }
        // The whole view is replaced: H .. H + 3 differ; the view's lowest height is H.
        serve_chain(&server, 2, H, H + 4);
        push_tip_and_settle(&client, &server, H + 4, H + 4).await;
        assert_eq!(events_in(&mut events), 1);
        if capturing {
            assert_eq!(warn_lines(ticker), vec![format!(
                "WARN {ticker}: the Electrum servers report a reorganization of the chain at or below height {H}"
            )]);
        }
    });
}

/// A connection that is out of date feeds nothing: its tip, above the view's highest, starts no check and no event.
#[test]
fn t38_5c_chain_view_an_out_of_date_connection_feeds_nothing() {
    block_on(async {
        const H: u64 = 1_000;
        let (a, b) = (chain_stub(H).await, chain_stub(H).await);
        // The third server is 4 blocks ahead (more than T = 3), on another chain, and answers last: its answer is held
        // until the two others have reported, so that it cannot come first on a slow host and find no peer to
        // compare with.
        let c = StubServer::start(StubBehavior::Answer).await;
        c.hold_replies(HEADERS, true);
        c.set_tip(H + 4);
        serve_chain(&c, 2, H, H + 40);
        let client = checked_pool(
            &[&a, &b, &c],
            PoolSetup {
                order: ServerOrder::Random,
                block_interval: Some(Duration::from_secs(60)),
                ..PoolSetup::new("CHV4")
            },
            // The disagreement is not confirmed during the test.
            ElectrumPoolTimings {
                confirm_floor: ms(60_000),
                establishment: ms(5_000),
                request: ms(6_000),
                ..quiet_timings()
            },
            script_draw(&[], 0.5),
        );
        let mut events = client.pool.subscribe_chain_changes();
        client.pool.run_pass().await;
        wait_until("the heights of the first two servers", || {
            snap_of(&client, &a).height.is_some() && snap_of(&client, &b).height.is_some()
        })
        .await;
        c.hold_replies(HEADERS, false);
        wait_until("the height of the third server", || {
            snap_of(&client, &c).height.is_some()
        })
        .await;
        assert_eq!(view_of(&client, &c).out_of_date, Some("ahead"));
        assert!(client.chain_disagreement().is_none());
        Timer::sleep(0.15).await;
        assert!(client.pool.chain_check_idle_for_test());
        assert_eq!(c.requests(BLOCK_HEADER), 0);
        let view = client.pool.chain_view_for_test();
        assert_eq!(view.keys().copied().collect::<Vec<_>>(), vec![H]);
        assert_eq!(view[&H], hex::decode(chain_hdr(1, H)).unwrap());
        assert_eq!(events_in(&mut events), 0);

        // An up-to-date server's tip is checked as usual.
        a.set_tip(H + 1);
        wait_until("the view", || client.pool.chain_view_for_test().contains_key(&(H + 1))).await;
        assert_eq!(events_in(&mut events), 0);
    });
}

/// Nothing feeds the view in the disagreement state.
#[test]
fn t38_5c_chain_view_the_disagreement_state_feeds_nothing() {
    block_on(async {
        const H: u64 = 1_000;
        let stubs = [chain_stub(H).await, chain_stub(H).await, chain_stub(H).await];
        for stub in &stubs {
            stub.set_default_block_header("aa");
        }
        let client = agreement_pool("CHV5", &[&stubs[0], &stubs[1], &stubs[2]], true);
        let mut events = client.pool.subscribe_chain_changes();
        activate_judged(&client).await.unwrap();
        client.pool.run_pass().await;
        wait_until("the heights", || {
            stubs.iter().all(|s| snap_of(&client, s).height.is_some())
        })
        .await;
        wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;

        // One server runs ahead: the state begins.
        stubs[0].set_tip(H + 3);
        wait_until("the disagreement state", || client.chain_disagreement().is_some()).await;
        stubs[1].set_tip(H + 1);
        stubs[2].set_tip(H + 1);
        wait_until("the new heights", || {
            snap_of(&client, &stubs[1]).height == Some(H + 1) && snap_of(&client, &stubs[2]).height == Some(H + 1)
        })
        .await;
        Timer::sleep(0.1).await;
        assert!(client.chain_disagreement().is_some());
        assert!(client.pool.chain_check_idle_for_test());
        // No stub was asked for a height the view would have asked for (the comparisons ask at H - 1).
        for stub in &stubs {
            for height in [H, H + 1, H + 2] {
                assert!(
                    !stub.request_params(BLOCK_HEADER).contains(&json!([height])),
                    "{height}"
                );
            }
        }
        assert_eq!(
            client.pool.chain_view_for_test().keys().copied().collect::<Vec<_>>(),
            vec![H]
        );
        assert_eq!(events_in(&mut events), 0);
    });
}

/// A header batch that fails, and one that is not answered, conclude nothing; the next tip is checked normally.
#[test]
fn t38_5c_chain_view_a_failed_or_unanswered_request_concludes_nothing() {
    block_on(async {
        const H: u64 = 1_000;
        let server = chain_stub(H).await;
        let client = chain_client("CHV6", &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&server]).await;
        wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;
        push_tip_and_settle(&client, &server, H + 1, H + 1).await;

        // A different chain from H + 1 on, but the request fails.
        serve_chain(&server, 2, H + 1, H + 6);
        server.set_error(BLOCK_HEADER, "boom");
        server.set_tip(H + 2);
        wait_until("the failing request", || server.requests(BLOCK_HEADER) == 2).await;
        wait_until("the check to end", || client.pool.chain_check_idle_for_test()).await;
        assert_eq!(
            client.pool.chain_view_for_test().keys().next_back().copied(),
            Some(H + 1)
        );
        assert_eq!(events_in(&mut events), 0);

        // Not answered within the request bound (400 ms).
        server.clear_error(BLOCK_HEADER);
        server.set_reply_delay(BLOCK_HEADER, ms(2_000));
        server.set_tip(H + 3);
        // The two heights since H + 1 go in one batch.
        wait_until("the unanswered request", || server.requests(BLOCK_HEADER) == 4).await;
        wait_until("the check to end", || client.pool.chain_check_idle_for_test()).await;
        assert_eq!(
            client.pool.chain_view_for_test().keys().next_back().copied(),
            Some(H + 1)
        );
        assert_eq!(events_in(&mut events), 0);

        // The connection that timed out is dropped and suspended; the maintenance pass joins it again, and the tip
        // it reports is checked normally: the heights since H + 1 are asked for, and the difference is found.
        server.set_reply_delay(BLOCK_HEADER, Duration::ZERO);
        wait_until("the suspension to end", || {
            snap_of(&client, &server).suspended_until.is_none()
        })
        .await;
        client.pool.run_pass().await;
        wait_until("the chain view to take the tip", || {
            client.pool.chain_check_idle_for_test()
                && client.pool.chain_view_for_test().keys().next_back() == Some(&(H + 3))
        })
        .await;
        assert_eq!(events_in(&mut events), 1);
        // The heights since H + 1 in one batch of two, then the three of the whole view (H - 2 to H) with the change.
        assert_eq!(server.requests(BLOCK_HEADER), 4 + 2 + 3);
        assert_eq!(server.request_params(BLOCK_HEADER)[4..6].to_vec(), vec![
            json!([H + 1]),
            json!([H + 2])
        ]);
        // Then the next tip is checked as usual.
        push_tip_and_settle(&client, &server, H + 4, H + 4).await;
        assert_eq!(events_in(&mut events), 0);
    });
}

/// A batch in which the answer for H + 1 is `bad` concludes nothing: the view is unchanged and no event is given.
async fn a_bad_answer_concludes_nothing(ticker: &'static str, bad: Result<Json, Json>) {
    const H: u64 = 1_000;
    let server = chain_stub(H).await;
    let client = chain_client(ticker, &[&server], quiet_timings());
    let mut events = client.pool.subscribe_chain_changes();
    join_with_heights(&client, &[&server]).await;
    wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;
    match bad {
        Ok(result) => server.set_params_result(BLOCK_HEADER, json!([H + 1]), result),
        Err(error) => server.set_params_error(BLOCK_HEADER, json!([H + 1]), error),
    }
    // The tip H + 3 asks for H, H + 1 and H + 2 in one batch.
    server.set_tip(H + 3);
    wait_until("the batch", || server.requests(BLOCK_HEADER) == 3).await;
    wait_until("the check to end", || client.pool.chain_check_idle_for_test()).await;
    assert_eq!(
        client.pool.chain_view_for_test().keys().copied().collect::<Vec<_>>(),
        vec![H],
        "{ticker}"
    );
    assert_eq!(events_in(&mut events), 0, "{ticker}");
}

/// A batch with an answer shorter than a base header concludes nothing, and so does one with an error answer, one
/// with an answer that is not a hex string and one with an answer that is not a string at all.
#[test]
fn t38_5c_chain_view_a_bad_answer_in_a_batch_concludes_nothing() {
    block_on(async {
        // 5 bytes: below a base header.
        a_bad_answer_concludes_nothing("CHV7A", Ok(json!("0102030405"))).await;
        a_bad_answer_concludes_nothing("CHV7B", Err(json!({"code": 1, "message": "no such header"}))).await;
        a_bad_answer_concludes_nothing("CHV7C", Ok(json!("xyz"))).await;
        a_bad_answer_concludes_nothing("CHV7D", Ok(json!({"hex": "00"}))).await;
    });
}

/// Headers that carry a merged-mining proof: the bytes after the base header make no difference.
#[test]
fn t38_5c_chain_view_the_bytes_after_the_base_header_make_no_difference() {
    block_on(async {
        const H: u64 = 1_000;
        let server = chain_stub(H).await;
        let client = chain_client("CHV8", &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&server]).await;
        wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;
        // The same base header at H, served with a 40-byte proof; the tip carries another proof length.
        set_chain_both(&server, H, &format!("{}{}", chain_hdr(1, H), "ab".repeat(40)));
        set_chain_both(&server, H + 1, &format!("{}{}", chain_hdr(1, H + 1), "cd".repeat(40)));
        push_tip_and_settle(&client, &server, H + 1, H + 1).await;
        assert_eq!(events_in(&mut events), 0);
    });
}

/// One connected server: the same logic, over that server's headers alone (item 6).
#[test]
fn t38_5c_chain_view_one_connected_server_sees_its_chain_change() {
    block_on(async {
        const H: u64 = 1_000;
        let server = chain_stub(H).await;
        let client = chain_client("CHV9", &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        assert_eq!(client.servers_view().servers.len(), 1);
        join_with_heights(&client, &[&server]).await;
        wait_until("the view", || client.pool.chain_view_for_test().len() == 1).await;
        push_tip_and_settle(&client, &server, H + 1, H + 1).await;
        serve_chain(&server, 2, H + 1, H + 2);
        push_tip_and_settle(&client, &server, H + 2, H + 2).await;
        assert_eq!(events_in(&mut events), 1);
    });
}

/// A header of the chain `tag` at `height` whose length, in bytes, is one of the lengths VRSC headers have; the base
/// header (the first 80 bytes) is that of [`chain_hdr`].
fn long_hdr(tag: u8, height: u64) -> String {
    const LENGTHS: [usize; 4] = [1_487, 2_479, 3_855, 2_535];
    let length = LENGTHS[(height % 4) as usize];
    format!("{}{}", chain_hdr(tag, height), "ab".repeat(length - 80))
}

/// Makes `server` serve the chain `tag` with headers of different lengths from `from` to `to`, both included.
fn serve_long_chain(server: &StubServer, tag: u8, from: u64, to: u64) {
    for height in from..=to {
        set_chain_both(&server, height, &long_hdr(tag, height));
    }
}

/// T38.5C.11: with headers of different lengths a growing chain is followed height by height: only
/// `blockchain.block.header` requests, no `blockchain.block.headers` request, the view holds the right base header at
/// each height, no WARN and no event. A tip that is 4 and then 2 heights above the view's highest is asked for in one
/// batch of 4 and one of 2.
#[test]
fn t38_5c_11_headers_of_different_lengths_are_followed_height_by_height() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "CHV11";
        let server = chain_stub(H).await;
        serve_long_chain(&server, 1, H - 10, H + 40);
        let client = chain_client(ticker, &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&server]).await;
        wait_until("the view to take the first header", || {
            client.pool.chain_view_for_test().len() == 1
        })
        .await;
        push_tip_and_settle(&client, &server, H + 4, H + 4).await;
        push_tip_and_settle(&client, &server, H + 6, H + 6).await;

        assert_eq!(server.requests(BLOCK_HEADERS), 0);
        assert_eq!(
            server.request_params(BLOCK_HEADER),
            (H..H + 6).map(|height| json!([height])).collect::<Vec<_>>()
        );
        let batches: Vec<usize> = server
            .request_messages()
            .iter()
            .filter_map(|message| message.as_array().map(Vec::len))
            .collect();
        assert_eq!(batches, vec![4, 2], "one batch for each tip");
        let view = client.pool.chain_view_for_test();
        assert_eq!(
            view.keys().copied().collect::<Vec<_>>(),
            (H + 3..=H + 6).collect::<Vec<_>>()
        );
        for height in H + 3..=H + 6 {
            assert_eq!(view[&height], hex::decode(chain_hdr(1, height)).unwrap(), "{height}");
        }
        assert_eq!(events_in(&mut events), 0);
        if capturing {
            assert!(warn_lines(ticker).is_empty(), "{:?}", warn_lines(ticker));
        }
    });
}

/// T38.5C.12: with the same stub, a view of H - 3 to H and a new tip H + 2 on a chain that differs from H - 1: one
/// WARN naming H - 1, one chain-changed event, and the view holds the new chain.
#[test]
fn t38_5c_12_a_change_is_found_at_the_right_height_with_headers_of_different_lengths() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        const H: u64 = 1_000;
        let ticker = "CHV12";
        let server = chain_stub(H - 3).await;
        serve_long_chain(&server, 1, H - 13, H + 40);
        let client = chain_client(ticker, &[&server], quiet_timings());
        let mut events = client.pool.subscribe_chain_changes();
        join_with_heights(&client, &[&server]).await;
        wait_until("the view to take the first header", || {
            client.pool.chain_view_for_test().len() == 1
        })
        .await;
        push_tip_and_settle(&client, &server, H, H).await;
        assert_eq!(
            client.pool.chain_view_for_test().keys().copied().collect::<Vec<_>>(),
            (H - 3..=H).collect::<Vec<_>>()
        );
        assert_eq!(events_in(&mut events), 0);

        // The chain differs from H - 1 on.
        serve_long_chain(&server, 2, H - 1, H + 2);
        push_tip_and_settle(&client, &server, H + 2, H + 2).await;
        assert_eq!(server.requests(BLOCK_HEADERS), 0);
        assert_eq!(events_in(&mut events), 1);
        let view = client.pool.chain_view_for_test();
        assert_eq!(
            view.keys().copied().collect::<Vec<_>>(),
            (H - 1..=H + 2).collect::<Vec<_>>()
        );
        for height in H - 1..=H + 2 {
            assert_eq!(view[&height], hex::decode(chain_hdr(2, height)).unwrap(), "{height}");
        }
        if capturing {
            assert_eq!(warn_lines(ticker), vec![format!(
                "WARN {ticker}: the Electrum servers report a reorganization of the chain from height {}",
                H - 1
            )]);
        }
    });
}

// ---- the resource refusal and the busy answer (CRD ch.38 R38.6.4d item 3, R38.6.4e item 1, R38.6.4f item 1) ------

const GET_TX: &str = "blockchain.transaction.get";
const REFUSAL: &str = "excessive resource usage";

fn refusal() -> Json { json!({"code": -101, "message": REFUSAL}) }

fn busy() -> Json { json!({"code": -102, "message": "server busy - request timed out"}) }

/// The words of the stub's "internal error" answer; no failure text of the pool shows them.
const INTERNAL_ERROR_WORDS: &str = "stub handler failed";

fn internal_error() -> Json { json!({"code": -32603, "message": INTERNAL_ERROR_WORDS}) }

/// An error answer with a code that no rule of the pool knows: it is the answer of the request.
fn ordinary_error() -> Json { json!({"code": 2, "message": "daemon error"}) }

/// A refusal of a certificate is warned about once for each kind, until the server is connected again.
#[test]
fn a_kind_of_certificate_refusal_is_noted_once_until_the_record_is_cleared() {
    use super::electrum_pool::CertRefusalsWarned;
    use super::electrum_rpc_client::CertRefusal;

    let mut warned = CertRefusalsWarned::default();
    assert!(warned.note(CertRefusal::Expired));
    assert!(!warned.note(CertRefusal::Expired));
    // Another kind is another line; the first stays noted.
    assert!(warned.note(CertRefusal::UnknownIssuer));
    assert!(!warned.note(CertRefusal::UnknownIssuer));
    assert!(!warned.note(CertRefusal::Expired));
    warned.clear();
    assert!(warned.note(CertRefusal::Expired));
    assert!(warned.note(CertRefusal::UnknownIssuer));
    assert!(!warned.note(CertRefusal::Expired));
}

/// With three free servers the holds after resource refusals in a row are 300 s, 300 s, 300 s, 300 s, 320 s and 640 s
/// (status note of 2026-12-15 before R38.6.4g, item (c)). An established connection keeps the row; a connection that has
/// been open long enough starts it over. A second refusal of the same exchange takes no place and moves the end of the
/// hold to 300 s after it.
#[test]
fn the_hold_after_a_refusal_is_300_s_until_the_row_is_longer() {
    use crate::node_health::{FailureOutcome, FailureReason, NodeFailure, NodeHealthBook, NodeState};
    let book = NodeHealthBook::with_check_on_connect(3, NodeHoldSettings::default());
    let refusal = || NodeFailure::new(FailureReason::SlowDown);
    let on_hold = |now: f64| book.health(0, now).unwrap().state == NodeState::OnHold;
    let mut now = 1_000_000.;
    assert!(!on_hold(now));
    let mut lengths = Vec::new();
    for place in 1..=6 {
        // The connection is established, and the refusal comes over it.
        book.check_passed_keep_row(0, now);
        let FailureOutcome::NewHold { secs, row } = book.failed(0, now + 1., now + 2., refusal()) else {
            panic!("the refusal starts a hold")
        };
        assert_eq!(row, place);
        now += 2.;
        assert!(on_hold(now) && on_hold(now + secs - 0.5) && !on_hold(now + secs));
        lengths.push(secs as u64);
        now += secs;
    }
    assert_eq!(lengths, vec![300, 300, 300, 300, 320, 640]);
    assert_eq!(
        book.failed_in_new_row(0, now + 1., now + 2., refusal()),
        FailureOutcome::NewHold { secs: 300., row: 1 }
    );
    assert_eq!(
        book.failed(0, now + 1., now + 3., refusal()),
        FailureOutcome::SameFailure { lengthened: Some(300.) }
    );
    assert!(on_hold(now + 302.5) && !on_hold(now + 303.));
}

/// An error answer to `server.version` with code 1 leaves the server out and does not remove it (status note of
/// 2026-12-15 before R38.6.4g, item (d)).
#[test]
fn a_version_rejection_with_code_one_leaves_the_server_out() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        server.set_version_error(Some(json!({"code": 1, "message": "unsupported protocol version: 1.4"})));
        let client = pool_client(&[&server], 1, None, test_timings());
        client.pool.run_pass().await;
        let state = snap(&client, 0);
        assert!(!state.removed && state.hold_left.is_none(), "{state:?}");
        assert!(state.suspended_until.is_some(), "{state:?}");
        assert_eq!(client.pool.usable_count(), 0);
    });
}

/// -102 at `server.version`, any other code, no code and a value that is no object: not removed, suspended like after a
/// failed attempt, not on hold.
#[test]
fn other_error_answers_to_server_version_suspend_and_do_not_remove() {
    block_on(async {
        for error in [
            busy(),
            json!({"code": -32603, "message": "internal error"}),
            json!({"message": "no code"}),
            json!({"code": "-101", "message": "a string code is no code"}),
            json!("a plain string"),
        ] {
            let server = StubServer::start(StubBehavior::Answer).await;
            server.set_version_error(Some(error.clone()));
            let client = pool_client(&[&server], 1, None, test_timings());
            client.pool.run_pass().await;
            let state = snap(&client, 0);
            assert!(!state.removed, "{error}: {state:?}");
            assert!(
                state.suspended_until.is_some() && state.suspension_level == 1,
                "{error}: {state:?}"
            );
            assert!(state.hold_left.is_none() && state.candidate, "{error}: {state:?}");
            assert!(!state.connected, "{error}");
        }
    });
}

/// -101 at `server.version`: the server stays in the pool and is on hold; no path connects it while the hold runs
/// (maintenance pass, the retry of an ordinary request, a directed request, a probe, the activation probe); after the
/// hold lapses it connects and serves, and the release of that connection starts the row over.
#[test]
fn a_resource_refusal_at_server_version_holds_the_server_against_every_path() {
    block_on(async {
        let held = StubServer::start(StubBehavior::Answer).await;
        held.set_version_error(Some(refusal()));
        let other = StubServer::start(StubBehavior::BlackHoleRequests).await;
        let client = measured_pool(
            &[&held, &other],
            None,
            ServerOrder::Measured,
            test_timings(),
            None,
            script_draw(&identity(2), 0.5),
        );
        client.pool.run_pass().await;
        let state = snap(&client, 0);
        assert!(!state.removed && !state.connected && !state.maintained, "{state:?}");
        assert!(state.hold_left.is_some() && state.suspension_level == 1, "{state:?}");
        assert_eq!(held.accepted(), 1);
        assert_eq!(held.requests("server.version"), 1);
        // The held server counts as usable.
        assert_eq!(client.pool.usable_count(), 2);

        // A maintenance pass, also when it is short of the floor, leaves it alone.
        client.pool.run_pass().await;
        // An ordinary request that no maintained server answers: the retry names the held server once, at once.
        let error = ask(&client, "blockchain.block.header").await.unwrap_err();
        assert_eq!(error.matches(held.addr().as_str()).count(), 1, "{error}");
        assert!(
            error.contains("on hold after a resource-limit refusal, for another"),
            "{error}"
        );
        // A directed request.
        let error = client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &held.addr())
            .await
            .unwrap_err();
        assert!(error.contains("on hold after a resource-limit refusal"), "{error}");
        // A re-measure round, once the suspension of the first refusal is over: the server is no candidate.
        Timer::sleep(0.4).await;
        client.pool.run_remeasure_round().await;
        // A probe of the server and the activation probe.
        assert!(!client.pool.probe_server(&held.addr(), ms(500)).await);
        client.activation_probe().await.unwrap();
        wait_until("the probe to end", || client.pool.probe_ended()).await;
        assert_eq!(held.accepted(), 1, "nothing reached the held server");
        assert_eq!(held.requests("server.version"), 1);
        // The attempts did not count as failures.
        let state = snap(&client, 0);
        assert_eq!(state.suspension_level, 1, "{state:?}");

        // The hold lapses: the server connects on a directed request and serves, and the row starts over.
        held.set_version_error(None);
        client.pool.lapse_hold_for_test(&held.addr());
        client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &held.addr())
            .await
            .unwrap();
        assert_eq!(held.accepted(), 2);
        let state = snap(&client, 0);
        assert!(state.hold_left.is_none() && state.suspension_level == 1, "{state:?}");
    });
}

/// A server that accepts `server.version` and refuses the first request with -101, again and again: each refusal takes the
/// next place in the row (the establishment does not start the row over), so with a first hold of half the least one the
/// third hold is twice as long. The release of a connection that did not fail starts the row over.
#[test]
fn a_refusal_after_a_negotiated_connection_keeps_the_row_until_a_release() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let second = StubServer::start(StubBehavior::Answer).await;
        let third = StubServer::start(StubBehavior::Answer).await;
        server.set_error_object(GET_TX, refusal());
        let timings = with_holds(test_timings(), ms(3_000), ms(72_000), ms(6_000));
        let client = pool_client(&[&server, &second, &third], 1, None, timings);
        assert_eq!(client.pool.usable_count(), 3);
        for (round, factor) in [(1u32, 1.), (2, 1.), (3, 2.)] {
            let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
            let state = snap(&client, 0);
            let left = state.hold_left.expect("on hold");
            assert!(is_hold_of(left, factor), "{round}: {left} {state:?}");
            assert_eq!(state.suspension_level, round, "{state:?}");
            client.pool.lapse_hold_for_test(&server.addr());
        }
        assert_eq!(server.requests(GET_TX), 3);
        // The server serves a request and its connection is released: the first place of a new row, without a hold.
        server.clear_error(GET_TX);
        client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &server.addr())
            .await
            .unwrap();
        assert_eq!(snap(&client, 0).suspension_level, 1);
        server.set_error_object(GET_TX, refusal());
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
        let state = snap(&client, 0);
        assert_eq!(state.suspension_level, 2, "{state:?}");
        assert!(is_hold_of(state.hold_left.unwrap(), 1.), "{state:?}");
    });
}

/// A pool of one server that refused twice in a row and is maintained again: its row stands at 2.
async fn maintained_after_two_refusals() -> (StubServer, Arc<ElectrumClientImpl>) {
    let server = StubServer::start(StubBehavior::Answer).await;
    server.set_error_object(GET_TX, refusal());
    let client = pool_client(&[&server], 1, None, test_timings());
    for _ in 0..2 {
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
        client.pool.lapse_hold_for_test(&server.addr());
    }
    assert_eq!(snap(&client, 0).suspension_level, 2);
    wait_until("the gap to lapse", || snap(&client, 0).retry_gap_until.is_none()).await;
    client.pool.run_pass().await;
    assert_eq!(maintained(&client), vec![0]);
    (server, client)
}

/// No answer starts the row over: not a busy answer and not an ordinary error answer (status note of 2026-12-15 before
/// R38.6.4g, item (b)).
#[test]
fn an_answer_does_not_start_the_row_over() {
    block_on(async {
        let (server, client) = maintained_after_two_refusals().await;
        for error in [busy(), ordinary_error()] {
            server.set_error_object(GET_TX, error);
            let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
            let state = snap(&client, 0);
            assert!(state.maintained && state.suspension_level == 2, "{state:?}");
        }
    });
}

/// An "internal error" answer does not start the row over either and starts no hold. A directed request returns it as the
/// answer of that server, as it returns a busy answer.
#[test]
fn an_internal_error_answer_does_not_start_the_row_over() {
    block_on(async {
        let (server, client) = maintained_after_two_refusals().await;
        server.set_error_object(GET_TX, internal_error());
        let (addr, response) = client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &server.addr())
            .await
            .unwrap();
        assert_eq!(addr.0, server.addr());
        match response {
            JsonRpcResponseEnum::Single(single) => assert_eq!(single.error["code"], json!(-32603)),
            _ => panic!("a single answer"),
        }
        let state = snap(&client, 0);
        assert!(state.maintained && state.suspension_level == 2, "{state:?}");
        assert!(state.hold_left.is_none(), "the answer starts no hold");
    });
}

/// A resource refusal on an established session of a server: the request moves on, the server is on hold, its session
/// is closed, it stays in the pool and in the maintained order of the others; a batch likewise.
#[test]
fn a_resource_refusal_moves_the_request_on_and_holds_the_server() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(GET_TX, refusal());
        assert_eq!(ask(&client, GET_TX).await.unwrap(), servers[1].addr());
        assert_eq!(servers[0].requests(GET_TX), 1);
        assert_eq!(servers[2].requests(GET_TX), 0);
        wait_until("the session of the first server to close", || {
            servers[0].open_connections() == 0
        })
        .await;
        let state = snap(&client, 0);
        assert!(!state.removed && !state.maintained && !state.connected, "{state:?}");
        assert!(state.hold_left.is_some(), "{state:?}");
        assert_eq!(maintained(&client), vec![1, 2]);
        // Not asked again, by the next request either (no session, held).
        assert_eq!(ask(&client, GET_TX).await.unwrap(), servers[1].addr());
        assert_eq!(servers[0].requests(GET_TX), 1);
        assert_eq!(servers[0].accepted(), 1);

        // A batch with a resource refusal in one element.
        let balance = "blockchain.scripthash.get_balance";
        servers[1].set_error_object(balance, refusal());
        let batch = batch_of(&[balance, "blockchain.scripthash.listunspent"]);
        assert_eq!(route_to(&client, batch).await.unwrap(), servers[2].addr());
        assert_eq!(servers[1].requests(balance), 1);
        assert!(snap(&client, 1).hold_left.is_some());
        assert_eq!(maintained(&client), vec![2]);
    });
}

/// The refusal moves every request on, a broadcast included.
#[test]
fn a_resource_refusal_moves_a_broadcast_on() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(BROADCAST, refusal());
        assert_eq!(ask(&client, BROADCAST).await.unwrap(), servers[1].addr());
        assert!(snap(&client, 0).hold_left.is_some());
    });
}

/// A busy answer moves a read-only request on and closes nothing, holds nothing; any other request keeps that answer.
#[test]
fn a_busy_answer_moves_a_read_only_request_on_and_stays_the_answer_of_any_other() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(GET_TX, busy());
        assert_eq!(ask(&client, GET_TX).await.unwrap(), servers[1].addr());
        assert_eq!(servers[0].requests(GET_TX), 1);
        assert_eq!(servers[0].open_connections(), 1);
        assert_eq!(maintained(&client), vec![0, 1, 2]);
        let state = snap(&client, 0);
        assert!(state.hold_left.is_none() && state.suspension_level == 0, "{state:?}");

        // A broadcast that timed out on the server may have gone through: the busy answer is the answer.
        servers[0].set_error_object(BROADCAST, busy());
        let (addr, response) = client
            .pool
            .route(rpc(BROADCAST, vec![]), client.pool.timings.call_budget)
            .await
            .unwrap();
        assert_eq!(addr.0, servers[0].addr());
        match response {
            JsonRpcResponseEnum::Single(single) => assert_eq!(single.error["code"], json!(-102)),
            other => panic!("{other:?}"),
        }
        assert_eq!(servers[1].requests(BROADCAST), 0);
        assert_eq!(servers[0].open_connections(), 1);
    });
}

/// An "internal error" answer (code -32603) moves a read-only request on to the next server. The server that gave it
/// is not on hold, not suspended and not removed, and its connection stays.
#[test]
fn an_internal_error_answer_moves_a_read_only_request_on() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(GET_TX, internal_error());
        assert_eq!(ask(&client, GET_TX).await.unwrap(), servers[1].addr());
        assert_eq!(servers[0].requests(GET_TX), 1);
        assert_eq!(servers[2].requests(GET_TX), 0);
        assert_eq!(servers[0].open_connections(), 1);
        assert_eq!(servers[0].accepted(), 1);
        assert_eq!(maintained(&client), vec![0, 1, 2]);
        let state = snap(&client, 0);
        assert!(
            !state.removed && state.connected && state.maintained,
            "the server stays in the pool, connected and maintained"
        );
        assert!(state.hold_left.is_none(), "the answer starts no hold");
        assert!(
            state.suspended_until.is_none() && state.suspension_level == 0,
            "the answer suspends nothing"
        );
    });
}

/// An "internal error" answer to a broadcast is the answer: no second server is asked.
#[test]
fn an_internal_error_answer_stays_the_answer_of_a_broadcast() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(BROADCAST, internal_error());
        let (addr, response) = client
            .pool
            .route(rpc(BROADCAST, vec![]), client.pool.timings.call_budget)
            .await
            .unwrap();
        assert_eq!(addr.0, servers[0].addr());
        match response {
            JsonRpcResponseEnum::Single(single) => assert_eq!(single.error["code"], json!(-32603)),
            _ => panic!("a single answer"),
        }
        assert_eq!(servers[0].requests(BROADCAST), 1);
        assert_eq!(servers[1].requests(BROADCAST) + servers[2].requests(BROADCAST), 0);
        assert_eq!(servers[0].open_connections(), 1);
    });
}

/// Every server answering "internal error" to a read-only request: the request fails and names each server once with
/// the fixed reason, which shows no text of the server and is not the "every server answered an error" kind. Each
/// server is asked once, and every session stays open.
#[test]
fn every_server_answering_internal_error_fails_the_read_naming_each_server_once() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for server in &servers {
            server.set_error_object(GET_TX, internal_error());
        }
        let error = ask(&client, GET_TX).await.unwrap_err();
        for server in &servers {
            assert_eq!(
                error.matches(server.addr().as_str()).count(),
                1,
                "each server is named once"
            );
            assert_eq!(server.requests(GET_TX), 1);
            assert_eq!(server.open_connections(), 1);
        }
        assert_eq!(
            error.matches("answered internal error").count(),
            3,
            "the fixed reason of each server"
        );
        assert!(
            !error.contains(INTERNAL_ERROR_WORDS) && !error.contains("-32603"),
            "no text of the server's answer"
        );
        assert!(
            !super::electrum_pool::every_server_answered_an_error(TICKER, &error),
            "not the failure of the contract reads"
        );
        assert_eq!(maintained(&client), vec![0, 1, 2]);
        assert!(
            (0..3).all(|rank| snap(&client, rank).hold_left.is_none()),
            "no server is on hold"
        );
    });
}

/// An "internal error" answer in one element of a batch answer moves a batch of reads on; a batch with a request that
/// is not read-only keeps its answer.
#[test]
fn an_internal_error_element_moves_a_batch_of_reads_on() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[0].set_error_object(BALANCE, internal_error());
        let batch = batch_of(&[BALANCE, LIST_UNSPENT]);
        assert_eq!(route_to(&client, batch).await.unwrap(), servers[1].addr());
        assert_eq!(servers[0].requests(BALANCE), 1);
        assert_eq!(servers[2].requests(BALANCE), 0);
        assert_eq!(servers[0].open_connections(), 1);
        assert_eq!(maintained(&client), vec![0, 1, 2]);
        assert!(snap(&client, 0).hold_left.is_none(), "the answer starts no hold");

        let mixed = batch_of(&[BALANCE, BROADCAST]);
        assert_eq!(route_to(&client, mixed).await.unwrap(), servers[0].addr());
        assert_eq!(servers[1].requests(BROADCAST) + servers[2].requests(BROADCAST), 0);
    });
}

/// A single request of one of the three contract reads keeps its own handling when the answer is "internal error":
/// the request moves on, and the server counts as one that answered with an error answer, so a request that every
/// server answered this way fails as the kind the history collector of a QRC20 token counts, with the error of each
/// server and not the fixed reason of the other reads.
#[test]
fn an_internal_error_answer_to_a_contract_read_is_counted_as_an_error_answer_as_before() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for method in CONTRACT_READS {
            servers[0].set_error_object(method, internal_error());
            assert_eq!(ask(&client, method).await.unwrap(), servers[1].addr());
            for server in &servers[1..] {
                server.set_error_object(method, internal_error());
            }
            let error = ask(&client, method).await.unwrap_err();
            assert!(
                super::electrum_pool::every_server_answered_an_error(TICKER, &error),
                "every server answered with an error answer"
            );
            assert_eq!(
                error.matches("the server answered with an error").count(),
                3,
                "the error answer of each server"
            );
            assert!(
                !error.contains("answered internal error"),
                "not the fixed reason of the other reads"
            );
        }
        assert!(servers.iter().all(|server| server.open_connections() == 1));
        assert_eq!(maintained(&client), vec![0, 1, 2]);
    });
}

/// Every server refusing: the request fails and names each server once with its reason, which is not the
/// "every server answered an error" kind.
#[test]
fn every_server_refusing_fails_the_request_naming_each_server_once() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        for server in &servers {
            server.set_error_object(GET_TX, refusal());
        }
        let error = ask(&client, GET_TX).await.unwrap_err();
        for server in &servers {
            assert_eq!(error.matches(server.addr().as_str()).count(), 1, "{error}");
            assert_eq!(server.requests(GET_TX), 1);
        }
        assert_eq!(error.matches("refused for its resource limit").count(), 3, "{error}");
        assert!(!error.contains(REFUSAL), "no text of the server: {error}");
        assert!(
            !super::electrum_pool::every_server_answered_an_error(TICKER, &error),
            "{error}"
        );
        assert!((0..3).all(|rank| snap(&client, rank).hold_left.is_some()));
        assert_eq!(client.pool.usable_count(), 3);
    });
}

/// A directed request returns the refusal itself as the answer of that server, and the server is held.
#[test]
fn a_directed_request_returns_the_refusal_and_holds_the_server() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        servers[1].set_error_object(GET_TX, refusal());
        let (_, response) = client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &servers[1].addr())
            .await
            .unwrap();
        match response {
            JsonRpcResponseEnum::Single(single) => assert_eq!(single.error["code"], json!(-101)),
            other => panic!("{other:?}"),
        }
        assert!(snap(&client, 1).hold_left.is_some());
        assert!(client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &servers[1].addr())
            .await
            .unwrap_err()
            .contains("on hold"));
    });
}

/// A served host of the capability rule that gets a resource refusal stays in the served list.
#[test]
fn a_served_host_that_is_refused_stays_in_the_served_list() {
    block_on(async {
        let (servers, client) = three_maintained(false).await;
        let history = "blockchain.contract.event.get_history";
        servers[0].set_result(history, json!([]));
        assert_eq!(ask(&client, history).await.unwrap(), servers[0].addr());
        assert_eq!(client.pool.contract_history_servers().0, vec![servers[0].addr()]);
        servers[0].set_error_object(GET_TX, refusal());
        assert_eq!(ask(&client, GET_TX).await.unwrap(), servers[1].addr());
        assert!(snap(&client, 0).hold_left.is_some());
        assert_eq!(client.pool.contract_history_servers().0, vec![servers[0].addr()]);
    });
}

/// A re-measure round leaves a held server alone: no connection, no change of the hold or of its place in the row; the
/// other servers are measured; once the hold has lapsed the next round connects the server. A -101
/// answer to `server.version` of a measuring connection starts a hold.
#[test]
fn a_remeasure_round_does_not_connect_a_held_server() {
    block_on(async {
        let held = stub_at(5, 100).await;
        let other = stub_at(5, 100).await;
        held.set_version_error(Some(refusal()));
        let client = measured_pool(
            &[&held, &other],
            None,
            ServerOrder::Measured,
            test_timings(),
            None,
            script_draw(&identity(2), 0.5),
        );
        // A -101 at `server.version` of a measuring connection, no hold running: a hold starts.
        client.pool.run_remeasure_round().await;
        let before = snap_of(&client, &held);
        assert!(before.hold_left.is_some() && before.suspension_level == 1, "{before:?}");
        assert_eq!(held.accepted(), 1);
        assert_eq!(other.requests(HEADERS), 1);
        // The suspensions of the first round are over.
        Timer::sleep(0.4).await;
        client.pool.run_remeasure_round().await;
        let after = snap_of(&client, &held);
        assert_eq!(held.accepted(), 1, "nothing reached the held server");
        assert_eq!(held.requests("server.version"), 1);
        assert!(after.hold_left.unwrap() <= before.hold_left.unwrap(), "{after:?}");
        assert_eq!(after.suspension_level, before.suspension_level, "{after:?}");
        assert_eq!(other.requests(HEADERS), 2, "the other server is measured again");
        // The hold lapses: the next round connects the server.
        held.set_version_error(None);
        client.pool.lapse_hold_for_test(&held.addr());
        client.pool.run_remeasure_round().await;
        assert_eq!(held.accepted(), 2);
        assert_eq!(held.requests(HEADERS), 1);
    });
}

/// A -101 answer to the header request of a measurement, no hold running, starts a hold; the server is not asked again
/// by the next round.
#[test]
fn a_resource_refusal_at_the_header_request_of_a_measurement_starts_a_hold() {
    block_on(async {
        let server = stub_at(5, 100).await;
        server.set_error_object(HEADERS, refusal());
        let client = measured_pool(
            &[&server],
            None,
            ServerOrder::Measured,
            test_timings(),
            None,
            script_draw(&identity(1), 0.5),
        );
        client.pool.run_remeasure_round().await;
        let state = snap(&client, 0);
        assert!(state.hold_left.is_some() && state.suspension_level == 1, "{state:?}");
        assert_eq!(server.requests(HEADERS), 1);
        Timer::sleep(0.4).await;
        client.pool.run_remeasure_round().await;
        assert_eq!(server.accepted(), 1);
        assert_eq!(server.requests(HEADERS), 1);
        assert_eq!(snap(&client, 0).suspension_level, 1);
    });
}

/// The test timings with a first hold as long as the least one after a resource refusal, so that the place in the row
/// shows in the length of every hold.
fn refusal_timings() -> ElectrumPoolTimings { with_holds(test_timings(), ms(6_000), ms(72_000), ms(6_000)) }

/// Makes `server` refuse the transaction request `rounds` times, each time after the hold of the refusal before has
/// lapsed, and returns what each hold had left right after it started, in seconds.
async fn refusal_rounds(client: &ElectrumClientImpl, server: &StubServer, rounds: usize) -> Vec<f64> {
    server.set_error_object(GET_TX, refusal());
    let mut lengths = Vec::new();
    for _ in 0..rounds {
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
        lengths.push(
            snap_of(client, server)
                .hold_left
                .expect("the refused server is on hold"),
        );
        client.pool.lapse_hold_for_test(&server.addr());
    }
    lengths
}

/// Whether `left`, read right after a hold started, is that of a hold of `factor` times the base length.
fn is_hold_of(left: f64, factor: f64) -> bool {
    let base = test_timings().holds.slow_down.as_secs_f64();
    left <= base * factor && left > base * factor * 0.5
}

/// A pool of two servers needs both: the hold of a server that refuses again and again has the base length each time.
#[test]
fn the_hold_does_not_double_in_a_pool_of_two_servers() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let other = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&server, &other], 1, None, refusal_timings());
        assert_eq!(client.pool.usable_count(), 2);
        let lengths = refusal_rounds(&client, &server, 3).await;
        assert_eq!(server.requests(GET_TX), 3, "each round reached the server");
        assert!(
            lengths.iter().all(|left| is_hold_of(*left, 1.)),
            "every hold of a pool of two servers has the base length"
        );
    });
}

/// Three servers listed, one of them left out (it rejects the protocol versions offered): two usable servers are left,
/// and the hold of one of them that refuses again and again has the base length each time.
#[test]
fn the_hold_does_not_double_when_a_left_out_server_leaves_two_usable_servers() {
    block_on(async {
        let servers = three_answering().await;
        servers[2].set_version_error(Some(json!({"code": 1, "message": "unsupported protocol version: 1.4"})));
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 1, None, refusal_timings());
        client.pool.run_pass().await;
        assert!(
            !snap_of(&client, &servers[2]).removed,
            "the third server is left out, not removed"
        );
        assert_eq!(client.pool.usable_count(), 2);
        let lengths = refusal_rounds(&client, &servers[0], 3).await;
        assert_eq!(servers[0].requests(GET_TX), 3, "each round reached the server");
        assert!(
            lengths.iter().all(|left| is_hold_of(*left, 1.)),
            "every hold has the base length while two usable servers are left"
        );
    });
}

/// The rule is judged anew at each start of a hold: with three usable servers the second hold is doubled; once one of
/// the others is left out, the next hold has the base length, although its row went on.
#[test]
fn a_pool_that_drops_to_two_usable_servers_stops_doubling_the_hold() {
    block_on(async {
        let servers = three_answering().await;
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 1, None, refusal_timings());
        assert_eq!(client.pool.usable_count(), 3);
        let lengths = refusal_rounds(&client, &servers[0], 2).await;
        assert!(
            is_hold_of(lengths[0], 1.) && is_hold_of(lengths[1], 2.),
            "the holds double with three usable servers"
        );

        servers[2].set_version_error(Some(json!({"code": 1, "message": "unsupported protocol version: 1.4"})));
        client.pool.run_pass().await;
        assert!(
            !snap_of(&client, &servers[2]).removed,
            "the third server is left out, not removed"
        );
        assert_eq!(client.pool.usable_count(), 2);
        let lengths = refusal_rounds(&client, &servers[0], 1).await;
        assert!(
            is_hold_of(lengths[0], 1.),
            "the hold has the base length with two usable servers"
        );
        assert_eq!(
            snap_of(&client, &servers[0]).suspension_level,
            3,
            "the refusal took the next place in the row"
        );
    });
}

/// Makes `server` refuse the transaction request once and returns what the hold that started has left, in seconds.
/// The hold keeps running.
async fn refusal_that_stays(client: &ElectrumClientImpl, server: &StubServer) -> f64 {
    server.set_error_object(GET_TX, refusal());
    let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
    snap_of(client, server)
        .hold_left
        .expect("the refused server is on hold")
}

/// Three servers that all refuse: while the two others are on hold, a server that refuses again and again, each time
/// after its own hold lapsed, gets the base length each time, and its refusals are counted all the same.
#[test]
fn the_hold_does_not_double_while_both_other_servers_are_on_hold() {
    block_on(async {
        let servers = three_answering().await;
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 1, None, refusal_timings());
        assert_eq!(client.pool.usable_count(), 3);
        for other in &servers[1..] {
            let left = refusal_that_stays(&client, other).await;
            assert!(
                is_hold_of(left, 1.),
                "the first hold of another server has the base length"
            );
        }
        let lengths = refusal_rounds(&client, &servers[0], 3).await;
        assert_eq!(servers[0].requests(GET_TX), 3, "each round reached the server");
        assert!(
            lengths.iter().all(|left| is_hold_of(*left, 1.)),
            "every hold has the base length while both other servers are on hold"
        );
        assert_eq!(
            snap_of(&client, &servers[0]).suspension_level,
            3,
            "every refusal was counted"
        );
        assert!(
            servers[1..]
                .iter()
                .all(|other| snap_of(&client, other).hold_left.is_some()),
            "both other servers stayed on hold to the end"
        );
        assert_eq!(client.pool.usable_count(), 3);
    });
}

/// Three servers, one of them on hold: a second one that refuses twice, its own hold lapsed in between, gets the base
/// length both times, since only two servers are free of a hold. Once the hold of the first server has lapsed, three
/// servers are free, and the next hold of the second one is the doubled one that its count of refusals gives.
#[test]
fn the_hold_doubles_by_the_count_once_the_other_servers_are_free_again() {
    block_on(async {
        let servers = three_answering().await;
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 1, None, refusal_timings());
        assert_eq!(client.pool.usable_count(), 3);
        refusal_that_stays(&client, &servers[0]).await;
        let lengths = refusal_rounds(&client, &servers[1], 2).await;
        assert!(
            lengths.iter().all(|left| is_hold_of(*left, 1.)),
            "both holds have the base length while another server is on hold"
        );
        assert!(
            snap_of(&client, &servers[0]).hold_left.is_some(),
            "the first server stayed on hold through both refusals"
        );

        client.pool.lapse_hold_for_test(&servers[0].addr());
        let lengths = refusal_rounds(&client, &servers[1], 1).await;
        assert!(
            is_hold_of(lengths[0], 4.),
            "the third hold is four times the base once every other server is free of a hold"
        );
        assert_eq!(
            snap_of(&client, &servers[1]).suspension_level,
            3,
            "every refusal was counted"
        );
    });
}

// ---- suspensions double only while three usable servers are free of a hold ------------------------------------------

/// The test timings with suspensions long enough to be told apart on a loaded machine: 2 s, doubling up to 16 s.
fn suspension_timings() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        holds: NodeHoldSettings {
            start: ms(2_000),
            cap: ms(16_000),
            slow_down: ms(6_000),
        },
        ..test_timings()
    }
}

/// Asks `server`, whose connection attempts fail, `rounds` times by a directed request, each time after the suspension
/// before has ended, and returns what each suspension had left right after it started, in seconds.
async fn failing_rounds(client: &ElectrumClientImpl, server: &StubServer, rounds: usize) -> Vec<f64> {
    let mut lengths = Vec::new();
    for _ in 0..rounds {
        client.pool.lapse_hold_for_test(&server.addr());
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &server.addr()).await;
        lengths.push(seconds_until(snap_of(client, server).suspended_until));
    }
    lengths
}

/// Whether `left`, read right after a suspension started, is that of a suspension of `factor` times the base length
/// of [`suspension_timings`].
fn is_suspension_of(left: f64, factor: f64) -> bool {
    let base = suspension_timings().holds.start.as_secs_f64();
    left <= base * factor && left > base * factor * 0.5
}

/// A pool of two servers needs both: a server whose connection attempts keep failing is suspended for the base length
/// each time, while its failures are counted.
#[test]
fn the_suspension_does_not_double_in_a_pool_of_two_servers() {
    block_on(async {
        let failing = StubServer::start(StubBehavior::Down).await;
        let other = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&failing, &other], 1, None, suspension_timings());
        assert_eq!(client.pool.usable_count(), 2);
        let lengths = failing_rounds(&client, &failing, 3).await;
        assert!(
            lengths.iter().all(|left| is_suspension_of(*left, 1.)),
            "every suspension of a pool of two servers has the base length"
        );
        let state = snap_of(&client, &failing);
        assert_eq!(state.suspension_level, 3, "every failure was counted");
        assert!(!state.removed, "the server stays in the pool");
    });
}

/// Three usable servers, all free of a hold: the suspensions of a server whose connection attempts keep failing double.
#[test]
fn the_suspension_doubles_with_three_servers_free_of_a_hold() {
    block_on(async {
        let failing = StubServer::start(StubBehavior::Down).await;
        let second = StubServer::start(StubBehavior::Answer).await;
        let third = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&failing, &second, &third], 1, None, suspension_timings());
        assert_eq!(client.pool.usable_count(), 3);
        let lengths = failing_rounds(&client, &failing, 3).await;
        assert!(
            is_suspension_of(lengths[0], 1.) && is_suspension_of(lengths[1], 2.) && is_suspension_of(lengths[2], 4.),
            "the suspensions double with three servers free of a hold"
        );
        assert_eq!(snap_of(&client, &failing).suspension_level, 3);
    });
}

/// Three servers, one of them on hold after a resource refusal: a second one whose connection attempts keep failing
/// gets base-length suspensions, since only two servers are free of a hold. The rule is judged anew at each start of a
/// suspension: once the hold has lapsed, the next suspension is the doubled one that the count of failures gives.
#[test]
fn the_suspension_does_not_double_while_another_server_is_on_hold() {
    block_on(async {
        let failing = StubServer::start(StubBehavior::Down).await;
        let other = StubServer::start(StubBehavior::Answer).await;
        let held = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&failing, &other, &held], 1, None, suspension_timings());
        assert_eq!(client.pool.usable_count(), 3);
        refusal_that_stays(&client, &held).await;
        let lengths = failing_rounds(&client, &failing, 3).await;
        assert!(
            lengths.iter().all(|left| is_suspension_of(*left, 1.)),
            "every suspension has the base length while another server is on hold"
        );
        assert_eq!(
            snap_of(&client, &failing).suspension_level,
            3,
            "every failure was counted"
        );
        assert!(
            snap_of(&client, &held).hold_left.is_some(),
            "the held server stayed on hold through the failures"
        );

        client.pool.lapse_hold_for_test(&held.addr());
        let lengths = failing_rounds(&client, &failing, 1).await;
        assert!(
            is_suspension_of(lengths[0], 8.),
            "the fourth suspension is eight times the base once three servers are free of a hold"
        );
    });
}

/// The suspension of a server whose measuring connection is released (the end of a re-measure round), after a
/// connection attempt to the same server failed during the round: what it has left right after the round, in seconds.
/// The pool has `servers` servers, all free of a hold. The failed attempt is the first failure; the release of the
/// measuring connection, which did not fail, starts the row over and is the first failure of a new row (CRD ch.38,
/// status note of 2026-12-12 before R38.6.4g, item (a)), and it does not suspend the server, whether a suspension
/// could double or not (status note of 2026-12-14 before R38.6.4g, item (a)): 0 is left.
async fn suspension_of_a_released_measuring_connection(servers: usize) -> f64 {
    // The header answer of the measured server is held back until the test has made the attempt fail: it must not
    // arrive before that, however fast or slow the host is, and the request bound is wide so that the wait is not cut.
    let measured = stub_at(0, 100).await;
    measured.hold_replies(HEADERS, true);
    let mut others = Vec::new();
    for _ in 1..servers {
        others.push(stub_at(0, 100).await);
    }
    let mut listed: Vec<&StubServer> = vec![&measured];
    listed.extend(others.iter());
    let client = measured_pool(
        &listed,
        None,
        ServerOrder::Measured,
        ElectrumPoolTimings {
            establishment: ms(5_000),
            request: ms(6_000),
            call_budget: ms(15_000),
            ..suspension_timings()
        },
        None,
        script_draw(&identity(servers), 0.5),
    );
    let during_the_round = async {
        // The measuring connection is open and its header request waits for the delayed answer.
        wait_until("the header request of the measurement", || {
            measured.requests(HEADERS) == 1
        })
        .await;
        measured.set_behavior(StubBehavior::RefuseAfter(0)).await;
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &measured.addr()).await;
        assert_eq!(
            snap_of(&client, &measured).suspension_level,
            1,
            "the failed attempt came before the release of the measuring connection"
        );
        measured.hold_replies(HEADERS, false);
    };
    futures::future::join(client.pool.run_remeasure_round(), during_the_round).await;
    let state = snap_of(&client, &measured);
    assert_eq!(
        state.suspension_level, 1,
        "the release started the row over and is the first failure of the new one"
    );
    seconds_until(state.suspended_until)
}

/// The release of a measuring connection follows the same rule as any other release (CRD ch.38, status note of
/// 2026-12-12 before R38.6.4g, item (a), and status note of 2026-12-14 before R38.6.4g, item (a)): it starts the row
/// over and does not suspend the server, in a pool of two servers and also with three servers free of a hold, after a
/// failed attempt during the round, whose suspension it ends.
#[test]
fn the_release_of_a_measuring_connection_follows_the_same_rule() {
    block_on(async {
        let left = suspension_of_a_released_measuring_connection(2).await;
        assert_eq!(left, 0., "no suspension after the release in a pool of two servers");
        let left = suspension_of_a_released_measuring_connection(3).await;
        assert_eq!(
            left, 0.,
            "the release starts the row over and does not suspend, with three servers free of a hold too"
        );
    });
}

/// A measuring connection over which the measuring request failed or got no answer is a further failure when it is
/// released, not the start of a new row (CRD ch.38, status note of 2026-12-12 before R38.6.4g, item (a)): each such round
/// raises the count, and with three servers free of a hold the suspension doubles. A measurement that is answered
/// starts the row over again and does not suspend (status note of 2026-12-14 before R38.6.4g, item (a)), as
/// [`the_release_of_a_measuring_connection_follows_the_same_rule`] asserts too.
#[test]
fn a_measuring_connection_whose_measurement_failed_is_a_further_failure() {
    block_on(async {
        let timings = ElectrumPoolTimings {
            holds: NodeHoldSettings {
                start: ms(600),
                cap: ms(9_600),
                slow_down: ms(6_000),
            },
            // The bound on a connection attempt is wide: the rounds are about the measuring request, not about a
            // connection that is slow to open.
            establishment: ms(5_000),
            call_budget: ms(15_000),
            ..test_timings()
        };
        let base = timings.holds.start.as_secs_f64();
        let measured = StubServer::start(StubBehavior::JsonRpcError).await;
        // The tip that the answered measurement at the end reports.
        measured.set_tip(100);
        let (second, third) = (stub_at(0, 100).await, stub_at(0, 100).await);
        let client = measured_pool(
            &[&measured, &second, &third],
            None,
            ServerOrder::Measured,
            timings,
            None,
            script_draw(&identity(3), 0.5),
        );
        let lapsed = |client: &ElectrumClientImpl| snap_of(client, &measured).suspended_until.is_none();
        // The version is negotiated each time; the measuring request gets an error, no answer within the request
        // timeout, and an error again.
        let behaviors = [
            StubBehavior::JsonRpcError,
            StubBehavior::BlackHoleRequests,
            StubBehavior::JsonRpcError,
        ];
        for (round, behavior) in behaviors.into_iter().enumerate() {
            measured.set_behavior(behavior).await;
            wait_until("the suspension of the measured server to lapse", || lapsed(&client)).await;
            let (versions, headers) = (measured.requests("server.version"), measured.requests(HEADERS));
            client.pool.run_remeasure_round().await;
            assert_eq!(measured.requests("server.version"), versions + 1, "round {round}");
            assert_eq!(measured.requests(HEADERS), headers + 1, "round {round}");
            let state = snap_of(&client, &measured);
            assert_eq!(
                state.suspension_level,
                round as u32 + 1,
                "round {round}: the release was a further failure: {state:?}"
            );
            let left = seconds_until(state.suspended_until);
            let expected = base * 2f64.powi(round as i32);
            assert!(
                left <= expected && left > expected - 0.3,
                "round {round}: suspended for {left:.3} s, expected {expected} s"
            );
        }

        measured.set_behavior(StubBehavior::Answer).await;
        wait_until("the suspension of the measured server to lapse", || lapsed(&client)).await;
        client.pool.run_remeasure_round().await;
        let state = snap_of(&client, &measured);
        assert_eq!(
            state.suspension_level, 1,
            "the answered measurement started the row over: {state:?}"
        );
        assert_eq!(
            state.suspended_until, None,
            "the answered measurement does not suspend: {state:?}"
        );
    });
}

/// The reason of the hold after a re-measure round whose measuring request failed (CRD ch.64 R64.3): `timeout` when no
/// answer came within the bound of the request, `server_error` for an answer that tells no height and for an error
/// answer, `unreachable` when the connection ended before the answer.
#[test]
fn the_hold_after_a_failed_measurement_names_what_failed() {
    block_on(async {
        // The connection that ends does so well before the bound of the request.
        let wide = ElectrumPoolTimings {
            request: ms(10_000),
            ..tenth_timings()
        };
        for (case, reason) in [
            ("no answer", "timeout"),
            ("no height", "server_error"),
            ("an error", "server_error"),
            ("the connection ends", "unreachable"),
        ] {
            let measured = StubServer::start(StubBehavior::Answer).await;
            let ends = case == "the connection ends";
            let client = measured_pool(
                &[&measured],
                None,
                ServerOrder::Measured,
                if ends { wide.clone() } else { tenth_timings() },
                None,
                script_draw(&identity(1), 0.5),
            );
            match case {
                "no height" => measured.set_result(HEADERS, json!({"hex": "00"})),
                "an error" => measured.set_error_object(HEADERS, ordinary_error()),
                _ => measured.set_behavior(StubBehavior::BlackHoleRequests).await,
            }
            let ends_it = async {
                if ends {
                    wait_until("the measuring request", || measured.requests(HEADERS) == 1).await;
                    measured.kill_connections();
                }
            };
            futures::future::join(client.pool.run_remeasure_round(), ends_it).await;
            assert_eq!(measured.requests("server.version"), 1, "{case}");
            assert_eq!(measured.requests(HEADERS), 1, "{case}");
            assert_eq!(hold_reason_of(&client, &measured), json!(reason), "{case}");
            assert_eq!(snap(&client, 0).suspension_level, 1, "{case}");
        }
    });
}

/// Whether each usable server is answering in the readiness view, in priority order.
fn answering(client: &ElectrumClientImpl) -> Vec<bool> {
    client
        .pool
        .readiness_view(now_float())
        .iter()
        .map(|server| server.answering)
        .collect()
}

/// The readiness view of the check before a swap starts (CRD ch.51 R100): a server that answered a moment ago and is
/// then refused is not answering while its hold runs, whatever its last answer; it stays in the view, and the other
/// server stays answering. Once the hold has lapsed the old rule applies again.
#[test]
fn a_server_on_hold_is_not_answering_in_the_readiness_view() {
    block_on(async {
        let held = StubServer::start(StubBehavior::Answer).await;
        let other = StubServer::start(StubBehavior::Answer).await;
        let client = pool_client(&[&held, &other], 1, None, test_timings());
        for server in [&held, &other] {
            client
                .pool
                .route_directed(rpc(GET_TX, vec![]), &server.addr())
                .await
                .unwrap();
        }
        assert_eq!(
            answering(&client),
            vec![true, true],
            "both servers answered within the window"
        );

        held.set_error_object(GET_TX, refusal());
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &held.addr()).await;
        assert!(
            snap_of(&client, &held).hold_left.is_some(),
            "the refused server is on hold"
        );
        assert_eq!(
            answering(&client),
            vec![false, true],
            "the held server is in the view and is not answering; the other one is"
        );

        // The hold lapses: the answer from before the refusal is still within the window and counts again.
        held.clear_error(GET_TX);
        client.pool.lapse_hold_for_test(&held.addr());
        assert_eq!(
            answering(&client),
            vec![true, true],
            "the old rule applies once the hold has lapsed"
        );
        client
            .pool
            .route_directed(rpc(GET_TX, vec![]), &held.addr())
            .await
            .unwrap();
        assert_eq!(
            answering(&client),
            vec![true, true],
            "the server served a request again"
        );
    });
}

/// The readiness check before a swap starts, end to end, for a coin over two servers on two hosts: while one of them
/// is on hold the coin is not ready, with the kind "fewer than two hosts answering", and the check reaches the held
/// server by no connection; once the hold has lapsed the check passes.
#[test]
fn the_readiness_check_refuses_a_two_server_coin_while_one_server_is_on_hold() {
    use crate::swap_evidence::{ReadyMode, SwapEvidencePolicy};
    block_on(async {
        let other = StubServer::start(StubBehavior::Answer).await;
        // Another loopback address: the policy counts hosts, not servers.
        let held = StubServer::start_on("127.0.0.2", StubBehavior::Answer).await;
        let client = pool_client(&[&other, &held], 1, None, test_timings());
        let policy = SwapEvidencePolicy::TwoNodes {
            hosts: vec!["127.0.0.1".to_owned(), "127.0.0.2".to_owned()],
        };
        let electrum = ElectrumClient(client.clone());
        for server in [&other, &held] {
            client
                .pool
                .route_directed(rpc(GET_TX, vec![]), &server.addr())
                .await
                .unwrap();
        }
        assert_eq!(
            electrum
                .swap_evidence_ready(TICKER, TICKER, &policy, false, ReadyMode::Strict)
                .await,
            Ok(())
        );

        held.set_error_object(GET_TX, refusal());
        let _ = client.pool.route_directed(rpc(GET_TX, vec![]), &held.addr()).await;
        assert!(
            snap_of(&client, &held).hold_left.is_some(),
            "the refused server is on hold"
        );
        let (accepted, pings) = (held.accepted(), held.requests("server.ping"));
        assert_eq!(
            electrum
                .swap_evidence_ready(TICKER, TICKER, &policy, false, ReadyMode::Strict)
                .await,
            Err(format!(
                "{TICKER}: swap evidence not available (fewer than two hosts answering)"
            ))
        );
        assert_eq!(
            held.accepted(),
            accepted,
            "the check opened no connection to the held server"
        );
        assert_eq!(
            held.requests("server.ping"),
            pings,
            "the check sent the held server nothing"
        );

        held.clear_error(GET_TX);
        client.pool.lapse_hold_for_test(&held.addr());
        assert_eq!(
            electrum
                .swap_evidence_ready(TICKER, TICKER, &policy, false, ReadyMode::Strict)
                .await,
            Ok(())
        );
    });
}

// ---- CRD ch.38 T38.6.4.16: reconnect pacing (status note of 2026-12-12 before R38.6.4g) ---------------------------

/// Asserts that the connections `server` accepted, from the `from`-th on, came after each other at the retry gaps of
/// `units` (in retry-gap units of `unit` seconds): never sooner, and not much later.
fn assert_accept_gaps(server: &StubServer, from: usize, units: &[f64], unit: f64) {
    let times = server.accept_times();
    let intervals: Vec<f64> = times[from..]
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]).as_secs_f64())
        .collect();
    assert!(intervals.len() >= units.len(), "{intervals:?}");
    for (k, (interval, units)) in intervals.iter().zip(units).enumerate() {
        let gap = units * unit;
        assert!(
            *interval >= gap - EARLY,
            "dial {k} came {interval:.3} s after the one before, its gap is {gap:.3} s: {intervals:?}"
        );
        assert!(
            *interval <= 1.5 * gap + LATE,
            "dial {k} came {interval:.3} s after the one before, its gap is {gap:.3} s: {intervals:?}"
        );
    }
}

/// The gaps of item (c) in units of the first one: 1, 2, 4, 8, 16, 32 and then 60, twice.
const GAP_UNITS: [f64; 8] = [1., 2., 4., 8., 16., 32., 60., 60.];

/// T38.6.4.16 (a): a coin whose only server drops every connection right after accepting it. Maintenance connects it at
/// the gaps 1, 2, 4, 8, 16, 32 and then 60 units after each failure, and never more often.
#[test]
fn t38_6_4_16_a_a_server_that_drops_every_connection_is_dialed_at_the_doubling_gaps() {
    block_on(async {
        let server = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let timings = test_timings();
        let unit = timings.retry_gap_base.as_secs_f64();
        let client = pool_client(&[&server], 1, None, timings);
        start(&client);
        // The pass at activation and eight more.
        wait_for_accepts(&server, 9, Duration::from_secs(20)).await;
        assert_accept_gaps(&server, 0, &GAP_UNITS, unit);
        assert!(client.pool.maintained_count() == 0);
    });
}

/// T38.6.4.16 (b): the same for a server that answers the version negotiation and the first request and then drops the
/// connection; the first request is the header request a connection sends when it joins (R38.6.4o item 3).
#[test]
fn t38_6_4_16_b_a_server_that_drops_after_its_first_answer_is_dialed_at_the_doubling_gaps() {
    block_on(async {
        let server = StubServer::start(StubBehavior::AnswerThenDrop).await;
        let timings = test_timings();
        let unit = timings.retry_gap_base.as_secs_f64();
        let client = checked_pool(
            &[&server],
            PoolSetup {
                spread_reads: false,
                ..PoolSetup::new("PACE16B")
            },
            timings,
            script_draw(&[], 0.5),
        );
        start(&client);
        wait_for_accepts(&server, 9, Duration::from_secs(20)).await;
        assert_accept_gaps(&server, 0, &GAP_UNITS, unit);
        // Every connection was established: the version and one request were answered each time.
        assert!(server.ordinary_requests() >= 8, "{}", server.ordinary_requests());
        assert!(snap_of(&client, &server).suspension_level >= 8);
    });
}

/// T38.6.4.16 (c): a request made inside a long gap connects the server at once. It fails, naming the coin and the
/// server, while the server still drops; it is answered once the server works again, still inside the gap.
#[test]
fn t38_6_4_16_c_a_request_inside_a_long_gap_connects_the_server_at_once() {
    block_on(async {
        let server = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        server.set_result(READ, json!("00"));
        let client = pool_client(&[&server], 1, None, test_timings());
        start(&client);
        // Six failures in a row: the gap is 32 units now.
        wait_until("six failures in a row", || snap(&client, 0).suspension_level >= 6).await;
        let gap_until = snap(&client, 0).retry_gap_until.expect("the gap runs");
        let before = server.accepted();
        let error = ask(&client, READ).await.unwrap_err();
        assert_eq!(server.accepted(), before + 1, "the request connected the server once");
        assert!(error.contains(TICKER) && error.contains(&server.addr()), "{error}");
        assert!(now_float() < gap_until, "the request did not wait for the gap");

        // The server works again: the next request is answered at once, inside the gap of the failure just counted.
        server.set_behavior(StubBehavior::Answer).await;
        let gap_until = snap(&client, 0).retry_gap_until.expect("the gap runs");
        assert_eq!(ask(&client, READ).await.unwrap(), server.addr());
        assert!(now_float() < gap_until, "the request did not wait for the gap");
    });
}

/// T38.6.4.16 (d): a connection that was open for `settled_after` and then drops starts the count over: the server is
/// connected again after the first gap, not after the gap its earlier failures would give.
#[test]
fn t38_6_4_16_d_a_drop_after_thirty_seconds_starts_the_row_over() {
    block_on(async {
        let server = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let timings = test_timings();
        let (unit, settled) = (
            timings.retry_gap_base.as_secs_f64(),
            timings.settled_after.as_secs_f64(),
        );
        let client = pool_client(&[&server], 1, None, timings);
        start(&client);
        wait_until("five failures in a row", || snap(&client, 0).suspension_level >= 5).await;
        server.set_behavior(StubBehavior::Answer).await;
        wait_until("the server maintained", || maintained(&client) == vec![0]).await;
        // The established connection alone does not start the count over.
        let failures = snap(&client, 0).suspension_level;
        assert!(failures >= 5, "{failures}");

        Timer::sleep(settled + 0.05).await;
        assert!(snap(&client, 0).maintained);
        let accepted = server.accepted();
        server.kill_connections();
        wait_for_accepts(&server, accepted + 1, Duration::from_secs(8)).await;
        wait_until("the server maintained again", || maintained(&client) == vec![0]).await;
        let state = snap(&client, 0);
        assert_eq!(
            state.suspension_level, 1,
            "the drop was the first failure of a new row: {state:?}"
        );
        let reconnected = epoch_of(server.accept_times()[accepted]) - state.failed_at;
        assert!(reconnected >= unit - EARLY, "reconnected after {reconnected:.3} s");
        // Without the new row the gap would be 32 units or more.
        assert!(reconnected < 16. * unit, "reconnected after {reconnected:.3} s");
    });
}

/// T38.6.4.16 (e), first part, as amended by T38.6.4.17: a release and a demotion start the count over, although the
/// server had failed three times in a row before; three free servers would let a further failure double the
/// suspension. After a release the count and the gap are the first ones and no suspension follows (status note of
/// 2026-12-14 before R38.6.4g); after a demotion the suspension is the first one.
#[test]
fn t38_6_4_16_e_a_release_and_a_demotion_start_the_row_over() {
    block_on(async {
        let timings = test_timings();
        let base = timings.holds.start.as_secs_f64();
        let unit = timings.retry_gap_base.as_secs_f64();

        // A release: a directed request connects a server outside the set and releases it.
        let (a, b, c) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
            StubServer::start(StubBehavior::Down).await,
        );
        b.set_result(READ, json!("00"));
        let client = pool_client(&[&a, &b, &c], 1, Some(1), timings.clone());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        for _ in 0..3 {
            client
                .pool
                .route_directed(rpc(READ, vec![json!(5)]), &b.addr())
                .await
                .unwrap_err();
        }
        assert_eq!(snap(&client, 1).suspension_level, 3);
        b.set_behavior(StubBehavior::Answer).await;
        client
            .pool
            .route_directed(rpc(READ, vec![json!(5)]), &b.addr())
            .await
            .unwrap();
        let state = snap(&client, 1);
        assert!(!state.connected, "{state:?}");
        assert_eq!(state.suspension_level, 1, "{state:?}");
        assert_eq!(
            state.suspended_until, None,
            "no suspension after the release: {state:?}"
        );
        assert!(
            state
                .retry_gap_until
                .map_or(true, |at| at - state.failed_at <= unit + 1e-9),
            "{state:?}"
        );

        // A demotion: a server that outranks the only member of the set joins, and the member is displaced.
        let (a, b, c) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
            StubServer::start(StubBehavior::Down).await,
        );
        let client = pool_client(&[&a, &b, &c], 1, Some(1), timings.clone());
        for _ in 0..3 {
            client
                .pool
                .route_directed(rpc(READ, vec![]), &b.addr())
                .await
                .unwrap_err();
        }
        b.set_behavior(StubBehavior::Answer).await;
        wait_until("the gap of B to lapse", || snap(&client, 1).retry_gap_until.is_none()).await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![1]);
        assert_eq!(
            snap(&client, 1).suspension_level,
            3,
            "joining does not start the row over"
        );
        a.set_behavior(StubBehavior::Answer).await;
        wait_until("A to be free of its suspension and its gap", || {
            let state = snap(&client, 0);
            state.suspended_until.is_none() && state.retry_gap_until.is_none()
        })
        .await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        let state = snap(&client, 1);
        assert!(!state.connected, "{state:?}");
        assert_eq!(state.suspension_level, 1, "{state:?}");
        let left = seconds_until(state.suspended_until);
        assert!(left > 0. && left <= base, "suspension after the demotion: {left}");
    });
}

/// T38.6.4.16 (e), second part: a server that is connected for requests and released again and again, each time inside
/// the gap of the release before, is still connected by the next pass below the floor, which waits for the first gap
/// only.
#[test]
fn t38_6_4_16_e_a_server_released_again_and_again_is_still_connected_below_the_floor() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
        );
        b.set_result(READ, json!("00"));
        let timings = test_timings();
        let unit = timings.retry_gap_base;
        let client = pool_client(&[&a, &b], 2, Some(2), timings);
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        b.set_behavior(StubBehavior::Answer).await;
        for _ in 0..6 {
            client
                .pool
                .route_directed(rpc(READ, vec![json!(5)]), &b.addr())
                .await
                .unwrap();
        }
        assert_eq!(b.accepted(), 7);
        assert_eq!(snap(&client, 1).suspension_level, 1);
        let delay = client.pool.next_pass_delay();
        assert!(delay <= unit, "the next pass waits {delay:?}");
        Timer::sleep(delay.as_secs_f64() + 0.01).await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
    });
}

/// T38.6.4.16 (f): with three servers free, a server whose connections are established and then drop early is
/// suspended for 20, 40 and 80 s (scaled); with two servers it is suspended for 20 s each time.
#[test]
fn t38_6_4_16_f_early_drops_double_the_suspension_only_with_three_free_servers() {
    block_on(async {
        let timings = ElectrumPoolTimings {
            holds: NodeHoldSettings {
                start: ms(1_000),
                cap: ms(60_000),
                slow_down: ms(6_000),
            },
            ..test_timings()
        };
        let base = timings.holds.start.as_secs_f64();
        for three in [true, false] {
            let a = StubServer::start(StubBehavior::Answer).await;
            let b = StubServer::start(StubBehavior::Answer).await;
            let c = StubServer::start(StubBehavior::Down).await;
            let servers: Vec<&StubServer> = if three { vec![&a, &b, &c] } else { vec![&a, &b] };
            // The floor of two needs B, so a pass connects it while it is suspended.
            let client = pool_client(&servers, 2, None, timings.clone());
            client.pool.run_pass().await;
            assert!(snap(&client, 1).maintained);
            for times in [1., 2., 4.] {
                // C is down; it is a free server while its own suspension does not run.
                client.pool.lapse_hold_for_test(&c.addr());
                b.kill_connections();
                wait_until("B to be dropped", || !snap(&client, 1).maintained).await;
                let state = snap(&client, 1);
                let left = seconds_until(state.suspended_until);
                let expected = if three { times * base } else { base };
                assert!(
                    left <= expected && left > expected - 0.5,
                    "three servers {three}, drop {times}: suspended for {left:.3} s, expected {expected} s"
                );
                wait_until("the gap of B to lapse", || snap(&client, 1).retry_gap_until.is_none()).await;
                client.pool.run_pass().await;
                assert!(snap(&client, 1).maintained, "three servers {three}, drop {times}");
            }
        }
    });
}

/// A server with failures in a row that a pass below the floor connects while its suspension runs is not shown as
/// suspended while it is connected, neither in the snapshot nor in the `electrum_servers` view (CRD ch.38, status note of
/// 2026-12-12 before R38.6.4g, item (g)). The establishment keeps its count, so when the connection then drops early
/// the suspension is the doubled one, with three servers free of a hold (item (b)).
#[test]
fn a_server_connected_while_its_suspension_runs_is_not_shown_as_suspended() {
    block_on(async {
        let timings = ElectrumPoolTimings {
            holds: NodeHoldSettings {
                start: ms(1_000),
                cap: ms(60_000),
                slow_down: ms(6_000),
            },
            ..test_timings()
        };
        let base = timings.holds.start.as_secs_f64();
        let a = StubServer::start(StubBehavior::Answer).await;
        let b = StubServer::start(StubBehavior::Answer).await;
        let c = StubServer::start(StubBehavior::Down).await;
        // The floor of two needs B, so a pass connects it while it is suspended.
        let client = pool_client(&[&a, &b, &c], 2, None, timings);
        client.pool.run_pass().await;
        assert!(snap(&client, 1).maintained);
        for failures in [1u32, 2] {
            // C is down; it is a free server while its own suspension does not run.
            client.pool.lapse_hold_for_test(&c.addr());
            b.kill_connections();
            wait_until("B to be dropped", || !snap(&client, 1).maintained).await;
            let state = snap(&client, 1);
            assert_eq!(state.suspension_level, failures, "{state:?}");
            assert!(state.suspended_until.is_some(), "{state:?}");
            wait_until("the gap of B to lapse", || snap(&client, 1).retry_gap_until.is_none()).await;
            client.pool.run_pass().await;
            let state = snap(&client, 1);
            assert!(state.maintained && state.connected, "{state:?}");
            // The suspension of the failure just counted would still run; the connected server is not shown as suspended.
            assert_eq!(state.suspended_until, None, "after {failures} failures: {state:?}");
            assert!(!view_of(&client, &b).suspended, "after {failures} failures");
            assert_eq!(
                state.suspension_level, failures,
                "the establishment keeps the count: {state:?}"
            );
        }
        client.pool.lapse_hold_for_test(&c.addr());
        b.kill_connections();
        wait_until("B to be dropped", || !snap(&client, 1).maintained).await;
        let state = snap(&client, 1);
        assert_eq!(state.suspension_level, 3, "{state:?}");
        let left = seconds_until(state.suspended_until);
        assert!(
            left <= 4. * base && left > 4. * base - 0.5,
            "the third early drop doubles from the kept count: suspended for {left:.3} s"
        );
    });
}

/// T38.6.4.16 (g): the wait before the next pass below the floor is the earliest lapse of a candidate's gap or hold, at
/// least the short pause and at most the regular interval.
#[test]
fn t38_6_4_16_g_the_next_pass_below_the_floor_waits_for_the_earliest_gap_or_hold() {
    block_on(async {
        let timings = ElectrumPoolTimings {
            holds: NodeHoldSettings {
                start: ms(300),
                cap: ms(400),
                slow_down: ms(400),
            },
            ..test_timings()
        };
        let (a, b) = (
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        b.set_version_error(Some(refusal()));
        let client = pool_client(&[&a, &b], 2, None, timings.clone());
        // No candidate has a gap or a hold: the short pause.
        assert_eq!(client.pool.next_pass_delay(), timings.short_repass);

        // A fails six times in a row (its gap is 32 units, about 1 s), B refuses for its resource limit (a hold of
        // 0.4 s): the hold ends first.
        for _ in 0..6 {
            client
                .pool
                .route_directed(rpc(READ, vec![]), &a.addr())
                .await
                .unwrap_err();
        }
        client
            .pool
            .route_directed(rpc(READ, vec![]), &b.addr())
            .await
            .unwrap_err();
        let delay = client.pool.next_pass_delay().as_secs_f64();
        let gap_left = seconds_until(snap(&client, 0).retry_gap_until);
        let hold_left = snap(&client, 1).hold_left.expect("B is on hold");
        assert!(hold_left < gap_left, "hold {hold_left:.3} s, gap {gap_left:.3} s");
        assert!(
            (delay - hold_left).abs() < 0.05,
            "waits {delay:.3} s, the hold has {hold_left:.3} s left"
        );

        // The hold ends, and B's own gap has lapsed: B can be connected at once, so the short pause.
        client.pool.lapse_hold_for_test(&b.addr());
        wait_until("the gap of B to lapse", || snap(&client, 1).retry_gap_until.is_none()).await;
        assert_eq!(client.pool.next_pass_delay(), timings.short_repass);

        // A alone: the wait is what its gap has left.
        let a = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let client = pool_client(&[&a], 1, None, timings.clone());
        for _ in 0..6 {
            client
                .pool
                .route_directed(rpc(READ, vec![]), &a.addr())
                .await
                .unwrap_err();
        }
        let delay = client.pool.next_pass_delay().as_secs_f64();
        let gap_left = seconds_until(snap(&client, 0).retry_gap_until);
        assert!(
            (delay - gap_left).abs() < 0.05,
            "waits {delay:.3} s, the gap has {gap_left:.3} s left"
        );
        assert!(delay > timings.short_repass.as_secs_f64());

        // A regular interval shorter than the gap caps the wait.
        let interval = ms(200);
        let a = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let client = pool_client(&[&a], 1, None, ElectrumPoolTimings {
            maintenance_interval: interval,
            ..timings
        });
        for _ in 0..6 {
            client
                .pool
                .route_directed(rpc(READ, vec![]), &a.addr())
                .await
                .unwrap_err();
        }
        assert_eq!(client.pool.next_pass_delay(), interval);
    });
}

/// T38.6.4.16 (d), (e) and (g), with the maintenance loop running: the only server drops every connection until its gap
/// is long; then it works again, and one directed request is answered and its connection released. The release starts
/// the row over and wakes the maintenance loop, whose next pass is timed by the first gap: the server joins long before
/// the gap of the row before would have lapsed.
#[test]
fn t38_6_4_16_g_a_release_that_starts_the_row_over_retimes_the_next_pass() {
    block_on(async {
        let server = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        server.set_result(READ, json!("00"));
        let timings = test_timings();
        let unit = timings.retry_gap_base.as_secs_f64();
        let client = pool_client(&[&server], 1, None, timings);
        start(&client);
        // Seven failures in a row: the gap is 60 units now.
        wait_until("seven failures in a row", || snap(&client, 0).suspension_level >= 7).await;
        let long_gap_until = snap(&client, 0).retry_gap_until.expect("the gap runs");

        server.set_behavior(StubBehavior::Answer).await;
        client
            .pool
            .route_directed(rpc(READ, vec![json!(5)]), &server.addr())
            .await
            .expect("the server answers");
        let released = now_float();
        assert!(
            long_gap_until - released > 40. * unit,
            "the long gap had {:.3} s left at the release",
            long_gap_until - released
        );
        assert_eq!(snap(&client, 0).suspension_level, 1, "the release started the row over");
        wait_until("the server maintained", || maintained(&client) == vec![0]).await;
        let joined = now_float() - released;
        assert!(
            joined < 20. * unit,
            "joined {joined:.3} s after the release; the long gap had {:.3} s left",
            long_gap_until - released
        );
    });
}

/// The captured lines at `level` that contain `needle`, from every thread.
fn lines_at(level: &str, needle: &str) -> Vec<String> {
    use crate::eth::alloy_compat::transport::test_support::captured_log_lines;
    let prefix = format!("{level} ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.starts_with(&prefix) && line.contains(needle))
        .collect()
}

/// T38.6.4.16 (h): the first two failures of a row write the lines they wrote before; later attempts write nothing above
/// DEBUG about connecting, the version, a read error or the dropped connection. The WARN line appears at the third
/// failure and not again before its wait has passed, and it names the server as `host:port`. The INFO line appears once
/// when a quietly opened connection has been open for `settled_after`, after which the connection's lines have their
/// usual level again.
#[test]
fn t38_6_4_16_h_attempts_from_the_third_on_are_quiet_with_one_warn_and_one_info_line() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let ticker = "PACE16H";
        let server = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let addr = server.addr();
        let timings = test_timings();
        let settled = timings.settled_after.as_secs_f64();
        let client = checked_pool(
            &[&server],
            PoolSetup {
                spread_reads: false,
                tip_checks: false,
                ..PoolSetup::new(ticker)
            },
            timings,
            script_draw(&[], 0.5),
        );
        start(&client);
        wait_until("six failures in a row", || {
            snap_of(&client, &server).suspension_level >= 6
        })
        .await;
        if !capturing {
            return;
        }
        let connected = format!("Electrum client connected to {addr}");
        let dropped = format!("{addr} connection dropped");
        wait_until("the quiet lines of four attempts", || {
            lines_at("DEBUG", &connected).len() >= 4
        })
        .await;
        wait_until("the dropped lines of the first two attempts", || {
            lines_at("INFO", &dropped).len() >= 2
        })
        .await;
        // The two loud attempts wrote their lines as before, the later ones at DEBUG only.
        assert_eq!(
            lines_at("INFO", &connected).len(),
            2,
            "{:?}",
            lines_at("INFO", &connected)
        );
        assert_eq!(lines_at("INFO", &dropped).len(), 2, "{:?}", lines_at("INFO", &dropped));
        let loud_session_lines = || -> Vec<String> {
            ["INFO", "WARN", "ERROR"]
                .iter()
                .flat_map(|level| lines_at(level, &addr))
                .filter(|line| !line.contains(ticker))
                .collect()
        };
        let loud = loud_session_lines();
        let accepted = server.accepted();
        wait_for_accepts(&server, accepted + 1, Duration::from_secs(8)).await;
        wait_until("the quiet lines of one more attempt", || {
            lines_at("DEBUG", &dropped).len() >= accepted - 1
        })
        .await;
        assert_eq!(loud_session_lines(), loud, "a quiet attempt wrote a line above DEBUG");

        // One WARN line, at the third failure; its wait of 6 s (scaled) has not passed.
        let warns: Vec<String> = warn_lines(ticker)
            .into_iter()
            .filter(|line| line.contains("keeps failing"))
            .collect();
        assert_eq!(warns.len(), 1, "{warns:?}");
        let head = format!("WARN {ticker}: Electrum server {addr} keeps failing: 3 failures in a row (last: ");
        assert!(warns[0].starts_with(&head), "{}", warns[0]);
        assert!(
            warns[0].ends_with("); the coin has no connected server"),
            "{}",
            warns[0]
        );

        // The server is back. The quiet attempt that connects it names the version at DEBUG only, and once the
        // connection has been open for `settled_after` one INFO line says it is back.
        // The connection is made after this moment, so the time since it is at most the time since now.
        let back_since = Instant::now();
        server.set_behavior(StubBehavior::Answer).await;
        wait_until("the server maintained", || maintained(&client) == vec![0]).await;
        let failures = snap_of(&client, &server).suspension_level;
        let version = format!("using protocol version 1.4 for Electrum {addr}");
        assert!(
            lines_at("INFO", &version).is_empty(),
            "{:?}",
            lines_at("INFO", &version)
        );
        assert_eq!(
            lines_at("DEBUG", &version).len(),
            1,
            "{:?}",
            lines_at("DEBUG", &version)
        );
        let back = format!("INFO {ticker}: Electrum server {addr} is connected again after {failures} failures");
        let back_lines = || -> Vec<String> {
            lines_at("INFO", &addr)
                .into_iter()
                .filter(|line| line.contains("is connected again"))
                .collect()
        };
        assert!(back_lines().is_empty());
        wait_until("the INFO line saying the server is back", || !back_lines().is_empty()).await;
        assert!(
            back_since.elapsed().as_secs_f64() >= settled - 0.1,
            "{:?}",
            back_since.elapsed()
        );
        Timer::sleep(settled).await;
        assert_eq!(back_lines(), vec![back]);
        // After that the connection's lines have their usual level.
        server.kill_connections();
        wait_until("the dropped line at INFO", || lines_at("INFO", &dropped).len() >= 3).await;
    });
}

// ---- CRD ch.38 T38.6.4.17: a release does not suspend (status note of 2026-12-14 before R38.6.4g) ------------------

/// A pool over A and B with the floor at one and room for both, in which A is the only maintained connection: B is down
/// while the first pass runs and answers again after it. The suspension and the gap of that failure still run.
async fn a_maintained_b_out(timings: ElectrumPoolTimings) -> (StubServer, StubServer, Arc<ElectrumClientImpl>) {
    let (a, b) = (
        StubServer::start(StubBehavior::Answer).await,
        StubServer::start(StubBehavior::Answer).await,
    );
    b.set_result(READ, json!("00"));
    b.set_behavior(StubBehavior::Down).await;
    let client = pool_client(&[&a, &b], 1, Some(2), timings);
    client.pool.run_pass().await;
    assert_eq!(maintained(&client), vec![0]);
    b.set_behavior(StubBehavior::Answer).await;
    (a, b, client)
}

/// T38.6.4.17 (b): with the floor met by A and room under the ceiling, B is connected for one request and released. A
/// maintenance pass that runs after the retry gap of the release, and before the first suspension would have lapsed,
/// connects B, and B joins the maintained set.
#[test]
fn t38_6_4_17_b_a_pass_after_the_gap_connects_a_released_server() {
    block_on(async {
        let timings = test_timings();
        let base = timings.holds.start.as_secs_f64();
        let (_a, b, client) = a_maintained_b_out(timings).await;
        wait_until_free(&client, &b).await;
        client
            .pool
            .route_directed(rpc(READ, vec![json!(5)]), &b.addr())
            .await
            .unwrap();
        let released = now_float();
        assert!(!snap(&client, 1).connected, "the connection of B was released");
        wait_until("the gap of B to lapse", || snap(&client, 1).retry_gap_until.is_none()).await;
        assert!(
            now_float() - released < base,
            "the pass runs within the first suspension after the release"
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
    });
}

/// T38.6.4.17 (c): the same while B is connected for requests and released again and again, more often than the first
/// suspension is long, with the maintenance loop running at a short regular cadence: the next regular pass that runs
/// outside a retry gap connects B.
#[test]
fn t38_6_4_17_c_a_server_released_again_and_again_is_connected_by_a_regular_pass() {
    block_on(async {
        let timings = ElectrumPoolTimings {
            maintenance_interval: ms(150),
            ..test_timings()
        };
        let base = timings.holds.start.as_secs_f64();
        // The first pass of the loop finds B suspended by its failure and passes over it, the floor being met.
        let (_a, b, client) = a_maintained_b_out(timings).await;
        start(&client);
        let every = base / 3.;
        let started = Instant::now();
        while !snap(&client, 1).maintained {
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "B was not connected by a pass after {} requests",
                b.requests(READ)
            );
            client
                .pool
                .route_directed(rpc(READ, vec![json!(5)]), &b.addr())
                .await
                .unwrap();
            Timer::sleep(every).await;
        }
        assert_eq!(maintained(&client), vec![0, 1]);
    });
}

/// T38.6.4.17 (a): a server that is not maintained is connected for one request and released. It is not suspended
/// afterwards, its count of failures in a row is 1 and its retry gap the first one, and the `electrum_servers` request
/// shows no suspension for it.
#[test]
fn t38_6_4_17_a_a_release_does_not_suspend() {
    block_on(async {
        // A first gap long enough to be seen running.
        let timings = ElectrumPoolTimings {
            retry_gap_base: ms(400),
            retry_gap_cap: ms(24_000),
            ..test_timings()
        };
        let unit = timings.retry_gap_base.as_secs_f64();
        let (_a, b, client) = a_maintained_b_out(timings).await;
        wait_until_free(&client, &b).await;
        client
            .pool
            .route_directed(rpc(READ, vec![json!(5)]), &b.addr())
            .await
            .unwrap();
        let state = snap(&client, 1);
        assert!(!state.connected && !state.maintained, "{state:?}");
        assert_eq!(state.suspended_until, None, "{state:?}");
        assert_eq!(state.suspension_level, 1, "{state:?}");
        let gap = state.retry_gap_until.expect("the first gap runs") - state.failed_at;
        assert!((gap - unit).abs() < 1e-6, "the gap is {gap:.3} s: {state:?}");
        let view = view_of(&client, &b);
        assert!(!view.suspended, "{view:?}");
    });
}

/// T38.6.4.17 (d): the same for the release of a readiness probe, after which a pass connects the server, and for the
/// release of a measuring connection whose request was answered, after which a re-measure round that starts after the
/// gap, inside the first suspension, measures the server again.
#[test]
fn t38_6_4_17_d_a_readiness_probe_and_an_answered_measurement_do_not_suspend() {
    block_on(async {
        // The readiness probe.
        let timings = test_timings();
        let base = timings.holds.start.as_secs_f64();
        let (_a, b, client) = a_maintained_b_out(timings.clone()).await;
        wait_until_free(&client, &b).await;
        assert!(client.pool.probe_server(&b.addr(), ms(2_000)).await);
        let state = snap(&client, 1);
        assert!(!state.connected, "{state:?}");
        assert_eq!((state.suspended_until, state.suspension_level), (None, 1), "{state:?}");
        wait_until("the gap of B to lapse", || snap(&client, 1).retry_gap_until.is_none()).await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);

        // The measuring connection of a re-measure round.
        let servers = [stub_at(0, 100).await, stub_at(0, 100).await];
        let client = measured_pool(
            &[&servers[0], &servers[1]],
            Some(1),
            ServerOrder::Measured,
            timings,
            None,
            script_draw(&identity(2), 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        let measured = &servers[1];
        let headers = measured.requests(HEADERS);
        client.pool.run_remeasure_round().await;
        assert_eq!(measured.requests(HEADERS), headers + 1);
        let state = snap_of(&client, measured);
        assert!(!state.connected, "{state:?}");
        assert_eq!((state.suspended_until, state.suspension_level), (None, 1), "{state:?}");
        let released = now_float();
        wait_until("the gap to lapse", || {
            snap_of(&client, measured).retry_gap_until.is_none()
        })
        .await;
        assert!(
            now_float() - released < base,
            "the round starts inside the first suspension"
        );
        client.pool.run_remeasure_round().await;
        assert_eq!(
            measured.requests(HEADERS),
            headers + 2,
            "the second round measured the server"
        );
    });
}

/// T38.6.4.17 (e): a demotion suspends for the first suspension, as before, also when the activation probe was still
/// measuring over the demoted connection and releases it afterwards. A connection that the server drops, a failed
/// establishment and a measuring connection whose request was not answered suspend as before.
#[test]
fn t38_6_4_17_e_a_demotion_and_the_failures_still_suspend() {
    block_on(async {
        let timings = test_timings();
        let base = timings.holds.start.as_secs_f64();
        let suspended_for_base = |client: &ElectrumClientImpl, server: &StubServer, what: &str| {
            let state = snap_of(client, server);
            let left = seconds_until(state.suspended_until);
            assert!(
                !state.connected && left > 0. && left <= base,
                "{what}: suspended for {left:.3} s: {state:?}"
            );
        };

        // A demotion: B, listed first, joins once it answers, and A, the lowest-ranked member above the ceiling, is
        // demoted.
        let (b, a) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&b, &a], 1, Some(1), timings.clone());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![1]);
        b.set_behavior(StubBehavior::Answer).await;
        wait_until_free(&client, &b).await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        suspended_for_base(&client, &a, "the demotion");
        assert_eq!(snap_of(&client, &a).suspension_level, 1);

        // A demotion while the activation probe measures over the connection: B connects first and joins, A connects
        // later, outranks it and joins; B is demoted while its header request is still in flight, and the probe
        // releases B's connection when the answer is in.
        let (a, b) = (stub_at(0, 100).await, stub_at(250, 100).await);
        a.set_accept_delay(ms(100));
        let client = measured_pool(
            &[&a, &b],
            Some(1),
            ServerOrder::Measured,
            ElectrumPoolTimings {
                establishment: ms(2_000),
                request: ms(2_000),
                call_budget: ms(10_000),
                holds: NodeHoldSettings {
                    start: ms(2_000),
                    cap: ms(8_000),
                    slow_down: ms(6_000),
                },
                ..timings.clone()
            },
            None,
            script_draw(&identity(2), 0.5),
        );
        client.activation_probe().await.unwrap();
        wait_for_probe_end(&client).await;
        assert_eq!(maintained(&client), vec![0]);
        let state = snap_of(&client, &b);
        assert!(
            !state.connected && state.suspended_until.is_some(),
            "the demotion suspends: {state:?}"
        );

        // A connection that the server drops.
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&a, &b], 2, Some(2), timings.clone());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0, 1]);
        b.kill_connections();
        wait_until("B to be dropped", || !snap_of(&client, &b).maintained).await;
        suspended_for_base(&client, &b, "the dropped connection");

        // A failed establishment.
        let down = StubServer::start(StubBehavior::Down).await;
        let client = pool_client(&[&a, &down], 1, Some(1), timings.clone());
        client
            .pool
            .route_directed(rpc(READ, vec![]), &down.addr())
            .await
            .unwrap_err();
        suspended_for_base(&client, &down, "the failed establishment");

        // A measuring connection whose request was not answered.
        let (first, erring) = (
            stub_at(0, 100).await,
            StubServer::start(StubBehavior::JsonRpcError).await,
        );
        let client = measured_pool(
            &[&first, &erring],
            Some(1),
            ServerOrder::Measured,
            timings,
            None,
            script_draw(&identity(2), 0.5),
        );
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        client.pool.run_remeasure_round().await;
        assert_eq!(erring.requests(HEADERS), 1);
        suspended_for_base(&client, &erring, "the unanswered measurement");
    });
}

/// T38.6.4.17 (f): a request addressed to B, a server that is not maintained, is dropped by its caller after B accepted
/// the connection and received the request, before the answer. The connection that request opened is released then,
/// not left to the idle cutoff, B is not suspended, its count of failures in a row is 1, and B never joins the
/// maintained set (R38.6.4g).
#[test]
fn t38_6_4_17_f_a_dropped_directed_request_releases_its_connection() {
    use futures::future::{select, Either};
    block_on(async {
        // A request bound far beyond the steps of the test, so that the request ends only by its drop.
        let timings = ElectrumPoolTimings {
            request: ms(10_000),
            ..test_timings()
        };
        let idle_cutoff = timings.idle_cutoff.as_secs_f64();
        let (_a, b, client) = a_maintained_b_out(timings).await;
        wait_until_free(&client, &b).await;
        b.hold_replies(READ, true);
        let accepted = b.accepted();
        let joined = std::sync::atomic::AtomicBool::new(false);
        let to_b = b.addr();
        let mut request = Box::pin(client.pool.route_directed(rpc(READ, vec![json!(5)]), &to_b));
        let received = Box::pin(wait_until("B to accept the connection and receive the request", || {
            joined.fetch_or(snap(&client, 1).maintained, AtomicOrdering::SeqCst);
            b.accepted() > accepted && b.requests(READ) >= 1
        }));
        match select(request.as_mut(), received).await {
            Either::Left((result, _)) => panic!("the request ended on {result:?} while B holds its answer"),
            Either::Right(_) => (),
        }
        drop(request);
        let dropped = Instant::now();
        while snap(&client, 1).connected {
            joined.fetch_or(snap(&client, 1).maintained, AtomicOrdering::SeqCst);
            assert!(
                dropped.elapsed() < Duration::from_secs(2),
                "the connection of B is still open {:?} after the drop (idle cutoff {idle_cutoff} s)",
                dropped.elapsed()
            );
            Timer::sleep(0.01).await;
        }
        let state = snap(&client, 1);
        assert!(!state.maintained && !joined.load(AtomicOrdering::SeqCst), "{state:?}");
        assert_eq!(state.suspended_until, None, "{state:?}");
        assert_eq!(state.suspension_level, 1, "{state:?}");
        b.hold_replies(READ, false);
    });
}

/// The method of the second request of T38.6.4.17 (g), held and answered apart from the first one's.
const SECOND: &str = "blockchain.estimatefee";

/// T38.6.4.17 (g) in one order: two requests addressed to B, a server that is not maintained, the second sent while the
/// first, which opened the connection, waits for its answer. The answer of the opener is written first when
/// `opener_first`, else the answer of the second request. B accepts one connection; when the first answer arrives the
/// connection stays open and the other request is answered over it; it is released after that, as one release: B is
/// not suspended and its count of failures in a row is 1 (status note of 2026-12-14 before R38.6.4g, item (c)).
async fn two_requests_over_one_connection(opener_first: bool) {
    use futures::future::{select, Either};
    let timings = ElectrumPoolTimings {
        request: ms(10_000),
        ..test_timings()
    };
    let (_a, b, client) = a_maintained_b_out(timings).await;
    wait_until_free(&client, &b).await;
    b.set_result(SECOND, json!(0.0001));
    b.hold_replies(READ, true);
    b.hold_replies(SECOND, true);
    let accepted = b.accepted();
    let to_b = b.addr();
    let mut opener = Box::pin(client.pool.route_directed(rpc(READ, vec![json!(5)]), &to_b));
    match select(
        opener.as_mut(),
        Box::pin(wait_until("B to receive the first request", || b.requests(READ) >= 1)),
    )
    .await
    {
        Either::Left((result, _)) => panic!("the first request ended on {result:?} while B holds its answer"),
        Either::Right(_) => (),
    }
    let mut second = Box::pin(client.pool.route_directed(rpc(SECOND, vec![]), &to_b));
    match select(
        select(opener.as_mut(), second.as_mut()),
        Box::pin(wait_until("B to receive the second request", || {
            b.requests(SECOND) >= 1
        })),
    )
    .await
    {
        Either::Left(_) => panic!("a request ended while B holds both answers"),
        Either::Right(_) => (),
    }
    assert_eq!(b.accepted(), accepted + 1, "both requests go over one connection");
    let (first, mut later, later_method) = if opener_first {
        b.hold_replies(READ, false);
        (opener, second, SECOND)
    } else {
        b.hold_replies(SECOND, false);
        (second, opener, READ)
    };
    match select(first, later.as_mut()).await {
        Either::Left((result, _)) => {
            result.unwrap();
        },
        Either::Right((result, _)) => panic!("the request answered later ended first on {result:?}"),
    }
    // The connection stays open for the request still waiting, which is answered over it.
    match select(later.as_mut(), Box::pin(Timer::sleep(0.2))).await {
        Either::Left((result, _)) => panic!("the held request ended on {result:?}"),
        Either::Right(_) => (),
    }
    let state = snap(&client, 1);
    assert!(state.connected && !state.maintained, "{state:?}");
    b.hold_replies(later_method, false);
    later.await.unwrap();
    wait_until("the connection of B to be released", || !snap(&client, 1).connected).await;
    assert_eq!(b.accepted(), accepted + 1);
    let state = snap(&client, 1);
    assert!(!state.maintained, "{state:?}");
    assert_eq!(state.suspended_until, None, "{state:?}");
    assert_eq!(state.suspension_level, 1, "one release: {state:?}");
}

/// T38.6.4.17 (g): the request that opened the connection is answered first.
#[test]
fn t38_6_4_17_g_the_last_request_releases_the_connection_opener_answered_first() {
    block_on(two_requests_over_one_connection(true));
}

/// T38.6.4.17 (g), the mirrored order: the second request is answered first; the connection stays open for the opener.
#[test]
fn t38_6_4_17_g_the_last_request_releases_the_connection_second_answered_first() {
    block_on(two_requests_over_one_connection(false));
}

/// T38.6.4.17 (h) for one side: the two requests of (g) addressed to B, a server that is not maintained, the second
/// sent while the first, which opened the connection, waits for its answer; then one of them is dropped by its caller
/// before its answer (the opener when `drop_opener`, else the second request). B accepts one connection; after the
/// drop the connection stays open and the other request is answered over it; when both have ended the connection is
/// released, without the idle cutoff, as one release: B is not suspended and its count of failures in a row is 1
/// (status note of 2026-12-14 before R38.6.4g, item (c)).
async fn two_requests_one_dropped(drop_opener: bool) {
    use futures::future::{select, Either};
    let timings = ElectrumPoolTimings {
        request: ms(10_000),
        ..test_timings()
    };
    let idle_cutoff = timings.idle_cutoff.as_secs_f64();
    let (_a, b, client) = a_maintained_b_out(timings).await;
    wait_until_free(&client, &b).await;
    b.set_result(SECOND, json!(0.0001));
    b.hold_replies(READ, true);
    b.hold_replies(SECOND, true);
    let accepted = b.accepted();
    let to_b = b.addr();
    let mut opener = Box::pin(client.pool.route_directed(rpc(READ, vec![json!(5)]), &to_b));
    match select(
        opener.as_mut(),
        Box::pin(wait_until("B to receive the first request", || b.requests(READ) >= 1)),
    )
    .await
    {
        Either::Left((result, _)) => panic!("the first request ended on {result:?} while B holds its answer"),
        Either::Right(_) => (),
    }
    let mut second = Box::pin(client.pool.route_directed(rpc(SECOND, vec![]), &to_b));
    match select(
        select(opener.as_mut(), second.as_mut()),
        Box::pin(wait_until("B to receive the second request", || {
            b.requests(SECOND) >= 1
        })),
    )
    .await
    {
        Either::Left(_) => panic!("a request ended while B holds both answers"),
        Either::Right(_) => (),
    }
    assert_eq!(b.accepted(), accepted + 1, "both requests go over one connection");
    let (mut kept, kept_method) = if drop_opener {
        drop(opener);
        (second, SECOND)
    } else {
        drop(second);
        (opener, READ)
    };
    // The connection stays open for the request that was not dropped, which is answered over it.
    match select(kept.as_mut(), Box::pin(Timer::sleep(0.2))).await {
        Either::Left((result, _)) => panic!("the held request ended on {result:?}"),
        Either::Right(_) => (),
    }
    let state = snap(&client, 1);
    assert!(state.connected && !state.maintained, "{state:?}");
    b.hold_replies(kept_method, false);
    kept.await.unwrap();
    let ended = Instant::now();
    while snap(&client, 1).connected {
        assert!(
            ended.elapsed() < Duration::from_secs(2),
            "the connection of B is still open {:?} after both requests ended (idle cutoff {idle_cutoff} s)",
            ended.elapsed()
        );
        Timer::sleep(0.01).await;
    }
    assert_eq!(b.accepted(), accepted + 1);
    let state = snap(&client, 1);
    assert!(!state.maintained, "{state:?}");
    assert_eq!(state.suspended_until, None, "{state:?}");
    assert_eq!(state.suspension_level, 1, "one release: {state:?}");
    b.hold_replies(READ, false);
    b.hold_replies(SECOND, false);
}

/// T38.6.4.17 (h): the request that opened the connection is dropped before its answer.
#[test]
fn t38_6_4_17_h_the_other_request_is_answered_when_the_opener_is_dropped() { block_on(two_requests_one_dropped(true)); }

/// T38.6.4.17 (h): the second request is dropped before its answer; the connection stays open for the opener.
#[test]
fn t38_6_4_17_h_the_opener_is_answered_when_the_other_request_is_dropped() {
    block_on(two_requests_one_dropped(false));
}

// ---- CRD ch.38 T38.6.4.18: the servers follow the shared node health record (status note of 2026-12-15 before
// R38.6.4g) ---------------------------------------------------------------------------------------------------------

/// The lengths of the holds divided by ten: 2 s doubling to 360 s, and 30 s for a resource refusal.
fn tenth_timings() -> ElectrumPoolTimings { with_holds(test_timings(), ms(2_000), ms(360_000), ms(30_000)) }

/// Whether `left`, read right after a hold started, is that of a hold of `secs`.
fn is_about(left: f64, secs: f64) -> bool { left <= secs && left > secs - 1.5 }

/// The `hold_reason` the `electrum_servers` request shows for `server`.
fn hold_reason_of(client: &ElectrumClientImpl, server: &StubServer) -> Json {
    serde_json::to_value(view_of(client, server)).unwrap()["hold_reason"].clone()
}

/// The rejection of the protocol versions offered.
fn version_rejection() -> Json { json!({"code": 1, "message": "unsupported protocol version: 1.4"}) }

/// Asks `server` by a directed request that fails.
async fn fail_once(client: &ElectrumClientImpl, server: &StubServer) -> String {
    client
        .pool
        .route_directed(rpc(READ, vec![]), &server.addr())
        .await
        .unwrap_err()
}

/// T38.6.4.18 (a): with three free servers the suspensions of a failing server double up to the cap of one hour
/// (scaled), each of them after the one before has ended.
#[test]
fn t38_6_4_18_a_the_suspensions_double_up_to_one_hour() {
    block_on(async {
        let failing = StubServer::start(StubBehavior::Down).await;
        let (b, c) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&failing, &b, &c], 1, None, tenth_timings());
        for secs in [2., 4., 8., 16., 32., 64., 128., 256., 360., 360.] {
            fail_once(&client, &failing).await;
            let left = seconds_until(snap(&client, 0).suspended_until);
            assert!(is_about(left, secs), "suspended for {left:.1} s, expected {secs} s");
            client.pool.lapse_hold_for_test(&failing.addr());
        }
        assert_eq!(snap(&client, 0).suspension_level, 10);
    });
}

/// T38.6.4.18 (a): a suspended server is not a free one. With two of three servers suspended the suspension of the
/// third has the first length, however often it failed before.
#[test]
fn t38_6_4_18_a_a_suspended_server_does_not_count_as_free() {
    block_on(async {
        let servers = [
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Down).await,
        ];
        let client = pool_client(&[&servers[0], &servers[1], &servers[2]], 1, None, tenth_timings());
        let left = |rank: usize| seconds_until(snap(&client, rank).suspended_until);
        for secs in [2., 4.] {
            fail_once(&client, &servers[2]).await;
            assert!(is_about(left(2), secs), "{:.1} s, expected {secs} s", left(2));
            client.pool.lapse_hold_for_test(&servers[2].addr());
        }
        fail_once(&client, &servers[0]).await;
        fail_once(&client, &servers[1]).await;
        fail_once(&client, &servers[2]).await;
        assert!(is_about(left(2), 2.), "{:.1} s, expected the first length", left(2));
        assert_eq!(snap(&client, 2).suspension_level, 3, "the failure was counted");
    });
}

/// T38.6.4.18 (b): refusals with the code -101 in a row give holds of 300, 300, 300, 300 and 320 units, whether the
/// refusal answers `server.version` or a request. A refusal and the end of the connection it came over take one place in
/// the row. No path connects the server while the hold runs.
#[test]
fn t38_6_4_18_b_resource_refusals_share_the_row_of_the_failures() {
    block_on(async {
        let refusing = StubServer::start(StubBehavior::Answer).await;
        let (b, c) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        refusing.set_error_object(READ, refusal());
        let client = pool_client(&[&refusing, &b, &c], 1, None, tenth_timings());
        for (place, secs) in (1u32..).zip([30., 30., 30., 30., 32.]) {
            let at_version = place % 2 == 0;
            refusing.set_version_error(at_version.then(refusal));
            let _ = client.pool.route_directed(rpc(READ, vec![]), &refusing.addr()).await;
            let state = snap(&client, 0);
            let left = state.hold_left.expect("the server is on hold");
            assert!(is_about(left, secs), "refusal {place}: {left:.1} s, expected {secs} s");
            assert_eq!(state.suspension_level, place, "{state:?}");
            assert_eq!(
                state.suspended_until, None,
                "a resource hold is no suspension: {state:?}"
            );
            assert_eq!(hold_reason_of(&client, &refusing), json!("slow_down"));

            let accepted = refusing.accepted();
            assert_eq!(accepted, place as usize);
            assert!(fail_once(&client, &refusing).await.contains("on hold"));
            assert!(!client.pool.probe_server(&refusing.addr(), ms(400)).await);
            client.pool.run_pass().await;
            assert_eq!(refusing.accepted(), accepted, "no path connects the server");
            assert_eq!(
                snap(&client, 0).suspension_level,
                place,
                "an attempt on hold is no failure"
            );
            client.pool.lapse_hold_for_test(&refusing.addr());
        }
    });
}

/// T38.6.4.18 (b): a refusal over a connection that has been open for 30 s (scaled) is the first failure of a new row, and
/// the end of the connection does not take a second place in it.
#[test]
fn t38_6_4_18_b_a_refusal_over_a_settled_connection_starts_the_row_over() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Down).await;
        let client = pool_client(&[&server], 1, None, tenth_timings());
        for _ in 0..3 {
            fail_once(&client, &server).await;
        }
        assert_eq!(snap(&client, 0).suspension_level, 3);
        server.set_behavior(StubBehavior::Answer).await;
        server.set_error_object(READ, refusal());
        wait_until("the gap to lapse", || snap(&client, 0).retry_gap_until.is_none()).await;
        client.pool.run_pass().await;
        assert!(snap(&client, 0).maintained);
        Timer::sleep(client.pool.timings.settled_after.as_secs_f64() + 0.05).await;
        let _ = client.pool.route_directed(rpc(READ, vec![]), &server.addr()).await;
        wait_until("the connection to end", || server.open_connections() == 0).await;
        let state = snap(&client, 0);
        assert!(state.hold_left.is_some() && !state.connected, "{state:?}");
        assert_eq!(state.suspension_level, 1, "{state:?}");
    });
}

/// T38.6.4.18 (c): a server that answers `server.version` with the code 1, and one that answers with a version outside the
/// client's range. No request, no readiness probe, no re-measure round and no history probe connects it, it does not
/// count toward the floor and it is not shown as removed. After its hold a pass connects it: when it rejects again its
/// hold is the next one of the row, and when it accepts it answers requests again.
#[test]
fn t38_6_4_18_c_a_server_that_rejects_the_version_is_left_out_until_a_pass_connects_it() {
    block_on(async {
        for with_error in [true, false] {
            let rejecting = StubServer::start(StubBehavior::Answer).await;
            let (b, c) = (
                StubServer::start(StubBehavior::Answer).await,
                StubServer::start(StubBehavior::Answer).await,
            );
            let reject = || match with_error {
                true => rejecting.set_version_error(Some(version_rejection())),
                false => rejecting.set_version("9.9"),
            };
            reject();
            rejecting.set_result(READ, json!("00"));
            let client = measured_pool(
                &[&rejecting, &b, &c],
                None,
                ServerOrder::Measured,
                ElectrumPoolTimings {
                    maintenance_interval: ms(20_000),
                    ..tenth_timings()
                },
                None,
                script_draw(&identity(3), 0.5),
            );
            client.pool.run_pass().await;
            assert_eq!(maintained(&client), vec![1, 2]);
            let state = snap(&client, 0);
            assert!(!state.removed, "with_error {with_error}: {state:?}");
            assert_eq!(hold_reason_of(&client, &rejecting), json!("wrong_kind"));
            assert!(view_of(&client, &rejecting).suspended && !view_of(&client, &rejecting).removed);
            assert!(is_about(seconds_until(state.suspended_until), 2.), "{state:?}");
            assert_eq!(client.pool.usable_count(), 2);
            assert!(!client.server_addrs().contains(&rejecting.addr()));

            // Nothing but a pass connects it, also when its hold has ended.
            for lapsed in [false, true] {
                if lapsed {
                    client.pool.lapse_hold_for_test(&rejecting.addr());
                    assert_eq!(hold_reason_of(&client, &rejecting), Json::Null);
                }
                let error = fail_once(&client, &rejecting).await;
                assert!(
                    error.contains(&rejecting.addr()) && error.contains("version"),
                    "{error}"
                );
                assert!(!client.pool.probe_server(&rejecting.addr(), ms(400)).await);
                client.pool.run_remeasure_round().await;
                let claimed = client.claim_contract_history_probes(0., 0., None);
                assert!(!claimed.contains(&rejecting.addr()), "{claimed:?}");
                assert_ne!(ask(&client, READ).await.unwrap(), rejecting.addr());
                assert_eq!(rejecting.accepted(), 1, "lapsed {lapsed}");
            }

            // The pass after the hold (and after the gap between two attempts, which is shorter) connects it. It rejects
            // again: the next hold of the row.
            wait_until("the gap to lapse", || snap(&client, 0).retry_gap_until.is_none()).await;
            client.pool.run_pass().await;
            assert_eq!(rejecting.accepted(), 2);
            let state = snap(&client, 0);
            assert_eq!(state.suspension_level, 2, "{state:?}");
            assert!(is_about(seconds_until(state.suspended_until), 4.), "{state:?}");
            client.pool.run_pass().await;
            assert_eq!(rejecting.accepted(), 2, "no pass connects it while its hold runs");

            // It accepts: an ordinary server again.
            rejecting.set_version_error(None);
            rejecting.set_version("1.4");
            client.pool.lapse_hold_for_test(&rejecting.addr());
            wait_until("the gap to lapse", || snap(&client, 0).retry_gap_until.is_none()).await;
            client.pool.run_pass().await;
            assert_eq!(maintained(&client), vec![0, 1, 2]);
            assert_eq!(client.pool.usable_count(), 3);
            assert_eq!(hold_reason_of(&client, &rejecting), Json::Null);
            let (addr, _) = client
                .pool
                .route_directed(rpc(READ, vec![]), &rejecting.addr())
                .await
                .unwrap();
            assert_eq!(addr.0, rejecting.addr());
        }
    });
}

/// T38.6.4.18 (c): a server that rejects the version does not count toward the floor: with a floor of two and one
/// other server the passes come at the regular cadence. It is not a free one for the holds of the others either.
#[test]
fn t38_6_4_18_c_a_left_out_server_counts_neither_toward_the_floor_nor_as_free() {
    block_on(async {
        let rejecting = StubServer::start(StubBehavior::BadVersion).await;
        let (b, c) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        let client = pool_client(&[&rejecting, &b, &c], 3, None, tenth_timings());
        client.pool.run_pass().await;
        assert_eq!(client.pool.next_pass_delay(), client.pool.timings.maintenance_interval);
        // Its hold ends, the mark stays.
        client.pool.lapse_hold_for_test(&rejecting.addr());
        for _ in 0..2 {
            client.pool.lapse_hold_for_test(&b.addr());
            fail_once(&client, &b).await;
            let left = seconds_until(snap(&client, 1).suspended_until);
            assert!(is_about(left, 2.), "two servers are free: {left:.1} s");
        }
    });
}

/// T38.6.4.18 (c): the first rejection of a row is logged as a warning that names the server and the length of the
/// hold; the second one of the row is not. No line shows the text of the server's answer.
#[test]
fn t38_6_4_18_c_the_first_rejection_of_a_row_is_warned_about() {
    let capturing = crate::eth::alloy_compat::transport::test_support::install_log_capture();
    block_on(async {
        let ticker = "REJ18C";
        let rejecting = StubServer::start(StubBehavior::Answer).await;
        rejecting.set_version_error(Some(json!({"code": 1, "message": "words of the server"})));
        let client = checked_pool(
            &[&rejecting],
            PoolSetup {
                spread_reads: false,
                tip_checks: false,
                ..PoolSetup::new(ticker)
            },
            tenth_timings(),
            script_draw(&[], 0.5),
        );
        for _ in 0..2 {
            wait_until("the gap to lapse", || snap(&client, 0).retry_gap_until.is_none()).await;
            client.pool.run_pass().await;
            client.pool.lapse_hold_for_test(&rejecting.addr());
        }
        assert_eq!(rejecting.accepted(), 2);
        if !capturing {
            return;
        }
        let lines = warn_lines(ticker);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(&rejecting.addr()) && lines[0].contains("version") && lines[0].contains("2 s"),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains("words of the server"), "{}", lines[0]);
    });
}

/// T38.6.4.18 (d): with every server rejecting the version, the next pass runs at the end of the first hold, and a
/// request in between fails without a connection attempt with an error that names the servers.
#[test]
fn t38_6_4_18_d_with_every_server_left_out_the_next_pass_runs_at_the_end_of_the_first_hold() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::BadVersion).await,
            StubServer::start(StubBehavior::BadVersion).await,
        );
        let hold = 1.;
        let timings = with_holds(test_timings(), ms(1_000), ms(60_000), ms(15_000));
        let client = pool_client(&[&a, &b], 1, None, timings);
        start(&client);
        wait_until("both servers to be left out", || client.pool.usable_count() == 0).await;
        assert_eq!((a.accepted(), b.accepted()), (1, 1));
        let error = ask(&client, READ).await.unwrap_err();
        assert!(
            error.contains(TICKER) && error.contains(&a.addr()) && error.contains(&b.addr()),
            "{error}"
        );
        assert_eq!((a.accepted(), b.accepted()), (1, 1), "the request connected no server");

        a.set_behavior(StubBehavior::Answer).await;
        wait_until("a pass to connect the first server", || maintained(&client) == vec![0]).await;
        let waited = a.accept_times()[1].duration_since(a.accept_times()[0]).as_secs_f64();
        assert!(waited >= hold - 0.05 && waited < hold + 0.5, "{waited:.3} s");
        assert_eq!(ask(&client, READ).await.unwrap(), a.addr());
    });
}

/// T38.6.4.18 (d): with fewer usable servers than the floor the passes run at the regular interval; when a request finds
/// the last usable server rejecting the version, the next pass runs when the first hold ends and not at that interval.
#[test]
fn t38_6_4_18_d_a_request_that_leaves_the_last_server_out_retimes_the_next_pass() {
    block_on(async {
        let a = StubServer::start(StubBehavior::BadVersion).await;
        let b = StubServer::start(StubBehavior::Down).await;
        let timings = with_holds(test_timings(), ms(600), ms(60_000), ms(15_000));
        let interval = timings.maintenance_interval;
        let client = pool_client(&[&a, &b], 2, None, timings);
        start(&client);
        wait_until("the first pass to fail", || {
            snap(&client, 0).suspension_level == 1 && snap(&client, 1).suspension_level == 1
        })
        .await;
        assert_eq!(client.pool.usable_count(), 1);
        assert_eq!(client.pool.next_pass_delay(), interval);
        // Past the hold of the first server: no pass runs then.
        Timer::sleep(0.9).await;
        assert_eq!(a.accepted(), 1);

        b.set_behavior(StubBehavior::BadVersion).await;
        fail_once(&client, &b).await;
        assert_eq!(client.pool.usable_count(), 0);
        wait_until("a pass to ask the first server again", || a.accepted() == 2).await;
    });
}

/// T38.6.4.18 (e): the retry over all servers asks the servers that are not suspended, then those whose suspension has
/// ended and that have not been connected since, then the suspended ones, the one whose suspension ends first before
/// the others.
#[test]
fn t38_6_4_18_e_the_retry_asks_a_suspended_server_after_the_others() {
    block_on(async {
        let refusing = StubBehavior::RefuseAfter(0);
        // Ranked: the later suspended, the earlier suspended, the one whose suspension has ended, the free one.
        let servers = [
            StubServer::start(refusing).await,
            StubServer::start(refusing).await,
            StubServer::start(refusing).await,
            StubServer::start(refusing).await,
        ];
        let refs: Vec<&StubServer> = servers.iter().collect();
        // One attempt at a time.
        let client = pool_client(&refs, 1, Some(1), tenth_timings());
        for index in [2, 1, 0] {
            fail_once(&client, &servers[index]).await;
            Timer::sleep(0.02).await;
        }
        client.pool.lapse_hold_for_test(&servers[2].addr());
        ask(&client, READ).await.unwrap_err();
        let mut last: Vec<(Instant, usize)> = servers
            .iter()
            .enumerate()
            .map(|(index, server)| (*server.accept_times().last().unwrap(), index))
            .collect();
        last.sort();
        let order: Vec<usize> = last.into_iter().map(|(_, index)| index).collect();
        assert_eq!(order, vec![3, 2, 1, 0]);
    });
}

/// The timings of the activation rounds: a round of 500 ms, 200 ms between two rounds, an establishment bound of
/// four rounds.
fn round_timings() -> ElectrumPoolTimings {
    ElectrumPoolTimings {
        establishment: ms(2_000),
        call_budget: ms(6_000),
        ..with_rounds(tenth_timings(), ms(500), ms(200))
    }
}

/// The request for a server that closes its first two connections at once and hands the later ones on to `server`, and
/// the count of the connections it accepted. The place of a connection decides, so no test has to change the behavior
/// of a stub between two attempts.
async fn refusing_two_before(server: &StubServer) -> (ElectrumRpcRequest, Arc<TestCounter>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let request = ElectrumRpcRequest {
        url: listener.local_addr().unwrap().to_string(),
        ..server.request()
    };
    let accepted = Arc::new(TestCounter::new(0));
    let (count, addr) = (accepted.clone(), server.addr());
    spawn(async move {
        while let Ok((mut client_side, _)) = listener.accept().await {
            if count.fetch_add(1, AtomicOrdering::SeqCst) < 2 {
                continue;
            }
            let mut server_side = tokio::net::TcpStream::connect(&addr).await.unwrap();
            spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut client_side, &mut server_side).await;
            });
        }
    });
    (request, accepted)
}

/// T38.6.4.18 (f): a server that refuses the first two attempts and accepts the third enables the coin.
#[test]
fn t38_6_4_18_f_a_server_that_accepts_the_third_attempt_enables_the_coin() {
    block_on(async {
        let server = StubServer::start(StubBehavior::Answer).await;
        let (request, accepted) = refusing_two_before(&server).await;
        // A round ends with its attempts, so the long bounds cost no time; on a loaded host they keep an attempt that
        // takes longer than 500 ms from using up a round in which no attempt begins.
        let timings = ElectrumPoolTimings {
            establishment: ms(5_000),
            probe_round: ms(5_000),
            ..round_timings()
        };
        let client = pool_client_of(vec![request], 1, None, timings);
        let probe = client.activation_probe().boxed().timeout(Duration::from_secs(8));
        probe.await.unwrap().unwrap();
        assert_eq!(accepted.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(maintained(&client), vec![0]);
        // The whole wait is one place in the row, which the connection keeps.
        assert_eq!(snap(&client, 0).suspension_level, 1);
        wait_until("the probe to end", || client.pool.probe_ended()).await;
        assert_eq!(
            accepted.load(AtomicOrdering::SeqCst),
            3,
            "no round starts after the success"
        );
    });
}

/// T38.6.4.18 (f): a server whose establishment takes longer than one round and less than its bound enables the coin,
/// over one connection, while another server is asked again in each round.
#[test]
fn t38_6_4_18_f_an_establishment_longer_than_a_round_enables_the_coin_over_one_connection() {
    block_on(async {
        let slow = StubServer::start(StubBehavior::Answer).await;
        let refusing = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        slow.hold_new_connections(true);
        let client = pool_client(&[&slow, &refusing], 1, None, round_timings());
        let started = Instant::now();
        let lets_go = async {
            // Past the end of the first round and into the third.
            while refusing.accepted() < 3 {
                assert!(started.elapsed() < Duration::from_secs(6), "no third round");
                Timer::sleep(0.005).await;
            }
            slow.hold_new_connections(false);
        };
        let (result, _) = futures::future::join(client.activation_probe(), lets_go).await;
        result.unwrap();
        assert!(started.elapsed() >= ms(500), "{:?}", started.elapsed());
        assert_eq!(slow.accepted(), 1);
        assert_eq!(maintained(&client), vec![0]);
    });
}

/// T38.6.4.18 (f), CRD ch.64 R64.8 item 2: a server whose attempt runs through every round is asked once, also after that
/// attempt has failed.
#[test]
fn t38_6_4_18_f_a_server_whose_attempt_runs_is_not_asked_a_second_time() {
    block_on(async {
        let silent = StubServer::start(StubBehavior::Silent).await;
        let refusing = StubServer::start(StubBehavior::RefuseAfter(0)).await;
        let client = pool_client(&[&silent, &refusing], 1, None, round_timings());
        let error = client.activation_probe().await.unwrap_err();
        assert_eq!((silent.accepted(), refusing.accepted()), (1, 3), "{error}");
        assert_eq!(error.matches(&silent.addr()).count(), 1, "{error}");
        assert_eq!(snap(&client, 0).suspension_level, 1);
    });
}

/// T38.6.4.18 (f): with every server refusing the build fails after the third round, names each server once, and each
/// server has one failure in its row.
#[test]
fn t38_6_4_18_f_with_every_server_refusing_the_build_fails_after_the_third_round() {
    block_on(async {
        let (dropping, down, rejecting) = (
            StubServer::start(StubBehavior::RefuseAfter(0)).await,
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::BadVersion).await,
        );
        let client = pool_client(&[&dropping, &down, &rejecting], 1, None, round_timings());
        let started = Instant::now();
        let error = client.activation_probe().await.unwrap_err();
        let elapsed = started.elapsed();
        // Each round ends with its attempts, so the two pauses are nearly the whole wait.
        assert!(elapsed >= ms(400) && elapsed < ms(1_400), "{elapsed:?}");
        for server in [&dropping, &down, &rejecting] {
            let addr = server.addr();
            assert_eq!(error.matches(&addr).count(), 1, "{addr} in {error}");
            assert_eq!(snap_of(&client, server).suspension_level, 1, "{addr}");
        }
        assert_eq!((dropping.accepted(), rejecting.accepted()), (3, 3));
    });
}

/// T38.6.4.18 (f): with every server on a resource hold no server is left to ask: the build fails without a further
/// round and names each server.
#[test]
fn t38_6_4_18_f_with_every_server_on_a_resource_hold_the_build_fails_without_a_further_round() {
    block_on(async {
        let (a, b) = (
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Answer).await,
        );
        a.set_version_error(Some(refusal()));
        b.set_version_error(Some(refusal()));
        let client = pool_client(&[&a, &b], 1, None, ElectrumPoolTimings {
            call_budget: ms(20_000),
            ..with_rounds(round_timings(), ms(5_000), ms(5_000))
        });
        let started = Instant::now();
        let error = client.activation_probe().await.unwrap_err();
        assert!(started.elapsed() < ms(4_000), "{:?}", started.elapsed());
        assert_eq!((a.accepted(), b.accepted()), (1, 1));
        for server in [&a, &b] {
            let named = format!("{}: refused for its resource limit", server.addr());
            assert_eq!(error.matches(&named).count(), 1, "{error}");
        }
    });
}

/// T38.6.4.18 (g): `electrum_servers` shows `hold_reason` for a suspended server, for one on a resource hold, for one
/// that rejected the version and for a demoted one, and `null` for a server without a hold.
#[test]
fn t38_6_4_18_g_the_servers_view_shows_the_reason_of_the_hold() {
    block_on(async {
        let (first, free, down, silent, held, rejecting) = (
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::Down).await,
            StubServer::start(StubBehavior::Silent).await,
            StubServer::start(StubBehavior::Answer).await,
            StubServer::start(StubBehavior::BadVersion).await,
        );
        held.set_error_object(READ, refusal());
        let listed = [&first, &free, &down, &silent, &held, &rejecting];
        let client = pool_client(&listed, 1, Some(1), tenth_timings());
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![1]);
        for server in [&down, &silent, &rejecting] {
            fail_once(&client, server).await;
        }
        let _ = client.pool.route_directed(rpc(READ, vec![]), &held.addr()).await;
        let shown = |server: &StubServer| {
            let view = view_of(&client, server);
            (hold_reason_of(&client, server), view.suspended, view.removed)
        };
        assert_eq!(shown(&free), (Json::Null, false, false));
        assert_eq!(shown(&down), (json!("unreachable"), true, false));
        assert_eq!(shown(&silent), (json!("timeout"), true, false));
        assert_eq!(shown(&held), (json!("slow_down"), false, false));
        assert_eq!(shown(&rejecting), (json!("wrong_kind"), true, false));

        // The first server comes back, outranks the only member of the set, and that member is demoted.
        first.set_behavior(StubBehavior::Answer).await;
        client.pool.lapse_hold_for_test(&first.addr());
        wait_until("the gap of the first server to lapse", || {
            snap(&client, 0).retry_gap_until.is_none()
        })
        .await;
        client.pool.run_pass().await;
        assert_eq!(maintained(&client), vec![0]);
        assert_eq!(shown(&first), (Json::Null, false, false));
        assert_eq!(shown(&free), (json!("demoted"), true, false));
    });
}
