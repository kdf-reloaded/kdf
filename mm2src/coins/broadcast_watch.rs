//! The hand-over of the covered send paths to a recovery attempt (CRD ch.51 R114).
//!
//! A recovery attempt of a legacy swap scopes a watcher around the future it runs ([`watch_broadcasts`]). The
//! covered send paths hand the watcher each transaction they have built, before they ask a server to broadcast it
//! ([`hand_over_built`]), and the outcome of that broadcast ([`hand_over_outcome`]). They are the HTLC spend of a
//! shielded coin, the legacy HTLC spend of the common UTXO path, and the send of a transaction that an EVM coin or
//! an ERC20 token signs (CRD ch.51 §51.6J, status note of 2026-12-14, item 1). The refund of a TRON coin hands over
//! in the same way, although the coin is not a covered one
//! ([`SwapOps::legacy_htlc_spend_is_covered`](crate::SwapOps::legacy_htlc_spend_is_covered)): its claim hands over
//! nothing, and its recorded bytes are not broadcast again. With no watcher scoped both calls do nothing, so the
//! paths behave as before. The scope is a thread-local slot that is set around each poll of the scoped future: it
//! follows the future from thread to thread, and it needs no runtime, so it works in a browser build as well.

use crate::utxo::rpc_clients::{UtxoRpcClientEnum, UtxoRpcClientOps, UtxoRpcError};
use crate::TransactionEnum;
use common::jsonrpc_client::{JsonRpcError, JsonRpcErrorType};
use futures::compat::Future01CompatExt;
use futures::future::BoxFuture;
use mm2_err_handle::prelude::MmError;
use rpc::v1::types::Bytes as BytesJson;
use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// The outcome of one broadcast (R114 item 2).
#[derive(Clone, Debug, PartialEq)]
pub enum BroadcastOutcome {
    /// A server took the transaction.
    Accepted,
    /// The answer that ended the broadcast was a server's refusal of the transaction; the text of the failure.
    Refused(String),
    /// Any other end; the text of the failure.
    Unknown(String),
}

/// The outcome of a second broadcast of the recorded bytes of a legacy claim or refund (R117 item 4).
#[derive(Clone, Debug, PartialEq)]
pub enum RecordedRebroadcast {
    Accepted,
    /// The server refused it. `known_to_server` tells whether a light-wallet server, asked afterwards by the
    /// transaction's id, has it, and for an EVM coin or an ERC20 token whether the read of the transaction's state
    /// after a refusal by every node answers that the coin's nodes hold it (CRD ch.51 §51.6J, status note of
    /// 2026-12-14, item 4); it is `false` for every other server.
    Refused {
        text: String,
        known_to_server: bool,
    },
    Unknown(String),
    /// Nothing was broadcast, and the outcome of the recorded transaction is not known; the reason. An EVM coin or an
    /// ERC20 token answers it when the look at the nonce before the broadcast did not allow it: whether the nonce is
    /// free is not known, or another transaction has it and the state of the recorded one could not be read.
    NotMade(String),
}

/// The side of a recovery attempt that the send paths hand over to.
pub trait BroadcastWatcher: Send + Sync {
    /// `tx` was built and signed. The returned future ends before the broadcast is asked for.
    fn built(&self, tx: TransactionEnum) -> BoxFuture<'static, ()>;

    /// The outcome of the broadcast of the transaction last handed over.
    fn outcome(&self, outcome: BroadcastOutcome);
}

thread_local! {
    static SCOPED: RefCell<Option<Arc<dyn BroadcastWatcher>>> = const { RefCell::new(None) };
}

/// A future that runs with a watcher scoped (see [`watch_broadcasts`]).
pub struct Watched<F> {
    watcher: Arc<dyn BroadcastWatcher>,
    inner: Pin<Box<F>>,
}

/// Runs `fut` with `watcher` scoped: the send paths that hand over and that `fut` polls hand their transactions to it.
pub fn watch_broadcasts<F: Future>(watcher: Arc<dyn BroadcastWatcher>, fut: F) -> Watched<F> {
    Watched {
        watcher,
        inner: Box::pin(fut),
    }
}

/// Puts back the watcher that was scoped before a poll, also when the poll unwinds.
struct Restore(Option<Arc<dyn BroadcastWatcher>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        SCOPED.with(|slot| *slot.borrow_mut() = previous);
    }
}

impl<F: Future> Future for Watched<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        let previous = SCOPED.with(|slot| slot.borrow_mut().replace(this.watcher.clone()));
        let _restore = Restore(previous);
        this.inner.as_mut().poll(cx)
    }
}

