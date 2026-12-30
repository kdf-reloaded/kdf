//! Whether a saved swap payment can no longer be mined.
//!
//! A payment that a node refused is sent again with the same bytes. A new payment may be signed only when no version of
//! the saved one can still be mined, because two payments of one swap must never both be in a block. One send signs up
//! to three versions at rising fees, and the swap's record holds the last of them. The inputs of every version come
//! from the same list in the same order, the required ones first, and the builder reorders nothing, so the versions
//! share their FIRST input for certain and no other. The payment is dead when that input is spent by another
//! transaction that is in a block and is no version of the payment itself. A spent later input proves nothing: an
//! earlier version without it can still be mined.
//!
//! Everything that is not shown is "not dead": an unspent input, a spender that only waits in a memory pool, servers
//! that do not agree, an answer that cannot be read.

use super::rpc_clients::{electrum_script_hash, ElectrumClient, NativeClient, UtxoRpcClientEnum, UtxoRpcClientOps};
use super::utxo_common::{ask_error, evidence_nodes, read_utxo_tx};
use super::{active_utxo_sender_address, electrum_p2pk_lookup, UtxoCoinFields, UtxoTx};
use crate::swap_evidence::{agree, node_name, Agreement, SwapEvidencePolicy};
use chain::{OutPoint, TransactionInput, TxHashAlgo};
use common::log::debug;
use futures::compat::Future01CompatExt;
use kdf_crypto::dhash160;
use keys::AddressHashEnum;
use primitives::hash::H256;
use rpc::v1::types::{Transaction as RpcTransaction, H256 as H256Json};
use script::{Builder, Script};
use std::future::Future;

/// Whether the coin saves its swap payments before their broadcast, and so can send them again. Over lightwalletd
/// neither the already-sent question nor [`is_payment_dead`] has an answer.
pub(crate) fn saves_payments(coin: &UtxoCoinFields) -> bool {
    match coin.rpc_client {
        UtxoRpcClientEnum::Electrum(_) | UtxoRpcClientEnum::Native(_) => true,
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => false,
    }
}

/// Whether the saved payment `tx_bytes` can no longer be mined (see the head of the module). `search_from_block` is the
/// block the swap started at: the payment was signed after it, so the spender of its input is in that block or a later
/// one. `is_version` says whether a spender is itself a payment of this swap; its error says that it cannot be told.
///
/// The read can allow a second payment, so it follows the coin's swap evidence `policy`: over Electrum two servers must
/// agree on the spender, or the trusted one shows it (CRD ch.51 R100). An own daemon answers for itself.
pub(crate) async fn is_payment_dead(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    tx_bytes: &[u8],
    search_from_block: u64,
    is_version: impl Fn(&UtxoTx) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut saved = read_utxo_tx(tx_bytes).map_err(|e| ERRL!("the saved payment cannot be read: {:?}", e))?;
    saved.tx_hash_algo = coin.tx_hash_algo;
    let input = match saved.inputs.first() {
        Some(input) => input,
        None => return ERR!("the saved payment has no input"),
    };
    match spender_in_a_block(coin, policy, input, search_from_block).await? {
        Some(spender) if spender.hash() != saved.hash() => Ok(!is_version(&spender)?),
        _ => Ok(false),
    }
}

/// The transaction in a block that spends `input`, or `None` when the nodes show none. The coin's own record of its
/// sends is asked first, since it knows the spender's id; a spender it does not know, or one that the nodes do not
/// answer for, is looked for in the history of the input's address.
async fn spender_in_a_block(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    input: &TransactionInput,
    search_from_block: u64,
) -> Result<Option<UtxoTx>, String> {
    let outpoint = input.previous_output;
    let algo = coin.tx_hash_algo;
    let own_spender = coin.recently_spent_outpoints.lock().await.spender_of(&outpoint);
    if let Some(txid) = own_spender {
        let txid: H256Json = txid.reversed().into();
        let read = agreed_spender(coin, policy, |source| async move {
            let tx = source.verbose_transaction(&txid).await?;
            let confirmations = tx.rawconfirmations.unwrap_or(tx.confirmations);
            match read_spender(&tx.hex.0, &txid, &outpoint, algo)? {
                Some(spender) => Ok((confirmations >= 1).then_some(spender)),
                None => ERR!("the transaction of the own record does not spend the input"),
            }
        })
        .await;
        match read {
            Ok(spender) => return Ok(spender),
            Err(e) => debug!(
                "{}: the spender in the own record gave no answer: {}",
                coin.conf.ticker, e
            ),
        }
    }
    // Only the Electrum servers list by script; an own daemon lists the wallet's transactions.
    let script_hash = match coin.rpc_client {
        UtxoRpcClientEnum::Electrum(_) => hex::encode(electrum_script_hash(&script_spent_by(coin, input).await?)),
        _ => String::new(),
    };
    agreed_spender(coin, policy, |source| {
        let script_hash = script_hash.clone();
        async move {
            for txid in source.mined_since(&script_hash, search_from_block).await? {
                let bytes = source.raw_transaction(&txid).await?;
                if let Some(spender) = read_spender(&bytes, &txid, &outpoint, algo)? {
                    return Ok(Some(spender));
                }
            }
            Ok(None)
        }
    })
    .await
}

/// The transaction of `bytes` when it spends `outpoint`, `None` when it does not. Bytes that cannot be read, or that are
/// not those of `txid`, are an error.
fn read_spender(
    bytes: &[u8],
    txid: &H256Json,
    outpoint: &OutPoint,
    algo: TxHashAlgo,
) -> Result<Option<UtxoTx>, String> {
    let mut tx = read_utxo_tx(bytes).map_err(|e| ERRL!("a listed transaction cannot be read: {:?}", e))?;
    tx.tx_hash_algo = algo;
    let read_id: H256 = tx.hash().reversed();
    if H256Json::from(read_id) != *txid {
        return ERR!("the bytes of a listed transaction are not those of its id");
    }
    let spends = tx.inputs.iter().any(|input| input.previous_output == *outpoint);
    Ok(spends.then_some(tx))
}

