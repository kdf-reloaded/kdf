use super::*;
use crate::claim_fee_limit::ClaimFeeLimit;
use crate::coin_balance::{self, EnableCoinBalanceError, HDAccountBalance, HDAddressBalance, HDWalletBalance,
                          HDWalletBalanceOps};
use crate::hd_pubkey::{ExtractExtendedPubkey, HDExtractPubkeyError, HDXPubExtractor};
use crate::hd_wallet::common_impl::PlannedNewAddress;
use crate::hd_wallet::{self, AccountUpdatingError, AddressDerivingError, GetNewHDAddressParams,
                       GetNewHDAddressResponse, HDAccountMut, HDAddressId, HDWalletRpcError, HDWalletRpcOps,
                       NewAccountCreatingError, NewAccountIndex};
use crate::hd_wallet_storage::HDWalletCoinWithStorageOps;
use crate::rpc_command::account_balance::{self, AccountBalanceParams, AccountBalanceRpcOps, HDAccountBalanceResponse};
use crate::rpc_command::hd_account_balance_rpc_error::HDAccountBalanceRpcError;
use crate::rpc_command::init_account_balance::{self, InitAccountBalanceParams, InitAccountBalanceRpcOps};
use crate::rpc_command::init_create_account::{self, CreateNewAccountParams, CreatedAccount, InitCreateHDAccountRpcOps};
use crate::rpc_command::init_get_new_address::{self, DeviceAddressRequest, InitGetNewAddressRpcOps};
use crate::rpc_command::init_scan_for_new_addresses::{self, InitScanAddressesRpcOps, ScanAddressesParams,
                                                      ScanAddressesResponse};
use crate::rpc_command::init_withdraw::{InitWithdrawCoin, WithdrawTaskHandle};
use crate::utxo::utxo_builder::{UtxoArcBuilder, UtxoCoinBuilder};
use crate::SpendSafeAmountError;
use crate::{CanRefundHtlc, CoinBalance, CoinWithDerivationMethod, DexFee, GetWithdrawSenderAddress,
            NegotiateSwapContractAddrErr, PrivKeyBuildPolicy, RawTransactionFut, SignRawTransactionRequest,
            SignatureResult, SwapOps, TradePreimageValue, TransactionFut, ValidateAddressResult, ValidateFeeArgs,
            ValidatePaymentInput, VerificationResult, WatcherOps, WithdrawFut, WithdrawSenderAddress};
use common::mm_number::MmNumber;
use crypto::trezor::utxo::TrezorUtxoCoin;
use crypto::Bip44Chain;
use futures::{FutureExt, TryFutureExt};
use mm2_metrics::MetricsArc;
use utxo_signer::UtxoSignerOps;

#[derive(Clone, Debug)]
pub struct UtxoStandardCoin {
    utxo_arc: UtxoArc,
}

impl AsRef<UtxoCoinFields> for UtxoStandardCoin {
    fn as_ref(&self) -> &UtxoCoinFields { &self.utxo_arc }
}

impl From<UtxoArc> for UtxoStandardCoin {
    fn from(coin: UtxoArc) -> UtxoStandardCoin { UtxoStandardCoin { utxo_arc: coin } }
}

impl From<UtxoStandardCoin> for UtxoArc {
    fn from(coin: UtxoStandardCoin) -> Self { coin.utxo_arc }
}

