//! The chain time in the readiness check before a swap (maintainer decision of 2026-12-17 under CRD ch.51 R100, T75),
//! over scripted Electrum servers and a scripted own daemon, and the median time past over the proof-of-node headers
//! of CRD ch.37 R37.5.12. The checks run at a given time, so no test waits for the windows to pass.

use super::*;
use crate::answer_stub::{http_response, serve};
use crate::swap_evidence::{shared_readiness_probes, ProbePurpose, ReadinessProbes, ReadinessSettings, ReadyRun};
use crate::utxo::rpc_clients::{ElectrumClient, NativeClient, NativeClientImpl};
use serialization::CoinVariant;

const TIP_REQUEST: &str = "blockchain.headers.subscribe";
const LIST_REQUEST: &str = "blockchain.block.headers";
const HEADER_REQUEST: &str = "blockchain.block.header";
const UNREADABLE: &str = "DOC: swap evidence not available (the chain time cannot be read)";
const TIP: u64 = 800;
/// The time of the first check of a test, which its later checks count from.
const START: f64 = 1_000_000.;

/// The check of one attempt per host and no retry.
fn run_of(mode: ReadyMode) -> ReadyRun {
    ReadyRun {
        mode,
        settings: ReadinessSettings {
            attempts: 1,
            ..ReadinessSettings::default()
        },
    }
}

/// A coin over `servers` on a node that asks them in the listed order and sends no header request of its own.
fn quiet_fields(servers: &[StubServer], field: Option<&str>) -> UtxoCoinFields {
    let servers: Vec<&StubServer> = servers.iter().collect();
    adopted_fields_on(
        &servers,
        field,
        json!({
            "electrum_tip_checks": false,
            "electrum_server_order": "listed",
            "electrum_spread_reads": false,
        }),
    )
}

/// The chain-time judgement of `coin`, as a swap start asks it, at `now`.
async fn judge(coin: &UtxoCoinFields, now: f64) -> Result<(), String> {
    let (ticker, policy) = (&coin.conf.ticker, coin.swap_evidence.clone());
    utxo_common::chain_time_ready_at(ticker, ticker, coin, &policy, run_of(ReadyMode::Strict), now).await
}

/// Every height of the chain of `server` up to the tip, with headers that no layout and no time-only reading takes.
fn show_unreadable_chain(server: &StubServer) {
    for height in TIP - 10..=TIP {
        server.set_chain_header(height, &"00".repeat(79));
    }
    server.set_tip(TIP);
}

/// The tip requests and the header-list requests each server has got.
fn reads(servers: &[StubServer]) -> Vec<(usize, usize)> {
    servers
        .iter()
        .map(|server| (server.requests(TIP_REQUEST), server.requests(LIST_REQUEST)))
        .collect()
}

/// The requests of `after` that `before` does not hold.
fn since(before: &[(usize, usize)], after: &[(usize, usize)]) -> Vec<(usize, usize)> {
    before
        .iter()
        .zip(after)
        .map(|(before, after)| (after.0 - before.0, after.1 - before.1))
        .collect()
}

fn client_of(coin: &UtxoCoinFields) -> ElectrumClient {
    match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => client.clone(),
        _ => panic!("an Electrum coin"),
    }
}

// ---- CRD ch.37 R37.5.12e (d) ----

/// The median time past over a window of proof-of-node headers, and over one that holds both header formats, comes
/// from the one header-list request of the query: no header is asked one by one.
#[test]
fn the_median_over_proof_of_node_headers_needs_one_list_request() {
    let windows = [
        (
            3_221_273,
            include_str!("../../../kdf_chain/src/test_data/pon_3221263_x11_v100.hex"),
            1_797_536_674,
        ),
        (
            2_020_005,
            include_str!("../../../kdf_chain/src/test_data/pon_2019995_x11_v4_to_v100.hex"),
            1_761_415_235,
        ),
    ];
    for (tip, window, median) in windows {
        block_on(async {
            let servers = start_servers(1).await;
            servers[0].set_tip(tip);
            servers[0].set_result(LIST_REQUEST, json!({"count": 11, "hex": window.trim(), "max": 2016}));
            let coin = quiet_fields(&servers, None);

            assert_eq!(utxo_common::get_current_mtp(&coin).await.unwrap(), median);
            assert_eq!(servers[0].requests(LIST_REQUEST), 1);
            assert_eq!(
                servers[0].last_request(LIST_REQUEST).unwrap()["params"],
                json!([tip - 10, 11])
            );

            let read = client_of(&coin)
                .median_time_past_from(
                    &servers[0].addr(),
                    coin.conf.mtp_block_count,
                    &crate::utxo::header_layout_fallback::HeaderReadPolicy::for_conf(&coin.conf),
                )
                .await
                .unwrap();
            assert_eq!((read.tip, read.mtp), (tip, median));
            assert_eq!(servers[0].requests(LIST_REQUEST), 2);
            assert_eq!(servers[0].requests(HEADER_REQUEST), 0, "no header is asked one by one");
        });
    }
}

