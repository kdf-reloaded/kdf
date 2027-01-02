use super::ethermint_account::EthermintAccount;
use super::htlc::{ClaimHtlcMsg, CreateHtlcMsg, HtlcType, QueryHtlcRequestProto, QueryHtlcResponse, TendermintHtlc};
use super::rpc::*;
use super::tendermint_market_ops::broadcast_error_is_already_known;
use super::tendermint_types::*;
use super::IRIS_PREFIX;
use crate::eth::SwapGasFeePolicy;
use crate::node_url::{host_only, scrub_urls_in_text};
use crate::utxo::sat_from_big_decimal;
use crate::utxo::utxo_common::{big_decimal_from_sat, big_decimal_from_sat_unsigned};
use crate::{CoinBalance, CosmosGasPriceOption, HistorySyncState, MarketCoinOps, TransactionDetails, TransactionEnum,
            TransactionErr, UnsignedSignDoc, UnsignedTransaction, WithdrawFee};
use async_trait::async_trait;
use bigdecimal::BigDecimal;
use common::executor::Timer;
use common::log::{debug, warn};
use common::now_ms;
use cosmrs::crypto::secp256k1::SigningKey;
use cosmrs::proto::cosmos::auth::v1beta1::{BaseAccount, QueryAccountRequest, QueryAccountResponse};
use cosmrs::proto::cosmos::bank::v1beta1::{MsgSend as MsgSendProto, QueryBalanceRequest, QueryBalanceResponse};
use cosmrs::proto::cosmos::base::tendermint::v1beta1::{GetLatestBlockRequest, GetLatestBlockResponse};
use cosmrs::proto::cosmos::tx::v1beta1::{GetTxRequest, GetTxResponse, SimulateRequest, SimulateResponse, Tx, TxRaw};
use cosmrs::proto::prost::Message;
use cosmrs::tx::{self, Fee, Raw, SignDoc, SignerInfo};
use cosmrs::{AccountId, Any, Coin, Denom};
use crypto::Secp256k1Secret;
use futures::compat::Future01CompatExt;
use futures::FutureExt;
use kdf_crypto::sha256;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::Duration;

/// The length of the secret of an HTLC, in bytes (CRD ch.18 R18.11.14).
const RECORD_SECRET_LEN: usize = 32;
/// The blocks past the expiry height recorded by the module during which the wait for the chain's refund of an own
/// payment goes on (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2).
const CHAIN_REFUND_GRACE_BLOCKS: u64 = 10;
/// The shortest interval at which the chain is polled while an own payment's refund or a sent transaction's inclusion
/// is awaited (the same note, item 2).
const CHAIN_REFUND_MIN_POLL_SECS: f64 = 5.;

/// The Cosmos SDK's root codespace: the codespace of the not-found answer of a query for an id the HTLC module does not
/// hold (CRD ch.18, status note of 2027-01-01 after D18.11.11, item 1).
const SDK_CODESPACE: &str = "sdk";
/// The SDK's key-not-found code, the code of that not-found answer (the same note).
const SDK_KEY_NOT_FOUND_CODE: u32 = 22;

/// Results per page and the page cap of the claim search (CRD ch.18 R18.11.16).
const CLAIM_SEARCH_PER_PAGE: u8 = 100;
const CLAIM_SEARCH_MAX_PAGES: u32 = 10;

// ————————————————————————————————————————————————————————————————
// TendermintCommons trait
// ————————————————————————————————————————————————————————————————

#[async_trait]
pub trait TendermintCommons {
    fn platform_denom(&self) -> &Denom;
    fn set_history_sync_state(&self, new_state: HistorySyncState);
    async fn rpc_client(&self) -> MmResult<HttpClient, TendermintCoinRpcError>;
}

#[async_trait]
impl TendermintCommons for TendermintCoin {
    fn platform_denom(&self) -> &Denom { &self.protocol_info.denom }

    fn set_history_sync_state(&self, new_state: HistorySyncState) {
        *self.history_sync_state.lock().unwrap() = new_state;
    }

    async fn rpc_client(&self) -> MmResult<HttpClient, TendermintCoinRpcError> {
        let mut client_impl = self.client.0.lock().await;
        let mut errors = Vec::new();
        for (i, client) in client_impl.rpc_clients.clone().into_iter().enumerate() {
            match client.perform(HealthRequest).await {
                Ok(_) => {
                    client_impl.rpc_clients.rotate_left(i);
                    return Ok(client);
                },
                Err(health_error) => {
                    // A node is named by its host-only form in every text (CRD ch.36 R36.5A.1).
                    let node = host_only(&client.uri().to_string());
                    let health_error = scrub_urls_in_text(&health_error.to_string());
                    debug!(
                        "Healthcheck failed on Tendermint RPC node {} ({}): {}",
                        i, node, health_error
                    );
                    match client.abci_info().await {
                        Ok(_) => {
                            debug!("Tendermint RPC node {} ({}) accepted by abci_info fallback", i, node);
                            client_impl.rpc_clients.rotate_left(i);
                            return Ok(client);
                        },
                        Err(abci_error) => {
                            errors.push(format!(
                                "node {} ({}): health={}, abci_info={}",
                                i,
                                node,
                                health_error,
                                scrub_urls_in_text(&abci_error.to_string())
                            ));
                        },
                    }
                },
            }
        }
        let details = if errors.is_empty() {
            String::new()
        } else {
            format!(" Details: {}", errors.join("; "))
        };
        MmError::err(TendermintCoinRpcError::RpcClientError(format!(
            "All RPC nodes are unavailable.{details}"
        )))
    }
}

// ————————————————————————————————————————————————————————————————
// Inherent helper methods
// ————————————————————————————————————————————————————————————————

impl TendermintCoin {
    pub fn decimals(&self) -> u8 { self.protocol_info.decimals }

    pub(super) fn publish_tx_history_record(&self, ticker: &str, tx_details: &TransactionDetails) {
        if let Some(ctx) = MmArc::from_weak(&self.ctx) {
            crate::tx_history_streaming::publish_tx_history_records(&ctx, ticker, [tx_details.clone()]);
        }
    }

    pub fn supports_htlc(&self) -> bool {
        matches!(
            self.protocol_info.account_prefix.as_str(),
            super::NUCLEUS_PREFIX | super::IRIS_PREFIX
        )
    }

    #[inline(always)]
    pub(super) fn gas_price(&self) -> f64 { self.protocol_info.gas_price.unwrap_or(DEFAULT_GAS_PRICE) }

    pub(super) fn estimate_blocks_from_duration(&self, duration: u64) -> i64 {
        // Activation refuses `avg_blocktime` 0 (CRD ch.18 R18.11.1); the `max` keeps the division safe regardless.
        let estimated = (duration / (self.avg_blocktime as u64).max(1)) as i64;
        estimated.clamp(MIN_TIME_LOCK, MAX_TIME_LOCK)
    }

    /// The gas price a named level selects (CRD ch.18 R18.6B.1 item 2): `Low`, `Average` and `High` are positions 0,
    /// 1 and 2 of the coin's `priority_gas_prices` (CRD ch.36 R36.3.5), the configured figure used as written.
    /// `Default`, and any level when the coin has no array, select the default gas price. A named level that cannot
    /// be honored is never an error.
    fn gas_price_for_option(&self, option: CosmosGasPriceOption) -> f64 {
        let position = match option {
            CosmosGasPriceOption::Low => 0,
            CosmosGasPriceOption::Average => 1,
            CosmosGasPriceOption::High => 2,
            CosmosGasPriceOption::Default => return self.gas_price(),
        };
        match self.protocol_info.priority_gas_prices {
            Some(prices) => prices[position],
            None => self.gas_price(),
        }
    }

    /// The level the coin's swap fee policy maps to (CRD ch.35 R35.6.8): `Low` to low, `Medium` to average, `High`
    /// to high, `Legacy` to the default price.
    fn gas_price_option_for_policy(policy: SwapGasFeePolicy) -> CosmosGasPriceOption {
        match policy {
            SwapGasFeePolicy::Legacy => CosmosGasPriceOption::Default,
            SwapGasFeePolicy::Low => CosmosGasPriceOption::Low,
            SwapGasFeePolicy::Medium => CosmosGasPriceOption::Average,
            SwapGasFeePolicy::High => CosmosGasPriceOption::High,
        }
    }

