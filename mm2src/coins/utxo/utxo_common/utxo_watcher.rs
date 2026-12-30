// utxo_watcher — the watcher methods of the UTXO-standard, BCH and QTUM families (CRD ch.09 §9.10A items 1-4 and 6,
// §9.10B B2, B3 and B8). Every method that reads the chain makes one attempt; the caller owns retries, waits and
// deadlines. None of them broadcasts a transaction or hands one to a recovery hook.

use super::*;
use crate::swap_evidence::{self, SwapEvidencePolicy};
use crate::utxo::claim_fee_raise::UNKNOWN_TRANSACTION_PHRASE;
use crate::utxo::rpc_clients::{is_daemon_error_code, is_not_in_mempool_error, NativeClient, NativeClientImpl,
                               SpentOutputInfo, UtxoRpcError};
use crate::utxo::zip317::Zip317Bytes;
use crate::{FeeApproxStage, FoundSwapTxSpend, TransactionEnum, WatcherAnswer, WatcherSearchCursor,
            WatcherSearchForSwapTxSpendInput, WatcherSearchMakerPaymentSpendInput, WatcherSpend, WatcherSpendSearch,
            WatcherTxIndex, WatcherTxIndexGap, WatcherValidatePaymentInput, WatcherValidateTakerFeeInput};
use chain::TxHashAlgo;

/// Whether a coin of the UTXO-standard, BCH or QTUM family opts in to watching (CRD ch.09 §9.10B B1): it holds its
/// private key, as a single key or a software HD key. A coin signed by a hardware wallet does not opt in. The same
/// answer gates the watcher role too: a watcher node neither subscribes to the coin's watcher topic nor accepts a job
/// on it when the coin does not opt in, so it does not watch a hardware-signed coin either.
pub fn watcher_opts_in(coin: &UtxoCoinFields) -> bool { coin.priv_key_policy.key_pair().is_some() }

/// The answer to a transaction that the node does not know (yet).
const NOT_FOUND: &str = "the transaction is not found yet";
/// The fixed reason of a fetch of a transaction that failed.
const FETCH_FAILED: &str = "the read of the transaction failed";
/// The fixed reason of a node that served bytes that are not the transaction asked for.
const WRONG_TRANSACTION: &str = "the node served a transaction that is not the one asked for";

/// The transaction id as the coin's RPC takes it: the 32 bytes of CRD ch.09 R6b are the displayed transaction id.
fn rpc_txid(id: &[u8; 32]) -> H256Json { H256Json(*id) }

/// The displayed transaction id of `tx`, in the orientation of CRD ch.09 R6b.
fn display_txid(tx: &UtxoTx) -> H256Json { tx.hash().reversed().into() }

/// The phrase of an older daemon (Zcash- and Komodo-derived ones among them) for a transaction it does not know.
const NO_INFORMATION_PHRASE: &str = "no information available about transaction";
/// The phrase of a daemon without a transaction index for a transaction it does not know.
const NO_MEMPOOL_TRANSACTION_PHRASE: &str = "no such mempool transaction";

/// Whether `error`, the failed fetch of a transaction by its id, is the node's answer that it does not know the
/// transaction: a daemon's error code -5 (as a JSON-RPC error answer, or named in the text of an HTTP error status),
/// or an Electrum server's error that carries one of the daemons' phrases for an unknown transaction (case ignored).
/// Any other error answer (a daemon still loading its blocks, a rate limit, a server's own error) is not.
fn fetch_says_not_found(error: &UtxoRpcError) -> bool {
    match error {
        UtxoRpcError::Transport(e) => is_not_in_mempool_error(e),
        UtxoRpcError::ResponseParseError(e) => {
            let text = e.to_string().to_ascii_lowercase();
            is_not_in_mempool_error(e)
                || [
                    UNKNOWN_TRANSACTION_PHRASE,
                    NO_INFORMATION_PHRASE,
                    NO_MEMPOOL_TRANSACTION_PHRASE,
                ]
                .iter()
                .any(|phrase| text.contains(phrase))
        },
        UtxoRpcError::InvalidResponse(_) | UtxoRpcError::Internal(_) => false,
    }
}

/// The answer to a failed fetch of a transaction by its id: the node's answer that it does not know the transaction
/// is *not yet*; any other failure is undetermined. The node's text goes to the debug log only.
fn fetch_failure<T>(error: &UtxoRpcError) -> WatcherAnswer<T> {
    debug!("watcher: the fetch of a transaction failed: {}", error);
    let not_found = fetch_says_not_found(error);
    if not_found {
        WatcherAnswer::NotYet(NOT_FOUND.to_owned())
    } else {
        WatcherAnswer::Undetermined(swap_evidence::undetermined(FETCH_FAILED, &[]))
    }
}

/// Reads the transaction a node served for `txid` and checks that it is that transaction. A node that served
/// unreadable bytes or another transaction gives an undetermined read.
fn served_transaction(tx_hash_algo: TxHashAlgo, bytes: &[u8], txid: &H256Json) -> Result<UtxoTx, String> {
    let mut tx: UtxoTx = match read_utxo_tx(bytes) {
        Ok(tx) => tx,
        Err(e) => {
            debug!("watcher: the node served an unreadable transaction: {:?}", e);
            return Err(swap_evidence::undetermined(WRONG_TRANSACTION, &[]));
        },
    };
    tx.tx_hash_algo = tx_hash_algo;
    if display_txid(&tx) != *txid {
        return Err(swap_evidence::undetermined(WRONG_TRANSACTION, &[]));
    }
    Ok(tx)
}

/// The data pushed by the instructions of `script`, in order; `None` for an instruction that pushes nothing, and
/// `Err` for a script that cannot be read.
fn script_pushes(script: &Script) -> Result<Vec<Option<Vec<u8>>>, String> {
    script
        .iter()
        .map(|instruction| {
            instruction
                .map(|i| i.data.map(<[u8]>::to_vec))
                .map_err(|_| "the script cannot be read".to_owned())
        })
        .collect()
}

/// The watcher's taker-fee check (CRD ch.09 R10b, §9.10B B3).
pub fn watcher_validate_taker_fee<T>(
    coin: T,
    input: WatcherValidateTakerFeeInput,
) -> Box<dyn Future<Item = WatcherAnswer<()>, Error = String> + Send>
where
    T: UtxoCommonOps + Send + Sync + 'static,
{
    let fut = async move { watcher_check_taker_fee(&coin, input, now_ms() / 1000).await };
    Box::new(fut.boxed().compat())
}

