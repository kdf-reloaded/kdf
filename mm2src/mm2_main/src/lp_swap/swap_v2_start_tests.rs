//! The start of version-two swaps (CRD ch.13 §13.7B; ch.52 R5 and the status note after it, R6, R59; plan
//! `v2-swap-start-path` section 3, step 1): the choice at swap start, the tag of new orders, and fresh runs of both
//! machines over UTXO coins whose daemon does not answer, so that the first state aborts.

use super::chain_places::chain_places_tests::{node_with_swaps_dir, reserved, utxo_coin};
use super::maker_swap_v2::MakerSwapEvent;
use super::secret_hash_algo_selection_tests::with_real_coins::{evm, trx, EvmStub};
use super::swap_lock::{SwapLock, SwapLockOps};
use super::swap_v2_common::{AbortReason, FreshSwapV2, MakerSwapStorage, TakerSwapStorage};
use super::swap_v2_start::{choose_swap_start, coin_lacking_swap_v2, declares_swap_v2, new_order_swap_version,
                           own_protocol_info, start_maker_swap_v2, start_taker_swap_v2, v2_secret_hash_algo,
                           StartRefusal, SwapStart};
use super::swap_versioning::{SwapVersion, UnknownTag};
use super::taker_swap_v2::TakerSwapEvent;
use super::{get_locked_amount, swap_v2_topic, SwapConfirmationsSettings, SwapsContext};
use crate::mm2::lp_network::P2PContext;
use coins::coin_protocol_capability::{add_capability, append_capability_word, declared_capabilities,
                                      CAPABILITY_SIGHASH_SUFFIX, CAPABILITY_SWAP_V2_1};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::{CommonSwapOpsV2, MmCoinEnum, TestCoin};
use common::block_on;
use common::mm_number::MmNumber;
use crypto::secret_hash_algo::SecretHashAlgo;
use db_common::sqlite::rusqlite::Connection;
use futures::channel::mpsc;
use mm2_core::mm_ctx::MmArc;
use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

fn tag(version: u8) -> SwapVersion { SwapVersion { version } }

/// What a choice came to, in words a test can compare.
fn outcome(choice: Result<SwapStart, StartRefusal>) -> String {
    match choice {
        Ok(SwapStart::Legacy) => "legacy".into(),
        Ok(SwapStart::V2Utxo { maker_coin, taker_coin }) => {
            format!(
                "v2 {}/{}",
                coins::MarketCoinOps::ticker(&maker_coin),
                coins::MarketCoinOps::ticker(&taker_coin)
            )
        },
        Err(refusal) => format!("refused: {}", refusal),
    }
}

fn eth(ctx: &MmArc, node: &EvmStub) -> MmCoinEnum {
    evm(
        ctx,
        node,
        json!({ "coin": "ETH", "mm2": 1, "protocol": { "type": "ETH" } }),
    )
}

