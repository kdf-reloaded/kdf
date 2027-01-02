//! Core EthCoin and EthCoinImpl method implementations, transaction helpers,
//! utility functions, and coin construction.

use super::*;
use crate::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome, RecordedRebroadcast};
// LP-17: bring alloy `Provider` trait into scope so `RootProvider`'s
// inherent + trait methods (`client()`, `get_block_number()`, etc.) are
// callable from the helpers below.
use crate::eth::alloy_compat::transport::NotedFailure;
use crate::eth::eth_logs_window::REORG_MARGIN_BLOCKS;
use crate::eth::eth_nonce_round::RoundEnd;
use crate::hd_wallet::{HDAccountOps, HDWalletCoinOps, HDWalletOps};
use crate::node_url::{host_only, scrub_node_url};
use crate::saved_fee::SaveSignedFee;
use crate::utxo::SIGNED_FEE_NOT_SAVED;
use crate::{ClaimGasStep, CoinWithDerivationMethod, CryptoCtx, KeyPairPolicy};
use alloy::providers::Provider as _;
use crypto::{Bip44DerivationPath, HDPathToCoin};

#[cfg_attr(test, mockable)]
pub async fn make_gas_station_request(url: &str) -> GasStationResult {
    let resp = slurp_url(url)
        .await
        .mm_err(|e| gas_station_error_host_only(GasStationReqErr::from(e), url))?;
    if resp.0 != StatusCode::OK {
        let error = format!("Gas price request failed with status code {}", resp.0);
        return MmError::err(GasStationReqErr::Transport {
            uri: host_only(url),
            error,
        });
    }
    let result: GasStationData = json::from_slice(&resp.2)?;
    Ok(result)
}

/// Makes a gas-station failure name the station host-only (CRD R35.1.14): the `uri` field and every copy of the
/// URL embedded in a lower-layer text are replaced by `scheme://host[:port]`.
pub(crate) fn gas_station_error_host_only(err: GasStationReqErr, url: &str) -> GasStationReqErr {
    match err {
        GasStationReqErr::Transport { error, .. } => GasStationReqErr::Transport {
            uri: host_only(url),
            error: scrub_node_url(&error, url),
        },
        GasStationReqErr::InvalidResponse(error) => GasStationReqErr::InvalidResponse(scrub_node_url(&error, url)),
        GasStationReqErr::Internal(error) => GasStationReqErr::Internal(scrub_node_url(&error, url)),
    }
}

/// The log line for a failed gas-station request; the station is named host-only (CRD R35.1.14).
pub(crate) fn gas_station_failed_text(error: &dyn fmt::Display, url: &str) -> String {
    format!(
        "Error {} on request to gas station url {}",
        scrub_node_url(&error.to_string(), url),
        host_only(url)
    )
}

#[cfg_attr(test, mockable)]
impl EthCoinImpl {
    /// LP-17: returns a clone of the cached alloy
    /// [`super::alloy_compat::KdfProvider`]. The provider wraps an
    /// `Arc`-shared transport so cloning is cheap.
    pub(crate) fn alloy_provider(&self) -> super::alloy_compat::KdfProvider { self.web3.clone() }

    /// Reads the per-coin swap gas-fee policy currently in effect (CRD R35.6).
    pub fn swap_gas_fee_policy(&self) -> SwapGasFeePolicy { *self.swap_gas_fee_policy.lock().unwrap() }

    /// Sets the per-coin swap gas-fee policy (CRD R35.6).
    pub fn set_swap_gas_fee_policy(&self, policy: SwapGasFeePolicy) {
        *self.swap_gas_fee_policy.lock().unwrap() = policy;
    }

    /// Registers an ERC-20 token activated on top of this platform coin so the
    /// V2 activation result can later report its balance (CRD §35.1.3).
    pub fn add_erc20_token_info(&self, ticker: String, info: Erc20TokenInfo) {
        self.erc20_tokens_infos.lock().unwrap().insert(ticker, info);
    }

    /// Returns a snapshot of the ERC-20 tokens registered on this platform coin.
    pub fn get_erc20_tokens_infos(&self) -> std::collections::HashMap<String, Erc20TokenInfo> {
        self.erc20_tokens_infos.lock().unwrap().clone()
    }

    /// Forgets an ERC-20 token registered on this platform coin by [`Self::add_erc20_token_info`].
    pub fn remove_erc20_token_info(&self, ticker: &str) { self.erc20_tokens_infos.lock().unwrap().remove(ticker); }

    /// The address the coin is enabled on.
    pub fn enabled_address(&self) -> Address { self.my_address }

    /// Whether this coin is the native gas coin of an EVM chain (not a token, not TRON).
    pub fn is_evm_platform_coin(&self) -> bool { matches!(self.coin_type, EthCoinType::Eth) }

    /// Whether this coin is TRX or a TRC20 token.
    pub fn is_tron_family(&self) -> bool { matches!(self.coin_type, EthCoinType::Tron | EthCoinType::Trc20 { .. }) }

    /// Whether this coin signs with a hardware wallet.
    pub fn uses_hardware_signer(&self) -> bool {
        #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
        if matches!(self.signer, EthSigner::Trezor(_)) {
            return true;
        }
        false
    }

    /// Whether this coin is derived from a software HD wallet: an HD wallet whose keys the node itself holds.
    /// A hardware-backed coin is never software HD, however it derives its enabled address, because every
    /// signature and address confirmation needs the device.
    pub fn uses_software_hd_wallet(&self) -> bool {
        matches!(self.derivation_method, DerivationMethod::HDWallet(_))
            && !self.uses_hardware_signer()
            && self.hardware_derivation_path().is_none()
    }

    /// The hardware context a hardware-wallet coin was activated with (CRD ch.05 R58a); `None` for a coin that
    /// does not sign with a hardware wallet.
    pub fn activation_hardware_context(&self) -> Option<crypto::HardwareWalletArc> {
        #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
        if let EthSigner::Trezor(signer) = &self.signer {
            return Some(signer.hw_ctx.clone());
        }
        None
    }

    /// The derivation path of the enabled address of a hardware-wallet coin.
    pub fn hardware_derivation_path(&self) -> Option<crypto::DerivationPath> {
        #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
        if let EthSigner::Trezor(signer) = &self.signer {
            return Some(signer.derivation_path.clone());
        }
        None
    }

    /// Returns this coin's own ERC-20 token info (contract address + decimals)
    /// when it is an ERC-20 or TRC20 token coin; `None` for a native platform coin.
    pub fn erc20_token_info(&self) -> Option<Erc20TokenInfo> {
        match &self.coin_type {
            EthCoinType::Erc20 { token_addr, .. } | EthCoinType::Trc20 { token_addr, .. } => Some(Erc20TokenInfo {
                token_addr: *token_addr,
                decimals: self.decimals,
            }),
            _ => None,
        }
    }

    /// Returns the wallet public key as a hex string (informative; used to
    /// populate the V2 activation result address-info records).
    pub fn display_public_key(&self) -> String { format!("0x{:02x}", self.signer.public()) }

    /// The uncompressed secp256k1 public key of the wallet address as reported by the V2 activation
    /// result (CRD R35.1.3): lower-case hex with the leading `04` byte and without a `0x` prefix.
    pub fn activation_public_key(&self) -> String { format!("04{}", hex::encode(self.signer.public().as_ref())) }

    /// Signs `tx` with the local signing key for the offline-then-broadcast
    /// send path used by atomic swaps (`sign_and_send_transaction_impl`). For
    /// the `Local` policy behaviour is identical to the prior
    /// `tx.sign(key_pair.secret(), chain_id)`. Under the MetaMask policy this
    /// path is reached only by swap/HTLC sends and is rejected with
    /// [`EthSignerError::SwapSendUnsupported`] (CRD R47.5.12); the user-facing
    /// `withdraw` delegated-broadcast path does not use this entrypoint — it
    /// routes the final step to the wallet via `eth_sendTransaction` directly in
    /// `withdraw_impl` (CRD R47.5.6).
    pub(crate) fn sign_tx_for_send(&self, tx: UnSignedEthTx) -> Result<SignedEthTx, EthSignerError> {
        match &self.signer {
            EthSigner::Local(key_pair) => Ok(tx.sign(key_pair.secret(), self.chain_id)),
            #[cfg(target_arch = "wasm32")]
            EthSigner::Metamask(_) => Err(EthSignerError::SwapSendUnsupported),
            // CRD R50.24 / R47.5.13: a Trezor device driven only through the
            // interactive withdrawal task cannot satisfy the swap protocol's
            // framework-scheduled, non-interactive HTLC signing. Rejected like
            // MetaMask.
            #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
            EthSigner::Trezor(_) => Err(EthSignerError::SwapSendUnsupported),
        }
    }

    /// Refuses a transaction of EIP-2718 type `tx_type` when the coin's `max_eth_tx_type` cap is lower
    /// (CRD D35.7). The send fails; it is not rebuilt in a lower type. Legacy (type `0`) can never exceed a cap.
    fn ensure_tx_type_within_cap(&self, tx_type: u64) -> Result<(), String> {
        let ctx = MmArc::from_weak(&self.ctx).ok_or_else(|| "The MM context is gone".to_owned())?;
        match self.max_eth_tx_type(&ctx) {
            (Some(max), source) if tx_type > max => ERR!(
                "{}: refusing to sign a type-{} transaction: the maximum transaction type for this coin is {} ({})",
                self.ticker,
                tx_type,
                max,
                match source {
                    TxTypeCapSource::CoinConfig => "max_eth_tx_type of the coin configuration",
                    TxTypeCapSource::AbsentKeyIsZero => "no max_eth_tx_type key, so the default of 0 applies",
                    TxTypeCapSource::Unrestricted => "unrestricted",
                }
            ),
            _ => Ok(()),
        }
    }

    /// Signs an EIP-1559 swap transaction (CRD R35.6A.17) with the same local key and the same
    /// policy gate as [`Self::sign_tx_for_send`]: MetaMask and Trezor reject swap sends in this form
    /// exactly as they do in the legacy form.
    pub(crate) fn sign_eip1559_tx_for_send(&self, tx: Eip1559Transaction) -> Result<SignedEthTx, String> {
        self.ensure_tx_type_within_cap(EIP1559_TX_TYPE)?;
        match &self.signer {
            EthSigner::Local(key_pair) => tx.sign(key_pair.secret()),
            #[cfg(target_arch = "wasm32")]
            EthSigner::Metamask(_) => Err(EthSignerError::SwapSendUnsupported.to_string()),
            #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
            EthSigner::Trezor(_) => Err(EthSignerError::SwapSendUnsupported.to_string()),
        }
    }

    /// Produces an offline-signed raw transaction (no broadcast). Unavailable
    /// under the MetaMask policy (CRD R47.5.7 / R47.5.12): the wallet never
    /// yields a detached, re-broadcastable signed raw transaction. For the
    /// `Local` policy behaviour is identical to the prior offline signing.
    pub(crate) fn sign_raw_tx_offline(&self, tx: UnSignedEthTx) -> Result<SignedEthTx, EthSignerError> {
        match &self.signer {
            EthSigner::Local(key_pair) => Ok(tx.sign(key_pair.secret(), self.chain_id)),
            #[cfg(target_arch = "wasm32")]
            EthSigner::Metamask(_) => Err(EthSignerError::OfflineSigningUnsupported),
            // CRD R50.24 / R47.5.13: a Trezor device never yields a detached,
            // re-broadcastable signed raw transaction. Rejected like MetaMask.
            #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
            EthSigner::Trezor(_) => Err(EthSignerError::OfflineSigningUnsupported),
        }
    }

    /// Gets Transfer events from ERC20 smart contract `addr` between `from_block` and `to_block`
    pub(crate) fn erc20_transfer_events(
        &self,
        contract: Address,
        from_addr: Option<Address>,
        to_addr: Option<Address>,
        from_block: BlockNumber,
        to_block: BlockNumber,
        limit: Option<usize>,
    ) -> Box<dyn Future<Item = Vec<Log>, Error = String> + Send> {
        let contract_event = try_fus!(ERC20_CONTRACT.event("Transfer"));
        let topic0 = Some(vec![contract_event.signature()]);
        let topic1 = from_addr.map(|addr| vec![addr.into()]);
        let topic2 = to_addr.map(|addr| vec![addr.into()]);
        let mut filter = FilterBuilder::default()
            .topics(topic0, topic1, topic2, None)
            .from_block(from_block)
            .to_block(to_block)
            .address(vec![contract]);

        if let Some(l) = limit {
            filter = filter.limit(l);
        }

        // LP-17: route the eth_getLogs request through alloy's
        // `RpcClient` while still deserializing into
        // `web3::types::Log`, so call sites and downstream parsing
        // stay bit-for-bit identical. Wire-level method unchanged.
        let provider = self.alloy_provider();
        let filter = filter.build();
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            assert_send_future(provider.client().request::<_, Vec<Log>>("eth_getLogs", (filter,)))
                .await
                .map_err(|e| ERRL!("{}", e))
        };
        Box::new(fut.boxed().compat())
    }

    /// Gets ETH traces from ETH node between addresses in `from_block` and `to_block`
    pub(crate) fn eth_traces(
        &self,
        from_addr: Vec<Address>,
        to_addr: Vec<Address>,
        from_block: BlockNumber,
        to_block: BlockNumber,
        limit: Option<usize>,
    ) -> Box<dyn Future<Item = Vec<Trace>, Error = String> + Send> {
        let mut filter = TraceFilterBuilder::default()
            .from_address(from_addr)
            .to_address(to_addr)
            .from_block(from_block)
            .to_block(to_block);

        if let Some(l) = limit {
            filter = filter.count(l);
        }

        // LP-17: parity-style trace_filter routed through the alloy
        // `RpcClient`. The wire-level method (`trace_filter`) and the
        // returned `Vec<web3::types::Trace>` shape are unchanged.
        let provider = self.alloy_provider();
        let filter = filter.build();
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            assert_send_future(provider.client().request::<_, Vec<Trace>>("trace_filter", (filter,)))
                .await
                .map_err(|e| ERRL!("{}", e))
        };
        Box::new(fut.boxed().compat())
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn eth_traces_path(&self, ctx: &MmArc) -> PathBuf {
        ctx.dbdir()
            .join("TRANSACTIONS")
            .join(format!("{}_{:#02x}_trace.json", self.ticker, self.my_address))
    }

    /// Load saved ETH traces from local DB
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn load_saved_traces(&self, ctx: &MmArc) -> Option<SavedTraces> {
        let content = gstuff::slurp(&self.eth_traces_path(ctx));
        if content.is_empty() {
            None
        } else {
            match json::from_slice(&content) {
                Ok(t) => Some(t),
                Err(_) => None,
            }
        }
    }

    /// Load saved ETH traces from local DB
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn load_saved_traces(&self, _ctx: &MmArc) -> Option<SavedTraces> {
        common::panic_w("'load_saved_traces' is not implemented in WASM");
        unreachable!()
    }

    /// Store ETH traces to local DB
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn store_eth_traces(&self, ctx: &MmArc, traces: &SavedTraces) {
        let content = json::to_vec(traces).unwrap();
        let tmp_file = format!("{}.tmp", self.eth_traces_path(ctx).display());
        std::fs::write(&tmp_file, content).unwrap();
        std::fs::rename(tmp_file, self.eth_traces_path(ctx)).unwrap();
    }

    /// Store ETH traces to local DB
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn store_eth_traces(&self, _ctx: &MmArc, _traces: &SavedTraces) {
        common::panic_w("'store_eth_traces' is not implemented in WASM");
        unreachable!()
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn erc20_events_path(&self, ctx: &MmArc) -> PathBuf {
        ctx.dbdir()
            .join("TRANSACTIONS")
            .join(format!("{}_{:#02x}_events.json", self.ticker, self.my_address))
    }

    /// Store ERC20 events to local DB
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn store_erc20_events(&self, ctx: &MmArc, events: &SavedErc20Events) {
        let content = json::to_vec(events).unwrap();
        let tmp_file = format!("{}.tmp", self.erc20_events_path(ctx).display());
        std::fs::write(&tmp_file, content).unwrap();
        std::fs::rename(tmp_file, self.erc20_events_path(ctx)).unwrap();
    }

    /// Store ERC20 events to local DB
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn store_erc20_events(&self, _ctx: &MmArc, _events: &SavedErc20Events) {
        common::panic_w("'store_erc20_events' is not implemented in WASM");
        unreachable!()
    }

    /// Load saved ERC20 events from local DB
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn load_saved_erc20_events(&self, ctx: &MmArc) -> Option<SavedErc20Events> {
        let content = gstuff::slurp(&self.erc20_events_path(ctx));
        if content.is_empty() {
            None
        } else {
            match json::from_slice(&content) {
                Ok(t) => Some(t),
                Err(_) => None,
            }
        }
    }

    /// Load saved ERC20 events from local DB
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn load_saved_erc20_events(&self, _ctx: &MmArc) -> Option<SavedErc20Events> {
        common::panic_w("'load_saved_erc20_events' is not implemented in WASM");
        unreachable!()
    }

    /// The id used to differentiate payments on Etomic swap smart contract
    pub(crate) fn etomic_swap_id(&self, time_lock: u32, secret_hash: &[u8]) -> Vec<u8> {
        let mut input = vec![];
        input.extend_from_slice(&time_lock.to_le_bytes());
        input.extend_from_slice(secret_hash);
        sha256(&input).to_vec()
    }

    /// The id used to differentiate payments on Etomic swap V2 smart contracts.
    /// Uses u64 timelock (vs u32 for V1).
    pub(crate) fn etomic_swap_id_v2(&self, time_lock: u64, secret_hash: &[u8]) -> Vec<u8> {
        let mut input = Vec::with_capacity(8 + secret_hash.len());
        input.extend_from_slice(&time_lock.to_le_bytes());
        input.extend_from_slice(secret_hash);
        sha256(&input).to_vec()
    }

    /// The EVM chain id this coin was activated on, when configured.
    pub fn chain_id(&self) -> Option<u64> { self.chain_id }

    /// Returns the token address for contract calls.
    /// ETH → zero address, ERC20 → token contract address.
    pub fn get_token_address(&self) -> Result<Address, String> {
        match &self.coin_type {
            EthCoinType::Eth => Ok(Address::default()),
            EthCoinType::Erc20 { token_addr, .. } => Ok(*token_addr),
            // Native TRX has no token contract; return zero like ETH.
            EthCoinType::Tron => Ok(Address::default()),
            EthCoinType::Trc20 { token_addr, .. } => Ok(*token_addr),
        }
    }

    pub(crate) fn estimate_gas(&self, req: CallRequest) -> Web3RpcFut<U256> {
        // LP-17: alloy raw RPC replaces `web3.eth().estimate_gas`.
        // Always pass a single argument as old Geth versions reject
        // the optional block tag. Errors are mapped to
        // `Web3RpcError::Transport(_)` (was `web3::Error::Transport`
        // before LP-17 Phase 4); the existing `From<Web3RpcError>`
        // conversions on `WithdrawError`/`TradePreimageError` keep
        // call-site `?` propagation working.
        //
        // CRD ch.56 R5: a node's "fee cap below the block base fee" rejection is the typed
        // `Web3RpcError::FeeCapBelowBaseFee`, see `node_error`.
        let provider = self.alloy_provider();
        let (ctx, chain) = (self.ctx.clone(), self.gas_price_chain());
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            assert_send_future(provider.client().request::<_, U256>("eth_estimateGas", (req,)))
                .await
                .map_to_mm(|e| node_error(&ctx, &chain, e.to_string()))
        };
        Box::new(fut.boxed().compat())
    }

    /// Gets `ReceiverSpent` events from etomic swap smart contract since `from_block`
    pub(crate) fn spend_events(
        &self,
        swap_contract_address: Address,
        from_block: u64,
        to_block: u64,
    ) -> Box<dyn Future<Item = Vec<Log>, Error = String> + Send> {
        let topic = try_fus!(SWAP_CONTRACT.event("ReceiverSpent")).signature();

        // CRD ch.17 R17.8.1: the range is searched in windows of at most `W` blocks.
        let querier = self.logs_querier();
        Box::new(
            querier
                .get_logs(topic, swap_contract_address, from_block, to_block)
                .boxed()
                .compat(),
        )
    }

    /// Gets `SenderRefunded` events from etomic swap smart contract since `from_block`
    pub(crate) fn refund_events(
        &self,
        swap_contract_address: Address,
        from_block: u64,
        to_block: u64,
    ) -> Box<dyn Future<Item = Vec<Log>, Error = String> + Send> {
        let topic = try_fus!(SWAP_CONTRACT.event("SenderRefunded")).signature();

        // CRD ch.17 R17.8.1: the range is searched in windows of at most `W` blocks.
        let querier = self.logs_querier();
        Box::new(
            querier
                .get_logs(topic, swap_contract_address, from_block, to_block)
                .boxed()
                .compat(),
        )
    }

    /// Try to parse address from string.
    ///
    /// A TRON coin takes both forms of CRD ch.21 R-AD1 (Base58Check and the 21-byte hex wire form); every other
    /// coin takes the EVM form only.
    pub fn address_from_str(&self, address: &str) -> Result<Address, String> {
        if matches!(self.coin_type, EthCoinType::Tron | EthCoinType::Trc20 { .. }) {
            return crate::eth::tron::TronAddress::parse(address)
                .map(|parsed| parsed.to_evm_address())
                .map_err(|e| e.to_string());
        }
        self.evm_address_from_str(address)
    }

    /// Parses an address in the EVM `0x` form only, whatever the coin type. Message verification uses it, so that
    /// `verify_message` of a TRX or TRC20 coin behaves as it always did and never reads a TRON address with the EVM
    /// message scheme.
    pub(crate) fn evm_address_from_str(&self, address: &str) -> Result<Address, String> {
        Ok(try_s!(valid_addr_from_str(address)))
    }

    pub(crate) fn call_request_from(
        &self,
        from: Address,
        to: Address,
        value: Option<U256>,
        data: Option<Bytes>,
    ) -> Web3RpcFut<Bytes> {
        let request = CallRequest {
            from: Some(from),
            to,
            gas: None,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            value,
            data,
        };

        let provider = self.alloy_provider();
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            assert_send_future(
                provider
                    .client()
                    .request::<_, Bytes>("eth_call", (request, BlockNumber::Latest)),
            )
            .await
            .map_err(|e| MmError::new(Web3RpcError::Transport(e.to_string())))
        };
        Box::new(fut.boxed().compat())
    }
}

pub async fn get_raw_transaction_impl(coin: EthCoin, req: RawTransactionRequest) -> RawTransactionResult {
    // LP-17: alloy `Provider::get_transaction_by_hash` replaces
    // `web3.eth().transaction(...)`. The fetched alloy `Transaction`
    // is round-tripped through `signed_tx_from_alloy_tx` to keep the
    // legacy `SignedEthTx` shape (and therefore the same RLP
    // encoding in `tx_hex`) bit-for-bit unchanged.
    use crate::eth::alloy_compat::assert_send_future;
    use alloy::providers::Provider;

    // A TRX or TRC20 coin is refused before any node request (CRD ch.21 D7): its alloy provider is a placeholder
    // over TRON nodes, which do not serve EVM JSON-RPC.
    if coin.is_tron_family() {
        return MmError::err(RawTransactionError::NotImplemented {
            coin: coin.ticker.clone(),
        });
    }

    let tx = match req.tx_hash.strip_prefix("0x") {
        Some(tx) => tx,
        None => &req.tx_hash,
    };
    let hash = H256::from_str(tx).map_to_mm(|e| RawTransactionError::InvalidHashError(e.to_string()))?;
    let provider = coin.alloy_provider();
    let alloy_hash = alloy::primitives::B256::from_slice(&hash.0);
    let alloy_tx = assert_send_future(provider.get_transaction_by_hash(alloy_hash))
        .await
        .map_err(|e| RawTransactionError::Transport(e.to_string()))?;
    let alloy_tx = alloy_tx.or_mm_err(|| RawTransactionError::HashNotExist(req.tx_hash))?;
    let raw = signed_tx_from_alloy_tx(alloy_tx).map_to_mm(RawTransactionError::InternalError)?;
    Ok(RawTransactionRes {
        tx_json: None,
        tx_hex: BytesJson(rlp::encode(&raw)),
    })
}

/// The request-independent check of an EVM-family withdraw: every coin type of the family takes `withdraw`.
///
/// TRX and TRC20 are in the family for `task::withdraw` (CRD ch.21 R21.10B.7 "Routes"): `withdraw_impl` routes
/// them to the TRON pipeline. The hardware refusal of CRD ch.49 R49.9 stays in front of this check on the Trezor
/// path (`ensure_trezor_withdraw_supported`), and the MetaMask refusal in `withdraw_impl`.
pub(crate) fn validate_evm_withdraw_request(coin: &EthCoin, _req: &WithdrawRequest) -> MmResult<(), WithdrawError> {
    match coin.coin_type {
        EthCoinType::Eth | EthCoinType::Erc20 { .. } | EthCoinType::Tron | EthCoinType::Trc20 { .. } => Ok(()),
    }
}

pub(crate) struct EvmWithdrawSender {
    address: Address,
    key_pair: Option<KeyPair>,
}

impl EvmWithdrawSender {
    pub(crate) fn address(&self) -> Address { self.address }

    /// The activated address of `coin`, signed with the coin's own key: the sender of a withdraw without `from`.
    pub(crate) fn activated(coin: &EthCoin) -> Self {
        EvmWithdrawSender {
            address: coin.my_address,
            key_pair: None,
        }
    }

    /// The secret that signs for this sender: the derived key of an HD `from`, else the coin's own local key.
    pub(crate) fn local_secret<'a>(&'a self, coin: &'a EthCoin) -> Option<&'a mm2_eth::keys::Secret> {
        match &self.key_pair {
            Some(key_pair) => Some(key_pair.secret()),
            None => coin.signer.local_secret(),
        }
    }

    fn checksum_address(&self) -> String { checksum_address(&format!("{:#02x}", self.address)) }

    fn sign_tx(&self, coin: &EthCoin, tx: UnSignedEthTx) -> Result<SignedEthTx, EthSignerError> {
        match self.key_pair {
            Some(ref key_pair) => Ok(tx.sign(key_pair.secret(), coin.chain_id)),
            None => coin.sign_tx_for_send(tx),
        }
    }
}

