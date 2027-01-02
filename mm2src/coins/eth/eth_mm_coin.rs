//! MmCoin, ParseCoinAssocTypes, and V2 swap trait implementations for EthCoin.

use super::*;
use crate::rpc_command::init_withdraw::{InitWithdrawCoin, WithdrawInProgressStatus, WithdrawTaskHandle};
use crate::FundingSpendMinFeeError;
#[cfg(not(target_arch = "wasm32"))]
use common::request_caller::{with_caller, RequestCaller};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EthTxFeeDetails {
    pub(crate) coin: String,
    pub(crate) gas: u64,
    /// WEI units per 1 gas
    pub(crate) gas_price: BigDecimal,
    pub(crate) total_fee: BigDecimal,
}

impl EthTxFeeDetails {
    pub fn new(gas: U256, gas_price: U256, coin: &str) -> NumConversResult<EthTxFeeDetails> {
        let total_fee = gas * gas_price;
        // Fees are always paid in ETH, can use 18 decimals by default
        let total_fee = u256_to_big_decimal(total_fee, 18)?;
        let gas_price = u256_to_big_decimal(gas_price, 18)?;

        Ok(EthTxFeeDetails {
            coin: coin.to_owned(),
            gas: gas.as_u64(),
            gas_price,
            total_fee,
        })
    }
}

#[async_trait]
impl InitWithdrawCoin for EthCoin {
    async fn init_withdraw(
        &self,
        ctx: MmArc,
        req: WithdrawRequest,
        task_handle: &WithdrawTaskHandle,
    ) -> Result<TransactionDetails, MmError<WithdrawError>> {
        // CRD §50 / R49.6: an EVM coin under the Trezor signing policy is signed
        // by the device through the task path; route to the dedicated device flow
        // (which performs its own validation, incl. the R50.20 TRON rejection).
        #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
        if matches!(self.signer, EthSigner::Trezor(_)) {
            return crate::eth::eth_trezor_withdraw::withdraw_trezor_impl(ctx, self.clone(), req, task_handle).await;
        }
        validate_evm_withdraw_request(self, &req)?;
        task_handle
            .update_in_progress_status(WithdrawInProgressStatus::GeneratingTransaction)
            .mm_err(WithdrawError::from)?;
        withdraw_impl_with_progress(ctx, self.clone(), req, Some(task_handle)).await
    }
}

impl EthCoin {
    /// Whether the coin is kept out of orders and swaps by the TRON swap switch: a TRX or TRC20 coin while
    /// `tron_swaps_available` is `false` (CRD ch.21 R-D1, R21.B3). Never an EVM coin.
    fn tron_swaps_switched_off(&self, tron_swaps_available: bool) -> bool {
        self.is_tron_family() && !tron_swaps_available
    }

    /// [`MmCoin::wallet_only`] with the TRON swap switch given, so a test can evaluate the answer with swaps on.
    pub(crate) fn wallet_only_with_switch(&self, ctx: &MmArc, tron_swaps_available: bool) -> bool {
        // A MetaMask or Trezor signer: this node holds no key that signs the coin's swap transactions.
        if self.no_local_swap_key() {
            return true;
        }
        if self.tron_swaps_switched_off(tron_swaps_available) {
            return true;
        }
        // CRD ch.35 R35.2.7 -- a custom token (inline `protocol`, no coins-config entry) is always
        // wallet-only; a config token follows its config entry.
        if self.custom_token {
            return true;
        }
        let coin_conf = crate::coin_conf(ctx, self.ticker());
        coin_conf["wallet_only"].as_bool().unwrap_or(false)
    }

    /// [`MmCoin::is_coin_protocol_supported`] with the TRON swap switch given.
    pub(crate) fn protocol_supported_with_switch(&self, tron_swaps_available: bool) -> bool {
        !self.tron_swaps_switched_off(tron_swaps_available)
    }
}

#[async_trait]
impl MmCoin for EthCoin {
    fn is_asset_chain(&self) -> bool { false }

