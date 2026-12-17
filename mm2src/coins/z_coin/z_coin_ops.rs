#[cfg(not(target_arch = "wasm32"))]
use super::z_tx_addresses::AddressSide;
#[cfg(not(target_arch = "wasm32"))]
use super::z_tx_assembler::TxAssembler;
use super::*;
#[cfg(not(target_arch = "wasm32"))]
use crate::saved_fee::{broadcast_then_look, SaveSignedFee};
use crate::utxo::TxFee;

/// The fixed fee, in base units, of a transaction of a ZCoin whose entry sets no `txfee`: Pirate's standard
/// 10,000 (CRD ch.39 R39.6.5f for the Ironwood fee; ch.08 for trade fees).
pub(crate) const ZCOIN_DEFAULT_TX_FEE_SAT: u64 = 10_000;

/// How long a send waits for an in-flight shielded spend to be scanned before it
/// gives up (R39.8.0at requires the wait to be bounded and to end in a typed
/// failure). One pass costs at most a block plus a shielded-sync poll period, so
/// this allows several attempts without outliving the swap timeouts above it.
#[cfg(not(target_arch = "wasm32"))]
const IN_FLIGHT_SPEND_WAIT_SECS: u64 = 600;

/// Gap between re-selection attempts while waiting.
#[cfg(not(target_arch = "wasm32"))]
const IN_FLIGHT_SPEND_RETRY_SECS: f64 = 15.;

/// How long `send_outputs` waits for its own broadcast to reach one confirmation, in seconds.
#[cfg(not(target_arch = "wasm32"))]
const CONFIRMATION_WAIT_SECS: u64 = 4000;

/// Gap between confirmation checks while waiting, in seconds.
#[cfg(not(target_arch = "wasm32"))]
const CONFIRMATION_CHECK_SECS: u64 = 10;

/// Pause before a Light-mode build that was refused the shielded wallet database is repeated (CRD ch.39
/// R39.8.0ay item 4).
#[cfg(not(target_arch = "wasm32"))]
const WALLET_DB_BUSY_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// How long, from its first refusal, such a build is repeated before it fails (R39.8.0ay item 4).
#[cfg(not(target_arch = "wasm32"))]
const WALLET_DB_BUSY_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// The production pacing of `send_outputs`, which is what [`ZCoinBuilder`] installs: an in-flight
/// wait budget of 600 s retried every 15 s, and the confirmation wait unchanged. A build waits 15 s
/// for a held wallet database and is repeated every 2 s for 120 s (R39.8.0ay).
#[cfg(not(target_arch = "wasm32"))]
impl Default for SendPacing {
    fn default() -> Self {
        SendPacing {
            in_flight_wait_secs: IN_FLIGHT_SPEND_WAIT_SECS,
            in_flight_retry_secs: IN_FLIGHT_SPEND_RETRY_SECS,
            confirmation_wait_secs: CONFIRMATION_WAIT_SECS,
            confirmation_check_secs: CONFIRMATION_CHECK_SECS,
            wallet_db_busy_wait: z_coin_wallet_db::WALLET_DB_BUSY_WAIT,
            wallet_db_busy_retry: WALLET_DB_BUSY_RETRY,
            wallet_db_busy_budget: WALLET_DB_BUSY_BUDGET,
        }
    }
}

/// How many times the fixed fee the minimum trading volume of a ZCoin is: a payment at the floor leaves
/// ten times the HTLC spend fee. With the default fee that is 100,000 base units, 0.001 ARRR.
pub(crate) const ZCOIN_MIN_VOL_FEE_MULTIPLE: u64 = 10;

/// The minimum trading volume of a ZCoin in base units: `max(10 * dust, ZCOIN_MIN_VOL_FEE_MULTIPLE * fee)`,
/// where `fee` is the coin's fixed fee per transaction, so a configured `txfee` scales it.
pub(crate) fn zcoin_min_trading_vol_sat(dust_amount: u64, tx_fee: &TxFee) -> u64 {
    let shared = utxo_common::utxo_min_trading_vol_sat(dust_amount, tx_fee);
    match tx_fee {
        TxFee::FixedPerKb(fee) | TxFee::FixedPerStartedKb(fee) => {
            shared.max(fee.saturating_mul(ZCOIN_MIN_VOL_FEE_MULTIPLE))
        },
        // Refused at activation; the shared figure stands for a coin built outside the activation.
        TxFee::Dynamic(_) | TxFee::Zip317 { .. } => shared,
    }
}

/// [`zcoin_min_trading_vol_sat`] in coin units.
pub(crate) fn zcoin_min_trading_vol(coin: &UtxoCoinFields) -> MmNumber {
    big_decimal_from_sat_unsigned(zcoin_min_trading_vol_sat(coin.dust_amount, &coin.tx_fee), coin.decimals).into()
}

impl ZCoin {
    #[inline(always)]
    #[cfg(not(target_arch = "wasm32"))]
    pub fn z_rpc(&self) -> &(dyn ZRpcOps + Send + Sync) { self.utxo_arc.rpc_client.as_ref() }

    #[inline(always)]
    pub fn rpc_client(&self) -> &UtxoRpcClientEnum { &self.utxo_arc.rpc_client }

    /// How this coin reaches the chain. Decided at construction and carried on the coin; every
    /// mode-dependent branch reads it (R39.11.4g).
    #[inline(always)]
    pub fn mode(&self) -> ZcoinMode { self.z_fields.mode }

    #[inline(always)]
    pub fn is_light(&self) -> bool { self.z_fields.mode.is_light() }

