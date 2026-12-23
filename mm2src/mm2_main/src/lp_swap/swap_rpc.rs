use super::recovery_record::{recovered_later_for_answer, RecoveredLater};
use super::recovery_status::RecoveryPreview;
use super::*;
#[cfg(not(target_arch = "wasm32"))]
use crate::mm2::database::stats_swaps::FiatPriceSnapshot;
#[cfg(not(target_arch = "wasm32"))]
use crate::mm2::lp_ordermatch::price_service::{fetch_combined, pair_usd_prices, PriceServiceContext, PriceSource,
                                               PriceTable};
use crate::mm2::rpc::legacy_adapter::legacy_result;
use std::fmt;

/// The tickers of the maker coin and the taker coin of `swap`.
#[cfg(not(target_arch = "wasm32"))]
fn coin_tickers(swap: &SavedSwap) -> Option<(String, String)> {
    let maker_coin = swap.maker_coin_ticker().ok()?;
    let taker_coin = swap.taker_coin_ticker().ok()?;
    Some((maker_coin, taker_coin))
}

/// Fetches the USD prices of the two coins of `swap` from the price sources of this node: the `price_urls` key of
/// `MM2.json`, or the default sources, combined (CRD ch.62 R62.7, D62.7).
#[cfg(not(target_arch = "wasm32"))]
async fn fetch_completion_fiat_snapshot(ctx: &MmArc, swap: &SavedSwap) -> Option<FiatPriceSnapshot> {
    let (maker_coin, taker_coin) = coin_tickers(swap)?;
    let price_ctx = match PriceServiceContext::from_ctx(ctx) {
        Ok(price_ctx) => price_ctx,
        Err(err) => {
            debug!("No fiat prices for the swap: {}", err);
            return None;
        },
    };
    fiat_snapshot_for_coins(&price_ctx, &price_ctx.sources, &maker_coin, &taker_coin).await
}

/// Fetches the sources, combines them and derives the USD prices of the two coins. No snapshot is returned when no
/// source answers or the prices of the coins are refused (R62.5.1).
#[cfg(not(target_arch = "wasm32"))]
async fn fiat_snapshot_for_coins(
    price_ctx: &PriceServiceContext,
    sources: &[PriceSource],
    maker_coin: &str,
    taker_coin: &str,
) -> Option<FiatPriceSnapshot> {
    match fetch_combined(price_ctx, sources).await {
        Ok(table) => fiat_snapshot_from_table(&table, maker_coin, taker_coin),
        Err(err) => {
            debug!("No fiat prices for the swap: {:?}", err);
            None
        },
    }
}

/// Derives the snapshot of the maker coin against the taker coin from a combined table (CRD ch.62 R62.5.1): both
/// tickers resolve and the taker coin's price is not zero. The table holds recognized providers and non-zero
/// timestamps only. There is no age window (R62.7.4).
#[cfg(not(target_arch = "wasm32"))]
fn fiat_snapshot_from_table(table: &PriceTable, maker_coin: &str, taker_coin: &str) -> Option<FiatPriceSnapshot> {
    let (maker_coin_usd_price, taker_coin_usd_price) = pair_usd_prices(table, maker_coin, taker_coin)?;
    Some(FiatPriceSnapshot {
        maker_coin_usd_price: maker_coin_usd_price.to_string(),
        taker_coin_usd_price: taker_coin_usd_price.to_string(),
    })
}

/// The snapshot of `swap` out of one price document, as if it were the only source and the providers were the
/// default ones. A test seam for the tests that need no HTTP.
#[cfg(all(test, not(target_arch = "wasm32")))]
fn fiat_snapshot_from_price_response(swap: &SavedSwap, response: &str) -> Option<FiatPriceSnapshot> {
    use crate::mm2::lp_ordermatch::price_service::{combine_sources, parse_price_document, ConflictPolicy, ProviderSet,
                                                   SourceTable};

    let (maker_coin, taker_coin) = coin_tickers(swap)?;
    let records = parse_price_document(response.trim()).ok()?;
    let source = SourceTable {
        host: "test".to_string(),
        records,
    };
    let combined = combine_sources(vec![source], &ProviderSet::default_set(), ConflictPolicy::default());
    fiat_snapshot_from_table(&combined.table, &maker_coin, &taker_coin)
}

pub fn my_swaps_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("SWAPS").join("MY") }

pub fn my_swap_file_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf { my_swaps_dir(ctx).join(format!("{}.json", uuid)) }

pub async fn insert_new_swap_to_db(
    ctx: MmArc,
    my_coin: &str,
    other_coin: &str,
    uuid: Uuid,
    started_at: u64,
) -> Result<(), String> {
    // Legacy V1 swaps default to LEGACY_SWAP_TYPE
    insert_new_swap_to_db_with_type(ctx, my_coin, other_coin, uuid, started_at, LEGACY_SWAP_TYPE).await
}

pub async fn insert_new_swap_to_db_with_type(
    ctx: MmArc,
    my_coin: &str,
    other_coin: &str,
    uuid: Uuid,
    started_at: u64,
    swap_type: u8,
) -> Result<(), String> {
    MySwapsStorage::new(ctx)
        .save_new_swap(my_coin, other_coin, uuid, started_at, swap_type)
        .await
        .map_err(|e| ERRL!("{}", e))
}

/// The two prices of `snapshot` as decimal strings (maker coin, taker coin).
#[cfg(not(target_arch = "wasm32"))]
fn snapshot_prices(snapshot: Option<&FiatPriceSnapshot>) -> Option<(String, String)> {
    snapshot.map(|snapshot| {
        (
            snapshot.maker_coin_usd_price.clone(),
            snapshot.taker_coin_usd_price.clone(),
        )
    })
}

/// Whether a carried price `text` may fill a price column of the statistics index (CRD ch.51 R50D item 4; the status
/// note of 2026-12-22 after §51.10A, item 5): it reads as a non-negative decimal number, that is, it parses as the
/// decimal type of the node's own prices and is not negative, with no surrounding whitespace and no sign. It starts
/// with a digit and holds only digits and a decimal point, then at most one exponent part: `e` or `E`, an optional
/// `+` or `-`, and one to four digits; an exponent of more than four digits or of any other form fails. A text that
/// parses is never negative: the leading digit leaves no room for a minus sign of the number. The node's own price
/// strings are plain digits with an optional fractional part and never use an exponent; an exponent form within the
/// bound passes because the decimal type reads it.
#[cfg(not(target_arch = "wasm32"))]
fn is_column_price(text: &str) -> bool {
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (text, None),
    };
    let starts_with_digit = mantissa.bytes().next().is_some_and(|first| first.is_ascii_digit());
    let plain_mantissa = mantissa.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.');
    starts_with_digit && plain_mantissa && exponent.is_none_or(is_short_exponent) && text.parse::<BigDecimal>().is_ok()
}

/// Whether `exponent`, the text after the exponent marker of a carried price, is an optional `+` or `-` followed by
/// one to four digits and nothing else.
#[cfg(not(target_arch = "wasm32"))]
fn is_short_exponent(exponent: &str) -> bool {
    let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    (1..=4).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// The price columns that a received record fills when the node's own fetch yields no rate: the prices the report
/// carried, each string that passes [`is_column_price`] as it is, and any other value, a failing string included, as
/// no price for its column only (CRD ch.51 R50D item 4; the status note of 2026-12-22 after §51.10A, item 5). `None`
/// when no carried price passes. The record itself keeps both carried members as received.
#[cfg(not(target_arch = "wasm32"))]
fn carried_snapshot(swap: &SavedSwap) -> Option<FiatPriceSnapshot> {
    let text = |price: Option<&Json>| {
        price
            .and_then(Json::as_str)
            .filter(|text| is_column_price(text))
            .unwrap_or_default()
            .to_owned()
    };
    let (maker_price, taker_price) = swap.usd_prices();
    let snapshot = FiatPriceSnapshot {
        maker_coin_usd_price: text(maker_price),
        taker_coin_usd_price: text(taker_price),
    };
    if snapshot.maker_coin_usd_price.is_empty() && snapshot.taker_coin_usd_price.is_empty() {
        return None;
    }
    Some(snapshot)
}

/// Stores a received swap report in the statistics store, priced at receive time whether the swap succeeded or not
/// (CRD ch.62 R62.7.2), as the node's own re-encoding of the decoded record: members it does not know are not kept.
/// When its own fetch yields a rate, the node sets its own prices as decimal strings in the two price members,
/// replacing the carried ones, and fills the price columns of the index from them. When it yields none, the record
/// keeps the prices the report carried, unchanged, and a carried price fills its column only when it reads as a
/// non-negative decimal number ([`is_column_price`]); a report that carried none is stored without prices (CRD ch.51
/// R50D item 4; the status note of 2026-12-22 after §51.10A, item 5).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn save_stats_swap(ctx: &MmArc, mut swap: SavedSwap) -> Result<(), String> {
    let fetched = fetch_completion_fiat_snapshot(ctx, &swap).await;
    let fiat_snapshot = match snapshot_prices(fetched.as_ref()) {
        Some(prices) => {
            swap.set_usd_prices(Some(prices));
            fetched
        },
        None => carried_snapshot(&swap),
    };
    save_stats_swap_with_snapshot(ctx, &swap, fiat_snapshot.as_ref()).await
}

/// Writes the two fiat price members into `swap`, the saved record of the node's own swap that finished with success
/// (CRD ch.51 §51.10A item 3.3, R50A item 2), and saves it: the decimal strings of `prices` (maker coin, taker coin),
/// or `null` each when no price is known. Both members are written, never left out. The record is written back whole.
async fn save_completion_prices(
    ctx: &MmArc,
    mut swap: SavedSwap,
    prices: Option<(String, String)>,
) -> Result<(), String> {
    swap.set_usd_prices(prices);
    try_s!(swap.save_to_db(ctx).await);
    Ok(())
}

/// Stores the record in the statistics store with the given fiat reference prices.
#[cfg(not(target_arch = "wasm32"))]
async fn save_stats_swap_with_snapshot(
    ctx: &MmArc,
    swap: &SavedSwap,
    fiat_snapshot: Option<&FiatPriceSnapshot>,
) -> Result<(), String> {
    try_s!(swap.save_to_stats_db(ctx).await);
    crate::mm2::database::stats_swaps::add_swap_to_index(&ctx.sqlite_connection(), swap, fiat_snapshot);
    Ok(())
}

/// The helper structure that makes easier to parse the response for GUI devs
/// They won't have to parse the events themselves handling possible errors, index out of bounds etc.
#[derive(Debug, Serialize, Deserialize)]
pub struct MySwapInfo {
    pub my_coin: String,
    pub other_coin: String,
    pub my_amount: BigDecimal,
    pub other_amount: BigDecimal,
    pub started_at: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct SavedTradeFee {
    coin: String,
    amount: BigDecimal,
    #[serde(default)]
    paid_from_trading_vol: bool,
}

impl SavedTradeFee {
    pub(crate) fn coin(&self) -> &str { &self.coin }