    /// A signer without a local secret: a Trezor device (native) or a MetaMask session (WASM).
    fn no_local_swap_key(&self) -> bool { self.signer.local_secret().is_none() }

    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        use crate::swap_evidence::{effective_policy, SwapFamily};
        match self.coin_type {
            // TRON has adopted R100 (`R100_ADOPTED`): the policy stored at activation, over the TRON node list.
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => effective_policy(SwapFamily::Tron, &self.swap_evidence),
            _ => effective_policy(SwapFamily::Evm, &self.swap_evidence),
        }
    }

    async fn swap_evidence_ready(&self) -> Result<(), String> {
        self.evidence_ready(crate::swap_evidence::ReadyMode::Strict).await
    }

    async fn swap_evidence_ready_for_pause(&self) -> Result<(), String> {
        self.evidence_ready(crate::swap_evidence::ReadyMode::Pause).await
    }

    /// CRD R47.5.12 / R47.5.13a -- an EVM coin activated under the MetaMask
    /// signing policy is a non-swap (balance / address / `withdraw`) account: it
    /// holds no local secret, so it cannot derive a per-swap HTLC key-pair or
    /// produce the detached, framework-scheduled signatures atomic swaps require.
    /// Reporting it as `wallet_only` rejects it from a swap at the earliest
    /// practical lifecycle point -- order placement (`buy` / `sell` / `setprice`
    /// all gate on `wallet_only`) -- with a clean structured error, instead of
    /// letting it reach and abort inside a later HTLC key-derivation / signing
    /// path. WASM-only: the MetaMask policy exists only on the browser target. A coin under the Trezor signer
    /// (native) is wallet-only for the same reason: its key stays on the device ([`MmCoin::no_local_swap_key`]).
    ///
    /// A TRX or TRC20 coin follows its coins-config entry like an EVM coin while [`crate::TRON_SWAPS_AVAILABLE`] is
    /// `true`, and is wallet-only whatever its entry says while it is `false` (CRD ch.21 R-D1, R21.10B.9, R21.B3).
    /// Only order placement asks this.
    fn wallet_only(&self, ctx: &MmArc) -> bool { self.wallet_only_with_switch(ctx, crate::TRON_SWAPS_AVAILABLE) }

    fn get_raw_transaction(&self, req: RawTransactionRequest) -> RawTransactionFut {
        Box::new(get_raw_transaction_impl(self.clone(), req).boxed().compat())
    }

    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut {
        let ctx = try_f!(MmArc::from_weak(&self.ctx).or_mm_err(|| WithdrawError::InternalError("!ctx".to_owned())));
        // CRD R50.24 / R49.6: the direct legacy `withdraw` method does not support
        // Trezor user-action signing; clients must use the `task::withdraw` API.
        #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
        if let EthSigner::Trezor(signer) = &self.signer {
            if req.from.is_some() && matches!(self.coin_type, EthCoinType::Erc20 { .. }) {
                let refusal = crate::eth::eth_trezor_withdraw::refuse_direct_trezor_token_withdraw(
                    self.clone(),
                    signer.clone(),
                    req,
                );
                return Box::new(Box::pin(refusal).compat());
            }
            return Box::new(futures01::future::err(MmError::new(WithdrawError::UnsupportedError(
                "Unsupported under the Trezor signing policy: Trezor EVM withdrawals require the \
                     'task::withdraw' API for device user-action signing"
                    .to_owned(),
            ))));
        }
        Box::new(Box::pin(withdraw_impl(ctx, self.clone(), req)).compat())
    }

    fn decimals(&self) -> u8 { self.decimals }

    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String> {
        // CRD ch.21 D21.10B.2 (c): a TRON coin converts between the base58check and the `41...` hex form under
        // its own format values; the EVM `0x` form and the EVM format values are refused.
        if matches!(self.coin_type, EthCoinType::Tron | EthCoinType::Trc20 { .. }) {
            let format: crate::eth::tron::TronAddressFormat = json::from_value(to_address_format).map_err(|e| {
                ERRL!(
                    "Error on parse TRON address format, expected {{\"format\":\"base58\"}} or {{\"format\":\"hex\"}}: {:?}",
                    e
                )
            })?;
            return crate::eth::tron::TronAddress::convert(from, format).map_err(|e| ERRL!("{}", e));
        }
        let to_address_format: EthAddressFormat =
            json::from_value(to_address_format).map_err(|e| ERRL!("Error on parse ETH address format {:?}", e))?;
        match to_address_format {
            EthAddressFormat::SingleCase => ERR!("conversion is available only to mixed-case"),
            EthAddressFormat::MixedCase => {
                let _addr = try_s!(addr_from_str(from));
                Ok(checksum_address(from))
            },
        }
    }

    fn validate_address(&self, address: &str) -> ValidateAddressResult {
        let result = match &self.coin_type {
            // TRON addresses are Base58Check (or the 21-byte hex wire form), the same forms withdraw accepts.
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => crate::eth::tron::TronAddress::parse(address)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            EthCoinType::Eth | EthCoinType::Erc20 { .. } => self.address_from_str(address).map(|_| ()),
        };
        ValidateAddressResult {
            is_valid: result.is_ok(),
            reason: result.err(),
        }
    }

    fn process_history_loop(&self, ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send> {
        // The TRON history reads a provider's account listings over HTTP and runs on every target (CRD ch.21
        // §21.10C). It does nothing for a coin whose history is not enabled.
        if self.is_tron_family() {
            let coin = self.clone();
            let fut = async move {
                crate::eth::tron::history::tron_history_loop(coin, ctx).await;
                Ok(())
            };
            return Box::new(fut.boxed().compat());
        }
        cfg_wasm32! {
            ctx.log.log(
                "🤔",
                &[&"tx_history", &self.ticker],
                &ERRL!("Transaction history is not supported for ETH/ERC20 coins"),
            );
            return Box::new(futures01::future::ok(()));
        }
        cfg_native! {
            let coin = self.clone();
            // Its node requests count under `history` (CRD ch.35, status note of 2026-12-26 after T35.67, item 2).
            let fut = with_caller(RequestCaller::History, async move {
                match coin.coin_type {
                    EthCoinType::Eth => coin.process_eth_history(&ctx).await,
                    EthCoinType::Erc20 { ref token_addr, .. } => coin.process_erc20_history(*token_addr, &ctx).await,
                    // A TRON coin is served above.
                    EthCoinType::Tron | EthCoinType::Trc20 { .. } => {},
                }
                Ok(())
            });
            Box::new(fut.boxed().compat())
        }
    }

    fn history_sync_status(&self) -> HistorySyncState { self.history_sync_state.lock().unwrap().clone() }

    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send> {
        // A TRX or TRC20 coin has no EVM gas price: its figure is the fee of a payment in TRX (CRD ch.21 §21.11C).
        if self.is_tron_family() {
            let coin = self.clone();
            let fut = async move {
                crate::eth::tron::swap::send::flat_trade_fee(&coin)
                    .await
                    .map_err(|e| e.to_string())
            };
            return Box::new(fut.boxed().compat());
        }
        let coin = self.clone();
        Box::new(
            self.get_gas_price()
                .map_err(|e| e.to_string())
                .and_then(move |gas_price| {
                    let fee = gas_price * U256::from(coin.gas_limit.eth_max_trade_gas);
                    let fee_coin = match &coin.coin_type {
                        EthCoinType::Eth => &coin.ticker,
                        EthCoinType::Erc20 { platform, .. } => platform,
                        // For TRON the fee is paid in TRX. TRC20 references its parent.
                        EthCoinType::Tron => &coin.ticker,
                        EthCoinType::Trc20 { platform, .. } => platform,
                    };
                    Ok(TradeFee {
                        coin: fee_coin.into(),
                        amount: try_s!(u256_to_big_decimal(fee, 18)).into(),
                        paid_from_trading_vol: false,
                    })
                }),
        )
    }

    async fn get_sender_trade_fee(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        self.sender_trade_fee_by_mode(value, stage, ReadMode::Fresh).await
    }

    async fn get_sender_trade_fee_by_mode(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
        mode: ReadMode,
    ) -> TradePreimageResult<TradeFee> {
        self.sender_trade_fee_by_mode(value, stage, mode).await
    }

    fn get_receiver_trade_fee(&self, stage: FeeApproxStage) -> TradePreimageFut<TradeFee> {
        let coin = self.clone();
        let fut = async move {
            // As `get_sender_trade_fee`: a TRX or TRC20 coin prices the spend in TRX (CRD ch.21 §21.11C).
            if coin.is_tron_family() {
                return crate::eth::tron::swap::send::receiver_trade_fee(&coin).await;
            }

            let gas_price = coin.get_gas_price().compat().await.mm_err(Into::into)?;
            let gas_price = increase_gas_price_by_stage(gas_price, &stage);
            let total_fee = gas_price
                * coin
                    .gas_limit
                    .receiver_preimage_gas(matches!(coin.coin_type, EthCoinType::Erc20 { .. }));
            let amount = u256_to_big_decimal(total_fee, 18).mm_err(Into::into)?;
            let fee_coin = match &coin.coin_type {
                EthCoinType::Eth => &coin.ticker,
                EthCoinType::Erc20 { platform, .. } => platform,
                EthCoinType::Tron => &coin.ticker,
                EthCoinType::Trc20 { platform, .. } => platform,
            };
            Ok(TradeFee {
                coin: fee_coin.into(),
                amount: amount.into(),
                paid_from_trading_vol: false,
            })
        };
        Box::new(fut.boxed().compat())
    }

    async fn get_fee_to_send_taker_fee(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        self.get_fee_to_send_taker_fee_by_mode(dex_fee_amount, stage, ReadMode::Fresh)
            .await
    }

    /// The gas estimate is made in `mode` (CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6): a fresh read,
    /// which is that of a swap, estimates with a fee fetched for the estimate (CRD ch.56 R6); a cached read, at order
    /// time, takes [`EthCoin::order_time_send_gas`]. Either way a failed estimate is explained by the balances as
    /// before.
    async fn get_fee_to_send_taker_fee_by_mode(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
        mode: ReadMode,
    ) -> TradePreimageResult<TradeFee> {
        let dex_fee_amount = wei_from_big_decimal(&dex_fee_amount, self.decimals).mm_err(Into::into)?;

        // pass the dummy params — preimage destination only, never broadcast.
        let netid = MmArc::from_weak(&self.ctx)
            .map(|c| c.netid())
            .unwrap_or(mm2_net_config::SUPPORTED_NETIDS[0]);
        let net_cfg = mm2_net_config::net_config_for(netid).ok_or_else(|| {
            TradePreimageError::InternalError(format!("no compiled network configuration for netid {netid}"))
        })?;
        let to_addr = addr_from_raw_pubkey(net_cfg.dex_fee_addr_raw_pubkey())
            .expect("addr_from_raw_pubkey should never fail with NetConfig dex_fee raw pubkey");
        // The last member is the gas limit `send_to_address` broadcasts this very transfer with (R57.4.2).
        let (eth_value, data, call_addr, fee_coin, send_gas_limit) = match &self.coin_type {
            EthCoinType::Eth => (
                dex_fee_amount,
                Vec::new(),
                &to_addr,
                &self.ticker,
                self.gas_limit.eth_send_coins,
            ),
            EthCoinType::Erc20 { platform, token_addr } => {
                let function = ERC20_CONTRACT.function("transfer")?;
                let data = function.encode_input(&[Token::Address(to_addr), Token::Uint(dex_fee_amount)])?;
                (0.into(), data, token_addr, platform, self.gas_limit.eth_send_erc20)
            },
            // A TRX or TRC20 coin prices the DEX-fee transfer in TRX (CRD ch.21 D21.B9, §21.11C).
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                let fee_address = crate::eth::tron::TronAddress::from_evm_address(to_addr);
                return crate::eth::tron::swap::send::dex_fee_send_fee(self, &fee_address, dex_fee_amount).await;
            },
        };

        let gas_price = self.get_gas_price().compat().await.mm_err(Into::into)?;
        let gas_price = increase_gas_price_by_stage(gas_price, &stage);
        let estimate_gas_req = CallRequest {
            value: Some(eth_value),
            data: Some(data.clone().into()),
            from: Some(self.my_address),
            to: *call_addr,
            gas: None,
            // The fee fields of the swap gas-fee policy are set by `estimate_gas_priced`, fetched for this
            // request and not taken from `gas_price` above (CRD ch.56 R6). A price must be supplied because
            // some smart contracts base their logic on gas price, e.g. TUSD:
            // https://github.com/KomodoPlatform/atomicDEX-API/issues/643
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
        };

        // `estimate_gas` reverts (e.g. Geth `-32016 "The execution failed due to an
        // exception."`, BSC `-32000 "gas required exceeds allowance (0)"`) when the
        // wallet cannot afford what it is asked to preimage. The exact RPC error text
        // is provider-specific, so instead of matching it we check the actual
        // balances and report whichever one falls short; any other failure is
        // propagated unchanged.
        // The fee that prices the estimation is fetched for it, and a failure to fetch it is not an estimation
        // failure, so it does not reach the balance checks below.
        let estimate = if mode == ReadMode::Fresh {
            let estimation_fee = self
                .fresh_estimation_fee(EstimationFeeSource::SwapPolicy)
                .compat()
                .await
                .mm_err(Into::into)?;
            self.estimate_gas_priced(estimate_gas_req, EstimationFeeSource::SwapPolicy, Some(estimation_fee))
                .await
                .map(|(gas, _fee)| gas)
        } else {
            // At order time the configured send limit or a cached estimate, and else an estimate priced by an
            // order-time fee (CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6).
            match self.order_time_send_gas(estimate_gas_req, to_addr).await {
                Ok(gas) => Ok(gas),
                Err((fee_err, true)) => return Err(fee_err).mm_err(TradePreimageError::from),
                Err((estimate_err, false)) => Err(estimate_err),
            }
        };
        let estimated_gas = match estimate {
            Ok(gas) => gas,
            // CRD ch.56 R5: a fee cap below the base fee is not a balance problem, so it is reported as what it
            // is before the balances are consulted. It reaches here only after the one retry of D5(a).
            Err(estimate_err) if matches!(estimate_err.get_inner(), Web3RpcError::FeeCapBelowBaseFee(_)) => {
                return Err(estimate_err).mm_err(TradePreimageError::from);
            },
            Err(estimate_err) => {
                let balance = self
                    .my_balance()
                    .compat()
                    .await
                    .mm_err(|balance_err| TradePreimageError::InternalError(balance_err.to_string()))?;
                if balance < dex_fee_amount {
                    let available = u256_to_big_decimal(balance, self.decimals).mm_err(Into::into)?;
                    let required = u256_to_big_decimal(dex_fee_amount, self.decimals).mm_err(Into::into)?;
                    return MmError::err(TradePreimageError::NotSufficientBalance {
                        coin: self.ticker.clone(),
                        available,
                        required,
                    });
                }

                // The wallet can hold plenty of the coin being sent and still be
                // unable to move it, because gas is paid in the platform coin. That
                // is the case the provider error explains least ("gas required
                // exceeds allowance (0)"), so check it explicitly. Reporting the
                // shortfall against `fee_coin` is what makes it actionable: when that
                // ticker differs from the traded one, callers map it onto
                // `NotSufficientBaseCoinBalance` ("not enough base coin BNB") and
                // treat the pair as having zero tradable volume instead of failing
                // the whole RPC.
                //
                // A failure to read that balance must not mask the original error, so
                // it only ever downgrades to propagating `estimate_err` below.
                if let Ok(platform_balance) = self.base_coin_balance().compat().await {
                    let min_gas_fee =
                        u256_to_big_decimal(U256::from(self.gas_limit.eth_send_coins) * gas_price, ETH_DECIMALS)
                            .mm_err(Into::into)?;
                    if platform_balance < min_gas_fee {
                        return MmError::err(TradePreimageError::NotSufficientBalance {
                            coin: fee_coin.to_string(),
                            available: platform_balance,
                            required: min_gas_fee,
                        });
                    }
                }

                return Err(estimate_err).mm_err(TradePreimageError::from);
            },
        };
        // CRD ch.57 R57.4.2: the quote is made at the gas limit `send_to_address` broadcasts the fee transfer
        // with, unless the switch asks for the estimate. The estimate above is made either way for its errors.
        let gas = if self.taker_fee_quote_at_limit {
            U256::from(send_gas_limit)
        } else {
            estimated_gas
        };
        let total_fee = gas * gas_price;
        let amount = u256_to_big_decimal(total_fee, 18).mm_err(Into::into)?;
        Ok(TradeFee {
            coin: fee_coin.into(),
            amount: amount.into(),
            paid_from_trading_vol: false,
        })
    }

    fn required_confirmations(&self) -> u64 { self.required_confirmations.load(AtomicOrdering::Relaxed) }

    fn requires_notarization(&self) -> bool { false }

    fn set_required_confirmations(&self, confirmations: u64) {
        self.required_confirmations
            .store(confirmations, AtomicOrdering::Relaxed);
    }

    fn set_requires_notarization(&self, _requires_nota: bool) {
        log!("Warning: set_requires_notarization doesn't take any effect on ETH/ERC20 coins");
    }

    fn swap_contract_address(&self) -> Option<BytesJson> { Some(BytesJson::from(&self.swap_contract_address.0[..])) }

    fn mature_confirmations(&self) -> Option<u32> { None }

    fn coin_protocol_info(&self) -> Vec<u8> { Vec::new() }

    /// Declines every new match for a TRX or TRC20 coin only while [`crate::TRON_SWAPS_AVAILABLE`] is `false`, so
    /// an order saved earlier, or a peer's request against one, cannot start a swap (CRD ch.21 R-D1, R21.B3); with
    /// it `true` a TRON coin accepts every counterparty, as an EVM coin does. This is asked only when an order is
    /// matched.
    fn is_coin_protocol_supported(&self, _info: &Option<Vec<u8>>) -> bool {
        self.protocol_supported_with_switch(crate::TRON_SWAPS_AVAILABLE)
    }
}