pub(crate) async fn resolve_evm_withdraw_sender(
    ctx: &MmArc,
    coin: &EthCoin,
    req: &WithdrawRequest,
) -> MmResult<EvmWithdrawSender, WithdrawError> {
    let from = match req.from.clone() {
        Some(from) => from,
        None => {
            return Ok(EvmWithdrawSender {
                address: coin.my_address,
                key_pair: None,
            })
        },
    };

    let hd_wallet = match coin.derivation_method() {
        DerivationMethod::Iguana(_) => {
            let error = "'from' is not supported if the EVM coin is initialized with a single private key";
            return MmError::err(WithdrawError::UnexpectedFromAddress(error.to_owned()));
        },
        DerivationMethod::HDWallet(hd_wallet) => hd_wallet,
    };

    let crate::HDAddressId {
        account_id,
        chain,
        address_id,
    } = match from {
        crate::WithdrawFrom::AddressId(id) => id,
        crate::WithdrawFrom::DerivationPath { derivation_path } => {
            let derivation_path = Bip44DerivationPath::from_str(&derivation_path)
                .map_to_mm(|e| WithdrawError::UnexpectedFromAddress(format!("{:?}", e)))?;
            let coin_type = derivation_path.coin_type();
            let expected_coin_type = hd_wallet.coin_type();
            if coin_type != expected_coin_type {
                let error = format!(
                    "Derivation path '{}' must have '{}' coin type",
                    derivation_path, expected_coin_type
                );
                return MmError::err(WithdrawError::UnexpectedFromAddress(error));
            }
            crate::HDAddressId::from(derivation_path)
        },
    };

    let hd_account = hd_wallet
        .get_account(account_id)
        .await
        .or_mm_err(|| WithdrawError::UnknownAccount { account_id })?;
    let is_address_activated = hd_account
        .is_address_activated(chain, address_id)
        .mm_err(|e| WithdrawError::UnexpectedFromAddress(e.to_string()))?;
    let hd_address = coin
        .derive_address(&hd_account, chain, address_id)
        .mm_err(|e| WithdrawError::UnexpectedFromAddress(e.to_string()))?;
    if !is_address_activated {
        // A TRON address is shown in base58check (CRD ch.21 §21.5); the EVM text keeps its form.
        let shown = if coin.is_tron_family() {
            coin.hd_address_string(&hd_address.address)
        } else {
            hd_address.address.to_string()
        };
        let error = format!("'{}' address is not activated", shown);
        return MmError::err(WithdrawError::UnexpectedFromAddress(error));
    }

    let crypto_ctx = CryptoCtx::from_ctx(ctx).mm_err(|e| WithdrawError::InternalError(e.to_string()))?;
    let global_hd = match crypto_ctx.key_pair_policy() {
        KeyPairPolicy::GlobalHDAccount(global_hd) => global_hd,
        KeyPairPolicy::Iguana => {
            let error = "EVM withdrawal with explicit 'from' requires a software-HD wallet";
            return MmError::err(WithdrawError::UnexpectedFromAddress(error.to_owned()));
        },
    };
    let secret = global_hd
        .derive_secp256k1_secret(&hd_address.derivation_path)
        .mm_err(|e| WithdrawError::InternalError(e.to_string()))?;
    let key_pair =
        KeyPair::from_secret_slice(secret.as_slice()).map_to_mm(|e| WithdrawError::InternalError(e.to_string()))?;
    if key_pair.address() != hd_address.address {
        let error = format!(
            "Derived signer address '{:#02x}' does not match selected HD address '{:#02x}'",
            key_pair.address(),
            hd_address.address
        );
        return MmError::err(WithdrawError::InternalError(error));
    }

    Ok(EvmWithdrawSender {
        address: hd_address.address,
        key_pair: Some(key_pair),
    })
}

/// Resolves the sender of a withdraw whose `from` selects an address of the platform's HD wallet. `coin` may be a
/// token or its platform: a token is resolved through its platform coin. `req.from` selects the address in the
/// platform's HD wallet, and the key is derived from the software HD wallet.
///
/// # Errors
///
/// [`WithdrawError::InternalError`] when the platform of a token cannot be found; otherwise the errors of
/// [`resolve_evm_withdraw_sender`].
pub(crate) async fn resolve_withdraw_sender_in_platform_wallet(
    ctx: &MmArc,
    coin: &EthCoin,
    req: &WithdrawRequest,
) -> MmResult<EvmWithdrawSender, WithdrawError> {
    let wallet_coin = coin.hd_serving_coin().await.map_to_mm(WithdrawError::InternalError)?;
    resolve_evm_withdraw_sender(ctx, &wallet_coin, req).await
}

#[cfg_attr(test, mockable)]
pub(crate) fn evm_withdraw_balance(coin: EthCoin, sender: Address) -> BalanceFut<U256> {
    let fut = async move {
        use crate::eth::alloy_compat::assert_send_future;
        match coin.coin_type {
            EthCoinType::Eth => assert_send_future(
                coin.web3
                    .client()
                    .request::<_, U256>("eth_getBalance", (sender, BlockNumber::Latest)),
            )
            .await
            .map_err(|e| MmError::new(BalanceError::Transport(e.to_string()))),
            EthCoinType::Erc20 { ref token_addr, .. } => {
                let function = ERC20_CONTRACT.function("balanceOf")?;
                let data = function.encode_input(&[Token::Address(sender)])?;

                let res = coin
                    .call_request_from(sender, *token_addr, None, Some(data.into()))
                    .compat()
                    .await
                    .mm_err(BalanceError::from)?;
                let decoded = function.decode_output(&res.0)?;
                match decoded[0] {
                    Token::Uint(number) => Ok(number),
                    _ => {
                        let error = format!("Expected U256 as balanceOf result but got {:?}", decoded);
                        MmError::err(BalanceError::InvalidResponse(error))
                    },
                }
            },
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => MmError::err(BalanceError::Internal(
                "TRON balance lookup not wired through EVM withdraw".to_owned(),
            )),
        }
    };
    Box::new(fut.boxed().compat())
}

/// The unsigned EVM withdrawal transaction plus the derived metadata every
/// signing policy needs to assemble the completed `TransactionDetails` (CRD
/// R49.25 / R50.22). Produced by [`build_evm_withdraw_plan`] and consumed by
/// both the software / MetaMask path (`withdraw_impl`) and the Trezor
/// device-signing path (`withdraw_trezor_impl`).
pub(crate) struct EvmWithdrawPlan {
    /// Unsigned legacy EIP-155 transaction ready to be signed for `chain_id`.
    pub(crate) unsigned: UnSignedEthTx,
    /// Recipient address parsed from `req.to` (used for the `to` field and the
    /// self-send `received_by_me` check).
    pub(crate) to_addr: Address,
    /// The transaction's action target: `to_addr` for a native send, or the
    /// token contract for an ERC20 transfer.
    pub(crate) call_addr: Address,
    /// Withdrawn amount in the coin's smallest unit (post max/fee adjustment).
    pub(crate) wei_amount: U256,
    pub(crate) gas: U256,
    pub(crate) gas_price: U256,
    /// Ticker the fee is denominated in (the platform coin for ERC20 tokens).
    pub(crate) fee_coin: String,
}

/// Shared unsigned-transaction construction for an EVM withdrawal, reused by the
/// software / MetaMask path and the Trezor device-signing path. Given the
/// already-resolved `sender_address`, it validates and resolves the recipient,
/// checks the balance, applies max / amount and fee handling, resolves the gas
/// and gas price, holds the nonce lock of the chain and `sender_address` while
/// fetching the nonce, and builds the unsigned legacy EIP-155 transaction. The
/// returned nonce-lock guard must be held by the caller through signing so a
/// concurrent signing site of the same chain and address cannot reuse the
/// selected nonce.
///
/// The nonce is read as every transaction of the coin reads it (CRD ch.35, status
/// note of 2026-12-14 after T35.41, items 2 and 3; `EthCoin::nonce_for_build`):
/// the nonce the nodes agree on, with the wait on a stale round, for
/// `sender_address`. No record is written.
pub(crate) async fn build_evm_withdraw_plan(
    ctx: &MmArc,
    coin: &EthCoin,
    req: &WithdrawRequest,
    sender_address: Address,
) -> MmResult<(EvmWithdrawPlan, NonceLockGuard), WithdrawError> {
    build_evm_withdraw_plan_within(ctx, coin, req, sender_address, BUILD_NONCE_STEP_LIMIT_S).await
}

/// [`build_evm_withdraw_plan`] with the limit of one making of step 1 of the nonce read given, in seconds.
/// Production passes [`BUILD_NONCE_STEP_LIMIT_S`]; a test passes a shorter one.
pub(crate) async fn build_evm_withdraw_plan_within(
    ctx: &MmArc,
    coin: &EthCoin,
    req: &WithdrawRequest,
    sender_address: Address,
    nonce_step_limit_s: f64,
) -> MmResult<(EvmWithdrawPlan, NonceLockGuard), WithdrawError> {
    let to_addr = coin
        .address_from_str(&req.to)
        .map_to_mm(WithdrawError::InvalidAddress)?;
    let my_balance = evm_withdraw_balance(coin.clone(), sender_address)
        .compat()
        .await
        .mm_err(Into::into)?;
    let my_balance_dec = u256_to_big_decimal(my_balance, coin.decimals).mm_err(Into::into)?;

    let (mut wei_amount, dec_amount) = if req.max {
        (my_balance, my_balance_dec.clone())
    } else {
        let wei_amount = wei_from_big_decimal(&req.amount, coin.decimals).mm_err(Into::into)?;
        (wei_amount, req.amount.clone())
    };
    if wei_amount > my_balance {
        return MmError::err(WithdrawError::NotSufficientBalance {
            coin: coin.ticker.clone(),
            available: my_balance_dec.clone(),
            required: dec_amount,
        });
    };
    let (mut eth_value, data, call_addr, fee_coin) = match &coin.coin_type {
        EthCoinType::Eth => (wei_amount, vec![], to_addr, coin.ticker().to_owned()),
        EthCoinType::Erc20 { platform, token_addr } => {
            let function = ERC20_CONTRACT.function("transfer")?;
            let data = function.encode_input(&[Token::Address(to_addr), Token::Uint(wei_amount)])?;
            (0.into(), data, *token_addr, platform.clone())
        },
        // TRON is diverted to the dedicated pipeline before this helper is
        // reached; this arm is unreachable but kept for exhaustiveness.
        EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
            return MmError::err(WithdrawError::InternalError(
                "TRON withdraw must route through tron::withdraw::withdraw_tron".to_owned(),
            ))
        },
    };
    let eth_value_dec = u256_to_big_decimal(eth_value, coin.decimals).mm_err(Into::into)?;

    let (gas, gas_price) = match &req.fee {
        Some(WithdrawFee::EthGas { gas_price, gas }) => {
            let gas_price = wei_from_big_decimal(gas_price, 9).mm_err(Into::into)?;
            (U256::from(*gas), gas_price)
        },
        Some(fee_policy) => {
            let error = format!("Expected 'EthGas' fee type, found {:?}", fee_policy);
            return MmError::err(WithdrawError::InvalidFeePolicy(error));
        },
        None => {
            let gas_price = coin.get_gas_price().compat().await.mm_err(Into::into)?;
            // covering edge case by deducting the standard transfer fee when we want to max withdraw ETH
            let eth_value_for_estimate = if req.max && coin.coin_type == EthCoinType::Eth {
                eth_value - gas_price * U256::from(coin.gas_limit.eth_send_coins)
            } else {
                eth_value
            };
            let estimate_gas_req = CallRequest {
                value: Some(eth_value_for_estimate),
                data: Some(data.clone().into()),
                from: Some(sender_address),
                to: call_addr,
                gas: None,
                // The legacy price is supplied (CRD ch.57 R57.7.3, ch.56 R6): some smart contracts base their
                // logic on gas price, e.g. TUSD: https://github.com/KomodoPlatform/atomicDEX-API/issues/643
                gas_price: None,
                max_fee_per_gas: None,
                max_priority_fee_per_gas: None,
            };
            // TODO Note if the wallet's balance is insufficient to withdraw, then `estimate_gas` may fail with the `Exception` error.
            // TODO Ideally we should determine the case when we have the insufficient balance and return `WithdrawError::NotSufficientBalance`.
            // The withdraw signs with the price that priced the accepted request, which is a fresh one if the
            // first was rejected (CRD ch.56 D5(a)).
            let (gas_limit, fee) = coin
                .estimate_gas_priced(
                    estimate_gas_req,
                    EstimationFeeSource::Legacy,
                    Some(SwapFee::Legacy { gas_price }),
                )
                .await
                .mm_err(WithdrawError::from)?;
            let gas_price = fee.legacy_gas_price().or_mm_err(|| {
                WithdrawError::InternalError("A withdraw gas estimation was priced with a non-legacy fee".to_owned())
            })?;
            (gas_limit, gas_price)
        },
    };
    let total_fee = gas * gas_price;
    let total_fee_dec = u256_to_big_decimal(total_fee, coin.decimals).mm_err(Into::into)?;

    if req.max && coin.coin_type == EthCoinType::Eth {
        if eth_value < total_fee || wei_amount < total_fee {
            return MmError::err(WithdrawError::AmountTooLow {
                amount: eth_value_dec,
                threshold: total_fee_dec,
            });
        }
        eth_value -= total_fee;
        wei_amount -= total_fee;
    };
    let coins_ctx = CoinsContext::from_ctx(ctx).map_to_mm(WithdrawError::InternalError)?;
    let nonce_lock = coins_ctx
        .evm_nonce_locks
        .lock(&coin.nonce_chain(), sender_address, |_start, _now| {
            if ctx.is_stopping() {
                let error = "MM is stopping, aborting withdraw in NONCE_LOCK".to_owned();
                return MmError::err(WithdrawError::InternalError(error));
            }
            Ok(0.5)
        })
        .await?;
    let nonce = coin
        .nonce_for_build(coins_ctx.clone(), sender_address, nonce_step_limit_s)
        .compat()
        .await
        .map_to_mm(WithdrawError::Transport)?;
    let unsigned = UnSignedEthTx {
        nonce,
        value: eth_value,
        action: Action::Call(call_addr),
        data,
        gas,
        gas_price,
    };

    Ok((
        EvmWithdrawPlan {
            unsigned,
            to_addr,
            call_addr,
            wei_amount,
            gas,
            gas_price,
            fee_coin,
        },
        nonce_lock,
    ))
}

/// Assemble the completed `TransactionDetails` from a withdrawal plan and the
/// final signed-transaction bytes / hash. Shared by the software path and the
/// Trezor path so both emit the identical completed-payload field set (CRD
/// R49.25 / R50.22 / R50.23).
pub(crate) fn build_evm_withdraw_details(
    coin: &EthCoin,
    plan: &EvmWithdrawPlan,
    from_checksum: String,
    from_addr: Address,
    tx_hex: BytesJson,
    tx_hash: String,
) -> MmResult<TransactionDetails, WithdrawError> {
    let amount_decimal = u256_to_big_decimal(plan.wei_amount, coin.decimals).mm_err(Into::into)?;
    let mut spent_by_me = amount_decimal.clone();
    let received_by_me = if plan.to_addr == from_addr {
        amount_decimal.clone()
    } else {
        0.into()
    };
    let fee_details = EthTxFeeDetails::new(plan.gas, plan.gas_price, &plan.fee_coin).mm_err(Into::into)?;
    if coin.coin_type == EthCoinType::Eth {
        spent_by_me += &fee_details.total_fee;
    }
    Ok(TransactionDetails {
        unsigned: None,
        tx_json: None,
        to: vec![checksum_address(&format!("{:#02x}", plan.to_addr))],
        from: vec![from_checksum],
        total_amount: amount_decimal,
        my_balance_change: &received_by_me - &spent_by_me,
        spent_by_me,
        received_by_me,
        tx_hex,
        tx_hash,
        block_height: 0,
        fee_details: Some(fee_details.into()),
        coin: coin.ticker.clone(),
        internal_id: vec![].into(),
        timestamp: now_ms() / 1000,
        kmd_rewards: None,
        transaction_type: Default::default(),
        memo: None,
    })
}

pub async fn withdraw_impl(ctx: MmArc, coin: EthCoin, req: WithdrawRequest) -> WithdrawResult {
    withdraw_impl_with_progress(ctx, coin, req, None).await
}

/// [`withdraw_impl`] for the task that `progress` is the handle of. Only the TRON gasless rail reports phases of
/// its own to it (CRD ch.63 §63.3.6).
pub(crate) async fn withdraw_impl_with_progress(
    ctx: MmArc,
    coin: EthCoin,
    req: WithdrawRequest,
    progress: Option<&crate::rpc_command::init_withdraw::WithdrawTaskHandle>,
) -> WithdrawResult {
    // TRON uses a dedicated pipeline: its transaction format, address
    // encoding, signing digest and fee model all differ from the EVM flow.
    if matches!(coin.coin_type, EthCoinType::Tron | EthCoinType::Trc20 { .. }) {
        // CRD R47.5.6a: the non-EVM-keypair TRON family is rejected under the
        // MetaMask signing policy as an unsupported withdraw. The delegated
        // sign-and-broadcast model (`eth_sendTransaction`, R47.5.6) is EVM-only
        // and cannot drive TRON's distinct transaction format/signing digest,
        // and the framework holds no local TRON secret under MetaMask. (TRON is
        // not activated under the MetaMask policy in practice, so this is a
        // defensive early rejection rather than a reachable runtime path.)
        #[cfg(target_arch = "wasm32")]
        if matches!(coin.signer, EthSigner::Metamask(_)) {
            return MmError::err(WithdrawError::UnsupportedError(
                "Unsupported under the MetaMask signing policy: TRON withdraw is not supported under the MetaMask \
                 signing policy"
                    .to_owned(),
            ));
        }
        // The sender is the activated address, or the HD address a `from` selects (CRD ch.47 `from`, ch.21
        // R21.10B.4); both resolve before any node request.
        let sender = if req.from.is_some() {
            resolve_withdraw_sender_in_platform_wallet(&ctx, &coin, &req).await?
        } else {
            EvmWithdrawSender::activated(&coin)
        };
        return crate::eth::tron::withdraw::withdraw_tron_with_progress(coin, req, sender, progress).await;
    }

    validate_evm_withdraw_request(&coin, &req)?;
    // A token's `from` selects an address of its platform's HD wallet (CRD ch.49 R49.34); the token carries the
    // enabled address only.
    let sender = if req.from.is_some() && matches!(coin.coin_type, EthCoinType::Erc20 { .. }) {
        resolve_withdraw_sender_in_platform_wallet(&ctx, &coin, &req).await?
    } else {
        resolve_evm_withdraw_sender(&ctx, &coin, &req).await?
    };
    let (plan, _nonce_lock) = build_evm_withdraw_plan(&ctx, &coin, &req, sender.address).await?;

    // CRD R47.5.6/R47.5.7 -- delegated sign-and-broadcast under the MetaMask
    // policy. Unlike the Local (Iguana) path below -- which signs `tx` offline
    // and returns re-broadcastable raw bytes for a later `send_raw_transaction`
    // -- under MetaMask the framework holds no key: it hands the unsigned
    // EIP-1193 transaction object to the wallet, which SIGNS AND BROADCASTS it
    // immediately and returns only a transaction hash. There is therefore no
    // separate broadcast step and NO detached, re-broadcastable raw signed
    // bytes exist; `tx_hex` is deliberately left empty (the framework must not
    // fabricate signed bytes).
    #[cfg(target_arch = "wasm32")]
    if let EthSigner::Metamask(metamask_arc) = &coin.signer {
        // CRD R47.5.9 -- re-read the wallet's currently-active account and verify
        // it still matches the activated account BEFORE any signing/broadcast
        // request, so the wrong account is never asked to sign.
        metamask_arc
            .check_active_eth_account()
            .await
            .mm_err(|e| WithdrawError::Transport(e.to_string()))?;

        // CRD R47.5.10 -- ensure the wallet's active chain matches the coin's
        // EIP-155 chain (requesting a switch otherwise) before broadcasting.
        if let Some(coin_chain_id) = coin.chain_id {
            metamask_arc
                .ensure_active_chain(coin_chain_id)
                .await
                .mm_err(|e| WithdrawError::Transport(e.to_string()))?;
        }

        // CRD R47.5.8 -- build the EIP-1193 transaction object. `from` is the
        // activated (connected) account; `to`/`value`/`gas`/`gasPrice` reuse the
        // exact fields the local path computed above. The wallet owns the nonce
        // for delegated broadcast, so `nonce` is intentionally omitted (the
        // framework's computed `tx.nonce` is consumed only by the local path).
        let mut tx_object = serde_json::json!({
            "from": format!("{:#x}", sender.address),
            "to": format!("{:#x}", plan.call_addr),
            "value": format!("{:#x}", plan.unsigned.value),
            "gas": format!("{:#x}", plan.gas),
            "gasPrice": format!("{:#x}", plan.gas_price),
        });
        if !plan.unsigned.data.is_empty() {
            tx_object["data"] = serde_json::json!(format!("0x{}", hex::encode(&plan.unsigned.data)));
        }

        let sent = metamask_arc.eth_send_transaction(tx_object).await;
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: a send through an external signer drops the cached
        // reads of the platform after the attempt, whatever its outcome.
        coin.drop_cached_reads();
        let tx_hash = sent.mm_err(|e| WithdrawError::Transport(e.to_string()))?;

        // CRD R47.5.6a -- best-effort `tx_hex`. The wallet already broadcast the
        // transaction (R47.5.6), so no detached, re-broadcastable raw signed
        // bytes were produced by the framework. To still populate `tx_hex` when
        // possible, poll the node for a bounded window for the broadcast tx to
        // appear; if found, round-trip the returned web3/alloy `Transaction`
        // through `signed_tx_from_alloy_tx` (the same helper `get_raw_transaction`
        // uses, preserving the legacy `SignedEthTx` RLP shape) and rlp-encode it.
        // If the tx has not appeared before the deadline, leave `tx_hex` empty
        // (current behaviour) -- withdraw does NOT fail on a poll timeout since
        // the broadcast already succeeded.
        let tx_hex: BytesJson = {
            use crate::eth::alloy_compat::assert_send_future;
            use alloy::providers::Provider;

            let mut found = BytesJson::from(Vec::new());
            if let Ok(hash) = H256::from_str(tx_hash.trim_start_matches("0x")) {
                let alloy_hash = alloy::primitives::B256::from_slice(&hash.0);
                let provider = coin.alloy_provider();
                // ~12s overall best-effort window; each attempt is capped so a
                // hung lookup cannot stall past the deadline.
                let deadline_ms = now_ms() + 12_000;
                while now_ms() < deadline_ms {
                    let lookup = Box::pin(assert_send_future(provider.get_transaction_by_hash(alloy_hash)));
                    match select(lookup, Timer::sleep(3.)).await {
                        Either::Left((Ok(Some(alloy_tx)), _)) => {
                            if let Ok(signed) = signed_tx_from_alloy_tx(alloy_tx) {
                                found = BytesJson(rlp::encode(&signed).to_vec());
                            }
                            break;
                        },
                        // Not yet mined / not yet visible / transient transport
                        // error: brief backoff, then retry until the deadline.
                        Either::Left((_, _)) => Timer::sleep(1.).await,
                        // Per-attempt timeout: loop re-checks the overall deadline.
                        Either::Right(_) => {},
                    }
                }
            }
            found
        };

        // CRD R47.5.6/R47.5.6a/R47.5.7: already broadcast by the wallet, so no
        // detached re-broadcastable bytes exist; `tx_hex` is filled best-effort
        // from the node above and is empty if the tx had not yet appeared within
        // the poll window.
        return build_evm_withdraw_details(
            &coin,
            &plan,
            sender.checksum_address(),
            sender.address,
            tx_hex,
            tx_hash.trim_start_matches("0x").to_lowercase(),
        );
    }

    let signed = sender
        .sign_tx(&coin, plan.unsigned.clone())
        .map_to_mm(|e| WithdrawError::InternalError(e.to_string()))?;
    let bytes = rlp::encode(&signed);
    build_evm_withdraw_details(
        &coin,
        &plan,
        sender.checksum_address(),
        sender.address,
        bytes.into(),
        format!("{:02x}", signed.tx_hash()),
    )
}

/// Signs the EVM transaction that `args` describes with the key of `coin` and returns its bytes; nothing is
/// broadcast.
///
/// The nonce is read as every transaction of the coin reads it (CRD ch.35, status note of 2026-12-14 after T35.41,
/// items 2 and 3; `EthCoin::nonce_for_build`): the nonce the nodes agree on, with the wait on a stale round, for
/// the coin's own address. The lock of the chain and that address is held for the read and the signing. No record
/// is written.
pub async fn sign_raw_eth_tx_impl(coin: EthCoin, args: SignRawTransactionRequest) -> RawTransactionResult {
    sign_raw_eth_tx_within(coin, args, BUILD_NONCE_STEP_LIMIT_S).await
}

/// [`sign_raw_eth_tx_impl`] with the limit of one making of step 1 of the nonce read given, in seconds. Production
/// passes [`BUILD_NONCE_STEP_LIMIT_S`]; a test passes a shorter one.
pub(crate) async fn sign_raw_eth_tx_within(
    coin: EthCoin,
    args: SignRawTransactionRequest,
    nonce_step_limit_s: f64,
) -> RawTransactionResult {
    // A TRX or TRC20 coin is refused before the nonce is asked for (CRD ch.21 D7): the request describes an EVM
    // transaction, and the coin has no EVM node to read a nonce from.
    if coin.is_tron_family() {
        return MmError::err(RawTransactionError::NotImplemented {
            coin: coin.ticker.clone(),
        });
    }

    let eth_args = match &args.tx {
        SignRawTransactionEnum::ETH(params) => params,
        _ => return MmError::err(RawTransactionError::InvalidParam("ETH type expected".to_string())),
    };

    let value = wei_from_big_decimal(eth_args.value.as_ref().unwrap_or(&BigDecimal::from(0)), coin.decimals)
        .mm_err(|e| RawTransactionError::InvalidParam(e.to_string()))?;

    let action = if let Some(to) = &eth_args.to {
        Action::Call(Address::from_str(to).map_to_mm(|e| RawTransactionError::InvalidParam(e.to_string()))?)
    } else {
        Action::Create
    };

    let data = hex::decode(eth_args.data.as_deref().unwrap_or(""))
        .map_to_mm(|e| RawTransactionError::DecodeError(e.to_string()))?;

    let gas_price =
        wei_from_big_decimal(&eth_args.gas_price, 9).mm_err(|e| RawTransactionError::InvalidParam(e.to_string()))?;
    let gas_limit = U256::from(eth_args.gas_limit);

    let ctx = MmArc::from_weak(&coin.ctx).or_mm_err(|| RawTransactionError::InternalError("No context".to_owned()))?;
    let coins_ctx = CoinsContext::from_ctx(&ctx).map_to_mm(RawTransactionError::InternalError)?;
    // The guard is held to the end of the function: over the read of the nonce and the signing.
    let _nonce_lock = coins_ctx
        .evm_nonce_locks
        .lock(&coin.nonce_chain(), coin.my_address, |_start, _now| {
            if ctx.is_stopping() {
                let error = "MM is stopping, aborting sign_raw_transaction in NONCE_LOCK".to_owned();
                return MmError::err(RawTransactionError::InternalError(error));
            }
            Ok(0.5)
        })
        .await?;
    let nonce = coin
        .nonce_for_build(coins_ctx.clone(), coin.my_address, nonce_step_limit_s)
        .compat()
        .await
        .map_to_mm(RawTransactionError::Transport)?;

    let tx = UnSignedEthTx {
        nonce,
        value,
        action,
        data,
        gas: gas_limit,
        gas_price,
    };

    let signed = coin
        .sign_raw_tx_offline(tx)
        .map_to_mm(|e| RawTransactionError::SigningError(e.to_string()))?;
    let bytes = rlp::encode(&signed);

    Ok(RawTransactionRes {
        tx_json: None,
        tx_hex: BytesJson::from(bytes.to_vec()),
    })
}

/// Names an EIP-2718 transaction type byte for diagnostics.
fn eip2718_type_name(type_byte: u8) -> &'static str {
    match type_byte {
        0x01 => "EIP-2930",
        0x02 => "EIP-1559",
        0x03 => "EIP-4844",
        0x04 => "EIP-7702",
        _ => "unknown type",
    }
}

