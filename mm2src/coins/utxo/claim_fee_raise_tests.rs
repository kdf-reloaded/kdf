//! Plan `legacy-claim-finality-and-fee-raise`, part 4, for the UTXO coin side, against a scripted Electrum server:
//! which coins build a replaceable claim (the maintainer's decision of 2026-12-31: every coin but KMD and a coin of the
//! BCH protocol type, with no key), the claim they build, and the replacement of a pending claim. No wait and no
//! network.

use super::order_posting_latency::script_hashes_of_test_coin;
use super::*;
use crate::eth::alloy_compat::transport::test_support::{captured_log_lines_of_this_thread, install_log_capture};
use crate::utxo::bch::{bch_coin_over_fields_for_test, BchCoin};
use crate::utxo::claim_fee_raise::{named_minimum_rate, raised_by_step, SEQUENCE_REPLACEABLE};
use crate::utxo::min_fee_retry::MinFeeRetry;
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::utxo_builder::{UnrecognisedEnumPolicy, UtxoConfError};
use crate::utxo::utxo_common::{read_utxo_tx, SignatureRefusal};
use crate::{ClaimReplacement, LegacyClaimant, PendingClaimReplacement};
use chain::constants::SEQUENCE_FINAL;

const BROADCAST: &str = "blockchain.transaction.broadcast";
const GET_TX: &str = "blockchain.transaction.get";
const LIST: &str = "blockchain.scripthash.listunspent";
const TIME_LOCK: u32 = 1_700_000_000;
const SECRET: [u8; 32] = [7; 32];
const HTLC_VALUE: u64 = 1_000_000;
const UNKNOWN: &str = "No such mempool or blockchain transaction";

/// A coin over a scripted server at `rate` base units per kilobyte, with the flag `replaceable` that the activation
/// sets from the coin (`false` as for KMD and a coin of the BCH protocol type) and the dust `dust`. The server lists no
/// unspent output, takes every broadcast and answers nothing readable for a transaction asked for by its id, unless a
/// test scripts otherwise.
fn coin_with(rate: u64, replaceable: bool, dust: u64) -> (UtxoStandardCoin, StubServer) {
    let (fields, server) = stub_fields(rate, replaceable, dust);
    (utxo_coin_from_fields(fields), server)
}

/// The fields of [`coin_with`], and its server.
fn stub_fields(rate: u64, replaceable: bool, dust: u64) -> (UtxoCoinFields, StubServer) {
    let (p2pkh_hash, p2pk_hash) = script_hashes_of_test_coin(false);
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_scripthash_result(LIST, &p2pkh_hash, json!([]));
        server.set_scripthash_result(LIST, &p2pk_hash, json!([]));
        server.set_result(BROADCAST, json!("ab".repeat(32)));
    });
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(rate);
    fields.conf.min_fee_retry = MinFeeRetry::new(true);
    fields.conf.claim_replaceable = replaceable;
    fields.dust_amount = dust;
    (fields, server)
}

fn gated_coin() -> (UtxoStandardCoin, StubServer) { coin_with(1000, true, 1000) }

/// `p2sh_tx_locktime` asks the chain for its median time; the tests give the HTLC lock time back instead.
fn mock_locktime() {
    UtxoStandardCoin::p2sh_tx_locktime
        .mock_safe(|_, lock_time| MockResult::Return(Box::pin(futures::future::ok(lock_time))));
}

struct Key {
    public: Vec<u8>,
    secret: Vec<u8>,
}

/// The key of the test coins (every test coin has the same one), on both sides of the HTLC.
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

fn utxo_tx(tx: TransactionEnum) -> UtxoTx {
    match tx {
        TransactionEnum::UtxoTx(tx) => tx,
        _ => panic!("expected a UTXO transaction"),
    }
}

/// The claim `claimant` builds on `coin` for a payment of `value`, as the swap sends it.
fn claim_of(coin: &UtxoStandardCoin, claimant: LegacyClaimant, value: u64) -> UtxoTx {
    mock_locktime();
    let key = coin_key(coin);
    let payment = payment_tx_bytes(value);
    let fut = match claimant {
        LegacyClaimant::Maker => {
            coin.send_maker_spends_taker_payment(&payment, TIME_LOCK, &key.public, &SECRET, &key.secret, &None)
        },
        LegacyClaimant::Taker => {
            coin.send_taker_spends_maker_payment(&payment, TIME_LOCK, &key.public, &SECRET, &key.secret, &None)
        },
    };
    utxo_tx(block_on(fut.compat()).expect("the claim is sent"))
}

fn claim(coin: &UtxoStandardCoin) -> UtxoTx { claim_of(coin, LegacyClaimant::Taker, HTLC_VALUE) }

fn txid_hex(tx: &UtxoTx) -> String { format!("{:?}", tx.hash().reversed()) }

/// The server shows `tx` with `confirmations` when asked for it by its id.
fn show(server: &StubServer, tx: &UtxoTx, confirmations: u32) {
    server.set_params_result(
        GET_TX,
        json!([txid_hex(tx), true]),
        json!({
            "hex": hex::encode(serialize(tx).take()),
            "txid": txid_hex(tx),
            "version": 1,
            "locktime": 0,
            "vin": [],
            "vout": [],
            "confirmations": confirmations,
        }),
    );
}

/// The server answers that it does not know `tx`, as an Electrum server whose node does not hold it does.
fn show_unknown(server: &StubServer, tx: &UtxoTx) {
    server.set_params_error(
        GET_TX,
        json!([txid_hex(tx), true]),
        json!({"code": 2, "message": UNKNOWN}),
    );
}

/// The server lists the outputs 0 of `txs` as unspent outputs of the coin's address.
fn list_outputs_of(server: &StubServer, txs: &[&UtxoTx]) {
    let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
    let listed: Vec<Json> = txs
        .iter()
        .map(|tx| json!({"tx_hash": txid_hex(tx), "tx_pos": 0, "height": 0, "value": tx.outputs[0].value}))
        .collect();
    server.set_scripthash_result(LIST, &p2pkh_hash, json!(listed));
}

/// Every transaction the server was asked to broadcast, in order.
fn broadcast_txs(server: &StubServer) -> Vec<UtxoTx> {
    server
        .request_params(BROADCAST)
        .iter()
        .map(|params| read_utxo_tx(&hex::decode(params[0].as_str().unwrap()).unwrap()).unwrap())
        .collect()
}

/// The fee of the claim `tx` of the payment of `claimed`.
fn fee_of(tx: &UtxoTx, claimed: u64) -> u64 { claimed - tx.outputs[0].value }

/// The input script of `tx` without the push of its signature: the script data and the redeem script.
fn script_sig_tail(tx: &UtxoTx) -> Vec<u8> {
    let script_sig: &[u8] = &tx.inputs[0].script_sig;
    script_sig[1 + usize::from(script_sig[0])..].to_vec()
}

/// The size of `tx` with the longest signature push (73 bytes) in place of its own.
fn size_at_longest_signature(tx: &UtxoTx) -> u64 {
    let push = 1 + usize::from(tx.inputs[0].script_sig[0]);
    (serialize(tx).len() - push + 73) as u64
}

/// Calls the replacement of `coin` for the claim of the payment of `claimed` with the held `variants`, oldest first.
fn replace(coin: &UtxoStandardCoin, claimed: u64, variants: &[&UtxoTx], floor: Option<&UtxoTx>) -> ClaimReplacement {
    block_on(replace_from(coin, claimed, variants, floor, None))
}