/// [`watcher_validate_taker_fee`] at the time `now` (seconds): one fetch of the fee transaction by its id; every
/// input signed by the publishing key; not confirmed before the taker-coin start block; a lock time not older than
/// the lock duration; output [`DEFAULT_FEE_VOUT`] pays the DEX fee address of `input.fee_addr`. No amount is checked.
pub(crate) async fn watcher_check_taker_fee<T: UtxoCommonOps>(
    coin: &T,
    input: WatcherValidateTakerFeeInput,
    now: u64,
) -> Result<WatcherAnswer<()>, String> {
    let fee_address = address_from_raw_pubkey(
        &input.fee_addr,
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    )
    .map_err(|e| format!("the DEX fee key the caller passed is not usable: {e}"))?;

    let txid = rpc_txid(&input.taker_fee_hash);
    let verbose = match coin.as_ref().rpc_client.get_verbose_transaction(&txid).compat().await {
        Ok(verbose) => verbose,
        Err(e) => return Ok(fetch_failure(e.get_inner())),
    };
    let tx = match served_transaction(coin.as_ref().tx_hash_algo, &verbose.hex.0, &txid) {
        Ok(tx) => tx,
        Err(undetermined) => return Ok(WatcherAnswer::Undetermined(undetermined)),
    };

    // An input whose key cannot be read is not signed by the taker's key.
    if !check_all_inputs_signed_by_pub(&tx, &input.sender_pubkey).unwrap_or(false) {
        return Ok(WatcherAnswer::Refused(
            "an input of the fee transaction is not signed by the taker's key".to_owned(),
        ));
    }
    match is_tx_confirmed_before_block(coin, &verbose, input.min_block_number).await {
        Ok(false) => {},
        Ok(true) => {
            return Ok(WatcherAnswer::Refused(
                "the fee transaction was confirmed before the taker-coin start block".to_owned(),
            ))
        },
        Err(e) => {
            debug!("watcher: the read of the block count failed: {}", e);
            return Ok(WatcherAnswer::Undetermined(swap_evidence::undetermined(
                "the read of the block count failed",
                &[],
            )));
        },
    }
    if (tx.lock_time as u64).saturating_add(input.lock_duration) < now {
        return Ok(WatcherAnswer::Refused(
            "the fee transaction's lock time is older than the lock duration".to_owned(),
        ));
    }
    let expected_script = Builder::build_p2pkh(&fee_address.hash).to_bytes();
    match tx.outputs.get(DEFAULT_FEE_VOUT) {
        Some(output) if output.script_pubkey == expected_script => Ok(WatcherAnswer::Passed(())),
        _ => Ok(WatcherAnswer::Refused(
            "the fee output does not pay the DEX fee address".to_owned(),
        )),
    }
}

/// The watcher's taker-payment check (CRD ch.09 §9.10A item 1, §9.10B B3).
pub fn watcher_validate_taker_payment<T>(
    coin: T,
    policy: SwapEvidencePolicy,
    input: WatcherValidatePaymentInput,
) -> Box<dyn Future<Item = WatcherAnswer<TransactionEnum>, Error = String> + Send>
where
    T: UtxoCommonOps + Clone + Send + Sync + 'static,
{
    let fut = async move { watcher_check_taker_payment(&coin, &policy, input).await };
    Box::new(fut.boxed().compat())
}

/// [`watcher_validate_taker_payment`]: one fetch of the payment by its id. Not found, or found with fewer
/// confirmations than the smaller of the requested count and one (counted as notarized when the input requires it),
/// or not SPV-provable where the coin proves payments, is *not yet*. Then every input must be signed by the taker's
/// key, output 0 must pay the HTLC of the taker lock time, the secret hash, the taker key (refunding) and the maker
/// key (claiming), and the last push of the refund template's first scriptSig must be that redeem script; a failure
/// is *refused*. On a pass the fetched payment is returned.
pub(crate) async fn watcher_check_taker_payment<T>(
    coin: &T,
    policy: &SwapEvidencePolicy,
    input: WatcherValidatePaymentInput,
) -> Result<WatcherAnswer<TransactionEnum>, String>
where
    T: UtxoCommonOps + Clone + Send + Sync + 'static,
{
    let (taker_pub, maker_pub) = match (
        Public::from_slice(&input.taker_pub),
        Public::from_slice(&input.maker_pub),
    ) {
        (Ok(taker), Ok(maker)) => (taker, maker),
        _ => {
            return Ok(WatcherAnswer::Refused(
                "a key of the payload is not a valid public key".to_owned(),
            ))
        },
    };

    let txid = rpc_txid(&input.payment_tx_hash);
    let verbose = match coin.as_ref().rpc_client.get_verbose_transaction(&txid).compat().await {
        Ok(verbose) => verbose,
        Err(e) => return Ok(fetch_failure(e.get_inner())),
    };
    let tx = match served_transaction(coin.as_ref().tx_hash_algo, &verbose.hex.0, &txid) {
        Ok(tx) => tx,
        Err(undetermined) => return Ok(WatcherAnswer::Undetermined(undetermined)),
    };

    let required = input.confirmations.min(1) as u32;
    // Notarization is enforced whenever the input requires it, also with no confirmation required (CRD ch.09
    // §9.10A item 1.2): the notarized count must then reach at least one.
    let requires_notarization = input.requires_notarization;
    let required_notarized = if requires_notarization { required.max(1) } else { 0 };
    if required > 0 || requires_notarization {
        match evidence_nodes(coin.as_ref(), policy) {
            // CRD ch.51 R100: the count is agreed on two servers.
            Some(servers) => {
                let count = required.max(required_notarized);
                match agreed_confirmed(policy, &servers, &txid, count, requires_notarization).await {
                    Ok(true) => {},
                    Ok(false) => {
                        return Ok(WatcherAnswer::NotYet(
                            "the payment is not confirmed or notarized yet".to_owned(),
                        ))
                    },
                    Err(e) if swap_evidence::is_undetermined(&e) => return Ok(WatcherAnswer::Undetermined(e)),
                    Err(e) => {
                        debug!("watcher: the read of the confirmations failed: {}", e);
                        return Ok(WatcherAnswer::Undetermined(swap_evidence::undetermined(
                            "the read of the confirmations failed",
                            &[],
                        )));
                    },
                }
            },
            None => {
                // A daemon without notarization reports only `confirmations` (as `agreed_confirmed` reads it).
                if verbose.rawconfirmations.unwrap_or(verbose.confirmations) < required {
                    return Ok(WatcherAnswer::NotYet("the payment is not confirmed yet".to_owned()));
                }
                if requires_notarization && verbose.confirmations < required_notarized {
                    return Ok(WatcherAnswer::NotYet("the payment is not notarized yet".to_owned()));
                }
            },
        }
        let proves_payments = required > 0
            && coin.as_ref().conf.enable_spv_proof
            && matches!(coin.as_ref().rpc_client, UtxoRpcClientEnum::Electrum(_));
        if proves_payments {
            // One attempt: the proof is tried until now.
            if let Err(e) = validate_spv_proof(coin.clone(), tx.clone(), now_ms() / 1000).await {
                debug!("watcher: the SPV proof of the payment failed: {:?}", e);
                return Ok(WatcherAnswer::NotYet(
                    "the payment is not provable by SPV yet".to_owned(),
                ));
            }
        }
    }

    // An input whose key cannot be read is not signed by the taker's key.
    if !check_all_inputs_signed_by_pub(&tx, &input.taker_pub).unwrap_or(false) {
        return Ok(WatcherAnswer::Refused(
            "an input of the payment is not signed by the taker's key".to_owned(),
        ));
    }
    let output = match tx.outputs.get(DEFAULT_SWAP_VOUT) {
        Some(output) => output,
        None => return Ok(WatcherAnswer::Refused("the payment has no output 0".to_owned())),
    };
    let payment = PaymentOutputs {
        tx_hash: tx.hash(),
        spent_script_pubkey: output.script_pubkey.clone(),
    };
    if let Err(e) = ensure_payment_pays_htlc(
        input.time_lock,
        &taker_pub,
        &maker_pub,
        &input.secret_hash,
        &payment,
        DEFAULT_SWAP_VOUT,
    ) {
        debug!("watcher: {}", e);
        return Ok(WatcherAnswer::Refused(
            "output 0 of the payment does not pay the expected HTLC".to_owned(),
        ));
    }
    let redeem_script = payment_script(input.time_lock, &input.secret_hash, &taker_pub, &maker_pub);
    if refund_template_redeem_script(&input.taker_payment_refund_preimage).as_deref() != Some(&redeem_script[..]) {
        return Ok(WatcherAnswer::Refused(
            "the refund template does not carry the payment's redeem script".to_owned(),
        ));
    }
    Ok(WatcherAnswer::Passed(tx.into()))
}