    /// The lightwalletd client of a Light-mode coin.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn lightwalletd(&self) -> Option<&LightwalletdClient> {
        match self.rpc_client() {
            UtxoRpcClientEnum::LightWalletD(client) => Some(client),
            _ => None,
        }
    }

    /// The lightwalletd endpoints admission lets this coin use right now (R39.11.7a). Fails with a
    /// typed error that tells "every endpoint unreachable" from "every reachable endpoint excluded"
    /// (R39.11.6).
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn admitted_lightwalletd_servers(&self) -> Result<Vec<String>, LightwalletdError> {
        let client = self.lightwalletd().ok_or(LightwalletdError::Unsupported {
            op: "admission",
            reason: "the coin is not in Light mode",
        })?;
        client.backend().admitted_ordered().await
    }

    /// [`Self::admitted_lightwalletd_servers`] for the activation of the coin: while no endpoint answers at all, the
    /// admission is evaluated again for a short bounded time (status note of 2026-12-15 after R39.11.31, item (e)).
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn admitted_lightwalletd_servers_at_activation(&self) -> Result<Vec<String>, LightwalletdError> {
        let client = self.lightwalletd().ok_or(LightwalletdError::Unsupported {
            op: "admission",
            reason: "the coin is not in Light mode",
        })?;
        client.backend().admitted_at_activation().await
    }

    /// The endpoints excluded by the latest admission decision, each with its reason (R39.11.7a(f)).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn excluded_lightwalletd_endpoints(&self) -> Vec<(String, String)> {
        self.lightwalletd()
            .map(|client| client.backend().excluded_endpoints())
            .unwrap_or_default()
    }

    /// The raw bytes and mined height of a transaction by id (display order), from whichever backend
    /// serves the coin. A Light coin takes both from `GetTransaction`; nothing is decoded server-side.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn raw_transaction_with_height(
        &self,
        txid_display: &H256Json,
    ) -> Result<(Vec<u8>, Option<u64>), String> {
        match self.rpc_client() {
            UtxoRpcClientEnum::LightWalletD(client) => client
                .raw_transaction(txid_display)
                .await
                .map(|raw| (raw.data, raw.height))
                .map_err(|e| e.to_string()),
            other => other
                .get_verbose_transaction(txid_display)
                .compat()
                .await
                .map(|tx| (tx.hex.0, tx.height))
                .map_err(|e| e.to_string()),
        }
    }

    /// The one height every shielded construction path hands its transaction builder
    /// (R39.11.9, R39.11.11).
    ///
    /// Light mode: the admitted lightwalletd endpoints' tip plus one, refused when it cannot be
    /// corroborated and never replaced by the wallet database's own target height, a last known tip
    /// or the scanned height. Native mode: the full node's block count, as before.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn builder_target_height(&self) -> Result<u32, MmError<BuilderHeightError>> {
        match self.rpc_client() {
            UtxoRpcClientEnum::LightWalletD(client) => {
                let tip = client
                    .backend()
                    .fresh_tip()
                    .await
                    .map_err(|e| MmError::new(BuilderHeightError::from(e)))?;
                let scanned = self.z_fields.wallet_db_scanned_through.load(AtomicOrdering::Relaxed);
                let target = z_lightwalletd::builder_target_height(tip, scanned)
                    .map_err(|e| MmError::new(BuilderHeightError::from(e)))?;
                // The version the builder will pick follows from the height it is given, so the
                // activation height must be known before it is handed one (R39.6.4e).
                self.ensure_ironwood_activation(client.backend()).await?;
                Ok(target)
            },
            other => other
                .get_block_count()
                .compat()
                .await
                .map(|height| height as u32)
                .map_err(|e| MmError::new(BuilderHeightError::TipUnavailable(e.to_string()))),
        }
    }

    /// Makes sure the builder will see the coin's Ironwood activation height if it has one.
    ///
    /// Nothing is done when a height is already configured or discovered. Otherwise the server's
    /// branch and the activation timestamp are read ([`z_ironwood::discover`]); a height found is
    /// recorded in the coin's shared consensus parameters, and "not activated" records nothing, so
    /// the coin keeps building pre-Ironwood transactions and asks again next time. If the answer
    /// cannot be established the build is refused: the wrong transaction version is rejected by the
    /// network, which reports it as an opaque failure after the fact.
    #[cfg(not(target_arch = "wasm32"))]
    async fn ensure_ironwood_activation(
        &self,
        backend: &z_lightwalletd::LightwalletdBackend,
    ) -> Result<(), MmError<BuilderHeightError>> {
        use super::z_ironwood::{discover, IronwoodStatus};
        use zcash_protocol::consensus::{NetworkUpgrade, Parameters};

        let params = &self.z_fields.consensus_params;
        if params.activation_height(NetworkUpgrade::Nu6_3).is_some() {
            return Ok(());
        }
        let activation_time = super::configured_or_builtin_ironwood_time(params, self.ticker());
        match discover(backend, activation_time).await {
            Ok(IronwoodStatus::ActiveFrom(height)) => {
                common::log::info!("{}: Ironwood is active from height {}", self.ticker(), height);
                params.record_discovered_ironwood_height(height);
                Ok(())
            },
            Ok(IronwoodStatus::NotActivated) => Ok(()),
            Err(e) => MmError::err(BuilderHeightError::IronwoodActivation(e.to_string())),
        }
    }

    #[inline(always)]
    pub fn is_sapling_state_synced(&self) -> bool { self.z_fields.sapling_state_synced.load(AtomicOrdering::Relaxed) }

    /// The Sapling network-upgrade activation height for this coin, sourced from
    /// the coin config's `protocol_data.consensus_params` (R39.6.4). This is the
    /// hard floor below which no shielded output can exist and thus the lower
    /// bound for any shielded sync start point (R39.8.0g).
    #[inline(always)]
    pub fn sapling_activation_height(&self) -> u64 {
        u64::from(self.z_fields.consensus_params.sapling_activation_height)
    }

    #[inline(always)]
    pub fn my_z_address_encoded(&self) -> String { self.z_fields.my_z_addr_encoded.clone() }

    #[inline(always)]
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn shielded_history(&self) -> &ZCoinShieldedHistory { &self.z_fields.shielded_history }

    /// Records why the commitment-tree sync loop could not read from its backend.
    pub(crate) fn set_sapling_loop_error(&self, message: String) {
        if let Ok(mut slot) = self.z_fields.sapling_loop_error.lock() {
            *slot = Some(message);
        }
    }

    pub(crate) fn clear_sapling_loop_error(&self) {
        if let Ok(mut slot) = self.z_fields.sapling_loop_error.lock() {
            *slot = None;
        }
    }

    /// The current failure of the commitment-tree sync loop, if its backend is failing right now.
    pub fn sapling_loop_error(&self) -> Option<String> {
        self.z_fields
            .sapling_loop_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// Whether the commitment-tree sync loop has ended (finished, bailed out or panicked). When it
    /// has ended without `is_sapling_state_synced` ever becoming true, the sync died.
    pub fn sapling_loop_stopped(&self) -> bool { self.z_fields.sapling_loop_stopped.load(AtomicOrdering::SeqCst) }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn shielded_wallet_db_scan_complete(&self) -> bool {
        self.z_fields.wallet_db_scan_complete.load(AtomicOrdering::Relaxed)
    }

    /// Fetches the compact blocks up to `target_height` from the admitted lightwalletd endpoints.
    ///
    /// `unfinished_swaps` is the number of saved, unfinished swaps that have this coin on either side
    /// ([`crate::z_coin::unfinished_swaps_with_coin`]); while it is not zero, an explicit start that
    /// would reset the scanned wallet is not applied and the fetch goes on from the local state (CRD
    /// ch.39 R39.8.0be). A caller with no explicit start, or with `skip_sync_params`, passes `0`.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn fetch_lightwalletd_compact_blocks_to_height(
        &self,
        target_height: u64,
        requested_start_height: Option<u64>,
        skip_sync_params: bool,
        unfinished_swaps: usize,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<u64, ShieldedFetchError> {
        // Only admitted endpoints: an off-branch endpoint above the wallet's anchor would otherwise
        // make the wallet rewind and follow that endpoint's chain (R39.11.7a).
        let admitted = self
            .admitted_lightwalletd_servers()
            .await
            .map_err(|e| ShieldedFetchError::BeforeSync(e.to_string()))?;
        let servers = admitted.as_slice();
        let backend = self
            .lightwalletd()
            .ok_or_else(|| ShieldedFetchError::BeforeSync("the coin is not in Light mode".to_owned()))?
            .backend();
        self.z_fields
            .shielded_history
            .fetch_compact_blocks_from_lightwalletd(
                self.ticker(),
                &self.z_fields.consensus_params,
                servers,
                backend.as_ref(),
                target_height,
                requested_start_height,
                skip_sync_params,
                unfinished_swaps,
                progress,
            )
            .await
    }

    /// Whether this activation kept the wallet's start instead of applying a changed one, because
    /// swaps of the coin are unfinished (CRD ch.39 R39.8.0be). The start kept is
    /// [`Self::shielded_wallet_sync_start_height`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn shielded_start_change_deferred(&self) -> bool { self.z_fields.shielded_history.start_change_deferred() }

    /// WASM has no wallet database to reset, so it never defers a start (CRD ch.39 R39.8.0be).
    #[cfg(target_arch = "wasm32")]
    pub fn shielded_start_change_deferred(&self) -> bool { false }

    /// The height the shielded scan is anchored at (R39.8.0h), used to report
    /// `first_sync_block` unconditionally even when the caller supplied no
    /// explicit sync start. `None` when the wallet DB has no stored blocks.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn shielded_wallet_sync_start_height(&self) -> Option<u64> {
        self.z_fields.shielded_history.wallet_sync_start_height().ok().flatten()
    }

    /// WASM has no wallet database. Its commitment-tree sync starts right after the coin
    /// config's checkpoint block, or at Sapling activation when the config has none, so the
    /// anchor is the checkpoint height (CRD ch.39 R39.10.9, `first_sync_block`).
    #[cfg(target_arch = "wasm32")]
    pub fn shielded_wallet_sync_start_height(&self) -> Option<u64> {
        self.z_fields
            .check_point_block
            .as_ref()
            .map(|check_point| u64::from(check_point.height))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn scan_shielded_wallet_db_to_height<F: FnMut(u64, u64)>(
        &self,
        target_height: u64,
        progress: F,
    ) -> Result<u64, String> {
        let history = self.z_fields.shielded_history.clone();
        let consensus_params = self.z_fields.consensus_params.clone();
        let blocks_per_iteration = self.z_fields.blocks_per_iteration.max(1);
        let inter_iteration_interval_ms = self.z_fields.inter_iteration_interval_ms;
        let scan_result = tokio::task::block_in_place(move || {
            history.scan_cached_blocks_to_height(
                consensus_params,
                target_height,
                blocks_per_iteration,
                inter_iteration_interval_ms,
                progress,
            )
        });

        match scan_result {
            Ok(scanned_height) => {
                self.z_fields
                    .wallet_db_scanned_through
                    .store(scanned_height, AtomicOrdering::Relaxed);
                self.z_fields
                    .wallet_db_scan_complete
                    .store(true, AtomicOrdering::Relaxed);
                self.clear_shielded_sync_error();
                Ok(scanned_height)
            },
            Err(err) => {
                // A read of the wallet database waits for a held file, so it runs where a thread may
                // sleep (R39.8.0ay item 2).
                if let Ok(Some(scanned_height)) =
                    tokio::task::block_in_place(|| self.z_fields.shielded_history.scanned_height())
                {
                    self.z_fields
                        .wallet_db_scanned_through
                        .store(scanned_height, AtomicOrdering::Relaxed);
                }
                self.z_fields
                    .wallet_db_scan_complete
                    .store(false, AtomicOrdering::Relaxed);
                self.set_shielded_sync_error(&err);
                log::error!(
                    "ZCoin shielded wallet DB scan failed for {} at target height {}: {}",
                    self.ticker(),
                    target_height,
                    err
                );
                Err(err)
            },
        }
    }

    /// Records why the shielded sync last failed, so the reported history-sync
    /// state can say "failed" rather than "still scanning" (R39.8.0au). A later
    /// successful scan clears it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_shielded_sync_error(&self, message: &str) {
        if let Ok(mut slot) = self.z_fields.shielded_sync_error.lock() {
            *slot = Some(message.to_owned());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn clear_shielded_sync_error(&self) {
        if let Ok(mut slot) = self.z_fields.shielded_sync_error.lock() {
            *slot = None;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn shielded_sync_error(&self) -> Option<String> {
        self.z_fields
            .shielded_sync_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// Returns all unspents included currently unspendable (not confirmed)
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn my_z_unspents_ordered(&self) -> UtxoRpcResult<Vec<ZUnspent>> {
        let min_conf = 0;
        let max_conf = i32::MAX as u32;
        let watch_only = true;

        let mut unspents = self
            .z_rpc()
            .z_list_unspent(min_conf, max_conf, watch_only, &[&self.z_fields.my_z_addr_encoded])
            .compat()
            .await?;

        unspents.sort_unstable_by(|a, b| a.amount.cmp(&b.amount));
        Ok(unspents)
    }

    /// shielded outputs are not spendable until confirmed
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn my_spendable_z_unspents_ordered(&self) -> UtxoRpcResult<Vec<ZUnspent>> {
        let min_conf = 1;
        let max_conf = i32::MAX as u32;
        let watch_only = true;

        let mut unspents = self
            .z_rpc()
            .z_list_unspent(min_conf, max_conf, watch_only, &[&self.z_fields.my_z_addr_encoded])
            .compat()
            .await?;

        unspents.sort_unstable_by(|a, b| a.amount.cmp(&b.amount));
        Ok(unspents)
    }

    pub(crate) async fn get_one_kbyte_tx_fee(&self) -> UtxoRpcResult<BigDecimal> {
        let sat = self.get_fixed_tx_fee_sat().await?;
        Ok(big_decimal_from_sat_unsigned(sat, self.decimals()))
    }

    /// The one fixed fee a transaction of this coin pays, in base units.
    pub(crate) async fn get_fixed_tx_fee_sat(&self) -> UtxoRpcResult<u64> {
        let fee = self.get_tx_fee().await?;
        // A shielded coin pays one fixed fee per transaction; a ZIP 317 coin has no such fee, so it is refused
        // here rather than priced per kilobyte.
        let rate_per_kb = fee.rate_per_kb().ok_or_else(|| {
            MmError::new(crate::utxo::rpc_clients::UtxoRpcError::Internal(
                "a shielded coin cannot follow the ZIP 317 fee rule".to_owned(),
            ))
        })?;
        Ok(rate_per_kb)
    }

    /// Generates a tx sending outputs from our address
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn gen_tx(
        &self,
        t_outputs: Vec<TxOut>,
        z_outputs: Vec<ZOutput>,
    ) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
        self.gen_tx_with(t_outputs, z_outputs, None).await
    }

    /// Generates the transaction of a withdrawal to a Pirate1 (Ironwood) address: Sapling spends of
    /// the wallet's notes, one Ironwood output, Sapling change (CRD ch.39 R39.6.5d). Only the
    /// withdrawal reaches this; no swap path takes an [`z_pirate1::IronwoodPayment`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn gen_ironwood_withdraw_tx(
        &self,
        payment: z_pirate1::IronwoodPayment,
    ) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
        self.gen_tx_with(vec![], vec![], Some(payment)).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn gen_tx_with(
        &self,
        t_outputs: Vec<TxOut>,
        z_outputs: Vec<ZOutput>,
        ironwood: Option<z_pirate1::IronwoodPayment>,
    ) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
        self.prepare_shielded_build().await?;
        let _lock = self.z_fields.z_unspent_mutex.lock().await;
        self.forget_released_in_flight_spends();
        // Only this entry point names the cause: `send_outputs` calls `gen_tx_locked` directly and
        // waits out a transient shortfall, so it must keep seeing the plain error (D39.8.0e).
        self.gen_tx_locked(t_outputs, z_outputs, ironwood, None)
            .await
            .map_err(|e| e.map(|e| explain_shortfall(e, self.in_flight_spend_total(), self.decimals())))
    }

    /// The gates that must clear before the critical section is entered.
    ///
    /// Every ARRR transaction is built through here, including withdrawals, which
    /// never pass the swap gates. The Ironwood refusal comes first deliberately:
    /// refusing after the wait would make the caller block first and be refused
    /// second (R39.6.4c). The sapling-state wait stays outside the section because
    /// the section must not be held across a wait (R39.8.0at).
    #[cfg(not(target_arch = "wasm32"))]
    async fn prepare_shielded_build(&self) -> Result<(), MmError<GenTxError>> {
        if self.ironwood_build_refused() {
            return MmError::err(GenTxError::IronwoodUpgradeUnsupported {
                coin: self.ticker().to_owned(),
                // The effective time, not the configured one: the guard fires on a
                // built-in activation time too (R39.6.4d), and reporting the
                // configured value would name `0` in exactly that case.
                activation_time: self.effective_ironwood_activation_time().unwrap_or_default(),
            });
        }
        while !self.is_sapling_state_synced() {
            Timer::sleep(0.5).await
        }
        Ok(())
    }

    /// Selects notes and builds the transaction. The caller must already hold
    /// `z_unspent_mutex` and must keep holding it through broadcast and recording
    /// (R39.8.0at). `send_deadline` is the bound of a send's wait (R39.8.0at), which also bounds the
    /// repeat of a Light-mode build refused a held wallet database (R39.8.0ay item 4); a build that is
    /// not part of a send has none.
    #[cfg(not(target_arch = "wasm32"))]
    async fn gen_tx_locked(
        &self,
        t_outputs: Vec<TxOut>,
        z_outputs: Vec<ZOutput>,
        ironwood: Option<z_pirate1::IronwoodPayment>,
        send_deadline: Option<std::time::Instant>,
    ) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
        // A transaction with an Ironwood output pays a fixed fee and never reads the configured one
        // (R39.6.5f).
        let configured_fee = match ironwood {
            Some(_) => None,
            None => Some(self.get_one_kbyte_tx_fee().await.mm_err(Into::into)?),
        };
        // One height authority for every construction path (R39.11.11); the read fails the build
        // rather than falling back to another source.
        let builder_height = self.builder_target_height().await.mm_err(GenTxError::from)?;
        let tx_fee = match configured_fee {
            Some(fee) => fee,
            None => {
                // Before any note is selected (R39.6.5d).
                ironwood_payment_gate(
                    self.ticker(),
                    self.is_light(),
                    self.z_fields.consensus_params.effective_ironwood_activation_height(),
                    builder_height,
                )
                .map_to_mm(|e| e)?;
                big_decimal_from_sat_unsigned(z_pirate1::IRONWOOD_PAYMENT_FEE_SAT, self.decimals())
            },
        };
        if self.is_light() {
            return self
                .gen_tx_from_shielded_wallet_db(t_outputs, z_outputs, ironwood, tx_fee, builder_height, send_deadline)
                .await;
        }

        let t_output_sat: u64 = t_outputs.iter().fold(0, |cur, out| cur + u64::from(out.value()));
        let z_output_sat: u64 = z_outputs.iter().fold(0, |cur, out| cur + u64::from(out.amount));
        let total_output_sat = t_output_sat + z_output_sat;
        let total_output = big_decimal_from_sat_unsigned(total_output_sat, self.utxo_arc.decimals);
        let total_required = &total_output + &tx_fee;

        let z_unspents = self.my_spendable_z_unspents_ordered().await.mm_err(Into::into)?;
        let mut selected_unspents = Vec::new();
        let mut total_input_amount = BigDecimal::from(0u8);
        let mut change = BigDecimal::from(0u8);

        let mut received_by_me = 0u64;

        for unspent in z_unspents {
            total_input_amount += unspent.amount.to_decimal();
            selected_unspents.push(unspent);

            if total_input_amount >= total_required {
                change = &total_input_amount - &total_required;
                break;
            }
        }

        if total_input_amount < total_required {
            return MmError::err(GenTxError::InsufficientBalance {
                coin: self.ticker().into(),
                available: total_input_amount,
                required: total_required,
            });
        }

        let current_block = builder_height;
        let mut ext = HashMap::new();
        #[allow(deprecated)]
        let extfvk = self.z_fields.z_spending_key.to_extended_full_viewing_key();
        let ufvk = UnifiedFullViewingKey::from_sapling_extended_full_viewing_key(extfvk)
            .map_to_mm(|e| GenTxError::ShieldedWalletDb(format!("failed to construct unified viewing key: {}", e)))?;
        ext.insert(0u32, ufvk);
        let mut selected_notes_with_witness: Vec<(_, IncrementalWitness)> = Vec::with_capacity(selected_unspents.len());

        for unspent in selected_unspents {
            let prev_tx = self
                .rpc_client()
                .get_verbose_transaction(&unspent.txid)
                .compat()
                .await
                .mm_err(Into::into)?;

            let height = prev_tx.height.or_mm_err(|| GenTxError::PrevTxNotConfirmed)?;

            let mined_height = BlockHeight::from_u32(height as u32);
            let z_cash_tx = ZTransaction::read(
                prev_tx.hex.as_slice(),
                BranchId::for_height(&self.z_fields.consensus_params, mined_height),
            )
            .map_to_mm(|err| GenTxError::TxReadError { err, hex: prev_tx.hex })?;
            // Decryption-only parameters, so a counterparty's post-ZIP-212 note is
            // not silently discarded (R39.8.0am).
            let decryption_params = ZcoinDecryptionParams::new(self.z_fields.consensus_params.clone());
            let decrypted = decrypt_transaction(
                &decryption_params,
                Some(mined_height),
                Some(BlockHeight::from_u32(current_block)),
                &z_cash_tx,
                &ext,
            );

            let decrypted_output = decrypted
                .sapling_outputs()
                .iter()
                .find(|out| out.index() as u32 == unspent.out_index)
                .or_mm_err(|| GenTxError::DecryptedOutputNotFound)?;
            let witness = self
                .get_unspent_witness(decrypted_output.note(), height as u32)
                .await
                .mm_err(Into::into)?;
            selected_notes_with_witness.push((decrypted_output.note().clone(), witness));
        }

        let sapling_anchor = selected_notes_with_witness
            .first()
            .map(|(_, witness)| witness.root().into())
            .unwrap_or_else(sapling::Anchor::empty_tree);
        let mut assembler = TxAssembler::new(
            self.z_fields.consensus_params.clone(),
            current_block.into(),
            sapling_anchor,
        );
        let fvk = FullViewingKey::from_expanded_spending_key(self.z_fields.z_spending_key.expsk());
        for (note, witness) in selected_notes_with_witness {
            assembler.add_sapling_spend(
                fvk.clone(),
                note,
                witness.path().or_mm_err(|| GenTxError::FailedToGetMerklePath)?,
            );
        }

        for z_out in z_outputs {
            if z_out.to_addr == self.z_fields.my_z_addr {
                received_by_me += u64::from(z_out.amount);
            }

            assembler.add_sapling_output(
                z_out.viewing_key,
                z_out.to_addr,
                z_out.amount,
                z_out.memo.unwrap_or_else(MemoBytes::empty),
            );
        }

        if change > BigDecimal::from(0u8) {
            let change_sat = sat_from_big_decimal(&change, self.utxo_arc.decimals).mm_err(Into::into)?;
            received_by_me += change_sat;

            assembler.add_sapling_output(
                None,
                self.z_fields.my_z_addr.clone(),
                Amount::from_u64(change_sat).map_to_mm(|_| {
                    GenTxError::NumConversion(NumConversError(format!(
                        "Failed to get ZCash amount from {}",
                        change_sat
                    )))
                })?,
                MemoBytes::empty(),
            );
        }

        for output in t_outputs {
            assembler.add_transparent_output_raw(output);
        }

        let fee_amount = Amount::from_u64(sat_from_big_decimal(&tx_fee, self.decimals()).mm_err(Into::into)?)
            .map_to_mm(|_| GenTxError::NumConversion(NumConversError("Invalid ZCash fee amount".to_owned())))?;
        let fee_rule = FixedFeeRule::non_standard(fee_amount);
        let tx = tokio::task::block_in_place(|| {
            assembler.build(
                os_rng(),
                std::slice::from_ref(&self.z_fields.z_spending_key),
                &self.z_fields.z_tx_prover,
                &self.z_fields.z_tx_prover,
                &fee_rule,
            )
        })?;

        let additional_data = AdditionalTxData {
            received_by_me,
            spent_by_me: sat_from_big_decimal(&total_input_amount, self.decimals()).mm_err(Into::into)?,
            fee_amount: sat_from_big_decimal(&tx_fee, self.decimals()).mm_err(Into::into)?,
            unused_change: None,
            kmd_rewards: None,
        };
        Ok((tx, additional_data))
    }

    /// The Light-mode build from the wallet database, of a send and of a withdrawal alike. The caller
    /// holds `z_unspent_mutex`.
    ///
    /// A build that finds the wallet database held by another connection (the typed
    /// [`GenTxError::ShieldedWalletDbBusy`]) is repeated as a whole, note selection included, after the
    /// pause of the coin's send pacing, until it succeeds or the pacing's budget, counted from the first
    /// such refusal, is used up; it then fails with that error naming the time waited (CRD ch.39 R39.8.0ay
    /// items 4 and 5). Nothing is broadcast or recorded before a build succeeds, so a failed one leaves
    /// every note selectable. The section stays held across the pauses: the connection holding the file does
    /// not need it to finish.
    ///
    /// A build that finds too little to spend while the wallet is still scanning new blocks (the typed
    /// [`GenTxError::ShieldedWalletStillScanning`]) is repeated in the same way, with the same pause, budget and
    /// bound; the scan does not need the section either. When the budget is used up, the build fails with that
    /// error, which names what the last build found, the amount required and the time waited (CRD ch.39, the
    /// note after R39.8.0ay). One budget, counted from the first failure of either kind, covers both. No other
    /// error is repeated.
    ///
    /// With a `send_deadline` (the bound of a send's wait, R39.8.0at) the repeat does not lengthen the
    /// time before a broadcast either (R39.8.0ay item 4): no build is repeated once the bound has passed,
    /// the repeat then ends with the typed error, a pause ends at the bound at the latest, and the wait of
    /// a build's connection is the smaller of the paced wait and the time left to the bound. A build that
    /// is not a repeat but starts with no time left waits for the file not at all.
    #[cfg(not(target_arch = "wasm32"))]
    async fn gen_tx_from_shielded_wallet_db(
        &self,
        t_outputs: Vec<TxOut>,
        z_outputs: Vec<ZOutput>,
        ironwood: Option<z_pirate1::IronwoodPayment>,
        tx_fee: BigDecimal,
        builder_height: u32,
        send_deadline: Option<std::time::Instant>,
    ) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
        if !self.shielded_wallet_db_scan_complete() {
            return MmError::err(GenTxError::ShieldedWalletDb(
                "shielded wallet DB scan is not complete".to_owned(),
            ));
        }

        let pacing = self.z_fields.send_pacing;
        let left_to_deadline =
            || send_deadline.map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
        // The first repeated failure of this repeat, with its cause, and the last one.
        let mut repeated: Option<(std::time::Instant, RepeatCause, GenTxError)> = None;
        loop {
            let busy_wait = match left_to_deadline() {
                None => pacing.wallet_db_busy_wait,
                Some(left) => {
                    if left.is_zero() {
                        if let Some((first, _, last)) = repeated {
                            return MmError::err(with_waited_secs(last, first.elapsed().as_secs()));
                        }
                    }
                    pacing.wallet_db_busy_wait.min(left)
                },
            };
            let inputs = WalletDbBuild {
                ticker: self.ticker(),
                decimals: self.decimals(),
                wallet_db_path: self.z_fields.shielded_history.wallet_db_path(),
                params: &self.z_fields.consensus_params,
                spending_key: &self.z_fields.z_spending_key,
                my_addr: &self.z_fields.my_z_addr,
                prover: &self.z_fields.z_tx_prover,
            };
            let (cause, error) = match build_from_wallet_db_waiting(
                &inputs,
                busy_wait,
                t_outputs.clone(),
                z_outputs.clone(),
                ironwood.clone(),
                tx_fee.clone(),
                builder_height,
            ) {
                Err(e) => match RepeatCause::of(e.get_inner()) {
                    Some(cause) => (cause, e.into_inner()),
                    None => return Err(e),
                },
                Ok(built) => {
                    if let Some((first, first_cause, _)) = repeated {
                        let found = match first_cause {
                            RepeatCause::Busy => "the DB was first found held by another connection",
                            RepeatCause::StillScanning => "the wallet was first found still scanning new blocks",
                        };
                        log::info!(
                            "ZCoin {}: the build from the shielded wallet DB succeeded {:?} after {}",
                            self.ticker(),
                            first.elapsed(),
                            found
                        );
                    }
                    return Ok(built);
                },
            };
            let (first, first_cause) = match repeated {
                Some((first, first_cause, _)) => (first, first_cause),
                None => {
                    let limit = left_to_deadline().map_or(pacing.wallet_db_busy_budget, |left| {
                        left.min(pacing.wallet_db_busy_budget)
                    });
                    match &error {
                        GenTxError::ShieldedWalletStillScanning {
                            available, required, ..
                        } => log::warn!(
                            "ZCoin {}: the build found {} spendable of the {} required while the wallet is still \
                             scanning new blocks; the build is repeated for up to {:?}",
                            self.ticker(),
                            available,
                            required,
                            limit
                        ),
                        GenTxError::ShieldedWalletDbBusy { error, .. } => log::warn!(
                            "ZCoin {}: the shielded wallet DB is held by another connection ({}); the build is \
                             repeated for up to {:?}",
                            self.ticker(),
                            error,
                            limit
                        ),
                        other => log::warn!(
                            "ZCoin {}: the build is repeated for up to {:?}: {}",
                            self.ticker(),
                            limit,
                            other
                        ),
                    }
                    (std::time::Instant::now(), cause)
                },
            };
            let deadline_passed = left_to_deadline().is_some_and(|left| left.is_zero());
            if first.elapsed() >= pacing.wallet_db_busy_budget || deadline_passed {
                return MmError::err(with_waited_secs(error, first.elapsed().as_secs()));
            }
            repeated = Some((first, first_cause, error));
            let pause = left_to_deadline().map_or(pacing.wallet_db_busy_retry, |left| {
                left.min(pacing.wallet_db_busy_retry)
            });
            Timer::sleep(pause.as_secs_f64()).await;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn send_outputs(
        &self,
        t_outputs: Vec<TxOut>,
        z_outputs: Vec<ZOutput>,
        addresses: Vec<(AddressSide, String)>,
    ) -> Result<ZTransaction, MmError<SendOutputsErr>> {
        self.send_outputs_saving(t_outputs, z_outputs, addresses, None).await
    }

    /// [`Self::send_outputs`] whose built transaction, when `save` is given, is handed to `save` and broadcast only
    /// once it is saved (CRD ch.51 R27): the send of a taker fee. A save that fails broadcasts nothing and records
    /// nothing, so every selected note stays free. The broadcast counts an "already known" answer as sent and, after
    /// any other error, asks the backend once more whether it shows the transaction.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn send_outputs_saving(
        &self,
        t_outputs: Vec<TxOut>,
        z_outputs: Vec<ZOutput>,
        addresses: Vec<(AddressSide, String)>,
        save: Option<SaveSignedFee>,
    ) -> Result<ZTransaction, MmError<SendOutputsErr>> {
        self.prepare_shielded_build().await.mm_err(SendOutputsErr::from)?;

        let pacing = self.z_fields.send_pacing;
        // One clock for the send's bound: the passes below and the repeat of a build refused a held
        // wallet database compare against the same monotonic instant (R39.8.0at, R39.8.0ay item 4).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(pacing.in_flight_wait_secs);
        let tx = loop {
            // Selection, construction, broadcast and recording are one critical
            // section. Selecting outside it would let a second send choose the same
            // notes before this one records its broadcast, and the loser is rejected
            // by the network as a duplicate nullifier (R39.8.0at).
            let broadcast = {
                let _lock = self.z_fields.z_unspent_mutex.lock().await;
                self.forget_released_in_flight_spends();

                match self
                    .gen_tx_locked(t_outputs.clone(), z_outputs.clone(), None, Some(deadline))
                    .await
                {
                    Ok((tx, additional_data)) => {
                        let mut tx_bytes = Vec::with_capacity(1024);
                        tx.write(&mut tx_bytes).expect("Write should not fail");

                        match &save {
                            None => {
                                self.rpc_client()
                                    .send_raw_transaction(tx_bytes.into())
                                    .compat()
                                    .await
                                    .mm_err(SendOutputsErr::from)?;
                            },
                            Some(save) => {
                                if let Err(e) = save(tx_bytes.clone()).await {
                                    return MmError::err(SendOutputsErr::SignedFeeNotSaved(e));
                                }
                                self.broadcast_and_look(&tx, tx_bytes)
                                    .await
                                    .map_err(|e| MmError::new(SendOutputsErr::SavedFeeNotSent(e)))?;
                            },
                        }

                        // The addresses of the history row (R39.8.9d3), before the wallet database
                        // record below, so that the unmined row never shows without them. Only
                        // after the backend accepted the transaction, as the record below.
                        self.record_tx_addresses(&tx, &addresses);
                        // The send kept where no wallet-database rebuild reaches (R39.11.26a), with the
                        // address record and before the wallet database's own record.
                        self.keep_own_send(&tx);
                        // Only after the backend accepted it: a refused broadcast must
                        // leave every selected note immediately reusable (R39.8.0ap).
                        self.record_sent_shielded_tx(&tx, additional_data.fee_amount);
                        Some(tx)
                    },
                    // A shortfall that no in-flight spend can cover will not improve by
                    // waiting, so it fails now instead of consuming the budget.
                    Err(e) if !self.shortfall_can_clear(e.get_inner()) => return Err(e).mm_err(SendOutputsErr::from),
                    Err(_) => None,
                }
            };

            match broadcast {
                Some(tx) => break tx,
                None => {
                    if std::time::Instant::now() >= deadline {
                        return MmError::err(SendOutputsErr::InFlightSpendWaitTimeout(pacing.in_flight_wait_secs));
                    }
                    // Deliberately outside the section: the shortfall clears only when
                    // the scanner advances, and it cannot advance while we hold the
                    // section (R39.8.0at).
                    Timer::sleep(pacing.in_flight_retry_secs).await;
                    // No pass starts a build once the bound has passed, so the pause cannot carry
                    // the send past it (R39.8.0ay item 4).
                    if std::time::Instant::now() >= deadline {
                        return MmError::err(SendOutputsErr::InFlightSpendWaitTimeout(pacing.in_flight_wait_secs));
                    }
                },
            }
        };

        self.wait_for_own_send(&tx).await?;
        Ok(tx)
    }

    /// Broadcasts `tx_bytes`, the bytes of `tx`, through [`broadcast_then_look`]: an "already known" answer counts
    /// as sent, and after any other error the backend is asked once more whether it shows `tx` (CRD ch.51 R27).
    #[cfg(not(target_arch = "wasm32"))]
    async fn broadcast_and_look(&self, tx: &ZTransaction, tx_bytes: Vec<u8>) -> Result<(), String> {
        broadcast_then_look(
            || async {
                self.rpc_client()
                    .send_raw_transaction(tx_bytes.into())
                    .compat()
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            },
            || self.shows_transaction(tx),
        )
        .await
    }

    /// Whether the backend shows `tx`, waiting or mined, when asked for it by id (CRD ch.51 R27). A backend that
    /// cannot answer does not show it.
    #[cfg(not(target_arch = "wasm32"))]
    async fn shows_transaction(&self, tx: &ZTransaction) -> bool {
        let txid_display = H256Json::from(*tx.txid().as_ref()).reversed();
        self.raw_transaction_with_height(&txid_display).await.is_ok()
    }

    /// Broadcasts `tx_bytes`, a transaction a swap saved before its first broadcast, again; nothing is built or
    /// signed (CRD ch.51 R27).
    ///
    /// Under the section of [`Self::send_outputs`]: a transaction the backend shows is not broadcast; one it does not
    /// show and that is past its expiry height fails, since no block can take it; otherwise the bytes are broadcast,
    /// an "already known" answer counts as sent, and after any other error the backend is asked once more. Then the
    /// records of an accepted send are written, as `send_outputs` writes them: the addresses of `addresses`, and in
    /// Light mode the kept send and the wallet database's record, which keeps the spent notes from being selected.
    /// The addresses and the kept send are written again as they are. The wallet database's record of a
    /// transaction that is still unmined is written again as it is too; the record of a transaction the block scan
    /// has already stored as mined, as when the fee was mined before a restart, is written without the
    /// transaction's outputs to the wallet, so the notes the scan stored for them stay as they are (see
    /// [`record_sent_in_wallet_db`]). In Native mode the full node lists no note that a transaction in its memory
    /// pool spends. Outside the section, the transaction is waited for to be mined.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn broadcast_saved_send(
        &self,
        tx_bytes: &[u8],
        addresses: Vec<(AddressSide, String)>,
    ) -> Result<ZTransaction, MmError<SendOutputsErr>> {
        let tx = z_tx_read::read_tx(tx_bytes).map_err(|e| {
            MmError::new(SendOutputsErr::SavedFeeNotSent(format!(
                "the saved bytes are not read: {e}"
            )))
        })?;
        {
            let _lock = self.z_fields.z_unspent_mutex.lock().await;
            if !self.shows_transaction(&tx).await {
                let expiry_height = u32::from(tx.expiry_height());
                if expiry_height != 0 {
                    match self.builder_target_height().await {
                        Ok(next_height) if expiry_height < next_height => {
                            return MmError::err(SendOutputsErr::SavedFeeExpired {
                                expiry_height,
                                next_height,
                            });
                        },
                        Ok(_) => {},
                        // The backend refuses an expired transaction itself.
                        Err(e) => log::warn!(
                            "ZCoin {}: the next block height is unknown before the saved fee broadcast: {}",
                            self.ticker(),
                            e
                        ),
                    }
                }
                self.broadcast_and_look(&tx, tx_bytes.to_vec())
                    .await
                    .map_err(|e| MmError::new(SendOutputsErr::SavedFeeNotSent(e)))?;
            }
            self.record_tx_addresses(&tx, &addresses);
            self.keep_own_send(&tx);
            match broadcast_fee_sat(&tx) {
                Some(fee_sat) => self.record_sent_shielded_tx(&tx, fee_sat),
                None => log::warn!(
                    "ZCoin {}: the fee of the saved transaction {:?} cannot be derived from its bytes; it is not \
                     recorded in the shielded wallet DB, and its notes stay selectable until its block is scanned.",
                    self.ticker(),
                    tx.txid()
                ),
            }
        }
        self.wait_for_own_send(&tx).await?;
        Ok(tx)
    }

    /// Waits for `tx`, a send of the coin's own, to reach one confirmation, as [`Self::send_outputs`] does.
    #[cfg(not(target_arch = "wasm32"))]
    async fn wait_for_own_send(&self, tx: &ZTransaction) -> Result<(), MmError<SendOutputsErr>> {
        let pacing = self.z_fields.send_pacing;
        self.rpc_client()
            .wait_for_confirmations(
                H256Json::from(*tx.txid().as_ref()).reversed(),
                tx.expiry_height().into(),
                1,
                false,
                // Seconds, as `wait_for_confirmations` compares it against `now_ms() / 1000`.
                now_ms() / 1000 + pacing.confirmation_wait_secs,
                pacing.confirmation_check_secs,
            )
            .compat()
            .await
            .map_to_mm(SendOutputsErr::TxNotMined)?;
        Ok(())
    }

    /// Keeps the addresses a swap transaction names, each on its side, for the history row of `tx`
    /// (CRD ch.39 R39.8.9d3, in the record of R39.8.9d2 (a)). Nothing is recorded about notes.
    ///
    /// A failure only costs the row the address, so it is logged and the swap step goes on.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn record_tx_addresses(&self, tx: &ZTransaction, addresses: &[(AddressSide, String)]) {
        for (side, address) in addresses {
            if let Err(e) = self.z_fields.shielded_history.record_address(
                tx.txid().as_ref(),
                u32::from(tx.expiry_height()),
                *side,
                address,
            ) {
                log::warn!(
                    "ZCoin {}: could not record the address {} of transaction {:?}: {}. \
                     Its history row will not list the address.",
                    self.ticker(),
                    address,
                    tx.txid(),
                    e
                );
            }
        }
    }

    /// Keeps `tx`, a transaction the backend has just accepted, as the node's own send in the file
    /// of the address record (CRD ch.39 R39.11.26a). No reset, rebuild or rewind of the wallet
    /// database touches that file, so the already-sent question of a swap still finds the payment
    /// after one, and after a restart, until it is past its expiry height.
    ///
    /// Light mode only, as the wallet database record it backs up. A failure is logged and the
    /// send goes on: the transaction is on the network by the time this runs.
    #[cfg(not(target_arch = "wasm32"))]
    fn keep_own_send(&self, tx: &ZTransaction) {
        if !self.is_light() {
            return;
        }
        let mut raw = Vec::new();
        let kept = tx.write(&mut raw).map_err(|e| e.to_string()).and_then(|()| {
            self.z_fields
                .shielded_history
                .keep_own_send(tx.txid().as_ref(), u32::from(tx.expiry_height()), &raw)
        });
        if let Err(e) = kept {
            log::warn!(
                "ZCoin {}: could not keep sent transaction {:?} outside the shielded wallet DB: {}. \
                 Only the wallet DB records it.",
                self.ticker(),
                tx.txid(),
                e
            );
        }
    }

    /// Records a just-broadcast transaction in the shielded wallet database so the notes it
    /// spends stop being selected before the block containing it is scanned.
    ///
    /// Light mode only. The native path selects through `z_list_unspent`, where the daemon
    /// already accounts for its own mempool spends.
    ///
    /// Best-effort by construction: the transaction is on the network by the time this runs,
    /// so a failure here must not turn a sent transaction into a caller-visible error. It
    /// degrades to the previous behaviour, which the scan corrects once the block lands.
    #[cfg(not(target_arch = "wasm32"))]
    fn record_sent_shielded_tx(&self, tx: &ZTransaction, fee_sat: u64) {
        if !self.is_light() {
            return;
        }

        match record_sent_in_wallet_db(
            self.z_fields.shielded_history.wallet_db_path(),
            &self.z_fields.consensus_params,
            tx,
            fee_sat,
        ) {
            // The value is read back from the wallet database, which waits for a held file.
            Ok(SentTxRecord::Unmined) => tokio::task::block_in_place(|| self.note_in_flight_spend(tx)),
            // The block scan has already stored the spends: no note waits for a block.
            Ok(SentTxRecord::AlreadyMined) => {},
            Err(e) => log::warn!(
                "ZCoin {}: could not record sent transaction {:?} in the shielded wallet DB: {}. \
                 Its notes stay selectable until the containing block is scanned.",
                self.ticker(),
                tx.txid(),
                e
            ),
        }
    }

    /// Records a transaction the backend has just accepted through `send_raw_transaction`, which
    /// is how a withdrawal reaches the network: it is built and returned, and the caller submits
    /// it (R39.8.0ap, D39.8.0e). Only the raw bytes are available here, so everything is derived
    /// from them.
    ///
    /// A transaction with no Sapling spend, or one that spends none of this wallet's notes, is
    /// left alone: the wallet database matches spends to its own notes by nullifier and ignores
    /// the rest. A build that is never submitted never reaches this point and records nothing, so
    /// an abandoned withdrawal strands no notes.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn record_broadcast_shielded_tx(&self, tx_bytes: &[u8]) {
        if !self.is_light() {
            return;
        }
        match record_broadcast_in_wallet_db(
            self.z_fields.shielded_history.wallet_db_path(),
            &self.z_fields.consensus_params,
            tx_bytes,
        ) {
            Ok(Some(tx)) => self.note_in_flight_spend(&tx),
            Ok(None) => {},
            Err(e) => log::warn!(
                "ZCoin {}: could not record a broadcast transaction in the shielded wallet DB: {}. \
                 Its notes stay selectable until the containing block is scanned.",
                self.ticker(),
                e
            ),
        }
    }

    /// Remembers that `tx` commits the notes it spends, so a shortfall can be told apart from one
    /// no waiting will fix. The value is read back from the wallet database record just written.
    #[cfg(not(target_arch = "wasm32"))]
    fn note_in_flight_spend(&self, tx: &ZTransaction) {
        let txid: [u8; 32] = *tx.txid().as_ref();
        let value = match self.z_fields.shielded_history.spent_value_of_transaction(&txid) {
            Ok(value) => value,
            Err(e) => {
                log::warn!(
                    "ZCoin {}: could not read the value spent by {:?}: {}",
                    self.ticker(),
                    tx.txid(),
                    e
                );
                return;
            },
        };
        // None of this wallet's notes: nothing is committed, so there is nothing to track.
        if value == 0 {
            return;
        }
        if let Ok(mut in_flight) = self.z_fields.in_flight_spends.lock() {
            in_flight.insert(txid, InFlightSpend {
                value,
                expiry_height: tx.expiry_height().into(),
            });
        }
    }

    /// The height the wallet database judges transaction expiry against, when it has one.
    #[cfg(not(target_arch = "wasm32"))]
    fn wallet_db_target_height(&self) -> Option<u32> {
        let wallet_db = z_coin_wallet_db::open_wallet_db_for_reading(
            self.z_fields.shielded_history.wallet_db_path(),
            self.z_fields.consensus_params.clone(),
        )
        .ok()?;
        let (target_height, _) = wallet_db.get_target_and_anchor_heights(NonZeroU32::MIN).ok()??;
        Some(target_height.into())
    }

    /// Drops in-flight entries that no longer hold anything: those whose transaction the wallet
    /// database has since scanned (from then on the database's own spend record is the exclusion,
    /// R39.8.0aq, so keeping the entry would only delay a later send), and those whose expiry
    /// height the chain has passed, which can never be mined (R39.8.0ar).
    ///
    /// The expiry test uses the same height the wallet database uses to decide that the
    /// transaction's notes are free again, so this map and the database release together. Without
    /// the second rule a broadcast transaction that is never mined, and so never scanned, would stay here for the
    /// life of the process.
    ///
    /// Its reads of the wallet database wait for a held file, so they run where a thread may sleep
    /// (R39.8.0ay item 2); every caller is async and on the send path.
    #[cfg(not(target_arch = "wasm32"))]
    fn forget_released_in_flight_spends(&self) {
        tokio::task::block_in_place(|| {
            let target_height = self.wallet_db_target_height();
            let mut in_flight = match self.z_fields.in_flight_spends.lock() {
                Ok(in_flight) => in_flight,
                Err(_) => return,
            };
            in_flight.retain(|txid, spend| {
                let scanned = matches!(self.z_fields.shielded_history.transaction_is_scanned(txid), Ok(true));
                !scanned && !in_flight_spend_expired(spend, target_height)
            });
        })
    }

    /// Total value currently committed to this process's in-flight spends.
    #[cfg(not(target_arch = "wasm32"))]
    fn in_flight_spend_total(&self) -> u64 {
        self.z_fields
            .in_flight_spends
            .lock()
            .map(|in_flight| {
                in_flight
                    .values()
                    .fold(0u64, |acc, spend| acc.saturating_add(spend.value))
            })
            .unwrap_or(0)
    }

    /// Whether a shortfall could still be covered once this process's in-flight
    /// spends have been scanned. A request that cannot be funded even with every
    /// note unexcluded fails immediately rather than waiting (R39.8.0at).
    #[cfg(not(target_arch = "wasm32"))]
    fn shortfall_can_clear(&self, err: &GenTxError) -> bool {
        let (available, required) = match err {
            GenTxError::InsufficientBalance {
                available, required, ..
            } => (available, required),
            _ => return false,
        };
        let in_flight = big_decimal_from_sat_unsigned(self.in_flight_spend_total(), self.decimals());
        in_flight > BigDecimal::from(0u8) && available + in_flight >= *required
    }

    pub async fn get_unspent_witness(
        &self,
        note: &Note,
        tx_height: u32,
    ) -> Result<IncrementalWitness, MmError<GetUnspentWitnessErr>> {
        let mut attempts = 0;
        let states = loop {
            let states = self
                .z_fields
                .sapling_cache
                .query_states_after_height(tx_height)
                .await
                .map_err(|e| MmError::new(GetUnspentWitnessErr::StorageError(e.to_string())))?;
            if states.is_empty() {
                if attempts > 2 {
                    return MmError::err(GetUnspentWitnessErr::EmptyDbResult);
                }
                attempts += 1;
                Timer::sleep(10.).await;
            } else {
                break states;
            }
        };

        let mut tree = states[0].prev_tree_state.clone();
        let mut witness = None::<IncrementalWitness>;

        use keys::hash::H256;
        let note_cmu = H256::from(note.cmu().to_bytes());
        for state in states {
            for cmu in state.cmus {
                let build_witness = cmu == note_cmu;
                let node = Option::from(Node::from_bytes(cmu.take()))
                    .or_mm_err(|| GetUnspentWitnessErr::TreeOrWitnessAppendFailed)?;
                match witness {
                    Some(ref mut w) => w
                        .append(node)
                        .map_to_mm(|_| GetUnspentWitnessErr::TreeOrWitnessAppendFailed)?,
                    None => tree
                        .append(node)
                        .map_to_mm(|_| GetUnspentWitnessErr::TreeOrWitnessAppendFailed)?,
                };

                if build_witness {
                    witness = Some(
                        IncrementalWitness::from_tree(tree.clone())
                            .or_mm_err(|| GetUnspentWitnessErr::TreeOrWitnessAppendFailed)?,
                    );
                }
            }
        }

        witness.or_mm_err(|| GetUnspentWitnessErr::OutputCmuNotFoundInCache)
    }

    #[inline(always)]
    pub(crate) fn into_weak_parts(self) -> (UtxoWeak, Weak<ZCoinFields>) {
        (self.utxo_arc.downgrade(), Arc::downgrade(&self.z_fields))
    }

    pub(crate) fn from_weak_parts(utxo: &UtxoWeak, z_fields: &Weak<ZCoinFields>) -> Option<Self> {
        let utxo_arc = utxo.upgrade()?;
        let z_fields = z_fields.upgrade()?;

        Some(ZCoin { utxo_arc, z_fields })
    }
}

