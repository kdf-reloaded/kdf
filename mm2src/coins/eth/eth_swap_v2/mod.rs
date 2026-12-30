//! # Purpose
//! Cross-cutting EVM helpers shared by the maker, taker, and NFT V2
//! swap modules: protocol-side enums, ABI shape descriptors, on-chain
//! polling primitives, and tx-shape validators.
//!
//! # Public exports
//! - [`EthPaymentType`], [`PaymentMethod`] — protocol-side enums passed
//!   to gas-table lookups and contract dispatchers.
//! - [`SpendTxSearchParams`] — argument bag for [`EthCoin::find_transaction_hash_by_event`].
//! - [`PrepareTxDataError`], [`ValidatePaymentV2Err`] — error taxonomies.
//! - [`ZERO_VALUE`] — sentinel for "value is encoded in calldata, not msg.value".
//! - [`validate_from_to_addresses`], [`extract_id_from_tx_data`] — free helpers.
//!
//! # Invariants
//! - [`EthPaymentType::as_str`] returns the literal solidity field
//!   name (`makerPayments` / `takerPayments`); changing these strings
//!   breaks ABI dispatch.
//! - [`ZERO_VALUE`] is consumed by the eth_*_swap_v2 modules and by
//!   the NFT swap_v2 module; renaming requires updating all call sites.

use crate::eth::abi::{Contract, Token};
use crate::eth::eth_logs_window::REORG_MARGIN_BLOCKS;
use crate::eth::eth_stale_nonce::{recorded_tx_answers, RecordedTxAnswer};
use crate::eth::legacy_tx::{Action, SignedTransaction as SignedEthTx};
use crate::eth::{decode_contract_call, signed_tx_from_alloy_tx, EthCoin, EthCoinType, Log, Transaction, TransactionErr};
use crate::saved_fee::answer_means_already_known;
use crate::{CoinsContext, FailedBroadcastKind, FindPaymentSpendError, MarketCoinOps, TransactionEnum};
use bigdecimal::BigDecimal;
use common::executor::Timer;
use common::log::{debug, info, warn};
use common::now_ms;
use derive_more::Display;
use ethereum_types::{Address, H256, U256};
use futures::compat::Future01CompatExt;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::{MmError, MmResult};
use num_traits::Signed;
use std::future::Future;

pub(crate) mod eth_maker_swap_v2;
pub(crate) mod eth_taker_swap_v2;
pub(crate) mod nft_swap_v2;
#[cfg(test)] mod v2_swap_send_tests;

// Protocol-side enums and constants ----------------------------------------

/// Used by V2 contract calls where the asset amount is carried inside
/// the calldata rather than as `msg.value`. Passing `0` for `msg.value`
/// in those calls is intentional, not a bug.
pub(crate) const ZERO_VALUE: u32 = 0;

/// Which side of the swap a payment originates from.
///
/// Selects between the `makerPayments` and `takerPayments` mapping in
/// the V2 swap contract.
pub enum EthPaymentType {
    MakerPayments,
    TakerPayments,
}

impl EthPaymentType {
    /// Returns the solidity-side field name. The string is consumed
    /// by ABI lookups so it must match the contract verbatim.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            EthPaymentType::MakerPayments => "makerPayments",
            EthPaymentType::TakerPayments => "takerPayments",
        }
    }
}

/// Which on-chain entrypoint a particular call is targeting.
///
/// The four variants map 1:1 to the V2 swap contract's user-facing
/// methods and are used as a key into the per-protocol gas tables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaymentMethod {
    Send,
    Spend,
    RefundTimelock,
    RefundSecret,
}

// Error taxonomies ---------------------------------------------------------

/// Failure mode returned by [`validate_from_to_addresses`].
#[derive(Debug, Display)]
pub(crate) enum ValidatePaymentV2Err {
    WrongPaymentTx(String),
}

