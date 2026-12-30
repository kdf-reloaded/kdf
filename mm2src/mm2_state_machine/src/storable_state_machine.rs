//! Persistence-aware state machine extension with event sourcing.
//!
//! Builds on `state_machine` to add:
//! - Event recording on every state transition
//! - DB-backed storage for machine state and events
//! - Reentrancy locks preventing duplicate execution
//! - Recovery: recreate a machine from stored events and resume

use crate::prelude::*;
use crate::state_machine::{ChangeGuard, ErrorGuard, ResultGuard};
use async_trait::async_trait;

/// Marker for the very first state of a storable machine. This state has no
/// `StorableState` impl (it hasn't produced an event yet) but can transition
/// to the first storable state via `ChangeInitialStateExt`.
pub trait InitialState {
    type StateMachine: StorableStateMachine;
}

/// Hook called on every state transition so the machine can react (e.g. update
/// in-memory context, emit SSE events).
#[async_trait]
pub trait OnNewState<S>: StateMachineTrait {
    async fn on_new_state(&mut self, state: &S) -> Result<(), <Self as StateMachineTrait>::Error>;
}

/// Serializable representation of a machine's state for DB storage.
pub trait StateMachineDbRepr: Send {
    type Event: Send;

    /// Append an event to this representation (used during replay/recovery).
    fn add_event(&mut self, event: Self::Event);
}

/// Backend for persisting machine representations and events.
#[async_trait]
pub trait StateMachineStorage: Send + Sync {
    type MachineId: Send + Sync;
    type DbRepr: StateMachineDbRepr;
    type Error: Send;

    /// Persist the initial machine representation.
    async fn store_repr(&mut self, id: Self::MachineId, repr: Self::DbRepr) -> Result<(), Self::Error>;

    /// Load a machine's representation from storage.
    async fn get_repr(&self, id: Self::MachineId) -> Result<Self::DbRepr, Self::Error>;

    /// Check whether a record for this ID already exists.
    async fn has_record_for(&mut self, id: &Self::MachineId) -> Result<bool, Self::Error>;

    /// Append a single event to the machine's event log.
    async fn store_event(
        &mut self,
        id: Self::MachineId,
        event: <Self::DbRepr as StateMachineDbRepr>::Event,
    ) -> Result<(), Self::Error>;

    /// Return IDs of all machines that haven't been marked finished.
    async fn get_unfinished(&self) -> Result<Vec<Self::MachineId>, Self::Error>;

    /// Mark a machine as finished (no longer returned by `get_unfinished`).
    async fn mark_finished(&mut self, id: Self::MachineId) -> Result<(), Self::Error>;
}

/// A state that can be restored from storage and converted back into a live `State`.
pub trait RestoredState: StorableState + Send {
    fn into_state(self: Box<Self>) -> Box<dyn State<StateMachine = Self::StateMachine>>;
}

// Any StorableState that is also a State can trivially become a RestoredState.
impl<T: StorableState + State<StateMachine = Self::StateMachine> + Send> RestoredState for T {
    fn into_state(self: Box<Self>) -> Box<dyn State<StateMachine = Self::StateMachine>> { self }
}

/// Wraps a machine that was recreated from stored events.
pub struct RestoredMachine<M: StorableStateMachine> {
    machine: M,
}

impl<M: StorableStateMachine> RestoredMachine<M> {
    pub fn new(machine: M) -> Self { RestoredMachine { machine } }

    /// The recreated machine itself, for a caller that runs one step of a state by hand instead of resuming the
    /// machine (a manual recovery).
    pub fn into_inner(self) -> M { self.machine }

    /// Resume execution from a recovered state.
    pub async fn kickstart(
        &mut self,
        from_state: Box<dyn RestoredState<StateMachine = M>>,
    ) -> Result<M::Result, M::Error> {
        let event = from_state.get_event();
        self.machine.on_kickstart_event(event);
        self.machine.run(from_state.into_state()).await
    }
}

