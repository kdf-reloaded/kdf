//! CRD ch.52 R12, R22 and R36: a failed read of the first state of a version-two swap ends the swap in `Aborted`
//! with the reason of that read, for either role. Each test makes a fresh run of a machine over two UTXO coins whose
//! scripted native daemons answer only some methods, so that exactly one of the four reads fails: the start height
//! of the maker coin, the start height of the taker coin, the fee to send the role's own payment, and the fee to
//! spend the incoming payment.

use super::maker_swap_v2::{MakerSwapEvent, MakerSwapStateMachine};
use super::swap_v2_common::{AbortReason, MakerSwapStorage, SwapRecreateCtx, TakerSwapStorage};
use super::swap_v2_start::{start_maker_swap_v2, start_taker_swap_v2};
use super::swap_v2_start_tests::{assert_released, fresh_start, node_with_network};
use super::taker_swap_v2::{TakerSwapEvent, TakerSwapStateMachine};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::MmCoinEnum;
use common::block_on;
use db_common::sqlite::rusqlite::params;
use mm2_core::mm_ctx::MmArc;
use mm2_state_machine::storable_state_machine::{StateMachineStorage, StorableStateMachine};
use serde_json::{json, Value as Json};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// The words of the error a scripted daemon answers for a method it does not answer.
const REFUSAL: &str = "the scripted daemon does not answer";

/// The methods a daemon answers so that the start-height read of its coin succeeds.
const BLOCK: &[&str] = &["getblockcount"];
/// The methods a daemon answers so that the start-height read and the send-fee estimate of its coin succeed.
const BLOCK_AND_SEND_FEE: &[&str] = &["getblockcount", "listunspent", "importaddress"];

/// A loopback native daemon that answers the methods `answered` and refuses every other one. It lists one unspent
/// output of the wallet, larger than any volume of these tests, and records the name of every method it is asked.
/// Its thread stops when the value is dropped.
struct Daemon {
    port: u16,
    stop: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Drop for Daemon {
    fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
}

fn answer(method: &str, params: &Json, answered: &[&str]) -> Result<Json, String> {
    if !answered.contains(&method) {
        return Err(format!("{REFUSAL} {method}"));
    }
    match method {
        "getblockcount" => Ok(json!(1000)),
        "importaddress" => Ok(Json::Null),
        "listunspent" => Ok(json!([{
            "txid": "1111111111111111111111111111111111111111111111111111111111111111", "vout": 0,
            "address": params[2][0], "scriptPubKey": "00", "amount": 100, "confirmations": 100, "spendable": true,
        }])),
        _ => Err(format!("{REFUSAL} {method}")),
    }
}

fn reply_to(request: &Json, answered: &[&str], asked: &Mutex<Vec<String>>) -> Json {
    let method = request["method"].as_str().unwrap_or_default();
    asked.lock().unwrap().push(method.to_owned());
    match answer(method, &request["params"], answered) {
        Ok(result) => json!({ "result": result, "error": null, "id": request["id"] }),
        Err(message) => json!({ "result": null, "error": { "code": -32601, "message": message }, "id": request["id"] }),
    }
}

fn serve(mut stream: TcpStream, answered: &[&str], asked: &Mutex<Vec<String>>) {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let body_start = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
        let Some(head_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
        let content_length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if raw.len() >= head_end + 4 + content_length {
            break head_end + 4;
        }
    };
    let request: Json = serde_json::from_slice(&raw[body_start..]).unwrap_or(Json::Null);
    let reply = match &request {
        Json::Array(requests) => Json::Array(
            requests
                .iter()
                .map(|request| reply_to(request, answered, asked))
                .collect(),
        ),
        request => reply_to(request, answered, asked),
    }
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    stream.write_all(response.as_bytes()).ok();
    stream.flush().ok();
}

impl Daemon {
    fn start(answered: &'static [&'static str]) -> Daemon {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the scripted daemon");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (stop_thread, asked_thread) = (stop.clone(), asked.clone());
        std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        let asked = asked_thread.clone();
                        std::thread::spawn(move || serve(stream, answered, &asked));
                    },
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    },
                    Err(_) => break,
                }
            }
        });
        Daemon { port, stop, asked }
    }

    /// The UTXO coin `ticker` of the node `ctx` over this daemon, with a fixed fee rate. A coin that forces the
    /// node's minimum relay fee reads that fee for the estimate of the fee to spend a payment of the coin.
    fn coin(&self, ctx: &MmArc, ticker: &str, force_min_relay_fee: bool) -> MmCoinEnum {
        let confpath = std::env::temp_dir().join(format!("kdf-v2-start-read-{}.conf", Uuid::new_v4()));
        std::fs::write(
            &confpath,
            format!("rpcuser=user\nrpcpassword=password\nrpcport={}\n", self.port),
        )
        .unwrap();
        let conf = json!({
            "coin": ticker, "asset": ticker, "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
            "force_min_relay_fee": force_min_relay_fee,
        });
        let params = coins::utxo::UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
            ctx, ticker, &conf, &params, &[1; 32],
        ))
        .unwrap();
        std::fs::remove_file(confpath).unwrap();
        MmCoinEnum::UtxoCoin(coin)
    }

    fn asked(&self) -> Vec<String> { self.asked.lock().unwrap().clone() }
}

