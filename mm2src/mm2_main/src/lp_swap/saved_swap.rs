use crate::mm2::lp_swap::display_amounts::DisplayDecimals;
use crate::mm2::lp_swap::maker_swap::{MakerSavedSwap, MakerSwap, MakerSwapEvent};
use crate::mm2::lp_swap::recovery_record::{load_attempts, log_info, recorded_transactions};
use crate::mm2::lp_swap::taker_swap::{TakerSavedSwap, TakerSwap, TakerSwapEvent};
use crate::mm2::lp_swap::{MySwapInfo, RecoveredSwap, RecoveredSwapAction, RecoveryStages, RECOVER_FUNDS_TOTAL_BOUND};
use async_trait::async_trait;
use coins::swap_evidence::strip_node_names;
use coins::{lp_coinfind, MmCoinEnum};
use common::log::id_for_log;
use common::mm_number::BigDecimal;
use derive_more::Display;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use std::sync::Arc;
use uuid::Uuid;

/// CRD ch.51, status note of 2026-12-22 after R117: for a coin whose transactions expire, the recorded refunds of the
/// node's own payment on `own_coin` hold a new refund back, whatever the option `use_recorded_tx`. For any other coin
/// the record is not read. A record that cannot be read does not stop the refund.
pub(super) async fn hold_back_for_earlier_refunds(
    ctx: &MmArc,
    uuid: &Uuid,
    own_coin: &MmCoinEnum,
    stages: &RecoveryStages,
) {
    if own_coin.claim_expiry_bound_secs().is_none() {
        return;
    }
    match load_attempts(ctx, uuid).await {
        Ok(attempts) => {
            let refunds = recorded_transactions(&attempts)
                .into_iter()
                .filter(|recorded| {
                    recorded.action == RecoveredSwapAction::RefundedMyPayment && recorded.coin == own_coin.ticker()
                })
                .collect();
            stages.hold_back_for_recorded_refunds(refunds);
        },
        Err(e) => log_info(format!(
            "Swap {}: the earlier refunds of the record could not be read, the recovery goes on: {}",
            id_for_log(uuid),
            e
        )),
    }
}

/// Reads a record member that is kept exactly as read (CRD ch.51 §51.10A item 3.3): a present member is `Some`, its
/// value `null` included, and a member the record does not hold is `None` through `#[serde(default)]`. The member is
/// written back only when it is `Some`, so absent stays absent, `null` stays `null` and a text keeps its form.
pub(crate) fn kept_as_read<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    <serde_json::Value as serde::Deserialize>::deserialize(deserializer).map(Some)
}

pub type SavedSwapResult<T> = Result<T, MmError<SavedSwapError>>;

#[derive(Debug, Display, Deserialize, Serialize)]
pub enum SavedSwapError {
    #[display(fmt = "Error saving the a swap: {}", _0)]
    ErrorSaving(String),
    #[display(fmt = "Error loading a swap: {}", _0)]
    ErrorLoading(String),
    #[display(fmt = "Error deserializing a swap: {}", _0)]
    ErrorDeserializing(String),
    #[display(fmt = "Error serializing a swap: {}", _0)]
    ErrorSerializing(String),
    #[allow(dead_code)]
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SavedSwap {
    Maker(MakerSavedSwap),
    Taker(TakerSavedSwap),
}

impl From<MakerSavedSwap> for SavedSwap {
    fn from(maker: MakerSavedSwap) -> Self { SavedSwap::Maker(maker) }
}

impl From<TakerSavedSwap> for SavedSwap {
    fn from(taker: TakerSavedSwap) -> Self { SavedSwap::Taker(taker) }
}

impl SavedSwap {
    pub fn is_finished_and_success(&self) -> bool {
        match self {
            SavedSwap::Maker(swap) => swap.is_success().unwrap_or(false),
            SavedSwap::Taker(swap) => swap.is_success().unwrap_or(false),
        }
    }

    pub fn is_finished(&self) -> bool {
        match self {
            SavedSwap::Maker(swap) => swap.is_finished(),
            SavedSwap::Taker(swap) => swap.is_finished(),
        }
    }

    /// Sets both fiat price members (CRD ch.51 §51.10A item 3.3, R50A items 2 and 4): the decimal strings of `prices`
    /// (maker coin, taker coin), or `null` each when no price is known. Both members are set, never left out.
    pub(crate) fn set_usd_prices(&mut self, prices: Option<(String, String)>) {
        let (maker_price, taker_price) = match prices {
            Some((maker_price, taker_price)) => (
                serde_json::Value::String(maker_price),
                serde_json::Value::String(taker_price),
            ),
            None => (serde_json::Value::Null, serde_json::Value::Null),
        };
        let (maker_member, taker_member) = match self {
            SavedSwap::Maker(swap) => (&mut swap.maker_coin_usd_price, &mut swap.taker_coin_usd_price),
            SavedSwap::Taker(swap) => (&mut swap.maker_coin_usd_price, &mut swap.taker_coin_usd_price),
        };
        *maker_member = Some(maker_price);
        *taker_member = Some(taker_price);
    }