    /// The fee amount at the decimals of the fee coin, for a shown copy only (see [`super::display_amounts`]).
    pub(crate) fn round_for_display(&mut self, decimals: &display_amounts::DisplayDecimals) {
        self.amount = decimals.truncated(&self.coin, &self.amount);
    }
}

impl From<SavedTradeFee> for TradeFee {
    fn from(orig: SavedTradeFee) -> Self {
        // used to calculate locked amount so paid_from_trading_vol doesn't matter here
        TradeFee {
            coin: orig.coin,
            amount: orig.amount.into(),
            paid_from_trading_vol: orig.paid_from_trading_vol,
        }
    }
}

impl From<TradeFee> for SavedTradeFee {
    fn from(orig: TradeFee) -> Self {
        SavedTradeFee {
            coin: orig.coin,
            amount: orig.amount.into(),
            paid_from_trading_vol: orig.paid_from_trading_vol,
        }
    }
}

/// The payload of a failure event of a legacy swap: the text of the error and, in a send-failure event, the
/// transaction whose send failed.
///
/// CRD ch.51, the status notes of 2026-12-14 after R50A, after R105 and in §51.6I; CRD ch.44, the status note of
/// 2026-12-14 after R44.8A.2. `failed_tx` is set in the six send-failure events (`MakerPaymentTransactionFailed`,
/// `TakerPaymentSpendFailed`, `MakerPaymentRefundFailed` of a maker; `TakerPaymentTransactionFailed`,
/// `MakerPaymentSpendFailed`, `TakerPaymentRefundFailed` of a taker) when the event ends a send whose error kept the
/// signed transaction. The stored record holds the id and the bytes. A redacted copy keeps the id and holds no bytes.
/// The member is absent from the JSON when it is not set, and an event stored without it reads with the member unset.
#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
pub struct SwapError {
    pub(crate) error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failed_tx: Option<TransactionIdentifier>,
}

impl SwapError {
    /// The error of a send-failure event: the text, and the id and the bytes of the transaction that the error of the
    /// send kept (`TransactionErr::get_tx`), when it kept one.
    pub(crate) fn of_failed_send(error: String, kept_tx: Option<&TransactionEnum>) -> Self {
        SwapError {
            error,
            failed_tx: kept_tx.map(|tx| TransactionIdentifier {
                tx_hex: tx.tx_hex().into(),
                tx_hash: tx.tx_hash(),
            }),
        }
    }

    /// A redacted copy keeps the id and holds no bytes.
    pub(super) fn hide_failed_tx_bytes(&mut self) {
        if let Some(tx) = self.failed_tx.as_mut() {
            tx.tx_hex = BytesJson::default();
        }
    }
}

/// The text is the one the type had before `failed_tx`: `SwapError { error: ".." }` when the member is not set. With
/// the member it names the id and the number of the bytes.
impl fmt::Debug for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = f.debug_struct("SwapError");
        text.field("error", &self.error);
        if let Some(tx) = self.failed_tx.as_ref() {
            text.field("failed_tx_hash", &format_args!("{:02x}", tx.tx_hash));
            text.field("failed_tx_hex_len", &tx.tx_hex.0.len());
        }
        text.finish()
    }
}

impl From<String> for SwapError {
    fn from(error: String) -> Self { SwapError { error, failed_tx: None } }
}

impl From<&str> for SwapError {
    fn from(e: &str) -> Self {
        SwapError {
            error: e.to_owned(),
            failed_tx: None,
        }
    }
}

#[derive(Serialize)]
struct MySwapStatusResponse<'a> {
    #[serde(flatten)]
    swap: &'a SavedSwap,
    my_info: Option<MySwapInfo>,
    recoverable: bool,
    /// What a swap that ended as failed got later ([`recovered_later_for_answer`]); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    recovered_later: Option<RecoveredLater>,
}

