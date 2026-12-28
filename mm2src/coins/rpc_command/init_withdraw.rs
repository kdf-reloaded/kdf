use crate::{lp_coinfind_or_err, CoinsContext, MmCoinEnum, WithdrawError};
use crate::{MmCoin, TransactionDetails, WithdrawRequest};
use async_trait::async_trait;
use common::request_caller::{with_caller, RequestCaller};
use common::SuccessResponse;
use crypto::hw_rpc_task::{HwRpcTaskAwaitingStatus, HwRpcTaskUserAction, HwRpcTaskUserActionRequest};
use futures::compat::Future01CompatExt;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use rpc_task::rpc_common::{InitRpcTaskResponse, RpcTaskStatusError, RpcTaskStatusRequest, RpcTaskUserActionError};
use rpc_task::RpcTaskError;
use rpc_task::{RpcTask, RpcTaskHandle, RpcTaskManager, RpcTaskManagerShared, RpcTaskStatusAlias, RpcTaskTypes};

pub type WithdrawAwaitingStatus = HwRpcTaskAwaitingStatus;
pub type WithdrawUserAction = HwRpcTaskUserAction;
pub type WithdrawStatusError = RpcTaskStatusError;
pub type WithdrawUserActionError = RpcTaskUserActionError;
pub type InitWithdrawResponse = InitRpcTaskResponse;
pub type WithdrawStatusRequest = RpcTaskStatusRequest;
pub type WithdrawUserActionRequest = HwRpcTaskUserActionRequest;
pub type WithdrawTaskManager = RpcTaskManager<WithdrawTask>;
pub type WithdrawTaskManagerShared = RpcTaskManagerShared<WithdrawTask>;
pub type WithdrawTaskHandle = RpcTaskHandle<WithdrawTask>;
pub type WithdrawRpcStatus = RpcTaskStatusAlias<WithdrawTask>;
pub type WithdrawInitResult<T> = Result<T, MmError<WithdrawError>>;

/// Compatibility wire format for `task::withdraw::status` expected by legacy clients.
///
/// Legacy clients expect a terminal status value of `"Ok"` with `details` being a flat
/// `TransactionDetails` object. Terminal failures keep the RPC call successful and expose the
/// structured withdrawal error in `details`.
#[derive(Serialize)]
#[serde(tag = "status", content = "details")]
pub enum WithdrawCompatRpcStatus {
    /// Task completed successfully; `details` is the flat `TransactionDetails` JSON object.
    Ok(TransactionDetails),
    /// Task failed; `details` is the structured `WithdrawError` JSON object.
    Error(WithdrawError),
    InProgress(WithdrawInProgressStatus),
    UserActionRequired(WithdrawAwaitingStatus),
}

#[async_trait]
pub trait CoinWithdrawInit {
    fn init_withdraw(
        ctx: MmArc,
        req: WithdrawRequest,
        rpc_task_handle: &WithdrawTaskHandle,
    ) -> WithdrawInitResult<TransactionDetails>;
}

pub async fn init_withdraw(ctx: MmArc, request: WithdrawRequest) -> WithdrawInitResult<InitWithdrawResponse> {
    let coin = lp_coinfind_or_err(&ctx, &request.coin).await.mm_err(Into::into)?;
    // CRD ch.63 R21: the fee-rail check comes before any other processing of the request, for every coin family.
    crate::check_withdraw_fee_rail(&coin, &request)?;
    // CRD ch.38 R38.6.4o item 12: no withdrawal is built while the coin's Electrum servers disagree about the chain.
    if let Some(error) = coin.chain_disagreement() {
        return MmError::err(WithdrawError::ChainDisagreement(error));
    }
    let task = WithdrawTask {
        ctx: ctx.clone(),
        coin,
        request,
    };
    let coins_ctx = CoinsContext::from_ctx(&ctx).map_to_mm(WithdrawError::InternalError)?;
    let task_id = WithdrawTaskManager::spawn_rpc_task(&coins_ctx.withdraw_task_manager, task).mm_err(Into::into)?;
    Ok(InitWithdrawResponse { task_id })
}