/// CRD ch.13 §13.7B item 3 with the decisions of plan `v2-swap-start-path` section 3 items 2 and 3: missing or `1`
/// is legacy, `2` is version two, any other value on either side is refused before anything moves (also against a
/// tag `1`), and with both tags `2` a pair of two standard UTXO coins runs version two, a pair with an EVM coin is
/// refused as not carried out in this step, and every other pair is legacy. Version two also needs the other side to
/// have declared the key `swap_v2_1` for both coins; without it two tags `2` run the legacy swap, while an unknown tag
/// is refused all the same (the maintainer's decision of 2026-12-28).
#[test]
fn the_choice_at_swap_start_follows_the_table() {
    let ctx = node_with_swaps_dir();
    let (m, t) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let test_coin = MmCoinEnum::Test(TestCoin::new("TEST"));
    let node = EvmStub::start();
    let eth = eth(&ctx, &node);
    let trx = trx(&ctx);

    let cases: Vec<(u8, u8, bool, &MmCoinEnum, &MmCoinEnum, &str)> = vec![
        (1, 1, true, &m, &t, "legacy"),
        (1, 2, true, &m, &t, "legacy"),
        (2, 1, true, &m, &t, "legacy"),
        (2, 2, true, &m, &t, "v2 M/T"),
        (
            0,
            1,
            true,
            &m,
            &t,
            "refused: this node's swap version tag 0 is not 1 or 2",
        ),
        (
            1,
            0,
            true,
            &m,
            &t,
            "refused: the other side's swap version tag 0 is not 1 or 2",
        ),
        (
            3,
            2,
            true,
            &m,
            &t,
            "refused: this node's swap version tag 3 is not 1 or 2",
        ),
        (
            1,
            9,
            true,
            &test_coin,
            &test_coin,
            "refused: the other side's swap version tag 9 is not 1 or 2",
        ),
        (
            2,
            2,
            true,
            &m,
            &eth,
            "refused: a version-two swap was negotiated, and this node cannot run one for M/ETH",
        ),
        (
            2,
            2,
            true,
            &eth,
            &t,
            "refused: a version-two swap was negotiated, and this node cannot run one for ETH/T",
        ),
        (
            2,
            2,
            true,
            &eth,
            &eth,
            "refused: a version-two swap was negotiated, and this node cannot run one for ETH/ETH",
        ),
        (1, 2, true, &m, &eth, "legacy"),
        (2, 2, true, &m, &test_coin, "legacy"),
        (2, 2, true, &trx, &t, "legacy"),
        (2, 2, true, &eth, &trx, "legacy"),
        (2, 2, false, &m, &t, "legacy"),
        (2, 2, false, &m, &eth, "legacy"),
        (2, 2, false, &eth, &eth, "legacy"),
        (1, 1, false, &m, &t, "legacy"),
        (
            0,
            1,
            false,
            &m,
            &t,
            "refused: this node's swap version tag 0 is not 1 or 2",
        ),
        (
            2,
            9,
            false,
            &m,
            &t,
            "refused: the other side's swap version tag 9 is not 1 or 2",
        ),
    ];
    for (own, other, declared, maker_coin, taker_coin, expected) in cases {
        assert_eq!(
            outcome(choose_swap_start(
                tag(own),
                tag(other),
                declared,
                maker_coin,
                taker_coin
            )),
            expected,
            "own {own}, other {other}, declared {declared}, {}/{}",
            maker_coin.ticker(),
            taker_coin.ticker()
        );
    }
    assert_eq!(
        choose_swap_start(tag(0), tag(1), true, &m, &t).err(),
        Some(StartRefusal::UnknownTag(UnknownTag { tag: 0, own: true }))
    );
}

/// CRD ch.18 R18.11.61 (T18.11.17, the part that needs no chain): a pair with a Tendermint coin or token on either side
/// starts the legacy machines whatever the two sides announce, with both tags `2` and with one of them, with and
/// without the key `swap_v2_1`, against a UTXO coin and against an EVM coin.
#[test]
fn a_pair_with_a_tendermint_coin_or_token_starts_the_legacy_machines_whatever_the_tags() {
    use coins::tendermint::{tendermint_coin_from_conf_and_request, TendermintToken};

    let ctx = node_with_swaps_dir();
    let conf = json!({
        "coin": "IRIS", "avg_blocktime": 5, "mm2": 1,
        "protocol": { "type": "TENDERMINT", "protocol_data": {
            "denom": "uiris", "decimals": 6, "account_prefix": "iaa", "chain_id": "irishub-1" } },
    });
    let rpc_node = serde_json::from_value(json!({ "url": "http://127.0.0.1:1" })).unwrap();
    let platform = block_on(tendermint_coin_from_conf_and_request(
        &ctx,
        "IRIS".to_owned(),
        &conf,
        vec![rpc_node],
        &[0x11; 32],
        false,
    ))
    .unwrap_or_else(|e| panic!("cannot build the Tendermint platform: {e}"));
    let token = TendermintToken::from_protocol("IRIS-NYAN".to_owned(), platform.clone(), 6, "unyan")
        .unwrap_or_else(|e| panic!("cannot build the Tendermint token: {e}"));
    let (iris, nyan) = (MmCoinEnum::from(platform), MmCoinEnum::from(token));
    let utxo = utxo_coin(&ctx, "T");
    let node = EvmStub::start();
    let eth = eth(&ctx, &node);

    for (maker_coin, taker_coin) in [
        (&iris, &utxo),
        (&utxo, &iris),
        (&nyan, &utxo),
        (&utxo, &nyan),
        (&iris, &eth),
        (&eth, &iris),
        (&nyan, &eth),
        (&eth, &nyan),
        (&iris, &nyan),
    ] {
        for (own, other, declared) in [(2, 2), (1, 2), (2, 1), (1, 1)]
            .into_iter()
            .flat_map(|(own, other)| [(own, other, true), (own, other, false)])
        {
            assert_eq!(
                outcome(choose_swap_start(
                    tag(own),
                    tag(other),
                    declared,
                    maker_coin,
                    taker_coin
                )),
                "legacy",
                "own {own}, other {other}, declared {declared}, {}/{}",
                maker_coin.ticker(),
                taker_coin.ticker()
            );
        }
    }
}

