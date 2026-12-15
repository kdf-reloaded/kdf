//! CRD ch.38 R38.6.6o, tests T38.6.6o.3 to T38.6.6o.6 for the UTXO wallet sends and the four legacy HTLC spends,
//! against a scripted Electrum server. (T38.6.6o.1 and T38.6.6o.2 are the pure tests of `min_fee_retry.rs`; the QRC20
//! contract-call send is in `qrc20_electrum_stub_tests.rs`.) No wait and no network.

use super::order_posting_latency::{my_address, script_hashes_of_test_coin};
use super::*;
use crate::utxo::min_fee_retry::{MinFeeRetry, KEPT_RATE_LIFETIME_MS};
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::EstimateFeeMethod;
use crate::utxo::utxo_common::{get_htlc_spend_fee_for_shape, read_utxo_tx, tx_size_in_v_bytes,
                               DEFAULT_SWAP_TX_SPEND_SIZE};
use futures::compat::Future01CompatExt;
use std::sync::atomic::AtomicU64;

const LISTED_VALUE: u64 = 900_000;
const BROADCAST: &str = "blockchain.transaction.broadcast";
const ESTIMATE: &str = "blockchain.estimatefee";
const TIME_LOCK: u32 = 1_700_000_000;
const HTLC_VALUE: u64 = 200_000;

/// The refusal of a DASH server for a 226-byte transaction at 1,000 per kilobyte, with the raw transaction
/// appended as the Electrum server does.
const DASH_REFUSAL: &str = "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n[0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe32020000006b48304502210090aee99e16f23fc319aeb9da598593c627cc1511175ba516096718a9d8bf2c0f02206ad8e1edc668d9c318fef16cc2f778d11f628034e9f70940d9cf4ee0ad1c8ea3012103bfea49a6f8e2a662db6bed70f9b93005190af8f261af005568788d30953d1e09ffffffff0246b20000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88acc8970100000000001976a9149abd5c14afcfa823c3f883bc7b2af8ee100b912e88acad42126b]";

const CLAUSE_PREFIX: &str = " (fee below the node's minimum: ";

/// A coin over a scripted server that lists one unspent output of the coin's address and accepts every broadcast
/// unless a test scripts a refusal. The server answers no fee estimate unless a test sets one.
fn coin_with(tx_fee: TxFee, retry: MinFeeRetry, dust: Option<u64>) -> (UtxoStandardCoin, StubServer) {
    let (p2pkh_hash, p2pk_hash) = script_hashes_of_test_coin(false);
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_scripthash_result(
            "blockchain.scripthash.listunspent",
            &p2pkh_hash,
            json!([{"tx_hash": "01".repeat(32), "tx_pos": 0, "height": 10, "value": LISTED_VALUE}]),
        );
        server.set_scripthash_result("blockchain.scripthash.listunspent", &p2pk_hash, json!([]));
        server.set_result(BROADCAST, json!("ab".repeat(32)));
    });
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = tx_fee;
    fields.conf.min_fee_retry = retry;
    if let Some(dust) = dust {
        fields.dust_amount = dust;
    }
    (utxo_coin_from_fields(fields), server)
}

fn fixed_coin() -> (UtxoStandardCoin, StubServer) { coin_with(TxFee::FixedPerKb(1000), MinFeeRetry::new(true), None) }

fn to_other() -> TransactionOutput {
    TransactionOutput {
        value: 100_000,
        script_pubkey: Builder::build_p2pkh(&Address::from("RQq6fWoy8aGGMLjvRfMY5mBNVm2RQxJyLa").hash).to_bytes(),
    }
}

/// Every transaction the stub was asked to broadcast, in order.
fn broadcast_txs(server: &StubServer) -> Vec<UtxoTx> {
    server
        .request_params(BROADCAST)
        .iter()
        .map(|params| {
            let bytes = hex::decode(params[0].as_str().expect("the broadcast carries the hex")).unwrap();
            read_utxo_tx(&bytes).unwrap()
        })
        .collect()
}