/// What a machine answers before the event of a transition is applied and stored
/// ([`StorableStateMachine::before_store`]). `E` is the machine's error: the run ends with it.
#[derive(Debug, Eq, PartialEq)]
pub enum TransitionAnswer<E> {
    /// Apply and store the event and go on to the next state.
    StoreAndGo,
    /// Apply and store the event, then end the run with the error: the next state does not run.
    StoreAndEnd(E),
    /// Neither apply nor store the event: the run ends with the error, and the machine is as it was before the
    /// transition.
    EndWithoutStoring(E),
}

/// Full storable state machine contract. Implementors provide storage wiring,
/// reentrancy logic, and context lifecycle hooks.
#[async_trait]
pub trait StorableStateMachine: Send + Sync + Sized + 'static {
    type Storage: StateMachineStorage;
    type Result: Send;
    type Error: From<<Self::Storage as StateMachineStorage>::Error> + Send;
    type ReentrancyLock: Send;
    type RecreateCtx: Send;
    type RecreateError: Send;

    /// Serialize current machine state for DB storage.
    fn to_db_repr(&self) -> <Self::Storage as StateMachineStorage>::DbRepr;

    /// Mutable access to the storage backend.
    fn storage(&mut self) -> &mut Self::Storage;

    /// Unique identifier for this machine instance.
    fn id(&self) -> <Self::Storage as StateMachineStorage>::MachineId;

    /// Recreate a machine and its current state from stored events.
    async fn recreate_machine(
        id: <Self::Storage as StateMachineStorage>::MachineId,
        storage: Self::Storage,
        repr: <Self::Storage as StateMachineStorage>::DbRepr,
        from_repr_ctx: Self::RecreateCtx,
    ) -> Result<(RestoredMachine<Self>, Box<dyn RestoredState<StateMachine = Self>>), Self::RecreateError>;

    /// Persist a single event (delegates to storage).
    async fn store_event(
        &mut self,
        event: <<Self::Storage as StateMachineStorage>::DbRepr as StateMachineDbRepr>::Event,
    ) -> Result<(), <Self::Storage as StateMachineStorage>::Error> {
        let id = self.id();
        self.storage().store_event(id, event).await
    }

    /// Mark this machine as finished in storage.
    async fn mark_finished(&mut self) -> Result<(), <Self::Storage as StateMachineStorage>::Error> {
        let id = self.id();
        self.storage().mark_finished(id).await
    }

    /// Acquire a reentrancy lock preventing parallel execution of the same machine.
    async fn acquire_reentrancy_lock(&self) -> Result<Self::ReentrancyLock, Self::Error>;

    /// Spawn a task that periodically renews the reentrancy lock.
    fn spawn_reentrancy_lock_renew(&mut self, guard: Self::ReentrancyLock);

    /// Initialize any additional runtime context (spawn background tasks, etc.).
    fn init_additional_context(&mut self);

    /// Clean up the runtime context that [`StorableStateMachine::init_additional_context`] set up. It is called once
    /// whenever a run that got past its start ends: after a final state (once the machine is marked finished), after
    /// a failure to mark it finished, and after an error of a state or a transition. It is not called when the start
    /// itself failed, as nothing was set up then and the machine's identifier may belong to another run (CRD ch.52
    /// R5, R59).
    fn clean_up_context(&mut self);

    /// Decide, before anything of a transition happens, whether its event is applied and stored and whether the
    /// run goes on. It is asked by every transition of a storable state, before [`StorableStateMachine::on_event`].
    /// The default stores every event and goes on.
    fn before_store(
        &mut self,
        _event: &<<Self::Storage as StateMachineStorage>::DbRepr as StateMachineDbRepr>::Event,
    ) -> TransitionAnswer<Self::Error> {
        TransitionAnswer::StoreAndGo
    }

    /// React to a state event during normal execution (e.g. update in-memory state).
    fn on_event(&mut self, event: &<<Self::Storage as StateMachineStorage>::DbRepr as StateMachineDbRepr>::Event);

    /// React to the event of the state we're resuming from after recovery.
    fn on_kickstart_event(
        &mut self,
        event: <<Self::Storage as StateMachineStorage>::DbRepr as StateMachineDbRepr>::Event,
    );
}