/// The parts of a [`ZCoin`] that building from the shielded wallet database reads. Taken
/// as a value so the build can run against a wallet database alone.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct WalletDbBuild<'a> {
    pub(crate) ticker: &'a str,
    pub(crate) decimals: u8,
    pub(crate) wallet_db_path: &'a Path,
    pub(crate) params: &'a ZcoinConsensusParams,
    pub(crate) spending_key: &'a ExtendedSpendingKey,
    pub(crate) my_addr: &'a PaymentAddress,
    pub(crate) prover: &'a LocalTxProver,
}

/// Whether a payment to a Pirate1 address can be built now: the coin is in Light mode (native mode
/// builds nothing in this release, R39.6.4e(e)) and the target height is at or above the Ironwood
/// activation height, because a version-4 transaction has no Ironwood bundle (R39.6.5d). Decided before
/// any note is selected.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ironwood_payment_gate(
    coin: &str,
    is_light: bool,
    activation_height: Option<u32>,
    target_height: u32,
) -> Result<(), GenTxError> {
    let refuse = |reason: String| GenTxError::IronwoodPaymentRefused {
        coin: coin.to_owned(),
        reason,
    };
    if !is_light {
        return Err(refuse(
            "native mode builds no transactions in this release; use a Light-mode coin".to_owned(),
        ));
    }
    match activation_height {
        None => Err(refuse(
            "the Ironwood activation height is not known, so a transaction with an Ironwood bundle cannot be built"
                .to_owned(),
        )),
        Some(activation) if target_height < activation => Err(refuse(format!(
            "the target height {} is below the Ironwood activation height {}, and a version-4 transaction has no \
             Ironwood bundle",
            target_height, activation
        ))),
        Some(_) => Ok(()),
    }
}

