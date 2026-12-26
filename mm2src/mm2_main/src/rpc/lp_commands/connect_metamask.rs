//! `task::connect_metamask::{init,status,cancel}` — the WASM-only RPC family that
//! drives the existing MetaMask login handshake (CRD ch. 47).
//!
//! This is a thin task wrapper around [`crypto::MetamaskCtxInitAttempt::init_metamask`],
//! which already performs provider detection, account request, the EIP-712 login
//! challenge, public-key recovery and account verification. The task layer adds
//! the long-running `init`/`status`/`cancel` lifecycle; it deliberately has **no**
//! `user_action` method (§47.3) — the user's in-wallet confirmation is collected
//! by the MetaMask extension popup, not relayed through an RPC call.

use common::{HttpStatusCode, SuccessResponse};
use crypto::metamask::{from_metamask_error, MetamaskRpcError, WithInternal, WithMetamaskRpcError};
use crypto::{CryptoCtx, InitializingAlready, MetamaskCtxInitError};
use derive_more::Display;
use http::StatusCode;
use mm2_core::mm_ctx::{from_ctx, MmArc};
use mm2_err_handle::prelude::*;
use rpc_task::rpc_common::{InitRpcTaskResponse, RpcTaskStatusError, RpcTaskStatusRequest};
use rpc_task::{RpcTask, RpcTaskError, RpcTaskHandle, RpcTaskManager, RpcTaskManagerShared, RpcTaskStatus,
               RpcTaskStatusAlias, RpcTaskTypes, TaskId};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type ConnectMetamaskTaskManagerShared = RpcTaskManagerShared<ConnectMetamaskTask>;

/// Per-`MmCtx` context holding the MetaMask connection task manager.
///
/// `in_flight` tracks the most recently spawned task so a second `init` can be
/// rejected while a connection is still establishing (R47.1.4 / A1).
pub struct ConnectMetamaskCtx {
    connect_task_manager: ConnectMetamaskTaskManagerShared,
    in_flight: Mutex<Option<TaskId>>,
}

impl ConnectMetamaskCtx {
    /// Obtains a reference to this context, creating it if necessary.
    pub fn from_ctx(ctx: &MmArc) -> Result<Arc<ConnectMetamaskCtx>, String> {
        from_ctx(&ctx.metamask_connect_ctx, move || {
            Ok(ConnectMetamaskCtx {
                connect_task_manager: RpcTaskManager::new_shared(),
                in_flight: Mutex::new(None),
            })
        })
    }
}

/// `task::connect_metamask::init` request (§47.1).
#[derive(Deserialize)]
pub struct ConnectMetamaskRequest {
    /// The calling application's name, presented to the user inside the EIP-712
    /// login challenge MetaMask asks them to sign.
    pub project: String,
}

/// `task::connect_metamask::status` success payload (§47.2.3).
#[derive(Clone, Serialize)]
pub struct ConnectMetamaskResult {
    /// The connected MetaMask account address (`0x`-prefixed, as returned by the wallet).
    pub eth_address: String,
}

/// In-progress phases of the connection task (§47.2.2).
#[derive(Clone, Serialize)]
pub enum ConnectMetamaskInProgressStatus {
    /// Detecting the provider and requesting the active account.
    Initializing,
    /// Awaiting the user's EIP-712 login-challenge signature in the wallet popup.
    SigningLoginMetadata,
}

/// `task::connect_metamask::init` error variants (§47.6.1).
#[derive(Clone, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum ConnectMetamaskError {
    #[display(fmt = "MetaMask connection is already initializing")]
    MetamaskInitializingAlready,
    #[display(fmt = "MetaMask error: {}", _0)]
    MetamaskError(MetamaskRpcError),
    #[display(fmt = "Connection task timed out: {:?}", _0)]
    Timeout(Duration),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