/// [`replace`] as a future, with the minimum the nodes named last, in base units per kilobyte.
async fn replace_from(
    coin: &UtxoStandardCoin,
    claimed: u64,
    variants: &[&UtxoTx],
    floor: Option<&UtxoTx>,
    named_min_rate: Option<u64>,
) -> ClaimReplacement {
    let key = coin_key(coin);
    let payment = payment_tx_bytes(claimed);
    let variants: Vec<Vec<u8>> = variants.iter().map(|tx| serialize(*tx).take()).collect();
    let floor = floor.map(|tx| serialize(tx).take());
    let amount = BigDecimal::from(claimed) / BigDecimal::from(100_000_000);
    coin.replace_pending_legacy_claim(PendingClaimReplacement {
        claimant: LegacyClaimant::Taker,
        payment_tx: &payment,
        time_lock: TIME_LOCK,
        other_pub: &key.public,
        secret: &SECRET,
        htlc_privkey: &key.secret,
        swap_contract_address: &None,
        variants: &variants,
        first_variant: &variants[0],
        fee_floor: floor.as_deref(),
        named_min_rate,
        claimed_amount: &amount,
    })
    .await
}

fn sent_tx(answer: ClaimReplacement) -> UtxoTx {
    match answer {
        ClaimReplacement::Sent { tx, nonce: None, fee } => {
            let tx = utxo_tx(tx);
            assert_eq!(fee, format!("fee {} base units", fee_of(&tx, HTLC_VALUE)));
            tx
        },
        other => panic!("expected a sent replacement, got {other:?}"),
    }
}

fn conf_of(ticker: &str, extra: Json, policy: UnrecognisedEnumPolicy) -> Result<UtxoCoinConf, UtxoConfError> {
    let params: UtxoActivationParams = serde_json::from_value(json!({ "mode": { "rpc": "Native" } })).unwrap();
    let mut conf = json!({"coin": ticker, "pubtype": 60, "p2shtype": 85, "wiftype": 188, "txfee": 1000});
    if let Json::Object(extra) = extra {
        for (key, value) in extra {
            conf[key] = value;
        }
    }
    UtxoConfBuilder::new(&conf, &params, ticker)
        .with_unrecognised_enum_policy(policy)
        .build()
        .map_err(|e| e.into_inner())
}

/// The entry of a coin of the BCH protocol type.
fn bch_entry() -> Json { json!({"protocol": {"type": "BCH", "protocol_data": {"slp_prefix": "simpleledger"}}}) }

/// The flag the activation of the coin `ticker` with the entry `extra` sets.
fn replaceable_after_activation(ticker: &str, extra: Json) -> bool {
    conf_of(ticker, extra, UnrecognisedEnumPolicy::Fail)
        .expect("the coin activates")
        .claim_replaceable
}

/// The maintainer's decision of 2026-12-31: with no key, a standard UTXO coin and QTUM build replaceable claims, KMD
/// and a coin of the BCH protocol type do not; the activation with the fallback policy and the callers that read only
/// address fields decide alike.
#[test]
fn the_coin_itself_says_whether_its_claims_are_replaceable() {
    assert!(replaceable_after_activation("RIC", json!({})));
    assert!(replaceable_after_activation(
        "QTUM",
        json!({"protocol": {"type": "QTUM"}})
    ));
    assert!(!replaceable_after_activation("KMD", json!({})));
    assert!(!replaceable_after_activation("BCH", bch_entry()));
    for policy in [UnrecognisedEnumPolicy::WarnAndFallBack, UnrecognisedEnumPolicy::NotUsed] {
        assert!(conf_of("RIC", json!({}), policy).unwrap().claim_replaceable);
        assert!(!conf_of("KMD", json!({}), policy).unwrap().claim_replaceable);
    }
}

/// Decision 4 of 2026-12-31: an entry that still carries `claim_replaceable`, `false`, `true` or a value that is no
/// boolean, activates as without it (mutation: the key read again as an opt-out), and its claims signal. Each such
/// activation writes one debug line that names the key and the ticker; one without the key and a caller that reads
/// only address fields write none. KMD with the key activates too and stays final.
#[test]
fn an_entry_with_the_former_key_activates_as_without_it() {
    let capturing = install_log_capture();
    let lines_naming = |ticker: &str| {
        let named = format!("{ticker}: the coin entry's 'claim_replaceable' is ignored");
        captured_log_lines_of_this_thread()
            .iter()
            .filter(|line| line.contains(&named))
            .count()
    };
    let expected = usize::from(capturing);
    for (ticker, value) in [("RICF", json!(false)), ("RICT", json!(true)), ("RICX", json!("x"))] {
        let conf = conf_of(
            ticker,
            json!({ "claim_replaceable": value }),
            UnrecognisedEnumPolicy::Fail,
        )
        .unwrap();
        assert!(conf.claim_replaceable, "{ticker}");
        assert_eq!(lines_naming(ticker), expected, "{ticker}");

        let (mut fields, _server) = stub_fields(1000, false, 1000);
        fields.conf.claim_replaceable = conf.claim_replaceable;
        let tx = claim(&utxo_coin_from_fields(fields));
        assert_eq!(tx.inputs[0].sequence, SEQUENCE_REPLACEABLE, "{ticker}");
        assert_eq!(tx.lock_time, 0, "{ticker}");
    }
    assert!(!replaceable_after_activation("KMD", json!({"claim_replaceable": true})));
    assert_eq!(lines_naming("KMD"), expected);

    conf_of("RICN", json!({}), UnrecognisedEnumPolicy::Fail).unwrap();
    assert_eq!(lines_naming("RICN"), 0);
    conf_of(
        "RICA",
        json!({"claim_replaceable": true}),
        UnrecognisedEnumPolicy::NotUsed,
    )
    .unwrap();
    assert_eq!(lines_naming("RICA"), 0);
}

/// The key of a coin, on both sides of the HTLC.
fn key_of(fields: &UtxoCoinFields) -> Key {
    let key_pair = fields.priv_key_policy.key_pair_or_err().unwrap();
    Key {
        public: key_pair.public().to_vec(),
        secret: key_pair.private().secret.to_vec(),
    }
}

/// Both claims `coin` builds for a payment of [`HTLC_VALUE`] whose HTLC has the lock time `time_lock`.
fn claims_on<T: SwapOps + AsRef<UtxoCoinFields>>(coin: &T, time_lock: u32) -> Vec<UtxoTx> {
    let key = key_of(coin.as_ref());
    let payment = payment_tx_bytes(HTLC_VALUE);
    let maker = coin.send_maker_spends_taker_payment(&payment, time_lock, &key.public, &SECRET, &key.secret, &None);
    let taker = coin.send_taker_spends_maker_payment(&payment, time_lock, &key.public, &SECRET, &key.secret, &None);
    [maker, taker]
        .into_iter()
        .map(|fut| utxo_tx(block_on(fut.compat()).expect("the claim is sent")))
        .collect()
}

/// The fields of the coin `ticker` with the entry `extra` over a scripted server, with the flag its activation sets.
fn fields_of_kind(ticker: &str, extra: Json) -> (UtxoCoinFields, StubServer) {
    let (mut fields, server) = stub_fields(1000, false, 1000);
    fields.conf.claim_replaceable = replaceable_after_activation(ticker, extra);
    fields.conf.ticker = ticker.to_owned();
    (fields, server)
}

/// The claim form per coin kind, with no key: a standard UTXO coin and QTUM signal with the lock time 0 and raise a
/// pending claim's fee (mutation: the coin made final); a coin of the BCH protocol type keeps the final sequence and
/// the lock time its `p2sh_tx_locktime` gives (mutation: BCH made signalling), and raises nothing.
#[test]
fn the_claim_form_per_coin_kind() {
    let (fields, _server) = fields_of_kind("RIC", json!({}));
    let coin = utxo_coin_from_fields(fields);
    assert!(coin.raises_pending_claim_fee());
    mock_locktime();
    for tx in claims_on(&coin, TIME_LOCK) {
        assert_eq!((tx.inputs[0].sequence, tx.lock_time), (0xffff_fffd, 0));
    }

    let (fields, _server) = fields_of_kind("QTUM", json!({"protocol": {"type": "QTUM"}}));
    let coin = QtumCoin::from(UtxoArc::new(fields));
    assert!(coin.raises_pending_claim_fee());
    for tx in claims_on(&coin, TIME_LOCK) {
        assert_eq!((tx.inputs[0].sequence, tx.lock_time), (0xffff_fffd, 0));
    }

    let (mut fields, _server) = fields_of_kind("BCH", bch_entry());
    fields.conf.overwintered = false;
    fields.conf.zcash = false;
    fields.conf.tx_version = 1;
    fields.conf.version_group_id = 0;
    fields.conf.consensus_branch_id = 0;
    fields.conf.fork_id = 0x40;
    fields.conf.signature_version = SignatureVersion::ForkId;
    let coin = bch_coin_over_fields_for_test(fields);
    assert!(!coin.raises_pending_claim_fee());
    BchCoin::p2sh_tx_locktime
        .mock_safe(|_, lock_time| MockResult::Return(Box::pin(futures::future::ok(lock_time + 1))));
    for tx in claims_on(&coin, TIME_LOCK) {
        assert_eq!((tx.inputs[0].sequence, tx.lock_time), (SEQUENCE_FINAL, TIME_LOCK + 1));
    }
}

