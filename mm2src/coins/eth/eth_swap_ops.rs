//! SwapOps and WatcherOps trait implementations for EthCoin.

use super::eth_swap_evidence::{KeptSend, KeptTransactionRead, OwnPaymentState};
use super::*;
use crate::eth::tron::swap::send as tron_send;
use crate::eth::tron::TronAddress;
use crate::utxo::utxo_common::capped_refund_wait;
use crate::{wall_clock_refund_eligibility, CanRefundHtlc, ClaimGasStep, LegacyClaimant};

/// The V1 payment of a TRX or TRC20 coin to the swap contract selected for the swap (CRD ch.21 §21.11C, ch.51
/// R98). The swap id and the contract's hash argument are made from the 32-byte secret hash as it is: this path
/// never reaches the derivation of the EVM contract's 20-byte value (ch.51 R72A).
fn tron_payment(
    coin: &EthCoin,
    time_lock: u32,
    secret_hash: &[u8],
    amount: BigDecimal,
    receiver: Address,
    swap_contract: Address,
) -> TransactionFut {
    let (coin, secret_hash) = (coin.clone(), secret_hash.to_vec());
    let receiver = TronAddress::from_evm_address(receiver);
    let contract = TronAddress::from_evm_address(swap_contract);
    let fut = async move {
        tron_send::send_payment(&coin, &contract, &receiver, &secret_hash, time_lock, &amount)
            .await
            .map(TransactionEnum::from)
            .map_err(TransactionErr::from)
    };
    Box::new(fut.boxed().compat())
}

/// Whether the V1 payment of a TRX or TRC20 coin was sent (CRD ch.21 §21.11C R21.11C.13). `terms` are the
/// receiver and the amount of the payment, when the caller knows them: the stored payment hash is then compared
/// with the one of these terms.
fn tron_payment_sent(
    coin: &EthCoin,
    time_lock: u32,
    secret_hash: &[u8],
    swap_contract_address: &Option<BytesJson>,
    terms: Option<(Address, BigDecimal)>,
) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
    let contract = TronAddress::from_evm_address(try_fus!(swap_contract_address.try_to_address()));
    let (coin, secret_hash) = (coin.clone(), secret_hash.to_vec());
    let terms = terms.map(|(receiver, amount)| (TronAddress::from_evm_address(receiver), amount));
    let fut = async move {
        let terms = terms.as_ref().map(|(receiver, amount)| (receiver, amount));
        let sent = try_s!(tron_send::my_payment_sent(&coin, &contract, time_lock, &secret_hash, terms).await);
        Ok(sent.map(TransactionEnum::from))
    };
    Box::new(fut.boxed().compat())
}

/// The recipient and the amount, in the smallest unit of `coin`, of the transfer that pays the taker fee of an EVM
/// coin. Only the fee portion is sent on-chain; the burn portion, if any, is implicit and is not sent as a separate
/// transfer.
fn evm_fee_transfer(coin: &EthCoin, dex_fee: &DexFee, fee_addr: &[u8]) -> Result<(Address, U256), String> {
    let address = try_s!(addr_from_raw_pubkey(fee_addr));
    let amount = try_s!(wei_from_big_decimal(&dex_fee.fee_amount().to_decimal(), coin.decimals));
    Ok((address, amount))
}

#[async_trait]
impl SwapOps for EthCoin {
    fn send_taker_fee(&self, dex_fee: &DexFee, fee_addr: &[u8], _uuid: &[u8]) -> TransactionFut {
        // A TRON coin sends a TRX `TransferContract` or a TRC20 `transfer` of the fee, and nothing for a burn
        // share (CRD ch.21 D21.B9, §21.11C).
        if self.is_tron_family() {
            let address = try_tx_fus!(addr_from_raw_pubkey(fee_addr));
            let (coin, dex_fee) = (self.clone(), dex_fee.clone());
            let fee_address = TronAddress::from_evm_address(address);
            let fut = async move {
                tron_send::send_dex_fee(&coin, &fee_address, &dex_fee)
                    .await
                    .map(TransactionEnum::from)
                    .map_err(TransactionErr::from)
            };
            return Box::new(fut.boxed().compat());
        }
        let (address, amount) = try_tx_fus!(evm_fee_transfer(self, dex_fee, fee_addr));
        Box::new(self.send_to_address(address, amount).map(TransactionEnum::from))
    }

    /// The fee of [`SwapOps::send_taker_fee`], saved under the nonce lock before a node is asked to broadcast it
    /// ([`EthCoin::send_to_address_saved_first`]). A coin of the TRON family does not support it.
    async fn send_taker_fee_saved_first(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
        _uuid: &[u8],
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        if self.is_tron_family() {
            return None;
        }
        let (address, amount) = match evm_fee_transfer(self, dex_fee, fee_addr) {
            Ok(transfer) => transfer,
            Err(e) => return Some(Err(TransactionErr::Plain(ERRL!("{}", e)))),
        };
        let sending = self.send_to_address_saved_first(address, amount, Some(save));
        Some(sending.compat().await.map(TransactionEnum::from))
    }

    /// The read of the saved transaction comes first, and it is broadcast only when its nonce is free
    /// ([`EthCoin::broadcast_saved_fee`]). A coin of the TRON family does not support it.
    async fn broadcast_saved_taker_fee(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        use crate::eth::alloy_compat::assert_send_future;

        if self.is_tron_family() {
            return None;
        }
        Some(assert_send_future(self.broadcast_saved_fee(tx_bytes)).await)
    }

    fn send_maker_payment(
        &self,
        time_lock: u32,
        _maker_pub: &[u8],
        taker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let taker_addr = try_tx_fus!(addr_from_raw_pubkey(taker_pub));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());
        if self.is_tron_family() {
            return tron_payment(self, time_lock, secret_hash, amount, taker_addr, swap_contract_address);
        }

