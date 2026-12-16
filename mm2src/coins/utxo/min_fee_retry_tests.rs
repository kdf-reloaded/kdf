//! CRD ch.38 R38.6.6o, tests T38.6.6o.3 to T38.6.6o.6 for the UTXO wallet sends and the four legacy HTLC spends,
//! against a scripted Electrum server. (T38.6.6o.1 and T38.6.6o.2 are the pure tests of `min_fee_retry.rs`; the QRC20
//! contract-call send is in `qrc20_electrum_stub_tests.rs`.) No wait and no network.

use super::order_posting_latency::{my_address, script_hashes_of_test_coin};
use super::*;
use crate::utxo::min_fee_retry::{MinFeeRetry, KEPT_RATE_LIFETIME_MS};
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::{EstimateFeeMethod, NativeUnspent};
use crate::utxo::utxo_common::{get_htlc_spend_fee_for_shape, payment_script, read_utxo_tx, tx_size_in_v_bytes,
                               DEFAULT_SWAP_TX_SPEND_SIZE};
use common::custom_futures::FutureTimerExt;
use futures::compat::Future01CompatExt;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::time::Duration;

const LISTED_VALUE: u64 = 900_000;
const BROADCAST: &str = "blockchain.transaction.broadcast";
const ESTIMATE: &str = "blockchain.estimatefee";
const LIST: &str = "blockchain.scripthash.listunspent";
const TIME_LOCK: u32 = 1_700_000_000;
const HTLC_VALUE: u64 = 200_000;

/// The refusal of a DASH server for a 226-byte transaction at 1,000 per kilobyte, with the raw transaction
/// appended as the Electrum server does.
const DASH_REFUSAL: &str = "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n[0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe32020000006b48304502210090aee99e16f23fc319aeb9da598593c627cc1511175ba516096718a9d8bf2c0f02206ad8e1edc668d9c318fef16cc2f778d11f628034e9f70940d9cf4ee0ad1c8ea3012103bfea49a6f8e2a662db6bed70f9b93005190af8f261af005568788d30953d1e09ffffffff0246b20000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88acc8970100000000001976a9149abd5c14afcfa823c3f883bc7b2af8ee100b912e88acad42126b]";

/// The refusal of a Verus node: no number, and not what the fee is compared with.
const BARE_REFUSAL: &str = "the transaction was rejected by network rules.\n\n66: insufficient fee\n[0400008085202f89]";

/// A refusal that says the fee is below the node's minimum and names no number.
const UNNAMED_REFUSAL: &str = "66: mempool min fee not met";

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

/// `max(ceil(normal rate * started kilobytes * 1000 / size), normal rate)` for the refused transaction `tx`, worked
/// out here again with plain integers: the rate of the first step after a refusal that names no minimum.
fn first_step_after(tx: &UtxoTx, normal: u64) -> u64 {
    let size = serialize(tx).len() as u64;
    let started = (size + 999) / 1000;
    ((normal * started * 1000 + size - 1) / size).min(normal * 10)
}

fn refused_again_clause(rate: u64) -> String {
    clause_text(&format!(
        "sent again at {rate} base units per kilobyte and refused again"
    ))
}

/// A wallet send. It holds the guard of the recently spent outputs as every send does; a check that waited for
/// that guard would never end, so the send gets a minute.
fn wallet_send(coin: &UtxoStandardCoin) -> Result<UtxoTx, TransactionErr> {
    let send = Box::pin(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()]));
    block_on(send.timeout(Duration::from_secs(60))).expect("the send ends")
}

/// Runs `change` on the server right before the second listing of the wallet's outputs, which is the check of the
/// first refused transaction; the first listing is the one the send selects its inputs from. Returns the number of
/// listings.
fn before_the_check(server: &Arc<StubServer>, change: fn(&StubServer)) -> Arc<AtomicUsize> {
    let listings = Arc::new(AtomicUsize::new(0));
    let (server, seen) = (server.clone(), listings.clone());
    ElectrumClient::list_unspent_with_p2pk.mock_safe(move |client, address, p2pk_script| {
        if seen.fetch_add(1, Ordering::SeqCst) == 1 {
            change(&server);
        }
        MockResult::Continue((client, address, p2pk_script))
    });
    listings
}