/// Set by the first build in the process that carries an Ironwood bundle (R39.6.5h).
#[cfg(not(target_arch = "wasm32"))]
static FIRST_IRONWOOD_BUILD_STARTED: AtomicBool = AtomicBool::new(false);

/// Builds a transaction from the notes the shielded wallet database offers as spendable.
/// Records nothing: the caller decides whether and when the notes it spends are locked.
///
/// With an Ironwood payment the transaction also carries an output-only Ironwood bundle (spends
/// disabled) of that one output, anchored at the empty-tree root and padded to the default two actions,
/// and pays the fixed Ironwood fee whatever `tx_fee` says (R39.6.5d,
/// R39.6.5f). The change stays Sapling.
///
/// The build writes the wallet database (the witness cache of the note commitment tree), so it opens it
/// as a writer that waits up to `busy_wait` for the file while another connection holds it (CRD ch.39
/// R39.8.0ay item 1). A build refused the file all the same fails with
/// [`GenTxError::ShieldedWalletDbBusy`], recognized from SQLite's result code (item 3); every other wallet
/// database error is [`GenTxError::ShieldedWalletDb`]. The database phase and the proving both run in
/// `block_in_place`, because a wait inside SQLite sleeps the calling thread.
///
/// The reads of the database phase (the heights, the note selection, the anchor's root and the paths of the
/// notes) are one write transaction, so a commit of the scan cannot fall between two of them; the proving runs
/// after the transaction. A selection that does not cover the amount fails with
/// [`GenTxError::ShieldedWalletStillScanning`] when, in the same transaction, the wallet's chain tip is above its
/// highest scanned block, and with [`GenTxError::InsufficientBalance`] otherwise.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn build_from_wallet_db_waiting(
    inputs: &WalletDbBuild<'_>,
    busy_wait: std::time::Duration,
    t_outputs: Vec<TxOut>,
    z_outputs: Vec<ZOutput>,
    ironwood: Option<z_pirate1::IronwoodPayment>,
    tx_fee: BigDecimal,
    builder_height: u32,
) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
    #[cfg(test)]
    count_build_attempt(inputs.wallet_db_path);
    let t_output_sat: u64 = t_outputs.iter().fold(0, |cur, out| cur + u64::from(out.value()));
    let z_output_sat: u64 = z_outputs
        .iter()
        .fold(0, |cur, out| cur + u64::from(out.amount))
        .checked_add(ironwood.as_ref().map_or(0, |payment| u64::from(payment.amount)))
        .or_mm_err(|| GenTxError::NumConversion(NumConversError("ZCoin total output overflow".to_owned())))?;
    let tx_fee_sat = z_pirate1::fee_sat(
        ironwood.is_some(),
        sat_from_big_decimal(&tx_fee, inputs.decimals).mm_err(Into::into)?,
    );
    let total_required_sat = t_output_sat
        .checked_add(z_output_sat)
        .and_then(|outputs_sat| outputs_sat.checked_add(tx_fee_sat))
        .or_mm_err(|| GenTxError::NumConversion(NumConversError("ZCoin total output overflow".to_owned())))?;
    let target_value = Amount::from_u64(total_required_sat).map_to_mm(|_| {
        GenTxError::NumConversion(NumConversError(format!(
            "Failed to get ZCash target amount from {}",
            total_required_sat
        )))
    })?;

    let (selected_value_sat, sapling_anchor, selected_notes_with_paths) = tokio::task::block_in_place(|| {
        let mut wallet_db =
            z_coin_wallet_db::open_wallet_db_for_writing(inputs.wallet_db_path, inputs.params.clone(), busy_wait)
                .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::sqlite_error_is_busy(&e), e))?;
        // The heights, the note selection, the anchor's root and the paths of the notes are read in one write
        // transaction, which waits for the file at its start. A commit of the scan then falls before or after
        // the four reads, never between two of them, so they all come from one state of the database.
        wallet_db
            .transactionally(|wallet_db| {
                let account_id = wallet_db
                    .get_account_ids()
                    .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::wallet_db_error_is_busy(&e), e))?
                    .into_iter()
                    .next()
                    .or_mm_err(|| GenTxError::ShieldedWalletDb("shielded wallet DB has no account".to_owned()))?;
                let (height, anchor_height) = wallet_db
                    .get_target_and_anchor_heights(NonZeroU32::MIN)
                    .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::wallet_db_error_is_busy(&e), e))?
                    .or_mm_err(|| GenTxError::ShieldedWalletDb("shielded wallet DB scan is required".to_owned()))?;
                #[cfg(test)]
                wallet_db_step_done(inputs.wallet_db_path, WalletDbStep::HeightsRead);
                let selected_notes = wallet_db
                    .select_spendable_notes(
                        account_id,
                        TargetValue::AtLeast(target_value),
                        &[ShieldedPool::Sapling],
                        height,
                        ConfirmationsPolicy::MIN,
                        &[],
                        // The wallet takes no shielded note locks, so lock state is ignored.
                        LockFilter::Unfiltered,
                    )
                    .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::wallet_db_error_is_busy(&e), e))?
                    .take_sapling();
                let selected_value_sat = selected_notes
                    .iter()
                    .try_fold(0u64, |sum, note| {
                        note.note_value()
                            .ok()
                            .and_then(|value| sum.checked_add(u64::from(value)))
                    })
                    .or_mm_err(|| {
                        GenTxError::NumConversion(NumConversError("ZCoin selected note overflow".to_owned()))
                    })?;
                if selected_value_sat < total_required_sat {
                    let available = big_decimal_from_sat_unsigned(selected_value_sat, inputs.decimals);
                    let required = big_decimal_from_sat_unsigned(total_required_sat, inputs.decimals);
                    // Read in the same transaction as the selection: while the wallet's chain tip is above its
                    // highest scanned block, the scan of new blocks has not finished, and the library offers no
                    // note of a part of the tree that still has blocks to scan.
                    let chain_tip = wallet_db
                        .chain_height()
                        .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::wallet_db_error_is_busy(&e), e))?;
                    let scanned = wallet_db
                        .block_max_scanned()
                        .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::wallet_db_error_is_busy(&e), e))?
                        .map(|block| block.block_height());
                    let still_scanning = match (chain_tip, scanned) {
                        (Some(tip), Some(scanned)) => tip > scanned,
                        (Some(_), None) => true,
                        (None, _) => false,
                    };
                    let coin = inputs.ticker.to_owned();
                    let error = if still_scanning {
                        GenTxError::ShieldedWalletStillScanning {
                            coin,
                            available,
                            required,
                            waited_secs: 0,
                        }
                    } else {
                        GenTxError::InsufficientBalance {
                            coin,
                            available,
                            required,
                        }
                    };
                    return Err(SpendInputsError::Build(MmError::new(error)));
                }
                #[cfg(test)]
                wallet_db_step_done(inputs.wallet_db_path, WalletDbStep::NotesSelected);

                let sapling_anchor = wallet_db
                    .with_sapling_tree_mut(|tree| tree.root_at_checkpoint_id(&anchor_height))
                    .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::error_chain_is_busy(&e), e))?
                    .or_mm_err(|| GenTxError::ShieldedWalletDb("shielded wallet anchor is unavailable".to_owned()))?;
                #[cfg(test)]
                wallet_db_step_done(inputs.wallet_db_path, WalletDbStep::AnchorRead);
                let mut selected_notes_with_paths = Vec::with_capacity(selected_notes.len());
                for selected in selected_notes {
                    let merkle_path = wallet_db
                        .with_sapling_tree_mut(|tree| {
                            tree.witness_at_checkpoint_id_caching(
                                selected.note_commitment_tree_position(),
                                &anchor_height,
                            )
                        })
                        .map_to_mm(|e| wallet_db_build_error(z_coin_wallet_db::error_chain_is_busy(&e), e))?
                        .or_mm_err(|| GenTxError::FailedToGetMerklePath)?;
                    selected_notes_with_paths.push((
                        selected.spending_key_scope(),
                        selected.note().clone(),
                        merkle_path,
                    ));
                    #[cfg(test)]
                    wallet_db_step_done(inputs.wallet_db_path, WalletDbStep::PathRead);
                }
                Ok::<_, SpendInputsError>((selected_value_sat, sapling_anchor, selected_notes_with_paths))
            })
            .map_err(SpendInputsError::into_build_error)
    })?;

    // `height` above only selects notes and picks the anchor from the wallet database. The builder
    // takes the single height authority's value so this path and the HTLC spend/refund path can
    // never disagree about a transaction's expiry (R39.11.11).
    //
    // A Pirate1 payment carries an output-only Ironwood bundle (spends disabled, outputs enabled) anchored
    // at the root of the empty Ironwood tree, which it spends nothing of, as the dictated chain's own
    // wallets build a payment into Ironwood; no tree state is read for it (R39.6.5d, R39.6.5e). The bundle
    // is padded to the default two actions. Every other transaction carries no Ironwood bundle.
    let mut assembler = TxAssembler::new(inputs.params.clone(), builder_height.into(), sapling_anchor.into());
    // The wallet database selects notes of both ZIP 32 scopes of the account: the external one (the
    // wallet's address) and the internal one (its change address). Each note is spent with the full
    // viewing key of its own scope, because the internal key has its own nullifier key; spent with the
    // external key, an internal note gets a wrong nullifier and a spend proof that does not verify.
    // Both spending keys go to the assembler, whose Sapling builder takes the proof generation key of
    // each spend from the key whose full viewing key matches it; the two keys share the spend
    // authorizing key.
    let internal_spending_key = inputs.spending_key.derive_internal().or_mm_err(|| {
        GenTxError::TxBuilderError(super::z_tx_assembler::AssemblerError::Sapling(
            "the internal (change) spending key of the account cannot be derived".to_owned(),
        ))
    })?;
    let spending_keys = [inputs.spending_key.clone(), internal_spending_key];
    let external_fvk = FullViewingKey::from_expanded_spending_key(spending_keys[0].expsk());
    let internal_fvk = FullViewingKey::from_expanded_spending_key(spending_keys[1].expsk());
    for (scope, note, merkle_path) in selected_notes_with_paths {
        let fvk = match scope {
            zip32::Scope::External => external_fvk.clone(),
            zip32::Scope::Internal => internal_fvk.clone(),
        };
        assembler.add_sapling_spend(fvk, note, merkle_path);
    }
    let carries_ironwood = ironwood.is_some();
    if let Some(payment) = ironwood {
        // No outgoing viewing key and an empty memo (R39.6.5d). Only this output enters Ironwood: the
        // change below is a Sapling output to the wallet's own address, never an Ironwood one.
        assembler.add_ironwood_output(payment.recipient, payment.amount, MemoBytes::empty());
    }

    let mut received_by_me = 0u64;
    for z_out in z_outputs {
        if z_out.to_addr == *inputs.my_addr {
            received_by_me += u64::from(z_out.amount);
        }
        assembler.add_sapling_output(
            z_out.viewing_key,
            z_out.to_addr,
            z_out.amount,
            z_out.memo.unwrap_or_else(MemoBytes::empty),
        );
    }

    let change_sat = selected_value_sat - total_required_sat;
    if change_sat > 0 {
        received_by_me += change_sat;
        assembler.add_sapling_output(
            None,
            inputs.my_addr.clone(),
            Amount::from_u64(change_sat).map_to_mm(|_| {
                GenTxError::NumConversion(NumConversError(format!(
                    "Failed to get ZCash change amount from {}",
                    change_sat
                )))
            })?,
            MemoBytes::empty(),
        );
    }

    // Swap HTLCs are transparent P2SH outputs paid for out of shielded notes, so the
    // light-wallet path has to emit them too. Added last to keep the vout ordering the
    // native path produces: `z_p2sh_spend` spends transparent output 0.
    for output in t_outputs {
        assembler.add_transparent_output_raw(output);
    }

    let fee_rule = FixedFeeRule::non_standard(
        Amount::from_u64(tx_fee_sat)
            .map_to_mm(|_| GenTxError::NumConversion(NumConversError("Invalid ZCash fee amount".to_owned())))?,
    );
    // The first build in the process that carries an Ironwood bundle derives the proving key from the
    // circuit and caches it for the life of the process (R39.6.5h); the assembler does that inside `build`.
    let first_ironwood_build = carries_ironwood && !FIRST_IRONWOOD_BUILD_STARTED.swap(true, AtomicOrdering::SeqCst);
    let started = std::time::Instant::now();
    let tx = tokio::task::block_in_place(|| {
        assembler.build(os_rng(), &spending_keys, inputs.prover, inputs.prover, &fee_rule)
    })?;
    if first_ironwood_build {
        log::info!(
            "ZCoin {}: the first Ironwood transaction of this process was built in {:?}, including the \
             derivation of the Ironwood proving key from the circuit (kept for the life of the process)",
            inputs.ticker,
            started.elapsed()
        );
    }
    let additional_data = AdditionalTxData {
        received_by_me,
        spent_by_me: selected_value_sat,
        fee_amount: tx_fee_sat,
        unused_change: None,
        kmd_rewards: None,
    };
    Ok((tx, additional_data))
}