impl<'a> MySwapStatusResponse<'a> {
    fn new(swap: &'a SavedSwap, recovered_later: Option<RecoveredLater>) -> MySwapStatusResponse<'a> {
        MySwapStatusResponse {
            swap,
            my_info: swap.get_my_info(),
            recoverable: swap.is_recoverable(),
            recovered_later,
        }
    }
}

/// Returns the status of swap performed on `my` node. The record in the answer is the redacted copy of
/// [`SavedSwap::load_my_swap_secrets_hidden`] (CRD ch.51 §51.6I (status note of 2026-12-07)).
pub async fn my_swap_status(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let uuid: Uuid = try_s!(json::from_value(req["params"]["uuid"].clone()));
    let mut status = match SavedSwap::load_my_swap_secrets_hidden(&ctx, uuid).await {
        Ok(Some(status)) => status,
        Ok(None) => return Err("swap data is not found".to_owned()),
        Err(e) => return ERR!("{}", e),
    };
    // The answer shows the amounts at the coins' decimals; the loaded copy is the answer's own.
    status.round_for_display(&ctx).await;
    let recovered_later = recovered_later_for_answer(&ctx, &status).await;

    let res_js = json!({ "result": MySwapStatusResponse::new(&status, recovered_later) });
    let res = try_s!(json::to_vec(&res_js));
    Ok(try_s!(Response::builder().body(res)))
}

#[cfg(target_arch = "wasm32")]
pub async fn stats_swap_status(_ctx: MmArc, _req: Json) -> Result<Response<Vec<u8>>, String> {
    ERR!("'stats_swap_status' is only supported in native mode")
}

/// Returns the status of requested swap, typically performed by other nodes and saved by `save_stats_swap_status`
#[cfg(not(target_arch = "wasm32"))]
pub async fn stats_swap_status(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let uuid: Uuid = try_s!(json::from_value(req["params"]["uuid"].clone()));

    let maker_status = try_s!(SavedSwap::load_from_maker_stats_db(&ctx, uuid).await);
    let taker_status = try_s!(SavedSwap::load_from_taker_stats_db(&ctx, uuid).await);

    if maker_status.is_none() && taker_status.is_none() {
        return ERR!("swap data is not found");
    }

    let res_js = json!({
        "result": {
            "maker": maker_status,
            "taker": taker_status,
        }
    });
    let res = try_s!(json::to_vec(&res_js));
    Ok(try_s!(Response::builder().body(res)))
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SwapStatus {
    pub(crate) method: String,
    pub(crate) data: SavedSwap,
}

/// Loads the node's own record of the swap and redacts it for the terminal report (CRD ch.51 R50A items 2-3).
/// The stored record is not changed: only the loaded copy is redacted (secrets hidden, no node named in an error text).
/// The copy of a taker record does not hold the members `claim_retry` and `maker_payment_settled` either: the tries to
/// send the claim and how the maker payment was settled later are shown by the node's own RPC answers only.
/// In the copy, the member `failed_tx` of every event that carries a swap error keeps the id and holds no bytes (CRD
/// ch.51, status note of 2026-12-14 after R50A, item 3); the same copy is the one stored in the node's own statistics
/// store.
/// The copy keeps the two fiat price members and the payload of `WatcherMessageSent` as the record holds them (CRD
/// ch.51 R50A item 2, §51.10A items 3.2 and 3.3). A `WatcherMessageSent` without payload, as this project writes it,
/// is written in the copy as the two-element payload with both slots `null`, the form a reference receiver reads
/// (§51.10A item 3.2, R50D item 2.4); the stored record and the RPC answers keep the event without `data`. Both price
/// keys are present in every copy, of both roles: an absent member is written as `null` (R50C item 1.1); the stored
/// record keeps it absent.
async fn load_redacted_my_swap(ctx: &MmArc, uuid: Uuid) -> Result<SavedSwap, String> {
    let mut status = match try_s!(SavedSwap::load_my_swap_secrets_hidden(ctx, uuid).await) {
        Some(status) => status,
        None => return ERR!("swap data is not found"),
    };
    status.fill_absent_usd_prices();
    if let SavedSwap::Taker(ref mut taker) = status {
        taker.claim_retry = None;
        taker.maker_payment_settled = None;
        for saved in taker.events.iter_mut() {
            if let TakerSwapEvent::WatcherMessageSent(payload) = &mut saved.event {
                payload.get_or_insert(super::taker_swap::WatcherMessageData {
                    claim: None,
                    refund: None,
                });
            }
        }
    }
    status.strip_node_names();
    Ok(status)
}

/// Publishes the redacted record as the unsigned `swapstatus` object on the swap topic (CRD ch.51 R48).
fn publish_swap_status(ctx: &MmArc, status: SavedSwap) {
    let uuid = *status.uuid();
    let status = SwapStatus {
        method: "swapstatus".into(),
        data: status,
    };
    let msg = json::to_vec(&status).expect("Swap status ser should never fail");
    broadcast_p2p_msg(ctx, vec![swap_topic(&uuid)], msg, None);
}

/// Makes the terminal swap-status report of the node's own swap (CRD ch.51 R48, R50A): loads the record, fetches the
/// USD prices of a successful swap once (a native build only) and writes them into the node's own saved record (CRD
/// ch.51 §51.10A item 3.3), then loads and redacts the record as it is now stored, stores that copy in the node's own
/// statistics store with the same prices in its index on a native build, and publishes the copy to the P2P network
/// (R50A item 2): the saved record, the statistics record and the publication carry the same prices. A failed swap
/// gets no prices and no fetch (CRD ch.62 R62.7.1); its saved record is not written again and the copy carries the
/// price members as read.
/// The caller makes the report for every legacy swap termination, whatever the coins or the outcome.
pub(crate) async fn broadcast_my_swap_status(ctx: &MmArc, uuid: Uuid) -> Result<(), String> {
    let saved = match try_s!(SavedSwap::load_my_swap_from_db(ctx, uuid).await) {
        Some(saved) => saved,
        None => return ERR!("swap data is not found"),
    };
    let success = saved.is_finished_and_success();

    #[cfg(not(target_arch = "wasm32"))]
    let fiat_snapshot = if success {
        fetch_completion_fiat_snapshot(ctx, &saved).await
    } else {
        None
    };
    #[cfg(not(target_arch = "wasm32"))]
    let prices = snapshot_prices(fiat_snapshot.as_ref());
    // The browser build has no price source: a successful swap gets `null` for both prices.
    #[cfg(target_arch = "wasm32")]
    let prices = None;

    // A failed write of the prices leaves the record as the swap saved it; the report is still made, from the record
    // as stored.
    if success {
        if let Err(e) = save_completion_prices(ctx, saved, prices).await {
            error!(
                "Swap {}: the fiat prices could not be saved in the record: {}",
                id_for_log(&uuid),
                e
            );
        }
    }

    // The copy is taken after the prices are written (CRD ch.51 R50A item 2).
    let status = try_s!(load_redacted_my_swap(ctx, uuid).await);

    #[cfg(not(target_arch = "wasm32"))]
    try_s!(save_stats_swap_with_snapshot(ctx, &status, fiat_snapshot.as_ref()).await);

    // The publication reuses the record as stored: it makes no price request of its own.
    publish_swap_status(ctx, status);
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct MySwapsFilter {
    pub my_coin: Option<String>,
    pub other_coin: Option<String>,
    pub from_timestamp: Option<u64>,
    pub to_timestamp: Option<u64>,
}

/// The success of `all_swaps_uuids_by_filter`: the content that the legacy body carries under `result`. The members
/// keep the order of the legacy body.
#[derive(Serialize)]
pub struct AllSwapsUuidsByFilterResponse {
    pub uuids: Vec<Uuid>,
    pub my_coin: Option<String>,
    pub other_coin: Option<String>,
    pub from_timestamp: Option<u64>,
    pub to_timestamp: Option<u64>,
    pub found_records: usize,
}

// TODO: Should return the result from SQL like in order history. So it can be clear the exact started_at time
// and the coins if they are not included in the filter request
/// The typed core of `all_swaps_uuids_by_filter`: returns *all* uuids of swaps, which match the selected filter. The
/// request is the filter itself: its four members are the members of the legacy request, all optional.
///
/// # Errors
///
/// An [`AllSwapsUuidsByFilterError`].
pub async fn all_swaps_uuids_by_filter_core(
    ctx: MmArc,
    filter: MySwapsFilter,
) -> Result<AllSwapsUuidsByFilterResponse, MmError<AllSwapsUuidsByFilterError>> {
    let db_result = MySwapsStorage::new(ctx)
        .my_recent_swaps_with_filters(&filter, None)
        .await
        .mm_err(AllSwapsUuidsByFilterError::from)?;

    let uuids: Vec<Uuid> = db_result.uuids_and_types.iter().map(|(u, _)| *u).collect();
    let found_records = uuids.len();
    Ok(AllSwapsUuidsByFilterResponse {
        uuids,
        my_coin: filter.my_coin,
        other_coin: filter.other_coin,
        from_timestamp: filter.from_timestamp,
        to_timestamp: filter.to_timestamp,
        found_records,
    })
}

/// The legacy `all_swaps_uuids_by_filter`: decodes the filter from the inline body, calls
/// [`all_swaps_uuids_by_filter_core`] and answers `{"result": {...}}`.
pub async fn all_swaps_uuids_by_filter(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let filter: MySwapsFilter = try_s!(json::from_value(req));
    legacy_result(all_swaps_uuids_by_filter_core(ctx, filter).await)
}

#[derive(Debug, Deserialize)]
pub struct MyRecentSwapsReq {
    #[serde(flatten)]
    pub paging_options: PagingOptions,
    #[serde(flatten)]
    pub filter: MySwapsFilter,
}

#[derive(Debug, Default, PartialEq)]
pub struct MyRecentSwapsUuids {
    /// UUIDs and types of swaps matching the query.
    /// The `u8` is the swap type discriminant (LEGACY_SWAP_TYPE / MAKER_SWAP_V2_TYPE / TAKER_SWAP_V2_TYPE).
    pub uuids_and_types: Vec<(Uuid, u8)>,
    /// Total count of swaps matching the query
    pub total_count: usize,
    /// The number of skipped UUIDs
    pub skipped: usize,
}

#[derive(Debug)]
pub struct MyRecentSwapsResponse {
    pub from_uuid: Option<Uuid>,
    pub limit: usize,
    pub skipped: usize,
    pub total: usize,
    pub found_records: usize,
    pub page_number: NonZeroUsize,
    pub total_pages: usize,
    pub swaps: Vec<SavedSwap>,
}

#[derive(Debug, Display, Deserialize, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum MyRecentSwapsErr {
    #[display(fmt = "No such swap with the uuid '{}'", _0)]
    UUIDNotPresentInDb(Uuid),
    UnableToLoadSavedSwaps(SavedSwapError),
    #[display(fmt = "Unable to query swaps storage")]
    UnableToQuerySwapStorage,
}

pub type MyRecentSwapsResult = Result<MyRecentSwapsResponse, MmError<MyRecentSwapsErr>>;

fn recent_swap_or_log(uuid: &Uuid, loaded: SavedSwapResult<Option<SavedSwap>>) -> Option<SavedSwap> {
    match loaded {
        Ok(Some(swap)) => Some(swap),
        Ok(None) => {
            error!("No such swap with the uuid '{}'", id_for_log(uuid));
            None
        },
        Err(e) => {
            error!("Error loading a swap with the uuid '{}': {}", id_for_log(uuid), e);
            None
        },
    }
}

fn swap_status_json(swap: &SavedSwap, recovered_later: Option<RecoveredLater>) -> Json {
    json::to_value(MySwapStatusResponse::new(swap, recovered_later)).unwrap()
}

#[cfg(test)]
fn recent_swap_status_json(uuid: &Uuid, loaded: SavedSwapResult<Option<SavedSwap>>) -> Option<Json> {
    recent_swap_or_log(uuid, loaded).map(|swap| swap_status_json(&swap, None))
}

/// The typed list of recent swaps, used inside the node (the simple market maker). Its records are the redacted
/// copies of [`SavedSwap::load_my_swap_secrets_hidden`], as in the RPC answers: the caller reads the outcome, the
/// coins, the amounts and the start time of a record, none of which is redacted.
pub async fn my_recent_swaps(ctx: MmArc, req: MyRecentSwapsReq) -> MyRecentSwapsResult {
    let db_result = match MySwapsStorage::new(ctx.clone())
        .my_recent_swaps_with_filters(&req.filter, Some(&req.paging_options))
        .await
    {
        Ok(x) => x,
        Err(_) => return Err(MmError::new(MyRecentSwapsErr::UnableToQuerySwapStorage)),
    };

    let mut swaps = Vec::with_capacity(db_result.uuids_and_types.len());
    for (uuid, _swap_type) in db_result.uuids_and_types.iter() {
        let loaded = SavedSwap::load_my_swap_secrets_hidden(&ctx, *uuid).await;
        if let Some(swap) = recent_swap_or_log(uuid, loaded) {
            swaps.push(swap);
        }
    }

    Ok(MyRecentSwapsResponse {
        from_uuid: req.paging_options.from_uuid,
        limit: req.paging_options.limit,
        skipped: db_result.skipped,
        total: db_result.total_count,
        found_records: db_result.uuids_and_types.len(),
        page_number: req.paging_options.page_number,
        total_pages: calc_total_pages(db_result.total_count, req.paging_options.limit),
        swaps,
    })
}

/// Returns the data of recent swaps of `my` node. Each record in the answer is the redacted copy of
/// [`SavedSwap::load_my_swap_secrets_hidden`] (CRD ch.51 §51.6I (status note of 2026-12-07)).
pub async fn my_recent_swaps_rpc(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: MyRecentSwapsReq = try_s!(json::from_value(req));
    let db_result = try_s!(
        MySwapsStorage::new(ctx.clone())
            .my_recent_swaps_with_filters(&req.filter, Some(&req.paging_options))
            .await
    );

    // iterate over uuids trying to parse the corresponding files content and add to result vector
    let mut swaps = Vec::with_capacity(db_result.uuids_and_types.len());
    for (uuid, _swap_type) in db_result.uuids_and_types.iter() {
        let loaded = SavedSwap::load_my_swap_secrets_hidden(&ctx, *uuid).await;
        if let Some(mut swap) = recent_swap_or_log(uuid, loaded) {
            // The answer shows the amounts at the coins' decimals. The typed `my_recent_swaps` above is not cut:
            // the market maker computes prices from its amounts.
            swap.round_for_display(&ctx).await;
            let recovered_later = recovered_later_for_answer(&ctx, &swap).await;
            swaps.push(swap_status_json(&swap, recovered_later));
        }
    }

    let res_js = json!({
        "result": {
            "swaps": swaps,
            "from_uuid": req.paging_options.from_uuid,
            "skipped": db_result.skipped,
            "limit": req.paging_options.limit,
            "total": db_result.total_count,
            "page_number": req.paging_options.page_number,
            "total_pages": calc_total_pages(db_result.total_count, req.paging_options.limit),
            "found_records": db_result.uuids_and_types.len(),
        },
    });
    let res = try_s!(json::to_vec(&res_js));
    Ok(try_s!(Response::builder().body(res)))
}

/// Whether the maker or taker coin of a saved swap is a TRON coin (TRX or TRC20, by the coins-config protocol). The
/// coins configuration decides, so the coins do not have to be activated.
fn swap_names_a_tron_coin(ctx: &MmArc, maker_coin: &str, taker_coin: &str) -> bool {
    let is_tron = |ticker: &str| {
        matches!(
            coins::coin_conf(ctx, ticker)["protocol"]["type"].as_str(),
            Some("TRX" | "TRC20")
        )
    };
    is_tron(maker_coin) || is_tron(taker_coin)
}

/// The log line for an unfinished or finished legacy (version-1) saved swap that is not resumed at startup because
/// its maker or taker coin is a TRON coin while [`coins::TRON_SWAPS_AVAILABLE`] is `false`; `None` when the swap is
/// resumed, which is every legacy swap once the switch is `true` (CRD ch.21 R-D1, R21.B3). The saved record is left
/// as it is, neither deleted nor marked failed, so the swap can resume in a build that has TRON swaps. This is the
/// gate of the legacy callers of the kick-start only; the version-2 callers use [`tron_v2_swap_skip_message`].
pub(crate) fn tron_swap_skip_message(ctx: &MmArc, uuid: &Uuid, maker_coin: &str, taker_coin: &str) -> Option<String> {
    if coins::TRON_SWAPS_AVAILABLE || !swap_names_a_tron_coin(ctx, maker_coin, taker_coin) {
        return None;
    }
    Some(format!(
        "Not resuming saved swap {uuid} ({maker_coin}/{taker_coin}): TRON swaps are not available in this build; \
         the saved swap is kept"
    ))
}

/// The log line for an unfinished version-2 saved swap that is not resumed at startup because its maker or taker
/// coin is a TRON coin; `None` when the swap is resumed. TRON has no version-2 swap, so this holds whatever
/// [`coins::TRON_SWAPS_AVAILABLE`] says (CRD ch.21 R-D1, R21.B3). The saved record is left as it is, neither deleted
/// nor marked failed.
pub(crate) fn tron_v2_swap_skip_message(
    ctx: &MmArc,
    uuid: &Uuid,
    maker_coin: &str,
    taker_coin: &str,
) -> Option<String> {
    if !swap_names_a_tron_coin(ctx, maker_coin, taker_coin) {
        return None;
    }
    Some(format!(
        "Not resuming saved swap {uuid} ({maker_coin}/{taker_coin}): TRON has no version-2 swap; \
         the saved swap is kept"
    ))
}

/// The finished legacy taker swap `swap` as a candidate of the look at the start, when it is one at `now` (seconds
/// since the epoch) and its coins may be asked about: a swap that names a TRON coin is a candidate once the TRON swap
/// switch is on, like any other, and is left as it is while it is off ([`tron_swap_skip_message`]). The look goes
/// through the coin's spend search and fee figures, which the TRON coin answers from its own reads.
pub(crate) fn reopen_candidate_of_the_start(
    ctx: &MmArc,
    swap: &SavedSwap,
    now: u64,
) -> Option<super::taker_swap::ReopenCandidate> {
    let candidate = super::taker_swap::reopen_candidate(swap, now)?;
    tron_swap_skip_message(ctx, swap.uuid(), &candidate.maker_coin, &candidate.taker_coin)
        .is_none()
        .then_some(candidate)
}

/// Find out the swaps that need to be kick-started, continue from the point where swap was interrupted
/// Return the tickers of coins that must be enabled for swaps to continue.
///
/// An unfinished version-2 swap that names a TRON coin is not resumed and its coins are not returned
/// ([`tron_v2_swap_skip_message`]); a legacy swap that names a TRON coin is resumed unless the TRON swap switch is
/// off ([`tron_swap_skip_message`]). An unfinished swap that names a Tendermint coin is resumed although
/// `coins::TENDERMINT_SWAPS_AVAILABLE` is `false`: a swap that has already started still completes or is recovered
/// (CRD ch.18 and ch.36 beta notes).
pub async fn swap_kick_starts(ctx: MmArc) -> Result<HashSet<String>, String> {
    let mut coins = HashSet::new();
    let swaps = try_s!(SavedSwap::load_all_my_swaps_from_db(&ctx).await);
    let mut reopen = Vec::new();
    let mut one_host = Vec::new();
    let window_secs = super::one_host_followup::FOLLOWUP_PACE.window_secs;
    for swap in swaps {
        if swap.is_finished() {
            // A refund sent on one host's answer is followed in the background (CRD ch.51 §51.6G, status note of
            // 2026-12-19, item 10).
            one_host.extend(super::one_host_followup::followup_candidate(
                &swap,
                now_ms() / 1000,
                window_secs,
            ));
            // A finished taker swap whose maker payment may still be unclaimed is looked at once more in the
            // background, when its coins are activated; its coins are not among those the start waits for. A TRON
            // swap is left as it is while the TRON swap switch is off; with it on, it is looked at like any other,
            // through the TRON reads.
            if let Some(candidate) = reopen_candidate_of_the_start(&ctx, &swap, now_ms() / 1000) {
                reopen.push(candidate);
            }
            continue;
        }

        let maker_coin_ticker = match swap.maker_coin_ticker() {
            Ok(t) => t,
            Err(e) => {
                error!("Error {} getting maker coin of swap: {}", e, swap.uuid());
                continue;
            },
        };
        let taker_coin_ticker = match swap.taker_coin_ticker() {
            Ok(t) => t,
            Err(e) => {
                error!("Error {} getting taker coin of swap {}", e, swap.uuid());
                continue;
            },
        };
        if let Some(message) = tron_swap_skip_message(&ctx, swap.uuid(), &maker_coin_ticker, &taker_coin_ticker) {
            info!("{}", message);
            continue;
        }
        info!("Kick starting the swap {}", swap.uuid());
        coins.insert(maker_coin_ticker.clone());
        coins.insert(taker_coin_ticker.clone());
        // The swap keeps its places in the chains of unconfirmed transactions before any new swap is judged.
        super::chain_places::note_unfinished_swap(
            &ctx,
            *swap.uuid(),
            &maker_coin_ticker,
            &taker_coin_ticker,
            matches!(swap, SavedSwap::Maker(_)),
        );

        let ctx = ctx.clone();

        // kick-start the swap in a separate thread.
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            common::block_on(kickstart_thread_handler(
                ctx.clone(),
                swap,
                maker_coin_ticker,
                taker_coin_ticker,
            ))
        });

        #[cfg(target_arch = "wasm32")]
        common::executor::spawn(async move {
            kickstart_thread_handler(ctx, swap, maker_coin_ticker, taker_coin_ticker).await
        });
    }
    super::taker_swap::spawn_reopen_checks(ctx.clone(), reopen);
    super::one_host_followup::spawn_one_host_followup(ctx.clone(), one_host);