pub async fn withdraw_status(
    ctx: MmArc,
    req: WithdrawStatusRequest,
) -> Result<WithdrawCompatRpcStatus, MmError<WithdrawStatusError>> {
    let coins_ctx = CoinsContext::from_ctx(&ctx).map_to_mm(WithdrawStatusError::Internal)?;
    let mut task_manager = coins_ctx
        .withdraw_task_manager
        .lock()
        .map_to_mm(|e| WithdrawStatusError::Internal(e.to_string()))?;
    let status = task_manager
        .task_status(req.task_id, req.forget_if_finished)
        .or_mm_err(|| WithdrawStatusError::NoSuchTask(req.task_id))?;

    let compat_status = match status {
        rpc_task::RpcTaskStatus::Ok(tx_details) => WithdrawCompatRpcStatus::Ok(tx_details),
        rpc_task::RpcTaskStatus::Error(e) => WithdrawCompatRpcStatus::Error(e.into_inner()),
        rpc_task::RpcTaskStatus::InProgress(in_progress) => WithdrawCompatRpcStatus::InProgress(in_progress),
        rpc_task::RpcTaskStatus::UserActionRequired(awaiting_status) => {
            WithdrawCompatRpcStatus::UserActionRequired(awaiting_status)
        },
    };

    Ok(compat_status)
}

pub async fn withdraw_cancel(
    ctx: MmArc,
    req: WithdrawStatusRequest,
) -> Result<SuccessResponse, MmError<WithdrawStatusError>> {
    let coins_ctx = CoinsContext::from_ctx(&ctx).map_to_mm(WithdrawStatusError::Internal)?;
    let mut task_manager = coins_ctx
        .withdraw_task_manager
        .lock()
        .map_to_mm(|e| WithdrawStatusError::Internal(e.to_string()))?;
    task_manager.cancel_task(req.task_id).mm_err(withdraw_cancel_error)?;
    Ok(SuccessResponse::new())
}

fn withdraw_cancel_error(e: RpcTaskError) -> WithdrawStatusError { e.into() }

#[derive(Clone, Serialize)]
pub enum WithdrawInProgressStatus {
    Preparing,
    GeneratingTransaction,
    SigningTransaction,
    Finishing,
    /// The following statuses don't require the user to send `UserAction`,
    /// but they tell the user that he should confirm/decline the operation on his device.
    WaitingForTrezorToConnect,
    WaitingForUserToConfirmPubkey,
    WaitingForUserToConfirmSigning,
    /// The gasless rail reads the provider's quote for the transfer (CRD ch.63 §63.3.6).
    FetchingGaslessQuote,
    /// The gasless rail signs the off-chain authorization (CRD ch.63 §63.3.6).
    SigningGaslessAuthorization,
    /// The gasless rail hands the signed authorization to the provider (CRD ch.63 §63.3.6, R33). Task route only.
    SubmittingGaslessAuthorization,
    /// The provider took the authorization and has not sent its transaction yet (CRD ch.63 R33, D63.9).
    WaitingForGaslessProvider {
        /// The provider's id of the transfer.
        trace_id: String,
        /// The provider's `state` of the transfer, as the provider writes it.
        provider_state: String,
    },
    /// The provider's transaction is awaited on chain (CRD ch.63 R33, D63.9).
    WaitingForGaslessSettlement {
        /// The provider's id of the transfer.
        trace_id: String,
        /// The hash of the provider's transaction, in the form of a TRON `tx_hash`. Always present on the wire:
        /// `null` while the provider names no transaction.
        tx_hash: Option<String>,
    },
}

