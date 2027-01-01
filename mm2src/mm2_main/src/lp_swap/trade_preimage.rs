use super::check_balance::CheckBalanceError;
use super::display_amounts::{display_rounded_up, display_truncated, DisplayDecimals};
use super::{maker_swap_trade_preimage, taker_swap_trade_preimage, MakerTradePreimage, TakerTradePreimage};
use crate::mm2::lp_ordermatch::{MakerOrderBuildError, SpendSafetyError, SwapKeyMismatch, TakerAction,
                                TakerOrderBuildError};
use coins::request_fee_scope::with_request_fee_scope;
use coins::{is_tron_ticker_without_swaps, is_wallet_only_ticker, lp_coinfind_or_err, BalanceError, CoinFindError,
            FeeCapBelowBaseFee, TradeFee, TradePreimageError};
use common::mm_number::{BigDecimal, MmNumber};
use common::request_caller::{with_caller, RequestCaller};
use common::HttpStatusCode;
use derive_more::Display;
use http::StatusCode;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use std::collections::HashMap;

construct_detailed!(DetailedAmount, amount);
construct_detailed!(DetailedVolume, volume);
construct_detailed!(DetailedRequiredBalance, required_balance);

/// The refusal that the text of an unexpected error prints, with its volumes at the base coin's decimals (volume
/// truncated, minimum rounded up): the text of such an error must not carry the 100-digit form either.
fn shown_maker_build_error(error: MakerOrderBuildError, base_decimals: u8) -> MakerOrderBuildError {
    let up = |n: &MmNumber| MmNumber::from(display_rounded_up(&n.to_decimal(), base_decimals));
    let down = |n: &MmNumber| MmNumber::from(display_truncated(&n.to_decimal(), base_decimals));
    match error {
        MakerOrderBuildError::MinBaseVolTooLow { actual, threshold } => MakerOrderBuildError::MinBaseVolTooLow {
            actual: down(&actual),
            threshold: up(&threshold),
        },
        MakerOrderBuildError::MaxBaseVolBelowMinBaseVol { min, max } => {
            MakerOrderBuildError::MaxBaseVolBelowMinBaseVol {
                min: up(&min),
                max: down(&max),
            }
        },
        other => other,
    }
}

/// As [`shown_maker_build_error`], for the taker-order refusals.
fn shown_taker_build_error(error: TakerOrderBuildError, base_decimals: u8) -> TakerOrderBuildError {
    let up = |n: &MmNumber| MmNumber::from(display_rounded_up(&n.to_decimal(), base_decimals));
    let down = |n: &MmNumber| MmNumber::from(display_truncated(&n.to_decimal(), base_decimals));
    match error {
        TakerOrderBuildError::MinVolumeTooLow { actual, threshold } => TakerOrderBuildError::MinVolumeTooLow {
            actual: down(&actual),
            threshold: up(&threshold),
        },
        TakerOrderBuildError::MaxBaseVolBelowMinBaseVol { min, max } => {
            TakerOrderBuildError::MaxBaseVolBelowMinBaseVol {
                min: up(&min),
                max: down(&max),
            }
        },
        other => other,
    }
}

pub type TradePreimageRpcResult<T> = Result<T, MmError<TradePreimageRpcError>>;

pub async fn trade_preimage_rpc(
    ctx: MmArc,
    req: TradePreimageRequest,
) -> TradePreimageRpcResult<TradePreimageResponse> {
    let scope_ctx = ctx.clone();
    with_caller(
        RequestCaller::TradePreimage,
        with_request_fee_scope(&scope_ctx, trade_preimage_rpc_impl(ctx, req)),
    )
    .await
}

async fn trade_preimage_rpc_impl(
    ctx: MmArc,
    req: TradePreimageRequest,
) -> TradePreimageRpcResult<TradePreimageResponse> {
    // A coin whose coins-config entry says `wallet_only`, and a TRON coin while TRON swaps are off, whatever its
    // entry says (CRD ch.21 R21.10B.9): refused before the coins are looked up.
    if is_wallet_only_ticker(&ctx, &req.base) || is_tron_ticker_without_swaps(&ctx, &req.base) {
        return MmError::err(TradePreimageRpcError::CoinIsWalletOnly { coin: req.base });
    }
    if is_wallet_only_ticker(&ctx, &req.rel) || is_tron_ticker_without_swaps(&ctx, &req.rel) {
        return MmError::err(TradePreimageRpcError::CoinIsWalletOnly { coin: req.rel });
    }

    let base_coin = lp_coinfind_or_err(&ctx, &req.base).await.mm_err(Into::into)?;
    let rel_coin = lp_coinfind_or_err(&ctx, &req.rel).await.mm_err(Into::into)?;

    // The decimals are read only once the answer exists: a refusal does not need them.
    let base_coin_for_display = base_coin.clone();
    let mut response = match req.swap_method {
        TradePreimageMethod::SetPrice => maker_swap_trade_preimage(&ctx, req, base_coin, rel_coin)
            .await
            .map(TradePreimageResponse::from)?,
        TradePreimageMethod::Buy | TradePreimageMethod::Sell => {
            taker_swap_trade_preimage(&ctx, req, base_coin, rel_coin)
                .await
                .map(TradePreimageResponse::from)?
        },
    };
    // The answer shows the amounts at the coins' decimals; the fraction and rational members stay exact.
    response.round_for_display(&ctx, base_coin_for_display.decimals()).await;
    Ok(response)
}