/// Failure modes raised while preparing or decoding contract calldata.
#[derive(Debug, Display)]
pub(crate) enum PrepareTxDataError {
    #[display(fmt = "ABI error: {}", _0)]
    ABIError(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
    #[display(fmt = "Invalid data error: {}", _0)]
    InvalidData(String),
}

impl From<crate::eth::abi::AbiError> for PrepareTxDataError {
    fn from(err: crate::eth::abi::AbiError) -> Self { PrepareTxDataError::ABIError(err.to_string()) }
}

// Sends that spend or refund a swap payment --------------------------------

/// The signed transaction that `err`, the error of a send whose broadcast no asked node took, keeps. An error raised
/// before a transaction was signed keeps none.
fn kept_broadcast_tx(err: &TransactionErr) -> Option<SignedEthTx> {
    let kept = match err {
        TransactionErr::BroadcastFailed { tx, .. } => tx,
        TransactionErr::FeeCapBelowBaseFee {
            tx: Some(tx),
            broadcast: Some(_),
            ..
        } => tx,
        TransactionErr::FeeCapBelowBaseFee { .. } | TransactionErr::TxRecoverable(..) | TransactionErr::Plain(_) => {
            return None
        },
    };
    match kept {
        TransactionEnum::SignedEthTx(tx) => Some(tx.clone()),
        _ => None,
    }
}

/// The outcome of `sent`, the send of a version-two swap transaction that spends or refunds a swap payment (CRD ch.51
/// R27a item 3). Such a transaction is signed once, at one nonce, so a node that has a transaction of the same hash
/// has this one:
///
/// - an error that keeps the signed transaction and says that a node already has it (the kind
///   [`FailedBroadcastKind::NodeAlreadyHasIt`], or a text that [`answer_means_already_known`] accepts) counts as sent;
/// - after any other error that keeps the signed transaction, `look` is asked once for its hash, and a transaction it
///   shows counts as sent;
/// - every other error, and an error after which `look` does not show the transaction, is returned as it is.
async fn v2_swap_send_outcome<Look, LookFut>(
    sent: Result<SignedEthTx, TransactionErr>,
    look: Look,
) -> Result<SignedEthTx, TransactionErr>
where
    Look: FnOnce(H256) -> LookFut,
    LookFut: Future<Output = bool>,
{
    let err = match sent {
        Ok(tx) => return Ok(tx),
        Err(err) => err,
    };
    let Some(kept) = kept_broadcast_tx(&err) else {
        return Err(err);
    };
    let already_known = err.failed_broadcast_kind() == Some(FailedBroadcastKind::NodeAlreadyHasIt)
        || answer_means_already_known(&err.get_plain_text_format());
    if already_known || look(kept.tx_hash()).await {
        return Ok(kept);
    }
    Err(err)
}

impl EthCoin {
    /// Signs and sends the call `data` to the swap contract `contract` with the gas limit `gas_limit` and no value:
    /// a version-two claim or refund of a swap payment, or the approve that moves the taker funding into the taker
    /// payment ([`EthCoin::taker_payment_approve`]). The send is [`EthCoin::sign_and_send_transaction`]; its
    /// outcome follows CRD ch.51 R27a item 3 ([`v2_swap_send_outcome`]), the look asking the nodes of the coin
    /// ([`EthCoin::v2_swap_tx_shown`]). A failed send that counts as sent is then handled as a broadcast a node took
    /// ([`EthCoin::handle_v2_swap_send_as_taken`]).
    ///
    /// # Errors
    ///
    /// The error of the send, unchanged, unless it counts as sent as stated above.
    pub(crate) async fn send_v2_swap_spend(
        &self,
        contract: Address,
        data: Vec<u8>,
        gas_limit: u64,
    ) -> Result<SignedEthTx, TransactionErr> {
        let sent = self
            .sign_and_send_transaction(
                U256::from(ZERO_VALUE),
                Action::Call(contract),
                data,
                U256::from(gas_limit),
            )
            .compat()
            .await;
        let taken = sent.is_ok();
        let outcome = v2_swap_send_outcome(sent, |hash| self.v2_swap_tx_shown(hash)).await;
        if let (false, Ok(counted)) = (taken, &outcome) {
            self.handle_v2_swap_send_as_taken(counted);
        }
        outcome
    }

