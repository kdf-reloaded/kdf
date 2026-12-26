use super::history::TransferHistoryBuilder;
use super::*;
use crate::saved_fee::{SaveFirst, SaveSignedFee};
use crate::saved_payment::SwapPaymentArgs;
use crate::ClaimGasStep;
use common::log::debug;
use script_pubkey::{extract_contract_addr_from_script, extract_contract_call_from_script, is_contract_call};

/// `erc20Payment` call details consist of values obtained from [`TransactionOutput::script_pubkey`] and [`TxReceipt::logs`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Erc20PaymentDetails {
    pub output_index: u64,
    pub swap_id: Vec<u8>,
    pub value: U256,
    pub token_address: H160,
    pub swap_contract_address: H160,
    pub sender: H160,
    pub receiver: H160,
    pub secret_hash: Vec<u8>,
    pub timelock: U256,
    /// Contract call bytes extracted from [`TransactionOutput::script_pubkey`] using `extract_contract_call_from_script`.
    pub contract_call_bytes: Vec<u8>,
}

/// What the read of a payment before its claim rests on (CRD ch.51 §51.6G R100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimCheck {
    /// The claim reveals a secret nobody has seen yet, so it rests on the counterparty's payment state: two servers
    /// must agree on it, or the trusted server shows it.
    AgreedPaymentState,
    /// The secret is already public and proven by its hash: the claim needs no agreeing read, and an undetermined read
    /// does not hold it back.
    SecretAlreadyProven,
}

/// `receiverSpend` call details consist of values obtained from [`TransactionOutput::script_pubkey`].
#[derive(Debug)]
pub struct ReceiverSpendDetails {
    pub swap_id: Vec<u8>,
    pub value: U256,
    pub secret: Vec<u8>,
    pub token_address: H160,
    pub sender: H160,
}

impl Qrc20Coin {
    /// The maker or the taker payment of a legacy swap, saved before its broadcast.
    pub(super) async fn send_payment_saved_first_impl(
        &self,
        payment: &SwapPaymentArgs,
        save: SaveSignedFee,
    ) -> Result<TransactionEnum, TransactionErr> {
        let receiver = try_tx_s!(self.contract_address_from_raw_pubkey(&payment.other_pub));
        let value = try_tx_s!(wei_from_big_decimal(&payment.amount, self.utxo.decimals));
        let swap_contract_address = try_tx_s!(payment.swap_contract_address.try_to_address());
        self.send_hash_time_locked_payment_saving(
            qrc20_swap_id(payment.time_lock, &payment.secret_hash),
            value,
            payment.time_lock,
            payment.secret_hash.clone(),
            receiver,
            swap_contract_address,
            Some(SaveFirst::payment(save)),
        )
        .await
    }

    /// Whether the saved payment `tx_bytes` can no longer be mined. The payment spends QTUM outputs, so the read of the
    /// UTXO coins answers for its first input, under the token's policy. A transaction with an `erc20Payment` call of
    /// this swap's id is a version of the payment, whatever the swap contract made of it: waiting, mined, or reverted.
    pub(super) async fn is_saved_payment_dead_impl(
        &self,
        tx_bytes: &[u8],
        payment: &SwapPaymentArgs,
    ) -> Result<bool, String> {
        let swap_id = qrc20_swap_id(payment.time_lock, &payment.secret_hash);
        crate::utxo::payment_dead::is_payment_dead(
            &self.utxo,
            &self.swap_evidence_policy(),
            tx_bytes,
            payment.search_from_block,
            |spender| holds_payment_of_swap(spender, &swap_id),
        )
        .await
    }

    pub async fn send_hash_time_locked_payment(
        &self,
        id: Vec<u8>,
        value: U256,
        time_lock: u32,
        secret_hash: Vec<u8>,
        receiver_addr: H160,
        swap_contract_address: H160,
    ) -> Result<TransactionEnum, TransactionErr> {
        self.send_hash_time_locked_payment_saving(
            id,
            value,
            time_lock,
            secret_hash,
            receiver_addr,
            swap_contract_address,
            None,
        )
        .await
    }

    /// [`Qrc20Coin::send_hash_time_locked_payment`] with an optional `save`: see
    /// [`Qrc20Coin::send_contract_calls_saving`].
    #[allow(clippy::too_many_arguments)]
    async fn send_hash_time_locked_payment_saving(
        &self,
        id: Vec<u8>,
        value: U256,
        time_lock: u32,
        secret_hash: Vec<u8>,
        receiver_addr: H160,
        swap_contract_address: H160,
        save: Option<SaveFirst>,
    ) -> Result<TransactionEnum, TransactionErr> {
        let balance = try_tx_s!(self.my_spendable_balance().compat().await);
        let balance = try_tx_s!(wei_from_big_decimal(&balance, self.utxo.decimals));

        // Check the balance to avoid unnecessary burning of gas
        if balance < value {
            return TX_PLAIN_ERR!("Balance {} is less than value {}", balance, value);
        }

        let outputs = try_tx_s!(
            self.generate_swap_payment_outputs(
                balance,
                id,
                value,
                time_lock,
                secret_hash,
                receiver_addr,
                swap_contract_address,
            )
            .await
        );

        self.send_contract_calls_saving(outputs, save).await
    }

    /// Claims the payment `payment_tx` with `secret`. `check` says what the read of the payment before the claim
    /// rests on (CRD ch.51 §51.6G R100).
    pub async fn spend_hash_time_locked_payment(
        &self,
        payment_tx: UtxoTx,
        swap_contract_address: H160,
        secret: Vec<u8>,
        check: ClaimCheck,
    ) -> Result<TransactionEnum, TransactionErr> {
        self.spend_hash_time_locked_payment_at_gas_step(payment_tx, swap_contract_address, secret, check, None)
            .await
    }

    /// [`Qrc20Coin::spend_hash_time_locked_payment`] with the claim's gas limit raised by `step` (CRD ch.51 §51.6L
    /// R130 item 10); `None` keeps the fixed claim limit [`QRC20_GAS_LIMIT_DEFAULT`].
    pub async fn spend_hash_time_locked_payment_at_gas_step(
        &self,
        payment_tx: UtxoTx,
        swap_contract_address: H160,
        secret: Vec<u8>,
        check: ClaimCheck,
        step: Option<ClaimGasStep>,
    ) -> Result<TransactionEnum, TransactionErr> {
        let agreed = match check {
            ClaimCheck::AgreedPaymentState => self.agreed_swap_reads(),
            ClaimCheck::SecretAlreadyProven => None,
        };
        let (details, status) = match agreed {
            Some((policy, client)) => try_tx_s!(
                self.agreed_payment_of_tx(&policy, &client, &payment_tx, &swap_contract_address)
                    .await
            ),
            None => {
                let details = try_tx_s!(self.erc20_payment_details_from_tx(&payment_tx).await);
                let status = try_tx_s!(
                    self.payment_status(&swap_contract_address, details.swap_id.clone())
                        .await
                );
                (details, status)
            },
        };
        let Erc20PaymentDetails {
            swap_id, value, sender, ..
        } = details;
        if status != eth::PAYMENT_STATE_SENT.into() {
            return TX_PLAIN_ERR!("Payment state is not PAYMENT_STATE_SENT, got {}", status);
        }

        let gas_limit = step.map_or(QRC20_GAS_LIMIT_DEFAULT, |step| step.limit(QRC20_GAS_LIMIT_DEFAULT));
        let spend_output = try_tx_s!(self.receiver_spend_output_with_gas_limit(
            &swap_contract_address,
            swap_id,
            value,
            secret,
            sender,
            gas_limit
        ));
        self.send_contract_calls(vec![spend_output]).await
    }