/// KMD, with no key, keeps the claim of today until the maintainer decides its form: the final sequence and the lock
/// time of the KMD rule, the HTLC's lock time or, when that is older, an hour before now plus twice 777 seconds
/// (mutation: KMD made signalling). It raises nothing and replaces no pending claim.
#[test]
fn a_kmd_claim_stays_final_with_its_lock_time_and_is_not_raised() {
    let (fields, server) = fields_of_kind("KMD", json!({}));
    let coin = utxo_coin_from_fields(fields);
    assert!(!coin.raises_pending_claim_fee());

    let future_lock = (now_ms() / 1000) as u32 + 100_000;
    for tx in claims_on(&coin, future_lock) {
        assert_eq!((tx.inputs[0].sequence, tx.lock_time), (SEQUENCE_FINAL, future_lock));
    }
    let before = (now_ms() / 1000) as u32;
    let claims = claims_on(&coin, TIME_LOCK);
    let after = (now_ms() / 1000) as u32;
    for tx in &claims {
        assert_eq!(tx.inputs[0].sequence, SEQUENCE_FINAL);
        let recent = (before - 3600 + 2 * 777)..=(after - 3600 + 2 * 777);
        assert!(recent.contains(&tx.lock_time), "{} not in {recent:?}", tx.lock_time);
    }

    let pending = &claims[1];
    show(&server, pending, 0);
    list_outputs_of(&server, &[pending]);
    let broadcasts = server.requests(BROADCAST);
    match replace(&coin, HTLC_VALUE, &[pending], None) {
        ClaimReplacement::NotSent(reason) => assert_eq!(reason, "the coin does not replace a pending claim"),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.requests(BROADCAST), broadcasts);
}

/// Tests 1 and 7: on a gated coin both claims (the first one, the resend and the recovery all go through these two
/// builders) signal replaceability with the lock time 0 (mutations a and b); on a coin whose claims stay final (KMD, a
/// coin of the BCH protocol type) they keep the final sequence and the HTLC lock time, and the gate is off.
#[test]
fn a_claim_of_a_gated_coin_signals_replaceability_with_lock_time_zero() {
    for claimant in [LegacyClaimant::Maker, LegacyClaimant::Taker] {
        let (gated, _server) = gated_coin();
        assert!(gated.raises_pending_claim_fee());
        let tx = claim_of(&gated, claimant, HTLC_VALUE);
        assert_eq!(tx.inputs.len(), 1);
        assert_eq!(tx.inputs[0].sequence, 0xffff_fffd, "{claimant:?}");
        assert_eq!(tx.lock_time, 0, "{claimant:?}");

        let (plain, _server) = coin_with(1000, false, 1000);
        assert!(!plain.raises_pending_claim_fee());
        let tx = claim_of(&plain, claimant, HTLC_VALUE);
        assert_eq!(tx.inputs[0].sequence, SEQUENCE_FINAL, "{claimant:?}");
        assert_eq!(tx.lock_time, TIME_LOCK, "{claimant:?}");
    }
}

/// Test 1: a refund of a gated coin keeps the sequence and the lock time of a coin whose claims stay final.
#[test]
fn a_refund_of_a_gated_coin_keeps_the_final_sequence_and_its_lock_time() {
    mock_locktime();
    let (coin, _server) = gated_coin();
    let key = coin_key(&coin);
    let payment = payment_tx_bytes(HTLC_VALUE);
    for refund in [
        coin.send_taker_refunds_payment(&payment, TIME_LOCK, &key.public, &[8; 20], &key.secret, &None),
        coin.send_maker_refunds_payment(&payment, TIME_LOCK, &key.public, &[8; 20], &key.secret, &None),
    ] {
        let tx = utxo_tx(block_on(refund.compat()).unwrap());
        assert_eq!(tx.inputs[0].sequence, SEQUENCE_FINAL - 1);
        assert_eq!(tx.lock_time, TIME_LOCK);
    }
}

/// Test 2: the replacement spends the same input with the same script data, redeem script, sequence and lock time,
/// pays the same address, and only its value is lower; its fee is the pending fee plus the incremental relay fee of
/// its size, which is the largest of the three here (mutation c).
#[test]
fn a_replacement_changes_only_the_value_and_pays_the_rule_four_minimum() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);

    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));

    assert_eq!(broadcast_txs(&server).last(), Some(&replacement));
    assert_eq!(replacement.inputs.len(), 1);
    assert_eq!(replacement.inputs[0].previous_output, pending.inputs[0].previous_output);
    assert_eq!(replacement.inputs[0].sequence, SEQUENCE_REPLACEABLE);
    assert_eq!(replacement.lock_time, 0);
    assert_eq!(script_sig_tail(&replacement), script_sig_tail(&pending));
    assert_eq!(replacement.outputs.len(), 1);
    assert_eq!(replacement.outputs[0].script_pubkey, pending.outputs[0].script_pubkey);
    assert!(replacement.outputs[0].value < pending.outputs[0].value);

    let base = fee_of(&pending, HTLC_VALUE);
    let fee = fee_of(&replacement, HTLC_VALUE);
    let size = size_at_longest_signature(&replacement);
    // Rule 4 at one base unit per byte: the pending fee plus the size.
    assert_eq!(fee, base + size);
    assert!(fee >= base + serialize(&replacement).len() as u64);
    assert!(fee > raised_by_step(base));
}

/// Test 2: the step wins over rule 4 when the pending fee is high, and the coin's current fee wins when it is the
/// highest.
#[test]
fn the_step_or_the_current_fee_wins_where_it_is_the_largest() {
    // A pending claim built at 20,000 per kilobyte: its tenth is above the size.
    let (dear, _server) = coin_with(20_000, true, 1000);
    let pending = claim(&dear);
    let (coin, server) = gated_coin();
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));
    let base = fee_of(&pending, HTLC_VALUE);
    assert!(raised_by_step(base) > base + size_at_longest_signature(&replacement));
    assert_eq!(fee_of(&replacement, HTLC_VALUE), raised_by_step(base));

    // A pending claim built at 1,000 per kilobyte, replaced on a coin whose current rate is 5,000.
    let (cheap, _server) = gated_coin();
    let pending = claim(&cheap);
    let (coin, server) = coin_with(5_000, true, 1000);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));
    let base = fee_of(&pending, HTLC_VALUE);
    let fee = fee_of(&replacement, HTLC_VALUE);
    assert!(fee > base + size_at_longest_signature(&replacement));
    assert!(fee > raised_by_step(base));
    assert!(fee >= 5 * serialize(&replacement).len() as u64, "{fee}");
}