fn utxo(coin: &MmCoinEnum) -> UtxoStandardCoin {
    match coin {
        MmCoinEnum::UtxoCoin(coin) => coin.clone(),
        other => panic!("not a UTXO coin: {}", other.ticker()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Role {
    Maker,
    Taker,
}

/// A case: what the daemons of the maker coin `M` and of the taker coin `T` answer, and the discriminant the swap
/// ends with.
struct Case {
    maker_coin_answers: &'static [&'static str],
    taker_coin_answers: &'static [&'static str],
    reason: &'static str,
}

/// The four cases of `role`, one per read of the first state, in the order of R12. The coin that receives the
/// incoming payment forces the node's minimum relay fee, which its daemon never answers, so its estimate fails
/// once it is asked.
fn cases(role: Role) -> [Case; 4] {
    let both_blocks = |reason| Case {
        maker_coin_answers: BLOCK,
        taker_coin_answers: BLOCK,
        reason,
    };
    let (send_fee, receive_fee) = match role {
        Role::Maker => (both_blocks("FailedToGetMakerPaymentFee"), Case {
            maker_coin_answers: BLOCK_AND_SEND_FEE,
            taker_coin_answers: BLOCK,
            reason: "FailedToGetTakerPaymentSpendFee",
        }),
        Role::Taker => (both_blocks("FailedToGetTakerPaymentFee"), Case {
            maker_coin_answers: BLOCK,
            taker_coin_answers: BLOCK_AND_SEND_FEE,
            reason: "FailedToGetMakerPaymentSpendFee",
        }),
    };
    [
        Case {
            maker_coin_answers: &[],
            taker_coin_answers: &[],
            reason: "FailedToGetMakerCoinBlock",
        },
        Case {
            maker_coin_answers: BLOCK,
            taker_coin_answers: &[],
            reason: "FailedToGetTakerCoinBlock",
        },
        send_fee,
        receive_fee,
    ]
}

/// The discriminant and the text of a reason with a text value, as the record stores it (CRD ch.52 §52.10A item 4).
fn discriminant_and_text(reason: &AbortReason) -> (String, String) {
    let stored = serde_json::to_value(reason).unwrap();
    let members = stored
        .as_object()
        .expect("a reason with a value is a one-member object");
    assert_eq!(members.len(), 1, "{stored}");
    let (discriminant, text) = members.iter().next().unwrap();
    (discriminant.clone(), text.as_str().expect("a text value").to_owned())
}

/// The stored `events_json` of the swap `uuid`, as JSON.
fn stored_events(ctx: &MmArc, uuid: &Uuid) -> Json {
    let events: String = ctx
        .sqlite_connection()
        .query_row(
            "SELECT events_json FROM my_swaps WHERE uuid = ?1",
            params![uuid.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&events).unwrap()
}

/// Runs a fresh swap of `role` for `case` and checks what R12 binds for the failed read: the record holds the one
/// event `Aborted` with the case's reason, whose text carries the error of the read, in the reference form;
/// nothing is reserved or held afterwards; nothing was sent; and the record refuses resume.
fn check_case(role: Role, case: &Case) {
    let (ctx, _rx) = node_with_network();
    let (maker_daemon, taker_daemon) = (
        Daemon::start(case.maker_coin_answers),
        Daemon::start(case.taker_coin_answers),
    );
    let m = maker_daemon.coin(&ctx, "M", role == Role::Taker);
    let t = taker_daemon.coin(&ctx, "T", role == Role::Maker);
    let uuid = Uuid::new_v4();
    let recreate_ctx = SwapRecreateCtx {
        maker_coin: utxo(&m),
        taker_coin: utxo(&t),
    };

    let (reason, refused) = match role {
        Role::Maker => {
            block_on(start_maker_swap_v2(fresh_start(&ctx, uuid, &m, &t)));
            let storage = MakerSwapStorage::new(ctx.clone());
            let repr = block_on(storage.get_repr(uuid)).unwrap();
            let reason = match repr.events.as_slice() {
                [MakerSwapEvent::Aborted { reason }] => reason.clone(),
                other => panic!(
                    "{role:?} {}: expected the one event Aborted, found {} events",
                    case.reason,
                    other.len()
                ),
            };
            let resumed = block_on(MakerSwapStateMachine::recreate_machine(
                uuid,
                storage,
                repr,
                recreate_ctx,
            ));
            (reason, resumed.err().map(|e| e.to_string()))
        },
        Role::Taker => {
            block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));
            let storage = TakerSwapStorage::new(ctx.clone());
            let repr = block_on(storage.get_repr(uuid)).unwrap();
            let reason = match repr.events.as_slice() {
                [TakerSwapEvent::Aborted { reason }] => reason.clone(),
                other => panic!(
                    "{role:?} {}: expected the one event Aborted, found {} events",
                    case.reason,
                    other.len()
                ),
            };
            let resumed = block_on(TakerSwapStateMachine::recreate_machine(
                uuid,
                storage,
                repr,
                recreate_ctx,
            ));
            (reason, resumed.err().map(|e| e.to_string()))
        },
    };

    let (discriminant, text) = discriminant_and_text(&reason);
    assert_eq!(discriminant, case.reason, "{role:?}: the reason's discriminant");
    assert!(
        text.contains(REFUSAL),
        "{role:?} {}: the text carries the read's error",
        case.reason
    );
    assert_eq!(
        stored_events(&ctx, &uuid),
        json!([{ "event_type": "Aborted", "event_data": { "reason": { case.reason: text } } }]),
        "{role:?} {}",
        case.reason
    );
    match refused {
        Some(error) => assert!(
            error.contains("Cannot recreate from Aborted"),
            "{role:?} {}: the recreate error names the Aborted record",
            case.reason
        ),
        None => panic!("{role:?} {}: the aborted record resumed", case.reason),
    }
    assert_released(&ctx, uuid, &m, &t);
    for asked in [maker_daemon.asked(), taker_daemon.asked()] {
        assert!(
            !asked.iter().any(|method| method == "sendrawtransaction"),
            "{role:?} {}: a transaction was sent: {asked:?}",
            case.reason
        );
    }
}

/// R12, R22: each failed read of the maker's first state ends the swap with its own reason.
#[test]
fn each_failed_read_of_the_makers_first_state_aborts_with_its_own_reason() {
    for case in cases(Role::Maker) {
        check_case(Role::Maker, &case);
    }
}

/// R12, R36: each failed read of the taker's first state ends the swap with its own reason.
#[test]
fn each_failed_read_of_the_takers_first_state_aborts_with_its_own_reason() {
    for case in cases(Role::Taker) {
        check_case(Role::Taker, &case);
    }
}
