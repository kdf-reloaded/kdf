//! The taker side of v1 taker watchers (CRD ch.09 §9.10B B2, B4, B10, B11, and the second status note of 2026-12-23
//! after B13): the payload, its signer, its copy after the payment and its record, the publication in the wait for the
//! spend, the look at a watcher's action at start-up, and the detection of a watcher's refund while the swap runs.
//!
//! The coins are scripted test coins whose transactions are UTXO transactions; no coin family opts in yet, so a test
//! makes the coins opt in and stands in for their template build. The P2P layer is a channel.

use super::taker_swap_tests::SAVED_WITH_TAKER_COIN_HTLC_PUB;
use super::*;
use crate::mm2::lp_network::{Libp2pPeerId, P2PContext};
use coins::utxo::UtxoTx;
use coins::{MarketCoinOps, SwapOps, TestCoin, TransactionErr};
use common::block_on;
use crypto::privkey::{key_pair_from_secret, key_pair_from_seed};
use crypto::secret_hash_algo::SecretHashAlgo;
use futures::channel::mpsc::Receiver;
use futures::TryFutureExt;
use mm2_core::mm_ctx::MmCtxBuilder;
use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;
use mocktopus::mocking::*;
use std::cell::RefCell;
use std::time::{Duration, Instant};

const SECRET: [u8; 32] = [0x5e; 32];
const MAKER_LOCK: u64 = 1_563_759_539;
/// Output 0 of the claim template: the taker's address on the maker coin.
const TAKER_ON_MAKER_COIN: &[u8] = &[0x76, 0xa9, 0x14, 0x01];
/// Output 0 of the refund template: the taker's address on the taker coin.
const TAKER_ON_TAKER_COIN: &[u8] = &[0x76, 0xa9, 0x14, 0x02];
const ANOTHER_ADDRESS: &[u8] = &[0x76, 0xa9, 0x14, 0x03];
/// The interval of the publication in the wait for the spend in these tests, in seconds.
const REPEAT_SECS: f64 = 0.3;

fn key(seed: &str) -> KeyPair { key_pair_from_seed(seed).unwrap() }
fn my_maker_coin_key() -> KeyPair { key("the taker's HTLC key on the maker coin") }
fn my_taker_coin_key() -> KeyPair { key("the taker's HTLC key on the taker coin") }
fn maker_maker_coin_key() -> KeyPair { key("the maker's HTLC key on the maker coin") }
fn maker_taker_coin_key() -> KeyPair { key("the maker's HTLC key on the taker coin") }

/// A UTXO transaction of the test: one input, and output 0 paying `script`. `marker` tells transactions apart.
fn tx(marker: u32, script: &[u8]) -> coins::TransactionEnum {
    UtxoTx {
        version: 1,
        inputs: vec![chain::TransactionInput::default()],
        outputs: vec![chain::TransactionOutput {
            value: 100_000,
            script_pubkey: script.to_vec().into(),
        }],
        lock_time: marker,
        ..Default::default()
    }
    .into()
}

fn fee_tx() -> coins::TransactionEnum { tx(1, ANOTHER_ADDRESS) }
fn maker_payment() -> coins::TransactionEnum { tx(2, ANOTHER_ADDRESS) }
fn taker_payment() -> coins::TransactionEnum { tx(3, ANOTHER_ADDRESS) }

/// The template the scripted coin builds from `payment`: it spends the payment to the taker's address.
fn template_of(template: WatcherTemplate, payment: &[u8]) -> coins::TransactionEnum {
    let marker = 1_000 + payment.iter().map(|byte| *byte as u32).sum::<u32>();
    match template {
        WatcherTemplate::Claim => tx(marker, TAKER_ON_MAKER_COIN),
        WatcherTemplate::Refund => tx(marker + 1, TAKER_ON_TAKER_COIN),
    }
}

/// One call of the scripted template build. It keeps the identifier of the payment and the public key of the HTLC key
/// it was given, never their bytes or the private key, and has no `Debug`, so that a failed assert prints neither.
#[derive(Clone, PartialEq)]
struct TemplateCall {
    coin: String,
    template: WatcherTemplate,
    payment_id: Vec<u8>,
    time_lock: u32,
    maker_pub: Vec<u8>,
    secret_hash: Vec<u8>,
    /// The public key of the HTLC private key the build was given.
    htlc_pub: Vec<u8>,
}

thread_local! {
    static TEMPLATE_CALLS: RefCell<Vec<TemplateCall>> = const { RefCell::new(Vec::new()) };
}

fn template_calls() -> Vec<TemplateCall> { TEMPLATE_CALLS.with(|calls| calls.borrow().clone()) }

/// The coins build their templates; the template `fails`, if any, fails as a fee not below the output value does.
fn script_templates(fails: Option<WatcherTemplate>) {
    script_templates_failing(move |template, _| fails == Some(template))
}

/// The coins build their templates; a call for which `fails(template, number of the call from 0)` holds fails as a fee
/// not below the output value does.
fn script_templates_failing(fails: impl Fn(WatcherTemplate, usize) -> bool + 'static) {
    watcher_template.mock_safe(
        move |coin, template, payment, time_lock, maker_pub, secret_hash, htlc_privkey| {
            let payment_id = match serialization::deserialize::<_, UtxoTx>(payment) {
                Ok(tx) => tx_hash(&tx.into()),
                Err(_) => panic!("not a payment of the test"),
            };
            let htlc_pub = match key_pair_from_secret(htlc_privkey) {
                Ok(pair) => pair.public_slice().to_vec(),
                Err(_) => panic!("not a private key of the test"),
            };
            let number = TEMPLATE_CALLS.with(|calls| {
                let mut calls = calls.borrow_mut();
                calls.push(TemplateCall {
                    coin: coin.ticker().to_owned(),
                    template,
                    payment_id,
                    time_lock,
                    maker_pub: maker_pub.to_vec(),
                    secret_hash: secret_hash.to_vec(),
                    htlc_pub,
                });
                calls.len() - 1
            });
            let built = if fails(template, number) {
                Err(TransactionErr::Plain(
                    "the fee of the template is not less than the payment's output value".to_owned(),
                ))
            } else {
                Ok(template_of(template, payment))
            };
            MockResult::Return(Box::new(futures01::future::result(built)))
        },
    );
}

/// Whether the coins opt in to watchers.
fn coins_opt_in(opt_in: bool) { watcher_coin_opts_in.mock_safe(move |_| MockResult::Return(opt_in)); }

/// The scripted coins read the transactions of the test.
fn read_transactions() {
    TestCoin::tx_enum_from_bytes.mock_safe(|_, bytes| {
        let read = serialization::deserialize::<_, UtxoTx>(bytes)
            .map(coins::TransactionEnum::from)
            .map_err(|_| "not a transaction of the test".to_owned());
        MockResult::Return(read)
    });
}

/// A taker swap at its payment step on a node whose `use_watchers` is `use_watchers`; its record is on disk. The
/// maker's two HTLC keys differ when `two_maker_keys` is set.
struct WatchedSwap {
    swap: TakerSwap,
    published: Receiver<AdexBehaviourCmd>,
    dbdir: std::path::PathBuf,
}

impl Drop for WatchedSwap {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dbdir); }
}