/// The last push of the first scriptSig of the refund template, or `None` for a template that cannot be read.
fn refund_template_redeem_script(template: &[u8]) -> Option<Vec<u8>> {
    let tx: UtxoTx = read_utxo_tx(template).ok()?;
    let script: Script = tx.inputs.first()?.script_sig.clone().into();
    script_pushes(&script).ok()?.pop()?
}

/// The fee of a watcher template (CRD ch.09 §9.10A item 3): the coin's HTLC-spend fee for
/// [`DEFAULT_SWAP_TX_SPEND_SIZE`] bytes, or under ZIP 317 the fee of the spend's shape `bytes`. A dynamic rate is
/// raised as at the start of a swap; a fixed rate is used unchanged. The fee is never below the node's minimum relay
/// fee, whether or not the coin forces it.
pub(crate) async fn watcher_template_fee<T: UtxoCommonOps>(coin: &T, bytes: Zip317Bytes) -> UtxoRpcResult<u64> {
    let coin_fee = match coin.get_tx_fee().await? {
        ActualTxFee::Dynamic(rate) => {
            ActualTxFee::Dynamic(coin.increase_dynamic_fee_by_stage(rate, &FeeApproxStage::StartSwap))
        },
        fixed => fixed,
    };
    let fee = coin_fee.fee_for_shape(DEFAULT_SWAP_TX_SPEND_SIZE, bytes);
    let floor = min_relay_fee_floor(coin, DEFAULT_SWAP_TX_SPEND_SIZE).await?;
    Ok(fee.max(floor))
}

/// Builds and signs a watcher template that spends output 0 of `payment_tx` to the address of `key_pair` with the
/// exact `lock_time` and `sequence`. `final_script_data_len` is the length of the script data of the spend as it will
/// be broadcast, which the ZIP 317 fee counts. There is no template when the fee is not less than the output value.
#[allow(clippy::too_many_arguments)]
async fn watcher_spend_template<T: UtxoCommonOps>(
    coin: &T,
    payment_tx: &[u8],
    redeem_script: Script,
    script_data: Script,
    final_script_data_len: usize,
    sequence: u32,
    lock_time: u32,
    key_pair: &KeyPair,
) -> Result<UtxoTx, String> {
    let mut prev_tx: UtxoTx = read_utxo_tx(payment_tx).map_err(|_| "the payment is not a readable transaction")?;
    prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let htlc_value = prev_tx.outputs.first().ok_or("the payment has no output 0")?.value;

    let bytes = p2sh_spend_to_p2pkh_bytes(final_script_data_len, &redeem_script);
    let fee = watcher_template_fee(coin, bytes).await.map_err(|e| e.to_string())?;
    if fee >= htlc_value {
        return Err("the fee of the template is not less than the payment's output value".to_owned());
    }
    let my_address = address_from_pubkey(
        key_pair.public(),
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    );
    let output = TransactionOutput {
        value: htlc_value - fee,
        script_pubkey: output_script(&my_address, ScriptType::P2PKH).to_bytes(),
    };
    p2sh_spending_tx_at_lock_time(
        coin,
        prev_tx,
        redeem_script.to_bytes(),
        vec![output],
        script_data,
        sequence,
        lock_time,
        key_pair,
    )
}