    /// The two fiat price members as read (maker coin, taker coin): `None` for an absent member.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn usd_prices(&self) -> (Option<&serde_json::Value>, Option<&serde_json::Value>) {
        match self {
            SavedSwap::Maker(swap) => (swap.maker_coin_usd_price.as_ref(), swap.taker_coin_usd_price.as_ref()),
            SavedSwap::Taker(swap) => (swap.maker_coin_usd_price.as_ref(), swap.taker_coin_usd_price.as_ref()),
        }
    }

    /// Sets each absent fiat price member to `null`, so that both keys are present (CRD ch.51 R50C item 1.1); a
    /// member that is present keeps its value.
    pub(crate) fn fill_absent_usd_prices(&mut self) {
        let (maker_member, taker_member) = match self {
            SavedSwap::Maker(swap) => (&mut swap.maker_coin_usd_price, &mut swap.taker_coin_usd_price),
            SavedSwap::Taker(swap) => (&mut swap.maker_coin_usd_price, &mut swap.taker_coin_usd_price),
        };
        maker_member.get_or_insert(serde_json::Value::Null);
        taker_member.get_or_insert(serde_json::Value::Null);
    }

    pub fn uuid(&self) -> &Uuid {
        match self {
            SavedSwap::Maker(swap) => &swap.uuid,
            SavedSwap::Taker(swap) => &swap.uuid,
        }
    }

    pub fn maker_coin_ticker(&self) -> Result<String, String> {
        match self {
            SavedSwap::Maker(swap) => swap.maker_coin(),
            SavedSwap::Taker(swap) => swap.maker_coin(),
        }
    }

    pub fn taker_coin_ticker(&self) -> Result<String, String> {
        match self {
            SavedSwap::Maker(swap) => swap.taker_coin(),
            SavedSwap::Taker(swap) => swap.taker_coin(),
        }
    }

    pub fn get_my_info(&self) -> Option<MySwapInfo> {
        match self {
            SavedSwap::Maker(swap) => swap.get_my_info(),
            SavedSwap::Taker(swap) => swap.get_my_info(),
        }
    }

    pub async fn recover_funds(self, ctx: MmArc) -> Result<RecoveredSwap, String> {
        self.recover_funds_traced(ctx, Arc::new(RecoveryStages::default()))
            .await
    }