// ---- CRD ch.51 T75 ----

/// The healthy case: one tip request and one header-list request to each of two hosts, none within the next five
/// minutes, and the same two hosts asked after them.
#[test]
fn the_healthy_case_reads_from_two_hosts_once_per_five_minutes() {
    block_on(async {
        let servers = start_servers(3).await;
        servers.iter().for_each(|server| show_chain(server, TIP, TIME_LOCK));
        let coin = quiet_fields(&servers, None);
        let before = reads(&servers);
        assert_eq!(judge(&coin, START).await, Ok(()));
        assert_eq!(since(&before, &reads(&servers)), vec![(1, 1), (1, 1), (0, 0)]);

        let before = reads(&servers);
        for later in [0., 60., 299.] {
            assert_eq!(judge(&coin, START + later).await, Ok(()));
        }
        assert_eq!(
            since(&before, &reads(&servers)),
            vec![(0, 0); 3],
            "no read within 5 minutes"
        );

        // The reads took some time, which the records count from their end; 60 s are far more than that.
        assert_eq!(judge(&coin, START + 360.).await, Ok(()));
        assert_eq!(since(&before, &reads(&servers)), vec![(1, 1), (1, 1), (0, 0)]);
        assert!(servers.iter().all(|server| server.requests(HEADER_REQUEST) == 0));
    });
}

/// Servers that answer and whose headers cannot be read: the whole check says so, for a swap start and for the
/// orders, and it passes again once the headers can be read.
#[test]
fn servers_that_answer_with_unreadable_headers_are_not_ready() {
    block_on(async {
        let servers = start_servers(2).await;
        servers.iter().for_each(show_unreadable_chain);
        let coin = utxo_coin_from_fields(quiet_fields(&servers, None));
        let fields = coin.as_ref();
        let client = client_of(fields);
        assert_eq!(
            client.answering_servers(),
            2,
            "the pool has a fresh answer of both servers"
        );
        assert_eq!(coin.swap_evidence_ready().await, Err(UNREADABLE.to_owned()));
        assert_eq!(client.answering_servers(), 2);

        // Another coin over servers of its own, judged at given times.
        let servers = start_servers(2).await;
        servers.iter().for_each(show_unreadable_chain);
        let coin = quiet_fields(&servers, None);
        assert_eq!(judge(&coin, START).await, Err(UNREADABLE.to_owned()));
        let pause = utxo_common::chain_time_ready_at(
            "DOC",
            "DOC",
            &coin,
            &coin.swap_evidence,
            run_of(ReadyMode::Pause),
            START + 1.,
        );
        assert_eq!(pause.await, Err(UNREADABLE.to_owned()), "every attempt has failed");

        servers.iter().for_each(|server| show_chain(server, TIP, TIME_LOCK));
        let before = reads(&servers);
        assert_eq!(
            judge(&coin, START + 2.).await,
            Err(UNREADABLE.to_owned()),
            "a failure counts for a minute"
        );
        assert_eq!(since(&before, &reads(&servers)), vec![(0, 0); 2]);
        assert_eq!(
            judge(&coin, START + 120.).await,
            Ok(()),
            "the headers can be read again"
        );
    });
}

/// Three servers of which one answers with an error, shows unreadable headers, or takes the request and never answers:
/// the third server stands in and the coin stays ready.
#[test]
fn one_of_three_servers_without_a_chain_time_leaves_the_coin_ready() {
    for fault in ["error", "unreadable", "silence"] {
        block_on(async {
            let servers = start_servers(3).await;
            servers.iter().for_each(|server| show_chain(server, TIP, TIME_LOCK));
            match fault {
                "error" => servers[0].set_error(LIST_REQUEST, "internal error"),
                "unreadable" => show_unreadable_chain(&servers[0]),
                _ => {},
            }
            let coin = quiet_fields(&servers, None);
            if fault == "silence" {
                servers[0].set_behavior(StubBehavior::BlackHoleRequests).await;
            }
            let mut run = run_of(ReadyMode::Strict);
            run.settings.probe_timeout_s = 3.;
            let outcome = utxo_common::chain_time_ready_at("DOC", "DOC", &coin, &coin.swap_evidence, run, START).await;
            assert_eq!(outcome, Ok(()), "{fault}");
            assert_eq!(
                servers[2].requests(LIST_REQUEST),
                1,
                "{fault}: the second round asks the third server"
            );
        });
    }
}