/// The claim template of the maker payment (CRD ch.09 §9.10A item 3): the lock time is the maker lock exactly, the
/// sequence is final, and the scriptSig carries the signature and the redeem script only. `maker_pub` refunds the
/// maker payment; the key pair of `htlc_privkey` claims it.
pub fn create_maker_payment_spend_preimage<T>(
    coin: T,
    maker_payment_tx: &[u8],
    time_lock: u32,
    maker_pub: &[u8],
    secret_hash: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut
where
    T: UtxoCommonOps + Send + Sync + 'static,
{
    let key_pair = try_tx_fus!(key_pair_from_secret(htlc_privkey).map_err(|_| "the HTLC key is not usable"));
    let maker_pub = try_tx_fus!(Public::from_slice(maker_pub));
    let redeem_script = payment_script(time_lock, secret_hash, &maker_pub, key_pair.public());
    let maker_payment_tx = maker_payment_tx.to_vec();
    let fut = async move {
        let tx = try_tx_s!(
            watcher_spend_template(
                &coin,
                &maker_payment_tx,
                redeem_script,
                Script::new(Bytes::new()),
                V1_CLAIM_SCRIPT_DATA_LEN,
                SEQUENCE_FINAL,
                time_lock,
                &key_pair,
            )
            .await
        );
        Ok(tx.into())
    };
    Box::new(fut.boxed().compat())
}

/// The refund template of the taker payment (CRD ch.09 §9.10A item 3): the lock time is the taker lock exactly (not
/// moved to the median time past), the sequence is final minus one, and the scriptSig is complete (signature, `OP_1`,
/// redeem script). The key pair of `htlc_privkey` refunds the taker payment; `maker_pub` claims it.
pub fn create_taker_payment_refund_preimage<T>(
    coin: T,
    taker_payment_tx: &[u8],
    time_lock: u32,
    maker_pub: &[u8],
    secret_hash: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut
where
    T: UtxoCommonOps + Send + Sync + 'static,
{
    let key_pair = try_tx_fus!(key_pair_from_secret(htlc_privkey).map_err(|_| "the HTLC key is not usable"));
    let maker_pub = try_tx_fus!(Public::from_slice(maker_pub));
    let redeem_script = payment_script(time_lock, secret_hash, key_pair.public(), &maker_pub);
    let script_data = Builder::default().push_opcode(Opcode::OP_1).into_script();
    let taker_payment_tx = taker_payment_tx.to_vec();
    let fut = async move {
        let script_data_len = script_data.len();
        let tx = try_tx_s!(
            watcher_spend_template(
                &coin,
                &taker_payment_tx,
                redeem_script,
                script_data,
                script_data_len,
                SEQUENCE_FINAL - 1,
                time_lock,
                &key_pair,
            )
            .await
        );
        Ok(tx.into())
    };
    Box::new(fut.boxed().compat())
}

/// The claim template read: the transaction, and the first two pushes of its first input's scriptSig (the signature
/// and the redeem script of the maker payment's HTLC). Shared by [`watcher_insert_secret_into_claim`] and
/// [`watcher_claim_redeem_script`].
///
/// # Errors
///
/// A template that cannot be read, that does not serialize back to its own bytes, that has no input, or whose first
/// scriptSig has fewer than two pushes. No text carries the template's bytes.
fn claim_template_parts(claim_template: &[u8]) -> Result<(UtxoTx, Vec<u8>, Vec<u8>), String> {
    let tx: UtxoTx =
        read_utxo_tx(claim_template).map_err(|_| "the claim template is not a readable transaction".to_owned())?;
    if serialize(&tx).take() != claim_template {
        return Err("the claim template does not serialize back to its own bytes".to_owned());
    }
    let input = tx.inputs.first().ok_or("the claim template has no input")?;
    let script: Script = input.script_sig.clone().into();
    // An unreadable scriptSig has no pushes to keep.
    let mut pushes = script_pushes(&script).unwrap_or_default().into_iter();
    match (pushes.next(), pushes.next()) {
        (Some(Some(signature)), Some(Some(redeem_script))) => Ok((tx, signature, redeem_script)),
        _ => Err("the claim template's first scriptSig has fewer than two pushes".to_owned()),
    }
}

/// Puts `secret` into the claim template (CRD ch.09 §9.10A item 4): the first input's scriptSig becomes the
/// template's first push (the signature), the secret, `OP_0` and the template's second push (the redeem script). Any
/// further element is dropped; nothing else changes.
///
/// # Errors
///
/// A template that cannot be read, that does not serialize back to its own bytes, that has no input, or whose first
/// scriptSig has fewer than two pushes. No text carries the secret or the signature.
pub fn watcher_insert_secret_into_claim(claim_template: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, String> {
    let (mut tx, signature, redeem_script) = claim_template_parts(claim_template)?;
    let input = tx.inputs.first_mut().ok_or("the claim template has no input")?;
    input.script_sig = Builder::default()
        .push_data(&signature)
        .push_data(secret)
        .push_opcode(Opcode::OP_0)
        .push_data(&redeem_script)
        .into_bytes();
    Ok(serialize(&tx).take())
}

/// The redeem script of the maker payment's HTLC, read from the claim template (CRD ch.09 §9.10A item 3.3): the second
/// push of its first input's scriptSig. The watcher's search for a spend of the maker payment takes it.
///
/// # Errors
///
/// As [`watcher_insert_secret_into_claim`] for the template.
pub fn watcher_claim_redeem_script(claim_template: &[u8]) -> Result<Vec<u8>, String> {
    claim_template_parts(claim_template).map(|(_, _, redeem_script)| redeem_script)
}

/// The lock time of the maker payment's HTLC, read from its redeem script (CRD ch.09 §9.10B, status note of
/// 2026-12-27 "each watcher job keeps two deadlines taken from the maker payment's lock time"): the 4-byte
/// little-endian push that follows the script's first `OP_IF` and comes before `OP_CHECKLOCKTIMEVERIFY`, as
/// [`payment_script`] builds it. The watcher takes its deadlines from it.
///
/// # Errors
///
/// A script that cannot be read, or that does not begin with `OP_IF`, a 4-byte push and `OP_CHECKLOCKTIMEVERIFY`. No
/// text carries the script's bytes.
pub fn watcher_redeem_script_lock_time(redeem_script: &[u8]) -> Result<u32, String> {
    let script: Script = redeem_script.to_vec().into();
    let mut instructions = script.iter();
    let mut next = || {
        instructions
            .next()
            .transpose()
            .map_err(|_| "the redeem script cannot be read".to_owned())
    };
    let not_htlc = || "the redeem script does not begin with an HTLC lock-time branch".to_owned();
    match next()? {
        Some(instruction) if instruction.opcode == Opcode::OP_IF => (),
        _ => return Err(not_htlc()),
    }
    let lock_time = match next()?.and_then(|instruction| instruction.data) {
        Some(data) => <[u8; 4]>::try_from(data).map_err(|_| not_htlc())?,
        None => return Err(not_htlc()),
    };
    match next()? {
        Some(instruction) if instruction.opcode == Opcode::OP_CHECKLOCKTIMEVERIFY => Ok(u32::from_le_bytes(lock_time)),
        _ => Err(not_htlc()),
    }
}

/// A search answer without a spend.
fn search_answer(spend: WatcherSpend, cursor: Option<WatcherSearchCursor>) -> Result<WatcherSpendSearch, String> {
    Ok(WatcherSpendSearch { spend, cursor })
}

/// The claim or the refund of a found spend, by the branch its input script takes (CRD ch.51, status note of
/// 2026-12-30 at the end of §51.6E). `secret_hash` is known for the taker payment. A spend whose input index lies
/// outside its transaction's inputs is an error.
fn found_spend(
    info: SpentOutputInfo,
    tx_hash_algo: TxHashAlgo,
    secret_hash: Option<&[u8]>,
) -> Result<WatcherSpend, String> {
    match found_swap_spend(info, tx_hash_algo, secret_hash)? {
        FoundSwapTxSpend::Spent(tx) => Ok(WatcherSpend::Claimed(tx)),
        FoundSwapTxSpend::Refunded(tx) => Ok(WatcherSpend::Refunded(tx)),
        // Only an EVM coin answers a refund without its transaction.
        FoundSwapTxSpend::RefundedWithoutTx => Err("a refund without its transaction is not a UTXO answer".to_owned()),
    }
}

/// The answer of a spend search over Electrum: an undetermined read stays one, any other failure is an error.
fn electrum_spend_answer(
    found: Result<Option<SpentOutputInfo>, String>,
    tx_hash_algo: TxHashAlgo,
    secret_hash: Option<&[u8]>,
) -> Result<WatcherSpend, String> {
    match found {
        Ok(Some(info)) => found_spend(info, tx_hash_algo, secret_hash),
        Ok(None) => Ok(WatcherSpend::NotSpent),
        Err(e) if swap_evidence::is_undetermined(&e) => Ok(WatcherSpend::Undetermined(e)),
        Err(e) => Err(e),
    }
}

/// The payment whose output 0 a search looks at, read from `tx`.
fn payment_outputs(coin: &UtxoCoinFields, tx: &[u8]) -> Result<Option<PaymentOutputs>, String> {
    let mut tx: UtxoTx = read_utxo_tx(tx).map_err(|_| "the payment is not a readable transaction".to_owned())?;
    tx.tx_hash_algo = coin.tx_hash_algo;
    Ok(tx.outputs.get(DEFAULT_SWAP_VOUT).map(|output| PaymentOutputs {
        tx_hash: tx.hash(),
        spent_script_pubkey: output.script_pubkey.clone(),
    }))
}

/// The search of output 0 of `payment` on the coin's backend: the watcher search of the coin's own daemon, or the
/// agreed (or single-server) search over Electrum. `secret_hash` is known for the taker payment.
async fn watcher_output_spend(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    payment: &PaymentOutputs,
    secret_hash: Option<&[u8]>,
    search_from_block: u64,
    cursor: Option<WatcherSearchCursor>,
) -> Result<WatcherSpendSearch, String> {
    if let UtxoRpcClientEnum::Native(client) = &coin.rpc_client {
        return native_watcher_spend_search(
            client,
            coin.tx_hash_algo,
            payment,
            secret_hash,
            search_from_block,
            cursor,
        )
        .await;
    }
    // The watcher refunds on "not spent": it needs the agreement the node's own payment needs (own payment = true).
    let found = match evidence_nodes(coin, policy) {
        Some(servers) => {
            agreed_spend(
                coin.tx_hash_algo,
                policy,
                &servers,
                payment,
                DEFAULT_SWAP_VOUT,
                secret_hash,
                true,
            )
            .await
        },
        None => {
            coin.rpc_client
                .find_output_spend(
                    payment.tx_hash,
                    &payment.spent_script_pubkey,
                    DEFAULT_SWAP_VOUT,
                    BlockHashOrHeight::Height(search_from_block as i64),
                )
                .compat()
                .await
        },
    };
    search_answer(electrum_spend_answer(found, coin.tx_hash_algo, secret_hash)?, None)
}

/// The watcher's search for a spend of the taker payment (CRD ch.09 §9.10A item 2.2, §9.10B B3). Output 0 must still
/// pay the HTLC of the taker lock time, the secret hash, the taker key (refunding) and the maker key (claiming);
/// a mismatch is *refused*.
pub(crate) async fn watcher_search_for_taker_payment_spend(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    input: WatcherSearchForSwapTxSpendInput<'_>,
) -> Result<WatcherSpendSearch, String> {
    let refused = |reason: &str| search_answer(WatcherSpend::Refused(reason.to_owned()), input.cursor);
    let (taker_pub, maker_pub) = match (Public::from_slice(input.taker_pub), Public::from_slice(input.maker_pub)) {
        (Ok(taker), Ok(maker)) => (taker, maker),
        _ => return refused("a key of the payload is not a valid public key"),
    };
    let payment = match payment_outputs(coin, input.tx)? {
        Some(payment) => payment,
        None => return refused("the payment has no output 0"),
    };
    if let Err(e) = ensure_payment_pays_htlc(
        input.time_lock,
        &taker_pub,
        &maker_pub,
        input.secret_hash,
        &payment,
        DEFAULT_SWAP_VOUT,
    ) {
        debug!("watcher: {}", e);
        return refused("output 0 of the payment does not pay the expected HTLC");
    }
    watcher_output_spend(
        coin,
        policy,
        &payment,
        Some(input.secret_hash),
        input.search_from_block,
        input.cursor,
    )
    .await
}

/// The watcher's fetch of the maker payment by its id (CRD ch.09 §9.10A item 2.4, §9.10B B8): found, not yet or
/// undetermined.
pub(crate) async fn watcher_fetch_maker_payment(
    coin: &UtxoCoinFields,
    maker_payment_hash: [u8; 32],
) -> Result<WatcherAnswer<TransactionEnum>, String> {
    let txid = rpc_txid(&maker_payment_hash);
    let bytes = match coin.rpc_client.get_transaction_bytes(&txid).compat().await {
        Ok(bytes) => bytes,
        Err(e) => return Ok(fetch_failure(e.get_inner())),
    };
    Ok(match served_transaction(coin.tx_hash_algo, &bytes.0, &txid) {
        Ok(tx) => WatcherAnswer::Passed(tx.into()),
        Err(undetermined) => WatcherAnswer::Undetermined(undetermined),
    })
}

/// The watcher's search for any spend of the maker payment (CRD ch.09 §9.10A item 2.4, §9.10B B8). Output 0 of the
/// maker payment must pay P2SH of the redeem script taken from the claim template; a mismatch is *refused*.
pub(crate) async fn watcher_search_for_maker_payment_spend(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    input: WatcherSearchMakerPaymentSpendInput<'_>,
) -> Result<WatcherSpendSearch, String> {
    let payment = match payment_outputs(coin, input.maker_payment_tx)? {
        Some(payment) => payment,
        None => {
            return search_answer(
                WatcherSpend::Refused("the maker payment has no output 0".to_owned()),
                input.cursor,
            )
        },
    };
    let expected = Builder::build_p2sh(&dhash160(input.redeem_script).into()).to_bytes();
    if payment.spent_script_pubkey != expected {
        return search_answer(
            WatcherSpend::Refused("output 0 of the maker payment does not pay the redeem script".to_owned()),
            input.cursor,
        );
    }
    watcher_output_spend(coin, policy, &payment, None, input.search_from_block, input.cursor).await
}

// ---------- the search on the coin's own daemon (CRD ch.09 §9.10B B3) ----------
//
// `find_output_spend` of a daemon lists the wallet's transactions only, and a watcher learns of a swap after its
// payment exists. This search uses no wallet and no transaction index: `gettxout` first, then the blocks from the
// start block (decoded by the daemon), then the mempool. The position read so far is carried between the calls of a
// job as a [`WatcherSearchCursor`]; a carried block that is no longer at its height (a reorganization) makes the
// search read again from the start block.

/// What one block holds of the spend.
enum BlockSpend {
    Found(SpentOutputInfo),
    Nothing,
}

/// The input of `tx` that spends output `vout` of the transaction `prev` (internal byte order).
fn spending_input(tx: &UtxoTx, prev: &H256, vout: u32) -> Option<usize> {
    tx.inputs
        .iter()
        .position(|input| input.previous_output.hash == *prev && input.previous_output.index == vout)
}

/// Reads the transaction `txid` of the block `block_hash` and returns its spend of the payment output, if it has one:
/// by its identifier alone (served by the transaction index a watcher's daemon keeps; daemons older than Bitcoin
/// Core 0.16 know no block-hash argument), and with the block hash when that read fails. A transaction served under
/// another identifier, or a read that fails both ways, is `Err`.
async fn read_spending_tx(
    rpc: &NativeClientImpl,
    tx_hash_algo: TxHashAlgo,
    txid: &H256Json,
    block_hash: &H256Json,
    payment: &PaymentOutputs,
) -> Result<Option<SpentOutputInfo>, ()> {
    let bytes = match rpc.get_raw_transaction_bytes(txid).compat().await {
        Ok(bytes) => bytes,
        Err(e) => {
            debug!("watcher: the read of a transaction by its identifier failed: {}", e);
            rpc.get_raw_transaction_bytes_in_block(txid, block_hash)
                .compat()
                .await
                .map_err(|e| debug!("watcher: the read of a transaction failed: {}", e))?
        },
    };
    let tx = served_transaction(tx_hash_algo, &bytes.0, txid).map_err(|_| ())?;
    Ok(spend_in_tx(tx, Some(block_hash), payment))
}

/// The spend of the payment output in the serialized transaction `bytes`, if it spends it.
fn spend_in_bytes(
    tx_hash_algo: TxHashAlgo,
    bytes: &[u8],
    block_hash: Option<&H256Json>,
    payment: &PaymentOutputs,
) -> Result<Option<SpentOutputInfo>, ()> {
    let mut tx: UtxoTx =
        read_utxo_tx(bytes).map_err(|_| debug!("watcher: the daemon served an unreadable transaction"))?;
    tx.tx_hash_algo = tx_hash_algo;
    Ok(spend_in_tx(tx, block_hash, payment))
}

/// The spend of the payment output in `tx`, if it spends it.
fn spend_in_tx(tx: UtxoTx, block_hash: Option<&H256Json>, payment: &PaymentOutputs) -> Option<SpentOutputInfo> {
    spending_input(&tx, &payment.tx_hash, DEFAULT_SWAP_VOUT as u32).map(|input_index| SpentOutputInfo {
        spending_tx: tx,
        input_index,
        spent_in_block: match block_hash {
            Some(hash) => BlockHashOrHeight::Hash(*hash),
            None => BlockHashOrHeight::Height(0),
        },
    })
}

/// Looks for the spend of the payment output in the block `block_hash`: the block with decoded transactions first
/// (verbosity 2), else the transaction ids (verbosity 1) and each transaction read by [`read_spending_tx`]. A block
/// that cannot be read either way is `Err` (undetermined).
async fn block_spend(
    rpc: &NativeClientImpl,
    tx_hash_algo: TxHashAlgo,
    block_hash: &H256Json,
    payment: &PaymentOutputs,
) -> Result<BlockSpend, ()> {
    let payment_txid = json::to_value(H256Json::from(payment.tx_hash.reversed())).map_err(|_| ())?;
    let vout = DEFAULT_SWAP_VOUT as u64;
    let txids = match rpc.get_block_decoded(block_hash).compat().await {
        Ok(block) => match block["tx"].as_array() {
            Some(txs) if txs.iter().all(Json::is_object) => {
                for tx in txs {
                    let spends = tx["vin"].as_array().is_some_and(|vin| {
                        vin.iter()
                            .any(|input| input["txid"] == payment_txid && input["vout"].as_u64() == Some(vout))
                    });
                    if !spends {
                        continue;
                    }
                    let found = match tx["hex"].as_str() {
                        Some(hex_tx) => {
                            let bytes = hex::decode(hex_tx).map_err(|_| ())?;
                            spend_in_bytes(tx_hash_algo, &bytes, Some(block_hash), payment)?
                        },
                        None => {
                            let txid: H256Json = json::from_value(tx["txid"].clone()).map_err(|_| ())?;
                            read_spending_tx(rpc, tx_hash_algo, &txid, block_hash, payment).await?
                        },
                    };
                    // The daemon's decoding and the transaction's own bytes must agree.
                    return found.map(BlockSpend::Found).ok_or(());
                }
                return Ok(BlockSpend::Nothing);
            },
            // A daemon that knows no verbosity 2 may answer with the transaction ids.
            Some(txs) => txs
                .iter()
                .map(|txid| json::from_value::<H256Json>(txid.clone()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ())?,
            None => block_txids(rpc, block_hash).await?,
        },
        Err(e) => {
            debug!("watcher: the decoded read of a block failed: {}", e);
            block_txids(rpc, block_hash).await?
        },
    };
    for txid in &txids {
        if let Some(found) = read_spending_tx(rpc, tx_hash_algo, txid, block_hash, payment).await? {
            return Ok(BlockSpend::Found(found));
        }
    }
    Ok(BlockSpend::Nothing)
}

/// The transaction ids of the block `block_hash` (verbosity 1).
async fn block_txids(rpc: &NativeClientImpl, block_hash: &H256Json) -> Result<Vec<H256Json>, ()> {
    rpc.get_block(*block_hash)
        .compat()
        .await
        .map(|block| block.tx)
        .map_err(|e| debug!("watcher: the read of a block failed: {}", e))
}

/// The read of one transaction listed in the daemon's mempool.
enum MempoolRead {
    /// The transaction was read: its spend of the payment output, if it has one.
    Read(Option<SpentOutputInfo>),
    /// The daemon answers that it does not know the transaction: it left the mempool since it was listed (mined, so
    /// the next block scan reads it, or dropped).
    Left,
}

/// Reads the mempool transaction `txid` by its id alone. `Err` is a read that failed for any other reason than the
/// daemon's not-found answer.
async fn read_mempool_tx(
    rpc: &NativeClientImpl,
    tx_hash_algo: TxHashAlgo,
    txid: &H256Json,
    payment: &PaymentOutputs,
) -> Result<MempoolRead, ()> {
    match rpc.get_raw_transaction_bytes(txid).compat().await {
        Ok(bytes) => spend_in_bytes(tx_hash_algo, &bytes.0, None, payment).map(MempoolRead::Read),
        Err(e) if is_not_in_mempool_error(&e) => {
            debug!("watcher: a listed mempool transaction is no longer known: {}", e);
            Ok(MempoolRead::Left)
        },
        Err(e) => {
            debug!("watcher: the read of a mempool transaction failed: {}", e);
            Err(())
        },
    }
}

/// The spend of the payment output in the daemon's mempool: `gettxspendingprevout` where the daemon has it, else
/// every mempool transaction. A listed transaction that has left the mempool is skipped. `Ok(None)` is a mempool read
/// that found no spend; `Err` a read that failed.
async fn mempool_spend(
    rpc: &NativeClientImpl,
    tx_hash_algo: TxHashAlgo,
    payment: &PaymentOutputs,
) -> Result<Option<SpentOutputInfo>, ()> {
    let payment_txid = H256Json::from(payment.tx_hash.reversed());
    match rpc
        .get_tx_spending_prevout(&payment_txid, DEFAULT_SWAP_VOUT as u32)
        .compat()
        .await
    {
        Ok(entries) => {
            let spending = entries.iter().find_map(|entry| entry.get("spendingtxid").cloned());
            match spending {
                Some(txid) => {
                    let txid: H256Json = json::from_value(txid).map_err(|_| ())?;
                    // The transaction may have left the mempool for a block between the reads: then nothing is
                    // found here, and the answer is "not yet".
                    match read_mempool_tx(rpc, tx_hash_algo, &txid, payment).await? {
                        MempoolRead::Read(found) => Ok(found),
                        MempoolRead::Left => Ok(None),
                    }
                },
                None => Ok(None),
            }
        },
        Err(e) => {
            debug!("watcher: gettxspendingprevout is not available: {}", e);
            let txids = rpc
                .get_raw_mempool()
                .compat()
                .await
                .map_err(|e| debug!("watcher: the read of the mempool failed: {}", e))?;
            let mut failed_reads = false;
            for txid in &txids {
                match read_mempool_tx(rpc, tx_hash_algo, txid, payment).await {
                    Ok(MempoolRead::Read(Some(found))) => return Ok(Some(found)),
                    // A transaction can leave the mempool between the list and the read.
                    Ok(MempoolRead::Read(None) | MempoolRead::Left) => {},
                    Err(()) => failed_reads = true,
                }
            }
            if failed_reads {
                Err(())
            } else {
                Ok(None)
            }
        },
    }
}

/// The height the block scan starts at: the carried position when its block is still at its height, else the start
/// block. `Err` is a read that failed.
async fn scan_start(
    rpc: &NativeClientImpl,
    tip: u64,
    search_from_block: u64,
    cursor: Option<WatcherSearchCursor>,
) -> Result<u64, ()> {
    let carried = match cursor {
        Some(cursor) => cursor,
        None => return Ok(search_from_block),
    };
    let last_read = match carried.next_height.checked_sub(1) {
        Some(height) if height <= tip && carried.next_height > search_from_block => height,
        // A chain now shorter than the carried position was reorganized.
        _ => return Ok(search_from_block),
    };
    let hash = rpc
        .get_block_hash(last_read)
        .compat()
        .await
        .map_err(|e| debug!("watcher: the read of a block hash failed: {}", e))?;
    if hash.0 == carried.last_block_hash {
        Ok(carried.next_height)
    } else {
        // The carried block was replaced: read again from the start block, so no spend disappears.
        Ok(search_from_block)
    }
}

/// The watcher's spend search on the coin's own daemon (CRD ch.09 §9.10B B3). Only `gettxout` answers *not spent*;
/// an output it shows spent with no spend found in the blocks or the mempool is *not yet*; a read that fails is
/// *undetermined*.
pub(crate) async fn native_watcher_spend_search(
    client: &NativeClient,
    tx_hash_algo: TxHashAlgo,
    payment: &PaymentOutputs,
    secret_hash: Option<&[u8]>,
    search_from_block: u64,
    cursor: Option<WatcherSearchCursor>,
) -> Result<WatcherSpendSearch, String> {
    let rpc: &NativeClientImpl = client;
    let undetermined = |reason: &str, cursor| {
        search_answer(
            WatcherSpend::Undetermined(swap_evidence::undetermined(reason, &[])),
            cursor,
        )
    };
    let payment_txid = H256Json::from(payment.tx_hash.reversed());

    match rpc.get_tx_out(&payment_txid, DEFAULT_SWAP_VOUT as u32).compat().await {
        Ok(Some(_)) => return search_answer(WatcherSpend::NotSpent, cursor),
        Ok(None) => {},
        Err(e) => {
            debug!("watcher: gettxout failed: {}", e);
            return undetermined("the read of the payment output failed", cursor);
        },
    }

    let tip = match rpc.get_block_count().compat().await {
        Ok(tip) => tip,
        Err(e) => {
            debug!("watcher: the read of the block count failed: {}", e);
            return undetermined("the read of the block count failed", cursor);
        },
    };
    let from = match scan_start(rpc, tip, search_from_block, cursor).await {
        Ok(from) => from,
        Err(()) => return undetermined("the read of a block hash failed", cursor),
    };

    let mut position = cursor;
    for height in from..=tip {
        let block_hash = match rpc.get_block_hash(height).compat().await {
            Ok(hash) => hash,
            Err(e) => {
                debug!("watcher: the read of a block hash failed: {}", e);
                return undetermined("the read of a block hash failed", position);
            },
        };
        match block_spend(rpc, tx_hash_algo, &block_hash, payment).await {
            Ok(BlockSpend::Found(info)) => {
                return search_answer(found_spend(info, tx_hash_algo, secret_hash)?, position)
            },
            Ok(BlockSpend::Nothing) => {
                position = Some(WatcherSearchCursor {
                    next_height: height + 1,
                    last_block_hash: block_hash.0,
                })
            },
            // A pruned block, or a daemon that serves neither verbosity.
            Err(()) => return undetermined("the read of a block failed", position),
        }
    }

    match mempool_spend(rpc, tx_hash_algo, payment).await {
        Ok(Some(info)) => search_answer(found_spend(info, tx_hash_algo, secret_hash)?, position),
        // Spent, and the spend is neither in the blocks read nor in the mempool: a block found between the reads, or
        // a reorganization. Never "not spent".
        Ok(None) => search_answer(
            WatcherSpend::NotYet("the payment output is spent and its spend is not readable yet".to_owned()),
            position,
        ),
        Err(()) => undetermined("the read of the mempool failed", position),
    }
}

// ---------- the transaction-index detection (CRD ch.09 §9.10B, status note of 2026-12-22) ----------

/// How long a detection answer is kept before the daemon is asked again, in seconds. Short enough that a daemon
/// which finishes building its index takes jobs within minutes without a restart; long enough that a burst of
/// payloads asks the daemon once.
pub const WATCHER_TX_INDEX_CACHE_SECS: u64 = 300;

/// How long a failed detection is kept, in seconds: one passing RPC error refuses payloads for a minute, not for
/// [`WATCHER_TX_INDEX_CACHE_SECS`], and a daemon that keeps failing is still asked at most once a minute.
pub const WATCHER_TX_INDEX_FAILED_CACHE_SECS: u64 = 60;

/// How many blocks below the tip the probe's search for a candidate starts: deep enough that the candidate has left
/// every mempool, so only an index can serve it by its identifier, and that a reorganization rarely replaces its
/// block between the reads.
pub const WATCHER_TX_INDEX_PROBE_DEPTH: u64 = 10;

/// How many blocks the probe searches for a candidate, from [`WATCHER_TX_INDEX_PROBE_DEPTH`] below the tip downward.
/// Deep enough to reach past the coinbase maturity of 100 blocks with more than 150 blocks of mature coinbases to
/// try, for a chain of few transactions whose blocks hold only their coinbase; the deepest block (259 below the tip)
/// stays within the 288 blocks a pruned daemon keeps, so a pruned daemon is answered by the lookup (which it
/// refuses) rather than by a failed block read.
pub const WATCHER_TX_INDEX_PROBE_SPAN: u64 = 250;

/// The daemon calls the probe's search may make: block-hash reads, block reads, transaction reads and `gettxout`
/// calls. It is two calls for every block of [`WATCHER_TX_INDEX_PROBE_SPAN`] and as many again for the outputs and
/// the transactions read, so the search can read the whole span while it checks about one output per block; it
/// bounds the load of one detection, which runs at most once per [`WATCHER_TX_INDEX_FAILED_CACHE_SECS`].
pub const WATCHER_TX_INDEX_PROBE_BUDGET: u32 = 750;

/// How many blocks deep a coinbase must be (more than this) before it counts as a candidate: before, its outputs
/// cannot be spent.
const COINBASE_MATURITY: u64 = 100;

/// The JSON-RPC error code of a method the daemon does not know.
const METHOD_NOT_FOUND: i64 = -32601;
/// The daemon's error code of a transaction it cannot find.
const TX_NOT_FOUND: i64 = -5;

/// Whether the coin can serve the watcher's lookups by identifier: always over Electrum, without a call; over the
/// coin's own daemon when the daemon keeps a synced transaction index. The answer is kept for
/// [`WATCHER_TX_INDEX_CACHE_SECS`], a failed detection for [`WATCHER_TX_INDEX_FAILED_CACHE_SECS`] (except a probe
/// that found no candidate within its span: that repeats on a quiet chain, and is kept for the longer time).
pub async fn watcher_tx_index(coin: &UtxoCoinFields) -> WatcherTxIndex {
    watcher_tx_index_at(coin, now_ms() / 1000).await
}

/// A detection answer with the time it is kept, in seconds.
type Detection = (WatcherTxIndex, u64);

/// `answer` with the time it is kept by default: the shorter time for a failed detection, else the longer one.
fn detection(answer: WatcherTxIndex) -> Detection {
    match answer {
        WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed) => (answer, WATCHER_TX_INDEX_FAILED_CACHE_SECS),
        _ => (answer, WATCHER_TX_INDEX_CACHE_SECS),
    }
}

/// [`watcher_tx_index`] at the time `now` (seconds).
pub(crate) async fn watcher_tx_index_at(coin: &UtxoCoinFields, now: u64) -> WatcherTxIndex {
    let client = match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(_) => return WatcherTxIndex::Kept,
        UtxoRpcClientEnum::Native(client) => client,
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => return WatcherTxIndex::NotKept(WatcherTxIndexGap::NoDetection),
    };
    let cached = *client.watcher_tx_index.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((answer, taken_at, kept_secs)) = cached {
        if now >= taken_at && now - taken_at < kept_secs {
            return answer;
        }
    }
    let (answer, kept_secs) = detect_tx_index(client, coin.tx_hash_algo).await;
    *client.watcher_tx_index.lock().unwrap_or_else(|e| e.into_inner()) = Some((answer, now, kept_secs));
    answer
}

/// Asks the daemon: `getindexinfo` where it has the call, else the lookup probe.
async fn detect_tx_index(rpc: &NativeClientImpl, tx_hash_algo: TxHashAlgo) -> Detection {
    match rpc.get_index_info().compat().await {
        Ok(info) => detection(index_info_answer(&info)),
        Err(e) if is_daemon_error_code(&e, METHOD_NOT_FOUND) => probe_lookup_by_id(rpc, tx_hash_algo).await,
        Err(e) => {
            debug!("watcher: getindexinfo failed: {}", e);
            detection(WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed))
        },
    }
}

/// The answer of `getindexinfo`: kept only for a `txindex` member whose `synced` is true.
fn index_info_answer(info: &Json) -> WatcherTxIndex {
    if !info.is_object() {
        debug!("watcher: getindexinfo answered {}", info);
        return WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed);
    }
    match info
        .get("txindex")
        .map(|index| index.get("synced").and_then(Json::as_bool))
    {
        None => WatcherTxIndex::NotKept(WatcherTxIndexGap::NoIndex),
        Some(Some(true)) => WatcherTxIndex::Kept,
        Some(Some(false)) => WatcherTxIndex::NotKept(WatcherTxIndexGap::IndexNotSynced),
        Some(None) => {
            debug!("watcher: getindexinfo answered {}", info);
            WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed)
        },
    }
}