/// Test 3: a fee above a tenth of the claimed value, or an output below the dust, sends nothing (mutation d).
#[test]
fn a_fee_above_a_tenth_or_an_output_below_the_dust_is_not_sent() {
    // The claimed value is below ten times the replacement's fee.
    let (coin, server) = gated_coin();
    let pending = claim_of(&coin, LegacyClaimant::Taker, 8_000);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let broadcasts = server.requests(BROADCAST);
    assert!(matches!(
        replace(&coin, 8_000, &[&pending], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);

    // Within the cap, but the output would fall below the coin's dust.
    let (cheap, _server) = gated_coin();
    let pending = claim(&cheap);
    // The pending fee is 496 and the replacement's some 800: the output falls below a dust of all but 600.
    let (dusty, server) = coin_with(1000, true, HTLC_VALUE - 600);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    assert!(matches!(
        replace(&dusty, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert_eq!(server.requests(BROADCAST), 0);
    // The same coin with a dust below the output sends the replacement.
    let (coin, server) = gated_coin();
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));
}

/// The wallet of `coin` spends the output of the claim `tx` in its record of recently spent outputs.
fn spend_in_the_record(coin: &UtxoStandardCoin, tx: &UtxoTx) {
    let output = UnspentInfo {
        outpoint: OutPoint {
            hash: tx.hash(),
            index: 0,
        },
        value: tx.outputs[0].value,
        height: None,
        confirmation: UnspentConfirmation::Unconfirmed,
    };
    block_on(coin.as_ref().recently_spent_outpoints.lock()).add_spent(vec![output], [9; 32].into(), vec![]);
}

/// The fee of the replacement `answer` sent of the claim of a payment of `claimed`.
fn sent_fee(answer: ClaimReplacement, claimed: u64) -> u64 {
    match answer {
        ClaimReplacement::Sent { tx, .. } => fee_of(&utxo_tx(tx), claimed),
        other => panic!("expected a sent replacement, got {other:?}"),
    }
}

/// Fix F1c (mutation q): when the wanted fee is above a tenth of the claimed value and the tenth is enough for a
/// replacement, one version at exactly the tenth is sent; the next one could not displace it, so nothing is sent.
#[test]
fn a_fee_above_the_cap_is_sent_at_exactly_the_cap() {
    const CLAIMED: u64 = 9_000;
    let (cheap, _server) = gated_coin();
    let pending = claim_of(&cheap, LegacyClaimant::Taker, CLAIMED);
    // The current fee, five times the one the pending claim was built at, is above the cap of 900.
    let (coin, server) = coin_with(5_000, true, 1000);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    assert_eq!(sent_fee(replace(&coin, CLAIMED, &[&pending], None), CLAIMED), 900);

    let at_cap = broadcast_txs(&server).pop().unwrap();
    show(&server, &at_cap, 0);
    show_unknown(&server, &pending);
    list_outputs_of(&server, &[&at_cap]);
    assert!(matches!(
        replace(&coin, CLAIMED, &[&pending, &at_cap], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert_eq!(server.requests(BROADCAST), 1);
}

/// Fix F1c (mutation q): while the server holds no variant there is nothing to displace, so a version at the cap goes
/// out when the cap is above the pending fee, also where it would not cover the incremental relay fee.
#[test]
fn without_a_held_variant_a_version_at_the_cap_is_sent() {
    const CLAIMED: u64 = 8_000;
    let (cheap, _server) = gated_coin();
    let pending = claim_of(&cheap, LegacyClaimant::Taker, CLAIMED);
    let (coin, server) = coin_with(5_000, true, 1000);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    assert!(matches!(
        replace(&coin, CLAIMED, &[&pending], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert_eq!(server.requests(BROADCAST), 0);

    show_unknown(&server, &pending);
    assert_eq!(sent_fee(replace(&coin, CLAIMED, &[&pending], None), CLAIMED), 800);
}

const RELAY_FEE: &str = "blockchain.relayfee";

/// A gated coin at `rate` over the server of `stub_coin` that reads the minimum relay fee of the server.
fn coin_reading_the_relay_fee(stub_coin: &UtxoStandardCoin, rate: u64) -> UtxoStandardCoin {
    let mut fields = utxo_coin_fields_for_test(stub_coin.as_ref().rpc_client.clone(), None, false);
    fields.tx_fee = TxFee::FixedPerKb(rate);
    fields.conf.min_fee_retry = MinFeeRetry::new(true);
    fields.conf.claim_replaceable = true;
    fields.conf.force_min_relay_fee = true;
    fields.dust_amount = 1000;
    utxo_coin_from_fields(fields)
}

/// The fees are read before the outputs are checked, but a fee that could not be read is answered last: a spent output,
/// a held variant that is not replaceable and an output that is not listed win over it.
#[test]
fn an_unreadable_fee_is_answered_after_the_checks_of_the_outputs() {
    let (stub_coin, server) = gated_coin();
    let pending = claim(&stub_coin);
    server.set_error(RELAY_FEE, "busy");
    show(&server, &pending, 0);
    let broadcasts = server.requests(BROADCAST);
    let not_sent = |coin: &UtxoStandardCoin| match replace(coin, HTLC_VALUE, &[&pending], None) {
        ClaimReplacement::NotSent(reason) => reason,
        other => panic!("{other:?}"),
    };

    let coin = coin_reading_the_relay_fee(&stub_coin, 1000);
    assert!(not_sent(&coin).contains("not listed as unspent"));
    list_outputs_of(&server, &[&pending]);
    assert!(not_sent(&coin).contains("relay rate could not be read"));
    assert_eq!(server.requests(RELAY_FEE), 2);

    let (plain, _server) = coin_with(1000, false, 1000);
    let final_claim = claim(&plain);
    show(&server, &final_claim, 0);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&final_claim], None),
        ClaimReplacement::NotReplaceable { node_answered: false }
    ));

    spend_in_the_record(&coin, &pending);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::OutputSpent
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);
}

/// The sends of the wallet do not wait for the fee reads of a replacement: the record of spent outputs is not locked
/// while the server has not answered them.
#[test]
fn the_record_is_free_while_the_fees_are_read() {
    let (stub_coin, server) = gated_coin();
    let pending = claim(&stub_coin);
    server.set_result(RELAY_FEE, json!(0.00001));
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let coin = coin_reading_the_relay_fee(&stub_coin, 1000);
    let held = server.hold_next_reply(RELAY_FEE);
    let look_at_the_lock = async {
        while server.requests(RELAY_FEE) == 0 {
            Timer::sleep(0.005).await;
        }
        let free = coin.as_ref().recently_spent_outpoints.try_lock().is_some();
        held.release();
        free
    };
    let variants = [&pending];
    let replacement = replace_from(&coin, HTLC_VALUE, &variants, None, None);
    let (answer, free) = block_on(futures::future::join(replacement, look_at_the_lock));
    assert!(free, "the record is locked during the fee reads");
    sent_tx(answer);
}

/// Fix F1c: the minimum relay rate the server answers decides whether the cap is enough; once it has fallen the raise
/// goes through at the lower current fee.
#[test]
fn a_raise_at_the_cap_goes_through_once_the_fees_have_fallen() {
    const CLAIMED: u64 = 12_000;
    let (cheap, _server) = gated_coin();
    let pending = claim_of(&cheap, LegacyClaimant::Taker, CLAIMED);
    let (stub_coin, server) = gated_coin();
    let coin_at = |rate| coin_reading_the_relay_fee(&stub_coin, rate);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    server.set_result(RELAY_FEE, json!(0.00005));
    assert!(matches!(
        replace(&coin_at(5_000), CLAIMED, &[&pending], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert_eq!(server.requests(BROADCAST), 0);

    server.set_result(RELAY_FEE, json!(0.00001));
    let fee = sent_fee(replace(&coin_at(1_000), CLAIMED, &[&pending], None), CLAIMED);
    assert!(fee > fee_of(&pending, CLAIMED) && fee < 1_200, "{fee}");
}

/// Fix F1c with F3 (mutation q): the second replacement, at the minimum the refusal of the first one named, stays
/// under the cap too: at exactly the cap where the minimum allows it, and not sent where it does not.
#[test]
fn the_second_replacement_stays_under_the_cap() {
    const CLAIMED: u64 = 10_000;
    let (coin, server) = gated_coin();
    let pending = claim_of(&coin, LegacyClaimant::Taker, CLAIMED);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);
    server.set_error_times(BROADCAST, &refusal_naming(950), 1);
    assert_eq!(sent_fee(replace(&coin, CLAIMED, &[&pending], None), CLAIMED), 1_000);
    assert_eq!(server.requests(BROADCAST), before + 2);

    server.set_error_times(BROADCAST, &refusal_naming(1_100), 1);
    assert!(matches!(
        replace(&coin, CLAIMED, &[&pending], None),
        ClaimReplacement::AtCap { node_answered: true }
    ));
    assert_eq!(server.requests(BROADCAST), before + 3);
    for tx in broadcast_txs(&server) {
        assert!(fee_of(&tx, CLAIMED) <= CLAIMED / 10);
    }
}

/// Test 1a: the output of a variant spent in the wallet's record sends nothing and ends the raises of the run
/// (mutation h), also of an older variant that the server does not hold (mutation h2).
#[test]
fn an_output_spent_in_the_record_sends_nothing() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    spend_in_the_record(&coin, &pending);
    let broadcasts = server.requests(BROADCAST);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::OutputSpent
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);

    let (coin, server) = gated_coin();
    let (dear, _server) = coin_with(2_000, true, 1000);
    let newer = claim(&dear);
    show_unknown(&server, &pending);
    show(&server, &newer, 0);
    list_outputs_of(&server, &[&newer]);
    spend_in_the_record(&coin, &pending);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending, &newer], None),
        ClaimReplacement::OutputSpent
    ));
    assert_eq!(server.requests(BROADCAST), 0);
}