/// T38.6.6o.3: a refusal that names no minimum gets two steps. The first pays the normal rate for the whole
/// kilobyte, the second is at the limit; the accepted one is returned, recorded and its rate kept.
#[test]
fn t38_6_6o_3_a_refusal_without_a_minimum_gets_two_steps() {
    for refusal in [UNNAMED_REFUSAL, BARE_REFUSAL] {
        for refusals in [1, 2] {
            let (coin, server) = fixed_coin();
            server.set_error_times(BROADCAST, refusal, refusals);

            let sent = wallet_send(&coin).unwrap();

            let txs = broadcast_txs(&server);
            assert_eq!(txs.len(), refusals + 1, "{refusal}");
            assert_eq!(&sent, txs.last().unwrap());
            let first_step = first_step_after(&txs[0], 1000);
            assert!(first_step > 1000 && first_step < 10_000, "{first_step}");
            let rates = [1000, first_step, 10_000];
            for (tx, rate) in txs.iter().zip(rates) {
                assert_eq!(
                    LISTED_VALUE - outputs_sum(tx),
                    built_fee_at(&coin, rate, tx),
                    "{refusal}"
                );
            }
            assert!(LISTED_VALUE - outputs_sum(&txs[1]) >= 1000, "a whole kilobyte is paid");
            assert_eq!(server.requests(ESTIMATE), 1, "the estimate is read once");
            assert_eq!(coin.as_ref().conf.min_fee_retry.kept_rate(), Some(rates[refusals]));
            assert_eq!(listing(&coin), vec![change_of(&coin, &sent)]);
        }
    }
}

/// T38.6.6o.3: refused at both steps, the send ends with the rate of the last one and enters nothing.
#[test]
fn t38_6_6o_3_a_refusal_at_both_steps_ends_the_send() {
    for refusal in [UNNAMED_REFUSAL, BARE_REFUSAL] {
        let (coin, server) = fixed_coin();
        let before = listing(&coin);
        server.set_error(BROADCAST, refusal);

        let text = error_text(wallet_send(&coin).unwrap_err());

        assert_eq!(server.requests(BROADCAST), 3);
        assert!(text.ends_with(&refused_again_clause(10_000)), "{text}");
        assert_eq!(text.matches(CLAUSE_PREFIX).count(), 1, "{text}");
        assert_eq!(listing(&coin), before);
        assert_eq!(coin.as_ref().conf.min_fee_retry.kept_rate(), None);
    }
}

/// The second step follows only a first one that was refused without a number: a minimum named at either refusal,
/// or another text, leaves one retry.
#[test]
fn the_second_step_follows_only_a_first_step_refused_without_a_minimum() {
    for (first, then) in [
        (UNNAMED_REFUSAL, DASH_REFUSAL),
        (BARE_REFUSAL, DASH_REFUSAL),
        (BARE_REFUSAL, "txn-mempool-conflict"),
        (DASH_REFUSAL, UNNAMED_REFUSAL),
        (DASH_REFUSAL, BARE_REFUSAL),
    ] {
        let (coin, server) = fixed_coin();
        server.set_error_times(BROADCAST, first, 1);
        server.set_error(BROADCAST, then);

        let text = error_text(wallet_send(&coin).unwrap_err());

        let txs = broadcast_txs(&server);
        assert_eq!(txs.len(), 2, "{first} / {then}");
        let rate = match first {
            DASH_REFUSAL => retry_rate_after_dash_refusal(&txs[0], 1000),
            _ => first_step_after(&txs[0], 1000),
        };
        assert!(text.ends_with(&refused_again_clause(rate)), "{first} / {then}: {text}");
    }
}

/// A step that is not above the rate just used is skipped.
#[test]
fn a_step_that_is_not_above_the_rate_used_is_skipped() {
    // An estimate at the limit: the first step is the limit, nothing is left for the second.
    let (coin, server) = fixed_coin();
    server.set_result(ESTIMATE, json!(0.00053202));
    server.set_error(BROADCAST, UNNAMED_REFUSAL);
    let text = error_text(wallet_send(&coin).unwrap_err());
    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    assert_eq!(
        LISTED_VALUE - outputs_sum(&txs[1]),
        built_fee_at(&coin, 10_000, &txs[1])
    );
    assert!(text.ends_with(&refused_again_clause(10_000)), "{text}");

    // A kept rate above the first step: the limit is next.
    let (coin, server) = fixed_coin();
    coin.as_ref().conf.min_fee_retry.keep(9_000);
    server.set_error_times(BROADCAST, UNNAMED_REFUSAL, 1);
    wallet_send(&coin).unwrap();
    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    assert_eq!(
        LISTED_VALUE - outputs_sum(&txs[1]),
        built_fee_at(&coin, 10_000, &txs[1])
    );

    // A kept rate at the limit: no step is left, and no retry was made.
    for refusal in [UNNAMED_REFUSAL, BARE_REFUSAL] {
        let (coin, server) = fixed_coin();
        coin.as_ref().conf.min_fee_retry.keep(10_000);
        server.set_error(BROADCAST, refusal);
        let text = error_text(wallet_send(&coin).unwrap_err());
        assert_eq!(server.requests(BROADCAST), 1);
        assert!(
            text.ends_with(&clause_text(
                "the node names no minimum and the server gave no usable fee estimate"
            )),
            "{text}"
        );
    }
}