    /// Handles `counted`, the transaction of a failed send that counts as sent (CRD ch.51 R27a item 3), as the send
    /// path handles a broadcast a node took (CRD ch.35 R35.1.12 and its status notes): where the coin guards a stale
    /// nonce, its nonce and its hash are recorded as those of an accepted broadcast of the coin's address
    /// ([`crate::eth::AcceptedNonces::record`]), and the look after the send is started for it, once per transaction
    /// ([`EthCoin::start_look_for_kept_send`], which starts the look of an accepted send). Nothing is recorded when
    /// the node is gone.
    fn handle_v2_swap_send_as_taken(&self, counted: &SignedEthTx) {
        if self.guards_stale_nonce() {
            if let Some(coins_ctx) = MmArc::from_weak(&self.ctx).and_then(|ctx| CoinsContext::from_ctx(&ctx).ok()) {
                let (chain, addr) = (self.nonce_chain(), self.my_address);
                coins_ctx
                    .evm_accepted_nonces
                    .record(&chain, addr, counted.nonce, counted.tx_hash());
            }
        }
        self.start_look_for_kept_send(counted);
    }

    /// Whether a node of the coin returns the transaction `hash`, waiting or mined (`eth_getTransactionByHash`). The
    /// nodes asked are those a send of the coin is broadcast to ([`EthCoin::nonce_readers`]), each once, at the same
    /// time ([`recorded_tx_answers`]). A node that gives no answer does not show it.
    async fn v2_swap_tx_shown(&self, hash: H256) -> bool {
        let readers = self.nonce_readers();
        recorded_tx_answers(&readers.nodes, hash)
            .await
            .iter()
            .any(|node| node.answer == RecordedTxAnswer::Returned)
    }
}

// On-chain polling helpers -------------------------------------------------

/// Argument bag for [`EthCoin::find_transaction_hash_by_event`].
///
/// Bundles the contract address, event name, ABI handle, expected
/// `swap_id`, and the polling parameters into one struct so that the
/// search function keeps a stable signature as the search criteria
/// evolve.
pub(crate) struct SpendTxSearchParams<'a> {
    pub(crate) swap_contract_address: Address,
    pub(crate) event_name: &'a str,
    pub(crate) abi_contract: &'a Contract,
    pub(crate) swap_id: &'a [u8; 32],
    pub(crate) from_block: u64,
    pub(crate) wait_until: u64,
    pub(crate) check_every: f64,
}

/// The fixed reason of a spend search whose read failed.
const SPEND_READ_FAILED: &str = "the read for the spend of the payment failed";

/// The error of a spend search whose read failed: an undetermined `Transport` error with a fixed text.
pub(crate) fn spend_read_failed() -> FindPaymentSpendError {
    FindPaymentSpendError::Transport(crate::swap_evidence::undetermined(SPEND_READ_FAILED, &[]))
}

/// Predicate matching an event whose first 32 bytes equal the given
/// `swap_id`. Pulled out so the scanning loop reads as one
/// declarative check instead of an inline closure.
fn event_matches_swap_id(event: &Log, swap_id: &[u8; 32]) -> bool {
    event.data.0.len() >= 32 && &event.data.0[..32] == swap_id
}