/// Fix F1a: a held variant whose output the server does not list as unspent sends nothing this time, and does not end
/// the raises of the run (mutation j): the state and the list may come from different servers. The next raise goes
/// through once the output is listed.
#[test]
fn a_held_variant_whose_output_is_not_listed_sends_nothing_this_time() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    let broadcasts = server.requests(BROADCAST);

    let answer = replace(&coin, HTLC_VALUE, &[&pending], None);
    assert!(matches!(answer, ClaimReplacement::NotSent(_)), "{answer:?}");
    assert_eq!(server.requests(BROADCAST), broadcasts);

    list_outputs_of(&server, &[&pending]);
    sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));
}

/// Test 1a: a child of an older held variant sends nothing, though the newest variant's output is listed (mutation
/// h2).
#[test]
fn a_child_of_an_older_held_variant_sends_nothing() {
    let (coin, server) = gated_coin();
    let older = claim(&coin);
    let (dear, _server) = coin_with(2_000, true, 1000);
    let newer = claim(&dear);
    assert_ne!(older.hash(), newer.hash());
    show(&server, &older, 0);
    show(&server, &newer, 0);
    list_outputs_of(&server, &[&newer]);
    let broadcasts = server.requests(BROADCAST);

    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&older, &newer], None),
        ClaimReplacement::NotSent(_)
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);

    // With the older output listed too, the raise goes on.
    list_outputs_of(&server, &[&older, &newer]);
    sent_tx(replace(&coin, HTLC_VALUE, &[&older, &newer], None));
}

/// Test 1a: a backend that holds only an older variant, or none, with nothing spent: the raise goes on, from the
/// highest fee of the variants.
#[test]
fn a_backend_holding_an_older_variant_or_none_lets_the_raise_go_on() {
    let (coin, server) = gated_coin();
    let older = claim(&coin);
    let (dear, _server) = coin_with(2_000, true, 1000);
    let newer = claim(&dear);
    show(&server, &older, 0);
    show_unknown(&server, &newer);
    list_outputs_of(&server, &[&older]);
    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&older, &newer], None));
    let base = fee_of(&newer, HTLC_VALUE);
    assert_eq!(
        fee_of(&replacement, HTLC_VALUE),
        base + size_at_longest_signature(&replacement)
    );

    // No variant held: the list is not even read.
    let (coin, server) = gated_coin();
    show_unknown(&server, &older);
    show_unknown(&server, &newer);
    sent_tx(replace(&coin, HTLC_VALUE, &[&older, &newer], None));
    assert_eq!(server.requests(LIST), 0);
}

/// Test 1a: an answer that cannot be read sends nothing, and the schedule is kept.
#[test]
fn an_unreadable_answer_sends_nothing() {
    // The state of the variant.
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    let broadcasts = server.requests(BROADCAST);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::NotSent(_)
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);

    // The list of unspent outputs.
    show(&server, &pending, 0);
    server.set_error(LIST, "busy");
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::NotSent(_)
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);
}

/// A variant in a block sends nothing and is answered.
#[test]
fn a_mined_variant_is_answered() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 1);
    let broadcasts = server.requests(BROADCAST);
    match replace(&coin, HTLC_VALUE, &[&pending], None) {
        ClaimReplacement::Mined(tx) => assert_eq!(utxo_tx(tx), pending),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.requests(BROADCAST), broadcasts);
}

/// Test 4: the answers of the broadcast; after a refusal for the fee, the next attempt raises from the refused fee.
#[test]
fn the_answers_of_the_broadcast_are_told_apart() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);

    server.set_error(BROADCAST, "txn-already-known");
    sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));

    server.set_error(
        BROADCAST,
        "insufficient fee, rejecting replacement 1234; new feerate too low",
    );
    let refused = match replace(&coin, HTLC_VALUE, &[&pending], None) {
        ClaimReplacement::RefusedForFee {
            tx,
            named_min_rate: None,
        } => utxo_tx(tx),
        other => panic!("{other:?}"),
    };
    server.clear_error(BROADCAST);
    let next = sent_tx(replace(&coin, HTLC_VALUE, &[&pending], Some(&refused)));
    let refused_fee = fee_of(&refused, HTLC_VALUE);
    assert_eq!(
        fee_of(&next, HTLC_VALUE),
        refused_fee + size_at_longest_signature(&next)
    );

    for (answer, what) in [
        ("bad-txns-inputs-missingorspent", "missing or spent"),
        ("Missing inputs", "missing or spent"),
        ("unexpected answer from 10.0.0.1", "other"),
    ] {
        server.set_error(BROADCAST, answer);
        match replace(&coin, HTLC_VALUE, &[&pending], None) {
            ClaimReplacement::NotTaken(text) => {
                assert!(!text.contains("10.0.0.1") && !text.contains(answer), "{what}: {text}")
            },
            other => panic!("{what}: {other:?}"),
        }
    }

    server.set_error(BROADCAST, "txn-mempool-conflict (code 18): non-BIP125-replaceable");
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::NotReplaceable { node_answered: true }
    ));
}

/// A held variant that does not signal replaceability (a final claim, as one sent before the maintainer's decision of
/// 2026-12-31) is not replaced.
#[test]
fn a_held_variant_without_the_signal_is_not_replaced() {
    let (plain, _server) = coin_with(1000, false, 1000);
    let pending = claim(&plain);
    let (coin, server) = gated_coin();
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::NotReplaceable { node_answered: false }
    ));
    assert_eq!(server.requests(BROADCAST), 0);
}

/// The text by which a node refuses a transaction and names its minimum.
fn refusal_naming(named: u64) -> String { format!("mempool min fee not met, 800 < {named}") }

/// Fix F3 (mutation m): a replacement refused with a named minimum above its fee is followed at once by one that pays
/// at least that minimum.
#[test]
fn a_named_minimum_is_paid_by_an_immediate_second_replacement() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);
    server.set_error_times(BROADCAST, &refusal_naming(2_500), 1);

    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));

    let sent = broadcast_txs(&server).split_off(before);
    assert_eq!(sent.len(), 2);
    assert!(fee_of(&sent[0], HTLC_VALUE) < 900);
    assert_eq!(sent[1], replacement);
    let fee = fee_of(&replacement, HTLC_VALUE);
    assert!((2_500..2_600).contains(&fee), "{fee}");
}