    /// The swap-evidence policy fixed at activation (CRD ch.51 R100).
    pub fn stored_swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        self.swap_evidence.lock().unwrap().clone()
    }

    /// Stores the swap-evidence policy computed at activation (CRD ch.51 R100).
    pub fn set_swap_evidence_policy(&self, policy: crate::SwapEvidencePolicy) {
        *self.swap_evidence.lock().unwrap() = policy;
    }

    /// Reads the per-coin swap fee policy (CRD ch.35 R35.6.8); `Legacy` until set.
    pub fn swap_gas_fee_policy(&self) -> SwapGasFeePolicy { *self.swap_gas_fee_policy.lock().unwrap() }

    /// Sets the per-coin swap fee policy (CRD ch.35 R35.6.8, R35.6.9 item 2). Any value is accepted and stored. A
    /// coin without `priority_gas_prices` cannot honor a level other than the default, so every value, `Legacy`
    /// included, is stored with one warning and the coin keeps pricing at the default gas price.
    pub fn set_swap_gas_fee_policy(&self, policy: SwapGasFeePolicy) {
        if self.protocol_info.priority_gas_prices.is_none() {
            warn!(
                "{}: the swap fee policy {:?} is stored; this coin has no `priority_gas_prices`, so swap transactions \
                 are priced at the default gas price",
                self.ticker, policy
            );
        }
        *self.swap_gas_fee_policy.lock().unwrap() = policy;
    }

    /// The gas price and the gas limit a fee computation uses (CRD ch.18 R18.6B.1 -- R18.6B.4).
    ///
    /// The price, in order: the explicit price of a `CosmosGas` descriptor; the level a `CosmosGasPriority` descriptor
    /// names; for a swap transaction or a trade-fee simulation the level of the coin's swap fee policy; otherwise the
    /// default gas price. A descriptor of any other family on a Cosmos request is ignored without error (CRD ch.49
    /// R49.30): the default price and the operation's default gas limit apply. The gas limit is the descriptor's
    /// `gas_limit` when it has one, else the operation's default (CRD ch.18 R18.6B.3), and is independent of the price.
    ///
    /// A token passes its platform coin as `self`, so it uses that coin's array, policy and default (CRD ch.36
    /// R36.3.6).
    pub(super) fn selected_gas_price_and_limit(&self, intent: &FeeIntent) -> (f64, u64) {
        match intent {
            FeeIntent::Swap => {
                let option = Self::gas_price_option_for_policy(self.swap_gas_fee_policy());
                (self.gas_price_for_option(option), GAS_LIMIT_DEFAULT)
            },
            FeeIntent::Request { fee, default_gas_limit } => match fee {
                Some(WithdrawFee::CosmosGas { gas_limit, gas_price }) => (*gas_price, *gas_limit),
                Some(WithdrawFee::CosmosGasPriority {
                    gas_limit,
                    gas_price_option,
                }) => (self.gas_price_for_option(*gas_price_option), *gas_limit),
                _ => (self.gas_price(), *default_gas_limit),
            },
        }
    }

    pub(crate) fn is_tx_amount_enough(&self, decimals: u8, amount: &BigDecimal) -> bool {
        let min_tx_amount = big_decimal_from_sat(MIN_TX_SATOSHIS, decimals);
        amount >= &min_tx_amount
    }

    // ————————————————————————————————————————————————————————————
    // Account / balance queries
    // ————————————————————————————————————————————————————————————

    pub(super) async fn account_info(&self, account_id: &AccountId) -> MmResult<BaseAccount, TendermintCoinRpcError> {
        let request = QueryAccountRequest {
            address: account_id.to_string(),
        };
        let request = AbciRequest::new(
            Some(ABCI_QUERY_ACCOUNT_PATH.to_string()),
            request.encode_to_vec(),
            ABCI_REQUEST_HEIGHT,
            ABCI_REQUEST_PROVE,
        );

        let response = self.rpc_client().await?.perform(request).await?;
        let account_response = QueryAccountResponse::decode(response.response.value.as_slice())?;
        let account = account_response
            .account
            .or_mm_err(|| TendermintCoinRpcError::InvalidResponse("Account is None".into()))?;

        let account_prefix = self.protocol_info.account_prefix.clone();
        let base_account = match BaseAccount::decode(account.value.as_slice()) {
            Ok(account) => account,
            Err(err) if account_prefix.as_str() == IRIS_PREFIX => {
                let ethermint_account = EthermintAccount::decode(account.value.as_slice())?;
                ethermint_account
                    .base_account
                    .or_mm_err(|| TendermintCoinRpcError::Prost(err.to_string()))?
            },
            Err(err) => {
                return MmError::err(TendermintCoinRpcError::Prost(err.to_string()));
            },
        };

        Ok(base_account)
    }

    pub(super) async fn account_balance_for_denom(
        &self,
        account_id: &AccountId,
        denom: String,
    ) -> MmResult<u64, TendermintCoinRpcError> {
        let request = QueryBalanceRequest {
            address: account_id.to_string(),
            denom,
        };
        let request = AbciRequest::new(
            Some(ABCI_QUERY_BALANCE_PATH.to_string()),
            request.encode_to_vec(),
            ABCI_REQUEST_HEIGHT,
            ABCI_REQUEST_PROVE,
        );

        let response = self.rpc_client().await?.perform(request).await?;
        let response = QueryBalanceResponse::decode(response.response.value.as_slice())?;
        response
            .balance
            .or_mm_err(|| TendermintCoinRpcError::InvalidResponse("balance is None".into()))?
            .amount
            .parse()
            .map_to_mm(|e| TendermintCoinRpcError::InvalidResponse(format!("balance is not u64, err {e}")))
    }

    // ————————————————————————————————————————————————————————————
    // Activation helpers (token registration & balance enumeration)
    // ————————————————————————————————————————————————————————————

    /// Register a freshly activated token so the platform coin's activation
    /// result and token-balance enumeration include it.
    pub fn add_activated_token_info(&self, ticker: String, decimals: u8, denom: Denom) {
        self.tokens_info.lock().insert(ticker.clone(), ActivatedTokenInfo {
            decimals,
            ticker,
            denom,
        });
    }

    /// Forgets the token recorded by [`Self::add_activated_token_info`]; a ticker that is not recorded is ignored.
    pub fn remove_activated_token_info(&self, ticker: &str) { self.tokens_info.lock().remove(ticker); }

    /// Whether activation should report balances in its result (the
    /// `get_balances` activation flag captured at coin creation).
    pub fn activation_get_balances(&self) -> bool { self.get_balances }

    /// The set of currently activated token tickers.
    pub fn activated_token_tickers(&self) -> HashSet<String> { self.tokens_info.lock().keys().cloned().collect() }

    /// Query the balance of every activated token, keyed by token ticker.
    pub async fn get_activated_tokens_balances(
        &self,
    ) -> MmResult<HashMap<String, CoinBalance>, TendermintCoinRpcError> {
        let tokens: Vec<(String, u8, Denom)> = self
            .tokens_info
            .lock()
            .values()
            .map(|info| (info.ticker.clone(), info.decimals, info.denom.clone()))
            .collect();

        let mut balances = HashMap::new();
        for (ticker, decimals, denom) in tokens {
            let amount = self
                .account_balance_for_denom(&self.account_id, denom.to_string())
                .await?;
            balances.insert(ticker, CoinBalance {
                spendable: big_decimal_from_sat_unsigned(amount, decimals),
                unspendable: BigDecimal::default(),
            });
        }
        Ok(balances)
    }

    // ————————————————————————————————————————————————————————————
    // Transaction queries
    // ————————————————————————————————————————————————————————————

    pub(super) async fn request_tx(&self, hash: String) -> MmResult<Tx, TendermintCoinRpcError> {
        Ok(self.request_tx_with_code(hash).await?.0)
    }

    /// The node's copy of the transaction `hash` and the result code of its execution, which the same answer carries
    /// (`None` when the answer holds no result).
    pub(super) async fn request_tx_with_code(
        &self,
        hash: String,
    ) -> MmResult<(Tx, Option<u32>), TendermintCoinRpcError> {
        let request = GetTxRequest { hash: hash.clone() };
        let response = self
            .rpc_client()
            .await?
            .abci_query(
                Some(ABCI_GET_TX_PATH.to_string()),
                request.encode_to_vec(),
                ABCI_REQUEST_HEIGHT,
                ABCI_REQUEST_PROVE,
            )
            .await?;

        let response = GetTxResponse::decode(response.value.as_slice())?;
        let code = response.tx_response.as_ref().map(|tx_response| tx_response.code);
        let tx = response
            .tx
            .or_mm_err(|| TendermintCoinRpcError::InvalidResponse(format!("Tx {} does not exist", hash)))?;
        Ok((tx, code))
    }

    pub(super) async fn get_tx_status_code_or_none(
        &self,
        hash: String,
    ) -> MmResult<Option<cosmrs::tendermint::abci::Code>, TendermintCoinRpcError> {
        let request = GetTxRequest { hash };
        let response = self
            .rpc_client()
            .await?
            .abci_query(
                Some(ABCI_GET_TX_PATH.to_string()),
                request.encode_to_vec(),
                ABCI_REQUEST_HEIGHT,
                ABCI_REQUEST_PROVE,
            )
            .await?;

        let tx = GetTxResponse::decode(response.value.as_slice())?;

        if let Some(tx_response) = tx.tx_response {
            match tx_response.code {
                TX_SUCCESS_CODE => Ok(Some(cosmrs::tendermint::abci::Code::Ok)),
                err_code => Ok(Some(cosmrs::tendermint::abci::Code::Err(
                    NonZeroU32::new(err_code).unwrap(),
                ))),
            }
        } else {
            Ok(None)
        }
    }

    // ————————————————————————————————————————————————————————————
    // Transaction construction & signing
    // ————————————————————————————————————————————————————————————

    pub(super) fn gen_simulated_tx(
        &self,
        account_info: &BaseAccount,
        priv_key: &Secp256k1Secret,
        tx_payload: Any,
        timeout_height: u64,
        memo: &str,
    ) -> cosmrs::Result<Vec<u8>> {
        let fee_amount = Coin {
            denom: self.protocol_info.denom.clone(),
            amount: 0_u64.into(),
        };
        let fee = Fee::from_amount_and_gas(fee_amount, GAS_LIMIT_DEFAULT);

        let signkey = SigningKey::from_slice(priv_key.as_slice())?;
        let tx_body = tx::Body::new(vec![tx_payload], memo, timeout_height as u32);
        let auth_info = SignerInfo::single_direct(Some(signkey.public_key()), account_info.sequence).auth_info(fee);
        let sign_doc = SignDoc::new(
            &tx_body,
            &auth_info,
            &self.protocol_info.chain_id,
            account_info.account_number,
        )?;
        sign_doc.sign(&signkey)?.to_bytes()
    }

    pub(super) fn any_to_signed_raw_tx(
        &self,
        priv_key: &Secp256k1Secret,
        account_info: &BaseAccount,
        tx_payload: Any,
        fee: Fee,
        timeout_height: u64,
        memo: &str,
    ) -> cosmrs::Result<Raw> {
        let signkey = SigningKey::from_slice(priv_key.as_slice())?;
        let tx_body = tx::Body::new(vec![tx_payload], memo, timeout_height as u32);
        let auth_info = SignerInfo::single_direct(Some(signkey.public_key()), account_info.sequence).auth_info(fee);
        let sign_doc = SignDoc::new(
            &tx_body,
            &auth_info,
            &self.protocol_info.chain_id,
            account_info.account_number,
        )?;
        sign_doc.sign(&signkey)
    }

    /// The refusal of a coin that holds no signing key (a watch-only coin, a hardware policy), for the swap paths
    /// that sign and broadcast with the node's key: they ask it first, before any node is contacted (CRD ch.36
    /// R36.14.17).
    pub(super) fn signing_refusal(&self) -> Option<TransactionErr> {
        self.activation_policy
            .activated_key_or_err()
            .err()
            .map(|e| TransactionErr::Plain(e.get_inner().to_string()))
    }

    /// The unsigned document of a watch-only coin for one message (CRD ch.36 R36.14.17, R36.14.30, R36.14.31): the
    /// direct sign document (body with `timeout_height`, auth info, chain id, account number) without the Ledger flag,
    /// the Amino sign document of a bank send (an object, without a timeout height) and the type URL of its message
    /// with it. Nothing is signed or broadcast. With the Ledger flag every message
    /// other than the bank send fails (R36.14.18 item 3).
    ///
    /// # Errors
    ///
    /// [`UnsignedTxError::NotWatchOnly`] for a coin with a private key policy.
    pub(super) async fn build_unsigned_transaction(
        &self,
        msg: Any,
        fee: Fee,
        timeout_height: u64,
        memo: &str,
    ) -> Result<UnsignedTransaction, UnsignedTxError> {
        let is_ledger = self
            .activation_policy
            .watch_only_ledger_flag()
            .ok_or(UnsignedTxError::NotWatchOnly)?;
        let public_key = cosmrs::crypto::PublicKey::from(
            self.activation_policy
                .public_key()
                .map_err(|e| UnsignedTxError::Encode(e.to_string()))?,
        );
        let chain_id = self.protocol_info.chain_id.as_ref().to_string();

        // The Amino form is checked before the account is queried, so a message without one fails at once.
        let amino_msg = if is_ledger {
            Some(amino_bank_send_json(&msg)?)
        } else {
            None
        };

        let account_info = self
            .account_info(&self.account_id)
            .await
            .map_err(|e| UnsignedTxError::Rpc(e.to_string()))?;

        if let Some(amino_msg) = amino_msg {
            let doc = amino_sign_doc(
                &chain_id,
                account_info.account_number,
                account_info.sequence,
                &fee,
                memo,
                vec![amino_msg],
            );
            return Ok(UnsignedTransaction::Amino {
                legacy_amino_json: doc,
                original_tx_type_url: msg.type_url,
            });
        }

        let body = tx::Body::new(vec![msg], memo, timeout_height as u32);
        let auth_info = SignerInfo::single_direct(Some(public_key), account_info.sequence).auth_info(fee);
        Ok(UnsignedTransaction::SignDoc {
            sign_doc: UnsignedSignDoc {
                body_bytes: body.into_bytes().map_err(|e| UnsignedTxError::Encode(e.to_string()))?,
                auth_info_bytes: auth_info
                    .into_bytes()
                    .map_err(|e| UnsignedTxError::Encode(e.to_string()))?,
                chain_id,
                account_number: account_info.account_number,
            },
        })
    }

    // ————————————————————————————————————————————————————————————
    // Fee calculation
    // ————————————————————————————————————————————————————————————

    pub(super) async fn calculate_fee(
        &self,
        msg: Any,
        timeout_height: u64,
        memo: &str,
        intent: &FeeIntent,
    ) -> MmResult<Fee, TendermintCoinRpcError> {
        let activated_priv_key = if let Ok(key) = self.activation_policy.activated_key_or_err() {
            key
        } else {
            // A request signed by a WalletConnect wallet is priced from the node's gas simulation (CRD ch.36
            // R36.14.15, as-built note of 2026-11-17). Swap and trade-fee pricing, and the unsigned results of a
            // watch-only coin (R36.14.8), keep the fixed figures below.
            if matches!(intent, FeeIntent::Request { .. }) && self.activation_policy.wallet_connect_session().is_some()
            {
                return self.wc_request_fee(&msg, timeout_height, memo, intent).await;
            }
            let (gas_price, gas_limit) = self.selected_gas_price_and_limit(intent);
            let amount = ((GAS_WANTED_BASE_VALUE * 1.5) * gas_price).ceil();
            let fee_amount = Coin {
                denom: self.platform_denom().clone(),
                amount: (amount as u64).into(),
            };
            return Ok(Fee::from_amount_and_gas(fee_amount, gas_limit));
        };

        let mut account_info = self.account_info(&self.account_id).await?;

        let (response, raw_response) = loop {
            let tx_bytes = self
                .gen_simulated_tx(&account_info, activated_priv_key, msg.clone(), timeout_height, memo)
                .map_to_mm(|e| TendermintCoinRpcError::InternalError(format!("{e}")))?;

            let request = AbciRequest::new(
                Some(ABCI_SIMULATE_TX_PATH.to_string()),
                SimulateRequest {
                    tx_bytes,
                    ..Default::default()
                }
                .encode_to_vec(),
                ABCI_REQUEST_HEIGHT,
                ABCI_REQUEST_PROVE,
            );

            let raw_response = self.rpc_client().await?.perform(request).await?;
            let log = raw_response.response.log.to_string();

            if log.contains(ACCOUNT_SEQUENCE_ERR) {
                account_info.sequence = parse_expected_sequence_number(&log)?;
                debug!("Got wrong account sequence, trying again.");
                continue;
            }

            match raw_response.response.code {
                cosmrs::tendermint::abci::Code::Ok => {},
                cosmrs::tendermint::abci::Code::Err(ecode) => {
                    return MmError::err(TendermintCoinRpcError::InvalidResponse(format!(
                        "Could not read gas_info. Error code: {} Message: {}",
                        ecode, raw_response.response.log
                    )));
                },
            }

            break (
                SimulateResponse::decode(raw_response.response.value.as_slice())?,
                raw_response,
            );
        };

        let gas = response.gas_info.as_ref().ok_or_else(|| {
            TendermintCoinRpcError::InvalidResponse(format!("Could not read gas_info. Response: {raw_response:?}"))
        })?;

        let (gas_price, gas_limit) = self.selected_gas_price_and_limit(intent);
        let amount = ((gas.gas_used as f64 * 1.5) * gas_price).ceil();
        let fee_amount = Coin {
            denom: self.platform_denom().clone(),
            amount: (amount as u64).into(),
        };

        Ok(Fee::from_amount_and_gas(fee_amount, gas_limit))
    }

    pub(super) async fn calculate_account_fee_amount_as_u64(
        &self,
        account_id: &AccountId,
        priv_key: Option<Secp256k1Secret>,
        msg: Any,
        timeout_height: u64,
        memo: &str,
        intent: &FeeIntent,
    ) -> MmResult<u64, TendermintCoinRpcError> {
        let priv_key = if let Some(pk) = priv_key {
            pk
        } else {
            let (gas_price, _) = self.selected_gas_price_and_limit(intent);
            return Ok(((GAS_WANTED_BASE_VALUE * 1.5) * gas_price).ceil() as u64);
        };

        let mut account_info = self.account_info(account_id).await?;

        let (response, raw_response) = loop {
            let tx_bytes = self
                .gen_simulated_tx(&account_info, &priv_key, msg.clone(), timeout_height, memo)
                .map_to_mm(|e| TendermintCoinRpcError::InternalError(format!("{e}")))?;

            let request = AbciRequest::new(
                Some(ABCI_SIMULATE_TX_PATH.to_string()),
                SimulateRequest {
                    tx_bytes,
                    ..Default::default()
                }
                .encode_to_vec(),
                ABCI_REQUEST_HEIGHT,
                ABCI_REQUEST_PROVE,
            );

            let raw_response = self.rpc_client().await?.perform(request).await?;
            let log = raw_response.response.log.to_string();

            if log.contains(ACCOUNT_SEQUENCE_ERR) {
                account_info.sequence = parse_expected_sequence_number(&log)?;
                debug!("Got wrong account sequence, trying again.");
                continue;
            }

            match raw_response.response.code {
                cosmrs::tendermint::abci::Code::Ok => {},
                cosmrs::tendermint::abci::Code::Err(ecode) => {
                    return MmError::err(TendermintCoinRpcError::InvalidResponse(format!(
                        "Could not read gas_info. Error code: {} Message: {}",
                        ecode, raw_response.response.log
                    )));
                },
            }

            break (
                SimulateResponse::decode(raw_response.response.value.as_slice())?,
                raw_response,
            );
        };

        let gas = response.gas_info.as_ref().ok_or_else(|| {
            TendermintCoinRpcError::InvalidResponse(format!("Could not read gas_info. Response: {raw_response:?}"))
        })?;

        let (gas_price, _) = self.selected_gas_price_and_limit(intent);
        Ok(((gas.gas_used as f64 * 1.5) * gas_price).ceil() as u64)
    }

    // ————————————————————————————————————————————————————————————
    // Send raw TX (with sequence number retry)
    // ————————————————————————————————————————————————————————————

    /// Broadcasts the signed transaction `tx` and says how it failed, when it did (CRD ch.36 R36.14.15, ch.18 status
    /// note of 2026-12-29 after D18.11.3, item 7). It serves every broadcast of this coin; the text of a failure is
    /// the one the broadcast always gave.
    pub(super) async fn broadcast_tx_bytes(&self, tx: &[u8]) -> Result<String, BroadcastFailure> {
        if let Err(e) = Raw::from_bytes(tx) {
            return Err(BroadcastFailure::NotSent(e.to_string()));
        }
        let client = self
            .rpc_client()
            .await
            .map_err(|e| BroadcastFailure::NotSent(e.to_string()))?;
        let outcome = client.broadcast_tx_commit(tx.to_owned()).await;
        // The node already holds this exact transaction (broadcast before, possibly already included): the broadcast
        // succeeded earlier, so the answer is the transaction's hash, unless the chain shows it failed (CRD ch.36
        // R36.14.15, as-built note of 2026-11-17).
        if let Err(e) = &outcome {
            if broadcast_error_is_already_known(&e.to_string()) {
                let hash = hex::encode_upper(sha256(tx).as_slice());
                if let Ok(Some(cosmrs::tendermint::abci::Code::Err(code))) =
                    self.get_tx_status_code_or_none(hash.clone()).await
                {
                    return Err(BroadcastFailure::Refused(format!(
                        "Tx deliver failed with code {}",
                        code
                    )));
                }
                return Ok(hash);
            }
        }
        let broadcast_res = outcome.map_err(|e| BroadcastFailure::Unknown(e.to_string()))?;

        if broadcast_res.check_tx.log.contains(ACCOUNT_SEQUENCE_ERR)
            || broadcast_res.tx_result.log.contains(ACCOUNT_SEQUENCE_ERR)
        {
            return Err(BroadcastFailure::SequenceMismatch(format!(
                "{}. check_tx log: {}, deliver_tx log: {}",
                ACCOUNT_SEQUENCE_ERR, broadcast_res.check_tx.log, broadcast_res.tx_result.log
            )));
        }
        if !broadcast_res.check_tx.code.is_ok() {
            return Err(BroadcastFailure::Refused(format!(
                "Tx check failed {:?}",
                broadcast_res.check_tx
            )));
        }
        if !broadcast_res.tx_result.code.is_ok() {
            return Err(BroadcastFailure::Refused(format!(
                "Tx deliver failed {:?}",
                broadcast_res.tx_result
            )));
        }
        Ok(broadcast_res.hash.to_string())
    }

    /// Signs and broadcasts `tx_payload` as every transaction of the family but a swap's is broadcast: a failure is
    /// reported as it arises and nothing is waited for. `_timeout` is not used.
    pub(super) async fn common_send_raw_tx_bytes(
        &self,
        tx_payload: Any,
        fee: Fee,
        timeout_height: u64,
        memo: &str,
        _timeout: Duration,
    ) -> Result<(String, Raw), TransactionErr> {
        self.seq_safe_send_raw_tx_bytes(tx_payload, fee, timeout_height, memo, SendPolicy::Plain)
            .await
    }

    /// Signs and broadcasts `tx_payload` of a swap (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 7).
    ///
    /// Nothing is sent once `timeout`, counted from this call, has passed: that is checked before every signing and
    /// every send, a send repeated after a sequence-number mismatch included. A transaction that was sent and whose
    /// outcome the broadcast did not tell is waited for until it is included, its delivery fails, or the chain passes
    /// `timeout_height`; `timeout` does not cut that wait short, because the transaction can be included until the
    /// chain passes its `timeout_height`. A failure that leaves no doubt that no node took the transaction is not
    /// waited for.
    pub(super) async fn swap_send_raw_tx_bytes(
        &self,
        tx_payload: Any,
        fee: Fee,
        timeout_height: u64,
        memo: &str,
        timeout: Duration,
        kind: SwapSendKind,
    ) -> Result<(String, Raw), TransactionErr> {
        let deadline_ms = now_ms().saturating_add(timeout.as_millis() as u64);
        self.seq_safe_send_raw_tx_bytes(tx_payload, fee, timeout_height, memo, SendPolicy::Swap {
            deadline_ms,
            kind,
        })
        .await
    }

    async fn seq_safe_send_raw_tx_bytes(
        &self,
        tx_payload: Any,
        fee: Fee,
        timeout_height: u64,
        memo: &str,
        policy: SendPolicy,
    ) -> Result<(String, Raw), TransactionErr> {
        // A coin without a signing key (a watch-only coin, a hardware policy) refuses before any node is asked
        // (CRD ch.36 R36.14.17).
        if let Err(e) = self.activation_policy.activated_key_or_err() {
            return Err(TransactionErr::Plain(e.get_inner().to_string()));
        }
        let mut account_info = try_tx_s!(self.account_info(&self.account_id).await);

        loop {
            if let SendPolicy::Swap { deadline_ms, .. } = policy {
                if now_ms() >= deadline_ms {
                    return Err(TransactionErr::Plain(ERRL!(
                        "The deadline of the broadcast has passed; nothing was sent"
                    )));
                }
            }
            let tx_raw = try_tx_s!(self.any_to_signed_raw_tx(
                try_tx_s!(self.activation_policy.activated_key_or_err()),
                &account_info,
                tx_payload.clone(),
                fee.clone(),
                timeout_height,
                memo,
            ));
            let tx_bytes = try_tx_s!(tx_raw.to_bytes());

            match self.broadcast_tx_bytes(&tx_bytes).await {
                Ok(tx_id) => return Ok((tx_id, tx_raw)),
                Err(failure) => {
                    let e = failure.to_string();
                    let next = after_broadcast_failure(policy, &failure);
                    if next == AfterFailure::Retry {
                        account_info.sequence = try_tx_s!(parse_expected_sequence_number(&e));
                        debug!("Account sequence mismatch, retrying...");
                        continue;
                    }
                    if next == AfterFailure::WaitForOutcome {
                        // The transaction may have reached a node: it is waited for.
                        debug!("The broadcast gave no outcome: {}", e);
                        let hash = hex::encode_upper(sha256(&tx_bytes).as_slice());
                        let give_up_at_ms = now_ms().saturating_add(self.timeout_height_expected_in_ms());
                        // A claim also ends when the chain height stays where it is for the time the timeout
                        // height is expected in; a creation keeps waiting while the height is read.
                        let stall_ms = match policy {
                            SendPolicy::Swap {
                                kind: SwapSendKind::Claim,
                                ..
                            } => Some(self.timeout_height_expected_in_ms()),
                            _ => None,
                        };
                        return match self
                            .wait_for_sent_tx(
                                &hash,
                                timeout_height,
                                give_up_at_ms,
                                stall_ms,
                                now_ms,
                                self.block_poll_secs(),
                            )
                            .await
                        {
                            SentTxEnd::Included => Ok((hash, tx_raw)),
                            SentTxEnd::DeliveryFailed(code) => Err(TransactionErr::Plain(ERRL!(
                                "Transaction failed: delivery failed with code {}",
                                code
                            ))),
                            SentTxEnd::TimeoutHeightPassed => Err(TransactionErr::Plain(ERRL!(
                                "Transaction failed: the chain passed its timeout height {} without including it",
                                timeout_height
                            ))),
                            SentTxEnd::OutcomeUnknown => Err(TransactionErr::Plain(ERRL!(
                                "Transaction failed: the outcome is unknown; the chain height could not be read, or did \
                                 not move, until the time its timeout height {} was expected",
                                timeout_height
                            ))),
                        };
                    }
                    return Err(TransactionErr::Plain(ERRL!("Transaction failed: {}", e)));
                },
            }
        }
    }

    /// How long after a send the chain is expected to reach the timeout height of a swap transaction: the delta of
    /// blocks at the coin's `avg_blocktime`.
    fn timeout_height_expected_in_ms(&self) -> u64 {
        (TIMEOUT_HEIGHT_DELTA as f64 * f64::from(self.avg_blocktime) * 1000.) as u64
    }

    /// Waits for the transaction with the hash `hash` (upper-case hex) after a send that did not tell its outcome:
    /// until the chain shows it included, until its delivery is shown failed, or until the chain height is past
    /// `timeout_height`, after which the chain no longer includes it. A read that fails is repeated. When the height
    /// cannot be read, the wait ends at `give_up_at_ms` on `clock` (milliseconds) with an unknown outcome. `poll_secs`
    /// is the pause between the looks.
    ///
    /// With `stall_after_ms` the wait also ends with an unknown outcome when the height that is read has not risen
    /// for that long, counted from the last rise (from the start of the wait while it has not risen yet). A wait
    /// without it keeps waiting while the height is read, however slowly it moves.
    pub(super) async fn wait_for_sent_tx(
        &self,
        hash: &str,
        timeout_height: u64,
        give_up_at_ms: u64,
        stall_after_ms: Option<u64>,
        clock: fn() -> u64,
        poll_secs: f64,
    ) -> SentTxEnd {
        let mut highest_read: Option<u64> = None;
        let mut last_rise_ms = clock();
        loop {
            match self.get_tx_status_code_or_none(hash.to_owned()).await {
                Ok(Some(cosmrs::tendermint::abci::Code::Ok)) => return SentTxEnd::Included,
                Ok(Some(cosmrs::tendermint::abci::Code::Err(code))) => return SentTxEnd::DeliveryFailed(code.get()),
                Ok(None) => (),
                Err(e) => debug!("The look for the sent transaction failed: {}", e.get_inner()),
            }
            match self.current_block().compat().await {
                // The last block that can include the transaction is `timeout_height`; a transaction included in
                // it is read by the look above before the height is.
                Ok(height) if height > timeout_height => {
                    return match self.get_tx_status_code_or_none(hash.to_owned()).await {
                        Ok(Some(cosmrs::tendermint::abci::Code::Ok)) => SentTxEnd::Included,
                        Ok(Some(cosmrs::tendermint::abci::Code::Err(code))) => SentTxEnd::DeliveryFailed(code.get()),
                        _ => SentTxEnd::TimeoutHeightPassed,
                    };
                },
                Ok(height) => {
                    if highest_read.is_none_or(|read| height > read) {
                        if highest_read.is_some() {
                            last_rise_ms = clock();
                        }
                        highest_read = Some(height);
                    } else if stall_after_ms.is_some_and(|stall| clock().saturating_sub(last_rise_ms) >= stall) {
                        return SentTxEnd::OutcomeUnknown;
                    }
                },
                Err(e) => {
                    debug!("The read of the chain height failed: {}", e);
                    if clock() >= give_up_at_ms {
                        return SentTxEnd::OutcomeUnknown;
                    }
                },
            }
            Timer::sleep(poll_secs).await;
        }
    }

    // ————————————————————————————————————————————————————————————
    // HTLC helpers
    // ————————————————————————————————————————————————————————————

    pub(super) fn calculate_htlc_id(
        &self,
        from_address: &AccountId,
        to_address: &AccountId,
        amount: &[Coin],
        secret_hash: &[u8],
    ) -> String {
        let coins_string = amount
            .iter()
            .map(|t| format!("{}{}", t.amount, t.denom))
            .collect::<Vec<String>>()
            .join(",");

        let mut htlc_id = vec![];
        htlc_id.extend_from_slice(secret_hash);
        htlc_id.extend_from_slice(&from_address.to_bytes());
        htlc_id.extend_from_slice(&to_address.to_bytes());
        htlc_id.extend_from_slice(coins_string.as_bytes());
        sha256(&htlc_id).to_string().to_uppercase()
    }

    pub(super) fn gen_create_htlc_tx(
        &self,
        denom: Denom,
        to: &AccountId,
        amount: cosmrs::Amount,
        secret_hash: &[u8],
        time_lock: u64,
    ) -> MmResult<TendermintHtlc, HtlcMsgError> {
        let amount = vec![Coin { denom, amount }];
        let timestamp = 0_u64;

        let htlc_type = HtlcType::from_str(&self.protocol_info.account_prefix).map_err(|_| {
            HtlcMsgError::NotSupported(format!(
                "Account type '{}' is not supported for HTLCs",
                self.protocol_info.account_prefix
            ))
        })?;

        let msg_payload = CreateHtlcMsg::new(
            htlc_type,
            self.account_id.clone(),
            to.clone(),
            amount.clone(),
            hex::encode(secret_hash),
            timestamp,
            time_lock,
        );

        let htlc_id = self.calculate_htlc_id(&self.account_id, to, &amount, secret_hash);

        Ok(TendermintHtlc {
            id: htlc_id,
            msg_payload: msg_payload
                .to_any()
                .map_err(|e| MmError::new(HtlcMsgError::InvalidInput(e.to_string())))?,
        })
    }

    pub(super) fn gen_claim_htlc_tx(&self, htlc_id: String, secret: &[u8]) -> MmResult<TendermintHtlc, HtlcMsgError> {
        let htlc_type = HtlcType::from_str(&self.protocol_info.account_prefix).map_err(|_| {
            HtlcMsgError::NotSupported(format!(
                "Account type '{}' is not supported for HTLCs",
                self.protocol_info.account_prefix
            ))
        })?;

        let msg_payload = ClaimHtlcMsg::new(htlc_type, htlc_id.clone(), self.account_id.clone(), hex::encode(secret));

        Ok(TendermintHtlc {
            id: htlc_id,
            msg_payload: msg_payload
                .to_any()
                .map_err(|e| MmError::new(HtlcMsgError::InvalidInput(e.to_string())))?,
        })
    }

    pub(crate) async fn query_htlc(&self, id: String) -> MmResult<QueryHtlcResponse, TendermintCoinRpcError> {
        let htlc_type = HtlcType::from_str(&self.protocol_info.account_prefix).map_err(|_| {
            TendermintCoinRpcError::UnexpectedAccountType {
                prefix: self.protocol_info.account_prefix.clone(),
            }
        })?;

        let request = QueryHtlcRequestProto { id };
        let response = self
            .rpc_client()
            .await?
            .abci_query(
                Some(htlc_type.get_htlc_abci_query_path()),
                request.encode_to_vec(),
                ABCI_REQUEST_HEIGHT,
                ABCI_REQUEST_PROVE,
            )
            .await?;

        // CRD ch.18, status note of 2027-01-01 after D18.11.11, item 1: the answer's code and codespace are read
        // before its value.
        let empty: &[u8] = &[];
        let value = match response.code {
            // A record, or no record when the value is empty.
            cosmrs::tendermint::abci::Code::Ok => response.value.as_slice(),
            // The module's not-found answer reaches the node's answer as the SDK's key-not-found error.
            cosmrs::tendermint::abci::Code::Err(code)
                if code.get() == SDK_KEY_NOT_FOUND_CODE && response.codespace == SDK_CODESPACE =>
            {
                empty
            },
            // Any other failure is the node's, never "no record". The log is not quoted.
            cosmrs::tendermint::abci::Code::Err(code) => {
                return MmError::err(TendermintCoinRpcError::HtlcQueryFailed {
                    coin: self.ticker.clone(),
                    code: code.get(),
                    codespace: response.codespace,
                });
            },
        };
        Ok(QueryHtlcResponse::decode(htlc_type, value)?)
    }

    /// Finds the oldest successful claim of the HTLC `htlc_id` (CRD ch.18 R18.11.16 and R18.11.19, ch.51 R91).
    ///
    /// The transactions are searched by the event `claim_htlc.id='<id>'`, oldest first, `CLAIM_SEARCH_PER_PAGE` results
    /// asked per page. The results are read until they are exhausted (an empty page, or as many received as
    /// `total_count`, whatever page size the node serves) or `CLAIM_SEARCH_MAX_PAGES` pages are read (a `warn!` naming
    /// the HTLC id is logged when the cap is hit with results left). A result is the claim only when its result code is
    /// 0 and one of its messages (every message is examined, not only the first) has the claim type URL of this coin's
    /// dialect, decodes as a claim message and carries the id of this HTLC. The type URL is checked before the value is
    /// decoded, because the protobuf decoding of another message's value can succeed loosely. The id is the upper-case
    /// hex of the HTLC id; it is compared without regard to the letter case. A result that does not pass is skipped,
    /// never taken as the claim. The secret is not read here.
    pub(super) async fn find_claim_of_htlc(
        &self,
        htlc_id: &str,
    ) -> MmResult<Option<cosmrs::Tx>, TendermintCoinRpcError> {
        use super::htlc::ClaimHtlcProto;

        let htlc_type = HtlcType::from_str(&self.protocol_info.account_prefix).map_err(|_| {
            TendermintCoinRpcError::UnexpectedAccountType {
                prefix: self.protocol_info.account_prefix.clone(),
            }
        })?;
        let claim_type_url = htlc_type.claim_msg_type_url();
        let query = format!("claim_htlc.id='{htlc_id}'");
        let rpc_client = self.rpc_client().await?;

        let mut received: u64 = 0;
        for page in 1..=CLAIM_SEARCH_MAX_PAGES {
            let response = rpc_client
                .perform(TxSearchRequest {
                    query: query.clone(),
                    order_by: TendermintResultOrder::Ascending.into(),
                    page,
                    per_page: CLAIM_SEARCH_PER_PAGE,
                    prove: false,
                })
                .await
                .map_to_mm(TendermintCoinRpcError::from)?;

            for raw_tx in &response.txs {
                if raw_tx.tx_result.code != cosmrs::tendermint::abci::Code::Ok {
                    continue;
                }
                let tx = match cosmrs::Tx::from_bytes(&raw_tx.tx) {
                    Ok(tx) => tx,
                    Err(_) => continue,
                };
                let is_claim = tx.body.messages.iter().any(|message| {
                    message.type_url == claim_type_url
                        && ClaimHtlcProto::decode(htlc_type, message.value.as_slice())
                            .ok()
                            .and_then(|proto| ClaimHtlcMsg::try_from(proto).ok())
                            .map_or(false, |claim| claim.id().eq_ignore_ascii_case(htlc_id))
                });
                if is_claim {
                    return Ok(Some(tx));
                }
            }

            // Count what was received, not what was asked: a node may serve fewer results per page.
            received += response.txs.len() as u64;
            if response.txs.is_empty() || received >= u64::from(response.total_count) {
                return Ok(None);
            }
        }

        warn!("Claim search of the HTLC {htlc_id} stopped after {CLAIM_SEARCH_MAX_PAGES} pages with results left");
        Ok(None)
    }

    // ————————————————————————————————————————————————————————————
    // Search for swap tx spend (used by SwapOps)
    // ————————————————————————————————————————————————————————————

    /// The id of the HTLC that the payment transaction `tx_bytes` created, for the swap secret hash `secret_hash`
    /// (CRD ch.18 R18.11.12), and the dialect of this chain's HTLC module.
    fn htlc_id_of_payment(
        &self,
        tx_bytes: &[u8],
        secret_hash: &[u8],
    ) -> MmResult<(String, HtlcType), SearchForSwapTxSpendErr> {
        use super::htlc::CreateHtlcProto;

        let tx = cosmrs::Tx::from_bytes(tx_bytes)?;
        let first_message = tx
            .body
            .messages
            .first()
            .or_mm_err(|| SearchForSwapTxSpendErr::TxMessagesEmpty)?;

        let htlc_type = HtlcType::from_str(&self.protocol_info.account_prefix).map_err(|_| {
            SearchForSwapTxSpendErr::UnexpectedAccountType {
                prefix: self.protocol_info.account_prefix.clone(),
            }
        })?;

        let htlc_proto = CreateHtlcProto::decode(htlc_type, first_message.value.as_slice())?;
        let htlc = CreateHtlcMsg::try_from(htlc_proto)?;
        Ok((
            self.calculate_htlc_id(htlc.sender(), htlc.to(), htlc.amount(), secret_hash),
            htlc_type,
        ))
    }

    pub(super) async fn search_for_swap_tx_spend(
        &self,
        tx_bytes: &[u8],
        secret_hash: &[u8],
    ) -> MmResult<Option<crate::FoundSwapTxSpend>, SearchForSwapTxSpendErr> {
        let (htlc_id, _) = self.htlc_id_of_payment(tx_bytes, secret_hash)?;
        let htlc_response = self.query_htlc(htlc_id.clone()).await.map_mm_err()?;
        self.settled_spend_of_htlc(&htlc_id, &htlc_response, secret_hash).await
    }

    /// What the HTLC record `htlc_response` of the HTLC `htlc_id` shows of its spend: `None` while it is open, the
    /// claim (found by the transaction search of R18.11.16) when it is completed, and, when the chain refunded it, the
    /// placeholder transaction of D18.11.3 option (b) that carries the HTLC id and the closing height.
    ///
    /// A completed HTLC whose claim the search does not find is answered from the record: the module keeps the secret
    /// of a claimed HTLC in it (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2). When that secret is
    /// 32 bytes of hex and proves itself against `secret_hash`, the spend is a stand-in claim with it
    /// ([`Self::claim_from_record`]); otherwise the claim is not found.
    async fn settled_spend_of_htlc(
        &self,
        htlc_id: &str,
        htlc_response: &QueryHtlcResponse,
        secret_hash: &[u8],
    ) -> MmResult<Option<crate::FoundSwapTxSpend>, SearchForSwapTxSpendErr> {
        use super::htlc::{HTLC_STATE_COMPLETED, HTLC_STATE_OPEN, HTLC_STATE_REFUNDED};

        let htlc_state = match htlc_response.htlc_state() {
            Some(state) => state,
            None => return Ok(None),
        };

        match htlc_state {
            HTLC_STATE_OPEN => Ok(None),
            HTLC_STATE_COMPLETED => {
                // CRD ch.18 R18.11.16 / ch.51 R91: the spend is the successful claim of this HTLC, not any
                // transaction the search returns.
                match self.find_claim_of_htlc(htlc_id).await.map_mm_err()? {
                    Some(tx) => {
                        let tx = TransactionEnum::CosmosTransaction(CosmosTransaction {
                            data: TxRaw {
                                body_bytes: tx.body.into_bytes()?,
                                auth_info_bytes: tx.auth_info.into_bytes()?,
                                signatures: tx.signatures,
                            },
                            chain_refund: None,
                            claim_from_record: false,
                        });
                        Ok(Some(crate::FoundSwapTxSpend::Spent(tx)))
                    },
                    None => match self.claim_from_record(htlc_id, htlc_response, secret_hash) {
                        Some(tx) => Ok(Some(crate::FoundSwapTxSpend::Spent(tx))),
                        None => MmError::err(SearchForSwapTxSpendErr::ClaimHtlcTxNotFound),
                    },
                }
            },
            HTLC_STATE_REFUNDED => {
                // The module records the closing height of every closed HTLC; a record without it is not a record
                // the refund can be named from.
                let closed_block = htlc_response
                    .closed_block()
                    .or_mm_err(|| SearchForSwapTxSpendErr::UnexpectedHtlcState(HTLC_STATE_REFUNDED))?;
                Ok(Some(crate::FoundSwapTxSpend::Refunded(
                    TransactionEnum::CosmosTransaction(CosmosTransaction::refund_by_chain(crate::ChainRefund {
                        htlc_id: htlc_id.to_owned(),
                        closed_block,
                    })),
                )))
            },
            unexpected_state => MmError::err(SearchForSwapTxSpendErr::UnexpectedHtlcState(unexpected_state)),
        }
    }

    /// The stand-in for the claim of the HTLC `htlc_id` that the transaction search does not find, built from the secret
    /// the module's record `htlc_response` holds (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2). The
    /// secret is accepted only as 32 bytes of hex that prove themselves against `secret_hash`, as the secret of a found
    /// claim is. The stand-in is a claim message with that secret in a transaction that was never sent, so the secret
    /// is read from it as from a found claim; its identifier in a record is the empty placeholder.
    pub(super) fn claim_from_record(
        &self,
        htlc_id: &str,
        htlc_response: &QueryHtlcResponse,
        secret_hash: &[u8],
    ) -> Option<TransactionEnum> {
        if htlc_response.htlc_state() != Some(super::htlc::HTLC_STATE_COMPLETED) {
            return None;
        }
        let secret = hex::decode(htlc_response.secret()?).ok()?;
        if secret.len() != RECORD_SECRET_LEN {
            return None;
        }
        if !crypto::secret_hash_algo::secret_matches_hash(&secret, secret_hash).ok()? {
            return None;
        }
        let message = self.gen_claim_htlc_tx(htlc_id.to_owned(), &secret).ok()?.msg_payload;
        let body_bytes = tx::Body::new(vec![message], "", 0u32).into_bytes().ok()?;
        let fee = Fee::from_amount_and_gas(
            Coin {
                denom: self.protocol_info.denom.clone(),
                amount: 0,
            },
            0u64,
        );
        let auth_info_bytes = tx::AuthInfo {
            signer_infos: vec![],
            fee,
        }
        .into_bytes()
        .ok()?;
        Some(TransactionEnum::CosmosTransaction(
            CosmosTransaction::claim_from_record(body_bytes, auth_info_bytes),
        ))
    }

    /// The look at the node's own payment while the chain's refund is awaited (CRD ch.18, status note of 2026-12-29
    /// after D18.11.3, item 2). A closed HTLC is [`crate::OwnPaymentLook::Settled`]; an open one is
    /// [`crate::OwnPaymentLook::Open`], overdue when the chain height is past the expiry height recorded by the module
    /// plus [`CHAIN_REFUND_GRACE_BLOCKS`] blocks.
    pub(super) async fn look_at_own_payment(
        &self,
        tx_bytes: &[u8],
        secret_hash: &[u8],
    ) -> Result<crate::OwnPaymentLook, String> {
        let (htlc_id, _) = try_s!(self.htlc_id_of_payment(tx_bytes, secret_hash));
        let htlc_response = try_s!(self.query_htlc(htlc_id.clone()).await);
        let expiration_height = match htlc_response.expiration_height() {
            Some(height) => height,
            None => return ERR!("The module holds no HTLC {}", htlc_id),
        };
        match self.settled_spend_of_htlc(&htlc_id, &htlc_response, secret_hash).await {
            Ok(Some(spend)) => return Ok(crate::OwnPaymentLook::Settled(spend)),
            Ok(None) => (),
            // A completed HTLC whose claim the transaction search does not find (the node keeps no index, or the
            // claim is past the pages the search reads): the state alone says that the payment was claimed.
            Err(e) if matches!(e.get_inner(), SearchForSwapTxSpendErr::ClaimHtlcTxNotFound) => {
                return Ok(crate::OwnPaymentLook::Completed);
            },
            Err(e) => return ERR!("{}", e),
        }
        let height = try_s!(self.current_block().compat().await);
        Ok(crate::OwnPaymentLook::Open {
            overdue: height > expiration_height.saturating_add(CHAIN_REFUND_GRACE_BLOCKS),
        })
    }

    /// The refund gate of the HTLC of the payment `tx_bytes` (plan `claim-care-by-chain-time`, decision 7), read from
    /// the module: the chain refunds an expired HTLC by itself, so the gate asks the module, not the clock. See
    /// [`refund_gate_of_htlc_record`] for the answers. A record or a height that cannot be read answers "not yet".
    pub(super) async fn refund_gate_of_payment(&self, tx_bytes: &[u8], secret_hash: &[u8]) -> crate::CanRefundHtlc {
        let not_yet = crate::CanRefundHtlc::HaveToWait(self.block_poll_secs().ceil() as u64);
        let Ok((htlc_id, _)) = self.htlc_id_of_payment(tx_bytes, secret_hash) else {
            return not_yet;
        };
        let record = match self.query_htlc(htlc_id.clone()).await {
            Ok(record) => record,
            Err(e) => {
                // The node's text can carry its address; it goes to the debug log only.
                debug!(
                    "The read of the HTLC {} for its refund gate failed: {}",
                    htlc_id,
                    e.get_inner()
                );
                return not_yet;
            },
        };
        let state = record.htlc_state();
        // The height matters only for an open HTLC.
        let height = match state {
            Some(super::htlc::HTLC_STATE_OPEN) => match self.current_block().compat().await {
                Ok(height) => Some(height),
                Err(e) => {
                    debug!(
                        "The read of the height for the refund gate of the HTLC {} failed: {}",
                        htlc_id, e
                    );
                    None
                },
            },
            _ => None,
        };
        refund_gate_of_htlc_record(state, record.expiration_height(), height, f64::from(self.avg_blocktime))
    }

    /// The interval at which the chain's refund of an own payment is polled: the coin's `avg_blocktime`, and never
    /// more often than every [`CHAIN_REFUND_MIN_POLL_SECS`] seconds (CRD ch.18, status note of 2026-12-29 after
    /// D18.11.3, item 2).
    pub(super) fn block_poll_secs(&self) -> f64 { f64::from(self.avg_blocktime).max(CHAIN_REFUND_MIN_POLL_SECS) }
}

