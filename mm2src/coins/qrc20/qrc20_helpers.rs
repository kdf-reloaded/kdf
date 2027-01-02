// qrc20_helpers — Constructor, builder, internal methods, and UTXO trait implementations.

use super::*;
use crate::saved_fee::SaveFirst;
use crate::utxo::header_layout_fallback::HeaderReadPolicy;
use crate::utxo::min_fee_retry::{send_with_min_fee_retry, BuildFailure, BuiltSend, InputCheck, SendRate};
use crate::utxo::rpc_clients::UnspentConfirmation;
use crate::utxo::utxo_builder::UtxoConfBuilder;
use crate::utxo::{plain_if_not_saved, save_then_broadcast, UtxoCoinConf};

pub(crate) struct Qrc20CoinBuilder<'a> {
    ctx: &'a MmArc,
    ticker: &'a str,
    conf: &'a Json,
    activation_params: &'a Qrc20ActivationParams,
    priv_key: &'a [u8],
    platform: String,
    token_contract_address: H160,
}

impl<'a> Qrc20CoinBuilder<'a> {
    pub fn new(
        ctx: &'a MmArc,
        ticker: &'a str,
        conf: &'a Json,
        activation_params: &'a Qrc20ActivationParams,
        priv_key: &'a [u8],
        platform: String,
        token_contract_address: H160,
    ) -> Qrc20CoinBuilder<'a> {
        Qrc20CoinBuilder {
            ctx,
            ticker,
            conf,
            activation_params,
            priv_key,
            platform,
            token_contract_address,
        }
    }
}

#[async_trait]
impl<'a> UtxoCoinBuilderCommonOps for Qrc20CoinBuilder<'a> {
    fn ctx(&self) -> &MmArc { self.ctx }

    fn conf(&self) -> &Json { self.conf }

    fn activation_params(&self) -> &UtxoActivationParams { &self.activation_params.utxo_params }

    fn ticker(&self) -> &str { self.ticker }

    fn shared_electrum_platform(&self) -> Option<&str> { Some(self.platform.as_str()) }

    /// A token's sends are QTUM transactions: the chain is the platform's, and so is its limit.
    fn chain_limit_conf(&self) -> Option<Json> { Some(crate::coin_conf(self.ctx, &self.platform)) }

    /// The record a token shares is the record of its platform's chain, so its block window is read with the header
    /// read policy of the platform's entry, which the token's own entry need not match (CRD ch.38 R38.5B.10 item 5).
    /// With no entry for the platform, the token's own entry is the one description of that chain the node has. A
    /// platform entry whose header keys are invalid is not one either: the token reads with its own entry, logs one
    /// warning and activates as before.
    fn spent_record_read_policy(&self, own: &UtxoCoinConf) -> UtxoCoinBuildResult<HeaderReadPolicy> {
        let platform_conf = crate::coin_conf(self.ctx, &self.platform);
        if platform_conf.is_null() {
            return Ok(HeaderReadPolicy::for_conf(own));
        }
        let platform_policy = UtxoConfBuilder::new(&platform_conf, self.activation_params(), &self.platform)
            .with_header_layout_fallback_families(own.header_layout_fallback_families.clone())
            .header_read_policy();
        match platform_policy {
            Ok(policy) => Ok(policy),
            Err(e) => {
                common::log::warn!(
                    "{}: the header keys of the platform entry {} are invalid ({}); the block window of the shared \
                     recently-spent record is read with the token's own entry",
                    self.ticker,
                    self.platform,
                    e
                );
                Ok(HeaderReadPolicy::for_conf(own))
            },
        }
    }

    async fn decimals(&self, rpc_client: &UtxoRpcClientEnum) -> UtxoCoinBuildResult<u8> {
        if let Some(d) = self.conf()["decimals"].as_u64() {
            return Ok(d as u8);
        }
        // The decimals of the coin are a plain field of the built coin, so they cannot wait for a first read: while the
        // daemon is not to be asked at activation, an entry without them is refused.
        if matches!(rpc_client, UtxoRpcClientEnum::Native(client) if client.wallet_choice_pending()) {
            return MmError::err(UtxoCoinBuildError::DecimalsRequiredWithoutLocalDaemon {
                ticker: self.ticker.to_owned(),
            });
        }

        rpc_client
            .token_decimals(&self.token_contract_address)
            .compat()
            .await
            .map_to_mm(UtxoCoinBuildError::ErrorDetectingDecimals)
    }