// StorableStateMachine must NOT also be a StandardStateMachine — the two use
// different transition helpers (ChangeStateOnNewExt vs ChangeStateExt).
impl<T: StorableStateMachine> !StandardStateMachine for T {}

// An InitialState hasn't produced an event yet, so it must not implement StorableState.
impl<T: StorableState> !InitialState for T {}

// Provide StateMachineTrait implementation for all StorableStateMachines.
// on_start acquires the reentrancy lock, persists the initial representation and sets up the runtime context.
// on_finished marks the machine complete. run cleans up the runtime context on every end of a run that got past
// its start.
#[async_trait]
impl<T: StorableStateMachine> StateMachineTrait for T {
    type Result = T::Result;
    type Error = T::Error;

    async fn on_start(&mut self) -> Result<(), Self::Error> {
        let reentrancy_lock = self.acquire_reentrancy_lock().await?;
        let id = self.id();
        if !self.storage().has_record_for(&id).await? {
            let repr = self.to_db_repr();
            self.storage().store_repr(id, repr).await?;
        }
        self.spawn_reentrancy_lock_renew(reentrancy_lock);
        self.init_additional_context();
        Ok(())
    }

    async fn on_finished(&mut self) -> Result<(), T::Error> {
        self.mark_finished().await?;
        Ok(())
    }

    /// Drives the machine like the default run, and cleans up its runtime context whenever the run ends after its
    /// start: after a final state, once the machine is marked finished or failed to be; and after an error of a
    /// state or a transition. The clean-up is called here, in the same task and at once, not left to a drop or a
    /// restart (CRD ch.52 R5, R59). A failed start ends the run with its error and cleans up nothing.
    async fn run(&mut self, mut state: Box<dyn State<StateMachine = Self>>) -> Result<Self::Result, Self::Error> {
        self.on_start().await?;
        let outcome = loop {
            match state.on_changed(self).await {
                StateResult::ChangeState(ChangeGuard { next }) => {
                    state = next;
                },
                StateResult::Finish(ResultGuard { result }) => break self.on_finished().await.map(|()| result),
                StateResult::Error(ErrorGuard { error }) => break Err(error),
            }
        };
        self.clean_up_context();
        outcome
    }
}

/// Trait binding a state to its storable machine and providing the event it produces.
pub trait StorableState {
    type StateMachine: StorableStateMachine;

    fn get_event(
        &self,
    ) -> <<<Self::StateMachine as StorableStateMachine>::Storage as StateMachineStorage>::DbRepr as StateMachineDbRepr>::Event;
}

// Auto-implement OnNewState for any StorableStateMachine + matching StorableState:
// persist the event and notify the machine.
#[async_trait]
impl<T: StorableStateMachine + Sync, S: StorableState<StateMachine = T> + Sync> OnNewState<S> for T {
    async fn on_new_state(&mut self, state: &S) -> Result<(), T::Error> {
        let event = state.get_event();
        match self.before_store(&event) {
            TransitionAnswer::EndWithoutStoring(end) => Err(end),
            TransitionAnswer::StoreAndGo => {
                self.on_event(&event);
                Ok(self.store_event(event).await?)
            },
            TransitionAnswer::StoreAndEnd(end) => {
                self.on_event(&event);
                self.store_event(event).await?;
                Err(end)
            },
        }
    }
}

/// Internal helper: persist the new state's event, then wrap it in a ChangeGuard.
async fn change_state_impl<Next>(next_state: Next, machine: &mut Next::StateMachine) -> StateResult<Next::StateMachine>
where
    Next: State + ChangeStateOnNewExt,
    Next::StateMachine: OnNewState<Next> + Sync,
{
    if let Err(e) = machine.on_new_state(&next_state).await {
        return StateResult::Error(ErrorGuard::new(e));
    }
    StateResult::ChangeState(ChangeGuard::next(next_state))
}