/// The daemon calls the probe's search has left; spending one more than it has ends the search as failed.
struct ProbeBudget(u32);

impl ProbeBudget {
    fn spend(&mut self) -> Result<(), ()> {
        match self.0.checked_sub(1) {
            Some(left) => {
                self.0 = left;
                Ok(())
            },
            None => {
                debug!("watcher: the probe spent its budget of daemon calls before it found a candidate");
                Err(())
            },
        }
    }
}

/// A transaction of a block that the probe may look up, with its output count where the block read gives it.
struct ProbeCandidate {
    txid: H256Json,
    outputs: Option<usize>,
}

/// The output count of a transaction of a decoded block: its `vout` list, else the outputs of its hex, else unknown.
fn decoded_output_count(tx: &Json) -> Option<usize> {
    if let Some(outputs) = tx["vout"].as_array() {
        return Some(outputs.len());
    }
    let bytes = hex::decode(tx["hex"].as_str()?).ok()?;
    read_utxo_tx(&bytes).ok().map(|tx: UtxoTx| tx.outputs.len())
}

/// The candidates of a block whose transactions are `txs` (the coinbase first), in the order they are tried: the
/// coinbase only when `mature_coinbase`; those with fewer outputs first, those of an unknown count last, each group
/// in block order.
fn probe_candidates(txs: Vec<ProbeCandidate>, mature_coinbase: bool) -> Vec<ProbeCandidate> {
    let mut candidates: Vec<ProbeCandidate> = txs
        .into_iter()
        .enumerate()
        .filter(|(index, _)| *index > 0 || mature_coinbase)
        .map(|(_, candidate)| candidate)
        .collect();
    candidates.sort_by_key(|candidate| candidate.outputs.unwrap_or(usize::MAX));
    candidates
}