    /// [`SavedSwap::recover_funds`] with the stage tracker given, which holds afterwards what the recovery record
    /// needs (CRD ch.51 R101). Nothing here writes the saved swap (R76, R102 item 1).
    pub(crate) async fn recover_funds_traced(
        self,
        ctx: MmArc,
        stages: Arc<RecoveryStages>,
    ) -> Result<RecoveredSwap, String> {
        let maker_ticker = try_s!(self.maker_coin_ticker());
        let maker_coin = match lp_coinfind(&ctx, &maker_ticker).await {
            Ok(Some(c)) => c,
            Ok(None) => return ERR!("Coin {} is not activated", maker_ticker),
            Err(e) => return ERR!("Error {} on {} coin find attempt", e, maker_ticker),
        };

        let taker_ticker = try_s!(self.taker_coin_ticker());
        let taker_coin = match lp_coinfind(&ctx, &taker_ticker).await {
            Ok(Some(c)) => c,
            Ok(None) => return ERR!("Coin {} is not activated", taker_ticker),
            Err(e) => return ERR!("Error {} on {} coin find attempt", e, taker_ticker),
        };
        // CRD ch.51 R117 item 2: a record that cannot be read, or a recorded transaction on a coin that is not
        // covered, refuses the repeated recovery before its first stage.
        if let Some(refusal) = stages.use_recorded_tx_refusal(&[&maker_coin, &taker_coin]) {
            return ERR!("{}", refusal);
        }
        let own_coin = match &self {
            SavedSwap::Maker(_) => &maker_coin,
            SavedSwap::Taker(_) => &taker_coin,
        };
        hold_back_for_earlier_refunds(&ctx, self.uuid(), own_coin, &stages).await;
        match self {
            SavedSwap::Maker(saved) => {
                let (maker_swap, _) = try_s!(MakerSwap::load_from_saved(ctx, maker_coin, taker_coin, saved));
                Ok(try_s!(
                    maker_swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages).await
                ))
            },
            SavedSwap::Taker(saved) => {
                let (taker_swap, _) = try_s!(TakerSwap::load_from_saved(ctx, maker_coin, taker_coin, saved));
                Ok(try_s!(
                    taker_swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages).await
                ))
            },
        }
    }

    pub fn is_recoverable(&self) -> bool {
        match self {
            SavedSwap::Maker(saved) => saved.is_recoverable(),
            SavedSwap::Taker(saved) => saved.is_recoverable(),
        }
    }

    /// Loads the node's own record of the swap and redacts the loaded copy with [`SavedSwap::hide_secrets`] before
    /// it is returned. The stored record is not changed. The set of redacted fields is that of CRD ch.51 R50A
    /// item 3.
    ///
    /// Every RPC answer that returns a legacy swap record loads it through this function (CRD ch.51 §51.6I (status
    /// note of 2026-12-07)): `my_swap_status`, `my_recent_swaps` and `active_swaps` with `include_status`, in the
    /// legacy form and in the versioned form. The terminal report loads its copy here too and then also strips the
    /// node names.
    ///
    /// The result and the errors are those of [`SavedSwapIo::load_my_swap_from_db`]: `Ok(None)` when the node has
    /// no record of the swap.
    pub(super) async fn load_my_swap_secrets_hidden(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<SavedSwap>> {
        let mut loaded = SavedSwap::load_my_swap_from_db(ctx, uuid).await?;
        if let Some(swap) = loaded.as_mut() {
            swap.hide_secrets();
        }
        Ok(loaded)
    }

    /// Cuts the amounts of the record to the decimals of their coins, for the copy that an RPC answer shows (see
    /// [`super::display_amounts`]): the top-level amounts, the amounts and fee descriptors of the start event. The
    /// member `my_info` that the answers derive is computed from the cut copy. Event texts are not changed. The
    /// decimals come from the active coin, then from the coins configuration, then the cap.
    ///
    /// The record is modified in place: callers must pass a copy, never the node's own stored record, and not the
    /// copy that is published to the peers, stored in the statistics or read by the node itself.
    pub(super) async fn round_for_display(&mut self, ctx: &MmArc) {
        let mut tickers: Vec<String> = Vec::new();
        match self {
            SavedSwap::Maker(swap) => {
                tickers.extend(swap.maker_coin.clone());
                tickers.extend(swap.taker_coin.clone());
                if let Some(first) = swap.events.first() {
                    tickers.extend(first.event.display_tickers());
                }
            },
            SavedSwap::Taker(swap) => {
                tickers.extend(swap.maker_coin.clone());
                tickers.extend(swap.taker_coin.clone());
                if let Some(first) = swap.events.first() {
                    tickers.extend(first.event.display_tickers());
                }
            },
        }
        let decimals = DisplayDecimals::resolve(ctx, tickers.iter().map(String::as_str)).await;
        let top = |coin: &Option<String>, amount: &mut Option<BigDecimal>| {
            if let Some(a) = amount.as_mut() {
                *a = decimals.truncated(coin.as_deref().unwrap_or(""), a);
            }
        };
        match self {
            SavedSwap::Maker(swap) => {
                top(&swap.maker_coin, &mut swap.maker_amount);
                top(&swap.taker_coin, &mut swap.taker_amount);
                if let Some(first) = swap.events.first_mut() {
                    first.event.round_for_display(&decimals);
                }
            },
            SavedSwap::Taker(swap) => {
                top(&swap.maker_coin, &mut swap.maker_amount);
                top(&swap.taker_coin, &mut swap.taker_amount);
                if let Some(first) = swap.events.first_mut() {
                    first.event.round_for_display(&decimals);
                }
            },
        }
    }

    /// Redacts the record for its two uses: the terminal swap-status report (CRD ch.51 R48, R50, R50A item 3) and
    /// the RPC answers that return a legacy swap record (CRD ch.51 §51.6I (status note of 2026-12-07); see
    /// [`SavedSwap::load_my_swap_secrets_hidden`]).
    ///
    /// Exactly the fields of the start event named below are altered; no other event and no other
    /// start-event field is touched:
    /// - maker record: the secret and the taker's public key are zeroed;
    /// - taker record: the maker's public key is zeroed;
    /// - both: when the swap signed its peer-to-peer traffic with a per-swap ephemeral key (the node's own coin
    ///   is a privacy coin), the node's own persistent public key is zeroed, and in every case the ephemeral key
    ///   and the two per-swap HTLC private keys are emptied.
    ///
    /// The fields are named in one place per role, `MakerSwapData::hide_secrets` and
    /// `TakerSwapData::hide_secrets`, which the swap-status stream applies as well to the copy of a start event
    /// that it sends.
    ///
    /// One more member is altered, in every event of the record that carries a swap error (CRD ch.51, the status
    /// notes of 2026-12-14 after R50A, item 3, and in §51.6I, item 1): the member `failed_tx` keeps the id and holds
    /// no bytes. The node sets the member in the three send-failure events of the role only; a record that was
    /// imported can hold the key in another failure event, and the copy holds no bytes there either. The events are
    /// named in one place per role, `MakerSwapEvent::hide_failed_tx_bytes` and
    /// `TakerSwapEvent::hide_failed_tx_bytes`, which the swap-status stream applies as well to the copy of an event
    /// that it sends. Every other member of those events is untouched.
    ///
    /// Outside the events, a taker record loses the signed fee transaction its fee step saved before the broadcast
    /// (CRD ch.51 R27), and a record of either role loses the signed payment its payment step saved before the
    /// broadcast: no RPC answer and no report carries them.
    ///
    /// The record is modified in place: callers must pass a copy, never the node's own stored record.
    pub fn hide_secrets(&mut self) {
        match self {
            SavedSwap::Maker(swap) => {
                swap.signed_payment = None;
                if let Some(ref mut event) = swap.events.first_mut() {
                    if let MakerSwapEvent::Started(ref mut data) = event.event {
                        data.hide_secrets();
                    }
                }
                for saved in swap.events.iter_mut() {
                    saved.event.hide_failed_tx_bytes();
                }
            },
            SavedSwap::Taker(swap) => {
                swap.signed_taker_fee = None;
                swap.signed_payment = None;
                if let Some(ref mut event) = swap.events.first_mut() {
                    if let TakerSwapEvent::Started(ref mut data) = event.event {
                        data.hide_secrets();
                    }
                }
                for saved in swap.events.iter_mut() {
                    saved.event.hide_failed_tx_bytes();
                }
            },
        };
    }

    /// Whether the record is a redacted copy, as [`SavedSwap::hide_secrets`] leaves it and as the RPC answers carry
    /// it (CRD ch.51 §51.6I (status note of 2026-12-07)). `import_swaps` does not store such a record: only a
    /// complete swap record can be imported.
    ///
    /// The rule: the first event is the start event, and the public key of the other side in it (`taker` in a
    /// maker record, `maker` in a taker record) is all-zero. A record that a swap wrote holds there the key that
    /// signed the other side's order-matching message, which is never all-zero, and a record made by
    /// `recreate_swap_data` holds there the persistent public key of the record it was made from. The rule does not
    /// read the maker's secret (a recreated maker record holds an all-zero secret) and not the three optional key
    /// fields (many complete records hold none of them).
    ///
    /// A record without events, or whose first event is not the start event, is not a redacted copy by this rule.
    pub fn is_redacted_copy(&self) -> bool {
        match self {
            SavedSwap::Maker(swap) => match swap.events.first().map(|saved| &saved.event) {
                Some(MakerSwapEvent::Started(data)) => data.is_redacted(),
                _ => false,
            },
            SavedSwap::Taker(swap) => match swap.events.first().map(|saved| &saved.event) {
                Some(TakerSwapEvent::Started(data)) => data.is_redacted(),
                _ => false,
            },
        }
    }

    /// Replaces every node name in the error text of every event of the record (see
    /// [`coins::swap_evidence::strip_node_names`]); the tickers of the swap's two coins are kept. Used on the copy
    /// made for the terminal report only: the callers must pass a copy, never the node's own stored record. The
    /// event walk is `error_text_mut` of the two event enums, which lists every variant, so a new event variant is
    /// covered or does not compile.
    pub fn strip_node_names(&mut self) {
        fn strip_events<'a>(
            texts: impl Iterator<Item = &'a mut String>,
            maker_coin: &Option<String>,
            taker_coin: &Option<String>,
        ) {
            let keep: Vec<&str> = [maker_coin, taker_coin]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            for text in texts {
                *text = strip_node_names(text, &keep);
            }
        }
        match self {
            SavedSwap::Maker(swap) => {
                let (maker_coin, taker_coin) = (swap.maker_coin.clone(), swap.taker_coin.clone());
                strip_events(
                    swap.events.iter_mut().filter_map(|e| e.event.error_text_mut()),
                    &maker_coin,
                    &taker_coin,
                );
            },
            SavedSwap::Taker(swap) => {
                let (maker_coin, taker_coin) = (swap.maker_coin.clone(), swap.taker_coin.clone());
                strip_events(
                    swap.events.iter_mut().filter_map(|e| e.event.error_text_mut()),
                    &maker_coin,
                    &taker_coin,
                );
            },
        }
    }
}

