//! The taker-coin address a version-two maker sent in its negotiation, kept in its stored negotiation
//! (`StoredMakerNegotiationData::taker_coin_maker_address`) and used, through [`maker_taker_coin_address`], as the
//! maker's `maker_address` in the check of the taker's spend preimage and in the spend of the taker payment. The
//! taker maps the same sent value with the same coin method, so a maker whose coin now writes another address of
//! the same key (a restart in the segwit format after the legacy one, or back) still accepts the taker's preimage.
//!
//! The first state is tested by a run of the maker's machine over scripted daemons; the spend steps run only after
//! both payments, which a run cannot reach here, so they are tested through the helper with real coin objects, and
//! the helper's use in the three places is pinned on the state source, as in `v2_maker_payout_address_tests.rs`.

use super::maker_swap_v2::{maker_taker_coin_address, MakerSwapEvent};
use super::swap_v2_common::{AbortReason, MakerSwapStorage, StoredMakerNegotiationData};
use super::swap_v2_pb::{swap_message, taker_negotiation, MakerNegotiation, SignedMessage, SwapMessage,
                        TakerFundingInfo, TakerNegotiation, TakerNegotiationData};
use super::swap_v2_start::start_maker_swap_v2;
use super::swap_v2_start_tests::{assert_released, fresh_start, node_with_network};
use super::v2_start_read_reasons_tests::{assert_nothing_sent, Daemon, BLOCK_AND_SEND_FEE};
use super::SwapsContext;
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::utxo::{output_script, ScriptType, UtxoTx};
use coins::{CommonSwapOpsV2, DexFee, GenTakerPaymentSpendArgs, MmCoinEnum, ParseCoinAssocTypes, TakerCoinSwapOpsV2,
            TxPreimageWithSig, ValidateTakerPaymentSpendPreimageError};
use common::block_on;
use common::mm_number::MmNumber;
use futures::channel::mpsc;
use mm2_core::mm_ctx::MmArc;
use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use prost::Message;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

/// The start time and lock duration of [`fresh_start`].
const STARTED_AT: u64 = 1_800_000_000;
const LOCK_DURATION: u64 = 7800;

/// The unspent output the daemons of the run list.
const UNSPENTS: &[&str] = &["100"];

/// The Bech32 prefix of the coins of these tests.
const HRP: &str = "rck";

/// The private keys of the maker and of the taker of the spend tests.
const MAKER_KEY: [u8; 32] = [2; 32];
const TAKER_KEY: [u8; 32] = [1; 32];

/// The lock time, the secret hash and the value of the taker payment of the spend tests.
const TAKER_PAYMENT_TIME_LOCK: u64 = 0x6810_0000;
const MAKER_SECRET_HASH: [u8; 20] = [0xbb; 20];
const TAKER_PAYMENT_VALUE: u64 = 100_000_000;

// Coins and records ----------------------------------------------------------------------------------------------

/// The UTXO coin `T` of the node `ctx` with the private key `key`, over no daemon, whose coins-file entry is in the
/// segwit format when `segwit` and in the standard (legacy) format otherwise. Both take Bech32 addresses under
/// [`HRP`].
fn coin_with_key(ctx: &MmArc, key: &[u8; 32], segwit: bool) -> UtxoStandardCoin {
    let confpath = std::env::temp_dir().join(format!("kdf-v2-maker-stored-address-{}.conf", Uuid::new_v4()));
    // No daemon listens on port 1.
    std::fs::write(&confpath, "rpcuser=user\nrpcpassword=password\nrpcport=1\n").unwrap();
    // The activation request cannot change whether the coin is in the segwit format (the builder refuses a request
    // that differs from the coins-file entry there), so the format is that of the entry.
    let format = if segwit { "segwit" } else { "standard" };
    let conf = json!({
        "coin": "T", "asset": "T", "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
        "segwit": true, "bech32_hrp": HRP, "address_format": { "format": format },
    });
    let params = coins::utxo::UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
    let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
        ctx, "T", &conf, &params, key,
    ))
    .unwrap();
    std::fs::remove_file(confpath).unwrap();
    coin
}

/// What the maker's first state sends as its taker-coin address: its address as `Display` writes it.
fn sent_address(coin: &UtxoStandardCoin) -> String { format!("{}", block_on(coin.try_my_addr()).unwrap()) }

