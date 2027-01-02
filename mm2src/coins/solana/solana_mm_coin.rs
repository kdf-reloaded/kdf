// solana_mm_coin — MmCoin trait implementation and withdraw logic.

use super::*;
use crate::solana::solana_common::{amount_to_units, truncate_amount, units_to_amount, with_at_least_decimals,
                                   WALLET_ACCOUNT_LEN};

/// What the reads of a SOL withdraw decided: the blockhash, the quoted fee and the lamports the transfer moves.
pub(crate) struct SolWithdrawPlan {
    pub(crate) hash: solana_hash::Hash,
    pub(crate) fee: u64,
    pub(crate) lamports: u64,
}

/// The reads and checks of a SOL withdraw on one node (CRD ch.40 R40.6B.9, and the finding "No rent guard on SOL"
/// of R40.6B.10). The outer error is the node's (a transport failure reruns this on the next node); the inner one is
/// the withdraw's own refusal.
pub(crate) async fn plan_withdraw_on_node(
    coin: &SolanaCoin,
    node: &SolanaRpcClient,
    to: &Pubkey,
    max: bool,
    request_amount: &BigDecimal,
) -> Result<Result<SolWithdrawPlan, MmError<WithdrawError>>, RpcError> {
    let hash = node.get_latest_blockhash().await?;
    let wallet = coin.key_pair.pubkey();
    let tx = solana_system_transaction::transfer(&coin.key_pair, &wallet, LAMPORTS_DUMMY_AMOUNT, hash);
    let fee = node.get_fee_for_message(tx.message()).await?;
    let balance = node.get_balance(&wallet).await?;
    let decimals = coin.decimals;
    let fee_amount = units_to_amount(fee, decimals);
    let balance_amount = units_to_amount(balance, decimals);
    let threshold = coin.min_tx_amount();

    let lamports = if max {
        // The balance less the fee; when that is nothing the amount is too low.
        match balance.checked_sub(fee) {
            Some(lamports) if lamports > 0 => lamports,
            other => {
                return Ok(Err(MmError::new(WithdrawError::AmountTooLow {
                    amount: units_to_amount(other.unwrap_or(0), decimals),
                    threshold,
                })))
            },
        }
    } else {
        let amount = truncate_amount(request_amount, decimals);
        if amount <= BigDecimal::from(0) {
            return Ok(Err(MmError::new(WithdrawError::AmountTooLow { amount, threshold })));
        }
        // R40.2A.4, error members: `required` is the sum of the amount and the fee, in the full decimals of SOL.
        let required = with_at_least_decimals(&amount + &fee_amount, decimals);
        if required > balance_amount {
            return Ok(Err(MmError::new(WithdrawError::NotSufficientBalance {
                coin: coin.ticker.clone(),
                available: balance_amount,
                required,
            })));
        }
        match amount_to_units(&amount, decimals) {
            Ok(lamports) => lamports,
            Err(e) => return Ok(Err(e.map(WithdrawError::from))),
        }
    };

    // The rent guard, after the tests above (the finding "No rent guard on SOL" of R40.6B.10). `minimum` is the
    // rent-exempt minimum of a wallet's account. The transaction takes the fee, and the amount unless the recipient
    // is the wallet itself; what it leaves must be nothing or at least the minimum.
    let minimum = node.get_minimum_balance_for_rent_exemption(WALLET_ACCOUNT_LEN).await?;
    let to_self = *to == wallet;
    // The tests above make the amount plus the fee at most the balance, so neither step below fails for a valid
    // withdraw.
    let taken = if to_self { Some(fee) } else { lamports.checked_add(fee) };
    let Some((taken, remainder)) = taken.and_then(|taken| balance.checked_sub(taken).map(|left| (taken, left))) else {
        return Ok(Err(MmError::new(WithdrawError::InternalError(
            "The withdraw takes more than the balance".to_string(),
        ))));
    };
    if remainder > 0 && remainder < minimum {
        return Ok(Err(MmError::new(WithdrawError::NotSufficientBalance {
            coin: coin.ticker.clone(),
            available: balance_amount,
            // R40.2A.4, error members: `required` is what the transaction takes plus the minimum, as a sum in the
            // full decimals of SOL.
            required: with_at_least_decimals(
                units_to_amount(taken, decimals) + units_to_amount(minimum, decimals),
                decimals,
            ),
        })));
    }
    // A recipient without an account must receive at least the minimum; an existing account may receive any amount.
    if !to_self && lamports < minimum && !node.get_account_exists(to).await? {
        return Ok(Err(MmError::new(WithdrawError::AmountTooLow {
            amount: units_to_amount(lamports, decimals),
            threshold: units_to_amount(minimum, decimals),
        })));
    }
    Ok(Ok(SolWithdrawPlan { hash, fee, lamports }))
}