        Box::new(
            self.send_hash_time_locked_payment(
                self.etomic_swap_id(time_lock, secret_hash),
                try_tx_fus!(wei_from_big_decimal(&amount, self.decimals)),
                time_lock,
                secret_hash,
                taker_addr,
                swap_contract_address,
            )
            .map(TransactionEnum::from),
        )
    }

    fn send_taker_payment(
        &self,
        time_lock: u32,
        _taker_pub: &[u8],
        maker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let maker_addr = try_tx_fus!(addr_from_raw_pubkey(maker_pub));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());
        if self.is_tron_family() {
            return tron_payment(self, time_lock, secret_hash, amount, maker_addr, swap_contract_address);
        }

        Box::new(
            self.send_hash_time_locked_payment(
                self.etomic_swap_id(time_lock, secret_hash),
                try_tx_fus!(wei_from_big_decimal(&amount, self.decimals)),
                time_lock,
                secret_hash,
                maker_addr,
                swap_contract_address,
            )
            .map(TransactionEnum::from),
        )
    }

    fn send_maker_spends_taker_payment(
        &self,
        taker_payment_tx: &[u8],
        _time_lock: u32,
        _taker_pub: &[u8],
        secret: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        if self.is_tron_family() {
            return tron_spend(
                self,
                taker_payment_tx,
                secret,
                swap_contract_address,
                tron_watch::ClaimKind::RevealsSecret,
            );
        }
        let tx: UnverifiedTransaction = try_tx_fus!(rlp::decode(taker_payment_tx));
        let signed = try_tx_fus!(SignedEthTx::new(tx));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address(), signed);

        Box::new(
            self.spend_hash_time_locked_payment(signed, swap_contract_address, secret)
                .map(TransactionEnum::from),
        )
    }

    fn send_taker_spends_maker_payment(
        &self,
        maker_payment_tx: &[u8],
        _time_lock: u32,
        _maker_pub: &[u8],
        secret: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        if self.is_tron_family() {
            return tron_spend(
                self,
                maker_payment_tx,
                secret,
                swap_contract_address,
                tron_watch::ClaimKind::SecretPublic,
            );
        }
        let tx: UnverifiedTransaction = try_tx_fus!(rlp::decode(maker_payment_tx));
        let signed = try_tx_fus!(SignedEthTx::new(tx));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());
        Box::new(
            self.spend_hash_time_locked_payment(signed, swap_contract_address, secret)
                .map(TransactionEnum::from),
        )
    }

    /// CRD ch.51 §51.6L R130 item 10: the claim of the legacy contract with its `gas_limit` claim limit raised by
    /// `step`. A TRON coin's claim is sent by its own path, which carries no such limit, and is sent as usual.
    fn send_legacy_claim_at_gas_step(
        &self,
        claimant: LegacyClaimant,
        payment_tx: &[u8],
        time_lock: u32,
        other_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
        step: ClaimGasStep,
    ) -> TransactionFut {
        if self.is_tron_family() {
            return match claimant {
                LegacyClaimant::Maker => self.send_maker_spends_taker_payment(
                    payment_tx,
                    time_lock,
                    other_pub,
                    secret,
                    htlc_privkey,
                    swap_contract_address,
                ),
                LegacyClaimant::Taker => self.send_taker_spends_maker_payment(
                    payment_tx,
                    time_lock,
                    other_pub,
                    secret,
                    htlc_privkey,
                    swap_contract_address,
                ),
            };
        }
        let tx: UnverifiedTransaction = try_tx_fus!(rlp::decode(payment_tx));
        let signed = try_tx_fus!(SignedEthTx::new(tx));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());
        Box::new(
            self.spend_hash_time_locked_payment_at_gas_step(signed, swap_contract_address, secret, Some(step))
                .map(TransactionEnum::from),
        )
    }

    fn legacy_claim_gas_limit(&self, step: ClaimGasStep) -> Option<u64> {
        match self.coin_type {
            EthCoinType::Eth => Some(step.limit(self.gas_limit.eth_receiver_spend)),
            EthCoinType::Erc20 { .. } => Some(step.limit(self.gas_limit.erc20_receiver_spend)),
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => None,
        }
    }

    /// An EVM platform coin, and a token whose `claim_fee_raise_cap` is absent or not 0; never TRX or a TRC20 token
    /// (plan `legacy-claim-finality-and-fee-raise`, part 3).
    fn raises_pending_claim_fee(&self) -> bool { self.replaces_pending_claim() }

    /// The replacement of a pending legacy claim ([`EthCoin::replace_pending_claim`]).
    async fn replace_pending_legacy_claim(&self, claim: crate::PendingClaimReplacement<'_>) -> crate::ClaimReplacement {
        use crate::eth::alloy_compat::assert_send_future;

        assert_send_future(self.replace_pending_claim(claim)).await
    }

    fn send_taker_refunds_payment(
        &self,
        taker_payment_tx: &[u8],
        _time_lock: u32,
        _maker_pub: &[u8],
        secret_hash: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        if self.is_tron_family() {
            return tron_refund(self, taker_payment_tx, secret_hash, swap_contract_address);
        }
        let tx: UnverifiedTransaction = try_tx_fus!(rlp::decode(taker_payment_tx));
        let signed = try_tx_fus!(SignedEthTx::new(tx));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        Box::new(
            self.refund_hash_time_locked_payment(swap_contract_address, signed)
                .map(TransactionEnum::from),
        )
    }

    fn send_maker_refunds_payment(
        &self,
        maker_payment_tx: &[u8],
        _time_lock: u32,
        _taker_pub: &[u8],
        secret_hash: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        if self.is_tron_family() {
            return tron_refund(self, maker_payment_tx, secret_hash, swap_contract_address);
        }
        let tx: UnverifiedTransaction = try_tx_fus!(rlp::decode(maker_payment_tx));
        let signed = try_tx_fus!(SignedEthTx::new(tx));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        Box::new(
            self.refund_hash_time_locked_payment(swap_contract_address, signed)
                .map(TransactionEnum::from),
        )
    }

    fn validate_fee(&self, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
        if self.is_tron_family() {
            return tron_validate_fee(self, args);
        }
        // LP-17: replaces `selfi.web3.eth().transaction(TransactionId::Hash(tx.hash))` with
        // alloy's native `Provider::get_transaction_by_hash`. Wire-level
        // RPC method (`eth_getTransactionByHash`) is unchanged. The
        // alloy `Transaction` carries the typed-envelope inner; field
        // accesses are routed through the `alloy::consensus::Transaction`
        // trait (gas_price/value/input/to/etc.) plus the wrapper's own
        // `block_number` / `inner.signer()`.
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::consensus::Transaction as _;
        use alloy::providers::Provider;

        let selfi = self.clone();
        let tx = match args.fee_tx {
            TransactionEnum::SignedEthTx(t) => t.clone(),
            _ => {
                return Box::new(futures01::future::err(ERRL!(
                    "The fee transaction is not an EVM transaction"
                )))
            },
        };
        let sender_addr = try_fus!(addr_from_raw_pubkey(args.expected_sender));
        let fee_addr = try_fus!(addr_from_raw_pubkey(args.fee_addr));
        // For EVM, only fee_amount is sent on-chain (burn portion is implicit)
        let amount = args.dex_fee.fee_amount().to_decimal();
        let min_block_number = args.min_block_number;

        let fut = async move {
            let expected_value = try_s!(wei_from_big_decimal(&amount, selfi.decimals));
            let provider = selfi.alloy_provider();
            let tx_hash_alloy = alloy::primitives::B256::from_slice(&tx.hash.0);
            let tx_from_rpc = try_s!(assert_send_future(provider.get_transaction_by_hash(tx_hash_alloy)).await);
            let tx_from_rpc = match tx_from_rpc {
                Some(t) => t,
                None => return ERR!("Didn't find provided tx {:?} on ETH node", tx),
            };

            // Re-derive the legacy `ethereum_types::Address` shape that the
            // rest of this function still uses. alloy's `Address` is
            // bit-for-bit identical (20-byte H160).
            let from_addr = Address::from_slice(tx_from_rpc.inner.signer().as_slice());
            if from_addr != sender_addr {
                return ERR!(
                    "Fee tx {:?} was sent from wrong address, expected {:?}",
                    tx_from_rpc,
                    sender_addr
                );
            }

            if let Some(block_number) = tx_from_rpc.block_number {
                if block_number <= min_block_number {
                    return ERR!(
                        "Fee tx {:?} confirmed before min_block {}",
                        tx_from_rpc,
                        min_block_number,
                    );
                }
            }

            let envelope = tx_from_rpc.inner.inner();
            let to_addr = envelope.to().map(|a| Address::from_slice(a.as_slice()));
            let tx_value = {
                let bytes: [u8; 32] = envelope.value().to_be_bytes();
                U256::from_big_endian(&bytes)
            };
            let tx_input: Vec<u8> = envelope.input().to_vec();

            match &selfi.coin_type {
                EthCoinType::Eth => {
                    if to_addr != Some(fee_addr) {
                        return ERR!(
                            "Fee tx {:?} was sent to wrong address, expected {:?}",
                            tx_from_rpc,
                            fee_addr
                        );
                    }

                    if tx_value < expected_value {
                        return ERR!(
                            "Fee tx {:?} value is less than expected {:?}",
                            tx_from_rpc,
                            expected_value
                        );
                    }
                },
                EthCoinType::Erc20 {
                    platform: _,
                    token_addr,
                } => {
                    if to_addr != Some(*token_addr) {
                        return ERR!(
                            "ERC20 Fee tx {:?} called wrong smart contract, expected {:?}",
                            tx_from_rpc,
                            token_addr
                        );
                    }

                    let function = try_s!(ERC20_CONTRACT.function("transfer"));
                    let decoded_input = try_s!(function.decode_input(&tx_input[4..]));

                    if decoded_input[0] != Token::Address(fee_addr) {
                        return ERR!(
                            "ERC20 Fee tx was sent to wrong address {:?}, expected {:?}",
                            decoded_input[0],
                            fee_addr
                        );
                    }

                    match decoded_input[1] {
                        Token::Uint(value) => {
                            if value < expected_value {
                                return ERR!("ERC20 Fee tx value {} is less than expected {}", value, expected_value);
                            }
                        },
                        _ => return ERR!("Should have got uint token but got {:?}", decoded_input[1]),
                    }
                },
                // V1 ETH/ERC20 fee validation; TRON uses a separate fee validator. `validate_fee` hands a TRON coin
                // to `tron_validate_fee` before this match, so a TRON swap does not reach this arm; it refuses
                // instead of panicking.
                EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                    return ERR!("a TRON dex fee is validated by tron::swap::watch before this point");
                },
            }

            Ok(())
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_maker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        if self.is_tron_family() {
            let sender_pub = input.maker_pub.clone();
            return tron_validate_payment(self, input, sender_pub);
        }
        let swap_contract_address = try_fus!(input.swap_contract_address.try_to_address());
        self.validate_payment(
            &input.payment_tx,
            input.time_lock,
            &input.maker_pub,
            &input.secret_hash,
            input.amount,
            swap_contract_address,
            input.try_spv_proof_until,
        )
    }

    fn validate_taker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        if self.is_tron_family() {
            let sender_pub = input.taker_pub.clone();
            return tron_validate_payment(self, input, sender_pub);
        }
        let swap_contract_address = try_fus!(input.swap_contract_address.try_to_address());
        self.validate_payment(
            &input.payment_tx,
            input.time_lock,
            &input.taker_pub,
            &input.secret_hash,
            input.amount,
            swap_contract_address,
            input.try_spv_proof_until,
        )
    }

    fn check_if_my_payment_sent(
        &self,
        time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        secret_hash: &[u8],
        from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        use crate::eth::alloy_compat::assert_send_future;

        // A TRON coin reads `payments(id)` of the selected contract under the 32-byte secret hash (CRD ch.21
        // §21.11C) on two agreeing nodes, and answers "not sent" only past the latest expiration a payment
        // transaction of the swap may carry (ch.51 R100, ch.21 §21.11D); every other answer is undetermined.
        if self.is_tron_family() {
            return tron_payment_sent(self, time_lock, secret_hash, swap_contract_address, None);
        }
        let id = self.etomic_swap_id(time_lock, secret_hash);
        let swap_contract_address = try_fus!(swap_contract_address.try_to_address());
        let selfi = self.clone();
        // CRD ch.51, status note of 2026-11-28 after R29: the state decides "not sent", agreed between two nodes
        // under an agreed policy; every answer that cannot decide is an error with the undetermined marker.
        let fut = async move {
            let state = assert_send_future(selfi.own_payment_state(swap_contract_address, &id)).await?;
            if state == OwnPaymentState::Absent {
                return Ok(None);
            }
            let payment = assert_send_future(selfi.find_own_sent_payment(swap_contract_address, &id, from_block));
            Ok(Some(payment.await?.into()))
        };
        Box::new(fut.boxed().compat())
    }

    /// An EVM coin has this read for a kept transaction that is the payment call of the swap (CRD ch.51, status
    /// note of 2026-11-28 after R29). A transaction of another family, and a kept transaction that is not that call
    /// (the approval of a token, after which no payment was signed) have none.
    ///
    /// A TRON coin has it for a kept TRON payment call of its own address for the swap: the answer is that of
    /// [`SwapOps::check_if_my_payment_sent`], the agreed read with the expiry gate (CRD ch.51 R100, ch.21 §21.11D).
    /// The send recorded the expiration of the kept transaction before its broadcast, so "not sent" is answered only
    /// once the agreed head is past it plus the grace.
    ///
    /// The contract's state of the swap id decides first, as in [`SwapOps::check_if_my_payment_sent`]: with a
    /// payment in the contract the answer is the transaction the event search finds. With none, "not sent" is
    /// answered only when the kept transaction can never be mined: it is mined with a failed status, or no node of
    /// the coin returns it and another transaction has used its nonce. A kept transaction that no node returns
    /// while its nonce is unused can still be mined, so that answer is undetermined.
    fn check_if_my_payment_sent_after_failed_send(
        &self,
        failed_tx: &TransactionEnum,
        time_lock: u32,
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Option<Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send>> {
        use crate::eth::alloy_compat::assert_send_future;

        if self.is_tron_family() {
            let TransactionEnum::TronTransaction(failed_tx) = failed_tx else {
                return None;
            };
            let contract = TronAddress::from_evm_address(swap_contract_address.try_to_address().ok()?);
            let secret_hash_32 = crate::eth::tron::swap::require_32_byte_hash(secret_hash).ok()?;
            let id = crate::eth::tron::swap::tron_swap_id(time_lock, &secret_hash_32);
            if !tron_send::is_own_payment_call(self, failed_tx, &contract, &id) {
                return None;
            }
            return Some(tron_payment_sent(
                self,
                time_lock,
                secret_hash,
                swap_contract_address,
                None,
            ));
        }
        let TransactionEnum::SignedEthTx(failed_tx) = failed_tx else {
            return None;
        };
        let swap_contract_address = swap_contract_address.try_to_address().ok()?;
        let id = self.etomic_swap_id(time_lock, secret_hash);
        if !self.is_own_payment_call(failed_tx, swap_contract_address, &id) {
            return None;
        }
        let (selfi, kept) = (self.clone(), KeptSend::of(failed_tx));
        let fut = async move {
            let state = assert_send_future(selfi.own_payment_state(swap_contract_address, &id)).await?;
            if state == OwnPaymentState::Present {
                let payment =
                    assert_send_future(selfi.find_own_sent_payment(swap_contract_address, &id, search_from_block));
                return Ok(Some(payment.await?.into()));
            }
            assert_send_future(selfi.failed_send_left_no_payment(kept)).await?;
            Ok(None)
        };
        Some(Box::new(fut.boxed().compat()))
    }

    /// An EVM coin has this op for the kept transaction for which it has the read of
    /// [`SwapOps::check_if_my_payment_sent_after_failed_send`]: the payment call of the swap. A TRON coin (nothing is
    /// broadcast again: the read answers from the agreed, gated read alone, CRD ch.21 §21.11D), a transaction of
    /// another family and a kept transaction that is not that call have none.
    async fn rebroadcast_payment_after_failed_send(
        &self,
        kept_tx: &TransactionEnum,
        time_lock: u32,
        secret_hash: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> Option<crate::PaymentRebroadcast> {
        use crate::eth::alloy_compat::assert_send_future;

        if self.is_tron_family() {
            return None;
        }
        let TransactionEnum::SignedEthTx(kept_tx) = kept_tx else {
            return None;
        };
        let swap_contract_address = swap_contract_address.try_to_address().ok()?;
        let id = self.etomic_swap_id(time_lock, secret_hash);
        if !self.is_own_payment_call(kept_tx, swap_contract_address, &id) {
            return None;
        }
        // CRD ch.35, status note of 2026-12-14 after R35.1.12, item 1: a second broadcast that answers that a node
        // holds the transaction starts the look for it. The answer does not wait for the look (item 4).
        let kind = crate::KeptTransactionKind::Payment;
        Some(assert_send_future(self.rebroadcast_kept_send_with_look(kept_tx, kind)).await)
    }

    /// An EVM coin has this read for a signed EVM transaction that the coin's own address signed (CRD ch.51 §51.6M
    /// R140, R141; CRD ch.35, status note of 2026-12-13 after R35.1.12, item 1). A TRON coin, a transaction of
    /// another family and a transaction another address signed have none.
    ///
    /// The node requests are those of [`SwapOps::check_if_my_payment_sent_after_failed_send`] without the state of
    /// the swap contract: the transaction by its hash, then its receipt, or the signer's transaction count when the
    /// node does not return the transaction ([`EthCoin::kept_transaction_read`]).
    ///
    /// A read that finds the transaction returned by a node and not mined starts the look for it
    /// ([`EthCoin::start_look_for_kept_send`]; CRD ch.35, status note of 2026-12-14 after R35.1.12, item 1). A read
    /// that finds it mined starts none, and neither does any other answer. The answer is the one of the read and
    /// does not wait for the look (item 4).
    fn read_kept_transaction(
        &self,
        kept_tx: &TransactionEnum,
    ) -> Option<Box<dyn Future<Item = crate::KeptTransactionState, Error = String> + Send>> {
        use crate::eth::alloy_compat::assert_send_future;

        let kept_tx = self.own_kept_transaction(kept_tx)?.clone();
        let selfi = self.clone();
        let fut = async move {
            let read = assert_send_future(selfi.kept_transaction_read(KeptSend::of(&kept_tx))).await?;
            if read == KeptTransactionRead::HeldNotMined {
                selfi.start_look_for_kept_send(&kept_tx);
            }
            Ok(read.state())
        };
        Some(Box::new(fut.boxed().compat()))
    }

    /// An EVM coin has this op for the transaction for which it has the read of
    /// [`SwapOps::read_kept_transaction`] (CRD ch.51 §51.6M R142 item 3; CRD ch.35, status note of 2026-12-13 after
    /// R35.1.12, item 2). The nonce of a transaction a node holds is recorded as that of an accepted broadcast
    /// ([`EthCoin::rebroadcast_kept_payment`]).
    ///
    /// A second broadcast that answers that a node holds the transaction starts the look for it
    /// ([`EthCoin::rebroadcast_kept_send_with_look`]; CRD ch.35, status note of 2026-12-14 after R35.1.12, item 1).
    async fn rebroadcast_kept_transaction(
        &self,
        kept_tx: &TransactionEnum,
        kind: crate::KeptTransactionKind,
    ) -> Option<crate::PaymentRebroadcast> {
        use crate::eth::alloy_compat::assert_send_future;

        let kept_tx = self.own_kept_transaction(kept_tx)?;
        Some(assert_send_future(self.rebroadcast_kept_send_with_look(kept_tx, kind)).await)
    }

    /// CRD ch.51 §51.6J, status note of 2026-12-14, items 3 and 5: the legacy claim and refund of an EVM coin and of
    /// an ERC20 token are sent by a covered send path (`sign_and_send_transaction_priced_impl`). Those of a coin of
    /// the TRON family are sent by another path. Its refund hands its transaction to a recovery attempt as well, so
    /// that the recovery record keeps it, and its claim hands nothing over. The family is not covered all the same:
    /// a TRON transaction expires, so its recorded bytes are never broadcast again.
    fn legacy_htlc_spend_is_covered(&self) -> bool { !self.is_tron_family() }

    /// CRD ch.51, status note of 2026-12-19 after R118, item 4: the swap contract of an EVM coin or an ERC20 token can
    /// show the maker's own payment as refunded while no node returns the refund's log, so the maker reads it before
    /// it sends a refund. A coin of the TRON family reads its swaps through its own operations.
    fn reads_own_refund_before_refund_send(&self) -> bool { !self.is_tron_family() }

    /// A TRON transaction expires, and the coin has no read of a kept transaction ([`SwapOps::read_kept_transaction`]):
    /// [`tron::swap::send::CLAIM_EXPIRY_BOUND_SECS`](crate::eth::tron::swap::send::CLAIM_EXPIRY_BOUND_SECS): 60 s of
    /// expiry, 30 s of grace and 60 s for the solidified state to show a claim mined at the end of its window.
    fn claim_expiry_bound_secs(&self) -> Option<u64> {
        self.is_tron_family()
            .then_some(crate::eth::tron::swap::send::CLAIM_EXPIRY_BOUND_SECS)
    }

    /// The expiration of the recorded TRON transaction plus the grace and the lag of the solidified state
    /// (`tron::swap::send::recorded_refund_blocks_until_ms`),
    /// while that time is ahead and within the longest wait a refund can have. Bytes that are not a TRON transaction,
    /// and a coin outside the TRON family, answer `None`.
    fn recorded_refund_blocks_until_ms(&self, tx_hex: &[u8], now_ms: u64) -> Option<u64> {
        if !self.is_tron_family() {
            return None;
        }
        let recorded = crate::eth::tron::swap::TronSwapTx::from_bytes(tx_hex).ok()?;
        crate::eth::tron::swap::send::recorded_refund_blocks_until_ms(recorded.raw().expiration, now_ms)
    }

    /// CRD ch.51 §51.6J, status note of 2026-12-14, item 4: the recorded bytes go to every node of the coin, nothing
    /// is signed, and a refusal by every node is followed by the read of the state of the transaction
    /// ([`EthCoin::rebroadcast_recorded`]). `known_to_server` of a refusal is `true` when that read answers that
    /// the transaction is held.
    ///
    /// The second broadcast starts the look for a kept transaction that a node holds, once per transaction: when a
    /// node takes the transaction or answers that it already has it, and when every node refuses it and the read
    /// shows that a node returns it and it is not mined (CRD ch.51 §51.6J, status note of 2026-12-14; CRD ch.35,
    /// status note of 2026-12-14 after R35.1.12). The answer does not wait for the look.
    async fn rebroadcast_recorded_spend(&self, tx_hex: &[u8]) -> crate::broadcast_watch::RecordedRebroadcast {
        use crate::eth::alloy_compat::assert_send_future;

        assert_send_future(self.rebroadcast_recorded(tx_hex)).await
    }

    /// A TRON coin also compares the stored payment hash with the one of the payment this swap would send;
    /// another hash is a typed error (CRD ch.21 R21.11C.13). An EVM coin
    /// answers as [`SwapOps::check_if_my_payment_sent`] does.
    #[allow(clippy::too_many_arguments)]
    fn check_if_my_payment_sent_for_amount(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
        amount: &BigDecimal,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        if self.is_tron_family() {
            let receiver = try_fus!(addr_from_raw_pubkey(other_pub));
            let terms = Some((receiver, amount.clone()));
            return tron_payment_sent(self, time_lock, secret_hash, swap_contract_address, terms);
        }
        self.check_if_my_payment_sent(
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            search_from_block,
            swap_contract_address,
        )
    }

    async fn search_for_swap_tx_spend_my(
        &self,
        _time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        _secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        if self.is_tron_family() {
            return tron_watch::search_for_spend(self, tx, swap_contract_address, true)
                .await
                .map_err(|e| e.to_string());
        }
        let swap_contract_address = try_s!(swap_contract_address.try_to_address());
        self.search_for_own_swap_tx_spend(tx, swap_contract_address, search_from_block)
            .await
    }

    async fn search_for_swap_tx_spend_other(
        &self,
        _time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        _secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        if self.is_tron_family() {
            return tron_watch::search_for_spend(self, tx, swap_contract_address, false)
                .await
                .map_err(|e| e.to_string());
        }
        let swap_contract_address = try_s!(swap_contract_address.try_to_address());
        self.search_for_swap_tx_spend(tx, swap_contract_address, search_from_block)
            .await
    }

    /// The progress of the log search of the nodes asked on their own (CRD ch.39, status note of 2026-12-13 after
    /// R39.5.5). The lock time and the secret hash give the swap id of the payment, which the records are kept by.
    fn spend_search_progress(
        &self,
        time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        secret_hash: &[u8],
    ) -> Option<String> {
        self.agreed_spend_scan_progress(&self.etomic_swap_id(time_lock, secret_hash))
    }

    /// A TRX or TRC20 coin keeps its payment under SHA-256 of the lock time and the secret hash, both new for each
    /// swap, so a swap this process started has no payment before its first send (CRD ch.39 R39.11.27, ch.51 R100,
    /// ch.21 §21.11D). An EVM coin keeps the default `false`.
    fn payment_id_is_new_per_swap(&self) -> bool { self.is_tron_family() }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        if self.is_tron_family() {
            return tron_watch::extract_secret(secret_hash, spend_tx).map_err(|e| e.to_string());
        }
        let unverified: UnverifiedTransaction = try_s!(rlp::decode(spend_tx));
        match secret_of_claim_call(&unverified.data, secret_hash)? {
            Some(secret) => Ok(secret),
            None => ERR!("The call input of the spend is not a 'receiverSpend' call with the secret of the swap"),
        }
    }

    /// CRD ch.51 §51.6E R86: the call input first, then the `secret` word of the `ReceiverSpent` logs of the
    /// transaction's receipt. A value is the secret only when it passes the secret-hash rule.
    async fn extract_secret_from_spend(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        if self.is_tron_family() {
            return tron_watch::extract_secret_from_spend(self, secret_hash, spend_tx)
                .await
                .map_err(|e| e.to_string());
        }
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let unverified: UnverifiedTransaction = try_s!(rlp::decode(spend_tx));
        if let Some(secret) = secret_of_claim_call(&unverified.data, secret_hash)? {
            return Ok(secret);
        }

        let spend_hash = unverified.hash();
        let provider = self.alloy_provider();
        let alloy_hash = alloy::primitives::B256::from_slice(&spend_hash.0);
        let receipt = match assert_send_future(provider.get_transaction_receipt(alloy_hash)).await {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                return ERR!(
                    "The node returned no receipt for the spend transaction {:02x}",
                    spend_hash
                )
            },
            Err(e) => {
                return ERR!(
                    "Error {} on getting the receipt of the spend transaction {:02x}",
                    e,
                    spend_hash
                )
            },
        };
        let logs: Vec<(Option<Vec<u8>>, Vec<u8>)> = receipt
            .logs()
            .iter()
            .map(|log| {
                (
                    log.topics().first().map(|topic| topic.as_slice().to_vec()),
                    log.data().data.to_vec(),
                )
            })
            .collect();
        match secret_of_spent_logs(&logs, secret_hash)? {
            Some(secret) => Ok(secret),
            None => ERR!(
                "Neither the call input nor the logs of the spend transaction {:02x} carry the secret of the swap",
                spend_hash
            ),
        }
    }

    /// The Tron family answers with the agreed solidified chain time of `tron::swap::watch` (CRD ch.51 R88, R100).
    /// Every other EVM coin reads the latest block's timestamp once the local clock is past the lock time
    /// (CRD ch.51 §51.6E R88). A failed read, or a block without a timestamp, is an error.
    ///
    /// Under an adopted swap-evidence policy the timestamp is read from single nodes and the gate opens only when
    /// two of them (or the trusted node) show a time past the lock; an undetermined read is an error the swap
    /// engine recognizes and reads again, never an open gate (CRD ch.51 §51.6G R100).
    fn can_refund_htlc(&self, locktime: u64) -> Box<dyn Future<Item = CanRefundHtlc, Error = String> + Send + '_> {
        let fut = async move {
            if self.is_tron_family() {
                // The agreed solidified chain time against the lock time; undetermined evidence or any failure is
                // an error, never a refund.
                return crate::eth::tron::swap::watch::tron_can_refund_htlc(self, locktime)
                    .await
                    .map_err(|e| e.to_string());
            }
            let now = now_ms() / 1000;
            if now < locktime {
                return Ok(evm_refund_eligibility(now, locktime, None));
            }
            if let Some(policy) = self.agreed_swap_reads() {
                return self.agreed_refund_gate(&policy, now, locktime).await;
            }
            let tip_ts = self.latest_block_timestamp().await?;
            Ok(evm_refund_eligibility(now, locktime, Some(tip_ts)))
        };
        Box::new(fut.boxed().compat())
    }

    /// A TRON refund that signed nothing because the agreed payment state before it was undetermined goes back
    /// through the refund gate (CRD ch.51 R100, ch.39 R39.5.13; see
    /// [`crate::eth::tron::swap::watch::retriable_refund_rejection`]). Every other refund error of the family is
    /// terminal, as the trait default.
    fn retriable_refund_rejection(&self, rejection: &str) -> Option<String> {
        if self.is_tron_family() {
            return tron_watch::retriable_refund_rejection(rejection);
        }
        None
    }

    fn negotiate_swap_contract_addr(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        // A wallet-only coin may be activated without a swap contract (the zero address); it can never trade.
        if self.swap_contract_address == Address::default() {
            return MmError::err(NegotiateSwapContractAddrErr::NoSwapContract);
        }
        match other_side_address {
            Some(bytes) => {
                if bytes.len() != 20 {
                    return MmError::err(NegotiateSwapContractAddrErr::InvalidOtherAddrLen(bytes.into()));
                }
                let other_addr = Address::from_slice(bytes);
                if other_addr == self.swap_contract_address {
                    return Ok(Some(self.swap_contract_address.as_bytes().to_vec().into()));
                }

                if Some(other_addr) == self.fallback_swap_contract {
                    return Ok(self.fallback_swap_contract.map(|addr| addr.as_bytes().to_vec().into()));
                }
                MmError::err(NegotiateSwapContractAddrErr::UnexpectedOtherAddr(bytes.into()))
            },
            None => self
                .fallback_swap_contract
                .map(|addr| Some(addr.as_bytes().to_vec().into()))
                .ok_or_else(|| MmError::new(NegotiateSwapContractAddrErr::NoOtherAddrAndNoFallback)),
        }
    }

    /// CRD ch.51 R99: a maker address this coin does not accept selects the coin's own fallback contract, when
    /// one is configured.
    fn negotiate_swap_contract_addr_as_taker(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        crate::taker_selection_with_own_fallback(
            self.negotiate_swap_contract_addr(other_side_address),
            self.fallback_swap_contract.as_ref().map(|addr| addr.as_bytes()),
        )
    }

    fn get_htlc_key_pair(&self) -> Option<keys::KeyPair> { None }

    /// An EVM coin with a software signer announces the key its signer signs with, in compressed form (CRD
    /// ch.05 R41 item 3). The swap start announces and saves it only when it is not the node's persistent key.
    /// A hardware signer (Trezor) and a key-less signer (MetaMask) have no secret to offer and keep today's
    /// behavior: the node's persistent key.
    fn own_signing_key_pair(&self) -> Option<keys::KeyPair> {
        if self.uses_hardware_signer() {
            return None;
        }
        let secret = self.signer.local_secret()?;
        crypto::privkey::key_pair_from_secret(secret.as_bytes()).ok()
    }

    /// An EVM coin pays from its signer (CRD ch.05 R36 item 2, R44). With a software signer the swap key is the
    /// signer's own key and the two agree by construction; a signer that supplies no key of its own (MetaMask)
    /// announces the node's persistent key and agrees only when it is the signer. A hardware signer is out of
    /// the rule's scope.
    fn swap_key_disagreement(&self, node_pubkey: &keys::Public) -> Option<crate::SwapKeyDisagreement> {
        if self.uses_hardware_signer() {
            return None;
        }
        let node_bytes: &[u8] = node_pubkey;
        let swap_key = match self.own_signing_key_pair() {
            Some(pair) => pair.public().to_vec(),
            None => node_bytes.to_vec(),
        };
        (compressed_secp256k1_public(&self.signer.public())[..] != swap_key[..])
            .then_some(crate::SwapKeyDisagreement::EvmSigner)
    }
}

