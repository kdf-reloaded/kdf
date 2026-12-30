//! CRD ch.39 R39.5.6-R39.5.11, taker side: the shielded leg's key is derived from the 16 raw uuid bytes, is
//! not saved, and is re-derived on restart and in recovery. Test-only keys of swept throwaway wallets (never
//! fund), the fixture shared with the `coins` crate's derivation vector test.

use super::*;
use coins::{HtlcPaymentCheck, MarketCoinOps, MmCoin, SwapOps, TestCoin};
use common::block_on;
use crypto::privkey::{key_pair_from_secret, key_pair_from_seed};
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::*;
use serde_json as json;
use std::cell::Cell;
use std::str::FromStr;

const VECTORS: &str = include_str!("../../../coins/z_coin/test-fixtures/arrr-htlc-key-derivation.json");
/// The saved swap of the taker tests, whose HTLC fields and uuid are replaced below.
const SAVED: &str = r#"{"error_events":[],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"3.54932734","maker_coin":"ARRR","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_wait":1563746537,"my_persistent_pub":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","started_at":1563743937,"taker_amount":"0.02004833998671660000000000","taker_coin":"RIN","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"taker_payment_lock":1563751737,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743937741},{"event":{"data":{"maker_payment_locktime":1563759539,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"70f9c95e9cfdf49e9f9b9afcda92cd2d40cbd49f"},"type":"Negotiated"},"timestamp":1563744003530},{"event":{"type":"Finished"},"timestamp":1563744118580}],"success_events":[],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;

thread_local! {
    static BASE_SECRET: Cell<[u8; 32]> = const { Cell::new([0; 32]) };
}

fn vectors() -> json::Value { json::from_str(VECTORS).unwrap() }

fn vector_base_key(role: &str) -> KeyPair {
    let private = keys::Private::from_str(vectors()[role]["base_wif"].as_str().unwrap()).unwrap();
    KeyPair::from_private(private).unwrap()
}

fn vector_uuid() -> Uuid { Uuid::from_str(vectors()["uuid"].as_str().unwrap()).unwrap() }

fn vector_taker_arrr_pub() -> Vec<u8> { hex::decode(vectors()["taker"]["arrr_htlc_pub"].as_str().unwrap()).unwrap() }