/// The longest wait the refund gate of an open HTLC answers, in seconds; the caller asks again after it.
const REFUND_GATE_MAX_WAIT_SECS: u64 = 3600;

/// The refund gate of an HTLC by what the module's record shows (plan `claim-care-by-chain-time`, decision 7; CRD ch.18):
///
/// - refunded: [`crate::CanRefundHtlc::CanRefundNow`]: the chain made the refund;
/// - completed: never "can refund now": the HTLC is claimed;
/// - open: "can refund now" when the chain height plus one is at least the expiry height, the threshold at which a claim
///   is refused (`refuse_claim_at_expiry`); below it "not yet", with the wait for the blocks left at `avg_blocktime`;
/// - a record without a state or an expiry height, or an open one whose height is not known: "not yet".
///
/// `height` is the chain height, read for an open HTLC only.
pub(super) fn refund_gate_of_htlc_record(
    state: Option<i32>,
    expiration_height: Option<u64>,
    height: Option<u64>,
    avg_blocktime: f64,
) -> crate::CanRefundHtlc {
    use super::htlc::{HTLC_STATE_COMPLETED, HTLC_STATE_OPEN, HTLC_STATE_REFUNDED};
    let poll = crate::CanRefundHtlc::HaveToWait(avg_blocktime.max(CHAIN_REFUND_MIN_POLL_SECS).ceil() as u64);
    match state {
        Some(HTLC_STATE_REFUNDED) => crate::CanRefundHtlc::CanRefundNow,
        Some(HTLC_STATE_COMPLETED) => crate::CanRefundHtlc::HaveToWait(REFUND_GATE_MAX_WAIT_SECS),
        Some(HTLC_STATE_OPEN) => match (expiration_height, height) {
            (Some(expiry), Some(height)) if height.saturating_add(1) >= expiry => crate::CanRefundHtlc::CanRefundNow,
            (Some(expiry), Some(height)) => {
                let blocks_left = expiry - height.saturating_add(1);
                let secs = (blocks_left as f64 * avg_blocktime.max(1.)).ceil() as u64;
                crate::CanRefundHtlc::HaveToWait(secs.clamp(1, REFUND_GATE_MAX_WAIT_SECS))
            },
            _ => poll,
        },
        _ => poll,
    }
}