fn listing(coin: &UtxoStandardCoin) -> Vec<UnspentInfo> {
    let (unspents, _guard) = block_on(coin.get_unspent_ordered_list(&my_address(coin))).unwrap();
    unspents
}

fn change_of(coin: &UtxoStandardCoin, tx: &UtxoTx) -> UnspentInfo {
    let script = Builder::build_p2pkh(&my_address(coin).hash).to_bytes();
    let (index, output) = tx
        .outputs
        .iter()
        .enumerate()
        .find(|(_, output)| output.script_pubkey == script)
        .expect("the send has a change output");
    UnspentInfo {
        outpoint: OutPoint {
            hash: tx.hash(),
            index: index as u32,
        },
        value: output.value,
        height: None,
        // The recently-spent record supplies it: the change of a transaction this node broadcast.
        confirmation: UnspentConfirmation::Unconfirmed,
    }
}

fn outputs_sum(tx: &UtxoTx) -> u64 { tx.outputs.iter().map(|output| output.value).sum() }

/// The fee the builder charges at `rate` for a transaction with a change output: R38.6.6b once over the size
/// that R38.6.6b counts for the builder, the signatures not yet in place.
fn built_fee_at(coin: &UtxoStandardCoin, rate: u64, tx: &UtxoTx) -> u64 {
    let mut unsigned = tx.clone();
    for input in unsigned.inputs.iter_mut() {
        input.script_sig = keys::bytes::Bytes::new();
    }
    let size = tx_size_in_v_bytes(&my_address(coin).addr_format, &unsigned) as u64;
    ActualTxFee::FixedPerKb(rate).fee_for_size(size).unwrap()
}

/// `min(ceil(named rate * 5 / 4), limit)` for a refusal of the 226 < 704 kind of the refused transaction `tx`,
/// worked out here again with plain integers.
fn retry_rate_after_dash_refusal(tx: &UtxoTx, normal: u64) -> u64 {
    let size = serialize(tx).len() as u64;
    let named = (704 * 1000 + size - 1) / size;
    ((named * 5 + 3) / 4).min(normal * 10)
}

fn clause_text(rest: &str) -> String { format!("{CLAUSE_PREFIX}{rest})") }

fn error_text(err: TransactionErr) -> String { err.get_plain_text_format() }

/// T38.6.6o.3: a wallet send refused once is sent again at the raised rate, and the record of spent outputs gets
/// the transaction the backend accepted.
#[test]
fn t38_6_6o_3_a_wallet_send_refused_once_is_sent_again_at_the_raised_rate() {
    let (coin, server) = fixed_coin();
    server.set_error_times(BROADCAST, DASH_REFUSAL, 1);

    let sent = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap();

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2, "exactly two broadcasts");
    assert_eq!(sent, txs[1], "the second transaction is returned");
    assert_eq!(server.requests(ESTIMATE), 1, "the estimate is read once, afresh");
    let rate = retry_rate_after_dash_refusal(&txs[0], 1000);
    assert!(rate > 1000 && rate < 10_000, "{rate}");
    assert_eq!(LISTED_VALUE - outputs_sum(&txs[0]), built_fee_at(&coin, 1000, &txs[0]));
    assert_eq!(LISTED_VALUE - outputs_sum(&txs[1]), built_fee_at(&coin, rate, &txs[1]));
    assert_eq!(txs[0].outputs[0], txs[1].outputs[0], "nothing else changes");
    // Only the second transaction is in the record: the listing offers its change alone.
    assert_eq!(listing(&coin), vec![change_of(&coin, &txs[1])]);
}

/// T38.6.6o.3: a second refusal ends the send with the second text and the "refused again" clause.
#[test]
fn t38_6_6o_3_a_second_refusal_ends_the_send_and_enters_nothing() {
    let (coin, server) = fixed_coin();
    let before = listing(&coin);
    server.set_error(BROADCAST, DASH_REFUSAL);

    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    let rate = retry_rate_after_dash_refusal(&txs[0], 1000);
    let text = error_text(err);
    assert!(text.contains("mempool min fee not met, 226 < 704"), "{text}");
    assert!(
        text.ends_with(&clause_text(&format!(
            "sent again at {rate} base units per kilobyte and refused again"
        ))),
        "{text}"
    );
    assert_eq!(listing(&coin), before);
}