fn restore(saved_pubkey: &[u8], privkey: Option<KeyPair>, base: &KeyPair) -> TakerSwap {
    let mut saved: TakerSavedSwap = json::from_str(SAVED).unwrap();
    match saved.events[0].event {
        TakerSwapEvent::Started(ref mut data) => {
            data.uuid = vector_uuid();
            data.maker_coin_htlc_pubkey = Some(H264::from(saved_pubkey).into());
            data.maker_coin_htlc_privkey = privkey.map(SerializableSecp256k1Keypair::from);
        },
        _ => unreachable!(),
    }
    BASE_SECRET.with(|b| b.set(base.private().secret.take()));
    TestCoin::ticker.mock_safe(|_| MockResult::Return("ARRR"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::derives_swap_htlc_key.mock_safe(|_| MockResult::Return(true));
    TestCoin::derive_swap_htlc_key_pair.mock_safe(|_, input| {
        let base = key_pair_from_secret(&BASE_SECRET.with(Cell::get)).unwrap();
        MockResult::Return(coins::z_coin::derive_swap_htlc_key_pair(&base, input))
    });
    let ctx = MmCtxBuilder::default()
        .with_conf(json!({"netid": 8762}))
        .with_secp256k1_key_pair(
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap(),
        )
        .into_mm_arc();
    let (swap, _) = TakerSwap::load_from_saved(
        ctx.clone(),
        MmCoinEnum::Test(TestCoin::default()),
        MmCoinEnum::Test(TestCoin::default()),
        crate::mm2::lp_swap::recorded_by_taker(saved, &ctx),
    )
    .unwrap();
    swap
}

/// T39.5.a/T39.5.b on the taker side: the key is derived from the 16 raw uuid bytes (not the hyphenated text),
/// equals the reference's key for the same swap, is not in the record, and is the key recovery signs with.
#[test]
fn taker_key_is_derived_from_the_uuid_rederived_on_restart_and_used_by_recovery() {
    let swap = restore(&vector_taker_arrr_pub(), None, &vector_base_key("taker"));
    assert_eq!(
        swap.r().my_maker_coin_htlc_keypair.public().to_vec(),
        vector_taker_arrr_pub()
    );
    swap.check_rederived_htlc_keys()
        .expect("the re-derived key is the negotiated key");
    assert!(swap.r().data.maker_coin_htlc_privkey.is_none());
    assert!(swap.r().data.taker_coin_htlc_privkey.is_none());

    static TRIED: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());
    TestCoin::check_payment_pays_htlc.mock_safe(|_, _, _, second, _, _| {
        // The maker sent this payment: the taker's key is the second (spend) key.
        TRIED.lock().unwrap().push(second.to_vec());
        MockResult::Return(Box::pin(futures::future::ready(Ok(HtlcPaymentCheck::Pays))))
    });
    let key = block_on(swap.recovery_maker_coin_key(&[0u8; 4], &RecoveryStages::default())).unwrap();
    assert_eq!(key.kind, super::super::RecoveryHtlcKeyKind::Derived);
    assert_eq!(key.keypair.public().to_vec(), vector_taker_arrr_pub());
    assert_eq!(*TRIED.lock().unwrap(), vec![vector_taker_arrr_pub()]);
}

/// The 16 raw bytes are the input: the same key is not derived from the uuid's text form, so a derivation that
/// fed the hyphenated string would not match the reference's key.
#[test]
fn the_uuid_text_form_does_not_derive_the_key() {
    let base = vector_base_key("taker");
    let from_text = coins::z_coin::derive_swap_htlc_key_pair(&base, vector_uuid().to_string().as_bytes()).unwrap();
    assert_ne!(from_text.public().to_vec(), vector_taker_arrr_pub());
    let from_bytes = coins::z_coin::derive_swap_htlc_key_pair(&base, vector_uuid().as_bytes()).unwrap();
    assert_eq!(from_bytes.public().to_vec(), vector_taker_arrr_pub());
}

/// Another base key (another seed, or the other key policy): the pre-check refuses to resume the swap, and a
/// swap of an earlier build keeps its saved private key (candidate 2) behind the re-derived key (candidate 1).
#[test]
fn another_base_key_is_not_resumed_and_a_saved_pair_is_kept() {
    let swap = restore(&vector_taker_arrr_pub(), None, &vector_base_key("maker"));
    let err = swap.check_rederived_htlc_keys().unwrap_err();
    assert!(err.contains("not resumed"), "{err}");

    let saved_pair = KeyPair::random_compressed();
    let swap = restore(saved_pair.public(), Some(saved_pair), &vector_base_key("taker"));
    assert_eq!(
        swap.r().my_maker_coin_htlc_keypair.private().secret,
        saved_pair.private().secret
    );
    swap.check_rederived_htlc_keys()
        .expect("a saved pair that owns the saved key resumes");
    static TRIED: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());
    let saved_pub = saved_pair.public().to_vec();
    static PAYS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
    *PAYS.lock().unwrap() = saved_pub.clone();
    TestCoin::check_payment_pays_htlc.mock_safe(|_, _, _, second, _, _| {
        TRIED.lock().unwrap().push(second.to_vec());
        let check = if second == PAYS.lock().unwrap().as_slice() {
            HtlcPaymentCheck::Pays
        } else {
            HtlcPaymentCheck::PaysAnotherScript {
                payment_id: "abcd".to_owned(),
            }
        };
        MockResult::Return(Box::pin(futures::future::ready(Ok(check))))
    });
    let key = block_on(swap.recovery_maker_coin_key(&[0u8; 4], &RecoveryStages::default())).unwrap();
    assert_eq!(key.kind, super::super::RecoveryHtlcKeyKind::PerSwap);
    assert_eq!(key.keypair.private().secret, saved_pair.private().secret);
    assert_eq!(*TRIED.lock().unwrap(), vec![vector_taker_arrr_pub(), saved_pub]);
}