/// The end of the wait for a transaction that was sent without an outcome.
pub(super) enum SentTxEnd {
    Included,
    DeliveryFailed(u32),
    TimeoutHeightPassed,
    /// The chain height could not be read until the time the timeout height was expected.
    OutcomeUnknown,
}

/// What follows a failed broadcast.
#[derive(Debug, PartialEq)]
pub(super) enum AfterFailure {
    /// Sign again with the sequence the chain expects and send again.
    Retry,
    /// The transaction may be on a node: wait for its outcome.
    WaitForOutcome,
    /// The failure is the answer.
    Fail,
}

/// The step after `failure` under `policy`. The decision rests on the kind of the failure; only a sequence mismatch
/// that a node reported inside another text is still found by that text.
pub(super) fn after_broadcast_failure(policy: SendPolicy, failure: &BroadcastFailure) -> AfterFailure {
    if matches!(failure, BroadcastFailure::SequenceMismatch(_)) || failure.to_string().contains(ACCOUNT_SEQUENCE_ERR) {
        return AfterFailure::Retry;
    }
    match policy {
        SendPolicy::Swap { .. } if failure.outcome_is_unknown() => AfterFailure::WaitForOutcome,
        _ => AfterFailure::Fail,
    }
}

/// What a broadcast does besides sending the bytes.
#[derive(Clone, Copy)]
pub(super) enum SendPolicy {
    /// As every transaction of the family but a swap's: nothing is checked before a send and nothing is waited for.
    Plain,
    /// A swap's transaction: nothing is sent past `deadline_ms`, and an unknown outcome is waited for.
    Swap { deadline_ms: u64, kind: SwapSendKind },
}

