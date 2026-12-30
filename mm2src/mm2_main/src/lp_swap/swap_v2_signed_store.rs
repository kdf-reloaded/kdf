//! The taker funding and the maker payment of a version-two swap, saved before they are broadcast (CRD ch.52 R4 and
//! R8, on the model of the legacy rule of ch.51 R27a).
//!
//! # Purpose
//!
//! The taker state `Negotiated` sends the funding and the maker state `TakerFundingReceived` sends the maker payment.
//! Each signs its transaction once: the signed bytes are saved before the broadcast, and a state that runs again
//! (after a restart, or after a run that ended between the save and the event) finds them, broadcasts the same bytes
//! again and signs nothing. The maker saves the funding-spend preimage and its signature in the same write as the
//! payment, so that a state that runs again needs no read of a node to build its event.
//!
//! Only standard UTXO coins save first. Other coins keep the plain send, and nothing of theirs is saved here.
//!
//! # Store
//!
//! One file per swap, `SWAPS/V2_SIGNED/<uuid>.json` in the node's database directory, written through a temporary
//! file forced to stable storage before it replaces the file. The row of the swap and its events are not touched, so
//! the record reads as before for every reader (CRD ch.52 §52.10A; ch.44 R44.9.5 keeps such state out of `MM2.db`).
//! The file stays after the swap. The bytes are in no event and no answer of an RPC.
//!
//! The same bytes saved again write nothing. Other bytes are refused unless the same send saved the bytes the file
//! holds (the UTXO repeat at a raised fee rate). A refused or failed save broadcasts nothing.
//!
//! # Steps
//!
//! [`first_send`] runs the send of a state with no saved bytes, [`send_saved_again`] the broadcast of the saved
//! bytes. Both answer a [`SendEnd`]. Neither knows a coin: the states pass their sends as closures.
//!
//! The browser build has no such file: there [`taker_funding_save`] and [`maker_payment_save`] answer `None`, the
//! loads answer that nothing is saved, and the states send as before.

use super::payment_retry::{without_signed_bytes, SIGNED_PAYMENT_PLACEHOLDER};
use super::swap_step_stop::WalletSendFailure;
use super::swap_v2_common::StoredTxPreimage;
use coins::saved_fee::SaveSignedFee;
use coins::TransactionErr;
use mm2_core::mm_ctx::MmArc;
use parking_lot::Mutex;
use std::future::Future;
use std::sync::Arc;
use uuid::Uuid;

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) use native::{signed_sends_dir, signed_sends_path};

/// The saved maker payment of a swap, with the funding-spend preimage saved in the same write.
#[derive(Clone, Debug)]
pub(super) struct SavedMakerPayment {
    pub(super) tx_bytes: Vec<u8>,
    pub(super) funding_spend_preimage: StoredTxPreimage,
}

