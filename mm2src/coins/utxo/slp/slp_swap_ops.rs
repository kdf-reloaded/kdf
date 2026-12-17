use super::*;
use crate::saved_fee::{SaveFirst, SaveSignedFee, SavedTx};
use crate::saved_payment::SwapPaymentArgs;
use crate::CanRefundHtlc;

#[async_trait]
impl SwapOps for SlpToken {
    /// CRD ch.51 §51.6L R138: the claim is a UTXO-based transaction.
    fn claim_is_utxo_transaction(&self) -> bool { true }

    fn send_taker_fee(&self, dex_fee: &DexFee, fee_addr: &[u8], _uuid: &[u8]) -> TransactionFut {
        let coin = self.clone();
        let slp_out = match self.taker_fee_output(dex_fee, fee_addr) {
            Ok(slp_out) => slp_out,
            Err(e) => return Box::new(futures01::future::err(e)),
        };

        let fut = async move {
            let (preimage, recently_spent) = try_tx_s!(coin.generate_slp_tx_preimage(vec![slp_out]).await);
            generate_and_send_tx(
                &coin,
                preimage.available_bch_inputs,
                Some(preimage.slp_inputs.into_iter().map(|slp| slp.bch_unspent).collect()),
                FeePolicy::SendExact,
                recently_spent,
                preimage.outputs,
            )
            .await
        };
        Box::new(fut.boxed().compat().map(|tx| tx.into()))
    }

    /// The taker fee of `send_taker_fee`, saved before its broadcast (CRD ch.51 R27a); see
    /// [`SlpToken::send_slp_outputs_saved_first`].
    async fn send_taker_fee_saved_first(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
        _uuid: &[u8],
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        let slp_out = match self.taker_fee_output(dex_fee, fee_addr) {
            Ok(slp_out) => slp_out,
            Err(e) => return Some(Err(e)),
        };
        let sent = self
            .send_slp_outputs_saved_first(vec![slp_out], SaveFirst::fee(save))
            .await;
        Some(sent.map(TransactionEnum::from))
    }

    /// Broadcasts the saved taker fee again and signs nothing (CRD ch.51 R27a); see
    /// [`SlpToken::broadcast_saved_tx`].
    async fn broadcast_saved_taker_fee(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(
            self.broadcast_saved_tx(tx_bytes, SavedTx::TakerFee)
                .await
                .map(TransactionEnum::from),
        )
    }

    /// Saved before broadcast over the same backends as the payments of the platform coin.
    fn saves_payment_before_broadcast(&self) -> bool { self.platform_coin.saves_payment_before_broadcast() }

    /// See [`SlpToken::send_htlc_saved_first`].
    async fn send_payment_saved_first(
        &self,
        payment: &SwapPaymentArgs,
        save: SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(
            self.send_htlc_saved_first(payment, save)
                .await
                .map(TransactionEnum::from),
        )
    }

    /// See [`SlpToken::broadcast_saved_tx`].
    async fn broadcast_saved_payment(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(
            self.broadcast_saved_tx(tx_bytes, SavedTx::Payment)
                .await
                .map(TransactionEnum::from),
        )
    }

    /// The first input of a token payment is a token output, a plain output of the platform chain: the platform's
    /// servers answer for it under the token's policy, as they do for the already-sent read.
    async fn is_saved_payment_dead(&self, tx_bytes: &[u8], payment: &SwapPaymentArgs) -> Result<bool, String> {
        utxo_common::is_saved_payment_dead(
            self.platform_coin.as_ref(),
            &self.swap_evidence_policy(),
            tx_bytes,
            payment,
        )
        .await
    }

    fn send_maker_payment(
        &self,
        time_lock: u32,
        maker_pub: &[u8],
        taker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let maker_pub = try_tx_fus!(Public::from_slice(maker_pub));
        let taker_pub = try_tx_fus!(Public::from_slice(taker_pub));
        let amount = try_tx_fus!(sat_from_big_decimal(&amount, self.decimals()));
        let secret_hash = secret_hash.to_owned();

        let coin = self.clone();
        let fut = async move {
            let tx = try_tx_s!(
                coin.send_htlc(&maker_pub, &taker_pub, time_lock, &secret_hash, amount)
                    .await
            );
            Ok(tx.into())
        };
        Box::new(fut.boxed().compat())
    }

    fn send_taker_payment(
        &self,
        time_lock: u32,
        taker_pub: &[u8],
        maker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let taker_pub = try_tx_fus!(Public::from_slice(taker_pub));
        let maker_pub = try_tx_fus!(Public::from_slice(maker_pub));
        let amount = try_tx_fus!(sat_from_big_decimal(&amount, self.decimals()));
        let secret_hash = secret_hash.to_owned();

        let coin = self.clone();
        let fut = async move {
            let tx = try_tx_s!(
                coin.send_htlc(&taker_pub, &maker_pub, time_lock, &secret_hash, amount)
                    .await
            );
            Ok(tx.into())
        };
        Box::new(fut.boxed().compat())
    }

    fn send_maker_spends_taker_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let tx = taker_payment_tx.to_owned();
        let taker_pub = try_tx_fus!(Public::from_slice(taker_pub));
        let secret = secret.to_owned();
        let htlc_keypair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
        let coin = self.clone();