    // === V2 maker swaps ===
    #[cfg(not(target_arch = "wasm32"))]
    {
        use mm2_state_machine::storable_state_machine::StateMachineStorage;
        use swap_v2_common::MakerSwapStorage;

        let maker_storage = MakerSwapStorage::new(ctx.clone());
        let unfinished_maker = try_s!(maker_storage.get_unfinished().await);
        for uuid in unfinished_maker {
            info!("Trying to kickstart maker V2 swap {}", id_for_log(&uuid));
            let repr = match maker_storage.get_repr(uuid).await {
                Ok(r) => r,
                Err(e) => {
                    error!("Error {} getting DB repr of maker swap {}", e, id_for_log(&uuid));
                    continue;
                },
            };
            if let Some(message) = tron_v2_swap_skip_message(&ctx, &uuid, &repr.maker_coin, &repr.taker_coin) {
                info!("{}", message);
                continue;
            }
            coins.insert(repr.maker_coin.clone());
            coins.insert(repr.taker_coin.clone());
            super::chain_places::note_unfinished_swap(&ctx, uuid, &repr.maker_coin, &repr.taker_coin, true);
            let ctx2 = ctx.clone();
            let maker_storage2 = maker_storage.clone();
            std::thread::spawn(move || {
                common::block_on(swap_v2_common::swap_kickstart_handler_for_maker(
                    ctx2,
                    repr,
                    maker_storage2,
                    uuid,
                ))
            });
        }
    }

    // === V2 taker swaps ===
    #[cfg(not(target_arch = "wasm32"))]
    {
        use mm2_state_machine::storable_state_machine::StateMachineStorage;
        use swap_v2_common::TakerSwapStorage;

        let taker_storage = TakerSwapStorage::new(ctx.clone());
        let unfinished_taker = try_s!(taker_storage.get_unfinished().await);
        for uuid in unfinished_taker {
            info!("Trying to kickstart taker V2 swap {}", id_for_log(&uuid));
            let repr = match taker_storage.get_repr(uuid).await {
                Ok(r) => r,
                Err(e) => {
                    error!("Error {} getting DB repr of taker swap {}", e, id_for_log(&uuid));
                    continue;
                },
            };
            if let Some(message) = tron_v2_swap_skip_message(&ctx, &uuid, &repr.maker_coin, &repr.taker_coin) {
                info!("{}", message);
                continue;
            }
            coins.insert(repr.maker_coin.clone());
            coins.insert(repr.taker_coin.clone());
            super::chain_places::note_unfinished_swap(&ctx, uuid, &repr.maker_coin, &repr.taker_coin, false);
            let ctx2 = ctx.clone();
            let taker_storage2 = taker_storage.clone();
            std::thread::spawn(move || {
                common::block_on(swap_v2_common::swap_kickstart_handler_for_taker(
                    ctx2,
                    repr,
                    taker_storage2,
                    uuid,
                ))
            });
        }
    }

    Ok(coins)
}

/// Hands a maker swap whose run lost its swap lock to the ordinary kick-start (ch.51 R5, R6, R7; ch.44 R44.9A.13):
/// a new run of this one swap is spawned the way start-up spawns it. It loads the saved record by uuid, rebuilds the
/// swap and takes the lock by R5 (wait one limit, retry once, abandon without an event if it is still held), and
/// otherwise resumes the swap. No lock or registry entry is held across the hand-over.
pub(crate) fn hand_over_maker_swap_to_kick_start(
    ctx: MmArc,
    uuid: Uuid,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
) {
    info!(
        "Handing the swap {} to the kick-start after its swap lock was lost",
        uuid
    );
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        common::block_on(run_maker_swap(
            RunMakerSwapInput::KickStart {
                maker_coin,
                taker_coin,
                swap_uuid: uuid,
            },
            ctx,
        ))
    });
    #[cfg(target_arch = "wasm32")]
    common::executor::spawn(async move {
        run_maker_swap(
            RunMakerSwapInput::KickStart {
                maker_coin,
                taker_coin,
                swap_uuid: uuid,
            },
            ctx,
        )
        .await
    });
}

/// The taker counterpart of [`hand_over_maker_swap_to_kick_start`].
pub(crate) fn hand_over_taker_swap_to_kick_start(
    ctx: MmArc,
    uuid: Uuid,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
) {
    info!(
        "Handing the swap {} to the kick-start after its swap lock was lost",
        uuid
    );
    spawn_taker_kick_start(ctx, uuid, maker_coin, taker_coin)
}

/// Spawns the ordinary kick-start of the taker swap `uuid`, which loads its saved record, takes its swap lock by R5 and
/// resumes it, the way start-up spawns it.
pub(crate) fn spawn_taker_kick_start(ctx: MmArc, uuid: Uuid, maker_coin: MmCoinEnum, taker_coin: MmCoinEnum) {
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        common::block_on(run_taker_swap(
            RunTakerSwapInput::KickStart {
                maker_coin,
                taker_coin,
                swap_uuid: uuid,
            },
            ctx,
        ))
    });
    #[cfg(target_arch = "wasm32")]
    common::executor::spawn(async move {
        run_taker_swap(
            RunTakerSwapInput::KickStart {
                maker_coin,
                taker_coin,
                swap_uuid: uuid,
            },
            ctx,
        )
        .await
    });
}

async fn kickstart_thread_handler(ctx: MmArc, swap: SavedSwap, maker_coin_ticker: String, taker_coin_ticker: String) {
    let taker_coin = loop {
        match lp_coinfind(&ctx, &taker_coin_ticker).await {
            Ok(Some(c)) => break c,
            Ok(None) => {
                info!(
                    "Can't kickstart the swap {} until the coin {} is activated",
                    id_for_log(swap.uuid()),
                    taker_coin_ticker
                );
                Timer::sleep(5.).await;
            },
            Err(e) => {
                error!("Error {} on {} find attempt", e, taker_coin_ticker);
                return;
            },
        };
    };

    let maker_coin = loop {
        match lp_coinfind(&ctx, &maker_coin_ticker).await {
            Ok(Some(c)) => break c,
            Ok(None) => {
                info!(
                    "Can't kickstart the swap {} until the coin {} is activated",
                    id_for_log(swap.uuid()),
                    maker_coin_ticker
                );
                Timer::sleep(5.).await;
            },
            Err(e) => {
                error!("Error {} on {} find attempt", e, maker_coin_ticker);
                return;
            },
        };
    };
    match swap {
        SavedSwap::Maker(saved_swap) => {
            run_maker_swap(
                RunMakerSwapInput::KickStart {
                    maker_coin,
                    taker_coin,
                    swap_uuid: saved_swap.uuid,
                },
                ctx,
            )
            .await;
        },
        SavedSwap::Taker(saved_swap) => {
            run_taker_swap(
                RunTakerSwapInput::KickStart {
                    maker_coin,
                    taker_coin,
                    swap_uuid: saved_swap.uuid,
                },
                ctx,
            )
            .await;
        },
    }
}

/// The request of `coins_needed_for_kick_start`: it takes no members. Any object (members are ignored) and, through the
/// versioned dispatcher, an absent or `null` `params` decode to it.
#[derive(Deserialize)]
pub struct CoinsNeededForKickStartRequest {}