/// T38.6.6o.3: a refusal with another text leads to one broadcast, no estimate request and no clause.
#[test]
fn t38_6_6o_3_another_refusal_text_is_not_retried() {
    for text in [
        "txn-mempool-conflict",
        "insufficient fee",
        "bad-txns-inputs-missingorspent",
    ] {
        let (coin, server) = fixed_coin();
        server.set_error(BROADCAST, text);

        let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();

        assert_eq!(server.requests(BROADCAST), 1, "{text}");
        assert_eq!(server.requests(ESTIMATE), 0, "{text}");
        let message = error_text(err);
        assert!(message.contains(text), "{message}");
        assert!(!message.contains(CLAUSE_PREFIX), "{message}");
    }
}

/// T38.6.6o.2 and T38.6.6o.3 with the server's estimate: 53,202 per kilobyte is limited to ten times the rate.
#[test]
fn t38_6_6o_3_the_estimate_is_read_in_coin_units_and_the_limit_applies() {
    let (coin, server) = fixed_coin();
    server.set_result(ESTIMATE, json!(0.00053202));
    server.set_error_times(BROADCAST, DASH_REFUSAL, 1);

    block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap();

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    assert_eq!(
        LISTED_VALUE - outputs_sum(&txs[1]),
        built_fee_at(&coin, 10_000, &txs[1])
    );
    // The estimate was asked for the coin's own number of blocks.
    assert_eq!(server.request_params(ESTIMATE), vec![json!([1])]);
}

/// T38.6.6o.3 (item 10): the clauses of a refusal that gets no retry.
#[test]
fn t38_6_6o_3_a_refusal_without_a_usable_rate_ends_with_its_clause() {
    // No two numbers and no estimate.
    let (coin, server) = fixed_coin();
    server.set_error(BROADCAST, "66: mempool min fee not met");
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(ESTIMATE), 1);
    let text = error_text(err);
    assert!(text.contains("66: mempool min fee not met"), "{text}");
    assert!(
        text.ends_with(&clause_text(
            "the node names no minimum and the server gave no usable fee estimate"
        )),
        "{text}"
    );

    // A named rate above ten times the rate.
    let (coin, server) = fixed_coin();
    server.set_error(BROADCAST, "min relay fee not met, 100 < 100000");
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    let refused = &broadcast_txs(&server)[0];
    let size = serialize(refused).len() as u64;
    let named = (100_000 * 1000 + size - 1) / size;
    let text = error_text(err);
    assert!(
        text.ends_with(&clause_text(&format!(
            "the node asks for {named} base units per kilobyte, the limit is 10000"
        ))),
        "{text}"
    );

    // An estimate that is not above the rate used and no named minimum: no retry, the second clause.
    let (coin, server) = fixed_coin();
    server.set_result(ESTIMATE, json!(0.000005));
    server.set_error(BROADCAST, "mempool min fee not met");
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert!(error_text(err).ends_with(&clause_text(
        "the node names no minimum and the server gave no usable fee estimate"
    )));

    // A named minimum within the limit whose raised rate is not above the rate used keeps today's text. The kept
    // rate is the limit, so nothing above it is left to ask for.
    let (coin, server) = fixed_coin();
    coin.as_ref().conf.min_fee_retry.keep(10_000);
    server.set_error(BROADCAST, "min fee not met, 100 < 200");
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert!(!error_text(err).contains(CLAUSE_PREFIX));
}

