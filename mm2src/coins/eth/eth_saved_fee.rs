//! The taker fee of an EVM coin that a legacy swap saved before it was broadcast (CRD ch.51 R27).
//!
//! # Purpose
//!
//! A fee step signs its fee once, saves the signed bytes in the record of the swap, and only then broadcasts them
//! ([`EthCoin::send_to_address_saved_first`]). A fee step that runs again finds the saved bytes. This module answers
//! what became of that transaction, and broadcasts the same bytes once more when they can still be mined.
//!
//! # Public exports
//!
//! - `EthCoin::broadcast_saved_fee`: the answer for the saved bytes.
//! - The fixed texts of its errors.
//!
//! # Invariants
//!
//! - Nothing is signed, whatever the nodes answer.
//! - No text of an error carries the saved bytes or a text of a node.
//! - An error that keeps the transaction says that it can still be mined; the swap then follows it. A plain error
//!   says that it can never pay the fee.

use super::eth_swap_evidence::{KeptSend, KeptTransactionRead};
use super::*;
use crate::swap_evidence::is_failed_send_nonce_unused;
use crate::{FailedBroadcastKind, KeptTransactionKind, PaymentRebroadcast};

/// The saved bytes are not a transaction that the coin's own address signed.
pub(crate) const SAVED_FEE_NOT_OWN: &str = "the saved fee is not a transaction that the address of the coin signed";

/// The saved transaction is mined and failed.
pub(crate) const SAVED_FEE_MINED_FAILED: &str = "the saved fee transaction is mined and failed";

/// No node returns the saved transaction, and its nonce is used.
pub(crate) const SAVED_FEE_GONE: &str =
    "no node returns the saved fee transaction, and another transaction has used its nonce";

/// The look before the broadcast found another transaction of the same nonce.
pub(crate) const SAVED_FEE_NONCE_TAKEN: &str =
    "another transaction of the address has the nonce of the saved fee transaction, which was not sent again";

/// The look before the broadcast did not allow it.
pub(crate) const SAVED_FEE_NOT_BROADCAST: &str =
    "the saved fee transaction was not sent again, because it is not known whether its nonce is free";

/// The read of the saved transaction did not decide.
pub(crate) const SAVED_FEE_STATE_NOT_READ: &str = "the state of the saved fee transaction could not be read";

impl EthCoin {
    /// The answer for the taker fee whose signed bytes `tx_bytes` a fee step of the swap saved (CRD ch.51 R27;
    /// [`crate::SwapOps::broadcast_saved_taker_fee`]). Nothing is signed.
    ///
    /// The state of the transaction is read first ([`EthCoin::kept_transaction_read`]):
    ///
    /// - a node returns it and it is not mined: sent. Its nonce is recorded as that of an accepted broadcast, so that
    ///   the next send of the address does not take it, and the look for a kept transaction starts;
    /// - it is mined and succeeded: sent;
    /// - no node returns it and its nonce is unused: it is broadcast once more as a fee
    ///   ([`EthCoin::rebroadcast_kept_send_with_look`]), and it is sent when a node holds it then.
    ///
    /// # Errors
    ///
    /// Plain, and nothing was broadcast: bytes that are not a transaction of the coin's own address, a transaction
    /// that is mined and failed, and one that no node returns while its nonce is used.
    ///
    /// With the transaction kept, so that the swap follows it: every node refused it, not every node answered, the
    /// look at its nonce did not allow the broadcast, or its state could not be read.
    pub(crate) async fn broadcast_saved_fee(&self, tx_bytes: &[u8]) -> Result<TransactionEnum, TransactionErr> {
        let plain = |text: &str| Err(TransactionErr::Plain(text.to_owned()));

        let Ok(saved) = signed_eth_tx_from_bytes(tx_bytes).map(TransactionEnum::from) else {
            return plain(SAVED_FEE_NOT_OWN);
        };
        let Some(kept) = self.own_kept_transaction(&saved) else {
            return plain(SAVED_FEE_NOT_OWN);
        };
        let still_open = |text: &str| Err(TransactionErr::TxRecoverable(saved.clone(), text.to_owned()));
        let not_taken = |kind: FailedBroadcastKind| {
            Err(TransactionErr::BroadcastFailed {
                tx: saved.clone(),
                text: kind.phrase().to_owned(),
                kind,
            })
        };

        match self.kept_transaction_read(KeptSend::of(kept)).await {
            Ok(KeptTransactionRead::HeldNotMined) => {
                self.record_held_fee(kept);
                self.start_look_for_kept_send(kept);
                return Ok(saved);
            },
            Ok(KeptTransactionRead::MinedSucceeded) => return Ok(saved),
            Ok(KeptTransactionRead::MinedFailed) => return plain(SAVED_FEE_MINED_FAILED),
            Ok(KeptTransactionRead::Gone) => return plain(SAVED_FEE_GONE),
            Err(undecided) if is_failed_send_nonce_unused(&undecided) => (),
            Err(_) => return still_open(SAVED_FEE_STATE_NOT_READ),
        }
        match self
            .rebroadcast_kept_send_with_look(kept, KeptTransactionKind::Fee)
            .await
        {
            PaymentRebroadcast::Held => Ok(saved),
            PaymentRebroadcast::Refused => not_taken(FailedBroadcastKind::EveryNodeRefused),
            PaymentRebroadcast::Open => not_taken(FailedBroadcastKind::NotEveryNodeAnswered),
            PaymentRebroadcast::NonceTaken => still_open(SAVED_FEE_NONCE_TAKEN),
            PaymentRebroadcast::NotMade => still_open(SAVED_FEE_NOT_BROADCAST),
        }
    }

    /// Records the nonce and the hash of `fee`, which a node holds, as those of an accepted broadcast.
    fn record_held_fee(&self, fee: &SignedEthTx) {
        if !self.guards_stale_nonce() {
            return;
        }
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return;
        };
        if let Ok(coins_ctx) = CoinsContext::from_ctx(&ctx) {
            let (chain, addr) = (self.nonce_chain(), self.my_address);
            coins_ctx
                .evm_accepted_nonces
                .record(&chain, addr, fee.nonce, fee.tx_hash());
        }
    }
}