/// The typed core of `coins_needed_for_kick_start`: the coins that the interrupted swaps and orders need to be
/// activated for them to be kicked start. The success is the list that the legacy body carries under `result`.
pub async fn coins_needed_for_kick_start_core(
    ctx: MmArc,
    _req: CoinsNeededForKickStartRequest,
) -> Result<std::collections::HashSet<String>, MmError<coins::CoinsNeededForKickStartError>> {
    let coins = ctx
        .coins_needed_for_kick_start
        .lock()
        .map_to_mm(|e| coins::CoinsNeededForKickStartError::InternalError(e.to_string()))?
        .clone();
    Ok(coins)
}

/// The legacy `coins_needed_for_kick_start`: calls [`coins_needed_for_kick_start_core`] and answers
/// `{"result": [<tickers>]}`.
pub async fn coins_needed_for_kick_start(ctx: MmArc) -> Result<Response<Vec<u8>>, String> {
    crate::mm2::rpc::legacy_adapter::legacy_result(
        coins_needed_for_kick_start_core(ctx, CoinsNeededForKickStartRequest {}).await,
    )
}

/// The optional members of the request of `recover_funds_of_swap` (CRD ch.51 R117).
#[derive(Deserialize)]
struct RecoverFundsOptions {
    #[serde(default)]
    use_recorded_tx: bool,
}

/// `recover_funds_of_swap`. One recovery of a swap runs at a time (CRD ch.51 R104), and each attempt writes one entry
/// to the swap's recovery record before it answers (R101, R102). With `use_recorded_tx` a legacy swap's attempt can
/// answer a recorded transaction (R117).
///
/// A legacy taker swap whose run still claims the maker payment is asked for a try: the run looks, signs and sends, the
/// call waits and answers the claim or why there is none. Such a call builds and sends nothing itself and writes no
/// entry; the run writes its own.
pub async fn recover_funds_of_swap(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    use super::recovery_record::{load_attempts, recorded_attempt, recorded_transactions};
    use super::swap_v2_common::RecoveryInFlight;

    let uuid: Uuid = try_s!(json::from_value(req["params"]["uuid"].clone()));
    let options: RecoverFundsOptions = try_s!(json::from_value(req["params"].clone()));
    // A swap of version two is recovered from its own record (CRD ch.51 §51.6D, status note of 2026-11-24).
    if let Ok(Some(swap_type)) = super::swap_v2_rpcs::get_swap_type(&ctx, &uuid).await {
        if swap_type == super::MAKER_SWAP_V2_TYPE || swap_type == super::TAKER_SWAP_V2_TYPE {
            let _in_flight = RecoveryInFlight::enter(uuid)?;
            let recover_data = recorded_attempt(&ctx, uuid, RecoveryStages::default(), |trace| {
                let ctx = ctx.clone();
                async move {
                    if options.use_recorded_tx {
                        return ERR!(
                            "use_recorded_tx is not available for a swap of version two; call again without it"
                        );
                    }
                    super::swap_v2_common::recover_funds_of_swap_v2(&ctx, uuid, swap_type, &trace).await
                }
            })
            .await?;
            let res = try_s!(json::to_vec(&recovered_swap_response(&recover_data)));
            return Ok(try_s!(Response::builder().body(res)));
        }
    }
    // The order matters: the mark first, then whether the run claims now, and only then the saved record. A record that
    // was read before the mark can be older than the end of the run, and it does not say whether the swap runs.
    let _in_flight = RecoveryInFlight::enter(uuid)?;
    if let Some(answer) = answer_of_running_claim(&ctx, &uuid, options.use_recorded_tx, RECOVER_FUNDS_TOTAL_BOUND).await
    {
        let res = try_s!(json::to_vec(&recovered_swap_response(&answer?)));
        return Ok(try_s!(Response::builder().body(res)));
    }
    let swap = load_legacy_swap(&ctx, uuid).await?;

    // R117 items 1 and 2: the recorded transactions; a record that cannot be read refuses the repeated recovery before
    // its first stage. Without the member the record is not read here (R102 item 6), except that
    // `SavedSwap::recover_funds_traced` reads the earlier refunds of the own payment on a coin whose transactions
    // expire (CRD ch.51, status note of 2026-12-22 after R117); they hold a new refund back and are never answered.
    let stages = match options.use_recorded_tx {
        true => match load_attempts(&ctx, &uuid).await {
            Ok(attempts) => RecoveryStages::for_legacy(recorded_transactions(&attempts)),
            Err(_) => RecoveryStages::for_legacy_with_unreadable_record(),
        },
        false => RecoveryStages::for_legacy(Vec::new()),
    };
    let recover_data = recorded_attempt(&ctx, uuid, stages, |trace| legacy_recovery(ctx.clone(), swap, trace)).await?;
    let res = try_s!(json::to_vec(&recovered_swap_response(&recover_data)));
    Ok(try_s!(Response::builder().body(res)))
}

async fn load_legacy_swap(ctx: &MmArc, uuid: Uuid) -> Result<SavedSwap, String> {
    match SavedSwap::load_my_swap_from_db(ctx, uuid).await {
        Ok(Some(swap)) => Ok(swap),
        Ok(None) => ERR!("swap data is not found"),
        Err(e) => ERR!("{}", e),
    }
}

/// The answer of `recover_funds_of_swap` for a swap whose run still claims: the end of the try that the call asked the
/// run for, waited for at most `bound`, or the reason why no try follows. `None`: the swap does not run here, or its run
/// is in no claim stage. The run goes on in every case, also when nobody waits for its try any more.
pub(super) async fn answer_of_running_claim(
    ctx: &MmArc,
    uuid: &Uuid,
    use_recorded_tx: bool,
    bound: std::time::Duration,
) -> Option<Result<RecoveredSwap, String>> {
    use super::claim_request::{Asked, ClaimStage, NoClaim, RECORDED_TX_IS_WITH_THE_RUN};
    use common::custom_futures::FutureTimerExt;

    if use_recorded_tx {
        let (ticker, stage) = ask_running_claim(ctx, uuid, |claim| claim.stage())?;
        return match stage {
            ClaimStage::NotInStage => None,
            ClaimStage::Trying | ClaimStage::Pausing | ClaimStage::Confirming(_) => {
                Some(Err(RECORDED_TX_IS_WITH_THE_RUN.to_owned()))
            },
            ClaimStage::Ending => Some(Err(NoClaim::Finishing.text(&ticker))),
        };
    }
    let (ticker, asked) = ask_running_claim(ctx, uuid, |claim| claim.ask_for_try())?;
    let end = match asked {
        Asked::NotHere => return None,
        Asked::Refused(refusal) => Err(refusal),
        Asked::Waits(receiver) => match receiver.timeout(bound).await {
            Ok(Ok(end)) => end,
            Ok(Err(_closed)) => Err(NoClaim::Interrupted),
            Err(_timeout) => Err(NoClaim::NoResultWithin(bound.as_secs())),
        },
    };
    Some(match end {
        Ok(transaction) => Ok(RecoveredSwap {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: ticker,
            transaction,
        }),
        Err(NoClaim::Interrupted) if ctx.is_stopping() => Err(NoClaim::NodeStopping.text(&ticker)),
        Err(reason) => Err(reason.text(&ticker)),
    })
}

/// What the preview answers for a swap whose run still claims, from the state of the claim stage alone: no look is made,
/// and the run does not learn of it. `None` as for [`answer_of_running_claim`].
fn preview_of_running_claim(ctx: &MmArc, uuid: &Uuid) -> Option<RecoveryPreview> {
    use super::claim_request::ClaimStage;

    let (ticker, stage) = ask_running_claim(ctx, uuid, |claim| claim.stage())?;
    match (stage.refusal(), stage) {
        (Some(refusal), _) => Some(RecoveryPreview::WouldRefuse {
            error: refusal.text(&ticker),
        }),
        (None, ClaimStage::NotInStage) => None,
        (None, _) => Some(RecoveryPreview::WouldSend {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: ticker,
        }),
    }
}

/// The recovery of a legacy swap with the tracker `stages`, as `recover_funds_of_swap` answers it. The entry holds the
/// text the call answers, so the error is given its `file:line] ` token here, before it is recorded; the recovery
/// preview reads the same text (CRD ch.51 R116 item 1).
async fn legacy_recovery(ctx: MmArc, swap: SavedSwap, stages: Arc<RecoveryStages>) -> Result<RecoveredSwap, String> {
    swap.recover_funds_traced(ctx, stages).await.map_err(|e| ERRL!("{}", e))
}

/// The recovery preview of `my_swap_recovery_status` (CRD ch.51 R116): the recovery of the legacy swap `uuid` as
/// `recover_funds_of_swap` would run it now, up to the point where it would hand a claim or a refund to the coin. It
/// counts as a running attempt (R104), builds and sends nothing and writes no entry. It keeps the order of that call:
/// the mark, then whether the run still claims, then the saved record. The error is the case that must not happen: the
/// routine answered a success, so something was sent.
pub(super) async fn recovery_preview(ctx: &MmArc, uuid: Uuid) -> Result<RecoveryPreview, String> {
    use super::recovery_record::{log_error, log_info};
    use super::swap_v2_common::RecoveryInFlight;

    let check = match RecoveryInFlight::enter(uuid) {
        Err(text) => RecoveryPreview::WouldRefuse { error: text },
        Ok(_in_flight) => {
            log_info(format!("Swap {}: recovery preview started; nothing is sent", uuid));
            match preview_of_running_claim(ctx, &uuid) {
                Some(check) => check,
                None => {
                    let stages = Arc::new(RecoveryStages::preview_only());
                    // Read as the call reads: a read toward the refund may take one host's answer.
                    let relaxing = coins::one_host_refund::OneHostScope::relaxing();
                    let answer = match load_legacy_swap(ctx, uuid).await {
                        Ok(swap) => {
                            let recovery = legacy_recovery(ctx.clone(), swap, stages.clone());
                            coins::one_host_refund::within(relaxing, recovery).await
                        },
                        Err(text) => Err(text),
                    };
                    match (stages.would_send(), answer) {
                        (Some((action, coin)), _) => RecoveryPreview::WouldSend { action, coin },
                        (None, Err(text)) => RecoveryPreview::WouldRefuse { error: text },
                        (None, Ok(recovered)) => {
                            let text = format!(
                                "Swap {}: the recovery preview answered a sent transaction: {:?} on {}, transaction {:02x}",
                                id_for_log(&uuid),
                                recovered.action,
                                recovered.coin,
                                recovered.transaction.tx_hash()
                            );
                            log_error(text.clone());
                            return Err(text);
                        },
                    }
                },
            }
        },
    };
    log_info(match &check {
        RecoveryPreview::WouldSend { action, coin } => {
            format!("Swap {}: recovery preview: would send {:?} on {}", uuid, action, coin)
        },
        RecoveryPreview::WouldRefuse { error } => format!("Swap {}: recovery preview: would refuse: {}", uuid, error),
    });
    Ok(check)
}