/// [`build_from_wallet_db_waiting`] with the wait production installs, for the withdrawal-side tests that
/// build directly from a wallet database.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn build_from_wallet_db(
    inputs: &WalletDbBuild<'_>,
    t_outputs: Vec<TxOut>,
    z_outputs: Vec<ZOutput>,
    ironwood: Option<z_pirate1::IronwoodPayment>,
    tx_fee: BigDecimal,
    builder_height: u32,
) -> Result<(ZTransaction, AdditionalTxData), MmError<GenTxError>> {
    build_from_wallet_db_waiting(
        inputs,
        z_coin_wallet_db::WALLET_DB_BUSY_WAIT,
        t_outputs,
        z_outputs,
        ironwood,
        tx_fee,
        builder_height,
    )
}

/// The error of a build for the wallet database error `error`: [`GenTxError::ShieldedWalletDbBusy`] when
/// `busy` says that SQLite refused it because another connection holds the file (CRD ch.39 R39.8.0ay item
/// 3), [`GenTxError::ShieldedWalletDb`] otherwise.
#[cfg(not(target_arch = "wasm32"))]
fn wallet_db_build_error(busy: bool, error: impl fmt::Display) -> GenTxError {
    if busy {
        GenTxError::ShieldedWalletDbBusy {
            error: error.to_string(),
            waited_secs: 0,
        }
    } else {
        GenTxError::ShieldedWalletDb(error.to_string())
    }
}

