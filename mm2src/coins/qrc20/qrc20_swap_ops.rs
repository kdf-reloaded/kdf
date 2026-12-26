// qrc20_swap_ops — SwapOps and WatcherOps trait implementations.

use super::swap::ClaimCheck;
use super::*;
use crate::saved_fee::SaveFirst;
use crate::saved_payment::SwapPaymentArgs;
use crate::{CanRefundHtlc, ClaimGasStep, LegacyClaimant};

#[async_trait]
impl SwapOps for Qrc20Coin {
    fn send_taker_fee(&self, dex_fee: &DexFee, fee_addr: &[u8], _uuid: &[u8]) -> TransactionFut {
        let outputs = match self.taker_fee_outputs(dex_fee, fee_addr) {
            Ok(outputs) => outputs,
            Err(e) => return Box::new(futures01::future::err(e)),
        };

        let selfi = self.clone();
        let fut = async move { selfi.send_contract_calls(outputs).await };

        Box::new(fut.boxed().compat())
    }

    /// The taker fee of `send_taker_fee`, saved before its broadcast (CRD ch.51 R27): the UTXO send's helper hands
    /// every signed transaction to `save`, every repeat at a raised rate included, while the guard of the recently
    /// spent outputs is held.
    async fn send_taker_fee_saved_first(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
        _uuid: &[u8],
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        let outputs = match self.taker_fee_outputs(dex_fee, fee_addr) {
            Ok(outputs) => outputs,
            Err(e) => return Some(Err(e)),
        };
        Some(
            self.send_contract_calls_saving(outputs, Some(SaveFirst::fee(save)))
                .await,
        )
    }

    /// Broadcasts the saved taker fee again and signs nothing (CRD ch.51 R27): the UTXO helper lists the coin's
    /// unspent outputs through the same call, and so takes the same guard of the recently spent outputs, as the
    /// coin's own send does.
    async fn broadcast_saved_taker_fee(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(crate::utxo::utxo_common::broadcast_saved_taker_fee(self, tx_bytes).await)
    }

    fn saves_payment_before_broadcast(&self) -> bool { crate::utxo::payment_dead::saves_payments(&self.utxo) }

    /// The payment of `send_maker_payment` and `send_taker_payment`, saved before its broadcast, through the send of
    /// the saved taker fee.
    async fn send_payment_saved_first(
        &self,
        payment: &SwapPaymentArgs,
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(self.send_payment_saved_first_impl(payment, save).await)
    }

    /// The same bytes again, as [`SwapOps::broadcast_saved_taker_fee`] of this coin broadcasts them.
    async fn broadcast_saved_payment(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(crate::utxo::utxo_common::broadcast_saved_payment(self, tx_bytes).await)
    }