/// What a swap's transaction is, for the end of the wait for an unknown outcome.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SwapSendKind {
    /// The claim of an HTLC: its wait also ends when the chain height does not move.
    Claim,
    /// The creation of an HTLC or the payment of a fee: its wait keeps going while the height is read.
    Other,
}

/// How a broadcast failed, as far as the node can tell (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 7).
/// The kind is decided where the failure arises, never from its text. The text is what the failure always said.
#[derive(Debug)]
pub(super) enum BroadcastFailure {
    /// No node could have received the bytes: no client could be made, or the bytes do not encode a transaction.
    NotSent(String),
    /// A node took the transaction and refused it: its check or its delivery failed.
    Refused(String),
    /// The account sequence of the transaction did not match the chain's.
    SequenceMismatch(String),
    /// The send was tried and no answer tells whether any node holds the transaction.
    Unknown(String),
}

impl BroadcastFailure {
    /// Whether the transaction may be on a node, so that its outcome has to be waited for.
    pub(super) fn outcome_is_unknown(&self) -> bool { matches!(self, BroadcastFailure::Unknown(_)) }
}

impl std::fmt::Display for BroadcastFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BroadcastFailure::NotSent(text)
            | BroadcastFailure::Refused(text)
            | BroadcastFailure::SequenceMismatch(text)
            | BroadcastFailure::Unknown(text) => f.write_str(text),
        }
    }
}

