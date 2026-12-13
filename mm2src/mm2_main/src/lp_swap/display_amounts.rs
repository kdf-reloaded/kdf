//! Where an amount is shown (a log line, an answer, an error text, the swap-status stream), it is shown at the
//! decimals of its coin and not with the 100 digits of the exact fraction. Only the shown copy is cut: the saved
//! swap, the statistics, the peer-to-peer messages and every conversion to on-chain units keep the exact value.
//!
//! Direction: an amount, a balance or a fee is truncated toward zero, as the conversion to the coin's smallest units
//! does ([`display_truncated`]); a figure that states a requirement or a minimum is rounded up, so that meeting the
//! shown figure is enough ([`display_rounded_up`]).

use coins::coin_conf;
use common::mm_number::{BigDecimal, NO_COIN_DISPLAY_DECIMALS};
use mm2_core::mm_ctx::MmArc;

pub(crate) use common::mm_number::{display_rounded_up, display_truncated};

/// The decimals of `ticker` from the coins configuration: the `decimals` key, the `decimals` of the token
/// protocol data, or the fixed value of a protocol that has no other: 8 for UTXO, QTUM, BCH and ZHTLC, 18 for `ETH`
/// (the EVM platform coins). Tokens (ERC20, QRC20, ...) get no default: their decimals come from the contract.
pub(crate) fn decimals_from_conf(ctx: &MmArc, ticker: &str) -> Option<u8> {
    let conf = coin_conf(ctx, ticker);
    let from_key = |v: &serde_json::Value| v.as_u64().and_then(|d| u8::try_from(d).ok());
    if let Some(d) = from_key(&conf["decimals"]) {
        return Some(d);
    }
    if let Some(d) = from_key(&conf["protocol"]["protocol_data"]["decimals"]) {
        return Some(d);
    }
    match conf["protocol"]["type"].as_str() {
        Some("UTXO" | "QTUM" | "BCH" | "ZHTLC") => Some(8),
        // The activation of an EVM platform coin fixes 18 (`eth_activation.rs`, the `CoinProtocol::ETH` arm; the
        // constant `ETH_DECIMALS` in `coins/eth/eth_types.rs` is `pub(crate)` of the coins crate).
        Some("ETH") => Some(18),
        _ => None,
    }
}

/// The decimals at which the amounts of `ticker` are shown: the active coin, then the coins configuration, then
/// [`NO_COIN_DISPLAY_DECIMALS`].
pub(crate) async fn display_decimals(ctx: &MmArc, ticker: &str) -> u8 {
    if let Ok(Some(coin)) = coins::lp_coinfind(ctx, ticker).await {
        return coin.decimals();
    }
    decimals_from_conf(ctx, ticker).unwrap_or(NO_COIN_DISPLAY_DECIMALS)
}

/// The decimals of the coins named in `tickers`, looked up once; a ticker that is not in the map is shown at
/// [`NO_COIN_DISPLAY_DECIMALS`].
pub(crate) struct DisplayDecimals(std::collections::HashMap<String, u8>);

impl DisplayDecimals {
    pub(crate) async fn resolve<'a>(ctx: &MmArc, tickers: impl IntoIterator<Item = &'a str>) -> Self {
        let mut map = std::collections::HashMap::new();
        for ticker in tickers {
            if !map.contains_key(ticker) {
                map.insert(ticker.to_owned(), display_decimals(ctx, ticker).await);
            }
        }
        DisplayDecimals(map)
    }

    #[cfg(test)]
    pub(crate) fn from_pairs(pairs: &[(&str, u8)]) -> Self {
        DisplayDecimals(pairs.iter().map(|(t, d)| ((*t).to_owned(), *d)).collect())
    }

    pub(crate) fn of(&self, ticker: &str) -> u8 { self.0.get(ticker).copied().unwrap_or(NO_COIN_DISPLAY_DECIMALS) }

    pub(crate) fn truncated(&self, ticker: &str, amount: &BigDecimal) -> BigDecimal {
        display_truncated(amount, self.of(ticker))
    }
}
