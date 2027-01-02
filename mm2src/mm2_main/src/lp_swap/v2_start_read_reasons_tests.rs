//! CRD ch.52 R12, R22 and R36: a failed read of the first state of a version-two swap ends the swap in `Aborted`
//! with the reason of that read, for either role. Each test makes a fresh run of a machine over two UTXO coins whose
//! scripted native daemons answer only some methods, so that exactly one of the four reads fails: the start height
//! of the maker coin, the start height of the taker coin, the fee to send the role's own payment, and the fee to
//! spend the incoming payment; the taker's read of its premium, its own fee of the spend of the funding, is a fifth.
//! Two more taker tests check that the estimate of the fee to send the taker funding is asked for the whole amount
//! the funding holds: the volume, the dex fee and the premium; two further ones check the premium itself, in the
//! estimate, in the `Initialized` event and in a resumed machine.

use super::maker_swap_v2::{MakerSwapEvent, MakerSwapStateMachine};
use super::swap_v2_common::{AbortReason, MakerSwapStorage, SwapRecreateCtx, TakerSwapStorage};
use super::swap_v2_pb::MakerNegotiation;
use super::swap_v2_start::{start_maker_swap_v2, start_taker_swap_v2};
use super::swap_v2_start_tests::{assert_released, fresh_start, node_with_network};
use super::taker_swap_v2::{TakerSwapEvent, TakerSwapStateMachine};
use super::SwapsContext;
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::{CommonSwapOpsV2, FeeApproxStage, MmCoin, MmCoinEnum, TradePreimageValue};
use common::block_on;
use common::mm_number::MmNumber;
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
pub(super) const BLOCK: &[&str] = &["getblockcount"];
/// The methods a daemon answers so that the start-height read of its coin and the read of its relay fee, which the
/// taker's premium takes, succeed.
const BLOCK_AND_RELAY_FEE: &[&str] = &["getblockcount", "getnetworkinfo"];
/// The methods a daemon answers so that the start-height read and the send-fee estimate of its coin succeed, and the
/// read of its relay fee, which the taker's premium takes.
pub(super) const BLOCK_AND_SEND_FEE: &[&str] = &["getblockcount", "listunspent", "importaddress", "getnetworkinfo"];
/// [`BLOCK_AND_SEND_FEE`] without the relay fee: the taker's premium cannot be read.
pub(super) const BLOCK_AND_SEND_FEE_WITHOUT_RELAY_FEE: &[&str] = &["getblockcount", "listunspent", "importaddress"];

/// The unspent outputs a daemon lists unless a test gives its own: one, larger than any volume of these tests.
const ONE_LARGE_UNSPENT: &[&str] = &["100"];

/// The marker before the amount of a listed unspent output that is not confirmed.
pub(super) const UNCONFIRMED: char = '~';

/// The number of unconfirmed ancestors, the transaction itself included, a daemon answers for a transaction of an
/// unconfirmed output (`getmempoolentry`): with the two sends of a taker with a dex fee it is more than the default
/// limit of 25 less the margin of 2 allows.
pub(super) const DEEP_CHAIN_ANCESTORS: u64 = 22;