/// Decodes a signed transaction: legacy (EIP-155), EIP-2930 or EIP-1559.
///
/// Other EIP-2718 types (EIP-4844, EIP-7702, unknown) are rejected with an error naming the type.
/// A payload that is not a transaction at all fails with its length and a short prefix, so the two
/// cases are distinguishable on sight.
pub fn signed_eth_tx_from_bytes(bytes: &[u8]) -> Result<SignedEthTx, String> {
    const PREFIX_LEN: usize = 10;
    // Types 1 (EIP-2930) and 2 (EIP-1559) are decoded; every other EIP-2718 type is rejected with a
    // precise error rather than a bare RLP failure.
    if let Some(&type_byte) = bytes.first().filter(|b| (0x03..=0x7f).contains(*b)) {
        return ERR!(
            "typed EIP-2718 transaction (type 0x{:02x}, {}) is not supported, only legacy, EIP-2930 and EIP-1559 transactions can be decoded; payload length {} bytes",
            type_byte,
            eip2718_type_name(type_byte),
            bytes.len()
        );
    }
    let tx: UnverifiedTransaction = rlp::decode(bytes).map_err(|e| {
        let prefix = &bytes[..bytes.len().min(PREFIX_LEN)];
        format!(
            "cannot decode payload as a legacy, EIP-2930 or EIP-1559 transaction: {}; payload length {} bytes, first {} bytes 0x{}",
            e,
            bytes.len(),
            prefix.len(),
            hex::encode(prefix)
        )
    })?;
    let signed = try_s!(SignedEthTx::new(tx));
    Ok(signed)
}

/// Resolved pricing of a swap transaction; the variant fixes the serialized form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SwapFee {
    /// A single gas price: the untyped EIP-155 legacy form.
    Legacy { gas_price: U256 },
    /// An EIP-1559 fee pair in wei: the type `0x02` form.
    Eip1559 {
        chain_id: u64,
        max_fee_per_gas: U256,
        max_priority_fee_per_gas: U256,
    },
}

/// The EIP-2718 type byte of an EIP-1559 transaction.
const EIP1559_TX_TYPE: u64 = 2;

/// A swap transaction in the serialized form chosen by the swap gas-fee policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SwapTx {
    /// Untyped EIP-155 legacy transaction with a single gas price (`SwapGasFeePolicy::Legacy`).
    Legacy(UnSignedEthTx),
    /// EIP-1559 (type `0x02`) transaction (`Low` / `Medium` / `High`).
    Eip1559(Eip1559Transaction),
}

impl SwapTx {
    pub(crate) fn new(fee: SwapFee, nonce: U256, gas: U256, action: Action, value: U256, data: Vec<u8>) -> SwapTx {
        match fee {
            SwapFee::Legacy { gas_price } => SwapTx::Legacy(UnSignedEthTx {
                nonce,
                gas_price,
                gas,
                action,
                value,
                data,
            }),
            SwapFee::Eip1559 {
                chain_id,
                max_fee_per_gas,
                max_priority_fee_per_gas,
            } => SwapTx::Eip1559(Eip1559Transaction {
                chain_id,
                nonce,
                max_priority_fee_per_gas,
                max_fee_per_gas,
                gas,
                action,
                value,
                data,
            }),
        }
    }
}

/// The EIP-1559 fee pair of the policy's tier taken from an EIP-1559 fee estimate -- the same
/// estimate the fee-estimation RPC and streamer expose, so there is one tier definition
/// (`Low` -> `estimate.low`, `Medium` -> `estimate.medium`, `High` -> `estimate.high`). `Legacy` has
/// no tier and is rejected: it is priced by `get_gas_price`.
pub(crate) fn eip1559_swap_fee(
    policy: SwapGasFeePolicy,
    chain_id: u64,
    estimate: &fee_estimation::eip1559::FeePerGasEstimated,
) -> Result<SwapFee, String> {
    let level = match policy {
        SwapGasFeePolicy::Legacy => return ERR!("The Legacy swap gas-fee policy has no EIP-1559 tier"),
        SwapGasFeePolicy::Low => &estimate.low,
        SwapGasFeePolicy::Medium => &estimate.medium,
        SwapGasFeePolicy::High => &estimate.high,
    };
    if level.max_fee_per_gas < level.max_priority_fee_per_gas {
        return ERR!(
            "Fee estimate for {:?} is inconsistent: max_fee_per_gas {} < max_priority_fee_per_gas {}",
            policy,
            level.max_fee_per_gas,
            level.max_priority_fee_per_gas
        );
    }
    Ok(SwapFee::Eip1559 {
        chain_id,
        max_fee_per_gas: level.max_fee_per_gas,
        max_priority_fee_per_gas: level.max_priority_fee_per_gas,
    })
}

impl SwapFee {
    /// `request` with exactly the fee fields of this fee and no others (CRD ch.56 R6): both EIP-1559 caps and no
    /// legacy price, or the legacy price alone.
    fn fill(&self, mut request: CallRequest) -> CallRequest {
        let (gas_price, max_fee_per_gas, max_priority_fee_per_gas) = match self {
            SwapFee::Legacy { gas_price } => (Some(*gas_price), None, None),
            SwapFee::Eip1559 {
                max_fee_per_gas,
                max_priority_fee_per_gas,
                ..
            } => (None, Some(*max_fee_per_gas), Some(*max_priority_fee_per_gas)),
        };
        request.gas_price = gas_price;
        request.max_fee_per_gas = max_fee_per_gas;
        request.max_priority_fee_per_gas = max_priority_fee_per_gas;
        request
    }

    /// The legacy gas price, if this is the legacy form.
    pub(crate) fn legacy_gas_price(&self) -> Option<U256> {
        match self {
            SwapFee::Legacy { gas_price } => Some(*gas_price),
            SwapFee::Eip1559 { .. } => None,
        }
    }
}

// ----------------------------------------------------------------------------------------------------------
// CRD ch.56 R5, R6 and D5: the fee fields of a gas-limit estimation and the reaction to a fee-cap rejection.
//
// D5 was decided by the maintainer on 2026-10-30 (Decision AZ). The decided behavior lives in this block and
// nowhere else, so that changing it is a local edit:
// - D5(a), one refresh-and-retry of an estimation: `EthCoin::estimate_gas_priced`;
// - D5(d), discarding the cached gas price of the chain: `discard_cached_gas_price`, called wherever a
//   rejection is classified (`node_error` for an estimation, the broadcast site of
//   `sign_and_send_transaction_priced_impl`);
// - D5(b), no retry or re-sign of a rejected broadcast, and D5(c), no step up of the tier, are the absence of
//   code: the broadcast site only returns the typed error, and `fresh_estimation_fee` reads the same tier.
// ----------------------------------------------------------------------------------------------------------

/// Where the fee fields of a gas-limit estimation come from (CRD ch.56 R6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EstimationFeeSource {
    /// The swap gas-fee policy of the coin: both caps of an EIP-1559 tier, or the legacy price under the legacy
    /// policy. For the transactions a swap, or a preview of one, sends.
    SwapPolicy,
    /// The legacy price whatever the swap policy is: a withdrawal never consults it (CRD ch.57 R57.7.2).
    Legacy,
}

impl EthCoinImpl {
    /// The key of this coin's chain in the node's gas-price cache: the platform coin (CRD ch.57 R57.2.7).
    pub(crate) fn gas_price_chain(&self) -> String {
        match &self.coin_type {
            EthCoinType::Erc20 { platform, .. } | EthCoinType::Trc20 { platform, .. } => platform.clone(),
            EthCoinType::Eth | EthCoinType::Tron => self.ticker.clone(),
        }
    }
}

/// D5(d): drops the cached gas price of `chain` from the node's fee-estimate cache, so the next order-posting
/// request reads it afresh instead of reusing the reading a node has just found too low.
fn discard_cached_gas_price(ctx: &MmWeak, chain: &str) {
    let Some(ctx) = MmArc::from_weak(ctx) else {
        return;
    };
    match CoinsContext::from_ctx(&ctx) {
        Ok(coins_ctx) => coins_ctx
            .fee_estimate_cache
            .discard(crate::request_fee_scope::FeeReadKind::EvmGasPrice, chain),
        Err(e) => error!("The cached {chain} gas price could not be discarded: {e}"),
    }
}

/// The error for the text a node answered to a request: the typed fee-cap rejection of CRD ch.56 R5 when the
/// text is one, else a transport error. A rejection also discards the cached gas price (D5(d)).
fn node_error(ctx: &MmWeak, chain: &str, text: String) -> Web3RpcError {
    match classify_fee_cap_below_base_fee(&text) {
        Some(rejection) => {
            discard_cached_gas_price(ctx, chain);
            Web3RpcError::FeeCapBelowBaseFee(rejection)
        },
        None => Web3RpcError::Transport(text),
    }
}

impl EthCoinImpl {
    /// The text of a failed broadcast for callers whose error type is a `String` (`send_raw_tx`): a fee-cap
    /// rejection (CRD ch.56 R5) reads as the typed error does, naming both amounts, and discards the cached
    /// gas price (D5(d)); any other failure is the node's text with its location, as `ERRL!` renders it. A
    /// `String` cannot carry the typed variant itself.
    pub(crate) fn broadcast_error_text(&self, text: String) -> String {
        match classify_fee_cap_below_base_fee(&text) {
            Some(rejection) => {
                discard_cached_gas_price(&self.ctx, &self.gas_price_chain());
                rejection.to_string()
            },
            None => ERRL!("{}", text),
        }
    }
}

/// The swap-side error for an estimation failure: the typed fee-cap rejection stays typed, anything else is
/// the plain text it always was.
fn estimation_tx_err(e: MmError<Web3RpcError>) -> TransactionErr {
    match e.get_inner() {
        Web3RpcError::FeeCapBelowBaseFee(rejection) => TransactionErr::FeeCapBelowBaseFee {
            rejection: rejection.clone(),
            tx: None,
            broadcast: None,
        },
        _ => TransactionErr::Plain(ERRL!("{:?}", e)),
    }
}

#[cfg_attr(test, mockable)]
impl EthCoin {
    /// The fee fields of a gas-limit estimation request, fetched for that request (CRD ch.56 R6): never through
    /// the request scope or the short cache of CRD ch.57 R57.2.6, not even inside an order-posting request.
    /// Under an EIP-1559 tier policy this is both caps of the tier, under the legacy policy the legacy price.
    pub(crate) fn fresh_estimation_fee(&self, source: EstimationFeeSource) -> Web3RpcFut<SwapFee> {
        let coin = self.clone();
        let fut = async move {
            let policy = coin.swap_gas_fee_policy();
            if source == EstimationFeeSource::Legacy || policy == SwapGasFeePolicy::Legacy {
                return Ok(SwapFee::Legacy {
                    gas_price: coin.resolve_gas_price().await?,
                });
            }
            let chain_id = coin
                .chain_id
                .or_mm_err(|| Web3RpcError::Internal("An EIP-1559 swap transaction requires a chain id".to_owned()))?;
            let estimate = coin.get_eip1559_gas_fee(false).await?;
            eip1559_swap_fee(policy, chain_id, &estimate).map_to_mm(Web3RpcError::Internal)
        };
        Box::new(fut.boxed().compat())
    }

    /// `eth_estimateGas` for `request`, which carries no fee fields yet, priced for the transaction the daemon
    /// is about to sign (CRD ch.56 R6): the fee fields are those of `first_fee`, when the caller has just fetched
    /// them, else of a fresh fetch from `source`. Returns the estimate with the fee that priced the accepted
    /// request, so a caller that signs the transaction signs it with that same fee.
    ///
    /// D5(a): when the node rejects the request for a fee cap below the block base fee, the fee is fetched once
    /// more from the same source and the request is made once more; a second rejection is returned typed.
    pub(crate) async fn estimate_gas_priced(
        &self,
        request: CallRequest,
        source: EstimationFeeSource,
        first_fee: Option<SwapFee>,
    ) -> Web3RpcResult<(U256, SwapFee)> {
        let fee = match first_fee {
            Some(fee) => fee,
            None => self.fresh_estimation_fee(source).compat().await?,
        };
        match self.estimate_gas(fee.fill(request.clone())).compat().await {
            Ok(gas) => Ok((gas, fee)),
            Err(e) if matches!(e.get_inner(), Web3RpcError::FeeCapBelowBaseFee(_)) => {
                // If the fee cannot be fetched again, the node's rejection stays the answer.
                let fee = match self.fresh_estimation_fee(source).compat().await {
                    Ok(fee) => fee,
                    Err(fetch_err) => {
                        error!("The fee for retrying a rejected gas estimation could not be fetched: {fetch_err}");
                        return Err(e);
                    },
                };
                let gas = self.estimate_gas(fee.fill(request)).compat().await?;
                Ok((gas, fee))
            },
            Err(e) => Err(e),
        }
    }
}

pub type EthTxFut = Box<dyn Future<Item = SignedEthTx, Error = TransactionErr> + Send + 'static>;

pub async fn sign_and_send_transaction_impl(
    ctx: MmArc,
    coin: EthCoin,
    value: U256,
    action: Action,
    data: Vec<u8>,
    gas: U256,
) -> Result<SignedEthTx, TransactionErr> {
    sign_and_send_transaction_priced_impl(ctx, coin, value, action, data, gas, None).await
}

/// [`sign_and_send_transaction_impl`] with the fee of the transaction given instead of fetched, when `fee` is
/// `Some`: the one fetch that priced the gas-limit estimation of the same transaction (CRD ch.56 R6) also
/// prices the signature. The nonce lock is taken as always, after which `None` fetches the fee as before.
///
/// The nonce (CRD ch.35, status note of 2026-12-14 after T35.41): the send holds the nonce lock of its chain and
/// the coin's own address (item 3) and signs with the nonce the nodes agree on, after the wait on a stale round
/// and the request for the recorded transaction at its bound (items 1, 2 and 5;
/// [`super::eth_stale_nonce::agreed_pending_nonce`]). The transaction goes to the nodes of that read. After the
/// acceptance the send polls the highest pending nonce until it is above the nonce of the transaction, until the
/// node is stopping, or for 30 seconds, and then returns the transaction (item 4).
///
/// A broadcast that a node accepted is followed by the look after the send (CRD ch.35 R35.1.12, status note of
/// 2026-12-12; [`super::eth_look_after_send::start_look_after_send`]): a task of the coin instance that asks
/// whether the coin's nodes return the transaction and broadcasts the same signed bytes again while too few of them
/// do. The send does not wait for it, and its result, its errors and what it records do not depend on it.
///
/// The send is a covered send path of a recovery attempt of a legacy swap (CRD ch.51 §51.6J, status note of
/// 2026-12-14, items 1 and 2; [`crate::broadcast_watch`]): inside an attempt it hands over the signed transaction
/// before a node is asked to broadcast it, under the nonce lock, and then the outcome of the broadcast
/// ([`failed_broadcast_outcome`]). A send that ends before a transaction is signed hands over nothing. Outside an
/// attempt both calls do nothing, and in either case the result of the send, its error with the kept transaction,
/// the nonce it records and its look are the same.
pub(crate) async fn sign_and_send_transaction_priced_impl(
    ctx: MmArc,
    coin: EthCoin,
    value: U256,
    action: Action,
    data: Vec<u8>,
    gas: U256,
    fee: Option<SwapFee>,
) -> Result<SignedEthTx, TransactionErr> {
    let look_asks_after_s = super::eth_look_after_send::LOOK_ASKS_AFTER_S;
    sign_and_send_transaction_paced_impl(ctx, coin, value, action, data, gas, fee, look_asks_after_s, None).await
}

/// The outcome that a broadcast of an EVM coin's send which no asked node took hands to a recovery attempt of a
/// legacy swap (CRD ch.51 §51.6J, status note of 2026-12-14, item 1): a refusal when every asked node refused the
/// transaction, and unknown for every other kind, among them a node that gave no answer about the transaction and a
/// node that answered that it already has it. `text` is the text of the error the send returns.
fn failed_broadcast_outcome(kind: crate::FailedBroadcastKind, text: String) -> BroadcastOutcome {
    use crate::FailedBroadcastKind;

    match kind {
        FailedBroadcastKind::EveryNodeRefused => BroadcastOutcome::Refused(text),
        FailedBroadcastKind::NotEveryNodeAnswered | FailedBroadcastKind::NodeAlreadyHasIt => {
            BroadcastOutcome::Unknown(text)
        },
    }
}

/// [`sign_and_send_transaction_priced_impl`] with the pace of the look after the send given: the asks of the look
/// are made `look_asks_after_s` seconds after the acceptance of the broadcast. Production passes
/// [`super::eth_look_after_send::LOOK_ASKS_AFTER_S`]; a test passes shorter ones.
///
/// `save` is given for a taker fee that is saved before it is broadcast (CRD ch.51 R27;
/// [`EthCoin::send_to_address_saved_first`]). It is called with the signed bytes, under the nonce lock and before a
/// node is asked to broadcast them. When it fails, nothing is broadcast, no nonce is recorded, and the send ends with
/// a plain error that carries no transaction. Every other send passes `None`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sign_and_send_transaction_paced_impl(
    ctx: MmArc,
    coin: EthCoin,
    value: U256,
    action: Action,
    data: Vec<u8>,
    gas: U256,
    fee: Option<SwapFee>,
    look_asks_after_s: [f64; 3],
    save: Option<SaveSignedFee>,
) -> Result<SignedEthTx, TransactionErr> {
    let mut status = ctx.log.status_handle();
    macro_rules! tags {
        () => {
            &[&"sign-and-send"]
        };
    }
    let addr = coin.my_address;
    let coins_ctx = try_tx_s!(CoinsContext::from_ctx(&ctx));
    let chain = coin.nonce_chain();
    // CRD ch.35, status note of 2026-12-14 after T35.41, item 3: the lock of the chain and the sending address.
    // A wait that ends because the node is stopping ends the send: no nonce is read, nothing is signed or broadcast,
    // and the error carries the marker that says so ([`crate::swap_evidence::SEND_STOPPED_BEFORE_SIGNING`]).
    let _nonce_lock = try_tx_s!(
        coins_ctx
            .evm_nonce_locks
            .lock(&chain, addr, |start, now| {
                if ctx.is_stopping() {
                    return Err(crate::swap_evidence::send_stopped_before_signing_text(coin.ticker()));
                }
                if start < now {
                    status.status(tags!(), "Waiting for NONCE_LOCK…")
                }
                Ok(0.5)
            })
            .await
    );
    status.status(tags!(), "get_addr_nonce…");
    // CRD ch.35, status note of 2026-12-14 after T35.41, items 1, 2 and 5, and R35.1.12A items 1 to 4: the nonce is
    // the one the nodes agree on, step 1 is asked again while no answer counts against the nonce of the last
    // accepted broadcast of the chain and address, at the bound of that wait the nodes are asked for the recorded
    // transaction, and an accepted broadcast is recorded. Which nodes are read, and how their answers are counted,
    // follows the policy of the coin for swap evidence, as the coin holds it since its activation: under a trusted
    // node the read asks the trusted entries alone, and the transaction goes to them alone.
    let records = &coins_ctx.evm_accepted_nonces;
    let stale_guard = coin.guards_stale_nonce();
    let readers = coin.nonce_readers();
    let step_one = |round| pending_nonce_answers(addr, &readers.nodes, round, NONCE_ROUND_INTERVAL_S);
    let read = super::eth_stale_nonce::agreed_pending_nonce;
    let pending = try_tx_s!(read(records, stale_guard, coin.ticker(), &chain, addr, &readers, step_one).await);
    let nonce = pending.nonce;
    // CRD R35.6.6 / R35.6A.17: the stored policy decides both the pricing and the serialized form.
    let policy = coin.swap_gas_fee_policy();
    let fee = match fee {
        Some(fee) => fee,
        None if policy == SwapGasFeePolicy::Legacy => {
            status.status(tags!(), "get_gas_price…");
            SwapFee::Legacy {
                gas_price: try_tx_s!(coin.get_gas_price().compat().await),
            }
        },
        None => {
            status.status(tags!(), "get_eip1559_gas_fee…");
            let chain_id = try_tx_s!(coin
                .chain_id
                .ok_or_else(|| ERRL!("An EIP-1559 swap transaction requires a chain id")));
            let estimate = try_tx_s!(coin.get_eip1559_gas_fee(false).await.map_err(|e| ERRL!("{}", e)));
            try_tx_s!(eip1559_swap_fee(policy, chain_id, &estimate))
        },
    };
    let tx = SwapTx::new(fee, nonce, gas, action, value, data);
    let signed = match tx {
        SwapTx::Legacy(tx) => try_tx_s!(coin.sign_tx_for_send(tx)),
        SwapTx::Eip1559(tx) => try_tx_s!(coin.sign_eip1559_tx_for_send(tx)),
    };
    let bytes = rlp::encode(&signed).to_vec();
    // CRD ch.51 §51.6J, status note of 2026-12-14, items 1 and 2: a recovery attempt of a legacy swap is handed the
    // signed transaction here, after the signing and before a node is asked to broadcast it, while the send holds
    // its nonce lock. Outside an attempt nothing is built and nothing is waited for.
    hand_over_built(|| TransactionEnum::from(signed.clone())).await;
    // CRD ch.51 R27: a taker fee is broadcast only after the swap has saved its signed bytes.
    if let Some(save) = save {
        if let Err(e) = save(bytes.clone()).await {
            return Err(TransactionErr::Plain(format!("{SIGNED_FEE_NOT_SAVED}: {e}")));
        }
    }
    status.status(tags!(), "send_raw_transaction…");

    // CRD ch.35 R35.1.12 step 2: the transaction goes to the nodes of the read ([`PendingNonce::nodes`]),
    // concurrently, instead of through the failover path. Wire-level method (`eth_sendRawTransaction`) and the
    // broadcast bytes are unchanged.
    let broadcast = broadcast_signed_tx(&pending.nodes, &bytes).await;
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: the cached reads of the platform are dropped after the
    // attempt, whatever its outcome, since a failed broadcast may still have reached the chain.
    coin.drop_cached_reads();
    if let Err(failed) = broadcast {
        let kind = failed.kind;
        // CRD ch.56 R5 / D5(b): a rejection for a fee cap below the base fee is returned typed, with the signed
        // transaction kept as for any failed broadcast; it is neither retried nor signed again.
        let err = if let Some(rejection) = classify_fee_cap_below_base_fee(&failed.text) {
            discard_cached_gas_price(&coin.ctx, &coin.gas_price_chain());
            TransactionErr::FeeCapBelowBaseFee {
                rejection,
                tx: Some(TransactionEnum::from(signed)),
                broadcast: Some(kind),
            }
        } else {
            // The signed transaction is kept, and the error says how the asked nodes answered.
            TransactionErr::BroadcastFailed {
                tx: TransactionEnum::from(signed),
                text: format!("{}:{}] {:?}", file!(), line!(), ERRL!("{}", failed.text)),
                kind,
            }
        };
        // CRD ch.51 §51.6J, status note of 2026-12-14, item 1: every end of a broadcast that no node took is handed
        // over, with the text of the error the send returns.
        hand_over_outcome(|| failed_broadcast_outcome(kind, err.get_plain_text_format()));
        return Err(err);
    }
    // CRD ch.51 §51.6J, status note of 2026-12-14, item 1: a node took the transaction.
    hand_over_outcome(|| BroadcastOutcome::Accepted);
    let accepted_at = records.now();
    if stale_guard {
        records.record(&chain, addr, nonce, signed.tx_hash());
    }
    // CRD ch.35 R35.1.12, status note of 2026-12-12: the look after the accepted send is a task of the coin
    // instance, started here. The nonce wait below does not wait for it.
    super::eth_look_after_send::start_look_after_send(&ctx, &coin, bytes, look_asks_after_s);

    status.status(tags!(), "get_addr_nonce…");
    // CRD ch.35 R35.1.12 step 3 and the status note of 2026-12-14 after T35.41, item 4: the polls end when a node
    // reports a pending nonce above the nonce of the transaction, by the highest answer, when the node is stopping,
    // or `NONCE_WAIT_BOUND_S` after the acceptance. The bound is looked at between two polls, and a poll whose read
    // failed is followed by the same pause as any other poll.
    loop {
        // Check every second till ETH nodes recognize that nonce is increased
        // Parity has reliable "nextNonce" method that always returns correct nonce for address
        // But we can't expect that all nodes will always be Parity.
        // Some of ETH forks use Geth only so they don't have Parity nodes at all.
        match get_addr_nonce(coin.my_address, coin.web3_instances.clone(), pending.nodes.clone())
            .compat()
            .await
        {
            Ok(new_nonce) if new_nonce > nonce => break,
            Ok(_) => (),
            // The next poll is made after the pause, hoping the error will go away.
            Err(e) => log!("Error " [e] " getting " [coin.ticker()] " " [coin.my_address] " nonce"),
        }
        if ctx.is_stopping() {
            break;
        }
        if records.now() - accepted_at >= super::eth_stale_nonce::NONCE_WAIT_BOUND_S {
            let text = super::eth_stale_nonce::nonce_wait_bound_text(coin.ticker(), nonce, addr, signed.tx_hash());
            common::log::warn!("{text}");
            break;
        }
        records.pause(super::eth_stale_nonce::NONCE_WAIT_POLL_S).await;
    }
    Ok(signed)
}

/// Why [`sign_and_send_at_nonce`] did not put its transaction on the network.
#[derive(Debug)]
pub(crate) enum AtNonceSendError {
    /// The transaction could not be signed; nothing was broadcast.
    NotSigned(String),
    /// No asked node took the signed transaction. `text` is the text of the last failure, as the node's provider gave
    /// it; it is read, never logged by the caller.
    NotTaken {
        tx: SignedEthTx,
        text: String,
        kind: crate::FailedBroadcastKind,
    },
}

/// Signs `tx`, whose nonce the caller chose, and broadcasts it to `nodes` (plan `legacy-claim-finality-and-fee-raise`,
/// part 3: a replacement of a pending legacy claim). The caller holds the nonce lock of the chain and the coin's
/// address, as [`sign_and_send_transaction_paced_impl`] holds it; this function takes no lock and reads no nonce.
///
/// As on the ordinary send path, the signed transaction is handed over to a recovery attempt before the broadcast and
/// the outcome after it ([`crate::broadcast_watch`]), and an accepted broadcast records the nonce and the hash for the
/// chain and the address (CRD ch.35 R35.1.12A item 1). A broadcast that a node answers with "already known" counts as
/// taken and is recorded the same way. There is no wait for the nonce and no look after the send.
pub(crate) async fn sign_and_send_at_nonce(
    coin: &EthCoin,
    records: &super::AcceptedNonces,
    nodes: &[Web3Instance],
    tx: SwapTx,
) -> Result<SignedEthTx, AtNonceSendError> {
    let signed = match tx {
        SwapTx::Legacy(tx) => coin.sign_tx_for_send(tx).map_err(|e| e.to_string()),
        SwapTx::Eip1559(tx) => coin.sign_eip1559_tx_for_send(tx),
    }
    .map_err(AtNonceSendError::NotSigned)?;
    let bytes = rlp::encode(&signed).to_vec();
    hand_over_built(|| TransactionEnum::from(signed.clone())).await;
    let broadcast = broadcast_signed_tx(nodes, &bytes).await;
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: dropped after the attempt, whatever its outcome.
    coin.drop_cached_reads();
    let taken = match broadcast {
        Ok(()) => Ok(()),
        Err(failed)
            if failed.kind == crate::FailedBroadcastKind::NodeAlreadyHasIt
                || crate::saved_fee::answer_means_already_known(&failed.text) =>
        {
            Ok(())
        },
        Err(failed) => Err(failed),
    };
    match taken {
        Ok(()) => {
            hand_over_outcome(|| BroadcastOutcome::Accepted);
            if coin.guards_stale_nonce() {
                records.record(&coin.nonce_chain(), coin.my_address, signed.nonce, signed.tx_hash());
            }
            Ok(signed)
        },
        Err(failed) => {
            let text = ERRL!("{}", failed.text);
            hand_over_outcome(|| failed_broadcast_outcome(failed.kind, text.clone()));
            Err(AtNonceSendError::NotTaken {
                tx: signed,
                text: failed.text,
                kind: failed.kind,
            })
        },
    }
}