#[async_trait]
pub trait SavedSwapIo {
    async fn load_my_swap_from_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<SavedSwap>>;

    async fn load_all_my_swaps_from_db(ctx: &MmArc) -> SavedSwapResult<Vec<SavedSwap>>;

    #[cfg(not(target_arch = "wasm32"))]
    async fn load_from_maker_stats_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<MakerSavedSwap>>;

    #[cfg(not(target_arch = "wasm32"))]
    async fn load_all_from_maker_stats_db(ctx: &MmArc) -> SavedSwapResult<Vec<MakerSavedSwap>>;

    #[cfg(not(target_arch = "wasm32"))]
    async fn load_from_taker_stats_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<TakerSavedSwap>>;

    #[cfg(not(target_arch = "wasm32"))]
    async fn load_all_from_taker_stats_db(ctx: &MmArc) -> SavedSwapResult<Vec<TakerSavedSwap>>;

    /// Save the serialized `SavedSwap` to the swaps db.
    async fn save_to_db(&self, ctx: &MmArc) -> SavedSwapResult<()>;

    /// Save the inner maker/taker swap to the corresponding stats db.
    #[cfg(not(target_arch = "wasm32"))]
    async fn save_to_stats_db(&self, ctx: &MmArc) -> SavedSwapResult<()>;
}