impl HttpStatusCode for ConnectMetamaskError {
    fn status_code(&self) -> StatusCode {
        match self {
            ConnectMetamaskError::MetamaskInitializingAlready => StatusCode::BAD_REQUEST,
            ConnectMetamaskError::MetamaskError(_) => StatusCode::INTERNAL_SERVER_ERROR,
            ConnectMetamaskError::Timeout(_) => StatusCode::REQUEST_TIMEOUT,
            ConnectMetamaskError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl WithMetamaskRpcError for ConnectMetamaskError {
    fn metamask_rpc_error(err: MetamaskRpcError) -> Self { ConnectMetamaskError::MetamaskError(err) }
}

impl WithInternal for ConnectMetamaskError {
    fn internal(err: String) -> Self { ConnectMetamaskError::Internal(err) }
}

impl From<InitializingAlready> for ConnectMetamaskError {
    fn from(_: InitializingAlready) -> Self { ConnectMetamaskError::MetamaskInitializingAlready }
}

impl From<MetamaskCtxInitError> for ConnectMetamaskError {
    fn from(e: MetamaskCtxInitError) -> Self {
        match e {
            MetamaskCtxInitError::MetamaskError(err) => from_metamask_error(err),
        }
    }
}

/// The connection task. `run` is a single step driven entirely by the browser
/// popup, so the task has no awaiting/user-action state (§47.3).
pub struct ConnectMetamaskTask {
    ctx: MmArc,
    project: String,
}

impl RpcTaskTypes for ConnectMetamaskTask {
    type Item = ConnectMetamaskResult;
    type Error = ConnectMetamaskError;
    type InProgressStatus = ConnectMetamaskInProgressStatus;
    type AwaitingStatus = ();
    type UserAction = ();
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
impl RpcTask for ConnectMetamaskTask {
    fn initial_status(&self) -> Self::InProgressStatus { ConnectMetamaskInProgressStatus::Initializing }

    async fn run(self, task_handle: &RpcTaskHandle<Self>) -> Result<Self::Item, MmError<Self::Error>> {
        let crypto_ctx = CryptoCtx::from_ctx(&self.ctx).mm_err(|e| ConnectMetamaskError::Internal(e.to_string()))?;

        // `init_metamask` runs the whole handshake (detect -> request account
        // -> EIP-712 login sign -> recover -> verify) as one opaque call, so the
        // task cannot interleave a status update between the account request and
        // the signature. The dominant, user-visible wait is the wallet signature
        // popup, so we surface `SigningLoginMetadata` before invoking it; the
        // `Initializing` phase (registered as the initial status at spawn time)
        // is observable in the window before `run` executes.
        task_handle
            .update_in_progress_status(ConnectMetamaskInProgressStatus::SigningLoginMetadata)
            .mm_err(|e| ConnectMetamaskError::Internal(e.to_string()))?;

        // The attempt begins under the lock of the task registry, only while the task is still registered: a task
        // cancelled before never begins it (CRD ch.47, status note of 2026-12-18 after R47.4.3, items 1 and 2).
        let attempt_id = task_handle.task_id();
        let attempt = task_handle
            .run_if_registered(|| crypto_ctx.begin_metamask_ctx_init(attempt_id))
            .mm_err(|e| ConnectMetamaskError::Internal(e.to_string()))?
            .map_to_mm(ConnectMetamaskError::from)?;
        // A failure drops the attempt unfinished, which returns the session to not-initialised (item 4).
        let metamask_arc = attempt
            .init_metamask(self.project)
            .await
            .mm_err(ConnectMetamaskError::from)?;
        // A cancel abandoned the attempt: the task's result is read by nobody (item 3).
        attempt
            .complete(metamask_arc.clone())
            .map_to_mm(|_abandoned| ConnectMetamaskError::Internal(RpcTaskError::Canceled.to_string()))?;
        Ok(ConnectMetamaskResult {
            eth_address: metamask_arc.eth_account_str().to_owned(),
        })
    }
}

/// `task::connect_metamask::init` — start a connection task (§47.1).
pub async fn connect_metamask_init(
    ctx: MmArc,
    req: ConnectMetamaskRequest,
) -> MmResult<InitRpcTaskResponse, ConnectMetamaskError> {
    let metamask_ctx = ConnectMetamaskCtx::from_ctx(&ctx).map_to_mm(ConnectMetamaskError::Internal)?;

    let mut in_flight = metamask_ctx
        .in_flight
        .lock()
        .map_to_mm(|e| ConnectMetamaskError::Internal(e.to_string()))?;

    // Reject a second `init` while a connection is still establishing (R47.1.4).
    if let Some(prev_id) = *in_flight {
        let mut task_manager = metamask_ctx
            .connect_task_manager
            .lock()
            .map_to_mm(|e| ConnectMetamaskError::Internal(e.to_string()))?;
        if let Some(RpcTaskStatus::InProgress(_)) = task_manager.task_status(prev_id, false) {
            return MmError::err(ConnectMetamaskError::MetamaskInitializingAlready);
        }
    }

    let task = ConnectMetamaskTask {
        ctx: ctx.clone(),
        project: req.project,
    };
    let task_id = RpcTaskManager::spawn_rpc_task(&metamask_ctx.connect_task_manager, task)
        .mm_err(|e| ConnectMetamaskError::Internal(e.to_string()))?;
    *in_flight = Some(task_id);

    Ok(InitRpcTaskResponse { task_id })
}

/// `task::connect_metamask::status` — poll progress / final result (§47.2).
pub async fn connect_metamask_status(
    ctx: MmArc,
    req: RpcTaskStatusRequest,
) -> MmResult<RpcTaskStatusAlias<ConnectMetamaskTask>, RpcTaskStatusError> {
    let metamask_ctx = ConnectMetamaskCtx::from_ctx(&ctx).map_to_mm(RpcTaskStatusError::Internal)?;
    let mut task_manager = metamask_ctx
        .connect_task_manager
        .lock()
        .map_to_mm(|e| RpcTaskStatusError::Internal(e.to_string()))?;
    task_manager
        .task_status(req.task_id, req.forget_if_finished)
        .or_mm_err(|| RpcTaskStatusError::NoSuchTask(req.task_id))
}

/// `task::connect_metamask::cancel` — abort a pending connection (§47.4).
///
/// If the cancelled task's attempt has begun, its session returns to not-initialised before the answer, so a
/// subsequent `init` starts cleanly (R47.4.3). A ready session of an earlier connection and a session of another
/// attempt stay (status note of 2026-12-18 after R47.4.3, item 5).
pub async fn connect_metamask_cancel(
    ctx: MmArc,
    req: RpcTaskStatusRequest,
) -> MmResult<SuccessResponse, RpcTaskStatusError> {
    let metamask_ctx = ConnectMetamaskCtx::from_ctx(&ctx).map_to_mm(RpcTaskStatusError::Internal)?;
    // Without a crypto context no attempt can have begun.
    let crypto_ctx = CryptoCtx::from_ctx(&ctx).ok();
    let mut task_manager = metamask_ctx
        .connect_task_manager
        .lock()
        .map_to_mm(|e| RpcTaskStatusError::Internal(e.to_string()))?;
    task_manager.cancel_task(req.task_id).mm_err(|e| match e {
        RpcTaskError::NoSuchTask(task_id) => RpcTaskStatusError::NoSuchTask(task_id),
        other => RpcTaskStatusError::Internal(other.to_string()),
    })?;
    // Still under the registry lock, under which an attempt begins (item 1): the cancelled task has either begun its
    // attempt already or never will.
    if let Some(crypto_ctx) = crypto_ctx {
        crypto_ctx.abandon_metamask_ctx_init(req.task_id);
    }
    drop(task_manager);

    Ok(SuccessResponse::new())
}

/// T55.24 (f): the state rules for the MetaMask session, in a browser without a MetaMask provider (browser tests,
/// `wasm-pack test --firefox --headless mm2src/mm2_main`). Every handshake there fails with `EthProviderNotFound`.
#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use common::executor::Timer;
    use crypto::metamask::MetamaskRpcError;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    fn ctx_with_crypto() -> MmArc {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "connect metamask test passphrase").unwrap();
        ctx
    }

    async fn init(ctx: &MmArc) -> TaskId {
        let req = ConnectMetamaskRequest {
            project: "test".to_owned(),
        };
        match connect_metamask_init(ctx.clone(), req).await {
            Ok(response) => response.task_id,
            Err(e) => panic!("init must answer a task id: {}", e),
        }
    }

    /// Waits for the end of the task and returns its error.
    async fn error_of(ctx: &MmArc, task_id: TaskId) -> ConnectMetamaskError {
        loop {
            let req = RpcTaskStatusRequest {
                task_id,
                forget_if_finished: false,
            };
            match connect_metamask_status(ctx.clone(), req).await {
                Ok(RpcTaskStatus::InProgress(_)) => Timer::sleep(0.01).await,
                Ok(RpcTaskStatus::Error(e)) => return e.into_inner(),
                Ok(RpcTaskStatus::Ok(_)) => panic!("a browser without a provider cannot connect"),
                Ok(RpcTaskStatus::UserActionRequired(())) => panic!("the task has no user action"),
                Err(e) => panic!("the status must be readable: {}", e),
            }
        }
    }

    fn assert_no_provider(error: ConnectMetamaskError) {
        assert!(
            matches!(
                error,
                ConnectMetamaskError::MetamaskError(MetamaskRpcError::EthProviderNotFound)
            ),
            "the provider error is expected, got {}",
            error
        );
    }

    /// Item 4: a failed connection leaves no session behind, so a second one fails with the provider error again and
    /// not with `MetamaskInitializingAlready`.
    #[wasm_bindgen_test]
    async fn t55_24_f_a_failed_connection_leaves_no_session_behind() {
        let ctx = ctx_with_crypto();
        let first = init(&ctx).await;
        assert_no_provider(error_of(&ctx, first).await);

        let second = init(&ctx).await;
        assert_no_provider(error_of(&ctx, second).await);
        assert!(CryptoCtx::from_ctx(&ctx).unwrap().metamask_ctx().is_none());
    }

    /// Item 5: a cancel of a task whose attempt has not begun never touches a session that another attempt is
    /// connecting.
    #[wasm_bindgen_test]
    async fn t55_24_f_a_cancel_before_the_attempt_leaves_another_attempt_alone() {
        let ctx = ctx_with_crypto();
        let crypto_ctx = CryptoCtx::from_ctx(&ctx).unwrap();
        let other = crypto_ctx.begin_metamask_ctx_init(TaskId::MAX).unwrap();

        // The task is spawned on the event loop and has not run yet.
        let task_id = init(&ctx).await;
        let req = RpcTaskStatusRequest {
            task_id,
            forget_if_finished: false,
        };
        assert!(connect_metamask_cancel(ctx.clone(), req).await.is_ok());

        assert!(
            crypto_ctx.begin_metamask_ctx_init(TaskId::MAX - 1).is_err(),
            "the other attempt must still be connecting"
        );
        drop(other);
        assert!(crypto_ctx.begin_metamask_ctx_init(TaskId::MAX - 1).is_ok());
    }

    /// Item 2: while another attempt is connecting, a connection task fails with `MetamaskInitializingAlready`, and
    /// the other attempt goes on.
    #[wasm_bindgen_test]
    async fn t55_24_f_a_connection_while_another_attempt_connects_is_refused() {
        let ctx = ctx_with_crypto();
        let crypto_ctx = CryptoCtx::from_ctx(&ctx).unwrap();
        let other = crypto_ctx.begin_metamask_ctx_init(TaskId::MAX).unwrap();

        let task_id = init(&ctx).await;
        assert!(matches!(
            error_of(&ctx, task_id).await,
            ConnectMetamaskError::MetamaskInitializingAlready
        ));
        assert!(
            crypto_ctx.begin_metamask_ctx_init(TaskId::MAX - 1).is_err(),
            "the other attempt must still be connecting"
        );
        drop(other);
    }
}