/// A stored maker negotiation with the stored taker-coin address `stored`.
fn negotiation(stored: Option<String>) -> StoredMakerNegotiationData {
    StoredMakerNegotiationData {
        taker_secret_hash: vec![0x33; 20].into(),
        taker_coin_htlc_pub: vec![0x02; 33].into(),
        maker_coin_htlc_pub: vec![0x02; 33].into(),
        taker_coin_swap_contract: None,
        maker_coin_swap_contract: None,
        taker_payment_locktime: 1_700_003_600,
        taker_funding_locktime: 1_700_007_200,
        taker_coin_maker_address: stored,
    }
}

/// The stored maker negotiation as a record holds it, without the taker-coin address (a record written before the
/// maker stored it).
fn negotiation_json_without_the_address() -> serde_json::Value {
    json!({
        "taker_secret_hash": hex::encode([0x33; 20]),
        "taker_coin_htlc_pub_from_taker": hex::encode([0x02; 33]),
        "maker_coin_htlc_pub_from_taker": hex::encode([0x02; 33]),
        "taker_coin_swap_contract": null,
        "maker_coin_swap_contract": null,
        "taker_payment_locktime": 1_700_003_600u64,
        "taker_funding_locktime": 1_700_007_200u64,
    })
}

/// The maker's `maker_address` from the helper; a failure of the helper ends the test.
fn helper_address(
    coin: &UtxoStandardCoin,
    negotiation: &StoredMakerNegotiationData,
    case: &str,
) -> <UtxoStandardCoin as ParseCoinAssocTypes>::Address {
    let maker_pub = coin.try_derive_htlc_pubkey_v2(&[]).unwrap();
    match block_on(maker_taker_coin_address(coin, negotiation, &maker_pub)) {
        Ok(address) => address,
        Err(_) => panic!("{case}: the helper gives no address"),
    }
}

// The first state stores what it sent ----------------------------------------------------------------------------