impl EthCoin {
    /// The sender-side trade fee of [`MmCoin::get_sender_trade_fee`], with the token's allowance for the swap contract
    /// read in `mode` (CRD ch.35, status note of 2026-12-27 after T35.69, item 4).
    pub(crate) async fn sender_trade_fee_by_mode(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
        mode: ReadMode,
    ) -> TradePreimageResult<TradeFee> {
        // A TRX or TRC20 coin prices its payment in TRX from the payment's dry run (CRD ch.21 §21.11C).
        if self.is_tron_family() {
            let (TradePreimageValue::Exact(amount) | TradePreimageValue::UpperBound(amount)) = value;
            return crate::eth::tron::swap::send::sender_trade_fee(self, &amount).await;
        }

        let gas_price = self.get_gas_price().compat().await.mm_err(Into::into)?;
        let gas_price = increase_gas_price_by_stage(gas_price, &stage);
        // The sender-side gas is the payment call plus the refund call: `eth_payment` + `eth_sender_refund`
        // for the platform coin, `erc20_payment` + `erc20_sender_refund` for a token (CRD R57.5.2, R57.3.4).
        // This consolidates the baseline's single 300000 constant. The upper-bound stages of R57.3.4 that
        // would split "payment only" from "payment plus refund" do not exist here yet (CRD D1), so every
        // stage reserves the refund leg, as the old constant did.
        let gas_limit = match self.coin_type {
            EthCoinType::Eth => self.gas_limit.sender_preimage_gas(false),
            EthCoinType::Erc20 { token_addr, .. } => {
                let value = match value {
                    TradePreimageValue::Exact(value) | TradePreimageValue::UpperBound(value) => {
                        wei_from_big_decimal(&value, self.decimals).mm_err(Into::into)?
                    },
                };
                // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: in an order-time check the allowance comes
                // through the cache; a swap start reads it fresh.
                let allowed = self
                    .allowance_by_mode(self.swap_contract_address, mode)
                    .await
                    .mm_err(Into::into)?;
                if allowed < value {
                    // estimate gas for the `approve` contract call

                    // The RAW estimate: the gas-estimate multiplier is not applied on the fee-quote path
                    // (CRD R57.5.3b item 6).
                    // Pass a dummy spender. Let's use `my_address`.
                    let spender = self.my_address;
                    let approve_function = ERC20_CONTRACT.function("approve")?;
                    let approve_data = approve_function.encode_input(&[Token::Address(spender), Token::Uint(value)])?;
                    // CRD ch.57, status note of 2026-12-31 after R57.5.3b: at order time the estimate through the
                    // cache; a swap start estimates afresh.
                    let approve_gas_limit = self
                        .approve_gas_by_mode(token_addr, spender, Bytes::from(approve_data), mode)
                        .await
                        .mm_err(Into::into)?;

                    // this gas_limit includes gas for `approve`, `erc20Payment` and `senderRefund` contract calls
                    self.gas_limit.sender_preimage_gas(true) + approve_gas_limit
                } else {
                    // this gas_limit includes gas for `erc20Payment` and `senderRefund` contract calls
                    self.gas_limit.sender_preimage_gas(true)
                }
            },
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => unreachable!("a TRON coin is served above"),
        };

        let total_fee = gas_limit * gas_price;
        let amount = u256_to_big_decimal(total_fee, 18).mm_err(Into::into)?;
        let fee_coin = match &self.coin_type {
            EthCoinType::Eth => &self.ticker,
            EthCoinType::Erc20 { platform, .. } => platform,
            EthCoinType::Tron => &self.ticker,
            EthCoinType::Trc20 { platform, .. } => platform,
        };
        Ok(TradeFee {
            coin: fee_coin.into(),
            amount: amount.into(),
            paid_from_trading_vol: false,
        })
    }
}