/// Fix F3 (mutation m): the minimum a node named before, such as in the refusal of a broadcast of R138, is a floor of
/// the replacement; one above the cap sends nothing.
#[test]
fn a_minimum_named_before_is_a_floor_under_the_same_cap() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);

    let at_rate = |rate| block_on(replace_from(&coin, HTLC_VALUE, &[&pending], None, Some(rate)));
    let replacement = sent_tx(at_rate(8_000));
    assert_eq!(
        fee_of(&replacement, HTLC_VALUE),
        8 * size_at_longest_signature(&replacement)
    );
    assert_eq!(server.requests(BROADCAST), before + 1);

    // A lower one leaves the fee to the other rules.
    let replacement = sent_tx(at_rate(1));
    assert!(fee_of(&replacement, HTLC_VALUE) < 900);

    let before = server.requests(BROADCAST);
    for rate in [1_000_000, u64::MAX] {
        assert!(
            matches!(at_rate(rate), ClaimReplacement::AtCap { node_answered: false }),
            "{rate}"
        );
    }
    assert_eq!(server.requests(BROADCAST), before);

    // Named by the refusal of the replacement itself: the first one was sent, the one above the cap is not.
    server.set_error_times(BROADCAST, &refusal_naming(HTLC_VALUE / 5), 1);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::AtCap { node_answered: true }
    ));
    assert_eq!(server.requests(BROADCAST), before + 1);
}

/// Fix F3: only one replacement follows at once; when a node refuses that one too, with a higher minimum, it is the
/// floor of the next attempt together with that minimum. A coin whose entry turns the retry for the node's minimum off
/// sends no second replacement, and answers the minimum all the same.
#[test]
fn a_second_refusal_waits_for_the_next_raise() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);
    server.set_error(BROADCAST, &refusal_naming(2_500));
    let held = server.hold_next_reply(BROADCAST);
    let raise_the_minimum = async {
        while server.requests(BROADCAST) == before {
            Timer::sleep(0.005).await;
        }
        server.set_error(BROADCAST, &refusal_naming(5_000));
        held.release();
    };
    let variants = [&pending];
    let replacement = replace_from(&coin, HTLC_VALUE, &variants, None, None);
    let (answer, ()) = block_on(futures::future::join(replacement, raise_the_minimum));
    let sent = broadcast_txs(&server).split_off(before);
    assert_eq!(sent.len(), 2);
    match answer {
        ClaimReplacement::RefusedForFee {
            tx,
            named_min_rate: Some(rate),
        } => {
            let tx = utxo_tx(tx);
            assert_eq!(sent[1], tx);
            assert_eq!(rate, (5_000_000 / serialize(&tx).len() as u64) + 1);
        },
        other => panic!("{other:?}"),
    }

    let (client_coin, server) = gated_coin();
    let mut fields = utxo_coin_fields_for_test(client_coin.as_ref().rpc_client.clone(), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    fields.conf.min_fee_retry = MinFeeRetry::new(false);
    fields.conf.claim_replaceable = true;
    let coin = utxo_coin_from_fields(fields);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    server.set_error(BROADCAST, &refusal_naming(2_500));
    let answer = replace(&coin, HTLC_VALUE, &[&pending], None);
    assert!(
        matches!(answer, ClaimReplacement::RefusedForFee {
            named_min_rate: Some(_),
            ..
        }),
        "{answer:?}"
    );
    assert_eq!(server.requests(BROADCAST), 1);
}

/// Fix F4 (mutation n): a send of the wallet that starts while the replacement is broadcast gets its inputs, and the
/// lock of the record of spent outputs with them, only after the last broadcast of the replacement was answered.
#[test]
fn a_send_waits_until_the_replacement_was_broadcast() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);
    server.set_error_times(BROADCAST, &refusal_naming(2_500), 1);
    server.set_reply_delay(BROADCAST, std::time::Duration::from_millis(300));
    let my_address = match &coin.as_ref().derivation_method {
        DerivationMethod::Iguana(address) => address.clone(),
        _ => unreachable!("the test coin has one address"),
    };

    let replaced = std::cell::Cell::new(false);
    let variants = [&pending];
    let replacement = async {
        let answer = replace_from(&coin, HTLC_VALUE, &variants, None, None).await;
        replaced.set(true);
        answer
    };
    let send = async {
        while server.requests(BROADCAST) == before {
            Timer::sleep(0.005).await;
        }
        assert!(!replaced.get(), "the send starts during the broadcast");
        let (_unspents, _record) = coin.get_unspent_ordered_list(&my_address).await.unwrap();
        (replaced.get(), server.requests(BROADCAST) - before)
    };
    let (answer, got_the_lock) = block_on(futures::future::join(replacement, send));
    sent_tx(answer);
    assert_eq!(got_the_lock, (true, 2));
}

/// `pending` as another shape: the same input, but the output pays somebody else.
fn to_another_address(pending: &UtxoTx) -> UtxoTx {
    let mut other = pending.clone();
    other.outputs[0].script_pubkey = Builder::build_p2pkh(&dhash160(b"somebody else").into()).to_bytes();
    other
}

/// Fix N1 (mutation o): a spend of the payment output that is not of the shape of this swap's claim is never replaced:
/// while the server holds one the raise ends, and one in a block is answered. One the server does not hold leaves the
/// raise of the swap's own claim alone, and does not count for its fee.
#[test]
fn a_spend_of_another_shape_is_never_replaced() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    let mut other = to_another_address(&pending);
    other.outputs[0].value -= 50_000;
    let broadcasts = server.requests(BROADCAST);

    show(&server, &other, 0);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    for variants in [&[&other][..], &[&other, &pending], &[&pending, &other]] {
        let answer = replace(&coin, HTLC_VALUE, variants, None);
        assert!(
            matches!(answer, ClaimReplacement::NotReplaceable { node_answered: false }),
            "{answer:?}"
        );
    }

    show(&server, &other, 1);
    match replace(&coin, HTLC_VALUE, &[&pending, &other], None) {
        ClaimReplacement::Mined(tx) => assert_eq!(utxo_tx(tx), other),
        answer => panic!("{answer:?}"),
    }

    server.clear_params_rules(GET_TX);
    show_unknown(&server, &other);
    show(&server, &pending, 0);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&other], None),
        ClaimReplacement::NotSent(_)
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);
    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&other, &pending], None));
    assert!(fee_of(&replacement, HTLC_VALUE) < 900);
}

