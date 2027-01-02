use super::{CoinBalance, HistorySyncState, MarketCoinOps, MmCoin, RawTransactionFut, RawTransactionRequest, SwapOps,
            TradeFee, TransactionEnum, TransactionFut};
use crate::claim_fee_limit::ClaimFeeLimit;
use crate::KeptTransactionState;
use crate::LegacyClaimant;
use crate::PaymentRebroadcast;
use crate::SpendSafeAmountError;
use crate::{BalanceFut, ClaimGasStep, DexFee, FeeApproxStage, FoundSwapTxSpend, HtlcPaymentCheck,
            NegotiateSwapContractAddrErr, SignatureResult, TradePreimageFut, TradePreimageResult, TradePreimageValue,
            UnexpectedDerivationMethod, ValidateAddressResult, ValidateFeeArgs, ValidatePaymentInput,
            VerificationResult, WatcherOps, WithdrawFut, WithdrawRequest};
use async_trait::async_trait;
use bigdecimal::BigDecimal;
use common::mm_number::MmNumber;
use futures01::Future;
use keys::KeyPair;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use mocktopus::macros::*;
use rpc::v1::types::Bytes as BytesJson;
use serde_json::Value as Json;

/// Dummy coin struct used in tests which functions are unimplemented but then mocked
/// in specific test to emulate the required behaviour
#[derive(Clone, Debug)]
pub struct TestCoin {
    ticker: String,
}

impl Default for TestCoin {
    fn default() -> Self { TestCoin { ticker: "test".into() } }
}

impl TestCoin {
    pub fn new(ticker: &str) -> TestCoin { TestCoin { ticker: ticker.into() } }
}

#[mockable]
#[allow(forgetting_references, forgetting_copy_types, invalid_reference_casting)]
impl MarketCoinOps for TestCoin {
    fn ticker(&self) -> &str { &self.ticker }

    fn my_address(&self) -> Result<String, String> { unimplemented!() }

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>> { unimplemented!() }

    fn sign_message_hash(&self, _message: &str) -> Option<[u8; 32]> { unimplemented!() }

    fn sign_message(&self, _message: &str) -> SignatureResult<String> { unimplemented!() }

    fn verify_message(&self, _signature: &str, _message: &str, _address: &str) -> VerificationResult<bool> {
        unimplemented!()
    }

    fn my_balance(&self) -> BalanceFut<CoinBalance> { unimplemented!() }

    fn base_coin_balance(&self) -> BalanceFut<BigDecimal> { unimplemented!() }

    fn platform_ticker(&self) -> &str { &self.ticker }

    /// Receives raw transaction bytes in hexadecimal format as input and returns tx hash in hexadecimal format
    fn send_raw_tx(&self, tx: &str) -> Box<dyn Future<Item = String, Error = String> + Send> { unimplemented!() }

    fn send_raw_tx_bytes(&self, tx: &[u8]) -> Box<dyn Future<Item = String, Error = String> + Send> { unimplemented!() }

    fn wait_for_confirmations(
        &self,
        tx: &[u8],
        confirmations: u64,
        requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        unimplemented!()
    }

    fn wait_for_tx_spend(
        &self,
        transaction: &[u8],
        wait_until: u64,
        from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    fn tx_enum_from_bytes(&self, bytes: &[u8]) -> Result<TransactionEnum, String> {
        Err("TestCoin cannot read transactions".to_owned())
    }

    fn current_block(&self) -> Box<dyn Future<Item = u64, Error = String> + Send> { unimplemented!() }

    fn display_priv_key(&self) -> Result<String, String> { unimplemented!() }

    fn min_tx_amount(&self) -> BigDecimal { unimplemented!() }

    fn min_trading_vol(&self) -> MmNumber { MmNumber::from("0.00777") }
}

#[async_trait]
#[mockable]
#[allow(forgetting_references, forgetting_copy_types, invalid_reference_casting)]
impl SwapOps for TestCoin {
    fn send_taker_fee(&self, _dex_fee: &DexFee, _fee_addr: &[u8], _uuid: &[u8]) -> TransactionFut { unimplemented!() }