/// A coin that pays its rate per started kilobyte paid full kilobytes already: the limit comes at once, whatever
/// the estimate is.
#[test]
fn a_coin_with_a_rate_per_started_kilobyte_goes_to_the_limit_at_once() {
    let (coin, server) = coin_with(TxFee::FixedPerStartedKb(1000), MinFeeRetry::new(true), None);
    server.set_result(ESTIMATE, json!(0.00004));
    server.set_error(BROADCAST, BARE_REFUSAL);

    let text = error_text(wallet_send(&coin).unwrap_err());

    let paid: Vec<u64> = broadcast_txs(&server)
        .iter()
        .map(|tx| LISTED_VALUE - outputs_sum(tx))
        .collect();
    assert_eq!(paid, vec![1_000, 10_000]);
    assert!(text.ends_with(&refused_again_clause(10_000)), "{text}");
}

/// The guard of a wallet send after the text `insufficient fee` alone: an input the server no longer lists is spent
/// in its mempool, and the send fails as it did before the rule.
#[test]
fn a_wallet_send_is_not_repeated_when_its_input_is_gone() {
    let (coin, server) = fixed_coin();
    let server = Arc::new(server);
    let listings = before_the_check(&server, |server| {
        let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
        server.set_scripthash_result(LIST, &p2pkh_hash, json!([]));
    });
    server.set_error(BROADCAST, BARE_REFUSAL);

    let text = error_text(wallet_send(&coin).unwrap_err());

    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(listings.load(Ordering::SeqCst), 2, "the check asked the server");
    assert!(text.contains("66: insufficient fee"), "{text}");
    assert!(!text.contains(CLAUSE_PREFIX), "{text}");

    // The text that says the fee is below the minimum needs no check.
    let (coin, server) = fixed_coin();
    let server = Arc::new(server);
    let listings = before_the_check(&server, |_| panic!("no check is due"));
    server.set_error_times(BROADCAST, UNNAMED_REFUSAL, 2);
    wallet_send(&coin).unwrap();
    assert_eq!(server.requests(BROADCAST), 3);
    assert_eq!(listings.load(Ordering::SeqCst), 1);
}

/// The guard of a wallet send: a server that gives no list says nothing about the input.
#[test]
fn a_wallet_send_is_not_repeated_when_the_list_fails() {
    let (coin, server) = fixed_coin();
    let server = Arc::new(server);
    let listings = before_the_check(&server, |server| server.set_error(LIST, "internal error"));
    server.set_error(BROADCAST, BARE_REFUSAL);

    let text = error_text(wallet_send(&coin).unwrap_err());

    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(listings.load(Ordering::SeqCst), 2, "the check asked the server");
    assert!(!text.contains(CLAUSE_PREFIX), "{text}");
}

/// The guard is asked again before the second step; a retry was made, so its clause ends the error.
#[test]
fn a_wallet_send_is_not_repeated_again_when_its_input_is_gone_after_the_first_step() {
    let (coin, server) = fixed_coin();
    let server = Arc::new(server);
    let listings = Arc::new(AtomicUsize::new(0));
    let (changed, seen) = (server.clone(), listings.clone());
    ElectrumClient::list_unspent_with_p2pk.mock_safe(move |client, address, p2pk_script| {
        // The listing of the send, the check of the first attempt, the check of the first step.
        if seen.fetch_add(1, Ordering::SeqCst) == 2 {
            let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
            changed.set_scripthash_result(LIST, &p2pkh_hash, json!([]));
        }
        MockResult::Continue((client, address, p2pk_script))
    });
    server.set_error(BROADCAST, BARE_REFUSAL);

    let text = error_text(wallet_send(&coin).unwrap_err());

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    assert_eq!(listings.load(Ordering::SeqCst), 3);
    assert!(
        text.ends_with(&refused_again_clause(first_step_after(&txs[0], 1000))),
        "{text}"
    );
}