    pub async fn refund_hash_time_locked_payment(
        &self,
        swap_contract_address: H160,
        payment_tx: UtxoTx,
    ) -> Result<TransactionEnum, TransactionErr> {
        // CRD ch.51 §51.6G R100: a refund rests on the payment being not spent, which two servers must agree on.
        let (details, status) = match self.agreed_swap_reads() {
            Some((policy, client)) => try_tx_s!(
                self.agreed_payment_of_tx(&policy, &client, &payment_tx, &swap_contract_address)
                    .await
            ),
            None => {
                let details = try_tx_s!(self.erc20_payment_details_from_tx(&payment_tx).await);
                let status = try_tx_s!(
                    self.payment_status(&swap_contract_address, details.swap_id.clone())
                        .await
                );
                (details, status)
            },
        };
        let Erc20PaymentDetails {
            swap_id,
            value,
            receiver,
            secret_hash,
            ..
        } = details;
        if status != eth::PAYMENT_STATE_SENT.into() {
            return TX_PLAIN_ERR!("Payment state is not PAYMENT_STATE_SENT, got {}", status);
        }

        let refund_output =
            try_tx_s!(self.sender_refund_output(&swap_contract_address, swap_id, value, secret_hash, receiver));
        self.send_contract_calls(vec![refund_output]).await
    }

    /// Validates the counterparty's payment `payment_tx`. `wait_until` (UNIX seconds) bounds the retries of the
    /// payment read under an adopted swap-evidence policy (CRD ch.51 §51.6G R100); the read is made at least once.
    #[allow(clippy::too_many_arguments)]
    pub async fn validate_payment(
        &self,
        payment_tx: UtxoTx,
        time_lock: u32,
        sender: H160,
        secret_hash: Vec<u8>,
        amount: BigDecimal,
        expected_swap_contract_address: H160,
        wait_until: u64,
    ) -> Result<(), String> {
        let expected_swap_id = qrc20_swap_id(time_lock, &secret_hash);
        // CRD ch.51 §51.6G R100: the payment's state and its receipt are what two servers agree on, or what the
        // trusted server shows. An undetermined read is an error, never "valid".
        let agreed_details = match self.agreed_swap_reads() {
            Some((policy, client)) => {
                let read = try_s!(
                    self.agreed_payment_read(
                        &policy,
                        &client,
                        &payment_tx,
                        &expected_swap_contract_address,
                        &expected_swap_id,
                        wait_until,
                    )
                    .await
                );
                if read.state != eth::PAYMENT_STATE_SENT.into() {
                    return ERR!("Payment state is not PAYMENT_STATE_SENT, got {}", read.state);
                }
                Some(read.details)
            },
            None => {
                let status = try_s!(
                    self.payment_status(&expected_swap_contract_address, expected_swap_id.clone())
                        .await
                );
                if status != eth::PAYMENT_STATE_SENT.into() {
                    return ERR!("Payment state is not PAYMENT_STATE_SENT, got {}", status);
                }
                None
            },
        };

        let expected_call_bytes = {
            let expected_value = try_s!(wei_from_big_decimal(&amount, self.utxo.decimals));
            let my_address = try_s!(self.utxo.derivation_method.iguana_or_err()).clone();
            let expected_receiver = try_s!(qtum::contract_addr_from_utxo_addr(my_address));
            try_s!(self.erc20_payment_call_bytes(
                expected_swap_id,
                expected_value,
                time_lock,
                &secret_hash,
                expected_receiver
            ))
        };

        let erc20_payment = match agreed_details {
            Some(details) => try_s!(details),
            None => try_s!(self.erc20_payment_details_from_tx(&payment_tx).await),
        };
        // CRD ch.51 R72A: the `secret_hash` slot of the payment is compared with the value derived from the shared one.
        eth::check_payment_secret_hash_arg(&Token::FixedBytes(erc20_payment.secret_hash.clone()), &secret_hash)?;
        if erc20_payment.contract_call_bytes != expected_call_bytes {
            return ERR!(
                "Unexpected 'erc20Payment' contract call bytes: {:?}",
                erc20_payment.contract_call_bytes
            );
        }

        if sender != erc20_payment.sender {
            return ERR!("Payment tx was sent from wrong address, expected {:?}", sender);
        }

        if expected_swap_contract_address != erc20_payment.swap_contract_address {
            return ERR!(
                "Payment tx was sent to wrong address, expected {:?}",
                expected_swap_contract_address
            );
        }

        Ok(())
    }

    pub async fn validate_fee_impl(
        &self,
        fee_tx_hash: H256Json,
        fee_addr: H160,
        expected_value: U256,
        min_block_number: u64,
    ) -> Result<(), String> {
        let verbose_tx = try_s!(
            self.utxo
                .rpc_client
                .get_verbose_transaction(&fee_tx_hash)
                .compat()
                .await
        );
        let conf_before_block = utxo_common::is_tx_confirmed_before_block(self, &verbose_tx, min_block_number);
        if try_s!(conf_before_block.await) {
            return ERR!(
                "Fee tx {:?} confirmed before min_block {}",
                verbose_tx,
                min_block_number,
            );
        }
        let qtum_tx: UtxoTx = try_s!(deserialize(verbose_tx.hex.as_slice()).map_err(|e| ERRL!("{:?}", e)));

        // The transaction could not being mined, just check the transfer tokens.
        let output = qtum_tx
            .outputs
            .first()
            .ok_or(ERRL!("Provided dex fee tx {:?} has no outputs", qtum_tx))?;
        let script_pubkey: Script = output.script_pubkey.clone().into();

        let (receiver, value) = match transfer_call_details_from_script_pubkey(&script_pubkey) {
            Ok((rec, val)) => (rec, val),
            Err(e) => return ERR!("Provided dex fee tx {:?} is incorrect: {}", qtum_tx, e),
        };

        if receiver != fee_addr {
            return ERR!(
                "QRC20 Fee tx was sent to wrong address {:?}, expected {:?}",
                receiver,
                fee_addr
            );
        }

        if value < expected_value {
            return ERR!("QRC20 Fee tx value {} is less than expected {}", value, expected_value);
        }

        let token_addr = try_s!(extract_contract_addr_from_script(&script_pubkey));
        if token_addr != self.contract_address {
            return ERR!(
                "QRC20 Fee tx {:?} called wrong smart contract, expected {:?}",
                qtum_tx,
                self.contract_address
            );
        }

        Ok(())
    }