#[async_trait]
impl ParseCoinAssocTypes for EthCoin {
    type Address = Address;
    type AddressParseError = MmError<EthAssocTypesError>;
    type Pubkey = Public;
    type PubkeyParseError = MmError<EthAssocTypesError>;
    type Tx = SignedEthTx;
    type TxParseError = MmError<EthAssocTypesError>;
    type Preimage = Vec<u8>;
    type PreimageParseError = MmError<EthAssocTypesError>;
    type Sig = Vec<u8>;
    type SigParseError = MmError<EthAssocTypesError>;

    async fn my_addr(&self) -> Self::Address { self.my_address }

    fn parse_address(&self, address: &str) -> Result<Self::Address, Self::AddressParseError> {
        Address::from_str(address).map_to_mm(|e| EthAssocTypesError::InvalidHexString(e.to_string()))
    }

    fn parse_pubkey(&self, pubkey: &[u8]) -> Result<Self::Pubkey, Self::PubkeyParseError> {
        if pubkey.len() != 64 {
            return MmError::err(EthAssocTypesError::InvalidHexString(format!(
                "Expected 64-byte public key, got {} bytes",
                pubkey.len()
            )));
        }
        Ok(Public::from_slice(pubkey))
    }

    fn parse_tx(&self, tx: &[u8]) -> Result<Self::Tx, Self::TxParseError> {
        signed_eth_tx_from_bytes(tx).map_to_mm(EthAssocTypesError::TxParseError)
    }

