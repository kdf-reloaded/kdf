use super::*;
use crate::claim_fee_limit::ClaimFeeLimit;
use crate::my_tx_history_v2::{TxDetailsBuilder, TxHistoryStorage, TxHistoryStorageError};
use crate::utxo::rpc_clients::UtxoRpcFut;
use crate::utxo::slp::{parse_slp_script, ParseSlpScriptError, SlpGenesisParams, SlpTokenInfo, SlpTransaction,
                       SlpUnspent};
use crate::utxo::utxo_builder::{UtxoArcBuilder, UtxoCoinBuilder};
use crate::utxo::utxo_common::big_decimal_from_sat_unsigned;
use crate::SpendSafeAmountError;
use crate::{BlockHeightAndTime, CanRefundHtlc, CoinBalance, CoinProtocol, DexFee, NegotiateSwapContractAddrErr,
            PrivKeyBuildPolicy, RawTransactionFut, RawTransactionRequest, SignRawTransactionRequest, SignatureResult,
            SwapOps, TradePreimageValue, TransactionFut, TransactionType, TxFeeDetails, UnexpectedDerivationMethod,
            ValidateAddressResult, ValidateFeeArgs, ValidatePaymentInput, VerificationResult, WatcherOps, WithdrawFut};
use common::log::warn;
use common::mm_number::MmNumber;
use derive_more::Display;
use futures::{FutureExt, TryFutureExt};
use itertools::Either as EitherIter;
use keys::hash::H256;
use keys::CashAddress;
pub use keys::NetworkPrefix as CashAddrPrefix;
use mm2_metrics::MetricsArc;
use serde_json::{self as json, Value as Json};
use serialization::deserialize;
use std::sync::MutexGuard;

pub type BchUnspentMap = HashMap<Address, BchUnspents>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BchActivationRequest {
    #[serde(default)]
    allow_slp_unsafe_conf: bool,
    bchd_urls: Vec<String>,
    #[serde(flatten)]
    pub utxo_params: UtxoActivationParams,
}

#[derive(Debug, Display)]
pub enum BchFromLegacyReqErr {
    InvalidUtxoParams(UtxoFromLegacyReqErr),
    InvalidBchdUrls(json::Error),
}

impl From<UtxoFromLegacyReqErr> for BchFromLegacyReqErr {
    fn from(err: UtxoFromLegacyReqErr) -> Self { BchFromLegacyReqErr::InvalidUtxoParams(err) }
}