#[async_trait]
impl WatcherOps for EthCoin {}

impl EthCoin {
    /// The timestamp of the latest block, read through the coin's node failover.
    async fn latest_block_timestamp(&self) -> Result<u64, String> {
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::eips::BlockNumberOrTag;
        use alloy::providers::Provider;
        use std::future::IntoFuture;

        let provider = self.alloy_provider();
        match assert_send_future(provider.get_block_by_number(BlockNumberOrTag::Latest).into_future()).await {
            Ok(Some(block)) => Ok(block.header.timestamp),
            Ok(None) => ERR!("The node returned no latest block"),
            Err(e) => ERR!("Error {} on getting the latest block", e),
        }
    }
}

/// The longest wait, in seconds, after the latest block's timestamp has not passed the lock time while the
/// local clock has: the node is behind, so the stage asks again soon.
pub(crate) const EVM_TIP_RECHECK_MAX_SECS: u64 = 60;

/// The refund gate of an EVM coin (CRD ch.51 §51.6E R88): while the local clock `now` has not passed the
/// lock time the answer is a wait of at most one hour and no chain read is needed. Afterwards the latest
/// block's timestamp `tip_ts` must be past the lock time; otherwise (no timestamp read, or the tip at or
/// before the lock time) the answer is a wait of at most [`EVM_TIP_RECHECK_MAX_SECS`].
pub(crate) fn evm_refund_eligibility(now: u64, locktime: u64, tip_ts: Option<u64>) -> CanRefundHtlc {
    if now < locktime {
        return capped_refund_wait(locktime - now + 1);
    }
    match tip_ts {
        Some(tip_ts) if tip_ts > locktime => CanRefundHtlc::CanRefundNow,
        Some(tip_ts) => CanRefundHtlc::HaveToWait((locktime - tip_ts + 1).min(EVM_TIP_RECHECK_MAX_SECS)),
        None => CanRefundHtlc::HaveToWait(EVM_TIP_RECHECK_MAX_SECS),
    }
}