impl EthCoin {
    /// Polls the chain in fixed-size block windows until an event
    /// carrying the supplied `swap_id` shows up, then returns the
    /// transaction hash that emitted it.
    ///
    /// Honours `wait_until` (UNIX seconds) as a hard deadline. Each
    /// iteration sleeps `check_every` seconds before re-polling.
    /// A block-fetch or event-fetch failure ends the call at once with
    /// an undetermined `Transport` error (see
    /// [`crate::swap_evidence::undetermined`]); the node's error text
    /// goes to the debug log only. `Timeout` is answered only when the
    /// last read of the call was answered, so a window in which reads
    /// failed is never taken for "no spend".
    ///
    /// The 32-byte `swap_id` is assumed to be the first 32 bytes of
    /// the event data — this matches the V2 swap contract's emitted
    /// events.
    pub(crate) async fn find_transaction_hash_by_event(
        &self,
        params: SpendTxSearchParams<'_>,
    ) -> MmResult<H256, FindPaymentSpendError> {
        // CRD ch.17 R17.8.3: the first block that no poll has scanned yet. A poll starts here and moves it past
        // every window it scanned without error, but never higher than `REORG_MARGIN_BLOCKS` below the tip it
        // saw, so the newest blocks are scanned again by the next poll.
        // The cursor goes back to `params.from_block` at most once per `cursor_reset_every_ms`, after a poll that
        // reached the tip without the event: a node that lagged behind the tip can answer a window above its head
        // as empty, and the window is then searched again within that time.
        let mut cursor = params.from_block;
        let mut last_reset_ms = now_ms();
        'polls: loop {
            let now_secs = now_ms() / 1000;
            if now_secs > params.wait_until {
                return MmError::err(FindPaymentSpendError::Timeout {
                    wait_until: params.wait_until,
                    now: now_secs,
                });
            }

            let current_block = match self.current_block().compat().await {
                Ok(block) => block,
                Err(e) => {
                    debug!("Error getting block number: {}", e);
                    return MmError::err(spend_read_failed());
                },
            };

            let cursor_cap = current_block.saturating_sub(REORG_MARGIN_BLOCKS - 1);
            let mut window_start = cursor;
            while window_start <= current_block {
                let window_end = self.log_window_end(window_start, current_block);

                let events = match self
                    .events_from_block(
                        params.swap_contract_address,
                        params.event_name,
                        window_start,
                        Some(window_end),
                        params.abi_contract,
                    )
                    .await
                {
                    Ok(events) => events,
                    Err(e) => {
                        debug!(
                            "Error getting {} events from {} to {} block: {}",
                            params.event_name, window_start, window_end, e
                        );
                        return MmError::err(spend_read_failed());
                    },
                };

                if let Some(matched) = events.into_iter().find(|ev| event_matches_swap_id(ev, params.swap_id)) {
                    match matched.transaction_hash {
                        Some(hash) => return Ok(hash),
                        None => {
                            // The window is not passed by the cursor: the next poll searches it again.
                            warn!(
                                "[{}] a {} event of the swap in blocks {} to {} carries no transaction hash; \
                                 the window is searched again",
                                self.ticker(),
                                params.event_name,
                                window_start,
                                window_end
                            );
                            Timer::sleep(params.check_every).await;
                            continue 'polls;
                        },
                    }
                }

                cursor = cursor.max(window_end.saturating_add(1).min(cursor_cap));
                window_start = window_end + 1;
            }

            let now = now_ms();
            if now.saturating_sub(last_reset_ms) >= self.logs_window.cursor_reset_every_ms() {
                cursor = params.from_block;
                last_reset_ms = now;
            }
            Timer::sleep(params.check_every).await;
        }
    }

    /// Polls `eth_getTransactionByHash` until the node reports the tx,
    /// or until `wait_until` (UNIX seconds) passes.
    pub(crate) async fn wait_for_transaction(
        &self,
        tx_hash: H256,
        wait_until: u64,
        check_every: f64,
    ) -> MmResult<SignedEthTx, FindPaymentSpendError> {
        loop {
            let now_secs = now_ms() / 1000;
            if now_secs > wait_until {
                return MmError::err(FindPaymentSpendError::Timeout {
                    wait_until,
                    now: now_secs,
                });
            }

            // LP-17: alloy `Provider::get_transaction_by_hash` replaces
            // `web3.eth().transaction(...)`. Wire-level RPC method
            // `eth_getTransactionByHash` is unchanged. The fetched
            // alloy `Transaction` is round-tripped through
            // `signed_tx_from_alloy_tx` to keep the legacy
            // `SignedEthTx` shape that downstream V2 swap state
            // machines persist.
            use crate::eth::alloy_compat::assert_send_future;
            use alloy::providers::Provider;

            let provider = self.alloy_provider();
            let alloy_hash = alloy::primitives::B256::from_slice(&tx_hash.0);
            match assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await {
                Ok(Some(raw_tx)) => {
                    let signed = signed_tx_from_alloy_tx(raw_tx).map_err(FindPaymentSpendError::Internal)?;
                    return Ok(signed);
                },
                Ok(None) => info!("Transaction {} not found yet", tx_hash),
                Err(e) => {
                    debug!("Get transaction {} error: {}", tx_hash, e);
                    return MmError::err(spend_read_failed());
                },
            };

            Timer::sleep(check_every).await;
        }
    }

    /// Approves the swap contract to spend up to `required_allowance` of
    /// the underlying ERC-20 if the existing allowance is insufficient.
    /// The caller names everything the contract pulls: the maker payment
    /// amount, or the taker payment amount plus the dex fee.
    ///
    /// Approves `U256::max_value()` to avoid having to re-approve on
    /// every swap; this matches established ERC-20 wallet patterns.
    /// Waits for the on-chain allowance to update before returning so
    /// that the caller's subsequent `transferFrom` does not race the
    /// approval.
    async fn handle_allowance(
        &self,
        swap_contract: Address,
        required_allowance: U256,
        time_lock: u64,
    ) -> Result<(), TransactionErr> {
        let allowed = self
            .allowance(swap_contract)
            .compat()
            .await
            .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))?;

        if allowed < required_allowance {
            let approved_tx = self.approve(swap_contract, U256::max_value()).compat().await?;
            self.wait_for_required_allowance(swap_contract, required_allowance, time_lock)
                .compat()
                .await
                .map_err(|e| {
                    TransactionErr::Plain(ERRL!(
                        "Allowed value was not updated in time after sending approve transaction {:?}: {}",
                        approved_tx.hash,
                        e
                    ))
                })?;
        }
        Ok(())
    }
}