/// The success response of `recover_funds_of_swap`. Its fields are the reference's; none is added (CRD ch.39 R39.5.4).
fn recovered_swap_response(recover_data: &RecoveredSwap) -> Json {
    json!({
        "result": {
            "action": recover_data.action,
            "coin": recover_data.coin,
            "tx_hash": recover_data.transaction.tx_hash(),
            "tx_hex": BytesJson::from(recover_data.transaction.tx_hex()),
        }
    })
}

/// The request of `import_swaps`: the swap records to import (the member of the legacy request, unchanged).
#[derive(Deserialize)]
pub struct ImportSwapsRequest {
    pub swaps: Vec<SavedSwap>,
}

/// The success of `import_swaps`: the content that the legacy body carries under `result`. A record that could not be
/// stored is not a failure of the call: it is an entry of `skipped`, with the text of its failure.
#[derive(Serialize)]
pub struct ImportSwapsResponse {
    pub imported: Vec<Uuid>,
    pub skipped: HashMap<Uuid, String>,
}

/// The text that `import_swaps` answers in `skipped` for a record that is a redacted copy
/// ([`SavedSwap::is_redacted_copy`]).
const REDACTED_COPY_IS_NOT_IMPORTED: &str =
    "the record is a redacted copy; only a complete swap record can be imported";

/// The text that `import_swaps` answers in `skipped` for a record whose swap runs in this node.
const RUNNING_SWAP_IS_NOT_REPLACED: &str = "the swap is running on this node; its record is not replaced";

/// The typed core of `import_swaps`: stores each record and lists the new swap in the swap index. A record that cannot
/// be stored is answered in `skipped`, never as a failure of the call.
///
/// A record that is a redacted copy ([`SavedSwap::is_redacted_copy`]) is not imported: nothing is stored, no index row
/// is written, and its uuid is answered in `skipped` with the text [`REDACTED_COPY_IS_NOT_IMPORTED`]. The other
/// records of the call are imported as before (CRD ch.51 §51.6I (status note of 2026-12-07)). The legacy form and the
/// versioned form of the method both run this function.
///
/// A record whose swap runs in this node ([`active_swaps`], legacy and version two) is not imported either: its uuid is
/// answered in `skipped` with the text [`RUNNING_SWAP_IS_NOT_REPLACED`], or with the error if the list of the running
/// swaps cannot be read. This check has two limits:
/// * the check and the save are not one step: the record of a swap that starts in between can still be replaced;
/// * an unfinished swap that still waits for its coins or for its swap lock is not in the registry of the running
///   swaps, so its record can still be replaced.
pub async fn import_swaps_core(
    ctx: MmArc,
    req: ImportSwapsRequest,
) -> Result<ImportSwapsResponse, MmError<ImportSwapsError>> {
    let mut imported = vec![];
    let mut skipped = HashMap::new();
    for swap in req.swaps {
        if swap.is_redacted_copy() {
            skipped.insert(swap.uuid().to_owned(), REDACTED_COPY_IS_NOT_IMPORTED.to_owned());
            continue;
        }
        match active_swaps(&ctx) {
            Ok(running) if running.iter().any(|(uuid, _)| uuid == swap.uuid()) => {
                skipped.insert(swap.uuid().to_owned(), RUNNING_SWAP_IS_NOT_REPLACED.to_owned());
                continue;
            },
            Ok(_) => (),
            Err(e) => {
                skipped.insert(swap.uuid().to_owned(), ERRL!("{}", e));
                continue;
            },
        }
        match swap.save_to_db(&ctx).await {
            Ok(_) => {
                if let Some(info) = swap.get_my_info() {
                    if let Err(e) = insert_new_swap_to_db(
                        ctx.clone(),
                        &info.my_coin,
                        &info.other_coin,
                        *swap.uuid(),
                        info.started_at,
                    )
                    .await
                    {
                        error!("Error {} on new swap insertion", e);
                    }
                }
                imported.push(swap.uuid().to_owned());
            },
            Err(e) => {
                skipped.insert(swap.uuid().to_owned(), ERRL!("{}", e));
            },
        }
    }
    Ok(ImportSwapsResponse { imported, skipped })
}

/// The legacy `import_swaps`: decodes the `swaps` member of the inline body, calls [`import_swaps_core`] and answers
/// `{"result": {"imported": [...], "skipped": {...}}}`.
pub async fn import_swaps(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let swaps: Vec<SavedSwap> = try_s!(json::from_value(req["swaps"].clone()));
    legacy_result(import_swaps_core(ctx, ImportSwapsRequest { swaps }).await)
}

#[derive(Deserialize)]
struct ActiveSwapsReq {
    #[serde(default)]
    include_status: bool,
}

#[derive(Serialize)]
struct ActiveSwapsRes {
    uuids: Vec<Uuid>,
    statuses: Option<HashMap<Uuid, SavedSwap>>,
}

/// Returns the UUIDs of the running swaps and, with `include_status`, their legacy records. Each record in the
/// answer is the redacted copy of [`SavedSwap::load_my_swap_secrets_hidden`] (CRD ch.51 §51.6I (status note of
/// 2026-12-07)).
pub async fn active_swaps_rpc(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: ActiveSwapsReq = try_s!(json::from_value(req));
    let uuids_with_types = try_s!(active_swaps(&ctx));
    let uuids: Vec<Uuid> = uuids_with_types.iter().map(|(u, _)| *u).collect();
    let statuses = if req.include_status {
        let mut map = HashMap::new();
        for uuid in uuids.iter() {
            let mut status = match SavedSwap::load_my_swap_secrets_hidden(&ctx, *uuid).await {
                Ok(Some(status)) => status,
                Ok(None) => continue,
                Err(e) => {
                    error!("Error on loading_from_db: {}", e);
                    continue;
                },
            };
            status.round_for_display(&ctx).await;
            map.insert(*uuid, status);
        }
        Some(map)
    } else {
        None
    };
    let result = ActiveSwapsRes { uuids, statuses };
    let res = try_s!(json::to_vec(&result));
    Ok(try_s!(Response::builder().body(res)))
}

#[cfg(test)]
mod lp_swap_tests {
    use coins::utxo::sat_from_big_decimal;
    use coins::{DexFee, DexFeeBurnDestination, MarketCoinOps, MmCoin, MmCoinEnum, TestCoin};
    use mm2_net_config::NetConfig;
    use mocktopus::mocking::*;
    use serialization::{deserialize, serialize};

    use super::*;

    /// Tests use the legacy mainnet netid 8762 fee parameters.
    fn test_net_cfg() -> &'static dyn NetConfig { mm2_net_config::net_config_or_panic(8762) }