/// Plan `v2-swap-start-path` section 3 item 1: the tag `2` only with the setting `true` and a pair this node can run
/// as version two (two standard UTXO coins in this step); otherwise `1`.
#[test]
fn a_new_order_carries_2_only_for_a_pair_this_node_runs_as_version_two() {
    let with_setting = |setting: serde_json::Value| {
        mm2_core::mm_ctx::MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "use_trading_proto_v2": setting }))
            .into_mm_arc()
    };
    let probe = node_with_swaps_dir();
    let (m, t) = (utxo_coin(&probe, "M"), utxo_coin(&probe, "T"));
    let test_coin = MmCoinEnum::Test(TestCoin::new("TEST"));
    let node = EvmStub::start();
    let eth = eth(&probe, &node);

    let on = with_setting(json!(true));
    assert_eq!(new_order_swap_version(&on, &m, &t), tag(2));
    assert_eq!(new_order_swap_version(&on, &m, &test_coin), tag(1));
    assert_eq!(
        new_order_swap_version(&on, &eth, &t),
        tag(1),
        "the EVM start is a later step"
    );
    assert_eq!(new_order_swap_version(&on, &eth, &eth), tag(1));
    for setting in [json!(false), json!("true"), json!(1), serde_json::Value::Null] {
        let off = with_setting(setting.clone());
        assert_eq!(new_order_swap_version(&off, &m, &t), tag(1), "setting {setting}");
    }
}

/// The maintainer's decision of 2026-12-28: the protocol information this node sends carries the key `swap_v2_1`
/// exactly for a coin it can run a version-two swap with, by the conditions of the tag (the setting `true`, a native
/// build, a standard UTXO coin in this step), merged into the coin's one capability word (CRD ch.59 R59.4A.1). An EVM
/// coin does not declare it yet; its layout, a nil and the word, is built and read in the coins crate.
#[test]
fn the_key_swap_v2_1_is_declared_for_a_coin_this_node_runs_as_version_two() {
    let with_setting = |setting: serde_json::Value| {
        mm2_core::mm_ctx::MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "use_trading_proto_v2": setting }))
            .into_mm_arc()
    };
    let probe = node_with_swaps_dir();
    let m = utxo_coin(&probe, "M");
    let test_coin = MmCoinEnum::Test(TestCoin::new("TEST"));
    let node = EvmStub::start();
    let eth = eth(&probe, &node);

    let on = with_setting(json!(true));
    let info = own_protocol_info(&on, &m);
    assert_eq!(info, add_capability(m.coin_protocol_info(), CAPABILITY_SWAP_V2_1));
    assert!(declared_capabilities(Some(&info)).declares(CAPABILITY_SWAP_V2_1));
    assert!(
        info.starts_with(&m.coin_protocol_info()),
        "the first value is unchanged"
    );
    assert_eq!(
        own_protocol_info(&on, &eth),
        Vec::<u8>::new(),
        "the EVM start is a later step"
    );
    assert_eq!(own_protocol_info(&on, &test_coin), Vec::<u8>::new());
    for setting in [json!(false), json!("true"), json!(1), serde_json::Value::Null] {
        let off = with_setting(setting.clone());
        assert_eq!(own_protocol_info(&off, &m), m.coin_protocol_info(), "setting {setting}");
    }
}