/// A transaction that does not spend the swap's payment is no variant, and a coin whose claims stay final replaces
/// nothing.
#[test]
fn only_the_claim_of_the_swap_on_a_gated_coin_is_replaced() {
    let (coin, server) = gated_coin();
    let mut other = claim(&coin);
    other.inputs[0].previous_output.hash = [5; 32].into();
    show(&server, &other, 0);
    let broadcasts = server.requests(BROADCAST);
    assert!(matches!(
        replace(&coin, HTLC_VALUE, &[&other], None),
        ClaimReplacement::NotSent(_)
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);

    let (plain, server) = coin_with(1000, false, 1000);
    let pending = claim(&plain);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let broadcasts = server.requests(BROADCAST);
    assert!(matches!(
        replace(&plain, HTLC_VALUE, &[&pending], None),
        ClaimReplacement::NotSent(_)
    ));
    assert_eq!(server.requests(BROADCAST), broadcasts);
}

/// CRD ch.51 T92 (§51.6M, status note of 2026-12-30, item 2): a replacement the server refuses for its signatures is
/// answered with the group of the refusal and no text of the server, and nothing more is broadcast in the attempt.
#[test]
fn t92_a_replacement_refused_for_its_signatures_answers_the_group() {
    const HOST: &str = "leaky-host.example:50002";
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    for (reason, group) in [
        ("old-style-sig-fork-id", SignatureRefusal::SignatureType),
        (
            "mandatory-script-verify-flag-failed (Signature must use SIGHASH_FORKID)",
            SignatureRefusal::Signature,
        ),
    ] {
        let before = server.requests(BROADCAST);
        server.set_error(BROADCAST, &format!("{HOST} refused it: {reason}"));
        let answer = replace(&coin, HTLC_VALUE, &[&pending], None);
        assert_eq!(server.requests(BROADCAST), before + 1, "more than one broadcast");
        let text = format!("{answer:?}");
        match answer {
            ClaimReplacement::RefusedForSignatures {
                refusal,
                fee_floor: None,
                named_min_rate: None,
            } => assert_eq!(refusal, group, "the answer carries another group"),
            _ => panic!("the replacement is not answered as refused for its signatures"),
        }
        for part in [HOST, "leaky-host", reason, "sig-fork-id", "SIGHASH_FORKID"] {
            assert!(!text.contains(part), "the answer holds a part of the server text");
        }
    }
}

/// CRD ch.51 T92, item 2, mutation s5: the first replacement of an attempt refused for its fee with a named minimum,
/// and the one at that minimum refused for its signatures, answer the group with the first one as the floor and the
/// minimum it named; the next attempt raises from them.
#[test]
fn t92_a_second_replacement_refused_for_its_signatures_keeps_the_floor_of_the_first() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);
    server.set_error(BROADCAST, "node.example:50002 refused it: new-style-sig-fork-id");
    server.set_error_times(BROADCAST, &refusal_naming(2_500), 1);
    let answer = replace(&coin, HTLC_VALUE, &[&pending], None);
    let sent = broadcast_txs(&server).split_off(before);
    assert_eq!(sent.len(), 2, "the replacement at the named minimum is not broadcast");
    let (floor, rate) = match answer {
        ClaimReplacement::RefusedForSignatures {
            refusal: SignatureRefusal::SignatureType,
            fee_floor: Some(floor),
            named_min_rate: Some(rate),
        } => (utxo_tx(floor), rate),
        _ => panic!("the mixed case is not answered as refused for its signatures with the floor"),
    };
    assert_eq!(floor, sent[0], "the floor is not the first replacement");
    assert_eq!(
        Some(rate),
        named_minimum_rate(&refusal_naming(2_500), serialize(&sent[0]).len() as u64),
        "the minimum is not the one the first refusal named"
    );

    server.clear_error(BROADCAST);
    let next = sent_tx(block_on(replace_from(
        &coin,
        HTLC_VALUE,
        &[&pending],
        Some(&floor),
        Some(rate),
    )));
    assert!(
        fee_of(&next, HTLC_VALUE) >= 2_500,
        "the next attempt does not pay the named minimum"
    );
}

/// CRD ch.51 T92, item 2 (review round 1; mutation s7): a refusal that names a minimum and also holds a refusal for the
/// signatures, as the joined text of several servers can, is a refusal for the fee: the second replacement at that
/// minimum follows at once, as without the refusal for the signatures.
#[test]
fn t92_a_refusal_for_the_fee_beside_one_for_the_signatures_gets_the_second_replacement() {
    let (coin, server) = gated_coin();
    let pending = claim(&coin);
    show(&server, &pending, 0);
    list_outputs_of(&server, &[&pending]);
    let before = server.requests(BROADCAST);
    let joined = format!(
        "{}; node-b.example:50002: mandatory-script-verify-flag-failed (Signature must use SIGHASH_FORKID)",
        refusal_naming(2_500)
    );
    server.set_error_times(BROADCAST, &joined, 1);

    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&pending], None));

    let sent = broadcast_txs(&server).split_off(before);
    assert_eq!(sent.len(), 2, "the replacement at the named minimum is not broadcast");
    assert!(
        fee_of(&sent[0], HTLC_VALUE) < 900,
        "the first replacement is not the one raised by the step"
    );
    assert_eq!(sent[1], replacement, "the answer is not the second replacement");
    assert!(
        (2_500..2_600).contains(&fee_of(&replacement, HTLC_VALUE)),
        "the second replacement does not pay the named minimum"
    );
}

// A coin read through its own daemon that keeps no transaction index: the daemon answers a transaction it does not
// hold in its memory pool with the error code -5 and an HTTP error status, which reaches the coin as a transport
// error whose text names the code.

const GET_RAW: &str = "getrawtransaction";
const SEND_RAW: &str = "sendrawtransaction";
const LIST_UNSPENT: &str = "listunspent";
/// The daemon's answer to a transaction it does not hold, which comes with the HTTP status 500.
const NOT_HELD_BODY: &str = r#"{"result":null,"error":{"code":-5,"message":"No such mempool or blockchain transaction. Use gettransaction for wallet transactions."},"id":"0"}"#;
const READ_FAILED: &str = "the state of a variant of the claim could not be read";

/// What the scripted daemon shows and what it was asked.
#[derive(Default)]
struct Daemon {
    /// The transactions it holds or shows mined, by their id, with their confirmations; any other one is answered with
    /// [`NOT_HELD_BODY`].
    shown: std::collections::HashMap<String, (UtxoTx, u32)>,
    /// The body of the HTTP error answer to every `getrawtransaction`, in place of the answers above.
    read_error: Option<&'static str>,
    /// The transactions whose outputs 0 it lists as unspent.
    listed: Vec<UtxoTx>,
    /// The error object of its answer to a broadcast; without one every broadcast is taken.
    refusal: Option<Json>,
    /// The methods it was asked, in order.
    methods: Vec<String>,
    /// The transactions it was asked to broadcast, in order.
    sent: Vec<UtxoTx>,
}

type SharedDaemon = Arc<std::sync::Mutex<Daemon>>;