/// T38.6.6o.3: a dynamic coin's limit is ten times the estimate its refused transaction was built with, and the
/// retry reads a fresh estimate.
#[test]
fn t38_6_6o_3_a_dynamic_coin_is_limited_by_the_estimate_it_was_built_with() {
    let (coin, server) = coin_with(
        TxFee::Dynamic(EstimateFeeMethod::Standard),
        MinFeeRetry::new(true),
        None,
    );
    // 0.00002 per kilobyte: 2,000 base units.
    server.set_result(ESTIMATE, json!(0.00002));
    server.set_error_times(BROADCAST, DASH_REFUSAL, 1);

    block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap();

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    // One read by the builder, one for the retry.
    assert_eq!(server.requests(ESTIMATE), 2);
    let rate = retry_rate_after_dash_refusal(&txs[0], 2000);
    assert!(rate > 2000 && rate <= 20_000, "{rate}");
    let paid = |tx: &UtxoTx| LISTED_VALUE - outputs_sum(tx);
    let at = |rate: u64, tx: &UtxoTx| {
        let mut unsigned = tx.clone();
        for input in unsigned.inputs.iter_mut() {
            input.script_sig = keys::bytes::Bytes::new();
        }
        let size = tx_size_in_v_bytes(&my_address(&coin).addr_format, &unsigned) as u64;
        ActualTxFee::Dynamic(rate).fee_for_size(size).unwrap()
    };
    assert_eq!(paid(&txs[0]), at(2000, &txs[0]));
    assert_eq!(paid(&txs[1]), at(rate, &txs[1]));
}

/// T38.6.6o.6: the switch, in the coin's entry or at the top level, and the exclusion of the ZIP 317 rule.
#[test]
fn t38_6_6o_6_a_switched_off_retry_and_the_zip_317_rule_send_once() {
    let (coin, server) = coin_with(TxFee::FixedPerKb(1000), MinFeeRetry::new(false), None);
    server.set_error(BROADCAST, DASH_REFUSAL);
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(ESTIMATE), 0);
    let text = error_text(err);
    assert!(text.contains("mempool min fee not met, 226 < 704"), "{text}");
    assert!(!text.contains(CLAUSE_PREFIX), "{text}");

    let (coin, server) = coin_with(
        TxFee::Zip317 {
            legacy_rate_per_kb: 1000,
        },
        MinFeeRetry::new(true),
        None,
    );
    server.set_error(BROADCAST, DASH_REFUSAL);
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(ESTIMATE), 0);
    assert!(!error_text(err).contains(CLAUSE_PREFIX));
}

/// T38.6.6o.6: the switch as the coin configuration and the node configuration give it.
#[test]
fn t38_6_6o_6_the_switch_is_read_from_the_entry_and_the_node_configuration() {
    let params: UtxoActivationParams = serde_json::from_value(json!({ "mode": { "rpc": "Native" } })).unwrap();
    let enabled = |entry: Json, node_switch: Option<bool>| {
        let mut conf = json!({"coin": "RIC", "pubtype": 60, "p2shtype": 85, "wiftype": 188, "txfee": 1000});
        if let Json::Object(extra) = entry {
            for (key, value) in extra {
                conf[key] = value;
            }
        }
        UtxoConfBuilder::new(&conf, &params, "RIC")
            .with_min_fee_retry_node_switch(node_switch)
            .build()
            .unwrap()
            .min_fee_retry
            .enabled()
    };
    assert!(enabled(json!({}), None));
    assert!(!enabled(json!({ "min_fee_retry": false }), None));
    assert!(!enabled(json!({}), Some(false)));
    assert!(enabled(json!({ "min_fee_retry": true }), Some(false)));
    assert!(!enabled(json!({ "min_fee_retry": false }), Some(true)));
}

