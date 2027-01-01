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
use crate::utxo::utxo_builder::{MergeUtxoArcOps, UtxoCoinBuildError, UtxoCoinBuilder, UtxoCoinBuilderCommonOps,
                                UtxoFieldsWithGlobalHDBuilder, UtxoFieldsWithHardwareWalletBuilder,
                                UtxoFieldsWithIguanaPrivKeyBuilder};
use crate::SpendSafeAmountError;
use crate::{eth, CanRefundHtlc, CoinBalance, CoinWithDerivationMethod, DelegationError, DelegationFut, DexFee,
            GetWithdrawSenderAddress, NegotiateSwapContractAddrErr, PrivKeyBuildPolicy, RawTransactionFut,
            SignRawTransactionRequest, SignatureResult, StakingInfosFut, SwapOps, TradePreimageValue, TransactionFut,
            UnexpectedDerivationMethod, ValidateAddressResult, ValidateFeeArgs, ValidatePaymentInput,
            VerificationResult, WatcherOps, WithdrawFut, WithdrawSenderAddress};
use common::mm_number::MmNumber;
use crypto::trezor::utxo::TrezorUtxoCoin;
use crypto::Bip44Chain;
use ethereum_types::H160;
use futures::{FutureExt, TryFutureExt};
use keys::AddressHashEnum;
use mm2_metrics::MetricsArc;
use serde::Serialize;
use utxo_signer::UtxoSignerOps;

#[derive(Debug, Display)]
pub enum Qrc20AddressError {
    UnexpectedDerivationMethod(String),
    ScriptHashTypeNotSupported { script_hash_type: String },
}

impl From<UnexpectedDerivationMethod> for Qrc20AddressError {
    fn from(e: UnexpectedDerivationMethod) -> Self { Qrc20AddressError::UnexpectedDerivationMethod(e.to_string()) }
}

impl From<ScriptHashTypeNotSupported> for Qrc20AddressError {
    fn from(e: ScriptHashTypeNotSupported) -> Self {
        Qrc20AddressError::ScriptHashTypeNotSupported {
            script_hash_type: e.script_hash_type,
        }
    }
}

#[derive(Debug, Display)]
pub struct ScriptHashTypeNotSupported {
    pub script_hash_type: String,
}

impl From<ScriptHashTypeNotSupported> for WithdrawError {
    fn from(e: ScriptHashTypeNotSupported) -> Self { WithdrawError::InvalidAddress(e.to_string()) }
}

#[path = "qtum_delegation.rs"] mod qtum_delegation;
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "format")]
pub enum QtumAddressFormat {
    /// Standard Qtum/UTXO address format.
    #[serde(rename = "wallet")]
    Wallet,
    /// Contract address format. The same as used in ETH/ERC20.
    /// Note starts with "0x" prefix.
    #[serde(rename = "contract")]
    Contract,
}

pub trait QtumDelegationOps {
    fn add_delegation(&self, request: QtumDelegationRequest) -> DelegationFut;

    fn get_delegation_infos(&self) -> StakingInfosFut;

    fn remove_delegation(&self) -> DelegationFut;

    fn generate_pod(&self, addr_hash: AddressHashEnum) -> Result<keys::Signature, MmError<DelegationError>>;
}

#[async_trait]
pub trait QtumBasedCoin: UtxoCommonOps + MarketCoinOps {
    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String> {
        let to_address_format: QtumAddressFormat =
            json::from_value(to_address_format).map_err(|e| ERRL!("Error on parse Qtum address format {:?}", e))?;
        let from_address = try_s!(self.utxo_address_from_any_format(from));
        // CRD ch.38 R38.6.2a item 7: a Taproot address has no form of another kind.
        if from_address.hash.is_witness_v1_program() {
            return ERR!("A Taproot address cannot be converted: {}", from);
        }
        match to_address_format {
            QtumAddressFormat::Wallet => Ok(from_address.to_string()),
            QtumAddressFormat::Contract => Ok(try_s!(display_as_contract_address(from_address))),
        }
    }

