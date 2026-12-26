//! The payments of a legacy swap that are saved before they are broadcast, and sent again when a node refused them
//! because too many transactions of the wallet wait for a block.
//!
//! The standard UTXO coins, QTUM, QRC20, BCH and the SLP tokens send their payments through
//! [`crate::SwapOps::send_payment_saved_first`]: every signed version is in the swap's record before its broadcast,
//! through the code of the saved taker fee ([`crate::saved_fee`]). A payment that
//! [`refused_for_unconfirmed_chain`] recognizes is not lost: after the next block the same bytes can be accepted
//! ([`crate::SwapOps::broadcast_saved_payment`]), and a new payment is signed only when the old one can no longer be
//! mined ([`crate::SwapOps::is_saved_payment_dead`]).

use crate::{Transaction, TransactionErr};
use bigdecimal::BigDecimal;
use rpc::v1::types::Bytes as BytesJson;

/// The payment of one side of a legacy swap, as the three ops of a saved payment take it.
#[derive(Clone, Debug)]
pub struct SwapPaymentArgs {
    pub time_lock: u32,
    /// The HTLC public key of the side that pays.
    pub my_pub: Vec<u8>,
    /// The HTLC public key of the other side.
    pub other_pub: Vec<u8>,
    pub secret_hash: Vec<u8>,
    pub amount: BigDecimal,
    pub swap_contract_address: Option<BytesJson>,
    /// The height of the coin's chain at which the swap started.
    pub search_from_block: u64,
}

/// What a node derived from Bitcoin Core answers to a transaction with too many unconfirmed ancestors or descendants;
/// the second text is the one of its later versions.
const UNCONFIRMED_CHAIN_REFUSALS: [&str; 2] = ["too-long-mempool-chain", "too-large-cluster"];

/// Whether `err`, the error of a send, says that a node refused the signed transaction it keeps because too many
/// unconfirmed transactions of the wallet hang together.
///
/// Only the answer of the node counts. The text of a failed request also quotes the request, and the answer can quote
/// the transaction; both are passed over.
pub fn refused_for_unconfirmed_chain(err: &TransactionErr) -> bool {
    let Some(tx) = err.get_tx() else {
        return false;
    };
    let text = err
        .get_plain_text_format()
        .replace(&hex::encode(tx.tx_hex()), " ")
        .to_ascii_lowercase();
    let answer = answer_of_node(&text);
    UNCONFIRMED_CHAIN_REFUSALS.iter().any(|phrase| answer.contains(phrase))
}

/// The part of a lowercase error text after the request that it quotes: a `JsonRpcError` names its client, its request
/// and its error in this order. A text of another form is taken as it is.
fn answer_of_node(text: &str) -> &str {
    const REQUEST: &str = "request: ";
    const ERROR: &str = ", error: ";
    match text.find(REQUEST) {
        Some(request) => match text[request..].find(ERROR) {
            Some(error) => &text[request + error + ERROR.len()..],
            // The quoted request has no end that is known, so nothing after it is taken for the answer.
            None => &text[..request],
        },
        None => text,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::utxo::min_fee_retry::{error_with_clause, MinFeeEnd};
    use crate::utxo::UtxoTx;

    fn tx() -> UtxoTx {
        UtxoTx {
            lock_time: 7,
            ..UtxoTx::default()
        }
    }

    fn kept(text: &str) -> TransactionErr { TransactionErr::TxRecoverable(tx().into(), text.to_owned()) }

    /// The text of a failed broadcast over Electrum: the request with the transaction, then the server's answer, which
    /// quotes the transaction too.
    fn electrum_text(request_param: &str, answer: &str) -> String {
        format!(
            "utxo.rs:2600] JsonRpcError {{ client_info: \"coin: QTUM\", request: JsonRpcRequest {{ jsonrpc: \"2.0\", \
             id: \"1\", method: \"blockchain.transaction.broadcast\", params: [String(\"{request_param}\")] }}, error: \
             Response(electrum1.example.org:50001, Object {{\"code\": Number(1), \"message\": String(\"{answer}\")}}) }}"
        )
    }

    /// The two texts of the refusal, with and without a code, and in either case of the letters.
    #[test]
    fn the_refusal_for_a_long_chain_is_recognized() {
        let tx_hex = hex::encode(crate::Transaction::tx_hex(&tx()));
        for text in [
            "too-long-mempool-chain",
            "64: too-long-mempool-chain",
            "too-long-mempool-chain, too many unconfirmed ancestors [limit: 25] (code 64)",
            "Too-Long-Mempool-Chain",
            "too-large-cluster, cluster size 101 [limit: 100]",
            "error -26: too-large-cluster",
        ] {
            assert!(refused_for_unconfirmed_chain(&kept(text)), "{text}");
            let quoted = format!("the transaction was rejected by network rules.\\n\\n{text}\\n[{tx_hex}]");
            assert!(
                refused_for_unconfirmed_chain(&kept(&electrum_text(&tx_hex, &quoted))),
                "{text}"
            );
        }
    }

    /// The last version of a retry at a raised rate can be the one refused for the chain: its error has a clause.
    #[test]
    fn the_refusal_with_the_clause_of_the_fee_retry_is_recognized() {
        let text = electrum_text("00", "64: too-long-mempool-chain");
        let err = error_with_clause(kept(&text), MinFeeEnd::RefusedAgain { retry_rate: 5000 });
        assert!(err.get_plain_text_format().contains("refused again"));
        assert!(refused_for_unconfirmed_chain(&err));
    }

    /// Only the answer of the node counts, and only for an error that kept the transaction.
    #[test]
    fn other_errors_are_not_the_refusal() {
        for text in [
            "66: insufficient fee",
            "txn-mempool-conflict",
            "bad-txns-inputs-missingorspent",
            "mempool min fee not met, 226 < 704",
            "",
        ] {
            assert!(!refused_for_unconfirmed_chain(&kept(text)), "{text}");
        }
        let in_request = electrum_text("too-long-mempool-chain", "bad-txns-inputs-missingorspent");
        assert!(!refused_for_unconfirmed_chain(&kept(&in_request)));
        // The end of the quoted request is not known.
        let cut = "JsonRpcError { request: JsonRpcRequest { params: [String(\"too-long-mempool-chain";
        assert!(!refused_for_unconfirmed_chain(&kept(cut)));
        let plain = TransactionErr::Plain("64: too-long-mempool-chain".to_owned());
        assert!(!refused_for_unconfirmed_chain(&plain), "no transaction was kept");
    }

    /// A transaction that the answer quotes is cut out of it as a whole.
    #[test]
    fn a_quoted_transaction_is_passed_over() {
        let tx_hex = hex::encode(crate::Transaction::tx_hex(&tx()));
        let text = format!("too-long-{tx_hex}mempool-chain");
        assert!(!refused_for_unconfirmed_chain(&kept(&text)));
    }
}