/// The save of one send step, and every version it saved.
#[derive(Clone)]
pub(super) struct SendSave {
    save: SaveSignedFee,
    saved: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl SendSave {
    /// The save the coin calls with each signed version before its broadcast.
    pub(super) fn save(&self) -> SaveSignedFee { self.save.clone() }

    /// The last version this step saved.
    pub(super) fn last_saved(&self) -> Option<Vec<u8>> { self.saved.lock().last().cloned() }
}

/// What became of the send of a state that pays from the wallet.
#[derive(Debug)]
pub(super) enum SendEnd<Tx> {
    /// The transaction counts as sent.
    Sent(Tx),
    /// Nothing counts as sent. `text` carries no signed bytes; `failure` is what the machine remembers until the
    /// transition into `Aborted` (`swap_step_stop.rs`).
    Failed { text: String, failure: WalletSendFailure },
}

/// The hash `hash_of` reads from `bytes`, or a fixed text when it reads none. It names a saved transaction in a text
/// or a log line, which never carry its bytes.
pub(super) fn hash_text(bytes: &[u8], hash_of: &impl Fn(&[u8]) -> Option<String>) -> String {
    hash_of(bytes).unwrap_or_else(|| "of an unknown hash".to_owned())
}

/// The send of a state with no saved bytes (CRD ch.52 R4).
///
/// With `save` given, `saved_first` is called with its save: the coin signs, saves and only then broadcasts. A coin
/// that has no such send answers `None` without calling the save, and `plain` sends as before. Without `save` (the
/// browser build) `plain` sends.
///
/// A failure of the saved-first send says that a state that runs again signs nothing new
/// ([`WalletSendFailure::SavedFirst`]); its text names the hash of the version the step saved, if any, and carries
/// none of its bytes. A failure of `plain` is read as before ([`WalletSendFailure::of_error_text`]), and its text is
/// the error as the state formatted it before.
pub(super) async fn first_send<Tx, First, FirstFut, Plain, PlainFut, HashOf>(
    save: Option<SendSave>,
    saved_first: First,
    plain: Plain,
    hash_of: HashOf,
) -> SendEnd<Tx>
where
    First: FnOnce(SaveSignedFee) -> FirstFut,
    FirstFut: Future<Output = Option<Result<Tx, TransactionErr>>>,
    Plain: FnOnce() -> PlainFut,
    PlainFut: Future<Output = Result<Tx, TransactionErr>>,
    HashOf: Fn(&[u8]) -> Option<String>,
{
    if let Some(save) = save {
        match saved_first(save.save()).await {
            Some(Ok(tx)) => return SendEnd::Sent(tx),
            Some(Err(e)) => {
                let text = e.get_plain_text_format();
                let text = match save.last_saved() {
                    Some(bytes) => format!(
                        "{}; the transaction {} was saved before its broadcast",
                        without_signed_bytes(text, &bytes, SIGNED_PAYMENT_PLACEHOLDER),
                        hash_text(&bytes, &hash_of)
                    ),
                    None => text,
                };
                return SendEnd::Failed {
                    text,
                    failure: WalletSendFailure::SavedFirst,
                };
            },
            None => (),
        }
    }
    match plain().await {
        Ok(tx) => SendEnd::Sent(tx),
        Err(e) => SendEnd::Failed {
            // The decision of the stop reads the error value of the send, before it is formatted.
            failure: WalletSendFailure::of_error_text(&e.get_plain_text_format()),
            text: format!("{:?}", e),
        },
    }
}

/// The broadcast of `bytes`, the transaction a state saved before (CRD ch.52 R4 and R8): `again` broadcasts them and
/// signs nothing. A coin that cannot broadcast them answers `None`. Any failure ends the swap with nothing new signed
/// ([`WalletSendFailure::SavedFirst`]); its text names the hash of the saved transaction and carries none of its
/// bytes.
pub(super) async fn send_saved_again<Tx, Again, AgainFut, HashOf>(
    bytes: Vec<u8>,
    again: Again,
    hash_of: HashOf,
) -> SendEnd<Tx>
where
    Again: FnOnce(Vec<u8>) -> AgainFut,
    AgainFut: Future<Output = Option<Result<Tx, TransactionErr>>>,
    HashOf: Fn(&[u8]) -> Option<String>,
{
    let hash = hash_text(&bytes, &hash_of);
    let text = match again(bytes.clone()).await {
        Some(Ok(tx)) => return SendEnd::Sent(tx),
        Some(Err(e)) => format!(
            "the saved transaction {hash} was not sent again, and no other one was signed: {}",
            without_signed_bytes(e.get_plain_text_format(), &bytes, SIGNED_PAYMENT_PLACEHOLDER)
        ),
        None => format!("the coin cannot send the saved transaction {hash} again, and no other one was signed"),
    };
    SendEnd::Failed {
        text,
        failure: WalletSendFailure::SavedFirst,
    }
}

/// The save of the taker funding of the swap `uuid`. `None` in the browser build.
pub(super) fn taker_funding_save(ctx: &MmArc, uuid: Uuid) -> Option<SendSave> {
    send_save(ctx, uuid, Signed::TakerFunding)
}

/// The save of the maker payment of the swap `uuid`, which writes `funding_spend_preimage` with each version. `None`
/// in the browser build.
pub(super) fn maker_payment_save(
    ctx: &MmArc,
    uuid: Uuid,
    funding_spend_preimage: StoredTxPreimage,
) -> Option<SendSave> {
    send_save(ctx, uuid, Signed::MakerPayment(funding_spend_preimage))
}

/// What a save writes.
#[derive(Clone)]
enum Signed {
    TakerFunding,
    MakerPayment(StoredTxPreimage),
}

#[cfg(not(target_arch = "wasm32"))]
fn send_save(ctx: &MmArc, uuid: Uuid, what: Signed) -> Option<SendSave> {
    let saved: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let (ctx, noted) = (ctx.clone(), saved.clone());
    let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
        let (ctx, noted, what) = (ctx.clone(), noted.clone(), what.clone());
        Box::pin(async move {
            let mine = noted.lock().clone();
            native::save(&ctx, &uuid, &what, &bytes, &mine).await?;
            noted.lock().push(bytes);
            Ok(())
        })
    });
    Some(SendSave { save, saved })
}

#[cfg(target_arch = "wasm32")]
fn send_save(_ctx: &MmArc, _uuid: Uuid, _what: Signed) -> Option<SendSave> { None }