    fn dust_amount(&self) -> u64 { QRC20_DUST }

    #[cfg(not(target_arch = "wasm32"))]
    fn confpath(&self) -> UtxoCoinBuildResult<PathBuf> {
        use crate::utxo::coin_daemon_data_dir;

        // Documented at https://github.com/jl777/coins#bitcoin-protocol-specific-json
        // "USERHOME/" prefix should be replaced with the user's home folder.
        let declared_confpath = match self.conf()["confpath"].as_str() {
            Some(path) if !path.is_empty() => path.trim(),
            _ => {
                let is_asset_chain = false;
                let platform = self.platform.to_lowercase();
                let data_dir =
                    coin_daemon_data_dir(&platform, is_asset_chain).map_to_mm(UtxoCoinBuildError::CantDetectDataDir)?;

                let confname = format!("{}.conf", platform);
                return Ok(data_dir.join(&confname[..]));
            },
        };

        let (confpath, rel_to_home) = match declared_confpath.strip_prefix("~/") {
            Some(stripped) => (stripped, true),
            None => match declared_confpath.strip_prefix("USERHOME/") {
                Some(stripped) => (stripped, true),
                None => (declared_confpath, false),
            },
        };

        if rel_to_home {
            let home = dirs::home_dir().or_mm_err(|| UtxoCoinBuildError::CantDetectUserHome)?;
            Ok(home.join(confpath))
        } else {
            Ok(confpath.into())
        }
    }

    fn check_utxo_maturity(&self) -> bool {
        if let Some(false) = self.activation_params.utxo_params.check_utxo_maturity {
            warn!("'check_utxo_maturity' is ignored because QRC20 gas refund is returned as a coinbase transaction");
        }
        true
    }

    /// Override [`UtxoCoinBuilderCommonOps::tx_cache`] to initialize TX cache with the platform ticker.
    /// Please note the method is overridden for Native mode only.
    #[inline]
    #[cfg(not(target_arch = "wasm32"))]
    fn tx_cache(&self) -> UtxoVerboseCacheShared {
        crate::utxo::tx_cache::fs_tx_cache::FsVerboseCache::new(self.platform.clone(), self.tx_cache_path())
            .into_shared()
    }
}

#[async_trait]
impl<'a> UtxoFieldsWithIguanaPrivKeyBuilder for Qrc20CoinBuilder<'a> {}

#[async_trait]
impl<'a> UtxoCoinWithIguanaPrivKeyBuilder for Qrc20CoinBuilder<'a> {
    type ResultCoin = Qrc20Coin;
    type Error = UtxoCoinBuildError;

    fn priv_key(&self) -> &[u8] { self.priv_key }

    async fn build(self) -> MmResult<Self::ResultCoin, Self::Error> {
        let utxo = self.build_utxo_fields_with_iguana_priv_key(self.priv_key()).await?;
        let inner = Qrc20CoinFields {
            utxo,
            platform: self.platform,
            contract_address: self.token_contract_address,
            swap_contract_address: self.activation_params.swap_contract_address,
            fallback_swap_contract: self.activation_params.fallback_swap_contract,
            history_abort: HistoryAbort::new(),
            capability_probes: CapabilityProbes::new(),
        };
        Ok(Qrc20Coin(Arc::new(inner)))
    }
}

pub async fn qrc20_coin_from_conf_and_params(
    ctx: &MmArc,
    ticker: &str,
    platform: &str,
    conf: &Json,
    params: &Qrc20ActivationParams,
    priv_key: &[u8],
    contract_address: H160,
) -> Result<Qrc20Coin, String> {
    let builder = Qrc20CoinBuilder::new(
        ctx,
        ticker,
        conf,
        params,
        priv_key,
        platform.to_owned(),
        contract_address,
    );
    let coin = try_s!(builder.build().await);
    // CRD ch.51 R100 item 4: a token over two or more Electrum hosts admits swaps once two of them have served the
    // contract-event history; the probe asks each once, in the background.
    coin.start_capability_probe();
    Ok(coin)
}

