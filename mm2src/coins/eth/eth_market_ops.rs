//! MarketCoinOps trait implementation for EthCoin.

use super::*;
use crate::eth::tron::balance::trx_balance_sun;
use crate::eth::tron::broadcast::broadcast_raw_tx;
use crate::eth::tron::{TronAddress, TRX_DECIMALS};
use crate::one_smallest_unit;

#[cfg_attr(test, mockable)]
impl MarketCoinOps for EthCoin {
    fn ticker(&self) -> &str { &self.ticker[..] }

    fn my_address(&self) -> Result<String, String> {
        match &self.coin_type {
            // TRON displays its address as Base58Check of the 21-byte wire form (CRD ch.21 §21.5).
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                Ok(TronAddress::from_evm_address(self.my_address).to_base58())
            },
            EthCoinType::Eth | EthCoinType::Erc20 { .. } => Ok(checksum_address(&format!("{:#02x}", self.my_address))),
        }
    }

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>> { Ok(self.display_public_key()) }

    /// Hash message for signature using Ethereum's message signing format.
    /// keccak256(PREFIX_LENGTH + PREFIX + MESSAGE_LENGTH + MESSAGE)
    fn sign_message_hash(&self, message: &str) -> Option<[u8; 32]> {
        let message_prefix = self.sign_message_prefix.as_ref()?;
        let mut stream = Stream::new();
        let prefix_len = CompactInteger::from(message_prefix.len());
        prefix_len.serialize(&mut stream);
        stream.append_slice(message_prefix.as_bytes());
        stream.append_slice(message.len().to_string().as_bytes());
        stream.append_slice(message.as_bytes());
        Some(keccak256(&stream.out()).take())
    }

    fn sign_message(&self, message: &str) -> SignatureResult<String> {
        let message_hash = self.sign_message_hash(message).ok_or(SignatureError::PrefixNotFound)?;
        let privkey = self.signer.local_secret().ok_or_else(|| {
            SignatureError::InvalidRequest(
                "message signing is not available for a key-less signing policy (e.g. MetaMask)".to_string(),
            )
        })?;
        let signature = sign(privkey, &H256::from(message_hash))?;
        Ok(format!("0x{}", signature))
    }

    fn verify_message(&self, signature: &str, message: &str, address: &str) -> VerificationResult<bool> {
        let message_hash = self
            .sign_message_hash(message)
            .ok_or(VerificationError::PrefixNotFound)?;
        let address = self
            .evm_address_from_str(address)
            .map_err(VerificationError::AddressDecodingError)?;
        let signature = Signature::from_str(signature.strip_prefix("0x").unwrap_or(signature))?;
        let is_verified = verify_address(&address, &signature, &H256::from(message_hash))?;
        Ok(is_verified)
    }

    fn my_balance(&self) -> BalanceFut<CoinBalance> {
        let decimals = self.decimals;
        let fut = self
            .my_balance()
            .and_then(move |result| Ok(u256_to_big_decimal(result, decimals).mm_err(Into::into)?))
            .map(|spendable| CoinBalance {
                spendable,
                unspendable: BigDecimal::from(0),
            });
        Box::new(fut)
    }

    fn base_coin_balance(&self) -> BalanceFut<BigDecimal> {
        // A TRON coin (TRX, or the platform of a TRC20) reads its TRX balance from the TRON node API, at 6
        // decimals (CRD ch.21 R-WP1).
        if let Some(api) = self.tron_api.clone() {
            let owner = TronAddress::from_evm_address(self.my_address);
            let fut = async move {
                let sun = trx_balance_sun(&api, &owner).await.map_to_mm(BalanceError::from)?;
                let balance = u256_to_big_decimal(sun, TRX_DECIMALS).mm_err(BalanceError::from)?;
                Ok::<_, MmError<BalanceError>>(balance)
            };
            return Box::new(fut.boxed().compat());
        }
        Box::new(
            self.eth_balance()
                .and_then(move |result| Ok(u256_to_big_decimal(result, 18).mm_err(Into::into)?)),
        )
    }

    fn my_balance_by_mode(&self, mode: ReadMode) -> BalanceFut<CoinBalance> {
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 1: a fresh read is the plain read.
        if mode == ReadMode::Fresh {
            return MarketCoinOps::my_balance(self);
        }
        let coin = self.clone();
        let fut = async move {
            let units = coin.balance_units_by_mode(mode).await?;
            let spendable = u256_to_big_decimal(units, coin.decimals).mm_err(BalanceError::from)?;
            Ok(CoinBalance {
                spendable,
                unspendable: BigDecimal::from(0),
            })
        };
        Box::new(fut.boxed().compat())
    }

    fn my_spendable_balance_by_mode(&self, mode: ReadMode) -> BalanceFut<BigDecimal> {
        Box::new(
            self.my_balance_by_mode(mode)
                .map(|CoinBalance { spendable, .. }| spendable),
        )
    }

    fn base_coin_balance_by_mode(&self, mode: ReadMode) -> BalanceFut<BigDecimal> {
        // The TRON family keeps no cached read; a fresh read is the plain read (item 1).
        if mode == ReadMode::Fresh || self.is_tron_family() {
            return MarketCoinOps::base_coin_balance(self);
        }
        let coin = self.clone();
        let fut = async move {
            let wei = coin.platform_balance_units_by_mode(mode).await?;
            Ok(u256_to_big_decimal(wei, 18).mm_err(BalanceError::from)?)
        };
        Box::new(fut.boxed().compat())
    }

    fn platform_ticker(&self) -> &str {
        match &self.coin_type {
            EthCoinType::Eth => self.ticker(),
            EthCoinType::Erc20 { platform, .. } => platform,
            // TRX is its own platform; TRC20 references its parent TRX coin.
            EthCoinType::Tron => self.ticker(),
            EthCoinType::Trc20 { platform, .. } => platform,
        }
    }

    fn send_raw_tx(&self, mut tx: &str) -> Box<dyn Future<Item = String, Error = String> + Send> {
        // LP-17: alloy `Provider::send_raw_transaction` replaces
        // `web3.eth().send_raw_transaction(...)`. Both ultimately drive
        // `eth_sendRawTransaction`; the wire-level RPC method is
        // unchanged. Output format `format!("{:02x}", h)` (no `0x`
        // prefix) is preserved bit-for-bit so existing callers /
        // persisted swap state are not affected.
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        if tx.starts_with("0x") {
            tx = &tx[2..];
        }
        let bytes = try_fus!(hex::decode(tx));
        if matches!(self.coin_type, EthCoinType::Tron | EthCoinType::Trc20 { .. }) {
            // TRON has its own node API: the signed protobuf transaction goes to `/wallet/broadcasthex`.
            return Box::new(broadcast_raw_tx(self.tron_api.clone(), bytes).boxed().compat());
        }
        let selfi = self.clone();
        let fut = async move {
            let provider = selfi.alloy_provider();
            let sent = assert_send_future(provider.send_raw_transaction(&bytes)).await;
            // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: a raw transaction sent by request drops the
            // cached reads of the platform after the attempt, whatever its outcome.
            selfi.drop_cached_reads();
            let pending = sent.map_err(|e| selfi.broadcast_error_text(e.to_string()))?;
            let hash = *pending.tx_hash();
            // CRD ch.35, status note of 2026-12-14 after T35.41, item 2: an accepted transaction of the coin's own
            // address, or of an address whose nonce this node has read, is recorded as an accepted broadcast of its
            // sender; the answer does not depend on it.
            selfi.record_accepted_raw_tx(&bytes);
            Ok(format!("{:02x}", hash))
        };
        Box::new(fut.boxed().compat())
    }

    fn send_raw_tx_bytes(&self, tx: &[u8]) -> Box<dyn Future<Item = String, Error = String> + Send> {
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let bytes = tx.to_vec();
        if matches!(self.coin_type, EthCoinType::Tron | EthCoinType::Trc20 { .. }) {
            // TRON has its own node API: the signed protobuf transaction goes to `/wallet/broadcasthex`.
            return Box::new(broadcast_raw_tx(self.tron_api.clone(), bytes).boxed().compat());
        }
        let selfi = self.clone();
        let fut = async move {
            let provider = selfi.alloy_provider();
            let sent = assert_send_future(provider.send_raw_transaction(&bytes)).await;
            // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: a raw transaction sent by request drops the
            // cached reads of the platform after the attempt, whatever its outcome.
            selfi.drop_cached_reads();
            let pending = sent.map_err(|e| selfi.broadcast_error_text(e.to_string()))?;
            let hash = *pending.tx_hash();
            // CRD ch.35, status note of 2026-12-14 after T35.41, item 2: an accepted transaction of the coin's own
            // address, or of an address whose nonce this node has read, is recorded as an accepted broadcast of its
            // sender; the answer does not depend on it.
            selfi.record_accepted_raw_tx(&bytes);
            Ok(format!("{:02x}", hash))
        };
        Box::new(fut.boxed().compat())
    }

    fn wait_for_confirmations(
        &self,
        tx: &[u8],
        confirmations: u64,
        _requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        if self.is_tron_family() {
            let (coin, tx) = (self.clone(), tx.to_vec());
            return Box::new(
                async move {
                    crate::eth::tron::swap::watch::wait_for_confirmations(
                        &coin,
                        &tx,
                        confirmations,
                        wait_until,
                        check_every,
                    )
                    .await
                    .map_err(|e| e.to_string())
                }
                .boxed()
                .compat(),
            );
        }
        let ctx = try_fus!(MmArc::from_weak(&self.ctx).ok_or("No context"));
        let mut status = ctx.log.status_handle();
        status.status(&[&self.ticker], "Waiting for confirmations…");
        status.deadline(wait_until * 1000);

        let unsigned: UnverifiedTransaction = try_fus!(rlp::decode(tx));
        let tx = try_fus!(SignedEthTx::new(unsigned));

        let required_confirms = U256::from(confirmations);
        let selfi = self.clone();
        // CRD ch.51 R100: under an adopted policy the confirmations are shown by two nodes (or the trusted node), each
        // read at its own latest block.
        if let Some(policy) = self.agreed_swap_reads() {
            let fut = async move {
                let result = selfi
                    .wait_for_agreed_confirmations(&policy, &tx, confirmations, wait_until, check_every as f64)
                    .await;
                match &result {
                    Ok(()) => status.append(" Confirmed."),
                    Err(e) if crate::swap_evidence::is_mined_and_failed(e) => status.append(" Failed."),
                    Err(e) => status.append(agreed_wait_end_status(e)),
                }
                result
            };
            return Box::new(fut.boxed().compat());
        }
        let fut = async move {
            // LP-17: alloy `Provider::get_transaction_receipt` /
            // `get_block_number` replace `web3.eth().transaction_receipt`
            // / `web3.eth().block_number`. Wire-level RPC methods
            // (`eth_getTransactionReceipt`, `eth_blockNumber`) are
            // unchanged. alloy's `ReceiptEnvelope::status()` returns
            // `bool` (true == 1) which directly replaces the legacy
            // `Some(1.into())` comparison.
            use crate::eth::alloy_compat::assert_send_future;
            use alloy::providers::Provider;

            let provider = selfi.alloy_provider();
            // Whether the last read of the wait failed, so that a timeout is not taken for "not confirmed".
            let mut last_read_failed = false;
            loop {
                if status.ms2deadline().unwrap() < 0 {
                    status.append(" Timed out.");
                    return ERR!(
                        "Waited too long until {} for transaction {:?} confirmation {}",
                        wait_until,
                        tx,
                        crate::swap_evidence::read_failed_suffix(last_read_failed)
                    );
                }

                let web3_receipt = match assert_send_future(
                    provider.get_transaction_receipt(alloy::primitives::B256::from_slice(&tx.hash().0)),
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        last_read_failed = true;
                        log!("Error " [e] " getting the " (selfi.ticker()) " transaction " [tx.tx_hash()] ", retrying in 15 seconds");
                        Timer::sleep(check_every as f64).await;
                        continue;
                    },
                };
                last_read_failed = false;
                if let Some(receipt) = web3_receipt {
                    if !receipt.inner.status() {
                        status.append(" Failed.");
                        // The marker tells a swap step that the transaction is mined and failed, apart from one
                        // that is not confirmed yet.
                        return ERR!(
                            "{} ({} receipt status failed)",
                            crate::swap_evidence::mined_and_failed(&format!("{:02x}", tx.tx_hash())),
                            selfi.ticker()
                        );
                    }

                    if let Some(confirmed_at) = receipt.block_number {
                        let confirmed_at = U256::from(confirmed_at);
                        let current_block = match assert_send_future(provider.get_block_number()).await {
                            Ok(b) => U256::from(b),
                            Err(e) => {
                                last_read_failed = true;
                                log!("Error " [e] " getting the " (selfi.ticker()) " block number retrying in 15 seconds");
                                Timer::sleep(check_every as f64).await;
                                continue;
                            },
                        };
                        // checking if the current block is above the confirmed_at block prediction for pos chain to prevent overflow
                        if current_block >= confirmed_at && current_block - confirmed_at + 1 >= required_confirms {
                            status.append(" Confirmed.");
                            return Ok(());
                        }
                    }
                }
                Timer::sleep(check_every as f64).await;
            }
        };
        Box::new(fut.boxed().compat())
    }

    fn wait_for_tx_spend(
        &self,
        tx_bytes: &[u8],
        wait_until: u64,
        from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        if self.is_tron_family() {
            let (coin, payment_tx, swap_contract) = (self.clone(), tx_bytes.to_vec(), swap_contract_address.clone());
            return Box::new(
                async move {
                    crate::eth::tron::swap::watch::wait_for_spend(&coin, &payment_tx, wait_until, &swap_contract)
                        .await
                        .map(TransactionEnum::from)
                        .map_err(|e| TransactionErr::Plain(e.to_string()))
                }
                .boxed()
                .compat(),
            );
        }
        let func_name = match self.coin_type {
            EthCoinType::Eth => "ethPayment",
            EthCoinType::Erc20 { .. } => "erc20Payment",
            // A TRON coin's spend watch is `tron::swap::watch::wait_for_spend`, taken above.
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                return Box::new(futures01::future::err(TransactionErr::Plain(
                    "TRON V1 swap spend watchers are not supported".to_string(),
                )));
            },
        };

        let unverified: UnverifiedTransaction = try_tx_fus!(rlp::decode(tx_bytes));
        let tx = try_tx_fus!(SignedEthTx::new(unverified));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        let payment_func = try_tx_fus!(SWAP_CONTRACT.function(func_name));
        let decoded = try_tx_fus!(payment_func.decode_input(&tx.data[4..]));
        let id = match &decoded[0] {
            Token::FixedBytes(bytes) => bytes.clone(),
            _ => panic!(),
        };
        let selfi = self.clone();

        // CRD ch.17 R17.8.1 -- R17.8.3: bounded log windows from a cursor, and the deadline is checked on every
        // poll, also after a failed query.
        let fut = async move {
            selfi
                .wait_for_payment_spend(
                    &tx,
                    &id,
                    swap_contract_address,
                    wait_until,
                    from_block,
                    SPEND_WAIT_POLL_S,
                )
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn tx_enum_from_bytes(&self, bytes: &[u8]) -> Result<TransactionEnum, String> {
        // A TRON coin's transaction is the signed protobuf transaction, not RLP (CRD ch.21 §21.6, §21.11C).
        if self.is_tron_family() {
            return Ok(try_s!(crate::eth::tron::swap::TronSwapTx::from_bytes(bytes)).into());
        }
        Ok(try_s!(signed_eth_tx_from_bytes(bytes)).into())
    }

    fn current_block(&self) -> Box<dyn Future<Item = u64, Error = String> + Send> {
        // A TRON coin asks the head block of the TRON node API (`getnowblock`), not an EVM node (CRD ch.21
        // R21.10B.5).
        if let Some(api) = self.tron_api.clone() {
            let fut = async move {
                api.get_now_block()
                    .await
                    .map(|block| block.block_header.raw_data.number)
                    .map_err(|e| e.to_string())
            };
            return Box::new(fut.boxed().compat());
        }
        // LP-17: alloy `Provider::get_block_number` returns `u64`
        // directly (no `U256 -> u64` conversion needed). Underlying
        // wire RPC method `eth_blockNumber` is unchanged.
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let selfi = self.clone();
        let fut = async move {
            let provider = selfi.alloy_provider();
            assert_send_future(provider.get_block_number())
                .await
                .map_err(|e| ERRL!("{}", e))
        };
        Box::new(fut.boxed().compat())
    }

    fn display_priv_key(&self) -> Result<String, String> {
        match self.signer.local_secret() {
            Some(secret) => Ok(format!("{:#02x}", secret)),
            None => Err("Private key export is unsupported under the MetaMask signing policy".to_string()),
        }
    }

    fn min_tx_amount(&self) -> BigDecimal { BigDecimal::from(0) }

    fn min_trading_vol(&self) -> MmNumber { one_smallest_unit(self.decimals) }

    fn sign_raw_tx(&self, args: &SignRawTransactionRequest) -> RawTransactionFut {
        let coin = self.clone();
        let args = args.clone();
        Box::new(sign_raw_eth_tx_impl(coin, args).boxed().compat())
    }
}

/// The status text that ends a confirmation wait under the agreed-reads policy with an error that is neither a
/// confirmation nor a mined-and-failed transaction: an undetermined read is not a timeout.
fn agreed_wait_end_status(err: &str) -> &'static str {
    if crate::swap_evidence::is_undetermined(err) {
        " Undetermined."
    } else {
        " Timed out."
    }
}

#[cfg(test)]
mod agreed_wait_status_tests {
    use super::agreed_wait_end_status;

    #[test]
    fn undetermined_read_is_not_reported_as_timed_out() {
        let undetermined = crate::swap_evidence::undetermined("the nodes do not agree", &[]);
        assert_eq!(agreed_wait_end_status(&undetermined), " Undetermined.");
        // The marker is found behind the position prefix that `ERR!` adds.
        assert_eq!(
            agreed_wait_end_status(&format!("file.rs:1] {undetermined}")),
            " Undetermined."
        );
    }

    #[test]
    fn determined_timeout_is_reported_as_timed_out() {
        assert_eq!(agreed_wait_end_status("Waited too long"), " Timed out.");
    }
}