/// The node, the record of a swap whose last events are `events` after `MakerPaymentValidatedAndConfirmed`, and the
/// swap loaded from it with the keys and transactions of the test.
fn watched_swap_with(use_watchers: bool, two_maker_keys: bool, events: Vec<TakerSwapEvent>) -> WatchedSwap {
    let dbdir = std::env::temp_dir().join(format!("kdf-taker-watcher-{}", Uuid::new_v4()));
    let ctx = MmCtxBuilder::default()
        .with_conf(serde_json::json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy(), "use_watchers": use_watchers }))
        .with_secp256k1_key_pair(key("the node of the taker of the watcher tests"))
        .into_mm_arc();
    std::fs::create_dir_all(super::super::my_swaps_dir(&ctx)).unwrap();
    let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
    // The payment failure and `Finished` go; the fee and the maker payment are those of the test.
    saved.events.truncate(saved.events.len() - 2);
    // Each test has a swap of its own: the recorded lines are told apart by the swap id.
    saved.uuid = Uuid::new_v4();
    for saved_event in saved.events.iter_mut() {
        match &mut saved_event.event {
            TakerSwapEvent::TakerFeeSent(fee) => *fee = identifier(&fee_tx()),
            TakerSwapEvent::MakerPaymentReceived(payment) => *payment = identifier(&maker_payment()),
            TakerSwapEvent::Negotiated(data) => {
                data.maker_payment_locktime = MAKER_LOCK;
                data.maker_pubkey = maker_maker_coin_key().public_slice().into();
                data.maker_coin_htlc_pubkey = Some(maker_maker_coin_key().public_slice().into());
                let maker_taker_coin = if two_maker_keys {
                    maker_taker_coin_key()
                } else {
                    maker_maker_coin_key()
                };
                data.taker_coin_htlc_pubkey = Some(maker_taker_coin.public_slice().into());
                data.secret_hash = SecretHashAlgo::DHASH160.hash_secret(&SECRET).into();
            },
            _ => (),
        }
    }
    saved
        .events
        .extend(events.into_iter().map(|event| TakerSavedEvent { timestamp: 1, event }));
    let saved = crate::mm2::lp_swap::recorded_by_taker(saved, &ctx);
    let on_disk: TakerSavedSwap = json::from_value(json::to_value(&saved).unwrap()).unwrap();
    block_on(SavedSwap::Taker(on_disk).save_to_db(&ctx)).unwrap();
    <TestCoin as coins::MmCoin>::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    let (swap, _) = TakerSwap::load_from_saved(
        ctx.clone(),
        MmCoinEnum::Test(TestCoin::new("MAKER")),
        MmCoinEnum::Test(TestCoin::new("TAKER")),
        saved,
    )
    .unwrap();
    {
        let mut w = swap.w();
        w.my_maker_coin_htlc_keypair = my_maker_coin_key();
        w.my_maker_coin_htlc_pub = H264::from(&**my_maker_coin_key().public());
        w.my_taker_coin_htlc_keypair = my_taker_coin_key();
        w.my_taker_coin_htlc_pub = H264::from(&**my_taker_coin_key().public());
    }
    let (sender, published) = futures::channel::mpsc::channel(1000);
    P2PContext::new(sender).store_to_mm_arc(&ctx);
    WatchedSwap { swap, published, dbdir }
}

fn watched_swap(use_watchers: bool, two_maker_keys: bool) -> WatchedSwap {
    watched_swap_with(use_watchers, two_maker_keys, Vec::new())
}

/// One watcher payload published on the P2P layer. It holds templates and keys and has no `Debug`.
struct Published {
    topic: String,
    data: TakerSwapWatcherData,
    /// The MessagePack bytes of the message inside the envelope.
    payload_bytes: Vec<u8>,
    publisher: Vec<u8>,
    from: Option<mm2_p2p::PeerId>,
}

/// The watcher payloads published since the last call, decoded with the watcher's decoder.
fn drain(published: &mut Receiver<AdexBehaviourCmd>) -> Vec<Published> {
    let mut payloads = Vec::new();
    while let Ok(cmd) = published.try_recv() {
        let (topics, msg, from) = match cmd {
            AdexBehaviourCmd::PublishMsg { topics, msg, .. } => (topics, msg, None),
            AdexBehaviourCmd::PublishMsgFrom { topics, msg, from, .. } => (topics, msg, Some(from)),
            _ => continue,
        };
        if !topics[0].starts_with(super::super::WATCHER_PREFIX) {
            continue;
        }
        let (SwapWatcherMsg::TakerSwapWatcherMsg(data), _, publisher) =
            mm2_p2p::decode_signed::<SwapWatcherMsg>(&msg).expect("the watcher decodes the envelope");
        let payload_bytes = mm2_p2p::encode_message(&SwapWatcherMsg::TakerSwapWatcherMsg(data.clone())).unwrap();
        payloads.push(Published {
            topic: topics[0].clone(),
            data,
            payload_bytes,
            publisher: publisher.to_bytes().to_vec(),
            from,
        });
    }
    payloads
}

/// The payment step finds the taker payment of the test on the chain (the already-sent question).
fn payment_found_on_chain() {
    TestCoin::check_if_my_payment_sent
        .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(Some(taker_payment())))));
}

/// The waits of the already-sent question in these tests.
const PACING: ResumedPaymentPacing = ResumedPaymentPacing {
    fast_interval_secs: 0.01,
    fast_attempts: 3,
    fast_window_secs: 600.,
    slow_interval_secs: 0.01,
};

fn recorded_data(events: &[TakerSwapEvent]) -> Option<WatcherMessageData> {
    events.iter().find_map(|event| match event {
        TakerSwapEvent::WatcherMessageSent(data) => data.clone(),
        _ => None,
    })
}

fn tx_hash(tx: &coins::TransactionEnum) -> Vec<u8> { tx.tx_hash().0 }

/// Whether `events` are `TakerPaymentSent` of the test's payment alone.
fn only_the_payment(events: &[TakerSwapEvent]) -> bool {
    events == [TakerSwapEvent::TakerPaymentSent(identifier(&taker_payment()))]
}

// ── The payload, its signer and its record (B2, B11, items 6.1, 18.1, 20.1) ─────────────────────────────────────

