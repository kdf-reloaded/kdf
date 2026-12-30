use crate::mm2::lp_native_dex::init_context::MmInitContext;
use async_trait::async_trait;
use common::{HttpStatusCode, SuccessResponse};
use crypto::hw_rpc_task::{HwConnectStatuses, HwRpcTaskAwaitingStatus, HwRpcTaskUserAction, HwRpcTaskUserActionRequest,
                          TrezorRpcTaskConnectProcessor};
use crypto::{CryptoCtx, CryptoCtxError, CryptoInitError, HardwareWalletArc, HwCtxInitAttempt, HwCtxInitError, HwError,
             HwRpcError, HwWalletType, InitializingAlready};
use derive_more::Display;
use http::StatusCode;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use primitives::hash::H160;
use rpc_task::rpc_common::{CancelRpcTaskError, InitRpcTaskResponse, RpcTaskStatusError, RpcTaskStatusRequest,
                           RpcTaskUserActionError};
use rpc_task::{RpcTask, RpcTaskError, RpcTaskHandle, RpcTaskManager, RpcTaskManagerShared, RpcTaskStatus, RpcTaskTypes};
use serde::{Deserialize, Deserializer};
use std::str::FromStr;
use std::time::Duration;

const TREZOR_CONNECT_TIMEOUT: Duration = Duration::from_secs(300);
const TREZOR_PIN_TIMEOUT: Duration = Duration::from_secs(600);

pub type InitHwAwaitingStatus = HwRpcTaskAwaitingStatus;
pub type InitHwUserAction = HwRpcTaskUserAction;

pub type InitHwTaskManagerShared = RpcTaskManagerShared<InitHwTask>;
pub type InitHwStatus = RpcTaskStatus<InitHwSuccess, InitHwError, InitHwInProgressStatus, InitHwAwaitingStatus>;
type InitHwTaskHandle = RpcTaskHandle<InitHwTask>;

/// The description of the initialised hardware wallet (CRD ch. 55 R55.11.5).
///
/// The status page of the public docs shows these fields wrapped in a `result` object inside `details`. Its field
/// table and the reference release place them directly in `details`, and so does Reloaded.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InitHwSuccess {
    #[serde(rename = "type")]
    pub hw_wallet_type: &'static str,
    pub model: Option<String>,
    pub device_name: Option<String>,
    pub device_id: Option<String>,
    /// The public-key hash of the device: 40 hexadecimal characters.
    pub device_pubkey: String,
}

/// The error set of `task::init_trezor` (CRD ch. 55 R55.11.6).
#[derive(Clone, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum InitHwError {
    #[display(fmt = "Hardware Wallet context is initializing already")]
    HwContextInitializingAlready,
    #[display(fmt = "Hardware wallet error: {}", _0)]
    HwError(HwRpcError),
    #[display(fmt = "Unexpected user action: expected '{}'", expected)]
    UnexpectedUserAction { expected: String },
    #[display(fmt = "RPC timed out {:?}", _0)]
    Timeout(Duration),
    #[display(fmt = "Internal: {}", _0)]
    Internal(String),
}

impl From<CryptoInitError> for InitHwError {
    fn from(e: CryptoInitError) -> Self { InitHwError::Internal(e.to_string()) }
}

impl From<CryptoCtxError> for InitHwError {
    fn from(e: CryptoCtxError) -> Self { InitHwError::Internal(e.to_string()) }
}

impl From<InitializingAlready> for InitHwError {
    fn from(_: InitializingAlready) -> Self { InitHwError::HwContextInitializingAlready }
}

impl From<HwCtxInitError<RpcTaskError>> for InitHwError {
    fn from(e: HwCtxInitError<RpcTaskError>) -> Self {
        match e {
            HwCtxInitError::HwError(hw_error) => InitHwError::from(hw_error),
            HwCtxInitError::ProcessorError(rpc) => InitHwError::from(rpc),
        }
    }
}

impl From<HwError> for InitHwError {
    fn from(e: HwError) -> Self {
        if let HwError::ConnectionTimedOut { timeout } = e {
            return InitHwError::Timeout(timeout);
        }
        match e.hw_rpc_error() {
            Some(hw_error) => InitHwError::HwError(hw_error),
            None => InitHwError::Internal(e.to_string()),
        }
    }
}

impl From<RpcTaskError> for InitHwError {
    fn from(e: RpcTaskError) -> Self {
        let error = e.to_string();
        match e {
            RpcTaskError::Canceled => InitHwError::Internal("Canceled".to_owned()),
            RpcTaskError::Timeout(timeout) => InitHwError::Timeout(timeout),
            RpcTaskError::UnexpectedUserAction { expected } => InitHwError::UnexpectedUserAction {
                expected: expected.to_owned(),
            },
            RpcTaskError::NoSuchTask(_) | RpcTaskError::UnexpectedTaskStatus { .. } => InitHwError::Internal(error),
            RpcTaskError::Internal(internal) => InitHwError::Internal(internal),
        }
    }
}