/// CRD ch.05 §5.12D (R47, T27), taker side: a swap that recorded the legacy passphrase key resumes with it, as
/// its node key and as the HTLC key of a coin that saved no pair; a recorded key that is neither the node key
/// nor the legacy key is reported, naming the swap, and the swap is not resumed.
#[test]
fn t27_a_taker_swap_resumes_with_the_key_it_recorded() {
    TestCoin::ticker.mock_safe(|_| MockResult::Return("KMD"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::derives_swap_htlc_key.mock_safe(|_| MockResult::Return(false));
    let node =
        key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid").unwrap();
    let legacy = key_pair_from_seed("the hash of the passphrase text of an HD login").unwrap();
    let ctx = || {
        MmCtxBuilder::default()
            .with_conf(json!({"netid": 8762}))
            .with_secp256k1_key_pair(node)
            .with_legacy_passphrase_key_pair(legacy)
            .into_mm_arc()
    };
    let saved_recording = |recorded: &[u8]| {
        let mut saved: TakerSavedSwap = json::from_str(SAVED).unwrap();
        match saved.events[0].event {
            TakerSwapEvent::Started(ref mut data) => {
                data.maker_coin_htlc_pubkey = None;
                data.maker_coin_htlc_privkey = None;
                data.my_persistent_pub = H264::from(recorded).into();
            },
            _ => unreachable!(),
        }
        saved
    };
    let coin = || MmCoinEnum::Test(TestCoin::default());

    let (swap, _) = TakerSwap::load_from_saved(ctx(), coin(), coin(), saved_recording(legacy.public())).unwrap();
    assert_eq!(swap.node_key_pair.public(), legacy.public());
    assert_eq!(swap.r().my_maker_coin_htlc_keypair.public(), legacy.public());
    assert_eq!(swap.r().my_taker_coin_htlc_pub.to_vec(), legacy.public().to_vec());

    let (swap, _) = TakerSwap::load_from_saved(ctx(), coin(), coin(), saved_recording(node.public())).unwrap();
    assert_eq!(swap.node_key_pair.public(), node.public());

    let foreign = KeyPair::random_compressed();
    let saved = saved_recording(foreign.public());
    let uuid = saved.uuid;
    let err = match TakerSwap::load_from_saved(ctx(), coin(), coin(), saved) {
        Ok(_) => panic!("a swap that recorded an unknown key must not resume"),
        Err(e) => e,
    };
    assert!(err.contains(&uuid.to_string()) && err.contains("not resumed"), "{err}");
}

/// A kick-start that ends before the swap takes its places back releases those a coin's check entered before: the
/// saved record cannot be loaded, the swap is finished already, or the swap's lock cannot be taken.
#[test]
fn a_taker_kick_start_that_ends_early_releases_the_places_a_check_entered() {
    use crate::mm2::lp_swap::chain_places::chain_places_tests::{coins_with_entered_places, node_with_swaps_dir,
                                                                node_without_swaps_dir, reserved};
    let finished: TakerSavedSwap = json::from_str(SAVED).unwrap();
    let uuid = finished.uuid;
    let kick_start = |ctx: &MmArc, coins: &(MmCoinEnum, MmCoinEnum)| {
        block_on(run_taker_swap(
            RunTakerSwapInput::KickStart {
                maker_coin: coins.0.clone(),
                taker_coin: coins.1.clone(),
                swap_uuid: uuid,
            },
            ctx.clone(),
        ));
        (reserved(&coins.0), reserved(&coins.1))
    };

    let ctx = node_with_swaps_dir();
    let coins = coins_with_entered_places(&ctx, uuid, false);
    assert_eq!(kick_start(&ctx, &coins), (0, 0), "no saved record");

    let ctx = node_with_swaps_dir();
    let coins = coins_with_entered_places(&ctx, uuid, false);
    let finished = crate::mm2::lp_swap::recorded_by_taker(finished, &ctx);
    block_on(SavedSwap::Taker(finished).save_to_db(&ctx)).unwrap();
    let (_, command) = block_on(TakerSwap::load_from_db_by_uuid(
        ctx.clone(),
        coins.0.clone(),
        coins.1.clone(),
        &uuid,
    ))
    .unwrap();
    assert!(command.is_none(), "the record is loaded and has no next step");
    assert_eq!(kick_start(&ctx, &coins), (0, 0), "a finished swap");

    let ctx = node_without_swaps_dir();
    let coins = coins_with_entered_places(&ctx, uuid, false);
    assert_eq!(kick_start(&ctx, &coins), (0, 0), "the lock cannot be taken");
}

/// The same for a swap that is not resumed because its HTLC key is not the one this wallet derives
/// (CRD ch.39 R39.5.11).
#[test]
fn a_taker_kick_start_refused_for_its_htlc_key_releases_the_places_a_check_entered() {
    use crate::mm2::lp_swap::chain_places::chain_places_tests::{coins_with_entered_places, node_with_swaps_dir,
                                                                reserved};
    BASE_SECRET.with(|b| b.set(vector_base_key("maker").private().secret.take()));
    TestCoin::ticker.mock_safe(|_| MockResult::Return("ARRR"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::derives_swap_htlc_key.mock_safe(|_| MockResult::Return(true));
    TestCoin::derive_swap_htlc_key_pair.mock_safe(|_, input| {
        let base = key_pair_from_secret(&BASE_SECRET.with(Cell::get)).unwrap();
        MockResult::Return(coins::z_coin::derive_swap_htlc_key_pair(&base, input))
    });
    let mut saved: TakerSavedSwap = json::from_str(SAVED).unwrap();
    saved.events.truncate(1);
    if let TakerSwapEvent::Started(ref mut data) = saved.events[0].event {
        data.maker_coin_htlc_pubkey = Some(H264::from(vector_taker_arrr_pub().as_slice()).into());
    }
    let uuid = saved.uuid;
    let ctx = node_with_swaps_dir();
    // The maker coin derives its key and is the mocked coin; the taker coin has the ledger.
    let arrr = MmCoinEnum::Test(TestCoin::default());
    let (_, taker_coin) = coins_with_entered_places(&ctx, uuid, false);
    let saved = crate::mm2::lp_swap::recorded_by_taker(saved, &ctx);
    block_on(SavedSwap::Taker(saved).save_to_db(&ctx)).unwrap();
    let (swap, command) = block_on(TakerSwap::load_from_db_by_uuid(
        ctx.clone(),
        arrr.clone(),
        taker_coin.clone(),
        &uuid,
    ))
    .unwrap();
    assert!(command.is_some(), "the swap has a next step");
    assert!(swap.check_rederived_htlc_keys().is_err());
    drop(swap);

    let released: std::sync::Arc<std::sync::Mutex<Vec<coins::SwapKey>>> = Default::default();
    let seen = released.clone();
    TestCoin::release_chain_places.mock_safe(move |_, key| {
        seen.lock().unwrap().push(*key);
        MockResult::Return(())
    });
    block_on(run_taker_swap(
        RunTakerSwapInput::KickStart {
            maker_coin: arrr,
            taker_coin: taker_coin.clone(),
            swap_uuid: uuid,
        },
        ctx,
    ));
    assert_eq!(reserved(&taker_coin), 0);
    assert_eq!(
        *released.lock().unwrap(),
        vec![*uuid.as_bytes()],
        "the maker coin's places"
    );
}