// Free helpers -------------------------------------------------------------

/// Verifies that a signed tx has the expected `from` and `to` addresses.
///
/// `Action::Create` (contract-creation tx) is rejected outright: the V2
/// swap protocol never creates contracts via user payments.
pub(crate) fn validate_from_to_addresses(
    signed_tx: &SignedEthTx,
    expected_from: Address,
    expected_to: Address,
) -> Result<(), MmError<ValidatePaymentV2Err>> {
    let actual_from = signed_tx.sender();
    if actual_from != expected_from {
        return MmError::err(ValidatePaymentV2Err::WrongPaymentTx(format!(
            "Payment tx {signed_tx:?} was sent from wrong address, expected {expected_from:#02x}, got {actual_from:#02x}"
        )));
    }

    match signed_tx.action {
        Action::Call(ref actual_to) if actual_to == &expected_to => Ok(()),
        Action::Call(ref actual_to) => MmError::err(ValidatePaymentV2Err::WrongPaymentTx(format!(
            "Payment tx was sent to wrong address, expected {expected_to:#02x}, got {actual_to:#02x}"
        ))),
        Action::Create => MmError::err(ValidatePaymentV2Err::WrongPaymentTx(
            "Tx action must be Call, found Create instead".to_string(),
        )),
    }
}

/// Rejects zero or negative trading amounts.
fn validate_amount(trading_amount: &BigDecimal) -> Result<(), String> {
    if trading_amount.is_positive() {
        Ok(())
    } else {
        Err("trading_amount must be a positive value".to_string())
    }
}

/// Asserts that an ABI decoder produced exactly `expected_len` tokens.
fn check_decoded_length(decoded: &[Token], expected_len: usize) -> Result<(), PrepareTxDataError> {
    if decoded.len() == expected_len {
        Ok(())
    } else {
        Err(PrepareTxDataError::Internal(format!(
            "Invalid number of tokens in decoded. Expected {}, found {}",
            expected_len,
            decoded.len()
        )))
    }
}

/// Decodes one ABI-encoded contract call and returns the first token
/// as a 32-byte fixed-bytes payload — used to extract the `swap_id`
/// from a payment transaction's calldata.
pub(crate) async fn extract_id_from_tx_data(
    tx_data: &[u8],
    abi_contract: &Contract,
    func_name: &str,
) -> Result<Vec<u8>, FindPaymentSpendError> {
    let func = abi_contract.function(func_name)?;
    let decoded = decode_contract_call(func, tx_data)?;
    match decoded.first() {
        Some(Token::FixedBytes(bytes)) => Ok(bytes.clone()),
        invalid_token => Err(FindPaymentSpendError::InvalidData(format!(
            "Expected Token::FixedBytes, got {invalid_token:?}"
        ))),
    }
}