    async fn is_saved_payment_dead(&self, tx_bytes: &[u8], payment: &SwapPaymentArgs) -> Result<bool, String> {
        self.is_saved_payment_dead_impl(tx_bytes, payment).await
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
        let taker_addr = try_tx_fus!(self.contract_address_from_raw_pubkey(taker_pub));
        let id = qrc20_swap_id(time_lock, secret_hash);
        let value = try_tx_fus!(wei_from_big_decimal(&amount, self.utxo.decimals));
        let secret_hash = Vec::from(secret_hash);
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            selfi
                .send_hash_time_locked_payment(id, value, time_lock, secret_hash, taker_addr, swap_contract_address)
                .await
        };
        Box::new(fut.boxed().compat())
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
        let maker_addr = try_tx_fus!(self.contract_address_from_raw_pubkey(maker_pub));
        let id = qrc20_swap_id(time_lock, secret_hash);
        let value = try_tx_fus!(wei_from_big_decimal(&amount, self.utxo.decimals));
        let secret_hash = Vec::from(secret_hash);
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            selfi
                .send_hash_time_locked_payment(id, value, time_lock, secret_hash, maker_addr, swap_contract_address)
                .await
        };
        Box::new(fut.boxed().compat())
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
        let payment_tx: UtxoTx = try_tx_fus!(deserialize(taker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());
        let secret = secret.to_vec();

        let selfi = self.clone();
        let fut = async move {
            // The maker reveals its own secret here.
            selfi
                .spend_hash_time_locked_payment(
                    payment_tx,
                    swap_contract_address,
                    secret,
                    ClaimCheck::AgreedPaymentState,
                )
                .await
        };
        Box::new(fut.boxed().compat())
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
        let payment_tx: UtxoTx = try_tx_fus!(deserialize(maker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
        let secret = secret.to_vec();
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            // The taker claims with the secret the maker's claim revealed.
            selfi
                .spend_hash_time_locked_payment(
                    payment_tx,
                    swap_contract_address,
                    secret,
                    ClaimCheck::SecretAlreadyProven,
                )
                .await
        };
        Box::new(fut.boxed().compat())
    }

    /// CRD ch.51 §51.6L R130 item 10: the claim with the fixed claim limit [`QRC20_GAS_LIMIT_DEFAULT`] raised by
    /// `step`, and with the same read of the payment before the claim as the claim of `claimant` makes.
    fn send_legacy_claim_at_gas_step(
        &self,
        claimant: LegacyClaimant,
        payment_tx: &[u8],
        _time_lock: u32,
        _other_pub: &[u8],
        secret: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
        step: ClaimGasStep,
    ) -> TransactionFut {
        let payment_tx: UtxoTx = try_tx_fus!(deserialize(payment_tx).map_err(|e| ERRL!("{:?}", e)));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());
        let secret = secret.to_vec();
        let check = match claimant {
            LegacyClaimant::Maker => ClaimCheck::AgreedPaymentState,
            LegacyClaimant::Taker => ClaimCheck::SecretAlreadyProven,
        };

        let selfi = self.clone();
        let fut = async move {
            selfi
                .spend_hash_time_locked_payment_at_gas_step(
                    payment_tx,
                    swap_contract_address,
                    secret,
                    check,
                    Some(step),
                )
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn legacy_claim_gas_limit(&self, step: ClaimGasStep) -> Option<u64> { Some(step.limit(QRC20_GAS_LIMIT_DEFAULT)) }

    /// A QRC20 claim is a QTUM transaction (CRD ch.51 §51.6L R138).
    fn claim_is_utxo_transaction(&self) -> bool { true }

    fn send_taker_refunds_payment(
        &self,
        taker_payment_tx: &[u8],
        _time_lock: u32,
        _maker_pub: &[u8],
        _secret_hash: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let payment_tx: UtxoTx = try_tx_fus!(deserialize(taker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            selfi
                .refund_hash_time_locked_payment(swap_contract_address, payment_tx)
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn send_maker_refunds_payment(
        &self,
        maker_payment_tx: &[u8],
        _time_lock: u32,
        _taker_pub: &[u8],
        _secret_hash: &[u8],
        _htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let payment_tx: UtxoTx = try_tx_fus!(deserialize(maker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
        let swap_contract_address = try_tx_fus!(swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            selfi
                .refund_hash_time_locked_payment(swap_contract_address, payment_tx)
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_fee(&self, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let fee_tx = match args.fee_tx {
            TransactionEnum::UtxoTx(tx) => tx,
            _ => panic!("Unexpected TransactionEnum"),
        };
        let fee_tx_hash = fee_tx.hash().reversed().into();
        if !try_fus!(check_all_inputs_signed_by_pub(&fee_tx, args.expected_sender)) {
            return Box::new(futures01::future::err(ERRL!("The dex fee was sent from wrong address")));
        }
        let fee_addr = try_fus!(self.contract_address_from_raw_pubkey(args.fee_addr));
        let expected_value = try_fus!(wei_from_big_decimal(
            &args.dex_fee.total_spend_amount().to_decimal(),
            self.utxo.decimals
        ));

        let selfi = self.clone();
        let min_block_number = args.min_block_number;
        let fut = async move {
            selfi
                .validate_fee_impl(fee_tx_hash, fee_addr, expected_value, min_block_number)
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_maker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let payment_tx: UtxoTx = try_fus!(deserialize(input.payment_tx.as_slice()).map_err(|e| ERRL!("{:?}", e)));
        let sender = try_fus!(self.contract_address_from_raw_pubkey(&input.maker_pub));
        let swap_contract_address = try_fus!(input.swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            selfi
                .validate_payment(
                    payment_tx,
                    input.time_lock,
                    sender,
                    input.secret_hash,
                    input.amount,
                    swap_contract_address,
                    input.try_spv_proof_until,
                )
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_taker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let swap_contract_address = try_fus!(input.swap_contract_address.try_to_address());
        let payment_tx: UtxoTx = try_fus!(deserialize(input.payment_tx.as_slice()).map_err(|e| ERRL!("{:?}", e)));
        let sender = try_fus!(self.contract_address_from_raw_pubkey(&input.taker_pub));

        let selfi = self.clone();
        let fut = async move {
            selfi
                .validate_payment(
                    payment_tx,
                    input.time_lock,
                    sender,
                    input.secret_hash,
                    input.amount,
                    swap_contract_address,
                    input.try_spv_proof_until,
                )
                .await
        };
        Box::new(fut.boxed().compat())
    }

    fn check_if_my_payment_sent(
        &self,
        time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        let swap_id = qrc20_swap_id(time_lock, secret_hash);
        let swap_contract_address = try_fus!(swap_contract_address.try_to_address());

        let selfi = self.clone();
        let fut = async move {
            selfi
                .check_if_my_payment_sent_impl(swap_contract_address, swap_id, search_from_block)
                .await
        };
        Box::new(fut.boxed().compat())
    }

    async fn search_for_swap_tx_spend_my(
        &self,
        time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        let tx: UtxoTx = try_s!(deserialize(tx).map_err(|e| ERRL!("{:?}", e)));

        self.search_for_swap_tx_spend(time_lock, secret_hash.to_vec(), tx, search_from_block, true)
            .await
    }

    async fn search_for_swap_tx_spend_other(
        &self,
        time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        let tx: UtxoTx = try_s!(deserialize(tx).map_err(|e| ERRL!("{:?}", e)));

        self.search_for_swap_tx_spend(time_lock, secret_hash.to_vec(), tx, search_from_block, false)
            .await
    }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        self.extract_secret_impl(secret_hash, spend_tx)
    }

    /// The gate reads the QTUM chain's median time past (CRD ch.51 §51.6E R88). Under the token's swap-evidence
    /// policy, which carries the capability rule of the contract-event history, the shared UTXO gate reads it from
    /// two servers that must agree, or from the trusted one; an undetermined read is an error, never an open gate
    /// (CRD ch.51 §51.6G R100).
    fn can_refund_htlc(&self, locktime: u64) -> Box<dyn Future<Item = CanRefundHtlc, Error = String> + Send + '_> {
        let policy = self.swap_evidence_policy();
        Box::new(
            async move { utxo_common::can_refund_htlc(self, locktime, &policy).await }
                .boxed()
                .map_err(|e| ERRL!("{}", e))
                .compat(),
        )
    }

    fn negotiate_swap_contract_addr(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        match other_side_address {
            Some(bytes) => {
                if bytes.len() != 20 {
                    return MmError::err(NegotiateSwapContractAddrErr::InvalidOtherAddrLen(bytes.into()));
                }
                let other_addr = H160::from_slice(bytes);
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

    /// CRD ch.51 R99: a maker address this token does not accept selects the token's own fallback contract, when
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

    fn get_htlc_key_pair(&self) -> Option<KeyPair> { utxo_common::get_htlc_key_pair(self) }

    fn own_signing_key_pair(&self) -> Option<KeyPair> { utxo_common::own_signing_key_pair(self) }

    fn swap_key_disagreement(&self, _node_pubkey: &Public) -> Option<crate::SwapKeyDisagreement> {
        utxo_common::swap_key_disagreement(self)
    }
}

#[async_trait]
impl WatcherOps for Qrc20Coin {}
