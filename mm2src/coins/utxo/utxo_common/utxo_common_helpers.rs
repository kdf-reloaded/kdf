// utxo_common_helpers — address utilities, balance queries, config, withdraw

use super::*;
use crate::coin_protocol_capability::{append_capability_word, classify_capability_word, missing_capabilities,
                                      CapabilityWordStatus, DeclineLines, DeclineLog, CAPABILITY_SIGHASH_SUFFIX};
use crate::utxo::header_layout_fallback::HeaderReadPolicy;
use crate::utxo::utxo_builder::{require_suffix_counterparty_from_conf, sighash_suffix_from_conf,
                                REQUIRE_SUFFIX_COUNTERPARTY_KEY};

const FIXED_FEE_MIN_VOL_TX_SIZE_BYTES: u64 = 496;

/// Requests balance of the given `address`.
pub async fn address_balance<T>(coin: &T, address: &Address) -> BalanceResult<CoinBalance>
where
    T: UtxoCommonOps + GetUtxoListOps + MarketCoinOps,
{
    if coin.as_ref().check_utxo_maturity {
        let (unspents, _) = coin.get_mature_unspent_ordered_list(address).await.mm_err(Into::into)?;
        return Ok(unspents.to_coin_balance(coin.as_ref().decimals));
    }

    // Electrum `display_balance` tracks the address script-hash (P2PKH/P2SH)
    // and doesn't include legacy pay-to-pubkey outputs. Add P2PK script-level
    // unspents for this address when applicable. The P2PK lookup travels in the
    // same Electrum request message as the balance read (R38.6.3a).
    let (balance, p2pk_extra) = match crate::utxo::electrum_p2pk_lookup(coin.as_ref(), address) {
        Some((electrum, p2pk_script)) => {
            let (balance, p2pk_unspents) = electrum
                .display_balance_with_p2pk(address, coin.as_ref().decimals, &p2pk_script)
                .compat()
                .await
                .mm_err(BalanceError::from)?;
            let p2pk_extra = p2pk_unspents.into_iter().fold(BigDecimal::default(), |acc, unspent| {
                acc + big_decimal_from_sat_unsigned(unspent.value, coin.as_ref().decimals)
            });
            (balance, p2pk_extra)
        },
        None => {
            let balance = coin
                .as_ref()
                .rpc_client
                .display_balance(address.clone(), coin.as_ref().decimals)
                .compat()
                .await?;
            (balance, BigDecimal::default())
        },
    };

    Ok(CoinBalance {
        spendable: balance + p2pk_extra,
        unspendable: BigDecimal::from(0),
    })
}

/// Requests balances of the given `addresses`.
/// The pairs `(Address, CoinBalance)` are guaranteed to be in the same order in which they were requested.
pub async fn addresses_balances<T>(coin: &T, addresses: Vec<Address>) -> BalanceResult<Vec<(Address, CoinBalance)>>
where
    T: UtxoCommonOps + GetUtxoMapOps + MarketCoinOps,
{
    if coin.as_ref().check_utxo_maturity {
        let (unspents_map, _) = coin
            .get_mature_unspent_ordered_map(addresses.clone())
            .await
            .mm_err(Into::into)?;
        addresses
            .into_iter()
            .map(|address| {
                let unspents = unspents_map.get(&address).or_mm_err(|| {
                    let error = format!("'get_mature_unspent_ordered_map' should have returned '{}'", address);
                    BalanceError::Internal(error)
                })?;
                let balance = unspents.to_coin_balance(coin.as_ref().decimals);
                Ok((address, balance))
            })
            .collect()
    } else {
        Ok(coin
            .as_ref()
            .rpc_client
            .display_balances(addresses.clone(), coin.as_ref().decimals)
            .compat()
            .await
            .mm_err(Into::into)?
            .into_iter()
            .map(|(address, spendable)| {
                let unspendable = BigDecimal::from(0);
                let balance = CoinBalance { spendable, unspendable };
                (address, balance)
            })
            .collect())
    }
}

pub fn derivation_method(coin: &UtxoCoinFields) -> &DerivationMethod<Address, UtxoHDWallet> { &coin.derivation_method }

pub fn addresses_from_script<T: UtxoCommonOps>(coin: &T, script: &Script) -> Result<Vec<Address>, String> {
    let destinations: Vec<ScriptAddress> = try_s!(script.extract_destinations());

    let conf = &coin.as_ref().conf;

    let addresses = destinations
        .into_iter()
        .filter_map(|dst| {
            let (prefix, t_addr_prefix, addr_format) = match dst.kind {
                ScriptType::P2PKH => (
                    conf.pub_addr_prefix,
                    conf.pub_t_addr_prefix,
                    coin.addr_format_for_standard_scripts(),
                ),
                ScriptType::P2SH => (
                    conf.p2sh_addr_prefix,
                    conf.p2sh_t_addr_prefix,
                    coin.addr_format_for_standard_scripts(),
                ),
                ScriptType::P2WPKH => (conf.pub_addr_prefix, conf.pub_t_addr_prefix, UtxoAddressFormat::Segwit),
                ScriptType::P2WSH => (conf.pub_addr_prefix, conf.pub_t_addr_prefix, UtxoAddressFormat::Segwit),
                // CRD ch.38 R38.6.2a item 10: a Taproot output has its Bech32m address on a coin with a `bech32_hrp`,
                // whether or not the coin sends to Taproot, and no address on a coin without one.
                ScriptType::P2TR => {
                    conf.bech32_hrp.as_ref()?;
                    (conf.pub_addr_prefix, conf.pub_t_addr_prefix, UtxoAddressFormat::Segwit)
                },
            };

            Some(Address {
                hash: dst.hash,
                checksum_type: conf.checksum_type,
                prefix,
                t_addr_prefix,
                hrp: conf.bech32_hrp.clone(),
                addr_format,
            })
        })
        .collect();

    Ok(addresses)
}

pub fn denominate_satoshis(coin: &UtxoCoinFields, satoshi: i64) -> f64 {
    satoshi as f64 / 10f64.powf(coin.decimals as f64)
}

pub fn base_coin_balance<T>(coin: &T) -> BalanceFut<BigDecimal>
where
    T: MarketCoinOps,
{
    coin.my_spendable_balance()
}