#[cfg(test)]
mod broadcast_failure_tests {
    use super::{after_broadcast_failure, AfterFailure, BroadcastFailure, SendPolicy, SwapSendKind,
                ACCOUNT_SEQUENCE_ERR};

    #[test]
    fn only_a_failure_after_a_send_without_an_answer_has_an_unknown_outcome() {
        assert!(BroadcastFailure::Unknown("timed out".into()).outcome_is_unknown());
        assert!(!BroadcastFailure::NotSent("no node".into()).outcome_is_unknown());
        assert!(!BroadcastFailure::Refused("Tx check failed".into()).outcome_is_unknown());
        assert!(!BroadcastFailure::SequenceMismatch("account sequence mismatch".into()).outcome_is_unknown());
    }

    #[test]
    fn a_failure_with_no_send_is_not_waited_for_under_either_policy() {
        let not_sent = BroadcastFailure::NotSent("All RPC nodes are unavailable.".into());
        for policy in [SendPolicy::Plain, SendPolicy::Swap {
            deadline_ms: 0,
            kind: SwapSendKind::Other,
        }] {
            assert_eq!(after_broadcast_failure(policy, &not_sent), AfterFailure::Fail);
        }
    }

    #[test]
    fn a_refusal_is_final_under_either_policy() {
        let refused = BroadcastFailure::Refused("Tx check failed".into());
        for policy in [SendPolicy::Plain, SendPolicy::Swap {
            deadline_ms: 0,
            kind: SwapSendKind::Other,
        }] {
            assert_eq!(after_broadcast_failure(policy, &refused), AfterFailure::Fail);
        }
    }