/// Transition helper for storable states. Like `ChangeStateExt` but also persists events.
#[async_trait]
pub trait ChangeStateOnNewExt {
    async fn change_state<Next>(next_state: Next, machine: &mut Next::StateMachine) -> StateResult<Next::StateMachine>
    where
        Self: Sized,
        Next: State + TransitionFrom<Self> + ChangeStateOnNewExt,
        Next::StateMachine: OnNewState<Next> + Sync,
    {
        change_state_impl(next_state, machine).await
    }
}

impl<M: StorableStateMachine, T: StorableState<StateMachine = M>> ChangeStateOnNewExt for T {}

/// Transition helper for the initial state (which is not itself storable).
#[async_trait]
pub trait ChangeInitialStateExt: InitialState {
    async fn change_state<Next>(next_state: Next, machine: &mut Next::StateMachine) -> StateResult<Next::StateMachine>
    where
        Self: Sized,
        Next: State + TransitionFrom<Self> + ChangeStateOnNewExt,
        Next::StateMachine: OnNewState<Next> + Sync,
    {
        change_state_impl(next_state, machine).await
    }
}

impl<M: StorableStateMachine, T: InitialState<StateMachine = M>> ChangeInitialStateExt for T {}

#[cfg(test)]
mod tests {
    use super::*;
    use common::block_on;
    use std::collections::HashMap;
    use std::convert::Infallible;

    // --- Storage mock --------------------------------------------------------

    struct MockStorage {
        unfinished: HashMap<usize, Vec<TestEvent>>,
        finished: HashMap<usize, Vec<TestEvent>>,
        /// Marking a machine finished fails.
        fail_mark: bool,
    }

    impl MockStorage {
        fn empty() -> Self {
            MockStorage {
                unfinished: HashMap::new(),
                finished: HashMap::new(),
                fail_mark: false,
            }
        }
    }

    /// The storage could not do what it was asked.
    #[derive(Debug, Eq, PartialEq)]
    struct StorageFailure;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum TestEvent {
        EnteredB,
        EnteredC,
        EnteredD,
    }

    struct TestRepr;

    impl StateMachineDbRepr for TestRepr {
        type Event = TestEvent;
        fn add_event(&mut self, _event: Self::Event) { /* no-op for tests */
        }
    }

    #[async_trait]
    impl StateMachineStorage for MockStorage {
        type MachineId = usize;
        type DbRepr = TestRepr;
        type Error = StorageFailure;

        async fn store_repr(&mut self, _id: usize, _repr: TestRepr) -> Result<(), StorageFailure> { Ok(()) }
        async fn get_repr(&self, _id: usize) -> Result<TestRepr, StorageFailure> { Ok(TestRepr) }
        async fn has_record_for(&mut self, _id: &usize) -> Result<bool, StorageFailure> { Ok(false) }

        async fn store_event(&mut self, id: usize, event: TestEvent) -> Result<(), StorageFailure> {
            self.unfinished.entry(id).or_default().push(event);
            Ok(())
        }

        async fn get_unfinished(&self) -> Result<Vec<usize>, StorageFailure> {
            Ok(self.unfinished.keys().copied().collect())
        }

        async fn mark_finished(&mut self, id: usize) -> Result<(), StorageFailure> {
            if self.fail_mark {
                return Err(StorageFailure);
            }
            let events = self.unfinished.remove(&id).unwrap();
            self.finished.insert(id, events);
            Ok(())
        }
    }

    // --- Machine -------------------------------------------------------------

    #[derive(Debug, Eq, PartialEq)]
    enum TestError {
        /// The run was ended by the answer of the machine.
        Ended,
        /// The machine could not start.
        NotStarted,
        /// The storage failed.
        Storage,
    }