/// `withdraw` of SOL (CRD ch.40 R40.6B.9). `fee`, `memo`, `from` and `broadcast` change nothing.
async fn withdraw_impl(coin: SolanaCoin, req: WithdrawRequest) -> WithdrawResult {
    let to = solana_common::parse_recipient(&req.to)?;
    // Every read of the withdraw goes to one node; a transport failure reruns them on the next one. Nothing is signed
    // or sent before they are done (CRD ch.40 R40.1.5).
    let SolWithdrawPlan { hash, fee, lamports } = coin.withdraw_reads(to, req.max, req.amount.clone()).await??;
    let decimals = coin.decimals;
    let fee_amount = units_to_amount(fee, decimals);

    let tx = solana_system_transaction::transfer(&coin.key_pair, &to, lamports, hash);
    let serialized_tx = serialize(&tx).map_to_mm(|e| WithdrawError::InternalError(e.to_string()))?;
    let tx_hash = tx
        .signatures
        .first()
        .map(ToString::to_string)
        .or_mm_err(|| WithdrawError::InternalError("The transaction carries no signature".to_string()))?;
    let total_amount = units_to_amount(lamports, decimals);
    let received_by_me = if to == coin.key_pair.pubkey() {
        total_amount.clone()
    } else {
        0.into()
    };
    // R40.2A.4 and D40.2A.1: the sum members carry the full decimals of SOL; the single figures stay as they are.
    let spent_by_me = with_at_least_decimals(&total_amount + &fee_amount, decimals);
    let my_balance_change = with_at_least_decimals(&received_by_me - &spent_by_me, decimals);
    Ok(TransactionDetails {
        unsigned: None,
        tx_json: None,
        tx_hex: serialized_tx.into(),
        internal_id: tx_hash.as_bytes().to_vec().into(),
        tx_hash,
        from: vec![coin.my_address.clone()],
        to: vec![req.to],
        total_amount,
        my_balance_change,
        spent_by_me,
        received_by_me,
        block_height: 0,
        timestamp: now_ms() / 1000,
        fee_details: Some(SolanaFeeDetails::new(fee_amount, 0.into()).into()),
        coin: coin.ticker.clone(),
        kmd_rewards: None,
        transaction_type: TransactionType::StandardTransfer,
        memo: None,
    })
}

#[allow(forgetting_references, forgetting_copy_types, invalid_reference_casting)]
#[async_trait]
impl MmCoin for SolanaCoin {
    fn is_asset_chain(&self) -> bool { false }

    /// No hardware or external-signer policy exists for the family (and it cannot trade at all).
    fn no_local_swap_key(&self) -> bool { false }

    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        crate::swap_evidence::effective_policy(
            crate::swap_evidence::SwapFamily::Solana,
            &self.stored_swap_evidence_policy(),
        )
    }

    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut {
        Box::new(Box::pin(withdraw_impl(self.clone(), req)).compat())
    }

    fn get_raw_transaction(&self, _req: RawTransactionRequest) -> RawTransactionFut {
        let coin = self.ticker.to_string();
        Box::new(futures01::future::err(MmError::new(
            RawTransactionError::NotImplemented { coin },
        )))
    }

    fn decimals(&self) -> u8 { self.decimals }

    fn convert_to_address(&self, _from: &str, _to_address_format: Json) -> Result<String, String> {
        Err(format!("convertaddress is not supported for {}", self.ticker))
    }

    fn validate_address(&self, address: &str) -> ValidateAddressResult { solana_common::validate_address(address) }

    /// The history is written by the process of `solana::history` (CRD ch.40 R40.6C.3), started at the platform's
    /// activation; this loop has nothing to do and ends at once, so a background start can never abort the process.
    fn process_history_loop(&self, _ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send> {
        Box::new(futures01::future::ok(()))
    }

    /// `NotEnabled` without history (CRD ch.40 R40.6C.2), else the state the history process reports.
    fn history_sync_status(&self) -> HistorySyncState { self.history.state_of(&self.ticker) }

    /// The fee of one payment: its transaction fee plus the rent it deposits (CRD ch.40 R40.6D.14).
    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send> {
        let coin = self.clone();
        Box::new(async move { coin.sol_sender_trade_fee().await }.boxed().compat())
    }

    async fn get_sender_trade_fee(
        &self,
        _value: TradePreimageValue,
        _stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        self.sol_sender_trade_fee()
            .await
            .map_err(|e| MmError::new(TradePreimageError::InternalError(e)))
    }

    fn get_receiver_trade_fee(&self, _stage: FeeApproxStage) -> TradePreimageFut<TradeFee> {
        let coin = self.clone();
        let fut = async move {
            coin.sol_receiver_trade_fee()
                .await
                .map_err(|e| MmError::new(TradePreimageError::InternalError(e)))
        };
        Box::new(fut.boxed().compat())
    }

    async fn get_fee_to_send_taker_fee(
        &self,
        _dex_fee_amount: BigDecimal,
        _stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        self.sol_taker_fee_trade_fee()
            .await
            .map_err(|e| MmError::new(TradePreimageError::InternalError(e)))
    }

    fn required_confirmations(&self) -> u64 { self.settings.required_confirmations() }

    fn requires_notarization(&self) -> bool { self.settings.requires_notarization() }

    fn set_required_confirmations(&self, confirmations: u64) { self.settings.set_required_confirmations(confirmations) }

    fn set_requires_notarization(&self, requires_nota: bool) { self.settings.set_requires_notarization(requires_nota) }

    /// The 32 bytes of the program address, when the coin can trade (CRD ch.40 R40.6D.3).
    fn swap_contract_address(&self) -> Option<BytesJson> {
        self.swap_program().map(|program| program.to_bytes().to_vec().into())
    }

    fn mature_confirmations(&self) -> Option<u32> { None }

    fn coin_protocol_info(&self) -> Vec<u8> { Vec::new() }

    fn is_coin_protocol_supported(&self, _info: &Option<Vec<u8>>) -> bool { true }
}