    #[test]
    fn an_unknown_outcome_is_waited_for_only_by_a_swap_send() {
        let unknown = BroadcastFailure::Unknown("error sending request".into());
        assert_eq!(
            after_broadcast_failure(
                SendPolicy::Swap {
                    deadline_ms: 0,
                    kind: SwapSendKind::Other
                },
                &unknown
            ),
            AfterFailure::WaitForOutcome
        );
        assert_eq!(after_broadcast_failure(SendPolicy::Plain, &unknown), AfterFailure::Fail);
    }

    #[test]
    fn a_sequence_mismatch_is_retried_under_either_policy() {
        let mismatch = BroadcastFailure::SequenceMismatch(format!("{}. expected 5", ACCOUNT_SEQUENCE_ERR));
        for policy in [SendPolicy::Plain, SendPolicy::Swap {
            deadline_ms: 0,
            kind: SwapSendKind::Other,
        }] {
            assert_eq!(after_broadcast_failure(policy, &mismatch), AfterFailure::Retry);
        }
    }

    #[test]
    fn the_text_of_every_kind_is_the_text_it_was_made_with() {
        for failure in [
            BroadcastFailure::NotSent("a".into()),
            BroadcastFailure::Refused("a".into()),
            BroadcastFailure::SequenceMismatch("a".into()),
            BroadcastFailure::Unknown("a".into()),
        ] {
            assert_eq!(failure.to_string(), "a");
        }
    }
}