pub fn address_from_str_unchecked(coin: &UtxoCoinFields, address: &str) -> Result<Address, String> {
    if let Ok(legacy) = Address::from_str(address) {
        return Ok(legacy);
    }

    // A well-formed Bech32 or Bech32m string refused on its witness version, its checksum variant or the length of
    // a version 1 program keeps that reason (CRD ch.38 R38.6.2a items 2 and 6).
    let segwit_refusal = match Address::from_segwitaddress(
        address,
        coin.conf.checksum_type,
        coin.conf.pub_addr_prefix,
        coin.conf.pub_t_addr_prefix,
    ) {
        Ok(segwit) => return Ok(segwit),
        Err(_) => SegwitAddress::from_str(address)
            .err()
            .filter(|refusal| refusal.is_witness_version_refusal()),
    };

    if let Ok(cashaddress) = Address::from_cashaddress(
        address,
        coin.conf.checksum_type,
        coin.conf.pub_addr_prefix,
        coin.conf.p2sh_addr_prefix,
        coin.conf.pub_t_addr_prefix,
    ) {
        return Ok(cashaddress);
    }

    if let Some(refusal) = segwit_refusal {
        return ERR!("Invalid address: {}: {}", address, refusal);
    }

    return ERR!("Invalid address: {}", address);
}

/// True if `address` is a well-formed Taproot (witness version 1) address, whatever its prefix. A path that does
/// not take such an address uses it to refuse it by name (CRD ch.38 R38.6.2a item 7).
pub fn is_taproot_address(address: &str) -> bool {
    SegwitAddress::from_str(address).is_ok_and(|segwit| segwit.witness_version() == 1)
}

pub fn my_public_key(coin: &UtxoCoinFields) -> Result<&Public, MmError<UnexpectedDerivationMethod>> {
    match coin.priv_key_policy {
        PrivKeyPolicy::KeyPair(ref key_pair) => Ok(key_pair.public()),
        PrivKeyPolicy::HDWallet { ref activated_key, .. } => Ok(activated_key.public()),
        // Hardware Wallets requires BIP39/BIP44 derivation path to extract a public key.
        PrivKeyPolicy::Trezor => MmError::err(UnexpectedDerivationMethod::IguanaPrivKeyUnavailable),
    }
}

pub fn checked_address_from_str<T: UtxoCommonOps>(coin: &T, address: &str) -> Result<Address, String> {
    let addr = try_s!(address_from_str_unchecked(coin.as_ref(), address));
    try_s!(check_withdraw_address_supported(coin, &addr));
    Ok(addr)
}

/// The median time past, read under the coin's one header policy (CRD ch.37 R37.5.1a): the same
/// layout and fallback as every other header read of the coin.
pub async fn get_current_mtp(coin: &UtxoCoinFields) -> UtxoRpcResult<u32> {
    let current_block = coin.rpc_client.get_block_count().compat().await?;
    coin.rpc_client
        .get_median_time_past_with_policy(
            current_block,
            coin.conf.mtp_block_count,
            HeaderReadPolicy::for_conf(&coin.conf),
        )
        .compat()
        .await
}

pub fn my_address<T: UtxoCommonOps>(coin: &T) -> Result<String, String> {
    match coin.as_ref().derivation_method {
        DerivationMethod::Iguana(ref my_address) => my_address.display_address(),
        DerivationMethod::HDWallet(_) => ERR!("'my_address' is deprecated for HD wallets"),
    }
}

/// Hash message for signature using Bitcoin's message signing format.
/// sha256(sha256(PREFIX_LENGTH + PREFIX + MESSAGE_LENGTH + MESSAGE))
pub fn sign_message_hash(coin: &UtxoCoinFields, message: &str) -> Option<[u8; 32]> {
    let message_prefix = coin.conf.sign_message_prefix.clone()?;
    let mut stream = Stream::new();
    let prefix_len = CompactInteger::from(message_prefix.len());
    prefix_len.serialize(&mut stream);
    stream.append_slice(message_prefix.as_bytes());
    let msg_len = CompactInteger::from(message.len());
    msg_len.serialize(&mut stream);
    stream.append_slice(message.as_bytes());
    Some(dhash256(&stream.out()).take())
}

pub fn sign_message(coin: &UtxoCoinFields, message: &str) -> SignatureResult<String> {
    let message_hash = sign_message_hash(coin, message).ok_or(SignatureError::PrefixNotFound)?;
    let private_key = coin.priv_key_policy.key_pair_or_err().mm_err(Into::into)?.private();
    let signature = private_key.sign_compact(&H256::from(message_hash))?;
    Ok(base64::encode(&*signature))
}

pub fn verify_message<T: UtxoCommonOps>(
    coin: &T,
    signature_base64: &str,
    message: &str,
    address: &str,
) -> VerificationResult<bool> {
    let message_hash = sign_message_hash(coin.as_ref(), message).ok_or(VerificationError::PrefixNotFound)?;
    let signature = CompactSignature::from(base64::decode(signature_base64)?);
    let recovered_pubkey = Public::recover_compact(&H256::from(message_hash), &signature)?;
    let received_address = checked_address_from_str(coin, address).map_err(VerificationError::AddressDecodingError)?;
    // CRD ch.38 R38.6.2a item 7: a message is not verified against a Taproot address, also on a coin that sends to
    // one.
    if received_address.hash.is_witness_v1_program() {
        return MmError::err(VerificationError::AddressDecodingError(
            "Message verification against a Taproot address is not supported".to_owned(),
        ));
    }
    Ok(AddressHashEnum::from(recovered_pubkey.address_hash()) == received_address.hash)
}

pub fn my_balance<T>(coin: T) -> BalanceFut<CoinBalance>
where
    T: UtxoCommonOps + GetUtxoListOps + MarketCoinOps,
{
    let my_address = match &coin.as_ref().derivation_method {
        DerivationMethod::Iguana(my_address) => my_address.clone(),
        DerivationMethod::HDWallet(_) => {
            let my_public_key = try_f!(my_public_key(coin.as_ref()).mm_err(BalanceError::from));
            let conf = &coin.as_ref().conf;
            address_from_pubkey(
                my_public_key,
                conf.pub_addr_prefix,
                conf.pub_t_addr_prefix,
                conf.checksum_type,
                conf.bech32_hrp.clone(),
                addr_format(&coin).clone(),
            )
        },
    };
    let fut = async move { address_balance(&coin, &my_address).await };
    Box::new(fut.boxed().compat())
}

use crate::swap_evidence::SwapEvidencePolicy;