/// A key declared for one of the two coins only counts as absent; so does any value that does not declare it.
#[test]
fn the_key_counts_only_when_both_coins_declare_it() {
    let first = rmp_serde::to_vec(&json!({ "format": "standard" })).unwrap();
    let with = Some(add_capability(first.clone(), CAPABILITY_SWAP_V2_1));
    let merged = Some(add_capability(
        append_capability_word(first.clone(), &[CAPABILITY_SIGHASH_SUFFIX]),
        CAPABILITY_SWAP_V2_1,
    ));
    let evm = Some(add_capability(Vec::new(), CAPABILITY_SWAP_V2_1));
    let without = [
        None,
        Some(Vec::new()),
        Some(first.clone()),
        Some(append_capability_word(first.clone(), &[CAPABILITY_SIGHASH_SUFFIX])),
    ];
    assert!(declares_swap_v2(&with, &with));
    assert!(declares_swap_v2(&with, &merged));
    assert!(declares_swap_v2(&evm, &with));
    for absent in &without {
        assert!(!declares_swap_v2(&with, absent), "{absent:?}");
        assert!(!declares_swap_v2(absent, &with), "{absent:?}");
        assert_eq!(coin_lacking_swap_v2("M", &with, "T", absent), Some("T"));
        assert_eq!(coin_lacking_swap_v2("M", absent, "T", &with), Some("M"));
        assert_eq!(coin_lacking_swap_v2("M", absent, "T", absent), Some("M"));
    }
    assert_eq!(coin_lacking_swap_v2("M", &with, "T", &merged), None);
}

/// CRD ch.52 the status note after R70: the 20-byte form for two UTXO coins, the 32-byte form with an EVM coin.
#[test]
fn the_v2_secret_hash_algo_follows_the_families() {
    let ctx = node_with_swaps_dir();
    let (m, t) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let node = EvmStub::start();
    let eth = eth(&ctx, &node);
    assert_eq!(v2_secret_hash_algo(&m, &t), SecretHashAlgo::DHASH160);
    assert_eq!(v2_secret_hash_algo(&m, &eth), SecretHashAlgo::SHA256);
    assert_eq!(v2_secret_hash_algo(&eth, &t), SecretHashAlgo::SHA256);
}

// Fresh runs ----------------------------------------------------------------------------------------------------

/// A node with a directory of saved swaps, a database and a P2P context whose commands the test reads.
pub(super) fn node_with_network() -> (MmArc, mpsc::Receiver<AdexBehaviourCmd>) {
    let ctx = node_with_swaps_dir();
    let conn = Connection::open_in_memory().unwrap();
    let _ = ctx.sqlite_connection.pin(Arc::new(Mutex::new(conn)));
    block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
    let (tx, rx) = mpsc::channel(64);
    P2PContext::new(tx).store_to_mm_arc(&ctx);
    (ctx, rx)
}

/// The subscription commands the node sent, as `+topic` and `-topic`, in order.
fn topic_commands(rx: &mut mpsc::Receiver<AdexBehaviourCmd>) -> Vec<String> {
    let mut commands = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            AdexBehaviourCmd::Subscribe { topic } => commands.push(format!("+{topic}")),
            AdexBehaviourCmd::Unsubscribe { topic } => commands.push(format!("-{topic}")),
            _ => (),
        }
    }
    commands
}

fn utxo(coin: MmCoinEnum) -> UtxoStandardCoin {
    match coin {
        MmCoinEnum::UtxoCoin(coin) => coin,
        other => panic!("not a UTXO coin: {}", other.ticker()),
    }
}

fn conf_settings() -> SwapConfirmationsSettings {
    SwapConfirmationsSettings {
        maker_coin_confs: 1,
        maker_coin_nota: false,
        taker_coin_confs: 2,
        taker_coin_nota: false,
    }
}

fn counterparty() -> secp256k1::PublicKey {
    let secret = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
    secp256k1::PublicKey::from_secret_key(&secp256k1::Secp256k1::new(), &secret)
}

pub(super) fn fresh_start(
    ctx: &MmArc,
    uuid: Uuid,
    maker_coin: &MmCoinEnum,
    taker_coin: &MmCoinEnum,
) -> FreshSwapV2<UtxoStandardCoin, UtxoStandardCoin> {
    FreshSwapV2 {
        ctx: ctx.clone(),
        uuid,
        maker_coin: utxo(maker_coin.clone()),
        taker_coin: utxo(taker_coin.clone()),
        maker_volume: MmNumber::from("10"),
        taker_volume: MmNumber::from("20"),
        started_at: 1_800_000_000,
        lock_duration: 7800,
        conf_settings: conf_settings(),
        secret: [9; 32],
        secret_hash_algo: SecretHashAlgo::DHASH160,
        counterparty_p2p_pub: counterparty(),
        swap_version: 2,
    }
}