    fn parse_preimage(&self, preimage: &[u8]) -> Result<Self::Preimage, Self::PreimageParseError> {
        Ok(preimage.to_vec())
    }

    fn parse_signature(&self, sig: &[u8]) -> Result<Self::Sig, Self::SigParseError> { Ok(sig.to_vec()) }
}

// ─── CommonSwapOpsV2 for EthCoin ────────────────────────────────────────────

#[async_trait]
impl CommonSwapOpsV2 for EthCoin {
    fn derive_htlc_pubkey_v2(&self, _swap_unique_data: &[u8]) -> Public { self.signer.public() }

    fn derive_htlc_pubkey_v2_bytes(&self, swap_unique_data: &[u8]) -> Vec<u8> {
        self.derive_htlc_pubkey_v2(swap_unique_data).as_bytes().to_vec()
    }
}

// ─── MakerCoinSwapOpsV2 for EthCoin ────────────────────────────────────────

#[async_trait]
impl MakerCoinSwapOpsV2 for EthCoin {
    async fn send_maker_payment_v2(&self, args: SendMakerPaymentArgs<'_, Self>) -> Result<SignedEthTx, TransactionErr> {
        self.send_maker_payment_v2_impl(args).await
    }

    async fn validate_maker_payment_v2(&self, args: ValidateMakerPaymentArgs<'_, Self>) -> ValidateSwapV2TxResult {
        self.validate_maker_payment_v2_impl(args).await
    }