/// The taker funding the swap `uuid` saved: `None` when nothing is saved. An error says that the file of the swap
/// could not be read; the state then does not send.
#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn saved_taker_funding(ctx: &MmArc, uuid: &Uuid) -> Result<Option<Vec<u8>>, String> {
    Ok(native::load(ctx, uuid)
        .await?
        .and_then(|sends| sends.taker_funding)
        .map(|tx| tx.tx_hex.0)
        .filter(|bytes| !bytes.is_empty()))
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn saved_taker_funding(_ctx: &MmArc, _uuid: &Uuid) -> Result<Option<Vec<u8>>, String> { Ok(None) }

/// The maker payment the swap `uuid` saved, with its preimage: `None` when nothing is saved. A file that holds a
/// payment without a preimage cannot be read; so cannot a file that does not parse.
#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn saved_maker_payment(ctx: &MmArc, uuid: &Uuid) -> Result<Option<SavedMakerPayment>, String> {
    let Some(sends) = native::load(ctx, uuid).await? else {
        return Ok(None);
    };
    match (sends.maker_payment, sends.funding_spend_preimage) {
        (None, _) => Ok(None),
        (Some(tx), Some(preimage)) if !tx.tx_hex.0.is_empty() => Ok(Some(SavedMakerPayment {
            tx_bytes: tx.tx_hex.0,
            funding_spend_preimage: preimage,
        })),
        (Some(_), _) => Err(native::NO_PREIMAGE.to_owned()),
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn saved_maker_payment(_ctx: &MmArc, _uuid: &Uuid) -> Result<Option<SavedMakerPayment>, String> {
    Ok(None)
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use mm2_io::fs::{read_json, write_json_durable};
    use rpc::v1::types::Bytes as BytesJson;
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;

    /// The text of a file that holds a maker payment and no preimage.
    pub(super) const NO_PREIMAGE: &str = "the saved maker payment has no saved funding-spend preimage";

    /// The file of the saved sends of one swap, as it is stored.
    #[derive(Debug, Default, Deserialize, Serialize)]
    pub(super) struct SignedSends {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(super) taker_funding: Option<SignedTx>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(super) maker_payment: Option<SignedTx>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(super) funding_spend_preimage: Option<StoredTxPreimage>,
    }

    #[derive(Debug, Deserialize, Serialize)]
    pub(super) struct SignedTx {
        pub(super) tx_hex: BytesJson,
    }

    /// The directory of the files, beside `SWAPS/MY` and not in it: the files there are read as legacy records.
    pub(in super::super) fn signed_sends_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("SWAPS").join("V2_SIGNED") }

    pub(in super::super) fn signed_sends_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf {
        signed_sends_dir(ctx).join(format!("{uuid}.json"))
    }

    /// The file of the swap `uuid`: `None` when there is none.
    pub(super) async fn load(ctx: &MmArc, uuid: &Uuid) -> Result<Option<SignedSends>, String> {
        read_json(&signed_sends_path(ctx, uuid)).await.map_err(|e| {
            format!(
                "the saved signed transactions of the swap could not be read: {}",
                e.get_inner()
            )
        })
    }

    /// Saves `bytes` as what `what` names, with the rule of the module: the same bytes again write nothing, and other
    /// bytes replace the held ones only when `mine`, the versions this send saved, holds them.
    pub(super) async fn save(
        ctx: &MmArc,
        uuid: &Uuid,
        what: &Signed,
        bytes: &[u8],
        mine: &[Vec<u8>],
    ) -> Result<(), String> {
        let mut sends = load(ctx, uuid).await?.unwrap_or_default();
        let (held, name) = match what {
            Signed::TakerFunding => (&mut sends.taker_funding, "funding"),
            Signed::MakerPayment(_) => (&mut sends.maker_payment, "maker payment"),
        };
        match held.as_ref().map(|held| held.tx_hex.0.as_slice()) {
            None => (),
            Some(held) if held == bytes => return Ok(()),
            Some(held) if mine.iter().any(|version| version.as_slice() == held) => (),
            Some(_) => {
                return Err(format!(
                    "the swap already saved another signed {name}; no other one is saved"
                ))
            },
        }
        *held = Some(SignedTx {
            tx_hex: bytes.to_vec().into(),
        });
        if let Signed::MakerPayment(preimage) = what {
            sends.funding_spend_preimage = Some(preimage.clone());
        }
        std::fs::create_dir_all(signed_sends_dir(ctx)).map_err(|e| e.to_string())?;
        write_json_durable(&sends, &signed_sends_path(ctx, uuid))
            .await
            .map_err(|e| e.get_inner().to_string())
    }
}