pub fn wait_for_confirmations(
    coin: &UtxoCoinFields,
    tx: &[u8],
    confirmations: u64,
    requires_nota: bool,
    wait_until: u64,
    check_every: u64,
    policy: &SwapEvidencePolicy,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let mut tx: UtxoTx = try_fus!(read_utxo_tx(tx).map_err(|e| ERRL!("{:?}", e)));
    tx.tx_hash_algo = coin.tx_hash_algo;
    let txid: H256Json = tx.hash().reversed().into();
    // CRD ch.51 R100: the wait polls one server; its final decision "confirmations at least required" is taken
    // from two servers that agree. A decision that is not confirmed or not determined is asked again every
    // `check_every` seconds until `wait_until`.
    let Some(servers) = evidence_nodes(coin, policy) else {
        return coin.rpc_client.wait_for_confirmations(
            txid,
            tx.expiry_height,
            confirmations as u32,
            requires_nota,
            wait_until,
            check_every,
        );
    };
    let policy = policy.clone();
    let ticker = coin.conf.ticker.clone();
    let expiry_height = tx.expiry_height;
    let fut = async move {
        // While the one-server wait runs, the agreed check is also asked at its interval (CRD ch.38 R38.6.4o item 6,
        // status note of 2026-12-14, case (iv)). Both run side by side, so the polls of the wait keep their pace
        // while a check is in flight; only an agreed "confirmed" ends the wait early. The wait tells the check which
        // server it polls, so that the check can leave that server out.
        let polled_now = crate::utxo::rpc_clients::WaitPolledServer::default();
        let polled = {
            let single_server_wait = servers.client.wait_for_confirmations_telling_the_server(
                txid,
                expiry_height,
                confirmations as u32,
                requires_nota,
                wait_until,
                check_every,
                &polled_now,
            );
            let checks = agreed_checks_during_wait(
                &ticker,
                &policy,
                &servers,
                &polled_now,
                &txid,
                confirmations as u32,
                requires_nota,
            );
            match futures::future::select(Box::pin(single_server_wait), Box::pin(checks)).await {
                futures::future::Either::Left((polled, _)) => polled,
                futures::future::Either::Right(((), _)) => {
                    // The one line of an end by the check (case (iv), T38.6.4o.31 (a)); it names no server.
                    info!(
                        "{}: the wait for the confirmations of {:?} ended by the agreed check during the wait",
                        ticker, txid
                    );
                    return Ok(());
                },
            }
        };
        if let Err(single) = polled {
            // The polled server did not show the confirmations by the end of its wait, or failed: the servers are
            // asked once, and the call ends as they say. "Not confirmed" is said only on their agreement, and a read
            // that is not determined is answered with its marker, never as the polled server's timeout.
            return match agreed_confirmed(&policy, &servers, &txid, confirmations as u32, requires_nota).await {
                Ok(true) => Ok(()),
                Ok(false) if crate::swap_evidence::is_undetermined(&single) => Err(ERRL!(
                    "the servers agree that {:?} is not confirmed {} times",
                    txid,
                    confirmations
                )),
                Ok(false) => Err(single),
                Err(e) => Err(e),
            };
        }
        loop {
            let last = match agreed_confirmed(&policy, &servers, &txid, confirmations as u32, requires_nota).await {
                Ok(true) => return Ok(()),
                Ok(false) => ERRL!(
                    "the servers agree that {:?} is not confirmed {} times",
                    txid,
                    confirmations
                ),
                Err(e) => e,
            };
            if now_ms() / 1000 > wait_until {
                return Err(last);
            }
            Timer::sleep(check_every as f64).await;
        }
    };
    Box::new(fut.boxed().compat())
}

/// The agreed check of CRD ch.51 R100 asked while a confirmation wait runs (CRD ch.38 R38.6.4o item 6, status note of
/// 2026-12-14, case (iv)): first when the wait has run for the client's interval, then once per interval; a check that
/// takes longer than an interval is not repeated for the moments it ran past. A check is left out at a moment when two
/// or more maintained connections report a height and are up to date ([`ElectrumClient::agreed_check_vouched`]).
/// Under the two-server policy a check leaves out the server the wait polls at that moment (`polled_now`) and the
/// other servers on its host, when at least two other hosts are left ([`servers_beside_the_polled_one`]).
/// Returns only when the servers agree that the transaction has `required` confirmations. Every other outcome (not
/// confirmed, undetermined, a failed request) is logged at DEBUG only and the next check follows.
async fn agreed_checks_during_wait(
    ticker: &str,
    policy: &SwapEvidencePolicy,
    servers: &EvidenceNodes,
    polled_now: &crate::utxo::rpc_clients::WaitPolledServer,
    txid: &H256Json,
    required: u32,
    requires_nota: bool,
) {
    let interval = servers.client.wait_agreed_check_interval().as_secs_f64();
    let started = common::now_float();
    loop {
        let now = common::now_float();
        let next = started + (((now - started) / interval).floor() + 1.) * interval;
        Timer::sleep(next - now).await;
        if servers.client.agreed_check_vouched() {
            debug!(
                "{}: the agreed check during the wait for {:?} is left out: two up-to-date maintained connections",
                ticker, txid
            );
            continue;
        }
        let beside = match policy {
            SwapEvidencePolicy::TwoNodes { .. } => polled_now
                .get()
                .and_then(|polled| servers_beside_the_polled_one(&servers.nodes, &polled)),
            _ => None,
        };
        let asked = beside.map(|nodes| EvidenceNodes {
            client: servers.client.clone(),
            nodes,
            tip_gap: servers.tip_gap,
        });
        match agreed_confirmed(policy, asked.as_ref().unwrap_or(servers), txid, required, requires_nota).await {
            Ok(true) => return,
            Ok(false) => debug!(
                "{}: the agreed check during the wait: the servers agree that {:?} is not confirmed {} times",
                ticker, txid, required
            ),
            Err(e) => debug!(
                "{}: the agreed check during the wait for {:?} decided nothing: {}",
                ticker, txid, e
            ),
        }
    }
}

