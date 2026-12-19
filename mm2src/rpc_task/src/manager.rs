use crate::task::RpcTaskTypes;
use crate::{AtomicTaskId, FinishedTaskResult, RpcTask, RpcTaskError, RpcTaskHandle, RpcTaskResult, RpcTaskStatus,
            RpcTaskStatusAlias, TaskAbortHandle, TaskAbortHandler, TaskId, TaskStatus, TaskStatusError,
            UserActionSender};
use common::executor::spawn;
use common::log::{debug, warn};
use futures::channel::oneshot;
use futures::future::{select, Either};
use mm2_err_handle::prelude::*;
use mm2_rpc::mm_protocol::MmRpcResult;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

pub type RpcTaskManagerShared<Task> = Arc<Mutex<RpcTaskManager<Task>>>;
pub(crate) type RpcTaskManagerWeak<Task> = Weak<Mutex<RpcTaskManager<Task>>>;

static NEXT_RPC_TASK_ID: AtomicTaskId = AtomicTaskId::new(0);

fn next_rpc_task_id() -> TaskId { NEXT_RPC_TASK_ID.fetch_add(1, Ordering::Relaxed) }

pub struct RpcTaskManager<Task: RpcTask> {
    tasks: HashMap<TaskId, TaskStatusExt<Task>>,
}

impl<Task: RpcTask> Default for RpcTaskManager<Task> {
    fn default() -> Self { RpcTaskManager { tasks: HashMap::new() } }
}

impl<Task: RpcTask> RpcTaskManager<Task> {
    /// Create new instance of `RpcTaskHandle` attached to the only one `RpcTask`.
    /// This function registers corresponding RPC task in the `RpcTaskManager` and returns the task id.
    pub fn spawn_rpc_task(this: &RpcTaskManagerShared<Task>, task: Task) -> RpcTaskResult<TaskId> {
        let (task_id, fut) = Self::register_with_future(this, task)?;
        spawn(fut);
        Ok(task_id)
    }

    /// Registers the task and returns its id with the future that runs it to its end.
    fn register_with_future(
        this: &RpcTaskManagerShared<Task>,
        task: Task,
    ) -> RpcTaskResult<(TaskId, impl Future<Output = ()> + 'static)> {
        let initial_task_status = task.initial_status();
        let (task_id, task_abort_handler) = {
            let mut task_manager = this
                .lock()
                .map_to_mm(|e| RpcTaskError::Internal(format!("RpcTaskManager is not available: {}", e)))?;
            task_manager.register_task(initial_task_status)?
        };
        let task_handle = RpcTaskHandle {
            task_manager: RpcTaskManagerShared::downgrade(this),
            task_id,
        };
        let cancel_cleanup = task.cancel_cleanup();

        let fut = async move {
            debug!("Spawn RPC task '{}'", task_id);
            let task_fut = task.run(&task_handle);
            // The abort side is polled first: a task that is ready to run when it is cancelled does not run on (CRD
            // ch.55, status note of 2026-12-17 after R55.2.16, item 5).
            let task_result = match select(task_abort_handler, task_fut).await {
                // The task has been aborted from outside.
                Either::Left((_aborted, _task)) => None,
                // The task has finished.
                Either::Right((task_result, _abort_handler)) => Some(task_result),
            };
            // We can't finish or abort the task in the match statement above since `task_handle` is borrowed here:
            // `task.run(&task_handle)`.
            let cancelled = match task_result {
                Some(task_result) => {
                    debug!("RPC task '{}' has been finished", task_id);
                    // The result is dropped if the task was cancelled while it was finishing.
                    !task_handle.finish(task_result)
                },
                None => {
                    debug!("RPC task '{}' has been aborted", task_id);
                    task_handle.abort();
                    true
                },
            };
            if let (true, Some(cleanup)) = (cancelled, cancel_cleanup) {
                cleanup().await;
            }
        };
        Ok((task_id, fut))
    }