    /// Try to parse address from either wallet (UTXO) format or contract format.
    fn utxo_address_from_any_format(&self, from: &str) -> Result<Address, String> {
        let utxo_err = match Address::from_str(from) {
            Ok(addr) => {
                let is_p2pkh = addr.prefix == self.as_ref().conf.pub_addr_prefix
                    && addr.t_addr_prefix == self.as_ref().conf.pub_t_addr_prefix;
                if is_p2pkh {
                    return Ok(addr);
                }
                "Address has invalid prefixes".to_string()
            },
            Err(e) => e.to_string(),
        };
        let utxo_segwit_err = match Address::from_segwitaddress(
            from,
            self.as_ref().conf.checksum_type,
            self.as_ref().conf.pub_addr_prefix,
            self.as_ref().conf.pub_t_addr_prefix,
        ) {
            Ok(addr) => {
                let is_segwit =
                    addr.hrp.is_some() && addr.hrp == self.as_ref().conf.bech32_hrp && self.as_ref().conf.segwit;
                if is_segwit {
                    return Ok(addr);
                }
                "Address has invalid hrp".to_string()
            },
            Err(e) => e,
        };
        let contract_err = match contract_addr_from_str(from) {
            Ok(contract_addr) => return Ok(self.utxo_addr_from_contract_addr(contract_addr)),
            Err(e) => e,
        };
        ERR!(
            "error on parse wallet address: {:?}, {:?}, error on parse contract address: {:?}",
            utxo_err,
            utxo_segwit_err,
            contract_err,
        )
    }

    fn utxo_addr_from_contract_addr(&self, address: H160) -> Address {
        let utxo = self.as_ref();
        Address {
            prefix: utxo.conf.pub_addr_prefix,
            t_addr_prefix: utxo.conf.pub_t_addr_prefix,
            hash: AddressHashEnum::AddressHash(address.0.into()),
            checksum_type: utxo.conf.checksum_type,
            hrp: utxo.conf.bech32_hrp.clone(),
            addr_format: self.addr_format().clone(),
        }
    }

    fn my_addr_as_contract_addr(&self) -> MmResult<H160, Qrc20AddressError> {
        let my_address = self
            .as_ref()
            .derivation_method
            .iguana_or_err()
            .mm_err(Into::into)?
            .clone();
        contract_addr_from_utxo_addr(my_address).mm_err(Qrc20AddressError::from)
    }

    fn utxo_address_from_contract_addr(&self, address: H160) -> Address {
        let utxo = self.as_ref();
        Address {
            prefix: utxo.conf.pub_addr_prefix,
            t_addr_prefix: utxo.conf.pub_t_addr_prefix,
            hash: AddressHashEnum::AddressHash(address.0.into()),
            checksum_type: utxo.conf.checksum_type,
            hrp: utxo.conf.bech32_hrp.clone(),
            addr_format: self.addr_format().clone(),
        }
    }

    fn contract_address_from_raw_pubkey(&self, pubkey: &[u8]) -> Result<H160, String> {
        let utxo = self.as_ref();
        let qtum_address = try_s!(utxo_common::address_from_raw_pubkey(
            pubkey,
            utxo.conf.pub_addr_prefix,
            utxo.conf.pub_t_addr_prefix,
            utxo.conf.checksum_type,
            utxo.conf.bech32_hrp.clone(),
            self.addr_format().clone()
        ));
        let contract_addr = try_s!(contract_addr_from_utxo_addr(qtum_address));
        Ok(contract_addr)
    }

    fn is_qtum_unspent_mature(&self, output: &RpcTransaction) -> bool {
        let is_qrc20_coinbase = output.vout.iter().any(|x| x.is_empty());
        let is_coinbase = output.is_coinbase() || is_qrc20_coinbase;
        !is_coinbase || output.confirmations >= self.as_ref().conf.mature_confirmations
    }
}

pub struct QtumCoinBuilder<'a> {
    ctx: &'a MmArc,
    ticker: &'a str,
    conf: &'a Json,
    activation_params: &'a UtxoActivationParams,
    priv_key_policy: PrivKeyBuildPolicy,
}

#[async_trait]
impl<'a> UtxoCoinBuilderCommonOps for QtumCoinBuilder<'a> {
    fn ctx(&self) -> &MmArc { self.ctx }

    fn conf(&self) -> &Json { self.conf }

    fn activation_params(&self) -> &UtxoActivationParams { self.activation_params }

    fn ticker(&self) -> &str { self.ticker }

    fn shared_electrum_platform(&self) -> Option<&str> { Some(self.ticker) }

    fn check_utxo_maturity(&self) -> bool { self.activation_params().check_utxo_maturity.unwrap_or(true) }
}

impl<'a> UtxoFieldsWithIguanaPrivKeyBuilder for QtumCoinBuilder<'a> {}

impl<'a> UtxoFieldsWithGlobalHDBuilder for QtumCoinBuilder<'a> {}

impl<'a> UtxoFieldsWithHardwareWalletBuilder for QtumCoinBuilder<'a> {}

#[async_trait]
impl<'a> UtxoCoinBuilder for QtumCoinBuilder<'a> {
    type ResultCoin = QtumCoin;
    type Error = UtxoCoinBuildError;

    fn priv_key_policy(&self) -> PrivKeyBuildPolicy { self.priv_key_policy.clone() }