use crate::eth::tron::swap::watch as tron_watch;

/// A TRON coin's spend of the counterparty's payment (CRD ch.21 §21.11B.2): the call and its confirmation are
/// `tron::swap::watch`'s.
fn tron_spend(
    coin: &EthCoin,
    payment_tx: &[u8],
    secret: &[u8],
    swap_contract: &Option<BytesJson>,
    kind: tron_watch::ClaimKind,
) -> TransactionFut {
    let (coin, payment_tx, secret, swap_contract) = (
        coin.clone(),
        payment_tx.to_vec(),
        secret.to_vec(),
        swap_contract.clone(),
    );
    Box::new(
        async move {
            tron_watch::spend_payment(&coin, &payment_tx, &secret, &swap_contract, kind)
                .await
                .map(TransactionEnum::from)
                .map_err(TransactionErr::from)
        }
        .boxed()
        .compat(),
    )
}

/// A TRON coin's refund of its own payment.
fn tron_refund(
    coin: &EthCoin,
    payment_tx: &[u8],
    secret_hash: &[u8],
    swap_contract: &Option<BytesJson>,
) -> TransactionFut {
    let (coin, payment_tx, secret_hash, swap_contract) = (
        coin.clone(),
        payment_tx.to_vec(),
        secret_hash.to_vec(),
        swap_contract.clone(),
    );
    Box::new(
        async move {
            tron_watch::refund_payment(&coin, &payment_tx, &secret_hash, &swap_contract)
                .await
                .map(TransactionEnum::from)
                .map_err(TransactionErr::from)
        }
        .boxed()
        .compat(),
    )
}