/// The servers of `nodes` that are not on the host of `polled`, in their order, when they are on at least two hosts;
/// `None` otherwise, and the check asks all of `nodes` as R100 says (CRD ch.38 R38.6.4o item 6, status note of
/// 2026-12-14, case (iv)). Hosts are told apart as R100 tells them apart (a node is a distinct host name).
pub(crate) fn servers_beside_the_polled_one(nodes: &[String], polled: &str) -> Option<Vec<String>> {
    let host_of = |addr: &str| {
        let name = crate::swap_evidence::node_name(addr);
        crate::swap_evidence::node_host(&name).unwrap_or_else(|| name.to_ascii_lowercase())
    };
    let polled_host = host_of(polled);
    let beside: Vec<String> = nodes
        .iter()
        .filter(|node| host_of(node) != polled_host)
        .cloned()
        .collect();
    let hosts: std::collections::HashSet<String> = beside.iter().map(|node| host_of(node)).collect();
    (hosts.len() >= 2).then_some(beside)
}

pub fn wait_for_output_spend(
    coin: &UtxoCoinFields,
    tx_bytes: &[u8],
    output_index: usize,
    from_block: u64,
    wait_until: u64,
    policy: &SwapEvidencePolicy,
) -> TransactionFut {
    let mut tx: UtxoTx = try_tx_fus!(read_utxo_tx(tx_bytes).map_err(|e| ERRL!("{:?}", e)));
    tx.tx_hash_algo = coin.tx_hash_algo;
    let tx_hash = tx.hash();
    let script_pubkey = tx.outputs[output_index].script_pubkey.clone();
    let tx_debug = format!("{:?}", tx);
    wait_for_output_spend_of(
        coin,
        tx_hash,
        script_pubkey,
        tx_debug,
        output_index,
        from_block,
        wait_until,
        policy,
    )
}

/// The wait loop of [`wait_for_output_spend`] over the facts about the watched output alone, so a coin
/// that reads its transactions with a different parser (ZHTLC, CRD ch.39 R39.11.16a) shares the loop.
/// `tx_debug` is only the transaction's rendering for the timeout message.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait_for_output_spend_of(
    coin: &UtxoCoinFields,
    tx_hash: H256,
    script_pubkey: Bytes,
    tx_debug: String,
    output_index: usize,
    from_block: u64,
    wait_until: u64,
    policy: &SwapEvidencePolicy,
) -> TransactionFut {
    let client = coin.rpc_client.clone();
    let tx_hash_algo = coin.tx_hash_algo;
    // CRD ch.51 R100: the spend that ends the wait is agreed on two servers. No secret hash is known here, so a claim
    // proves itself from the payment alone (its redeem script is the payment's and its secret satisfies the hash in
    // that script); a read that is undetermined waits for the next round.
    let servers = evidence_nodes(coin, policy);
    let policy = policy.clone();
    let payment = PaymentOutputs {
        tx_hash,
        spent_script_pubkey: script_pubkey.clone(),
    };
    let fut = async move {
        loop {
            let found = match &servers {
                Some(servers) => {
                    agreed_spend(tx_hash_algo, &policy, servers, &payment, output_index, None, false).await
                },
                None => client
                    .find_output_spend(
                        tx_hash,
                        &script_pubkey,
                        output_index,
                        BlockHashOrHeight::Height(from_block as i64),
                    )
                    .compat()
                    .await
                    .map_err(|e| format!("{:?}", e)),
            };
            match found {
                Ok(Some(spent_output_info)) => {
                    let mut tx = spent_output_info.spending_tx;
                    tx.tx_hash_algo = tx_hash_algo;
                    return Ok(tx.into());
                },
                Ok(None) => (),
                Err(e) => {
                    log!("Error " (e) " on find_output_spend of tx " [e]);
                },
            };

            if now_ms() / 1000 > wait_until {
                return TX_PLAIN_ERR!(
                    "Waited too long until {} for transaction {} {} to be spent ",
                    wait_until,
                    tx_debug,
                    output_index,
                );
            }
            Timer::sleep(10.).await;
        }
    };
    Box::new(fut.boxed().compat())
}

pub fn current_block(coin: &UtxoCoinFields) -> Box<dyn Future<Item = u64, Error = String> + Send> {
    Box::new(coin.rpc_client.get_block_count().map_err(|e| ERRL!("{}", e)))
}

pub fn display_priv_key(coin: &UtxoCoinFields) -> Result<String, String> {
    match coin.priv_key_policy {
        PrivKeyPolicy::KeyPair(ref key_pair) => Ok(key_pair.private().to_string()),
        PrivKeyPolicy::HDWallet { ref activated_key, .. } => Ok(activated_key.private().to_string()),
        PrivKeyPolicy::Trezor => ERR!("'display_priv_key' doesn't support Hardware Wallets"),
    }
}

pub fn min_tx_amount(coin: &UtxoCoinFields) -> BigDecimal {
    big_decimal_from_sat(coin.dust_amount as i64, coin.decimals)
}

pub fn min_trading_vol(coin: &UtxoCoinFields) -> MmNumber {
    let min_vol_sat = utxo_min_trading_vol_sat(coin.dust_amount, &coin.tx_fee);
    big_decimal_from_sat_unsigned(min_vol_sat, coin.decimals).into()
}

/// The minimum trading volume in base units: `max(10 * dust, 10 * F)`, where `F` is zero for a
/// dynamic-fee coin, `floor(fee_per_kb * 496 / 1000)` for a fixed-fee coin and the ZIP 317 fee of the standard
/// HTLC claim for a ZIP 317 coin. The only rounding is the
/// truncation inside `F`.
pub(crate) fn utxo_min_trading_vol_sat(dust_amount: u64, tx_fee: &TxFee) -> u64 {
    let dust_based = dust_amount.saturating_mul(10);

    let fee_based = match tx_fee {
        TxFee::Dynamic(_) => 0,
        TxFee::FixedPerKb(fee_per_kb) => {
            // The product cannot overflow `u128`; the result is saturated when it exceeds `u64`.
            let fee_for_repr_tx =
                u128::from(*fee_per_kb) * u128::from(FIXED_FEE_MIN_VOL_TX_SIZE_BYTES) / u128::from(KILO_BYTE);
            u64::try_from(fee_for_repr_tx).unwrap_or(u64::MAX).saturating_mul(10)
        },
        // CRD ch.38 R38.6.6e: `F = r` for the whole-kilobyte policy (the representative size is under 1 kB).
        TxFee::FixedPerStartedKb(fee_per_kb) => fee_per_kb.saturating_mul(10),
        // The ZIP 317 rule: `F` is the conventional fee of the standard version-one HTLC claim (one P2SH input,
        // one P2PKH output), which is the transaction this figure stands for.
        TxFee::Zip317 { .. } => super::utxo_common_swap::v1_claim_spend_bytes().fee().saturating_mul(10),
    };

    std::cmp::max(dust_based, fee_based)
}