    /// The spend of the payment `tx`. `own_payment` is set for the node's own payment, whose "not spent" leads toward
    /// the send of its refund.
    pub async fn search_for_swap_tx_spend(
        &self,
        time_lock: u32,
        secret_hash: Vec<u8>,
        tx: UtxoTx,
        search_from_block: u64,
        own_payment: bool,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        // CRD ch.51 §51.6G R100: under an adopted swap-evidence policy the decision is read from single servers, each
        // at its own tip; "not spent" then needs two agreeing servers, or the trusted one.
        if let Some((policy, client)) = self.agreed_swap_reads() {
            let expected_swap_id = qrc20_swap_id(time_lock, &secret_hash);
            let secret_hash = try_s!(eth::contract_secret_hash(&secret_hash));
            return self
                .agreed_swap_tx_spend(
                    &policy,
                    &client,
                    &tx,
                    Some(&expected_swap_id),
                    &secret_hash,
                    search_from_block,
                    own_payment,
                )
                .await;
        }
        let tx_hash = tx.hash().reversed().into();
        let verbose_tx = try_s!(self.utxo.rpc_client.get_verbose_transaction(&tx_hash).compat().await);
        if verbose_tx.confirmations < 1 {
            return ERR!("'erc20Payment' was not confirmed yet. Please wait for at least one confirmation");
        }

        let Erc20PaymentDetails {
            swap_id,
            receiver,
            sender,
            swap_contract_address,
            ..
        } = try_s!(self.erc20_payment_details_from_tx(&tx).await);
        let expected_swap_id = qrc20_swap_id(time_lock, &secret_hash);
        if expected_swap_id != swap_id {
            return ERR!("Unexpected swap_id {}", hex::encode(swap_id));
        }
        // CRD ch.51 R72A: the contract checks a spend against the derived value, so the spend search does too.
        let secret_hash = try_s!(eth::contract_secret_hash(&secret_hash));

        // First try to find a 'receiverSpend' contract call.
        let spend_txs = try_s!(self.receiver_spend_transactions(receiver, search_from_block).await);
        let expected_spend = ExpectedSwapEvent::ReceiverSpent {
            secret_hash: &secret_hash,
        };
        let found = try_s!(
            self.find_bound_swap_event_tx(spend_txs, &expected_spend, &expected_swap_id, &swap_contract_address)
                .await
        );
        if let Some(spent_tx) = found {
            return Ok(Some(FoundSwapTxSpend::Spent(TransactionEnum::UtxoTx(spent_tx))));
        }

        // Else try to find a 'senderRefund' contract call. CRD ch.51 §51.6E R89: the refund returns the tokens to the
        // payment's sender, so the candidates come from the sender's history, whoever of the two sides the node is.
        let refund_txs = try_s!(self.sender_refund_transactions(sender, search_from_block).await);
        let found = try_s!(
            self.find_bound_swap_event_tx(
                refund_txs,
                &ExpectedSwapEvent::SenderRefunded,
                &expected_swap_id,
                &swap_contract_address
            )
            .await
        );
        if let Some(refunded_tx) = found {
            return Ok(Some(FoundSwapTxSpend::Refunded(TransactionEnum::UtxoTx(refunded_tx))));
        }

        Ok(None)
    }

    pub async fn check_if_my_payment_sent_impl(
        &self,
        swap_contract_address: H160,
        swap_id: Vec<u8>,
        search_from_block: u64,
    ) -> Result<Option<TransactionEnum>, String> {
        // CRD ch.51 §51.6G R100: "not sent" and "sent" are what two servers agree on, or what the trusted one shows.
        if let Some((policy, client)) = self.agreed_swap_reads() {
            return self
                .agreed_payment_sent(&policy, &client, &swap_contract_address, &swap_id, search_from_block)
                .await;
        }
        let status = try_s!(self.payment_status(&swap_contract_address, swap_id.clone()).await);
        if status == eth::PAYMENT_STATE_UNINITIALIZED.into() {
            return Ok(None);
        };

        let my_address = try_s!(self.utxo.derivation_method.iguana_or_err()).clone();
        let sender = try_s!(qtum::contract_addr_from_utxo_addr(my_address));
        let erc20_payment_txs = try_s!(self.erc20_payment_transactions(sender, search_from_block).await);
        let found = erc20_payment_txs
            .into_iter()
            .find(|tx| find_swap_contract_call_with_swap_id(MutContractCallType::Erc20Payment, tx, &swap_id).is_some())
            .map(TransactionEnum::UtxoTx);
        match found {
            Some(tx) => Ok(Some(tx)),
            // CRD ch.39 R39.11.5A.7, D39.11.5A.1 (a): this point is reached only with a contract state other
            // than `Uninitialized` (checked above), so a history without the payment contradicts the state.
            None => ERR!(
                "Undetermined whether the payment was sent: the swap contract reports a payment for this swap, \
                 but no payment transaction was found in the token history from block {}",
                search_from_block
            ),
        }
    }

    pub fn extract_secret_impl(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        // CRD ch.51 R72A: the revealed secret is checked against the value derived from the shared `secret_hash`.
        let derived_secret_hash = try_s!(eth::contract_secret_hash(secret_hash));
        let secret_hash: &[u8] = &derived_secret_hash;
        let spend_tx: UtxoTx = try_s!(deserialize(spend_tx).map_err(|e| ERRL!("{:?}", e)));
        let spend_tx_hash: H256Json = spend_tx.hash().reversed().into();
        for output in spend_tx.outputs {
            let script_pubkey: Script = output.script_pubkey.into();
            let ReceiverSpendDetails { secret, .. } =
                match receiver_spend_call_details_from_script_pubkey(&script_pubkey) {
                    Ok(details) => details,
                    Err(e) => {
                        error!("{}", e);
                        // try to obtain the details from the next output
                        continue;
                    },
                };

            let actual_secret_hash = &*dhash160(&secret);
            if actual_secret_hash != secret_hash {
                warn!(
                    "invalid 'dhash160(secret)' {:?}, expected {:?}",
                    actual_secret_hash, secret_hash,
                );
                continue;
            }

            return Ok(secret);
        }

        ERR!("Couldn't obtain the 'secret' from {:?} tx", spend_tx_hash)
    }

    pub async fn wait_for_tx_spend_impl(
        &self,
        tx: UtxoTx,
        wait_until: u64,
        from_block: u64,
    ) -> Result<TransactionEnum, String> {
        // CRD ch.51 §51.6G R100: a claim that carries the swap's secret is taken from one server; nothing else ends
        // the wait.
        if let Some((policy, client)) = self.agreed_swap_reads() {
            return self
                .wait_for_agreed_payment_spend(&policy, &client, &tx, wait_until, from_block)
                .await;
        }
        let Erc20PaymentDetails {
            swap_id,
            receiver,
            secret_hash,
            swap_contract_address,
            ..
        } = try_s!(self.erc20_payment_details_from_tx(&tx).await);

        loop {
            // Try to find a 'receiverSpend' contract call.
            let spend_txs = try_s!(self.receiver_spend_transactions(receiver, from_block).await);
            let expected_spend = ExpectedSwapEvent::ReceiverSpent {
                secret_hash: &secret_hash,
            };
            let found = try_s!(
                self.find_bound_swap_event_tx(spend_txs, &expected_spend, &swap_id, &swap_contract_address)
                    .await
            );

            if let Some(spent_tx) = found {
                return Ok(TransactionEnum::UtxoTx(spent_tx));
            }

            if now_ms() / 1000 > wait_until {
                return ERR!("Waited too long until {} for {:?} to be spent ", wait_until, tx);
            }
            Timer::sleep(10.).await;
        }
    }