/// The payment step publishes the payload of its payment once and records `WatcherMessageSent` with both templates
/// right after `TakerPaymentSent`. The payload's MessagePack bytes are the 16 positions of item 20.1 in order and
/// position 17, the maker's taker-coin key; the identifiers are 32 bytes.
#[test]
fn the_payment_step_publishes_its_payload_and_records_the_templates() {
    let mut watched = watched_swap(true, true);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    let (next, events) = block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    assert!(matches!(next, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
    let claim = template_of(WatcherTemplate::Claim, &maker_payment().tx_hex()).tx_hex();
    let refund = template_of(WatcherTemplate::Refund, &taker_payment().tx_hex()).tx_hex();
    assert!(
        events
            == vec![
                TakerSwapEvent::TakerPaymentSent(identifier(&taker_payment())),
                TakerSwapEvent::WatcherMessageSent(Some(WatcherMessageData {
                    claim: Some(claim.clone()),
                    refund: Some(refund.clone()),
                })),
            ],
        "the payment, then the templates"
    );
    let published = drain(&mut watched.published);
    assert_eq!(published.len(), 1, "published once");
    let data = &published[0].data;
    assert_eq!(published[0].topic, watcher_topic("TAKER"));
    let r = watched.swap.r();
    let expected = TakerSwapWatcherData {
        uuid: watched.swap.uuid,
        secret_hash: SecretHashAlgo::DHASH160.hash_secret(&SECRET),
        maker_payment_spend_preimage: claim,
        taker_payment_refund_preimage: refund,
        swap_started_at: r.data.started_at,
        lock_duration: r.data.lock_duration,
        taker_coin: "TAKER".to_owned(),
        taker_fee_hash: tx_hash(&fee_tx()),
        taker_payment_hash: tx_hash(&taker_payment()),
        taker_coin_start_block: r.data.taker_coin_start_block,
        taker_payment_confirmations: r.data.taker_payment_confirmations,
        taker_payment_requires_nota: r.data.taker_payment_requires_nota,
        maker_coin: "MAKER".to_owned(),
        maker_pub: maker_maker_coin_key().public_slice().to_vec(),
        maker_payment_hash: tx_hash(&maker_payment()),
        maker_coin_start_block: r.data.maker_coin_start_block,
        maker_taker_coin_pub: Some(maker_taker_coin_key().public_slice().to_vec()),
    };
    // The MessagePack bytes: a map of one entry (the variant 0), then the array of 17 positions.
    fn one<T: serde::Serialize>(value: &T) -> Vec<u8> { mm2_p2p::encode_message(value).unwrap() }
    let mut bytes = vec![0x81, 0x00, 0xdc, 0x00, 17];
    for position in [
        one(&expected.uuid),
        one(&expected.secret_hash),
        one(&expected.maker_payment_spend_preimage),
        one(&expected.taker_payment_refund_preimage),
        one(&expected.swap_started_at),
        one(&expected.lock_duration),
        one(&expected.taker_coin),
        one(&expected.taker_fee_hash),
        one(&expected.taker_payment_hash),
        one(&expected.taker_coin_start_block),
        one(&expected.taker_payment_confirmations),
        one(&expected.taker_payment_requires_nota),
        one(&expected.maker_coin),
        one(&expected.maker_pub),
        one(&expected.maker_payment_hash),
        one(&expected.maker_coin_start_block),
        one(&maker_taker_coin_key().public_slice().to_vec()),
    ] {
        bytes.extend_from_slice(&position);
    }
    assert!(published[0].payload_bytes == bytes, "the positions of the payload");
    assert_eq!(
        (
            data.taker_fee_hash.len(),
            data.taker_payment_hash.len(),
            data.maker_payment_hash.len()
        ),
        (32, 32, 32)
    );
    assert_eq!(data.uuid, expected.uuid);
    assert!(
        data.maker_taker_coin_pub == expected.maker_taker_coin_pub,
        "position 17 is the maker's taker-coin key"
    );
}

/// A swap without a fee publishes with an empty fee field (CRD ch.09 R10a; ch.51 R14).
#[test]
fn a_swap_without_a_fee_publishes_an_empty_fee_field() {
    let mut watched = watched_swap(true, false);
    watched.swap.w().taker_fee = Some(TransactionIdentifier::empty());
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    let (_, events) = block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    assert!(recorded_data(&events).is_some());
    let published = drain(&mut watched.published);
    assert_eq!(published.len(), 1);
    assert!(published[0].data.taker_fee_hash.is_empty());
}

/// The envelope is signed with the taker's taker-coin HTLC key and sent from the peer of that key; the watcher's
/// decoder reads that key as the publisher, and the payload carries a fee field of the 32 bytes the watcher's
/// admission checks first (CRD ch.09 §9.10B B6). The swap's own messages keep their signer.
#[test]
fn the_payload_is_signed_with_the_taker_coin_htlc_key() {
    let mut watched = watched_swap(true, false);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    let published = drain(&mut watched.published);
    assert_eq!(published.len(), 1);
    assert!(
        published[0].publisher == my_taker_coin_key().public_slice().to_vec(),
        "the publisher is the taker-coin HTLC key"
    );
    assert!(
        published[0].from == Some(my_taker_coin_key().libp2p_peer_id()),
        "sent from the peer of the taker-coin HTLC key"
    );
    assert!(
        published[0].publisher != watched.swap.node_key_pair.public_slice().to_vec(),
        "not the node key"
    );
    assert_eq!(published[0].data.taker_fee_hash.len(), 32);
}

/// The templates are asked of the right coins with the right locks and keys: the claim of the maker coin with the
/// maker lock, the maker's maker-coin key and the taker's maker-coin key; the refund of the taker coin with the taker
/// lock, the maker's taker-coin key and the taker's taker-coin key.
#[test]
fn the_templates_are_asked_of_the_right_coins_with_the_right_locks_and_keys() {
    let watched = watched_swap(true, true);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    let secret_hash = SecretHashAlgo::DHASH160.hash_secret(&SECRET);
    let expected = vec![
        TemplateCall {
            coin: "MAKER".to_owned(),
            template: WatcherTemplate::Claim,
            payment_id: tx_hash(&maker_payment()),
            time_lock: MAKER_LOCK as u32,
            maker_pub: maker_maker_coin_key().public_slice().to_vec(),
            secret_hash: secret_hash.clone(),
            htlc_pub: my_maker_coin_key().public_slice().to_vec(),
        },
        TemplateCall {
            coin: "TAKER".to_owned(),
            template: WatcherTemplate::Refund,
            payment_id: tx_hash(&taker_payment()),
            time_lock: watched.swap.r().data.taker_payment_lock as u32,
            maker_pub: maker_taker_coin_key().public_slice().to_vec(),
            secret_hash,
            htlc_pub: my_taker_coin_key().public_slice().to_vec(),
        },
    ];
    assert!(
        template_calls() == expected,
        "the claim of the maker coin, then the refund of the taker coin, each with its lock and keys"
    );
}

/// `use_watchers` off: no template is built, nothing is published, and no event is recorded.
#[test]
fn use_watchers_off_builds_publishes_and_records_nothing() {
    let mut watched = watched_swap(false, false);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    let (_, events) = block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    assert!(only_the_payment(&events), "only the payment");
    assert!(template_calls().is_empty());
    assert!(drain(&mut watched.published).is_empty());
}

/// A coin that does not opt in: the same.
#[test]
fn a_coin_that_does_not_opt_in_builds_publishes_and_records_nothing() {
    let mut watched = watched_swap(true, false);
    watcher_coin_opts_in.mock_safe(|coin| MockResult::Return(coin.ticker() == "MAKER"));
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    let (_, events) = block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    assert!(only_the_payment(&events), "only the payment");
    assert!(template_calls().is_empty());
    assert!(drain(&mut watched.published).is_empty());
}

/// A template that fails: nothing is published, no event is recorded, and one WARN line names the coin.
#[test]
fn a_template_that_fails_publishes_and_records_nothing() {
    for failing in [WatcherTemplate::Claim, WatcherTemplate::Refund] {
        let mut watched = watched_swap(true, false);
        coins_opt_in(true);
        script_templates(Some(failing));
        read_transactions();
        payment_found_on_chain();

        let (_, events) = block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

        assert!(only_the_payment(&events), "only the payment");
        assert!(drain(&mut watched.published).is_empty());
        let lines = watcher_lines_naming(&watched.swap.uuid);
        assert_eq!(lines.len(), 1, "one line per run");
        assert_eq!(lines[0].0, Level::Warn);
        let coin = if failing == WatcherTemplate::Claim {
            "MAKER"
        } else {
            "TAKER"
        };
        assert!(lines[0].1.contains(coin), "the line names the coin");
    }
}

/// A failed build is not kept: the build of the copy before the broadcast fails, the copy after the broadcast builds
/// again and succeeds. Its payload is published, the event is recorded with its templates, and the WARN line is logged
/// once.
#[test]
fn a_failed_build_is_tried_again_at_the_next_copy() {
    let mut watched = watched_swap(true, false);
    coins_opt_in(true);
    // The first call, the claim of the copy before the broadcast, fails; the builds after it succeed.
    script_templates_failing(|_, number| number == 0);
    read_transactions();
    payment_found_on_chain();

    let copy = watched
        .swap
        .watcher_copy_before_broadcast()
        .expect("the swap publishes a payload");
    block_on((copy.publish)(taker_payment().tx_hex()));
    assert!(
        drain(&mut watched.published).is_empty(),
        "the failed build publishes nothing"
    );

    let (_, events) = block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    let published = drain(&mut watched.published);
    assert_eq!(published.len(), 1, "the second copy is published");
    assert_eq!(published[0].data.taker_payment_hash, tx_hash(&taker_payment()));
    let recorded = recorded_data(&events).expect("the event is recorded with data");
    assert!(
        Some(published[0].data.maker_payment_spend_preimage.clone()) == recorded.claim
            && Some(published[0].data.taker_payment_refund_preimage.clone()) == recorded.refund,
        "the published payload carries the recorded templates"
    );
    assert_eq!(template_calls().len(), 3, "the claim that failed, then both templates");
    let lines = watcher_lines_naming(&watched.swap.uuid);
    assert_eq!(lines.len(), 1, "one line per run");
    assert_eq!(lines[0].0, Level::Warn);
}

/// The identifiers of the payload are those the coin gives its transactions, the displayed transaction id of a UTXO
/// coin (CRD ch.09 R6b).
#[test]
fn the_identifiers_are_the_coins_transaction_ids() {
    let mut watched = watched_swap(true, false);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    payment_found_on_chain();

    block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

    let data = drain(&mut watched.published).remove(0).data;
    let coins::TransactionEnum::UtxoTx(payment) = taker_payment() else {
        panic!("a UTXO transaction")
    };
    // The displayed id: the double SHA-256 of the transaction, in reversed byte order.
    assert_eq!(data.taker_payment_hash, payment.hash().reversed().to_vec());
}

/// The HD note: one INFO line per run when the maker's two keys differ, also when the payload is published several
/// times; none when they are equal. The taker publishes in both cases.
#[test]
fn the_hd_line_is_logged_once_per_run_when_the_maker_keys_differ() {
    for two_maker_keys in [true, false] {
        let mut watched = watched_swap(true, two_maker_keys);
        coins_opt_in(true);
        script_templates(None);
        read_transactions();
        payment_found_on_chain();

        block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();
        block_on(watched.swap.send_taker_payment_paced(PACING)).unwrap();

        assert_eq!(drain(&mut watched.published).len(), 2, "published both times");
        let lines = watcher_lines_naming(&watched.swap.uuid);
        if two_maker_keys {
            assert_eq!(lines.len(), 1, "one line per run");
            assert_eq!(lines[0].0, Level::Info);
            assert!(lines[0].1.contains("only watchers that read the maker's TAKER key"));
        } else {
            assert!(lines.is_empty());
        }
    }
}

// ── The publication in the wait for the spend (B10, D1, D2) ──────────────────────────────────────────────────

/// The recorded `WatcherMessageSent` with both templates of the test.
fn recorded_templates() -> WatcherMessageData {
    WatcherMessageData {
        claim: Some(template_of(WatcherTemplate::Claim, &maker_payment().tx_hex()).tx_hex()),
        refund: Some(template_of(WatcherTemplate::Refund, &taker_payment().tx_hex()).tx_hex()),
    }
}

/// A swap whose record holds its payment and `recorded`, as the kick-start resumes it in the wait for the spend.
fn swap_in_spend_wait(recorded: Option<Option<WatcherMessageData>>, lock_in_secs: i64) -> WatchedSwap {
    let mut events = vec![TakerSwapEvent::TakerPaymentSent(identifier(&taker_payment()))];
    if let Some(data) = recorded {
        events.push(TakerSwapEvent::WatcherMessageSent(data));
    }
    let watched = watched_swap_with(true, false, events);
    {
        let mut w = watched.swap.w();
        w.data.taker_payment_lock = (now_ms() / 1000).saturating_add_signed(lock_in_secs);
    }
    watched
}

/// Times of the publications in a run of the wait for the spend, from its start.
#[derive(Default)]
struct Timeline {
    /// How many payloads were published when the search for the spend started.
    at_search_start: Option<usize>,
    times: Vec<f64>,
}

thread_local! {
    static RECEIVER: RefCell<Option<std::sync::Arc<std::sync::Mutex<Receiver<AdexBehaviourCmd>>>>> =
        const { RefCell::new(None) };
}

/// How the wait for the spend ended.
type SpendWaitEnd = Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String>;

/// The wait for the spend of `watched`, whose search finds the maker's spend once `publications` payloads were
/// published (or at once, with `None`); its result and the timeline of the publications.
fn run_spend_wait(
    watched: &mut WatchedSwap,
    publications: Option<usize>,
    search_fails: bool,
) -> (SpendWaitEnd, std::sync::Arc<std::sync::Mutex<Timeline>>) {
    let (sender, published) = futures::channel::mpsc::channel(1000);
    P2PContext::new(sender).store_to_mm_arc(&watched.swap.ctx);
    let receiver = std::sync::Arc::new(std::sync::Mutex::new(published));
    RECEIVER.with(|cell| *cell.borrow_mut() = Some(receiver));
    let timeline = std::sync::Arc::new(std::sync::Mutex::new(Timeline::default()));
    let start = Instant::now();
    let seen = timeline.clone();
    TestCoin::wait_for_confirmations
        .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::empty::<(), String>())));
    TestCoin::wait_for_tx_spend.mock_safe(move |_, _, _, _, _| {
        let receiver = RECEIVER.with(|cell| cell.borrow().clone()).unwrap();
        let seen = seen.clone();
        let count_now = move |receiver: &std::sync::Mutex<Receiver<AdexBehaviourCmd>>,
                              seen: &std::sync::Mutex<Timeline>| {
            let new = drain(&mut receiver.lock().unwrap()).len();
            let mut seen = seen.lock().unwrap();
            for _ in 0..new {
                seen.times.push(start.elapsed().as_secs_f64());
            }
            seen.times.len()
        };
        let at_start = count_now(&receiver, &seen);
        seen.lock().unwrap().at_search_start.get_or_insert(at_start);
        let search = async move {
            if search_fails {
                return Err(TransactionErr::Plain(
                    "Waited too long for the payment to be spent".to_owned(),
                ));
            }
            if let Some(wanted) = publications {
                while count_now(&receiver, &seen) < wanted {
                    Timer::sleep(0.01).await;
                }
            }
            Ok(tx(9, ANOTHER_ADDRESS))
        };
        MockResult::Return(Box::new(search.boxed().compat()))
    });
    TestCoin::extract_secret_from_spend
        .mock_safe(|_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(SECRET.to_vec())))));
    let ended = block_on(watched.swap.wait_for_taker_payment_spend_repeating(0.01, REPEAT_SECS));
    (ended, timeline)
}