pub fn is_asset_chain(coin: &UtxoCoinFields) -> bool { coin.conf.asset_chain }

pub async fn get_raw_transaction(coin: &UtxoCoinFields, req: RawTransactionRequest) -> RawTransactionResult {
    let hash = H256Json::from_str(&req.tx_hash).map_to_mm(|e| RawTransactionError::InvalidHashError(e.to_string()))?;
    let hex = coin
        .rpc_client
        .get_transaction_bytes(&hash)
        .compat()
        .await
        .map_err(|e| RawTransactionError::Transport(e.to_string()))?;
    Ok(RawTransactionRes {
        tx_hex: hex,
        tx_json: None,
    })
}

pub async fn withdraw<T>(coin: T, req: WithdrawRequest) -> WithdrawResult
where
    T: UtxoCommonOps + GetUtxoListOps + MarketCoinOps,
{
    StandardUtxoWithdraw::new(coin, req)?.build().await
}

/// The direct `withdraw` of a coin that can be activated under a software global-HD login (UTXO standard and QTUM).
///
/// CRD ch.49 R49.4: under a software HD key policy the sender is resolved by the step the task route uses
/// (`GetWithdrawSenderAddress`): `from` as given, and without it the coin's activated address; the key derived at the
/// sender's path signs, and the change returns to the sender. Every other coin keeps the single-key withdraw
/// unchanged, including a coin under the Trezor policy, which this route does not sign with a device (CRD ch.49
/// R49.6 is the EVM analogue) and which answers as before.
pub async fn withdraw_with_hd_sender<T>(coin: T, req: WithdrawRequest) -> WithdrawResult
where
    T: UtxoCommonOps
        + GetUtxoListOps
        + MarketCoinOps
        + CoinWithDerivationMethod
        + GetWithdrawSenderAddress<Address = Address, Pubkey = Public>,
{
    // Both conditions: a coin with an HD key policy but a single address (derivation method Iguana) keeps the
    // single-key withdraw, and `new_with_hd_sender` must only see a sender with a derivation path.
    if coin.has_hd_wallet_derivation_method() && coin.as_ref().priv_key_policy.is_hd_wallet() {
        return StandardUtxoWithdraw::new_with_hd_sender(coin, req).await?.build().await;
    }
    StandardUtxoWithdraw::new(coin, req)?.build().await
}

pub async fn init_withdraw<T>(
    ctx: MmArc,
    coin: T,
    req: WithdrawRequest,
    task_handle: &WithdrawTaskHandle,
) -> WithdrawResult
where
    T: UtxoCommonOps
        + GetUtxoListOps
        + UtxoSignerOps
        + CoinWithDerivationMethod
        + GetWithdrawSenderAddress<Address = Address, Pubkey = Public>,
{
    validate_task_withdraw_sender(&coin, &req)?;
    InitUtxoWithdraw::new(ctx, coin, req, task_handle).await?.build().await
}

fn validate_task_withdraw_sender<T>(_coin: &T, _req: &WithdrawRequest) -> MmResult<(), WithdrawError>
where
    T: CoinWithDerivationMethod,
{
    // Compatibility divergence from upstream: an omitted `from` for an HD wallet is intentionally
    // NOT rejected here. `get_withdraw_hd_sender` resolves a missing `from` to the coin's activated
    // address (CRD ch.49 R49.4), for the task route and the direct `withdraw` alike, so clients that
    // don't send `from` can still preview and withdraw. Upstream rejects an omitted `from`; this
    // default keeps basic withdraw flows working.
    Ok(())
}

pub async fn get_withdraw_from_address<T>(
    coin: &T,
    req: &WithdrawRequest,
) -> MmResult<WithdrawSenderAddress<Address, Public>, WithdrawError>
where
    T: CoinWithDerivationMethod<Address = Address, HDWallet = <T as HDWalletCoinOps>::HDWallet>
        + HDWalletCoinOps<Address = Address, Pubkey = Public, HDWallet = UtxoHDWallet, HDAccount = UtxoHDAccount>
        + UtxoCommonOps,
{
    match coin.derivation_method() {
        DerivationMethod::Iguana(my_address) => get_withdraw_iguana_sender(coin, req, my_address),
        DerivationMethod::HDWallet(hd_wallet) => get_withdraw_hd_sender(coin, req, hd_wallet).await,
    }
}

pub fn get_withdraw_iguana_sender<T: UtxoCommonOps>(
    coin: &T,
    req: &WithdrawRequest,
    my_address: &Address,
) -> MmResult<WithdrawSenderAddress<Address, Public>, WithdrawError> {
    crate::utxo::utxo_withdraw::refuse_from_for_single_key(req)?;
    let pubkey = coin
        .my_public_key()
        .mm_err(|e| WithdrawError::InternalError(e.to_string()))?;
    Ok(WithdrawSenderAddress {
        address: my_address.clone(),
        pubkey: *pubkey,
        derivation_path: None,
    })
}

pub fn decimals(coin: &UtxoCoinFields) -> u8 { coin.decimals }

pub fn convert_to_address<T: UtxoCommonOps>(coin: &T, from: &str, to_address_format: Json) -> Result<String, String> {
    let to_address_format: UtxoAddressFormat =
        json::from_value(to_address_format).map_err(|e| ERRL!("Error on parse UTXO address format {:?}", e))?;
    let mut from_address = try_s!(coin.address_from_str(from));
    // CRD ch.38 R38.6.2a item 7: a Taproot address has no form of another kind, also on a coin that sends to one.
    if from_address.hash.is_witness_v1_program() {
        return ERR!("A Taproot address cannot be converted: {}", from);
    }
    match to_address_format {
        UtxoAddressFormat::Standard => {
            from_address.addr_format = UtxoAddressFormat::Standard;
            Ok(from_address.to_string())
        },
        UtxoAddressFormat::Segwit => {
            let bech32_hrp = &coin.as_ref().conf.bech32_hrp;
            match bech32_hrp {
                Some(hrp) => Ok(SegwitAddress::new(&from_address.hash, hrp.clone()).to_string()),
                None => ERR!("Cannot convert to a segwit address for a coin with no bech32_hrp in config"),
            }
        },
        UtxoAddressFormat::CashAddress { network, .. } => Ok(try_s!(from_address
            .to_cashaddress(
                &network,
                coin.as_ref().conf.pub_addr_prefix,
                coin.as_ref().conf.p2sh_addr_prefix
            )
            .and_then(|cashaddress| cashaddress.encode()))),
    }
}