    async fn refund_maker_payment_v2_timelock(
        &self,
        args: RefundMakerPaymentTimelockArgs<'_>,
    ) -> Result<SignedEthTx, TransactionErr> {
        self.refund_maker_payment_v2_timelock_impl(args).await
    }

    async fn refund_maker_payment_v2_secret(
        &self,
        args: RefundMakerPaymentSecretArgs<'_, Self>,
    ) -> Result<SignedEthTx, TransactionErr> {
        self.refund_maker_payment_v2_secret_impl(args).await
    }

    async fn spend_maker_payment_v2(
        &self,
        args: SpendMakerPaymentArgs<'_, Self>,
    ) -> Result<SignedEthTx, TransactionErr> {
        self.spend_maker_payment_v2_impl(args).await
    }
}

// ─── TakerCoinSwapOpsV2 for EthCoin ────────────────────────────────────────

#[async_trait]
impl TakerCoinSwapOpsV2 for EthCoin {
    async fn send_taker_funding(&self, args: SendTakerFundingArgs<'_>) -> Result<SignedEthTx, TransactionErr> {
        self.send_taker_funding_impl(args).await
    }

    async fn validate_taker_funding(&self, args: ValidateTakerFundingArgs<'_, Self>) -> ValidateSwapV2TxResult {
        self.validate_taker_funding_impl(args).await
    }