/// A loopback native daemon that answers the methods `answered` and refuses every other one. It lists the unspent
/// outputs of the wallet it was given, as decimal amounts in this order, an amount after [`UNCONFIRMED`] as an output
/// with no confirmation, whose transaction has [`DEEP_CHAIN_ANCESTORS`] unconfirmed ancestors; every other output has
/// 100 confirmations. It records the name of every method it is asked. Its thread stops when the value is dropped.
pub(super) struct Daemon {
    port: u16,
    stop: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Drop for Daemon {
    fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
}

fn answer(method: &str, params: &Json, answered: &[&str], unspents: &[&str]) -> Result<Json, String> {
    if !answered.contains(&method) {
        return Err(format!("{REFUSAL} {method}"));
    }
    match method {
        "getblockcount" => Ok(json!(1000)),
        // A relay fee of 1000 base units per kilobyte, the coin's own fee rate.
        "getnetworkinfo" => Ok(json!({
            "connections": 8, "localaddresses": [], "localservices": "0000000000000409", "networks": [],
            "protocolversion": 70016, "relayfee": 0.00001, "subversion": "/stub/", "timeoffset": 0,
            "version": 250000, "warnings": "",
        })),
        "importaddress" => Ok(Json::Null),
        "getmempoolentry" => Ok(json!({ "ancestorcount": DEEP_CHAIN_ANCESTORS })),
        "listunspent" => Ok(Json::Array(
            unspents
                .iter()
                .enumerate()
                .map(|(vout, amount)| {
                    let (amount, confirmations) = match amount.strip_prefix(UNCONFIRMED) {
                        Some(amount) => (amount, 0),
                        None => (*amount, 100),
                    };
                    json!({
                        "txid": "1111111111111111111111111111111111111111111111111111111111111111", "vout": vout,
                        "address": params[2][0], "scriptPubKey": "00",
                        "amount": serde_json::from_str::<Json>(amount).unwrap(), "confirmations": confirmations,
                        "spendable": true,
                    })
                })
                .collect(),
        )),
        _ => Err(format!("{REFUSAL} {method}")),
    }
}

/// The answers to the wallet questions an activation asks (the daemon has no named wallets, its default wallet is a
/// legacy wallet, and every address is in it). They are not recorded as asked: the tests read what the coin asks
/// after it is activated.
fn wallet_answer(method: &str, id: &Json) -> Option<Json> {
    match method {
        "listwallets" => {
            Some(json!({ "result": null, "error": { "code": -32601, "message": "Method not found" }, "id": id }))
        },
        "getwalletinfo" => Some(json!({ "result": { "walletname": "" }, "error": null, "id": id })),
        "validateaddress" => Some(json!({
            "result": { "isvalid": true, "address": "", "scriptPubKey": "", "isscript": false, "ismine": true,
                        "iswatchonly": false },
            "error": null, "id": id,
        })),
        _ => None,
    }
}

fn reply_to(request: &Json, answered: &[&str], unspents: &[&str], asked: &Mutex<Vec<String>>) -> Json {
    let method = request["method"].as_str().unwrap_or_default();
    if let Some(reply) = wallet_answer(method, &request["id"]) {
        return reply;
    }
    asked.lock().unwrap().push(method.to_owned());
    match answer(method, &request["params"], answered, unspents) {
        Ok(result) => json!({ "result": result, "error": null, "id": request["id"] }),
        Err(message) => json!({ "result": null, "error": { "code": -32601, "message": message }, "id": request["id"] }),
    }
}

fn serve(mut stream: TcpStream, answered: &[&str], unspents: &[&str], asked: &Mutex<Vec<String>>) {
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
                .map(|request| reply_to(request, answered, unspents, asked))
                .collect(),
        ),
        request => reply_to(request, answered, unspents, asked),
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
    fn start(answered: &'static [&'static str]) -> Daemon { Daemon::start_listing(answered, ONE_LARGE_UNSPENT) }

    /// A daemon that lists the unspent outputs `unspents`.
    pub(super) fn start_listing(answered: &'static [&'static str], unspents: &'static [&'static str]) -> Daemon {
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
                        std::thread::spawn(move || serve(stream, answered, unspents, &asked));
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
    pub(super) fn coin(&self, ctx: &MmArc, ticker: &str, force_min_relay_fee: bool) -> MmCoinEnum {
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

    pub(super) fn asked(&self) -> Vec<String> { self.asked.lock().unwrap().clone() }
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
        // The taker coin answers its relay fee, so that the taker's premium is read before its send fee fails.
        Role::Taker => (
            Case {
                maker_coin_answers: BLOCK,
                taker_coin_answers: BLOCK_AND_RELAY_FEE,
                reason: "FailedToGetTakerPaymentFee",
            },
            Case {
                maker_coin_answers: BLOCK,
                taker_coin_answers: BLOCK_AND_SEND_FEE,
                reason: "FailedToGetMakerPaymentSpendFee",
            },
        ),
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
fn check_case(role: Role, case: &Case) { check_case_forcing(role, case, role == Role::Taker, role == Role::Maker) }

/// [`check_case`] with the coins `M` and `T` forcing the node's minimum relay fee as `maker_forces` and
/// `taker_forces` say.
fn check_case_forcing(role: Role, case: &Case, maker_forces: bool, taker_forces: bool) {
    let (ctx, _rx) = node_with_network();
    let (maker_daemon, taker_daemon) = (
        Daemon::start(case.maker_coin_answers),
        Daemon::start(case.taker_coin_answers),
    );
    let m = maker_daemon.coin(&ctx, "M", maker_forces);
    let t = taker_daemon.coin(&ctx, "T", taker_forces);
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

/// The taker's read of its premium, its own fee of the spend of the funding: the premium is at least the node's
/// minimum relay fee, also for a taker coin that does not force it, so a taker coin whose daemon does not answer its
/// relay fee cannot read it, and the swap ends with its own reason before anything is reserved or sent.
#[test]
fn a_failed_read_of_the_takers_premium_aborts_with_its_own_reason() {
    let case = Case {
        maker_coin_answers: BLOCK,
        taker_coin_answers: BLOCK_AND_SEND_FEE_WITHOUT_RELAY_FEE,
        reason: "FailedToGetTakerFundingSpendFee",
    };
    check_case_forcing(Role::Taker, &case, false, false);
}

// The send-fee estimate of the taker funding --------------------------------------------------------------------

/// The taker volume of `fresh_start`.
fn taker_volume() -> MmNumber { MmNumber::from("20") }

/// The premium of a taker coin of these tests: its own fee of the spend of the funding, 1000 base units per kilobyte
/// over 496 bytes.
pub(super) fn funding_premium() -> MmNumber { MmNumber::from("0.00000496") }

/// What the taker funding of the swap `uuid` over `taker_coin`, as `fresh_start` builds it, holds: the volume, the
/// total dex-fee spend and the premium ([`funding_premium`]).
pub(super) fn funding_amount(ctx: &MmArc, uuid: Uuid, taker_coin: &MmCoinEnum) -> MmNumber {
    &funding_without_premium(ctx, uuid, taker_coin) + &funding_premium()
}

/// The volume and the total dex-fee spend of the taker funding of the swap `uuid` over `taker_coin`.
pub(super) fn funding_without_premium(ctx: &MmArc, uuid: Uuid, taker_coin: &MmCoinEnum) -> MmNumber {
    let taker_coin = utxo(taker_coin);
    let htlc_pub = taker_coin.try_derive_htlc_pubkey_v2_bytes(uuid.as_bytes()).unwrap();
    let net_config = mm2_net_config::net_config_for(ctx.netid()).unwrap();
    let dex_fee =
        super::compute_dex_fee_v2_with_taker_pubkey_from_coin(net_config, &taker_coin, "M", &taker_volume(), &htlc_pub);
    &taker_volume() + &dex_fee.total_spend_amount()
}

/// The coin's estimate of the fee to send a payment of `amount` at the swap start, `None` when it fails.
pub(super) fn send_fee_estimate(coin: &MmCoinEnum, amount: &MmNumber) -> Option<MmNumber> {
    block_on(utxo(coin).get_sender_trade_fee(
        TradePreimageValue::Exact(amount.to_decimal()),
        FeeApproxStage::StartSwap,
    ))
    .ok()
    .map(|fee| fee.amount)
}

/// No daemon of the run was asked to send a transaction.
pub(super) fn assert_nothing_sent(daemons: [&Daemon; 2], case: &str) {
    for daemon in daemons {
        assert!(
            !daemon.asked().iter().any(|method| method == "sendrawtransaction"),
            "{case}: a transaction was sent"
        );
    }
}

/// The first event of the swap `uuid` once the running swap has stored one, `None` when it stores none in 15 s.
pub(super) fn first_stored_event(storage: &TakerSwapStorage, uuid: Uuid) -> Option<TakerSwapEvent> {
    for _ in 0..300 {
        if let Some(event) = block_on(storage.get_repr(uuid))
            .ok()
            .and_then(|repr| repr.events.first().cloned())
        {
            return Some(event);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Ends the running taker swap `uuid`, which waits for the maker negotiation, by a maker negotiation whose start time
/// is far from the taker's, so that it fails its first check and nothing is sent.
pub(super) fn end_with_a_failed_negotiation(ctx: &MmArc, uuid: Uuid, case: &str) {
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();
    let mut inboxes = swap_ctx.swap_v2_msgs.lock().unwrap();
    let Some(inbox) = inboxes.get_mut(&uuid) else {
        panic!("{case}: the running swap has no inbox");
    };
    inbox.maker_negotiation = Some(MakerNegotiation {
        started_at: 1,
        payment_locktime: 0,
        secret_hash: vec![],
        maker_coin_htlc_pub: vec![],
        taker_coin_htlc_pub: vec![],
        maker_coin_swap_contract: None,
        taker_coin_swap_contract: None,
        taker_coin_address: String::new(),
    });
}

/// CRD ch.52 R12, R36: the fee to send the taker funding is estimated for the whole amount the funding holds. The one
/// unspent output of the taker coin covers the volume and the fee to send it, but not the volume with the dex fee, so
/// the estimate fails and the swap ends in `Aborted` with `FailedToGetTakerPaymentFee` before anything is held.
#[test]
fn the_takers_send_fee_estimate_fails_when_the_coin_covers_the_volume_but_not_the_funding() {
    const CASE: &str = "the volume is covered, the funding is not";
    const UNSPENT: &str = "20.01";
    let (ctx, _rx) = node_with_network();
    let maker_daemon = Daemon::start(BLOCK);
    let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, &[UNSPENT]);
    let m = maker_daemon.coin(&ctx, "M", false);
    let t = taker_daemon.coin(&ctx, "T", false);
    let uuid = Uuid::new_v4();

    // The amounts are chosen so that an estimate for the volume alone succeeds and fits the one output.
    let volume_fee = send_fee_estimate(&t, &taker_volume());
    assert!(volume_fee.is_some(), "{CASE}: the estimate for the volume alone fails");
    assert!(
        volume_fee.is_some_and(|fee| &taker_volume() + &fee <= MmNumber::from(UNSPENT)),
        "{CASE}: the output does not cover the volume and its send fee"
    );
    assert!(
        funding_amount(&ctx, uuid, &t) > MmNumber::from(UNSPENT),
        "{CASE}: the output covers the whole funding"
    );

    block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));

    let repr = block_on(TakerSwapStorage::new(ctx.clone()).get_repr(uuid)).unwrap();
    assert!(
        matches!(repr.events.as_slice(), [TakerSwapEvent::Aborted {
            reason: AbortReason::FailedToGetTakerPaymentFee(_)
        }]),
        "{CASE}: expected the one event Aborted with FailedToGetTakerPaymentFee"
    );
    assert_released(&ctx, uuid, &m, &t);
    assert_nothing_sent([&maker_daemon, &taker_daemon], CASE);
}

/// CRD ch.52 R12, R36: the first unspent output of the taker coin covers the volume and the fee to send it, both
/// together cover the whole funding. The first state passes, and the stored `Initialized` event carries the estimate
/// for the whole funding, which spends both outputs, higher than the one for the volume alone, which spends one. The
/// run is then ended by a maker negotiation that fails its first check, so nothing is sent.
#[test]
fn the_takers_stored_send_fee_estimate_is_the_one_for_the_whole_funding() {
    const CASE: &str = "the funding needs a second input";
    let (ctx, _rx) = node_with_network();
    let maker_daemon = Daemon::start(BLOCK);
    let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, &["20.01", "30"]);
    let m = maker_daemon.coin(&ctx, "M", false);
    let t = taker_daemon.coin(&ctx, "T", false);
    let uuid = Uuid::new_v4();

    let volume_fee = send_fee_estimate(&t, &taker_volume());
    let funding_fee = send_fee_estimate(&t, &funding_amount(&ctx, uuid, &t));
    assert!(
        volume_fee
            .as_ref()
            .is_some_and(|fee| &taker_volume() + fee <= MmNumber::from("20.01")),
        "{CASE}: the first output does not cover the volume and its send fee"
    );
    let (Some(volume_fee), Some(funding_fee)) = (volume_fee, funding_fee) else {
        panic!("{CASE}: an estimate fails");
    };
    assert!(
        funding_fee > volume_fee,
        "{CASE}: the estimate for the whole funding is not higher than the one for the volume"
    );

    let run = {
        let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
        std::thread::spawn(move || block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t))))
    };
    let storage = TakerSwapStorage::new(ctx.clone());
    let stored_fee = match first_stored_event(&storage, uuid) {
        Some(TakerSwapEvent::Initialized { taker_payment_fee, .. }) => taker_payment_fee,
        Some(_) => panic!("{CASE}: the first event is not Initialized"),
        None => panic!("{CASE}: no event was stored"),
    };
    assert!(stored_fee.coin == "T", "{CASE}: the send fee is not billed to T");
    assert!(
        stored_fee.amount == funding_fee,
        "{CASE}: the stored estimate is not the one for the whole funding"
    );

    end_with_a_failed_negotiation(&ctx, uuid, CASE);
    assert!(run.join().is_ok(), "{CASE}: the run panicked");

    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert!(
        matches!(repr.events.as_slice(), [
            TakerSwapEvent::Initialized { .. },
            TakerSwapEvent::Aborted {
                reason: AbortReason::NegotiationFailed(_)
            }
        ]),
        "{CASE}: expected Initialized, then Aborted with NegotiationFailed"
    );
    assert_released(&ctx, uuid, &m, &t);
    assert_nothing_sent([&maker_daemon, &taker_daemon], CASE);
}