pub async fn utxo_standard_coin_with_priv_key(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    activation_params: &UtxoActivationParams,
    priv_key: &[u8],
) -> Result<UtxoStandardCoin, String> {
    let priv_key_policy = PrivKeyBuildPolicy::IguanaPrivKey(keys::Secret::from(priv_key));
    let coin = try_s!(
        UtxoArcBuilder::new(
            ctx,
            ticker,
            conf,
            activation_params,
            priv_key_policy,
            UtxoStandardCoin::from
        )
        .build()
        .await
    );
    Ok(coin)
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxBroadcastOps for UtxoStandardCoin {
    async fn broadcast_tx(&self, tx: &UtxoTx) -> Result<H256Json, MmError<BroadcastTxErr>> {
        utxo_common::broadcast_tx(self, tx).await
    }
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxGenerationOps for UtxoStandardCoin {
    async fn get_tx_fee(&self) -> UtxoRpcResult<ActualTxFee> { utxo_common::get_tx_fee(&self.utxo_arc).await }

    async fn calc_interest_if_required(
        &self,
        unsigned: TransactionInputSigner,
        data: AdditionalTxData,
        my_script_pub: Bytes,
    ) -> UtxoRpcResult<(TransactionInputSigner, AdditionalTxData)> {
        utxo_common::calc_interest_if_required(self, unsigned, data, my_script_pub).await
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
impl GetUtxoListOps for UtxoStandardCoin {
    async fn get_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_unspent_ordered_list(self, address).await
    }

    async fn get_all_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_all_unspent_ordered_list(self, address).await
    }

    async fn get_mature_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(MatureUnspentList, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_mature_unspent_ordered_list(self, address).await
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
impl GetUtxoMapOps for UtxoStandardCoin {
    async fn get_unspent_ordered_map(
        &self,
        addresses: Vec<Address>,
    ) -> UtxoRpcResult<(UnspentMap, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_unspent_ordered_map(self, addresses).await
    }

    async fn get_all_unspent_ordered_map(
        &self,
        addresses: Vec<Address>,
    ) -> UtxoRpcResult<(UnspentMap, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_all_unspent_ordered_map(self, addresses).await
    }

    async fn get_mature_unspent_ordered_map(
        &self,
        addresses: Vec<Address>,
    ) -> UtxoRpcResult<(MatureUnspentMap, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_mature_unspent_ordered_map(self, addresses).await
    }
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoCommonOps for UtxoStandardCoin {
    async fn get_htlc_spend_fee(&self, tx_size: u64) -> UtxoRpcResult<u64> {
        utxo_common::get_htlc_spend_fee(self, tx_size).await
    }

    fn addresses_from_script(&self, script: &Script) -> Result<Vec<Address>, String> {
        utxo_common::addresses_from_script(self, script)
    }

    fn denominate_satoshis(&self, satoshi: i64) -> f64 { utxo_common::denominate_satoshis(&self.utxo_arc, satoshi) }

    fn my_public_key(&self) -> Result<&Public, MmError<UnexpectedDerivationMethod>> {
        utxo_common::my_public_key(self.as_ref())
    }

    fn address_from_str(&self, address: &str) -> Result<Address, String> {
        utxo_common::checked_address_from_str(self, address)
    }

    async fn get_current_mtp(&self) -> UtxoRpcResult<u32> { utxo_common::get_current_mtp(&self.utxo_arc).await }

    fn is_unspent_mature(&self, output: &RpcTransaction) -> bool {
        utxo_common::is_unspent_mature(self.utxo_arc.conf.mature_confirmations, output)
    }

    async fn calc_interest_of_tx(&self, tx: &UtxoTx, input_transactions: &mut HistoryUtxoTxMap) -> UtxoRpcResult<u64> {
        utxo_common::calc_interest_of_tx(self, tx, input_transactions).await
    }

    async fn get_mut_verbose_transaction_from_map_or_rpc<'a, 'b>(
        &'a self,
        tx_hash: H256Json,
        utxo_tx_map: &'b mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<&'b mut HistoryUtxoTx> {
        utxo_common::get_mut_verbose_transaction_from_map_or_rpc(self, tx_hash, utxo_tx_map).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn p2sh_spending_tx(
        &self,
        prev_transaction: UtxoTx,
        redeem_script: Bytes,
        outputs: Vec<TransactionOutput>,
        script_data: Script,
        sequence: u32,
        lock_time: u32,
        keypair: &KeyPair,
    ) -> Result<UtxoTx, String> {
        utxo_common::p2sh_spending_tx(
            self,
            prev_transaction,
            redeem_script,
            outputs,
            script_data,
            sequence,
            lock_time,
            keypair,
        )
        .await
    }

    fn get_verbose_transactions_from_cache_or_rpc(
        &self,
        tx_ids: HashSet<H256Json>,
    ) -> UtxoRpcFut<HashMap<H256Json, VerboseTransactionFrom>> {
        let selfi = self.clone();
        let fut = async move { utxo_common::get_verbose_transactions_from_cache_or_rpc(&selfi.utxo_arc, tx_ids).await };
        Box::new(fut.boxed().compat())
    }

    async fn preimage_trade_fee_required_to_send_outputs(
        &self,
        outputs: Vec<TransactionOutput>,
        fee_policy: FeePolicy,
        gas_fee: Option<u64>,
        stage: &FeeApproxStage,
    ) -> TradePreimageResult<BigDecimal> {
        utxo_common::preimage_trade_fee_required_to_send_outputs(self, outputs, fee_policy, gas_fee, stage).await
    }

    fn increase_dynamic_fee_by_stage(&self, dynamic_fee: u64, stage: &FeeApproxStage) -> u64 {
        utxo_common::increase_dynamic_fee_by_stage(self, dynamic_fee, stage)
    }

    async fn p2sh_tx_locktime(&self, htlc_locktime: u32) -> Result<u32, MmError<UtxoRpcError>> {
        utxo_common::p2sh_tx_locktime(self, &self.utxo_arc.conf.ticker, htlc_locktime).await
    }

    fn addr_format(&self) -> &UtxoAddressFormat { utxo_common::addr_format(self) }

    fn addr_format_for_standard_scripts(&self) -> UtxoAddressFormat {
        utxo_common::addr_format_for_standard_scripts(self)
    }

    fn address_from_pubkey(&self, pubkey: &Public) -> Address {
        let conf = &self.utxo_arc.conf;
        utxo_common::address_from_pubkey(
            pubkey,
            conf.pub_addr_prefix,
            conf.pub_t_addr_prefix,
            conf.checksum_type,
            conf.bech32_hrp.clone(),
            self.addr_format().clone(),
        )
    }
}

#[async_trait]
impl UtxoStandardOps for UtxoStandardCoin {
    async fn tx_details_by_hash(
        &self,
        hash: &[u8],
        input_transactions: &mut HistoryUtxoTxMap,
    ) -> Result<TransactionDetails, utxo_common::TxDetailsByHashError> {
        utxo_common::tx_details_by_hash(self, hash, input_transactions).await
    }

    async fn request_tx_history(&self, metrics: MetricsArc) -> RequestTxHistoryResult {
        utxo_common::request_tx_history(self, metrics).await
    }

    async fn update_kmd_rewards(
        &self,
        tx_details: &mut TransactionDetails,
        input_transactions: &mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<()> {
        utxo_common::update_kmd_rewards(self, tx_details, input_transactions).await
    }
}

#[async_trait]
impl SwapOps for UtxoStandardCoin {
    fn send_taker_fee(&self, dex_fee: &DexFee, fee_addr: &[u8], _uuid: &[u8]) -> TransactionFut {
        utxo_common::send_taker_fee(self.clone(), dex_fee, fee_addr)
    }

    async fn send_taker_fee_saved_first(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
        _uuid: &[u8],
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(utxo_common::send_taker_fee_saved_first(self.clone(), dex_fee, fee_addr, save).await)
    }

    async fn broadcast_saved_taker_fee(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(utxo_common::broadcast_saved_taker_fee(self, tx_bytes).await)
    }

    fn saves_payment_before_broadcast(&self) -> bool { crate::utxo::payment_dead::saves_payments(self.as_ref()) }

    async fn send_payment_saved_first(
        &self,
        payment: &crate::saved_payment::SwapPaymentArgs,
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        if !crate::utxo::payment_dead::saves_payments(self.as_ref()) {
            return None;
        }
        Some(utxo_common::send_payment_saved_first(self.clone(), payment, save).await)
    }

    async fn broadcast_saved_payment(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        if !crate::utxo::payment_dead::saves_payments(self.as_ref()) {
            return None;
        }
        Some(utxo_common::broadcast_saved_payment(self, tx_bytes).await)
    }

    async fn is_saved_payment_dead(
        &self,
        tx_bytes: &[u8],
        payment: &crate::saved_payment::SwapPaymentArgs,
    ) -> Result<bool, String> {
        utxo_common::is_saved_payment_dead(self.as_ref(), &self.swap_evidence_policy(), tx_bytes, payment).await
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
        utxo_common::send_maker_payment(self.clone(), time_lock, maker_pub, taker_pub, secret_hash, amount)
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
        utxo_common::send_taker_payment(self.clone(), time_lock, taker_pub, maker_pub, secret_hash, amount)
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
        utxo_common::send_maker_spends_taker_payment(
            self.clone(),
            taker_payment_tx,
            time_lock,
            taker_pub,
            secret,
            htlc_privkey,
        )
    }

    fn send_taker_spends_maker_payment(
        &self,
        maker_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_taker_spends_maker_payment(self.clone(), maker_tx, time_lock, maker_pub, secret, htlc_privkey)
    }

    fn send_taker_refunds_payment(
        &self,
        taker_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_taker_refunds_payment(self.clone(), taker_tx, time_lock, maker_pub, secret_hash, htlc_privkey)
    }

    fn send_maker_refunds_payment(
        &self,
        maker_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_maker_refunds_payment(self.clone(), maker_tx, time_lock, taker_pub, secret_hash, htlc_privkey)
    }

    /// CRD ch.51 §51.6L R138: the claim is a UTXO-based transaction.
    fn claim_is_utxo_transaction(&self) -> bool { true }

    /// Plan `legacy-claim-finality-and-fee-raise`, part 4, with the maintainer's decision of 2026-12-31: on every coin
    /// whose claims are replaceable ([`crate::utxo::UtxoCoinConf::claim_replaceable`]): every coin but KMD.
    fn raises_pending_claim_fee(&self) -> bool { self.as_ref().conf.claim_replaceable }

    async fn replace_pending_legacy_claim(&self, claim: crate::PendingClaimReplacement<'_>) -> crate::ClaimReplacement {
        claim_fee_raise::replace_pending_claim(self, claim).await
    }

    fn legacy_htlc_spend_is_covered(&self) -> bool { true }

    async fn rebroadcast_recorded_spend(&self, tx_hex: &[u8]) -> crate::broadcast_watch::RecordedRebroadcast {
        crate::broadcast_watch::rebroadcast_over(&self.as_ref().rpc_client, tx_hex.to_vec()).await
    }

    fn validate_fee(&self, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let tx = match args.fee_tx {
            TransactionEnum::UtxoTx(tx) => tx.clone(),
            _ => panic!(),
        };
        utxo_common::validate_fee(
            self.clone(),
            tx,
            utxo_common::DEFAULT_FEE_VOUT,
            args.expected_sender,
            args.dex_fee,
            args.min_block_number,
            args.fee_addr,
        )
    }

    fn validate_maker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        utxo_common::validate_maker_payment(self, input, &self.swap_evidence_policy())
    }

    fn validate_taker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        utxo_common::validate_taker_payment(self, input, &self.swap_evidence_policy())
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
            self.clone(),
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
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            utxo_common::DEFAULT_SWAP_VOUT,
            search_from_block,
        )
        .await
    }

    async fn search_for_swap_tx_spend_my_on_every_server(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
    ) -> Option<FoundSwapTxSpend> {
        utxo_common::search_for_swap_tx_spend_my_on_every_server(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            utxo_common::DEFAULT_SWAP_VOUT,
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
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            utxo_common::DEFAULT_SWAP_VOUT,
            search_from_block,
        )
        .await
    }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        utxo_common::extract_secret(secret_hash, spend_tx)
    }

    fn can_refund_htlc(&self, locktime: u64) -> Box<dyn Future<Item = CanRefundHtlc, Error = String> + Send + '_> {
        let policy = self.swap_evidence_policy();
        Box::new(
            async move { utxo_common::can_refund_htlc(self, locktime, &policy).await }
                .boxed()
                .map_err(|e| ERRL!("{}", e))
                .compat(),
        )
    }

    /// CRD ch.39 R39.5.13 for the UTXO family of ch.51 R88 item 3: a refund the node rejected as non-final
    /// goes back to the refund gate until the leg's refund deadline.
    fn retriable_refund_rejection(&self, rejection: &str) -> Option<String> {
        utxo_common::non_final_rejection(rejection)
    }

    fn negotiate_swap_contract_addr(
        &self,
        _other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        Ok(None)
    }

    fn get_htlc_key_pair(&self) -> Option<KeyPair> { utxo_common::get_htlc_key_pair(self) }

    fn own_signing_key_pair(&self) -> Option<KeyPair> { utxo_common::own_signing_key_pair(self) }

    fn swap_key_disagreement(&self, _node_pubkey: &Public) -> Option<crate::SwapKeyDisagreement> {
        utxo_common::swap_key_disagreement(self)
    }
}

// The watcher methods of the family (CRD ch.09 §9.10A); the family opts in to watching when the coin holds its
// private key (CRD ch.09 §9.10B B1).
#[async_trait]
impl WatcherOps for UtxoStandardCoin {
    fn is_supported_by_watchers(&self) -> bool { utxo_common::watcher_opts_in(self.as_ref()) }

    fn watcher_validate_taker_fee(
        &self,
        input: crate::WatcherValidateTakerFeeInput,
    ) -> Box<dyn Future<Item = crate::WatcherAnswer<()>, Error = String> + Send> {
        utxo_common::watcher_validate_taker_fee(self.clone(), input)
    }

    fn watcher_validate_taker_payment(
        &self,
        input: crate::WatcherValidatePaymentInput,
    ) -> Box<dyn Future<Item = crate::WatcherAnswer<TransactionEnum>, Error = String> + Send> {
        utxo_common::watcher_validate_taker_payment(self.clone(), self.swap_evidence_policy(), input)
    }

    fn create_maker_payment_spend_preimage(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_unique_data: &[u8],
    ) -> TransactionFut {
        utxo_common::create_maker_payment_spend_preimage(
            self.clone(),
            maker_payment_tx,
            time_lock,
            maker_pub,
            secret_hash,
            htlc_privkey,
        )
    }

    fn create_taker_payment_refund_preimage(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_unique_data: &[u8],
    ) -> TransactionFut {
        utxo_common::create_taker_payment_refund_preimage(
            self.clone(),
            taker_payment_tx,
            time_lock,
            maker_pub,
            secret_hash,
            htlc_privkey,
        )
    }

    fn watcher_insert_secret_into_claim(&self, claim_template: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, String> {
        utxo_common::watcher_insert_secret_into_claim(claim_template, secret)
    }

    async fn watcher_search_for_swap_tx_spend(
        &self,
        input: crate::WatcherSearchForSwapTxSpendInput<'_>,
    ) -> Result<crate::WatcherSpendSearch, String> {
        utxo_common::watcher_search_for_taker_payment_spend(self.as_ref(), &self.swap_evidence_policy(), input).await
    }

    async fn watcher_fetch_maker_payment(
        &self,
        maker_payment_hash: [u8; 32],
    ) -> Result<crate::WatcherAnswer<TransactionEnum>, String> {
        utxo_common::watcher_fetch_maker_payment(self.as_ref(), maker_payment_hash).await
    }

    async fn watcher_search_for_maker_payment_spend(
        &self,
        input: crate::WatcherSearchMakerPaymentSpendInput<'_>,
    ) -> Result<crate::WatcherSpendSearch, String> {
        utxo_common::watcher_search_for_maker_payment_spend(self.as_ref(), &self.swap_evidence_policy(), input).await
    }

    async fn watcher_tx_index(&self) -> crate::WatcherTxIndex { utxo_common::watcher_tx_index(self.as_ref()).await }
}

impl MarketCoinOps for UtxoStandardCoin {
    fn ticker(&self) -> &str { &self.utxo_arc.conf.ticker }

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>> {
        let pubkey = utxo_common::my_public_key(&self.utxo_arc)?;
        Ok(pubkey.to_string())
    }

    fn my_address(&self) -> Result<String, String> { utxo_common::my_address(self) }

    fn sign_message_hash(&self, message: &str) -> Option<[u8; 32]> {
        utxo_common::sign_message_hash(self.as_ref(), message)
    }

    fn sign_message(&self, message: &str) -> SignatureResult<String> {
        utxo_common::sign_message(self.as_ref(), message)
    }

    fn verify_message(&self, signature_base64: &str, message: &str, address: &str) -> VerificationResult<bool> {
        utxo_common::verify_message(self, signature_base64, message, address)
    }

    fn my_balance(&self) -> BalanceFut<CoinBalance> { utxo_common::my_balance(self.clone()) }

    fn base_coin_balance(&self) -> BalanceFut<BigDecimal> { utxo_common::base_coin_balance(self) }

    fn platform_ticker(&self) -> &str { self.ticker() }

    #[inline(always)]
    fn send_raw_tx(&self, tx: &str) -> Box<dyn Future<Item = String, Error = String> + Send> {
        utxo_common::send_raw_tx_promoting_withdraw(&self.utxo_arc, tx)
    }

    #[inline(always)]
    fn send_raw_tx_bytes(&self, tx: &[u8]) -> Box<dyn Future<Item = String, Error = String> + Send> {
        utxo_common::send_raw_tx_bytes_promoting_withdraw(&self.utxo_arc, tx)
    }

    fn wait_for_confirmations(
        &self,
        tx: &[u8],
        confirmations: u64,
        requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        utxo_common::wait_for_confirmations(
            &self.utxo_arc,
            tx,
            confirmations,
            requires_nota,
            wait_until,
            check_every,
            &self.swap_evidence_policy(),
        )
    }

    fn wait_for_tx_spend(
        &self,
        transaction: &[u8],
        wait_until: u64,
        from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::wait_for_output_spend(
            &self.utxo_arc,
            transaction,
            utxo_common::DEFAULT_SWAP_VOUT,
            from_block,
            wait_until,
            &self.swap_evidence_policy(),
        )
    }

    fn tx_enum_from_bytes(&self, bytes: &[u8]) -> Result<TransactionEnum, String> {
        utxo_common::tx_enum_from_bytes(self.as_ref(), bytes)
    }

    fn daemon_read_deferred(&self) -> bool { self.as_ref().rpc_client.daemon_read_deferred() }

    fn current_block(&self) -> Box<dyn Future<Item = u64, Error = String> + Send> {
        utxo_common::current_block(&self.utxo_arc)
    }

    fn display_priv_key(&self) -> Result<String, String> { utxo_common::display_priv_key(&self.utxo_arc) }

    fn min_tx_amount(&self) -> BigDecimal { utxo_common::min_tx_amount(self.as_ref()) }

    fn min_trading_vol(&self) -> MmNumber { utxo_common::min_trading_vol(self.as_ref()) }

    fn sign_raw_tx(&self, args: &SignRawTransactionRequest) -> RawTransactionFut {
        Box::new(utxo_common::sign_raw_tx(self.clone(), args.clone()).boxed().compat())
    }
}

#[async_trait]
impl MmCoin for UtxoStandardCoin {
    fn is_asset_chain(&self) -> bool { utxo_common::is_asset_chain(&self.utxo_arc) }

    fn no_local_swap_key(&self) -> bool { utxo_common::no_local_swap_key(self) }

    fn chain_disagreement(&self) -> Option<String> { crate::utxo::electrum_chain_disagreement(&self.utxo_arc) }

    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        crate::swap_evidence::effective_policy(crate::swap_evidence::SwapFamily::Utxo, &self.utxo_arc.swap_evidence)
    }

    async fn swap_evidence_ready(&self) -> Result<(), String> {
        utxo_common::swap_evidence_ready(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            crate::swap_evidence::ReadyMode::Strict,
        )
        .await
    }

    async fn swap_evidence_ready_for_pause(&self) -> Result<(), String> {
        utxo_common::swap_evidence_ready(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            crate::swap_evidence::ReadyMode::Pause,
        )
        .await
    }

    /// The room of the wallet's chain of unconfirmed transactions (`crate::utxo::chain_room`).
    async fn unconfirmed_chain_room(&self, request: crate::ChainRoomRequest) -> Result<(), crate::ChainRoomRefusal> {
        crate::utxo::chain_room::swap_chain_room(self, &self.chain_ledger_scope(), &request).await
    }

    async fn unconfirmed_chain_rooms(
        &self,
        asks: Vec<crate::ChainRoomAsk>,
        locked: BigDecimal,
    ) -> crate::ChainRoomJudgement {
        crate::utxo::chain_room::judge::judge_chain_rooms(self, &self.chain_ledger_scope(), &asks, &locked).await
    }

    async fn unconfirmed_chain_changed(&self, last: crate::ChainRoomState) -> bool {
        crate::utxo::chain_room::judge::chain_changed(&self.utxo_arc, &self.chain_ledger_scope(), &last).await
    }

    fn reserve_chain_places(&self, uuid: crate::SwapKey, places: u32) {
        crate::utxo::chain_room::reserve_chain_places(&self.utxo_arc, self.ticker(), uuid, places)
    }

    fn release_chain_place(&self, uuid: &crate::SwapKey) { self.utxo_arc.chain_places.release_one(uuid, self.ticker()) }

    fn release_chain_places(&self, uuid: &crate::SwapKey) {
        self.utxo_arc.chain_places.release_all(uuid, self.ticker())
    }

    fn get_raw_transaction(&self, req: RawTransactionRequest) -> RawTransactionFut {
        Box::new(utxo_common::get_raw_transaction(&self.utxo_arc, req).boxed().compat())
    }

    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut {
        Box::new(utxo_common::withdraw_with_hd_sender(self.clone(), req).boxed().compat())
    }

    fn decimals(&self) -> u8 { utxo_common::decimals(&self.utxo_arc) }

    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String> {
        utxo_common::convert_to_address(self, from, to_address_format)
    }

    fn validate_address(&self, address: &str) -> ValidateAddressResult { utxo_common::validate_address(self, address) }

    fn process_history_loop(&self, ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send> {
        Box::new(
            utxo_common::process_history_loop(self.clone(), ctx)
                .map(|_| Ok(()))
                .boxed()
                .compat(),
        )
    }

    fn history_sync_status(&self) -> HistorySyncState { utxo_common::history_sync_status(&self.utxo_arc) }

    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send> {
        utxo_common::get_trade_fee(self.clone())
    }

    async fn get_sender_trade_fee(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        utxo_common::get_sender_trade_fee(self, value, stage).await
    }

    async fn spend_safe_amount(&self) -> MmResult<Option<MmNumber>, SpendSafeAmountError> {
        utxo_common::spend_safe_amount(self).await
    }

    fn claim_fee_limit_applies(&self, node_multiple: u64) -> bool {
        utxo_common::claim_fee_multiple(self.as_ref(), node_multiple).is_some()
    }

    async fn claim_fee_limit(&self, node_multiple: u64) -> MmResult<Option<ClaimFeeLimit>, SpendSafeAmountError> {
        utxo_common::claim_fee_limit(self, node_multiple).await
    }

    fn get_receiver_trade_fee(&self, _stage: FeeApproxStage) -> TradePreimageFut<TradeFee> {
        utxo_common::get_receiver_trade_fee(self.clone())
    }

    async fn get_fee_to_send_taker_fee(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        utxo_common::get_fee_to_send_taker_fee(self, dex_fee_amount, stage).await
    }

    fn required_confirmations(&self) -> u64 { utxo_common::required_confirmations(&self.utxo_arc) }

    fn requires_notarization(&self) -> bool { utxo_common::requires_notarization(&self.utxo_arc) }

    fn set_required_confirmations(&self, confirmations: u64) {
        utxo_common::set_required_confirmations(&self.utxo_arc, confirmations)
    }

    fn set_requires_notarization(&self, requires_nota: bool) {
        utxo_common::set_requires_notarization(&self.utxo_arc, requires_nota)
    }

    fn swap_contract_address(&self) -> Option<BytesJson> { utxo_common::swap_contract_address() }

    fn mature_confirmations(&self) -> Option<u32> { Some(self.utxo_arc.conf.mature_confirmations) }

    fn coin_protocol_info(&self) -> Vec<u8> { utxo_common::coin_protocol_info(self) }

    fn is_coin_protocol_supported(&self, info: &Option<Vec<u8>>) -> bool {
        utxo_common::is_coin_protocol_supported(self, info)
    }

    fn required_counterparty_capabilities(&self) -> Vec<&'static str> {
        utxo_common::required_counterparty_capabilities(self)
    }

    fn should_burn_directly(&self) -> bool { self.utxo_arc.conf.ticker == "KMD" }
}

#[async_trait]
impl GetWithdrawSenderAddress for UtxoStandardCoin {
    type Address = Address;
    type Pubkey = Public;

    async fn get_withdraw_sender_address(
        &self,
        req: &WithdrawRequest,
    ) -> MmResult<WithdrawSenderAddress<Self::Address, Self::Pubkey>, WithdrawError> {
        utxo_common::get_withdraw_from_address(self, req).await
    }
}

#[async_trait]
impl InitWithdrawCoin for UtxoStandardCoin {
    async fn init_withdraw(
        &self,
        ctx: MmArc,
        req: WithdrawRequest,
        task_handle: &WithdrawTaskHandle,
    ) -> Result<TransactionDetails, MmError<WithdrawError>> {
        utxo_common::init_withdraw(ctx, self.clone(), req, task_handle).await
    }
}

impl UtxoSignerOps for UtxoStandardCoin {
    type TxGetter = UtxoRpcClientEnum;

    fn trezor_coin(&self) -> UtxoSignTxResult<TrezorUtxoCoin> {
        self.utxo_arc
            .conf
            .trezor_coin
            .or_mm_err(|| UtxoSignTxError::CoinNotSupportedWithTrezor {
                coin: self.utxo_arc.conf.ticker.clone(),
            })
    }

    fn fork_id(&self) -> u32 { self.utxo_arc.conf.fork_id }

    fn branch_id(&self) -> u32 { self.utxo_arc.conf.consensus_branch_id }

    fn tx_provider(&self) -> Self::TxGetter { self.utxo_arc.rpc_client.clone() }
}

impl CoinWithDerivationMethod for UtxoStandardCoin {
    type Address = Address;
    type HDWallet = UtxoHDWallet;

    fn derivation_method(&self) -> &DerivationMethod<Self::Address, Self::HDWallet> {
        utxo_common::derivation_method(self.as_ref())
    }
}

#[async_trait]
impl ExtractExtendedPubkey for UtxoStandardCoin {
    type ExtendedPublicKey = Secp256k1ExtendedPublicKey;

    async fn extract_extended_pubkey<XPubExtractor>(
        &self,
        xpub_extractor: Option<&XPubExtractor>,
        derivation_path: DerivationPath,
    ) -> MmResult<Self::ExtendedPublicKey, HDExtractPubkeyError>
    where
        XPubExtractor: HDXPubExtractor + Sync,
    {
        utxo_common::extract_extended_pubkey(self, xpub_extractor, derivation_path).await
    }
}

#[async_trait]
impl HDWalletCoinOps for UtxoStandardCoin {
    type Address = Address;
    type Pubkey = Public;
    type HDWallet = UtxoHDWallet;
    type HDAccount = UtxoHDAccount;

    fn derive_address(
        &self,
        hd_account: &Self::HDAccount,
        chain: Bip44Chain,
        address_id: u32,
    ) -> MmResult<HDAddress<Self::Address, Self::Pubkey>, AddressDerivingError> {
        utxo_common::derive_address(self, hd_account, chain, address_id)
    }

    async fn create_new_account<'a, XPubExtractor>(
        &self,
        hd_wallet: &'a Self::HDWallet,
        xpub_extractor: Option<&XPubExtractor>,
        index: NewAccountIndex,
    ) -> MmResult<HDAccountMut<'a, Self::HDAccount>, NewAccountCreatingError>
    where
        XPubExtractor: HDXPubExtractor + Sync,
    {
        utxo_common::create_new_account(self, hd_wallet, xpub_extractor, index).await
    }

    async fn set_known_addresses_number(
        &self,
        hd_wallet: &Self::HDWallet,
        hd_account: &mut Self::HDAccount,
        chain: Bip44Chain,
        new_known_addresses_number: u32,
    ) -> MmResult<(), AccountUpdatingError> {
        utxo_common::set_known_addresses_number(self, hd_wallet, hd_account, chain, new_known_addresses_number).await
    }
}

#[async_trait]
impl InitGetNewAddressRpcOps for UtxoStandardCoin {
    async fn plan_new_address(
        &self,
        account_id: u32,
        chain: Bip44Chain,
        gap_limit: Option<u32>,
    ) -> MmResult<PlannedNewAddress, HDWalletRpcError> {
        init_get_new_address::common_impl::plan_new_address(self, account_id, chain, gap_limit).await
    }

    fn device_address_request(&self) -> MmResult<DeviceAddressRequest, HDWalletRpcError> {
        init_get_new_address::common_impl::utxo_device_address_request(self)
    }

    async fn record_new_address(
        &self,
        planned: &PlannedNewAddress,
        on_recorded: &(dyn Fn() -> MmResult<(), HDWalletRpcError> + Sync),
    ) -> MmResult<GetNewHDAddressResponse, HDWalletRpcError> {
        init_get_new_address::common_impl::record_new_address(self, planned, on_recorded).await
    }
}

#[async_trait]
impl HDWalletRpcOps for UtxoStandardCoin {
    async fn get_new_address_rpc(
        &self,
        params: GetNewHDAddressParams,
    ) -> MmResult<GetNewHDAddressResponse, HDWalletRpcError> {
        hd_wallet::common_impl::get_new_address_rpc(self, params).await
    }
}

#[async_trait]
impl HDWalletBalanceOps for UtxoStandardCoin {
    type HDAddressScanner = UtxoAddressScanner;

    async fn produce_hd_address_scanner(&self) -> BalanceResult<Self::HDAddressScanner> {
        utxo_common::produce_hd_address_scanner(self).await
    }

    async fn enable_hd_wallet<XPubExtractor>(
        &self,
        hd_wallet: &Self::HDWallet,
        xpub_extractor: Option<&XPubExtractor>,
        scan_policy: EnableCoinScanPolicy,
        min_addresses_number: u32,
        path_to_address: Option<HDAddressId>,
    ) -> MmResult<HDWalletBalance, EnableCoinBalanceError>
    where
        XPubExtractor: HDXPubExtractor + Sync,
    {
        coin_balance::common_impl::enable_hd_wallet(
            self,
            hd_wallet,
            xpub_extractor,
            scan_policy,
            min_addresses_number,
            path_to_address,
        )
        .await
    }

    async fn scan_for_new_addresses(
        &self,
        hd_wallet: &Self::HDWallet,
        hd_account: &mut Self::HDAccount,
        address_scanner: &Self::HDAddressScanner,
        gap_limit: u32,
    ) -> BalanceResult<Vec<HDAddressBalance>> {
        utxo_common::scan_for_new_addresses(self, hd_wallet, hd_account, address_scanner, gap_limit).await
    }

    async fn all_known_addresses_balances(&self, hd_account: &Self::HDAccount) -> BalanceResult<Vec<HDAddressBalance>> {
        utxo_common::all_known_addresses_balances(self, hd_account).await
    }

    async fn known_address_balance(&self, address: &Self::Address) -> BalanceResult<CoinBalance> {
        utxo_common::address_balance(self, address).await
    }

    async fn known_addresses_balances(
        &self,
        addresses: Vec<Self::Address>,
    ) -> BalanceResult<Vec<(Self::Address, CoinBalance)>> {
        utxo_common::addresses_balances(self, addresses).await
    }
}

impl HDWalletCoinWithStorageOps for UtxoStandardCoin {
    fn hd_wallet_storage<'a>(&self, hd_wallet: &'a Self::HDWallet) -> &'a HDWalletCoinStorage {
        &hd_wallet.hd_wallet_storage
    }
}