#[derive(Deserialize)]
pub struct TradePreimageRequest {
    /// The base currency of the request.
    pub base: String,
    /// The rel currency of the request.
    pub rel: String,
    /// The name of the method whose preimage is requested.
    pub swap_method: TradePreimageMethod,
    /// The price in `rel` the user is willing to receive per one unit of the `base` coin.
    pub price: MmNumber,
    /// The amount the user is willing to trade.
    /// Ignored if `max = true`.
    #[serde(default)]
    pub volume: MmNumber,
    /// Whether to return the maximum available volume for setprice method
    #[serde(default)]
    pub max: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradePreimageMethod {
    SetPrice,
    Buy,
    Sell,
}

impl TradePreimageMethod {
    pub fn to_taker_action(&self) -> Result<TakerAction, String> {
        match self {
            TradePreimageMethod::SetPrice => Err("Expected 'sell' or 'buy' method".to_owned()),
            TradePreimageMethod::Sell => Ok(TakerAction::Sell),
            TradePreimageMethod::Buy => Ok(TakerAction::Buy),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum TradePreimageResponse {
    MakerPreimage {
        base_coin_fee: TradeFeeResponse,
        rel_coin_fee: TradeFeeResponse,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[serde(flatten)]
        volume: Option<DetailedVolume>,
        total_fees: Vec<TotalTradeFeeResponse>,
    },
    TakerPreimage {
        base_coin_fee: TradeFeeResponse,
        rel_coin_fee: TradeFeeResponse,
        taker_fee: TradeFeeResponse,
        fee_to_send_taker_fee: TradeFeeResponse,
        /// The fee of the spend of the taker funding into the taker payment (the premium the funding holds), in the
        /// taker coin. Only for a pair whose order this node tags version two; the answer of any other pair has no
        /// such member.
        #[serde(skip_serializing_if = "Option::is_none")]
        fee_to_spend_taker_funding: Option<TradeFeeResponse>,
        total_fees: Vec<TotalTradeFeeResponse>,
    },
}

impl From<MakerTradePreimage> for TradePreimageResponse {
    fn from(maker: MakerTradePreimage) -> Self {
        let mut total_fees = HashMap::new();

        TradePreimageResponse::accumulate_total_fees(&mut total_fees, maker.base_coin_fee.clone());
        let base_coin_fee = TradeFeeResponse::from(maker.base_coin_fee);

        TradePreimageResponse::accumulate_total_fees(&mut total_fees, maker.rel_coin_fee.clone());
        let rel_coin_fee = TradeFeeResponse::from(maker.rel_coin_fee);

        let total_fees = total_fees
            .into_iter()
            .filter_map(TradePreimageResponse::filter_zero_total_fees)
            .collect();
        let volume = maker.volume.map(DetailedVolume::from);
        TradePreimageResponse::MakerPreimage {
            base_coin_fee,
            rel_coin_fee,
            volume,
            total_fees,
        }
    }
}

impl From<TakerTradePreimage> for TradePreimageResponse {
    fn from(taker: TakerTradePreimage) -> Self {
        let mut total_fees = HashMap::new();

        TradePreimageResponse::accumulate_total_fees(&mut total_fees, taker.base_coin_fee.clone());
        let base_coin_fee = TradeFeeResponse::from(taker.base_coin_fee);

        TradePreimageResponse::accumulate_total_fees(&mut total_fees, taker.rel_coin_fee.clone());
        let rel_coin_fee = TradeFeeResponse::from(taker.rel_coin_fee);

        TradePreimageResponse::accumulate_total_fees(&mut total_fees, taker.taker_fee.clone());
        let taker_fee = TradeFeeResponse::from(taker.taker_fee);

        TradePreimageResponse::accumulate_total_fees(&mut total_fees, taker.fee_to_send_taker_fee.clone());
        let fee_to_send_taker_fee = TradeFeeResponse::from(taker.fee_to_send_taker_fee);

        let fee_to_spend_taker_funding = taker.fee_to_spend_taker_funding.map(|fee| {
            TradePreimageResponse::accumulate_total_fees(&mut total_fees, fee.clone());
            TradeFeeResponse::from(fee)
        });

        let total_fees = total_fees
            .into_iter()
            .filter_map(TradePreimageResponse::filter_zero_total_fees)
            .collect();
        TradePreimageResponse::TakerPreimage {
            base_coin_fee,
            rel_coin_fee,
            taker_fee,
            fee_to_send_taker_fee,
            fee_to_spend_taker_funding,
            total_fees,
        }
    }
}

impl TradePreimageResponse {
    /// Cuts the `decimal` members to the decimals of their coins: a fee and the volume are truncated, the
    /// `required_balance` of a total (a requirement) is rounded up. `base_decimals` are those of the base coin, whose
    /// volume the maker answer carries.
    async fn round_for_display(&mut self, ctx: &MmArc, base_decimals: u8) {
        let tickers: Vec<String> = match self {
            TradePreimageResponse::MakerPreimage {
                base_coin_fee,
                rel_coin_fee,
                total_fees,
                ..
            } => [base_coin_fee, rel_coin_fee]
                .into_iter()
                .map(|f| f.coin.clone())
                .chain(total_fees.iter().map(|f| f.coin.clone()))
                .collect(),
            TradePreimageResponse::TakerPreimage {
                base_coin_fee,
                rel_coin_fee,
                taker_fee,
                fee_to_send_taker_fee,
                fee_to_spend_taker_funding,
                total_fees,
            } => [base_coin_fee, rel_coin_fee, taker_fee, fee_to_send_taker_fee]
                .into_iter()
                .chain(fee_to_spend_taker_funding.iter_mut())
                .map(|f| f.coin.clone())
                .chain(total_fees.iter().map(|f| f.coin.clone()))
                .collect(),
        };
        let decimals = DisplayDecimals::resolve(ctx, tickers.iter().map(String::as_str)).await;
        self.apply_display_rounding(&decimals, base_decimals);
    }

    fn apply_display_rounding(&mut self, decimals: &DisplayDecimals, base_decimals: u8) {
        match self {
            TradePreimageResponse::MakerPreimage {
                base_coin_fee,
                rel_coin_fee,
                volume,
                total_fees,
            } => {
                base_coin_fee.round_for_display(decimals);
                rel_coin_fee.round_for_display(decimals);
                *volume = volume.take().map(|v| v.with_decimal_truncated(base_decimals));
                total_fees.iter_mut().for_each(|f| f.round_for_display(decimals));
            },
            TradePreimageResponse::TakerPreimage {
                base_coin_fee,
                rel_coin_fee,
                taker_fee,
                fee_to_send_taker_fee,
                fee_to_spend_taker_funding,
                total_fees,
            } => {
                for fee in [base_coin_fee, rel_coin_fee, taker_fee, fee_to_send_taker_fee]
                    .into_iter()
                    .chain(fee_to_spend_taker_funding.iter_mut())
                {
                    fee.round_for_display(decimals);
                }
                total_fees.iter_mut().for_each(|f| f.round_for_display(decimals));
            },
        }
    }

    fn accumulate_total_fees(total_fees: &mut HashMap<String, TotalTradeFee>, fee: TradeFee) {
        use std::collections::hash_map::Entry;
        match total_fees.entry(fee.coin.clone()) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().add_trade_fee(fee.amount, fee.paid_from_trading_vol);
            },
            Entry::Vacant(entry) => {
                entry.insert(fee.into());
            },
        }
    }

    fn filter_zero_total_fees((_coin, fee): (String, TotalTradeFee)) -> Option<TotalTradeFeeResponse> {
        if fee.amount.is_zero() {
            None
        } else {
            Some(TotalTradeFeeResponse::from(fee))
        }
    }
}

/// The extended `coins::TradePreimageError` error.
#[derive(Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum TradePreimageRpcError {
    #[display(
        fmt = "Not enough {} for swap: available {}, required at least {}, locked by swaps {:?}",
        coin,
        available,
        required,
        locked_by_swaps
    )]
    NotSufficientBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
        #[serde(skip_serializing_if = "Option::is_none")]
        locked_by_swaps: Option<BigDecimal>,
    },
    #[display(
        fmt = "Not enough base coin {} balance for swap: available {}, required at least {}, locked by swaps {:?}",
        coin,
        available,
        required,
        locked_by_swaps
    )]
    NotSufficientBaseCoinBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
        #[serde(skip_serializing_if = "Option::is_none")]
        locked_by_swaps: Option<BigDecimal>,
    },
    #[display(
        fmt = "The volume {} of the {} coin less than minimum transaction amount {}",
        volume,
        coin,
        threshold
    )]
    VolumeTooLow {
        coin: String,
        volume: BigDecimal,
        threshold: BigDecimal,
    },
    /// The volume of the order is below the least one for the claim fee of a coin (plan `swap-minimum-for-claim-fee`,
    /// part 1). The token, the data and the status are those of [`TradePreimageRpcError::VolumeTooLow`]; the text is
    /// its own, since such a payment can be claimed.
    #[display(
        fmt = "The volume {} of the {} coin is too low, required at least {}: below that, the network fee to claim the payment would take too large a part of it",
        volume,
        coin,
        threshold
    )]
    #[serde(rename = "VolumeTooLow")]
    ClaimFeeLimitVolume {
        coin: String,
        volume: BigDecimal,
        threshold: BigDecimal,
    },
    #[display(fmt = "No such coin {}", coin)]
    NoSuchCoin { coin: String },
    #[display(fmt = "Coin {} is wallet only", coin)]
    CoinIsWalletOnly { coin: String },
    #[display(fmt = "Rel coin can not be same as base")]
    BaseEqualRel,
    #[display(fmt = "Trading is not supported for coin {}", coin)]
    TradingNotSupported { coin: String },
    /// The coin's swap key is not the key it pays from under a global-HD login (CRD ch.05 R36, R38).
    #[display(fmt = "{} cannot be swapped under this login: {}", coin, reason)]
    SwapKeyMismatch { coin: String, reason: String },
    #[display(fmt = "Incorrect use of the '{}' parameter: {}", param, reason)]
    InvalidParam { param: String, reason: String },
    #[display(fmt = "Price {} is too low, required at least {}", price, threshold)]
    PriceTooLow { price: BigDecimal, threshold: BigDecimal },
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    /// An EVM node rejected an estimation or a transaction for a fee cap below the block base fee (CRD ch.56 R5).
    #[display(fmt = "{}", _0)]
    FeeCapBelowBaseFee(FeeCapBelowBaseFee),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
}