/// The publications after the end of the wait, during three intervals.
fn published_after_the_end() -> usize {
    std::thread::sleep(Duration::from_secs_f64(REPEAT_SECS * 3.));
    let receiver = RECEIVER.with(|cell| cell.borrow().clone()).unwrap();
    let count = drain(&mut receiver.lock().unwrap()).len();
    count
}

/// A fresh wait publishes first after one interval and then at every interval, from the recorded templates and
/// identifiers (the template methods are not called); the publication ends at the found spend.
#[test]
fn a_fresh_spend_wait_publishes_after_one_interval_and_then_every_interval() {
    let mut watched = swap_in_spend_wait(Some(Some(recorded_templates())), 3600);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();

    let (ended, timeline) = run_spend_wait(&mut watched, Some(3), false);

    assert!(
        matches!(ended, Ok((Some(TakerSwapCommand::SpendMakerPayment), _))),
        "the claim follows"
    );
    let timeline = timeline.lock().unwrap();
    assert_eq!(
        timeline.at_search_start,
        Some(0),
        "nothing at the start of a fresh wait"
    );
    assert!(timeline.times.len() >= 3);
    assert!(timeline.times[0] >= REPEAT_SECS * 0.9, "first after one interval");
    for pair in timeline.times.windows(2) {
        assert!(pair[1] - pair[0] >= REPEAT_SECS * 0.8, "one interval apart");
    }
    assert_eq!(published_after_the_end(), 0, "the publication ends with the wait");
    assert!(template_calls().is_empty(), "nothing is built");
}

/// A wait the swap resumed in publishes at once, then at every interval; what it publishes is the recorded data.
#[test]
fn a_resumed_spend_wait_publishes_at_once_from_the_recorded_data() {
    let mut watched = swap_in_spend_wait(Some(Some(recorded_templates())), 3600);
    watched
        .swap
        .note_kick_start_command(&TakerSwapCommand::WaitForTakerPaymentSpend);
    coins_opt_in(true);
    script_templates(None);
    read_transactions();
    let (sender, mut published) = futures::channel::mpsc::channel(1000);
    P2PContext::new(sender).store_to_mm_arc(&watched.swap.ctx);
    let handle = watched.swap.publish_recorded_watcher_payload(REPEAT_SECS);
    let first = drain(&mut published);
    drop(handle);
    assert_eq!(first.len(), 1, "published at once");
    let recorded = recorded_templates();
    assert!(
        Some(first[0].data.maker_payment_spend_preimage.clone()) == recorded.claim,
        "the recorded claim template"
    );
    assert!(
        Some(first[0].data.taker_payment_refund_preimage.clone()) == recorded.refund,
        "the recorded refund template"
    );
    assert_eq!(first[0].data.taker_payment_hash, tx_hash(&taker_payment()));
    assert_eq!(first[0].data.taker_fee_hash, tx_hash(&fee_tx()));
    assert_eq!(first[0].data.maker_payment_hash, tx_hash(&maker_payment()));
    assert!(template_calls().is_empty(), "the template methods are not called again");

    let (ended, timeline) = run_spend_wait(&mut watched, Some(3), false);

    assert!(ended.is_ok(), "the wait ends well");
    let timeline = timeline.lock().unwrap();
    assert_eq!(timeline.at_search_start, Some(1), "published before the search starts");
    for pair in timeline.times.windows(2) {
        assert!(pair[1] - pair[0] >= REPEAT_SECS * 0.8, "one interval apart");
    }
    assert_eq!(published_after_the_end(), 0);
}

/// The publication ends at the lock-time exit to the refund chain, and nothing is published after it.
#[test]
fn the_publication_ends_at_the_lock_time_exit() {
    let mut watched = swap_in_spend_wait(Some(Some(recorded_templates())), -1);
    watched
        .swap
        .note_kick_start_command(&TakerSwapCommand::WaitForTakerPaymentSpend);
    coins_opt_in(true);
    read_transactions();

    let (ended, timeline) = run_spend_wait(&mut watched, None, true);

    assert!(
        matches!(ended, Ok((Some(TakerSwapCommand::RefundTakerPayment), _))),
        "the refund chain follows"
    );
    assert_eq!(timeline.lock().unwrap().at_search_start, Some(1));
    assert_eq!(published_after_the_end(), 0, "nothing in the refund stages");
}