    async fn build(self) -> MmResult<Self::ResultCoin, Self::Error> {
        let utxo = self.build_utxo_fields().await?;
        let utxo_arc = UtxoArc::new(utxo);
        let utxo_weak = utxo_arc.downgrade();
        let result_coin = QtumCoin::from(utxo_arc);

        self.spawn_merge_utxo_loop_if_required(utxo_weak, QtumCoin::from);
        Ok(result_coin)
    }
}

impl<'a> MergeUtxoArcOps<QtumCoin> for QtumCoinBuilder<'a> {}

impl<'a> QtumCoinBuilder<'a> {
    pub fn new(
        ctx: &'a MmArc,
        ticker: &'a str,
        conf: &'a Json,
        activation_params: &'a UtxoActivationParams,
        priv_key_policy: PrivKeyBuildPolicy,
    ) -> Self {
        QtumCoinBuilder {
            ctx,
            ticker,
            conf,
            activation_params,
            priv_key_policy,
        }
    }
}

#[derive(Clone, Debug)]
pub struct QtumCoin {
    utxo_arc: UtxoArc,
}

impl AsRef<UtxoCoinFields> for QtumCoin {
    fn as_ref(&self) -> &UtxoCoinFields { &self.utxo_arc }
}

impl From<UtxoArc> for QtumCoin {
    fn from(coin: UtxoArc) -> QtumCoin { QtumCoin { utxo_arc: coin } }
}

impl From<QtumCoin> for UtxoArc {
    fn from(coin: QtumCoin) -> Self { coin.utxo_arc }
}

pub async fn qtum_coin_with_priv_key(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    activation_params: &UtxoActivationParams,
    priv_key: &[u8],
) -> Result<QtumCoin, String> {
    let priv_key_policy = PrivKeyBuildPolicy::IguanaPrivKey(keys::Secret::from(priv_key));
    let coin = try_s!(
        QtumCoinBuilder::new(ctx, ticker, conf, activation_params, priv_key_policy)
            .build()
            .await
    );
    Ok(coin)
}

impl QtumBasedCoin for QtumCoin {}