    /// Returns a task status if it exists, otherwise returns `None`.
    pub fn task_status(&mut self, task_id: TaskId, forget_if_ready: bool) -> Option<RpcTaskStatusAlias<Task>> {
        let entry = match self.tasks.entry(task_id) {
            Entry::Occupied(entry) => entry,
            Entry::Vacant(_) => return None,
        };
        let rpc_status = match entry.get() {
            TaskStatusExt::InProgress { status, .. } => RpcTaskStatus::InProgress(status.clone()),
            TaskStatusExt::Awaiting { status, .. } => RpcTaskStatus::UserActionRequired(status.clone()),
            TaskStatusExt::Ready(ready) => {
                // Split the stored terminal result into the canonical `Ok`/`Error` statuses so the
                // serialized `status` field matches what GUI clients expect (`Ok` on success,
                // `Error` on failure) instead of a single non-standard terminal status.
                let rpc_status = match ready.clone() {
                    MmRpcResult::Ok { result } => RpcTaskStatus::Ok(result),
                    MmRpcResult::Err(e) => RpcTaskStatus::Error(e),
                };
                if forget_if_ready {
                    entry.remove();
                }
                rpc_status
            },
        };
        Some(rpc_status)
    }

    pub fn new_shared() -> RpcTaskManagerShared<Task> { Arc::new(Mutex::new(Self::default())) }

    pub fn contains(&self, task_id: TaskId) -> bool { self.tasks.contains_key(&task_id) }

    /// Cancel task if it's in progress. A task that has taken its completion step
    /// ([`RpcTaskHandle::begin_completion`]) is refused like a finished one, and goes on.
    pub fn cancel_task(&mut self, task_id: TaskId) -> RpcTaskResult<()> {
        match self.tasks.entry(task_id) {
            Entry::Occupied(entry) => match entry.get() {
                TaskStatusExt::InProgress { completing: false, .. }
                | TaskStatusExt::Awaiting { completing: false, .. } => {
                    entry.remove();
                    Ok(())
                },
                TaskStatusExt::InProgress { completing: true, .. }
                | TaskStatusExt::Awaiting { completing: true, .. }
                | TaskStatusExt::Ready(_) => MmError::err(RpcTaskError::UnexpectedTaskStatus {
                    task_id,
                    actual: TaskStatusError::Finished,
                    expected: TaskStatusError::InProgress,
                }),
            },
            Entry::Vacant(_) => MmError::err(RpcTaskError::NoSuchTask(task_id)),
        }
    }

    /// See [`RpcTaskHandle::begin_completion`].
    pub(crate) fn begin_completion(&mut self, task_id: TaskId) -> RpcTaskResult<()> {
        match self.tasks.get_mut(&task_id) {
            Some(TaskStatusExt::InProgress { completing, .. }) | Some(TaskStatusExt::Awaiting { completing, .. }) => {
                *completing = true;
                Ok(())
            },
            Some(TaskStatusExt::Ready(_)) => {
                MmError::err(self.rpc_task_error_if_not_found(task_id, TaskStatusError::InProgress))
            },
            None => MmError::err(RpcTaskError::Canceled),
        }
    }

    pub(crate) fn register_task(
        &mut self,
        task_initial_in_progress_status: Task::InProgressStatus,
    ) -> RpcTaskResult<(TaskId, TaskAbortHandler)> {
        let task_id = next_rpc_task_id();
        let (abort_handle, abort_handler) = oneshot::channel();
        match self.tasks.entry(task_id) {
            Entry::Occupied(_entry) => MmError::err(RpcTaskError::UnexpectedTaskStatus {
                task_id,
                actual: TaskStatusError::InProgress,
                expected: TaskStatusError::Idle,
            }),
            Entry::Vacant(entry) => {
                entry.insert(TaskStatusExt::InProgress {
                    status: task_initial_in_progress_status,
                    abort_handle,
                    completing: false,
                });
                Ok((task_id, abort_handler))
            },
        }
    }

    pub(crate) fn update_task_status(&mut self, task_id: TaskId, status: TaskStatus<Task>) -> RpcTaskResult<()> {
        match status {
            TaskStatus::Ready(result) => self.on_task_finished(task_id, result),
            TaskStatus::InProgress(in_progress) => self.update_in_progress_status(task_id, in_progress),
            TaskStatus::UserActionRequired {
                awaiting_status,
                user_action_tx,
            } => self.set_task_is_waiting_for_user_action(task_id, awaiting_status, user_action_tx),
        }
    }

    fn rpc_task_error_if_not_found(&self, task_id: TaskId, expected: TaskStatusError) -> RpcTaskError {
        let actual = match self.tasks.get(&task_id) {
            Some(TaskStatusExt::InProgress { .. }) => TaskStatusError::InProgress,
            Some(TaskStatusExt::Awaiting { .. }) => TaskStatusError::AwaitingUserAction,
            Some(TaskStatusExt::Ready(_)) => TaskStatusError::Finished,
            None => return RpcTaskError::NoSuchTask(task_id),
        };
        RpcTaskError::UnexpectedTaskStatus {
            task_id,
            actual,
            expected,
        }
    }