    pub async fn wait_for_confirmations_and_check_result(
        &self,
        qtum_tx: UtxoTx,
        confirmations: u64,
        requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Result<(), String> {
        let tx_hash = H256Json::from(qtum_tx.hash().reversed());
        try_s!(
            self.utxo
                .rpc_client
                .wait_for_confirmations(
                    tx_hash,
                    qtum_tx.expiry_height,
                    confirmations as u32,
                    requires_nota,
                    wait_until,
                    check_every
                )
                .compat()
                .await
        );
        // CRD ch.51 §51.6G R100: the one polled server ended the wait; the decision is then what two servers agree
        // on, or what the trusted server shows.
        if let Some((policy, client)) = self.agreed_swap_reads() {
            return self
                .agreed_confirmation(
                    &policy,
                    &client,
                    &qtum_tx,
                    confirmations,
                    requires_nota,
                    wait_until,
                    check_every,
                )
                .await;
        }
        let receipts = try_s!(self.utxo.rpc_client.get_transaction_receipts(&tx_hash).compat().await);
        swap_calls_completed(&qtum_tx, &receipts)
    }

    /// Generate `ContractCallOutput` outputs required to send a swap payment.
    /// If the wallet allowance is not enough we should set it to the wallet balance.
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_swap_payment_outputs(
        &self,
        my_balance: U256,
        id: Vec<u8>,
        value: U256,
        time_lock: u32,
        secret_hash: Vec<u8>,
        receiver_addr: H160,
        swap_contract_address: H160,
    ) -> UtxoRpcResult<Vec<ContractCallOutput>> {
        let allowance = self.allowance(swap_contract_address).await?;

        let mut outputs = Vec::with_capacity(3);
        // check if we should reset the allowance to 0 and raise this to the max available value (our balance)
        if allowance < value {
            if allowance > U256::zero() {
                // first reset the allowance to the 0
                outputs.push(
                    self.approve_output(swap_contract_address, 0.into())
                        .mm_err(Into::into)?,
                );
            }
            // set the allowance from 0 to `my_balance` after the previous output is executed
            outputs.push(
                self.approve_output(swap_contract_address, my_balance)
                    .mm_err(Into::into)?,
            );
        }

        // when this output is executed, the allowance will be sufficient already
        outputs.push(
            self.erc20_payment_output(
                id,
                value,
                time_lock,
                &secret_hash,
                receiver_addr,
                &swap_contract_address,
            )
            .mm_err(Into::into)?,
        );
        Ok(outputs)
    }

    pub async fn allowance(&self, spender: H160) -> UtxoRpcResult<U256> {
        let my_address = self
            .utxo
            .derivation_method
            .iguana_or_err()
            .mm_err(|e| UtxoRpcError::Internal(e.to_string()))?;
        let tokens = self
            .utxo
            .rpc_client
            .rpc_contract_call(ViewContractCallType::Allowance, &self.contract_address, &[
                Token::Address(
                    qtum::contract_addr_from_utxo_addr(my_address.clone())
                        .mm_err(|e| UtxoRpcError::Internal(e.to_string()))?,
                ),
                Token::Address(spender),
            ])
            .compat()
            .await?;

        match tokens.first() {
            Some(Token::Uint(number)) => Ok(*number),
            Some(_) => {
                let error = format!(r#"Expected U256 as "allowance" result but got {:?}"#, tokens);
                MmError::err(UtxoRpcError::InvalidResponse(error))
            },
            None => {
                let error = r#"Expected U256 as "allowance" result but got nothing"#.to_owned();
                MmError::err(UtxoRpcError::InvalidResponse(error))
            },
        }
    }

    /// Get payment status by `swap_id`.
    /// Do not use self swap_contract_address, because it could be updated during restart.
    async fn payment_status(&self, swap_contract_address: &H160, swap_id: Vec<u8>) -> Result<U256, String> {
        let decoded = try_s!(
            self.utxo
                .rpc_client
                .rpc_contract_call(ViewContractCallType::Payments, swap_contract_address, &[
                    Token::FixedBytes(swap_id)
                ])
                .compat()
                .await
        );
        if decoded.len() < 3 {
            return ERR!(
                "Expected at least 3 tokens in \"payments\" call, found {}",
                decoded.len()
            );
        }

        match decoded[2] {
            Token::Uint(state) => Ok(state),
            _ => ERR!("Payment status must be uint, got {:?}", decoded[2]),
        }
    }

    /// Generate a UTXO output with a script_pubkey that calls standard QRC20 `approve` function.
    pub fn approve_output(&self, spender: H160, amount: U256) -> Qrc20AbiResult<ContractCallOutput> {
        let function = eth::ERC20_CONTRACT.function("approve")?;
        let params = function.encode_input(&[Token::Address(spender), Token::Uint(amount)])?;

        let gas_limit = QRC20_GAS_LIMIT_DEFAULT;
        let gas_price = QRC20_GAS_PRICE_DEFAULT;
        let script_pubkey =
            generate_contract_call_script_pubkey(&params, gas_limit, gas_price, self.contract_address.as_bytes())?
                .to_bytes();

        Ok(ContractCallOutput {
            value: OUTPUT_QTUM_AMOUNT,
            script_pubkey,
            gas_limit,
            gas_price,
        })
    }

    /// Generate a UTXO output with a script_pubkey that calls EtomicSwap `erc20Payment` function.
    fn erc20_payment_output(
        &self,
        id: Vec<u8>,
        value: U256,
        time_lock: u32,
        secret_hash: &[u8],
        receiver_addr: H160,
        swap_contract_address: &H160,
    ) -> Qrc20AbiResult<ContractCallOutput> {
        let params = self.erc20_payment_call_bytes(id, value, time_lock, secret_hash, receiver_addr)?;

        let gas_limit = QRC20_PAYMENT_GAS_LIMIT;
        let gas_price = QRC20_GAS_PRICE_DEFAULT;
        let script_pubkey = generate_contract_call_script_pubkey(
            &params, // params of the function
            gas_limit,
            gas_price,
            swap_contract_address.as_bytes(), // address of the contract which function will be called
        )?
        .to_bytes();

        Ok(ContractCallOutput {
            value: OUTPUT_QTUM_AMOUNT,
            script_pubkey,
            gas_limit,
            gas_price,
        })
    }

    /// The `erc20Payment` call bytes of a payment for the shared `secret_hash`. The swap contract's `bytes20` slot
    /// carries the value derived from it (CRD ch.51 R72A): the shared value unchanged when it has 20 bytes,
    /// `RIPEMD160` of it when it has 32. `id` is the swap id, computed by the caller over the shared value. Both
    /// the payment build and the payment validation take their bytes from here.
    pub(super) fn erc20_payment_call_bytes(
        &self,
        id: Vec<u8>,
        value: U256,
        time_lock: u32,
        secret_hash: &[u8],
        receiver_addr: H160,
    ) -> Qrc20AbiResult<Vec<u8>> {
        let contract_hash =
            eth::contract_secret_hash(secret_hash).map_err(|e| MmError::new(Qrc20AbiError::InvalidParams(e)))?;
        let function = eth::SWAP_CONTRACT.function("erc20Payment")?;
        Ok(function.encode_input(&[
            Token::FixedBytes(id),
            Token::Uint(value),
            Token::Address(self.contract_address),
            Token::Address(receiver_addr),
            Token::FixedBytes(contract_hash.to_vec()),
            Token::Uint(U256::from(time_lock)),
        ])?)
    }

    /// Generate a UTXO output with a script_pubkey that calls EtomicSwap `receiverSpend` function.
    pub fn receiver_spend_output(
        &self,
        swap_contract_address: &H160,
        id: Vec<u8>,
        value: U256,
        secret: Vec<u8>,
        sender_addr: H160,
    ) -> Qrc20AbiResult<ContractCallOutput> {
        self.receiver_spend_output_with_gas_limit(
            swap_contract_address,
            id,
            value,
            secret,
            sender_addr,
            QRC20_GAS_LIMIT_DEFAULT,
        )
    }

    /// [`Qrc20Coin::receiver_spend_output`] with the given gas limit (CRD ch.51 §51.6L R130 item 10).
    pub(super) fn receiver_spend_output_with_gas_limit(
        &self,
        swap_contract_address: &H160,
        id: Vec<u8>,
        value: U256,
        secret: Vec<u8>,
        sender_addr: H160,
        gas_limit: u64,
    ) -> Qrc20AbiResult<ContractCallOutput> {
        let function = eth::SWAP_CONTRACT.function("receiverSpend")?;
        let params = function.encode_input(&[
            Token::FixedBytes(id),
            Token::Uint(value),
            Token::FixedBytes(secret),
            Token::Address(self.contract_address),
            Token::Address(sender_addr),
        ])?;

        let gas_price = QRC20_GAS_PRICE_DEFAULT;
        let script_pubkey = generate_contract_call_script_pubkey(
            &params, // params of the function
            gas_limit,
            gas_price,
            swap_contract_address.as_bytes(), // address of the contract which function will be called
        )?
        .to_bytes();

        Ok(ContractCallOutput {
            value: OUTPUT_QTUM_AMOUNT,
            script_pubkey,
            gas_limit,
            gas_price,
        })
    }

    pub fn sender_refund_output(
        &self,
        swap_contract_address: &H160,
        id: Vec<u8>,
        value: U256,
        secret_hash: Vec<u8>,
        receiver: H160,
    ) -> Qrc20AbiResult<ContractCallOutput> {
        let function = eth::SWAP_CONTRACT.function("senderRefund")?;

        let params = function.encode_input(&[
            Token::FixedBytes(id),
            Token::Uint(value),
            Token::FixedBytes(secret_hash),
            Token::Address(self.contract_address),
            Token::Address(receiver),
        ])?;

        let gas_limit = QRC20_GAS_LIMIT_DEFAULT;
        let gas_price = QRC20_GAS_PRICE_DEFAULT;
        let script_pubkey = generate_contract_call_script_pubkey(
            &params, // params of the function
            gas_limit,
            gas_price,
            swap_contract_address.as_bytes(), // address of the contract which function will be called
        )?
        .to_bytes();

        Ok(ContractCallOutput {
            value: OUTPUT_QTUM_AMOUNT,
            script_pubkey,
            gas_limit,
            gas_price,
        })
    }

    /// Get `erc20Payment` contract call details.
    /// Note returns an error if the contract call was excepted.
    async fn erc20_payment_details_from_tx(&self, qtum_tx: &UtxoTx) -> Result<Erc20PaymentDetails, String> {
        let tx_hash: H256Json = qtum_tx.hash().reversed().into();
        let receipts = try_s!(self.utxo.rpc_client.get_transaction_receipts(&tx_hash).compat().await);
        self.erc20_payment_details_from_receipts(qtum_tx, receipts)
    }

    /// The `erc20Payment` call details of `qtum_tx` with the `receipts` a node returned for it.
    /// Note returns an error if the contract call was excepted.
    pub(super) fn erc20_payment_details_from_receipts(
        &self,
        qtum_tx: &UtxoTx,
        receipts: Vec<TxReceipt>,
    ) -> Result<Erc20PaymentDetails, String> {
        let tx_hash: H256Json = qtum_tx.hash().reversed().into();

        for receipt in receipts {
            let output = try_s!(qtum_tx
                .outputs
                .get(receipt.output_index as usize)
                .ok_or(ERRL!("TxReceipt::output_index out of bounds")));
            let script_pubkey: Script = output.script_pubkey.clone().into();
            if !is_contract_call(&script_pubkey) {
                continue;
            }

            let contract_call_bytes = try_s!(extract_contract_call_from_script(&script_pubkey));

            let call_type = try_s!(MutContractCallType::from_script_pubkey(&contract_call_bytes));
            match call_type {
                Some(MutContractCallType::Erc20Payment) => (),
                _ => continue, // skip non-erc20Payment contract calls
            }

            try_s!(check_if_contract_call_completed(&receipt));

            let function = try_s!(eth::SWAP_CONTRACT.function("erc20Payment"));
            let decoded = try_s!(function.decode_input(&contract_call_bytes[4..]));

            let mut decoded = decoded.into_iter();

            let swap_id = match decoded.next() {
                Some(Token::FixedBytes(id)) => id,
                Some(token) => return ERR!("Payment tx 'swap_id' arg is invalid, found {:?}", token),
                None => return ERR!("Couldn't find 'swap_id' in erc20Payment call"),
            };

            let value = match decoded.next() {
                Some(Token::Uint(value)) => value,
                Some(token) => return ERR!("Payment tx 'value' arg is invalid, found {:?}", token),
                None => return ERR!("Couldn't find 'value' in erc20Payment call"),
            };

            let token_address = match decoded.next() {
                Some(Token::Address(addr)) => addr,
                Some(token) => return ERR!("Payment tx 'token_address' arg is invalid, found {:?}", token),
                None => return ERR!("Couldn't find 'token_address' in erc20Payment call"),
            };

            let receiver = match decoded.next() {
                Some(Token::Address(addr)) => addr,
                Some(token) => return ERR!("Payment tx 'receiver' arg is invalid, found {:?}", token),
                None => return ERR!("Couldn't find 'receiver' in erc20Payment call"),
            };

            let secret_hash = match decoded.next() {
                Some(Token::FixedBytes(hash)) => hash,
                Some(token) => return ERR!("Payment tx 'secret_hash' arg is invalid, found {:?}", token),
                None => return ERR!("Couldn't find 'secret_hash' in erc20Payment call"),
            };

            let timelock = match decoded.next() {
                Some(Token::Uint(t)) => t,
                Some(token) => return ERR!("Payment tx 'timelock' arg is invalid, found {:?}", token),
                None => return ERR!("Couldn't find 'timelock' in erc20Payment call"),
            };

            // check if there is no arguments more
            if let Some(token) = decoded.next() {
                return ERR!("Unexpected additional arg {:?}", token);
            }

            let mut events = try_s!(transfer_events_from_receipt(&receipt)).into_iter();
            let event = match events.next() {
                Some(e) => e,
                None => return ERR!("Couldn't find 'Transfer' event from logs"),
            };
            // check if the erc20Payment emitted only one Transfer event
            if events.next().is_some() {
                return ERR!("'erc20Payment' should emit only one 'Transfer' event");
            }

            if event.contract_address != self.contract_address {
                return ERR!(
                    "Unexpected token address {:#02x} in 'Transfer' event, expected {:#02x}",
                    event.contract_address,
                    self.contract_address
                );
            }
            if event.amount != value {
                return ERR!(
                    "Unexpected amount {} in 'Transfer' event, expected {}",
                    event.amount,
                    value
                );
            }

            let contract_address_from_script = try_s!(extract_contract_addr_from_script(&script_pubkey));
            // `erc20Payment` function should emit a `Transfer` event where the receiver is the swap contract
            if event.receiver != contract_address_from_script {
                return ERR!(
                    "Contract address {:#02x} from script pubkey and receiver {:#02x} in 'Transfer' event are different",
                    contract_address_from_script,
                    event.receiver
                );
            }

            return Ok(Erc20PaymentDetails {
                output_index: receipt.output_index,
                swap_id,
                value,
                token_address,
                swap_contract_address: contract_address_from_script,
                sender: event.sender,
                receiver,
                secret_hash,
                timelock,
                contract_call_bytes,
            });
        }
        ERR!("Couldn't find erc20Payment contract call in {:?} tx", tx_hash)
    }

    /// Gets transactions emitted `ReceiverSpent` events from etomic swap smart contract since `from_block`
    async fn receiver_spend_transactions(&self, receiver: H160, from_block: u64) -> Result<Vec<UtxoTx>, String> {
        self.transactions_emitted_swap_event(QRC20_RECEIVER_SPENT_TOPIC, receiver, from_block)
            .await
    }

    /// Gets transactions emitted `SenderRefunded` events from etomic swap smart contract since `from_block`
    async fn sender_refund_transactions(&self, sender: H160, from_block: u64) -> Result<Vec<UtxoTx>, String> {
        self.transactions_emitted_swap_event(QRC20_SENDER_REFUNDED_TOPIC, sender, from_block)
            .await
    }

    /// Gets transactions emitted `PaymentSent` events from etomic swap smart contract since `from_block`
    async fn erc20_payment_transactions(&self, sender: H160, from_block: u64) -> Result<Vec<UtxoTx>, String> {
        self.transactions_emitted_swap_event(QRC20_PAYMENT_SENT_TOPIC, sender, from_block)
            .await
    }

    /// Gets transactions emitted the specified events from etomic swap smart contract since `from_block`.
    /// `event_topic` is an event first and once topic in logs.
    /// `caller_address` is who called etomic swap smart contract functions that emitted the specified event.
    async fn transactions_emitted_swap_event(
        &self,
        event_topic: &str,
        caller_address: H160,
        from_block: u64,
    ) -> Result<Vec<UtxoTx>, String> {
        let receipts = try_s!(
            TransferHistoryBuilder::new(self.clone())
                .from_block(from_block)
                .address(caller_address)
                .build()
                .await
        );

        let mut txs = Vec::with_capacity(receipts.len());
        for receipt in receipts {
            let swap_event_emitted = receipt.log.iter().any(|log| is_swap_event_log(event_topic, log));
            if !swap_event_emitted {
                continue;
            }

            let verbose_tx = try_s!(
                self.utxo
                    .rpc_client
                    .get_verbose_transaction(&receipt.transaction_hash)
                    .compat()
                    .await
            );
            let tx = try_s!(deserialize(verbose_tx.hex.as_slice()).map_err(|e| ERRL!("{:?}", e)));
            txs.push(tx);
        }
        Ok(txs)
    }

    /// The first candidate transaction that is the spend (refund) of the swap `swap_id`: its matched call is bound to
    /// its own receipt by [`bound_swap_event_output`] (CRD ch.51 §51.6E R89). A candidate that fails is skipped.
    async fn find_bound_swap_event_tx(
        &self,
        candidates: Vec<UtxoTx>,
        expected: &ExpectedSwapEvent<'_>,
        swap_id: &[u8],
        swap_contract: &H160,
    ) -> Result<Option<UtxoTx>, String> {
        for candidate in candidates {
            let tx_hash: H256Json = candidate.hash().reversed().into();
            // The node is asked for the receipts only of a transaction that holds the swap's call.
            if !holds_swap_call(&candidate, expected, swap_id) {
                debug!(
                    "Skip the tx {:?} as {}: no '{}' call of the swap in the transaction",
                    tx_hash,
                    expected.name(),
                    expected.name()
                );
                continue;
            }
            let receipts = try_s!(self.utxo.rpc_client.get_transaction_receipts(&tx_hash).compat().await);
            match bound_swap_event_output(&candidate, &receipts, expected, swap_id, swap_contract) {
                Ok(_) => return Ok(Some(candidate)),
                Err(reason) => debug!("Skip the tx {:?} as {}: {}", tx_hash, expected.name(), reason),
            }
        }
        Ok(None)
    }
}

/// Whether every swap contract call of `qtum_tx` (`erc20Payment`, `receiverSpend`, `senderRefund`) that `receipts`
/// cover completed.
///
/// A receipt is the chain's record of a mined transaction, so a swap contract call whose receipt has an `excepted`
/// value other than none is a mined transaction that failed: its error carries the marker of
/// [`crate::swap_evidence::mined_and_failed`] (CRD ch.51 §51.6L R136). Every other refusal carries no marker.
pub(super) fn swap_calls_completed(qtum_tx: &UtxoTx, receipts: &[TxReceipt]) -> Result<(), String> {
    for receipt in receipts {
        let output = try_s!(qtum_tx
            .outputs
            .get(receipt.output_index as usize)
            .ok_or(ERRL!("TxReceipt::output_index out of bounds")));
        let script_pubkey: Script = output.script_pubkey.clone().into();
        if !is_contract_call(&script_pubkey) {
            continue;
        }

        let contract_call_bytes = try_s!(extract_contract_call_from_script(&script_pubkey));

        let call_type = try_s!(MutContractCallType::from_script_pubkey(&contract_call_bytes));
        match call_type {
            Some(MutContractCallType::Erc20Payment)
            | Some(MutContractCallType::ReceiverSpend)
            | Some(MutContractCallType::SenderRefund) => (),
            _ => continue, // skip not etomic swap contract calls
        }

        if let Err(e) = check_if_contract_call_completed(receipt) {
            let tx_hash = H256Json::from(qtum_tx.hash().reversed());
            return ERR!(
                "{} ({})",
                crate::swap_evidence::mined_and_failed(&format!("{:02x}", tx_hash)),
                e
            );
        }
    }

    Ok(())
}

/// Get `Transfer` events details from [`TxReceipt::logs`].
fn transfer_events_from_receipt(receipt: &TxReceipt) -> Result<Vec<TransferEventDetails>, String> {
    receipt
        .log
        .iter()
        .filter_map(|log_entry| {
            // Transfer event has at least 3 topics
            if log_entry.topics.len() < 3 {
                return None;
            }

            // the first topic is a type of event
            // https://github.com/qtumproject/qtum-electrum/blob/v4.0.2/electrum/wallet.py#L2101
            if log_entry.topics.first().unwrap() != QRC20_TRANSFER_TOPIC {
                return None;
            }

            Some(transfer_event_from_log(log_entry))
        })
        .collect()
}

/// Get `transfer` contract call details from script pubkey.
/// Result - (receiver, amount).
fn transfer_call_details_from_script_pubkey(script_pubkey: &Script) -> Result<(H160, U256), String> {
    if !is_contract_call(script_pubkey) {
        return ERR!("Expected 'transfer' contract call");
    }

    let contract_call_bytes = try_s!(extract_contract_call_from_script(script_pubkey));
    let call_type = try_s!(MutContractCallType::from_script_pubkey(&contract_call_bytes));
    match call_type {
        Some(MutContractCallType::Transfer) => (),
        _ => return ERR!("Expected 'transfer' contract call"),
    }

    let function = try_s!(eth::ERC20_CONTRACT.function("transfer"));
    let decoded = try_s!(function.decode_input(&contract_call_bytes[4..]));
    let mut decoded = decoded.into_iter();

    let receiver = match decoded.next() {
        Some(Token::Address(addr)) => addr,
        Some(token) => return ERR!("Transfer 'receiver' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'receiver' in 'transfer' call"),
    };

    let value = match decoded.next() {
        Some(Token::Uint(value)) => value,
        Some(token) => return ERR!("Transfer 'value' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'value' in 'transfer' call"),
    };

    Ok((receiver, value))
}

/// Get `receiverSpend` contract call details from script pubkey.
pub fn receiver_spend_call_details_from_script_pubkey(script_pubkey: &Script) -> Result<ReceiverSpendDetails, String> {
    if !is_contract_call(script_pubkey) {
        return ERR!("Expected 'receiverSpend' contract call");
    }

    let contract_call_bytes = try_s!(extract_contract_call_from_script(script_pubkey));
    let call_type = try_s!(MutContractCallType::from_script_pubkey(&contract_call_bytes));
    match call_type {
        Some(MutContractCallType::ReceiverSpend) => (),
        _ => return ERR!("Expected 'receiverSpend' contract call"),
    }

    let function = try_s!(eth::SWAP_CONTRACT.function("receiverSpend"));
    let decoded = try_s!(function.decode_input(&contract_call_bytes[4..]));
    let mut decoded = decoded.into_iter();

    let swap_id = match decoded.next() {
        Some(Token::FixedBytes(id)) => id,
        Some(token) => return ERR!("Payment tx 'swap_id' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'swap_id' in erc20Payment call"),
    };

    let value = match decoded.next() {
        Some(Token::Uint(value)) => value,
        Some(token) => return ERR!("Payment tx 'value' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'value' in erc20Payment call"),
    };

    let secret = match decoded.next() {
        Some(Token::FixedBytes(hash)) => hash,
        Some(token) => return ERR!("Payment tx 'secret_hash' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'secret_hash' in erc20Payment call"),
    };

    let token_address = match decoded.next() {
        Some(Token::Address(addr)) => addr,
        Some(token) => return ERR!("Payment tx 'token_address' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'token_address' in erc20Payment call"),
    };

    let sender = match decoded.next() {
        Some(Token::Address(addr)) => addr,
        Some(token) => return ERR!("Payment tx 'receiver' arg is invalid, found {:?}", token),
        None => return ERR!("Couldn't find 'receiver' in erc20Payment call"),
    };

    Ok(ReceiverSpendDetails {
        swap_id,
        value,
        secret,
        token_address,
        sender,
    })
}

/// The swap event a spend or a refund candidate has to carry, with what the matched call has to carry.
pub(super) enum ExpectedSwapEvent<'a> {
    /// A `receiverSpend` call whose secret hashes to `secret_hash`; the event is `ReceiverSpent`.
    ReceiverSpent { secret_hash: &'a [u8] },
    /// A `senderRefund` call; the event is `SenderRefunded`.
    SenderRefunded,
}

impl ExpectedSwapEvent<'_> {
    pub(super) fn topic(&self) -> &'static str {
        match self {
            ExpectedSwapEvent::ReceiverSpent { .. } => QRC20_RECEIVER_SPENT_TOPIC,
            ExpectedSwapEvent::SenderRefunded => QRC20_SENDER_REFUNDED_TOPIC,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            ExpectedSwapEvent::ReceiverSpent { .. } => "receiverSpend",
            ExpectedSwapEvent::SenderRefunded => "senderRefund",
        }
    }