/// An older record: the event without data, a `null` slot, or no event. The swap resumes and nothing is published.
#[test]
fn an_older_record_resumes_and_publishes_nothing() {
    for recorded in [
        Some(None),
        Some(Some(WatcherMessageData {
            claim: recorded_templates().claim,
            refund: None,
        })),
        Some(Some(WatcherMessageData {
            claim: None,
            refund: recorded_templates().refund,
        })),
        None,
    ] {
        let mut watched = swap_in_spend_wait(recorded, 3600);
        watched
            .swap
            .note_kick_start_command(&TakerSwapCommand::WaitForTakerPaymentSpend);
        coins_opt_in(true);
        read_transactions();

        let (ended, timeline) = run_spend_wait(&mut watched, None, false);

        assert!(
            matches!(ended, Ok((Some(TakerSwapCommand::SpendMakerPayment), _))),
            "the claim follows"
        );
        assert_eq!(timeline.lock().unwrap().at_search_start, Some(0));
        assert_eq!(published_after_the_end(), 0);
    }
}

/// `use_watchers` off: the recorded templates are not published.
#[test]
fn use_watchers_off_publishes_nothing_in_the_spend_wait() {
    let mut events = vec![TakerSwapEvent::TakerPaymentSent(identifier(&taker_payment()))];
    events.push(TakerSwapEvent::WatcherMessageSent(Some(recorded_templates())));
    let watched = watched_swap_with(false, false, events);
    watched
        .swap
        .note_kick_start_command(&TakerSwapCommand::WaitForTakerPaymentSpend);
    coins_opt_in(true);
    let (sender, mut published) = futures::channel::mpsc::channel(1000);
    P2PContext::new(sender).store_to_mm_arc(&watched.swap.ctx);
    assert!(watched.swap.publish_recorded_watcher_payload(REPEAT_SECS).is_none());
    assert!(drain(&mut published).is_empty());
}

// ── The look at start-up (item 7.2, D9 (b), B11) ─────────────────────────────────────────────────────────────

type Found = Result<Option<FoundSwapTxSpend>, String>;

/// A copy of `found`.
fn same(found: &Found) -> Found {
    match found {
        Ok(Some(FoundSwapTxSpend::Spent(tx))) => Ok(Some(FoundSwapTxSpend::Spent(tx.clone()))),
        Ok(Some(FoundSwapTxSpend::Refunded(tx))) => Ok(Some(FoundSwapTxSpend::Refunded(tx.clone()))),
        Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)) => Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)),
        Ok(None) => Ok(None),
        Err(e) => Err(e.clone()),
    }
}

/// What the coin's search of the taker payment finds at start-up.
fn taker_payment_search_finds(found: Found) {
    TestCoin::search_for_swap_tx_spend_my
        .mock_safe(move |_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(same(&found)))));
}

/// What the coin's search of the maker payment finds at start-up.
fn maker_payment_search_finds(found: Found) {
    TestCoin::search_for_swap_tx_spend_other
        .mock_safe(move |_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(same(&found)))));
}

/// The secret the coin reads from a claim: the swap's secret, or another value.
fn claims_carry(secret: [u8; 32]) {
    TestCoin::extract_secret_from_spend
        .mock_safe(move |_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(secret.to_vec())))));
}

/// A swap whose record holds its payment, the recorded templates and `after`, loaded as the kick-start loads it; the
/// coins opt in and read the transactions of the test.
fn swap_at_start(after: Vec<TakerSwapEvent>) -> (WatchedSwap, TakerSwapCommand) {
    let mut events = vec![
        TakerSwapEvent::TakerPaymentSent(identifier(&taker_payment())),
        TakerSwapEvent::WatcherMessageSent(Some(recorded_templates())),
    ];
    events.extend(after);
    let watched = watched_swap_with(true, false, events);
    let record = block_on(SavedSwap::load_my_swap_from_db(&watched.swap.ctx, watched.swap.uuid))
        .unwrap()
        .unwrap();
    let SavedSwap::Taker(record) = record else {
        panic!("a taker record")
    };
    let command = record.events.last().unwrap().get_command().unwrap();
    coins_opt_in(true);
    read_transactions();
    claims_carry(SECRET);
    (watched, command)
}

fn look(watched: &WatchedSwap, command: TakerSwapCommand) -> (TakerSwapCommand, Vec<TakerSwapEvent>) {
    block_on(watched.swap.look_for_watcher_action(command, 5.))
}

fn claim_of_taker_payment() -> coins::TransactionEnum { tx(20, ANOTHER_ADDRESS) }
fn watchers_claim() -> coins::TransactionEnum { tx(21, TAKER_ON_MAKER_COIN) }
fn watchers_refund() -> coins::TransactionEnum { tx(22, TAKER_ON_TAKER_COIN) }

fn spent_event() -> TakerSwapEvent {
    TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
        transaction: identifier(&claim_of_taker_payment()),
        secret: H256Json::from(SECRET.as_slice()),
    })
}

fn the_only_line(watched: &WatchedSwap) -> (Level, String) {
    let lines = watcher_lines_naming(&watched.swap.uuid);
    assert_eq!(lines.len(), 1, "one line");
    lines[0].clone()
}

/// Spend wait: a claim of the taker payment, then a claim of the maker payment that pays the taker as the recorded
/// claim template does: `TakerPaymentSpent` and `MakerPaymentSpentByWatcher`, resumed at the claim confirmation.
#[test]
fn spend_wait_claim_and_watchers_claim_of_the_maker_payment() {
    let (watched, command) = swap_at_start(Vec::new());
    assert!(matches!(command, TakerSwapCommand::WaitForTakerPaymentSpend));
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(watchers_claim()))));

    let (next, events) = look(&watched, command);

    assert!(
        matches!(next, TakerSwapCommand::ConfirmMakerPaymentSpend),
        "the claim confirmation follows"
    );
    assert!(
        events
            == vec![
                spent_event(),
                TakerSwapEvent::MakerPaymentSpentByWatcher(identifier(&watchers_claim())),
            ],
        "the claim of the taker payment, then the watcher's claim"
    );
}

/// Spend wait: a claim of the taker payment and a maker payment not claimed: `TakerPaymentSpent`, resumed at the
/// claim.
#[test]
fn spend_wait_claim_and_maker_payment_not_claimed() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Ok(None));

    let (next, events) = look(&watched, command);

    assert!(matches!(next, TakerSwapCommand::SpendMakerPayment), "the claim follows");
    assert!(events == vec![spent_event()], "the claim of the taker payment");
}

/// Spend wait: a refund of the taker payment that pays the taker as the recorded refund template does:
/// `TakerPaymentRefundedByWatcher`, resumed at the finish.
#[test]
fn spend_wait_watchers_refund() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(watchers_refund()))));

    let (next, events) = look(&watched, command);

    assert!(matches!(next, TakerSwapCommand::Finish), "the finish follows");
    assert!(
        events
            == vec![TakerSwapEvent::TakerPaymentRefundedByWatcher(identifier(
                &watchers_refund()
            ))],
        "the watcher's refund"
    );
}

/// Spend wait: nothing found: resumed as recorded, no line.
#[test]
fn spend_wait_nothing_found_resumes_as_recorded() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(None));

    let (next, events) = look(&watched, command);

    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert!(watcher_lines_naming(&watched.swap.uuid).is_empty());
}

/// The saving order: a claim of the taker payment followed by a refunded maker payment saves nothing; one WARN line,
/// resumed at the spend wait as recorded.
#[test]
fn spend_wait_claim_then_refunded_maker_payment_saves_nothing() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(tx(23, ANOTHER_ADDRESS)))));

    let (next, events) = look(&watched, command);

    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty(), "nothing is saved");
    assert_eq!(the_only_line(&watched).0, Level::Warn);
}

/// The saving order: a claim whose secret does not match the swap's hash saves nothing; one WARN line.
#[test]
fn spend_wait_claim_with_another_secret_saves_nothing() {
    let (watched, command) = swap_at_start(Vec::new());
    claims_carry([0x44; 32]);
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(watchers_claim()))));

    let (next, events) = look(&watched, command);

    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Warn);
}

/// An output 0 that differs from the recorded template's output 0 is a fail case: for a refund of the taker payment,
/// and for a claim of the maker payment (where the claim of the taker payment found before is not saved either).
#[test]
fn an_output_0_that_differs_from_the_template_is_a_fail_case() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(tx(24, ANOTHER_ADDRESS)))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Warn);

    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(tx(25, ANOTHER_ADDRESS)))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Warn);
}