impl EthCoin {
    /// Queries the on-chain balance of `address` for one ERC-20 token (`balanceOf`).
    pub async fn erc20_balance_of(
        &self,
        info: &Erc20TokenInfo,
        address: Address,
    ) -> Result<CoinBalance, MmError<BalanceError>> {
        // A TRON platform reads its TRC20 balances through the TRON node API (CRD ch.21 R-WP3).
        if let (Some(api), EthCoinType::Tron) = (&self.tron_api, &self.coin_type) {
            use crate::eth::tron::balance::trc20_balance_units;
            use crate::eth::tron::TronAddress;
            let units = trc20_balance_units(
                api,
                &TronAddress::from_evm_address(info.token_addr),
                &TronAddress::from_evm_address(address),
            )
            .await
            .map_to_mm(BalanceError::from)?;
            let spendable =
                u256_to_big_decimal(units, info.decimals).mm_err(|e| BalanceError::Internal(e.to_string()))?;
            return Ok(CoinBalance {
                spendable,
                unspendable: BigDecimal::from(0),
            });
        }
        let function = ERC20_CONTRACT
            .function("balanceOf")
            .map_to_mm(|e| BalanceError::Internal(e.to_string()))?;
        let data = function
            .encode_input(&[Token::Address(address)])
            .map_to_mm(|e| BalanceError::Internal(e.to_string()))?;
        let res = self
            .call_request(info.token_addr, None, Some(data.into()))
            .compat()
            .await
            .mm_err(BalanceError::from)?;
        let decoded = function
            .decode_output(&res.0)
            .map_to_mm(|e| BalanceError::Internal(e.to_string()))?;
        let wei: U256 = match decoded.into_iter().next() {
            Some(Token::Uint(number)) => number,
            other => {
                return MmError::err(BalanceError::InvalidResponse(format!(
                    "Expected U256 as balanceOf result but got {:?}",
                    other
                )))
            },
        };
        let spendable = u256_to_big_decimal(wei, info.decimals).mm_err(|e| BalanceError::Internal(e.to_string()))?;
        Ok(CoinBalance {
            spendable,
            unspendable: BigDecimal::from(0),
        })
    }

    /// Queries the on-chain balances of every ERC-20 token registered on this
    /// platform coin (via `balanceOf`), keyed by token ticker (CRD §35.1.3).
    pub async fn get_tokens_balance_list(
        &self,
    ) -> Result<std::collections::HashMap<String, CoinBalance>, MmError<BalanceError>> {
        let infos = self.get_erc20_tokens_infos();
        let mut result = std::collections::HashMap::new();
        for (ticker, info) in infos {
            result.insert(ticker, self.erc20_balance_of(&info, self.my_address).await?);
        }
        Ok(result)
    }

    /// Runs the legacy ETH transaction-history loop using this coin's own
    /// (weakly held) MM context. Used by the V2 platform activation path to
    /// start background history fetching when `tx_history` is requested.
    pub async fn process_eth_history_loop(&self) {
        if let Some(ctx) = MmArc::from_weak(&self.ctx) {
            let _ = self.process_history_loop(ctx).compat().await;
        }
    }

    /// Builds an ERC-20 token `EthCoin` that shares this platform coin's transport
    /// (web3 instances, key pair, address and swap contracts) but carries the token's
    /// own ticker, contract address, decimals and confirmation requirement.
    ///
    /// The token decimals are taken from the coin configuration when present.
    /// If the configuration omits them, fall back to the ERC-20 `decimals()`
    /// contract method like the legacy standalone ERC-20 activator does.
    ///
    /// # Errors
    ///
    /// [`Erc20BuildError::Transport`] when the decimals must be read on-chain and the nodes give no
    /// usable answer (CRD R35.1.6).
    pub async fn erc20_token_from_conf_or_contract(
        &self,
        ticker: String,
        token_addr: Address,
        required_confirmations: u64,
        custom_token: bool,
    ) -> Result<EthCoin, MmError<Erc20BuildError>> {
        let ctx = MmArc::from_weak(&self.ctx)
            .or_mm_err(|| Erc20BuildError::Internal("MM context has been dropped".to_owned()))?;
        let conf = crate::coin_conf(&ctx, &ticker);
        // The token's own gas-limit blocks, else the platform coin's (CRD R57.5.3), each block as a whole.
        let gas_limit = EthGasLimit::from_conf(&conf).map_to_mm(|e| Erc20BuildError::InvalidConfig(e.to_string()))?;
        let gas_limit_v2 =
            EthGasLimitV2::from_conf(&conf).map_to_mm(|e| Erc20BuildError::InvalidConfig(e.to_string()))?;
        // CRD ch.38 R38.6.6k item 1: the token's own `fee_estimate_cache_secs`, else the platform coin's.
        crate::request_fee_scope::per_coin_fee_estimate_cache_secs(&[&conf, &crate::coin_conf(&ctx, &self.ticker)])
            .map_to_mm(Erc20BuildError::InvalidConfig)?;
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: the token's own `balance_cache_secs`, else the
        // platform coin's.
        // The settle time after a broadcast follows the platform coin's `avg_blocktime`; both are kept on the token.
        // The lifetime in seconds or in blocks, from the token's entries, else from the node's configuration (CRD ch.35,
        // status note of 2027-01-01 after T35.78, item 8).
        let read_cache_times =
            super::ReadCacheTimes::from_confs_on_node(&conf, Some(&crate::coin_conf(&ctx, &self.ticker)), &ctx.conf)
                .map_to_mm(Erc20BuildError::InvalidConfig)?;
        // The token's own `estimate_gas_mult` member, else the platform coin's (CRD R57.5.3b item 1).
        let estimate_gas_mult = estimate_gas_mult_from_confs(&[&conf])
            .map_to_mm(|e| Erc20BuildError::InvalidConfig(e.to_string()))?
            .or(self.estimate_gas_mult);
        // Plan `legacy-claim-finality-and-fee-raise`, part 3: the token's own `claim_fee_raise_cap`, never the
        // platform coin's, read before the decimals may be read from the contract.
        let claim_fee_raise_cap = super::eth_claim_fee_raise::claim_fee_raise_cap_from_conf(&conf)
            .map_to_mm(Erc20BuildError::InvalidConfig)?;
        let decimals = match conf["decimals"].as_u64() {
            Some(d) if d > 0 && d <= 19 => d as u8,
            None | Some(0) => get_token_decimals(&self.web3, token_addr)
                .await
                .map_to_mm(Erc20BuildError::Transport)?,
            Some(d) => {
                return MmError::err(Erc20BuildError::UnsupportedDecimals(format!(
                    "Token {} decimals {} is not supported",
                    ticker, d
                )))
            },
        };
        let gas_limit = gas_limit.unwrap_or_else(|| self.gas_limit.clone());
        let gas_limit_v2 = gas_limit_v2.unwrap_or_else(|| self.gas_limit_v2.clone());
        // CRD R57.5.5: the gas limits in effect, once the blocks have been accepted. A block the token lacks is
        // the platform coin's effective one, so its source is named from the platform coin's entry.
        log_gas_limits(
            &ticker,
            &[&conf, &crate::coin_conf(&ctx, &self.ticker)],
            &gas_limit,
            &gas_limit_v2,
            estimate_gas_mult,
        );
        Ok(self.erc20_token_from_decimals(
            ticker,
            token_addr,
            required_confirmations,
            decimals,
            custom_token,
            (gas_limit, gas_limit_v2),
            estimate_gas_mult,
            claim_fee_raise_cap,
            read_cache_times,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn erc20_token_from_decimals(
        &self,
        ticker: String,
        token_addr: Address,
        required_confirmations: u64,
        decimals: u8,
        custom_token: bool,
        (gas_limit, gas_limit_v2): (EthGasLimit, EthGasLimitV2),
        estimate_gas_mult: Option<f64>,
        claim_fee_raise_cap: Option<U256>,
        read_cache_times: super::ReadCacheTimes,
    ) -> EthCoin {
        let token_impl = EthCoinImpl {
            signer: self.signer.clone(),
            my_address: self.my_address,
            coin_type: EthCoinType::Erc20 {
                platform: self.ticker().to_string(),
                token_addr,
            },
            sign_message_prefix: self.sign_message_prefix.clone(),
            swap_contract_address: self.swap_contract_address,
            fallback_swap_contract: self.fallback_swap_contract,
            decimals,
            ticker,
            gas_station_url: self.gas_station_url.clone(),
            gas_station_decimals: self.gas_station_decimals,
            gas_station_policy: self.gas_station_policy.clone(),
            web3: token_node_provider(&self.web3),
            web3_instances: self.web3_instances.clone(),
            swap_evidence: self.swap_evidence.clone(),
            history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
            ctx: self.ctx.clone(),
            required_confirmations: required_confirmations.into(),
            chain_id: self.chain_id,
            logs_block_range: self.logs_block_range,
            logs_window: self.logs_window.clone(),
            derivation_method: DerivationMethod::Iguana(self.my_address),
            swap_v2_contracts: self.swap_v2_contracts,
            gas_limit,
            gas_limit_v2,
            estimate_gas_mult,
            taker_fee_quote_at_limit: self.taker_fee_quote_at_limit,
            tron_api: None,
            tron_gasfree: None,
            nft_swap_v2_contract: self.nft_swap_v2_contract,
            swap_gas_fee_policy: Mutex::new(self.swap_gas_fee_policy()),
            erc20_tokens_infos: Default::default(),
            custom_token,
            // A token keeps its own hashes (CRD ch.35, status note of 2026-12-14 after R35.1.12, item 2).
            kept_send_looks: Default::default(),
            claim_fee_raise_cap,
            read_cache_times,
        };
        EthCoin(Arc::new(token_impl))
    }

    /// Downloads and saves ETH transaction history of my_address, relies on Parity trace_filter API
    /// https://wiki.parity.io/JSONRPC-trace-module#trace_filter, this requires tracing to be enabled
    /// in node config. Other ETH clients (Geth, etc.) are `not` supported (yet).
    #[allow(clippy::cognitive_complexity)]
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) async fn process_eth_history(&self, ctx: &MmArc) {
        // Artem Pikulin: by playing a bit with Parity mainnet node I've discovered that trace_filter API responds after reasonable time for 1000 blocks.
        // I've tried to increase the amount to 10000, but request times out somewhere near 2500000 block.
        // Also the Parity RPC server seem to get stuck while request in running (other requests performance is also lowered).
        let delta = U256::from(1000);

        let mut success_iteration = 0i32;
        // The instance this loop serves (CRD ch.55 R55.4.9).
        let own_instance = crate::coin_work::CoinWork::current_id();
        loop {
            if ctx.is_stopping() {
                break;
            };
            {
                let coins_ctx = CoinsContext::from_ctx(ctx).unwrap();
                let coins = coins_ctx.coins.lock().await;
                // A passive platform is still registered, and its background work goes on (CRD ch.43 R43.1E.6 item 3).
                if !crate::coin_work::is_same_instance(coins.registered().instance_id(&self.ticker), own_instance) {
                    ctx.log.log("", &[&"tx_history", &self.ticker], "Loop stopped");
                    break;
                };
            }

            // LP-17: alloy `Provider::get_block_number` returns `u64`
            // directly; coerced back to `U256` to keep the existing
            // `SavedTraces::earliest_block` arithmetic untouched.
            // Wire-level RPC method (`eth_blockNumber`) is unchanged.
            let current_block = {
                use crate::eth::alloy_compat::assert_send_future;
                use alloy::providers::Provider;
                let provider = self.alloy_provider();
                match assert_send_future(provider.get_block_number()).await {
                    Ok(block) => U256::from(block),
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on eth_block_number, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                }
            };

            let mut saved_traces = match self.load_saved_traces(ctx) {
                Some(traces) => traces,
                None => SavedTraces {
                    traces: vec![],
                    earliest_block: current_block,
                    latest_block: current_block,
                },
            };
            *self.history_sync_state.lock().unwrap() = HistorySyncState::InProgress(json!({
                "blocks_left": saved_traces.earliest_block.as_u64(),
            }));

            let mut existing_history = match self.load_history_from_file(ctx).compat().await {
                Ok(history) => history,
                Err(e) => {
                    ctx.log.log(
                        "",
                        &[&"tx_history", &self.ticker],
                        &ERRL!("Error {} on 'load_history_from_file', stop the history loop", e),
                    );
                    return;
                },
            };

            // AP: AFAIK ETH RPC doesn't support conditional filters like `get this OR this` so we have
            // to run several queries to get trace events including our address as sender `or` receiver
            // TODO refactor this to batch requests instead of single request per query
            if saved_traces.earliest_block > 0.into() {
                let before_earliest = if saved_traces.earliest_block >= delta {
                    saved_traces.earliest_block - delta
                } else {
                    0.into()
                };

                let from_traces_before_earliest = match self
                    .eth_traces(
                        vec![self.my_address],
                        vec![],
                        BlockNumber::Number(before_earliest.as_u64()),
                        BlockNumber::Number(saved_traces.earliest_block.as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(traces) => traces,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on eth_traces, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let to_traces_before_earliest = match self
                    .eth_traces(
                        vec![],
                        vec![self.my_address],
                        BlockNumber::Number(before_earliest.as_u64()),
                        BlockNumber::Number(saved_traces.earliest_block.as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(traces) => traces,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on eth_traces, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let total_length = from_traces_before_earliest.len() + to_traces_before_earliest.len();
                mm_counter!(ctx.metrics, "tx.history.response.total_length", total_length as u64,
                    "coin" => self.ticker.clone(), "client" => "ethereum", "method" => "eth_traces");

                saved_traces.traces.extend(from_traces_before_earliest);
                saved_traces.traces.extend(to_traces_before_earliest);
                saved_traces.earliest_block = if before_earliest > 0.into() {
                    // need to exclude the before earliest block from next iteration
                    before_earliest - 1
                } else {
                    0.into()
                };
                self.store_eth_traces(ctx, &saved_traces);
            }

            if current_block > saved_traces.latest_block {
                let from_traces_after_latest = match self
                    .eth_traces(
                        vec![self.my_address],
                        vec![],
                        BlockNumber::Number((saved_traces.latest_block + 1).as_u64()),
                        BlockNumber::Number(current_block.as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(traces) => traces,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on eth_traces, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let to_traces_after_latest = match self
                    .eth_traces(
                        vec![],
                        vec![self.my_address],
                        BlockNumber::Number((saved_traces.latest_block + 1).as_u64()),
                        BlockNumber::Number(current_block.as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(traces) => traces,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on eth_traces, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let total_length = from_traces_after_latest.len() + to_traces_after_latest.len();
                mm_counter!(ctx.metrics, "tx.history.response.total_length", total_length as u64,
                    "coin" => self.ticker.clone(), "client" => "ethereum", "method" => "eth_traces");

                saved_traces.traces.extend(from_traces_after_latest);
                saved_traces.traces.extend(to_traces_after_latest);
                saved_traces.latest_block = current_block;

                self.store_eth_traces(ctx, &saved_traces);
            }
            saved_traces.traces.sort_by(|a, b| b.block_number.cmp(&a.block_number));
            for trace in saved_traces.traces {
                let hash = sha256(&json::to_vec(&trace).unwrap());
                let internal_id = BytesJson::from(hash.to_vec());
                let processed = existing_history.iter().find(|tx| tx.internal_id == internal_id);
                if processed.is_some() {
                    continue;
                }

                // TODO Only standard Call traces are supported, contract creations, suicides and block rewards will be supported later
                let call_data = match trace.action {
                    TraceAction::Call(d) => d,
                    _ => continue,
                };

                mm_counter!(ctx.metrics, "tx.history.request.count", 1, "coin" => self.ticker.clone(), "method" => "tx_detail_by_hash");

                // LP-17: alloy `Provider::get_transaction_by_hash` /
                // `get_transaction_receipt` / `get_block_by_number`
                // replace the three legacy web3 fetches in this
                // tx-history sync path. Wire-level RPC methods
                // (`eth_getTransactionByHash`, `eth_getTransactionReceipt`,
                // `eth_getBlockByNumber`) are unchanged. The fetched
                // alloy `Transaction` is round-tripped through
                // `signed_tx_from_alloy_tx` so the persisted
                // `TransactionDetails::tx_hex` (RLP of `SignedEthTx`)
                // and `tx_hash` are bit-for-bit identical to the
                // pre-migration output.
                use crate::eth::alloy_compat::assert_send_future;
                use alloy::providers::Provider;

                let provider = self.alloy_provider();
                let trace_hash = trace.transaction_hash.unwrap();
                let alloy_hash = alloy::primitives::B256::from_slice(&trace_hash.0);

                let alloy_tx = match assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await {
                    Ok(tx) => tx,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on getting transaction {:?}", e, trace_hash),
                        );
                        continue;
                    },
                };
                let alloy_tx = match alloy_tx {
                    Some(t) => t,
                    None => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("No such transaction {:?}", trace_hash),
                        );
                        continue;
                    },
                };

                mm_counter!(ctx.metrics, "tx.history.response.count", 1, "coin" => self.ticker.clone(), "method" => "tx_detail_by_hash");

                let receipt = match assert_send_future(provider.get_transaction_receipt(alloy_hash)).await {
                    Ok(r) => r,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on getting transaction {:?} receipt", e, trace_hash),
                        );
                        continue;
                    },
                };
                let raw = signed_tx_from_alloy_tx(alloy_tx).unwrap();
                let fee_coin = match &self.coin_type {
                    EthCoinType::Eth => self.ticker(),
                    EthCoinType::Erc20 { platform, .. } => platform.as_str(),
                    EthCoinType::Tron => self.ticker(),
                    EthCoinType::Trc20 { platform, .. } => platform.as_str(),
                };
                let fee_details: Option<EthTxFeeDetails> = match receipt {
                    Some(r) => {
                        // EIP-1559 transactions carry only fee caps, not a price; the receipt's effective
                        // gas price is what was actually paid. Legacy/EIP-2930 keep their own gas price.
                        let paid_price = raw.gas_price().unwrap_or_else(|| U256::from(r.effective_gas_price));
                        Some(EthTxFeeDetails::new(U256::from(r.gas_used), paid_price, fee_coin).unwrap())
                    },
                    None => None,
                };

                let total_amount: BigDecimal = u256_to_big_decimal(call_data.value, 18).unwrap();
                let mut received_by_me = 0.into();
                let mut spent_by_me = 0.into();

                if call_data.from == self.my_address {
                    // ETH transfer is actually happening only if no error occurred
                    if trace.error.is_none() {
                        spent_by_me = total_amount.clone();
                    }
                    if let Some(ref fee) = fee_details {
                        spent_by_me += &fee.total_fee;
                    }
                }

                if call_data.to == self.my_address {
                    // ETH transfer is actually happening only if no error occurred
                    if trace.error.is_none() {
                        received_by_me = total_amount.clone();
                    }
                }

                // LP-17: alloy `Provider::get_block_by_number` replaces
                // `web3.eth().block(BlockId::Number(...))`. Wire-level
                // RPC method (`eth_getBlockByNumber`) is unchanged.
                // alloy's `Block.header.timestamp` is already `u64`,
                // matching the legacy `block.timestamp.into()` pattern.
                let block_ts = {
                    use crate::eth::alloy_compat::assert_send_future;
                    use alloy::eips::BlockNumberOrTag;
                    use alloy::providers::Provider;
                    use std::future::IntoFuture;
                    let provider = self.alloy_provider();
                    match assert_send_future(
                        provider
                            .get_block_by_number(BlockNumberOrTag::Number(u64::from(trace.block_number)))
                            .into_future(),
                    )
                    .await
                    {
                        Ok(Some(b)) => b.header.timestamp,
                        Ok(None) => {
                            ctx.log.log(
                                "",
                                &[&"tx_history", &self.ticker],
                                &ERRL!("Block {} is None", trace.block_number),
                            );
                            continue;
                        },
                        Err(e) => {
                            ctx.log.log(
                                "",
                                &[&"tx_history", &self.ticker],
                                &ERRL!("Error {} on getting block {} data", e, trace.block_number),
                            );
                            continue;
                        },
                    }
                };

                let details = TransactionDetails {
                    unsigned: None,
                    tx_json: None,
                    my_balance_change: &received_by_me - &spent_by_me,
                    spent_by_me,
                    received_by_me,
                    total_amount,
                    to: vec![checksum_address(&format!("{:#02x}", call_data.to))],
                    from: vec![checksum_address(&format!("{:#02x}", call_data.from))],
                    coin: self.ticker.clone(),
                    fee_details: fee_details.map(|d| d.into()),
                    block_height: trace.block_number,
                    tx_hash: format!("{:02x}", BytesJson(raw.hash.as_bytes().to_vec())),
                    tx_hex: BytesJson(rlp::encode(&raw)),
                    internal_id,
                    timestamp: block_ts,
                    kmd_rewards: None,
                    transaction_type: Default::default(),
                    memo: None,
                };

                existing_history.push(details);
                existing_history.sort_unstable_by(|a, b| {
                    if a.block_height == 0 {
                        Ordering::Less
                    } else if b.block_height == 0 {
                        Ordering::Greater
                    } else {
                        b.block_height.cmp(&a.block_height)
                    }
                });

                if let Err(e) = self.save_history_to_file(ctx, existing_history.clone()).compat().await {
                    ctx.log.log(
                        "",
                        &[&"tx_history", &self.ticker],
                        &ERRL!("Error {} on 'save_history_to_file', stop the history loop", e),
                    );
                    return;
                }
            }
            if saved_traces.earliest_block == 0.into() {
                if success_iteration == 0 {
                    ctx.log.log(
                        "😅",
                        &[&"tx_history", &("coin", self.ticker.clone().as_str())],
                        "history has been loaded successfully",
                    );
                }

                success_iteration += 1;
                *self.history_sync_state.lock().unwrap() = HistorySyncState::Finished;
                Timer::sleep(15.).await;
            } else {
                Timer::sleep(2.).await;
            }
        }
    }

    /// Downloads and saves ERC20 transaction history of my_address
    #[allow(clippy::cognitive_complexity)]
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) async fn process_erc20_history(&self, token_addr: H160, ctx: &MmArc) {
        let delta = U256::from(10000);

        let mut success_iteration = 0i32;
        // The instance this loop serves (CRD ch.55 R55.4.9).
        let own_instance = crate::coin_work::CoinWork::current_id();
        loop {
            if ctx.is_stopping() {
                break;
            };
            {
                let coins_ctx = CoinsContext::from_ctx(ctx).unwrap();
                let coins = coins_ctx.coins.lock().await;
                // A passive platform is still registered, and its background work goes on (CRD ch.43 R43.1E.6 item 3).
                if !crate::coin_work::is_same_instance(coins.registered().instance_id(&self.ticker), own_instance) {
                    ctx.log.log("", &[&"tx_history", &self.ticker], "Loop stopped");
                    break;
                };
            }

            // LP-17: alloy `Provider::get_block_number` (see step 7d
            // sibling site in process_eth_history). Coerced back to
            // `U256` for `SavedErc20Events::earliest_block`.
            let current_block = {
                use crate::eth::alloy_compat::assert_send_future;
                use alloy::providers::Provider;
                let provider = self.alloy_provider();
                match assert_send_future(provider.get_block_number()).await {
                    Ok(block) => U256::from(block),
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on eth_block_number, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                }
            };

            let mut saved_events = match self.load_saved_erc20_events(ctx) {
                Some(events) => events,
                None => SavedErc20Events {
                    events: vec![],
                    earliest_block: current_block,
                    latest_block: current_block,
                },
            };
            *self.history_sync_state.lock().unwrap() = HistorySyncState::InProgress(json!({
                "blocks_left": saved_events.earliest_block.as_u64(),
            }));

            // AP: AFAIK ETH RPC doesn't support conditional filters like `get this OR this` so we have
            // to run several queries to get transfer events including our address as sender `or` receiver
            // TODO refactor this to batch requests instead of single request per query
            if saved_events.earliest_block > 0.into() {
                let before_earliest = if saved_events.earliest_block >= delta {
                    saved_events.earliest_block - delta
                } else {
                    0.into()
                };

                let from_events_before_earliest = match self
                    .erc20_transfer_events(
                        token_addr,
                        Some(self.my_address),
                        None,
                        BlockNumber::Number(before_earliest.as_u64()),
                        BlockNumber::Number((saved_events.earliest_block - 1).as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(events) => events,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on erc20_transfer_events, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let to_events_before_earliest = match self
                    .erc20_transfer_events(
                        token_addr,
                        None,
                        Some(self.my_address),
                        BlockNumber::Number(before_earliest.as_u64()),
                        BlockNumber::Number((saved_events.earliest_block - 1).as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(events) => events,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on erc20_transfer_events, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let total_length = from_events_before_earliest.len() + to_events_before_earliest.len();
                mm_counter!(ctx.metrics, "tx.history.response.total_length", total_length as u64,
                    "coin" => self.ticker.clone(), "client" => "ethereum", "method" => "erc20_transfer_events");

                saved_events.events.extend(from_events_before_earliest);
                saved_events.events.extend(to_events_before_earliest);
                saved_events.earliest_block = if before_earliest > 0.into() {
                    before_earliest - 1
                } else {
                    0.into()
                };
                self.store_erc20_events(ctx, &saved_events);
            }

            if current_block > saved_events.latest_block {
                let from_events_after_latest = match self
                    .erc20_transfer_events(
                        token_addr,
                        Some(self.my_address),
                        None,
                        BlockNumber::Number((saved_events.latest_block + 1).as_u64()),
                        BlockNumber::Number(current_block.as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(events) => events,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on erc20_transfer_events, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let to_events_after_latest = match self
                    .erc20_transfer_events(
                        token_addr,
                        None,
                        Some(self.my_address),
                        BlockNumber::Number((saved_events.latest_block + 1).as_u64()),
                        BlockNumber::Number(current_block.as_u64()),
                        None,
                    )
                    .compat()
                    .await
                {
                    Ok(events) => events,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on erc20_transfer_events, retrying", e),
                        );
                        Timer::sleep(10.).await;
                        continue;
                    },
                };

                let total_length = from_events_after_latest.len() + to_events_after_latest.len();
                mm_counter!(ctx.metrics, "tx.history.response.total_length", total_length as u64,
                    "coin" => self.ticker.clone(), "client" => "ethereum", "method" => "erc20_transfer_events");

                saved_events.events.extend(from_events_after_latest);
                saved_events.events.extend(to_events_after_latest);
                saved_events.latest_block = current_block;
                self.store_erc20_events(ctx, &saved_events);
            }

            let all_events: HashMap<_, _> = saved_events
                .events
                .iter()
                .filter(|e| e.block_number.is_some() && e.transaction_hash.is_some() && !e.is_removed())
                .map(|e| (e.transaction_hash.unwrap(), e))
                .collect();
            let mut all_events: Vec<_> = all_events.into_iter().map(|(_, log)| log).collect();
            all_events.sort_by(|a, b| b.block_number.unwrap().cmp(&a.block_number.unwrap()));

            for event in all_events {
                let mut existing_history = match self.load_history_from_file(ctx).compat().await {
                    Ok(history) => history,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on 'load_history_from_file', stop the history loop", e),
                        );
                        return;
                    },
                };
                let internal_id = BytesJson::from(sha256(&json::to_vec(&event).unwrap()).to_vec());
                if existing_history.iter().any(|item| item.internal_id == internal_id) {
                    // the transaction already imported
                    continue;
                };

                let amount = U256::from(event.data.0.as_slice());
                let total_amount = u256_to_big_decimal(amount, self.decimals).unwrap();
                let mut received_by_me = 0.into();
                let mut spent_by_me = 0.into();

                let from_addr = H160::from(event.topics[1]);
                let to_addr = H160::from(event.topics[2]);

                if from_addr == self.my_address {
                    spent_by_me = total_amount.clone();
                }

                if to_addr == self.my_address {
                    received_by_me = total_amount.clone();
                }

                mm_counter!(ctx.metrics, "tx.history.request.count", 1,
                    "coin" => self.ticker.clone(), "client" => "ethereum", "method" => "tx_detail_by_hash");

                // LP-17: alloy `Provider::get_transaction_by_hash` /
                // `get_transaction_receipt` replace the legacy web3
                // fetches in this ERC20 tx-history sync path. Wire-
                // level RPC methods (`eth_getTransactionByHash`,
                // `eth_getTransactionReceipt`) unchanged. The fetched
                // alloy `Transaction` is round-tripped through
                // `signed_tx_from_alloy_tx` so persisted
                // `TransactionDetails::tx_hex` / `tx_hash` are
                // bit-for-bit identical.
                use crate::eth::alloy_compat::assert_send_future;
                use alloy::providers::Provider;

                let provider = self.alloy_provider();
                let event_hash = event.transaction_hash.unwrap();
                let alloy_hash = alloy::primitives::B256::from_slice(&event_hash.0);

                let alloy_tx = match assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await {
                    Ok(tx) => tx,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on getting transaction {:?}", e, event_hash),
                        );
                        continue;
                    },
                };

                mm_counter!(ctx.metrics, "tx.history.response.count", 1,
                    "coin" => self.ticker.clone(), "client" => "ethereum", "method" => "tx_detail_by_hash");

                let alloy_tx = match alloy_tx {
                    Some(t) => t,
                    None => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("No such transaction {:?}", event_hash),
                        );
                        continue;
                    },
                };

                let receipt = match assert_send_future(provider.get_transaction_receipt(alloy_hash)).await {
                    Ok(r) => r,
                    Err(e) => {
                        ctx.log.log(
                            "",
                            &[&"tx_history", &self.ticker],
                            &ERRL!("Error {} on getting transaction {:?} receipt", e, event_hash),
                        );
                        continue;
                    },
                };
                let raw = signed_tx_from_alloy_tx(alloy_tx).unwrap();
                let fee_coin = match &self.coin_type {
                    EthCoinType::Eth => self.ticker(),
                    EthCoinType::Erc20 { platform, .. } => platform.as_str(),
                    EthCoinType::Tron => self.ticker(),
                    EthCoinType::Trc20 { platform, .. } => platform.as_str(),
                };
                let fee_details = match receipt {
                    Some(r) => {
                        // EIP-1559 transactions carry only fee caps, not a price; the receipt's effective
                        // gas price is what was actually paid. Legacy/EIP-2930 keep their own gas price.
                        let paid_price = raw.gas_price().unwrap_or_else(|| U256::from(r.effective_gas_price));
                        Some(EthTxFeeDetails::new(U256::from(r.gas_used), paid_price, fee_coin).unwrap())
                    },
                    None => None,
                };
                let block_number = event.block_number.unwrap();
                // LP-17: alloy `Provider::get_block_by_number` replaces
                // `web3.eth().block(...)`. Wire-level RPC method
                // (`eth_getBlockByNumber`) unchanged; timestamp is
                // already `u64` on alloy's header.
                let block_ts = {
                    use crate::eth::alloy_compat::assert_send_future;
                    use alloy::eips::BlockNumberOrTag;
                    use alloy::providers::Provider;
                    use std::future::IntoFuture;
                    let provider = self.alloy_provider();
                    match assert_send_future(
                        provider
                            .get_block_by_number(BlockNumberOrTag::Number(block_number.as_u64()))
                            .into_future(),
                    )
                    .await
                    {
                        Ok(Some(b)) => b.header.timestamp,
                        Ok(None) => {
                            ctx.log.log(
                                "",
                                &[&"tx_history", &self.ticker],
                                &ERRL!("Block {} is None", block_number),
                            );
                            continue;
                        },
                        Err(e) => {
                            ctx.log.log(
                                "",
                                &[&"tx_history", &self.ticker],
                                &ERRL!("Error {} on getting block {} data", e, block_number),
                            );
                            continue;
                        },
                    }
                };

                let details = TransactionDetails {
                    unsigned: None,
                    tx_json: None,
                    my_balance_change: &received_by_me - &spent_by_me,
                    spent_by_me,
                    received_by_me,
                    total_amount,
                    to: vec![checksum_address(&format!("{:#02x}", to_addr))],
                    from: vec![checksum_address(&format!("{:#02x}", from_addr))],
                    coin: self.ticker.clone(),
                    fee_details: fee_details.map(|d| d.into()),
                    block_height: block_number.as_u64(),
                    tx_hash: format!("{:02x}", BytesJson(raw.hash.as_bytes().to_vec())),
                    tx_hex: BytesJson(rlp::encode(&raw)),
                    internal_id: BytesJson(internal_id.to_vec()),
                    timestamp: block_ts,
                    kmd_rewards: None,
                    transaction_type: Default::default(),
                    memo: None,
                };

                existing_history.push(details);
                existing_history.sort_unstable_by(|a, b| {
                    if a.block_height == 0 {
                        Ordering::Less
                    } else if b.block_height == 0 {
                        Ordering::Greater
                    } else {
                        b.block_height.cmp(&a.block_height)
                    }
                });
                if let Err(e) = self.save_history_to_file(ctx, existing_history).compat().await {
                    ctx.log.log(
                        "",
                        &[&"tx_history", &self.ticker],
                        &ERRL!("Error {} on 'save_history_to_file', stop the history loop", e),
                    );
                    return;
                }
            }
            if saved_events.earliest_block == 0.into() {
                if success_iteration == 0 {
                    ctx.log.log(
                        "😅",
                        &[&"tx_history", &("coin", self.ticker.clone().as_str())],
                        "history has been loaded successfully",
                    );
                }

                success_iteration += 1;
                *self.history_sync_state.lock().unwrap() = HistorySyncState::Finished;
                Timer::sleep(15.).await;
            } else {
                Timer::sleep(2.).await;
            }
        }
    }
}

/// The reason of the undetermined read a legacy payment validation answers when the contract shows the payment as
/// sent and the node does not return the payment transaction.
pub(crate) const PAYMENT_TX_NOT_RETURNED: &str =
    "the contract shows the payment as sent, but the node does not return its transaction";

#[cfg_attr(test, mockable)]
impl EthCoin {
    pub(crate) fn sign_and_send_transaction(&self, value: U256, action: Action, data: Vec<u8>, gas: U256) -> EthTxFut {
        let ctx = try_tx_fus!(MmArc::from_weak(&self.ctx).ok_or("!ctx"));
        let fut = Box::pin(sign_and_send_transaction_impl(
            ctx,
            self.clone(),
            value,
            action,
            data,
            gas,
        ));
        Box::new(fut.compat())
    }