impl Qrc20Coin {
    /// `gas_fee` should be calculated by: gas_limit * gas_price * (count of contract calls),
    /// or should be sum of gas fee of all contract calls.
    pub async fn get_qrc20_tx_fee(&self, gas_fee: u64) -> Result<u64, String> {
        // A QRC20 coin has no ZIP 317 fee: the rule is for Zcash version 5 transparent transactions.
        let rate_per_kb = try_s!(self.get_tx_fee().await)
            .rate_per_kb()
            .ok_or_else(|| ERRL!("QRC20 coins do not support the ZIP 317 fee rule"))?;
        Ok(rate_per_kb + gas_fee)
    }

    /// The contract call that pays the taker fee: a transfer of the fee's total spend amount to the fee address.
    pub(crate) fn taker_fee_outputs(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
    ) -> Result<Vec<ContractCallOutput>, TransactionErr> {
        let to_address = try_tx_s!(self.contract_address_from_raw_pubkey(fee_addr));
        let amount = try_tx_s!(wei_from_big_decimal(
            &dex_fee.total_spend_amount().to_decimal(),
            self.utxo.decimals
        ));
        let transfer_output =
            try_tx_s!(self.transfer_output(to_address, amount, QRC20_GAS_LIMIT_DEFAULT, QRC20_GAS_PRICE_DEFAULT));
        Ok(vec![transfer_output])
    }

    /// Generate and send a transaction with the specified UTXO outputs.
    ///
    /// The lock of the address, the shared recently-spent record's guard, is held from the listing through the
    /// broadcast and the entry (CRD ch.38 D38.6.4Q.4 status note, items 3 and 4). A broadcast the backend refused
    /// enters nothing. The process-wide `UTXO_LOCK` is not taken.
    ///
    /// A broadcast the backend refuses for a fee below the node's minimum is repeated with the
    /// per-kilobyte part of the fee at a raised rate; the gas part is unchanged (CRD ch.38 R38.6.6o). The unspents
    /// and the guard of the first attempt are used again.
    pub async fn send_contract_calls(
        &self,
        outputs: Vec<ContractCallOutput>,
    ) -> Result<TransactionEnum, TransactionErr> {
        self.send_contract_calls_saving(outputs, None).await
    }