/// A failed read resumes as recorded with one DEBUG line, at each read of the look.
#[test]
fn a_failed_read_resumes_as_recorded() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Err("the server did not answer".to_owned()));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Debug);

    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Err("the server did not answer".to_owned()));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty(), "the claim of the taker payment is not saved");
    assert_eq!(the_only_line(&watched).0, Level::Debug);
}

/// A read that does not finish within its bound resumes as recorded.
#[test]
fn a_read_that_does_not_finish_resumes_as_recorded() {
    let (watched, command) = swap_at_start(Vec::new());
    TestCoin::search_for_swap_tx_spend_my
        .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::pending())));
    let started = Instant::now();
    let (next, events) = block_on(watched.swap.look_for_watcher_action(command, 0.2));
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Debug);
}

/// The look's lines hold no bytes of the payments it searches: a coin's search error text that carries the taker
/// payment or the maker payment is logged with a placeholder in their place.
#[test]
fn the_looks_lines_carry_no_payment_bytes() {
    let (watched, command) = swap_at_start(Vec::new());
    let taker_hex = hex::encode(taker_payment().tx_hex());
    taker_payment_search_finds(Err(format!("the server refused {taker_hex}")));
    look(&watched, command);
    let (level, line) = the_only_line(&watched);
    assert_eq!(level, Level::Debug);
    assert!(
        !line.contains(&taker_hex) && line.contains("<taker payment transaction>"),
        "the taker payment is replaced"
    );

    let (watched, command) = swap_at_start(vec![spent_event()]);
    let maker_hex = hex::encode(maker_payment().tx_hex());
    maker_payment_search_finds(Err(format!("the server refused {maker_hex}")));
    look(&watched, command);
    let (level, line) = the_only_line(&watched);
    assert_eq!(level, Level::Debug);
    assert!(
        !line.contains(&maker_hex) && line.contains("<maker payment transaction>"),
        "the maker payment is replaced"
    );
}

/// Claim stage: the same look at the maker payment. A watcher's claim → `MakerPaymentSpentByWatcher` and the claim
/// confirmation; not claimed → resumed as recorded; refunded → WARN, resumed as recorded.
#[test]
fn claim_stage_looks_at_the_maker_payment() {
    let (watched, command) = swap_at_start(vec![spent_event()]);
    assert!(matches!(command, TakerSwapCommand::SpendMakerPayment));
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(watchers_claim()))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::ConfirmMakerPaymentSpend));
    assert!(
        events
            == vec![TakerSwapEvent::MakerPaymentSpentByWatcher(
                identifier(&watchers_claim())
            )],
        "the watcher's claim"
    );

    let (watched, command) = swap_at_start(vec![spent_event()]);
    maker_payment_search_finds(Ok(None));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::SpendMakerPayment));
    assert!(events.is_empty());

    let (watched, command) = swap_at_start(vec![spent_event()]);
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(tx(26, ANOTHER_ADDRESS)))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::SpendMakerPayment));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Warn);
}

/// Refund stages: a refund that pays the taker → `TakerPaymentRefundedByWatcher` and the finish; a claim of the taker
/// payment that the record does not hold → WARN, resumed as recorded; nothing → resumed as recorded.
#[test]
fn refund_stages_look_at_the_taker_payment() {
    let refund_stage = || {
        vec![
            TakerSwapEvent::TakerPaymentWaitForSpendFailed("the lock time passed".into()),
            TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 1 },
        ]
    };
    let (watched, command) = swap_at_start(refund_stage());
    assert!(matches!(command, TakerSwapCommand::RefundTakerPayment));
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(watchers_refund()))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::Finish));
    assert!(
        events
            == vec![TakerSwapEvent::TakerPaymentRefundedByWatcher(identifier(
                &watchers_refund()
            ))],
        "the watcher's refund"
    );

    let (watched, command) = swap_at_start(refund_stage());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::RefundTakerPayment));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Warn);

    let (watched, command) = swap_at_start(refund_stage());
    taker_payment_search_finds(Ok(None));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::RefundTakerPayment));
    assert!(events.is_empty());
}

/// The record of a swap in the refund stages after a failed claim of the maker payment (CRD ch.51 R132): the claim of
/// the taker payment is recorded as `TakerPaymentSpent`.
fn refund_stage_after_a_failed_claim() -> Vec<TakerSwapEvent> {
    vec![
        spent_event(),
        TakerSwapEvent::MakerPaymentSpendFailed("the claim was not sent".into()),
    ]
}

/// Refund stages: a claim of the taker payment whose identifier is that of the recorded `TakerPaymentSpent` is not a
/// fail case: no WARN line, nothing recorded, resumed as recorded.
#[test]
fn refund_stages_with_the_recorded_claim_resume_without_a_warning() {
    let (watched, command) = swap_at_start(refund_stage_after_a_failed_claim());
    assert!(matches!(command, TakerSwapCommand::RefundTakerPayment));
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::RefundTakerPayment));
    assert!(events.is_empty());
    assert!(
        watcher_lines_naming(&watched.swap.uuid)
            .iter()
            .all(|(level, _)| *level == Level::Debug),
        "no warning"
    );
}

/// Refund stages: a claim of the taker payment whose identifier the record does not hold keeps the WARN line, also when
/// the record holds another claim.
#[test]
fn refund_stages_with_a_claim_that_is_not_recorded_warn() {
    let (watched, command) = swap_at_start(refund_stage_after_a_failed_claim());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(tx(27, ANOTHER_ADDRESS)))));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::RefundTakerPayment));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Warn);
}

/// Any other command: no look.
#[test]
fn another_command_has_no_look() {
    let (watched, _) = swap_at_start(vec![
        spent_event(),
        TakerSwapEvent::MakerPaymentSpent(identifier(&watchers_claim())),
    ]);
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| panic!("no look"));
    TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| panic!("no look"));
    let (next, events) = look(&watched, TakerSwapCommand::ConfirmMakerPaymentSpend);
    assert!(matches!(next, TakerSwapCommand::ConfirmMakerPaymentSpend));
    assert!(events.is_empty());
}

/// The claim after a failed send of the taker's own claim: no look, since the claim found there may be the taker's own.
#[test]
fn the_claim_after_a_failed_send_has_no_look() {
    let (watched, _) = swap_at_start(refund_stage_after_a_failed_claim());
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| panic!("no look"));
    TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| panic!("no look"));
    let (next, events) = look(&watched, TakerSwapCommand::SpendMakerPaymentAfterFailedSend);
    assert!(matches!(next, TakerSwapCommand::SpendMakerPaymentAfterFailedSend));
    assert!(events.is_empty());
    assert!(watcher_lines_naming(&watched.swap.uuid).is_empty());
}

/// The conditions of the look: a record without `WatcherMessageSent`, or a coin that does not opt in: no look. A
/// record with the event without data is looked at (the comparison with a template then decides nothing).
#[test]
fn the_look_needs_the_event_and_both_coins_opting_in() {
    let watched = watched_swap_with(true, false, vec![TakerSwapEvent::TakerPaymentSent(identifier(
        &taker_payment(),
    ))]);
    coins_opt_in(true);
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| panic!("no look"));
    let (next, events) = look(&watched, TakerSwapCommand::WaitForTakerPaymentSpend);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());

    let (watched, command) = swap_at_start(Vec::new());
    watcher_coin_opts_in.mock_safe(|coin| MockResult::Return(coin.ticker() == "TAKER"));
    let (next, events) = look(&watched, command);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());

    let watched = watched_swap_with(true, false, vec![
        TakerSwapEvent::TakerPaymentSent(identifier(&taker_payment())),
        TakerSwapEvent::WatcherMessageSent(None),
    ]);
    coins_opt_in(true);
    read_transactions();
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(watchers_refund()))));
    let (next, events) = look(&watched, TakerSwapCommand::WaitForTakerPaymentSpend);
    assert!(matches!(next, TakerSwapCommand::WaitForTakerPaymentSpend));
    assert!(events.is_empty());
    assert_eq!(the_only_line(&watched).0, Level::Debug);
}

