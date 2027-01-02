//! Reading a ZHTLC coin's swap-path transactions through the Zcash library reader
//! (CRD ch.39 R39.11.16, R39.11.16a).
//!
//! The shared UTXO parser applies the version-4 field layout to any overwintered transaction of
//! version 4 or above and derives a double-SHA256 identifier, so a version-5 or version-6 transaction
//! is mis-parsed and given a wrong identifier by construction. Every swap-path read of a ZHTLC coin
//! therefore goes through this module, which holds the only parse of those bytes: the Zcash reader
//! accepts Sprout, 3, 4, 5 and 6 and derives each version's identifier by that version's own rule.
//!
//! Nothing here is reached by a non-ZHTLC coin: the functions take a [`ZCoin`] or a Zcash transaction.
//! The decisions made on the parsed data are the decisions the shared helpers make, and where a shared
//! helper's rule has a part that does not depend on the parser (secret extraction, the spend search,
//! the wait loop) that part is the shared one, called with the facts this module read.

use super::z_electrum_fallback::{FallbackError, SentAnswer, SpendAnswer};
use super::z_lightwalletd::{txid_display_to_internal, DetectionLog, FundingFound, HtlcIndexError, LightwalletdClient,
                            OutputRef, SentOutcome, SpendOutcome};
use super::z_txwalk::{spend_walk_then, wallet_of, WalkLimits};
use super::ZCoin;
use crate::utxo::rpc_clients::{UtxoRpcClientEnum, UtxoRpcClientOps};
use crate::utxo::utxo_common::{self, classify_swap_spend, ensure_payment_pays_htlc, payment_script, PaymentOutputs,
                               SwapSpendKind, DEFAULT_SWAP_VOUT};
use crate::utxo::{sat_from_big_decimal, UtxoCommonOps};
use crate::{FoundSwapTxSpend, HtlcPaymentCheck, TransactionEnum, TransactionFut, ValidatePaymentInput};
use common::executor::Timer;
use common::log;
use futures::compat::Future01CompatExt;
use futures::{FutureExt, TryFutureExt};
use futures01::Future;
use kdf_crypto::dhash160;
use keys::hash::H256;
use keys::Public;
use primitives::bytes::Bytes;
use rpc::v1::types::H256 as H256Json;
use script::{Builder, Script};
use zcash_primitives::transaction::Transaction as ZTransaction;
use zcash_protocol::consensus::BranchId;

/// Reads `bytes` with the Zcash library reader.
///
/// The branch-identifier argument only matters for the pre-version-5 layouts; versions 5 and 6 carry
/// their own, so one fixed value reads every version this coin's network accepts.
pub(crate) fn read_tx(bytes: &[u8]) -> Result<ZTransaction, String> {
    ZTransaction::read(bytes, BranchId::Sapling).map_err(|e| format!("cannot read the transaction: {}", e))
}

/// The transaction identifier in internal byte order, the order `find_output_spend` takes.
pub(crate) fn txid_internal(tx: &ZTransaction) -> H256 { H256::from(*tx.txid().as_ref()) }

/// The transaction identifier in display order, the order the caller-facing surface uses (R39.8.7a).
pub(crate) fn txid_display(tx: &ZTransaction) -> H256Json { txid_internal(tx).reversed().into() }

/// The script-pubkey of transparent output `index`, or an error naming the missing output.
fn script_pubkey_at(tx: &ZTransaction, index: usize) -> Result<Vec<u8>, String> {
    tx.transparent_bundle()
        .and_then(|bundle| bundle.vout.get(index))
        .map(|out| out.script_pubkey().0 .0.clone())
        .ok_or_else(|| format!("the transaction has no transparent output {}", index))
}

fn sat_at(tx: &ZTransaction, index: usize) -> Option<u64> {
    tx.transparent_bundle()
        .and_then(|bundle| bundle.vout.get(index))
        .map(|out| u64::from(out.value()))
}