    impl From<StorageFailure> for TestError {
        fn from(_: StorageFailure) -> Self { TestError::Storage }
    }

    /// How the machine answers the transition into the state that emits `at`.
    #[derive(Clone, Copy)]
    enum Mode {
        StoreAndEnd,
        EndWithoutStoring,
    }

    struct TestMachine {
        id: usize,
        storage: MockStorage,
        /// The events the machine applied through `on_event`, in order.
        applied: Vec<TestEvent>,
        /// The answer of the machine to one event; every other event is stored and the run goes on.
        answer_at: Option<(TestEvent, Mode)>,
        /// The start fails at its first step, the reentrancy lock.
        fail_start: bool,
        /// How many times the runtime context was set up.
        context_inits: usize,
        /// How many times the runtime context was cleaned up.
        clean_ups: usize,
    }

    impl TestMachine {
        fn new(id: usize, storage: MockStorage) -> Self {
            TestMachine {
                id,
                storage,
                applied: Vec::new(),
                answer_at: None,
                fail_start: false,
                context_inits: 0,
                clean_ups: 0,
            }
        }
    }

    #[async_trait]
    impl StorableStateMachine for TestMachine {
        type Storage = MockStorage;
        type Result = ();
        type Error = TestError;
        type ReentrancyLock = ();
        type RecreateCtx = ();
        type RecreateError = Infallible;

        fn to_db_repr(&self) -> TestRepr { TestRepr }
        fn storage(&mut self) -> &mut MockStorage { &mut self.storage }
        fn id(&self) -> usize { self.id }

        async fn recreate_machine(
            id: usize,
            storage: MockStorage,
            _repr: TestRepr,
            _ctx: (),
        ) -> Result<(RestoredMachine<Self>, Box<dyn RestoredState<StateMachine = Self>>), Infallible> {
            let last_event = storage.unfinished.get(&id).and_then(|v| v.last());
            let state: Box<dyn RestoredState<StateMachine = Self>> = match last_event {
                Some(TestEvent::EnteredB) => Box::new(StateB),
                _ => unimplemented!("test only supports resuming from StateB"),
            };
            let machine = TestMachine::new(id, storage);
            Ok((RestoredMachine { machine }, state))
        }

        async fn acquire_reentrancy_lock(&self) -> Result<(), TestError> {
            if self.fail_start {
                return Err(TestError::NotStarted);
            }
            Ok(())
        }
        fn spawn_reentrancy_lock_renew(&mut self, _guard: ()) {}
        fn init_additional_context(&mut self) { self.context_inits += 1; }
        fn clean_up_context(&mut self) { self.clean_ups += 1; }
        fn before_store(&mut self, event: &TestEvent) -> TransitionAnswer<TestError> {
            match self.answer_at {
                Some((at, Mode::StoreAndEnd)) if at == *event => TransitionAnswer::StoreAndEnd(TestError::Ended),
                Some((at, Mode::EndWithoutStoring)) if at == *event => {
                    TransitionAnswer::EndWithoutStoring(TestError::Ended)
                },
                _ => TransitionAnswer::StoreAndGo,
            }
        }
        fn on_event(&mut self, event: &TestEvent) { self.applied.push(*event); }
        fn on_kickstart_event(&mut self, _event: TestEvent) {}
    }

    // --- States: A → B → C → D (terminal) -----------------------------------

    struct StateA;

    impl InitialState for StateA {
        type StateMachine = TestMachine;
    }

    struct StateB;

    impl StorableState for StateB {
        type StateMachine = TestMachine;
        fn get_event(&self) -> TestEvent { TestEvent::EnteredB }
    }

    impl TransitionFrom<StateA> for StateB {}

    struct StateC;

    impl StorableState for StateC {
        type StateMachine = TestMachine;
        fn get_event(&self) -> TestEvent { TestEvent::EnteredC }
    }

    impl TransitionFrom<StateB> for StateC {}

    struct StateD;