/// The look's events go through the save of the run, together, before the resumed command: the record then resumes
/// at the command the look returned.
#[test]
fn the_looks_events_are_saved_together() {
    let (watched, command) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(claim_of_taker_payment()))));
    maker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Spent(watchers_claim()))));
    let (next, events) = look(&watched, command);
    let decision = watched.swap.decide_batch(&events, true, false);
    assert_eq!(decision.keep, 2);
    for event in events {
        block_on(save_my_taker_swap_event(
            &watched.swap.ctx,
            &watched.swap,
            TakerSavedEvent {
                timestamp: now_ms(),
                event,
            },
        ))
        .unwrap();
    }
    let (_, resumed) = block_on(TakerSwap::load_from_db_by_uuid(
        watched.swap.ctx.clone(),
        MmCoinEnum::Test(TestCoin::new("MAKER")),
        MmCoinEnum::Test(TestCoin::new("TAKER")),
        &watched.swap.uuid,
    ))
    .unwrap();
    assert!(matches!(next, TakerSwapCommand::ConfirmMakerPaymentSpend));
    assert!(matches!(resumed, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)));
}

// ── A watcher's refund while the swap runs (item 9 of the brief; B11, D9) ─────────────────────────────────────

/// The refund chain finds the taker payment refunded by the recorded refund template: `TakerPaymentRefundedByWatcher`.
/// A refund with another transaction id, though it pays the taker, is `TakerPaymentRefunded` as before.
#[test]
fn the_running_refund_chain_records_a_watchers_refund() {
    let (watched, _) = swap_at_start(Vec::new());
    let template = coins::TransactionEnum::UtxoTx(
        serialization::deserialize(recorded_templates().refund.unwrap().as_slice()).unwrap(),
    );
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(template.clone()))));
    match block_on(watched.swap.refund_outcome_from_chain(5.)) {
        RefundChainLook::Outcome(Some(TakerSwapCommand::Finish), events) => {
            assert!(
                events == vec![TakerSwapEvent::TakerPaymentRefundedByWatcher(identifier(&template))],
                "the watcher's refund"
            )
        },
        _ => panic!("not the refund's outcome"),
    }

    let (watched, _) = swap_at_start(Vec::new());
    taker_payment_search_finds(Ok(Some(FoundSwapTxSpend::Refunded(watchers_refund()))));
    match block_on(watched.swap.refund_outcome_from_chain(5.)) {
        RefundChainLook::Outcome(Some(TakerSwapCommand::Finish), events) => {
            assert!(
                events
                    == vec![TakerSwapEvent::TakerPaymentRefunded(Some(identifier(
                        &watchers_refund()
                    )))],
                "the refund"
            )
        },
        _ => panic!("not the refund's outcome"),
    }
}

// ── On UTXO coins over a scripted native daemon ──────────────────────────────────────────────────────────────

mod on_utxo_coins {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;

    /// The output the scripted daemon lists as the wallet's only unspent output.
    const FUNDING_TXID: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    /// What the scripted daemon knows and was asked.
    #[derive(Default)]
    struct DaemonState {
        /// The transactions it serves, by their displayed id.
        known: HashMap<String, String>,
        /// The ids asked of `getrawtransaction`.
        asked_ids: Vec<String>,
        /// The broadcast transactions, by their displayed id.
        broadcast: Vec<String>,
    }

    /// A loopback native daemon. It serves the transactions it knows by their id, answers the network information
    /// with a minimum relay fee, imports addresses, lists one unspent output of the wallet and takes every broadcast.
    /// Its thread stops when the value is dropped.
    struct Daemon {
        port: u16,
        stop: Arc<AtomicBool>,
        state: Arc<std::sync::Mutex<DaemonState>>,
    }

    impl Drop for Daemon {
        fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
    }

    fn displayed_id(tx_hex: &str) -> String {
        let tx: UtxoTx = serialization::deserialize(hex::decode(tx_hex).unwrap().as_slice()).unwrap();
        hex::encode(tx.hash().reversed().take())
    }

    fn answer(method: &str, params: &Json, state: &std::sync::Mutex<DaemonState>) -> Result<Json, (i64, String)> {
        let mut state = state.lock().unwrap();
        match method {
            "getnetworkinfo" => Ok(json::json!({
                "connections": 8, "localaddresses": [], "localservices": "0000000000000409", "networks": [],
                "protocolversion": 70016, "relayfee": 0.00001, "subversion": "/stub/", "timeoffset": 0,
                "version": 250000, "warnings": "",
            })),
            "getrawtransaction" => {
                let txid = params[0].as_str().unwrap_or_default().to_owned();
                state.asked_ids.push(txid.clone());
                match state.known.get(&txid) {
                    Some(tx_hex) => Ok(Json::String(tx_hex.clone())),
                    None => Err((-5, "No such mempool or blockchain transaction".to_owned())),
                }
            },
            // The wallet questions of an activation: no named wallets, a legacy default wallet that holds every address.
            "getwalletinfo" => Ok(json::json!({ "walletname": "" })),
            "validateaddress" => Ok(json::json!({
                "isvalid": true, "address": "", "scriptPubKey": "", "isscript": false, "ismine": true,
                "iswatchonly": false,
            })),
            "importaddress" => Ok(Json::Null),
            "listunspent" => Ok(json::json!([{
                "txid": FUNDING_TXID, "vout": 0, "address": params[2][0], "scriptPubKey": "00", "amount": 10,
                "confirmations": 100, "spendable": true,
            }])),
            "sendrawtransaction" => {
                let tx_hex = params[0].as_str().unwrap_or_default().to_owned();
                let txid = displayed_id(&tx_hex);
                state.broadcast.push(txid.clone());
                state.known.insert(txid.clone(), tx_hex);
                Ok(Json::String(txid))
            },
            _ => Err((-32601, format!("Method not found: {method}"))),
        }
    }

    fn reply_to(request: &Json, state: &std::sync::Mutex<DaemonState>) -> Json {
        let method = request["method"].as_str().unwrap_or_default();
        match answer(method, &request["params"], state) {
            Ok(result) => json::json!({ "result": result, "error": null, "id": request["id"] }),
            Err((code, message)) => {
                json::json!({ "result": null, "error": { "code": code, "message": message }, "id": request["id"] })
            },
        }
    }