    /// [`Self::sign_and_send_transaction`] signing with `fee`, the fee that priced the gas-limit estimation of
    /// this same transaction (CRD ch.56 R6), instead of a fee fetched under the nonce lock.
    pub(crate) fn sign_and_send_transaction_priced(
        &self,
        value: U256,
        action: Action,
        data: Vec<u8>,
        gas: U256,
        fee: SwapFee,
    ) -> EthTxFut {
        let ctx = try_tx_fus!(MmArc::from_weak(&self.ctx).ok_or("!ctx"));
        let fut = Box::pin(sign_and_send_transaction_priced_impl(
            ctx,
            self.clone(),
            value,
            action,
            data,
            gas,
            Some(fee),
        ));
        Box::new(fut.compat())
    }

    /// [`Self::sign_and_send_transaction`] of a taker fee, whose signed bytes go to `save` before they are broadcast
    /// (CRD ch.51 R27).
    fn sign_and_send_transaction_saved_first(
        &self,
        value: U256,
        action: Action,
        data: Vec<u8>,
        gas: U256,
        save: SaveSignedFee,
    ) -> EthTxFut {
        let ctx = try_tx_fus!(MmArc::from_weak(&self.ctx).ok_or("!ctx"));
        let fut = Box::pin(sign_and_send_transaction_paced_impl(
            ctx,
            self.clone(),
            value,
            action,
            data,
            gas,
            None,
            super::eth_look_after_send::LOOK_ASKS_AFTER_S,
            Some(save),
        ));
        Box::new(fut.compat())
    }

    pub fn send_to_address(&self, address: Address, value: U256) -> EthTxFut {
        self.send_to_address_saved_first(address, value, None)
    }

    /// [`Self::send_to_address`]; with a `save` the signed bytes are handed to it before they are broadcast, and
    /// nothing is broadcast when it fails (CRD ch.51 R27).
    pub(crate) fn send_to_address_saved_first(
        &self,
        address: Address,
        value: U256,
        save: Option<SaveSignedFee>,
    ) -> EthTxFut {
        let (value, action, data, gas) = match &self.coin_type {
            EthCoinType::Eth => (value, Action::Call(address), vec![], self.gas_limit.eth_send_coins),
            EthCoinType::Erc20 {
                platform: _,
                token_addr,
            } => {
                let abi = try_tx_fus!(Contract::load(ERC20_ABI.as_bytes()));
                let function = try_tx_fus!(abi.function("transfer"));
                let data = try_tx_fus!(function.encode_input(&[Token::Address(address), Token::Uint(value)]));
                (0.into(), Action::Call(*token_addr), data, self.gas_limit.eth_send_erc20)
            },
            // A TRON transfer is a signed protobuf transaction, which this function's EVM transaction type cannot
            // carry. The swap's DEX fee of a TRON coin is sent by `tron::swap::send` (CRD ch.21 §21.11C).
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                return Box::new(futures01::future::err(TransactionErr::Plain(ERRL!(
                    "A TRON coin does not send through the EVM transfer path"
                ))))
            },
        };
        let gas = U256::from(gas);
        match save {
            Some(save) => self.sign_and_send_transaction_saved_first(value, action, data, gas, save),
            None => self.sign_and_send_transaction(value, action, data, gas),
        }
    }

    pub(crate) fn send_hash_time_locked_payment(
        &self,
        id: Vec<u8>,
        value: U256,
        time_lock: u32,
        secret_hash: &[u8],
        receiver_addr: Address,
        swap_contract_address: Address,
    ) -> EthTxFut {
        // CRD ch.51 R72A: the contract's `bytes20` slot carries the value derived from the shared `secret_hash`.
        // `id` is the swap id, computed by the caller over the shared value itself and left as it is.
        let contract_hash = match contract_secret_hash(secret_hash) {
            Ok(hash) => hash,
            Err(e) => {
                return Box::new(futures01::future::err(TransactionErr::Plain(ERRL!("{}", e))));
            },
        };
        match &self.coin_type {
            EthCoinType::Eth => {
                let function = try_tx_fus!(SWAP_CONTRACT.function("ethPayment"));
                let data = try_tx_fus!(function.encode_input(&[
                    Token::FixedBytes(id),
                    Token::Address(receiver_addr),
                    Token::FixedBytes(contract_hash.to_vec()),
                    Token::Uint(U256::from(time_lock))
                ]));
                self.sign_and_send_transaction(
                    value,
                    Action::Call(swap_contract_address),
                    data,
                    U256::from(self.gas_limit.eth_payment),
                )
            },
            EthCoinType::Erc20 {
                platform: _,
                token_addr,
            } => {
                let allowance_fut = self
                    .allowance(swap_contract_address)
                    .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)));

                let function = try_tx_fus!(SWAP_CONTRACT.function("erc20Payment"));
                let data = try_tx_fus!(function.encode_input(&[
                    Token::FixedBytes(id),
                    Token::Uint(value),
                    Token::Address(*token_addr),
                    Token::Address(receiver_addr),
                    Token::FixedBytes(contract_hash.to_vec()),
                    Token::Uint(U256::from(time_lock))
                ]));