/// The transactions of the block `block_hash`: the decoded block (verbosity 2) while the daemon serves it, else the
/// transaction ids (verbosity 1). `decoded_served` turns false at the first decoded read that is not served.
async fn probe_block_txs(
    rpc: &NativeClientImpl,
    block_hash: &H256Json,
    decoded_served: &mut bool,
    budget: &mut ProbeBudget,
) -> Result<Vec<ProbeCandidate>, ()> {
    let from_ids = |ids: Vec<H256Json>| {
        ids.into_iter()
            .map(|txid| ProbeCandidate { txid, outputs: None })
            .collect()
    };
    if *decoded_served {
        budget.spend()?;
        match rpc.get_block_decoded(block_hash).compat().await {
            Ok(block) => match block["tx"].as_array() {
                Some(txs) if txs.iter().all(Json::is_object) => {
                    return txs
                        .iter()
                        .map(|tx| {
                            let txid = json::from_value(tx["txid"].clone()).map_err(|_| ())?;
                            Ok(ProbeCandidate {
                                txid,
                                outputs: decoded_output_count(tx),
                            })
                        })
                        .collect();
                },
                // A daemon that knows no verbosity 2 may answer with the transaction ids.
                Some(txs) => {
                    let ids = txs
                        .iter()
                        .map(|txid| json::from_value::<H256Json>(txid.clone()))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|_| ())?;
                    return Ok(from_ids(ids));
                },
                None => *decoded_served = false,
            },
            Err(e) => {
                debug!("watcher: the probe's decoded read of a block failed: {}", e);
                *decoded_served = false;
            },
        }
    }
    budget.spend()?;
    let block = rpc
        .get_block(*block_hash)
        .compat()
        .await
        .map_err(|e| debug!("watcher: the probe's read of a block failed: {}", e))?;
    Ok(from_ids(block.tx))
}