/// A TRON coin's validation of the counterparty's payment, whose sender is `sender_pub`.
fn tron_validate_payment(
    coin: &EthCoin,
    input: ValidatePaymentInput,
    sender_pub: Vec<u8>,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let coin = coin.clone();
    Box::new(
        async move {
            let check = tron_watch::PaymentCheck {
                payment_tx: &input.payment_tx,
                time_lock: input.time_lock,
                sender_pub: &sender_pub,
                secret_hash: &input.secret_hash,
                amount: &input.amount,
                swap_contract: &input.swap_contract_address,
                confirmations: input.confirmations,
            };
            tron_watch::validate_payment(&coin, &check)
                .await
                .map_err(|e| e.to_string())
        }
        .boxed()
        .compat(),
    )
}

/// A TRON coin's validation of the taker's DEX fee.
fn tron_validate_fee(coin: &EthCoin, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let tx = match args.fee_tx {
        TransactionEnum::TronTransaction(tx) => tx.clone(),
        _ => {
            return Box::new(futures01::future::err(ERRL!(
                "The fee transaction is not a TRON transaction"
            )))
        },
    };
    let coin = coin.clone();
    let (sender_pub, fee_addr_pub) = (args.expected_sender.to_vec(), args.fee_addr.to_vec());
    let amount = args.dex_fee.fee_amount().to_decimal();
    let min_block_number = args.min_block_number;
    Box::new(
        async move {
            let check = tron_watch::FeeCheck {
                fee_tx: &tx,
                sender_pub: &sender_pub,
                fee_addr_pub: &fee_addr_pub,
                amount: &amount,
                min_block_number,
            };
            tron_watch::validate_fee(&coin, &check).await.map_err(|e| e.to_string())
        }
        .boxed()
        .compat(),
    )
}