/// T38.6.6o.5: the kept rate applies to the next wallet send and the next legacy spend, for 60 minutes of the
/// clock, and to nothing else.
#[test]
fn t38_6_6o_5_the_kept_rate_applies_to_the_next_sends_for_sixty_minutes() {
    let now = Arc::new(AtomicU64::new(5_000_000));
    let clock = now.clone();
    let retry = MinFeeRetry::with_clock(true, move || clock.load(Ordering::SeqCst));
    let (coin, server) = coin_with(TxFee::FixedPerKb(1000), retry, None);
    mock_locktime();
    server.set_error_times(BROADCAST, DASH_REFUSAL, 1);

    block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap();
    let txs = broadcast_txs(&server);
    let kept = retry_rate_after_dash_refusal(&txs[0], 1000);
    assert!(kept > 1000);
    assert_eq!(coin.as_ref().conf.min_fee_retry.kept_rate(), Some(kept));

    // The next wallet send is built at the kept rate and broadcast once.
    let accepted = txs[1].clone();
    block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap();
    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 3);
    assert_eq!(
        change_of(&coin, &accepted).value - outputs_sum(&txs[2]),
        built_fee_at(&coin, kept, &txs[2])
    );

    // The next legacy spend is built at the kept rate and broadcast once.
    let key = coin_key(&coin);
    let spend = block_on(
        coin.send_maker_spends_taker_payment(
            &payment_tx_bytes(HTLC_VALUE),
            TIME_LOCK,
            &key.public,
            &SECRET,
            &key.secret,
            &None,
        )
        .compat(),
    )
    .unwrap();
    assert_eq!(server.requests(BROADCAST), 4);
    assert_eq!(spend_value(&spend), HTLC_VALUE - 496 * kept / 1000);

    // What is not a send of the rule stays on the normal rate.
    assert_eq!(block_on(coin.get_tx_fee()).unwrap(), ActualTxFee::FixedPerKb(1000));
    assert_eq!(
        block_on(get_htlc_spend_fee_for_shape(
            &coin,
            DEFAULT_SWAP_TX_SPEND_SIZE,
            Default::default()
        ))
        .unwrap(),
        496
    );

    // After 60 minutes of the clock the next send is at the normal rate.
    now.fetch_add(KEPT_RATE_LIFETIME_MS, Ordering::SeqCst);
    assert_eq!(coin.as_ref().conf.min_fee_retry.kept_rate(), None);
    let spend = block_on(
        coin.send_maker_spends_taker_payment(
            &payment_tx_bytes(HTLC_VALUE),
            TIME_LOCK,
            &key.public,
            &SECRET,
            &key.secret,
            &None,
        )
        .compat(),
    )
    .unwrap();
    assert_eq!(spend_value(&spend), HTLC_VALUE - 496);
    assert_eq!(server.requests(BROADCAST), 5);
}

const SECRET: [u8; 32] = [7; 32];

struct Key {
    public: Vec<u8>,
    secret: Vec<u8>,
}

fn coin_key(coin: &UtxoStandardCoin) -> Key {
    let key_pair = coin.as_ref().priv_key_policy.key_pair_or_err().unwrap();
    Key {
        public: key_pair.public().to_vec(),
        secret: key_pair.private().secret.to_vec(),
    }
}

/// A payment transaction whose output 0 is the HTLC of `value`.
fn payment_tx_bytes(value: u64) -> Vec<u8> {
    let mut tx = UtxoTx::default();
    tx.outputs.push(TransactionOutput {
        value,
        script_pubkey: vec![0xa9; 23].into(),
    });
    serialize(&tx).take()
}

fn spend_value(spend: &TransactionEnum) -> u64 {
    match spend {
        TransactionEnum::UtxoTx(tx) => tx.outputs[0].value,
        _ => panic!("expected a UTXO transaction"),
    }
}

/// `p2sh_tx_locktime` asks the chain for its median time; the tests give the HTLC lock time back instead.
fn mock_locktime() {
    UtxoStandardCoin::p2sh_tx_locktime
        .mock_safe(|_, lock_time| MockResult::Return(Box::pin(futures::future::ok(lock_time))));
}

type Spend = fn(&UtxoStandardCoin, &[u8], &Key) -> crate::TransactionFut;