impl HttpStatusCode for InitHwError {
    fn status_code(&self) -> StatusCode {
        match self {
            InitHwError::HwContextInitializingAlready | InitHwError::UnexpectedUserAction { .. } => {
                StatusCode::BAD_REQUEST
            },
            InitHwError::HwError(_) => StatusCode::GONE,
            InitHwError::Timeout(_) => StatusCode::REQUEST_TIMEOUT,
            InitHwError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// The in-progress vocabulary of `task::init_trezor` (CRD ch. 55 R55.11.4).
#[derive(Clone, Deserialize, Serialize)]
pub enum InitHwInProgressStatus {
    Initializing,
    WaitingForTrezorToConnect,
    FollowHwDeviceInstructions,
}

pub struct InitHwTask {
    ctx: MmArc,
    hw_wallet_type: HwWalletType,
    /// The device the caller requires, if any.
    expected_device: Option<H160>,
    /// A test stands in for the device.
    #[cfg(test)]
    script: Option<tests::Script>,
}

impl RpcTaskTypes for InitHwTask {
    type Item = InitHwSuccess;
    type Error = InitHwError;
    type InProgressStatus = InitHwInProgressStatus;
    type AwaitingStatus = InitHwAwaitingStatus;
    type UserAction = InitHwUserAction;
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl RpcTask for InitHwTask {
    fn initial_status(&self) -> Self::InProgressStatus { InitHwInProgressStatus::Initializing }

    async fn run(self, task_handle: &InitHwTaskHandle) -> Result<Self::Item, MmError<Self::Error>> {
        let crypto_ctx = CryptoCtx::from_ctx(&self.ctx).mm_err(Into::into)?;
        #[cfg(test)]
        if let Some(script) = self.script {
            return tests::run_script(script, &crypto_ctx, task_handle, self.expected_device).await;
        }

        let attempt = begin_attempt(&crypto_ctx, task_handle)?;
        let hw_ctx = match self.hw_wallet_type {
            HwWalletType::Trezor => {
                let trezor_connect_processor = TrezorRpcTaskConnectProcessor::new(task_handle, HwConnectStatuses {
                    on_connect: InitHwInProgressStatus::WaitingForTrezorToConnect,
                    on_connected: InitHwInProgressStatus::Initializing,
                    on_connection_failed: InitHwInProgressStatus::Initializing,
                    on_button_request: InitHwInProgressStatus::FollowHwDeviceInstructions,
                    on_pin_request: InitHwAwaitingStatus::EnterTrezorPin,
                    on_passphrase_request: InitHwAwaitingStatus::EnterTrezorPassphrase,
                    on_ready: InitHwInProgressStatus::Initializing,
                })
                .with_connect_timeout(TREZOR_CONNECT_TIMEOUT)
                .with_pin_timeout(TREZOR_PIN_TIMEOUT);

                attempt
                    .init_with_trezor(&trezor_connect_processor)
                    .await
                    .mm_err(Into::into)?
            },
        };
        complete_attempt(attempt, hw_ctx, self.expected_device)
    }
}

/// Begins the initialisation attempt of the task, named by its id, under the lock of the task registry and only while
/// the task is still registered there: a task that was cancelled before never begins it (CRD ch.55, status note of
/// 2026-12-18 after R55.11.8, items 1 and 2). The lock order is the registry, then the context, as in
/// [`init_trezor_cancel`].
fn begin_attempt<'a>(
    crypto_ctx: &'a CryptoCtx,
    task_handle: &InitHwTaskHandle,
) -> MmResult<HwCtxInitAttempt<'a>, InitHwError> {
    let attempt = task_handle.task_id();
    task_handle
        .run_if_registered(|| crypto_ctx.begin_hw_ctx_init(attempt))
        .mm_err(InitHwError::from)?
        .map_to_mm(InitHwError::from)
}

/// Checks the device against `device_pubkey` and only then makes it the ready context (item 3). A device that does
/// not match never becomes the ready context: the attempt is dropped unfinished, which returns the context to
/// not-initialised (item 4).
fn complete_attempt(
    attempt: HwCtxInitAttempt<'_>,
    hw_ctx: HardwareWalletArc,
    expected_device: Option<H160>,
) -> MmResult<InitHwSuccess, InitHwError> {
    if let Some(expected) = expected_device {
        if hw_ctx.rmd160() != expected {
            return MmError::err(InitHwError::HwError(HwRpcError::FoundUnexpectedDevice));
        }
    }
    // A cancel abandoned the attempt: the task's result is read by nobody.
    attempt
        .complete(hw_ctx.clone())
        .map_to_mm(|_abandoned| InitHwError::from(RpcTaskError::Canceled))?;

    let device_info = hw_ctx.device_info();
    Ok(InitHwSuccess {
        hw_wallet_type: "Trezor",
        model: device_info.and_then(|info| info.model.clone()),
        device_name: device_info.and_then(|info| info.device_name.clone()),
        device_id: device_info.and_then(|info| info.device_id.clone()),
        device_pubkey: hw_ctx.rmd160().to_string(),
    })
}

/// A 20-byte public-key hash written as 40 hexadecimal characters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DevicePubkey(H160);

impl<'de> Deserialize<'de> for DevicePubkey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        H160::from_str(&hex)
            .map(DevicePubkey)
            .map_err(|e| serde::de::Error::custom(format!("'device_pubkey' must be 40 hexadecimal characters: {}", e)))
    }
}