/// Whether no output of the transaction `txid` with `outputs` outputs is unspent in the chain state.
async fn no_output_unspent(
    rpc: &NativeClientImpl,
    txid: &H256Json,
    outputs: usize,
    budget: &mut ProbeBudget,
) -> Result<bool, ()> {
    for vout in 0..outputs {
        budget.spend()?;
        let vout = u32::try_from(vout).map_err(|_| ())?;
        match rpc.get_tx_out_in_chain(txid, vout).compat().await {
            Ok(Some(_)) => return Ok(false),
            Ok(None) => {},
            Err(e) => {
                debug!("watcher: the probe's gettxout failed: {}", e);
                return Err(());
            },
        }
    }
    Ok(true)
}

/// How the probe's search for a candidate ended.
enum ProbeEnd {
    /// A transaction with no output unspent in the chain state, to be looked up by its identifier alone.
    Candidate(H256Json),
    /// A mined transaction read by its identifier alone was refused as not found: the daemon keeps no index.
    NoIndex,
    /// No candidate within the span, with the budget not spent.
    NoCandidate,
}

/// The probe's search for a candidate: a transaction mined at least [`WATCHER_TX_INDEX_PROBE_DEPTH`] blocks below
/// the tip `tip`, at most [`WATCHER_TX_INDEX_PROBE_SPAN`] blocks deeper, never in the genesis block, that has no
/// output unspent in the chain state. A daemon without an index serves a transaction by its identifier alone while
/// one of its outputs is unspent (through its set of unspent outputs), so only such a candidate tells an index.
/// Where the block read gives no output count, the candidate is read by its identifier alone (daemons older than
/// Bitcoin Core 0.16 know no block-hash argument): refused as not found, the daemon keeps no index, since an index
/// serves every mined transaction. `Err`: a read that failed or the budget spent.
async fn probe_candidate(rpc: &NativeClientImpl, tx_hash_algo: TxHashAlgo, tip: u64) -> Result<ProbeEnd, ()> {
    let start = match tip.checked_sub(WATCHER_TX_INDEX_PROBE_DEPTH) {
        Some(start) if start >= 1 => start,
        _ => return Ok(ProbeEnd::NoCandidate),
    };
    let deepest = start.saturating_sub(WATCHER_TX_INDEX_PROBE_SPAN - 1).max(1);
    let mut budget = ProbeBudget(WATCHER_TX_INDEX_PROBE_BUDGET);
    let mut decoded_served = true;
    for height in (deepest..=start).rev() {
        budget.spend()?;
        let block_hash = rpc
            .get_block_hash(height)
            .compat()
            .await
            .map_err(|e| debug!("watcher: the probe's read of a block hash failed: {}", e))?;
        let txs = probe_block_txs(rpc, &block_hash, &mut decoded_served, &mut budget).await?;
        for candidate in probe_candidates(txs, tip - height > COINBASE_MATURITY) {
            let outputs = match candidate.outputs {
                Some(outputs) => outputs,
                None => {
                    budget.spend()?;
                    match rpc.get_raw_transaction_bytes(&candidate.txid).compat().await {
                        Ok(bytes) => served_transaction(tx_hash_algo, &bytes.0, &candidate.txid)
                            .map_err(|_| ())?
                            .outputs
                            .len(),
                        Err(e) if is_daemon_error_code(&e, TX_NOT_FOUND) => return Ok(ProbeEnd::NoIndex),
                        Err(e) => {
                            debug!("watcher: the probe's read of a transaction failed: {}", e);
                            return Err(());
                        },
                    }
                },
            };
            // A transaction without outputs proves nothing.
            if outputs > 0 && no_output_unspent(rpc, &candidate.txid, outputs, &mut budget).await? {
                return Ok(ProbeEnd::Candidate(candidate.txid));
            }
        }
    }
    Ok(ProbeEnd::NoCandidate)
}

