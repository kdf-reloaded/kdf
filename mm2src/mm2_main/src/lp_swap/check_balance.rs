use super::display_amounts::{display_decimals, display_rounded_up, display_truncated};
use super::taker_swap::MaxTakerVolumeLessThanDust;
use super::{get_locked_amount, get_locked_amount_by_other_swaps};
use coins::{BalanceError, FeeCapBelowBaseFee, MmCoin, MmCoinEnum, ReadMode, TradeFee, TradePreimageError};
use common::log::debug;
use common::mm_number::{BigDecimal, MmNumber};
use derive_more::Display;
use futures::compat::Future01CompatExt;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use uuid::Uuid;

pub type CheckBalanceResult<T> = Result<T, MmError<CheckBalanceError>>;

/// Check the coin balance before the swap has started.
///
/// `swap_uuid` is used if our swap is running already and we should except this swap locked amount from the following calculations.
///
/// Returns the spendable balance of `coin` that the check read.
///
/// `mode` says how the balances are read (CRD ch.35, status note of 2026-12-27 after T35.69, item 4): the order-time
/// checks pass [`ReadMode::Cached`], `buy`/`sell` and the swaps [`ReadMode::Fresh`].
pub async fn check_my_coin_balance_for_swap(
    ctx: &MmArc,
    coin: &MmCoinEnum,
    swap_uuid: Option<&Uuid>,
    volume: MmNumber,
    mut trade_fee: TradeFee,
    taker_fee: Option<TakerFeeAdditionalInfo>,
    mode: ReadMode,
) -> CheckBalanceResult<BigDecimal> {
    let ticker = coin.ticker();
    debug!("Check my_coin '{}' balance for swap", ticker);
    let spendable_balance = coin
        .my_spendable_balance_by_mode(mode)
        .compat()
        .await
        .mm_err(Into::into)?;
    let balance = MmNumber::from(spendable_balance.clone());

    let locked = match swap_uuid {
        Some(u) => get_locked_amount_by_other_swaps(ctx, u, ticker),
        None => get_locked_amount(ctx, ticker),
    };

    let dex_fee = match taker_fee {
        Some(TakerFeeAdditionalInfo {
            dex_fee,
            fee_to_send_dex_fee,
        }) => {
            if fee_to_send_dex_fee.coin != trade_fee.coin {
                let err = format!(
                    "trade_fee {:?} and fee_to_send_dex_fee {:?} coins are expected to be the same",
                    trade_fee.coin, fee_to_send_dex_fee.coin
                );
                return MmError::err(CheckBalanceError::InternalError(err));
            }
            // increase `trade_fee` by the `fee_to_send_dex_fee`
            trade_fee.amount += fee_to_send_dex_fee.amount;
            dex_fee
        },
        None => MmNumber::from(0),
    };

    let total_trade_fee = if ticker == trade_fee.coin {
        trade_fee.amount
    } else {
        let base_coin_balance: MmNumber = coin
            .base_coin_balance_by_mode(mode)
            .compat()
            .await
            .mm_err(Into::into)?
            .into();
        check_base_coin_balance_for_swap(ctx, &base_coin_balance, trade_fee, swap_uuid).await?;
        MmNumber::from(0)
    };

    debug!(
        "{} balance {:?}, locked {:?}, volume {:?}, fee {:?}, dex_fee {:?}",
        ticker,
        balance.to_fraction(),
        locked.to_fraction(),
        volume.to_fraction(),
        total_trade_fee.to_fraction(),
        dex_fee.to_fraction()
    );

    let required = volume + total_trade_fee + dex_fee;
    let available = &balance - &locked;

    if available < required {
        return MmError::err(CheckBalanceError::not_sufficient_balance_shown(
            ticker,
            coin.decimals(),
            &available,
            &required,
            &locked,
        ));
    }

    Ok(spendable_balance)
}