    /// The swap id of the call in `script_pubkey` when it is the expected call with the expected secret hash.
    fn call_swap_id(&self, script_pubkey: &Script) -> Result<Vec<u8>, String> {
        match self {
            ExpectedSwapEvent::ReceiverSpent { secret_hash } => {
                let ReceiverSpendDetails { swap_id, secret, .. } =
                    receiver_spend_call_details_from_script_pubkey(script_pubkey)?;
                let actual_secret_hash = &*dhash160(&secret);
                if actual_secret_hash != *secret_hash {
                    return ERR!(
                        "invalid 'dhash160(secret)' {:?}, expected {:?}",
                        actual_secret_hash,
                        secret_hash
                    );
                }
                Ok(swap_id)
            },
            ExpectedSwapEvent::SenderRefunded => {
                if !is_contract_call(script_pubkey) {
                    return ERR!("Expected 'senderRefund' contract call");
                }
                let contract_call_bytes = try_s!(extract_contract_call_from_script(script_pubkey));
                match try_s!(MutContractCallType::from_script_pubkey(&contract_call_bytes)) {
                    Some(MutContractCallType::SenderRefund) => (),
                    _ => return ERR!("Expected 'senderRefund' contract call"),
                }
                let function = try_s!(eth::SWAP_CONTRACT.function("senderRefund"));
                let decoded = try_s!(function.decode_input(&contract_call_bytes[4..]));
                match decoded.into_iter().next() {
                    Some(Token::FixedBytes(id)) => Ok(id),
                    Some(token) => ERR!("'swap_id' arg is invalid, found {:?}", token),
                    None => ERR!("Couldn't find 'swap_id' in senderRefund call"),
                }
            },
        }
    }
}