    /// An EVM taker funding carries no premium: its approve call is paid from the taker's own gas balance, as before.
    async fn taker_funding_spend_fee_v2(&self) -> MmResult<BigDecimal, TradePreimageError> { Ok(BigDecimal::from(0)) }

    /// The EVM funding check does not use a minimum fee of the funding spend; zero keeps it as it was.
    async fn funding_spend_min_fee_v2(&self, _skip: &[String]) -> Result<BigDecimal, FundingSpendMinFeeError> {
        Ok(BigDecimal::from(0))
    }

    async fn refund_taker_funding_timelock(
        &self,
        args: RefundTakerPaymentArgs<'_>,
    ) -> Result<SignedEthTx, TransactionErr> {
        self.refund_taker_funding_timelock_impl(args).await
    }

    async fn refund_taker_funding_secret(
        &self,
        args: RefundFundingSecretArgs<'_, Self>,
    ) -> Result<SignedEthTx, TransactionErr> {
        self.refund_taker_funding_secret_impl(args).await
    }

    async fn search_for_taker_funding_spend(
        &self,
        tx: &SignedEthTx,
        _from_block: u64,
        _secret_hash: &[u8],
    ) -> Result<Option<FundingTxSpend<Self>>, SearchForFundingSpendErr> {
        self.search_for_taker_funding_spend_impl(tx).await
    }