    fn on_task_finished(
        &mut self,
        task_id: TaskId,
        task_result: FinishedTaskResult<Task::Item, Task::Error>,
    ) -> RpcTaskResult<()> {
        match self.tasks.entry(task_id) {
            Entry::Occupied(mut entry) => {
                entry.insert(TaskStatusExt::Ready(task_result));
                Ok(())
            },
            // The task was cancelled while it was finishing. A cancelled task is not observable,
            // so its result must not reappear.
            Entry::Vacant(_) => {
                warn!("Finished task '{}' was not ongoing", task_id);
                MmError::err(RpcTaskError::NoSuchTask(task_id))
            },
        }
    }

    fn update_in_progress_status(&mut self, task_id: TaskId, status: Task::InProgressStatus) -> RpcTaskResult<()> {
        match self.tasks.remove(&task_id) {
            Some(TaskStatusExt::InProgress {
                abort_handle,
                completing,
                ..
            })
            | Some(TaskStatusExt::Awaiting {
                abort_handle,
                completing,
                ..
            }) => {
                // Insert new in-progress status to the tasks container.
                self.tasks.insert(task_id, TaskStatusExt::InProgress {
                    status,
                    abort_handle,
                    completing,
                });
                Ok(())
            },
            Some(ready @ TaskStatusExt::Ready(_)) => {
                // Return the task result to the tasks container.
                self.tasks.insert(task_id, ready);
                MmError::err(RpcTaskError::UnexpectedTaskStatus {
                    task_id,
                    actual: TaskStatusError::Finished,
                    expected: TaskStatusError::InProgress,
                })
            },
            None => MmError::err(RpcTaskError::NoSuchTask(task_id)),
        }
    }

    fn set_task_is_waiting_for_user_action(
        &mut self,
        task_id: TaskId,
        status: Task::AwaitingStatus,
        action_sender: UserActionSender<Task::UserAction>,
    ) -> RpcTaskResult<()> {
        match self.tasks.remove(&task_id) {
            Some(TaskStatusExt::InProgress {
                status: next_in_progress_status,
                abort_handle,
                completing,
            }) => {
                // Insert new awaiting status to the tasks container.
                self.tasks.insert(task_id, TaskStatusExt::Awaiting {
                    status,
                    abort_handle,
                    action_sender,
                    next_in_progress_status,
                    completing,
                });
                Ok(())
            },
            Some(unexpected) => {
                // Return the status to the tasks container.
                self.tasks.insert(task_id, unexpected);
                MmError::err(self.rpc_task_error_if_not_found(task_id, TaskStatusError::InProgress))
            },
            None => MmError::err(RpcTaskError::NoSuchTask(task_id)),
        }
    }

    /// Notify a spawned interrupted RPC task about the user action if it await the action.
    pub fn on_user_action(&mut self, task_id: TaskId, user_action: Task::UserAction) -> RpcTaskResult<()> {
        match self.tasks.remove(&task_id) {
            Some(TaskStatusExt::Awaiting {
                action_sender,
                abort_handle,
                next_in_progress_status: status,
                completing,
                ..
            }) => {
                let result = action_sender
                    .send(user_action)
                    // The task seems to be canceled/aborted for some reason.
                    .map_to_mm(|_user_action| RpcTaskError::Canceled);
                // Insert new in-progress status to the tasks container.
                self.tasks.insert(task_id, TaskStatusExt::InProgress {
                    status,
                    abort_handle,
                    completing,
                });
                result
            },
            Some(unexpected) => {
                // Return the unexpected status to the tasks container.
                self.tasks.insert(task_id, unexpected);
                MmError::err(self.rpc_task_error_if_not_found(task_id, TaskStatusError::AwaitingUserAction))
            },
            None => MmError::err(RpcTaskError::NoSuchTask(task_id)),
        }
    }
}