// The premium ------------------------------------------------------------------------------------------------

/// `amounts` as one leaked list of decimal texts, for a daemon that lists them for the rest of the test.
fn leaked_unspents(amounts: &[MmNumber]) -> &'static [&'static str] {
    let texts: Vec<&'static str> = amounts
        .iter()
        .map(|amount| &*Box::leak(amount.to_decimal().to_string().into_boxed_str()))
        .collect();
    Box::leak(texts.into_boxed_slice())
}

/// The volume and the dex fee of the swap `uuid` with the fee to send them from one unspent output of `T`: an
/// output of exactly this covers the funding without the premium and the fee to send it, but not the premium on top.
fn output_short_of_the_premium(uuid: Uuid) -> MmNumber {
    let (ctx, _rx) = node_with_network();
    let probe = Daemon::start(BLOCK_AND_SEND_FEE);
    let t = probe.coin(&ctx, "T", false);
    let without = funding_without_premium(&ctx, uuid, &t);
    let Some(fee) = send_fee_estimate(&t, &without) else {
        panic!("the estimate for the funding without the premium fails");
    };
    &without + &fee
}

/// CRD ch.52 R12, R36 with the premium: the one unspent output of the taker coin covers the volume, the dex fee and
/// the fee to send them, but not the premium the taker reads at the start (its own fee of the spend of the funding).
/// The estimate for the whole funding, premium included, fails, so the swap ends in `Aborted` with
/// `FailedToGetTakerPaymentFee` before anything is held, and nothing is sent.
#[test]
fn the_takers_send_fee_estimate_fails_when_the_coin_covers_the_funding_but_not_the_premium() {
    const CASE: &str = "the funding without the premium is covered, the premium is not";
    let uuid = Uuid::new_v4();
    let unspent = output_short_of_the_premium(uuid);
    let (ctx, _rx) = node_with_network();
    let maker_daemon = Daemon::start(BLOCK);
    let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, leaked_unspents(std::slice::from_ref(&unspent)));
    let m = maker_daemon.coin(&ctx, "M", false);
    let t = taker_daemon.coin(&ctx, "T", false);

    // The same amounts without the premium pass the estimate and fit the one output; with the premium they do not.
    let without = funding_without_premium(&ctx, uuid, &t);
    assert!(
        send_fee_estimate(&t, &without).is_some(),
        "{CASE}: the estimate for the funding without the premium fails"
    );
    assert!(
        send_fee_estimate(&t, &funding_amount(&ctx, uuid, &t)).is_none(),
        "{CASE}: the estimate for the funding with the premium succeeds"
    );

    block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));

    let repr = block_on(TakerSwapStorage::new(ctx.clone()).get_repr(uuid)).unwrap();
    assert!(
        matches!(repr.events.as_slice(), [TakerSwapEvent::Aborted {
            reason: AbortReason::FailedToGetTakerPaymentFee(_)
        }]),
        "{CASE}: expected the one event Aborted with FailedToGetTakerPaymentFee"
    );
    assert_released(&ctx, uuid, &m, &t);
    assert_nothing_sent([&maker_daemon, &taker_daemon], CASE);
}