    fn serve(mut stream: TcpStream, state: Arc<std::sync::Mutex<DaemonState>>) {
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
        let request: Json = json::from_slice(&raw[body_start..]).unwrap_or(Json::Null);
        let reply = match &request {
            Json::Array(requests) => Json::Array(requests.iter().map(|request| reply_to(request, &state)).collect()),
            request => reply_to(request, &state),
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
        /// The daemon serves `txs` from now on.
        fn know(&self, txs: &[&coins::TransactionEnum]) {
            let mut state = self.state.lock().unwrap();
            for tx in txs {
                state
                    .known
                    .insert(hex::encode(tx.tx_hash().0), hex::encode(tx.tx_hex()));
            }
        }

        fn start(known: &[&coins::TransactionEnum]) -> Daemon {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the scripted daemon");
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let state = Arc::new(std::sync::Mutex::new(DaemonState::default()));
            for tx in known {
                state
                    .lock()
                    .unwrap()
                    .known
                    .insert(hex::encode(tx.tx_hash().0), hex::encode(tx.tx_hex()));
            }
            let (stop_thread, state_thread) = (stop.clone(), state.clone());
            std::thread::spawn(move || {
                while !stop_thread.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).ok();
                            let state = state_thread.clone();
                            std::thread::spawn(move || serve(stream, state));
                        },
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        },
                        Err(_) => break,
                    }
                }
            });
            Daemon { port, stop, state }
        }

        /// The UTXO coin `ticker` of the node `ctx` over this daemon.
        fn coin(&self, ctx: &MmArc, ticker: &str) -> MmCoinEnum {
            let confpath = std::env::temp_dir().join(format!("kdf-taker-watcher-{}.conf", Uuid::new_v4()));
            std::fs::write(
                &confpath,
                format!("rpcuser=user\nrpcpassword=password\nrpcport={}\n", self.port),
            )
            .unwrap();
            let conf = json::json!({
                "coin": ticker, "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
            });
            let params =
                coins::utxo::UtxoActivationParams::from_legacy_req(&json::json!({ "method": "enable" })).unwrap();
            let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
                ctx, ticker, &conf, &params, &[1; 32],
            ))
            .unwrap();
            std::fs::remove_file(confpath).unwrap();
            MmCoinEnum::UtxoCoin(coin)
        }
    }

    /// A transaction that pays `value` to the HTLC of `redeem_script` in output 0.
    fn htlc_payment(marker: u32, redeem_script: &[u8], value: u64) -> coins::TransactionEnum {
        UtxoTx {
            version: 1,
            inputs: vec![chain::TransactionInput::default()],
            outputs: vec![chain::TransactionOutput {
                value,
                script_pubkey: p2sh_of(redeem_script),
            }],
            lock_time: marker,
            ..Default::default()
        }
        .into()
    }

    fn p2sh_of(redeem_script: &[u8]) -> primitives::bytes::Bytes {
        script::Builder::build_p2sh(&kdf_crypto::dhash160(redeem_script).into()).to_bytes()
    }

    fn secret_hash() -> Vec<u8> { SecretHashAlgo::DHASH160.hash_secret(&SECRET) }

    /// The HTLC of the maker payment: the maker refunds, the taker claims, with the maker lock.
    fn maker_htlc() -> Vec<u8> {
        coins::utxo::utxo_common::payment_script(
            MAKER_LOCK as u32,
            &secret_hash(),
            maker_maker_coin_key().public(),
            my_maker_coin_key().public(),
        )
        .to_vec()
    }

    /// The HTLC of the taker payment: the taker refunds, the maker claims, with the taker lock.
    fn taker_htlc(taker_lock: u64) -> Vec<u8> {
        coins::utxo::utxo_common::payment_script(
            taker_lock as u32,
            &secret_hash(),
            my_taker_coin_key().public(),
            maker_taker_coin_key().public(),
        )
        .to_vec()
    }

    /// A taker swap whose coins are UTXO coins over `daemon`, with the record of [`watched_swap_with`] on disk.
    fn swap_on(daemon: &Daemon) -> WatchedSwap {
        let watched = watched_swap(true, true);
        let ctx = watched.swap.ctx.clone();
        let (maker_coin, taker_coin) = (daemon.coin(&ctx, "MCOIN"), daemon.coin(&ctx, "TCOIN"));
        let record = block_on(SavedSwap::load_my_swap_from_db(&ctx, watched.swap.uuid))
            .unwrap()
            .unwrap();
        let SavedSwap::Taker(record) = record else {
            panic!("a taker record")
        };
        let (swap, _) = TakerSwap::load_from_saved(ctx, maker_coin, taker_coin, record).unwrap();
        {
            let mut w = swap.w();
            w.my_maker_coin_htlc_keypair = my_maker_coin_key();
            w.my_maker_coin_htlc_pub = H264::from(&**my_maker_coin_key().public());
            w.my_taker_coin_htlc_keypair = my_taker_coin_key();
            w.my_taker_coin_htlc_pub = H264::from(&**my_taker_coin_key().public());
            w.maker_payment = Some(identifier(&htlc_payment(2, &maker_htlc(), 1_000_000)));
        }
        let mut watched = watched;
        watched.swap = swap;
        watched
    }

    /// The last push of the first input's scriptSig of `tx_bytes`.
    fn last_push(tx_bytes: &[u8]) -> Vec<u8> {
        let tx: UtxoTx = serialization::deserialize(tx_bytes).unwrap();
        let script_sig: script::Script = tx.inputs[0].script_sig.clone().into();
        script_sig
            .iter()
            .filter_map(|instruction| instruction.unwrap().data.map(<[u8]>::to_vec))
            .last()
            .unwrap()
    }

    /// The templates are built on the UTXO coins through `taker_swap`: the claim template's redeem script is the HTLC
    /// of the maker payment (the maker lock, the maker's maker-coin key refunding and the taker's maker-coin key
    /// claiming), the last push of the refund template's scriptSig the HTLC of the taker payment (the taker lock, the
    /// taker's taker-coin key refunding and the maker's taker-coin key claiming). Each hashes to output 0 of its
    /// payment.
    #[test]
    fn the_templates_spend_the_htlcs_of_their_payments() {
        let daemon = Daemon::start(&[]);
        let watched = swap_on(&daemon);
        let taker_lock = watched.swap.r().data.taker_payment_lock;
        let payment = htlc_payment(3, &taker_htlc(taker_lock), 2_000_000);

        let payload = block_on(watched.swap.watcher_payload_source().payload_of(&payment.tx_hex()))
            .expect("both templates are built");

        let claim_redeem =
            coins::utxo::utxo_common::watcher_claim_redeem_script(&payload.data.maker_payment_spend_preimage).unwrap();
        assert!(
            claim_redeem == maker_htlc(),
            "the claim spends the HTLC of the maker payment"
        );
        let maker_payment = htlc_payment(2, &maker_htlc(), 1_000_000);
        let coins::TransactionEnum::UtxoTx(maker_payment) = maker_payment else {
            panic!("a UTXO transaction")
        };
        assert_eq!(p2sh_of(&claim_redeem), maker_payment.outputs[0].script_pubkey);

        let refund_redeem = last_push(&payload.data.taker_payment_refund_preimage);
        assert!(
            refund_redeem == taker_htlc(taker_lock),
            "the refund spends the HTLC of the taker payment"
        );
        let coins::TransactionEnum::UtxoTx(taker_payment) = payment else {
            panic!("a UTXO transaction")
        };
        assert_eq!(p2sh_of(&refund_redeem), taker_payment.outputs[0].script_pubkey);
    }

    /// The identifiers of the payload, fed to the coin's watcher lookup by identifier, find their transactions on a
    /// daemon that serves each transaction under its displayed id only (CRD ch.09 R6b).
    #[test]
    fn the_identifiers_of_the_payload_find_their_transactions() {
        let daemon = Daemon::start(&[]);
        let watched = swap_on(&daemon);
        let taker_lock = watched.swap.r().data.taker_payment_lock;
        let payment = htlc_payment(3, &taker_htlc(taker_lock), 2_000_000);
        let maker_payment = htlc_payment(2, &maker_htlc(), 1_000_000);
        let fee = tx(1, ANOTHER_ADDRESS);
        daemon.know(&[&payment, &maker_payment, &fee]);
        watched.swap.w().taker_fee = Some(identifier(&fee));

        let payload = block_on(watched.swap.watcher_payload_source().payload_of(&payment.tx_hex()))
            .expect("both templates are built");

        for (id, expected) in [
            (&payload.data.taker_fee_hash, &fee),
            (&payload.data.taker_payment_hash, &payment),
            (&payload.data.maker_payment_hash, &maker_payment),
        ] {
            let id: [u8; 32] = id.as_slice().try_into().expect("32 bytes");
            match block_on(watched.swap.taker_coin.watcher_fetch_maker_payment(id)) {
                Ok(coins::WatcherAnswer::Passed(found)) => {
                    assert!(found.tx_hex() == expected.tx_hex(), "the transaction of the identifier")
                },
                _ => panic!("the lookup did not find the transaction"),
            }
        }
        let asked = daemon.state.lock().unwrap().asked_ids.clone();
        assert_eq!(asked, vec![
            hex::encode(fee.tx_hash().0),
            hex::encode(payment.tx_hash().0),
            hex::encode(maker_payment.tx_hash().0),
        ]);
    }

    /// The real saved-first path of a UTXO coin with the copy before the broadcast: the copy builds the refund
    /// template on the coin whose send holds its locks, and the payment is broadcast well within the bound; the copy
    /// carries the identifier of the payment that the daemon took.
    #[test]
    fn the_copy_inside_the_utxo_saved_first_send_returns_well_within_the_bound() {
        let daemon = Daemon::start(&[]);
        let mut watched = swap_on(&daemon);
        coins_opt_in(true);
        let mut payment = watched.swap.saved_taker_payment();
        payment.copy_before_broadcast = watched.swap.watcher_copy_before_broadcast();
        assert!(payment.copy_before_broadcast.is_some());

        let started = Instant::now();
        let sent = block_on(payment.pay(|_| None, || futures::future::ready(Ok(None))));
        let elapsed = started.elapsed();

        let sent = sent.expect("the payment is sent");
        assert!(
            elapsed < Duration::from_secs_f64(WATCHER_COPY_BOUND_SECS / 4.),
            "the copy returned well within the bound"
        );
        let copies = drain(&mut watched.published);
        assert_eq!(copies.len(), 1, "one copy before the broadcast");
        assert_eq!(copies[0].data.taker_payment_hash, sent.tx_hash().0);
        let broadcast = daemon.state.lock().unwrap().broadcast.clone();
        assert_eq!(broadcast, vec![hex::encode(sent.tx_hash().0)]);
        assert!(watcher_lines_naming(&watched.swap.uuid)
            .iter()
            .all(|(level, _)| *level != Level::Warn));
    }
}