impl HttpStatusCode for TradePreimageRpcError {
    fn status_code(&self) -> StatusCode {
        match self {
            TradePreimageRpcError::NotSufficientBalance { .. }
            | TradePreimageRpcError::NotSufficientBaseCoinBalance { .. }
            | TradePreimageRpcError::VolumeTooLow { .. }
            | TradePreimageRpcError::ClaimFeeLimitVolume { .. }
            | TradePreimageRpcError::NoSuchCoin { .. }
            | TradePreimageRpcError::CoinIsWalletOnly { .. }
            | TradePreimageRpcError::BaseEqualRel
            | TradePreimageRpcError::TradingNotSupported { .. }
            | TradePreimageRpcError::SwapKeyMismatch { .. }
            | TradePreimageRpcError::InvalidParam { .. }
            | TradePreimageRpcError::PriceTooLow { .. } => StatusCode::BAD_REQUEST,
            // Like `Transport`: a node's verdict on a fee the daemon chose, not a fault of the request.
            TradePreimageRpcError::Transport(_)
            | TradePreimageRpcError::FeeCapBelowBaseFee(_)
            | TradePreimageRpcError::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<SwapKeyMismatch> for TradePreimageRpcError {
    fn from(mismatch: SwapKeyMismatch) -> Self {
        TradePreimageRpcError::SwapKeyMismatch {
            coin: mismatch.coin,
            reason: mismatch.reason,
        }
    }
}

impl From<BalanceError> for TradePreimageRpcError {
    fn from(e: BalanceError) -> Self {
        match e {
            BalanceError::Transport(transport) | BalanceError::InvalidResponse(transport) => {
                TradePreimageRpcError::Transport(transport)
            },
            e @ BalanceError::UnexpectedDerivationMethod(_) => TradePreimageRpcError::InternalError(e.to_string()),
            e @ BalanceError::WalletStorageError(_) => TradePreimageRpcError::InternalError(e.to_string()),
            BalanceError::FeeCapBelowBaseFee(rejection) => TradePreimageRpcError::FeeCapBelowBaseFee(rejection),
            BalanceError::Internal(internal) => TradePreimageRpcError::InternalError(internal),
        }
    }
}

impl From<CheckBalanceError> for TradePreimageRpcError {
    fn from(e: CheckBalanceError) -> Self {
        match e {
            CheckBalanceError::NotSufficientBalance {
                coin,
                available,
                required,
                locked_by_swaps,
            } => TradePreimageRpcError::NotSufficientBalance {
                coin,
                available,
                required,
                locked_by_swaps,
            },
            CheckBalanceError::NotSufficientBaseCoinBalance {
                coin,
                available,
                required,
                locked_by_swaps,
            } => TradePreimageRpcError::NotSufficientBaseCoinBalance {
                coin,
                available,
                required,
                locked_by_swaps,
            },
            CheckBalanceError::VolumeTooLow {
                coin,
                volume,
                threshold,
            } => TradePreimageRpcError::VolumeTooLow {
                coin,
                volume,
                threshold,
            },
            CheckBalanceError::Transport(transport) => TradePreimageRpcError::Transport(transport),
            CheckBalanceError::FeeCapBelowBaseFee(rejection) => TradePreimageRpcError::FeeCapBelowBaseFee(rejection),
            CheckBalanceError::InternalError(internal) => TradePreimageRpcError::InternalError(internal),
        }
    }
}

impl From<SpendSafetyError> for TradePreimageRpcError {
    fn from(e: SpendSafetyError) -> Self {
        match e {
            SpendSafetyError::VolumeTooLow {
                coin,
                volume,
                threshold,
            } => TradePreimageRpcError::VolumeTooLow {
                coin,
                volume,
                threshold,
            },
            SpendSafetyError::BelowClaimFeeLimit {
                coin,
                volume,
                threshold,
            } => TradePreimageRpcError::ClaimFeeLimitVolume {
                coin,
                volume,
                threshold,
            },
            e @ SpendSafetyError::EstimateUnavailable { .. } => TradePreimageRpcError::Transport(e.to_string()),
            SpendSafetyError::Internal(e) => TradePreimageRpcError::InternalError(e),
        }
    }
}

impl From<CoinFindError> for TradePreimageRpcError {
    fn from(e: CoinFindError) -> Self {
        match e {
            CoinFindError::NoSuchCoin { coin } => TradePreimageRpcError::NoSuchCoin { coin },
        }
    }
}

impl TradePreimageRpcError {
    /// Construct [`TradePreimageRpcError`] from [`coins::TradePreimageError`] using the additional `ticker` argument.
    /// `ticker` is used to identify whether the `NotSufficientBalance` or `NotSufficientBaseCoinBalance` has occurred.
    pub fn from_trade_preimage_error(trade_preimage_err: TradePreimageError, ticker: &str) -> TradePreimageRpcError {
        // `CheckBalanceError` has similar variants as `TradePreimageRpcError` and can be obtained from `TradePreimageError`,
        // so avoid unnecessary boilerplate code.
        TradePreimageRpcError::from(CheckBalanceError::from_trade_preimage_error(trade_preimage_err, ticker))
    }

    pub fn from_maker_order_build_error(
        maker_order_err: MakerOrderBuildError,
        base: &str,
        rel: &str,
        base_decimals: u8,
        rel_decimals: u8,
    ) -> TradePreimageRpcError {
        match maker_order_err {
            MakerOrderBuildError::BaseEqualRel => TradePreimageRpcError::BaseEqualRel,
            MakerOrderBuildError::TradingNotSupported { coin } => TradePreimageRpcError::TradingNotSupported { coin },
            MakerOrderBuildError::MaxBaseVolTooLow { actual, threshold } => TradePreimageRpcError::VolumeTooLow {
                coin: base.to_owned(),
                volume: display_truncated(&actual.to_decimal(), base_decimals),
                threshold: display_rounded_up(&threshold.to_decimal(), base_decimals),
            },
            MakerOrderBuildError::PriceTooLow { actual, threshold } => TradePreimageRpcError::PriceTooLow {
                price: actual.to_decimal(),
                threshold: threshold.to_decimal(),
            },
            MakerOrderBuildError::RelVolTooLow { actual, threshold } => TradePreimageRpcError::VolumeTooLow {
                coin: rel.to_owned(),
                volume: display_truncated(&actual.to_decimal(), rel_decimals),
                threshold: display_rounded_up(&threshold.to_decimal(), rel_decimals),
            },
            // The errors below may occur due to invalid dummy params.
            error @ MakerOrderBuildError::MinBaseVolTooLow { .. }
            | error @ MakerOrderBuildError::ConfSettingsNotSet
            | error @ MakerOrderBuildError::MaxBaseVolBelowMinBaseVol { .. } => {
                let error = shown_maker_build_error(error, base_decimals);
                TradePreimageRpcError::InternalError(format!("Unexpected MakerOrderBuildError: {}", error))
            },
        }
    }

    pub fn from_taker_order_build_error(
        taker_order_err: TakerOrderBuildError,
        base: &str,
        rel: &str,
        base_decimals: u8,
        rel_decimals: u8,
    ) -> TradePreimageRpcError {
        match taker_order_err {
            TakerOrderBuildError::BaseEqualRel => TradePreimageRpcError::BaseEqualRel,
            TakerOrderBuildError::TradingNotSupported { coin } => TradePreimageRpcError::TradingNotSupported { coin },
            TakerOrderBuildError::BaseAmountTooLow { actual, threshold } => TradePreimageRpcError::VolumeTooLow {
                coin: base.to_owned(),
                volume: display_truncated(&actual.to_decimal(), base_decimals),
                threshold: display_rounded_up(&threshold.to_decimal(), base_decimals),
            },
            TakerOrderBuildError::RelAmountTooLow { actual, threshold } => TradePreimageRpcError::VolumeTooLow {
                coin: rel.to_owned(),
                volume: display_truncated(&actual.to_decimal(), rel_decimals),
                threshold: display_rounded_up(&threshold.to_decimal(), rel_decimals),
            },
            // The errors below may occur due to invalid dummy params.
            error @ TakerOrderBuildError::MinVolumeTooLow { .. }
            | error @ TakerOrderBuildError::MaxBaseVolBelowMinBaseVol { .. }
            | error @ TakerOrderBuildError::SenderPubkeyIsZero
            | error @ TakerOrderBuildError::ConfsSettingsNotSet => {
                let error = shown_taker_build_error(error, base_decimals);
                TradePreimageRpcError::InternalError(format!("Unexpected TakerOrderBuildError: {}", error))
            },
        }
    }
}

#[derive(Clone, Serialize)]
pub struct TradeFeeResponse {
    coin: String,
    #[serde(flatten)]
    amount: DetailedAmount,
    paid_from_trading_vol: bool,
}

impl TradeFeeResponse {
    fn round_for_display(&mut self, decimals: &DisplayDecimals) {
        self.amount = self.amount.clone().with_decimal_truncated(decimals.of(&self.coin));
    }
}

impl From<TradeFee> for TradeFeeResponse {
    fn from(orig: TradeFee) -> Self {
        TradeFeeResponse {
            coin: orig.coin,
            amount: DetailedAmount::from(orig.amount),
            paid_from_trading_vol: orig.paid_from_trading_vol,
        }
    }
}

#[derive(Clone)]
struct TotalTradeFee {
    coin: String,
    amount: MmNumber,
    required_balance: MmNumber,
}

impl TotalTradeFee {
    fn add_trade_fee(&mut self, amount: MmNumber, paid_from_trading_vol: bool) {
        self.amount += &amount;
        if !paid_from_trading_vol {
            self.required_balance += amount;
        }
    }
}

impl From<TradeFee> for TotalTradeFee {
    fn from(orig: TradeFee) -> TotalTradeFee {
        let required_balance = if orig.paid_from_trading_vol {
            0.into()
        } else {
            orig.amount.clone()
        };
        TotalTradeFee {
            coin: orig.coin,
            amount: orig.amount,
            required_balance,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct TotalTradeFeeResponse {
    coin: String,
    #[serde(flatten)]
    amount: DetailedAmount,
    #[serde(flatten)]
    required_balance: DetailedRequiredBalance,
}

impl TotalTradeFeeResponse {
    /// The total fee is truncated, the balance that the fees require is rounded up.
    fn round_for_display(&mut self, decimals: &DisplayDecimals) {
        let places = decimals.of(&self.coin);
        self.amount = self.amount.clone().with_decimal_truncated(places);
        self.required_balance = self.required_balance.clone().with_decimal_rounded_up(places);
    }
}

impl From<TotalTradeFee> for TotalTradeFeeResponse {
    fn from(orig: TotalTradeFee) -> Self {
        TotalTradeFeeResponse {
            coin: orig.coin,
            amount: orig.amount.into(),
            required_balance: orig.required_balance.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::mm_number::BigRational;

    fn third() -> MmNumber { MmNumber::from(BigRational::new(1.into(), 3.into())) }

    fn fee(coin: &str) -> TradeFeeResponse {
        TradeFeeResponse {
            coin: coin.to_owned(),
            amount: DetailedAmount::from(third()),
            paid_from_trading_vol: false,
        }
    }

    fn total(coin: &str) -> TotalTradeFeeResponse {
        TotalTradeFeeResponse {
            coin: coin.to_owned(),
            amount: DetailedAmount::from(third()),
            required_balance: DetailedRequiredBalance::from(third()),
        }
    }

    /// The answer shows decimals at the decimals of each coin, keeps `fraction` and `rational` exact, and the shown
    /// `required_balance` is never below the shown fee that it includes.
    #[test]
    fn the_maker_answer_is_cut_at_the_coins_decimals() {
        let mut response = TradePreimageResponse::MakerPreimage {
            base_coin_fee: fee("RIN"),
            rel_coin_fee: fee("KMD"),
            volume: Some(DetailedVolume::from(third())),
            total_fees: vec![total("RIN"), total("KMD")],
        };
        let decimals = DisplayDecimals::from_pairs(&[("RIN", 8), ("KMD", 6)]);
        response.apply_display_rounding(&decimals, 8);
        let shown = serde_json::to_value(&response).unwrap();
        assert_eq!(shown["base_coin_fee"]["amount"], "0.33333333");
        assert_eq!(shown["rel_coin_fee"]["amount"], "0.333333");
        assert_eq!(shown["volume"], "0.33333333");
        assert_eq!(shown["total_fees"][0]["amount"], "0.33333333");
        assert_eq!(shown["total_fees"][0]["required_balance"], "0.33333334");
        assert_eq!(shown["total_fees"][1]["amount"], "0.333333");
        assert_eq!(shown["total_fees"][1]["required_balance"], "0.333334");
        // The members that are not decimals are the exact ones.
        let exact = serde_json::to_value(TradeFeeResponse {
            coin: "RIN".into(),
            amount: DetailedAmount::from(third()),
            paid_from_trading_vol: false,
        })
        .unwrap();
        assert_eq!(shown["base_coin_fee"]["amount_fraction"], exact["amount_fraction"]);
        assert_eq!(shown["base_coin_fee"]["amount_rat"], exact["amount_rat"]);
        assert_eq!(
            shown["volume_fraction"],
            serde_json::to_value(third().to_fraction()).unwrap()
        );
        assert_eq!(shown["total_fees"][0]["required_balance_rat"], exact["amount_rat"]);
        // A required balance is not below the sum of the shown fees that it covers (here the fee of its coin).
        for (i, coin_fee) in [("0", "base_coin_fee"), ("1", "rel_coin_fee")] {
            let i: usize = i.parse().unwrap();
            let required: BigDecimal = shown["total_fees"][i]["required_balance"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let fee_shown: BigDecimal = shown[coin_fee]["amount"].as_str().unwrap().parse().unwrap();
            assert!(required >= fee_shown);
        }
    }

    #[test]
    fn the_taker_answer_is_cut_at_the_coins_decimals() {
        let mut response = TradePreimageResponse::TakerPreimage {
            base_coin_fee: fee("RIN"),
            rel_coin_fee: fee("KMD"),
            taker_fee: fee("KMD"),
            fee_to_send_taker_fee: fee("RIN"),
            fee_to_spend_taker_funding: Some(fee("RIN")),
            total_fees: vec![total("RIN")],
        };
        response.apply_display_rounding(&DisplayDecimals::from_pairs(&[("RIN", 8), ("KMD", 6)]), 8);
        let shown = serde_json::to_value(&response).unwrap();
        assert_eq!(shown["taker_fee"]["amount"], "0.333333");
        assert_eq!(shown["fee_to_send_taker_fee"]["amount"], "0.33333333");
        assert_eq!(shown["fee_to_spend_taker_funding"]["amount"], "0.33333333");
        assert_eq!(shown["total_fees"][0]["required_balance"], "0.33333334");
    }

    /// Review note N1: the refusal for the least volume for the claim fee answers with the token, the data and the
    /// status of the volume refusal of the preview, with its own text; the refusal of CRD ch.60 R60.6.7 keeps its text.
    #[test]
    fn the_claim_fee_limit_refusal_has_its_own_text_and_the_wire_of_todays() {
        let (coin, volume, threshold) = ("KMD".to_owned(), BigDecimal::from(1), BigDecimal::from(2));
        let limit = TradePreimageRpcError::from(SpendSafetyError::BelowClaimFeeLimit {
            coin: coin.clone(),
            volume: volume.clone(),
            threshold: threshold.clone(),
        });
        let today = TradePreimageRpcError::from(SpendSafetyError::VolumeTooLow {
            coin,
            volume,
            threshold,
        });
        assert!(matches!(limit, TradePreimageRpcError::ClaimFeeLimitVolume { .. }));
        assert_eq!(
            limit.to_string(),
            "The volume 1 of the KMD coin is too low, required at least 2: below that, the network fee to claim the \
             payment would take too large a part of it"
        );
        assert_eq!(
            today.to_string(),
            "The volume 1 of the KMD coin less than minimum transaction amount 2"
        );
        let (limit_wire, today_wire) = (
            serde_json::to_value(&limit).unwrap(),
            serde_json::to_value(&today).unwrap(),
        );
        assert_eq!(limit_wire["error_type"], "VolumeTooLow");
        assert_eq!(limit_wire["error_type"], today_wire["error_type"]);
        assert_eq!(limit_wire["error_data"], today_wire["error_data"]);
        assert_eq!(limit.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(limit.status_code(), today.status_code());
    }

    #[test]
    fn the_unexpected_error_text_carries_no_long_figure() {
        let long = |n: i64, d: i64| MmNumber::from(BigRational::new(n.into(), d.into()));
        let err = TradePreimageRpcError::from_maker_order_build_error(
            MakerOrderBuildError::MinBaseVolTooLow {
                actual: long(1, 3),
                threshold: long(1, 3),
            },
            "RIN",
            "KMD",
            8,
            6,
        );
        let TradePreimageRpcError::InternalError(text) = err else {
            panic!("the error is InternalError");
        };
        assert!(text.contains("0.33333333") && text.contains("0.33333334"), "{text}");
        assert!(text.len() < 200, "{text}");
        let err = TradePreimageRpcError::from_taker_order_build_error(
            TakerOrderBuildError::MaxBaseVolBelowMinBaseVol {
                min: long(2, 3),
                max: long(1, 3),
            },
            "RIN",
            "KMD",
            8,
            6,
        );
        let TradePreimageRpcError::InternalError(text) = err else {
            panic!("the error is InternalError");
        };
        assert!(text.len() < 200, "{text}");
    }

    #[test]
    fn the_build_error_conversions_cut_the_volume_down_and_the_minimum_up() {
        let long = |n: i64, d: i64| MmNumber::from(BigRational::new(n.into(), d.into()));
        let err = TradePreimageRpcError::from_maker_order_build_error(
            MakerOrderBuildError::MaxBaseVolTooLow {
                actual: long(1, 3),
                threshold: long(1, 3),
            },
            "RIN",
            "KMD",
            8,
            6,
        );
        match err {
            TradePreimageRpcError::VolumeTooLow {
                coin,
                volume,
                threshold,
            } => {
                assert_eq!(coin, "RIN");
                assert_eq!(volume.to_string(), "0.33333333");
                assert_eq!(threshold.to_string(), "0.33333334");
            },
            _ => panic!("the error is VolumeTooLow"),
        }
        let err = TradePreimageRpcError::from_taker_order_build_error(
            TakerOrderBuildError::RelAmountTooLow {
                actual: long(2, 3),
                threshold: long(2, 3),
            },
            "RIN",
            "KMD",
            8,
            6,
        );
        match err {
            TradePreimageRpcError::VolumeTooLow {
                coin,
                volume,
                threshold,
            } => {
                assert_eq!(coin, "KMD");
                assert_eq!(volume.to_string(), "0.666666");
                assert_eq!(threshold.to_string(), "0.666667");
            },
            _ => panic!("the error is VolumeTooLow"),
        }
    }

    #[test]
    fn trading_not_supported_maps_to_a_typed_bad_request() {
        let rpc = TradePreimageRpcError::from_maker_order_build_error(
            MakerOrderBuildError::TradingNotSupported {
                coin: "tBTC-lightning".into(),
            },
            "A",
            "B",
            8,
            8,
        );
        assert!(matches!(&rpc, TradePreimageRpcError::TradingNotSupported { coin } if coin == "tBTC-lightning"));
        assert_eq!(rpc.status_code(), StatusCode::BAD_REQUEST);

        let rpc = TradePreimageRpcError::from_taker_order_build_error(
            TakerOrderBuildError::TradingNotSupported { coin: "SOL".into() },
            "A",
            "B",
            8,
            8,
        );
        assert!(matches!(&rpc, TradePreimageRpcError::TradingNotSupported { coin } if coin == "SOL"));
        assert_eq!(rpc.status_code(), StatusCode::BAD_REQUEST);
    }

    /// CRD ch.05 §5.12B T15: `trade_preimage` reports a pair whose swap key is not the key its coin pays from. What
    /// each coin family reports is pinned in the `coins` crate; here `TestCoin` reports it.
    mod swap_key_mismatch {
        use super::*;
        use coins::{CoinsContext, MarketCoinOps, MmCoinEnum, SwapKeyDisagreement, SwapOps, TestCoin};
        use common::block_on;
        use crypto::CryptoCtx;
        use mm2_core::mm_ctx::MmCtxBuilder;
        use mocktopus::mocking::*;
        use serde_json::json;

        const EVM_REASON: &str = r#"an EVM coin under an HD login ("enable_hd") pays from another key than the one its swaps announce; trade it under a login without "enable_hd""#;

        fn mock_coins() {
            TestCoin::swap_key_disagreement.mock_safe(|coin, _node_pubkey| {
                MockResult::Return(match coin.ticker() {
                    "ETH" => Some(SwapKeyDisagreement::EvmSigner),
                    "RINX" => Some(SwapKeyDisagreement::HdAddress {
                        activated_path: "m/44'/141'/0'/0/1".to_owned(),
                        paying_path: "m/44'/141'/0'/0/0".to_owned(),
                    }),
                    _ => None,
                })
            });
            TestCoin::min_trading_vol.mock_safe(|_| MockResult::Return(MmNumber::from("0.00000001")));
        }

        fn ctx_with(conf: serde_json::Value, hd: bool, tickers: &[&str]) -> MmArc {
            let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
            if hd {
                CryptoCtx::init_with_global_hd_account(
                    ctx.clone(),
                    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
                )
                .unwrap();
            } else {
                CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "an iguana passphrase of the test").unwrap();
            }
            let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
            for ticker in tickers {
                block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::new(ticker)))).unwrap();
            }
            ctx
        }

        fn request(base: &str, rel: &str, method: &str) -> TradePreimageRequest {
            serde_json::from_value(json!({
                "base": base, "rel": rel, "swap_method": method, "price": "1", "volume": "1"
            }))
            .unwrap()
        }

        /// `SwapKeyMismatch` with the coin and the reason as its data and the same text as its message, for the
        /// maker and for both taker forms; reason 3 writes both full paths.
        #[test]
        fn t15_trade_preimage_answers_swap_key_mismatch() {
            mock_coins();
            let ctx = ctx_with(json!({}), true, &["ETH", "KMD", "RINX"]);
            for method in ["setprice", "buy", "sell"] {
                let err = match block_on(trade_preimage_rpc(ctx.clone(), request("ETH", "KMD", method))) {
                    Err(e) => e.into_inner(),
                    Ok(_) => panic!("{method} must be refused"),
                };
                assert!(
                    matches!(&err, TradePreimageRpcError::SwapKeyMismatch { coin, reason } if coin == "ETH" && reason == EVM_REASON),
                    "{method}: {err}"
                );
                assert_eq!(
                    err.to_string(),
                    format!("ETH cannot be swapped under this login: {EVM_REASON}")
                );
                assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
                let wire = serde_json::to_value(&err).unwrap();
                assert_eq!(wire["error_type"], "SwapKeyMismatch");
                assert_eq!(wire["error_data"], json!({ "coin": "ETH", "reason": EVM_REASON }));
            }

            let err = match block_on(trade_preimage_rpc(ctx, request("RINX", "KMD", "setprice"))) {
                Err(e) => e.into_inner(),
                Ok(_) => panic!("the pair must be refused"),
            };
            assert!(err
                .to_string()
                .contains("it is activated at m/44'/141'/0'/0/1, but its swaps pay from m/44'/141'/0'/0/0;"));
        }

        /// T15: under an iguana login the request does not meet the refusal, and neither does one with the
        /// check switched off (it stops later, at the first thing `TestCoin` cannot answer).
        #[test]
        fn t15_an_iguana_login_and_the_switch_pass_the_check() {
            mock_coins();
            for (conf, hd) in [(json!({}), false), (json!({ "swap_key_check": false }), true)] {
                let ctx = ctx_with(conf, hd, &["ETH", "KMD"]);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    block_on(trade_preimage_rpc(ctx.clone(), request("ETH", "KMD", "setprice")))
                }));
                if let Ok(Err(err)) = outcome {
                    assert!(!matches!(
                        err.into_inner(),
                        TradePreimageRpcError::SwapKeyMismatch { .. }
                    ));
                }
            }
        }
    }
}