/// CRD ch.52 R12, R36 with the premium: the first unspent output of the taker coin covers the volume, the dex fee and
/// the fee to send them, both together also cover the premium. The first state passes; the stored `Initialized` event
/// carries the premium the taker read with its own fee policy, and the estimate for the whole sum with the premium,
/// which spends both outputs, higher than the one without it, which spends one. A machine recreated from the record
/// takes the premium from that event, so the funding it sends holds it. The run is then ended by a maker negotiation
/// that fails its first check, so nothing is sent.
#[test]
fn the_takers_initialized_event_carries_its_premium_and_the_estimate_includes_it() {
    const CASE: &str = "the premium needs a second input";
    let uuid = Uuid::new_v4();
    let first = output_short_of_the_premium(uuid);
    let (ctx, _rx) = node_with_network();
    let maker_daemon = Daemon::start(BLOCK);
    let taker_daemon = Daemon::start_listing(
        BLOCK_AND_SEND_FEE,
        leaked_unspents(&[first.clone(), MmNumber::from("30")]),
    );
    let m = maker_daemon.coin(&ctx, "M", false);
    let t = taker_daemon.coin(&ctx, "T", false);

    let without = funding_without_premium(&ctx, uuid, &t);
    let with_premium = funding_amount(&ctx, uuid, &t);
    let without_fee = send_fee_estimate(&t, &without);
    let premium_fee = send_fee_estimate(&t, &with_premium);
    assert!(
        with_premium > first,
        "{CASE}: the first output covers the funding with the premium"
    );
    let (Some(without_fee), Some(premium_fee)) = (without_fee, premium_fee) else {
        panic!("{CASE}: an estimate fails");
    };
    assert!(
        premium_fee > without_fee,
        "{CASE}: the estimate with the premium is not higher than the one without it"
    );

    let run = {
        let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
        std::thread::spawn(move || block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t))))
    };
    let storage = TakerSwapStorage::new(ctx.clone());
    let (stored_fee, stored_premium) = match first_stored_event(&storage, uuid) {
        Some(TakerSwapEvent::Initialized {
            taker_payment_fee,
            taker_premium,
            ..
        }) => (taker_payment_fee, taker_premium),
        Some(_) => panic!("{CASE}: the first event is not Initialized"),
        None => panic!("{CASE}: no event was stored"),
    };
    assert!(stored_fee.coin == "T", "{CASE}: the send fee is not billed to T");
    assert!(
        stored_fee.amount == premium_fee,
        "{CASE}: the stored estimate is not the one for the whole sum with the premium"
    );
    assert!(
        stored_premium == funding_premium(),
        "{CASE}: the Initialized event does not carry the taker's own premium"
    );

    let recreate_ctx = SwapRecreateCtx {
        maker_coin: utxo(&m),
        taker_coin: utxo(&t),
    };
    let repr = block_on(storage.get_repr(uuid)).unwrap();
    let Ok((restored, _)) = block_on(TakerSwapStateMachine::recreate_machine(
        uuid,
        storage.clone(),
        repr,
        recreate_ctx,
    )) else {
        panic!("{CASE}: the record does not resume");
    };
    let resumed = restored.into_inner();
    assert!(
        resumed.taker_premium == funding_premium(),
        "{CASE}: a resumed machine does not take the premium from the Initialized event"
    );
    assert!(
        resumed.taker_start_required_amount().ok() == Some(with_premium.clone()),
        "{CASE}: a resumed machine does not fund the volume, the dex fee and the premium"
    );

    end_with_a_failed_negotiation(&ctx, uuid, CASE);
    assert!(run.join().is_ok(), "{CASE}: the run panicked");

    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert!(
        matches!(repr.events.as_slice(), [
            TakerSwapEvent::Initialized { .. },
            TakerSwapEvent::Aborted {
                reason: AbortReason::NegotiationFailed(_)
            }
        ]),
        "{CASE}: expected Initialized, then Aborted with NegotiationFailed"
    );
    assert_released(&ctx, uuid, &m, &t);
    assert_nothing_sent([&maker_daemon, &taker_daemon], CASE);
}