    async fn send_taker_fee_saved_first(
        &self,
        _dex_fee: &DexFee,
        _fee_addr: &[u8],
        _uuid: &[u8],
        _save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, crate::TransactionErr>> {
        None
    }

    async fn broadcast_saved_taker_fee(
        &self,
        _tx_bytes: &[u8],
    ) -> Option<Result<TransactionEnum, crate::TransactionErr>> {
        None
    }

    fn saves_payment_before_broadcast(&self) -> bool { false }

    async fn send_payment_saved_first(
        &self,
        _payment: &crate::saved_payment::SwapPaymentArgs,
        _save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, crate::TransactionErr>> {
        None
    }

    async fn broadcast_saved_payment(
        &self,
        _tx_bytes: &[u8],
    ) -> Option<Result<TransactionEnum, crate::TransactionErr>> {
        None
    }

    async fn is_saved_payment_dead(
        &self,
        _tx_bytes: &[u8],
        _payment: &crate::saved_payment::SwapPaymentArgs,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn send_maker_payment(
        &self,
        time_lock: u32,
        maker_pub: &[u8],
        taker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    fn send_taker_payment(
        &self,
        time_lock: u32,
        taker_pub: &[u8],
        maker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    fn send_maker_spends_taker_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    fn send_taker_spends_maker_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    // The trait default, listed so a test can mock it (CRD ch.51 R130 item 10).
    fn send_legacy_claim_at_gas_step(
        &self,
        claimant: LegacyClaimant,
        payment_tx: &[u8],
        time_lock: u32,
        other_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
        step: ClaimGasStep,
    ) -> TransactionFut {
        match claimant {
            LegacyClaimant::Maker => self.send_maker_spends_taker_payment(
                payment_tx,
                time_lock,
                other_pub,
                secret,
                htlc_privkey,
                swap_contract_address,
            ),
            LegacyClaimant::Taker => self.send_taker_spends_maker_payment(
                payment_tx,
                time_lock,
                other_pub,
                secret,
                htlc_privkey,
                swap_contract_address,
            ),
        }
    }

    // The trait default, listed so a test can mock it.
    fn legacy_claim_gas_limit(&self, step: ClaimGasStep) -> Option<u64> { None }

    // The trait default, listed so a test can mock it (CRD ch.51 R138).
    fn claim_is_utxo_transaction(&self) -> bool { false }

    // The trait default, listed so a test can mock it (plan legacy-claim-finality-and-fee-raise, part 3).
    fn raises_pending_claim_fee(&self) -> bool { false }

    // The trait default, listed so a test can mock it.
    async fn replace_pending_legacy_claim(&self, claim: crate::PendingClaimReplacement<'_>) -> crate::ClaimReplacement {
        crate::ClaimReplacement::NotSent("the coin does not replace a pending claim".to_owned())
    }

    // The trait default, listed so a test can mock it.
    fn claim_expiry_bound_secs(&self) -> Option<u64> { None }

    // The trait default, listed so a test can mock it.
    fn recorded_refund_blocks_until_ms(&self, tx_hex: &[u8], now_ms: u64) -> Option<u64> { None }

    fn send_taker_refunds_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    fn send_maker_refunds_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        unimplemented!()
    }

    fn validate_fee(&self, _args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send> {
        unimplemented!()
    }

    fn validate_maker_payment(
        &self,
        _input: ValidatePaymentInput,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        unimplemented!()
    }

    fn validate_taker_payment(
        &self,
        _input: ValidatePaymentInput,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        unimplemented!()
    }

    fn check_if_my_payment_sent(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        unimplemented!()
    }

    // The trait default, listed so a test can mock it.
    fn check_if_my_payment_sent_after_failed_send(
        &self,
        failed_tx: &TransactionEnum,
        time_lock: u32,
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Option<Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send>> {
        None
    }

    // The trait default, listed so a test can mock it.
    async fn rebroadcast_payment_after_failed_send(
        &self,
        kept_tx: &TransactionEnum,
        time_lock: u32,
        secret_hash: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> Option<PaymentRebroadcast> {
        None
    }

    // The trait default, listed so a test can mock it.
    fn read_kept_transaction(
        &self,
        kept_tx: &TransactionEnum,
    ) -> Option<Box<dyn Future<Item = KeptTransactionState, Error = String> + Send>> {
        None
    }

    // The trait default, listed so a test can mock it.
    async fn rebroadcast_kept_transaction(
        &self,
        kept_tx: &TransactionEnum,
        kind: crate::KeptTransactionKind,
    ) -> Option<PaymentRebroadcast> {
        None
    }

    async fn search_for_swap_tx_spend_my(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        unimplemented!()
    }

    async fn search_for_swap_tx_spend_my_on_every_server(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
    ) -> Option<FoundSwapTxSpend> {
        None
    }

    async fn search_for_swap_tx_spend_other(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        unimplemented!()
    }

    async fn check_payment_pays_htlc(
        &self,
        _time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        _secret_hash: &[u8],
        _payment_tx: &[u8],
    ) -> Result<HtlcPaymentCheck, String> {
        Ok(HtlcPaymentCheck::Pays)
    }

    fn htlc_detection_progress(
        &self,
        _time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        _secret_hash: &[u8],
    ) -> Option<String> {
        None
    }

    fn spend_search_progress(
        &self,
        _time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        _secret_hash: &[u8],
    ) -> Option<String> {
        None
    }

    fn htlc_key_is_random_per_swap(&self) -> bool { false }

    fn payment_id_is_new_per_swap(&self) -> bool { false }

    async fn ensure_own_payment_watchable(&self) -> Result<(), String> { Ok(()) }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> { unimplemented!() }

    // The coin's own extraction without the secret-hash rule, so a test sees what the swap machine's check does.
    async fn extract_secret_from_spend(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        self.extract_secret(secret_hash, spend_tx)
    }

    // As the default of the trait does, but on the stub coin so that a test can script the gate of a payment.
    async fn can_refund_htlc_of_payment(
        &self,
        _payment_tx: &[u8],
        _secret_hash: &[u8],
        locktime: u64,
    ) -> Result<crate::CanRefundHtlc, String> {
        futures::compat::Future01CompatExt::compat(self.can_refund_htlc(locktime)).await
    }

    fn can_refund_htlc(
        &self,
        locktime: u64,
    ) -> Box<dyn Future<Item = crate::CanRefundHtlc, Error = String> + Send + '_> {
        let now = common::now_ms() / 1000;
        let result = if now > locktime {
            crate::CanRefundHtlc::CanRefundNow
        } else {
            crate::CanRefundHtlc::HaveToWait(locktime - now + 1)
        };
        Box::new(futures01::future::ok(result))
    }

    fn retriable_refund_rejection(&self, rejection: &str) -> Option<String> { None }

    /// Not covered unless a test mocks it, so that a test can stand in for a covered coin (CRD ch.51 R114).
    fn legacy_htlc_spend_is_covered(&self) -> bool { false }

    /// No read before the maker's refund unless a test mocks it, so that a test can stand in for an EVM coin (CRD
    /// ch.51, status note of 2026-12-19 after R118, item 4).
    fn reads_own_refund_before_refund_send(&self) -> bool { false }

    /// No refund by the chain unless a test mocks it, so that a test can stand in for a Tendermint coin (CRD ch.18,
    /// status note of 2026-12-29 after D18.11.3, item 2).
    fn refunds_own_payment_by_chain(&self) -> bool { false }

    fn chain_refund_poll_secs(&self) -> f64 { 5. }

    async fn look_at_own_payment_for_chain_refund(
        &self,
        _payment_tx: &[u8],
        _secret_hash: &[u8],
    ) -> Result<crate::OwnPaymentLook, String> {
        Err("the test coin does not refund by the chain unless mocked".into())
    }

    async fn rebroadcast_recorded_spend(&self, tx_hex: &[u8]) -> crate::broadcast_watch::RecordedRebroadcast {
        crate::broadcast_watch::RecordedRebroadcast::Unknown("the test coin broadcasts nothing unless mocked".into())
    }

    fn refund_gate_closed_note(
        &self,
        locktime: u64,
    ) -> Box<dyn Future<Item = Option<String>, Error = String> + Send + '_> {
        Box::new(futures01::future::ok(None))
    }

    fn negotiate_swap_contract_addr(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        unimplemented!()
    }

    fn negotiate_swap_contract_addr_as_taker(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        unimplemented!()
    }

    fn get_htlc_key_pair(&self) -> Option<KeyPair> { unimplemented!() }

    fn own_signing_key_pair(&self) -> Option<KeyPair> { None }

    fn swap_key_disagreement(&self, _node_pubkey: &keys::Public) -> Option<crate::SwapKeyDisagreement> { None }

    fn derives_swap_htlc_key(&self) -> bool { false }

    fn derive_swap_htlc_key_pair(&self, _swap_unique_input: &[u8]) -> Result<KeyPair, String> { unimplemented!() }
}

#[async_trait]
impl WatcherOps for TestCoin {}

#[async_trait]
#[mockable]
#[allow(forgetting_references, forgetting_copy_types, invalid_reference_casting)]
impl MmCoin for TestCoin {
    fn is_asset_chain(&self) -> bool { unimplemented!() }

    /// A test double holds its key; a test that needs a coin without one mocks this.
    fn no_local_swap_key(&self) -> bool { false }

    /// A test double has two nodes for swap evidence (CRD ch.51 R100); a test that needs another policy mocks this.
    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        crate::SwapEvidencePolicy::TwoNodes {
            hosts: vec!["a.test".to_owned(), "b.test".to_owned()],
        }
    }

    /// A test double is ready for a swap (maintainer decision of 2026-11-25/26 under CRD ch.51 R100); a test that needs
    /// another answer mocks this.
    async fn swap_evidence_ready(&self) -> Result<(), String> { Ok(()) }

    async fn swap_evidence_ready_for_pause(&self) -> Result<(), String> { self.swap_evidence_ready().await }

    /// A test double has room in its chain of unconfirmed transactions; a test that needs another answer mocks this.
    async fn unconfirmed_chain_room(&self, _request: crate::ChainRoomRequest) -> Result<(), crate::ChainRoomRefusal> {
        Ok(())
    }

    async fn unconfirmed_chain_rooms(
        &self,
        asks: Vec<crate::ChainRoomAsk>,
        _locked: BigDecimal,
    ) -> crate::ChainRoomJudgement {
        crate::ChainRoomJudgement::room_for_all(asks.len())
    }

    async fn unconfirmed_chain_changed(&self, _last: crate::ChainRoomState) -> bool { false }

    /// A test double has no unconfirmed change; a test that needs some mocks this.
    async fn own_unconfirmed_change(&self) -> BigDecimal { BigDecimal::from(0) }

    fn reserve_chain_places(&self, _uuid: crate::SwapKey, _places: u32) {}

    fn release_chain_place(&self, _uuid: &crate::SwapKey) {}

    fn release_chain_places(&self, _uuid: &crate::SwapKey) {}

    fn get_raw_transaction(&self, _req: RawTransactionRequest) -> RawTransactionFut { unimplemented!() }

    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut { unimplemented!() }

    // The refusals of the swap and order code show amounts at the coin's decimals; a test that does not mock
    // `decimals` gets more places than any figure of those tests has, so that their shown figures are the exact ones.
    fn decimals(&self) -> u8 { 64 }

    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String> { unimplemented!() }

    fn validate_address(&self, address: &str) -> ValidateAddressResult { unimplemented!() }

    fn process_history_loop(&self, ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send> { unimplemented!() }

    fn history_sync_status(&self) -> HistorySyncState { unimplemented!() }

    /// Get fee to be paid per 1 swap transaction
    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send> { unimplemented!() }

    async fn get_sender_trade_fee(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        unimplemented!()
    }

    async fn spend_safe_amount(&self) -> MmResult<Option<MmNumber>, SpendSafeAmountError> { Ok(None) }

    fn claim_fee_limit_applies(&self, node_multiple: u64) -> bool { false }

    async fn claim_fee_limit(&self, node_multiple: u64) -> MmResult<Option<ClaimFeeLimit>, SpendSafeAmountError> {
        Ok(None)
    }

    fn get_receiver_trade_fee(&self, stage: FeeApproxStage) -> TradePreimageFut<TradeFee> { unimplemented!() }

    async fn get_fee_to_send_taker_fee(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        unimplemented!()
    }

    fn required_confirmations(&self) -> u64 { 1 }

    fn requires_notarization(&self) -> bool { false }

    fn set_required_confirmations(&self, _confirmations: u64) { unimplemented!() }

    fn set_requires_notarization(&self, _requires_nota: bool) { unimplemented!() }

    fn swap_contract_address(&self) -> Option<BytesJson> { unimplemented!() }

    fn mature_confirmations(&self) -> Option<u32> { unimplemented!() }

    fn coin_protocol_info(&self) -> Vec<u8> { Vec::new() }

    fn is_coin_protocol_supported(&self, _info: &Option<Vec<u8>>) -> bool { true }

    fn required_counterparty_capabilities(&self) -> Vec<&'static str> { Vec::new() }

    fn burn_pubkey(&self) -> Vec<u8> { Vec::new() }

    fn should_burn_directly(&self) -> bool { false }

    fn should_burn_dex_fee(&self) -> bool { false }
}