pub fn validate_address<T: UtxoCommonOps>(coin: &T, address: &str) -> ValidateAddressResult {
    let result = coin.address_from_str(address);
    let address = match result {
        Ok(addr) => addr,
        Err(e) => {
            return ValidateAddressResult {
                is_valid: false,
                reason: Some(e),
            }
        },
    };

    let is_p2pkh = address.prefix == coin.as_ref().conf.pub_addr_prefix
        && address.t_addr_prefix == coin.as_ref().conf.pub_t_addr_prefix;
    let is_p2sh = address.prefix == coin.as_ref().conf.p2sh_addr_prefix
        && address.t_addr_prefix == coin.as_ref().conf.p2sh_t_addr_prefix
        && coin.as_ref().conf.segwit;
    let is_segwit = address.hrp.is_some() && address.hrp == coin.as_ref().conf.bech32_hrp && coin.as_ref().conf.segwit;

    if is_p2pkh || is_p2sh || is_segwit {
        ValidateAddressResult {
            is_valid: true,
            reason: None,
        }
    } else {
        ValidateAddressResult {
            is_valid: false,
            reason: Some(ERRL!("Address {} has invalid prefixes", address)),
        }
    }
}

pub fn required_confirmations(coin: &UtxoCoinFields) -> u64 {
    coin.conf.required_confirmations.load(AtomicOrdering::Relaxed)
}

pub fn requires_notarization(coin: &UtxoCoinFields) -> bool {
    coin.conf.requires_notarization.load(AtomicOrdering::Relaxed)
}

pub fn set_required_confirmations(coin: &UtxoCoinFields, confirmations: u64) {
    coin.conf
        .required_confirmations
        .store(confirmations, AtomicOrdering::Relaxed);
}

pub fn set_requires_notarization(coin: &UtxoCoinFields, requires_nota: bool) {
    coin.conf
        .requires_notarization
        .store(requires_nota, AtomicOrdering::Relaxed);
}

/// The protocol information a UTXO-family coin publishes: its encoded address format, followed by the
/// capability word {`sighash_suffix`: `true`} when the coin's resolved `sighash_suffix` is non-zero
/// (CRD ch.61 R61.5A.1). The word is sent at all times. A coin with a zero suffix sends the address
/// format bytes alone, as before.
pub fn coin_protocol_info<T: UtxoCommonOps>(coin: &T) -> Vec<u8> {
    append_capability_word(
        encoded_address_format(coin),
        &declared_capability_keys(&coin.as_ref().conf),
    )
}

/// The first value of the protocol information of a UTXO-family coin: its encoded address format.
///
/// # Panics
///
/// Only if the address format fails to encode as MessagePack, which none of its forms does.
pub fn encoded_address_format<T: UtxoCommonOps>(coin: &T) -> Vec<u8> {
    rmp_serde::to_vec(coin.addr_format()).expect("Serialization should not fail")
}

/// The capability keys a UTXO-family coin with the configuration `conf` declares (CRD ch.61 R61.5A.1):
/// `sighash_suffix` when the resolved suffix is non-zero, nothing otherwise.
pub fn declared_capability_keys(conf: &UtxoCoinConf) -> Vec<&'static str> {
    if conf.sighash_suffix != 0 {
        vec![CAPABILITY_SIGHASH_SUFFIX]
    } else {
        Vec::new()
    }
}

pub fn is_coin_protocol_supported<T: UtxoCommonOps>(coin: &T, info: &Option<Vec<u8>>) -> bool {
    let first_value_accepted = match info {
        // CRD ch.28 R16a: a value outside the decoding bounds counts as one that does not decode.
        Some(format) => match common::msgpack_bounds::check_peer_value(format, "is_coin_protocol_supported") {
            Ok(end) => rmp_serde::from_read_ref::<_, UtxoAddressFormat>(&format[..end]).is_ok(),
            Err(_) => false,
        },
        None => !coin.addr_format().is_segwit(),
    };
    if !first_value_accepted {
        return false;
    }
    // CRD ch.61 R61.5A.2: the word is judged only after the first value passed.
    let conf = &coin.as_ref().conf;
    match suffix_counterparty_decline(conf.sighash_suffix, conf.require_suffix_counterparty, info) {
        None => true,
        Some(cause) => {
            log_suffix_decline(&conf.ticker, cause, now_ms() / 1000);
            false
        },
    }
}

/// The required set of a UTXO-family coin (CRD ch.59 R59.4C.1): what [`is_coin_protocol_supported`]
/// requires of a counterparty's capability word.
pub fn required_counterparty_capabilities<T: UtxoCommonOps>(coin: &T) -> Vec<&'static str> {
    let conf = &coin.as_ref().conf;
    suffix_required_capabilities(conf.sighash_suffix, conf.require_suffix_counterparty)
}

/// The required set of a UTXO-family coin that is not activated, from its configuration entry `conf`
/// (CRD ch.59 R59.4C.1). The two keys are read as activation reads them; an entry whose keys do not parse
/// cannot be activated and requires nothing.
pub(crate) fn required_capabilities_from_conf(conf: &Json) -> Vec<&'static str> {
    match (
        sighash_suffix_from_conf(conf),
        require_suffix_counterparty_from_conf(conf),
    ) {
        (Ok(own_suffix), Ok(require_switch)) => suffix_required_capabilities(own_suffix, require_switch),
        _ => Vec::new(),
    }
}

/// The capability keys a coin with the resolved `own_suffix` and the switch `require_switch`
/// (`require_suffix_counterparty`) requires of a counterparty (CRD ch.61 R61.5A.2): `sighash_suffix` for a
/// non-zero suffix with the switch on, nothing otherwise.
pub(crate) fn suffix_required_capabilities(own_suffix: u32, require_switch: bool) -> Vec<&'static str> {
    if own_suffix != 0 && require_switch {
        vec![CAPABILITY_SIGHASH_SUFFIX]
    } else {
        Vec::new()
    }
}