impl BchActivationRequest {
    pub fn from_legacy_req(req: &Json) -> Result<Self, MmError<BchFromLegacyReqErr>> {
        let bchd_urls = json::from_value(req["bchd_urls"].clone()).map_to_mm(BchFromLegacyReqErr::InvalidBchdUrls)?;
        let allow_slp_unsafe_conf = req["allow_slp_unsafe_conf"].as_bool().unwrap_or_default();
        let utxo_params = UtxoActivationParams::from_legacy_req(req).mm_err(Into::into)?;

        Ok(BchActivationRequest {
            allow_slp_unsafe_conf,
            bchd_urls,
            utxo_params,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BchCoin {
    utxo_arc: UtxoArc,
    slp_addr_prefix: CashAddrPrefix,
    bchd_urls: Vec<String>,
    /// The node's `swap_evidence_allow_single_host` switch at activation: it lets a single `bchd_urls` host serve the
    /// SLP tokens' platform policy.
    allow_single_host: bool,
    slp_tokens_infos: Arc<Mutex<HashMap<String, SlpTokenInfo>>>,
}

#[allow(clippy::large_enum_variant)]
pub enum IsSlpUtxoError {
    Rpc(UtxoRpcError),
    TxDeserialization(serialization::Error),
}

#[derive(Debug, Default)]
pub struct BchUnspents {
    /// Standard BCH UTXOs
    standard: Vec<UnspentInfo>,
    /// SLP related UTXOs
    slp: HashMap<H256, Vec<SlpUnspent>>,
    /// SLP minting batons outputs, DO NOT use them as MM2 doesn't support SLP minting by default
    slp_batons: Vec<UnspentInfo>,
    /// The unspents of transaction with an undetermined protocol (OP_RETURN in 0 output but not SLP)
    /// DO NOT ever use them to avoid burning users funds
    undetermined: Vec<UnspentInfo>,
}

impl BchUnspents {
    fn add_standard(&mut self, utxo: UnspentInfo) { self.standard.push(utxo) }

    fn add_slp(&mut self, token_id: H256, bch_unspent: UnspentInfo, slp_amount: u64) {
        let slp_unspent = SlpUnspent {
            bch_unspent,
            slp_amount,
        };
        self.slp.entry(token_id).or_insert_with(Vec::new).push(slp_unspent);
    }

    fn add_slp_baton(&mut self, utxo: UnspentInfo) { self.slp_batons.push(utxo) }

    fn add_undetermined(&mut self, utxo: UnspentInfo) { self.undetermined.push(utxo) }

    pub fn platform_balance(&self, decimals: u8) -> CoinBalance {
        let spendable_sat = total_unspent_value(&self.standard);

        let unspendable_slp = self.slp.iter().fold(0, |cur, (_, slp_unspents)| {
            let bch_value = total_unspent_value(slp_unspents.iter().map(|slp| &slp.bch_unspent));
            cur + bch_value
        });

        let unspendable_slp_batons = total_unspent_value(&self.slp_batons);
        let unspendable_undetermined = total_unspent_value(&self.undetermined);

        let total_unspendable = unspendable_slp + unspendable_slp_batons + unspendable_undetermined;
        CoinBalance {
            spendable: big_decimal_from_sat_unsigned(spendable_sat, decimals),
            unspendable: big_decimal_from_sat_unsigned(total_unspendable, decimals),
        }
    }

    pub fn slp_token_balance(&self, token_id: &H256, decimals: u8) -> CoinBalance {
        self.slp
            .get(token_id)
            .map(|unspents| {
                let total_sat = unspents.iter().fold(0, |cur, unspent| cur + unspent.slp_amount);
                CoinBalance {
                    spendable: big_decimal_from_sat_unsigned(total_sat, decimals),
                    unspendable: 0.into(),
                }
            })
            .unwrap_or_default()
    }
}

impl From<UtxoRpcError> for IsSlpUtxoError {
    fn from(err: UtxoRpcError) -> IsSlpUtxoError { IsSlpUtxoError::Rpc(err) }
}

impl From<serialization::Error> for IsSlpUtxoError {
    fn from(err: serialization::Error) -> IsSlpUtxoError { IsSlpUtxoError::TxDeserialization(err) }
}

#[path = "bch/bch_coin_ops.rs"] mod bch_coin_ops;

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum GetTxDetailsError<E: TxHistoryStorageError> {
    StorageError(E),
    AddressesFromScriptError(String),
    SlpTokenIdIsNotGenesisTx(H256),
    TxDeserializationError(serialization::Error),
    /// The transaction of an input (or the genesis transaction of an SLP token) does not parse. The history collector
    /// skips the transaction that needs it and reports it (CRD ch.39 D39.11.4V.1).
    InputTxDeserializationError(serialization::Error),
    RpcError(UtxoRpcError),
    ParseSlpScriptError(ParseSlpScriptError),
    ToSlpAddressError(String),
    InvalidSlpTransaction(H256),
    AddressDerivationError(UnexpectedDerivationMethod),
    /// The transaction cannot be interpreted (no outputs, or an input spending an output that does
    /// not exist). The history collector skips this one transaction and goes on (CRD ch.38 R38.5A.9).
    MalformedTransaction(String),
}

impl<E: TxHistoryStorageError> GetTxDetailsError<E> {
    /// The reason text when the transaction cannot be read (it cannot be interpreted, or it or an input transaction does
    /// not parse), so that retrying at once cannot help; `None` for every other error (a backend, storage or
    /// derivation error). The history collector skips such a transaction and reports it (CRD ch.38 R38.5A.9, ch.39
    /// D39.11.4V.1). The text names a transaction hash, a ticker, counts and the parser's error kind, never a body.
    pub(crate) fn unreadable_reason(&self) -> Option<String> {
        match self {
            GetTxDetailsError::MalformedTransaction(reason) => {
                Some(format!("the transaction cannot be interpreted: {}", reason))
            },
            GetTxDetailsError::TxDeserializationError(e) => {
                Some(utxo_common::parse_failure_reason("the transaction", e))
            },
            GetTxDetailsError::InputTxDeserializationError(e) => {
                Some(utxo_common::parse_failure_reason("an input transaction", e))
            },
            _ => None,
        }
    }

    /// The error of a transaction looked up as an input: a parse failure is then the input's.
    pub(crate) fn into_input_error(self) -> Self {
        match self {
            GetTxDetailsError::TxDeserializationError(e) => GetTxDetailsError::InputTxDeserializationError(e),
            other => other,
        }
    }
}

impl<E: TxHistoryStorageError> From<UtxoRpcError> for GetTxDetailsError<E> {
    fn from(err: UtxoRpcError) -> Self { GetTxDetailsError::RpcError(err) }
}

impl<E: TxHistoryStorageError> From<E> for GetTxDetailsError<E> {
    fn from(err: E) -> Self { GetTxDetailsError::StorageError(err) }
}

impl<E: TxHistoryStorageError> From<serialization::Error> for GetTxDetailsError<E> {
    fn from(err: serialization::Error) -> Self { GetTxDetailsError::TxDeserializationError(err) }
}

impl<E: TxHistoryStorageError> From<ParseSlpScriptError> for GetTxDetailsError<E> {
    fn from(err: ParseSlpScriptError) -> Self { GetTxDetailsError::ParseSlpScriptError(err) }
}

impl<E: TxHistoryStorageError> From<UnexpectedDerivationMethod> for GetTxDetailsError<E> {
    fn from(err: UnexpectedDerivationMethod) -> Self { GetTxDetailsError::AddressDerivationError(err) }
}

impl AsRef<UtxoCoinFields> for BchCoin {
    fn as_ref(&self) -> &UtxoCoinFields { &self.utxo_arc }
}

pub async fn bch_coin_from_conf_and_params(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: BchActivationRequest,
    slp_addr_prefix: CashAddrPrefix,
    priv_key: &[u8],
) -> Result<BchCoin, String> {
    if params.bchd_urls.is_empty() && !params.allow_slp_unsafe_conf {
        return Err("Using empty bchd_urls is unsafe for SLP users!".into());
    }

    let coin = try_s!(bch_coin_from_conf_and_params_typed(ctx, ticker, conf, params, slp_addr_prefix, priv_key).await);
    Ok(coin)
}

/// [`bch_coin_from_conf_and_params`] without the SLP-safety rule and with the build error typed, so that the
/// `enable_bch_with_tokens` activation can tell a `swap_evidence_node` outside the node list (CRD ch.51 R100).
pub async fn bch_coin_from_conf_and_params_typed(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: BchActivationRequest,
    slp_addr_prefix: CashAddrPrefix,
    priv_key: &[u8],
) -> Result<BchCoin, MmError<crate::utxo::utxo_builder::UtxoCoinBuildError>> {
    let bchd_urls = params.bchd_urls;
    let allow_single_host = crate::swap_evidence::allow_single_host(ctx);
    record_single_bchd_host(ctx, ticker, &bchd_urls, allow_single_host);
    let slp_tokens_infos = Arc::new(Mutex::new(HashMap::new()));
    let constructor = {
        move |utxo_arc| BchCoin {
            utxo_arc,
            slp_addr_prefix: slp_addr_prefix.clone(),
            bchd_urls: bchd_urls.clone(),
            allow_single_host,
            slp_tokens_infos: slp_tokens_infos.clone(),
        }
    };

    let priv_key_policy = PrivKeyBuildPolicy::IguanaPrivKey(keys::Secret::from(priv_key));
    UtxoArcBuilder::new(ctx, ticker, conf, &params.utxo_params, priv_key_policy, constructor)
        .build()
        .await
}

/// Builds the BCH coin for `task::enable_bch` (CRD ch. 55 §55.8) with the requested key policy.
///
/// Unlike [`bch_coin_from_conf_and_params`] it does not decide the SLP-safety rule or stringify the error,
/// so the activation layer can map the failure classes onto its error set.
pub async fn bch_coin_from_conf_params_and_policy(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &BchActivationRequest,
    slp_addr_prefix: CashAddrPrefix,
    priv_key_policy: PrivKeyBuildPolicy,
) -> Result<BchCoin, MmError<crate::utxo::utxo_builder::UtxoCoinBuildError>> {
    let bchd_urls = params.bchd_urls.clone();
    let allow_single_host = crate::swap_evidence::allow_single_host(ctx);
    record_single_bchd_host(ctx, ticker, &bchd_urls, allow_single_host);
    let slp_tokens_infos = Arc::new(Mutex::new(HashMap::new()));
    let constructor = move |utxo_arc| BchCoin {
        utxo_arc,
        slp_addr_prefix: slp_addr_prefix.clone(),
        bchd_urls: bchd_urls.clone(),
        allow_single_host,
        slp_tokens_infos: slp_tokens_infos.clone(),
    };
    UtxoArcBuilder::new(ctx, ticker, conf, &params.utxo_params, priv_key_policy, constructor)
        .build()
        .await
}

impl BchCoin {
    /// The stored swap-evidence policy of an SLP token on this platform (CRD ch.51 R100): the platform's, but
    /// `Insufficient` when the validation servers (`bchd_urls`) have fewer than two distinct hosts, unless the
    /// single-host switch lets exactly one configured host serve.
    pub(crate) fn slp_swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        slp_policy_over(&self.utxo_arc.swap_evidence, &self.bchd_urls, self.allow_single_host)
    }
}

/// Decides once, at the activation of the BCH platform `ticker`, whether its SLP token reads are relaxed to a single
/// bchd host (the switch on and exactly one distinct configured `bchd_urls` host, [`single_bchd_host_policy`]), and
/// records the outcome apart from the Electrum-list outcome of the ticker, with one warning when relaxed. Returns it.
///
/// [`single_bchd_host_policy`]: crate::utxo::bchd_grpc::single_bchd_host_policy
fn record_single_bchd_host(ctx: &MmArc, ticker: &str, bchd_urls: &[String], allow_single_host: bool) -> bool {
    let relaxed = crate::utxo::bchd_grpc::single_bchd_host_policy(bchd_urls, allow_single_host).is_some();
    crate::swap_evidence::record_single_bchd_host_outcome(ctx, ticker, relaxed);
    relaxed
}

/// The policy of an SLP token whose platform holds `platform` and validates over `bchd_urls`.
///
/// With `allow_single_host` and exactly one distinct configured `bchd_urls` host, the token takes the platform's policy.
pub(crate) fn slp_policy_over(
    platform: &crate::SwapEvidencePolicy,
    bchd_urls: &[String],
    allow_single_host: bool,
) -> crate::SwapEvidencePolicy {
    if crate::utxo::bchd_grpc::single_bchd_host_policy(bchd_urls, allow_single_host).is_some() {
        return platform.clone();
    }
    let hosts = crate::swap_evidence::distinct_hosts(bchd_urls).len();
    if hosts < 2 {
        return crate::SwapEvidencePolicy::Insufficient { hosts };
    }
    platform.clone()
}

#[cfg(test)]
mod swap_evidence_tests {
    use super::*;
    use crate::SwapEvidencePolicy;

    fn urls(entries: &[&str]) -> Vec<String> { entries.iter().map(|e| (*e).to_owned()).collect() }

    /// CRD ch.51 R100: an SLP token takes the platform's policy, but is `Insufficient` when `bchd_urls` has fewer
    /// than two distinct hosts.
    #[test]
    fn an_slp_token_needs_two_bchd_hosts() {
        let platform = SwapEvidencePolicy::TwoNodes {
            hosts: urls(&["a.example", "b.example"]),
        };
        let one = slp_policy_over(
            &platform,
            &urls(&["https://bchd.example:8335", "https://bchd.example:8336"]),
            false,
        );
        assert_eq!(one, SwapEvidencePolicy::Insufficient { hosts: 1 });
        assert_eq!(
            slp_policy_over(&platform, &[], true),
            SwapEvidencePolicy::Insufficient { hosts: 0 }
        );
        let two = slp_policy_over(&platform, &urls(&["https://x.example", "https://y.example"]), false);
        assert_eq!(two, platform);
        // A trusted platform node does not rescue a single validation host.
        let trusted = SwapEvidencePolicy::Trusted {
            node: "a.example:50002".to_owned(),
        };
        assert_eq!(
            slp_policy_over(&trusted, &urls(&["https://bchd.example"]), false),
            SwapEvidencePolicy::Insufficient { hosts: 1 }
        );
    }

    /// The single-host switch: one distinct configured bchd host (two ports are one host) takes the platform's
    /// policy; off, it stays `Insufficient`; no host stays `Insufficient` either way.
    #[test]
    fn one_bchd_host_takes_the_platform_policy_when_the_switch_is_on() {
        let trusted = SwapEvidencePolicy::Trusted {
            node: "a.example:50002".to_owned(),
        };
        let one = urls(&["https://bchd.example:8335", "https://bchd.example:8336"]);
        assert_eq!(slp_policy_over(&trusted, &one, true), trusted);
        assert_eq!(
            slp_policy_over(&trusted, &one, false),
            SwapEvidencePolicy::Insufficient { hosts: 1 }
        );
        assert_eq!(slp_policy_over(&trusted, &[], true), SwapEvidencePolicy::Insufficient {
            hosts: 0
        });
    }

    /// The activation outcome of the bchd list: one distinct configured host with the switch on is recorded (and
    /// warned with the ticker only); two hosts, no host or the switch off record nothing and clear an earlier record.
    /// The record is kept apart from the Electrum-list record of the same ticker.
    #[test]
    fn one_bchd_host_is_recorded_apart_from_the_electrum_list() {
        use crate::swap_evidence::{record_single_host_outcome, single_bchd_host_relaxed, single_bchd_host_warning,
                                   single_host_relaxed};

        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new().into_mm_arc();
        let one = urls(&["https://bchd.example:8335", "https://BCHD.example:8336"]);
        let two = urls(&["https://bchd.example:8335", "https://other.example:8335"]);
        assert!(!single_bchd_host_relaxed(&ctx, "BCH"));

        assert!(record_single_bchd_host(&ctx, "BCH", &one, true));
        assert!(single_bchd_host_relaxed(&ctx, "BCH"));
        assert!(!single_bchd_host_relaxed(&ctx, "OTHER"));
        // the bchd record does not touch the Electrum-list record of the ticker
        assert!(!single_host_relaxed(&ctx, "BCH"));

        let text = single_bchd_host_warning("BCH");
        assert_eq!(
            text,
            "BCH: SLP token reads relaxed to a single bchd host (swap_evidence_allow_single_host)"
        );
        assert!(!text.contains("example") && !text.contains("://"), "{text}");

        // two hosts, no host or the switch off: no record, and an earlier one is cleared
        assert!(!record_single_bchd_host(&ctx, "BCH", &two, true));
        assert!(!single_bchd_host_relaxed(&ctx, "BCH"));
        assert!(record_single_bchd_host(&ctx, "BCH", &one, true));
        assert!(!record_single_bchd_host(&ctx, "BCH", &one, false));
        assert!(!single_bchd_host_relaxed(&ctx, "BCH"));
        assert!(!record_single_bchd_host(&ctx, "BCH", &[], true));
        assert!(!single_bchd_host_relaxed(&ctx, "BCH"));

        // the Electrum-list record of the same ticker is unaffected by the bchd outcome either way
        record_single_host_outcome(&ctx, "BCH", true);
        assert!(!record_single_bchd_host(&ctx, "BCH", &two, true));
        assert!(single_host_relaxed(&ctx, "BCH"));
        assert!(record_single_bchd_host(&ctx, "BCH", &one, true));
        assert!(single_host_relaxed(&ctx, "BCH"));
        record_single_host_outcome(&ctx, "BCH", false);
        assert!(single_bchd_host_relaxed(&ctx, "BCH"));
    }
}

impl BchActivationRequest {
    /// Whether the request lets the coin be built without SLP validation servers.
    pub fn has_unsafe_slp_configuration(&self) -> bool { self.bchd_urls.is_empty() && !self.allow_slp_unsafe_conf }
}

#[derive(Debug)]
pub enum BchActivationError {
    CoinInitError(String),
    TokenConfIsNotFound {
        token: String,
    },
    TokenCoinProtocolParseError {
        token: String,
        error: json::Error,
    },
    TokenCoinProtocolIsNotSlp {
        token: String,
        protocol: CoinProtocol,
    },
    TokenPlatformCoinIsInvalidInConf {
        token: String,
        expected_platform: String,
        actual_platform: String,
    },
    RpcError(UtxoRpcError),
    SlpPrefixParseError(String),
}

impl From<UtxoRpcError> for BchActivationError {
    fn from(e: UtxoRpcError) -> Self { BchActivationError::RpcError(e) }
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxBroadcastOps for BchCoin {
    async fn broadcast_tx(&self, tx: &UtxoTx) -> Result<H256Json, MmError<BroadcastTxErr>> {
        utxo_common::broadcast_tx(self, tx).await
    }
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoTxGenerationOps for BchCoin {
    async fn get_tx_fee(&self) -> UtxoRpcResult<ActualTxFee> { utxo_common::get_tx_fee(&self.utxo_arc).await }

    async fn calc_interest_if_required(
        &self,
        unsigned: TransactionInputSigner,
        data: AdditionalTxData,
        my_script_pub: Bytes,
    ) -> UtxoRpcResult<(TransactionInputSigner, AdditionalTxData)> {
        utxo_common::calc_interest_if_required(self, unsigned, data, my_script_pub).await
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
impl GetUtxoListOps for BchCoin {
    async fn get_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)> {
        let (bch_unspents, recently_spent) = self.bch_unspents_for_spend(address).await?;
        Ok((bch_unspents.standard, recently_spent))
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
        let (unspents, recently_spent) = utxo_common::get_all_unspent_ordered_list(self, address).await?;
        Ok((MatureUnspentList::new_mature(unspents), recently_spent))
    }
}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoCommonOps for BchCoin {
    async fn get_htlc_spend_fee(&self, tx_size: u64) -> UtxoRpcResult<u64> {
        utxo_common::get_htlc_spend_fee(self, tx_size).await
    }

    /// The SLP tokens of BCH send from BCH's own address and keep their places in BCH's ledger.
    fn chain_ledger_scope(&self) -> crate::utxo::chain_room::LedgerScope {
        crate::utxo::chain_room::LedgerScope::platform(&self.as_ref().conf.ticker, true)
    }

    fn addresses_from_script(&self, script: &Script) -> Result<Vec<Address>, String> {
        utxo_common::addresses_from_script(self, script)
    }

    fn denominate_satoshis(&self, satoshi: i64) -> f64 { utxo_common::denominate_satoshis(&self.utxo_arc, satoshi) }

    fn my_public_key(&self) -> Result<&Public, MmError<UnexpectedDerivationMethod>> {
        utxo_common::my_public_key(self.as_ref())
    }

    fn address_from_str(&self, address: &str) -> Result<Address, String> {
        utxo_common::checked_address_from_str(self, address)
    }

    async fn get_current_mtp(&self) -> UtxoRpcResult<u32> { utxo_common::get_current_mtp(&self.utxo_arc).await }

    fn is_unspent_mature(&self, output: &RpcTransaction) -> bool {
        utxo_common::is_unspent_mature(self.utxo_arc.conf.mature_confirmations, output)
    }

    async fn calc_interest_of_tx(&self, tx: &UtxoTx, input_transactions: &mut HistoryUtxoTxMap) -> UtxoRpcResult<u64> {
        utxo_common::calc_interest_of_tx(self, tx, input_transactions).await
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
        redeem_script: Bytes,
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
        let fut = async move { utxo_common::get_verbose_transactions_from_cache_or_rpc(&selfi.utxo_arc, tx_ids).await };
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
        utxo_common::p2sh_tx_locktime(self, &self.utxo_arc.conf.ticker, htlc_locktime).await
    }

    fn addr_format(&self) -> &UtxoAddressFormat { utxo_common::addr_format(self) }

    fn addr_format_for_standard_scripts(&self) -> UtxoAddressFormat {
        utxo_common::addr_format_for_standard_scripts(self)
    }

    fn address_from_pubkey(&self, pubkey: &Public) -> Address {
        let conf = &self.utxo_arc.conf;
        let addr_format = self.addr_format().clone();
        utxo_common::address_from_pubkey(
            pubkey,
            conf.pub_addr_prefix,
            conf.pub_t_addr_prefix,
            conf.checksum_type,
            conf.bech32_hrp.clone(),
            addr_format,
        )
    }
}

#[async_trait]
impl SwapOps for BchCoin {
    fn send_taker_fee(&self, dex_fee: &DexFee, fee_addr: &[u8], _uuid: &[u8]) -> TransactionFut {
        utxo_common::send_taker_fee(self.clone(), dex_fee, fee_addr)
    }

    async fn send_taker_fee_saved_first(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
        _uuid: &[u8],
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(utxo_common::send_taker_fee_saved_first(self.clone(), dex_fee, fee_addr, save).await)
    }

    async fn broadcast_saved_taker_fee(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        Some(utxo_common::broadcast_saved_taker_fee(self, tx_bytes).await)
    }

    fn saves_payment_before_broadcast(&self) -> bool { crate::utxo::payment_dead::saves_payments(self.as_ref()) }

    async fn send_payment_saved_first(
        &self,
        payment: &crate::saved_payment::SwapPaymentArgs,
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        if !crate::utxo::payment_dead::saves_payments(self.as_ref()) {
            return None;
        }
        Some(utxo_common::send_payment_saved_first(self.clone(), payment, save).await)
    }

    async fn broadcast_saved_payment(&self, tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        if !crate::utxo::payment_dead::saves_payments(self.as_ref()) {
            return None;
        }
        Some(utxo_common::broadcast_saved_payment(self, tx_bytes).await)
    }

    async fn is_saved_payment_dead(
        &self,
        tx_bytes: &[u8],
        payment: &crate::saved_payment::SwapPaymentArgs,
    ) -> Result<bool, String> {
        utxo_common::is_saved_payment_dead(self.as_ref(), &self.swap_evidence_policy(), tx_bytes, payment).await
    }

    fn send_maker_payment(
        &self,
        time_lock: u32,
        maker_pub: &[u8],
        taker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_maker_payment(self.clone(), time_lock, maker_pub, taker_pub, secret_hash, amount)
    }

    fn send_taker_payment(
        &self,
        time_lock: u32,
        taker_pub: &[u8],
        maker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_taker_payment(self.clone(), time_lock, taker_pub, maker_pub, secret_hash, amount)
    }

    fn send_maker_spends_taker_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_maker_spends_taker_payment(
            self.clone(),
            taker_payment_tx,
            time_lock,
            taker_pub,
            secret,
            htlc_privkey,
        )
    }

    fn send_taker_spends_maker_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_taker_spends_maker_payment(
            self.clone(),
            maker_payment_tx,
            time_lock,
            maker_pub,
            secret,
            htlc_privkey,
        )
    }

    fn send_taker_refunds_payment(
        &self,
        taker_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_taker_refunds_payment(self.clone(), taker_tx, time_lock, maker_pub, secret_hash, htlc_privkey)
    }

    fn send_maker_refunds_payment(
        &self,
        maker_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::send_maker_refunds_payment(self.clone(), maker_tx, time_lock, taker_pub, secret_hash, htlc_privkey)
    }

    /// CRD ch.51 §51.6L R138: the claim is a UTXO-based transaction.
    fn claim_is_utxo_transaction(&self) -> bool { true }

    fn legacy_htlc_spend_is_covered(&self) -> bool { true }

    async fn rebroadcast_recorded_spend(&self, tx_hex: &[u8]) -> crate::broadcast_watch::RecordedRebroadcast {
        crate::broadcast_watch::rebroadcast_over(&self.as_ref().rpc_client, tx_hex.to_vec()).await
    }

    fn validate_fee(&self, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
        let tx = match args.fee_tx {
            TransactionEnum::UtxoTx(tx) => tx.clone(),
            _ => panic!(),
        };
        utxo_common::validate_fee(
            self.clone(),
            tx,
            utxo_common::DEFAULT_FEE_VOUT,
            args.expected_sender,
            args.dex_fee,
            args.min_block_number,
            args.fee_addr,
        )
    }

    fn validate_maker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        utxo_common::validate_maker_payment(self, input, &self.swap_evidence_policy())
    }

    fn validate_taker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send> {
        utxo_common::validate_taker_payment(self, input, &self.swap_evidence_policy())
    }

    fn check_if_my_payment_sent(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        _search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        utxo_common::check_if_my_payment_sent(
            self.clone(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            &self.swap_evidence_policy(),
        )
    }

    async fn search_for_swap_tx_spend_my(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        utxo_common::search_for_swap_tx_spend_my(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            utxo_common::DEFAULT_SWAP_VOUT,
            search_from_block,
        )
        .await
    }

    async fn search_for_swap_tx_spend_my_on_every_server(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
    ) -> Option<FoundSwapTxSpend> {
        utxo_common::search_for_swap_tx_spend_my_on_every_server(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            utxo_common::DEFAULT_SWAP_VOUT,
        )
        .await
    }

    async fn search_for_swap_tx_spend_other(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        utxo_common::search_for_swap_tx_spend_other(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            tx,
            utxo_common::DEFAULT_SWAP_VOUT,
            search_from_block,
        )
        .await
    }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        utxo_common::extract_secret(secret_hash, spend_tx)
    }

    fn can_refund_htlc(&self, locktime: u64) -> Box<dyn Future<Item = CanRefundHtlc, Error = String> + Send + '_> {
        let policy = self.swap_evidence_policy();
        Box::new(
            async move { utxo_common::can_refund_htlc(self, locktime, &policy).await }
                .boxed()
                .map_err(|e| ERRL!("{}", e))
                .compat(),
        )
    }

    /// CRD ch.39 R39.5.13 for the UTXO family of ch.51 R88 item 3: a refund the node rejected as non-final
    /// goes back to the refund gate until the leg's refund deadline.
    fn retriable_refund_rejection(&self, rejection: &str) -> Option<String> {
        utxo_common::non_final_rejection(rejection)
    }

    fn negotiate_swap_contract_addr(
        &self,
        _other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        Ok(None)
    }

    fn get_htlc_key_pair(&self) -> Option<KeyPair> { utxo_common::get_htlc_key_pair(self) }

    fn own_signing_key_pair(&self) -> Option<KeyPair> { utxo_common::own_signing_key_pair(self) }

    fn swap_key_disagreement(&self, _node_pubkey: &Public) -> Option<crate::SwapKeyDisagreement> {
        utxo_common::swap_key_disagreement(self)
    }
}

// The watcher methods of the family (CRD ch.09 §9.10A); the family opts in to watching when the coin holds its
// private key (CRD ch.09 §9.10B B1).
#[async_trait]
impl WatcherOps for BchCoin {
    fn is_supported_by_watchers(&self) -> bool { utxo_common::watcher_opts_in(self.as_ref()) }

    fn watcher_validate_taker_fee(
        &self,
        input: crate::WatcherValidateTakerFeeInput,
    ) -> Box<dyn Future<Item = crate::WatcherAnswer<()>, Error = String> + Send> {
        utxo_common::watcher_validate_taker_fee(self.clone(), input)
    }

    fn watcher_validate_taker_payment(
        &self,
        input: crate::WatcherValidatePaymentInput,
    ) -> Box<dyn Future<Item = crate::WatcherAnswer<TransactionEnum>, Error = String> + Send> {
        utxo_common::watcher_validate_taker_payment(self.clone(), self.swap_evidence_policy(), input)
    }

    fn create_maker_payment_spend_preimage(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_unique_data: &[u8],
    ) -> TransactionFut {
        utxo_common::create_maker_payment_spend_preimage(
            self.clone(),
            maker_payment_tx,
            time_lock,
            maker_pub,
            secret_hash,
            htlc_privkey,
        )
    }

    fn create_taker_payment_refund_preimage(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        _swap_unique_data: &[u8],
    ) -> TransactionFut {
        utxo_common::create_taker_payment_refund_preimage(
            self.clone(),
            taker_payment_tx,
            time_lock,
            maker_pub,
            secret_hash,
            htlc_privkey,
        )
    }

    fn watcher_insert_secret_into_claim(&self, claim_template: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, String> {
        utxo_common::watcher_insert_secret_into_claim(claim_template, secret)
    }

    async fn watcher_search_for_swap_tx_spend(
        &self,
        input: crate::WatcherSearchForSwapTxSpendInput<'_>,
    ) -> Result<crate::WatcherSpendSearch, String> {
        utxo_common::watcher_search_for_taker_payment_spend(self.as_ref(), &self.swap_evidence_policy(), input).await
    }

    async fn watcher_fetch_maker_payment(
        &self,
        maker_payment_hash: [u8; 32],
    ) -> Result<crate::WatcherAnswer<TransactionEnum>, String> {
        utxo_common::watcher_fetch_maker_payment(self.as_ref(), maker_payment_hash).await
    }

    async fn watcher_search_for_maker_payment_spend(
        &self,
        input: crate::WatcherSearchMakerPaymentSpendInput<'_>,
    ) -> Result<crate::WatcherSpendSearch, String> {
        utxo_common::watcher_search_for_maker_payment_spend(self.as_ref(), &self.swap_evidence_policy(), input).await
    }

    async fn watcher_tx_index(&self) -> crate::WatcherTxIndex { utxo_common::watcher_tx_index(self.as_ref()).await }
}

fn total_unspent_value<'a>(unspents: impl IntoIterator<Item = &'a UnspentInfo>) -> u64 {
    unspents.into_iter().fold(0, |cur, unspent| cur + unspent.value)
}

impl MarketCoinOps for BchCoin {
    fn ticker(&self) -> &str { &self.utxo_arc.conf.ticker }

    fn my_address(&self) -> Result<String, String> { utxo_common::my_address(self) }

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>> {
        let pubkey = utxo_common::my_public_key(self.as_ref())?;
        Ok(pubkey.to_string())
    }

    fn sign_message_hash(&self, message: &str) -> Option<[u8; 32]> {
        utxo_common::sign_message_hash(self.as_ref(), message)
    }

    fn sign_message(&self, message: &str) -> SignatureResult<String> {
        utxo_common::sign_message(self.as_ref(), message)
    }

    fn verify_message(&self, signature_base64: &str, message: &str, address: &str) -> VerificationResult<bool> {
        utxo_common::verify_message(self, signature_base64, message, address)
    }

    fn my_balance(&self) -> BalanceFut<CoinBalance> {
        let coin = self.clone();
        let fut = async move {
            let my_address = coin.as_ref().derivation_method.iguana_or_err().mm_err(Into::into)?;
            let bch_unspents = coin.bch_unspents_for_display(my_address).await.mm_err(Into::into)?;
            Ok(bch_unspents.platform_balance(coin.as_ref().decimals))
        };
        Box::new(fut.boxed().compat())
    }

    fn base_coin_balance(&self) -> BalanceFut<BigDecimal> { utxo_common::base_coin_balance(self) }

    fn platform_ticker(&self) -> &str { self.ticker() }

    #[inline(always)]
    fn send_raw_tx(&self, tx: &str) -> Box<dyn Future<Item = String, Error = String> + Send> {
        utxo_common::send_raw_tx_promoting_withdraw(&self.utxo_arc, tx)
    }

    #[inline(always)]
    fn send_raw_tx_bytes(&self, tx: &[u8]) -> Box<dyn Future<Item = String, Error = String> + Send> {
        utxo_common::send_raw_tx_bytes_promoting_withdraw(&self.utxo_arc, tx)
    }

    fn wait_for_confirmations(
        &self,
        tx: &[u8],
        confirmations: u64,
        requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        utxo_common::wait_for_confirmations(
            &self.utxo_arc,
            tx,
            confirmations,
            requires_nota,
            wait_until,
            check_every,
            &self.swap_evidence_policy(),
        )
    }

    fn wait_for_tx_spend(
        &self,
        transaction: &[u8],
        wait_until: u64,
        from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        utxo_common::wait_for_output_spend(
            &self.utxo_arc,
            transaction,
            utxo_common::DEFAULT_SWAP_VOUT,
            from_block,
            wait_until,
            &self.swap_evidence_policy(),
        )
    }

    fn tx_enum_from_bytes(&self, bytes: &[u8]) -> Result<TransactionEnum, String> {
        utxo_common::tx_enum_from_bytes(self.as_ref(), bytes)
    }

    fn daemon_read_deferred(&self) -> bool { self.as_ref().rpc_client.daemon_read_deferred() }

    fn current_block(&self) -> Box<dyn Future<Item = u64, Error = String> + Send> {
        utxo_common::current_block(&self.utxo_arc)
    }

    fn display_priv_key(&self) -> Result<String, String> { utxo_common::display_priv_key(&self.utxo_arc) }

    fn min_tx_amount(&self) -> BigDecimal { utxo_common::min_tx_amount(self.as_ref()) }

    fn min_trading_vol(&self) -> MmNumber { utxo_common::min_trading_vol(self.as_ref()) }

    fn sign_raw_tx(&self, args: &SignRawTransactionRequest) -> RawTransactionFut {
        Box::new(utxo_common::sign_raw_tx(self.clone(), args.clone()).boxed().compat())
    }
}

#[async_trait]
impl UtxoStandardOps for BchCoin {
    async fn tx_details_by_hash(
        &self,
        hash: &[u8],
        input_transactions: &mut HistoryUtxoTxMap,
    ) -> Result<TransactionDetails, utxo_common::TxDetailsByHashError> {
        utxo_common::tx_details_by_hash(self, hash, input_transactions).await
    }

    async fn request_tx_history(&self, metrics: MetricsArc) -> RequestTxHistoryResult {
        utxo_common::request_tx_history(self, metrics).await
    }

    async fn update_kmd_rewards(
        &self,
        tx_details: &mut TransactionDetails,
        input_transactions: &mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<()> {
        utxo_common::update_kmd_rewards(self, tx_details, input_transactions).await
    }
}

#[async_trait]
impl MmCoin for BchCoin {
    fn is_asset_chain(&self) -> bool { utxo_common::is_asset_chain(&self.utxo_arc) }

    fn no_local_swap_key(&self) -> bool { utxo_common::no_local_swap_key(self) }

    fn chain_disagreement(&self) -> Option<String> { crate::utxo::electrum_chain_disagreement(&self.utxo_arc) }

    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        crate::swap_evidence::effective_policy(crate::swap_evidence::SwapFamily::Bch, &self.utxo_arc.swap_evidence)
    }

    async fn swap_evidence_ready(&self) -> Result<(), String> {
        utxo_common::swap_evidence_ready(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            crate::swap_evidence::ReadyMode::Strict,
        )
        .await
    }

    async fn swap_evidence_ready_for_pause(&self) -> Result<(), String> {
        utxo_common::swap_evidence_ready(
            &self.utxo_arc,
            &self.swap_evidence_policy(),
            crate::swap_evidence::ReadyMode::Pause,
        )
        .await
    }

    /// The room of the wallet's chain of unconfirmed transactions (`crate::utxo::chain_room`).
    async fn unconfirmed_chain_room(&self, request: crate::ChainRoomRequest) -> Result<(), crate::ChainRoomRefusal> {
        crate::utxo::chain_room::swap_chain_room(self, &self.chain_ledger_scope(), &request).await
    }

    async fn unconfirmed_chain_rooms(
        &self,
        asks: Vec<crate::ChainRoomAsk>,
        locked: BigDecimal,
    ) -> crate::ChainRoomJudgement {
        crate::utxo::chain_room::judge::judge_chain_rooms(self, &self.chain_ledger_scope(), &asks, &locked).await
    }

    async fn unconfirmed_chain_changed(&self, last: crate::ChainRoomState) -> bool {
        crate::utxo::chain_room::judge::chain_changed(&self.utxo_arc, &self.chain_ledger_scope(), &last).await
    }

    fn reserve_chain_places(&self, uuid: crate::SwapKey, places: u32) {
        crate::utxo::chain_room::reserve_chain_places(&self.utxo_arc, self.ticker(), uuid, places)
    }

    fn release_chain_place(&self, uuid: &crate::SwapKey) { self.utxo_arc.chain_places.release_one(uuid, self.ticker()) }

    fn release_chain_places(&self, uuid: &crate::SwapKey) {
        self.utxo_arc.chain_places.release_all(uuid, self.ticker())
    }

    fn get_raw_transaction(&self, req: RawTransactionRequest) -> RawTransactionFut {
        Box::new(utxo_common::get_raw_transaction(&self.utxo_arc, req).boxed().compat())
    }

    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut {
        Box::new(utxo_common::withdraw(self.clone(), req).boxed().compat())
    }

    fn decimals(&self) -> u8 { utxo_common::decimals(&self.utxo_arc) }

    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String> {
        utxo_common::convert_to_address(self, from, to_address_format)
    }

    fn validate_address(&self, address: &str) -> ValidateAddressResult { utxo_common::validate_address(self, address) }

    fn process_history_loop(&self, ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send> {
        Box::new(
            utxo_common::process_history_loop(self.clone(), ctx)
                .map(|_| Ok(()))
                .boxed()
                .compat(),
        )
    }

    fn history_sync_status(&self) -> HistorySyncState { utxo_common::history_sync_status(&self.utxo_arc) }

    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send> {
        utxo_common::get_trade_fee(self.clone())
    }

    async fn get_sender_trade_fee(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        utxo_common::get_sender_trade_fee(self, value, stage).await
    }

    async fn spend_safe_amount(&self) -> MmResult<Option<MmNumber>, SpendSafeAmountError> {
        utxo_common::spend_safe_amount(self).await
    }

    fn claim_fee_limit_applies(&self, node_multiple: u64) -> bool {
        utxo_common::claim_fee_multiple(self.as_ref(), node_multiple).is_some()
    }

    async fn claim_fee_limit(&self, node_multiple: u64) -> MmResult<Option<ClaimFeeLimit>, SpendSafeAmountError> {
        utxo_common::claim_fee_limit(self, node_multiple).await
    }

    fn get_receiver_trade_fee(&self, _stage: FeeApproxStage) -> TradePreimageFut<TradeFee> {
        utxo_common::get_receiver_trade_fee(self.clone())
    }

    async fn get_fee_to_send_taker_fee(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        utxo_common::get_fee_to_send_taker_fee(self, dex_fee_amount, stage).await
    }

    fn required_confirmations(&self) -> u64 { utxo_common::required_confirmations(&self.utxo_arc) }

    fn requires_notarization(&self) -> bool { utxo_common::requires_notarization(&self.utxo_arc) }

    fn set_required_confirmations(&self, confirmations: u64) {
        utxo_common::set_required_confirmations(&self.utxo_arc, confirmations)
    }

    fn set_requires_notarization(&self, requires_nota: bool) {
        utxo_common::set_requires_notarization(&self.utxo_arc, requires_nota)
    }

    fn swap_contract_address(&self) -> Option<BytesJson> { utxo_common::swap_contract_address() }

    fn mature_confirmations(&self) -> Option<u32> { Some(self.utxo_arc.conf.mature_confirmations) }

    fn coin_protocol_info(&self) -> Vec<u8> { utxo_common::coin_protocol_info(self) }

    fn is_coin_protocol_supported(&self, info: &Option<Vec<u8>>) -> bool {
        utxo_common::is_coin_protocol_supported(self, info)
    }

    fn required_counterparty_capabilities(&self) -> Vec<&'static str> {
        utxo_common::required_counterparty_capabilities(self)
    }
}

// testnet
#[cfg(test)]
pub fn tbch_coin_for_test() -> BchCoin {
    use common::block_on;
    use crypto::privkey::key_pair_from_seed;
    use mm2_core::mm_ctx::MmCtxBuilder;

    let ctx = MmCtxBuilder::default().into_mm_arc();
    let keypair = key_pair_from_seed("BCH SLP test").unwrap();

    let conf = json!({"coin":"BCH","pubtype":0,"p2shtype":5,"mm2":1,"fork_id":"0x40","protocol":{"type":"UTXO"}, "sign_message_prefix": "Bitcoin Signed Message:\n",
         "address_format":{"format":"cashaddress","network":"bchtest"}});
    let req = json!({
        "method": "electrum",
        "coin": "BCH",
        "servers": [{"url":"blackie.c3-soft.com:60001"},{"url":"testnet.imaginary.cash:50001"},{"url":"tbch.loping.net:60001"},{"url":"bitcoin-cash.devmole.eu:5001"}],
        "bchd_urls": ["https://bchd-testnet.electroncash.de:18335"],
        "allow_slp_unsafe_conf": false,
    });

    let params = BchActivationRequest::from_legacy_req(&req).unwrap();
    block_on(bch_coin_from_conf_and_params(
        &ctx,
        "BCH",
        &conf,
        params,
        CashAddrPrefix::SlpTest,
        &*keypair.private().secret,
    ))
    .unwrap()
}

// mainnet
#[cfg(test)]
pub fn bch_coin_for_test() -> BchCoin {
    use common::block_on;
    use crypto::privkey::key_pair_from_seed;
    use mm2_core::mm_ctx::MmCtxBuilder;

    let ctx = MmCtxBuilder::default().into_mm_arc();
    let keypair = key_pair_from_seed("BCH SLP test").unwrap();

    let conf = json!({"coin":"BCH","pubtype":0,"p2shtype":5,"mm2":1,"fork_id":"0x40","protocol":{"type":"UTXO"},
         "address_format":{"format":"cashaddress","network":"bitcoincash"}});
    let req = json!({
        "method": "electrum",
        "coin": "BCH",
        "servers": [{"url":"electrum1.cipig.net:10055"},{"url":"electrum2.cipig.net:10055"},{"url":"cashnode.bch.ninja:50001"}],
        "bchd_urls": [],
        "allow_slp_unsafe_conf": true,
    });

    let params = BchActivationRequest::from_legacy_req(&req).unwrap();
    block_on(bch_coin_from_conf_and_params(
        &ctx,
        "BCH",
        &conf,
        params,
        CashAddrPrefix::SimpleLedger,
        &*keypair.private().secret,
    ))
    .unwrap()
}

/// A BCH coin over an unconnected native client: it does not touch the network, so tests that read
/// transactions only from the storage cache stay deterministic.
#[cfg(test)]
pub(crate) fn bch_coin_without_network_for_test() -> BchCoin {
    use super::rpc_clients::NativeClientImpl;
    use super::utxo_tests::utxo_coin_fields_for_test;

    let client = UtxoRpcClientEnum::Native(NativeClient(Arc::new(NativeClientImpl::default())));
    let mut fields = utxo_coin_fields_for_test(client, None, false);
    fields.conf.ticker = "BCH".to_owned();
    BchCoin {
        utxo_arc: UtxoArc::new(fields),
        slp_addr_prefix: CashAddrPrefix::SlpTest,
        bchd_urls: vec![],
        allow_single_host: false,
        slp_tokens_infos: Arc::new(Mutex::new(HashMap::new())),
    }
}

/// A BCH coin over `fields`, for tests of the swap reads of the BCH family.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn bch_coin_over_fields_for_test(fields: UtxoCoinFields) -> BchCoin {
    BchCoin {
        utxo_arc: UtxoArc::new(fields),
        slp_addr_prefix: CashAddrPrefix::SlpTest,
        bchd_urls: vec![],
        allow_single_host: false,
        slp_tokens_infos: Arc::new(Mutex::new(HashMap::new())),
    }
}

/// A BCH coin over `fields` that validates SLP tokens over `bchd_urls`, for tests of the SLP swap reads.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn bch_coin_over_fields_and_bchd_for_test(fields: UtxoCoinFields, bchd_urls: &[&str]) -> BchCoin {
    BchCoin {
        bchd_urls: bchd_urls.iter().map(|url| (*url).to_owned()).collect(),
        ..bch_coin_over_fields_for_test(fields)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod bch_tests {
    use super::*;
    use crate::sql_tx_history_storage::SqliteTxHistoryStorage;
    use crate::{TransactionType, TxFeeDetails};
    use common::block_on;

    fn init_storage_for(ticker: &str) -> impl TxHistoryStorage {
        let storage = SqliteTxHistoryStorage::in_memory();
        block_on(storage.init(ticker)).unwrap();
        storage
    }

    /// The log lines about an output whose transaction cannot be read, or has no outputs, name the transaction by its
    /// id and do not quote its bytes.
    #[test]
    fn the_log_lines_about_undetermined_outputs_name_the_transaction_by_its_id() {
        use super::super::rpc_clients::UnspentConfirmation;
        use crate::eth::alloy_compat::transport::test_support::{captured_log_lines_of_this_thread, install_log_capture};
        use chain::{OutPoint, TransactionInput};
        use mocktopus::mocking::{MockResult, Mockable};

        let no_outputs = UtxoTx {
            inputs: vec![TransactionInput {
                previous_output: OutPoint::default(),
                script_sig: vec![7; 40].into(),
                sequence: 0,
                script_witness: vec![],
            }],
            ..UtxoTx::default()
        };
        let id_of = |first: u8| {
            let mut id = [0x11; 32];
            id[0] = first;
            H256Json::from(id)
        };
        let cases = [
            ("Failed to deserialize prev_tx", id_of(1), vec![0xab; 40]),
            ("Prev_tx", id_of(2), serialize(&no_outputs).take()),
        ];
        let listed: HashMap<H256Json, VerboseTransactionFrom> = cases
            .iter()
            .map(|(_, id, bytes)| {
                let tx =
                    json!({"hex": hex::encode(bytes), "txid": id, "version": 1, "locktime": 0, "vin": [], "vout": []});
                (*id, VerboseTransactionFrom::Rpc(json::from_value(tx).unwrap()))
            })
            .collect();
        let unspents: Vec<UnspentInfo> = cases
            .iter()
            .map(|(_, id, _)| UnspentInfo {
                outpoint: OutPoint {
                    hash: H256::from(id.0).reversed(),
                    index: 1,
                },
                value: 1000,
                height: Some(1),
                confirmation: UnspentConfirmation::Confirmed,
            })
            .collect();
        BchCoin::get_verbose_transactions_from_cache_or_rpc
            .mock_safe(move |_, _| MockResult::Return(Box::new(futures01::future::ok(listed.clone()))));
        let capturing = install_log_capture();

        let sorted = block_on(bch_coin_without_network_for_test().utxos_into_bch_unspents(unspents.clone())).unwrap();

        assert_eq!(sorted.undetermined, unspents);
        let lines = captured_log_lines_of_this_thread();
        for (start, id, bytes) in cases {
            let named = format!("{start} {id:02x} ");
            assert_eq!(
                lines.iter().filter(|line| line.contains(&named)).count(),
                usize::from(capturing)
            );
            assert!(!lines.iter().any(|line| line.contains(&hex::encode(&bytes))));
        }
    }

    #[test]
    #[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
    fn test_get_slp_genesis_params() {
        let coin = tbch_coin_for_test();
        let token_id = "bb309e48930671582bea508f9a1d9b491e49b69be3d6f372dc08da2ac6e90eb7".into();
        let storage = init_storage_for(coin.ticker());

        let slp_params = block_on(coin.get_slp_genesis_params(token_id, &storage)).unwrap();
        assert_eq!("USDF", slp_params.token_ticker);
        assert_eq!(4, slp_params.decimals[0]);
    }

    #[test]
    #[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
    fn test_plain_bch_tx_details() {
        let coin = tbch_coin_for_test();
        let storage = init_storage_for(coin.ticker());

        let hash = "a8dcc3c6776e93e7bd21fb81551e853447c55e2d8ac141b418583bc8095ce390".into();
        let tx = block_on(coin.tx_from_storage_or_rpc(&hash, &storage)).unwrap();

        let details = block_on(coin.bch_tx_details(&hash, &tx, None, &storage)).unwrap();
        let expected_total: BigDecimal = "0.11407782".parse().unwrap();
        assert_eq!(expected_total, details.total_amount);

        let expected_received: BigDecimal = "0.11405301".parse().unwrap();
        assert_eq!(expected_received, details.received_by_me);

        let expected_spent: BigDecimal = "0.11407782".parse().unwrap();
        assert_eq!(expected_spent, details.spent_by_me);

        let expected_balance_change: BigDecimal = "-0.00002481".parse().unwrap();
        assert_eq!(expected_balance_change, details.my_balance_change);

        let expected_from = vec!["bchtest:qzx0llpyp8gxxsmad25twksqnwd62xm3lsnnczzt66".to_owned()];
        assert_eq!(expected_from, details.from);

        let expected_to = vec![
            "bchtest:qrhdt5adye8lc68upfj9fctfdgcd3aq9hctf8ft6md".to_owned(),
            "bchtest:qzx0llpyp8gxxsmad25twksqnwd62xm3lsnnczzt66".to_owned(),
        ];
        assert_eq!(expected_to, details.to);

        let expected_internal_id = BytesJson::from("a8dcc3c6776e93e7bd21fb81551e853447c55e2d8ac141b418583bc8095ce390");
        assert_eq!(expected_internal_id, details.internal_id);

        let expected_fee = Some(TxFeeDetails::Utxo(UtxoFeeDetails {
            coin: Some("BCH".into()),
            amount: "0.00001481".parse().unwrap(),
        }));
        assert_eq!(expected_fee, details.fee_details);

        assert_eq!(coin.ticker(), details.coin);
    }

    #[test]
    #[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
    fn test_slp_tx_details() {
        let coin = tbch_coin_for_test();
        let storage = init_storage_for(coin.ticker());

        let hash = "a8dcc3c6776e93e7bd21fb81551e853447c55e2d8ac141b418583bc8095ce390".into();
        let tx = block_on(coin.tx_from_storage_or_rpc(&hash, &storage)).unwrap();

        let slp_details = parse_slp_script(&tx.outputs[0].script_pubkey).unwrap();

        let slp_tx_details = block_on(coin.slp_tx_details(&tx, slp_details.transaction, None, None, &storage)).unwrap();

        let expected_total: BigDecimal = "6.2974".parse().unwrap();
        assert_eq!(expected_total, slp_tx_details.total_amount);

        let expected_spent: BigDecimal = "6.2974".parse().unwrap();
        assert_eq!(expected_spent, slp_tx_details.spent_by_me);

        let expected_received: BigDecimal = "5.2974".parse().unwrap();
        assert_eq!(expected_received, slp_tx_details.received_by_me);

        let expected_balance_change = BigDecimal::from(-1i32);
        assert_eq!(expected_balance_change, slp_tx_details.my_balance_change);

        let expected_from = vec!["slptest:qzx0llpyp8gxxsmad25twksqnwd62xm3lsg8lecug8".to_owned()];
        assert_eq!(expected_from, slp_tx_details.from);

        let expected_to = vec![
            "slptest:qrhdt5adye8lc68upfj9fctfdgcd3aq9hcsaqj3dfs".to_owned(),
            "slptest:qzx0llpyp8gxxsmad25twksqnwd62xm3lsg8lecug8".to_owned(),
        ];
        assert_eq!(expected_to, slp_tx_details.to);

        let expected_tx_type =
            TransactionType::TokenTransfer("bb309e48930671582bea508f9a1d9b491e49b69be3d6f372dc08da2ac6e90eb7".into());
        assert_eq!(expected_tx_type, slp_tx_details.transaction_type);

        assert_eq!(coin.ticker(), slp_tx_details.coin);
    }

    /// A transaction that spends `index` of the transaction `prev_tx_hash` (internal byte order) and
    /// has `outputs` outputs. It always has an input, so that it also deserializes unambiguously
    /// when it has no outputs.
    fn tx_spending(prev_tx_hash: H256, index: u32, outputs: usize) -> UtxoTx {
        use chain::{OutPoint, TransactionInput, TransactionOutput};

        let mut tx = UtxoTx::default();
        tx.inputs.push(TransactionInput {
            previous_output: OutPoint {
                hash: prev_tx_hash,
                index,
            },
            script_sig: vec![].into(),
            sequence: 0,
            script_witness: vec![],
        });
        for _ in 0..outputs {
            tx.outputs.push(TransactionOutput {
                value: 1,
                script_pubkey: vec![0x6a].into(),
            });
        }
        tx
    }

    fn cache_tx(storage: &impl TxHistoryStorage, coin: &BchCoin, tx: &UtxoTx) -> H256Json {
        let hash: H256Json = tx.hash().reversed().into();
        let key = BytesJson::new(hash.0.to_vec());
        let bytes = BytesJson::new(serialization::serialize(tx).take());
        block_on(storage.add_tx_to_cache(coin.ticker(), &key, &bytes)).unwrap();
        hash
    }

    fn assert_malformed<T: std::fmt::Debug, E: TxHistoryStorageError>(
        result: Result<T, MmError<GetTxDetailsError<E>>>,
        expected_in_message: &str,
    ) {
        match result.unwrap_err().into_inner() {
            GetTxDetailsError::MalformedTransaction(msg) => {
                assert!(msg.contains(expected_in_message), "unexpected message: {}", msg)
            },
            other => panic!("expected MalformedTransaction, got {:?}", other),
        }
    }

    #[test]
    fn bch_tx_details_without_outputs_is_an_error() {
        let coin = bch_coin_without_network_for_test();
        let storage = init_storage_for(coin.ticker());

        let no_outputs = tx_spending(H256::from([7; 32]), 0, 0);
        assert!(no_outputs.outputs.is_empty());
        let hash = cache_tx(&storage, &coin, &no_outputs);

        // The details builder itself.
        assert_malformed(
            block_on(coin.bch_tx_details(&hash, &no_outputs, None, &storage)),
            "has no outputs",
        );
        // The history entry point, with the transaction read back from the cache.
        assert_malformed(
            block_on(coin.transaction_details_with_token_transfers(&hash, None, &storage)),
            "has no outputs",
        );
    }

    #[test]
    fn bch_tx_details_prev_output_index_out_of_range_is_an_error() {
        let coin = bch_coin_without_network_for_test();
        let storage = init_storage_for(coin.ticker());

        let prev_tx = tx_spending(H256::from([8; 32]), 0, 1);
        let prev_hash = cache_tx(&storage, &coin, &prev_tx);
        // Output 3 of a transaction that has only one output.
        let spending = tx_spending(prev_tx.hash(), 3, 1);
        let hash = cache_tx(&storage, &coin, &spending);
        assert_eq!(prev_hash, prev_tx.hash().reversed().into());

        assert_malformed(
            block_on(coin.bch_tx_details(&hash, &spending, None, &storage)),
            "output 3 of transaction",
        );
        assert_malformed(
            block_on(coin.transaction_details_with_token_transfers(&hash, None, &storage)),
            "output 3 of transaction",
        );
    }

    #[test]
    fn slp_tx_details_with_a_genesis_without_outputs_is_an_error() {
        let coin = bch_coin_without_network_for_test();
        let storage = init_storage_for(coin.ticker());

        let genesis = tx_spending(H256::from([9; 32]), 0, 0);
        cache_tx(&storage, &coin, &genesis);
        let slp_tx = SlpTransaction::Send {
            token_id: genesis.hash().reversed(),
            amounts: vec![1],
        };
        let spending = tx_spending(H256::from([10; 32]), 0, 2);

        assert_malformed(
            block_on(coin.slp_tx_details(&spending, slp_tx, None, None, &storage)),
            "has no outputs",
        );
    }

    #[test]
    fn slp_genesis_without_decimals_is_an_error() {
        use super::bch_coin_ops::slp_decimals;

        let token_id = H256::from([11; 32]);
        assert_malformed(
            slp_decimals::<<SqliteTxHistoryStorage as TxHistoryStorage>::Error>(&[], &token_id),
            "no decimals",
        );
        assert_eq!(
            slp_decimals::<<SqliteTxHistoryStorage as TxHistoryStorage>::Error>(&[4], &token_id).unwrap(),
            4
        );
    }

    #[test]
    #[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
    fn test_sign_message() {
        let coin = tbch_coin_for_test();
        let signature = coin.sign_message("test").unwrap();
        assert_eq!(
            signature,
            "ILuePKMsycXwJiNDOT7Zb7TfIlUW7Iq+5ylKd15AK72vGVYXbnf7Gj9Lk9MFV+6Ub955j7MiAkp0wQjvuIoRPPA="
        );
    }

    #[test]
    #[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_verify_message() {
        let coin = tbch_coin_for_test();
        let is_valid = coin
            .verify_message(
                "ILuePKMsycXwJiNDOT7Zb7TfIlUW7Iq+5ylKd15AK72vGVYXbnf7Gj9Lk9MFV+6Ub955j7MiAkp0wQjvuIoRPPA=",
                "test",
                "bchtest:qzx0llpyp8gxxsmad25twksqnwd62xm3lsnnczzt66",
            )
            .unwrap();
        assert!(is_valid);
    }
}