    /// CRD ch.39 R39.5.4: the success response of `recover_funds_of_swap` keeps the reference's four fields;
    /// the HTLC key that matched is reported in the log and in error texts only.
    #[test]
    fn recover_funds_of_swap_success_response_has_exactly_the_reference_fields() {
        let tx: coins::utxo::UtxoTx = "0100000001de7aa8d29524906b2b54ee2e0281f3607f75662cbc9080df81d1047b78e21dbc00000000d7473044022079b6c50820040b1fbbe9251ced32ab334d33830f6f8d0bf0a40c7f1336b67d5b0220142ccf723ddabb34e542ed65c395abc1fbf5b6c3e730396f15d25c49b668a1a401209da937e5609680cb30bff4a7661364ca1d1851c2506fa80c443f00a3d3bf7365004c6b6304f62b0e5cb175210270e75970bb20029b3879ec76c4acd320a8d0589e003636264d01a7d566504bfbac6782012088a9142fb610d856c19fd57f2d0cffe8dff689074b3d8a882103f368228456c940ac113e53dad5c104cf209f2f102a409207269383b6ab9b03deac68ffffffff01d0dc9800000000001976a9146d9d2b554d768232320587df75c4338ecc8bf37d88ac40280e5c".into();
        let recovered = RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_owned(),
            transaction: tx.into(),
        };
        let response = recovered_swap_response(&recovered);
        let result = response["result"].as_object().expect("a result object");
        let mut keys: Vec<&str> = result.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["action", "coin", "tx_hash", "tx_hex"]);
        assert_eq!(response.as_object().expect("an object").len(), 1);
        assert!(!response.to_string().contains("htlc_key"));
        assert_eq!(result["action"], "RefundedMyPayment");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn recent_swap_status_json_skips_missing_swap() {
        let uuid = Uuid::new_v4();

        assert!(recent_swap_status_json(&uuid, Ok(None)).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn recent_swap_status_json_skips_unloadable_swap() {
        let uuid = Uuid::new_v4();
        let load_result = MmError::err(SavedSwapError::ErrorDeserializing("missing field `data`".into()));

        assert!(recent_swap_status_json(&uuid, load_result).is_none());
    }

    #[test]
    fn test_dex_fee_amount() {
        let net_cfg = test_net_cfg();
        let dex_fee_threshold = MmNumber::from("0.0001");

        let base = "BTC";
        let rel = "ETH";
        let amount = 1.into();
        let actual_fee = dex_fee_amount(net_cfg, base, rel, &amount, &dex_fee_threshold);
        let expected_fee = amount / 777u64.into();
        assert_eq!(expected_fee, actual_fee);

        let base = "KMD";
        let rel = "ETH";
        let amount = 1.into();
        let actual_fee = dex_fee_amount(net_cfg, base, rel, &amount, &dex_fee_threshold);
        let expected_fee = amount * (9, 7770).into();
        assert_eq!(expected_fee, actual_fee);

        let base = "BTC";
        let rel = "KMD";
        let amount = 1.into();
        let actual_fee = dex_fee_amount(net_cfg, base, rel, &amount, &dex_fee_threshold);
        let expected_fee = amount * (9, 7770).into();
        assert_eq!(expected_fee, actual_fee);

        let base = "BTC";
        let rel = "KMD";
        let amount: MmNumber = "0.001".parse::<BigDecimal>().unwrap().into();
        let actual_fee = dex_fee_amount(net_cfg, base, rel, &amount, &dex_fee_threshold);
        assert_eq!(dex_fee_threshold, actual_fee);
    }

    #[test]
    fn test_serde_swap_negotiation_data() {
        let data = SwapNegotiationData::default();
        let bytes = serialize(&data);
        let deserialized = deserialize(bytes.as_slice()).unwrap();
        assert_eq!(data, deserialized);
    }

    #[test]
    fn test_lp_atomic_locktime() {
        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let my_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 2,
            maker_coin_nota: true,
            taker_coin_confs: 2,
            taker_coin_nota: true,
        };
        let other_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let expected = get_payment_locktime() * 4;
        let version = AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        };
        let actual = lp_atomic_locktime(maker_coin, taker_coin, version);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let my_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 2,
            maker_coin_nota: true,
            taker_coin_confs: 2,
            taker_coin_nota: false,
        };
        let other_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let expected = get_payment_locktime() * 4;
        let version = AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        };
        let actual = lp_atomic_locktime(maker_coin, taker_coin, version);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let my_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 2,
            maker_coin_nota: false,
            taker_coin_confs: 2,
            taker_coin_nota: true,
        };
        let other_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let expected = get_payment_locktime() * 4;
        let version = AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        };
        let actual = lp_atomic_locktime(maker_coin, taker_coin, version);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let my_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 2,
            maker_coin_nota: false,
            taker_coin_confs: 2,
            taker_coin_nota: false,
        };
        let other_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let expected = get_payment_locktime();
        let version = AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        };
        let actual = lp_atomic_locktime(maker_coin, taker_coin, version);
        assert_eq!(expected, actual);

        let maker_coin = "BTC";
        let taker_coin = "DEX";
        let my_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 2,
            maker_coin_nota: false,
            taker_coin_confs: 2,
            taker_coin_nota: false,
        };
        let other_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let expected = get_payment_locktime() * 4;
        let version = AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        };
        let actual = lp_atomic_locktime(maker_coin, taker_coin, version);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "BTC";
        let my_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 2,
            maker_coin_nota: false,
            taker_coin_confs: 2,
            taker_coin_nota: false,
        };
        let other_conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let expected = get_payment_locktime() * 4;
        let version = AtomicLocktimeVersion::V2 {
            my_conf_settings,
            other_conf_settings,
        };
        let actual = lp_atomic_locktime(maker_coin, taker_coin, version);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let expected = get_payment_locktime();
        let actual = lp_atomic_locktime(maker_coin, taker_coin, AtomicLocktimeVersion::V1);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let expected = get_payment_locktime();
        let actual = lp_atomic_locktime(maker_coin, taker_coin, AtomicLocktimeVersion::V1);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let expected = get_payment_locktime();
        let actual = lp_atomic_locktime(maker_coin, taker_coin, AtomicLocktimeVersion::V1);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "DEX";
        let expected = get_payment_locktime();
        let actual = lp_atomic_locktime(maker_coin, taker_coin, AtomicLocktimeVersion::V1);
        assert_eq!(expected, actual);

        let maker_coin = "BTC";
        let taker_coin = "DEX";
        let expected = get_payment_locktime() * 10;
        let actual = lp_atomic_locktime(maker_coin, taker_coin, AtomicLocktimeVersion::V1);
        assert_eq!(expected, actual);

        let maker_coin = "KMD";
        let taker_coin = "BTC";
        let expected = get_payment_locktime() * 10;
        let actual = lp_atomic_locktime(maker_coin, taker_coin, AtomicLocktimeVersion::V1);
        assert_eq!(expected, actual);
    }

    #[test]
    fn check_negotiation_data_serde() {
        // old message format should be deserialized to NegotiationDataMsg::V1
        let v1 = NegotiationDataV1 {
            started_at: 0,
            payment_locktime: 0,
            secret_hash: [0; 20],
            persistent_pubkey: vec![1; 33],
        };

        let expected = NegotiationDataMsg::V1(NegotiationDataV1 {
            started_at: 0,
            payment_locktime: 0,
            secret_hash: [0; 20],
            persistent_pubkey: vec![1; 33],
        });

        let serialized = rmp_serde::to_vec(&v1).unwrap();

        let deserialized: NegotiationDataMsg = rmp_serde::from_read_ref(serialized.as_slice()).unwrap();

        assert_eq!(deserialized, expected);

        // new message format should be deserialized to old
        let v2 = NegotiationDataMsg::V2(NegotiationDataV2 {
            started_at: 0,
            payment_locktime: 0,
            secret_hash: vec![0; 20],
            persistent_pubkey: vec![1; 33],
            maker_coin_swap_contract: vec![1; 20],
            taker_coin_swap_contract: vec![1; 20],
        });

        let expected = NegotiationDataV1 {
            started_at: 0,
            payment_locktime: 0,
            secret_hash: [0; 20],
            persistent_pubkey: vec![1; 33],
        };

        let serialized = rmp_serde::to_vec(&v2).unwrap();

        let deserialized: NegotiationDataV1 = rmp_serde::from_read_ref(serialized.as_slice()).unwrap();

        assert_eq!(deserialized, expected);

        // new message format should be deserialized to new
        let v2 = NegotiationDataMsg::V2(NegotiationDataV2 {
            started_at: 0,
            payment_locktime: 0,
            secret_hash: vec![0; 20],
            persistent_pubkey: vec![1; 33],
            maker_coin_swap_contract: vec![1; 20],
            taker_coin_swap_contract: vec![1; 20],
        });

        let serialized = rmp_serde::to_vec(&v2).unwrap();

        let deserialized: NegotiationDataMsg = rmp_serde::from_read_ref(serialized.as_slice()).unwrap();

        assert_eq!(deserialized, v2);

        let v3 = NegotiationDataMsg::V3(NegotiationDataV3 {
            started_at: 0,
            payment_locktime: 0,
            secret_hash: vec![0; 20],
            maker_coin_swap_contract: vec![1; 20],
            taker_coin_swap_contract: vec![1; 20],
            maker_coin_htlc_pub: vec![1; 33],
            taker_coin_htlc_pub: vec![1; 33],
        });

        // v3 must be deserialized to v3, backward compatibility is not required
        let serialized = rmp_serde::to_vec(&v3).unwrap();

        let deserialized: NegotiationDataMsg = rmp_serde::from_read_ref(serialized.as_slice()).unwrap();

        assert_eq!(deserialized, v3);
    }

    #[test]
    fn test_dex_fee_no_fee_amounts() {
        let fee = DexFee::NoFee;
        assert_eq!(fee.total_spend_amount(), MmNumber::from(0));
        assert_eq!(fee.fee_amount(), MmNumber::from(0));
        assert_eq!(fee.burn_amount(), MmNumber::from(0));
    }

    #[test]
    fn test_dex_fee_standard_amounts() {
        let fee = DexFee::Standard(MmNumber::from("1.5"));
        assert_eq!(fee.total_spend_amount(), MmNumber::from("1.5"));
        assert_eq!(fee.fee_amount(), MmNumber::from("1.5"));
        assert_eq!(fee.burn_amount(), MmNumber::from(0));
    }

    #[test]
    fn test_dex_fee_with_burn_amounts() {
        let fee = DexFee::WithBurn {
            fee_amount: MmNumber::from("0.75"),
            burn_amount: MmNumber::from("0.25"),
            burn_destination: DexFeeBurnDestination::KmdOpReturn,
        };
        assert_eq!(fee.total_spend_amount(), MmNumber::from("1.0"));
        assert_eq!(fee.fee_amount(), MmNumber::from("0.75"));
        assert_eq!(fee.burn_amount(), MmNumber::from("0.25"));
    }

    #[test]
    fn test_dex_fee_display() {
        let fee = DexFee::NoFee;
        assert_eq!(format!("{}", fee), "NoFee");

        let fee = DexFee::Standard(MmNumber::from("1.5"));
        let display = format!("{}", fee);
        assert!(display.starts_with("Standard("));

        let fee = DexFee::WithBurn {
            fee_amount: MmNumber::from("0.75"),
            burn_amount: MmNumber::from("0.25"),
            burn_destination: DexFeeBurnDestination::PreBurnAccount {
                burn_pubkey: vec![0x02; 33],
            },
        };
        let display = format!("{}", fee);
        assert!(display.starts_with("WithBurn("));
    }

    /// Netid 8762 enables the KMD-only OP_RETURN burn policy (three ranges,
    /// ch.08 R8), and its burn key doubles as the no-fee waiver key (ch.08
    /// R15C / ch.16 R7), so it MUST be non-empty (issue #11).
    #[test]
    fn should_configure_kmd_burn_on_netid_8762() {
        let net_cfg = mm2_net_config::net_config_or_panic(8762);
        assert!(net_cfg.burn_enabled());
        assert_eq!(MmNumber::from(net_cfg.dex_fee_share()), MmNumber::from((3, 4)));
        assert!(!net_cfg.burn_addr_raw_pubkey().is_empty());
        assert_eq!(net_cfg.no_fee_tickers_v2(), &["KMD"]);
    }

    /// The v3/netid-6133 reference emits a single standard fee output.
    #[test]
    fn should_disable_burn_on_netid_6133() {
        let net_cfg = mm2_net_config::net_config_or_panic(6133);
        assert!(!net_cfg.burn_enabled());
        assert_eq!(MmNumber::from(net_cfg.dex_fee_share()), MmNumber::from(1));
    }

    /// Helper: create a TestCoin wrapped in MmCoinEnum with min_tx_amount mocked.
    fn mock_taker_coin(ticker: &'static str) -> MmCoinEnum {
        TestCoin::ticker.mock_safe(move |_| MockResult::Return(ticker));
        TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(BigDecimal::from_str("0.00001").unwrap()));
        TestCoin::should_burn_directly.mock_safe(|_| MockResult::Return(false));
        TestCoin::should_burn_dex_fee.mock_safe(|_| MockResult::Return(false));
        MmCoinEnum::Test(TestCoin::new(ticker))
    }

    /// Non-KMD takers on netid 8762 retain the legacy single-output fee form.
    #[test]
    fn should_compute_standard_fee_for_non_kmd_taker_on_8762() {
        let net_cfg = mm2_net_config::net_config_or_panic(8762);
        let taker_coin = mock_taker_coin("BTC");
        let trade_amount = MmNumber::from(1);

        let fee = compute_dex_fee(net_cfg, &taker_coin, "ETH", &trade_amount);
        match &fee {
            DexFee::Standard(amount) => {
                assert!(*amount > MmNumber::from(0), "fee should be positive");
                // For BTC/ETH (no KMD discount), rate is 1/777
                let expected = &trade_amount / &MmNumber::from(777);
                assert_eq!(*amount, expected);
            },
            other => panic!("expected DexFee::Standard on netid 8762, got {:?}", other),
        }
    }

    /// All takers on netid 6133 use the v3 single-output fee form.
    #[test]
    fn should_compute_standard_fee_on_6133() {
        let net_cfg = mm2_net_config::net_config_or_panic(6133);
        let taker_coin = mock_taker_coin("BTC");
        let trade_amount = MmNumber::from(1);

        let fee = compute_dex_fee(net_cfg, &taker_coin, "ETH", &trade_amount);
        match fee {
            DexFee::Standard(amount) => assert_eq!(amount, &trade_amount * &MmNumber::from((2, 100))),
            other => panic!("expected DexFee::Standard on netid 6133, got {:?}", other),
        }
    }

    /// Regression for issue #1: a v2.6.0-beta KMD taker on netid 8762 sends
    /// 75% to the fee address and 25% to a second OP_RETURN output.
    #[test]
    fn should_match_v2_6_0_beta_kmd_fee_split_on_8762() {
        let net_cfg = mm2_net_config::net_config_or_panic(8762);
        let taker_coin = mock_taker_coin("KMD");
        TestCoin::should_burn_directly.mock_safe(|_| MockResult::Return(true));
        let trade_amount = MmNumber::from("15.86");

        let fee = compute_dex_fee(net_cfg, &taker_coin, "CHTA", &trade_amount);
        let total = &trade_amount * &MmNumber::from((9, 7770));
        let expected_fee = &total * &MmNumber::from((3, 4));
        let expected_burn = &total - &expected_fee;
        match &fee {
            DexFee::WithBurn {
                fee_amount,
                burn_amount,
                burn_destination,
            } => {
                assert_eq!(*fee_amount, expected_fee);
                assert_eq!(*burn_amount, expected_burn);
                assert_eq!(*burn_destination, DexFeeBurnDestination::KmdOpReturn);
                assert_eq!(sat_from_big_decimal(&total.to_decimal(), 8).unwrap(), 1_837_065);
                assert_eq!(sat_from_big_decimal(&fee_amount.to_decimal(), 8).unwrap(), 1_377_799);
                assert_eq!(sat_from_big_decimal(&burn_amount.to_decimal(), 8).unwrap(), 459_266);
            },
            other => panic!("expected KMD OP_RETURN split on netid 8762, got {:?}", other),
        }
    }

    /// A product between coin dust and the old 1/10000 override must pass
    /// through unchanged; the reference implementations use only coin dust.
    #[test]
    fn should_not_apply_network_fee_floor_above_coin_dust() {
        let net_cfg = mm2_net_config::net_config_or_panic(8762);
        let taker_coin = mock_taker_coin("BTC");
        let trade_amount = MmNumber::from("0.02");
        let expected = &trade_amount / &MmNumber::from(777);
        assert!(expected > MmNumber::from("0.00001"));
        assert!(expected < MmNumber::from("0.0001"));

        let fee = compute_dex_fee(net_cfg, &taker_coin, "ETH", &trade_amount);
        match fee {
            DexFee::Standard(amount) => assert_eq!(amount, expected),
            other => panic!("expected DexFee::Standard fallback, got {:?}", other),
        }
    }

    /// compute_dex_fee total_spend_amount should equal dex_fee_amount_from_taker_coin
    /// (the underlying total before the burn split).
    #[test]
    fn test_compute_dex_fee_total_matches_raw_calculation() {
        for &netid in &[8762u16, 6133] {
            let net_cfg = mm2_net_config::net_config_or_panic(netid);
            let taker_coin = mock_taker_coin("DOGE");
            let trade_amount = MmNumber::from(100);

            let expected_total = dex_fee_amount_from_taker_coin(net_cfg, &taker_coin, "BTC", &trade_amount);
            let fee = compute_dex_fee(net_cfg, &taker_coin, "BTC", &trade_amount);
            assert_eq!(
                fee.total_spend_amount(),
                expected_total,
                "total_spend_amount mismatch on netid {}",
                netid
            );
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "terminal_report_tests.rs"]
pub(crate) mod terminal_report_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "swap_status_answer_tests.rs"]
mod swap_status_answer_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "claim_retry_answer_tests.rs"]
mod claim_retry_answer_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "recovered_later_answer_tests.rs"]
mod recovered_later_answer_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "redacted_copy_tests.rs"]
mod redacted_copy_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "failed_send_event_tests.rs"]
mod failed_send_event_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "amount_display_tests.rs"]
mod amount_display_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "legacy_record_compat_tests.rs"]
mod legacy_record_compat_tests;