/// Why a counterparty's protocol information does not declare `sighash_suffix` (CRD ch.61 R61.5A.5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SuffixDecline {
    /// Absent or empty information, or nothing after the first value.
    NoWord,
    /// Something after the first value that is not a well-formed word.
    MalformedWord,
    /// A well-formed word in which `sighash_suffix` is not `true`.
    WithoutSuffix,
}

impl SuffixDecline {
    fn cause(self) -> &'static str {
        match self {
            SuffixDecline::NoWord => "no capability word",
            SuffixDecline::MalformedWord => "a malformed capability word",
            SuffixDecline::WithoutSuffix => "a capability word without sighash_suffix",
        }
    }
}

/// `Some(cause)` when a coin with the resolved `own_suffix` and the switch `require_switch`
/// (`require_suffix_counterparty`) must decline the counterparty's `info` (CRD ch.61 R61.5A.2). Fails
/// closed. `None` for a zero own suffix or the switch off, whatever `info` holds.
pub(crate) fn suffix_counterparty_decline(
    own_suffix: u32,
    require_switch: bool,
    info: &Option<Vec<u8>>,
) -> Option<SuffixDecline> {
    // CRD ch.59 R59.4C.1: the decision is the one the order book's presentation reads.
    let required = suffix_required_capabilities(own_suffix, require_switch);
    if missing_capabilities(&required, info.as_deref()).is_empty() {
        return None;
    }
    // The cause only distinguishes the log line.
    Some(match classify_capability_word(info.as_deref()) {
        CapabilityWordStatus::NoWord => SuffixDecline::NoWord,
        CapabilityWordStatus::Malformed => SuffixDecline::MalformedWord,
        CapabilityWordStatus::WellFormed(_) => SuffixDecline::WithoutSuffix,
    })
}

/// The log lines of one decline of `ticker` at `now_sec`, rate-limited by `log` (CRD ch.61 R61.5A.5): a
/// debug line per decline, and a warning at most once an hour that carries the count since the previous
/// warning and names the switch.
pub(crate) fn suffix_decline_lines(
    log: &mut DeclineLog,
    ticker: &str,
    cause: SuffixDecline,
    now_sec: u64,
) -> DeclineLines {
    let debug = format!(
        "{ticker}: declining a swap match -- a {ticker} swap requires a counterparty that signs with the suffix ({})",
        cause.cause()
    );
    log.record(
        debug,
        |declined| {
            format!(
                "{ticker}: declined {declined} swap match(es) since the previous warning -- a {ticker} swap requires a \
                 counterparty that signs with the suffix (`{}` in the coin's configuration switches the requirement \
                 off)",
                REQUIRE_SUFFIX_COUNTERPARTY_KEY
            )
        },
        now_sec,
    )
}

lazy_static! {
    /// Per-coin state of the decline warning, keyed by ticker. Only coins that decline a counterparty
    /// ever get an entry, so the map stays empty for every coin with a zero suffix.
    static ref SUFFIX_DECLINE_LOGS: std::sync::Mutex<std::collections::HashMap<String, DeclineLog>> =
        std::sync::Mutex::new(std::collections::HashMap::new());
}

fn log_suffix_decline(ticker: &str, cause: SuffixDecline, now_sec: u64) {
    let lines = {
        let mut logs = SUFFIX_DECLINE_LOGS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        suffix_decline_lines(logs.entry(ticker.to_owned()).or_default(), ticker, cause, now_sec)
    };
    debug!("{}", lines.debug);
    if let Some(warning) = lines.warning {
        warn!("{warning}");
    }
}

/// Swap contract address is not used by standard UTXO coins.
pub fn swap_contract_address() -> Option<BytesJson> { None }

/// Convert satoshis to BigDecimal amount of coin units
pub fn big_decimal_from_sat(satoshis: i64, decimals: u8) -> BigDecimal {
    BigDecimal::from(satoshis) / BigDecimal::from(10u64.pow(decimals as u32))
}

pub fn big_decimal_from_sat_unsigned(satoshis: u64, decimals: u8) -> BigDecimal {
    BigDecimal::from(satoshis) / BigDecimal::from(10u64.pow(decimals as u32))
}

pub fn address_from_raw_pubkey(
    pub_key: &[u8],
    prefix: u8,
    t_addr_prefix: u8,
    checksum_type: ChecksumType,
    hrp: Option<String>,
    addr_format: UtxoAddressFormat,
) -> Result<Address, String> {
    Ok(Address {
        t_addr_prefix,
        prefix,
        hash: try_s!(Public::from_slice(pub_key)).address_hash().into(),
        checksum_type,
        hrp,
        addr_format,
    })
}

pub fn address_from_pubkey(
    pub_key: &Public,
    prefix: u8,
    t_addr_prefix: u8,
    checksum_type: ChecksumType,
    hrp: Option<String>,
    addr_format: UtxoAddressFormat,
) -> Address {
    Address {
        t_addr_prefix,
        prefix,
        hash: pub_key.address_hash().into(),
        checksum_type,
        hrp,
        addr_format,
    }
}

pub fn addr_format(coin: &dyn AsRef<UtxoCoinFields>) -> &UtxoAddressFormat {
    match coin.as_ref().derivation_method {
        DerivationMethod::Iguana(ref my_address) => &my_address.addr_format,
        DerivationMethod::HDWallet(UtxoHDWallet { ref address_format, .. }) => address_format,
    }
}

pub fn addr_format_for_standard_scripts(coin: &dyn AsRef<UtxoCoinFields>) -> UtxoAddressFormat {
    match &coin.as_ref().conf.default_address_format {
        UtxoAddressFormat::Segwit => UtxoAddressFormat::Standard,
        format @ (UtxoAddressFormat::Standard | UtxoAddressFormat::CashAddress { .. }) => format.clone(),
    }
}