#[cfg(not(target_arch = "wasm32"))]
mod native_impl {
    use super::*;
    use crate::mm2::lp_swap::maker_swap::{stats_maker_swap_dir, stats_maker_swap_file_path};
    use crate::mm2::lp_swap::taker_swap::{stats_taker_swap_dir, stats_taker_swap_file_path};
    use crate::mm2::lp_swap::{my_swap_file_path, my_swaps_dir};
    use mm2_io::fs::{read_dir_json, read_json, write_json_durable, FsJsonError};

    impl From<FsJsonError> for SavedSwapError {
        fn from(fs: FsJsonError) -> Self {
            match fs {
                FsJsonError::IoReading(reading) => SavedSwapError::ErrorLoading(reading.to_string()),
                FsJsonError::IoWriting(writing) => SavedSwapError::ErrorSaving(writing.to_string()),
                FsJsonError::Serializing(serializing) => SavedSwapError::ErrorSerializing(serializing.to_string()),
                FsJsonError::Deserializing(deserializing) => {
                    SavedSwapError::ErrorDeserializing(deserializing.to_string())
                },
            }
        }
    }

    #[async_trait]
    impl SavedSwapIo for SavedSwap {
        async fn load_my_swap_from_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<SavedSwap>> {
            let path = my_swap_file_path(ctx, &uuid);
            Ok(read_json(&path).await.mm_err(Into::into)?)
        }

        async fn load_all_my_swaps_from_db(ctx: &MmArc) -> SavedSwapResult<Vec<SavedSwap>> {
            let path = my_swaps_dir(ctx);
            Ok(read_dir_json(&path).await.mm_err(Into::into)?)
        }

        async fn load_from_maker_stats_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<MakerSavedSwap>> {
            let path = stats_maker_swap_file_path(ctx, &uuid);
            Ok(read_json(&path).await.mm_err(Into::into)?)
        }

        async fn load_all_from_maker_stats_db(ctx: &MmArc) -> SavedSwapResult<Vec<MakerSavedSwap>> {
            let path = stats_maker_swap_dir(ctx);
            Ok(read_dir_json(&path).await.mm_err(Into::into)?)
        }

        async fn load_from_taker_stats_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<TakerSavedSwap>> {
            let path = stats_taker_swap_file_path(ctx, &uuid);
            Ok(read_json(&path).await.mm_err(Into::into)?)
        }

        async fn load_all_from_taker_stats_db(ctx: &MmArc) -> SavedSwapResult<Vec<TakerSavedSwap>> {
            let path = stats_taker_swap_dir(ctx);
            Ok(read_dir_json(&path).await.mm_err(Into::into)?)
        }

        async fn save_to_db(&self, ctx: &MmArc) -> SavedSwapResult<()> {
            let path = my_swap_file_path(ctx, self.uuid());
            // Replaced atomically and durably: the event log is the only recovery record (ch.51 R3), and each event
            // append replaces the saved record (ch.44 R44.8A.6).
            write_json_durable(self, &path).await.mm_err(Into::into)?;
            Ok(())
        }

        /// Save the inner maker/taker swap to the corresponding stats db.
        async fn save_to_stats_db(&self, ctx: &MmArc) -> SavedSwapResult<()> {
            match self {
                SavedSwap::Maker(maker) => {
                    let path = stats_maker_swap_file_path(ctx, &maker.uuid);
                    write_json_durable(self, &path).await.mm_err(Into::into)?;
                },
                SavedSwap::Taker(taker) => {
                    let path = stats_taker_swap_file_path(ctx, &taker.uuid);
                    write_json_durable(self, &path).await.mm_err(Into::into)?;
                },
            }
            Ok(())
        }
    }
}

/// Each save is one IndexedDB transaction (`replace_item_by_unique_index`, then `wait_for_complete`), which is
/// atomic; its durability is the browser's default.
#[cfg(target_arch = "wasm32")]
mod wasm_impl {
    use super::*;
    use crate::mm2::lp_swap::swap_wasm_db::{DbTransactionError, InitDbError, SavedSwapTable};
    use crate::mm2::lp_swap::SwapsContext;
    use serde_json as json;

