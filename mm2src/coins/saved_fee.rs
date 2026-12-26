//! The taker fee that is saved before it is broadcast (CRD ch.51 R27).
//!
//! Within one legacy swap the taker signs at most one fee transaction. A coin family that supports this sends its fee
//! through [`crate::SwapOps::send_taker_fee_saved_first`]: it signs, hands the signed bytes to the swap's
//! [`SaveSignedFee`], and broadcasts only after the swap has saved them. A fee step that runs again broadcasts the
//! saved bytes through [`crate::SwapOps::broadcast_saved_taker_fee`] and signs nothing.
//!
//! This module holds what the families share: the type of the save function, the reading of a broadcast answer that
//! means the transaction is already known, and the broadcast followed by one more look at the chain. The swap payments
//! of the UTXO coins are saved before their broadcast through the same code ([`crate::saved_payment`]); [`SaveFirst`]
//! says which of the two a send saves.

use futures::future::BoxFuture;
use std::future::Future;
use std::sync::Arc;

/// Saves the signed bytes of a taker fee in the swap's own record, durably, and answers once they are saved. An error
/// text says why they were not saved; it never carries the bytes. A family calls it after signing and before the
/// broadcast, and broadcasts nothing when it fails. It may be called again for a transaction signed in the same send
/// (the UTXO send's retry at a raised fee rate after a refusal for a fee below the node's minimum): the record then
/// holds the bytes about to be broadcast.
pub type SaveSignedFee = Arc<dyn Fn(Vec<u8>) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// The text of a signed taker fee that the swap could not save (CRD ch.51 R27). It speaks of that transaction only: an
/// earlier version of the fee may have been broadcast and refused.
pub(crate) const SIGNED_FEE_NOT_SAVED: &str = "the signed fee transaction was not saved, so it was not broadcast";

/// [`SIGNED_FEE_NOT_SAVED`] for a swap payment.
pub(crate) const SIGNED_PAYMENT_NOT_SAVED: &str =
    "the signed payment transaction was not saved, so it was not broadcast";

/// What a transaction that is saved before its broadcast is to the swap. The texts about it name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavedTx {
    TakerFee,
    Payment,
}

impl SavedTx {
    /// The start of the text that says the signed transaction was not saved.
    pub(crate) fn not_saved(self) -> &'static str {
        match self {
            SavedTx::TakerFee => SIGNED_FEE_NOT_SAVED,
            SavedTx::Payment => SIGNED_PAYMENT_NOT_SAVED,
        }
    }

    /// The name in the other texts about the saved transaction.
    pub(crate) fn name(self) -> &'static str {
        match self {
            SavedTx::TakerFee => "fee",
            SavedTx::Payment => "payment",
        }
    }
}

/// Whether `text` starts with the text of a transaction that was not saved, of either kind.
pub(crate) fn starts_as_not_saved(text: &str) -> bool {
    text.starts_with(SIGNED_FEE_NOT_SAVED) || text.starts_with(SIGNED_PAYMENT_NOT_SAVED)
}

/// Whether `text` holds the text of a transaction that was not saved, of either kind.
pub(crate) fn tells_not_saved(text: &str) -> bool {
    text.contains(SIGNED_FEE_NOT_SAVED) || text.contains(SIGNED_PAYMENT_NOT_SAVED)
}

/// The save that a send of the UTXO family gets, with what the transaction is to the swap.
#[derive(Clone)]
pub(crate) struct SaveFirst {
    pub(crate) what: SavedTx,
    pub(crate) save: SaveSignedFee,
}

impl SaveFirst {
    pub(crate) fn fee(save: SaveSignedFee) -> SaveFirst {
        SaveFirst {
            what: SavedTx::TakerFee,
            save,
        }
    }

    pub(crate) fn payment(save: SaveSignedFee) -> SaveFirst {
        SaveFirst {
            what: SavedTx::Payment,
            save,
        }
    }
}