#[async_trait]
impl AccountBalanceRpcOps for UtxoStandardCoin {
    async fn account_balance_rpc(
        &self,
        params: AccountBalanceParams,
    ) -> MmResult<HDAccountBalanceResponse, HDAccountBalanceRpcError> {
        account_balance::common_impl::account_balance_rpc(self, params).await
    }
}

#[async_trait]
impl InitScanAddressesRpcOps for UtxoStandardCoin {
    async fn init_scan_for_new_addresses_rpc(
        &self,
        params: ScanAddressesParams,
    ) -> MmResult<ScanAddressesResponse, HDAccountBalanceRpcError> {
        init_scan_for_new_addresses::common_impl::scan_for_new_addresses_rpc(self, params).await
    }
}

#[async_trait]
impl InitAccountBalanceRpcOps for UtxoStandardCoin {
    async fn init_account_balance_rpc(
        &self,
        params: InitAccountBalanceParams,
    ) -> MmResult<HDAccountBalance, HDAccountBalanceRpcError> {
        init_account_balance::common_impl::init_account_balance_rpc(self, params).await
    }
}

#[async_trait]
impl InitCreateHDAccountRpcOps for UtxoStandardCoin {
    async fn init_create_account_rpc<XPubExtractor>(
        &self,
        params: CreateNewAccountParams,
        xpub_extractor: Option<&XPubExtractor>,
        created_account: &CreatedAccount,
    ) -> MmResult<HDAccountBalance, HDWalletRpcError>
    where
        XPubExtractor: HDXPubExtractor + Sync,
    {
        init_create_account::common_impl::init_create_new_account_rpc(self, params, xpub_extractor, created_account)
            .await
    }
}