/// A trusted server is judged alone, whatever the other server shows.
#[test]
fn a_trusted_server_is_judged_alone() {
    block_on(async {
        for trusted_reads in [true, false] {
            let servers = start_servers(2).await;
            let (readable, other) = if trusted_reads { (0, 1) } else { (1, 0) };
            show_chain(&servers[readable], TIP, TIME_LOCK);
            show_unreadable_chain(&servers[other]);
            let trusted = servers[0].addr();
            let coin = quiet_fields(&servers, Some(&trusted));
            let expected = if trusted_reads {
                Ok(())
            } else {
                Err(UNREADABLE.to_owned())
            };
            assert_eq!(judge(&coin, START).await, expected);
            assert_eq!(servers[0].requests(LIST_REQUEST), 1);
            assert_eq!(servers[1].requests(LIST_REQUEST), 0, "the other server is not asked");
        }
    });
}

/// Coins over one client share a read only when they read the headers the same way: another layout, no structural
/// fallback and another block count each have a read of their own.
#[test]
fn coins_over_one_client_share_the_reads_of_their_own_reader_only() {
    block_on(async {
        let servers = start_servers(2).await;
        servers.iter().for_each(|server| show_chain(server, TIP, TIME_LOCK));
        let first = quiet_fields(&servers, None);
        let over_the_same_client = |change: &dyn Fn(&mut UtxoCoinFields)| {
            let mut coin = utxo_coin_fields_for_test(first.rpc_client.clone(), None, false);
            coin.swap_evidence = first.swap_evidence.clone();
            change(&mut coin);
            coin
        };
        assert_eq!(judge(&first, START).await, Ok(()));

        let before = reads(&servers);
        let twin = over_the_same_client(&|coin| coin.conf.ticker = "DOCTWIN".to_owned());
        assert_eq!(judge(&twin, START + 1.).await, Ok(()));
        assert_eq!(
            since(&before, &reads(&servers)),
            vec![(0, 0); 2],
            "the same reader shares the reads"
        );

        let other_layout = over_the_same_client(&|coin| coin.conf.protocol_header_reader = CoinVariant::Qtum);
        let no_fallback = over_the_same_client(&|coin| coin.conf.header_layout_fallback_families.clear());
        let other_count =
            over_the_same_client(&|coin| coin.conf.mtp_block_count = std::num::NonZeroU64::new(7).unwrap());
        for (what, coin) in [
            ("another layout", other_layout),
            ("no fallback", no_fallback),
            ("another block count", other_count),
        ] {
            let before = reads(&servers);
            assert_eq!(judge(&coin, START + 1.).await, Ok(()), "{what}");
            assert_eq!(since(&before, &reads(&servers)), vec![(1, 1); 2], "{what}");
        }
    });
}

/// The coin whose claims and refunds take their lock time from the clock and not from the chain is checked like every
/// other coin.
#[test]
fn the_coin_with_lock_times_from_the_clock_is_checked_too() {
    block_on(async {
        let servers = start_servers(2).await;
        servers.iter().for_each(show_unreadable_chain);
        let mut fields = quiet_fields(&servers, None);
        fields.conf.ticker = "KMD".to_owned();
        let coin: UtxoStandardCoin = utxo_coin_from_fields(fields);
        assert_eq!(
            coin.swap_evidence_ready().await,
            Err("KMD: swap evidence not available (the chain time cannot be read)".to_owned())
        );
    });
}

// ---- The own daemon ----

/// What the scripted daemon shows, and the methods it was asked.
struct DaemonState {
    readable: bool,
    methods: Vec<String>,
}

/// A full node over HTTP that answers `getblockcount`, and shows its tip block with its median time past while it is
/// readable.
pub(crate) struct OwnDaemonStub {
    port: u16,
    state: Arc<parking_lot::Mutex<DaemonState>>,
}