                let arc = self.clone();
                let gas_limit = U256::from(self.gas_limit.erc20_payment);
                Box::new(allowance_fut.and_then(move |allowed| -> EthTxFut {
                    if allowed < value {
                        Box::new(
                            arc.approve_for_v1_payment(swap_contract_address, U256::max_value())
                                .and_then(move |_approved| {
                                    arc.sign_and_send_transaction(
                                        0.into(),
                                        Action::Call(swap_contract_address),
                                        data,
                                        gas_limit,
                                    )
                                }),
                        )
                    } else {
                        Box::new(arc.sign_and_send_transaction(
                            0.into(),
                            Action::Call(swap_contract_address),
                            data,
                            gas_limit,
                        ))
                    }
                }))
            },
            // A TRON payment is a signed protobuf transaction, which this function's EVM transaction type cannot
            // carry. The swap's payment of a TRON coin is sent by `tron::swap::send` (CRD ch.21 §21.11C).
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => Box::new(futures01::future::err(TransactionErr::Plain(
                ERRL!("A TRON coin does not send its payment through the EVM payment path"),
            ))),
        }
    }

    pub(crate) fn spend_hash_time_locked_payment(
        &self,
        payment: SignedEthTx,
        swap_contract_address: Address,
        secret: &[u8],
    ) -> EthTxFut {
        self.spend_hash_time_locked_payment_at_gas_step(payment, swap_contract_address, secret, None)
    }

    /// [`EthCoin::spend_hash_time_locked_payment`] with the claim's gas limit raised by `step` (CRD ch.51 §51.6L
    /// R130 item 10); `None` keeps the normal limit of the coin's `gas_limit` block.
    pub(crate) fn spend_hash_time_locked_payment_at_gas_step(
        &self,
        payment: SignedEthTx,
        swap_contract_address: Address,
        secret: &[u8],
        step: Option<ClaimGasStep>,
    ) -> EthTxFut {
        let at_step = move |normal: u64| step.map_or(normal, |step| step.limit(normal));
        let spend_func = try_tx_fus!(SWAP_CONTRACT.function("receiverSpend"));
        let clone = self.clone();
        let secret_vec = secret.to_vec();

        match self.coin_type {
            EthCoinType::Eth => {
                let payment_func = try_tx_fus!(SWAP_CONTRACT.function("ethPayment"));
                let decoded = try_tx_fus!(payment_func.decode_input(&payment.data[4..]));

                let state_f = self.payment_status(swap_contract_address, decoded[0].clone());
                Box::new(
                    state_f
                        .map_err(TransactionErr::Plain)
                        .and_then(move |state| -> EthTxFut {
                            if state != PAYMENT_STATE_SENT.into() {
                                return Box::new(futures01::future::err(TransactionErr::Plain(ERRL!(
                                    "Payment {:?} state is not PAYMENT_STATE_SENT, got {}",
                                    payment,
                                    state
                                ))));
                            }

                            let value = payment.value;
                            let data = try_tx_fus!(spend_func.encode_input(&[
                                decoded[0].clone(),
                                Token::Uint(value),
                                Token::FixedBytes(secret_vec),
                                Token::Address(Address::default()),
                                Token::Address(payment.sender()),
                            ]));

                            clone.sign_and_send_transaction(
                                0.into(),
                                Action::Call(swap_contract_address),
                                data,
                                U256::from(at_step(clone.gas_limit.eth_receiver_spend)),
                            )
                        }),
                )
            },
            EthCoinType::Erc20 {
                platform: _,
                token_addr,
            } => {
                let payment_func = try_tx_fus!(SWAP_CONTRACT.function("erc20Payment"));
                let decoded = try_tx_fus!(payment_func.decode_input(&payment.data[4..]));
                let state_f = self.payment_status(swap_contract_address, decoded[0].clone());

                Box::new(
                    state_f
                        .map_err(TransactionErr::Plain)
                        .and_then(move |state| -> EthTxFut {
                            if state != PAYMENT_STATE_SENT.into() {
                                return Box::new(futures01::future::err(TransactionErr::Plain(ERRL!(
                                    "Payment {:?} state is not PAYMENT_STATE_SENT, got {}",
                                    payment,
                                    state
                                ))));
                            }
                            let data = try_tx_fus!(spend_func.encode_input(&[
                                decoded[0].clone(),
                                decoded[1].clone(),
                                Token::FixedBytes(secret_vec),
                                Token::Address(token_addr),
                                Token::Address(payment.sender()),
                            ]));

                            clone.sign_and_send_transaction(
                                0.into(),
                                Action::Call(swap_contract_address),
                                data,
                                U256::from(at_step(clone.gas_limit.erc20_receiver_spend)),
                            )
                        }),
                )
            },
            // V1 Ethereum HTLC swaps; TRON path is gated. P10.2.5.
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => Box::new(futures01::future::err(TransactionErr::Plain(
                ERRL!("a TRON spend is sent by tron::swap::watch before this point"),
            ))),
        }
    }

    pub(crate) fn refund_hash_time_locked_payment(
        &self,
        swap_contract_address: Address,
        payment: SignedEthTx,
    ) -> EthTxFut {
        let refund_func = try_tx_fus!(SWAP_CONTRACT.function("senderRefund"));
        let clone = self.clone();

        match self.coin_type {
            EthCoinType::Eth => {
                let payment_func = try_tx_fus!(SWAP_CONTRACT.function("ethPayment"));
                let decoded = try_tx_fus!(payment_func.decode_input(&payment.data[4..]));

                let state_f = self.payment_status(swap_contract_address, decoded[0].clone());
                Box::new(
                    state_f
                        .map_err(TransactionErr::Plain)
                        .and_then(move |state| -> EthTxFut {
                            if state != PAYMENT_STATE_SENT.into() {
                                return Box::new(futures01::future::err(TransactionErr::Plain(ERRL!(
                                    "Payment {:?} state is not PAYMENT_STATE_SENT, got {}",
                                    payment,
                                    state
                                ))));
                            }

                            let value = payment.value;
                            let data = try_tx_fus!(refund_func.encode_input(&[
                                decoded[0].clone(),
                                Token::Uint(value),
                                decoded[2].clone(),
                                Token::Address(Address::default()),
                                decoded[1].clone(),
                            ]));

                            clone.sign_and_send_transaction(
                                0.into(),
                                Action::Call(swap_contract_address),
                                data,
                                U256::from(clone.gas_limit.eth_sender_refund),
                            )
                        }),
                )
            },
            EthCoinType::Erc20 {
                platform: _,
                token_addr,
            } => {
                let payment_func = try_tx_fus!(SWAP_CONTRACT.function("erc20Payment"));
                let decoded = try_tx_fus!(payment_func.decode_input(&payment.data[4..]));
                let state_f = self.payment_status(swap_contract_address, decoded[0].clone());
                Box::new(
                    state_f
                        .map_err(TransactionErr::Plain)
                        .and_then(move |state| -> EthTxFut {
                            if state != PAYMENT_STATE_SENT.into() {
                                return Box::new(futures01::future::err(TransactionErr::Plain(ERRL!(
                                    "Payment {:?} state is not PAYMENT_STATE_SENT, got {}",
                                    payment,
                                    state
                                ))));
                            }

                            let data = try_tx_fus!(refund_func.encode_input(&[
                                decoded[0].clone(),
                                decoded[1].clone(),
                                decoded[4].clone(),
                                Token::Address(token_addr),
                                decoded[3].clone(),
                            ]));

                            clone.sign_and_send_transaction(
                                0.into(),
                                Action::Call(swap_contract_address),
                                data,
                                U256::from(clone.gas_limit.erc20_sender_refund),
                            )
                        }),
                )
            },
            // V1 Ethereum HTLC refund; TRON refund is a separate flow. `send_taker_refunds_payment` and
            // `send_maker_refunds_payment` hand a TRON coin to `tron_refund` before they get here, so a TRON swap
            // does not reach this arm; it refuses instead of panicking.
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => Box::new(futures01::future::err(TransactionErr::Plain(
                ERRL!("a TRON refund is sent by tron::swap::watch before this point"),
            ))),
        }
    }

    pub(crate) fn my_balance(&self) -> BalanceFut<U256> {
        let coin = self.clone();
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            match coin.coin_type {
                EthCoinType::Eth => assert_send_future(
                    coin.web3
                        .client()
                        .request::<_, U256>("eth_getBalance", (coin.my_address, BlockNumber::Latest)),
                )
                .await
                .map_err(|e| MmError::new(BalanceError::Transport(e.to_string()))),
                EthCoinType::Erc20 { ref token_addr, .. } => {
                    let function = ERC20_CONTRACT.function("balanceOf")?;
                    let data = function.encode_input(&[Token::Address(coin.my_address)])?;

                    let res = coin
                        .call_request(*token_addr, None, Some(data.into()))
                        .compat()
                        .await
                        .mm_err(BalanceError::from)?;
                    let decoded = function.decode_output(&res.0)?;
                    match decoded[0] {
                        Token::Uint(number) => Ok(number),
                        _ => {
                            let error = format!("Expected U256 as balanceOf result but got {:?}", decoded);
                            MmError::err(BalanceError::InvalidResponse(error))
                        },
                    }
                },
                // TRON balance is fetched via the dedicated TRON HTTP API, not via web3.
                EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                    crate::eth::tron::balance::coin_balance_units(&coin).await
                },
            }
        };
        Box::new(fut.boxed().compat())
    }

    /// Estimates how much gas is necessary to allow the contract call to complete.
    /// `contract_addr` can be a ERC20 token address or any other contract address.
    ///
    /// # Important
    ///
    /// Don't use this method to estimate gas for a withdrawal of `ETH` coin.
    /// For more details, see `withdraw_impl`.
    ///
    /// Also, note that the contract call has to be initiated by my wallet address,
    /// because [`CallRequest::from`] is set to [`EthCoinImpl::my_address`].
    pub(crate) fn estimate_gas_for_contract_call(&self, contract_addr: Address, call_data: Bytes) -> Web3RpcFut<U256> {
        let coin = self.clone();
        let fut = async move {
            coin.estimate_contract_call_priced(contract_addr, call_data)
                .await
                .map(|(gas, _fee)| gas)
        };
        Box::new(fut.boxed().compat())
    }

    /// [`Self::estimate_gas_for_contract_call`], also returning the fee that priced the accepted estimation
    /// request, for the caller that signs the same transaction with it (CRD ch.56 R6).
    pub(crate) async fn estimate_contract_call_priced(
        &self,
        contract_addr: Address,
        call_data: Bytes,
    ) -> Web3RpcResult<(U256, SwapFee)> {
        self.estimate_contract_call_with_fee(contract_addr, call_data, None)
            .await
    }

    /// The gas estimate of an ERC-20 `approve` for an order-time sender fee (CRD ch.57, status note of 2026-12-31
    /// after R57.5.3b, item 3), priced with [`Self::order_time_estimation_fee`]. Nothing is signed with it.
    pub(crate) async fn order_time_approve_estimate(
        &self,
        token_addr: Address,
        approve_data: Bytes,
    ) -> Web3RpcResult<U256> {
        let first_fee = self.order_time_estimation_fee().await?;
        self.estimate_contract_call_with_fee(token_addr, approve_data, Some(first_fee))
            .await
            .map(|(gas, _fee)| gas)
    }

    /// The fee fields of an order-time estimation request (CRD ch.57, status note of 2026-12-31 after R57.5.3b, item
    /// 4). Nothing is signed with them.
    ///
    /// CRD ch.56, status note of 2027-01-01 after R6 (maintainer decision of 2027-01-01): under the legacy policy the
    /// price is the shared reading of [`Self::get_gas_price`], which an order-posting request shares within its fee
    /// scope and which is resolved afresh outside one; no price is fetched for the estimate. Under an EIP-1559 tier
    /// policy the fee is fetched for it as CRD ch.56 R6 says: the only cached EIP-1559 reading is that of the
    /// `get_eth_estimated_fee_per_gas` request, which a wallet also signs with.
    pub(crate) async fn order_time_estimation_fee(&self) -> Web3RpcResult<SwapFee> {
        match self.swap_gas_fee_policy() {
            SwapGasFeePolicy::Legacy => Ok(SwapFee::Legacy {
                gas_price: self.get_gas_price().compat().await?,
            }),
            _ => {
                self.fresh_estimation_fee(EstimationFeeSource::SwapPolicy)
                    .compat()
                    .await
            },
        }
    }

    /// The order-time gas estimate of `request` (CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6), priced
    /// with [`Self::order_time_estimation_fee`]. An error says whether fetching the fee failed (`true`) or the
    /// estimate itself (`false`): only the latter is an estimation failure that a caller may explain by a balance.
    pub(crate) async fn order_time_estimate(
        &self,
        request: CallRequest,
    ) -> Result<U256, (MmError<Web3RpcError>, bool)> {
        let first_fee = self.order_time_estimation_fee().await.map_err(|e| (e, true))?;
        self.estimate_gas_priced(request, EstimationFeeSource::SwapPolicy, Some(first_fee))
            .await
            .map(|(gas, _fee)| gas)
            .map_err(|e| (e, false))
    }

    /// [`Self::estimate_contract_call_priced`] with `first_fee`, when given, as the fee of the first estimation
    /// request (see [`Self::estimate_gas_priced`]).
    async fn estimate_contract_call_with_fee(
        &self,
        contract_addr: Address,
        call_data: Bytes,
        first_fee: Option<SwapFee>,
    ) -> Web3RpcResult<(U256, SwapFee)> {
        let estimate_gas_req = CallRequest {
            value: Some(U256::zero()),
            data: Some(call_data),
            from: Some(self.my_address),
            to: contract_addr,
            gas: None,
            // The fee fields are set by `estimate_gas_priced`. A price must be supplied because some smart
            // contracts base their logic on gas price, e.g. TUSD:
            // https://github.com/KomodoPlatform/atomicDEX-API/issues/643
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
        };
        self.estimate_gas_priced(estimate_gas_req, EstimationFeeSource::SwapPolicy, first_fee)
            .await
    }

    /// The RAW gas figure of an ERC-20 `approve` call, as estimated by the node. It is never scaled: the
    /// sender-side token trade preimage adds exactly this figure (CRD R57.5.3b item 6), and the V2 allowance
    /// step and the plain approve RPC use it unscaled (R57.5.3b item 5).
    ///
    /// The per-coin `estimate_gas_mult` is applied in exactly one place, [`Self::approve_for_v1_payment`], to
    /// the limit of the approve transaction it broadcasts. A configured limit (`gas_limit`, `gas_limit_v2`,
    /// including `approve_payment`) never passes through here and is never scaled (R57.5.3a).
    pub(crate) fn approve_gas_estimate(&self, token_addr: Address, approve_data: Bytes) -> Web3RpcFut<U256> {
        self.estimate_gas_for_contract_call(token_addr, approve_data)
    }

    pub(crate) fn eth_balance(&self) -> BalanceFut<U256> {
        // LP-17: alloy raw RPC for eth_getBalance. Returned U256
        // shape preserved by deserializing into web3's U256 alias.
        let provider = self.alloy_provider();
        let addr = self.my_address;
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            assert_send_future(
                provider
                    .client()
                    .request::<_, U256>("eth_getBalance", (addr, BlockNumber::Latest)),
            )
            .await
            .map_err(|e| MmError::new(BalanceError::Transport(e.to_string())))
        };
        Box::new(fut.boxed().compat())
    }

    pub(crate) fn call_request(&self, to: Address, value: Option<U256>, data: Option<Bytes>) -> Web3RpcFut<Bytes> {
        let request = CallRequest {
            from: Some(self.my_address),
            to,
            gas: None,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            value,
            data,
        };

        // LP-17: alloy raw RPC for eth_call.
        let provider = self.alloy_provider();
        let fut = async move {
            use crate::eth::alloy_compat::assert_send_future;
            assert_send_future(
                provider
                    .client()
                    .request::<_, Bytes>("eth_call", (request, BlockNumber::Latest)),
            )
            .await
            .map_to_mm(|e| Web3RpcError::Transport(e.to_string()))
        };
        Box::new(fut.boxed().compat())
    }

    pub(crate) fn allowance(&self, spender: Address) -> Web3RpcFut<U256> {
        let coin = self.clone();
        let fut = async move {
            match coin.coin_type {
                EthCoinType::Eth => MmError::err(Web3RpcError::Internal(
                    "'allowance' must not be called for ETH coin".to_owned(),
                )),
                EthCoinType::Erc20 { ref token_addr, .. } => {
                    let function = ERC20_CONTRACT.function("allowance")?;
                    let data = function.encode_input(&[Token::Address(coin.my_address), Token::Address(spender)])?;

                    let res = coin.call_request(*token_addr, None, Some(data.into())).compat().await?;
                    let decoded = function.decode_output(&res.0)?;

                    match decoded[0] {
                        Token::Uint(number) => Ok(number),
                        _ => {
                            let error = format!("Expected U256 as allowance result but got {:?}", decoded);
                            MmError::err(Web3RpcError::InvalidResponse(error))
                        },
                    }
                },
                // TRC20 allowance would use the dedicated TRON read-only call;
                // ETH allowance() pipeline is not used. Gated until P10.2.5.
                EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                    MmError::err(Web3RpcError::Internal(tron_swaps_unsupported("allowance")))
                },
            }
        };
        Box::new(fut.boxed().compat())
    }

    /// Broadcasts an ERC-20 `approve` with the node's RAW gas estimate as its limit. Used by the V2 allowance
    /// step and the approve RPC, which the gas-estimate multiplier never reaches (CRD R57.5.3b item 5).
    pub(crate) fn approve(&self, spender: Address, amount: U256) -> EthTxFut {
        self.approve_with_gas(spender, amount, false)
    }

    /// Broadcasts the legacy (V1) ERC-20 `approve` that precedes an ERC-20 HTLC payment when the allowance
    /// is short. This is the one transaction whose estimated gas limit is scaled by the coin's
    /// `estimate_gas_mult` (CRD R57.5.3b item 5): the limit is `trunc(estimate x multiplier)`, and a negative
    /// multiplier fails the transaction here, at send time.
    pub(crate) fn approve_for_v1_payment(&self, spender: Address, amount: U256) -> EthTxFut {
        self.approve_with_gas(spender, amount, true)
    }

    fn approve_with_gas(&self, spender: Address, amount: U256, scale_estimate: bool) -> EthTxFut {
        let coin = self.clone();
        let fut = async move {
            let token_addr = match coin.coin_type {
                EthCoinType::Eth => return TX_PLAIN_ERR!("'approve' is expected to be call for ERC20 coins only"),
                EthCoinType::Erc20 { token_addr, .. } => token_addr,
                // ERC20 approve() is not used for TRON/TRC20 (the TRON contract
                // surface is invoked via the TRON HTTP API). Gated until P10.2.5.
                EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                    return TX_PLAIN_ERR!("{}", tron_swaps_unsupported("approve"))
                },
            };
            let function = try_tx_s!(ERC20_CONTRACT.function("approve"));
            let data = try_tx_s!(function.encode_input(&[Token::Address(spender), Token::Uint(amount)]));

            // CRD ch.56 R6: one fee fetch prices the estimation and the signature of this approve.
            let (estimate, fee) = coin
                .estimate_contract_call_priced(token_addr, Bytes::from(data.clone()))
                .await
                .map_err(estimation_tx_err)?;
            let gas_limit = if scale_estimate {
                scale_gas_estimate(estimate, coin.estimate_gas_mult)
                    .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))?
            } else {
                estimate
            };

            coin.sign_and_send_transaction_priced(0.into(), Action::Call(token_addr), data, gas_limit, fee)
                .compat()
                .await
        };
        Box::new(fut.boxed().compat())
    }

    /// Gets `PaymentSent` events from etomic swap smart contract since `from_block`
    pub(crate) fn payment_sent_events(
        &self,
        swap_contract_address: Address,
        from_block: u64,
        to_block: u64,
    ) -> Box<dyn Future<Item = Vec<Log>, Error = String> + Send> {
        let topic = try_fus!(SWAP_CONTRACT.event("PaymentSent")).signature();

        // CRD ch.17 R17.8.1: the range is searched in windows of at most `W` blocks.
        let querier = self.logs_querier();
        Box::new(
            querier
                .get_logs(topic, swap_contract_address, from_block, to_block)
                .boxed()
                .compat(),
        )
    }

    /// Returns events from `from_block` to `to_block` (or latest if None) for a given contract and event.
    pub(crate) async fn events_from_block(
        &self,
        swap_contract_address: Address,
        event_name: &str,
        from_block: u64,
        to_block: Option<u64>,
        swap_contract: &Contract,
    ) -> MmResult<Vec<Log>, FindPaymentSpendError> {
        let topic = swap_contract.event(event_name)?.signature();
        let to_block = match to_block {
            Some(block) => block,
            None => self
                .current_block()
                .compat()
                .await
                .map_err(FindPaymentSpendError::Transport)?,
        };
        // CRD ch.17 R17.8.1: the range is searched in windows of at most `W` blocks.
        let events_logs = self
            .logs_querier()
            .get_logs(topic, swap_contract_address, from_block, to_block)
            .await
            .map_err(FindPaymentSpendError::Transport)?;
        Ok(events_logs)
    }

    /// Waits until the allowance for `spender` reaches `required_allowance` or `wait_until` expires.
    pub(crate) fn wait_for_required_allowance(
        &self,
        spender: Address,
        required_allowance: U256,
        wait_until: u64,
    ) -> Web3RpcFut<()> {
        const CHECK_ALLOWANCE_EVERY: f64 = 5.;

        let selfi = self.clone();
        let fut = async move {
            loop {
                if now_ms() / 1000 > wait_until {
                    return MmError::err(Web3RpcError::Internal(ERRL!(
                        "Waited too long until {} for allowance to be updated to at least {}",
                        wait_until,
                        required_allowance
                    )));
                }

                match selfi.allowance(spender).compat().await {
                    Ok(allowed) if allowed >= required_allowance => return Ok(()),
                    Ok(_allowed) => (),
                    Err(e) => match e.get_inner() {
                        Web3RpcError::Transport(e) => error!("Error {} on trying to get the allowed amount!", e),
                        _ => return Err(e),
                    },
                }

                Timer::sleep(CHECK_ALLOWANCE_EVERY).await;
            }
        };
        Box::new(fut.boxed().compat())
    }

    /// Validates the counterparty's legacy payment `payment_tx`. `wait_until` (UNIX seconds) bounds the retries of
    /// the payment read under an adopted swap-evidence policy (CRD ch.51 §51.6G R100); the read is made at least
    /// once.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_payment(
        &self,
        payment_tx: &[u8],
        time_lock: u32,
        sender_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        expected_swap_contract_address: Address,
        wait_until: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let unsigned: UnverifiedTransaction = try_fus!(rlp::decode(payment_tx));
        let tx = try_fus!(SignedEthTx::new(unsigned));
        let sender = try_fus!(addr_from_raw_pubkey(sender_pub));
        let expected_value = try_fus!(wei_from_big_decimal(&amount, self.decimals));
        let selfi = self.clone();
        let secret_hash = secret_hash.to_vec();
        let fut = async move {
            // The swap id is computed over the shared value, as the sender computed it (ch.51 R72A).
            let swap_id = selfi.etomic_swap_id(time_lock, &secret_hash);
            // LP-17: alloy `Provider::get_transaction_by_hash` replaces
            // `web3.eth().transaction(...)`. The fetched alloy
            // `Transaction` carries the typed-envelope inner; field
            // accesses are routed through `alloy::consensus::Transaction`
            // (gas_price/value/input/to/etc.) plus the wrapper's own
            // `inner.signer()`. Wire-level RPC method
            // `eth_getTransactionByHash` is unchanged.
            use crate::eth::alloy_compat::assert_send_future;
            use alloy::consensus::Transaction as _;
            use alloy::providers::Provider;

            let tx_from_rpc = match selfi.agreed_swap_reads() {
                // CRD ch.51 §51.6G R100: each node answers the payment's state and its transaction at its own
                // latest block, and the pair must agree within the 60 s tip gap, or the trusted node answers. An
                // undetermined read is an error, never "valid".
                Some(policy) => {
                    let read = try_s!(
                        selfi
                            .agreed_payment_read(&policy, expected_swap_contract_address, &swap_id, tx.hash, wait_until)
                            .await
                    );
                    if read.state != PAYMENT_STATE_SENT.into() {
                        return ERR!("Payment state is not PAYMENT_STATE_SENT, got {}", read.state);
                    }
                    read.tx
                },
                None => {
                    let status = try_s!(
                        selfi
                            .payment_status(expected_swap_contract_address, Token::FixedBytes(swap_id.clone()))
                            .compat()
                            .await
                    );
                    if status != PAYMENT_STATE_SENT.into() {
                        return ERR!("Payment state is not PAYMENT_STATE_SENT, got {}", status);
                    }

                    let provider = selfi.alloy_provider();
                    let alloy_hash = alloy::primitives::B256::from_slice(&tx.hash.0);
                    try_s!(assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await)
                },
            };
            let tx_from_rpc = match tx_from_rpc {
                Some(t) => t,
                // The contract shows the payment as sent (checked above), but the node does not return its
                // transaction, as a load-balanced endpoint can answer while one of its backends lags. The read is
                // undetermined, so the swap step reads again until its deadline (CRD ch.51 status notes of
                // 2026-11-23 under R17 and R28, §51.6G R100 item 3). Every refusal below stays immediate.
                None => {
                    return ERR!(
                        "Payment tx {:#x}: {}",
                        tx.hash,
                        crate::swap_evidence::undetermined(PAYMENT_TX_NOT_RETURNED, &[])
                    )
                },
            };

            let from_addr = Address::from_slice(tx_from_rpc.inner.signer().as_slice());
            if from_addr != sender {
                return ERR!(
                    "Payment tx {:?} was sent from wrong address, expected {:?}",
                    tx_from_rpc,
                    sender
                );
            }

            let envelope = tx_from_rpc.inner.inner();
            let to_addr = envelope.to().map(|a| Address::from_slice(a.as_slice()));
            let tx_value = {
                let bytes: [u8; 32] = envelope.value().to_be_bytes();
                U256::from_big_endian(&bytes)
            };
            let tx_input: Vec<u8> = envelope.input().to_vec();

            match &selfi.coin_type {
                EthCoinType::Eth => {
                    if to_addr != Some(expected_swap_contract_address) {
                        return ERR!(
                            "Payment tx {:?} was sent to wrong address, expected {:?}",
                            tx_from_rpc,
                            expected_swap_contract_address
                        );
                    }

                    if tx_value != expected_value {
                        return ERR!(
                            "Payment tx {:?} value is invalid, expected {:?}",
                            tx_from_rpc,
                            expected_value
                        );
                    }

                    let function = try_s!(SWAP_CONTRACT.function("ethPayment"));
                    let decoded = try_s!(function.decode_input(&tx_input[4..]));
                    if decoded[0] != Token::FixedBytes(swap_id.clone()) {
                        return ERR!("Invalid 'swap_id' {:?}, expected {:?}", decoded, swap_id);
                    }

                    if decoded[1] != Token::Address(selfi.my_address) {
                        return ERR!(
                            "Payment tx receiver arg {:?} is invalid, expected {:?}",
                            decoded[1],
                            Token::Address(selfi.my_address)
                        );
                    }

                    // CRD ch.51 R72A: compared against the value derived from the shared `secret_hash`.
                    check_payment_secret_hash_arg(&decoded[2], &secret_hash)?;

                    if decoded[3] != Token::Uint(U256::from(time_lock)) {
                        return ERR!(
                            "Payment tx time_lock arg {:?} is invalid, expected {:?}",
                            decoded[3],
                            Token::Uint(U256::from(time_lock))
                        );
                    }
                },
                EthCoinType::Erc20 {
                    platform: _,
                    token_addr,
                } => {
                    if to_addr != Some(expected_swap_contract_address) {
                        return ERR!(
                            "Payment tx {:?} was sent to wrong address, expected {:?}",
                            tx_from_rpc,
                            expected_swap_contract_address
                        );
                    }

                    let function = try_s!(SWAP_CONTRACT.function("erc20Payment"));
                    let decoded = try_s!(function.decode_input(&tx_input[4..]));
                    if decoded[0] != Token::FixedBytes(swap_id.clone()) {
                        return ERR!("Invalid 'swap_id' {:?}, expected {:?}", decoded, swap_id);
                    }

                    if decoded[1] != Token::Uint(expected_value) {
                        return ERR!(
                            "Payment tx value arg {:?} is invalid, expected {:?}",
                            decoded[1],
                            Token::Uint(expected_value)
                        );
                    }

                    if decoded[2] != Token::Address(*token_addr) {
                        return ERR!(
                            "Payment tx token_addr arg {:?} is invalid, expected {:?}",
                            decoded[2],
                            Token::Address(*token_addr)
                        );
                    }

                    if decoded[3] != Token::Address(selfi.my_address) {
                        return ERR!(
                            "Payment tx receiver arg {:?} is invalid, expected {:?}",
                            decoded[3],
                            Token::Address(selfi.my_address)
                        );
                    }

                    // CRD ch.51 R72A: compared against the value derived from the shared `secret_hash`.
                    check_payment_secret_hash_arg(&decoded[4], &secret_hash)?;

                    if decoded[5] != Token::Uint(U256::from(time_lock)) {
                        return ERR!(
                            "Payment tx time_lock arg {:?} is invalid, expected {:?}",
                            decoded[5],
                            Token::Uint(U256::from(time_lock))
                        );
                    }
                },
                // V1 ETH/ERC20 payment validation; TRON HTLC payments use a separate validator.
                // `validate_maker_payment` and `validate_taker_payment` hand a TRON coin to `tron_validate_payment`
                // before they get here, so a TRON swap does not reach this arm; it refuses instead of panicking.
                EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                    return ERR!("a TRON payment is validated by tron::swap::watch before this point");
                },
            }

            Ok(())
        };
        Box::new(fut.boxed().compat())
    }

    pub(crate) fn payment_status(
        &self,
        swap_contract_address: H160,
        token: Token,
    ) -> Box<dyn Future<Item = U256, Error = String> + Send + 'static> {
        let function = try_fus!(SWAP_CONTRACT.function("payments"));

        let data = try_fus!(function.encode_input(&[token]));

        Box::new(
            self.call_request(swap_contract_address, None, Some(data.into()))
                .map_err(|e| ERRL!("{}", e))
                .and_then(move |bytes| {
                    let decoded_tokens = try_s!(function.decode_output(&bytes.0));
                    match decoded_tokens[2] {
                        Token::Uint(state) => Ok(state),
                        _ => ERR!("Payment status must be uint, got {:?}", decoded_tokens[2]),
                    }
                }),
        )
    }

    pub(crate) async fn search_for_swap_tx_spend(
        &self,
        tx: &[u8],
        swap_contract_address: Address,
        search_from_block: u64,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        self.search_for_swap_tx_spend_of(tx, swap_contract_address, search_from_block, false)
            .await
    }

    /// [`Self::search_for_swap_tx_spend`] of the node's own payment, whose "not spent" leads toward the send of its
    /// refund.
    pub(crate) async fn search_for_own_swap_tx_spend(
        &self,
        tx: &[u8],
        swap_contract_address: Address,
        search_from_block: u64,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        self.search_for_swap_tx_spend_of(tx, swap_contract_address, search_from_block, true)
            .await
    }

    async fn search_for_swap_tx_spend_of(
        &self,
        tx: &[u8],
        swap_contract_address: Address,
        search_from_block: u64,
        own_payment: bool,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        let unverified: UnverifiedTransaction = try_s!(rlp::decode(tx));
        let tx = try_s!(SignedEthTx::new(unverified));

        let func_name = match self.coin_type {
            EthCoinType::Eth => "ethPayment",
            EthCoinType::Erc20 { .. } => "erc20Payment",
            // V1 ETH/ERC20 search; TRON spend search uses TRON HTTP API. `search_for_swap_tx_spend_my` and
            // `search_for_swap_tx_spend_other` hand a TRON coin to `tron_watch::search_for_spend` before they get
            // here, so a TRON swap does not reach this arm; it refuses instead of panicking.
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => {
                return ERR!("a TRON spend is searched by tron::swap::watch before this point");
            },
        };

        let payment_func = try_s!(SWAP_CONTRACT.function(func_name));
        let decoded = try_s!(payment_func.decode_input(&tx.data[4..]));
        let id = match &decoded[0] {
            Token::FixedBytes(bytes) => bytes.clone(),
            _ => panic!(),
        };

        // Wrap futures with `assert_send_future` so the resulting
        // future is `Send`. The web3 `Box<dyn Future + Send>` futures
        // we still call here are themselves Send, but `.compat()`
        // produces a wrapper that the compiler can't always prove is
        // Send across `await` points; the assertion is sound on
        // native and required for WASM single-thread runtime parity.
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        // CRD ch.17 R17.8.3a: the blocks scanned for this payment are remembered for the session, and a call scans
        // the unscanned blocks from the tip downwards, so a late spend or refund near the tip is found within the
        // first few windows and a call cut short by its caller's budget loses no progress.
        let key: PaymentKey = (swap_contract_address, id);
        // CRD ch.51 §51.6G R100: under an adopted swap-evidence policy each node answers at its own latest block,
        // and the pair must agree within the 60 s tip gap, or the trusted node answers; "not spent" is never
        // taken from an undetermined read.
        if let Some(policy) = self.agreed_swap_reads() {
            return self
                .agreed_swap_tx_spend(
                    &policy,
                    &tx,
                    &key.1,
                    swap_contract_address,
                    search_from_block,
                    own_payment,
                )
                .await;
        }
        let mut current_block = try_s!(assert_send_future(self.current_block().compat()).await);
        let payment_block = match self.logs_window.receipt_block(&key) {
            Some(block) => Some(block),
            None => {
                // The spend cannot precede the payment: the search ends at the payment's block when it is known.
                let block = self.payment_receipt_block(&tx).await;
                if let Some(block) = block {
                    self.logs_window.set_receipt_block(&key, block);
                }
                block
            },
        };
        // The low end is 12 blocks below the receipt block: a reorganization that moves the payment into an earlier
        // block cannot put the spend below it.
        let lowest_block = payment_block.map_or(search_from_block, |block| {
            search_from_block.max(block.saturating_sub(REORG_MARGIN_BLOCKS))
        });
        if current_block < lowest_block {
            current_block = lowest_block;
        }

        let mut window_top = current_block;
        while let Some((unscanned_from, unscanned_to)) =
            self.logs_window.highest_unscanned(&key, lowest_block, window_top)
        {
            // The window is the newest `W` blocks of the unscanned run; `W` is read afresh for every window.
            let to_block = unscanned_to;
            let from_block = unscanned_from.max(to_block.saturating_add(1).saturating_sub(self.logs_window()));

            let spend_events = try_s!(
                assert_send_future(self.spend_events(swap_contract_address, from_block, to_block).compat()).await
            );
            let found = spend_events
                .iter()
                .find(|event| &event.data.0[..32] == key.1.as_slice());

            if let Some(event) = found {
                match event.transaction_hash {
                    Some(tx_hash) => {
                        // LP-17: alloy `Provider::get_transaction_by_hash` +
                        // `signed_tx_from_alloy_tx` round-trip replaces the
                        // legacy `web3.eth().transaction(...).wait()` +
                        // `signed_tx_from_web3_tx` pair. Converting this
                        // function from sync (`.wait()`) to `async` is
                        // sound because all callers (search_for_swap_tx_spend
                        // _my/_other in eth_swap_ops.rs and tests) already
                        // `.await` the returned value.
                        let provider = self.alloy_provider();
                        let alloy_hash = alloy::primitives::B256::from_slice(&tx_hash.0);
                        let transaction =
                            match try_s!(assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await) {
                                Some(t) => t,
                                None => {
                                    return ERR!(
                                        "Found ReceiverSpent event, but transaction {:02x} is missing",
                                        tx_hash
                                    )
                                },
                            };

                        return Ok(Some(FoundSwapTxSpend::Spent(TransactionEnum::from(try_s!(
                            signed_tx_from_alloy_tx(transaction)
                        )))));
                    },
                    None => return ERR!("Found ReceiverSpent event, but it doesn't have tx_hash"),
                }
            }

            let refund_events = try_s!(
                assert_send_future(self.refund_events(swap_contract_address, from_block, to_block).compat()).await
            );
            let found = refund_events
                .iter()
                .find(|event| &event.data.0[..32] == key.1.as_slice());

            if let Some(event) = found {
                match event.transaction_hash {
                    Some(tx_hash) => {
                        let provider = self.alloy_provider();
                        let alloy_hash = alloy::primitives::B256::from_slice(&tx_hash.0);
                        let transaction =
                            match try_s!(assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await) {
                                Some(t) => t,
                                None => {
                                    return ERR!(
                                        "Found SenderRefunded event, but transaction {:02x} is missing",
                                        tx_hash
                                    )
                                },
                            };

                        return Ok(Some(FoundSwapTxSpend::Refunded(TransactionEnum::from(try_s!(
                            signed_tx_from_alloy_tx(transaction)
                        )))));
                    },
                    None => return ERR!("Found SenderRefunded event, but it doesn't have tx_hash"),
                }
            }

            // Recorded only now, after both queries answered and found nothing: a window whose event was found
            // is scanned again by the next call, so that a failure to fetch the transaction loses nothing. The
            // record is done window by window, so a future dropped by the caller's budget keeps its progress.
            self.logs_window.mark_scanned(&key, from_block, to_block, current_block);
            match from_block.checked_sub(1) {
                Some(below) => window_top = below,
                None => break,
            }
        }

        // The whole range down to the low end is scanned and holds no spend or refund. A node that lagged behind
        // the tip may have answered a window above its head as empty (the tip and the logs can come from
        // different nodes), so the record is dropped: the next call scans the range again, newest first.
        self.logs_window.forget_scanned(&key);
        Ok(None)
    }

    /// Get gas price
    ///
    /// CRD ch.57 R57.2.1: the optional gas-station source, `eth_gasPrice` and `eth_feeHistory` are queried
    /// concurrently and the maximum of the sources that produced a value wins.
    /// CRD ch.57 R57.2.6: inside an order-posting request the resolved value is shared by every consumer of
    /// that request ([`crate::request_fee_scope`]); outside such a request it is always resolved afresh.
    /// CRD ch.57 R57.2.7: the reading is shared by the platform coin and all its tokens.
    pub(crate) fn get_gas_price(&self) -> Web3RpcFut<U256> {
        let coin = self.clone();
        let fut = async move {
            // Any per-coin scaling (R57.2.4 `legacy_price_mult`, not implemented) belongs to the value this
            // returns, per coin; the shared reading is the resolved price before it.
            // R57.2.7: a platform coin and its tokens read the gas price from the same sources, so the chain
            // has one reading, keyed by the platform coin. How long it may be reused is the asking coin's
            // lifetime (R38.6.6k).
            let chain = coin.gas_price_chain();
            let asking = coin.ticker.clone();
            crate::request_fee_scope::memoize_shared(
                crate::request_fee_scope::FeeReadKind::EvmGasPrice,
                &chain,
                &asking,
                coin.resolve_gas_price_by(true),
            )
            .await
        };
        Box::new(fut.boxed().compat())
    }

    /// Whether an order-time resolution of the legacy gas price leaves out `eth_feeHistory` (CRD ch.57, status note of
    /// 2026-12-31 after R57.2.1, items 1 and 2): only inside an order-posting request that uses the node's cache for
    /// this coin, when the chain's platform sends only legacy transactions (`max_eth_tx_type` 0) or the fee history
    /// answered no base fee for the chain within the last [`crate::request_fee_scope::FEE_OBSERVATION_SECS`].
    fn order_time_skips_fee_history(&self) -> bool {
        use crate::request_fee_scope::{observed, order_time_reads, FeeObservation};
        if !order_time_reads(&self.ticker) {
            return false;
        }
        let chain = self.gas_price_chain();
        if observed(FeeObservation::NoBaseFee, &chain, &self.ticker) {
            return true;
        }
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return false;
        };
        let platform_entry = crate::coin_conf(&ctx, &chain);
        resolve_max_eth_tx_type(&[&platform_entry], max_eth_tx_type_absent_unrestricted(&ctx)).0 == Some(0)
    }

    /// Resolves the legacy gas price from all sources at once, see [`EthCoin::get_gas_price`]. This is the resolution
    /// fetched for its caller alone (CRD ch.56 R6), which asks every source.
    async fn resolve_gas_price(&self) -> Web3RpcResult<U256> { self.resolve_gas_price_by(false).await }

    /// Resolves the legacy gas price from all sources at once; `order_time` is a resolution for an order-time figure
    /// only: that of [`EthCoin::get_gas_price`], whose value an order-posting request may share, and which also prices
    /// the order-time estimates ([`Self::order_time_estimation_fee`]).
    ///
    /// CRD ch.57, status note of 2026-12-31 after R57.2.1: such a resolution inside an order-posting request leaves
    /// out `eth_feeHistory` on a chain that sends only legacy transactions or has shown no base fee
    /// ([`Self::order_time_skips_fee_history`]), and it records a fee history without a base fee for the chain.
    /// Every other resolution, which is every one of a swap and of a broadcast, asks every source.
    async fn resolve_gas_price_by(&self, order_time: bool) -> Web3RpcResult<U256> {
        let coin = self.clone();
        let skip_fee_history = order_time && self.order_time_skips_fee_history();
        // TODO refactor to error_log_passthrough once simple maker bot is merged
        let gas_station = async {
            match &coin.gas_station_url {
                Some(url) => {
                    match GasStationData::get_gas_price(url, coin.gas_station_decimals, coin.gas_station_policy)
                        .compat()
                        .await
                    {
                        Ok(from_station) => Some(increase_by_percent(from_station, GAS_PRICE_PERCENT)),
                        Err(e) => {
                            error!("{}", gas_station_failed_text(&e, url));
                            None
                        },
                    }
                },
                None => None,
            }
        };

        // LP-17: alloy raw RPC for eth_gasPrice + eth_feeHistory.
        let eth_gas_price = async {
            use crate::eth::alloy_compat::assert_send_future;
            let provider = coin.alloy_provider();
            match assert_send_future(provider.client().request_noparams::<U256>("eth_gasPrice")).await {
                Ok(eth_gas) => Some(eth_gas),
                Err(e) => {
                    error!("Error {} on eth_gasPrice request", e);
                    None
                },
            }
        };

        let eth_fee_history_price = async {
            use crate::eth::alloy_compat::assert_send_future;
            if skip_fee_history {
                return None;
            }
            let provider = coin.alloy_provider();
            match assert_send_future(provider.client().request::<_, FeeHistoryResult>(
                "eth_feeHistory",
                (U256::from(1u64), BlockNumber::Latest, &[] as &[f64]),
            ))
            .await
            {
                Ok(res) => {
                    let base_fee = res.base_fee_per_gas.first().copied();
                    if order_time && base_fee.is_none_or(|fee| fee.is_zero()) {
                        // Only an order-time resolution records it (CRD ch.57, status note of 2026-12-31 after
                        // R57.2.1, item 2).
                        crate::request_fee_scope::observe(
                            crate::request_fee_scope::FeeObservation::NoBaseFee,
                            &coin.gas_price_chain(),
                            &coin.ticker,
                        );
                    }
                    base_fee.map(|val| increase_by_percent(val, BASE_BLOCK_FEE_DIFF_PCT))
                },
                Err(e) => {
                    common::log::debug!(
                        "Optional eth_feeHistory gas-price source is unavailable: {}; using remaining sources",
                        e
                    );
                    None
                },
            }
        };

        let (gas_station_price, eth_gas_price, eth_fee_history_price) =
            futures::join!(gas_station, eth_gas_price, eth_fee_history_price);

        let all_prices = vec![gas_station_price, eth_gas_price, eth_fee_history_price];
        all_prices
            .into_iter()
            .flatten()
            .max()
            .or_mm_err(|| Web3RpcError::Internal("All requests failed".into()))
    }

    /// Get EIP-1559 gas fee estimates (base fee + priority fees at low/medium/high levels).
    /// When `use_simple` is true, only the internal fee-history estimator is used.
    /// Otherwise, tries the configured gas api provider first, falling back to simple.
    pub async fn get_eip1559_gas_fee(
        &self,
        use_simple: bool,
    ) -> Web3RpcResult<fee_estimation::eip1559::FeePerGasEstimated> {
        use fee_estimation::eip1559::block_native::BlocknativeFeeFetcher;
        use fee_estimation::eip1559::infura::InfuraFeeFetcher;
        use fee_estimation::eip1559::simple::FeePerGasSimpleEstimator;
        use fee_estimation::eip1559::{GasApiConfig, GasApiProvider};

        let coin = self.clone();
        let ctx = MmArc::from_weak(&coin.ctx).or_mm_err(|| Web3RpcError::Internal("ctx is null".into()))?;

        let gas_api_conf = ctx.conf["gas_api"].clone();
        if gas_api_conf.is_null() || use_simple {
            return FeePerGasSimpleEstimator::estimate_fee_by_history(&coin)
                .await
                .mm_err(|e| Web3RpcError::Internal(e.to_string()));
        }

        let gas_api_conf: GasApiConfig = serde_json::from_value(gas_api_conf)
            .map_to_mm(|e| Web3RpcError::InvalidResponse(format!("Invalid gas_api config: {}", e)))?;

        let provider_result = match gas_api_conf.provider {
            GasApiProvider::Infura => InfuraFeeFetcher::fetch_fee_estimation(&gas_api_conf.url).await,
            GasApiProvider::Blocknative => BlocknativeFeeFetcher::fetch_fee_estimation(&gas_api_conf.url).await,
        };

        match provider_result {
            Ok(fees) => Ok(fees),
            Err(provider_err) => {
                error!("Gas api provider failed: {}, using internal estimator", provider_err);
                FeePerGasSimpleEstimator::estimate_fee_by_history(&coin)
                    .await
                    .mm_err(|history_err| {
                        Web3RpcError::Internal(format!(
                            "All gas api requests failed. Provider: {}, History: {}",
                            provider_err, history_err
                        ))
                    })
            },
        }
    }
}