/// Whether `log` is the swap event of `expected`, emitted by `swap_contract` for the swap `swap_id`. The data of
/// both events starts with the swap id.
fn is_bound_swap_event_log(
    expected: &ExpectedSwapEvent<'_>,
    swap_id: &[u8],
    swap_contract: &H160,
    log: &LogEntry,
) -> bool {
    if !is_swap_event_log(expected.topic(), log) {
        return false;
    }
    if !matches!(log.parse_address(), Ok(emitter) if emitter == *swap_contract) {
        return false;
    }
    let data = log.data.strip_prefix("0x").unwrap_or(&log.data);
    matches!(hex::decode(data), Ok(data) if data.starts_with(swap_id))
}

/// Whether an output of `tx` is the call of `expected` for the swap `swap_id` (for a spend, with the expected secret
/// hash). It reads the transaction only; [`bound_swap_event_output`] binds the call to its receipt.
pub(super) fn holds_swap_call(tx: &UtxoTx, expected: &ExpectedSwapEvent<'_>, swap_id: &[u8]) -> bool {
    tx.outputs.iter().any(|output| {
        let script_pubkey: Script = output.script_pubkey.clone().into();
        matches!(expected.call_swap_id(&script_pubkey), Ok(id) if id == swap_id)
    })
}

/// The index of the first output of `tx` that is the call of `expected` for the swap `swap_id` and is bound to its own
/// receipt (CRD ch.51 §51.6E R89): the call is made to `swap_contract`, the receipt of that very output is not
/// excepted, and holds the event of `expected` emitted by `swap_contract`. The error lists why each output that holds
/// the expected call was refused.
pub(super) fn bound_swap_event_output(
    tx: &UtxoTx,
    receipts: &[TxReceipt],
    expected: &ExpectedSwapEvent<'_>,
    swap_id: &[u8],
    swap_contract: &H160,
) -> Result<usize, String> {
    let mut reasons = Vec::new();
    for (output_idx, output) in tx.outputs.iter().enumerate() {
        let script_pubkey: Script = output.script_pubkey.clone().into();
        match expected.call_swap_id(&script_pubkey) {
            Ok(id) if id == swap_id => (),
            // not the expected call of this swap
            _ => continue,
        }

        let called_contract = match extract_contract_addr_from_script(&script_pubkey) {
            Ok(addr) => addr,
            Err(e) => {
                reasons.push(format!("output {}: {}", output_idx, e));
                continue;
            },
        };
        if called_contract != *swap_contract {
            reasons.push(format!(
                "output {}: the call is made to {:#02x}, expected the swap contract {:#02x}",
                output_idx, called_contract, swap_contract
            ));
            continue;
        }

        let receipt = match receipts.iter().find(|r| r.output_index == output_idx as u64) {
            Some(receipt) => receipt,
            None => {
                reasons.push(format!("output {}: no receipt of the output", output_idx));
                continue;
            },
        };
        if let Err(e) = check_if_contract_call_completed(receipt) {
            reasons.push(format!("output {}: {}", output_idx, e));
            continue;
        }
        if !receipt
            .log
            .iter()
            .any(|log| is_bound_swap_event_log(expected, swap_id, swap_contract, log))
        {
            reasons.push(format!(
                "output {}: the receipt holds no event of the swap emitted by the swap contract",
                output_idx
            ));
            continue;
        }

        return Ok(output_idx);
    }

    if reasons.is_empty() {
        return ERR!("no '{}' call of the swap in the transaction", expected.name());
    }
    Err(reasons.join("; "))
}