impl OwnDaemonStub {
    pub(crate) fn start() -> OwnDaemonStub {
        let state = Arc::new(parking_lot::Mutex::new(DaemonState {
            readable: true,
            methods: Vec::new(),
        }));
        let served = state.clone();
        let port = serve(move |request| {
            let body = request.split_once("\r\n\r\n").expect("a request with a body").1;
            let request: Json = json::from_str(body).unwrap();
            let method = request["method"].as_str().unwrap().to_owned();
            let mut state = served.lock();
            state.methods.push(method.clone());
            let hash = "11".repeat(32);
            let result = match method.as_str() {
                "getblockcount" => json!(TIP),
                "getblockhash" if state.readable => json!(hash),
                "getblock" if state.readable => json!({
                    "hash": hash,
                    "confirmations": 1,
                    "size": 1000,
                    "height": TIP,
                    "version": 4,
                    "merkleroot": hash,
                    "tx": [],
                    "time": TIME_LOCK + 10,
                    "mediantime": TIME_LOCK,
                    "nonce": "0",
                    "bits": "171297f6",
                    "difficulty": 1.0,
                    "chainwork": hash,
                }),
                _ => {
                    let error = json!({"result": null, "error": {"code": -1, "message": "no block"}, "id": "0"});
                    return http_response(
                        "500 Internal Server Error",
                        "application/json",
                        error.to_string().as_bytes(),
                    );
                },
            };
            let answer = json!({"result": result, "error": null, "id": "0"}).to_string();
            http_response("200 OK", "application/json", answer.as_bytes())
        });
        OwnDaemonStub { port, state }
    }

    pub(crate) fn client(&self) -> UtxoRpcClientEnum {
        UtxoRpcClientEnum::Native(NativeClient(Arc::new(NativeClientImpl {
            coin_ticker: "DAEMON".to_owned(),
            uri: format!("http://127.0.0.1:{}", self.port),
            auth: "Basic dGVzdDp0ZXN0".to_owned(),
            ..NativeClientImpl::default()
        })))
    }

    pub(crate) fn set_readable(&self, readable: bool) { self.state.lock().readable = readable; }

    /// The methods asked since the last call.
    pub(crate) fn take_methods(&self) -> Vec<String> { std::mem::take(&mut self.state.lock().methods) }
}

/// The own daemon is judged alone by its own chain time, read as a refund reads it, under a record of its own: the
/// record of its `getblockcount` probe stays as it was.
#[test]
fn the_own_daemon_is_judged_by_its_own_chain_time() {
    let daemon = OwnDaemonStub::start();
    daemon.set_readable(false);
    // No other test uses this ticker: the records of own daemons are kept per ticker for the whole process. The checks
    // over the node's own records run at the real time only, since a claim forgets what has expired at its time.
    let ticker = "OWNTIME";
    let mut coin = utxo_coin_fields_for_test(daemon.client(), None, false);
    coin.conf.ticker = ticker.to_owned();
    coin.swap_evidence = SwapEvidencePolicy::OwnDaemon;
    let unreadable = |ticker: &str| {
        Err(format!(
            "{ticker}: swap evidence not available (the chain time cannot be read)"
        ))
    };
    let strict = || utxo_common::swap_evidence_ready(&coin, &SwapEvidencePolicy::OwnDaemon, ReadyMode::Strict);
    block_on(async {
        assert_eq!(
            strict().await,
            unreadable(ticker),
            "the daemon answers and shows no block"
        );
        // The first judgement recorded its answer, and the failed read of the chain time left that record alone.
        let answered_at = || shared_readiness_probes().records_ended_at(&format!("{ticker}|own daemon"));
        let recorded = answered_at();
        assert!(recorded.is_some());
        daemon.take_methods();
        assert_eq!(strict().await, unreadable(ticker), "a failure counts for a minute");
        assert_eq!(daemon.take_methods(), Vec::<String>::new(), "nothing is asked again");
        assert_eq!(answered_at(), recorded);
    });

    // At given times, over a record of the test's own.
    let probes = ReadinessProbes::for_purpose(ProbePurpose::ChainTime);
    let judge_at = |now: f64| {
        utxo_common::chain_time_ready_over(
            ticker,
            ticker,
            &coin,
            &coin.swap_evidence,
            &probes,
            run_of(ReadyMode::Strict),
            now,
        )
    };
    block_on(async {
        assert_eq!(judge_at(START).await, unreadable(ticker));
        assert_eq!(daemon.take_methods(), vec!["getblockcount", "getblockhash"]);
        assert_eq!(judge_at(START + 30.).await, unreadable(ticker));
        daemon.set_readable(true);
        assert_eq!(
            daemon.take_methods(),
            Vec::<String>::new(),
            "a failure counts for a minute"
        );
        assert_eq!(judge_at(START + 120.).await, Ok(()));
        assert_eq!(daemon.take_methods(), vec!["getblockcount", "getblockhash", "getblock"]);
        assert_eq!(judge_at(START + 400.).await, Ok(()));
        assert_eq!(
            daemon.take_methods(),
            Vec::<String>::new(),
            "a read counts for five minutes"
        );
    });
}