/// Why a Light-mode build from the wallet database is repeated: the two errors that are.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug)]
enum RepeatCause {
    /// [`GenTxError::ShieldedWalletDbBusy`] (CRD ch.39 R39.8.0ay item 4).
    Busy,
    /// [`GenTxError::ShieldedWalletStillScanning`] (CRD ch.39, the note after R39.8.0ay).
    StillScanning,
}

#[cfg(not(target_arch = "wasm32"))]
impl RepeatCause {
    fn of(error: &GenTxError) -> Option<RepeatCause> {
        match error {
            GenTxError::ShieldedWalletDbBusy { .. } => Some(RepeatCause::Busy),
            GenTxError::ShieldedWalletStillScanning { .. } => Some(RepeatCause::StillScanning),
            _ => None,
        }
    }
}

/// `error` naming `secs` as the time its build was repeated; an error that names no such time is unchanged.
#[cfg(not(target_arch = "wasm32"))]
fn with_waited_secs(error: GenTxError, secs: u64) -> GenTxError {
    match error {
        GenTxError::ShieldedWalletDbBusy { error, .. } => GenTxError::ShieldedWalletDbBusy {
            error,
            waited_secs: secs,
        },
        GenTxError::ShieldedWalletStillScanning {
            coin,
            available,
            required,
            ..
        } => GenTxError::ShieldedWalletStillScanning {
            coin,
            available,
            required,
            waited_secs: secs,
        },
        other => other,
    }
}