/// The script of the output that `input`, an input this wallet signed, spends: its address has the history in which
/// the spender is listed.
async fn script_spent_by(coin: &UtxoCoinFields, input: &TransactionInput) -> Result<Script, String> {
    if !input.script_witness.is_empty() {
        return match input.script_witness.as_slice() {
            [_signature, pubkey] if input.script_sig.is_empty() => Ok(Builder::build_witness_script(
                &AddressHashEnum::AddressHash(dhash160(pubkey)),
            )),
            _ => ERR!("the script of the first input of the payment is not known"),
        };
    }
    let script_sig: Script = input.script_sig.clone().into();
    let mut pushes = Vec::new();
    for instruction in script_sig.iter() {
        match instruction.map(|instruction| instruction.data.map(|data| data.to_vec())) {
            Ok(Some(data)) => pushes.push(data),
            _ => return ERR!("the script of the first input of the payment cannot be read"),
        }
    }
    match pushes.as_slice() {
        [_signature, pubkey] => Ok(Builder::build_p2pkh(&dhash160(pubkey).into())),
        // An output that pays the public key itself: its history is under another script hash than the address's.
        [_signature] => {
            let sender = active_utxo_sender_address(coin, "UTXO saved payment input lookup").await?;
            match electrum_p2pk_lookup(coin, &sender.address) {
                Some((_, script)) => Ok(script),
                None => ERR!("the public key that the first input of the payment spends is not known"),
            }
        },
        _ => ERR!("the script of the first input of the payment is not known"),
    }
}

/// `ask` put to the coin's nodes, with the id of the spender in a block, or none, as the decision of each.
async fn agreed_spender<Ask, Fut>(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    ask: Ask,
) -> Result<Option<UtxoTx>, String>
where
    Ask: Fn(Source) -> Fut,
    Fut: Future<Output = Result<Option<UtxoTx>, String>>,
{
    if let Some(servers) = evidence_nodes(coin, policy) {
        let agreement = agree(
            policy,
            &servers.nodes,
            |addr| node_name(addr),
            |addr| ask(Source::Server(servers.client.clone(), addr.clone())),
            |spender: &Option<UtxoTx>| spender.as_ref().map(|tx| tx.hash()),
            |_| false,
        )
        .await;
        return match agreement {
            Agreement::Agreed { answer, .. } => Ok(answer),
            Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
        };
    }
    match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => ask(Source::Servers(client.clone())).await,
        UtxoRpcClientEnum::Native(client) => ask(Source::Daemon(client.clone())).await,
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => ERR!("a saved payment cannot be judged over lightwalletd"),
    }
}

/// Whom one read asks.
enum Source {
    /// One named Electrum server.
    Server(ElectrumClient, String),
    /// The Electrum servers as the client spreads its requests: a coin whose family has not adopted CRD ch.51 R100.
    Servers(ElectrumClient),
    /// The own daemon.
    Daemon(NativeClient),
}

impl Source {
    fn label(&self) -> String {
        match self {
            Source::Server(_, addr) => node_name(addr),
            Source::Servers(_) => "the servers".to_owned(),
            Source::Daemon(_) => "the daemon".to_owned(),
        }
    }

    async fn verbose_transaction(&self, txid: &H256Json) -> Result<RpcTransaction, String> {
        const WHAT: &str = "the read of the spender";
        match self {
            Source::Server(client, addr) => client
                .transaction_get_verbose_from(addr, txid)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e)),
            Source::Servers(client) => client
                .get_verbose_transaction(txid)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e)),
            Source::Daemon(client) => client
                .get_verbose_transaction(txid)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e)),
        }
    }

    async fn raw_transaction(&self, txid: &H256Json) -> Result<Vec<u8>, String> {
        const WHAT: &str = "the fetch of a listed transaction";
        let bytes = match self {
            Source::Server(client, addr) => client
                .transaction_get_from(addr, txid)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e))?,
            Source::Servers(client) => client
                .get_transaction_bytes(txid)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e))?,
            Source::Daemon(client) => client
                .get_transaction_bytes(txid)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e))?,
        };
        Ok(bytes.0)
    }

    /// The ids of the transactions in a block from `from_block` on: those in the history of `script_hash` for an
    /// Electrum server, those of the wallet for the daemon.
    async fn mined_since(&self, script_hash: &str, from_block: u64) -> Result<Vec<H256Json>, String> {
        const WHAT: &str = "the history of the input's address";
        let history = match self {
            Source::Server(client, addr) => client
                .scripthash_get_history_from(addr, script_hash)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e))?,
            Source::Servers(client) => client
                .scripthash_get_history(script_hash)
                .compat()
                .await
                .map_err(|e| ask_error(WHAT, &self.label(), e))?,
            Source::Daemon(client) => {
                return client
                    .wallet_transactions_mined_since(from_block)
                    .await
                    .map_err(|e| ask_error(WHAT, &self.label(), e));
            },
        };
        // A transaction that waits has the height 0 or -1.
        let mined = |height: i64| u64::try_from(height).is_ok_and(|height| height > 0 && height >= from_block);
        Ok(history
            .into_iter()
            .filter(|item| mined(item.height))
            .map(|item| item.tx_hash)
            .collect())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "payment_dead_tests.rs"]
mod payment_dead_tests;