/// `TaskStatus` extended with `TaskAbortHandle`.
/// This is stored in the [`RpcTaskManager::tasks`] container.
enum TaskStatusExt<Task: RpcTaskTypes> {
    InProgress {
        status: Task::InProgressStatus,
        abort_handle: TaskAbortHandle,
        /// Set by [`RpcTaskHandle::begin_completion`]: the task can no longer be cancelled. It outlives every
        /// change of the status.
        completing: bool,
    },
    Awaiting {
        status: Task::AwaitingStatus,
        action_sender: UserActionSender<Task::UserAction>,
        abort_handle: TaskAbortHandle,
        next_in_progress_status: Task::InProgressStatus,
        /// As in [`TaskStatusExt::InProgress`].
        completing: bool,
    },
    Ready(FinishedTaskResult<Task::Item, Task::Error>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use derive_more::Display;
    use futures::FutureExt;
    use mm2_rpc::mm_protocol::MmRpcResult;
    use ser_error_derive::SerializeErrorType;
    use std::sync::atomic::AtomicBool;

    #[allow(dead_code)]
    #[derive(Clone, Display, Serialize, SerializeErrorType)]
    #[serde(tag = "error_type", content = "error_data")]
    enum DummyError {
        #[display(fmt = "dummy")]
        Dummy,
    }

    struct DummyTask;

    impl RpcTaskTypes for DummyTask {
        type Item = String;
        type Error = DummyError;
        type InProgressStatus = &'static str;
        type AwaitingStatus = &'static str;
        type UserAction = ();
    }

    #[async_trait]
    impl RpcTask for DummyTask {
        fn initial_status(&self) -> Self::InProgressStatus { "initial" }

        async fn run(self, _task_handle: &RpcTaskHandle<Self>) -> Result<Self::Item, MmError<Self::Error>> {
            Ok("done".to_owned())
        }
    }

    #[test]
    fn cancel_in_progress_task_removes_it() {
        let mut manager = RpcTaskManager::<DummyTask>::default();
        let (task_id, _abort_handler) = manager
            .register_task("initial")
            .unwrap_or_else(|e| panic!("register_task failed: {}", e));

        manager
            .cancel_task(task_id)
            .unwrap_or_else(|e| panic!("cancel_task failed: {}", e));

        assert!(!manager.contains(task_id));
    }

    #[test]
    fn cancel_finished_task_fails_and_keeps_task_registered() {
        let mut manager = RpcTaskManager::<DummyTask>::default();
        let (task_id, _abort_handler) = manager
            .register_task("initial")
            .unwrap_or_else(|e| panic!("register_task failed: {}", e));
        manager
            .update_task_status(task_id, TaskStatus::Ready(MmRpcResult::ok("done".to_owned())))
            .unwrap_or_else(|e| panic!("update_task_status failed: {}", e));

        let err = manager.cancel_task(task_id).unwrap_err().into_inner();

        assert!(matches!(err, RpcTaskError::UnexpectedTaskStatus {
            actual: TaskStatusError::Finished,
            expected: TaskStatusError::InProgress,
            ..
        }));
        assert!(manager.contains(task_id));
    }

    #[test]
    fn cancelled_task_result_is_not_recorded() {
        let mut manager = RpcTaskManager::<DummyTask>::default();
        let (task_id, _abort_handler) = manager
            .register_task("initial")
            .unwrap_or_else(|e| panic!("register_task failed: {}", e));
        manager
            .cancel_task(task_id)
            .unwrap_or_else(|e| panic!("cancel_task failed: {}", e));

        let err = manager
            .update_task_status(task_id, TaskStatus::Ready(MmRpcResult::ok("done".to_owned())))
            .unwrap_err()
            .into_inner();

        assert!(matches!(err, RpcTaskError::NoSuchTask(id) if id == task_id));
        assert!(!manager.contains(task_id));
        assert!(manager.task_status(task_id, false).is_none());
    }

    #[test]
    fn repeated_cancel_answers_no_such_task() {
        let mut manager = RpcTaskManager::<DummyTask>::default();
        let (task_id, _abort_handler) = manager
            .register_task("initial")
            .unwrap_or_else(|e| panic!("register_task failed: {}", e));
        manager
            .cancel_task(task_id)
            .unwrap_or_else(|e| panic!("cancel_task failed: {}", e));

        let err = manager.cancel_task(task_id).unwrap_err().into_inner();

        assert!(matches!(err, RpcTaskError::NoSuchTask(id) if id == task_id));
    }

    type ScriptedBody = Box<dyn FnOnce(&RpcTaskHandle<ScriptedTask>) -> String + Send>;

    /// A task that waits for `go` and then runs `body`.
    struct ScriptedTask {
        go: oneshot::Receiver<()>,
        body: ScriptedBody,
    }

    impl RpcTaskTypes for ScriptedTask {
        type Item = String;
        type Error = DummyError;
        type InProgressStatus = &'static str;
        type AwaitingStatus = &'static str;
        type UserAction = ();
    }

    #[async_trait]
    impl RpcTask for ScriptedTask {
        fn initial_status(&self) -> Self::InProgressStatus { "initial" }

        async fn run(self, task_handle: &RpcTaskHandle<Self>) -> Result<Self::Item, MmError<Self::Error>> {
            let _ = self.go.await;
            Ok((self.body)(task_handle))
        }
    }

    fn cancel(manager: &RpcTaskManagerShared<ScriptedTask>, task_id: TaskId) -> RpcTaskResult<()> {
        manager.lock().unwrap().cancel_task(task_id)
    }

    /// T55.22 (a): the task is ready to run, for the first time or after a wait, when it is cancelled.
    #[test]
    fn t55_22_a_a_cancelled_task_that_is_ready_to_run_does_not_run_on() {
        for started in [false, true] {
            let manager = RpcTaskManager::new_shared();
            let ran_on = Arc::new(AtomicBool::new(false));
            let (go_tx, go) = oneshot::channel();
            let body = {
                let ran_on = ran_on.clone();
                move |_: &RpcTaskHandle<ScriptedTask>| {
                    ran_on.store(true, Ordering::SeqCst);
                    "done".to_owned()
                }
            };
            let task = ScriptedTask {
                go,
                body: Box::new(body),
            };
            let (task_id, fut) = RpcTaskManager::register_with_future(&manager, task).unwrap();
            let mut fut = Box::pin(fut);
            if started {
                assert!(fut.as_mut().now_or_never().is_none(), "the task waits");
            }
            go_tx.send(()).unwrap();

            cancel(&manager, task_id).unwrap();

            assert!(fut.now_or_never().is_some(), "the cancelled task has ended");
            assert!(
                !ran_on.load(Ordering::SeqCst),
                "the cancelled task ran on (started: {started})"
            );
            assert!(manager.lock().unwrap().task_status(task_id, false).is_none());
        }
    }

    fn assert_refused_as_finished(answer: RpcTaskResult<()>, task_id: TaskId) {
        match answer.map_err(MmError::into_inner) {
            Err(RpcTaskError::UnexpectedTaskStatus {
                task_id: refused,
                actual: TaskStatusError::Finished,
                expected: TaskStatusError::InProgress,
            }) => assert_eq!(refused, task_id),
            other => panic!("unexpected answer of the cancel: {:?}", other),
        }
    }

    /// Runs a task with `body` to its end, polled by hand, and returns its manager and id.
    fn run_scripted(
        body: impl FnOnce(&RpcTaskHandle<ScriptedTask>) -> String + Send + 'static,
    ) -> (RpcTaskManagerShared<ScriptedTask>, TaskId) {
        let manager = RpcTaskManager::new_shared();
        let (go_tx, go) = oneshot::channel();
        go_tx.send(()).unwrap();
        let task = ScriptedTask {
            go,
            body: Box::new(body),
        };
        let (task_id, fut) = RpcTaskManager::register_with_future(&manager, task).unwrap();
        assert!(fut.now_or_never().is_some(), "the task has ended");
        (manager, task_id)
    }

    fn cancel_by_handle(task_handle: &RpcTaskHandle<ScriptedTask>) -> RpcTaskResult<()> {
        cancel(&task_handle.task_manager.upgrade().unwrap(), task_handle.task_id)
    }

    /// CRD ch.55, status note of 2026-12-18 after R55.11.8, item 1: a registered task runs the action under the
    /// registry lock and gets its value; the handle names the task by the id `init` answered.
    #[test]
    fn run_if_registered_runs_the_action_of_a_registered_task() {
        let (action_tx, action_rx) = std::sync::mpsc::channel();
        let (manager, task_id) = run_scripted(move |task_handle| {
            let id = task_handle.task_id();
            let in_registry = task_handle.run_if_registered(|| {
                // The registry lock is held: no other caller can take it now.
                let manager = task_handle.task_manager.upgrade().unwrap();
                let busy = manager.try_lock().is_err();
                drop(manager);
                busy
            });
            action_tx.send((id, in_registry.map_err(MmError::into_inner))).unwrap();
            "done".to_owned()
        });

        let (id, in_registry) = action_rx.recv().unwrap();
        assert_eq!(id, task_id);
        assert!(matches!(in_registry, Ok(true)), "{:?}", in_registry);
        assert!(manager.lock().unwrap().task_status(task_id, false).is_some());
    }

    /// T55.24 (a), the registry side: a task that is cancelled while it runs on can no longer run the action.
    #[test]
    fn t55_24_a_a_cancelled_task_does_not_run_the_action() {
        let (action_tx, action_rx) = std::sync::mpsc::channel();
        let (manager, task_id) = run_scripted(move |task_handle| {
            cancel_by_handle(task_handle).unwrap();
            let ran = Arc::new(AtomicBool::new(false));
            let answer = task_handle.run_if_registered(|| ran.store(true, Ordering::SeqCst));
            action_tx
                .send((ran.load(Ordering::SeqCst), answer.map_err(MmError::into_inner)))
                .unwrap();
            "done".to_owned()
        });

        let (ran, answer) = action_rx.recv().unwrap();
        assert!(!ran, "the action of a cancelled task ran");
        assert!(matches!(answer, Err(RpcTaskError::Canceled)), "{:?}", answer);
        assert!(manager.lock().unwrap().task_status(task_id, false).is_none());
    }

    /// T55.22 (b).
    #[test]
    fn t55_22_b_the_completion_step_of_a_cancelled_task_fails() {
        let (step_tx, step_rx) = std::sync::mpsc::channel();
        let (manager, task_id) = run_scripted(move |task_handle| {
            cancel_by_handle(task_handle).unwrap();
            step_tx.send(task_handle.begin_completion()).unwrap();
            "done".to_owned()
        });

        let step = step_rx.recv().unwrap().map_err(MmError::into_inner);
        assert!(matches!(step, Err(RpcTaskError::Canceled)), "{:?}", step);
        assert!(manager.lock().unwrap().task_status(task_id, false).is_none());
    }

    /// T55.22 (c): a cancel after the completion step, also after a change of the progress value.
    #[test]
    fn t55_22_c_a_cancel_after_the_completion_step_is_refused_and_the_result_is_readable() {
        let (manager, task_id) = run_scripted(|task_handle| {
            task_handle.begin_completion().unwrap();
            assert_refused_as_finished(cancel_by_handle(task_handle), task_handle.task_id);
            task_handle.update_in_progress_status("finishing").unwrap();
            assert_refused_as_finished(cancel_by_handle(task_handle), task_handle.task_id);
            "done".to_owned()
        });

        assert_refused_as_finished(cancel(&manager, task_id), task_id);
        match manager.lock().unwrap().task_status(task_id, false) {
            Some(RpcTaskStatus::Ok(result)) => assert_eq!(result, "done"),
            _ => panic!("the result must be readable"),
        };
    }

    /// T55.22 (c) with user actions: the completion step is taken before and while a user action is awaited, and it
    /// outlives the action and a progress value that ends the wait.
    #[test]
    fn t55_22_c_the_completion_step_outlives_a_user_action() {
        let await_action = |manager: &mut RpcTaskManager<DummyTask>, task_id| {
            let (user_action_tx, user_action_rx) = oneshot::channel();
            manager
                .update_task_status(task_id, TaskStatus::UserActionRequired {
                    awaiting_status: "awaiting",
                    user_action_tx,
                })
                .unwrap();
            user_action_rx
        };

        for step_while_awaiting in [false, true] {
            for answered in [false, true] {
                let mut manager = RpcTaskManager::<DummyTask>::default();
                let (task_id, _abort_handler) = manager.register_task("initial").unwrap();
                let _user_action_rx = if step_while_awaiting {
                    let user_action_rx = await_action(&mut manager, task_id);
                    manager.begin_completion(task_id).unwrap();
                    user_action_rx
                } else {
                    manager.begin_completion(task_id).unwrap();
                    await_action(&mut manager, task_id)
                };
                assert_refused_as_finished(manager.cancel_task(task_id), task_id);

                if answered {
                    manager.on_user_action(task_id, ()).unwrap();
                } else {
                    manager
                        .update_task_status(task_id, TaskStatus::InProgress("finishing"))
                        .unwrap();
                }
                assert_refused_as_finished(manager.cancel_task(task_id), task_id);

                manager
                    .update_task_status(task_id, TaskStatus::Ready(MmRpcResult::ok("done".to_owned())))
                    .unwrap();
                assert!(matches!(
                    manager.task_status(task_id, false),
                    Some(RpcTaskStatus::Ok(result)) if result == "done"
                ));
            }
        }
    }
}