/// The optional parameters of `task::init_trezor::init` (CRD ch. 55 R55.11.2).
#[derive(Default, Deserialize)]
pub struct InitTrezorParams {
    #[serde(default)]
    pub device_pubkey: Option<DevicePubkey>,
    /// The event-stream client the task status changes would be pushed to (CRD ch. 55 R55.2.2).
    /// It is accepted and ignored: streaming task events is deferred (D55.1).
    #[serde(default)]
    #[allow(dead_code)]
    pub client_id: u64,
}

/// `params` may be absent, `null` or an object.
pub type InitTrezorRequest = Option<InitTrezorParams>;

pub async fn init_trezor(ctx: MmArc, req: InitTrezorRequest) -> MmResult<InitRpcTaskResponse, InitHwError> {
    let init_ctx = MmInitContext::from_ctx(&ctx).map_to_mm(InitHwError::Internal)?;
    let task = InitHwTask {
        ctx,
        hw_wallet_type: HwWalletType::Trezor,
        expected_device: req.and_then(|params| params.device_pubkey).map(|pubkey| pubkey.0),
        #[cfg(test)]
        script: None,
    };
    let task_id = RpcTaskManager::spawn_rpc_task(&init_ctx.init_hw_task_manager, task)
        .mm_err(|e| InitHwError::Internal(e.to_string()))?;
    Ok(InitRpcTaskResponse { task_id })
}

pub async fn init_trezor_status(ctx: MmArc, req: RpcTaskStatusRequest) -> MmResult<InitHwStatus, RpcTaskStatusError> {
    let coins_ctx = MmInitContext::from_ctx(&ctx).map_to_mm(RpcTaskStatusError::Internal)?;
    let mut task_manager = coins_ctx
        .init_hw_task_manager
        .lock()
        .map_to_mm(|e| RpcTaskStatusError::Internal(e.to_string()))?;
    task_manager
        .task_status(req.task_id, req.forget_if_finished)
        .or_mm_err(|| RpcTaskStatusError::NoSuchTask(req.task_id))
}

pub async fn init_trezor_user_action(
    ctx: MmArc,
    req: HwRpcTaskUserActionRequest,
) -> MmResult<SuccessResponse, RpcTaskUserActionError> {
    let coins_ctx = MmInitContext::from_ctx(&ctx).map_to_mm(RpcTaskUserActionError::Internal)?;
    let mut task_manager = coins_ctx
        .init_hw_task_manager
        .lock()
        .map_to_mm(|e| RpcTaskUserActionError::Internal(e.to_string()))?;
    task_manager
        .on_user_action(req.task_id, req.user_action)
        .mm_err(Into::into)?;
    Ok(SuccessResponse::new())
}