fn the_four_spends() -> [(&'static str, Spend); 4] {
    [
        ("maker spends taker payment", |c, tx, key| {
            c.send_maker_spends_taker_payment(tx, TIME_LOCK, &key.public, &SECRET, &key.secret, &None)
        }),
        ("taker spends maker payment", |c, tx, key| {
            c.send_taker_spends_maker_payment(tx, TIME_LOCK, &key.public, &SECRET, &key.secret, &None)
        }),
        ("taker refunds payment", |c, tx, key| {
            c.send_taker_refunds_payment(tx, TIME_LOCK, &key.public, &[8u8; 20], &key.secret, &None)
        }),
        ("maker refunds payment", |c, tx, key| {
            c.send_maker_refunds_payment(tx, TIME_LOCK, &key.public, &[8u8; 20], &key.secret, &None)
        }),
    ]
}

/// T38.6.6o.4: each of the four legacy spends, refused once with a named minimum, is sent again with an output of
/// the HTLC value minus the R38.6.6c fee at the retry rate.
#[test]
fn t38_6_6o_4_each_legacy_spend_refused_once_is_sent_again_at_the_raised_rate() {
    mock_locktime();
    for (what, spend) in the_four_spends() {
        let (coin, server) = fixed_coin();
        let key = coin_key(&coin);
        server.set_error_times(BROADCAST, DASH_REFUSAL, 1);

        let sent = block_on(spend(&coin, &payment_tx_bytes(HTLC_VALUE), &key).compat()).expect(what);

        let txs = broadcast_txs(&server);
        assert_eq!(txs.len(), 2, "{what}");
        let rate = retry_rate_after_dash_refusal(&txs[0], 1000);
        assert!(rate > 1000, "{what}: {rate}");
        assert_eq!(txs[0].outputs[0].value, HTLC_VALUE - 496, "{what}");
        assert_eq!(txs[1].outputs[0].value, HTLC_VALUE - 496 * rate / 1000, "{what}");
        assert_eq!(spend_value(&sent), txs[1].outputs[0].value, "{what}");
        assert_eq!(server.requests(ESTIMATE), 1, "{what}");
    }
}

/// T38.6.6o.4: when the raised fee would leave less than the dust amount there is one broadcast and the dust clause.
#[test]
fn t38_6_6o_4_a_raised_fee_that_leaves_less_than_the_dust_amount_is_not_sent() {
    mock_locktime();
    for (what, spend) in the_four_spends() {
        let (coin, server) = fixed_coin();
        let key = coin_key(&coin);
        server.set_error(BROADCAST, DASH_REFUSAL);

        // 2,000 minus the first fee of 496 is above the dust amount of 1,000; at the retry rate it is not.
        let err = block_on(spend(&coin, &payment_tx_bytes(2_000), &key).compat()).unwrap_err();

        assert_eq!(server.requests(BROADCAST), 1, "{what}");
        let text = error_text(err);
        assert!(text.contains("226 < 704"), "{what}: {text}");
        assert!(
            text.ends_with(&clause_text("the raised fee would leave less than the dust amount")),
            "{what}: {text}"
        );
    }
}

/// T38.6.6o.4: a second refusal of a spend ends it with the second text and the "refused again" clause.
#[test]
fn t38_6_6o_4_a_spend_refused_again_ends_with_its_clause() {
    mock_locktime();
    let (coin, server) = fixed_coin();
    let key = coin_key(&coin);
    server.set_error(BROADCAST, DASH_REFUSAL);

    let err = block_on(
        coin.send_taker_refunds_payment(
            &payment_tx_bytes(HTLC_VALUE),
            TIME_LOCK,
            &key.public,
            &[8u8; 20],
            &key.secret,
            &None,
        )
        .compat(),
    )
    .unwrap_err();

    assert_eq!(server.requests(BROADCAST), 2);
    let rate = retry_rate_after_dash_refusal(&broadcast_txs(&server)[0], 1000);
    assert!(error_text(err).ends_with(&clause_text(&format!(
        "sent again at {rate} base units per kilobyte and refused again"
    ))),);
}

/// T38.6.6o.6: a spend with the retry switched off, or refused with another text, is sent once and fails as before.
#[test]
fn t38_6_6o_6_a_spend_is_not_retried_when_switched_off_or_refused_otherwise() {
    mock_locktime();
    let (coin, server) = coin_with(TxFee::FixedPerKb(1000), MinFeeRetry::new(false), None);
    let key = coin_key(&coin);
    server.set_error(BROADCAST, DASH_REFUSAL);
    let err = block_on(
        coin.send_maker_spends_taker_payment(
            &payment_tx_bytes(HTLC_VALUE),
            TIME_LOCK,
            &key.public,
            &SECRET,
            &key.secret,
            &None,
        )
        .compat(),
    )
    .unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert!(!error_text(err).contains(CLAUSE_PREFIX));

    let (coin, server) = fixed_coin();
    server.set_error(BROADCAST, "txn-mempool-conflict");
    let err = block_on(
        coin.send_maker_spends_taker_payment(
            &payment_tx_bytes(HTLC_VALUE),
            TIME_LOCK,
            &key.public,
            &SECRET,
            &key.secret,
            &None,
        )
        .compat(),
    )
    .unwrap_err();
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(ESTIMATE), 0);
    assert!(!error_text(err).contains(CLAUSE_PREFIX));
}