#[cfg(test)]
mod refund_gate_tests {
    use super::*;

    #[test]
    fn the_trait_default_is_the_wall_clock_rule_around_the_lock_time() {
        // The trait default of `can_refund_htlc` is `wall_clock_refund_eligibility`.
        let lock = 5000;
        assert!(matches!(
            wall_clock_refund_eligibility(lock - 1, lock),
            CanRefundHtlc::HaveToWait(2)
        ));
        assert!(matches!(
            wall_clock_refund_eligibility(lock, lock),
            CanRefundHtlc::HaveToWait(1)
        ));
        assert!(matches!(
            wall_clock_refund_eligibility(lock + 1, lock),
            CanRefundHtlc::CanRefundNow
        ));
    }

    #[test]
    fn evm_refund_gate_waits_before_the_lock_time_on_the_local_clock() {
        assert!(matches!(
            evm_refund_eligibility(1000, 1100, None),
            CanRefundHtlc::HaveToWait(101)
        ));
        assert!(matches!(
            evm_refund_eligibility(1000, 100_000, None),
            CanRefundHtlc::HaveToWait(3600)
        ));
    }

    #[test]
    fn evm_refund_gate_waits_while_the_tip_is_not_past_the_lock_time() {
        assert!(matches!(
            evm_refund_eligibility(2000, 1000, Some(1000)),
            CanRefundHtlc::HaveToWait(1)
        ));
        assert!(matches!(
            evm_refund_eligibility(2000, 1000, Some(990)),
            CanRefundHtlc::HaveToWait(11)
        ));
    }