pub trait TryToAddress {
    fn try_to_address(&self) -> Result<Address, String>;
}

impl TryToAddress for BytesJson {
    fn try_to_address(&self) -> Result<Address, String> {
        {
            let s = self.0.as_slice();
            if s.len() == 20 {
                Ok(Address::from_slice(s))
            } else {
                Err(format!("invalid address length: {}", s.len()))
            }
        }
    }
}

impl<T: TryToAddress> TryToAddress for Option<T> {
    fn try_to_address(&self) -> Result<Address, String> {
        match self {
            Some(ref inner) => inner.try_to_address(),
            None => ERR!("Cannot convert None to address"),
        }
    }
}

pub fn addr_from_raw_pubkey(pubkey: &[u8]) -> Result<Address, String> {
    let pubkey = try_s!(PublicKey::from_slice(pubkey).map_err(|e| ERRL!("{:?}", e)));
    let eth_public = Public::from_slice(&pubkey.serialize_uncompressed()[1..65]);
    Ok(public_to_address(&eth_public))
}

/// The compressed SEC1 form of an EVM signer's `X || Y` public key: the parity of `Y` selects the prefix. The
/// legacy swap wire carries a secp256k1 key in this form (CRD ch.51 R63).
pub(crate) fn compressed_secp256k1_public(public: &Public) -> [u8; 33] {
    let xy: &[u8] = public.as_ref();
    let mut compressed = [0u8; 33];
    compressed[0] = 0x02 | (xy[63] & 1);
    compressed[1..].copy_from_slice(&xy[..32]);
    compressed
}

pub fn addr_from_pubkey_str(pubkey: &str) -> Result<String, String> {
    let pubkey_bytes = try_s!(hex::decode(pubkey));
    let addr = try_s!(addr_from_raw_pubkey(&pubkey_bytes));
    Ok(format!("{:#02x}", addr))
}

pub fn display_u256_with_decimal_point(number: U256, decimals: u8) -> String {
    let mut string = number.to_string();
    let decimals = decimals as usize;
    if string.len() <= decimals {
        string.insert_str(0, &"0".repeat(decimals - string.len() + 1));
    }

    string.insert(string.len() - decimals, '.');
    string.trim_end_matches('0').into()
}

pub fn u256_to_big_decimal(number: U256, decimals: u8) -> NumConversResult<BigDecimal> {
    let string = display_u256_with_decimal_point(number, decimals);
    Ok(string.parse::<BigDecimal>()?)
}

pub fn wei_from_big_decimal(amount: &BigDecimal, decimals: u8) -> NumConversResult<U256> {
    let mut amount = amount.to_string();
    let dot = amount.find(|c| c == '.');
    let decimals = decimals as usize;
    if let Some(index) = dot {
        let mut fractional = amount.split_off(index);
        // remove the dot from fractional part
        fractional.remove(0);
        if fractional.len() < decimals {
            fractional.insert_str(fractional.len(), &"0".repeat(decimals - fractional.len()));
        }
        fractional.truncate(decimals);
        amount.push_str(&fractional);
    } else {
        amount.insert_str(amount.len(), &"0".repeat(decimals));
    }
    U256::from_dec_str(&amount)
        .map_err(|e| format!("{:?}", e))
        .map_to_mm(NumConversError::new)
}

/// Convert a BigDecimal amount in gwei to U256 in wei (multiply by 10^9).
pub fn wei_from_gwei_decimal(amount: &BigDecimal) -> NumConversResult<U256> { wei_from_big_decimal(amount, 9) }

/// Convert a U256 in wei to BigDecimal in gwei (divide by 10^9).
pub fn wei_to_gwei_decimal(amount: U256) -> NumConversResult<BigDecimal> { u256_to_big_decimal(amount, 9) }

impl Transaction for SignedEthTx {
    fn tx_hex(&self) -> Vec<u8> { rlp::encode(self).to_vec() }

    fn tx_hash(&self) -> BytesJson { self.hash.as_bytes().to_vec().into() }
}

/// LP-17: alloy-flavoured replacement for the legacy
/// `signed_tx_from_web3_tx`.
///
/// Re-builds a legacy `UnverifiedTransaction` (artemii235's parity-ethereum
/// fork — only legacy 9-RLP txs supported here) from an
/// [`alloy::rpc::types::eth::Transaction`] returned by
/// `eth_getTransactionByHash`. This is the chokepoint that lets the
/// HTLC-validation paths (`SwapOps::check_if_my_payment_sent`,
/// `MarketCoinOps::wait_for_tx_spend`, `EthCoinImpl::search_for_swap_tx_spend`)
/// keep producing a `SignedEthTx` whose embedded signature passes the
/// public-key recovery check inside `SignedEthTx::new`.
///
/// Wire / cryptographic invariants:
///
/// - `r`, `s`: alloy returns `U256` (its own); we reflect to
///   `ethereum_types::U256` via the canonical 32-byte big-endian repr.
/// - `v`: alloy stores y_parity as a `bool`; the legacy struct stores
///   the EIP-155-encoded `u64`. Re-encode as `27 + parity` for
///   pre-EIP-155 chains and `35 + 2*chain_id + parity` otherwise. This
///   mirrors what the legacy `web3` JSON-RPC layer used to return for
///   the `v` field.
/// - `hash`: alloy `B256` is bit-for-bit `H256`; copied via
///   `H256::from_slice(...)`.
/// - `gas_price`: legacy envelopes only (typed envelopes are handled before this point by decoding
///   their EIP-2718 bytes, so the `unwrap_or(0)` below never stands in for a missing price).
/// - `gas`, `nonce`: alloy `u64` → `U256`.
/// - `value`, `data`, `to`: direct mapping.
pub fn signed_tx_from_alloy_tx(transaction: alloy::rpc::types::eth::Transaction) -> Result<SignedEthTx, String> {
    use alloy::consensus::Transaction as _;

    let envelope = transaction.into_inner();
    if !matches!(envelope, alloy::consensus::TxEnvelope::Legacy(_)) {
        // Typed transactions are re-decoded from their EIP-2718 encoding so the id, signing hash and
        // sender recovery follow the typed rules; the id must match the one the node reported.
        use alloy::eips::eip2718::Encodable2718;
        let alloy_hash = *envelope.tx_hash();
        let signed = signed_eth_tx_from_bytes(&envelope.encoded_2718())?;
        if signed.tx_hash().as_bytes() != alloy_hash.as_slice() {
            return ERR!(
                "typed transaction id mismatch: node reported 0x{}, decoded envelope hashes to {:?}",
                hex::encode(alloy_hash.as_slice()),
                signed.tx_hash()
            );
        }
        return Ok(signed);
    }
    let signature = envelope.signature();
    let alloy_hash = *envelope.tx_hash();

    let r_bytes: [u8; 32] = signature.r().to_be_bytes();
    let s_bytes: [u8; 32] = signature.s().to_be_bytes();
    let value_bytes: [u8; 32] = envelope.value().to_be_bytes();

    let r_legacy = U256::from_big_endian(&r_bytes);
    let s_legacy = U256::from_big_endian(&s_bytes);
    let value_legacy = U256::from_big_endian(&value_bytes);

    let parity = u64::from(signature.v());
    let v_legacy = match envelope.chain_id() {
        Some(cid) => 35 + 2 * cid + parity,
        None => 27 + parity,
    };

    let action = match envelope.to() {
        Some(addr) => Action::Call(Address::from_slice(addr.as_slice())),
        None => Action::Create,
    };

    let gas_price_u128 = envelope.gas_price().unwrap_or(0);
    let gas_price_bytes = {
        let mut b = [0u8; 32];
        b[16..32].copy_from_slice(&gas_price_u128.to_be_bytes());
        b
    };

    let unverified = UnverifiedTransaction {
        r: r_legacy,
        s: s_legacy,
        v: v_legacy,
        hash: H256::from_slice(alloy_hash.as_slice()),
        body: TxBody {
            data: envelope.input().to_vec(),
            gas: U256::from(envelope.gas_limit()),
            value: value_legacy,
            nonce: U256::from(envelope.nonce()),
            action,
        },
        kind: TxKind::Legacy {
            gas_price: U256::from_big_endian(&gas_price_bytes),
        },
    };

    Ok(try_s!(SignedEthTx::new(unverified)))
}

#[derive(Deserialize, Debug, Serialize)]
pub struct GasStationData {
    // matic gas station average fees is named standard, using alias to support both format.
    #[serde(alias = "average", alias = "standard")]
    pub(crate) average: MmNumber,
    pub(crate) fast: MmNumber,
}

/// Using tagged representation to allow adding variants with coefficients, percentage, etc in the future.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(tag = "policy", content = "additional_data")]
pub enum GasStationPricePolicy {
    /// Use mean between average and fast values, default and recommended to use on ETH mainnet due to
    /// gas price big spikes.
    MeanAverageFast,
    /// Use average value only. Useful for non-heavily congested networks (Matic, etc.)
    Average,
}

impl Default for GasStationPricePolicy {
    fn default() -> Self { GasStationPricePolicy::MeanAverageFast }
}

impl GasStationData {
    pub(crate) fn average_gwei(&self, decimals: u8, gas_price_policy: GasStationPricePolicy) -> NumConversResult<U256> {
        let gas_price = match gas_price_policy {
            GasStationPricePolicy::MeanAverageFast => ((&self.average + &self.fast) / MmNumber::from(2)).into(),
            GasStationPricePolicy::Average => self.average.to_decimal(),
        };
        wei_from_big_decimal(&gas_price, decimals)
    }

    pub(crate) fn get_gas_price(uri: &str, decimals: u8, gas_price_policy: GasStationPricePolicy) -> Web3RpcFut<U256> {
        let uri = uri.to_owned();
        let fut = async move {
            make_gas_station_request(&uri)
                .await
                .mm_err(Into::into)?
                .average_gwei(decimals, gas_price_policy)
                .mm_err(|e| Web3RpcError::Internal(e.0))
        };
        Box::new(fut.boxed().compat())
    }
}

pub async fn get_token_decimals(web3: &super::alloy_compat::KdfProvider, token_addr: Address) -> Result<u8, String> {
    let function = try_s!(ERC20_CONTRACT.function("decimals"));
    let data = try_s!(function.encode_input(&[]));
    let request = CallRequest {
        from: Some(Address::default()),
        to: token_addr,
        gas: None,
        gas_price: None,
        max_fee_per_gas: None,
        max_priority_fee_per_gas: None,
        value: Some(0.into()),
        data: Some(data.into()),
    };

    // LP-17: alloy raw RPC for eth_call.
    let res: Bytes = try_s!(web3
        .client()
        .request::<_, Bytes>("eth_call", (request, BlockNumber::Latest))
        .await
        .map_err(|e| ERRL!("{}", e)));
    let tokens = try_s!(function.decode_output(&res.0));
    let decimals: u64 = match tokens[0] {
        Token::Uint(dec) => dec.as_u64(),
        _ => return ERR!("Invalid decimals type {:?}", tokens),
    };
    Ok(decimals as u8)
}

pub async fn get_token_symbol(web3: &super::alloy_compat::KdfProvider, token_addr: Address) -> Result<String, String> {
    let function = try_s!(ERC20_CONTRACT.function("symbol"));
    let data = try_s!(function.encode_input(&[]));
    let request = CallRequest {
        from: Some(Address::default()),
        to: token_addr,
        gas: None,
        gas_price: None,
        max_fee_per_gas: None,
        max_priority_fee_per_gas: None,
        value: Some(0.into()),
        data: Some(data.into()),
    };

    let res: Bytes = try_s!(web3
        .client()
        .request::<_, Bytes>("eth_call", (request, BlockNumber::Latest))
        .await
        .map_err(|e| ERRL!("{}", e)));
    let tokens = try_s!(function.decode_output(&res.0));
    let symbol = match tokens.into_iter().next() {
        Some(Token::String(s)) => s,
        other => return ERR!("Invalid symbol type {:?}", other),
    };
    Ok(symbol)
}

pub fn valid_addr_from_str(addr_str: &str) -> Result<Address, String> {
    let addr = try_s!(addr_from_str(addr_str));
    if !is_valid_checksum_addr(addr_str) {
        return ERR!("Invalid address checksum");
    }
    Ok(addr)
}

pub fn addr_from_str(addr_str: &str) -> Result<Address, String> {
    if !addr_str.starts_with("0x") {
        return ERR!("Address must be prefixed with 0x");
    };

    Ok(try_s!(Address::from_str(&addr_str[2..])))
}

pub fn rpc_event_handlers_for_eth_transport(ctx: &MmArc, ticker: String) -> Vec<RpcTransportEventHandlerShared> {
    let metrics = ctx.metrics.weak();
    vec![CoinTransportMetrics::new(metrics, ticker, RpcClientType::Ethereum).into_shared()]
}

pub async fn eth_coin_from_conf_and_request(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    req: &Json,
    priv_key: &[u8],
    protocol: CoinProtocol,
) -> Result<EthCoin, String> {
    let params = try_s!(EthCoinActivationParams::from_legacy_request(req, conf));
    eth_coin_from_params_with_priv_key(ctx, ticker, conf, &params, priv_key, protocol)
        .await
        .map_err(|e| e.to_string())
}

/// MetaMask-policy EVM activation (CRD §47.5.A). Builds an [`EthCoin`] whose
/// signer delegates signing and broadcast to the connected browser MetaMask
/// session (`EthSigner::Metamask`); the framework holds no local key. The
/// coin's address is the connected account (CRD R47.5.3); the centrally-threaded
/// `priv_key` is intentionally ignored under this policy.
#[cfg(target_arch = "wasm32")]
pub async fn eth_coin_from_conf_and_request_with_metamask(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    req: &Json,
    metamask_arc: crypto::MetamaskArc,
    protocol: CoinProtocol,
) -> Result<EthCoin, String> {
    let params = try_s!(EthCoinActivationParams::from_legacy_request(req, conf));
    eth_coin_from_params_with_metamask(ctx, ticker, conf, &params, metamask_arc, protocol)
        .await
        .map_err(|e| e.to_string())
}

/// Displays the address in mixed-case checksum form
/// https://github.com/ethereum/EIPs/blob/master/EIPS/eip-55.md
pub fn checksum_address(addr: &str) -> String {
    let mut addr = addr.to_lowercase();
    if addr.starts_with("0x") {
        addr.replace_range(..2, "");
    }

    let mut hasher = Keccak256::default();
    hasher.update(&addr);
    let hash = hasher.finalize();
    let mut result: String = "0x".into();
    for (i, c) in addr.chars().enumerate() {
        if c.is_digit(10) {
            result.push(c);
        } else {
            // https://github.com/ethereum/EIPs/blob/master/EIPS/eip-55.md#specification
            // Convert the address to hex, but if the ith digit is a letter (ie. it's one of abcdef)
            // print it in uppercase if the 4*ith bit of the hash of the lowercase hexadecimal
            // address is 1 otherwise print it in lowercase.
            if hash[i / 2] & (1 << (7 - 4 * (i % 2))) != 0 {
                result.push(c.to_ascii_uppercase());
            } else {
                result.push(c.to_ascii_lowercase());
            }
        }
    }

    result
}

/// Checks that input is valid mixed-case checksum form address
/// The input must be 0x prefixed hex string
pub fn is_valid_checksum_addr(addr: &str) -> bool { addr == checksum_address(addr) }

/// Switch for the node order of a token (CRD ch.35 R35.1.7 / D35.8 (i)).
///
/// `true`: a token shares its platform's live node order, so a node that answered a platform request is
/// preferred by the platform's tokens too (the provider clone shares the transport). `false`: a token starts from
/// a copy of the platform's then-current order and evolves it on its own afterwards.
const TOKEN_SHARES_PLATFORM_NODE_ORDER: bool = true;

/// The provider a token coin uses, derived from its platform's provider per [`TOKEN_SHARES_PLATFORM_NODE_ORDER`].
fn token_node_provider(platform: &super::alloy_compat::KdfProvider) -> super::alloy_compat::KdfProvider {
    if TOKEN_SHARES_PLATFORM_NODE_ORDER {
        platform.clone()
    } else {
        // A provider that is not backed by the failover transport has no order to copy and is shared as is.
        super::alloy_compat::provider_with_own_node_order(platform).unwrap_or_else(|| platform.clone())
    }
}

/// The seconds between two rounds of the pending-nonce request while no node answers (CRD ch.35 R35.1.12).
pub(crate) const NONCE_ROUND_INTERVAL_S: f64 = 1.;

/// A pending nonce and the nodes of step 2 (CRD ch.35 R35.1.12 step 1): the highest answer of a round
/// ([`pending_nonce_from_nodes`]), or the nonce of the read of a transaction the coin signs (CRD ch.35, status note
/// of 2026-12-14 after T35.41, items 1 and 5; [`super::eth_stale_nonce::agreed_pending_nonce`]).
pub(crate) struct PendingNonce {
    pub(crate) nonce: U256,
    /// Every node whose answer equalled `nonce`, or, for the nonce after a recorded transaction that a node
    /// returned at the bound of a stale round (item 5), every node that returned that transaction; never empty.
    pub(crate) nodes: Vec<Web3Instance>,
}

/// The answer of one node to the pending-nonce request of a round (CRD ch.35 R35.1.12 step 1).
pub(crate) struct NodeNonce {
    pub(crate) node: Web3Instance,
    /// The place of the node in the node list the round was made over.
    pub(crate) place: usize,
    pub(crate) nonce: U256,
}

/// How many rounds `pending_nonce_answers` makes before the request fails: the first one and five repeats.
const NONCE_ROUNDS: u32 = 6;

/// The level and the text of the log line of a node that failed the pending-nonce request `e` for `addr` in round
/// `round` (1-based, of `NONCE_ROUNDS`) (CRD ch.35 R35.1.12). `node_line(before, after)` builds the node's R35.1.16
/// line around the two texts, or gives `None` when the node cannot be named. A failure that costs the send nothing
/// is a warning: either another node answered in the round, or no node did and the round will be repeated. Only a
/// failure in the last round, when no node answered and the request fails, is an error.
pub(crate) fn nonce_failure_log(
    e: &str,
    addr: Address,
    round_answered: bool,
    round: u32,
    node_line: impl Fn(&str, &str) -> Option<String>,
) -> (common::log::log_crate::Level, String) {
    use common::log::log_crate::Level;
    let warn_with = |suffix: String| {
        let before = format!("Nonce request for addr {addr:?} failed ({e}) on node ");
        let line = node_line(&before, &suffix)
            .unwrap_or_else(|| format!("Nonce request for addr {addr:?} failed ({e}){suffix}"));
        (Level::Warn, line)
    };
    if round_answered {
        warn_with("; another node answered".to_owned())
    } else if round < NONCE_ROUNDS {
        warn_with(format!(
            "; no node answered, retrying (round {round} of {NONCE_ROUNDS})"
        ))
    } else {
        let before = format!("Error {e} when getting nonce for addr {addr:?} from node ");
        let line = node_line(&before, "").unwrap_or_else(|| format!("Error {e} when getting nonce for addr {addr:?}"));
        (Level::Error, line)
    }
}

/// Requests the pending nonce of `addr` from the nodes of `web3s` that the round `round` asks, concurrently, and
/// returns every answer of the round, in the order of `web3s` (CRD ch.35 R35.1.12 steps 1 and 3;
/// [`super::eth_nonce_round::nonce_round`]). A node that fails is logged and ignored. When no node answers, the round
/// is repeated after `round_interval_s`, up to five more times, before the request fails. The round that decides at
/// the bound of a stale round ([`NonceRound::AtTheBound`]) and the one before a second broadcast
/// ([`NonceRound::SecondBroadcast`]), which the swap asks for again by itself, are made once. Nodes that lag behind do
/// not hold the request: the round ends with the answers it got, and it holds at least one.
///
/// Which answer is the nonce is not decided here: [`super::eth_stale_nonce::agreed_pending_nonce`] decides it for a
/// transaction the coin signs (CRD ch.35, status note of 2026-12-14 after T35.41, item 1),
/// [`pending_nonce_from_nodes`] takes the highest one, and [`super::eth_second_broadcast::decide_second_broadcast`]
/// decides it for a transaction that is broadcast again.
pub(crate) async fn pending_nonce_answers(
    addr: Address,
    web3s: &[Web3Instance],
    round: NonceRound<'_>,
    round_interval_s: f64,
) -> Result<Vec<NodeNonce>, String> {
    let is_single = matches!(round, NonceRound::AtTheBound | NonceRound::SecondBroadcast);
    // The rounds in which no node answered so far; the round being made is the next one.
    let mut errors: u32 = if is_single { NONCE_ROUNDS - 1 } else { 0 };
    loop {
        // The failing nodes are logged after the round, when it is known whether another node answered.
        let RoundEnd { answers, failed } = super::eth_nonce_round::nonce_round(addr, web3s, round).await;
        for (place, e) in failed {
            // R35.1.16: the failing node is named, with the coin's ticker and the node's list position.
            let (level, text) = nonce_failure_log(&e, addr, !answers.is_empty(), errors + 1, |before, after| {
                crate::eth::alloy_compat::provider::direct_node_line(&web3s[place].web3, before, after)
            });
            match level {
                common::log::log_crate::Level::Warn => common::log::warn!("{text}"),
                _ => error!("{text}"),
            }
        }
        if !answers.is_empty() {
            return Ok(answers);
        }
        if is_single {
            return ERR!("No node answered the nonce request for addr {:?}", addr);
        }
        // all requests errored
        errors += 1;
        if errors >= NONCE_ROUNDS {
            return ERR!("Couldn't get nonce after 5 errored attempts, aborting");
        }
        Timer::sleep(round_interval_s).await
    }
}

/// The read of a poll of CRD ch.35 R35.1.12 step 3 after a transaction that was sent to the nodes `sent_to`: the round
/// [`NonceRound::Poll`] of [`pending_nonce_answers`], the highest pending nonce it holds and the nodes that reported
/// it. No record is read and the answer of no node is left out.
///
/// This is not the nonce read of a transaction the coin signs, which is
/// [`super::eth_stale_nonce::agreed_pending_nonce`] (CRD ch.35, status note of 2026-12-14 after T35.41, items 1 and
/// 2). The polls after an accepted send read through it (item 4).
pub(crate) async fn pending_nonce_from_nodes(
    addr: Address,
    web3s: &[Web3Instance],
    sent_to: &[Web3Instance],
    round_interval_s: f64,
) -> Result<PendingNonce, String> {
    let answers = pending_nonce_answers(addr, web3s, NonceRound::Poll { sent_to }, round_interval_s).await?;
    let Some(nonce) = answers.iter().map(|answer| answer.nonce).max() else {
        return ERR!("No node answered the nonce request for addr {:?}", addr);
    };
    let reporting = answers.into_iter().filter(|answer| answer.nonce == nonce);
    Ok(PendingNonce {
        nonce,
        nodes: reporting.map(|answer| answer.node).collect(),
    })
}