/// The guard of a wallet send: the change of this wallet's own recent transaction counts as unspent although the
/// server does not list it yet.
#[test]
fn a_wallet_send_of_its_own_unlisted_change_is_repeated() {
    let (coin, server) = fixed_coin();
    let first = wallet_send(&coin).unwrap();
    let change = change_of(&coin, &first);
    server.set_error_times(BROADCAST, BARE_REFUSAL, 1);

    wallet_send(&coin).unwrap();

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 3);
    for tx in &txs[1..] {
        assert_eq!(tx.inputs.len(), 1);
        assert_eq!(tx.inputs[0].previous_output, change.outpoint);
    }
}

/// The guard of a wallet send: an output locked by the wallet's public key is in the P2PK list only.
#[test]
fn a_wallet_send_of_a_p2pk_output_is_repeated() {
    let (coin, server) = fixed_coin();
    let (p2pkh_hash, p2pk_hash) = script_hashes_of_test_coin(false);
    server.set_scripthash_result(LIST, &p2pkh_hash, json!([]));
    server.set_scripthash_result(
        LIST,
        &p2pk_hash,
        json!([{"tx_hash": "02".repeat(32), "tx_pos": 0, "height": 10, "value": LISTED_VALUE}]),
    );
    server.set_error_times(BROADCAST, BARE_REFUSAL, 1);

    wallet_send(&coin).unwrap();

    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 2);
    assert_eq!(txs[1].inputs[0].previous_output.hash, H256::from([2; 32]));
}

/// The guard of a wallet send of an HD coin lists the address the send spends from.
#[test]
fn a_wallet_send_from_an_hd_address_is_repeated() {
    use super::hd_coin_swap_key_tests::{address_of, at_address, hd_fields_at, key_at};
    let (client, server) = electrum_client_over_stub(|server| server.set_result(BROADCAST, json!("ab".repeat(32))));
    let mut fields = hd_fields_at(at_address(1));
    fields.rpc_client = UtxoRpcClientEnum::Electrum(client);
    let key = key_at(1);
    let script_hash = |script: &Script| hex::encode(electrum_script_hash(script));
    let p2pkh = Builder::build_p2pkh(&address_of(&fields, &key).hash);
    server.set_scripthash_result(
        LIST,
        &script_hash(&p2pkh),
        json!([{"tx_hash": "01".repeat(32), "tx_pos": 0, "height": 10, "value": LISTED_VALUE}]),
    );
    server.set_scripthash_result(LIST, &script_hash(&Builder::build_p2pk(key.public())), json!([]));
    server.set_error_times(BROADCAST, BARE_REFUSAL, 1);

    wallet_send(&utxo_coin_from_fields(fields)).unwrap();

    assert_eq!(server.requests(BROADCAST), 2);
}