fn scoped() -> Option<Arc<dyn BroadcastWatcher>> { SCOPED.with(|slot| slot.borrow().clone()) }

/// Hands the scoped watcher the built transaction `tx()` and waits until it has taken it. Without a watcher it does
/// nothing and `tx` is not called.
pub async fn hand_over_built(tx: impl FnOnce() -> TransactionEnum) {
    if let Some(watcher) = scoped() {
        watcher.built(tx()).await;
    }
}

/// Hands the scoped watcher the outcome `outcome()` of the broadcast. Without a watcher it does nothing.
pub fn hand_over_outcome(outcome: impl FnOnce() -> BroadcastOutcome) {
    if let Some(watcher) = scoped() {
        watcher.outcome(outcome());
    }
}

/// Whether the failed broadcast `result` over `client` was ended by an Electrum error answer with code 1, the code a
/// Fulcrum server gives a transaction that its daemon refused (R114 item 2). Every other failure, and every failure
/// through a coin daemon's own RPC, is not a refusal.
pub(crate) fn is_electrum_refusal<T>(client: &UtxoRpcClientEnum, result: &Result<T, MmError<UtxoRpcError>>) -> bool {
    let UtxoRpcClientEnum::Electrum(_) = client else {
        return false;
    };
    match result {
        Err(e) => match e.get_inner() {
            UtxoRpcError::ResponseParseError(JsonRpcError {
                error: JsonRpcErrorType::Response(_, answer),
                ..
            }) => answer["code"].as_i64() == Some(1),
            _ => false,
        },
        Ok(_) => false,
    }
}

/// The outcome of a broadcast that ended with `result`, `refused` telling whether its failure was a refusal.
pub(crate) fn outcome_of<T, E: ToString>(result: &Result<T, E>, refused: bool) -> BroadcastOutcome {
    match result {
        Ok(_) => BroadcastOutcome::Accepted,
        Err(e) if refused => BroadcastOutcome::Refused(e.to_string()),
        Err(e) => BroadcastOutcome::Unknown(e.to_string()),
    }
}

/// Broadcasts the recorded bytes `tx` of a legacy claim or refund again over `client`, builds nothing, and tells the
/// outcome as R114 item 2 does (R117 item 4). A light-wallet server that refuses it is asked for it by its id.
pub(crate) async fn rebroadcast_over(client: &UtxoRpcClientEnum, tx: Vec<u8>) -> RecordedRebroadcast {
    #[cfg(not(target_arch = "wasm32"))]
    if let UtxoRpcClientEnum::LightWalletD(light) = client {
        return light.rebroadcast_recorded(tx).await;
    }
    let result = client.send_raw_transaction(BytesJson::from(tx)).compat().await;
    let refused = is_electrum_refusal(client, &result);
    match outcome_of(&result, refused) {
        BroadcastOutcome::Accepted => RecordedRebroadcast::Accepted,
        BroadcastOutcome::Refused(text) => RecordedRebroadcast::Refused {
            text,
            known_to_server: false,
        },
        BroadcastOutcome::Unknown(text) => RecordedRebroadcast::Unknown(text),
    }
}

/// A watcher for the tests of the covered send paths: it notes each hand-over, and with `at_built` what that function
/// answers at the moment a transaction is handed over (for example how many broadcasts a scripted server has seen).
#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Default)]
pub(crate) struct Recorder {
    pub(crate) events: parking_lot::Mutex<Vec<String>>,
    pub(crate) at_built: Option<Box<dyn Fn() -> String + Send + Sync>>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl BroadcastWatcher for Recorder {
    fn built(&self, tx: TransactionEnum) -> BoxFuture<'static, ()> {
        let mut event = format!("built {}", hex::encode(tx.tx_hex()));
        if let Some(at_built) = &self.at_built {
            event.push_str(&format!(" ({})", at_built()));
        }
        self.events.lock().push(event);
        Box::pin(futures::future::ready(()))
    }

    fn outcome(&self, outcome: BroadcastOutcome) { self.events.lock().push(format!("{:?}", outcome)); }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use common::block_on;
    use common::jsonrpc_client::{JsonRpcRemoteAddr, JsonRpcRequest, JsonRpcRequestEnum};
    use serde_json::json;

    fn a_tx() -> TransactionEnum { TransactionEnum::from(crate::utxo::UtxoTx::default()) }