/// Nothing of the swap is held any more: no place, no reserved amount, no inbox, no active-swap entry, and the swap
/// lock is free again (CRD ch.52 R59).
pub(super) fn assert_released(ctx: &MmArc, uuid: Uuid, maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum) {
    assert_eq!(reserved(maker_coin), 0, "a place of the maker coin is still held");
    assert_eq!(reserved(taker_coin), 0, "a place of the taker coin is still held");
    assert_eq!(
        get_locked_amount(ctx, "M"),
        MmNumber::from(0),
        "an amount of M is still reserved"
    );
    assert_eq!(
        get_locked_amount(ctx, "T"),
        MmNumber::from(0),
        "an amount of T is still reserved"
    );
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();
    assert!(
        !swap_ctx.swap_v2_msgs.lock().unwrap().contains_key(&uuid),
        "the inbox is still there"
    );
    assert!(
        swap_ctx.active_swaps_v2_snapshot().is_empty(),
        "the swap is still active"
    );
    // The stop of the renewal drops the lock on the executor; give it a moment.
    let mut free = false;
    for _ in 0..50 {
        if block_on(SwapLock::lock(ctx, uuid, 40.)).unwrap().is_some() {
            free = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(free, "the swap lock is still held");
}

/// A fresh maker run writes its record with every input of CRD ch.52 the status note after R5, item 2, subscribes to
/// the swap topic and leaves it again, and releases everything when its first state aborts (R5, R59).
#[test]
fn a_fresh_maker_run_writes_its_record_and_releases_everything() {
    let (ctx, mut rx) = node_with_network();
    let (m, t) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let uuid = Uuid::new_v4();
    block_on(start_maker_swap_v2(fresh_start(&ctx, uuid, &m, &t)));

    let storage = MakerSwapStorage::new(ctx.clone());
    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert_eq!((repr.maker_coin.as_str(), repr.taker_coin.as_str()), ("M", "T"));
    assert_eq!(repr.maker_volume, MmNumber::from("10"));
    assert_eq!(repr.taker_volume, MmNumber::from("20"));
    assert_eq!(repr.taker_premium, MmNumber::from(0));
    assert_eq!(repr.started_at, 1_800_000_000);
    assert_eq!(repr.lock_duration, 7800);
    assert_eq!(repr.secret_hash_algo, SecretHashAlgo::DHASH160);
    assert_eq!(repr.maker_secret.0, [9; 32]);
    assert_eq!(repr.conf_settings.taker_coin_confs, 2);
    assert_eq!(repr.swap_version, 2);
    assert_eq!(repr.taker_p2p_pub.0, counterparty().serialize().to_vec());
    assert!(repr.p2p_keypair.is_none(), "the node key is the message key");
    // CRD ch.52 §52.10A item 2.2: the estimate made before the taker's public key is known.
    let net_config = mm2_net_config::net_config_for(ctx.netid()).unwrap();
    let estimate = super::compute_dex_fee_v2_from_coin(net_config, &utxo(t.clone()), "M", &MmNumber::from("20"));
    assert!(
        estimate.total_spend_amount() > MmNumber::from(0),
        "the pair pays a dex fee"
    );
    assert_eq!(repr.dex_fee_amount, estimate.fee_amount());
    assert_eq!(repr.dex_fee_burn, estimate.burn_amount());
    // CRD ch.52 R12, R22: no daemon answers the maker coin, so its start-height read fails first.
    assert!(
        matches!(repr.events.as_slice(), [MakerSwapEvent::Aborted {
            reason: AbortReason::FailedToGetMakerCoinBlock(_)
        }]),
        "expected the one event Aborted with FailedToGetMakerCoinBlock, found {} events",
        repr.events.len()
    );
    assert!(
        !block_on(storage.get_unfinished()).unwrap().contains(&uuid),
        "not finished"
    );

    let topic = swap_v2_topic(&uuid);
    assert_eq!(topic_commands(&mut rx), vec![format!("+{topic}"), format!("-{topic}")]);
    assert_released(&ctx, uuid, &m, &t);
}

/// A fresh taker run writes its record, with the dex fee and burn the taker funding is built with, subscribes and
/// leaves again, and releases everything when its first state aborts (R5, R59).
#[test]
fn a_fresh_taker_run_writes_its_record_with_the_dex_fee_and_releases_everything() {
    let (ctx, mut rx) = node_with_network();
    let (m, t) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let uuid = Uuid::new_v4();
    block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));

    let storage = TakerSwapStorage::new(ctx.clone());
    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert_eq!((repr.maker_coin.as_str(), repr.taker_coin.as_str()), ("M", "T"));
    assert_eq!(repr.maker_volume, MmNumber::from("10"));
    assert_eq!(repr.taker_volume, MmNumber::from("20"));
    assert_eq!(repr.taker_premium, MmNumber::from(0));
    assert_eq!(repr.taker_secret.0, [9; 32]);
    assert_eq!(repr.swap_version, 2);
    assert_eq!(repr.maker_p2p_pub.0, counterparty().serialize().to_vec());
    let taker_coin = utxo(t.clone());
    let htlc_pub = taker_coin.try_derive_htlc_pubkey_v2_bytes(uuid.as_bytes()).unwrap();
    let net_config = mm2_net_config::net_config_for(ctx.netid()).unwrap();
    let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
        net_config,
        &taker_coin,
        "M",
        &MmNumber::from("20"),
        &htlc_pub,
    );
    assert!(
        dex_fee.total_spend_amount() > MmNumber::from(0),
        "the pair pays a dex fee"
    );
    assert_eq!(repr.dex_fee_amount, dex_fee.fee_amount());
    assert_eq!(repr.dex_fee_burn, dex_fee.burn_amount());
    // CRD ch.52 R12, R36: no daemon answers the maker coin, so its start-height read fails first.
    assert!(
        matches!(repr.events.as_slice(), [TakerSwapEvent::Aborted {
            reason: AbortReason::FailedToGetMakerCoinBlock(_)
        }]),
        "expected the one event Aborted with FailedToGetMakerCoinBlock, found {} events",
        repr.events.len()
    );
    assert!(
        !block_on(storage.get_unfinished()).unwrap().contains(&uuid),
        "not finished"
    );

    let topic = swap_v2_topic(&uuid);
    assert_eq!(topic_commands(&mut rx), vec![format!("+{topic}"), format!("-{topic}")]);
    assert_released(&ctx, uuid, &m, &t);
}