/// Whether `tx` carries an `erc20Payment` call with `swap_id`. A contract call that cannot be read is an error:
/// [`find_swap_contract_call_with_swap_id`] passes over it, and what it holds is then not known.
pub(super) fn holds_payment_of_swap(tx: &UtxoTx, swap_id: &[u8]) -> Result<bool, String> {
    if find_swap_contract_call_with_swap_id(MutContractCallType::Erc20Payment, tx, swap_id).is_some() {
        return Ok(true);
    }
    for output in tx.outputs.iter() {
        let script_pubkey: Script = output.script_pubkey.clone().into();
        if !is_contract_call(&script_pubkey) {
            continue;
        }
        let call = extract_contract_call_from_script(&script_pubkey)
            .map_err(|_| ERRL!("a contract call of the transaction cannot be read"))?;
        let call_type = MutContractCallType::from_script_pubkey(&call)
            .map_err(|_| ERRL!("the type of a contract call of the transaction cannot be read"))?;
        if matches!(call_type, Some(MutContractCallType::Erc20Payment))
            && MutContractCallType::Erc20Payment
                .as_function()
                .decode_input(&call[4..])
                .is_err()
        {
            return ERR!("a payment call of the transaction cannot be read");
        }
    }
    Ok(false)
}

pub(super) fn find_swap_contract_call_with_swap_id(
    expected_call_type: MutContractCallType,
    tx: &UtxoTx,
    expected_swap_id: &[u8],
) -> Option<usize> {
    let tx_hash: H256Json = tx.hash().reversed().into();

    for (output_idx, output) in tx.outputs.iter().enumerate() {
        let script_pubkey: Script = output.script_pubkey.clone().into();
        if !is_contract_call(&script_pubkey) {
            continue;
        }

        let contract_call_bytes = match extract_contract_call_from_script(&script_pubkey) {
            Ok(bytes) => bytes,
            Err(e) => {
                error!("{}", e);
                continue;
            },
        };

        let call_type = match MutContractCallType::from_script_pubkey(&contract_call_bytes) {
            Ok(Some(t)) => t,
            Ok(None) => continue, // unknown contract call type
            Err(e) => {
                error!("{}", e);
                continue;
            },
        };
        if call_type != expected_call_type {
            // skip the output
            continue;
        }

        let function = call_type.as_function();
        let decoded = match function.decode_input(&contract_call_bytes[4..]) {
            Ok(d) => d,
            Err(e) => {
                error!("{}", e);
                continue;
            },
        };

        // swap_id is the first in `erc20Payment` call
        let swap_id = match decoded.into_iter().next() {
            Some(Token::FixedBytes(id)) => id,
            Some(token) => {
                warn!("tx {:?} 'swap_id' arg is invalid, found {:?}", tx_hash, token);
                continue;
            },
            None => {
                warn!("Warning: couldn't find 'swap_id' in {:?}", tx_hash);
                continue;
            },
        };

        if swap_id == expected_swap_id {
            return Some(output_idx);
        }
    }

    None
}

fn check_if_contract_call_completed(receipt: &TxReceipt) -> Result<(), String> {
    match receipt.excepted {
        Some(ref ex) if ex != "None" && ex != "none" => {
            let msg = match receipt.excepted_message {
                Some(ref m) if !m.is_empty() => format!(": {}", m),
                _ => String::default(),
            };
            ERR!("Contract call failed with an error: {}{}", ex, msg)
        },
        _ => Ok(()),
    }
}

pub(super) fn is_swap_event_log(event_topic: &str, log: &LogEntry) -> bool {
    let mut topics = log.topics.iter();
    match topics.next() {
        // every swap event should have only one topic in log
        Some(first_event) => first_event == event_topic && topics.next().is_none(),
        _ => false,
    }
}