#[derive(Clone, Debug, Deserialize)]
pub struct QtumDelegationRequest {
    pub address: String,
    pub fee: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QtumStakingInfosDetails {
    pub amount: BigDecimal,
    pub staker: Option<String>,
    pub am_i_staking: bool,
    pub is_staking_supported: bool,
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxBroadcastOps for QtumCoin {
    async fn broadcast_tx(&self, tx: &UtxoTx) -> Result<H256Json, MmError<BroadcastTxErr>> {
        utxo_common::broadcast_tx(self, tx).await
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxGenerationOps for QtumCoin {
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
impl GetUtxoListOps for QtumCoin {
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
impl GetUtxoMapOps for QtumCoin {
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

#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoCommonOps for QtumCoin {
    async fn get_htlc_spend_fee(&self, tx_size: u64) -> UtxoRpcResult<u64> {
        utxo_common::get_htlc_spend_fee(self, tx_size).await
    }

    /// QTUM's QRC20 tokens send from the address of the node's own key pair, so they share QTUM's ledger when QTUM
    /// is activated with that key pair (not on an address of an HD account).
    fn chain_ledger_scope(&self) -> crate::utxo::chain_room::LedgerScope {
        let fields = self.as_ref();
        let tokens_share = matches!(
            (&fields.derivation_method, &fields.priv_key_policy),
            (crate::DerivationMethod::Iguana(_), crate::PrivKeyPolicy::KeyPair(_))
        );
        crate::utxo::chain_room::LedgerScope::platform(&self.as_ref().conf.ticker, tokens_share)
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

    fn is_unspent_mature(&self, output: &RpcTransaction) -> bool { self.is_qtum_unspent_mature(output) }

    async fn calc_interest_of_tx(
        &self,
        _tx: &UtxoTx,
        _input_transactions: &mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<u64> {
        MmError::err(UtxoRpcError::Internal(
            "QTUM coin doesn't support transaction rewards".to_owned(),
        ))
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
impl UtxoStandardOps for QtumCoin {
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
impl SwapOps for QtumCoin {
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
        taker_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_maker_spends_taker_payment(self.clone(), taker_tx, time_lock, taker_pub, secret, htlc_privkey)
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
impl WatcherOps for QtumCoin {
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

impl MarketCoinOps for QtumCoin {
    fn ticker(&self) -> &str { &self.utxo_arc.conf.ticker }

    fn my_address(&self) -> Result<String, String> { utxo_common::my_address(self) }

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>> {
        let pubkey = utxo_common::my_public_key(self.as_ref())?;
        Ok(pubkey.to_string())
    }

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
impl MmCoin for QtumCoin {
    fn is_asset_chain(&self) -> bool { utxo_common::is_asset_chain(&self.utxo_arc) }

    fn no_local_swap_key(&self) -> bool { utxo_common::no_local_swap_key(self) }

    fn chain_disagreement(&self) -> Option<String> { crate::utxo::electrum_chain_disagreement(&self.utxo_arc) }

    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        crate::swap_evidence::effective_policy(crate::swap_evidence::SwapFamily::Qtum, &self.utxo_arc.swap_evidence)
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

    /// Check if the `to_address_format` is standard and if the `from` address is standard UTXO address.
    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String> {
        QtumBasedCoin::convert_to_address(self, from, to_address_format)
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
}

#[async_trait]
impl GetWithdrawSenderAddress for QtumCoin {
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
impl InitWithdrawCoin for QtumCoin {
    async fn init_withdraw(
        &self,
        ctx: MmArc,
        req: WithdrawRequest,
        task_handle: &WithdrawTaskHandle,
    ) -> Result<TransactionDetails, MmError<WithdrawError>> {
        utxo_common::init_withdraw(ctx, self.clone(), req, task_handle).await
    }
}

impl UtxoSignerOps for QtumCoin {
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

impl CoinWithDerivationMethod for QtumCoin {
    type Address = Address;
    type HDWallet = UtxoHDWallet;

    fn derivation_method(&self) -> &DerivationMethod<Self::Address, Self::HDWallet> {
        utxo_common::derivation_method(self.as_ref())
    }
}

#[async_trait]
impl ExtractExtendedPubkey for QtumCoin {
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
impl HDWalletCoinOps for QtumCoin {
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
impl HDWalletBalanceOps for QtumCoin {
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

impl HDWalletCoinWithStorageOps for QtumCoin {
    fn hd_wallet_storage<'a>(&self, hd_wallet: &'a Self::HDWallet) -> &'a HDWalletCoinStorage {
        &hd_wallet.hd_wallet_storage
    }
}

#[async_trait]
impl InitGetNewAddressRpcOps for QtumCoin {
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
impl HDWalletRpcOps for QtumCoin {
    async fn get_new_address_rpc(
        &self,
        params: GetNewHDAddressParams,
    ) -> MmResult<GetNewHDAddressResponse, HDWalletRpcError> {
        hd_wallet::common_impl::get_new_address_rpc(self, params).await
    }
}

#[async_trait]
impl AccountBalanceRpcOps for QtumCoin {
    async fn account_balance_rpc(
        &self,
        params: AccountBalanceParams,
    ) -> MmResult<HDAccountBalanceResponse, HDAccountBalanceRpcError> {
        account_balance::common_impl::account_balance_rpc(self, params).await
    }
}

#[async_trait]
impl InitScanAddressesRpcOps for QtumCoin {
    async fn init_scan_for_new_addresses_rpc(
        &self,
        params: ScanAddressesParams,
    ) -> MmResult<ScanAddressesResponse, HDAccountBalanceRpcError> {
        init_scan_for_new_addresses::common_impl::scan_for_new_addresses_rpc(self, params).await
    }
}

#[async_trait]
impl InitAccountBalanceRpcOps for QtumCoin {
    async fn init_account_balance_rpc(
        &self,
        params: InitAccountBalanceParams,
    ) -> MmResult<HDAccountBalance, HDAccountBalanceRpcError> {
        init_account_balance::common_impl::init_account_balance_rpc(self, params).await
    }
}

#[async_trait]
impl InitCreateHDAccountRpcOps for QtumCoin {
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

/// Parse contract address (H160) from string.
/// Qtum Contract addresses have another checksum verification algorithm, because of this do not use [`eth::valid_addr_from_str`].
pub fn contract_addr_from_str(addr: &str) -> Result<H160, String> { eth::addr_from_str(addr) }

pub fn contract_addr_from_utxo_addr(address: Address) -> MmResult<H160, ScriptHashTypeNotSupported> {
    match address.hash {
        AddressHashEnum::AddressHash(h) => Ok(h.take().into()),
        AddressHashEnum::WitnessScriptHash(_) => MmError::err(ScriptHashTypeNotSupported {
            script_hash_type: "Witness".to_owned(),
        }),
        // CRD ch.38 R38.6.2a item 7: a Taproot program is no 20-byte hash of a contract call.
        AddressHashEnum::WitnessV1Program(_) => MmError::err(ScriptHashTypeNotSupported {
            script_hash_type: "Taproot".to_owned(),
        }),
    }
}

pub fn display_as_contract_address(address: Address) -> MmResult<String, ScriptHashTypeNotSupported> {
    let address = qtum::contract_addr_from_utxo_addr(address)?;
    Ok(format!("{:#02x}", address))
}