fn check_withdraw_address_supported<T>(coin: &T, addr: &Address) -> Result<(), MmError<UnsupportedAddr>>
where
    T: UtxoCommonOps,
{
    let conf = &coin.as_ref().conf;

    // CRD ch.38 R38.6.2a items 1 and 6: before every other check, a Taproot address is taken only by a coin that
    // opts in.
    if addr.hash.is_witness_v1_program() && !conf.sends_to_taproot() {
        return MmError::err(UnsupportedAddr::TaprootNotEnabled(conf.ticker.clone()));
    }

    match addr.addr_format {
        // Considering that legacy is supported with any configured formats
        // This can be changed depending on the coins implementation
        UtxoAddressFormat::Standard => {
            let is_p2pkh = addr.prefix == conf.pub_addr_prefix && addr.t_addr_prefix == conf.pub_t_addr_prefix;
            let is_p2sh =
                addr.prefix == conf.p2sh_addr_prefix && addr.t_addr_prefix == conf.p2sh_t_addr_prefix && conf.segwit;
            if !is_p2pkh && !is_p2sh {
                MmError::err(UnsupportedAddr::PrefixError(conf.ticker.clone()))
            } else {
                Ok(())
            }
        },
        UtxoAddressFormat::Segwit => {
            if !conf.segwit {
                return MmError::err(UnsupportedAddr::SegwitNotActivated(conf.ticker.clone()));
            }

            if addr.hrp != conf.bech32_hrp {
                MmError::err(UnsupportedAddr::HrpError {
                    ticker: conf.ticker.clone(),
                    hrp: addr.hrp.clone().unwrap_or_default(),
                })
            } else {
                Ok(())
            }
        },
        UtxoAddressFormat::CashAddress { .. } => {
            if addr.addr_format == conf.default_address_format || addr.addr_format == *coin.addr_format() {
                Ok(())
            } else {
                MmError::err(UnsupportedAddr::FormatMismatch {
                    ticker: conf.ticker.clone(),
                    activated_format: coin.addr_format().to_string(),
                    used_format: addr.addr_format.to_string(),
                })
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyDerivationCoin {
        derivation_method: DerivationMethod<String, ()>,
    }

    impl CoinWithDerivationMethod for DummyDerivationCoin {
        type Address = String;
        type HDWallet = ();

        fn derivation_method(&self) -> &DerivationMethod<Self::Address, Self::HDWallet> { &self.derivation_method }
    }

    fn withdraw_req(from: Option<WithdrawFrom>) -> WithdrawRequest {
        WithdrawRequest::new("DOC".to_owned(), from, "receiver".to_owned(), 1.into(), false, None)
    }

    #[test]
    fn utxo_min_trading_vol_dynamic_is_dust_based() {
        let min_sat = utxo_min_trading_vol_sat(1000, &TxFee::Dynamic(EstimateFeeMethod::Standard));
        assert_eq!(min_sat, 10_000);
        // T60.1: dynamic fee, dust 5,460 gives 0.000546 at eight decimals.
        let min_sat = utxo_min_trading_vol_sat(5460, &TxFee::Dynamic(EstimateFeeMethod::Standard));
        assert_eq!(min_sat, 54_600);
    }

    #[test]
    fn utxo_min_trading_vol_fixed_uses_max_of_dust_and_fee_based() {
        // fee_per_kb=1000 -> floor(1000*496/1000)=496, then *10=4960 < dust-based 10000
        let min_sat = utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(1000));
        assert_eq!(min_sat, 10_000);

        // fee_per_kb=5000 -> floor(5000*496/1000)=2480, then *10=24800 > dust-based 10000
        let min_sat = utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(5000));
        assert_eq!(min_sat, 24_800);
    }

    #[test]
    fn utxo_min_trading_vol_fee_term_is_truncated() {
        // T60.1 synthetic: txfee 30,001 -> floor(14,880.496) = 14,880, V = 148,800 (0.001488), not 148,810.
        assert_eq!(utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(30_001)), 148_800);
        // txfee 1,001 -> floor(496.496) = 496; dust 1,000 dominates: V = 10,000 (0.0001).
        assert_eq!(utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(1_001)), 10_000);
        // Worked coins (T60.1).
        assert_eq!(utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(1000)), 10_000); // KMD
        assert_eq!(utxo_min_trading_vol_sat(5460, &TxFee::FixedPerKb(1000)), 54_600); // LTC
        assert_eq!(
            utxo_min_trading_vol_sat(1_000_000, &TxFee::FixedPerKb(1_000_000)),
            10_000_000
        ); // DOGE
        assert_eq!(utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(1_000_000)), 4_960_000); // RVN
        assert_eq!(utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(100_000)), 496_000); // ZEC
        assert_eq!(utxo_min_trading_vol_sat(1000, &TxFee::FixedPerKb(70_000)), 347_200); // ZEC 70k
        assert_eq!(utxo_min_trading_vol_sat(72_800, &TxFee::FixedPerKb(400_000)), 1_984_000); // QTUM
        assert_eq!(
            utxo_min_trading_vol_sat(1000, &TxFee::Dynamic(EstimateFeeMethod::Standard)),
            10_000
        ); // BTC
           // No overflow.
        assert_eq!(utxo_min_trading_vol_sat(0, &TxFee::FixedPerKb(u64::MAX)), u64::MAX);
        // whole-kilobyte policy: F = r (CRD ch.38 R38.6.6e)
        assert_eq!(
            utxo_min_trading_vol_sat(100_000_000, &TxFee::FixedPerStartedKb(100_000_000)),
            1_000_000_000
        ); // DINGO
        assert_eq!(
            utxo_min_trading_vol_sat(1000, &TxFee::FixedPerStartedKb(300_000)),
            3_000_000
        );
        assert_eq!(
            utxo_min_trading_vol_sat(0, &TxFee::FixedPerStartedKb(u64::MAX)),
            u64::MAX
        );
    }

    #[test]
    fn task_withdraw_hd_wallet_allows_omitted_sender() {
        // An omitted `from` is accepted at the validation gate; the sender is resolved to the
        // coin's activated address later by `get_withdraw_hd_sender`.
        let coin = DummyDerivationCoin {
            derivation_method: DerivationMethod::HDWallet(()),
        };

        validate_task_withdraw_sender(&coin, &withdraw_req(None)).unwrap();
    }

    #[test]
    fn task_withdraw_hd_wallet_accepts_explicit_address_id_sender() {
        let coin = DummyDerivationCoin {
            derivation_method: DerivationMethod::HDWallet(()),
        };
        let from = WithdrawFrom::AddressId(HDAddressId {
            account_id: 0,
            chain: Bip44Chain::External,
            address_id: 0,
        });

        validate_task_withdraw_sender(&coin, &withdraw_req(Some(from))).unwrap();
    }

    #[test]
    fn task_withdraw_iguana_does_not_require_sender() {
        let coin = DummyDerivationCoin {
            derivation_method: DerivationMethod::Iguana("sender".to_owned()),
        };

        validate_task_withdraw_sender(&coin, &withdraw_req(None)).unwrap();
    }
}