    impl From<DbTransactionError> for SavedSwapError {
        fn from(e: DbTransactionError) -> Self {
            let desc = e.to_string();
            match e {
                DbTransactionError::NoSuchTable { .. }
                | DbTransactionError::ErrorCreatingTransaction(_)
                | DbTransactionError::ErrorOpeningTable { .. }
                | DbTransactionError::ErrorSerializingIndex { .. }
                | DbTransactionError::MultipleItemsByUniqueIndex { .. }
                | DbTransactionError::NoSuchIndex { .. }
                | DbTransactionError::InvalidIndex { .. }
                | DbTransactionError::UnexpectedState(_)
                | DbTransactionError::TransactionAborted => SavedSwapError::InternalError(desc),
                DbTransactionError::ErrorDeserializingItem(_) => SavedSwapError::ErrorDeserializing(desc),
                DbTransactionError::ErrorSerializingItem(_) => SavedSwapError::ErrorSerializing(desc),
                DbTransactionError::ErrorGettingItems(_) => SavedSwapError::ErrorLoading(desc),
                DbTransactionError::ErrorUploadingItem(_) | DbTransactionError::ErrorDeletingItems(_) => {
                    SavedSwapError::ErrorSaving(desc)
                },
            }
        }
    }

    impl From<InitDbError> for SavedSwapError {
        fn from(e: InitDbError) -> Self { SavedSwapError::InternalError(e.to_string()) }
    }

    #[async_trait]
    impl SavedSwapIo for SavedSwap {
        async fn load_my_swap_from_db(ctx: &MmArc, uuid: Uuid) -> SavedSwapResult<Option<SavedSwap>> {
            let swaps_ctx = SwapsContext::from_ctx(ctx).map_to_mm(SavedSwapError::InternalError)?;
            let db = swaps_ctx.swap_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<SavedSwapTable>().await.map_mm_err()?;

            let saved_swap_json = match table.get_item_by_unique_index("uuid", uuid).await.map_mm_err()? {
                Some((_item_id, SavedSwapTable { saved_swap, .. })) => saved_swap,
                None => return Ok(None),
            };

            json::from_value(saved_swap_json).map_to_mm(|e| SavedSwapError::ErrorDeserializing(e.to_string()))
        }

        async fn load_all_my_swaps_from_db(ctx: &MmArc) -> SavedSwapResult<Vec<SavedSwap>> {
            let swaps_ctx = SwapsContext::from_ctx(ctx).map_to_mm(SavedSwapError::InternalError)?;
            let db = swaps_ctx.swap_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<SavedSwapTable>().await.map_mm_err()?;

            let swaps = table.get_all_items().await.map_mm_err()?;
            swaps
                .into_iter()
                .map(|(_item_id, SavedSwapTable { saved_swap, .. })| saved_swap)
                .map(json::from_value)
                .map(|res: Result<SavedSwap, _>| res.map_to_mm(|e| SavedSwapError::ErrorDeserializing(e.to_string())))
                .collect()
        }