    /// R114: with nothing scoped the hand-over does nothing; scoped, it reaches the watcher, and only inside the scope.
    #[test]
    fn the_hand_over_reaches_only_a_scoped_watcher() {
        let built_called = std::cell::Cell::new(false);
        block_on(hand_over_built(|| {
            built_called.set(true);
            a_tx()
        }));
        hand_over_outcome(|| BroadcastOutcome::Accepted);
        assert!(!built_called.get());

        let recorder = Arc::new(Recorder::default());
        block_on(watch_broadcasts(recorder.clone(), async {
            hand_over_built(a_tx).await;
            hand_over_outcome(|| BroadcastOutcome::Refused("no".to_owned()));
        }));
        hand_over_outcome(|| BroadcastOutcome::Accepted);
        assert_eq!(*recorder.events.lock(), vec![
            format!("built {}", hex::encode(a_tx().tx_hex())),
            "Refused(\"no\")".to_owned()
        ]);
        assert!(scoped().is_none());
    }

    fn electrum_answer(error: serde_json::Value) -> Result<(), MmError<UtxoRpcError>> {
        failed_with(JsonRpcErrorType::Response(JsonRpcRemoteAddr("stub".to_owned()), error))
    }

    /// A broadcast that failed with `error`, through the conversion the clients use.
    fn failed_with(error: JsonRpcErrorType) -> Result<(), MmError<UtxoRpcError>> {
        let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".to_owned(),
            id: "1".to_owned(),
            method: "blockchain.transaction.broadcast".to_owned(),
            params: Vec::new(),
        });
        Err(MmError::new(UtxoRpcError::from(JsonRpcError {
            client_info: "electrum".to_owned(),
            request,
            error,
        })))
    }

    /// R114 item 2 and T47: an Electrum error answer with code 1 is a refusal; another code, a transport failure and
    /// an answer that cannot be read are not.
    #[test]
    fn only_an_electrum_error_answer_with_code_one_is_a_refusal() {
        let (client, _server) = crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub(|_| {});
        let client = UtxoRpcClientEnum::Electrum(client);
        let refusal = electrum_answer(json!({"code": 1, "message": "the transaction was rejected"}));
        assert!(is_electrum_refusal(&client, &refusal));
        assert!(!is_electrum_refusal(
            &client,
            &electrum_answer(json!({"code": -1, "message": "x"}))
        ));
        assert!(!is_electrum_refusal(
            &client,
            &electrum_answer(json!({"code": -102, "message": "busy"}))
        ));
        let transport: Result<(), MmError<UtxoRpcError>> =
            Err(MmError::new(UtxoRpcError::Internal("connection reset".to_owned())));
        assert!(!is_electrum_refusal(&client, &transport));
        assert!(!is_electrum_refusal(&client, &Ok::<(), MmError<UtxoRpcError>>(())));
        assert_eq!(
            outcome_of(&refusal, true),
            BroadcastOutcome::Refused(refusal.as_ref().unwrap_err().to_string())
        );
        assert_eq!(outcome_of(&Ok::<(), String>(()), false), BroadcastOutcome::Accepted);
        assert_eq!(
            outcome_of(&Err::<(), _>("gone"), false),
            BroadcastOutcome::Unknown("gone".to_owned())
        );
    }

    /// R114 item 2 and T47: a transport failure over an Electrum client, and every failure over a client that is not
    /// an Electrum client (an error answer with code 1 included), are no refusal; their outcome is unknown.
    #[test]
    fn a_transport_failure_and_a_failure_over_another_client_are_unknown() {
        use crate::utxo::rpc_clients::{NativeClient, NativeClientImpl};
        let (electrum, _server) = crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub(|_| {});
        let electrum = UtxoRpcClientEnum::Electrum(electrum);
        let transport = failed_with(JsonRpcErrorType::Transport("connection refused".to_owned()));
        assert!(matches!(
            transport.as_ref().unwrap_err().get_inner(),
            UtxoRpcError::Transport(_)
        ));
        assert!(!is_electrum_refusal(&electrum, &transport));
        assert!(matches!(outcome_of(&transport, false), BroadcastOutcome::Unknown(_)));

        let native = UtxoRpcClientEnum::Native(NativeClient(Arc::new(NativeClientImpl::default())));
        for failure in [
            electrum_answer(json!({"code": 1, "message": "the transaction was rejected"})),
            electrum_answer(json!({"code": -26, "message": "bad-txns-inputs-missingorspent"})),
            transport,
            Err(MmError::new(UtxoRpcError::Internal("no answer".to_owned()))),
        ] {
            assert!(!is_electrum_refusal(&native, &failure), "{failure:?}");
        }
    }
}