/// Why the reads of a build from the wallet database failed: the transaction around them could not be started
/// or committed, or a read failed with the error of the build.
#[cfg(not(target_arch = "wasm32"))]
enum SpendInputsError {
    Transaction(db_common::sqlite::rusqlite::Error),
    Build(MmError<GenTxError>),
}

#[cfg(not(target_arch = "wasm32"))]
impl From<db_common::sqlite::rusqlite::Error> for SpendInputsError {
    fn from(error: db_common::sqlite::rusqlite::Error) -> Self { SpendInputsError::Transaction(error) }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<MmError<GenTxError>> for SpendInputsError {
    fn from(error: MmError<GenTxError>) -> Self { SpendInputsError::Build(error) }
}

#[cfg(not(target_arch = "wasm32"))]
impl SpendInputsError {
    /// The error of the build: a transaction refused because another connection holds the file is
    /// [`GenTxError::ShieldedWalletDbBusy`], as a refused read is.
    fn into_build_error(self) -> MmError<GenTxError> {
        match self {
            SpendInputsError::Transaction(error) => MmError::new(wallet_db_build_error(
                z_coin_wallet_db::sqlite_error_is_busy(&error),
                error,
            )),
            SpendInputsError::Build(error) => error,
        }
    }
}

/// How many builds from a wallet database each wallet database file saw, for the tests of the repeat
/// (CRD ch.39 T39.8.0l).
#[cfg(all(test, not(target_arch = "wasm32")))]
static BUILD_ATTEMPTS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// What a test runs at the start of the next build from a wallet database file, before the build
/// touches it (T39.8.0l).
#[cfg(all(test, not(target_arch = "wasm32")))]
type BuildAttemptHook = Box<dyn FnOnce() + Send>;

#[cfg(all(test, not(target_arch = "wasm32")))]
static BUILD_ATTEMPT_HOOKS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, BuildAttemptHook>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(all(test, not(target_arch = "wasm32")))]
fn count_build_attempt(wallet_db_path: &Path) {
    if let Ok(mut attempts) = BUILD_ATTEMPTS.lock() {
        *attempts.entry(wallet_db_path.to_path_buf()).or_default() += 1;
    }
    let hook = BUILD_ATTEMPT_HOOKS
        .lock()
        .ok()
        .and_then(|mut hooks| hooks.remove(wallet_db_path));
    if let Some(hook) = hook {
        hook();
    }
}

/// Runs `hook` at the start of the next build from the wallet database at `wallet_db_path`, before the
/// build opens it.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn on_next_build_attempt(wallet_db_path: &Path, hook: impl FnOnce() + Send + 'static) {
    if let Ok(mut hooks) = BUILD_ATTEMPT_HOOKS.lock() {
        hooks.insert(wallet_db_path.to_path_buf(), Box::new(hook));
    }
}

/// How many builds were made from the wallet database at `wallet_db_path` so far.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn build_attempts(wallet_db_path: &Path) -> usize {
    BUILD_ATTEMPTS
        .lock()
        .map(|attempts| attempts.get(wallet_db_path).copied().unwrap_or(0))
        .unwrap_or(0)
}

/// A point in a build from the wallet database or in the record of a sent transaction where a test can start or
/// run a commit of another connection to the wallet database, or look at it. The four steps of a build all lie
/// inside the build's one transaction.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WalletDbStep {
    /// The build has read the target height and the anchor height.
    HeightsRead,
    /// The build has selected notes that cover the amount.
    NotesSelected,
    /// The build has read the root of the note commitment tree at the anchor height.
    AnchorRead,
    /// The build has read the path of one of the selected notes.
    PathRead,
    /// The record has made its reads and has not opened its write transaction yet.
    RecordReadsDone,
    /// The record has read the mined height of the transaction inside its write transaction and has not
    /// stored the transaction yet.
    RecordHeightRead,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
static WALLET_DB_STEP_HOOKS: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, WalletDbStep), BuildAttemptHook>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(all(test, not(target_arch = "wasm32")))]
fn wallet_db_step_done(wallet_db_path: &Path, step: WalletDbStep) {
    let hook = WALLET_DB_STEP_HOOKS
        .lock()
        .ok()
        .and_then(|mut hooks| hooks.remove(&(wallet_db_path.to_path_buf(), step)));
    if let Some(hook) = hook {
        hook();
    }
}

/// Runs `hook` once, the next time `step` is done on the wallet database at `wallet_db_path`, by a build or by the
/// record of a sent transaction. A build's steps run the hook inside the build's transaction.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn after_next_wallet_db_step(
    wallet_db_path: &Path,
    step: WalletDbStep,
    hook: impl FnOnce() + Send + 'static,
) {
    if let Ok(mut hooks) = WALLET_DB_STEP_HOOKS.lock() {
        hooks.insert((wallet_db_path.to_path_buf(), step), Box::new(hook));
    }
}

/// What [`record_sent_in_wallet_db`] found in the wallet database before it stored a sent transaction.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SentTxRecord {
    /// The wallet database held the transaction without a mined height, or not at all. It is stored as sent
    /// and unmined, with its outputs to the wallet, and the notes it spends are not selected until its block
    /// is scanned or the chain passes its expiry height.
    Unmined,
    /// The block scan had already stored the transaction with a mined height. It is stored without its
    /// outputs to the wallet, and nothing is waiting for its block.
    AlreadyMined,
}

/// Writes a transaction this wallet built into the shielded wallet database as sent, which marks the notes it
/// spends so `select_spendable_notes` stops offering them. A transaction the wallet database does not hold as
/// mined is written as unmined; the wallet database releases its notes by itself once the transaction is mined
/// (the scan re-marks them) or once the chain passes the transaction's expiry height (R39.8.0ar). A
/// transaction the scan has already stored as mined is written without its outputs to the wallet
/// ([`SentTxRecord::AlreadyMined`]).
///
/// # Errors
///
/// [`RecordSentTxErr`] when the wallet database cannot be opened, read or written, holds no account, has not
/// been scanned, or when `fee_sat` is not a valid amount.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn record_sent_in_wallet_db(
    wallet_db_path: &Path,
    params: &ZcoinConsensusParams,
    tx: &ZTransaction,
    fee_sat: u64,
) -> Result<SentTxRecord, MmError<RecordSentTxErr>> {
    // A writer that waits for a held file (CRD ch.39 R39.8.0ay items 1 and 6), on a thread that may sleep
    // for that wait.
    tokio::task::block_in_place(|| record_sent_in_open_wallet_db(wallet_db_path, params, tx, fee_sat))
}