pub async fn withdraw_user_action(
    ctx: MmArc,
    req: WithdrawUserActionRequest,
) -> Result<SuccessResponse, MmError<WithdrawUserActionError>> {
    let coins_ctx = CoinsContext::from_ctx(&ctx).map_to_mm(WithdrawUserActionError::Internal)?;
    let mut task_manager = coins_ctx
        .withdraw_task_manager
        .lock()
        .map_to_mm(|e| WithdrawUserActionError::Internal(e.to_string()))?;
    task_manager
        .on_user_action(req.task_id, req.user_action)
        .mm_err(Into::into)?;
    Ok(SuccessResponse::new())
}

#[async_trait]
pub trait InitWithdrawCoin {
    async fn init_withdraw(
        &self,
        ctx: MmArc,
        req: WithdrawRequest,
        task_handle: &WithdrawTaskHandle,
    ) -> Result<TransactionDetails, MmError<WithdrawError>>;
}

pub struct WithdrawTask {
    ctx: MmArc,
    coin: MmCoinEnum,
    request: WithdrawRequest,
}

impl RpcTaskTypes for WithdrawTask {
    type Item = TransactionDetails;
    type Error = WithdrawError;
    type InProgressStatus = WithdrawInProgressStatus;
    type AwaitingStatus = WithdrawAwaitingStatus;
    type UserAction = WithdrawUserAction;
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl RpcTask for WithdrawTask {
    fn initial_status(&self) -> Self::InProgressStatus { WithdrawInProgressStatus::Preparing }

    async fn run(self, task_handle: &WithdrawTaskHandle) -> Result<Self::Item, MmError<Self::Error>> {
        match self.coin {
            MmCoinEnum::UtxoCoin(ref standard_utxo) => {
                standard_utxo.init_withdraw(self.ctx, self.request, task_handle).await
            },
            MmCoinEnum::QtumCoin(ref qtum) => qtum.init_withdraw(self.ctx, self.request, task_handle).await,
            MmCoinEnum::Qrc20Coin(ref qrc20) => init_legacy_withdraw(qrc20, self.request, task_handle).await,
            // The node requests of an EVM coin count under `withdraw` (CRD ch.35, status note of 2026-12-26 after
            // T35.67, item 2); only the EVM transport reads the caller.
            MmCoinEnum::EthCoin(ref eth) => {
                let withdraw = eth.init_withdraw(self.ctx, self.request, task_handle);
                with_caller(RequestCaller::Withdraw, withdraw).await
            },
            MmCoinEnum::Bch(ref bch) => init_legacy_withdraw(bch, self.request, task_handle).await,
            MmCoinEnum::SlpToken(ref slp) => init_legacy_withdraw(slp, self.request, task_handle).await,
            #[cfg(not(target_arch = "wasm32"))]
            MmCoinEnum::ZCoin(ref z_coin) => z_coin.init_withdraw(self.ctx, self.request, task_handle).await,
            // The WASM shielded coin cannot build transactions; its `withdraw` reports that as a typed error.
            #[cfg(target_arch = "wasm32")]
            MmCoinEnum::ZCoin(ref z_coin) => init_legacy_withdraw(z_coin, self.request, task_handle).await,
            MmCoinEnum::SolanaCoin(ref solana) => init_legacy_withdraw(solana, self.request, task_handle).await,
            MmCoinEnum::SplToken(ref spl) => init_legacy_withdraw(spl, self.request, task_handle).await,
            MmCoinEnum::SiaCoin(ref sia) => init_legacy_withdraw(sia, self.request, task_handle).await,
            MmCoinEnum::TendermintCoin(ref tendermint) => {
                init_legacy_withdraw(tendermint, self.request, task_handle).await
            },
            MmCoinEnum::TendermintToken(ref tendermint_token) => {
                init_legacy_withdraw(tendermint_token, self.request, task_handle).await
            },
            // Lightning has no withdraw operation (invoices are used instead), and Test is scaffolding.
            #[cfg(not(target_arch = "wasm32"))]
            MmCoinEnum::LightningCoin(_) | MmCoinEnum::Test(_) => {
                MmError::err(WithdrawError::CoinDoesntSupportInitWithdraw {
                    coin: self.coin.ticker().to_owned(),
                })
            },
            #[cfg(target_arch = "wasm32")]
            MmCoinEnum::Test(_) => MmError::err(WithdrawError::CoinDoesntSupportInitWithdraw {
                coin: self.coin.ticker().to_owned(),
            }),
        }
    }
}

async fn init_legacy_withdraw<C>(
    coin: &C,
    req: WithdrawRequest,
    task_handle: &WithdrawTaskHandle,
) -> Result<TransactionDetails, MmError<WithdrawError>>
where
    C: MmCoin + ?Sized,
{
    task_handle
        .update_in_progress_status(WithdrawInProgressStatus::GeneratingTransaction)
        .mm_err(WithdrawError::from)?;
    coin.withdraw(req).compat().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use serde_json::json;

    #[test]
    fn withdraw_status_request_defaults_forget_if_finished_to_true() {
        let req: WithdrawStatusRequest = serde_json::from_value(json!({ "task_id": 7 })).unwrap();

        assert_eq!(req.task_id, 7);
        assert!(req.forget_if_finished);
    }

    #[test]
    fn terminal_withdraw_error_status_serializes_structured_details() {
        let status = WithdrawCompatRpcStatus::Error(WithdrawError::FromAddressNotFound);
        let actual = serde_json::to_value(status).unwrap();

        assert_eq!(
            actual,
            json!({
                "status": "Error",
                "details": {
                    "error_type": "FromAddressNotFound"
                }
            })
        );
    }

    #[test]
    fn withdraw_cancel_unknown_task_returns_no_such_task_error() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let req = WithdrawStatusRequest {
            task_id: 42,
            forget_if_finished: true,
        };

        let err = match block_on(withdraw_cancel(ctx, req)) {
            Ok(_) => panic!("withdraw_cancel unexpectedly succeeded"),
            Err(e) => e.into_inner(),
        };

        assert!(matches!(err, WithdrawStatusError::NoSuchTask(42)));
    }