    #[test]
    fn evm_refund_gate_opens_when_the_tip_is_past_the_lock_time() {
        assert!(matches!(
            evm_refund_eligibility(2000, 1000, Some(1001)),
            CanRefundHtlc::CanRefundNow
        ));
    }

    #[test]
    fn evm_refund_gate_caps_the_wait_when_the_tip_is_far_behind() {
        assert!(matches!(
            evm_refund_eligibility(1_000_000, 100_000, Some(1000)),
            CanRefundHtlc::HaveToWait(60)
        ));
    }

    #[test]
    fn evm_refund_gate_waits_the_gap_when_the_tip_is_10_s_behind() {
        assert!(matches!(
            evm_refund_eligibility(2000, 1000, Some(990)),
            CanRefundHtlc::HaveToWait(11)
        ));
    }

    #[test]
    fn evm_refund_gate_waits_without_a_tip_timestamp() {
        assert!(matches!(
            evm_refund_eligibility(2000, 1000, None),
            CanRefundHtlc::HaveToWait(60)
        ));
    }
}

/// The secret of `secret_hash` in the call input of a spend: the third argument of a `receiverSpend` call, when
/// it passes the secret-hash rule (CRD ch.51 §51.6E R86). `Ok(None)` when the input is not such a call.
///
/// # Errors
///
/// `secret_hash` has an unsupported width.
pub(crate) fn secret_of_claim_call(input: &[u8], secret_hash: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let function = try_s!(SWAP_CONTRACT.function("receiverSpend"));
    let Some((selector, args)) = input.split_at_checked(4) else {
        return Ok(None);
    };
    if selector != function.short_signature() {
        return Ok(None);
    }
    let Ok(tokens) = function.decode_input(args) else {
        return Ok(None);
    };
    match tokens.get(2) {
        Some(Token::FixedBytes(secret)) => {
            crypto::secret_hash_algo::secret_matches_hash(secret, secret_hash).map(|ok| ok.then(|| secret.clone()))
        },
        _ => Ok(None),
    }
}