#[cfg(not(target_arch = "wasm32"))]
fn record_sent_in_open_wallet_db(
    wallet_db_path: &Path,
    params: &ZcoinConsensusParams,
    tx: &ZTransaction,
    fee_sat: u64,
) -> Result<SentTxRecord, MmError<RecordSentTxErr>> {
    let mut wallet_db = z_coin_wallet_db::open_wallet_db_for_writing(
        wallet_db_path,
        params.clone(),
        z_coin_wallet_db::WALLET_DB_BUSY_WAIT,
    )
    .map_to_mm(|e| RecordSentTxErr::ShieldedWalletDb(e.to_string()))?;
    let account_id = wallet_db
        .get_account_ids()
        .map_to_mm(|e| RecordSentTxErr::ShieldedWalletDb(e.to_string()))?
        .into_iter()
        .next()
        .or_mm_err(|| RecordSentTxErr::NoAccount)?;
    let (target_height, _) = wallet_db
        .get_target_and_anchor_heights(NonZeroU32::MIN)
        .map_to_mm(|e| RecordSentTxErr::ShieldedWalletDb(e.to_string()))?
        .or_mm_err(|| RecordSentTxErr::ScanRequired)?;
    let fee_amount = Amount::from_u64(fee_sat).map_to_mm(|_| RecordSentTxErr::InvalidFeeAmount(fee_sat))?;

    // The outputs of this transaction that the wallet itself receives -- the change, and any payment
    // to its own address -- are declared, so the wallet database holds them as this transaction's
    // received notes from the moment it is broadcast (R39.8.9i (d)). The history row of the unmined
    // transaction then carries the same `received_by_me` as the row of the mined one (R39.8.9g),
    // instead of reporting the whole spent note as the loss.
    //
    // Declaring them neither spends nor counts them early. They belong to a transaction without a
    // mined height, so note selection cannot offer them (it requires a mined note under the anchor),
    // and `ZCoinShieldedHistory::scanned_balance` leaves the notes of an unmined transaction out of
    // the spendable figure and hands them back, to be reported as non-spendable balance
    // (R39.8.0q, R39.8.0ag1, R39.8.0ah). When the block is
    // scanned the scanner writes the same (transaction, output index) note again, so there is one
    // received note per output.
    let ufvks = wallet_db
        .get_unified_full_viewing_keys()
        .map_to_mm(|e| RecordSentTxErr::ShieldedWalletDb(e.to_string()))?;
    let decrypted =
        zcash_client_backend::decrypt_transaction(&ZcoinDecryptionParams::new(params.clone()), None, None, tx, &ufvks);
    let mut own_outputs = Vec::new();
    for output in decrypted.sapling_outputs() {
        // `Outgoing` is an output recovered with the outgoing viewing key: a payment to someone else.
        if !matches!(
            output.transfer_type(),
            zcash_client_backend::TransferType::Incoming | zcash_client_backend::TransferType::AccountInternal
        ) {
            continue;
        }
        own_outputs.push(zcash_client_backend::data_api::SentTransactionOutput::from_parts(
            output.index(),
            zcash_client_backend::wallet::Recipient::InternalShielded {
                receiving_account: *output.account(),
                external_address: None,
                note: Box::new(zcash_client_backend::wallet::Note::Sapling(output.note().clone())),
            },
            output.note_value(),
            Some(output.memo().clone()),
        ));
    }
    #[cfg(test)]
    wallet_db_step_done(wallet_db_path, WalletDbStep::RecordReadsDone);

    // The declared outputs are written over the notes the wallet database holds for the same outputs, with
    // the key scope of a change note. The block scan stores each note with the scope it found it with, so
    // a transaction the scan has already stored as mined is stored without its own outputs: its notes keep
    // what the scan stored, and the record only adds the fee where the row has none and marks the spent notes
    // again. The read of the mined height and the store run in one write transaction, so no scan commits
    // between them.
    let txid = tx.txid();
    wallet_db
        .transactionally(|wallet_db| {
            let mined = wallet_db.get_tx_height(txid)?.is_some();
            #[cfg(test)]
            wallet_db_step_done(wallet_db_path, WalletDbStep::RecordHeightRead);
            let (record, outputs) = if mined {
                (SentTxRecord::AlreadyMined, &[][..])
            } else {
                (SentTxRecord::Unmined, &own_outputs[..])
            };
            wallet_db.store_transactions_to_be_sent(&[SentTransaction::new(
                tx,
                time::OffsetDateTime::now_utc(),
                target_height,
                account_id,
                outputs,
                fee_amount,
                &[],
            )])?;
            Ok::<_, zcash_client_sqlite::error::SqliteClientError>(record)
        })
        .map_to_mm(|e| RecordSentTxErr::ShieldedWalletDb(e.to_string()))
}

/// Names the cause of a shortfall that notes committed to a not-yet-scanned transaction explain:
/// the request would have been funded had those notes been free. Any other error, and a shortfall
/// no in-flight spend accounts for, is returned unchanged.
///
/// `in_flight_sat` is only what this process knows; after a restart it is zero and the bare
/// `InsufficientBalance` stands (D39.8.0e).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn explain_shortfall(err: GenTxError, in_flight_sat: u64, decimals: u8) -> GenTxError {
    let locked = big_decimal_from_sat_unsigned(in_flight_sat, decimals);
    match err {
        GenTxError::InsufficientBalance {
            coin,
            available,
            required,
        } if locked > BigDecimal::from(0u8) && &available + &locked >= required => {
            GenTxError::BalanceLockedByUnconfirmedTransaction {
                coin,
                available,
                required,
                locked,
            }
        },
        other => other,
    }
}

/// Whether the chain has passed an in-flight spend's expiry height, so the transaction can never
/// be mined. Mirrors the wallet database's own "unexpired" test (`expiry_height >= target height`,
/// zero meaning it never expires) so that the two release together. With no target height known
/// the spend is kept: releasing early is the unsafe direction.
#[cfg(not(target_arch = "wasm32"))]
fn in_flight_spend_expired(spend: &InFlightSpend, target_height: Option<u32>) -> bool {
    match target_height {
        Some(target) => spend.expiry_height != 0 && spend.expiry_height < target,
        None => false,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod in_flight_tests {
    use super::*;

    const SPEND: InFlightSpend = InFlightSpend {
        value: 1,
        expiry_height: 100,
    };

    /// The wallet database holds the notes while `expiry_height >= target height`; the map must
    /// release on exactly the same boundary or the error would name a spend the database has
    /// already let go of.
    #[test]
    fn an_in_flight_spend_expires_when_the_target_height_passes_its_expiry() {
        assert!(!in_flight_spend_expired(&SPEND, Some(99)));
        assert!(
            !in_flight_spend_expired(&SPEND, Some(100)),
            "can still be mined in block 100"
        );
        assert!(in_flight_spend_expired(&SPEND, Some(101)));
    }

    #[test]
    fn an_in_flight_spend_is_kept_when_no_height_is_known() {
        assert!(!in_flight_spend_expired(&SPEND, None));
    }

    #[test]
    fn a_spend_with_no_expiry_never_expires() {
        let never = InFlightSpend {
            value: 1,
            expiry_height: 0,
        };
        assert!(!in_flight_spend_expired(&never, Some(u32::MAX)));
    }
}

/// Why a shielded transaction is not broadcast again: the block scan has already stored it as mined.
/// A row with no mined height (a recorded broadcast not yet scanned, or one a reorg rewound) is never
/// refused: sending the bytes again is the remedy for a dropped or rewound transaction.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RebroadcastRefusal {
    /// The block scan has seen the transaction, at `height`.
    Mined { coin: String, txid: H256Json, height: u32 },
}

#[cfg(not(target_arch = "wasm32"))]
impl fmt::Display for RebroadcastRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RebroadcastRefusal::Mined { coin, txid, height } => write!(
                f,
                "{coin}: transaction {txid:?} is already known to this wallet and is mined in block {height}; \
                 it is not sent again"
            ),
        }
    }
}

/// Decides whether `tx_bytes` must not be broadcast because the wallet database holds the transaction
/// as mined. `None` (broadcast as usual) for bytes that do not parse, for a transaction with no
/// Sapling spend, for a transaction the database does not know or holds unmined, and when the lookup
/// fails: a database problem never blocks a broadcast.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn rebroadcast_refusal(
    ticker: &str,
    history: &ZCoinShieldedHistory,
    tx_bytes: &[u8],
) -> Option<RebroadcastRefusal> {
    let tx = z_tx_read::read_tx(tx_bytes).ok()?;
    if !tx
        .sapling_bundle()
        .is_some_and(|bundle| !bundle.shielded_spends().is_empty())
    {
        return None;
    }
    let txid = z_tx_read::txid_display(&tx);
    match history.known_transaction(tx.txid().as_ref()) {
        Ok(Some(z_coin_wallet_db::KnownTransaction {
            mined_height: Some(height),
        })) => Some(RebroadcastRefusal::Mined {
            coin: ticker.to_owned(),
            txid,
            height,
        }),
        Ok(_) => None,
        Err(e) => {
            log::debug!("ZCoin {ticker}: could not look up transaction {txid:?} before broadcasting it: {e}");
            None
        },
    }
}

/// Records raw transaction bytes the backend has accepted, deriving everything from the bytes.
///
/// `Ok(Some(tx))` when `tx` is recorded as unmined, so the notes it spends wait for its block. `Ok(None)` when
/// the bytes are not a transaction that spends Sapling notes (nothing to record), and when the block scan had
/// already stored the transaction as mined: it is recorded without its outputs to the wallet
/// ([`SentTxRecord::AlreadyMined`]) and nothing waits for its block.
/// A transaction that spends none of this wallet's notes is recorded harmlessly: the wallet
/// database matches spends to its own notes by nullifier and ignores the rest.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn record_broadcast_in_wallet_db(
    wallet_db_path: &Path,
    params: &ZcoinConsensusParams,
    tx_bytes: &[u8],
) -> Result<Option<ZTransaction>, String> {
    // The backend accepted bytes we cannot read: not a shielded transaction of ours.
    let Ok(tx) = z_tx_read::read_tx(tx_bytes) else {
        return Ok(None);
    };
    if !tx
        .sapling_bundle()
        .is_some_and(|bundle| !bundle.shielded_spends().is_empty())
    {
        return Ok(None);
    }
    let fee_sat = broadcast_fee_sat(&tx).ok_or_else(|| {
        format!(
            "transaction {:?} spends shielded notes but its fee cannot be derived from its bytes",
            tx.txid()
        )
    })?;
    match record_sent_in_wallet_db(wallet_db_path, params, &tx, fee_sat).map_err(|e| e.to_string())? {
        SentTxRecord::Unmined => Ok(Some(tx)),
        SentTxRecord::AlreadyMined => Ok(None),
    }
}

/// The fee of a transaction with no transparent inputs, from its bytes alone (R39.6.5g): the sum of the
/// value balances of its shielded bundles -- Sapling, Orchard and Ironwood -- less the transparent
/// outputs it pays. `None` when the transaction has transparent inputs, where the fee would need data
/// the bytes do not carry (their values), or when the arithmetic leaves the range of a fee.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn broadcast_fee_sat(tx: &ZTransaction) -> Option<u64> {
    let mut leaving_shielded = 0i64;
    for balance in [
        tx.sapling_bundle().map(|bundle| i64::from(*bundle.value_balance())),
        tx.orchard_bundle().map(|bundle| i64::from(*bundle.value_balance())),
        tx.ironwood_bundle().map(|bundle| i64::from(*bundle.value_balance())),
    ]
    .into_iter()
    .flatten()
    {
        leaving_shielded = leaving_shielded.checked_add(balance)?;
    }
    let transparent_out = match tx.transparent_bundle() {
        Some(bundle) if !bundle.vin.is_empty() => return None,
        Some(bundle) => bundle.vout.iter().try_fold(0i64, |sum, out| {
            i64::try_from(u64::from(out.value()))
                .ok()
                .and_then(|value| sum.checked_add(value))
        })?,
        None => 0,
    };
    u64::try_from(leaving_shielded.checked_sub(transparent_out)?).ok()
}