/// Requests the pending nonce from the nodes of `web3s` after a transaction that was sent to the nodes `sent_to`, and
/// returns the highest one (CRD ch.35 R35.1.12 step 3; status note of 2026-12-16 after T35.47, item (f)).
/// Nodes might need some time to sync and there can be other coins that use same nodes in different order;
/// a lagging node is outvoted instead of being waited for.
///
/// The polls after an accepted send read through this function (CRD ch.35, status note of 2026-12-14 after T35.41,
/// item 4). The nonce of a transaction the coin signs is read through
/// [`super::eth_stale_nonce::agreed_pending_nonce`] instead, where a node whose answer stands alone above the
/// others does not decide the nonce (item 1).
#[cfg_attr(test, mockable)]
pub fn get_addr_nonce(
    addr: Address,
    web3s: Vec<Web3Instance>,
    sent_to: Vec<Web3Instance>,
) -> Box<dyn Future<Item = U256, Error = String> + Send> {
    let fut = async move {
        pending_nonce_from_nodes(addr, &web3s, &sent_to, NONCE_ROUND_INTERVAL_S)
            .await
            .map(|pending| pending.nonce)
    };
    Box::new(Box::pin(fut).compat())
}

/// Switch for the signed-transaction broadcast (CRD ch.35 R35.1.12 step 2, D35.8 (v)).
///
/// `true`: the transaction goes concurrently to every node that reported the nonce of the read (the nonce the nodes
/// agree on; CRD ch.35, status note of 2026-12-14 after T35.41, item 1); the first acceptance wins. `false` is the
/// maintainer's alternative, "a self-signed send leaves rotation and cutoff out: one node, one bound": the
/// transaction goes to the first node of that set only.
const BROADCAST_TO_EVERY_HIGHEST_NONCE_NODE: bool = true;

/// The phrases by which the message of a node's JSON-RPC error to `eth_sendRawTransaction` says that the node
/// already has the transaction, in lower case: the texts of the common clients, matched by containment in the
/// lower-cased message.
pub(crate) const NODE_ALREADY_HAS_TX_PHRASES: [&str; 5] = [
    "already known",
    "alreadyknown",
    "known transaction",
    "already imported",
    "already exists",
];

/// Whether `message`, the message of a node's JSON-RPC error to `eth_sendRawTransaction`, says that the node
/// already has the transaction: it contains one of [`NODE_ALREADY_HAS_TX_PHRASES`], whatever its letter case. A
/// message that speaks of an "unknown transaction" is not matched by "known transaction". What any other error
/// says is decided by [`broadcast_error_answer`].
pub(crate) fn node_already_has_tx(message: &str) -> bool {
    let message = message.to_lowercase().replace("unknown transaction", "");
    NODE_ALREADY_HAS_TX_PHRASES
        .iter()
        .any(|phrase| message.contains(phrase))
}

/// The codes of a node's JSON-RPC error to `eth_sendRawTransaction` that say nothing about the transaction,
/// whatever the message of the error:
///
/// - `-32603`: internal error (JSON-RPC 2.0);
/// - `-32005`: limit exceeded (EIP-1474);
/// - `429`: too many requests, the HTTP status as the code of the error.
///
/// A client may use `-32005` for a refusal of the transaction itself. Such an answer still counts as saying
/// nothing about the transaction: the transaction is then broadcast again within the bound.
pub(crate) const NO_ANSWER_ABOUT_TX_CODES: [i64; 3] = [-32603, -32005, 429];

/// The phrases by which the message of a node's JSON-RPC error to `eth_sendRawTransaction` says that the node
/// limits the requests it serves, in lower case, matched by containment in the lower-cased message. Such an error
/// says nothing about the transaction, whatever its code.
pub(crate) const NO_ANSWER_ABOUT_TX_PHRASES: [&str; 6] = [
    "rate limit",
    "rate-limit",
    "ratelimit",
    "too many requests",
    "throttl",
    "quota",
];

/// What a node's JSON-RPC error to `eth_sendRawTransaction` says about the transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BroadcastErrorAnswer {
    /// The node already has the transaction.
    AlreadyHasTx,
    /// The error says nothing about the transaction: the node did not answer whether it takes it.
    NoAnswerAboutTx,
    /// The node refused the transaction.
    Refusal,
}

/// What the JSON-RPC error with the code `code` and the message `message`, which a node answered to
/// `eth_sendRawTransaction`, says about the transaction. The checks, in this order:
///
/// 1. the node already has the transaction ([`node_already_has_tx`]);
/// 2. the error says nothing about the transaction: its code is one of [`NO_ANSWER_ABOUT_TX_CODES`], or its
///    message contains one of [`NO_ANSWER_ABOUT_TX_PHRASES`], whatever its letter case;
/// 3. every other error is a refusal of the transaction.
pub(crate) fn broadcast_error_answer(code: i64, message: &str) -> BroadcastErrorAnswer {
    if node_already_has_tx(message) {
        return BroadcastErrorAnswer::AlreadyHasTx;
    }
    let message = message.to_lowercase();
    let no_answer = NO_ANSWER_ABOUT_TX_CODES.contains(&code)
        || NO_ANSWER_ABOUT_TX_PHRASES.iter().any(|phrase| message.contains(phrase));
    if no_answer {
        BroadcastErrorAnswer::NoAnswerAboutTx
    } else {
        BroadcastErrorAnswer::Refusal
    }
}

/// The text of the log line of a node that failed the broadcast of the transaction `hash` with `failure` (CRD
/// ch.35 R35.1.12 step 2). `node_line(before, after)` builds the node's R35.1.16 line around the two texts, or
/// gives `None` when the node cannot be named. `another_took_it` says that the broadcast ended because another
/// node accepted the transaction or answered that it already has it.
pub(crate) fn broadcast_failure_log(
    hash: H256,
    failure: &NotedFailure,
    another_took_it: bool,
    node_line: impl Fn(&str, &str) -> Option<String>,
) -> String {
    let before = format!("Broadcast of transaction {hash:#x} failed ({failure}) on node ");
    let after = if another_took_it {
        "; another node took the transaction"
    } else {
        ""
    };
    node_line(&before, after).unwrap_or_else(|| format!("Broadcast of transaction {hash:#x} failed ({failure}){after}"))
}

/// How the asked nodes answered a broadcast that none of them accepted, from the failure of each. A node whose
/// JSON-RPC error says nothing about the transaction ([`BroadcastErrorAnswer::NoAnswerAboutTx`]) counts as a node
/// that did not answer, as a node whose failure is not a JSON-RPC error does. So does a refusal that came with a
/// failure status: a gateway can send an error of its own in this form (CRD ch.35, status note of 2026-12-16 after
/// T35.47, item (b)).
pub(crate) fn failed_broadcast_kind<'a>(
    failures: impl Iterator<Item = &'a NotedFailure>,
) -> crate::FailedBroadcastKind {
    use crate::FailedBroadcastKind;

    let (mut asked, mut refused, mut already_has_it) = (0usize, 0usize, false);
    for failure in failures {
        asked += 1;
        if let NotedFailure::JsonRpc {
            code,
            message,
            http_status,
        } = failure
        {
            match broadcast_error_answer(*code, message) {
                BroadcastErrorAnswer::AlreadyHasTx => already_has_it = true,
                BroadcastErrorAnswer::Refusal if http_status.is_none() => refused += 1,
                BroadcastErrorAnswer::Refusal | BroadcastErrorAnswer::NoAnswerAboutTx => {},
            }
        }
    }
    if already_has_it {
        FailedBroadcastKind::NodeAlreadyHasIt
    } else if asked > 0 && refused == asked {
        FailedBroadcastKind::EveryNodeRefused
    } else {
        // A node gave no answer about the transaction, or no node was asked.
        FailedBroadcastKind::NotEveryNodeAnswered
    }
}

/// A broadcast of a signed transaction that no asked node accepted (CRD ch.35 R35.1.12 step 2).
#[derive(Debug)]
pub(crate) struct FailedBroadcast {
    /// The text of the failure that ended last, as the node's provider gave it.
    pub(crate) text: String,
    /// How the asked nodes answered.
    pub(crate) kind: crate::FailedBroadcastKind,
}

/// What ended a broadcast before every node had answered.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TakenBy {
    /// A node accepted the transaction.
    Acceptance,
    /// A node answered that it already has the transaction.
    AlreadyHeld,
}

/// What one broadcast of a signed transaction saw before it ended.
struct BroadcastRound {
    /// `None` when every node failed.
    taken: Option<TakenBy>,
    /// Every failure that ended before the broadcast did, in the order they ended: the index of the node, the text
    /// of its provider's error, and the failure.
    failures: Vec<(usize, String, NotedFailure)>,
}

/// Sends `raw` to one node through its own single-node provider `provider`. The failure is the text of the
/// provider's error and the node's failure as the transport noted it.
async fn send_raw_to_node(
    provider: super::alloy_compat::KdfProvider,
    raw: Vec<u8>,
) -> Result<(), (String, NotedFailure)> {
    use crate::eth::alloy_compat::provider::provider_with_failures_noted;

    // The line of a failure is written by the broadcast, with the transaction hash, so the transport notes the
    // failure instead of warning about it.
    let noting = provider_with_failures_noted(&provider);
    let sender = noting.as_ref().map_or(&provider, |(noting, _)| noting);
    // The returned `PendingTransactionBuilder` is discarded: broadcast acceptance is all that is confirmed here;
    // inclusion is awaited by the nonce-increase wait of the caller.
    let Err(e) = sender.send_raw_transaction(&raw).await.map(|_pending| ()) else {
        return Ok(());
    };
    let noted = noting
        .as_ref()
        .and_then(|(_, notes)| notes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop());
    let failure = noted.unwrap_or_else(|| match &e {
        alloy::transports::TransportError::ErrorResp(payload) => NotedFailure::JsonRpc {
            code: payload.code,
            message: payload.message.to_string(),
            http_status: None,
        },
        other => NotedFailure::Other(other.to_string()),
    });
    Err((e.to_string(), failure))
}

/// Sends `raw` to every node of `nodes` concurrently, each through its own single-node provider, so the request
/// has its own per-request bound and neither the cutoff nor the rotation of the failover path applies. The round
/// ends with the first acceptance, or, when `already_held_ends`, with the first answer that the node already has
/// the transaction; a failure that would end later is not waited for. Without such an answer it ends when every
/// node has failed. The ended hold of a node does not delay it (CRD ch.35, status note of 2026-12-16 after T35.47, item
/// (g)).
async fn broadcast_round(nodes: &[Web3Instance], raw: &[u8], already_held_ends: bool) -> BroadcastRound {
    use crate::eth::alloy_compat::assert_send_future;
    use futures::stream::{FuturesUnordered, StreamExt};

    let mut sends: FuturesUnordered<_> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let (provider, raw) = (node.without_check_first().web3, raw.to_vec());
            assert_send_future(async move { (index, send_raw_to_node(provider, raw).await) })
        })
        .collect();
    let mut round = BroadcastRound {
        taken: None,
        failures: Vec::new(),
    };
    while let Some((index, answer)) = sends.next().await {
        match answer {
            Ok(()) => {
                round.taken = Some(TakenBy::Acceptance);
                break;
            },
            Err((_, NotedFailure::JsonRpc { ref message, .. }))
                if already_held_ends && node_already_has_tx(message) =>
            {
                round.taken = Some(TakenBy::AlreadyHeld);
                break;
            },
            Err((text, failure)) => round.failures.push((index, text, failure)),
        }
    }
    round
}

/// Writes the line of every failure `round` saw (CRD ch.35 R35.1.12 step 2, R35.1.16): at WARN, or at DEBUG when
/// `quiet`. When another node took the transaction, the line of a node that answered that it already has the
/// transaction ([`node_already_has_tx`]) is written at DEBUG: that node has the transaction from a sibling.
fn log_broadcast_failures(nodes: &[Web3Instance], raw: &[u8], round: &BroadcastRound, quiet: bool) {
    let hash = H256::from_slice(Keccak256::digest(raw).as_slice());
    for (index, _, failure) in &round.failures {
        let text = broadcast_failure_log(hash, failure, round.taken.is_some(), |before, after| {
            crate::eth::alloy_compat::provider::direct_node_line(&nodes[*index].web3, before, after)
        });
        let has_it_from_a_sibling = round.taken.is_some()
            && matches!(failure, NotedFailure::JsonRpc { message, .. } if node_already_has_tx(message));
        if quiet || has_it_from_a_sibling {
            common::log::debug!("{text}");
        } else {
            common::log::warn!("{text}");
        }
    }
}

/// Broadcasts the signed transaction `raw` to `nodes` (CRD ch.35 R35.1.12 step 2), concurrently. Each node is
/// asked through its own single-node provider, so the request has its own per-request bound and neither the
/// cutoff nor the rotation of the failover path applies. The broadcast succeeds as soon as one node accepts and
/// fails only when all of them fail, with the last failure's text and the kind of the nodes' answers. A node that
/// answers "already known" or "nonce too low" because a sibling took the transaction first does not fail the
/// broadcast.
///
/// Every failure the broadcast saw before it ended is logged, one line per node, with the transaction hash
/// ([`broadcast_failure_log`]): at WARN, except that the line of a node that answered that it already has the
/// transaction is written at DEBUG when another node took the transaction.
pub(crate) async fn broadcast_signed_tx(nodes: &[Web3Instance], raw: &[u8]) -> Result<(), FailedBroadcast> {
    let nodes = if BROADCAST_TO_EVERY_HIGHEST_NONCE_NODE {
        nodes
    } else {
        &nodes[..nodes.len().min(1)]
    };
    let mut round = broadcast_round(nodes, raw, false).await;
    log_broadcast_failures(nodes, raw, &round, false);
    if round.taken.is_some() {
        return Ok(());
    }
    let kind = failed_broadcast_kind(round.failures.iter().map(|(_, _, failure)| failure));
    let text = match round.failures.pop() {
        Some((_, text, _)) => text,
        None => ERRL!("No node to broadcast the transaction to"),
    };
    Err(FailedBroadcast { text, kind })
}

/// Broadcasts the signed transaction `raw` once more, to every node of `nodes`, as [`broadcast_signed_tx`] sends
/// it: concurrently, each node through its own single-node provider. The answer is
/// [`crate::PaymentRebroadcast::Held`] as soon as one node accepts the transaction or answers that it already has
/// it ([`node_already_has_tx`]), [`crate::PaymentRebroadcast::Refused`] when every node answered a JSON-RPC error
/// that refuses the transaction ([`BroadcastErrorAnswer::Refusal`]), and [`crate::PaymentRebroadcast::Open`]
/// otherwise. The per-node lines are written at DEBUG.
pub(crate) async fn rebroadcast_signed_tx(nodes: &[Web3Instance], raw: &[u8]) -> crate::PaymentRebroadcast {
    use crate::{FailedBroadcastKind, PaymentRebroadcast};

    let round = broadcast_round(nodes, raw, true).await;
    log_broadcast_failures(nodes, raw, &round, true);
    if round.taken.is_some() {
        return PaymentRebroadcast::Held;
    }
    match failed_broadcast_kind(round.failures.iter().map(|(_, _, failure)| failure)) {
        FailedBroadcastKind::EveryNodeRefused => PaymentRebroadcast::Refused,
        FailedBroadcastKind::NotEveryNodeAnswered | FailedBroadcastKind::NodeAlreadyHasIt => PaymentRebroadcast::Open,
    }
}

impl EthCoin {
    /// Broadcasts `kept`, a transaction of `kind` whose send ended with an error, once more to the nodes of the coin
    /// ([`rebroadcast_signed_tx`]): the same signed bytes, nothing is signed. When a node holds the transaction, its
    /// nonce and its hash are recorded as those of an accepted broadcast, as
    /// [`sign_and_send_transaction_priced_impl`] records them (CRD ch.35 R35.1.12A item 1; status note of 2026-12-14
    /// after T35.41, item 5).
    ///
    /// The nonce is looked at first ([`EthCoin::guard_second_broadcast`]), under the lock that orders the sends of
    /// the address, which is held until the nonce is recorded. Nothing is broadcast when another transaction of the
    /// address has the nonce ([`crate::PaymentRebroadcast::NonceTaken`]), and when the look does not allow a
    /// broadcast, the lock is not free in time or the node is stopping ([`crate::PaymentRebroadcast::NotMade`]).
    pub(crate) async fn rebroadcast_kept_payment(
        &self,
        kept: &SignedEthTx,
        kind: crate::KeptTransactionKind,
    ) -> crate::PaymentRebroadcast {
        use super::eth_second_broadcast::GuardAnswer;
        use crate::PaymentRebroadcast;

        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return PaymentRebroadcast::NotMade;
        };
        let Ok(coins_ctx) = CoinsContext::from_ctx(&ctx) else {
            return PaymentRebroadcast::NotMade;
        };
        let Some(_nonce_lock) = self.lock_for_second_broadcast(&ctx, &coins_ctx).await else {
            return PaymentRebroadcast::NotMade;
        };
        let nodes = match self.guard_second_broadcast(&coins_ctx, kept, kind).await {
            GuardAnswer::Broadcast(nodes) => nodes,
            GuardAnswer::NonceTaken => return PaymentRebroadcast::NonceTaken,
            GuardAnswer::NotMade => return PaymentRebroadcast::NotMade,
        };
        let raw = rlp::encode(kept).to_vec();
        let answer = rebroadcast_signed_tx(&nodes, &raw).await;
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: dropped after the attempt, whatever its outcome.
        self.drop_cached_reads();
        if answer == PaymentRebroadcast::Held && self.guards_stale_nonce() {
            let (chain, addr) = (self.nonce_chain(), self.my_address);
            coins_ctx
                .evm_accepted_nonces
                .record(&chain, addr, kept.nonce, kept.tx_hash());
        }
        answer
    }

    /// The second broadcast of the recorded bytes `tx_hex` of a legacy claim or refund (CRD ch.51 §51.6J, status
    /// note of 2026-12-14, item 4; R117 item 4). The bytes are read as a signed transaction of this coin's own
    /// address and go to every node of the coin as [`EthCoin::rebroadcast_kept_payment`] sends them: nothing is
    /// signed.
    ///
    /// - A node takes the transaction, or answers that it already has it: [`RecordedRebroadcast::Accepted`]. Its
    ///   nonce is recorded as the nonce of an accepted broadcast (CRD ch.35 R35.1.12A item 1).
    /// - Every node refuses it: the state of the transaction is read ([`EthCoin::kept_transaction_read`], CRD
    ///   ch.51 §51.6M R141). Held is [`RecordedRebroadcast::Refused`] with `known_to_server: true`; mined and
    ///   failed, gone, and not taken (no node returns it and its nonce is unused) are
    ///   [`RecordedRebroadcast::Refused`] with `known_to_server: false`; a read that cannot decide is
    ///   [`RecordedRebroadcast::Unknown`].
    /// - Another transaction of the address has its nonce, so it was not broadcast: the state is read and answered in
    ///   the same way, with texts that say so, except that a read that cannot decide is
    ///   [`RecordedRebroadcast::NotMade`]. The recovery then signs a new claim or refund, unless the read finds the
    ///   recorded one or cannot decide.
    /// - The broadcast was not made for another reason: [`RecordedRebroadcast::NotMade`], with a text of its own.
    /// - Any other end of the broadcast: [`RecordedRebroadcast::Unknown`].
    ///
    /// The look for a kept transaction that a node holds is started for the recorded transaction, once per
    /// transaction, as the second broadcast and the read of a kept transaction start it (CRD ch.51 §51.6J, status
    /// note of 2026-12-14; CRD ch.35, status note of 2026-12-14 after R35.1.12):
    ///
    /// - when a node takes the transaction or answers that it already has it
    ///   ([`EthCoin::rebroadcast_kept_send_with_look`]);
    /// - when every node refuses it and the read shows that a node returns it and it is not mined
    ///   ([`EthCoin::start_look_for_kept_send`]).
    ///
    /// A read that shows it mined and succeeded starts no look, and neither does any other end. The answers above
    /// and the record of the nonce are the same with and without the look, and the call does not wait for it.
    ///
    /// Bytes that are not a signed transaction of this coin's own address answer [`RecordedRebroadcast::Unknown`]
    /// and send nothing; a coin of the TRON family answers [`RecordedRebroadcast::Unknown`] with one fixed text and
    /// never sends. Every text of an answer is one of the fixed texts of this function and carries no text of a node.
    pub(crate) async fn rebroadcast_recorded(&self, tx_hex: &[u8]) -> RecordedRebroadcast {
        use super::eth_swap_evidence::{KeptSend, KeptTransactionRead};
        use crate::swap_evidence::is_failed_send_nonce_unused;
        use crate::{FailedBroadcastKind, KeptTransactionKind, KeptTransactionState, PaymentRebroadcast};

        // The recovery asks covered coins only ([`SwapOps::legacy_htlc_spend_is_covered`]); this is a guard.
        if self.is_tron_family() {
            return RecordedRebroadcast::Unknown(RECORDED_TX_ON_TRON_FAMILY.to_owned());
        }
        let Ok(recorded) = signed_eth_tx_from_bytes(tx_hex).map(TransactionEnum::from) else {
            return RecordedRebroadcast::Unknown(RECORDED_TX_NOT_OWN.to_owned());
        };
        let Some(recorded) = self.own_kept_transaction(&recorded) else {
            return RecordedRebroadcast::Unknown(RECORDED_TX_NOT_OWN.to_owned());
        };
        // A broadcast that answers that a node holds the transaction starts the look for it.
        let kind = KeptTransactionKind::ClaimOrRefund;
        // The text of a refusal, and the answer when the read below does not decide.
        let (text, state_not_read) = match self.rebroadcast_kept_send_with_look(recorded, kind).await {
            PaymentRebroadcast::Held => return RecordedRebroadcast::Accepted,
            PaymentRebroadcast::Open => {
                return RecordedRebroadcast::Unknown(FailedBroadcastKind::NotEveryNodeAnswered.phrase().to_owned())
            },
            PaymentRebroadcast::NotMade => return RecordedRebroadcast::NotMade(RECORDED_TX_NOT_BROADCAST.to_owned()),
            PaymentRebroadcast::Refused => (
                FailedBroadcastKind::EveryNodeRefused.phrase(),
                RecordedRebroadcast::Unknown(RECORDED_TX_STATE_NOT_READ.to_owned()),
            ),
            PaymentRebroadcast::NonceTaken => (
                RECORDED_TX_NONCE_TAKEN,
                RecordedRebroadcast::NotMade(RECORDED_TX_NONCE_TAKEN_STATE_NOT_READ.to_owned()),
            ),
        };
        let read = self.kept_transaction_read(KeptSend::of(recorded)).await;
        // Only a transaction that a node returns and that is not mined starts the look.
        if matches!(read, Ok(KeptTransactionRead::HeldNotMined)) {
            self.start_look_for_kept_send(recorded);
        }
        let refused = |known_to_server: bool| RecordedRebroadcast::Refused {
            text: text.to_owned(),
            known_to_server,
        };
        match read.map(KeptTransactionRead::state) {
            Ok(KeptTransactionState::Held) => refused(true),
            Ok(KeptTransactionState::MinedFailed | KeptTransactionState::Gone) => refused(false),
            Err(e) if is_failed_send_nonce_unused(&e) => refused(false),
            Err(_) => state_not_read,
        }
    }
}

/// The text of the answer of [`EthCoin::rebroadcast_recorded`] for bytes that are not a signed transaction of the
/// coin's own address.
pub(crate) const RECORDED_TX_NOT_OWN: &str =
    "the recorded bytes are not a transaction that the address of the coin signed";

/// The text of the answer of [`EthCoin::rebroadcast_recorded`] of a coin of the TRON family: a TRON transaction
/// expires, so the coin does not broadcast a recorded one, and nothing was sent.
pub(crate) const RECORDED_TX_ON_TRON_FAMILY: &str =
    "a coin of the TRON family does not broadcast a recorded transaction; nothing was sent";

/// The text of the answer of [`EthCoin::rebroadcast_recorded`] when every node refused the transaction and the read
/// of its state could not decide.
pub(crate) const RECORDED_TX_STATE_NOT_READ: &str =
    "every asked node refused the transaction, and the state of the transaction could not be read";

/// The text of the answer of [`EthCoin::rebroadcast_recorded`] when another transaction has the nonce of the recorded
/// one and the read of the state of the recorded one could decide.
pub(crate) const RECORDED_TX_NONCE_TAKEN: &str =
    "another transaction of the address has the nonce of the recorded transaction, which was not sent again";

/// The text of the answer of [`EthCoin::rebroadcast_recorded`] when another transaction has the nonce of the recorded
/// one and the read of the state of the recorded one could not decide.
pub(crate) const RECORDED_TX_NONCE_TAKEN_STATE_NOT_READ: &str =
    "another transaction of the address has the nonce of the recorded transaction, which was not sent again, and the \
     state of the recorded transaction could not be read";

/// The text of the answer of [`EthCoin::rebroadcast_recorded`] when the second broadcast was not made because it is
/// not known whether the nonce of the recorded transaction is free.
pub(crate) const RECORDED_TX_NOT_BROADCAST: &str =
    "the recorded transaction was not sent again, because it is not known whether its nonce is free";

/// Proportional increase: `num + (num / 100) * percent`, integer division applied first.
///
/// No absolute floor or cap on the increment (CRD ch.57 R57.3.1/R57.3.2); a `num` below 100 is
/// returned unchanged.
pub fn increase_by_percent(num: U256, percent: u64) -> U256 { num + (num / U256::from(100)) * U256::from(percent) }

pub fn increase_gas_price_by_stage(gas_price: U256, level: &FeeApproxStage) -> U256 {
    match level {
        FeeApproxStage::WithoutApprox => gas_price,
        FeeApproxStage::StartSwap => increase_by_percent(gas_price, GAS_PRICE_APPROXIMATION_PERCENT_ON_START_SWAP),
        FeeApproxStage::OrderIssue => increase_by_percent(gas_price, GAS_PRICE_APPROXIMATION_PERCENT_ON_ORDER_ISSUE),
        FeeApproxStage::TradePreimage => {
            increase_by_percent(gas_price, GAS_PRICE_APPROXIMATION_PERCENT_ON_TRADE_PREIMAGE)
        },
    }
}

// ─── V2 helper functions ────────────────────────────────────────────────────

/// Decodes the input data of a contract function call.
pub(crate) fn decode_contract_call(func: &Function, data: &[u8]) -> Result<Vec<Token>, AbiError> {
    // The first 4 bytes are the function selector
    if data.len() < 4 {
        return Err(AbiError::InvalidData);
    }
    func.decode_input(&data[4..])
}

/// Extracts a single token from decoded contract call data by index,
/// validating the function ABI parameter name at that position.
pub(crate) fn get_function_input_data(decoded: &[Token], func: &Function, index: usize) -> Result<Token, String> {
    decoded
        .get(index)
        .cloned()
        .ok_or_else(|| format!("Missing token at index {index} for function {}", func.name()))
}

/// Converts a `BigDecimal` amount to `U256` wei using the given decimals.
pub(crate) fn u256_from_big_decimal(amount: &BigDecimal, decimals: u8) -> NumConversResult<U256> {
    wei_from_big_decimal(amount, decimals)
}

// ─── ParseCoinAssocTypes for EthCoin ────────────────────────────────────────