/// Cancels the hardware-wallet initialisation. If the cancelled task's attempt has begun, the context returns to the
/// not-initialised state before the answer; a context of another attempt is left as it is (CRD ch. 55 R55.11.7, and
/// the status note of 2026-12-18 after R55.11.8, item 5).
pub async fn init_trezor_cancel(
    ctx: MmArc,
    req: RpcTaskStatusRequest,
) -> MmResult<SuccessResponse, CancelRpcTaskError> {
    let init_ctx = MmInitContext::from_ctx(&ctx).map_to_mm(CancelRpcTaskError::Internal)?;
    // Without a crypto context no attempt can have begun.
    let crypto_ctx = CryptoCtx::from_ctx(&ctx).ok();
    let mut task_manager = init_ctx
        .init_hw_task_manager
        .lock()
        .map_to_mm(|e| CancelRpcTaskError::Internal(e.to_string()))?;
    task_manager.cancel_task(req.task_id).mm_err(Into::into)?;
    // Still under the registry lock, under which an attempt begins (item 1): the cancelled task has either begun its
    // attempt already or never will.
    if let Some(crypto_ctx) = crypto_ctx {
        crypto_ctx.abandon_hw_ctx_init(req.task_id);
    }
    drop(task_manager);
    Ok(SuccessResponse::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::block_on;
    use futures::channel::oneshot;
    use futures::future::BoxFuture;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use primitives::hash::H264;
    use rpc_task::TaskId;
    use serde_json::json;
    use std::sync::{mpsc, Arc};

    const DEVICE_PUBKEY: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    const OTHER_DEVICE_PUBKEY: &str = "03774ae7f858a9411e5ef4246b70c65aac5649980be5c17891bbec17895da008cb";

    /// Something a scripted task does at a point of its run; it gets the id of the task.
    pub(super) type Hook = Box<dyn FnOnce(TaskId) -> BoxFuture<'static, ()> + Send>;

    /// What a scripted task reports.
    #[derive(Debug)]
    pub(super) enum Event {
        /// Whether the attempt began, or the error the task ended with instead.
        Began(Result<(), String>),
        /// The result of the run.
        Ended(Result<InitHwSuccess, InitHwError>),
    }

    impl std::fmt::Debug for InitHwError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}", self) }
    }

    /// A task whose device the test supplies. The task runs the steps of the real one around it: the begin of the
    /// attempt and its completion with the device check.
    pub(super) struct Script {
        before_begin: Option<Hook>,
        before_complete: Option<Hook>,
        device: oneshot::Receiver<HardwareWalletArc>,
        /// Dropped when the task's future ends or is dropped.
        events: mpsc::Sender<Event>,
    }

    pub(super) async fn run_script(
        script: Script,
        crypto_ctx: &CryptoCtx,
        task_handle: &InitHwTaskHandle,
        expected_device: Option<H160>,
    ) -> MmResult<InitHwSuccess, InitHwError> {
        let Script {
            before_begin,
            before_complete,
            device,
            events,
        } = script;
        if let Some(hook) = before_begin {
            hook(task_handle.task_id()).await;
        }
        let attempt = begin_attempt(crypto_ctx, task_handle);
        let began = attempt.as_ref().map(|_| ()).map_err(|e| e.get_inner().to_string());
        events.send(Event::Began(began)).unwrap();
        let attempt = attempt?;
        let hw_ctx = device
            .await
            .map_err(|_| MmError::new(InitHwError::Internal("the test gave no device".to_owned())))?;
        if let Some(hook) = before_complete {
            hook(task_handle.task_id()).await;
        }
        let result = complete_attempt(attempt, hw_ctx, expected_device);
        events
            .send(Event::Ended(result.clone().map_err(MmError::into_inner)))
            .unwrap();
        result
    }

    /// A running scripted task.
    struct Running {
        task_id: TaskId,
        device: Option<oneshot::Sender<HardwareWalletArc>>,
        events: mpsc::Receiver<Event>,
    }

    impl Running {
        fn next_event(&self) -> Event { self.events.recv().expect("the task reports before it ends") }

        /// Waits until the task's future has ended or was dropped.
        fn wait_until_gone(&self) {
            if let Ok(event) = self.events.recv() {
                panic!("unexpected event {:?}", event);
            }
        }

        fn give_device(&mut self, hw_ctx: HardwareWalletArc) {
            let device = self.device.take().expect("one device per task");
            assert!(device.send(hw_ctx).is_ok(), "the task waits for its device");
        }
    }

    fn spawn_scripted(
        ctx: &MmArc,
        expected_device: Option<H160>,
        before_begin: Option<Hook>,
        before_complete: Option<Hook>,
    ) -> Running {
        let (device_tx, device) = oneshot::channel();
        let (events_tx, events) = mpsc::channel();
        let task = InitHwTask {
            ctx: ctx.clone(),
            hw_wallet_type: HwWalletType::Trezor,
            expected_device,
            script: Some(Script {
                before_begin,
                before_complete,
                device,
                events: events_tx,
            }),
        };
        let init_ctx = MmInitContext::from_ctx(ctx).unwrap();
        let task_id = RpcTaskManager::spawn_rpc_task(&init_ctx.init_hw_task_manager, task).unwrap();
        Running {
            task_id,
            device: Some(device_tx),
            events,
        }
    }

    /// A hook that cancels the task through `task::init_trezor::cancel` and reports whether the cancel succeeded.
    fn cancel_hook(ctx: &MmArc) -> (Hook, mpsc::Receiver<bool>) {
        let ctx = ctx.clone();
        let (answer_tx, answer_rx) = mpsc::channel();
        let hook: Hook = Box::new(move |task_id| {
            Box::pin(async move {
                let answer = init_trezor_cancel(ctx, RpcTaskStatusRequest {
                    task_id,
                    forget_if_finished: false,
                })
                .await;
                answer_tx.send(answer.is_ok()).unwrap();
            })
        });
        (hook, answer_rx)
    }

    fn cancel(ctx: &MmArc, task_id: TaskId) -> Result<SuccessResponse, CancelRpcTaskError> {
        block_on(init_trezor_cancel(ctx.clone(), RpcTaskStatusRequest {
            task_id,
            forget_if_finished: false,
        }))
        .map_err(MmError::into_inner)
    }

    fn is_registered(ctx: &MmArc, task_id: TaskId) -> bool {
        let init_ctx = MmInitContext::from_ctx(ctx).unwrap();
        let mut task_manager = init_ctx.init_hw_task_manager.lock().unwrap();
        task_manager.task_status(task_id, false).is_some()
    }

    fn crypto(ctx: &MmArc) -> Arc<CryptoCtx> { CryptoCtx::from_ctx(ctx).unwrap() }

    /// A context of the device with `pubkey`, made in a context of its own: the device a scripted task finds.
    fn device(pubkey: &str) -> HardwareWalletArc {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let crypto_ctx = CryptoCtx::init_with_iguana_passphrase(ctx, "init trezor device passphrase").unwrap();
        crypto_ctx.init_trezor_ctx_for_tests(H264::from_str(pubkey).unwrap(), None)
    }

    fn rmd160_of(pubkey: &str) -> H160 { device(pubkey).rmd160() }

    fn ctx_without_hw() -> MmArc {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "init trezor test passphrase").unwrap();
        ctx
    }

    /// Asserts that the context is not initialised and that a new attempt begins at once.
    fn assert_not_initialized(ctx: &MmArc) {
        let crypto_ctx = crypto(ctx);
        assert!(crypto_ctx.hw_ctx().is_none(), "the context must not be ready");
        let probe = crypto_ctx.begin_hw_ctx_init(TaskId::MAX);
        assert!(probe.is_ok(), "a new attempt must begin");
    }

    fn wire(error: InitHwError) -> (serde_json::Value, StatusCode) {
        (serde_json::to_value(&error).expect("serializable"), error.status_code())
    }

    // T55.8: each discriminant of R55.11.6 serialises with its bound `error_data` shape and HTTP status.
    #[test]
    fn error_set_serializes_with_the_bound_shapes_and_statuses() {
        let (wire_value, status) = wire(InitHwError::HwContextInitializingAlready);
        assert_eq!(wire_value, json!({ "error_type": "HwContextInitializingAlready" }));
        assert!(wire_value.get("error_data").is_none());
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (wire_value, status) = wire(InitHwError::HwError(HwRpcError::NoTrezorDeviceAvailable));
        assert_eq!(
            wire_value,
            json!({ "error_type": "HwError", "error_data": "NoTrezorDeviceAvailable" })
        );
        assert_eq!(status, StatusCode::GONE);

        let (wire_value, status) = wire(InitHwError::UnexpectedUserAction {
            expected: "TrezorPin".to_owned(),
        });
        assert_eq!(
            wire_value,
            json!({ "error_type": "UnexpectedUserAction", "error_data": { "expected": "TrezorPin" } })
        );
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (wire_value, status) = wire(InitHwError::Timeout(Duration::from_secs(300)));
        assert_eq!(
            wire_value,
            json!({ "error_type": "Timeout", "error_data": { "secs": 300, "nanos": 0 } })
        );
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);

        let (wire_value, status) = wire(InitHwError::Internal("boom".to_owned()));
        assert_eq!(wire_value, json!({ "error_type": "Internal", "error_data": "boom" }));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    // R55.2.17: the whole hardware vocabulary is a string and answers HTTP 410.
    #[test]
    fn hw_error_vocabulary_is_a_string() {
        for name in [
            HwRpcError::NoTrezorDeviceAvailable,
            HwRpcError::FoundMultipleDevices,
            HwRpcError::FoundUnexpectedDevice,
            HwRpcError::InvalidPin,
            HwRpcError::UnexpectedMessage,
            HwRpcError::ButtonExpected,
            HwRpcError::DataError,
            HwRpcError::PinExpected,
            HwRpcError::InvalidSignature,
            HwRpcError::ProcessError,
            HwRpcError::NotEnoughFunds,
            HwRpcError::NotInitialized,
            HwRpcError::WipeCodeMismatch,
            HwRpcError::InvalidSession,
            HwRpcError::FirmwareError,
            HwRpcError::FailureMessageNotFound,
            HwRpcError::UserCancelled,
            HwRpcError::PongMessageMismatch,
        ] {
            let (wire_value, status) = wire(InitHwError::HwError(name));
            assert_eq!(wire_value["error_data"], json!(name.to_string()));
            assert_eq!(status, StatusCode::GONE);
        }
    }

    // T55.4: a status-level error is placed directly in `details`; a payload-less one omits `error_data`.
    #[test]
    fn status_level_error_is_placed_directly_in_details() {
        let status: InitHwStatus = RpcTaskStatus::Error(MmError::new(InitHwError::HwContextInitializingAlready));
        let wire_value = serde_json::to_value(&status).unwrap();
        assert_eq!(wire_value["status"], json!("Error"));
        let details = &wire_value["details"];
        assert_eq!(details["error_type"], json!("HwContextInitializingAlready"));
        for key in ["error", "error_path", "error_trace"] {
            assert!(details[key].is_string(), "`{}` must be a string", key);
        }
        assert!(details.get("error_data").is_none());
        assert!(details.get("result").is_none());

        let status: InitHwStatus = RpcTaskStatus::Error(MmError::new(InitHwError::Timeout(Duration::from_secs(600))));
        let wire_value = serde_json::to_value(&status).unwrap();
        assert_eq!(wire_value["details"]["error_data"], json!({ "secs": 600, "nanos": 0 }));
    }

    // T55.8: the success details are the flat device object of R55.11.5.
    #[test]
    fn success_details_are_the_flat_device_object() {
        let status: InitHwStatus = RpcTaskStatus::Ok(InitHwSuccess {
            hw_wallet_type: "Trezor",
            model: Some("T".to_owned()),
            device_name: None,
            device_id: Some("ABC".to_owned()),
            device_pubkey: "11".repeat(20),
        });
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            json!({
                "status": "Ok",
                "details": {
                    "type": "Trezor",
                    "model": "T",
                    "device_name": null,
                    "device_id": "ABC",
                    "device_pubkey": "1111111111111111111111111111111111111111",
                },
            })
        );
    }

    // R55.11.4 / R55.2.19
    #[test]
    fn progress_and_awaiting_values_are_the_bound_vocabulary() {
        for (value, expected) in [
            (InitHwInProgressStatus::Initializing, "Initializing"),
            (
                InitHwInProgressStatus::WaitingForTrezorToConnect,
                "WaitingForTrezorToConnect",
            ),
            (
                InitHwInProgressStatus::FollowHwDeviceInstructions,
                "FollowHwDeviceInstructions",
            ),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), json!(expected));
        }
        assert_eq!(
            serde_json::to_value(InitHwAwaitingStatus::EnterTrezorPin).unwrap(),
            json!("EnterTrezorPin")
        );
        assert_eq!(
            serde_json::to_value(InitHwAwaitingStatus::EnterTrezorPassphrase).unwrap(),
            json!("EnterTrezorPassphrase")
        );
    }

    // T55.7: every empty form of the request is accepted, and so are `device_pubkey` and `client_id`.
    #[test]
    fn request_accepts_the_bound_forms() {
        let absent: InitTrezorRequest = serde_json::from_value(serde_json::Value::Null).unwrap();
        assert!(absent.is_none());
        let empty: InitTrezorRequest = serde_json::from_value(json!({})).unwrap();
        assert!(empty.expect("an empty object is a request").device_pubkey.is_none());

        let pubkey = "ab".repeat(20);
        let with_pubkey: InitTrezorRequest = serde_json::from_value(json!({ "device_pubkey": pubkey })).unwrap();
        let expected = H160::from_str(&pubkey).unwrap();
        assert_eq!(with_pubkey.unwrap().device_pubkey.map(|p| p.0), Some(expected));

        let with_client: InitTrezorRequest = serde_json::from_value(json!({ "client_id": 5 })).unwrap();
        assert_eq!(with_client.unwrap().client_id, 5);
    }

    #[test]
    fn request_rejects_a_malformed_device_pubkey_and_a_negative_client_id() {
        for bad in ["", "zz", "abcd", &"ab".repeat(21)] {
            let result: Result<InitTrezorRequest, _> = serde_json::from_value(json!({ "device_pubkey": bad }));
            assert!(result.is_err(), "'{}' must be rejected", bad);
        }
        let negative: Result<InitTrezorRequest, _> = serde_json::from_value(json!({ "client_id": -1 }));
        assert!(negative.is_err());
    }

    #[test]
    fn failures_map_onto_the_error_set() {
        assert!(matches!(
            InitHwError::from(InitializingAlready),
            InitHwError::HwContextInitializingAlready
        ));
        assert!(matches!(
            InitHwError::from(HwError::NoTrezorDeviceAvailable),
            InitHwError::HwError(HwRpcError::NoTrezorDeviceAvailable)
        ));
        assert!(matches!(
            InitHwError::from(HwError::CannotChooseDevice { count: 2 }),
            InitHwError::HwError(HwRpcError::FoundMultipleDevices)
        ));
        assert!(matches!(
            InitHwError::from(HwError::DeviceFailure(HwRpcError::UserCancelled)),
            InitHwError::HwError(HwRpcError::UserCancelled)
        ));
        let timeout = Duration::from_secs(300);
        assert!(matches!(
            InitHwError::from(HwError::ConnectionTimedOut { timeout }),
            InitHwError::Timeout(t) if t == timeout
        ));
        assert!(matches!(
            InitHwError::from(RpcTaskError::Timeout(timeout)),
            InitHwError::Timeout(t) if t == timeout
        ));
        assert!(matches!(
            InitHwError::from(RpcTaskError::UnexpectedUserAction { expected: "TrezorPin" }),
            InitHwError::UnexpectedUserAction { ref expected } if expected == "TrezorPin"
        ));
        // The task stopped while it waited for a user action.
        assert!(matches!(
            InitHwError::from(RpcTaskError::Canceled),
            InitHwError::Internal(_)
        ));
        // A failure with no name in the vocabulary is an internal failure.
        assert!(matches!(
            InitHwError::from(HwError::UnderlyingError("usb".to_owned())),
            InitHwError::Internal(_)
        ));
    }

    fn ctx_with_initialized_trezor() -> MmArc {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let crypto_ctx = CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "init trezor test passphrase").unwrap();
        crypto_ctx.init_trezor_ctx_for_tests(H264::from_str(DEVICE_PUBKEY).unwrap(), None);
        ctx
    }

    /// T55.24 (a): a task that is cancelled before its attempt begins, while it runs on, never begins it, and the
    /// ready context of an earlier initialisation stays.
    #[test]
    fn t55_24_a_a_task_cancelled_before_its_attempt_never_begins_it() {
        let ctx = ctx_with_initialized_trezor();
        let ready = crypto(&ctx).hw_wallet_rmd160().expect("an installed context");
        let (hook, cancel_answer) = cancel_hook(&ctx);

        let task = spawn_scripted(&ctx, None, Some(hook), None);

        assert!(cancel_answer.recv().unwrap(), "the cancel must succeed");
        match task.next_event() {
            Event::Began(Err(_)) => (),
            other => panic!("the attempt must not begin, got {:?}", other),
        }
        task.wait_until_gone();
        assert_eq!(
            crypto(&ctx).hw_wallet_rmd160(),
            Some(ready),
            "the ready context must stay"
        );
        assert!(!is_registered(&ctx, task.task_id));
    }

    /// T55.24 (c) and (d): the cancel of a task whose attempt is initialising returns the context to not-initialised
    /// before it answers, a new attempt begins at once, and the end of the cancelled task leaves the new one as it is.
    #[test]
    fn t55_24_c_a_cancel_of_an_initialising_attempt_resets_before_it_answers() {
        for with_ready in [false, true] {
            let ctx = if with_ready {
                ctx_with_initialized_trezor()
            } else {
                ctx_without_hw()
            };
            let task = spawn_scripted(&ctx, None, None, None);
            assert!(matches!(task.next_event(), Event::Began(Ok(()))));
            assert!(crypto(&ctx).hw_ctx().is_none(), "the attempt initialises");

            assert!(cancel(&ctx, task.task_id).is_ok());

            let crypto_ctx = crypto(&ctx);
            assert!(crypto_ctx.hw_ctx().is_none());
            let newer = crypto_ctx
                .begin_hw_ctx_init(TaskId::MAX - 1)
                .expect("a new attempt begins at once");
            task.wait_until_gone();
            assert!(
                crypto_ctx.begin_hw_ctx_init(TaskId::MAX).is_err(),
                "the newer attempt must still be initialising"
            );
            newer.complete(device(DEVICE_PUBKEY)).unwrap();
            assert!(crypto_ctx.hw_ctx().is_some());
        }
    }

    /// T55.24 (d): an attempt reset by a cancel while its task runs on never makes its context ready.
    #[test]
    fn t55_24_d_an_attempt_reset_by_a_cancel_never_makes_the_context_ready() {
        let ctx = ctx_without_hw();
        let (hook, cancel_answer) = cancel_hook(&ctx);
        let mut task = spawn_scripted(&ctx, None, None, Some(hook));
        assert!(matches!(task.next_event(), Event::Began(Ok(()))));

        task.give_device(device(DEVICE_PUBKEY));

        assert!(cancel_answer.recv().unwrap(), "the cancel must succeed");
        match task.next_event() {
            Event::Ended(Err(InitHwError::Internal(_))) => (),
            other => panic!("the completion must be refused, got {:?}", other),
        }
        task.wait_until_gone();
        assert_not_initialized(&ctx);
        assert!(!is_registered(&ctx, task.task_id));
    }

    /// T55.24 (e) and (b): a device that does not match `device_pubkey` never becomes the ready context, the task ends
    /// with `FoundUnexpectedDevice`, and a following attempt begins.
    #[test]
    fn t55_24_e_an_unexpected_device_never_becomes_the_ready_context() {
        for with_ready in [false, true] {
            let ctx = if with_ready {
                ctx_with_initialized_trezor()
            } else {
                ctx_without_hw()
            };
            let mut task = spawn_scripted(&ctx, Some(rmd160_of(DEVICE_PUBKEY)), None, None);
            assert!(matches!(task.next_event(), Event::Began(Ok(()))));

            task.give_device(device(OTHER_DEVICE_PUBKEY));

            match task.next_event() {
                Event::Ended(Err(InitHwError::HwError(HwRpcError::FoundUnexpectedDevice))) => (),
                other => panic!("FoundUnexpectedDevice is expected, got {:?}", other),
            }
            task.wait_until_gone();
            assert_not_initialized(&ctx);
        }
    }

    /// The matching device becomes the ready context and the task ends with it.
    #[test]
    fn the_expected_device_becomes_the_ready_context() {
        let ctx = ctx_without_hw();
        let expected = rmd160_of(DEVICE_PUBKEY);
        let mut task = spawn_scripted(&ctx, Some(expected), None, None);
        assert!(matches!(task.next_event(), Event::Began(Ok(()))));

        task.give_device(device(DEVICE_PUBKEY));

        match task.next_event() {
            Event::Ended(Ok(success)) => assert_eq!(success.device_pubkey, expected.to_string()),
            other => panic!("the device is the expected one, got {:?}", other),
        }
        task.wait_until_gone();
        assert_eq!(crypto(&ctx).hw_wallet_rmd160(), Some(expected));
    }

    /// R55.11.6: a second initialisation while one is initialising ends with `HwContextInitializingAlready`, and the
    /// first one goes on.
    #[test]
    fn a_second_initialisation_is_refused_while_one_initialises() {
        let ctx = ctx_without_hw();
        let mut first = spawn_scripted(&ctx, None, None, None);
        assert!(matches!(first.next_event(), Event::Began(Ok(()))));

        let second = spawn_scripted(&ctx, None, None, None);
        match second.next_event() {
            Event::Began(Err(error)) => assert_eq!(error, InitHwError::HwContextInitializingAlready.to_string()),
            other => panic!("the second attempt must be refused, got {:?}", other),
        }
        second.wait_until_gone();

        first.give_device(device(DEVICE_PUBKEY));
        assert!(matches!(first.next_event(), Event::Ended(Ok(_))));
        first.wait_until_gone();
        assert_eq!(crypto(&ctx).hw_wallet_rmd160(), Some(rmd160_of(DEVICE_PUBKEY)));
    }

    /// A refused cancel (the task has finished) changes nothing.
    #[test]
    fn a_refused_cancel_changes_nothing() {
        let ctx = ctx_without_hw();
        let mut task = spawn_scripted(&ctx, None, None, None);
        assert!(matches!(task.next_event(), Event::Began(Ok(()))));
        task.give_device(device(DEVICE_PUBKEY));
        assert!(matches!(task.next_event(), Event::Ended(Ok(_))));
        task.wait_until_gone();
        // The result is recorded after the run's future ended.
        while !matches!(
            MmInitContext::from_ctx(&ctx)
                .unwrap()
                .init_hw_task_manager
                .lock()
                .unwrap()
                .task_status(task.task_id, false),
            Some(RpcTaskStatus::Ok(_))
        ) {
            std::thread::yield_now();
        }

        match cancel(&ctx, task.task_id) {
            Err(error) => assert_eq!(
                serde_json::to_value(&error).unwrap()["error_type"],
                json!("TaskFinished")
            ),
            Ok(_) => panic!("the cancel of a finished task must be refused"),
        }
        assert_eq!(crypto(&ctx).hw_wallet_rmd160(), Some(rmd160_of(DEVICE_PUBKEY)));
    }

    // T55.2: `cancel` of an unknown id answers `NoSuchTask` (integer, HTTP 404).
    #[test]
    fn cancel_of_an_unknown_task_is_no_such_task() {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let req = RpcTaskStatusRequest {
            task_id: 4242,
            forget_if_finished: true,
        };
        let error = match block_on(init_trezor_cancel(ctx, req)) {
            Ok(_) => panic!("the cancel must fail"),
            Err(error) => error.into_inner(),
        };
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({ "error_type": "NoSuchTask", "error_data": 4242 })
        );
        assert_eq!(error.status_code(), StatusCode::NOT_FOUND);
    }
}
