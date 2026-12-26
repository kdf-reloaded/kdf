use crate::manager::{RpcTaskManager, RpcTaskManagerWeak};
use crate::{FinishedTaskResult, RpcTask, RpcTaskError, RpcTaskResult, TaskId, TaskStatus};
use common::custom_futures::FutureTimerExt;
use futures::channel::oneshot;
use mm2_err_handle::prelude::*;
use std::sync::MutexGuard;
use std::time::Duration;

type TaskManagerLock<'a, Task> = MutexGuard<'a, RpcTaskManager<Task>>;

pub struct RpcTaskHandle<Task: RpcTask> {
    pub(crate) task_manager: RpcTaskManagerWeak<Task>,
    pub(crate) task_id: TaskId,
}

impl<Task: RpcTask> RpcTaskHandle<Task> {
    pub(crate) fn abort(self) {
        self.lock_and_then(|mut task_manager| task_manager.cancel_task(self.task_id))
            .ok();
    }

    fn lock_and_then<F, T>(&self, f: F) -> RpcTaskResult<T>
    where
        F: FnOnce(TaskManagerLock<Task>) -> RpcTaskResult<T>,
    {
        let arc = self
            .task_manager
            .upgrade()
            .or_mm_err(|| RpcTaskError::Internal("RpcTaskManager is not available".to_owned()))?;
        let lock = arc
            .lock()
            .map_to_mm(|e| RpcTaskError::Internal(format!("RpcTaskManager is not available: {}", e)))?;
        f(lock)
    }

    fn update_task_status(&self, status: TaskStatus<Task>) -> RpcTaskResult<()> {
        self.lock_and_then(|mut task_manager| task_manager.update_task_status(self.task_id, status))
    }

    /// The id of this task, as `init` answered it. Task ids are unique within a process.
    pub fn task_id(&self) -> TaskId { self.task_id }

    /// Runs `action` under the lock of the task registry, only while this task is still registered there, that is,
    /// has not been cancelled. A cancel handler that acts under the same lock right after its cancel succeeded
    /// therefore sees the effect of `action` whole or not at all, and a task that is cancelled while it runs on can no
    /// longer start what `action` starts (CRD ch.55, status note of 2026-12-18 after R55.11.8, item 1).
    ///
    /// `action` must not take the registry lock and should be short: every status read and cancel of the family waits
    /// for it.
    ///
    /// # Errors
    ///
    /// [`RpcTaskError::Canceled`] if the task was cancelled; `action` is not run. [`RpcTaskError::Internal`] if the
    /// registry is not available.
    pub fn run_if_registered<F, T>(&self, action: F) -> RpcTaskResult<T>
    where
        F: FnOnce() -> T,
    {
        self.lock_and_then(|task_manager| {
            if task_manager.contains(self.task_id) {
                Ok(action())
            } else {
                MmError::err(RpcTaskError::Canceled)
            }
        })
    }

    pub fn update_in_progress_status(&self, in_progress: Task::InProgressStatus) -> RpcTaskResult<()> {
        self.update_task_status(TaskStatus::InProgress(in_progress))
    }

    /// The completion step of a task whose last action must not be undone by a cancel, such as the registration of a
    /// coin (CRD ch.55, status note of 2026-12-17 after R55.2.16). The task takes it right before that action.
    ///
    /// The step and a cancel exclude each other. Once the step is taken a cancel is refused as if the task had
    /// finished, so the task must not wait for a network, a device or the user from then on.
    ///
    /// # Errors
    ///
    /// [`RpcTaskError::Canceled`] if the task was cancelled: it must not perform the action.
    pub fn begin_completion(&self) -> RpcTaskResult<()> {
        self.lock_and_then(|mut task_manager| task_manager.begin_completion(self.task_id))
    }

    pub async fn wait_for_user_action(
        &self,
        timeout: Duration,
        awaiting_status: Task::AwaitingStatus,
    ) -> RpcTaskResult<Task::UserAction> {
        let (user_action_tx, user_action_rx) = oneshot::channel();
        // Set the status to 'UserActionRequired' to let the user know that we are waiting for an action.
        self.update_task_status(TaskStatus::UserActionRequired {
            awaiting_status,
            user_action_tx,
        })?;

        // Wait for the user action.
        user_action_rx
            .timeout(timeout)
            .await?
            .map_to_mm(|_canceled| RpcTaskError::Canceled)
    }

    /// Records the task result. Returns `false` if the result could not be recorded
    /// because the task was cancelled or its manager is gone.
    pub(crate) fn finish(self, result: Result<Task::Item, MmError<Task::Error>>) -> bool {
        let task_result = Self::prepare_task_result(result);
        self.lock_and_then(|mut task_manager| {
            task_manager.update_task_status(self.task_id, TaskStatus::Ready(task_result))
        })
        .is_ok()
    }

    fn prepare_task_result(
        result: Result<Task::Item, MmError<Task::Error>>,
    ) -> FinishedTaskResult<Task::Item, Task::Error> {
        match result {
            Ok(task_item) => FinishedTaskResult::ok(task_item),
            Err(task_error) => FinishedTaskResult::Err(task_error),
        }
    }
}