        let fut = async move {
            let tx = try_tx_s!(
                coin.spend_htlc(&tx, &taker_pub, time_lock, &secret, &htlc_keypair)
                    .await
            );
            Ok(tx.into())
        };
        Box::new(fut.boxed().compat())
    }

    fn send_taker_spends_maker_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let tx = maker_payment_tx.to_owned();
        let maker_pub = try_tx_fus!(Public::from_slice(maker_pub));
        let secret = secret.to_owned();
        let htlc_keypair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
        let coin = self.clone();

        let fut = async move {
            let tx = try_tx_s!(
                coin.spend_htlc(&tx, &maker_pub, time_lock, &secret, &htlc_keypair)
                    .await
            );
            Ok(tx.into())
        };
        Box::new(fut.boxed().compat())
    }

    fn send_taker_refunds_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let tx = taker_payment_tx.to_owned();
        let maker_pub = try_tx_fus!(Public::from_slice(maker_pub));
        let secret_hash = secret_hash.to_owned();
        let keypair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
        let coin = self.clone();

        let fut = async move {
            let tx = try_s!(
                coin.refund_htlc(&tx, &maker_pub, time_lock, &secret_hash, &keypair)
                    .await
            );
            Ok(tx.into())
        };
        Box::new(fut.boxed().compat().map_err(TransactionErr::Plain))
    }

    fn send_maker_refunds_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        let tx = maker_payment_tx.to_owned();
        let taker_pub = try_tx_fus!(Public::from_slice(taker_pub));
        let secret_hash = secret_hash.to_owned();
        let keypair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
        let coin = self.clone();

        let fut = async move {
            let tx = try_tx_s!(
                coin.refund_htlc(&tx, &taker_pub, time_lock, &secret_hash, &keypair)
                    .await
            );
            Ok(tx.into())
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_fee(&self, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let tx = match args.fee_tx {
            TransactionEnum::UtxoTx(tx) => tx.clone(),
            _ => panic!(),
        };
        let coin = self.clone();
        let expected_sender = args.expected_sender.to_owned();
        let fee_addr = args.fee_addr.to_owned();
        let amount = args.dex_fee.total_spend_amount().to_decimal();
        let min_block_number = args.min_block_number;

        let fut = async move {
            try_s!(
                coin.validate_dex_fee(tx, &expected_sender, &fee_addr, amount, min_block_number)
                    .await
            );
            Ok(())
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_maker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let maker_pub = try_fus!(Public::from_slice(&input.maker_pub));
        let taker_pub = try_fus!(Public::from_slice(&input.taker_pub));
        let tx = input.payment_tx.to_owned();
        let secret_hash = input.secret_hash.to_owned();
        let time_lock = input.time_lock;
        let amount = input.amount;
        let confirmations = input.confirmations;

        let coin = self.clone();
        let input = ValidateHtlcInput {
            tx,
            other_pub: maker_pub,
            my_pub: taker_pub,
            time_lock,
            secret_hash,
            amount,
            confirmations,
        };
        let fut = async move {
            try_s!(coin.validate_htlc(input).await);
            Ok(())
        };
        Box::new(fut.boxed().compat())
    }

    fn validate_taker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let taker_pub = try_fus!(Public::from_slice(&input.taker_pub));
        let maker_pub = try_fus!(Public::from_slice(&input.maker_pub));
        let confirmations = input.confirmations;

        let coin = self.clone();
        let input = ValidateHtlcInput {
            tx: input.payment_tx,
            other_pub: taker_pub,
            my_pub: maker_pub,
            time_lock: input.time_lock,
            secret_hash: input.secret_hash,
            amount: input.amount,
            confirmations,
        };
        let fut = async move {
            try_s!(coin.validate_htlc(input).await);
            Ok(())
        };
        Box::new(fut.boxed().compat())
    }

    fn check_if_my_payment_sent(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        _search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        utxo_common::check_if_my_payment_sent(
            self.platform_coin.clone(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            &self.swap_evidence_policy(),
        )
    }

    async fn search_for_swap_tx_spend_my(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        utxo_common::search_for_swap_tx_spend_my(
            self.platform_coin.as_ref(),
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            SLP_SWAP_VOUT,
            search_from_block,
        )
        .await
    }

    async fn search_for_swap_tx_spend_other(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        utxo_common::search_for_swap_tx_spend_other(
            self.platform_coin.as_ref(),
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            SLP_SWAP_VOUT,
            search_from_block,
        )
        .await
    }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        utxo_common::extract_secret(secret_hash, spend_tx)
    }

    /// The refund of an SLP payment is a script spend on the platform chain, so the gate is the platform
    /// coin's (CRD ch.51 §51.6E R88).
    fn can_refund_htlc(&self, locktime: u64) -> Box<dyn Future<Item = CanRefundHtlc, Error = String> + Send + '_> {
        let policy = self.swap_evidence_policy();
        Box::new(
            async move { utxo_common::can_refund_htlc(&self.platform_coin, locktime, &policy).await }
                .boxed()
                .map_err(|e| ERRL!("{}", e))
                .compat(),
        )
    }

    /// CRD ch.39 R39.5.13, as for the platform coin: the refund is a transaction of the platform chain, so a
    /// refund its node rejected as non-final goes back to the refund gate until the leg's refund deadline.
    fn retriable_refund_rejection(&self, rejection: &str) -> Option<String> {
        utxo_common::non_final_rejection(rejection)
    }

    fn negotiate_swap_contract_addr(
        &self,
        _other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        Ok(None)
    }

    fn get_htlc_key_pair(&self) -> Option<KeyPair> { utxo_common::get_htlc_key_pair(&self.platform_coin) }

    fn own_signing_key_pair(&self) -> Option<KeyPair> { utxo_common::own_signing_key_pair(&self.platform_coin) }

    fn swap_key_disagreement(&self, _node_pubkey: &Public) -> Option<crate::SwapKeyDisagreement> {
        utxo_common::swap_key_disagreement(&self.platform_coin)
    }
}

#[async_trait]
impl WatcherOps for SlpToken {}