/// The daemon's HTTP answer to `request`, the head and the body of a JSON-RPC request.
fn daemon_answer(daemon: &SharedDaemon, request: &str) -> Vec<u8> {
    use crate::answer_stub::http_response;
    let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    let request: Json = serde_json::from_str(body).unwrap();
    let id = request["id"].clone();
    let method = request["method"].as_str().unwrap().to_owned();
    let param = request["params"][0].as_str().unwrap_or_default().to_owned();
    let mut daemon = daemon.lock().unwrap();
    daemon.methods.push(method.clone());
    let ok = |result: Json| {
        let body = json!({"result": result, "error": null, "id": id}).to_string();
        http_response("200 OK", "application/json", body.as_bytes())
    };
    let failed = |body: &str| http_response("500 Internal Server Error", "application/json", body.as_bytes());
    match method.as_str() {
        GET_RAW => match (daemon.read_error, daemon.shown.get(&param)) {
            (Some(body), _) => failed(body),
            (None, Some((tx, confirmations))) => ok(json!({
                "hex": hex::encode(serialize(tx).take()),
                "txid": txid_hex(tx),
                "version": 1,
                "locktime": 0,
                "vin": [],
                "vout": [],
                "confirmations": confirmations,
            })),
            (None, None) => failed(NOT_HELD_BODY),
        },
        LIST_UNSPENT => {
            let listed: Vec<Json> = daemon
                .listed
                .iter()
                .map(|tx| {
                    json!({
                        "txid": txid_hex(tx),
                        "vout": 0,
                        "address": "",
                        "scriptPubKey": hex::encode(&tx.outputs[0].script_pubkey),
                        "amount": big_decimal_from_sat_unsigned(tx.outputs[0].value, 8).to_string(),
                        "confirmations": 0,
                        "spendable": true,
                    })
                })
                .collect();
            ok(json!(listed))
        },
        SEND_RAW => {
            let tx = read_utxo_tx(&hex::decode(&param).unwrap()).unwrap();
            let txid = txid_hex(&tx);
            daemon.sent.push(tx);
            match &daemon.refusal {
                Some(error) => failed(&json!({"result": null, "error": error, "id": id}).to_string()),
                None => ok(json!(txid)),
            }
        },
        _ => failed(r#"{"result":null,"error":{"code":-32601,"message":"Method not found"},"id":"0"}"#),
    }
}

/// A gated coin at 1000 base units per kilobyte read through the daemon on the loopback `port`.
fn native_coin_at(port: u16) -> UtxoStandardCoin {
    let client = NativeClient(Arc::new(NativeClientImpl {
        coin_ticker: "RIC".to_owned(),
        uri: format!("http://127.0.0.1:{port}"),
        auth: "Basic dXNlcjpwYXNz".to_owned(),
        ..Default::default()
    }));
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    fields.conf.min_fee_retry = MinFeeRetry::new(true);
    fields.conf.claim_replaceable = true;
    fields.dust_amount = 1000;
    utxo_coin_from_fields(fields)
}

/// A gated coin read through `daemon`.
fn native_coin(daemon: &SharedDaemon) -> UtxoStandardCoin {
    let answering = daemon.clone();
    native_coin_at(crate::answer_stub::serve(move |request| {
        daemon_answer(&answering, request)
    }))
}

/// The error of the read of `tx` by its id through the backend of `coin`.
fn read_error_of(coin: &UtxoStandardCoin, tx: &UtxoTx) -> UtxoRpcError {
    let txid: H256Json = tx.hash().reversed().into();
    block_on(coin.as_ref().rpc_client.get_verbose_transaction(&txid).compat())
        .unwrap_err()
        .into_inner()
}

/// Two variants of the claim: the first one, and a replacement of it at a higher fee.
fn first_and_raised() -> (UtxoTx, UtxoTx) {
    let (cheap, _server) = gated_coin();
    let first = claim(&cheap);
    let (dear, _server) = coin_with(2_000, true, 1000);
    (first, claim(&dear))
}

/// The regtest finding: after the first raise the daemon no longer holds the first variant and answers it with the
/// code -5 in the transport form. That variant is not held, so the newest one, which the daemon holds and whose output
/// it lists, is replaced: the second raise goes out.
#[test]
fn a_replaced_variant_a_native_daemon_answers_with_code_minus_5_lets_the_second_raise_go_out() {
    let (first, raised) = first_and_raised();
    let daemon = SharedDaemon::default();
    {
        let mut daemon = daemon.lock().unwrap();
        daemon.shown.insert(txid_hex(&raised), (raised.clone(), 0));
        daemon.listed = vec![raised.clone()];
    }
    let coin = native_coin(&daemon);
    // The answer reaches the coin in the transport form, naming the code.
    match read_error_of(&coin, &first) {
        UtxoRpcError::Transport(e) => assert!(e.to_string().contains("daemon error code -5"), "{e}"),
        other => panic!("expected a transport error, got {other:?}"),
    }
    daemon.lock().unwrap().methods.clear();

    let replacement = sent_tx(replace(&coin, HTLC_VALUE, &[&first, &raised], None));

    let daemon = daemon.lock().unwrap();
    assert_eq!(daemon.methods, [GET_RAW, GET_RAW, LIST_UNSPENT, SEND_RAW]);
    assert_eq!(daemon.sent, [replacement.clone()]);
    assert_eq!(replacement.inputs[0].previous_output, raised.inputs[0].previous_output);
    assert!(fee_of(&replacement, HTLC_VALUE) > fee_of(&raised, HTLC_VALUE));
}

/// A transport error without a daemon code (a refused connection), or with another code, says nothing of the variant:
/// nothing is sent.
#[test]
fn a_native_transport_error_without_the_code_minus_5_sends_nothing() {
    let (first, raised) = first_and_raised();
    for body in [
        r#"{"result":null,"error":{"code":-32601,"message":"Method not found"},"id":"0"}"#,
        r#"{"result":null,"error":{"code":-50,"message":"Invalid parameter"},"id":"0"}"#,
    ] {
        let daemon = SharedDaemon::default();
        daemon.lock().unwrap().read_error = Some(body);
        let coin = native_coin(&daemon);
        assert!(matches!(read_error_of(&coin, &first), UtxoRpcError::Transport(_)));
        match replace(&coin, HTLC_VALUE, &[&first, &raised], None) {
            ClaimReplacement::NotSent(reason) => assert_eq!(reason, READ_FAILED, "{body}"),
            other => panic!("expected nothing sent for {body}, got {other:?}"),
        }
        assert!(daemon.lock().unwrap().sent.is_empty(), "{body}");
    }

    // A port nobody listens on any more.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let coin = native_coin_at(port);
    assert!(matches!(read_error_of(&coin, &first), UtxoRpcError::Transport(_)));
    match replace(&coin, HTLC_VALUE, &[&first, &raised], None) {
        ClaimReplacement::NotSent(reason) => assert_eq!(reason, READ_FAILED),
        other => panic!("expected nothing sent, got {other:?}"),
    }
}

/// Item 2 of the fix: a daemon without a transaction index answers a mined variant with the code -5 as well, so every
/// variant reads as not held. The replacement goes out without a look at the unspent list (no variant is held), the
/// daemon refuses it because its input is spent, and that is answered as such: nothing was taken. A variant the daemon
/// shows with a confirmation is still answered as mined, and nothing is sent.
#[test]
fn a_claim_mined_on_a_daemon_without_a_transaction_index_is_refused_as_input_spent() {
    let (first, raised) = first_and_raised();
    for message in ["bad-txns-inputs-missingorspent", "Missing inputs"] {
        let daemon = SharedDaemon::default();
        daemon.lock().unwrap().refusal = Some(json!({"code": -25, "message": message}));
        let coin = native_coin(&daemon);

        let answer = replace(&coin, HTLC_VALUE, &[&first, &raised], None);

        match answer {
            ClaimReplacement::NotTaken(reason) => assert_eq!(
                reason, "the servers answer that the claimed output is missing or spent",
                "{message}"
            ),
            other => panic!("expected the refusal as input spent for {message}, got {other:?}"),
        }
        let daemon = daemon.lock().unwrap();
        assert_eq!(daemon.methods, [GET_RAW, GET_RAW, SEND_RAW], "{message}");
        assert_eq!(daemon.sent.len(), 1, "{message}");
    }

    // The mined variant shown with a confirmation.
    let daemon = SharedDaemon::default();
    daemon
        .lock()
        .unwrap()
        .shown
        .insert(txid_hex(&raised), (raised.clone(), 1));
    let coin = native_coin(&daemon);
    match replace(&coin, HTLC_VALUE, &[&first, &raised], None) {
        ClaimReplacement::Mined(tx) => assert_eq!(utxo_tx(tx), raised),
        other => panic!("expected the mined variant, got {other:?}"),
    }
    assert!(daemon.lock().unwrap().sent.is_empty());
}

/// The regtest finding of a daemon that takes no replacements (its default on Litecoin Core 0.21): it holds the first
/// variant, which signals replaceability, and refuses the replacement with the code -26 and `txn-mempool-conflict`,
/// which reaches the coin in the transport form. That is a node that takes no replacement, not a spent output: one
/// replacement was sent, and the scheduled raises end. Without a held variant the same answer stays a refusal as input
/// missing or spent.
#[test]
fn a_mempool_conflict_of_a_daemon_that_takes_no_replacements_is_not_replaceable() {
    let (first, _raised) = first_and_raised();
    let daemon = SharedDaemon::default();
    {
        let mut daemon = daemon.lock().unwrap();
        daemon.shown.insert(txid_hex(&first), (first.clone(), 0));
        daemon.listed = vec![first.clone()];
        daemon.refusal = Some(json!({"code": -26, "message": "txn-mempool-conflict"}));
    }
    let coin = native_coin(&daemon);

    let answer = replace(&coin, HTLC_VALUE, &[&first], None);

    assert!(
        matches!(answer, ClaimReplacement::NotReplaceable { node_answered: true }),
        "{answer:?}"
    );
    {
        let daemon = daemon.lock().unwrap();
        assert_eq!(daemon.methods, [GET_RAW, LIST_UNSPENT, SEND_RAW]);
        assert_eq!(daemon.sent.len(), 1);
        assert_eq!(
            daemon.sent[0].inputs[0].previous_output,
            first.inputs[0].previous_output
        );
    }

    // The daemon holds no variant.
    let daemon = SharedDaemon::default();
    daemon.lock().unwrap().refusal = Some(json!({"code": -26, "message": "txn-mempool-conflict"}));
    let coin = native_coin(&daemon);
    match replace(&coin, HTLC_VALUE, &[&first], None) {
        ClaimReplacement::NotTaken(reason) => {
            assert_eq!(reason, "the servers answer that the claimed output is missing or spent")
        },
        other => panic!("expected the refusal as input spent, got {other:?}"),
    }
    assert_eq!(daemon.lock().unwrap().sent.len(), 1);
}