/// The first `secret` word of a `ReceiverSpent(bytes32 id, bytes32 secret)` log that passes the secret-hash rule
/// (CRD ch.51 §51.6E R86). Each log is its first topic and its data; only a log whose first topic is the
/// event's signature and whose data is the two words id and secret counts.
///
/// # Errors
///
/// `secret_hash` has an unsupported width.
pub(crate) fn secret_of_spent_logs(
    logs: &[(Option<Vec<u8>>, Vec<u8>)],
    secret_hash: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    let event_topic = try_s!(SWAP_CONTRACT.event("ReceiverSpent")).signature();
    for (topic, data) in logs {
        if topic.as_deref() != Some(event_topic.as_bytes()) || data.len() != 64 {
            continue;
        }
        let secret = &data[32..];
        if crypto::secret_hash_algo::secret_matches_hash(secret, secret_hash)? {
            return Ok(Some(secret.to_vec()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod extract_secret_tests {
    use super::*;
    use crypto::secret_hash_algo::SecretHashAlgo;

    const SECRET: [u8; 32] = [0x44; 32];

    fn claim_input(function: &str, secret: &[u8]) -> Vec<u8> {
        SWAP_CONTRACT
            .function(function)
            .unwrap()
            .encode_input(&[
                Token::FixedBytes(vec![0x11; 32]),
                Token::Uint(1000.into()),
                Token::FixedBytes(secret.to_vec()),
                Token::Address(Address::from_low_u64_be(1)),
                Token::Address(Address::from_low_u64_be(2)),
            ])
            .unwrap()
    }

    fn secret_hash() -> Vec<u8> { SecretHashAlgo::DHASH160.hash_secret(&SECRET) }

    fn spent_topic() -> Vec<u8> {
        SWAP_CONTRACT
            .event("ReceiverSpent")
            .unwrap()
            .signature()
            .as_bytes()
            .to_vec()
    }

    fn spent_data(secret: &[u8]) -> Vec<u8> { [&[0x11u8; 32][..], secret].concat() }

    #[test]
    fn claim_call_with_the_matching_secret_gives_the_secret() {
        let input = claim_input("receiverSpend", &SECRET);
        assert_eq!(secret_of_claim_call(&input, &secret_hash()), Ok(Some(SECRET.to_vec())));
    }

    #[test]
    fn claim_call_with_another_secret_is_no_candidate() {
        let input = claim_input("receiverSpend", &[0x45; 32]);
        assert_eq!(secret_of_claim_call(&input, &secret_hash()), Ok(None));
    }

    #[test]
    fn call_of_another_selector_with_the_same_layout_is_no_candidate() {
        // Only the `receiverSpend` selector marks a claim, whatever the argument words hold.
        let mut input = claim_input("receiverSpend", &SECRET);
        input[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(secret_of_claim_call(&input, &secret_hash()), Ok(None));
    }

    #[test]
    fn call_input_shorter_than_a_selector_is_no_candidate() {
        for len in 0..4 {
            assert_eq!(secret_of_claim_call(&vec![0xed; len], &secret_hash()), Ok(None));
        }
    }

    #[test]
    fn claim_call_with_a_wrong_hash_width_is_an_error() {
        let input = claim_input("receiverSpend", &SECRET);
        assert!(secret_of_claim_call(&input, &[0u8; 19]).is_err());
    }

    #[test]
    fn spent_log_with_the_matching_secret_gives_the_secret() {
        let logs = vec![(Some(spent_topic()), spent_data(&SECRET))];
        assert_eq!(secret_of_spent_logs(&logs, &secret_hash()), Ok(Some(SECRET.to_vec())));
    }

    #[test]
    fn spent_log_with_another_secret_is_no_candidate() {
        let logs = vec![(Some(spent_topic()), spent_data(&[0x45; 32]))];
        assert_eq!(secret_of_spent_logs(&logs, &secret_hash()), Ok(None));
    }

    #[test]
    fn log_of_another_topic_is_ignored() {
        let logs = vec![(Some(vec![0x99; 32]), spent_data(&SECRET)), (None, spent_data(&SECRET))];
        assert_eq!(secret_of_spent_logs(&logs, &secret_hash()), Ok(None));
    }

    #[test]
    fn spent_log_with_data_of_another_size_is_ignored() {
        let logs = vec![(Some(spent_topic()), SECRET.to_vec())];
        assert_eq!(secret_of_spent_logs(&logs, &secret_hash()), Ok(None));
    }

    #[test]
    fn the_first_matching_log_wins() {
        let logs = vec![
            (Some(spent_topic()), spent_data(&[0x45; 32])),
            (Some(spent_topic()), spent_data(&SECRET)),
        ];
        assert_eq!(secret_of_spent_logs(&logs, &secret_hash()), Ok(Some(SECRET.to_vec())));
    }
}