    /// [`Qrc20Coin::send_contract_calls`] with an optional `save` (CRD ch.51 R27). When it is given, every signed
    /// transaction is handed to `save` before its broadcast, through the UTXO send's own helper: a save that fails
    /// broadcasts nothing and enters nothing, and the broadcast counts an "already known" answer as sent and, after
    /// any other error, asks the backend once more whether it shows the transaction. Every version at a raised rate is
    /// handed to `save` before its own broadcast, so the record holds the bytes about to be broadcast. The inputs of
    /// every version are taken from the same list in the same order, so each spends the first input of all the earlier
    /// ones, and no two of them can both be mined. The check whether a saved payment is dead
    /// ([`crate::utxo::payment_dead`]) relies on the shared first input: it looks at that input only, and a new payment
    /// is signed once it is spent.
    ///
    /// The guard of the recently spent outputs is held from the listing to the entry, as for the plain send.
    pub(crate) async fn send_contract_calls_saving(
        &self,
        outputs: Vec<ContractCallOutput>,
        save: Option<SaveFirst>,
    ) -> Result<TransactionEnum, TransactionErr> {
        let save_was_given = save.is_some();
        let (unspents, mut recently_spent) = self
            .qrc20_unspents()
            .await
            .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))?;
        let my_address = self
            .utxo
            .derivation_method
            .iguana_or_err()
            .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))?;
        let (signed, spent) = send_with_min_fee_retry(
            &self.utxo,
            true,
            InputCheck::Wallet {
                address: my_address,
                recently_spent: &recently_spent,
            },
            |rate| {
                let (unspents, outputs) = (unspents.clone(), outputs.clone());
                async move {
                    let (GenerateQrc20TxResult { signed, spent, .. }, normal_fee) = self
                        .build_qrc20_transaction(unspents, outputs, rate)
                        .await
                        .map_err(|e| BuildFailure::Failed(TransactionErr::Plain(ERRL!("{}", e))))?;
                    Ok(BuiltSend {
                        tx: signed,
                        spent,
                        normal_fee,
                    })
                }
            },
            |tx| {
                let save = save.clone();
                async move {
                    match save {
                        Some(save) => save_then_broadcast(self, &tx, save).await,
                        None => self
                            .utxo
                            .rpc_client
                            .send_transaction(&tx)
                            .compat()
                            .await
                            .map(|_| ())
                            .map_err(|e| format!("{}:{}] {:?}", file!(), line!(), e)),
                    }
                }
            },
        )
        .await
        .map_err(|err| plain_if_not_saved(err, save_was_given))?;
        recently_spent.add_spent(spent, signed.hash(), signed.outputs.clone());
        Ok(signed.into())
    }

    /// Generate Qtum UTXO transaction with contract calls.
    ///
    /// Returns the listed unspents the transaction was built from, and the guard of the shared recently-spent record
    /// that the listing took. The caller holds it for as long as the transaction is not yet entered: through the
    /// broadcast and the entry for a send, through the pending entry for a withdraw.
    pub(crate) async fn generate_qrc20_transaction(
        &self,
        contract_outputs: Vec<ContractCallOutput>,
    ) -> Result<(GenerateQrc20TxResult, Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>), MmError<Qrc20GenTxError>>
    {
        let (unspents, recently_spent) = self.qrc20_unspents().await?;
        let (generated, _) = self
            .build_qrc20_transaction(unspents.clone(), contract_outputs, SendRate::First { kept_rate: None })
            .await?;
        Ok((generated, unspents, recently_spent))
    }

    /// The unspents of the coin's address in spending order (confirmed first, then not known, then unconfirmed;
    /// ascending by value in each group) and the guard of the shared recently-spent record.
    async fn qrc20_unspents(
        &self,
    ) -> Result<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>), MmError<Qrc20GenTxError>> {
        let my_address = self.utxo.derivation_method.iguana_or_err().mm_err(Into::into)?;
        self.get_unspent_ordered_list(my_address).await.mm_err(Into::into)
    }

    /// Builds and signs the transaction of `contract_outputs` over `unspents` at `rate`, and returns it with the
    /// coin's normal fee of it (CRD ch.38 R38.6.6o).
    async fn build_qrc20_transaction(
        &self,
        unspents: Vec<UnspentInfo>,
        contract_outputs: Vec<ContractCallOutput>,
        rate: SendRate,
    ) -> Result<(GenerateQrc20TxResult, ActualTxFee), MmError<Qrc20GenTxError>> {
        let mut gas_fee = 0;
        let mut outputs = Vec::with_capacity(contract_outputs.len());
        for output in contract_outputs {
            gas_fee += output.gas_limit * output.gas_price;
            outputs.push(TransactionOutput::from(output));
        }

        let builder = UtxoTxBuilder::new(self)
            .add_available_inputs(unspents)
            .add_outputs(outputs)
            .with_gas_fee(gas_fee);
        let ((unsigned, data), normal_fee) = rate.apply(builder).build_with_normal_fee().await.mm_err(Into::into)?;

        let spent = unsigned
            .inputs
            .iter()
            .map(|input| UnspentInfo {
                outpoint: input.previous_output,
                value: input.amount,
                height: None,
                // Only the outpoint and the value of a spent input are kept by the record.
                confirmation: UnspentConfirmation::NotKnown,
            })
            .collect();

        let my_address = self.utxo.derivation_method.iguana_or_err().mm_err(Into::into)?;
        let key_pair = self.utxo.priv_key_policy.key_pair_or_err().mm_err(Into::into)?;

        let prev_script = ScriptBuilder::build_p2pkh(&my_address.hash);
        let signed = sign_tx(
            unsigned,
            key_pair,
            prev_script,
            self.utxo.conf.signature_version,
            self.utxo.conf.fork_id,
        )
        .mm_err(Into::into)?;

        let miner_fee = data.fee_amount + data.unused_change.unwrap_or_default();
        Ok((
            GenerateQrc20TxResult {
                signed,
                spent,
                miner_fee,
                gas_fee,
            },
            normal_fee,
        ))
    }

    pub(crate) fn transfer_output(
        &self,
        to_addr: H160,
        amount: U256,
        gas_limit: u64,
        gas_price: u64,
    ) -> Qrc20AbiResult<ContractCallOutput> {
        let function = eth::ERC20_CONTRACT.function("transfer")?;
        let params = function.encode_input(&[Token::Address(to_addr), Token::Uint(amount)])?;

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

    pub(crate) async fn preimage_trade_fee_required_to_send_outputs(
        &self,
        contract_outputs: Vec<ContractCallOutput>,
        stage: &FeeApproxStage,
    ) -> TradePreimageResult<BigDecimal> {
        let decimals = self.as_ref().decimals;
        let mut gas_fee = 0;
        let mut outputs = Vec::with_capacity(contract_outputs.len());
        for output in contract_outputs {
            gas_fee += output.gas_limit * output.gas_price;
            outputs.push(TransactionOutput::from(output));
        }
        let fee_policy = FeePolicy::SendExact;
        let miner_fee =
            UtxoCommonOps::preimage_trade_fee_required_to_send_outputs(self, outputs, fee_policy, Some(gas_fee), stage)
                .await?;
        let gas_fee = big_decimal_from_sat(gas_fee as i64, decimals);
        Ok(miner_fee + gas_fee)
    }
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxBroadcastOps for Qrc20Coin {
    async fn broadcast_tx(&self, tx: &UtxoTx) -> Result<H256Json, MmError<BroadcastTxErr>> {
        utxo_common::broadcast_tx(self, tx).await
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxGenerationOps for Qrc20Coin {
    /// Get only QTUM transaction fee.
    async fn get_tx_fee(&self) -> UtxoRpcResult<ActualTxFee> { utxo_common::get_tx_fee(&self.utxo).await }

    async fn calc_interest_if_required(
        &self,
        unsigned: TransactionInputSigner,
        data: AdditionalTxData,
        my_script_pub: ScriptBytes,
    ) -> UtxoRpcResult<(TransactionInputSigner, AdditionalTxData)> {
        utxo_common::calc_interest_if_required(self, unsigned, data, my_script_pub).await
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
impl GetUtxoListOps for Qrc20Coin {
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
impl UtxoCommonOps for Qrc20Coin {
    async fn get_htlc_spend_fee(&self, tx_size: u64) -> UtxoRpcResult<u64> {
        utxo_common::get_htlc_spend_fee(self, tx_size).await
    }

    /// The tokens of one platform share one ledger. Whether QTUM shares it too depends on the address QTUM is
    /// activated on, which the token does not know: a token's check counts QTUM's own start-up entries and leaves them
    /// for QTUM's check to take.
    fn chain_ledger_scope(&self) -> crate::utxo::chain_room::LedgerScope {
        crate::utxo::chain_room::LedgerScope::token(&self.utxo.conf.ticker, &self.platform, false)
    }

    fn addresses_from_script(&self, script: &Script) -> Result<Vec<UtxoAddress>, String> {
        utxo_common::addresses_from_script(self, script)
    }

    fn denominate_satoshis(&self, satoshi: i64) -> f64 { utxo_common::denominate_satoshis(&self.utxo, satoshi) }

    fn my_public_key(&self) -> Result<&Public, MmError<UnexpectedDerivationMethod>> {
        utxo_common::my_public_key(self.as_ref())
    }

    fn address_from_str(&self, address: &str) -> Result<UtxoAddress, String> {
        let address = utxo_common::checked_address_from_str(self, address)?;
        // CRD ch.38 R38.6.2a item 7: a QRC20 token never takes a Taproot address, whatever its coins entry carries.
        if address.hash.is_witness_v1_program() {
            return ERR!("A QRC20 token does not take a Taproot address: {}", address);
        }
        Ok(address)
    }

    async fn get_current_mtp(&self) -> UtxoRpcResult<u32> { utxo_common::get_current_mtp(&self.utxo).await }

    fn is_unspent_mature(&self, output: &RpcTransaction) -> bool { self.is_qtum_unspent_mature(output) }

    async fn calc_interest_of_tx(
        &self,
        _tx: &UtxoTx,
        _input_transactions: &mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<u64> {
        MmError::err(UtxoRpcError::Internal(
            "QRC20 coin doesn't support transaction rewards".to_owned(),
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
        redeem_script: ScriptBytes,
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
        let fut = async move { utxo_common::get_verbose_transactions_from_cache_or_rpc(&selfi.utxo, tx_ids).await };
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
        utxo_common::p2sh_tx_locktime(self, &self.utxo.conf.ticker, htlc_locktime).await
    }

    fn addr_format(&self) -> &UtxoAddressFormat { utxo_common::addr_format(self) }

    fn addr_format_for_standard_scripts(&self) -> UtxoAddressFormat {
        utxo_common::addr_format_for_standard_scripts(self)
    }

    fn address_from_pubkey(&self, pubkey: &Public) -> Address {
        let conf = &self.utxo.conf;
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