/// T38.6.6o.3: a refusal with another text leads to one broadcast, no estimate request and no clause.
#[test]
fn t38_6_6o_3_another_refusal_text_is_not_retried() {
    for text in [
        "txn-mempool-conflict",
        "insufficient priority",
        "insufficient fee, rejecting replacement abab, less fees than conflicting txs; 1 < 2",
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

    // No named minimum and an estimate that is not above the rate used: the two steps are made without it.
    let (coin, server) = fixed_coin();
    server.set_result(ESTIMATE, json!(0.000005));
    server.set_error(BROADCAST, "mempool min fee not met");
    let err = block_on(send_outputs_from_my_address_impl(coin.clone(), vec![to_other()])).unwrap_err();
    let txs = broadcast_txs(&server);
    assert_eq!(txs.len(), 3);
    assert_eq!(
        LISTED_VALUE - outputs_sum(&txs[1]),
        built_fee_at(&coin, first_step_after(&txs[0], 1000), &txs[1])
    );
    assert!(error_text(err).ends_with(&refused_again_clause(10_000)));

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

/// The hash of the swap secret the refunds below are called with ([`the_four_spends`]).
const SECRET_HASH: [u8; 20] = [8; 20];

/// The redeem script of the payment both refunds spend: the test's key is on either side of it.
fn refund_redeem_script(key: &Key) -> Script {
    let public = Public::from_slice(&key.public).unwrap();
    payment_script(TIME_LOCK, &SECRET_HASH, &public, &public)
}

/// A payment transaction whose output 0 is locked by the P2SH script of `redeem_script`.
fn p2sh_payment(redeem_script: &Script) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.outputs.push(TransactionOutput {
        value: HTLC_VALUE,
        script_pubkey: Builder::build_p2sh(&dhash160(redeem_script).into()).to_bytes(),
    });
    tx
}

/// The two refunds of [`the_four_spends`].
fn the_two_refunds() -> [(&'static str, Spend); 2] {
    let [_, _, taker, maker] = the_four_spends();
    [taker, maker]
}

/// The two claims of [`the_four_spends`].
fn the_two_claims() -> [(&'static str, Spend); 2] {
    let [maker, taker, _, _] = the_four_spends();
    [maker, taker]
}

/// The guard of each refund after the text `insufficient fee` alone: the refund is sent again while the server
/// lists the payment, and only then.
#[test]
fn each_refund_is_repeated_only_while_its_payment_is_unspent() {
    mock_locktime();
    for (what, refund) in the_two_refunds() {
        let run = |listed: Option<Json>| {
            let (coin, server) = fixed_coin();
            let key = coin_key(&coin);
            let payment = p2sh_payment(&refund_redeem_script(&key));
            let script: Script = payment.outputs[0].script_pubkey.clone().into();
            let script_hash = hex::encode(electrum_script_hash(&script));
            match listed {
                Some(listed) => server.set_scripthash_result(LIST, &script_hash, listed),
                None => server.set_error(LIST, "internal error"),
            }
            server.set_error_times(BROADCAST, BARE_REFUSAL, 2);
            let sent = block_on(refund(&coin, &serialize(&payment).take(), &key).compat());
            let asked = server.request_params(LIST).contains(&json!([script_hash]));
            assert!(asked, "{what}: the list of the HTLC script is asked");
            (sent, broadcast_txs(&server))
        };
        let payment_hash = {
            let (coin, _server) = fixed_coin();
            p2sh_payment(&refund_redeem_script(&coin_key(&coin))).hash()
        };
        let entry = |hash: H256, pos: u32| json!({"tx_hash": hash.reversed().to_string(), "tx_pos": pos, "height": 0, "value": HTLC_VALUE});

        // Unspent: both steps are made.
        let (sent, txs) = run(Some(json!([entry(payment_hash, 0)])));
        assert!(sent.is_ok(), "{what}");
        assert_eq!(txs.len(), 3, "{what}");
        assert_eq!(txs[2].outputs[0].value, HTLC_VALUE - 4_960, "{what}");

        // Spent in the mempool (the script may hold other outputs), or no answer: one broadcast, today's text.
        for listed in [
            Some(json!([])),
            Some(json!([entry(payment_hash, 1), entry(H256::from([3; 32]), 0)])),
            None,
        ] {
            let (sent, txs) = run(listed.clone());
            let text = error_text(sent.unwrap_err());
            assert_eq!(txs.len(), 1, "{what} {listed:?}");
            assert!(text.contains("66: insufficient fee"), "{what}: {text}");
            assert!(!text.contains(CLAUSE_PREFIX), "{what}: {text}");
        }
    }
}

/// The guard of each refund over a native node: the list of the payment's P2SH address from confirmation zero.
#[test]
fn each_refund_over_a_native_node_asks_for_the_payment_from_confirmation_zero() {
    mock_locktime();
    for (what, refund) in the_two_refunds() {
        for listed in [true, false] {
            let coin = utxo_coin_for_test(UtxoRpcClientEnum::Native(native_client_for_test()), None, false);
            let key = coin_key(&coin);
            let redeem_script = refund_redeem_script(&key);
            let payment = p2sh_payment(&redeem_script);
            let address = Address {
                prefix: coin.as_ref().conf.p2sh_addr_prefix,
                t_addr_prefix: coin.as_ref().conf.p2sh_t_addr_prefix,
                hash: dhash160(&redeem_script).into(),
                checksum_type: coin.as_ref().conf.checksum_type,
                hrp: None,
                addr_format: UtxoAddressFormat::Standard,
            }
            .to_string();
            let unspents: Vec<_> = listed
                .then(|| NativeUnspent {
                    txid: payment.hash().reversed().into(),
                    vout: 0,
                    address: address.clone(),
                    account: None,
                    script_pub_key: BytesJson::default(),
                    amount: "0.002".into(),
                    confirmations: 1,
                    spendable: false,
                })
                .into_iter()
                .collect();
            NativeClient::list_unspent_impl.mock_safe(move |_, min_conf, _, addresses| {
                assert_eq!((min_conf, addresses), (0, vec![address.clone()]));
                MockResult::Return(Box::new(futures01::future::ok(unspents.clone())))
            });
            let broadcasts = Arc::new(AtomicUsize::new(0));
            let seen = broadcasts.clone();
            NativeClient::send_transaction.mock_safe(move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                let refusal = UtxoRpcError::Internal("66: insufficient fee".to_owned());
                MockResult::Return(Box::new(futures01::future::err(refusal.into())))
            });

            block_on(refund(&coin, &serialize(&payment).take(), &key).compat()).unwrap_err();

            let expected = if listed { 3 } else { 1 };
            assert_eq!(broadcasts.load(Ordering::SeqCst), expected, "{what} {listed}");
        }
    }
}

/// Each claim is sent again after the text `insufficient fee` alone without any check. At the first step it pays
/// the normal rate of a whole kilobyte although it is priced at 496 bytes.
#[test]
fn each_claim_is_repeated_without_a_check() {
    mock_locktime();
    for (what, claim) in the_two_claims() {
        let (coin, server) = coin_with(TxFee::FixedPerKb(10_000), MinFeeRetry::new(true), None);
        let key = coin_key(&coin);
        server.set_error(LIST, "internal error");
        server.set_error_times(BROADCAST, BARE_REFUSAL, 2);

        block_on(claim(&coin, &payment_tx_bytes(HTLC_VALUE), &key).compat()).expect(what);

        let paid: Vec<u64> = broadcast_txs(&server)
            .iter()
            .map(|tx| HTLC_VALUE - tx.outputs[0].value)
            .collect();
        assert_eq!(paid.len(), 3, "{what}");
        assert_eq!(paid[0], 4_960, "{what}");
        assert!(paid[1] >= 10_000 && paid[1] < paid[2], "{what}: {paid:?}");
        assert_eq!(paid[2], 49_600, "{what}");
        assert_eq!(server.requests(LIST), 0, "{what}");
    }
}

/// A step of a spend that would leave less than the dust amount ends it: the second step is not tried after the
/// first, and the first refusal after it is the one of the error.
#[test]
fn a_step_that_would_leave_less_than_the_dust_amount_ends_a_spend() {
    mock_locktime();
    for (what, claim) in the_two_claims() {
        // The fee at the normal rate is 496, at the limit 4,960, and at the first step between 1,000 and 2,000.
        for (value, broadcasts) in [(2_000, 1), (5_000, 2)] {
            let (coin, server) = fixed_coin();
            let key = coin_key(&coin);
            server.set_error(BROADCAST, BARE_REFUSAL);

            let err = block_on(claim(&coin, &payment_tx_bytes(value), &key).compat()).unwrap_err();

            assert_eq!(server.requests(BROADCAST), broadcasts, "{what} {value}");
            let text = error_text(err);
            assert!(
                text.ends_with(&clause_text("the raised fee would leave less than the dust amount")),
                "{what} {value}: {text}"
            );
        }
    }
}

/// CRD ch.51 T47 with the two steps: each transaction is handed over before its broadcast, then its outcome.
#[test]
fn a_spend_refused_at_the_first_step_too_hands_over_three_transactions() {
    mock_locktime();
    let payment = payment_tx_bytes(HTLC_VALUE);
    for (what, claim) in the_two_claims() {
        let (coin, server) = fixed_coin();
        server.set_error_code(1);
        server.set_error_times(BROADCAST, BARE_REFUSAL, 2);
        let (sent, broadcast, events) = watched_spend(claim, &coin, Arc::new(server), &payment);
        assert_eq!(broadcast.len(), 3, "{what}");
        assert_eq!(sent, Ok(broadcast[2].clone()), "{what}");
        assert_eq!(events.len(), 6, "{what}: {events:?}");
        for (index, tx) in broadcast.iter().enumerate() {
            assert_eq!(events[2 * index], format!("built {tx} ({index} broadcasts)"), "{what}");
        }
        for outcome in [&events[1], &events[3]] {
            assert!(
                outcome.starts_with("Refused(") && outcome.contains("insufficient fee"),
                "{what}: {outcome}"
            );
        }
        assert_eq!(events[5], "Accepted", "{what}");
    }
}