    #[test]
    fn withdraw_cancel_terminal_task_error_is_not_collapsed_to_internal() {
        let err = withdraw_cancel_error(RpcTaskError::UnexpectedTaskStatus {
            task_id: 42,
            actual: rpc_task::TaskStatusError::Finished,
            expected: rpc_task::TaskStatusError::InProgress,
        });

        assert!(matches!(err, WithdrawStatusError::UnexpectedTaskStatus {
            task_id: 42,
            actual: rpc_task::TaskStatusError::Finished,
            expected: rpc_task::TaskStatusError::InProgress,
        }));
    }

    #[test]
    fn task_withdraw_reports_structured_unsupported_for_explicitly_unsupported_variant() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(crate::test_coin::TestCoin::new("TEST")))).unwrap();
        let req = WithdrawRequest::new("TEST".to_owned(), None, "receiver".to_owned(), 1.into(), false, None);
        let init = block_on(init_withdraw(ctx.clone(), req)).unwrap();
        let mut terminal_status = None;
        for _ in 0..100 {
            let status = match block_on(withdraw_status(ctx.clone(), WithdrawStatusRequest {
                task_id: init.task_id,
                forget_if_finished: false,
            })) {
                Ok(status) => status,
                Err(e) => panic!("withdraw_status failed: {}", e),
            };
            if !matches!(status, WithdrawCompatRpcStatus::InProgress(_)) {
                terminal_status = Some(status);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let status = terminal_status.expect("withdraw task did not reach a terminal status");

        assert!(matches!(
            status,
            WithdrawCompatRpcStatus::Error(WithdrawError::CoinDoesntSupportInitWithdraw { coin }) if coin == "TEST"
        ));
    }
}