/// The Amino sign document (`StdSignDoc`) of CRD ch.36 R36.14.31 items 1 and 3, the one document both Amino
/// producers use: the unsigned result of a watch-only coin and the `cosmos_signAmino` request of a WalletConnect
/// coin. A JSON object with the members `account_number`, `chain_id`, `fee` (`amount`: one coin object, also when
/// the amount is zero, and `gas`), `memo` (also when empty), `msgs` and `sequence`; every number is a decimal string
/// and there is no `timeout_height` (item 4: the transaction built from the document has none).
pub(super) fn amino_sign_doc(
    chain_id: &str,
    account_number: u64,
    sequence: u64,
    fee: &Fee,
    memo: &str,
    msgs: Vec<serde_json::Value>,
) -> serde_json::Value {
    let fee_amount: Vec<_> = fee
        .amount
        .iter()
        .map(|c| json!({ "amount": c.amount.to_string(), "denom": c.denom.to_string() }))
        .collect();
    json!({
        "account_number": account_number.to_string(),
        "chain_id": chain_id,
        "fee": { "amount": fee_amount, "gas": fee.gas_limit.to_string() },
        "memo": memo,
        "msgs": msgs,
        "sequence": sequence.to_string(),
    })
}

/// The Amino JSON of a bank send message (`cosmos-sdk/MsgSend`); any other message has no Amino form here
/// (CRD ch.36 R36.14.18 item 3).
pub(super) fn amino_bank_send_json(msg: &Any) -> Result<serde_json::Value, UnsignedTxError> {
    const MSG_SEND_TYPE_URL: &str = "/cosmos.bank.v1beta1.MsgSend";
    if msg.type_url != MSG_SEND_TYPE_URL {
        return Err(UnsignedTxError::AminoUnsupported(msg.type_url.clone()));
    }
    let send = MsgSendProto::decode(msg.value.as_slice()).map_err(|e| UnsignedTxError::Encode(e.to_string()))?;
    let amount: Vec<_> = send
        .amount
        .iter()
        .map(|c| json!({ "amount": c.amount, "denom": c.denom }))
        .collect();
    Ok(json!({
        "type": "cosmos-sdk/MsgSend",
        "value": { "amount": amount, "from_address": send.from_address, "to_address": send.to_address },
    }))
}