/// The node texts that mean the transaction of a broadcast is already in the node's memory pool or in a block.
const ALREADY_KNOWN: [&str; 4] = [
    "txn-already-known",
    "txn-already-in-mempool",
    "already in block chain",
    "outputs already in utxo set",
];

/// Whether the text of a failed broadcast says that the node already has the transaction, waiting or mined: such an
/// answer counts as sent (CRD ch.51 R27).
pub fn answer_means_already_known(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    ALREADY_KNOWN.iter().any(|phrase| lowered.contains(phrase))
}

/// The node answers that refuse a transaction because an input it spends is spent or missing, or because a
/// conflicting transaction in the node's memory pool spends it.
const INPUT_SPENT_OR_IN_CONFLICT: [&str; 5] = [
    "missingorspent",
    "missing inputs",
    "already spent",
    "conflict",
    "rejecting replacement",
];

/// Whether `text`, the error of a broadcast, says that an input of the transaction is spent, missing or in conflict on
/// the node that answered.
pub fn refused_as_input_spent(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    INPUT_SPENT_OR_IN_CONFLICT.iter().any(|phrase| lowered.contains(phrase))
}

/// The broadcast of a saved transaction (CRD ch.51 R27): `send` broadcasts the bytes; an answer that means the
/// transaction is already known counts as sent; after any other error the chain is asked once more with `look`
/// (whether it shows the transaction, mined or waiting), and only if it still does not is the error returned.
pub(crate) async fn broadcast_then_look<Broadcast, BroadcastFut, Look, LookFut>(
    send: Broadcast,
    look: Look,
) -> Result<(), String>
where
    Broadcast: FnOnce() -> BroadcastFut,
    BroadcastFut: Future<Output = Result<(), String>>,
    Look: FnOnce() -> LookFut,
    LookFut: Future<Output = bool>,
{
    let text = match send().await {
        Ok(()) => return Ok(()),
        Err(text) => text,
    };
    if answer_means_already_known(&text) || look().await {
        return Ok(());
    }
    Err(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::block_on;
    use std::cell::Cell;

    #[test]
    fn the_answers_that_mean_the_node_already_has_the_transaction() {
        for text in [
            "error -27: Transaction already in block chain",
            "258: txn-already-known",
            "the transaction was rejected by network rules.\n\ntxn-already-in-mempool",
            "error -27: Transaction outputs already in utxo set",
        ] {
            assert!(answer_means_already_known(text), "{text}");
        }
        for text in [
            "bad-txns-inputs-missingorspent",
            "txn-mempool-conflict",
            "mempool min fee not met, 226 < 704",
            "tx-expiring-soon",
            "",
        ] {
            assert!(!answer_means_already_known(text), "{text}");
        }
    }

    /// An accepted broadcast asks the chain nothing; an "already known" answer counts as sent without a look.
    #[test]
    fn an_accepted_or_already_known_broadcast_asks_nothing_more() {
        let looked = Cell::new(0);
        let look = || {
            looked.set(looked.get() + 1);
            async { false }
        };
        assert_eq!(block_on(broadcast_then_look(|| async { Ok(()) }, look)), Ok(()));
        let look = || {
            looked.set(looked.get() + 1);
            async { false }
        };
        let known = || async { Err("error -26: txn-already-in-mempool".to_owned()) };
        assert_eq!(block_on(broadcast_then_look(known, look)), Ok(()));
        assert_eq!(looked.get(), 0);
    }

    /// After any other error the chain is asked once more: a transaction it shows counts as sent, otherwise the error
    /// of the broadcast is returned.
    #[test]
    fn after_another_error_the_chain_is_asked_once_more() {
        let refused = || async { Err("connection reset".to_owned()) };
        assert_eq!(block_on(broadcast_then_look(refused, || async { true })), Ok(()));
        let looked = Cell::new(0);
        let look = || {
            looked.set(looked.get() + 1);
            async { false }
        };
        assert_eq!(
            block_on(broadcast_then_look(refused, look)),
            Err("connection reset".to_owned())
        );
        assert_eq!(looked.get(), 1);
    }
}