/// The reference prices recorded at swap completion (CRD ch.62 R62.5.1, R62.7): the saved answers of both default
/// price services, the combination of the sources and the refusals. The services are loopback servers that answer
/// canned texts.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod price_snapshot_tests {
    use super::*;
    use crate::mm2::lp_ordermatch::price_service::stub_server::{dead_url, price_document, serve, OK, SERVER_ERROR};
    use crate::mm2::lp_ordermatch::price_service::{combine_sources, parse_price_document, ConflictPolicy, ProviderSet,
                                                   SourceTable};
    use common::block_on;
    use std::sync::atomic::Ordering;

    /// Trimmed answers of the two default price services, saved on 2026-11-07.
    const DEFISTATS_ANSWER: &str = include_str!("../for_tests/price_defistats_tickers_v2.json");
    const CIPIG_ANSWER: &str = include_str!("../for_tests/price_cipig_tickers.json");

    fn price(text: &str) -> BigDecimal { BigDecimal::from_str(text).unwrap() }

    fn assert_prices(snapshot: &FiatPriceSnapshot, maker: &str, taker: &str) {
        assert_eq!(price(&snapshot.maker_coin_usd_price), price(maker));
        assert_eq!(price(&snapshot.taker_coin_usd_price), price(taker));
    }

    fn price_ctx(sources: Vec<PriceSource>) -> PriceServiceContext {
        PriceServiceContext::new(sources, ProviderSet::default_set())
    }

    /// The combined table of one document, as if it were the only source.
    fn table_of(document: &str) -> PriceTable {
        let source = SourceTable {
            host: "test".to_string(),
            records: parse_price_document(document).unwrap(),
        };
        combine_sources(vec![source], &ProviderSet::default_set(), ConflictPolicy::default()).table
    }

    #[test]
    fn the_snapshot_reads_the_prices_out_of_each_saved_answer() {
        for (answer, rin, kmd) in [
            (DEFISTATS_ANSWER, "0.0004366169", "0.00677448"),
            (CIPIG_ANSWER, "0.0004324538", "0.0067748"),
        ] {
            let table = table_of(answer);
            let snapshot = fiat_snapshot_from_table(&table, "RIN", "KMD").unwrap();
            assert_prices(&snapshot, rin, kmd);
            assert!(fiat_snapshot_from_table(&table, "RIN", "NOSUCH").is_none());
        }
    }

    #[test]
    fn a_token_ticker_is_priced_by_the_ticker_of_its_asset() {
        let table = table_of(&price_document(&[
            ("USDT", "1.0", "binance", 1_794_066_000),
            ("RIN", "0.02", "livecoinwatch", 1_794_066_000),
        ]));
        let snapshot = fiat_snapshot_from_table(&table, "RIN", "USDT-PLG20").unwrap();
        assert_prices(&snapshot, "0.02", "1.0");
    }

    /// R62.5.1 (b)-(d): an unrecognized provider, a zero timestamp and a zero taker price give no prices; a zero
    /// maker price is stored.
    #[test]
    fn the_refusals_of_the_pair_rate_give_no_prices() {
        let unrecognized = table_of(&price_document(&[
            ("RIN", "0.02", "gleeccex", 1_794_066_000),
            ("KMD", "0.25", "binance", 1_794_066_000),
        ]));
        assert!(fiat_snapshot_from_table(&unrecognized, "RIN", "KMD").is_none());
        let unknown = table_of(&price_document(&[
            ("RIN", "0.02", "unknown", 1_794_066_000),
            ("KMD", "0.25", "binance", 1_794_066_000),
        ]));
        assert!(fiat_snapshot_from_table(&unknown, "RIN", "KMD").is_none());
        let no_timestamp = table_of(&price_document(&[
            ("RIN", "0.02", "binance", 0),
            ("KMD", "0.25", "binance", 1_794_066_000),
        ]));
        assert!(fiat_snapshot_from_table(&no_timestamp, "RIN", "KMD").is_none());
        let zero_taker = table_of(&price_document(&[
            ("RIN", "0.02", "binance", 1_794_066_000),
            ("KMD", "0", "binance", 1_794_066_000),
        ]));
        assert!(fiat_snapshot_from_table(&zero_taker, "RIN", "KMD").is_none());
        let zero_maker = table_of(&price_document(&[
            ("RIN", "0", "binance", 1_794_066_000),
            ("KMD", "0.25", "binance", 1_794_066_000),
        ]));
        assert_prices(
            &fiat_snapshot_from_table(&zero_maker, "RIN", "KMD").unwrap(),
            "0",
            "0.25",
        );
    }

    /// The sources of the KMD case: both name different providers and the prices differ by more than 5 %.
    fn disagreeing_sources() -> Vec<PriceSource> {
        let (first, _) = serve(
            OK,
            price_document(&[
                ("RIN", "0.02", "binance", 1_794_066_000),
                ("KMD", "0.00678", "coingecko", 1_794_066_000),
            ]),
        );
        let (second, _) = serve(
            OK,
            price_document(&[
                ("RIN", "0.02", "binance", 1_794_066_100),
                ("KMD", "0.00313", "coinpaprika", 1_794_066_100),
            ]),
        );
        vec![vec![first], vec![second]]
    }

    #[test]
    fn a_coin_whose_sources_disagree_is_not_priced_under_refuse() {
        let sources = disagreeing_sources();
        let ctx = price_ctx(sources.clone()).with_conflict_policy(ConflictPolicy::Refuse);
        assert!(block_on(fiat_snapshot_for_coins(&ctx, &sources, "RIN", "KMD")).is_none());
        let snapshot = block_on(fiat_snapshot_for_coins(&ctx, &sources, "KMD", "RIN"));
        assert!(snapshot.is_none(), "either coin in conflict gives no prices");
        // RIN alone is priced.
        let rin = block_on(fiat_snapshot_for_coins(&ctx, &sources, "RIN", "RIN")).unwrap();
        assert_prices(&rin, "0.02", "0.02");
    }

    /// By default a coin the sources disagree on is priced from the first source, in either position of the pair.
    #[test]
    fn a_coin_whose_sources_disagree_is_priced_from_the_first_source_by_default() {
        let sources = disagreeing_sources();
        let ctx = price_ctx(sources.clone());
        assert_eq!(ctx.conflict_policy, ConflictPolicy::FirstSource);
        let snapshot = block_on(fiat_snapshot_for_coins(&ctx, &sources, "RIN", "KMD")).unwrap();
        assert_prices(&snapshot, "0.02", "0.00678");
        let snapshot = block_on(fiat_snapshot_for_coins(&ctx, &sources, "KMD", "RIN")).unwrap();
        assert_prices(&snapshot, "0.00678", "0.02");
    }

    #[test]
    fn the_snapshot_combines_two_sources() {
        let (first, first_hits) = serve(OK, DEFISTATS_ANSWER);
        let (second, second_hits) = serve(OK, CIPIG_ANSWER);
        let sources = vec![vec![first], vec![second]];
        let ctx = price_ctx(sources.clone());
        // MON is served by the second source only; RIN by both, the newer record (the second) wins.
        let snapshot = block_on(fiat_snapshot_for_coins(&ctx, &sources, "MON", "RIN")).unwrap();
        assert_prices(&snapshot, "0.016405422", "0.0004324538");
        assert_eq!(first_hits.load(Ordering::SeqCst), 1);
        assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn one_source_down_the_other_prices_the_swap() {
        let (second, _) = serve(OK, CIPIG_ANSWER);
        let sources = vec![vec![dead_url()], vec![second]];
        let ctx = price_ctx(sources.clone());
        let snapshot = block_on(fiat_snapshot_for_coins(&ctx, &sources, "RIN", "KMD")).unwrap();
        assert_prices(&snapshot, "0.0004324538", "0.0067748");
    }

    #[test]
    fn no_source_answering_gives_no_snapshot() {
        let (first, _) = serve(SERVER_ERROR, "");
        let sources = vec![vec![first], vec![dead_url()]];
        let ctx = price_ctx(sources.clone());
        assert!(block_on(fiat_snapshot_for_coins(&ctx, &sources, "RIN", "KMD")).is_none());
    }
}