    async fn gen_taker_funding_spend_preimage(
        &self,
        args: &GenTakerFundingSpendArgs<'_, Self>,
        _swap_unique_data: &[u8],
    ) -> GenPreimageResult<Self> {
        // EVM coins don't need a real preimage — the approve flow replaces it.
        // Return the funding tx bytes as "preimage" and a dummy signature.
        Ok(TxPreimageWithSig {
            preimage: rlp::encode(args.funding_tx).to_vec(),
            signature: vec![],
        })
    }

    async fn validate_taker_funding_spend_preimage(
        &self,
        _gen_args: &GenTakerFundingSpendArgs<'_, Self>,
        _preimage: &TxPreimageWithSig<Self>,
    ) -> ValidateTakerFundingSpendPreimageResult {
        // EVM: always valid (approve-based flow, no preimage exchange).
        Ok(())
    }

    async fn sign_and_send_taker_funding_spend(
        &self,
        _preimage: &TxPreimageWithSig<Self>,
        args: &GenTakerFundingSpendArgs<'_, Self>,
        _swap_unique_data: &[u8],
    ) -> Result<SignedEthTx, TransactionErr> {
        // For EVM, this sends takerPaymentApprove (not a traditional funding spend).
        self.taker_payment_approve(args).await
    }

    async fn refund_combined_taker_payment(
        &self,
        args: RefundTakerPaymentArgs<'_>,
    ) -> Result<SignedEthTx, TransactionErr> {
        // In EVM, combined taker payment refund uses the same timelock path.
        self.refund_taker_payment_with_timelock_impl(args).await
    }

    /// The maker's address is that of its public key, as the taker-payment calls derive it; `negotiated` is not parsed,
    /// since the maker writes its address in a shortened form. It is never refused.
    fn maker_payout_address_v2(&self, _negotiated: &str, maker_pub: &Public) -> Result<Address, &'static str> {
        Ok(public_to_address(maker_pub))
    }

    fn skip_taker_payment_spend_preimage(&self) -> bool { true }

    async fn gen_taker_payment_spend_preimage(
        &self,
        _args: &GenTakerPaymentSpendArgs<'_, Self>,
        _swap_unique_data: &[u8],
    ) -> GenPreimageResult<Self> {
        Err(MmError::new(crate::TxGenError::Other(
            "EVM coins skip taker payment spend preimage".into(),
        )))
    }

    async fn validate_taker_payment_spend_preimage(
        &self,
        _gen_args: &GenTakerPaymentSpendArgs<'_, Self>,
        _preimage: &TxPreimageWithSig<Self>,
    ) -> ValidateTakerPaymentSpendPreimageResult {
        Err(MmError::new(
            crate::ValidateTakerPaymentSpendPreimageError::InternalError(
                "EVM coins skip taker payment spend preimage".into(),
            ),
        ))
    }

    async fn sign_and_broadcast_taker_payment_spend(
        &self,
        _preimage: Option<&TxPreimageWithSig<Self>>,
        gen_args: &GenTakerPaymentSpendArgs<'_, Self>,
        secret: &[u8],
        _swap_unique_data: &[u8],
    ) -> Result<SignedEthTx, TransactionErr> {
        self.sign_and_broadcast_taker_payment_spend_impl(gen_args, secret).await
    }

    async fn find_taker_payment_spend_tx(
        &self,
        taker_payment: &SignedEthTx,
        from_block: u64,
        wait_until: u64,
    ) -> MmResult<SignedEthTx, FindPaymentSpendError> {
        self.find_taker_payment_spend_tx_impl(taker_payment, from_block, wait_until, 10.0)
            .await
    }

    async fn extract_secret_v2(&self, secret_hash: &[u8], spend_tx: &SignedEthTx) -> Result<[u8; 32], String> {
        self.extract_secret_v2_impl(secret_hash, spend_tx)
            .await
            .map_err(|e| e.to_string())
    }

    fn is_taker_payment_refund_v2(&self, spend_tx: &SignedEthTx) -> bool {
        crate::eth::eth_swap_v2::eth_taker_swap_v2::is_taker_payment_refund_call(&spend_tx.data)
    }
}