/// T38.6.6o.5 (item 8): a wallet send whose balance does not cover the fee at the kept rate, and a legacy spend
/// whose fee at the kept rate is not below the HTLC value, are built at the normal rate and broadcast.
#[test]
fn t38_6_6o_5_a_first_attempt_that_cannot_be_built_at_the_kept_rate_is_built_at_the_normal_rate() {
    mock_locktime();
    let (coin, server) = fixed_coin();
    // 900,000 listed: a send of all of it plus the fee of 1,000 per kilobyte fits, the same at 10,000 does not.
    coin.as_ref().conf.min_fee_retry.keep(10_000_000);
    let output = TransactionOutput {
        value: LISTED_VALUE - 2_000,
        script_pubkey: to_other().script_pubkey,
    };
    block_on(send_outputs_from_my_address_impl(coin.clone(), vec![output])).unwrap();
    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 1);
    assert_eq!(LISTED_VALUE - outputs_sum(&txs[0]), built_fee_at(&coin, 1000, &txs[0]));

    let (coin, server) = fixed_coin();
    let key = coin_key(&coin);
    // 496 at the normal rate, 4,960 at the kept one: not below an HTLC of 3,000.
    coin.as_ref().conf.min_fee_retry.keep(10_000);
    let spend = block_on(
        coin.send_maker_spends_taker_payment(
            &payment_tx_bytes(3_000),
            TIME_LOCK,
            &key.public,
            &SECRET,
            &key.secret,
            &None,
        )
        .compat(),
    )
    .unwrap();
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(spend_value(&spend), 3_000 - 496);
}

/// One of the four spends of `payment` run with a [`Recorder`] scoped: the answer (the stub's address written as
/// `SERVER`, since each stub listens on a port of its own), the hex of every transaction the server was asked to
/// broadcast, and the hand-overs. Each `built` event carries how many broadcasts the server had
/// seen at that moment.
fn watched_spend(
    spend: Spend,
    coin: &UtxoStandardCoin,
    server: Arc<StubServer>,
    payment: &[u8],
) -> (Result<String, String>, Vec<String>, Vec<String>) {
    use crate::broadcast_watch::{watch_broadcasts, Recorder};
    let key = coin_key(coin);
    let seen = server.clone();
    let recorder = Arc::new(Recorder {
        at_built: Some(Box::new(move || format!("{} broadcasts", seen.requests(BROADCAST)))),
        ..Default::default()
    });
    let sent = block_on(watch_broadcasts(recorder.clone(), spend(coin, payment, &key).compat()));
    let sent = sent
        .map(|tx| hex::encode(tx.tx_hex()))
        .map_err(|e| error_text(e).replace(&server.addr(), "SERVER"));
    let broadcast = broadcast_txs(&server)
        .iter()
        .map(|tx| hex::encode(serialize(tx).take()))
        .collect();
    let events = recorder.events.lock().clone();
    (sent, broadcast, events)
}