/// The maker negotiation the node published, once it did, `None` when it publishes none in 15 s.
fn published_maker_negotiation(rx: &mut mpsc::Receiver<AdexBehaviourCmd>) -> Option<MakerNegotiation> {
    for _ in 0..300 {
        while let Ok(cmd) = rx.try_recv() {
            let msg = match cmd {
                AdexBehaviourCmd::PublishMsg { msg, .. } | AdexBehaviourCmd::PublishMsgFrom { msg, .. } => msg,
                _ => continue,
            };
            let Ok(signed) = SignedMessage::decode(msg.as_slice()) else {
                continue;
            };
            if let Ok(SwapMessage {
                inner: Some(swap_message::Inner::MakerNegotiation(negotiation)),
                ..
            }) = SwapMessage::decode(signed.payload.as_slice())
            {
                return Some(negotiation);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// The events of the maker swap `uuid` once it has stored at least `count`, `None` when it stores fewer in 15 s.
fn stored_maker_events(storage: &MakerSwapStorage, uuid: Uuid, count: usize) -> Option<Vec<MakerSwapEvent>> {
    for _ in 0..300 {
        if let Ok(repr) = block_on(storage.get_repr(uuid)) {
            if repr.events.len() >= count {
                return Some(repr.events);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Puts `store` into the inbox of the running swap `uuid`.
fn deliver(ctx: &MmArc, uuid: Uuid, store: impl FnOnce(&mut super::SwapV2MsgStore)) {
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();
    let mut inboxes = swap_ctx.swap_v2_msgs.lock().unwrap();
    let Some(inbox) = inboxes.get_mut(&uuid) else {
        panic!("the running swap has no inbox");
    };
    store(inbox);
}

/// A taker negotiation that passes every check of the maker's first state.
fn taker_negotiation_for(taker_coin: &MmCoinEnum) -> TakerNegotiation {
    let MmCoinEnum::UtxoCoin(coin) = taker_coin else {
        panic!("not a UTXO coin");
    };
    let htlc_pub = coin.try_derive_htlc_pubkey_v2_bytes(&[]).unwrap();
    TakerNegotiation {
        action: Some(taker_negotiation::Action::Continue(TakerNegotiationData {
            started_at: STARTED_AT,
            funding_locktime: STARTED_AT + 3 * LOCK_DURATION,
            payment_locktime: STARTED_AT + LOCK_DURATION,
            taker_secret_hash: vec![0x22; 20],
            maker_coin_htlc_pub: htlc_pub.clone(),
            taker_coin_htlc_pub: htlc_pub,
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
        })),
    }
}

/// (a) The maker's first state stores exactly the taker-coin address it published in its negotiation: the stored
/// negotiation of the next state's event holds the published value. The run then ends on a taker funding that does
/// not parse, so nothing is sent.
#[test]
fn v2_maker_stored_address_first_state_stores_the_sent_value() {
    const CASE: &str = "the maker stores its sent address";
    let (ctx, mut rx) = node_with_network();
    let maker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, UNSPENTS);
    let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, UNSPENTS);
    let m = maker_daemon.coin(&ctx, "M", false);
    let t = taker_daemon.coin(&ctx, "T", false);
    let uuid = Uuid::new_v4();
    let run = {
        let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
        std::thread::spawn(move || block_on(start_maker_swap_v2(fresh_start(&ctx, uuid, &m, &t))))
    };

    let Some(published) = published_maker_negotiation(&mut rx) else {
        panic!("{CASE}: the maker published no negotiation");
    };
    assert!(
        !published.taker_coin_address.is_empty(),
        "{CASE}: the published taker-coin address is empty"
    );
    deliver(&ctx, uuid, |inbox| {
        inbox.taker_negotiation = Some(taker_negotiation_for(&t))
    });

    let storage = MakerSwapStorage::new(ctx.clone());
    let Some(events) = stored_maker_events(&storage, uuid, 2) else {
        panic!("{CASE}: the maker stored no event after its negotiation");
    };
    let stored = match events.as_slice() {
        [MakerSwapEvent::Initialized { .. }, MakerSwapEvent::WaitingForTakerFunding { negotiation_data, .. }, ..] => {
            negotiation_data.taker_coin_maker_address.clone()
        },
        _ => panic!("{CASE}: expected Initialized, then WaitingForTakerFunding"),
    };
    assert!(
        stored.as_deref() == Some(published.taker_coin_address.as_str()),
        "{CASE}: the stored taker-coin address is not the published one"
    );

    deliver(&ctx, uuid, |inbox| {
        inbox.taker_funding = Some(TakerFundingInfo {
            tx_bytes: vec![0xff; 3],
            next_step_instructions: None,
        })
    });
    assert!(run.join().is_ok(), "{CASE}: the run panicked");
    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert!(
        matches!(repr.events.as_slice(), [
            MakerSwapEvent::Initialized { .. },
            MakerSwapEvent::WaitingForTakerFunding { .. },
            MakerSwapEvent::Aborted {
                reason: AbortReason::FailedToValidateTx(_)
            }
        ]),
        "{CASE}: expected the run to end on the taker funding that does not parse"
    );
    assert_released(&ctx, uuid, &m, &t);
    assert_nothing_sent([&maker_daemon, &taker_daemon], CASE);
}

// The helper and the preimage check -------------------------------------------------------------------------------

/// A taker payment with one output of [`TAKER_PAYMENT_VALUE`].
fn taker_payment_tx() -> UtxoTx {
    UtxoTx {
        version: 4,
        outputs: vec![chain::TransactionOutput {
            value: TAKER_PAYMENT_VALUE,
            script_pubkey: vec![0xaa; 23].into(),
        }],
        ..UtxoTx::default()
    }
}

/// The dex-fee forms whose spend preimage carries the maker's output.
fn dex_fees_with_a_maker_output() -> [(&'static str, DexFee); 2] {
    [
        ("NoFee", DexFee::NoFee),
        ("WithBurn OP_RETURN", DexFee::WithBurn {
            fee_amount: MmNumber::from("0.0075"),
            burn_amount: MmNumber::from("0.0025"),
            burn_destination: coins::DexFeeBurnDestination::KmdOpReturn,
        }),
    ]
}

/// The spend arguments of the tests with the maker's payout at `maker_address`.
fn spend_args<'a>(
    taker_tx: &'a UtxoTx,
    maker_pub: &'a keys::Public,
    maker_address: &'a keys::Address,
    taker_pub: &'a keys::Public,
    dex_fee: &'a DexFee,
) -> GenTakerPaymentSpendArgs<'a, UtxoStandardCoin> {
    GenTakerPaymentSpendArgs {
        taker_tx,
        time_lock: TAKER_PAYMENT_TIME_LOCK,
        maker_secret_hash: &MAKER_SECRET_HASH,
        maker_pub,
        maker_address,
        taker_pub,
        dex_fee,
        premium_amount: 0u64.into(),
        trading_amount: 1u64.into(),
        dex_fee_addr_raw_pubkey: mm2_net_config::net_config_or_panic(6133).dex_fee_addr_raw_pubkey(),
    }
}

/// The taker's spend preimage that pays the maker at `maker_address`.
fn takers_preimage(
    taker: &UtxoStandardCoin,
    args: &GenTakerPaymentSpendArgs<'_, UtxoStandardCoin>,
    case: &str,
) -> TxPreimageWithSig<UtxoStandardCoin> {
    match block_on(taker.gen_taker_payment_spend_preimage(args, &[])) {
        Ok(preimage) => preimage,
        Err(_) => panic!("{case}: the taker's preimage is not built"),
    }
}

/// Whether the maker's check refuses `preimage` as an invalid preimage.
fn refused_as_invalid(
    maker: &UtxoStandardCoin,
    args: &GenTakerPaymentSpendArgs<'_, UtxoStandardCoin>,
    preimage: &TxPreimageWithSig<UtxoStandardCoin>,
) -> bool {
    matches!(
        block_on(maker.validate_taker_payment_spend_preimage(args, preimage)).map_err(|e| e.into_inner()),
        Err(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(_))
    )
}

/// (b) The maker sent its address in one format and its coin now answers the address of the same key in the other
/// format (legacy P2PKH, then segwit P2WPKH, and the other way round). The helper builds the maker's address from the
/// stored value: the taker's preimage, which pays the value the maker sent, passes the maker's check, and a preimage
/// that pays the coin's current address is refused. The check with the current address, the behavior before the
/// maker stored its sent value, refuses the taker's preimage.
#[test]
fn v2_maker_stored_address_check_takes_the_stored_address_over_the_current_one() {
    let (ctx, _rx) = node_with_network();
    let taker = coin_with_key(&ctx, &TAKER_KEY, false);
    let taker_pub = taker.try_derive_htlc_pubkey_v2(&[]).unwrap();
    let taker_tx = taker_payment_tx();

    for (case, sent_segwit) in [("sent legacy, now segwit", false), ("sent segwit, now legacy", true)] {
        let before = coin_with_key(&ctx, &MAKER_KEY, sent_segwit);
        let now = coin_with_key(&ctx, &MAKER_KEY, !sent_segwit);
        let sent = sent_address(&before);
        let current = block_on(now.try_my_addr()).unwrap();
        let maker_pub = now.try_derive_htlc_pubkey_v2(&[]).unwrap();
        assert!(
            before.try_derive_htlc_pubkey_v2(&[]).ok() == Some(maker_pub),
            "{case}: the two activations have different keys"
        );
        let sent_parsed = block_on(before.try_my_addr()).unwrap();
        assert!(
            output_script(&sent_parsed, ScriptType::P2PKH) != output_script(&current, ScriptType::P2PKH),
            "{case}: the sent and the current address write the same script"
        );

        let makers = helper_address(&now, &negotiation(Some(sent.clone())), case);
        assert!(
            output_script(&makers, ScriptType::P2PKH) == output_script(&sent_parsed, ScriptType::P2PKH),
            "{case}: the helper's address does not write the sent script"
        );
        let Ok(takers_mapping) = taker.maker_payout_address_v2(&sent, &maker_pub) else {
            panic!("{case}: the taker refuses the sent address");
        };

        for (form, dex_fee) in dex_fees_with_a_maker_output() {
            let makers_args = spend_args(&taker_tx, &maker_pub, &makers, &taker_pub, &dex_fee);
            let takers_args = spend_args(&taker_tx, &maker_pub, &takers_mapping, &taker_pub, &dex_fee);
            let current_args = spend_args(&taker_tx, &maker_pub, &current, &taker_pub, &dex_fee);
            let takers = takers_preimage(&taker, &takers_args, case);
            assert!(
                block_on(now.validate_taker_payment_spend_preimage(&makers_args, &takers)).is_ok(),
                "{case} {form}: the maker refuses the preimage that pays its sent address"
            );
            let paying_current = takers_preimage(&taker, &current_args, case);
            assert!(
                refused_as_invalid(&now, &makers_args, &paying_current),
                "{case} {form}: the maker accepts a preimage that pays its current address"
            );
            assert!(
                refused_as_invalid(&now, &current_args, &takers),
                "{case} {form}: the check with the current address accepts the preimage of the sent address"
            );
        }
    }
}

/// (c) A record written before the maker stored its sent address reads with `None`, and the helper then gives the
/// coin's current address, the behavior before this member.
#[test]
fn v2_maker_stored_address_record_without_the_member_uses_the_current_address() {
    const CASE: &str = "a record without the stored address";
    let (ctx, _rx) = node_with_network();
    let coin = coin_with_key(&ctx, &MAKER_KEY, true);

    let Ok(read) = serde_json::from_value::<StoredMakerNegotiationData>(negotiation_json_without_the_address()) else {
        panic!("{CASE}: the stored negotiation does not read");
    };
    assert!(
        read.taker_coin_maker_address.is_none(),
        "{CASE}: the stored negotiation reads with an address"
    );
    let event = json!({
        "event_type": "WaitingForTakerFunding",
        "event_data": {
            "maker_coin_start_block": 100,
            "taker_coin_start_block": 200,
            "negotiation_data": negotiation_json_without_the_address(),
            "maker_payment_trade_fee": { "coin": "M", "amount": "0.00000274", "paid_from_trading_vol": false },
        },
    });
    assert!(
        matches!(
            serde_json::from_value::<MakerSwapEvent>(event),
            Ok(MakerSwapEvent::WaitingForTakerFunding { negotiation_data, .. })
                if negotiation_data.taker_coin_maker_address.is_none()
        ),
        "{CASE}: the event does not read with no stored address"
    );

    let current = block_on(coin.try_my_addr()).unwrap();
    assert!(
        helper_address(&coin, &read, CASE) == current,
        "{CASE}: the helper does not give the current address"
    );
}

/// (d) The stored address round-trips under the name `taker_coin_maker_address` with the same value; a stored
/// negotiation without it writes no such member.
#[test]
fn v2_maker_stored_address_round_trips_under_its_name() {
    const VALUE: &str = "RstoredMakerAddress";
    let written = serde_json::to_value(negotiation(Some(VALUE.to_owned()))).unwrap();
    assert!(
        written.get("taker_coin_maker_address") == Some(&json!(VALUE)),
        "the stored address is not written under its name"
    );
    let Ok(read) = serde_json::from_value::<StoredMakerNegotiationData>(written) else {
        panic!("the written negotiation does not read");
    };
    assert!(
        read.taker_coin_maker_address.as_deref() == Some(VALUE),
        "the stored address does not read back with the same value"
    );

    let written = serde_json::to_value(negotiation(None)).unwrap();
    assert!(
        written.get("taker_coin_maker_address").is_none(),
        "a negotiation without a stored address writes the member"
    );
    let Ok(read) = serde_json::from_value::<StoredMakerNegotiationData>(written) else {
        panic!("the written negotiation without an address does not read");
    };
    assert!(
        read.taker_coin_maker_address.is_none(),
        "a negotiation without a stored address reads with one"
    );
}

/// (e) A stored value the coin refuses gives the coin's current address, not an error: the spend steps go on as
/// before this member, and the preimage that pays the current address passes the maker's check.
#[test]
fn v2_maker_stored_address_refused_value_falls_back_to_the_current_address() {
    let (ctx, _rx) = node_with_network();
    let taker = coin_with_key(&ctx, &TAKER_KEY, false);
    let taker_pub = taker.try_derive_htlc_pubkey_v2(&[]).unwrap();
    let maker = coin_with_key(&ctx, &MAKER_KEY, true);
    let maker_pub = maker.try_derive_htlc_pubkey_v2(&[]).unwrap();
    let current = block_on(maker.try_my_addr()).unwrap();
    let taker_tx = taker_payment_tx();

    for (case, value) in [("empty", ""), ("garbage", "not an address"), ("EVM-like", "0x0")] {
        assert!(
            maker.maker_payout_address_v2(value, &maker_pub).is_err(),
            "{case}: the coin takes the value"
        );
        let address = helper_address(&maker, &negotiation(Some(value.to_owned())), case);
        assert!(
            address == current,
            "{case}: the helper does not give the current address"
        );
        let args = spend_args(&taker_tx, &maker_pub, &address, &taker_pub, &DexFee::NoFee);
        let preimage = takers_preimage(&taker, &args, case);
        assert!(
            block_on(maker.validate_taker_payment_spend_preimage(&args, &preimage)).is_ok(),
            "{case}: the preimage that pays the current address is refused"
        );
    }
}

// The source of the three places ----------------------------------------------------------------------------------

const MAKER_SOURCE: &str = include_str!("maker_swap_v2.rs");

/// The text from `header` up to the first line that is a lone `}`, the end of the item `header` starts.
fn item_body<'a>(source: &'a str, header: &str) -> &'a str {
    assert!(
        source.matches(header).count() == 1,
        "a pinned header is not there exactly once"
    );
    let at = source.find(header).unwrap();
    let body = &source[at + header.len()..];
    let end = body.find("\n}\n").expect("the item has no end");
    &body[..end]
}

/// Where `needle` is in `body`; it must be there exactly once.
fn once_at(body: &str, needle: &str) -> usize {
    assert!(
        body.matches(needle).count() == 1,
        "a pinned text is not there exactly once"
    );
    body.find(needle).unwrap()
}

/// `body` asks no address of the coin itself and takes its `maker_address` from the helper call `call`.
fn assert_takes_the_helper(body: &str, call: &str) {
    assert!(!body.contains("try_my_addr"), "a spend place asks the current address");
    let helper_at = once_at(body, call);
    let args_at = once_at(body, "maker_address: &taker_coin_maker_addr,");
    assert!(
        helper_at < args_at,
        "a spend place builds its arguments before the helper"
    );
}

/// (f) None of the three places asks the coin's current address any more; each takes the maker's address from the
/// one helper. The maker's source asks the current address only in its first state, for the value it sends and
/// stores, and in the helper.
#[test]
fn v2_maker_stored_address_the_three_places_call_the_helper() {
    const STATE_CALL: &str =
        "maker_taker_coin_address(&sm.taker_coin, &self.negotiation_data, &taker_coin_maker_pub).await";
    assert_takes_the_helper(
        item_body(
            MAKER_SOURCE,
            "T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentReceived<M, T> {",
        ),
        STATE_CALL,
    );
    assert_takes_the_helper(
        item_body(
            MAKER_SOURCE,
            "T: MmCoin + TakerCoinSwapOpsV2> State\n    for TakerPaymentReceivedPreimageSkipped<M, T>\n{",
        ),
        STATE_CALL,
    );
    assert_takes_the_helper(
        item_body(MAKER_SOURCE, "async fn send_claim_of_taker_payment_again<"),
        "maker_taker_coin_address(&sm.taker_coin, negotiation_data, &taker_coin_maker_pub).await?",
    );

    let first_state = item_body(
        MAKER_SOURCE,
        "T: MmCoin + TakerCoinSwapOpsV2> State for Initialized<M, T> {",
    );
    let asked_at = once_at(
        first_state,
        "let taker_coin_address = match sm.taker_coin.try_my_addr().await {",
    );
    let sent_at = once_at(first_state, "taker_coin_address: taker_coin_address.clone(),");
    let stored_at = once_at(first_state, "taker_coin_maker_address: Some(taker_coin_address),");
    assert!(
        asked_at < sent_at && sent_at < stored_at,
        "the first state does not send and store the one value it asked"
    );

    let helper = item_body(MAKER_SOURCE, "pub(super) async fn maker_taker_coin_address<");
    once_at(helper, ".maker_payout_address_v2(sent, maker_pub)");
    once_at(helper, "taker_coin.try_my_addr().await");
    assert!(
        MAKER_SOURCE.matches("try_my_addr().await").count() == 2,
        "the maker's source asks the current address outside its first state and the helper"
    );
}