    impl StorableState for StateD {
        type StateMachine = TestMachine;
        fn get_event(&self) -> TestEvent { TestEvent::EnteredD }
    }

    impl TransitionFrom<StateC> for StateD {}

    #[async_trait]
    impl LastState for StateD {
        type StateMachine = TestMachine;
        async fn on_changed(self: Box<Self>, _ctx: &mut TestMachine) {}
    }

    #[async_trait]
    impl State for StateA {
        type StateMachine = TestMachine;
        async fn on_changed(self: Box<Self>, ctx: &mut TestMachine) -> StateResult<TestMachine> {
            Self::change_state(StateB, ctx).await
        }
    }

    #[async_trait]
    impl State for StateB {
        type StateMachine = TestMachine;
        async fn on_changed(self: Box<Self>, ctx: &mut TestMachine) -> StateResult<TestMachine> {
            Self::change_state(StateC, ctx).await
        }
    }

    #[async_trait]
    impl State for StateC {
        type StateMachine = TestMachine;
        async fn on_changed(self: Box<Self>, ctx: &mut TestMachine) -> StateResult<TestMachine> {
            Self::change_state(StateD, ctx).await
        }
    }

    // --- Tests ---------------------------------------------------------------

    #[test]
    fn test_storable_machine_full_run() {
        let mut machine = TestMachine::new(1, MockStorage::empty());
        block_on(machine.run(Box::new(StateA))).unwrap();

        let expected = HashMap::from([(1, vec![TestEvent::EnteredB, TestEvent::EnteredC, TestEvent::EnteredD])]);
        assert_eq!(expected, machine.storage.finished);
    }

    #[test]
    fn test_storable_machine_restore_and_resume() {
        let mut storage = MockStorage::empty();
        storage.unfinished.insert(1, vec![TestEvent::EnteredB]);

        let (mut restored, from_state) = block_on(TestMachine::recreate_machine(1, storage, TestRepr, ())).unwrap();

        block_on(restored.kickstart(from_state)).unwrap();

        // Should contain B (from before crash) + C + D (from resumed execution)
        let expected = HashMap::from([(1, vec![TestEvent::EnteredB, TestEvent::EnteredC, TestEvent::EnteredD])]);
        assert_eq!(expected, restored.machine.storage.finished);
    }

    /// The events a run stored while it was running, and the events the machine applied.
    fn run_with_answer(answer_at: Option<(TestEvent, Mode)>) -> (Result<(), TestError>, TestMachine) {
        let mut machine = TestMachine::new(1, MockStorage::empty());
        machine.answer_at = answer_at;
        let result = block_on(machine.run(Box::new(StateA)));
        (result, machine)
    }

    #[test]
    fn a_machine_that_answers_store_and_go_runs_to_its_end() {
        let (result, machine) = run_with_answer(None);
        assert_eq!(result, Ok(()), "the run did not end normally");
        let all = vec![TestEvent::EnteredB, TestEvent::EnteredC, TestEvent::EnteredD];
        assert_eq!(machine.applied, all, "the machine did not apply every event");
        assert_eq!(
            machine.storage.finished.get(&1),
            Some(&all),
            "the events were not stored"
        );
    }

    /// The event is applied and stored, the run ends with the error, the next state does not run and the machine
    /// is not marked finished.
    #[test]
    fn a_machine_that_answers_store_and_end_stores_the_event_and_ends_the_run() {
        let (result, machine) = run_with_answer(Some((TestEvent::EnteredC, Mode::StoreAndEnd)));
        assert_eq!(
            result,
            Err(TestError::Ended),
            "the run did not end with the error of the machine"
        );
        let stored = vec![TestEvent::EnteredB, TestEvent::EnteredC];
        assert_eq!(machine.applied, stored, "the event was not applied");
        assert_eq!(
            machine.storage.unfinished.get(&1),
            Some(&stored),
            "the event was not stored"
        );
        assert!(machine.storage.finished.is_empty(), "the machine was marked finished");
    }