/// Checks that the balance of `coin` covers `trade_fee`. `mode` is as for [`check_my_coin_balance_for_swap`].
pub async fn check_other_coin_balance_for_swap(
    ctx: &MmArc,
    coin: &MmCoinEnum,
    swap_uuid: Option<&Uuid>,
    trade_fee: TradeFee,
    mode: ReadMode,
) -> CheckBalanceResult<()> {
    if trade_fee.paid_from_trading_vol {
        return Ok(());
    }
    let ticker = coin.ticker();
    debug!("Check other_coin '{}' balance for swap", ticker);
    let balance: MmNumber = coin
        .my_spendable_balance_by_mode(mode)
        .compat()
        .await
        .mm_err(Into::into)?
        .into();

    let locked = match swap_uuid {
        Some(u) => get_locked_amount_by_other_swaps(ctx, u, ticker),
        None => get_locked_amount(ctx, ticker),
    };

    if ticker == trade_fee.coin {
        let available = &balance - &locked;
        let required = trade_fee.amount;
        debug!(
            "{} balance {:?}, locked {:?}, required {:?}",
            ticker,
            balance.to_fraction(),
            locked.to_fraction(),
            required.to_fraction(),
        );
        if available < required {
            return MmError::err(CheckBalanceError::not_sufficient_balance_shown(
                ticker,
                coin.decimals(),
                &available,
                &required,
                &locked,
            ));
        }
    } else {
        let base_coin_balance: MmNumber = coin
            .base_coin_balance_by_mode(mode)
            .compat()
            .await
            .mm_err(Into::into)?
            .into();
        check_base_coin_balance_for_swap(ctx, &base_coin_balance, trade_fee, swap_uuid).await?;
    }

    Ok(())
}