/// The same spend with nothing scoped: the answer and the hex of every transaction broadcast.
fn unwatched_spend(
    spend: Spend,
    coin: &UtxoStandardCoin,
    server: &StubServer,
    payment: &[u8],
) -> (Result<String, String>, Vec<String>) {
    let key = coin_key(coin);
    let sent = block_on(spend(coin, payment, &key).compat());
    let sent = sent
        .map(|tx| hex::encode(tx.tx_hex()))
        .map_err(|e| error_text(e).replace(&server.addr(), "SERVER"));
    (
        sent,
        broadcast_txs(server)
            .iter()
            .map(|tx| hex::encode(serialize(tx).take()))
            .collect(),
    )
}

/// CRD ch.51 T47, common UTXO path: each of the four legacy spends hands its built transaction over before the
/// broadcast is asked for, then the outcome: `accepted` when the server takes it, `refused` for an Electrum error
/// answer with code 1, `unknown` for another code. With nothing scoped the calls, the result and the error are the
/// same.
#[test]
fn t51_t47_each_legacy_spend_hands_over_before_its_broadcast_with_the_outcome() {
    mock_locktime();
    let payment = payment_tx_bytes(HTLC_VALUE);
    for (what, spend) in the_four_spends() {
        // (error code, error message): none, a refusal with code 1, an error answer with another code.
        for scripted in [
            None,
            Some((
                1,
                "the transaction was rejected by network rules.\n\nbad-txns-inputs-missingorspent",
            )),
            Some((-32603, "internal error")),
        ] {
            let script = |server: &StubServer| {
                if let Some((code, message)) = scripted {
                    server.set_error_code(code);
                    server.set_error(BROADCAST, message);
                }
            };
            let (coin, server) = fixed_coin();
            script(&server);
            let (expected, expected_broadcast) = unwatched_spend(spend, &coin, &server, &payment);

            let (coin, server) = fixed_coin();
            script(&server);
            let (sent, broadcast, events) = watched_spend(spend, &coin, Arc::new(server), &payment);
            assert_eq!(sent, expected, "{what} {scripted:?}");
            assert_eq!(broadcast, expected_broadcast, "{what} {scripted:?}");
            assert_eq!(broadcast.len(), 1, "{what} {scripted:?}");
            assert_eq!(events[0], format!("built {} (0 broadcasts)", broadcast[0]), "{what}");
            let outcome = &events[1];
            match scripted {
                None => assert_eq!(outcome, "Accepted", "{what}"),
                Some((1, _)) => {
                    assert!(outcome.starts_with("Refused("), "{what}: {outcome}");
                    assert!(outcome.contains("bad-txns-inputs-missingorspent"), "{what}: {outcome}");
                },
                Some(_) => assert!(
                    outcome.starts_with("Unknown(") && outcome.contains("internal error"),
                    "{what}: {outcome}"
                ),
            }
            assert_eq!(events.len(), 2, "{what}: {events:?}");
        }
    }
}

/// CRD ch.51 T47, common UTXO path with the fee retry: a first transaction refused for its fee with code 1 and a
/// second one taken hand over two transactions, the first with `refused`.
#[test]
fn t51_t47_a_spend_refused_for_its_fee_and_sent_again_hands_over_two_transactions() {
    mock_locktime();
    let payment = payment_tx_bytes(HTLC_VALUE);
    for (what, spend) in the_four_spends() {
        let (coin, server) = fixed_coin();
        server.set_error_code(1);
        server.set_error_times(BROADCAST, DASH_REFUSAL, 1);
        let (sent, broadcast, events) = watched_spend(spend, &coin, Arc::new(server), &payment);
        assert_eq!(sent, Ok(broadcast[1].clone()), "{what}");
        assert_eq!(broadcast.len(), 2, "{what}");
        assert_eq!(events.len(), 4, "{what}: {events:?}");
        assert_eq!(events[0], format!("built {} (0 broadcasts)", broadcast[0]), "{what}");
        assert!(
            events[1].starts_with("Refused(") && events[1].contains("226 < 704"),
            "{what}: {}",
            events[1]
        );
        assert_eq!(events[2], format!("built {} (1 broadcasts)", broadcast[1]), "{what}");
        assert_eq!(events[3], "Accepted", "{what}");
    }
}