/// The input scripts of `tx`'s transparent bundle (none if it has none).
fn script_sigs(tx: &ZTransaction) -> Vec<Script> {
    tx.transparent_bundle()
        .map(|bundle| {
            bundle
                .vin
                .iter()
                .map(|input| Script::from(input.script_sig().0 .0.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The output check of the shared payment validator, over the Zcash reader's view: output 0 must pay
/// the expected P2SH script-pubkey exactly `amount` satoshis.
fn check_payment_output(tx: &ZTransaction, expected_script_pubkey: &[u8], amount: u64) -> Result<(), String> {
    let actual_script = script_pubkey_at(tx, DEFAULT_SWAP_VOUT);
    let actual_value = sat_at(tx, DEFAULT_SWAP_VOUT);
    match (actual_script, actual_value) {
        (Ok(script), Some(value)) if value == amount && script == expected_script_pubkey => Ok(()),
        (Ok(script), Some(value)) => {
            let kind = if script != expected_script_pubkey {
                "script mismatch"
            } else {
                "amount mismatch"
            };
            ERR!(
                "Provided payment tx output {}: actual value {} script {:?}, expected value {} script {:?}",
                kind,
                value,
                script,
                amount,
                expected_script_pubkey
            )
        },
        _ => ERR!("Provided payment tx output missing output"),
    }
}

/// `validate_maker_payment` / `validate_taker_payment` for a ZHTLC coin: the same P2SH script-pubkey
/// check against the same expected redeem script, the same output value check, and a byte-for-byte
/// comparison of the supplied payment with the bytes the backend returns (R39.11.16).
///
/// There is no SPV step: the shared validator performs none for a node-served or lightwalletd-served
/// coin (no block headers are parsed for either), so none is dropped here.
pub(crate) fn validate_payment(
    coin: &ZCoin,
    input: ValidatePaymentInput,
    first_pub: Vec<u8>,
    second_pub: Vec<u8>,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let first_pub = try_fus!(Public::from_slice(&first_pub));
    let second_pub = try_fus!(Public::from_slice(&second_pub));
    let tx = try_fus!(read_tx(&input.payment_tx));
    let amount = try_fus!(sat_from_big_decimal(&input.amount, coin.as_ref().decimals));
    let expected_redeem = payment_script(input.time_lock, &input.secret_hash, &first_pub, &second_pub);
    let expected_script_pubkey: Bytes = Builder::build_p2sh(&dhash160(&expected_redeem).into()).into();
    let coin = coin.clone();
    let payment_bytes = input.payment_tx;
    let txid = txid_display(&tx);

    let fut = async move {
        let mut attempts = 0;
        let tx_from_rpc = loop {
            match fetch_payment_bytes(&coin, &txid).await {
                Ok(t) => break t,
                Err(e) => {
                    if attempts > 2 {
                        return ERR!("Got error {:?} after 3 attempts of getting tx {:?} from RPC", e, txid);
                    };
                    attempts += 1;
                    log::info!("Error {:?} getting the tx {:?} from rpc", e, txid);
                    Timer::sleep(10.).await;
                },
            }
        };
        if payment_bytes != tx_from_rpc {
            return ERR!(
                "Provided payment tx {:?} doesn't match tx data from rpc {}",
                txid,
                hex::encode(&tx_from_rpc)
            );
        }

        check_payment_output(&tx, expected_script_pubkey.as_slice(), amount)
    };
    Box::new(fut.boxed().compat())
}

/// The bytes of the payment `txid` (display order) as the chain serves them. Over lightwalletd under R100, two
/// endpoints on distinct hosts must return the same bytes, or the trusted endpoint answers alone; an undetermined
/// read is an error the caller retries (CRD ch.51 R100 item 3).
async fn fetch_payment_bytes(coin: &ZCoin, txid: &H256Json) -> Result<Vec<u8>, String> {
    if let UtxoRpcClientEnum::LightWalletD(client) = &coin.as_ref().rpc_client {
        if client.0.reads_agree() {
            return client
                .0
                .payment_agreed(txid_display_to_internal(txid))
                .await
                .map(|raw| raw.data);
        }
    }
    coin.as_ref()
        .rpc_client
        .get_transaction_bytes(txid)
        .compat()
        .await
        .map(|bytes| bytes.0)
        .map_err(|e| format!("{:?}", e))
}

/// `wait_for_confirmations` for a ZHTLC coin. A ZHTLC coin has no notarized confirmation count, so
/// `requires_nota` has no effect: the wait counts plain confirmations, and a wait that asked for
/// notarization says so in one warning (CRD ch.39 R39.11.4e, D39.11.f).
pub(crate) fn wait_for_confirmations(
    coin: &ZCoin,
    tx: &[u8],
    confirmations: u64,
    requires_nota: bool,
    wait_until: u64,
    check_every: u64,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let tx = try_fus!(read_tx(tx));
    if requires_nota {
        log::warn!("{}", super::notarization_has_no_effect(&coin.as_ref().conf.ticker));
    }
    coin.as_ref().rpc_client.wait_for_confirmations(
        txid_display(&tx),
        u32::from(tx.expiry_height()),
        confirmations as u32,
        false,
        wait_until,
        check_every,
    )
}

/// Turns an undetermined detection into the message the caller sees, and records the named conditions
/// on the sync-error channel (R39.8.0au, R39.11.17): they leave a swap decision short of an answer
/// while nothing has strictly failed. `fallback` is what the Electrum fallback made of the same question
/// (R39.11.25): when it could not answer either, its conditions are named next to lightwalletd's
/// (R39.11.20(c)).
fn report_undetermined(coin: &ZCoin, error: HtlcIndexError, fallback: FallbackError) -> String {
    let named = error.is_named_condition() || fallback.has_conditions();
    let message = fallback.appended_to(error.to_string());
    if named {
        coin.set_shielded_sync_error(&message);
    }
    message
}

/// The funding output of a swap payment, for the lightwalletd detection.
fn watched_output(tx: &ZTransaction, vout: usize) -> Result<OutputRef, String> {
    Ok(OutputRef {
        txid: *tx.txid().as_ref(),
        vout: vout as u32,
        script_pubkey: script_pubkey_at(tx, vout)?,
    })
}

/// Looks for the spend of `output` over lightwalletd and returns it as the Zcash transaction it is.
/// `None` is the index's own positive statement that the output is unspent; anything it could not
/// determine is an error. `polling` is set by the wait loop, whose detections repeat every few seconds
/// and so log at `debug` (R39.11.4h(d)). `own_payment` is set for the node's own payment, whose unspent output
/// leads toward the send of its refund.
async fn find_spend_over_lightwalletd(
    coin: &ZCoin,
    client: &LightwalletdClient,
    output: &OutputRef,
    from_block: u64,
    polling: bool,
    own_payment: bool,
) -> Result<Option<(ZTransaction, usize)>, String> {
    let log = DetectionLog {
        coin: &coin.as_ref().conf.ticker,
        polling,
    };
    // The block walk goes first and answers only with a spend that proves itself (R39.11.5B.1). Any other
    // outcome continues into the address-index path, unchanged.
    let history = &coin.z_fields.shielded_history;
    // A read of the wallet database waits for a held file, so it runs where a thread may sleep (R39.8.0ay item 2).
    let (birthday, scanned) = tokio::task::block_in_place(|| {
        (
            history.wallet_sync_start_height().ok().flatten(),
            history.scanned_height().ok().flatten(),
        )
    });
    let wallet = wallet_of(history.compact_blocks_path(), birthday, scanned);
    spend_walk_then(
        client.backend(),
        &wallet,
        output,
        from_block,
        &log,
        WalkLimits::default(),
        || find_spend_over_index(coin, client, output, from_block, &log, own_payment),
    )
    .await
}

/// The address-index path of [`find_spend_over_lightwalletd`], then the Electrum fallback (R39.11.25).
async fn find_spend_over_index(
    coin: &ZCoin,
    client: &LightwalletdClient,
    output: &OutputRef,
    from_block: u64,
    log: &DetectionLog<'_>,
    own_payment: bool,
) -> Result<Option<(ZTransaction, usize)>, String> {
    let detected = if own_payment {
        client.0.detect_own_output_spend(output, from_block, log).await
    } else {
        client.0.detect_output_spend(output, from_block, log).await
    };
    match detected {
        Ok(SpendOutcome::NotSpent(_)) => Ok(None),
        Ok(SpendOutcome::Spent(spend)) => Ok(Some((read_tx(&spend.tx)?, spend.input_index))),
        // No admitted endpoint gave an answer: the activation's Electrum servers are asked (R39.11.25).
        Err(e) => {
            // Two lightwalletd endpoints that differ end the attempt: no other pair is asked in it (R100 item 8).
            let asked = if e.is_disagreement() {
                Err(FallbackError::NotConfigured)
            } else {
                coin.z_fields
                    .electrum_fallback
                    .spend(client.backend(), output, log)
                    .await
            };
            match asked {
                Ok(SpendAnswer::Spent { tx, input_index }) => Ok(Some((tx, input_index))),
                Ok(SpendAnswer::NotSpent) => Ok(None),
                Err(fallback) => Err(report_undetermined(coin, e, fallback)),
            }
        },
    }
}

/// The level of the fixed "could not tell; waiting" line of one spend wait: `warn` the first time in the
/// wait, `info` at every later poll of the same wait. `warned` is the wait's own flag.
fn spend_wait_log_level(warned: &mut bool) -> log::log_crate::Level {
    if std::mem::replace(warned, true) {
        log::log_crate::Level::Info
    } else {
        log::log_crate::Level::Warn
    }
}

/// `wait_for_tx_spend` for a ZHTLC coin.
pub(crate) fn wait_for_tx_spend(coin: &ZCoin, tx_bytes: &[u8], from_block: u64, wait_until: u64) -> TransactionFut {
    let tx = try_tx_fus!(read_tx(tx_bytes));
    if let UtxoRpcClientEnum::LightWalletD(client) = &coin.as_ref().rpc_client {
        let output = try_tx_fus!(watched_output(&tx, DEFAULT_SWAP_VOUT));
        let (coin, client, tx_debug) = (coin.clone(), client.clone(), format!("{:?}", tx));
        let fut = async move {
            // An undetermined read is reported when it starts and when what it says changes, not at every poll
            // (CRD ch.51 R100 item 9).
            let mut last_undetermined: Option<String> = None;
            let mut warned = false;
            loop {
                match find_spend_over_lightwalletd(&coin, &client, &output, from_block, true, false).await {
                    Ok(Some((spend, _))) => return Ok(TransactionEnum::from(spend)),
                    Ok(None) => last_undetermined = None,
                    // Undetermined is not a spend and not an answer: keep waiting, say why.
                    Err(e) => {
                        if last_undetermined.as_deref() != Some(e.as_str()) {
                            // `e` names the endpoints; the log of the read itself says why, without a host.
                            log::debug!("HTLC spend detection of tx {} could not tell: {}", tx_debug, e);
                            log::log_crate::log!(
                                spend_wait_log_level(&mut warned),
                                "HTLC spend detection of tx {} could not tell; waiting",
                                tx_debug
                            );
                            last_undetermined = Some(e);
                        }
                    },
                }
                if common::now_ms() / 1000 > wait_until {
                    return TX_PLAIN_ERR!(
                        "Waited too long until {} for transaction {} {} to be spent ",
                        wait_until,
                        tx_debug,
                        DEFAULT_SWAP_VOUT,
                    );
                }
                Timer::sleep(10.).await;
            }
        };
        return Box::new(fut.boxed().compat());
    }
    let script_pubkey = try_tx_fus!(script_pubkey_at(&tx, DEFAULT_SWAP_VOUT));
    utxo_common::wait_for_output_spend_of(
        coin.as_ref(),
        txid_internal(&tx),
        script_pubkey.into(),
        format!("{:?}", tx),
        DEFAULT_SWAP_VOUT,
        from_block,
        wait_until,
        &crate::MmCoin::swap_evidence_policy(coin),
    )
}

/// What the HTLC detection in flight for the payment script built from these parameters read last, or
/// `None` when there is none, the keys are not keys, or the coin is not served over lightwalletd.
pub(crate) fn htlc_detection_progress(
    coin: &ZCoin,
    time_lock: u32,
    first_pub: &[u8],
    second_pub: &[u8],
    secret_hash: &[u8],
) -> Option<String> {
    let UtxoRpcClientEnum::LightWalletD(client) = &coin.as_ref().rpc_client else {
        return None;
    };
    let (first, second) = (
        Public::from_slice(first_pub).ok()?,
        Public::from_slice(second_pub).ok()?,
    );
    let hash: [u8; 20] = dhash160(&payment_script(time_lock, secret_hash, &first, &second))
        .as_slice()
        .try_into()
        .ok()?;
    client.0.detection_progress(&hash)
}

/// The taker refusal's check (R39.11.28) for a ZHTLC coin. A coin not served over lightwalletd has nothing
/// to check here: its node answers address reads itself. For a Light-mode coin at least one source must
/// answer an address read of the wallet's own transparent address, lightwalletd first and the Electrum
/// fallback otherwise, or the taker could not watch its payment for the maker's spend.
pub(crate) async fn ensure_own_payment_watchable(coin: &ZCoin) -> Result<(), String> {
    let UtxoRpcClientEnum::LightWalletD(client) = &coin.as_ref().rpc_client else {
        return Ok(());
    };
    let own_address = try_s!(coin.as_ref().derivation_method.iguana_or_err());
    let source = coin
        .z_fields
        .electrum_fallback
        .ensure_watch_source(client.backend(), own_address)
        .await?;
    log::info!(
        "{}: the taker's payment can be watched for the maker's spend: {} answered an address read",
        coin.as_ref().conf.ticker,
        source
    );
    Ok(())
}

/// `check_payment_pays_htlc` for a ZHTLC coin: the payment is read with the Zcash reader and checked by the
/// one shared check, [`ensure_payment_pays_htlc`], whose only failure is the script mismatch.
pub(crate) fn check_payment_pays_htlc(
    time_lock: u32,
    first_pub: &Public,
    second_pub: &Public,
    secret_hash: &[u8],
    payment_tx: &[u8],
) -> Result<HtlcPaymentCheck, String> {
    let tx = read_tx(payment_tx)?;
    let payment = PaymentOutputs {
        tx_hash: txid_internal(&tx),
        spent_script_pubkey: script_pubkey_at(&tx, DEFAULT_SWAP_VOUT)?.into(),
    };
    Ok(
        match ensure_payment_pays_htlc(
            time_lock,
            first_pub,
            second_pub,
            secret_hash,
            &payment,
            DEFAULT_SWAP_VOUT,
        ) {
            Ok(()) => HtlcPaymentCheck::Pays,
            Err(_) => HtlcPaymentCheck::PaysAnotherScript {
                payment_id: format!("{:?}", payment.tx_hash.reversed()),
            },
        },
    )
}

/// `extract_secret` for a ZHTLC coin: the shared extraction rule over the spend's input scripts.
pub(crate) fn extract_secret(secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
    let spend_tx = read_tx(spend_tx)?;
    utxo_common::extract_secret_from_script_sigs(secret_hash, script_sigs(&spend_tx))
}

/// `search_for_swap_tx_spend_my` / `_other` for a ZHTLC coin.
///
/// The payment is read with the Zcash reader and checked against the HTLC script exactly as the shared
/// search does. Over lightwalletd the search is the dual-encoding index probe (R39.11.4d) and the spend
/// is classified by the shared rule; elsewhere the search itself is the shared one. `own_payment` is set for
/// `search_for_swap_tx_spend_my`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn search_for_swap_tx_spend(
    coin: &ZCoin,
    time_lock: u32,
    first_pub: &Public,
    second_pub: &Public,
    secret_hash: &[u8],
    tx: &[u8],
    search_from_block: u64,
    own_payment: bool,
) -> Result<Option<FoundSwapTxSpend>, String> {
    let tx = read_tx(tx)?;
    let spent_script_pubkey = script_pubkey_at(&tx, DEFAULT_SWAP_VOUT)?;
    let payment = PaymentOutputs {
        tx_hash: txid_internal(&tx),
        spent_script_pubkey: spent_script_pubkey.into(),
    };
    if let UtxoRpcClientEnum::LightWalletD(client) = &coin.as_ref().rpc_client {
        ensure_payment_pays_htlc(
            time_lock,
            first_pub,
            second_pub,
            secret_hash,
            &payment,
            DEFAULT_SWAP_VOUT,
        )?;
        let output = watched_output(&tx, DEFAULT_SWAP_VOUT)?;
        return match find_spend_over_lightwalletd(coin, client, &output, search_from_block, false, own_payment).await? {
            None => Ok(None),
            Some((spend, input_index)) => classify_spend(spend, input_index, secret_hash).map(Some),
        };
    }
    utxo_common::search_for_swap_output_spend_of(
        coin.as_ref(),
        &crate::MmCoin::swap_evidence_policy(coin),
        time_lock,
        first_pub,
        second_pub,
        secret_hash,
        payment,
        DEFAULT_SWAP_VOUT,
        search_from_block,
        own_payment,
    )
    .await
}

/// Classifies a found spend by the script of the input that spends the HTLC output, by the shared rule (CRD ch.51,
/// status note of 2026-12-30 at the end of §51.6E): every input script is a claim or a refund. The only error is an
/// index outside the transparent inputs.
fn classify_spend(spend: ZTransaction, input_index: usize, secret_hash: &[u8]) -> Result<FoundSwapTxSpend, String> {
    let script = script_sigs(&spend)
        .into_iter()
        .nth(input_index)
        .ok_or_else(|| format!("the spending transaction has no transparent input {}", input_index))?;
    Ok(match classify_swap_spend(&script, Some(secret_hash)) {
        SwapSpendKind::Spent => FoundSwapTxSpend::Spent(spend.into()),
        SwapSpendKind::Refunded => FoundSwapTxSpend::Refunded(spend.into()),
    })
}

/// The wallet's own send record as an answer to the already-sent question (R39.11.26).
///
/// A recorded transaction counts when it has a transparent output of exactly `script_pubkey` and it
/// is mined, or unmined and not past its expiry height judged against the fresh tip read
/// (R39.11.10a, the tip `wait_for_confirmations` uses). An expiry height of zero never expires.
/// The tip is read only when no mined record counts, so a mined record is answered with no request.
///
/// After the wallet database's record, and before the servers, the sends kept outside the wallet
/// database are read (R39.11.26a): a reset, rebuild or rewind of the wallet database loses its record,
/// and such a send is then found there. A kept send has no mined height, so it is judged as an unmined
/// record, by the same expiry rule. The kept sends are read also when the wallet database's record
/// cannot be read: a kept send that counts answers "sent" in that case too.
///
/// `None` means "no counting record", never "not sent": a database that cannot be read with no kept
/// send that counts, kept sends that cannot be read, a tip that cannot be read and an expired record
/// all leave the question to the servers.
async fn recorded_own_send(coin: &ZCoin, client: &LightwalletdClient, script_pubkey: &[u8]) -> Option<ZTransaction> {
    let ticker = &coin.as_ref().conf.ticker;
    let records = match coin
        .z_fields
        .shielded_history
        .recorded_transactions_containing_in_any_wallet(script_pubkey)
    {
        Ok(records) => records,
        // The kept own sends are still read (R39.11.26a); without one that counts, the servers are asked.
        Err(e) => {
            log::warn!(
                "ZCoin {}: the wallet database's send record could not be read ({}); reading the own sends \
                 kept outside it, then asking the servers",
                ticker,
                e
            );
            Vec::new()
        },
    };
    let mut unmined = Vec::new();
    for record in records {
        let Ok(tx) = read_tx(&record.raw) else { continue };
        if !pays_script(&tx, script_pubkey) {
            continue;
        }
        match record.mined_height {
            Some(height) => {
                log::info!(
                    "ZCoin {}: the wallet's own send record answers the already-sent question: payment {} \
                     (mined at height {}); no server asked",
                    ticker,
                    hex::encode(txid_display(&tx).0),
                    height
                );
                return Some(tx);
            },
            None => unmined.push(tx),
        }
    }
    let mut kept_txids = Vec::new();
    match coin
        .z_fields
        .shielded_history
        .kept_own_sends_containing_in_any_store(script_pubkey)
    {
        Ok(kept) => {
            for raw in kept {
                let Ok(tx) = read_tx(&raw) else { continue };
                if !pays_script(&tx, script_pubkey) || unmined.iter().any(|known| known.txid() == tx.txid()) {
                    continue;
                }
                kept_txids.push(tx.txid());
                unmined.push(tx);
            }
        },
        Err(e) => log::warn!(
            "ZCoin {}: the own sends kept outside the wallet database could not be read ({}); asking the servers",
            ticker,
            e
        ),
    }
    if unmined.is_empty() {
        return None;
    }
    let (tx, tip) = counting_unmined(client, ticker, unmined).await?;
    log::info!(
        "ZCoin {}: the wallet's own send record{} answers the already-sent question: payment {} \
         (unmined, not past its expiry height {}{}); no address query made",
        ticker,
        if kept_txids.contains(&tx.txid()) {
            " kept outside the wallet database"
        } else {
            ""
        },
        hex::encode(txid_display(&tx).0),
        u32::from(tx.expiry_height()),
        tip.map_or_else(String::new, |tip| format!(" at tip {}", tip))
    );
    Some(tx)
}

/// Whether `tx` has a transparent output of exactly `script_pubkey`.
fn pays_script(tx: &ZTransaction, script_pubkey: &[u8]) -> bool {
    tx.transparent_bundle().is_some_and(|bundle| {
        bundle
            .vout
            .iter()
            .any(|out| out.script_pubkey().0 .0.as_slice() == script_pubkey)
    })
}

/// The first of the unmined recorded sends that still counts, and the tip that judged it when the routed tip did.
async fn counting_unmined(
    client: &LightwalletdClient,
    ticker: &str,
    unmined: Vec<ZTransaction>,
) -> Option<(ZTransaction, Option<u64>)> {
    // Under R100 a record stops counting only when two hosts (or the trusted endpoint) put the tip past its expiry
    // height, each reading its own tip. One answer, a disagreement, an `Insufficient` coin or a silent trusted node
    // keep the record counting.
    if client.0.reads_agree() {
        let mut counting = None;
        for tx in unmined {
            let expiry = u64::from(u32::from(tx.expiry_height()));
            let expired = expiry != 0
                && match client.0.tip_past_agreed(expiry).await {
                    Ok(past) => past,
                    Err(e) => {
                        // `e` names the endpoints; it is for the debug log only.
                        log::debug!(
                            "ZCoin {}: the expiry of the recorded send could not be decided: {}",
                            ticker,
                            e
                        );
                        log::warn!(
                            "ZCoin {}: the expiry of the recorded send {} could not be decided; the record still counts",
                            ticker,
                            hex::encode(txid_display(&tx).0)
                        );
                        false
                    },
                };
            if !expired {
                counting = Some(tx);
                break;
            }
        }
        Some((counting?, None))
    } else {
        let tip = match client.0.confirmation_tip().await {
            Ok(tip) => tip,
            Err(e) => {
                log::warn!(
                    "ZCoin {}: the tip could not be read to judge the expiry of the recorded send ({}); \
                     asking the servers",
                    ticker,
                    e
                );
                return None;
            },
        };
        let tx = unmined.into_iter().find(|tx| {
            let expiry = u64::from(u32::from(tx.expiry_height()));
            expiry == 0 || tip <= expiry
        })?;
        Some((tx, Some(tip)))
    }
}

/// `check_if_my_payment_sent` for a ZHTLC coin. Yields the Zcash-transaction arm.
pub(crate) fn check_if_my_payment_sent(
    coin: ZCoin,
    time_lock: u32,
    my_pub: &[u8],
    other_pub: &[u8],
    secret_hash: &[u8],
    search_from_block: u64,
) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
    let my_public = try_fus!(Public::from_slice(my_pub));
    let script = payment_script(
        time_lock,
        secret_hash,
        &my_public,
        &try_fus!(Public::from_slice(other_pub)),
    );
    let hash = dhash160(&script);
    let fut = async move {
        match &coin.as_ref().rpc_client {
            // Over lightwalletd the answer comes from the dual-encoding index probe. "Not sent" is only
            // returned when a healthy endpoint answered every read over a gap-free window; anything
            // less is an error, because an empty answer here would double-fund the payment.
            UtxoRpcClientEnum::LightWalletD(client) => {
                let script_pubkey = Builder::build_p2sh(&hash.into()).to_bytes();
                // The wallet's own record of what it sent answers "sent" before any server is asked
                // (R39.11.26), also when kept outside a rebuilt wallet database (R39.11.26a); it never
                // answers "not sent".
                if let Some(tx) = recorded_own_send(&coin, client, &script_pubkey).await {
                    return Ok(Some(TransactionEnum::from(tx)));
                }
                let log = DetectionLog {
                    coin: &coin.as_ref().conf.ticker,
                    polling: false,
                };
                let outcome = match client.0.detect_funding(&script_pubkey, search_from_block, &log).await {
                    Ok(outcome) => outcome,
                    // No admitted endpoint gave an answer: the activation's Electrum servers are asked
                    // (R39.11.25); their "sent" carries the payment itself.
                    Err(e) => {
                        // Two lightwalletd endpoints that differ end the attempt (R100 item 8).
                        let asked = if e.is_disagreement() {
                            Err(FallbackError::NotConfigured)
                        } else {
                            coin.z_fields
                                .electrum_fallback
                                .already_sent(client.backend(), &script_pubkey, &log)
                                .await
                        };
                        return match asked {
                            Ok(SentAnswer::Sent(tx)) => Ok(Some(TransactionEnum::from(tx))),
                            Ok(SentAnswer::NotSent) => Ok(None),
                            Err(fallback) => Err(report_undetermined(&coin, e, fallback)),
                        };
                    },
                };
                match outcome {
                    SentOutcome::NotSent => Ok(None),
                    SentOutcome::Sent(FundingFound::Transaction { tx, .. }) => {
                        Ok(Some(TransactionEnum::from(read_tx(&tx)?)))
                    },
                    SentOutcome::Sent(FundingFound::Listed { txid }) => {
                        let raw = if client.0.reads_agree() {
                            client.0.own_payment_agreed(txid).await
                        } else {
                            client.0.transaction(txid).await.map_err(|e| e.to_string())
                        }
                        .map_err(|e| {
                            format!("the payment was found but its transaction could not be fetched: {}", e)
                        })?;
                        Ok(Some(TransactionEnum::from(read_tx(&raw.data)?)))
                    },
                }
            },
            UtxoRpcClientEnum::Native(client) => {
                let target_addr = keys::Address {
                    t_addr_prefix: coin.as_ref().conf.p2sh_t_addr_prefix,
                    prefix: coin.as_ref().conf.p2sh_addr_prefix,
                    hash: hash.into(),
                    checksum_type: coin.as_ref().conf.checksum_type,
                    hrp: coin.as_ref().conf.bech32_hrp.clone(),
                    addr_format: coin.addr_format().clone(),
                };
                let target_addr = target_addr.to_string();
                let is_imported = try_s!(client.is_address_imported(&target_addr).await);
                if !is_imported {
                    return Ok(None);
                }
                let received_by_addr = try_s!(client.list_received_by_address(0, true, true).compat().await);
                for item in received_by_addr {
                    if item.address == target_addr && !item.txids.is_empty() {
                        let tx_bytes = try_s!(client.get_transaction_bytes(&item.txids[0]).compat().await);
                        let tx = read_tx(tx_bytes.0.as_slice())?;
                        return Ok(Some(tx.into()));
                    }
                }
                Ok(None)
            },
            UtxoRpcClientEnum::Electrum(_) => ERR!("a ZHTLC coin is never served by an Electrum client"),
        }
    };
    Box::new(fut.boxed().compat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::z_coin::z_lightwalletd::txid_display_to_internal;
    use crate::z_coin::z_tx_read_fixtures::{V4_HEIGHT_176_HEX, V6_HEIGHT_68370_HEX};
    use chain::Transaction as UtxoTx;
    use kdf_crypto::dhash256;
    use serialization::deserialize;
    use zcash_primitives::transaction::TxVersion;

    /// One spend wait warns once: the first undetermined poll is `warn`, every later poll of the same
    /// wait is `info`; a new wait warns again.
    #[test]
    fn a_spend_wait_warns_only_at_its_first_undetermined_poll() {
        use log::log_crate::Level;
        let mut warned = false;
        let levels: Vec<Level> = (0..4).map(|_| spend_wait_log_level(&mut warned)).collect();
        assert_eq!(levels, vec![Level::Warn, Level::Info, Level::Info, Level::Info]);

        let mut next_wait = false;
        assert_eq!(spend_wait_log_level(&mut next_wait), Level::Warn);
    }

    /// Internal-order identifier of the version-4 recording (height 176).
    const V4_TXID_INTERNAL: &str = "c4b5c4ebc84166dcecd6e682586d1fb0af8db05ddd948269b03f4adb4d5a8f81";
    /// Internal-order identifier of the version-6 recording (height 68370).
    const V6_TXID_INTERNAL: &str = "1b05636c5c796730b8a87588c27b2f93c00e792412ab0ac3e124c69902088098";

    fn bytes_of(hex_str: &str) -> Vec<u8> { hex::decode(hex_str).expect("fixture is valid hex") }

    fn compact(len: usize) -> Vec<u8> {
        assert!(len < 0xfd);
        vec![len as u8]
    }

    /// A hand-assembled transparent-only transaction, so a test can choose the output script, value
    /// and input script. `v5` selects the ZIP-225 layout, otherwise version 4.
    fn transparent_tx(v5: bool, out_script: &[u8], out_value: u64, in_script: &[u8]) -> Vec<u8> {
        transparent_tx_on_branch(v5, NU5_BRANCH_ID, out_script, out_value, in_script)
    }

    /// The consensus branch identifier of NU5 and of NU7 (ZIP 244 / ZIP 259), as a version-5 header carries it.
    const NU5_BRANCH_ID: u32 = 0xC2D6_D0B4;
    const NU7_BRANCH_ID: u32 = 0x7719_0AD9;

    /// [`transparent_tx`] with the consensus branch identifier of a version-5 header chosen by the caller.
    fn transparent_tx_on_branch(
        v5: bool,
        branch_id: u32,
        out_script: &[u8],
        out_value: u64,
        in_script: &[u8],
    ) -> Vec<u8> {
        let mut b = Vec::new();
        if v5 {
            b.extend_from_slice(&0x8000_0005u32.to_le_bytes());
            b.extend_from_slice(&0x26A7_270Au32.to_le_bytes());
            b.extend_from_slice(&branch_id.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes()); // lock time
            b.extend_from_slice(&1_000_000u32.to_le_bytes()); // expiry height
        } else {
            b.extend_from_slice(&0x8000_0004u32.to_le_bytes());
            b.extend_from_slice(&0x892F_2085u32.to_le_bytes());
        }
        b.push(1); // one input
        b.extend_from_slice(&[0x11; 32]);
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&compact(in_script.len()));
        b.extend_from_slice(in_script);
        b.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        b.push(1); // one output
        b.extend_from_slice(&out_value.to_le_bytes());
        b.extend_from_slice(&compact(out_script.len()));
        b.extend_from_slice(out_script);
        if v5 {
            b.extend_from_slice(&[0, 0, 0]); // no Sapling spends, no Sapling outputs, no Orchard actions
        } else {
            b.extend_from_slice(&0u32.to_le_bytes()); // lock time
            b.extend_from_slice(&1_000_000u32.to_le_bytes()); // expiry height
            b.extend_from_slice(&0i64.to_le_bytes()); // value balance
            b.extend_from_slice(&[0, 0, 0]); // no Sapling spends, outputs or joinsplits
        }
        b
    }

    fn p2sh_script(redeem: &[u8]) -> Vec<u8> {
        let mut s = vec![0xa9, 0x14];
        s.extend_from_slice(dhash160(redeem).as_slice());
        s.push(0x87);
        s
    }

    /// An HTLC-spend-shaped input script: `<sig> <secret> OP_0 <redeem>`.
    fn spend_script_sig(secret: &[u8; 32], redeem: &[u8]) -> Vec<u8> {
        let mut s = vec![0x01, 0xaa, 0x20];
        s.extend_from_slice(secret);
        s.push(0x00);
        s.push(redeem.len() as u8);
        s.extend_from_slice(redeem);
        s
    }

    /// T39.11.e, the defect. For a recorded version-6 transaction the shared parser has no identifier to
    /// offer at all -- it refuses the bytes, because it applies the version-4 field layout to them --
    /// and the one identifier rule it owns, double-SHA256 of the bytes, is not the version-6 identifier.
    /// The Zcash reader reads the bytes and returns exactly the chain's identifier.
    ///
    /// Were the shared parser ever to accept such bytes (an "extension"), it would label them with the
    /// double-SHA256 digest asserted unequal below; the assertion that it refuses them today is the pin
    /// that must be revisited, not relaxed, if that happens (R39.11.16a: it shall not be extended).
    #[test]
    fn a_v6_transaction_has_no_txid_from_the_shared_parser_and_the_right_one_from_the_zcash_reader() {
        let raw = bytes_of(V6_HEIGHT_68370_HEX);

        let routed = read_tx(&raw).expect("the Zcash reader reads version 6");
        assert_eq!(routed.version(), TxVersion::V6);
        assert_eq!(hex::encode(txid_internal(&routed).as_slice()), V6_TXID_INTERNAL);
        assert_ne!(
            txid_internal(&routed),
            dhash256(&raw),
            "a version-6 identifier is the ZIP-244 digest, not a double-SHA256 of the bytes"
        );

        let shared = deserialize::<_, UtxoTx>(raw.as_slice());
        assert!(shared.is_err(), "the shared parser cannot read a version-6 transaction");

        // The shared parser's identifier rule, on a transaction it does read, is the double-SHA256 of the
        // bytes -- the rule this transaction's real identifier disagrees with.
        let v4_raw = bytes_of(V4_HEIGHT_176_HEX);
        let v4: UtxoTx = deserialize(v4_raw.as_slice()).expect("the shared parser reads version 4");
        assert_eq!(v4.hash(), dhash256(&v4_raw));
    }

    /// T39.11.e, R39.11.16a(a): version 4 is still read, with the identifier, the transparent view and
    /// the bytes the shared parser produces for it.
    #[test]
    fn a_v4_transaction_reads_identically_through_the_routed_and_the_shared_parser() {
        let raw = bytes_of(V4_HEIGHT_176_HEX);
        let routed = read_tx(&raw).expect("the Zcash reader reads version 4");
        assert_eq!(routed.version(), TxVersion::V4);
        assert_eq!(hex::encode(txid_internal(&routed).as_slice()), V4_TXID_INTERNAL);

        let shared: UtxoTx = deserialize(raw.as_slice()).expect("the shared parser reads version 4");
        assert_eq!(txid_internal(&routed), shared.hash());
        assert_eq!(u32::from(routed.expiry_height()), shared.expiry_height);
        let bundle = routed.transparent_bundle().expect("recording has a transparent bundle");
        assert_eq!(bundle.vin.len(), shared.inputs.len());
        assert_eq!(bundle.vout.len(), shared.outputs.len());
        for (z, u) in bundle.vout.iter().zip(shared.outputs.iter()) {
            assert_eq!(u64::from(z.value()), u.value);
            assert_eq!(z.script_pubkey().0 .0, u.script_pubkey.to_vec());
        }
        let mut written = Vec::new();
        routed.write(&mut written).expect("writing succeeds");
        assert_eq!(written, raw, "round trip");
    }

    /// R39.11.16a(c): the three byte-order boundaries, on an identifier that is not byte-order
    /// symmetric. Internal order is what `find_output_spend` and the lightwalletd lookup take; display
    /// order is the caller-facing form; the conversion between them is the one reversal.
    #[test]
    fn the_identifier_byte_orders_are_pinned_at_each_boundary() {
        let routed = read_tx(&bytes_of(V6_HEIGHT_68370_HEX)).expect("readable");
        let internal = txid_internal(&routed);
        let display = txid_display(&routed);
        assert_eq!(hex::encode(internal.as_slice()), V6_TXID_INTERNAL);
        let mut reversed = internal.take();
        reversed.reverse();
        assert_ne!(
            reversed,
            internal.take(),
            "the fixture's identifier is not byte-order symmetric"
        );
        assert_eq!(display.0, reversed, "display order is the reversal of internal order");
        assert_eq!(
            txid_display_to_internal(&display),
            internal.take(),
            "lookup takes internal order"
        );
        assert_eq!(display, H256Json::from(internal.take()).reversed());
    }

    /// T39.11.e: each step's decision is the same under the routed and the shared parser. Since the
    /// version-5 layout in the shared parser, that holds for versions 4 and 5 (CRD ch.39 status note of
    /// 2026-11-17 under R39.11.15); for version 5 the transaction id of the shared parser is the ZIP-244
    /// id the Zcash library computes, a cross-check of the two implementations.
    #[test]
    fn the_payment_output_decision_is_the_same_under_both_parsers_for_v4_and_v5() {
        let redeem = b"a stand-in redeem script".to_vec();
        let expected = p2sh_script(&redeem);
        let amount = 123_456u64;
        let secret = [7u8; 32];

        // Version 4, and version 5 under the NU5 and the NU7 branch identifiers (the transaction version
        // since NU7 is 5 or 6, also for a transparent-only transaction).
        for (v5, branch_id) in [(false, NU5_BRANCH_ID), (true, NU5_BRANCH_ID), (true, NU7_BRANCH_ID)] {
            let raw = transparent_tx_on_branch(v5, branch_id, &expected, amount, &spend_script_sig(&secret, &redeem));
            let routed = read_tx(&raw).expect("routed reader accepts the transaction");
            assert_eq!(routed.version(), if v5 { TxVersion::V5 } else { TxVersion::V4 });
            assert_eq!(check_payment_output(&routed, &expected, amount), Ok(()));
            assert!(check_payment_output(&routed, &expected, amount + 1)
                .unwrap_err()
                .contains("amount mismatch"));
            assert!(check_payment_output(&routed, &p2sh_script(b"another"), amount)
                .unwrap_err()
                .contains("script mismatch"));

            let secret_hash = dhash160(&secret);
            let routed_secret = extract_secret(secret_hash.as_slice(), &raw);
            assert_eq!(routed_secret, Ok(secret.to_vec()), "v5={v5} branch={branch_id:#x}");
            assert!(extract_secret(dhash160(b"wrong").as_slice(), &raw).is_err());

            let shared: UtxoTx = deserialize(raw.as_slice()).expect("the shared parser reads versions 4 and 5");
            assert_eq!(shared.hash(), txid_internal(&routed), "v5={v5}");
            if v5 {
                assert_ne!(txid_internal(&routed), dhash256(&raw), "ZIP-244, not double-SHA256");
            }
            assert_eq!(shared.outputs[0].script_pubkey.to_vec(), expected, "v5={v5}");
            assert_eq!(shared.outputs[0].value, amount, "v5={v5}");
            assert_eq!(
                utxo_common::extract_secret(secret_hash.as_slice(), &raw),
                routed_secret,
                "secret extraction decides the same under both parsers (v5={v5})"
            );
        }
    }

    /// The wait step takes the expiry height from the routed reader.
    #[test]
    fn the_expiry_height_comes_from_the_routed_reader_for_both_versions() {
        for v5 in [false, true] {
            let raw = transparent_tx(v5, &p2sh_script(b"r"), 1, &[0x00]);
            assert_eq!(
                u32::from(read_tx(&raw).expect("readable").expiry_height()),
                1_000_000,
                "v5={v5}"
            );
        }
    }

    /// A payment with no transparent output 0 is refused, not defaulted.
    #[test]
    fn a_payment_without_a_transparent_output_is_refused() {
        let routed = read_tx(&bytes_of(V6_HEIGHT_68370_HEX)).expect("readable");
        assert!(check_payment_output(&routed, &p2sh_script(b"r"), 1).is_err());
        assert!(script_pubkey_at(&routed, 0).is_err());
    }

    /// R39.11.16a(b), T39.11.e: no swap step of a ZHTLC coin reaches the shared UTXO parser. The
    /// swap-operations file and the HTLC builder must name none of the shared parser-bound helpers
    /// and must not call the shared deserializer; the market-coin operations in `z_coin.rs` that read
    /// transaction bytes are checked on the lines that make them.
    #[test]
    fn no_swap_step_of_a_zhtlc_coin_reaches_the_shared_utxo_parser() {
        let swap_ops = include_str!("z_swap_ops.rs");
        let htlc = include_str!("z_htlc.rs");
        let coin = include_str!("../z_coin.rs");
        let shared_helpers = [
            "utxo_common::validate_maker_payment",
            "utxo_common::validate_taker_payment",
            "utxo_common::check_if_my_payment_sent",
            "utxo_common::search_for_swap_tx_spend",
            "utxo_common::extract_secret",
            "utxo_common::wait_for_confirmations",
            "utxo_common::wait_for_output_spend(",
            "utxo_common::tx_enum_from_bytes",
        ];
        for source in [swap_ops, htlc, coin] {
            for helper in shared_helpers {
                // The wasm build keeps its own stub, which is a separate file and not built here.
                let lines: Vec<&str> = source.lines().collect();
                for (n, line) in lines.iter().enumerate() {
                    if line.contains(helper) && !line.trim_start().starts_with("//") {
                        let wasm_gated = lines[n.saturating_sub(3)..n]
                            .iter()
                            .any(|l| l.contains("target_arch = \"wasm32\"") && !l.contains("not(target_arch"));
                        assert!(wasm_gated, "line {} reaches {}", n + 1, helper);
                    }
                }
            }
        }
        for source in [swap_ops, htlc] {
            assert!(
                !source
                    .lines()
                    .any(|l| l.contains("deserialize(") && !l.trim_start().starts_with("//")),
                "the swap path must not call the shared deserializer"
            );
            assert!(
                !source
                    .lines()
                    .any(|l| l.contains("UtxoTx") && !l.trim_start().starts_with("//")),
                "the swap path must not name the shared UTXO transaction type"
            );
        }
    }

    /// A live ARRR (pre-Ironwood, version 4) taker payment that was refunded on chain, and its refund; public
    /// chain data. The payment's HTLC: lock time 1790664056, refund key = the taker's, spend key = the
    /// maker's, secret hash160 `cb03f4f7...`.
    const LIVE_PAYMENT_HEX: &str = include_str!("test-fixtures/arrr-htlc-payment-75566e4d.hex");
    const LIVE_REFUND_HEX: &str = include_str!("test-fixtures/arrr-htlc-refund-0496f6d3.hex");
    const LIVE_PAYMENT_TXID_DISPLAY: &str = "75566e4d322874d79db2661d334fa404e449df15723b482957815fef203cf1e2";
    const LIVE_PAYMENT_TXID_INTERNAL: &str = "e2f13c20ef5f815729483b7215df49e404a44f331d66b29dd77428324d6e5675";
    const LIVE_TIME_LOCK: u32 = 1_790_664_056;
    const LIVE_TAKER_KEY: &str = "03cd3144d880ce80ce9f2f4c24feb12d011bd6f067cdb44dcd2c41438923d64fe2";
    const LIVE_MAKER_KEY: &str = "02ccd091588f2acb3b5320dc53950f7b00fff8dfae39286d745e96bed48f49c580";
    const LIVE_SECRET_HASH: &str = "cb03f4f75479eb6731672f14069d05e1a08d8349";

    fn live_key(hex_key: &str) -> Public { Public::from_slice(&bytes_of(hex_key)).expect("a valid public key") }

    fn live_payment_outputs() -> PaymentOutputs {
        let tx = read_tx(&bytes_of(LIVE_PAYMENT_HEX.trim())).expect("the live payment is readable");
        PaymentOutputs {
            tx_hash: txid_internal(&tx),
            spent_script_pubkey: script_pubkey_at(&tx, DEFAULT_SWAP_VOUT).expect("output 0").into(),
        }
    }

    /// T39.5.4: with the swap's own key pair the live payment pays the rebuilt HTLC script.
    #[test]
    fn ensure_payment_pays_htlc_accepts_live_arrr_payment_with_swap_key() {
        let payment = live_payment_outputs();
        assert_eq!(hex::encode(payment.tx_hash.as_slice()), LIVE_PAYMENT_TXID_INTERNAL);
        // The taker's payment: the taker holds the refund key, the maker the spend key.
        let verdict = ensure_payment_pays_htlc(
            LIVE_TIME_LOCK,
            &live_key(LIVE_TAKER_KEY),
            &live_key(LIVE_MAKER_KEY),
            &bytes_of(LIVE_SECRET_HASH),
            &payment,
            DEFAULT_SWAP_VOUT,
        );
        assert_eq!(verdict, Ok(()));
    }

    /// T39.5.4: a key that is not the swap's (here: any other, such as a persistent key) is the hard stop,
    /// and the message names the payment by its display-order transaction id.
    #[test]
    fn ensure_payment_pays_htlc_rejects_with_persistent_key_and_prints_display_txid() {
        let payment = live_payment_outputs();
        let persistent = live_key("02d74dc5ec4c823f40dae5c563d7b22aab52c80f9f18226f47ea6d83107618df62");
        let err = ensure_payment_pays_htlc(
            LIVE_TIME_LOCK,
            &persistent,
            &live_key(LIVE_MAKER_KEY),
            &bytes_of(LIVE_SECRET_HASH),
            &payment,
            DEFAULT_SWAP_VOUT,
        )
        .unwrap_err();
        assert!(
            err.contains("does not pay the HTLC script this swap negotiated"),
            "{err}"
        );
        assert!(
            err.contains(LIVE_PAYMENT_TXID_DISPLAY),
            "display-order txid missing: {err}"
        );
        assert!(
            !err.contains(LIVE_PAYMENT_TXID_INTERNAL),
            "byte-reversed txid printed: {err}"
        );
    }

    /// R39.5.4: the key choice asks `check_payment_pays_htlc`. The live payment, built with the swap's own
    /// key pair, is paid by the swap key and is another script for any other key; the answer names the
    /// payment in display order.
    #[test]
    fn check_payment_pays_htlc_matches_the_swap_key_and_names_the_payment_otherwise() {
        let payment = bytes_of(LIVE_PAYMENT_HEX.trim());
        let secret_hash = bytes_of(LIVE_SECRET_HASH);
        let (taker, maker) = (live_key(LIVE_TAKER_KEY), live_key(LIVE_MAKER_KEY));
        assert_eq!(
            check_payment_pays_htlc(LIVE_TIME_LOCK, &taker, &maker, &secret_hash, &payment),
            Ok(HtlcPaymentCheck::Pays)
        );
        let persistent = live_key("02d74dc5ec4c823f40dae5c563d7b22aab52c80f9f18226f47ea6d83107618df62");
        assert_eq!(
            check_payment_pays_htlc(LIVE_TIME_LOCK, &persistent, &maker, &secret_hash, &payment),
            Ok(HtlcPaymentCheck::PaysAnotherScript {
                payment_id: LIVE_PAYMENT_TXID_DISPLAY.to_owned()
            })
        );
        assert!(check_payment_pays_htlc(LIVE_TIME_LOCK, &taker, &maker, &secret_hash, &[0x01, 0x02]).is_err());
    }

    /// R39.5.4, the fallback: a payment built with the persistent key is paid by the persistent key and is
    /// another script for the swap's per-swap key, so a recovery that tries the swap key first and the
    /// persistent key next lands on the persistent key.
    #[test]
    fn a_payment_built_with_the_persistent_key_matches_only_the_persistent_key() {
        let (persistent, per_swap, maker) = (
            live_key("02d74dc5ec4c823f40dae5c563d7b22aab52c80f9f18226f47ea6d83107618df62"),
            live_key(LIVE_TAKER_KEY),
            live_key(LIVE_MAKER_KEY),
        );
        let secret_hash = bytes_of(LIVE_SECRET_HASH);
        let redeem = payment_script(LIVE_TIME_LOCK, &secret_hash, &persistent, &maker);
        let raw = transparent_tx(false, &p2sh_script(&redeem), 100_000, &[0x00]);

        assert!(matches!(
            check_payment_pays_htlc(LIVE_TIME_LOCK, &per_swap, &maker, &secret_hash, &raw),
            Ok(HtlcPaymentCheck::PaysAnotherScript { .. })
        ));
        assert_eq!(
            check_payment_pays_htlc(LIVE_TIME_LOCK, &persistent, &maker, &secret_hash, &raw),
            Ok(HtlcPaymentCheck::Pays)
        );
        // The counterparty's payment: this node's key is the spend key.
        let redeem = payment_script(LIVE_TIME_LOCK, &secret_hash, &maker, &persistent);
        let raw = transparent_tx(false, &p2sh_script(&redeem), 100_000, &[0x00]);
        assert_eq!(
            check_payment_pays_htlc(LIVE_TIME_LOCK, &maker, &persistent, &secret_hash, &raw),
            Ok(HtlcPaymentCheck::Pays)
        );
    }

    /// A live ARRR (version 4) maker payment of a September swap, which another build saved with an HTLC public
    /// key that is not the public key of its saved private key; public chain data. The payment's HTLC: lock time
    /// 1790763971, refund key `032d2807...`, spend key `028a603b...`, secret hash160 `3b2403de...`.
    const SEPTEMBER_PAYMENT_HEX: &str = include_str!("test-fixtures/arrr-htlc-payment-50408ff4.hex");
    const SEPTEMBER_TIME_LOCK: u32 = 1_790_763_971;
    const SEPTEMBER_REFUND_KEY: &str = "032d28070ec423fa8af21fb45d95c695c35591fa1639ce8ac4a4959fdc466377fa";
    const SEPTEMBER_SPEND_KEY: &str = "028a603ba6b638e4d4b39c3ee73db8e10bef607b81605d2cc772608439173f6656";
    const SEPTEMBER_SECRET_HASH: &str = "3b2403de80c871ca25719119e9a84a3ba96c3a68";

    /// R39.5.4, the real payment of the key-pair defect: the real shielded-coin check says the payment pays the
    /// script rebuilt with refund key `032d2807...` and spend key `028a603b...`, and another script for any
    /// other refund key, such as a persistent key.
    #[test]
    fn check_payment_pays_htlc_on_the_real_september_payment_matches_only_its_refund_key() {
        let payment = bytes_of(SEPTEMBER_PAYMENT_HEX.trim());
        let secret_hash = bytes_of(SEPTEMBER_SECRET_HASH);
        let (refund, spend) = (live_key(SEPTEMBER_REFUND_KEY), live_key(SEPTEMBER_SPEND_KEY));
        assert_eq!(
            check_payment_pays_htlc(SEPTEMBER_TIME_LOCK, &refund, &spend, &secret_hash, &payment),
            Ok(HtlcPaymentCheck::Pays)
        );
        let persistent = live_key("02d74dc5ec4c823f40dae5c563d7b22aab52c80f9f18226f47ea6d83107618df62");
        assert!(matches!(
            check_payment_pays_htlc(SEPTEMBER_TIME_LOCK, &persistent, &spend, &secret_hash, &payment),
            Ok(HtlcPaymentCheck::PaysAnotherScript { .. })
        ));
        // The keys the other way round are another script too.
        assert!(matches!(
            check_payment_pays_htlc(SEPTEMBER_TIME_LOCK, &spend, &refund, &secret_hash, &payment),
            Ok(HtlcPaymentCheck::PaysAnotherScript { .. })
        ));
    }

    /// T39.5.4: the live refund's input script classifies as a refund, and it spends the live payment.
    #[test]
    fn classify_live_arrr_refund_as_refunded() {
        let refund = read_tx(&bytes_of(LIVE_REFUND_HEX.trim())).expect("the live refund is readable");
        let scripts = script_sigs(&refund);
        assert_eq!(scripts.len(), 1);
        assert_eq!(classify_swap_spend(&scripts[0], None), SwapSpendKind::Refunded);
        let bundle = refund.transparent_bundle().expect("transparent input");
        assert_eq!(
            &bundle.vin[0].prevout().hash()[..],
            txid_internal(&read_tx(&bytes_of(LIVE_PAYMENT_HEX.trim())).unwrap()).as_slice(),
            "the refund spends the live payment"
        );
    }

    /// (u7) CRD ch.51, status note of 2026-12-30 at the end of §51.6E: on the transparent side of the shielded coin
    /// a claim whose branch item is a one-byte zero push is a claim by the shared rule, and its secret is extracted;
    /// the same input script with a branch item that reads true is a refund.
    #[test]
    fn a_claim_with_a_one_byte_zero_branch_item_is_a_claim_on_the_transparent_side() {
        let secret = [7u8; 32];
        let secret_hash = dhash160(&secret);
        let redeem = b"a stand-in redeem script".to_vec();
        let input_script = |branch_item: &[u8]| {
            let mut s = vec![0x01, 0xaa, 0x20];
            s.extend_from_slice(&secret);
            s.extend_from_slice(branch_item);
            s.push(redeem.len() as u8);
            s.extend_from_slice(&redeem);
            s
        };
        for v5 in [false, true] {
            let raw = transparent_tx(v5, &p2sh_script(&redeem), 100_000, &input_script(&[0x01, 0x00]));
            let spend = read_tx(&raw).expect("readable");
            assert!(
                matches!(
                    classify_spend(spend, 0, secret_hash.as_slice()),
                    Ok(FoundSwapTxSpend::Spent(_))
                ),
                "v5={v5}"
            );
            assert_eq!(
                extract_secret(secret_hash.as_slice(), &raw),
                Ok(secret.to_vec()),
                "v5={v5}"
            );

            let raw = transparent_tx(v5, &p2sh_script(&redeem), 100_000, &input_script(&[0x52]));
            let spend = read_tx(&raw).expect("readable");
            assert!(
                matches!(
                    classify_spend(spend, 0, secret_hash.as_slice()),
                    Ok(FoundSwapTxSpend::Refunded(_))
                ),
                "v5={v5}"
            );
        }
    }

    /// Opt-in corpus check (`ARRR_IRONWOOD_FIXTURES` pointing at `local/arrr-ironwood-fixtures`, which is
    /// untracked third-party data): every recorded transaction is read by the routed reader with the
    /// chain's identifier, and the shared parser refuses every version-6 one.
    #[test]
    fn the_offline_corpus_is_read_by_the_routed_reader_and_refused_by_the_shared_one() {
        let Some(dir) = std::env::var_os("ARRR_IRONWOOD_FIXTURES") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("tx_index.json")).expect("index")).expect("json");
        let (mut v4, mut v6) = (0usize, 0usize);
        for entry in index.as_array().expect("array") {
            let txid_internal_hex = entry["txid_internal"].as_str().expect("txid");
            let height = entry["height"].as_u64().expect("height");
            let file = std::fs::read_dir(dir.join("raw"))
                .expect("raw dir")
                .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
                .find(|n| n.starts_with(&format!("h{height}_")) && n.contains(&txid_internal_hex[..12]))
                .expect("raw file");
            let raw = bytes_of(
                std::fs::read_to_string(dir.join("raw").join(file))
                    .expect("read")
                    .trim(),
            );
            let routed = read_tx(&raw).expect("routed reader reads the recording");
            assert_eq!(
                hex::encode(txid_internal(&routed).as_slice()),
                txid_internal_hex,
                "height {height}"
            );
            match routed.version() {
                TxVersion::V4 => v4 += 1,
                TxVersion::V6 => {
                    v6 += 1;
                    assert!(
                        deserialize::<_, UtxoTx>(raw.as_slice()).is_err(),
                        "height {height}: the shared parser cannot read version 6"
                    );
                    assert_ne!(
                        txid_internal_hex,
                        hex::encode(dhash256(&raw).as_slice()),
                        "height {height}"
                    );
                },
                other => panic!("height {height}: unexpected version {other:?}"),
            }
        }
        assert_eq!((v4, v6), (1, 18));
    }
}

/// R100: the expiry of the wallet's own unmined send record is judged by the endpoints' own tips.
#[cfg(test)]
mod own_send_expiry_tests {
    use super::*;
    use crate::swap_evidence::SwapEvidencePolicy;
    use crate::z_coin::z_coin_wallet_db::tests::test_params_with_zip212;
    use crate::z_coin::z_lightwalletd::tests::{info, test_addressing, FakeTransport, Script};
    use crate::z_coin::z_lightwalletd::{LightwalletdBackend, EXPIRY_MAX_TIP_GAP_BLOCKS};
    use std::sync::Arc;

    /// The expiry height every fixture transaction of this crate carries.
    const EXPIRY: u64 = 1_000_000;

    fn record() -> ZTransaction {
        let mut b = Vec::new();
        b.extend_from_slice(&0x8000_0004u32.to_le_bytes());
        b.extend_from_slice(&0x892F_2085u32.to_le_bytes());
        b.push(1);
        b.extend_from_slice(&[0x11; 32]);
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&[1, 0x51]);
        b.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        b.push(1);
        b.extend_from_slice(&1_000u64.to_le_bytes());
        b.extend_from_slice(&[1, 0x51]);
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&(EXPIRY as u32).to_le_bytes());
        b.extend_from_slice(&0i64.to_le_bytes());
        b.extend_from_slice(&[0, 0, 0]);
        let tx = read_tx(&b).expect("a readable transaction");
        assert_eq!(u64::from(u32::from(tx.expiry_height())), EXPIRY);
        tx
    }

    fn endpoint(tip: u64) -> Script {
        let mut server_info = info(u32::from(BranchId::Canopy), tip);
        server_info.sapling_activation_height = 2;
        Script {
            info: Some(Ok(server_info)),
            tip_floor: Some(tip),
            ..Script::default()
        }
    }

    /// A client whose endpoints `a`, `b` are at the given tips (`None`: no tip answers) under `policy`.
    fn rig(tips: &[Option<u64>], policy: SwapEvidencePolicy) -> (LightwalletdClient, Arc<FakeTransport>) {
        let transport = Arc::new(FakeTransport::default());
        let names = ["a", "b"];
        for (name, tip) in names.iter().zip(tips) {
            let mut script = endpoint(tip.unwrap_or(EXPIRY));
            if tip.is_none() {
                script.tip_floor = None;
            }
            transport.serve(name, script);
        }
        let backend = LightwalletdBackend::new(
            transport.clone(),
            names.iter().take(tips.len()).map(|s| (*s).to_owned()).collect(),
            crate::z_coin::z_lightwalletd::AdmissionPolicy::from_params(&test_params_with_zip212()),
            test_addressing(),
        )
        .with_swap_evidence(policy);
        (LightwalletdClient(Arc::new(backend)), transport)
    }

    fn two_nodes() -> SwapEvidencePolicy {
        SwapEvidencePolicy::TwoNodes {
            hosts: vec!["a".to_owned(), "b".to_owned()],
        }
    }

    async fn counts(client: &LightwalletdClient) -> bool {
        counting_unmined(client, "ARRR", vec![record()]).await.is_some()
    }

    #[tokio::test]
    async fn the_record_stops_counting_only_when_two_hosts_put_the_tip_past_its_expiry() {
        let (client, _) = rig(&[Some(EXPIRY + 1), Some(EXPIRY + 2)], two_nodes());
        assert!(!counts(&client).await);
    }

    /// Two hosts whose tips are further apart than the gap are no pair: the record keeps counting.
    #[tokio::test]
    async fn two_hosts_beyond_the_tip_gap_keep_the_record_counting() {
        let (client, _) = rig(
            &[Some(EXPIRY + 1), Some(EXPIRY + 1 + EXPIRY_MAX_TIP_GAP_BLOCKS + 1)],
            two_nodes(),
        );
        assert!(counts(&client).await);
    }

    #[tokio::test]
    async fn one_host_past_and_one_not_keeps_the_record_counting() {
        let (client, _) = rig(&[Some(EXPIRY + 1), Some(EXPIRY - 1)], two_nodes());
        assert!(counts(&client).await, "a disagreement leaves the answer 'sent'");
    }

    #[tokio::test]
    async fn one_answering_host_keeps_the_record_counting() {
        let (client, _) = rig(&[Some(EXPIRY + 1), None], two_nodes());
        assert!(counts(&client).await);
    }

    #[tokio::test]
    async fn two_hosts_that_are_not_past_the_expiry_keep_the_record_counting() {
        let (client, _) = rig(&[Some(EXPIRY - 1), Some(EXPIRY)], two_nodes());
        assert!(counts(&client).await);
    }

    #[tokio::test]
    async fn a_trusted_endpoint_past_the_expiry_stops_the_record_counting_and_a_silent_one_does_not() {
        let trusted = SwapEvidencePolicy::Trusted { node: "a".to_owned() };
        let (client, _) = rig(&[Some(EXPIRY + 1), Some(EXPIRY - 1)], trusted.clone());
        assert!(!counts(&client).await);

        let (client, _) = rig(&[None, Some(EXPIRY + 1)], trusted);
        assert!(counts(&client).await, "no other endpoint's tip is taken in its place");
    }

    #[tokio::test]
    async fn an_insufficient_coin_keeps_the_record_counting_and_reads_no_tip() {
        let (client, transport) = rig(&[Some(EXPIRY + 1)], SwapEvidencePolicy::Insufficient { hosts: 1 });
        assert!(counts(&client).await);
        assert_eq!(transport.called("a", "tip"), 0);
    }

    /// Without adoption the routed tip judges, as before.
    #[tokio::test]
    async fn without_adoption_the_routed_tip_judges() {
        let (client, _) = rig(&[Some(EXPIRY + 1)], SwapEvidencePolicy::NotAdopted);
        assert!(!counts(&client).await);
    }
}