/// A run whose swap lock stays held after the one retry of CRD ch.52 R6 writes nothing, subscribes to nothing and
/// leaves no place held.
#[test]
fn a_fresh_run_whose_lock_stays_held_writes_nothing_and_releases_its_places() {
    use mocktopus::mocking::{MockResult, Mockable};
    super::swap_v2_common::v2_lock_retry_wait.mock_safe(|_| MockResult::Return(0.));
    for is_maker in [true, false] {
        let (ctx, mut rx) = node_with_network();
        let (m, t) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
        let uuid = Uuid::new_v4();
        let held = block_on(SwapLock::lock(&ctx, uuid, 40.)).unwrap();
        assert!(held.is_some());
        if is_maker {
            block_on(start_maker_swap_v2(fresh_start(&ctx, uuid, &m, &t)));
            assert!(
                block_on(MakerSwapStorage::new(ctx.clone()).get_repr(uuid)).is_err(),
                "a record was written"
            );
        } else {
            block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));
            assert!(
                block_on(TakerSwapStorage::new(ctx.clone()).get_repr(uuid)).is_err(),
                "a record was written"
            );
        }
        assert!(topic_commands(&mut rx).is_empty(), "a topic command was sent");
        assert_eq!((reserved(&m), reserved(&t)), (0, 0), "a place is still held");
        drop(held);
    }
}

/// A run ended by the stop of the node, before its first event is stored, still releases everything at once (CRD
/// ch.52 R59; the status note after R5, the code-quality finding).
#[test]
fn a_fresh_run_ended_by_the_stop_of_the_node_releases_everything() {
    for is_maker in [true, false] {
        let (ctx, mut rx) = node_with_network();
        let (m, t) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
        let uuid = Uuid::new_v4();
        ctx.stop().unwrap();
        if is_maker {
            block_on(start_maker_swap_v2(fresh_start(&ctx, uuid, &m, &t)));
        } else {
            block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));
        }
        let topic = swap_v2_topic(&uuid);
        assert_eq!(topic_commands(&mut rx), vec![format!("+{topic}"), format!("-{topic}")]);
        assert_eq!((reserved(&m), reserved(&t)), (0, 0), "a place is still held");
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        assert!(
            !swap_ctx.swap_v2_msgs.lock().unwrap().contains_key(&uuid),
            "the inbox is still there"
        );
        assert!(
            swap_ctx.active_swaps_v2_snapshot().is_empty(),
            "the swap is still active"
        );
    }
}