/// Where the v2 start check reads the balance of a coin it needs.
enum BalanceSource<'a> {
    /// The coin's own spendable balance.
    Spendable(&'a dyn MmCoin),
    /// The balance of the coin's platform coin, which pays the coin's fees.
    Platform(&'a dyn MmCoin),
}

/// The balance check of the first state of a version-two swap, for either role (CRD ch.52 R12, R61, R62; the status
/// note of 2026-12-26 after R5, item 3.3).
///
/// What the swap needs is summed per coin: `my_amount` in `my_coin`, and each fee under the coin that pays it unless
/// it is paid out of the trading volume. A fee in `my_coin` or `other_coin` is read from that coin's spendable
/// balance; any other fee coin is the paying coin's platform coin, read through `base_coin_balance`. Every balance is
/// read in [`ReadMode::Fresh`], never from a read cache. Each coin's available balance is its balance less what the
/// other swaps reserve in it, from the legacy registry and the version-two ledger; `swap_uuid`'s own reservations are
/// not counted.
///
/// `my_amount` is what the payment takes from `my_coin` besides the fee to send it: the maker volume, or the taker
/// volume with the dex fee and the premium. `send_fee` is the fee to send that payment, `receive_fee` the fee to
/// spend the payment from `other_coin`.
///
/// # Errors
///
/// When a balance cannot be read, or a coin's available balance does not cover the sum the swap needs from it:
/// [`CheckBalanceError::NotSufficientBalance`] for `my_coin`, [`CheckBalanceError::NotSufficientBaseCoinBalance`]
/// for any other coin.
pub(super) async fn check_balance_for_v2_swap_start(
    ctx: &MmArc,
    swap_uuid: &Uuid,
    my_coin: &dyn MmCoin,
    my_amount: MmNumber,
    send_fee: TradeFee,
    other_coin: &dyn MmCoin,
    receive_fee: TradeFee,
) -> CheckBalanceResult<()> {
    let mut required = vec![(
        my_coin.ticker().to_owned(),
        my_amount,
        BalanceSource::Spendable(my_coin),
    )];
    for (fee, payer) in [(send_fee, my_coin), (receive_fee, other_coin)] {
        if fee.paid_from_trading_vol {
            continue;
        }
        if let Some((_, amount, _)) = required.iter_mut().find(|(ticker, ..)| *ticker == fee.coin) {
            *amount += fee.amount;
            continue;
        }
        let source = if fee.coin == other_coin.ticker() {
            BalanceSource::Spendable(other_coin)
        } else {
            BalanceSource::Platform(payer)
        };
        required.push((fee.coin, fee.amount, source));
    }

    for (ticker, required, source) in required {
        let balance = match source {
            BalanceSource::Spendable(coin) => coin.my_spendable_balance_by_mode(ReadMode::Fresh),
            BalanceSource::Platform(coin) => coin.base_coin_balance_by_mode(ReadMode::Fresh),
        };
        let balance = MmNumber::from(balance.compat().await.mm_err(CheckBalanceError::from)?);
        let locked = get_locked_amount_by_other_swaps(ctx, swap_uuid, &ticker);
        let available = &balance - &locked;
        debug!(
            "{} balance {:?}, locked {:?}, required {:?}",
            ticker,
            balance.to_fraction(),
            locked.to_fraction(),
            required.to_fraction()
        );
        if available < required {
            let err = if ticker == my_coin.ticker() {
                CheckBalanceError::not_sufficient_balance_shown(
                    &ticker,
                    my_coin.decimals(),
                    &available,
                    &required,
                    &locked,
                )
            } else {
                not_sufficient_base_coin_balance_shown(ctx, &ticker, &available, &required, &locked).await
            };
            return MmError::err(err);
        }
    }
    Ok(())
}

pub async fn check_base_coin_balance_for_swap(
    ctx: &MmArc,
    balance: &MmNumber,
    trade_fee: TradeFee,
    swap_uuid: Option<&Uuid>,
) -> CheckBalanceResult<()> {
    let ticker = trade_fee.coin.as_str();
    let trade_fee_fraction = trade_fee.amount.to_fraction();
    debug!(
        "Check if the base coin '{}' has sufficient balance to pay the trade fee {:?}",
        ticker, trade_fee_fraction
    );

    let required = trade_fee.amount;
    let locked = match swap_uuid {
        Some(uuid) => get_locked_amount_by_other_swaps(ctx, uuid, ticker),
        None => get_locked_amount(ctx, ticker),
    };
    let available = balance - &locked;

    debug!(
        "{} balance {:?}, locked {:?}",
        ticker,
        balance.to_fraction(),
        locked.to_fraction()
    );
    if available < required {
        MmError::err(not_sufficient_base_coin_balance_shown(ctx, ticker, &available, &required, &locked).await)
    } else {
        Ok(())
    }
}

/// The `NotSufficientBaseCoinBalance` of a check of `ticker`, whose figures are cut at the coin's display decimals.
async fn not_sufficient_base_coin_balance_shown(
    ctx: &MmArc,
    ticker: &str,
    available: &MmNumber,
    required: &MmNumber,
    locked: &MmNumber,
) -> CheckBalanceError {
    let decimals = display_decimals(ctx, ticker).await;
    CheckBalanceError::NotSufficientBaseCoinBalance {
        coin: ticker.to_owned(),
        available: display_truncated(&available.to_decimal(), decimals),
        // A requirement is rounded up, an amount that is available or locked is truncated.
        required: display_rounded_up(&required.to_decimal(), decimals),
        locked_by_swaps: Some(display_truncated(&locked.to_decimal(), decimals)),
    }
}

pub struct TakerFeeAdditionalInfo {
    pub dex_fee: MmNumber,
    pub fee_to_send_dex_fee: TradeFee,
}

#[derive(Debug, Display)]
pub enum CheckBalanceError {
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
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    /// An EVM node rejected an estimation or a transaction for a fee cap below the block base fee (CRD ch.56 R5).
    #[display(fmt = "{}", _0)]
    FeeCapBelowBaseFee(FeeCapBelowBaseFee),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
}

impl From<BalanceError> for CheckBalanceError {
    fn from(e: BalanceError) -> Self {
        match e {
            BalanceError::Transport(transport) | BalanceError::InvalidResponse(transport) => {
                CheckBalanceError::Transport(transport)
            },
            e @ BalanceError::UnexpectedDerivationMethod(_) | e @ BalanceError::WalletStorageError(_) => {
                CheckBalanceError::InternalError(e.to_string())
            },
            BalanceError::FeeCapBelowBaseFee(rejection) => CheckBalanceError::FeeCapBelowBaseFee(rejection),
            BalanceError::Internal(internal) => CheckBalanceError::InternalError(internal),
        }
    }
}

impl CheckBalanceError {
    pub fn not_sufficient_balance(&self) -> bool {
        matches!(
            self,
            CheckBalanceError::NotSufficientBalance { .. } | CheckBalanceError::NotSufficientBaseCoinBalance { .. }
        )
    }

    /// Construct [`CheckBalanceError`] from [`coins::TradePreimageError`] using the additional `ticker` argument.
    /// `ticker` is used to identify whether the `NotSufficientBalance` or `NotSufficientBaseCoinBalance` has occurred.
    pub fn from_trade_preimage_error(trade_preimage_err: TradePreimageError, ticker: &str) -> CheckBalanceError {
        match trade_preimage_err {
            TradePreimageError::NotSufficientBalance {
                coin,
                available,
                required,
            } => {
                if coin == ticker {
                    CheckBalanceError::NotSufficientBalance {
                        coin,
                        available,
                        locked_by_swaps: None,
                        required,
                    }
                } else {
                    CheckBalanceError::NotSufficientBaseCoinBalance {
                        coin,
                        available,
                        locked_by_swaps: None,
                        required,
                    }
                }
            },
            TradePreimageError::AmountIsTooSmall { amount, threshold } => CheckBalanceError::VolumeTooLow {
                coin: ticker.to_owned(),
                volume: amount,
                threshold,
            },
            TradePreimageError::Transport(transport) => CheckBalanceError::Transport(transport),
            TradePreimageError::FeeCapBelowBaseFee(rejection) => CheckBalanceError::FeeCapBelowBaseFee(rejection),
            TradePreimageError::InternalError(internal) => CheckBalanceError::InternalError(internal),
        }
    }

    /// `decimals` are the decimals of `coin`; the figures are cut for display (see [`super::display_amounts`]).
    pub fn from_max_taker_vol_error(
        max_vol_err: MaxTakerVolumeLessThanDust,
        coin: String,
        decimals: u8,
        locked_by_swaps: BigDecimal,
    ) -> CheckBalanceError {
        CheckBalanceError::NotSufficientBalance {
            coin,
            available: display_truncated(&max_vol_err.max_vol.to_decimal(), decimals),
            required: display_rounded_up(&max_vol_err.min_tx_amount.to_decimal(), decimals),
            locked_by_swaps: Some(display_truncated(&locked_by_swaps, decimals)),
        }
    }

    /// The `NotSufficientBalance` of a check of `ticker`, whose figures are cut at `decimals` for display:
    /// `available` and `locked` are truncated, `required` is rounded up (it is a requirement).
    pub(crate) fn not_sufficient_balance_shown(
        ticker: &str,
        decimals: u8,
        available: &MmNumber,
        required: &MmNumber,
        locked: &MmNumber,
    ) -> CheckBalanceError {
        CheckBalanceError::NotSufficientBalance {
            coin: ticker.to_owned(),
            available: display_truncated(&available.to_decimal(), decimals),
            required: display_rounded_up(&required.to_decimal(), decimals),
            locked_by_swaps: Some(display_truncated(&locked.to_decimal(), decimals)),
        }
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use crate::mm2::lp_swap::display_amounts::display_truncated;
    use common::mm_number::BigRational;

    fn frac(n: i64, d: i64) -> MmNumber { MmNumber::from(BigRational::new(n.into(), d.into())) }

    #[test]
    fn requirement_is_rounded_up_and_available_is_truncated() {
        // 1/3 of an 8-decimal coin: the requirement shows ...34 (meeting it is enough), the balance shows ...33.
        let err = CheckBalanceError::not_sufficient_balance_shown("RIN", 8, &frac(1, 3), &frac(1, 3), &frac(2, 3));
        let CheckBalanceError::NotSufficientBalance {
            available,
            required,
            locked_by_swaps,
            ..
        } = &err
        else {
            panic!("the variant is NotSufficientBalance");
        };
        assert_eq!(required.to_string(), "0.33333334");
        assert_eq!(available.to_string(), "0.33333333");
        assert_eq!(locked_by_swaps.as_ref().unwrap().to_string(), "0.66666666");
        let text = err.to_string();
        assert!(text.contains("required at least 0.33333334"), "{text}");
        assert!(text.contains("available 0.33333333"), "{text}");
        assert!(text.len() < 200, "the text carries no 100-digit figure: {text}");
    }

    #[test]
    fn a_requirement_exact_at_the_decimals_is_shown_unchanged() {
        let err = CheckBalanceError::not_sufficient_balance_shown("KMD", 8, &frac(1, 4), &frac(1, 2), &frac(0, 1));
        assert!(err.to_string().contains("required at least 0.5,"), "{err}");
    }

    #[test]
    fn shown_required_is_never_below_the_exact_requirement_or_the_shown_available() {
        for (n, d) in [(1, 3), (2, 3), (1, 7), (22, 7), (5, 9)] {
            let exact = frac(n, d);
            for decimals in [0u8, 2, 6, 8, 18] {
                let err = CheckBalanceError::not_sufficient_balance_shown("X", decimals, &exact, &exact, &exact);
                let CheckBalanceError::NotSufficientBalance {
                    required, available, ..
                } = err
                else {
                    panic!("the variant is NotSufficientBalance");
                };
                assert!(required >= exact.to_decimal());
                assert!(available <= exact.to_decimal());
                assert!(required >= available);
            }
        }
    }

    #[test]
    fn max_taker_vol_error_shows_the_minimum_up_and_the_volume_down() {
        let err = CheckBalanceError::from_max_taker_vol_error(
            MaxTakerVolumeLessThanDust {
                max_vol: frac(1, 3),
                min_tx_amount: frac(1, 3),
            },
            "RIN".to_owned(),
            8,
            frac(1, 3).to_decimal(),
        );
        let CheckBalanceError::NotSufficientBalance {
            available,
            required,
            locked_by_swaps,
            ..
        } = err
        else {
            panic!("the variant is NotSufficientBalance");
        };
        assert_eq!(available.to_string(), "0.33333333");
        assert_eq!(required.to_string(), "0.33333334");
        assert_eq!(locked_by_swaps, Some(display_truncated(&frac(1, 3).to_decimal(), 8)));
    }
}