        async fn save_to_db(&self, ctx: &MmArc) -> SavedSwapResult<()> {
            let saved_swap = json::to_value(self).map_to_mm(|e| SavedSwapError::ErrorSerializing(e.to_string()))?;
            let saved_swap_item = SavedSwapTable {
                uuid: *self.uuid(),
                saved_swap,
            };

            let swaps_ctx = SwapsContext::from_ctx(ctx).map_to_mm(SavedSwapError::InternalError)?;
            let db = swaps_ctx.swap_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<SavedSwapTable>().await.map_mm_err()?;

            table
                .replace_item_by_unique_index("uuid", *self.uuid(), &saved_swap_item)
                .await
                .map_mm_err()?;
            transaction.wait_for_complete().await.map_mm_err()?;
            Ok(())
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod native_tests {
    use super::*;
    use crate::mm2::lp_swap::maker_swap::{stats_maker_swap_dir, MakerSavedEvent};
    use crate::mm2::lp_swap::taker_swap::stats_taker_swap_dir;
    use crate::mm2::lp_swap::{my_swap_file_path, my_swaps_dir};
    use common::block_on;
    use common::mm_number::MmNumber;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use std::path::PathBuf;

    /// Saving a record twice (as the runner does after each appended event) replaces it atomically: both events
    /// load back in order and no temp file is left in the swaps directory (ch.51 R3, ch.44 R44.8A.6).
    #[test]
    fn save_twice_keeps_events_in_order_and_leaves_no_tmp() {
        let dbdir = std::env::temp_dir().join(format!("kdf-saved-swap-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(serde_json::json!({ "dbdir": dbdir.to_str().unwrap() }))
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();

        let mut swap = MakerSavedSwap::new(&MmNumber::from("1"), &MmNumber::from("1"));
        swap.uuid = Uuid::new_v4();
        swap.events.truncate(1);
        let mut saved = SavedSwap::from(swap);
        block_on(saved.save_to_db(&ctx)).unwrap();

        if let SavedSwap::Maker(maker) = &mut saved {
            let timestamp = maker.events[0].timestamp + 1;
            maker.events.push(MakerSavedEvent {
                timestamp,
                event: crate::mm2::lp_swap::maker_swap::MakerSwapEvent::Finished,
            });
        }
        block_on(saved.save_to_db(&ctx)).unwrap();

        let loaded = block_on(SavedSwap::load_my_swap_from_db(&ctx, *saved.uuid()))
            .unwrap()
            .expect("the record exists");
        match loaded {
            SavedSwap::Maker(m) => {
                assert_eq!(m.events.len(), 2);
                assert!(matches!(
                    m.events[0].event,
                    crate::mm2::lp_swap::maker_swap::MakerSwapEvent::Started(_)
                ));
                assert_eq!(
                    m.events[1].event,
                    crate::mm2::lp_swap::maker_swap::MakerSwapEvent::Finished
                );
            },
            SavedSwap::Taker(_) => panic!("a maker record was saved"),
        }

        let names: Vec<_> = std::fs::read_dir(my_swaps_dir(&ctx))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![my_swap_file_path(&ctx, saved.uuid())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()]);
        let _ = std::fs::remove_dir_all(&dbdir);
    }

    fn ctx_with_dirs() -> (MmArc, PathBuf) {
        let dbdir = std::env::temp_dir().join(format!("kdf-saved-swap-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(serde_json::json!({ "dbdir": dbdir.to_str().unwrap() }))
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        std::fs::create_dir_all(stats_maker_swap_dir(&ctx)).unwrap();
        std::fs::create_dir_all(stats_taker_swap_dir(&ctx)).unwrap();
        (ctx, dbdir)
    }

    fn maker_record(events: usize) -> SavedSwap {
        let mut swap = MakerSavedSwap::new(&MmNumber::from("1"), &MmNumber::from("1"));
        swap.uuid = Uuid::new_v4();
        swap.events.truncate(events);
        SavedSwap::from(swap)
    }

    fn maker_events(saved: SavedSwap) -> usize {
        match saved {
            SavedSwap::Maker(m) => m.events.len(),
            SavedSwap::Taker(_) => panic!("a maker record was saved"),
        }
    }

    /// T44.9A.4: a save interrupted after the temp file is written and before the rename leaves the previous
    /// complete record in `<uuid>.json`; the leftovers are not read and the next save succeeds.
    #[test]
    fn t44_9a_4_interrupted_save_leaves_previous_record_and_next_save_succeeds() {
        let (ctx, dbdir) = ctx_with_dirs();
        let mut saved = maker_record(1);
        let uuid = *saved.uuid();
        block_on(saved.save_to_db(&ctx)).unwrap();

        // Leftovers of interrupted writes: the plain `<uuid>.json.tmp` and the unique name of this node's saves.
        // One holds a different, complete record and one holds a truncated one; neither may be read.
        let dir = my_swaps_dir(&ctx);
        let other = serde_json::to_vec(&maker_record(2)).unwrap();
        let leftover_plain = dir.join(format!("{}.json.tmp", uuid));
        let leftover_unique = dir.join(format!("{}.json.4242.7.tmp", uuid));
        std::fs::write(&leftover_plain, &other).unwrap();
        std::fs::write(&leftover_unique, &other[..other.len() / 2]).unwrap();

        let loaded = block_on(SavedSwap::load_my_swap_from_db(&ctx, uuid)).unwrap().unwrap();
        assert_eq!(maker_events(loaded), 1, "the previous complete record is read");
        let all = block_on(SavedSwap::load_all_my_swaps_from_db(&ctx)).unwrap();
        assert_eq!(all.len(), 1, "the leftovers are not records");

        if let SavedSwap::Maker(maker) = &mut saved {
            let timestamp = maker.events[0].timestamp + 1;
            maker.events.push(MakerSavedEvent {
                timestamp,
                event: crate::mm2::lp_swap::maker_swap::MakerSwapEvent::Finished,
            });
        }
        block_on(saved.save_to_db(&ctx)).unwrap();
        let loaded = block_on(SavedSwap::load_my_swap_from_db(&ctx, uuid)).unwrap().unwrap();
        assert_eq!(maker_events(loaded), 2, "the next save succeeded");
        assert_eq!(
            std::fs::read(&leftover_plain).unwrap(),
            other,
            "a leftover is not overwritten"
        );
        assert!(leftover_unique.exists());
        let _ = std::fs::remove_dir_all(&dbdir);
    }

    /// T44.9A.3: the migration steps of R44.8.1 that read the saved-swap directories (the `my_swaps` fill, the
    /// finished mark and the `stats_swaps` fill) read only the `*.json` records. `.tmp` and `.lock` files in
    /// `SWAPS/MY/` and in both statistics directories give the same statements as a directory without them.
    #[test]
    fn t44_9a_3_migration_steps_ignore_tmp_and_lock_files() {
        use crate::mm2::database::my_swaps::{fill_my_swaps_from_json_statements,
                                             mark_finished_swaps_from_json_statements};
        use crate::mm2::database::stats_swaps::create_and_fill_stats_swaps_from_json_statements;

        let (ctx, dbdir) = ctx_with_dirs();
        let saved = maker_record(2); // started and finished
        let uuid = saved.uuid().to_string();
        block_on(saved.save_to_db(&ctx)).unwrap();
        block_on(saved.save_to_stats_db(&ctx)).unwrap();

        let run_steps = || {
            (
                block_on(fill_my_swaps_from_json_statements(&ctx)),
                block_on(mark_finished_swaps_from_json_statements(&ctx)),
                block_on(create_and_fill_stats_swaps_from_json_statements(&ctx)),
            )
        };
        let baseline = run_steps();
        assert_eq!(baseline.0.len(), 1);
        assert_eq!(baseline.1.len(), 1);
        assert!(baseline.2.len() >= 2, "the create statement and one stats record");
        for statements in [&baseline.0, &baseline.1, &baseline.2] {
            assert!(statements.iter().any(|(_, params)| params.contains(&uuid)) || statements.is_empty());
        }
        assert!(baseline.0[0].1.contains(&uuid));

        // Another complete finished record under names the steps must not read.
        let other = maker_record(2);
        let other_uuid = other.uuid().to_string();
        let other_json = serde_json::to_vec(&other).unwrap();
        for dir in [
            my_swaps_dir(&ctx),
            stats_maker_swap_dir(&ctx),
            stats_taker_swap_dir(&ctx),
        ] {
            std::fs::write(dir.join(format!("{}.json.tmp", other_uuid)), &other_json).unwrap();
            std::fs::write(dir.join(format!("{}.json.4242.7.tmp", other_uuid)), &other_json).unwrap();
            std::fs::write(dir.join(format!("{}.lock", other_uuid)), "1700000000").unwrap();
        }

        let with_extra_files = run_steps();
        assert_eq!(with_extra_files, baseline);
        for statements in [&with_extra_files.0, &with_extra_files.1, &with_extra_files.2] {
            assert!(statements.iter().all(|(_, params)| !params.contains(&other_uuid)));
        }
        let _ = std::fs::remove_dir_all(&dbdir);
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod tests {
    use super::*;
    use crate::mm2::lp_swap::swap_wasm_db::{ItemId, SavedSwapTable};
    use crate::mm2::lp_swap::SwapsContext;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use serde_json as json;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    async fn get_all_items(ctx: &MmArc) -> Vec<(ItemId, SavedSwapTable)> {
        let swaps_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        let db = swaps_ctx.swap_db().await.expect("Error getting SwapDb");
        let transaction = db.transaction().await.expect("Error creating transaction");
        let table = transaction
            .table::<SavedSwapTable>()
            .await
            .expect("Error opening table");
        table.get_all_items().await.expect("Error getting items")
    }

    #[wasm_bindgen_test]
    async fn test_saved_swap_table() {
        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();

        let saved_swap_str = r#"{"type":"Maker","error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"e1c9bd12a83f810813dc078ac398069b63d56bf1e94657def995c43cd1975302","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"MakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563763243350}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let mut saved_swap: SavedSwap = json::from_str(saved_swap_str).unwrap();
        let first_saved_item = SavedSwapTable {
            uuid: *saved_swap.uuid(),
            saved_swap: json::to_value(&saved_swap).unwrap(),
        };

        saved_swap.save_to_db(&ctx).await.expect("!save_to_db");

        let first_item_id = {
            let items = get_all_items(&ctx).await;
            assert_eq!(items.len(), 1);
            let (first_item_id, item) = items.into_iter().next().unwrap();
            assert_eq!(item, first_saved_item);
            first_item_id
        };

        saved_swap.hide_secrets();

        let second_saved_item = SavedSwapTable {
            uuid: *saved_swap.uuid(),
            saved_swap: json::to_value(&saved_swap).unwrap(),
        };
        assert_ne!(first_saved_item, second_saved_item);

        saved_swap.save_to_db(&ctx).await.expect("!save_to_db");

        {
            let items = get_all_items(&ctx).await;
            assert_eq!(items.len(), 1);
            let (second_item_id, item) = items.into_iter().next().unwrap();
            assert_eq!(first_item_id, second_item_id);
            assert_eq!(item, second_saved_item);
        }

        let actual_saved_swap = SavedSwap::load_my_swap_from_db(&ctx, *saved_swap.uuid())
            .await
            .expect("!load_from_db")
            .expect("Swap not found");
        let actual_saved_item = SavedSwapTable {
            uuid: *actual_saved_swap.uuid(),
            saved_swap: json::to_value(actual_saved_swap).unwrap(),
        };
        assert_eq!(actual_saved_item, second_saved_item);
    }
}