    /// The event is neither applied nor stored, and the run ends with the error.
    #[test]
    fn a_machine_that_answers_end_without_storing_changes_nothing_and_ends_the_run() {
        let (result, machine) = run_with_answer(Some((TestEvent::EnteredC, Mode::EndWithoutStoring)));
        assert_eq!(
            result,
            Err(TestError::Ended),
            "the run did not end with the error of the machine"
        );
        let before = vec![TestEvent::EnteredB];
        assert_eq!(machine.applied, before, "the event was applied");
        assert_eq!(
            machine.storage.unfinished.get(&1),
            Some(&before),
            "the event was stored"
        );
        assert!(machine.storage.finished.is_empty(), "the machine was marked finished");
    }

    /// A run that ended without storing resumes at the last stored event, as a restart does.
    #[test]
    fn a_run_ended_without_storing_resumes_at_its_last_stored_event() {
        let (_result, machine) = run_with_answer(Some((TestEvent::EnteredC, Mode::EndWithoutStoring)));
        let (mut restored, from_state) =
            block_on(TestMachine::recreate_machine(1, machine.storage, TestRepr, ())).unwrap();
        block_on(restored.kickstart(from_state)).unwrap();
        let all = vec![TestEvent::EnteredB, TestEvent::EnteredC, TestEvent::EnteredD];
        assert_eq!(
            restored.machine.storage.finished.get(&1),
            Some(&all),
            "the resumed run did not finish"
        );
        assert_eq!(restored.machine.clean_ups, 1, "the resumed run did not clean up once");
    }

    /// A run that reached its final state is marked finished and cleans up its runtime context once.
    #[test]
    fn a_finished_run_cleans_up_once() {
        let (result, machine) = run_with_answer(None);
        assert_eq!(result, Ok(()), "the run did not end normally");
        assert_eq!(machine.context_inits, 1, "the runtime context was not set up once");
        assert_eq!(machine.clean_ups, 1, "the runtime context was not cleaned up once");
    }

    /// A run that a state or a transition ended with an error cleans up its runtime context once, at once.
    #[test]
    fn a_run_ended_by_an_error_cleans_up_once() {
        for mode in [Mode::StoreAndEnd, Mode::EndWithoutStoring] {
            let (result, machine) = run_with_answer(Some((TestEvent::EnteredC, mode)));
            assert_eq!(result, Err(TestError::Ended), "the run did not end with the error");
            assert_eq!(machine.clean_ups, 1, "the runtime context was not cleaned up once");
            assert!(machine.storage.finished.is_empty(), "the machine was marked finished");
        }
    }

    /// A run whose start failed sets up nothing and cleans up nothing.
    #[test]
    fn a_run_whose_start_failed_cleans_up_nothing() {
        let mut machine = TestMachine::new(1, MockStorage::empty());
        machine.fail_start = true;
        let result = block_on(machine.run(Box::new(StateA)));
        assert_eq!(
            result,
            Err(TestError::NotStarted),
            "the run did not end with the start error"
        );
        assert_eq!(machine.context_inits, 0, "the runtime context was set up");
        assert_eq!(machine.clean_ups, 0, "the runtime context was cleaned up");
        assert!(machine.applied.is_empty(), "a state ran");
    }

    /// A run that reached its final state but could not be marked finished ends with the storage error and still
    /// cleans up its runtime context once.
    #[test]
    fn a_run_that_could_not_be_marked_finished_cleans_up_once() {
        let mut storage = MockStorage::empty();
        storage.fail_mark = true;
        let mut machine = TestMachine::new(1, storage);
        let result = block_on(machine.run(Box::new(StateA)));
        assert_eq!(
            result,
            Err(TestError::Storage),
            "the run did not end with the storage error"
        );
        assert_eq!(machine.clean_ups, 1, "the runtime context was not cleaned up once");
        assert!(machine.storage.finished.is_empty(), "the machine was marked finished");
    }
}