/// The probe of a daemon without `getindexinfo`: the candidate of [`probe_candidate`] is looked up by its identifier
/// alone. Served with that identifier: kept; refused as not found: no index; anything else: failed. No candidate
/// within the span is a failed detection kept for the longer time.
async fn probe_lookup_by_id(rpc: &NativeClientImpl, tx_hash_algo: TxHashAlgo) -> Detection {
    let failed = detection(WatcherTxIndex::NotKept(WatcherTxIndexGap::DetectionFailed));
    let tip = match rpc.get_block_count().compat().await {
        Ok(tip) => tip,
        Err(e) => {
            debug!("watcher: the probe's read of the block count failed: {}", e);
            return failed;
        },
    };
    let txid = match probe_candidate(rpc, tx_hash_algo, tip).await {
        Ok(ProbeEnd::Candidate(txid)) => txid,
        Ok(ProbeEnd::NoIndex) => return detection(WatcherTxIndex::NotKept(WatcherTxIndexGap::NoIndex)),
        Ok(ProbeEnd::NoCandidate) => {
            debug!("watcher: the probe found no transaction without unspent outputs within its span");
            return (failed.0, WATCHER_TX_INDEX_CACHE_SECS);
        },
        Err(()) => return failed,
    };
    // A reorganization deeper than the start depth between the `gettxout` checks and this lookup could give a false
    // "kept"; it shows later as undetermined lookups, not as a risk to funds.
    match rpc.get_raw_transaction_bytes(&txid).compat().await {
        Ok(bytes) => match served_transaction(tx_hash_algo, &bytes.0, &txid) {
            Ok(_) => detection(WatcherTxIndex::Kept),
            Err(_) => failed,
        },
        Err(e) if is_daemon_error_code(&e, TX_NOT_FOUND) => {
            detection(WatcherTxIndex::NotKept(WatcherTxIndexGap::NoIndex))
        },
        Err(e) => {
            debug!("watcher: the probe's lookup failed: {}", e);
            failed
        },
    }
}
