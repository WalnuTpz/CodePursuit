use crate::coding_child::{CodingChildPrompt, CodingChildPromptBinding, CodingChildResponse};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{
    ApprovalDecision, CommandId, EffectId, EventSequence, ModelAttemptId, TurnId,
};
use codepursuit_storage::{
    BackgroundCodingTask, BackgroundCodingTaskState, MAX_BACKGROUND_CODING_TASKS,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodingTaskStage {
    RootPrepared,
    Published,
    ChildBound,
    TurnStarted { start_sequence: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodingWaitEnd {
    Completed,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodingTaskPromptBinding {
    pub(crate) task_id: String,
    pub(crate) child_attempt_id: ModelAttemptId,
    pub(crate) planned_effect_ids: Vec<EffectId>,
    pub(crate) child: CodingChildPromptBinding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodingTaskPrompt {
    pub(crate) binding: CodingTaskPromptBinding,
    pub(crate) prompt: CodingChildPrompt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodingTaskResponse {
    pub(crate) binding: CodingTaskPromptBinding,
    pub(crate) decision: ApprovalDecision,
    pub(crate) rejection_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodingTaskPromptUpdate {
    Changed(Option<Box<CodingTaskPrompt>>),
    ResponseAccepted(CodingTaskResponse),
    ResponseRejected(CodingTaskResponse),
}

#[derive(Clone)]
pub(crate) struct CodingTaskGuidance {
    pub(crate) command_id: CommandId,
    pub(crate) turn_id: TurnId,
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodingGuidanceDelivery {
    Queued,
    Accepted {
        sequence: EventSequence,
        attempt_id: ModelAttemptId,
    },
    Rejected(String),
    Unrecorded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackgroundCodingCompletion {
    pub(crate) state: BackgroundCodingTaskState,
    pub(crate) terminal_json: String,
    pub(crate) observed_end_sequence: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct BackgroundCodingExecution {
    pub(crate) task_id: String,
    pub(crate) deadline: Instant,
    pub(crate) control: Arc<CodingTaskControl>,
}

#[derive(Debug)]
enum StageResult {
    Waiting,
    Confirmed,
    Rejected(String),
}

struct ControlState {
    stage: Option<CodingTaskStage>,
    generation: u64,
    stage_result: StageResult,
    stopped: bool,
    start_confirmed: bool,
    completion: Option<BackgroundCodingCompletion>,
    prompt: Option<CodingTaskPrompt>,
    prompt_updates: VecDeque<CodingTaskPromptUpdate>,
    routed_response: Option<CodingTaskResponse>,
    guidance: Option<CodingTaskGuidance>,
    pending_guidance: Option<CommandId>,
    guidance_delivery: BTreeMap<String, CodingGuidanceDelivery>,
}

/// One invocation's stage handshake, stop signal, first-send gate and completion slot.
pub(crate) struct CodingTaskControl {
    deadline: Instant,
    cancellation: ProcessCancellation,
    wake: Arc<dyn Fn() + Send + Sync>,
    state: Mutex<ControlState>,
    changed: Condvar,
}

impl CodingTaskControl {
    pub(crate) fn new(
        _task_id: String,
        deadline: Instant,
        cancellation: ProcessCancellation,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            deadline,
            cancellation,
            wake,
            state: Mutex::new(ControlState {
                stage: None,
                generation: 0,
                stage_result: StageResult::Waiting,
                stopped: false,
                start_confirmed: false,
                completion: None,
                prompt: None,
                prompt_updates: VecDeque::new(),
                routed_response: None,
                guidance: None,
                pending_guidance: None,
                guidance_delivery: BTreeMap::new(),
            }),
            changed: Condvar::new(),
        }
    }

    pub(crate) fn cancellation(&self) -> ProcessCancellation {
        self.cancellation.clone()
    }

    pub(crate) fn submit_stage(&self, stage: CodingTaskStage) -> Result<(), String> {
        let is_start = matches!(stage, CodingTaskStage::TurnStarted { .. });
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        // The operation already happened. Publish its fact even when stop or
        // deadline raced with it, so the parent can reconcile the last stage.
        assert!(
            state.stage.is_none(),
            "only one coding stage may be pending"
        );
        state.generation += 1;
        state.stage_result = StageResult::Waiting;
        state.stage = Some(stage);
        drop(state);
        (self.wake)();
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        loop {
            if state.stopped || self.cancellation.is_cancelled() {
                return Err(
                    "coding task was cancelled while awaiting stage confirmation".to_owned(),
                );
            }
            if Instant::now() >= self.deadline {
                self.cancellation.cancel();
                return Err(
                    "coding task deadline elapsed while awaiting stage confirmation".to_owned(),
                );
            }
            match &state.stage_result {
                StageResult::Confirmed => {
                    if is_start {
                        state.start_confirmed = true;
                    }
                    return Ok(());
                }
                StageResult::Rejected(detail) => {
                    self.cancellation.cancel();
                    return Err(format!("coding task stage was not confirmed: {detail}"));
                }
                StageResult::Waiting => {}
            }
            let delay = self
                .deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            let (next, _) = self
                .changed
                .wait_timeout(state, delay)
                .expect("coding task control lock poisoned");
            state = next;
        }
    }

    pub(crate) fn take_stage(self: &Arc<Self>) -> Option<(CodingTaskStage, CodingTaskStageAck)> {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        let stage = state.stage.take()?;
        let ack = CodingTaskStageAck {
            control: Arc::clone(self),
            generation: state.generation,
            resolved: false,
        };
        Some((stage, ack))
    }

    pub(crate) fn first_send_allowed(&self) -> bool {
        let state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        state.start_confirmed
            && !state.stopped
            && !self.cancellation.is_cancelled()
            && Instant::now() < self.deadline
    }

    pub(crate) fn start_was_confirmed(&self) -> bool {
        self.state
            .lock()
            .expect("coding task control lock poisoned")
            .start_confirmed
    }

    pub(crate) fn stop(&self) {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        state.stopped = true;
        self.cancellation.cancel();
        self.changed.notify_all();
    }

    pub(crate) fn complete(&self, completion: BackgroundCodingCompletion) {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if state.prompt.take().is_some() {
            state
                .prompt_updates
                .push_back(CodingTaskPromptUpdate::Changed(None));
        }
        if let Some(response) = state.routed_response.take() {
            state
                .prompt_updates
                .push_back(CodingTaskPromptUpdate::ResponseRejected(response));
        }
        state.guidance = None;
        if let Some(command) = state.pending_guidance.take() {
            state.guidance_delivery.insert(
                command.as_str().to_owned(),
                CodingGuidanceDelivery::Unrecorded,
            );
        }
        state.completion = Some(completion);
        self.changed.notify_all();
        drop(state);
        (self.wake)();
    }

    pub(crate) fn publish_prompt(&self, prompt: Option<CodingTaskPrompt>) {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if state.prompt == prompt {
            return;
        }
        state.prompt = prompt.clone();
        state
            .prompt_updates
            .push_back(CodingTaskPromptUpdate::Changed(prompt.map(Box::new)));
        drop(state);
        (self.wake)();
    }

    pub(crate) fn publish_response(&self, response: CodingTaskResponse, accepted: bool) {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        state.prompt_updates.push_back(if accepted {
            CodingTaskPromptUpdate::ResponseAccepted(response)
        } else {
            CodingTaskPromptUpdate::ResponseRejected(response)
        });
        drop(state);
        (self.wake)();
    }

    pub(crate) fn take_routed_response(
        &self,
        response: &CodingChildResponse,
    ) -> Option<CodingTaskResponse> {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if state.routed_response.as_ref().is_some_and(|pending| {
            pending.binding.child == response.binding
                && pending.decision == response.decision
                && pending.rejection_note == response.rejection_note
        }) {
            state.routed_response.take()
        } else {
            None
        }
    }

    pub(crate) fn queue_guidance(
        &self,
        guidance: CodingTaskGuidance,
    ) -> Result<CodingGuidanceDelivery, String> {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if let Some(delivery) = state.guidance_delivery.get(guidance.command_id.as_str()) {
            return Ok(delivery.clone());
        }
        if !state.start_confirmed
            || state.stopped
            || state.completion.is_some()
            || self.cancellation.is_cancelled()
            || Instant::now() >= self.deadline
        {
            return Err("coding task is not running with a confirmed Turn".to_owned());
        }
        if state.pending_guidance.is_some() {
            return Err("one guidance message is already pending for this coding task".to_owned());
        }
        state.guidance_delivery.insert(
            guidance.command_id.as_str().to_owned(),
            CodingGuidanceDelivery::Queued,
        );
        state.pending_guidance = Some(guidance.command_id.clone());
        state.guidance = Some(guidance);
        Ok(CodingGuidanceDelivery::Queued)
    }

    pub(crate) fn take_guidance(&self) -> Option<CodingTaskGuidance> {
        self.state
            .lock()
            .expect("coding task control lock poisoned")
            .guidance
            .take()
    }

    pub(crate) fn guidance_delivery(&self, command: &CommandId) -> Option<CodingGuidanceDelivery> {
        self.state
            .lock()
            .expect("coding task control lock poisoned")
            .guidance_delivery
            .get(command.as_str())
            .cloned()
    }

    pub(crate) fn finish_guidance(&self, command: &CommandId, delivery: CodingGuidanceDelivery) {
        let mut state = self
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if state.pending_guidance.as_ref() == Some(command) {
            state.pending_guidance = None;
            state.guidance = None;
            state
                .guidance_delivery
                .insert(command.as_str().to_owned(), delivery);
        }
    }
}

pub(crate) struct CodingTaskStageAck {
    control: Arc<CodingTaskControl>,
    generation: u64,
    resolved: bool,
}

impl CodingTaskStageAck {
    pub(crate) fn confirm(mut self) {
        self.resolve(StageResult::Confirmed);
    }

    pub(crate) fn reject(mut self, detail: impl Into<String>) {
        self.resolve(StageResult::Rejected(detail.into()));
    }

    fn resolve(&mut self, result: StageResult) {
        let mut state = self
            .control
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if state.generation == self.generation && matches!(state.stage_result, StageResult::Waiting)
        {
            state.stage_result = result;
            self.control.changed.notify_all();
        }
        self.resolved = true;
    }
}

impl Drop for CodingTaskStageAck {
    fn drop(&mut self) {
        if !self.resolved {
            self.resolve(StageResult::Rejected(
                "parent dropped the stage acknowledgement".to_owned(),
            ));
        }
    }
}

struct CodingTaskWorker {
    child_session_id: String,
    control: Arc<CodingTaskControl>,
    responses: mpsc::SyncSender<CodingChildResponse>,
    join: Mutex<Option<JoinHandle<()>>>,
}

pub(crate) struct BackgroundCodingTasks {
    handles: Mutex<BTreeMap<String, Arc<CodingTaskWorker>>>,
    durable: Mutex<BTreeMap<String, BackgroundCodingTask>>,
    wait_end: Mutex<Option<(EffectId, CodingWaitEnd)>>,
}

impl BackgroundCodingTasks {
    pub(crate) fn new() -> Self {
        Self {
            handles: Mutex::new(BTreeMap::new()),
            durable: Mutex::new(BTreeMap::new()),
            wait_end: Mutex::new(None),
        }
    }

    pub(crate) fn record_wait_end(&self, effect_id: &EffectId, end: CodingWaitEnd) {
        *self
            .wait_end
            .lock()
            .expect("coding wait result lock poisoned") = Some((effect_id.clone(), end));
    }

    pub(crate) fn take_wait_end(&self, effect_id: &EffectId) -> Option<CodingWaitEnd> {
        let mut wait_end = self
            .wait_end
            .lock()
            .expect("coding wait result lock poisoned");
        if wait_end.as_ref().is_some_and(|(id, _)| id == effect_id) {
            wait_end.take().map(|(_, end)| end)
        } else {
            None
        }
    }

    pub(crate) fn cache_task(&self, task: BackgroundCodingTask) {
        self.durable
            .lock()
            .expect("coding task cache lock poisoned")
            .insert(task.spec.task_id.clone(), task);
    }

    pub(crate) fn durable_task(&self, task_id: &str) -> Option<BackgroundCodingTask> {
        self.durable
            .lock()
            .expect("coding task cache lock poisoned")
            .get(task_id)
            .cloned()
    }

    pub(crate) fn durable_tasks(&self) -> Vec<BackgroundCodingTask> {
        self.durable
            .lock()
            .expect("coding task cache lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn register(
        &self,
        task_id: String,
        child_session_id: String,
        control: Arc<CodingTaskControl>,
        responses: mpsc::SyncSender<CodingChildResponse>,
        join: JoinHandle<()>,
    ) -> Result<(), (String, JoinHandle<()>)> {
        let mut handles = self
            .handles
            .lock()
            .expect("coding task registry lock poisoned");
        if handles.contains_key(&task_id) {
            return Err(("this coding task already has a worker".to_owned(), join));
        }
        if handles
            .values()
            .any(|worker| worker.child_session_id == child_session_id)
        {
            return Err(("this child already has a coding worker".to_owned(), join));
        }
        if handles.len() >= MAX_BACKGROUND_CODING_TASKS {
            return Err((
                "this Session has no free coding worker slots".to_owned(),
                join,
            ));
        }
        handles.insert(
            task_id,
            Arc::new(CodingTaskWorker {
                child_session_id,
                control,
                responses,
                join: Mutex::new(Some(join)),
            }),
        );
        Ok(())
    }

    fn worker(&self, task_id: &str) -> Option<Arc<CodingTaskWorker>> {
        self.handles
            .lock()
            .expect("coding task registry lock poisoned")
            .get(task_id)
            .cloned()
    }

    pub(crate) fn task_ids(&self) -> Vec<String> {
        self.handles
            .lock()
            .expect("coding task registry lock poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn has_live_tasks(&self) -> bool {
        !self
            .handles
            .lock()
            .expect("coding task registry lock poisoned")
            .is_empty()
    }

    pub(crate) fn has_capacity(&self) -> bool {
        self.handles
            .lock()
            .expect("coding task registry lock poisoned")
            .len()
            < MAX_BACKGROUND_CODING_TASKS
    }

    pub(crate) fn owns_child(&self, child_session_id: &str) -> bool {
        self.handles
            .lock()
            .expect("coding task registry lock poisoned")
            .values()
            .any(|worker| worker.child_session_id == child_session_id)
    }

    pub(crate) fn take_stage(
        &self,
        task_id: &str,
    ) -> Option<(CodingTaskStage, CodingTaskStageAck)> {
        self.worker(task_id)?.control.take_stage()
    }

    pub(crate) fn completion(&self, task_id: &str) -> Option<BackgroundCodingCompletion> {
        self.worker(task_id)?
            .control
            .state
            .lock()
            .expect("coding task control lock poisoned")
            .completion
            .clone()
    }

    pub(crate) fn wait(
        &self,
        task_id: &str,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Result<Option<BackgroundCodingCompletion>, String> {
        let worker = self
            .worker(task_id)
            .ok_or_else(|| "coding task has no live worker to wait for".to_owned())?;
        let deadline = Instant::now() + timeout;
        let mut state = worker
            .control
            .state
            .lock()
            .expect("coding task control lock poisoned");
        loop {
            if let Some(completion) = &state.completion {
                return Ok(Some(completion.clone()));
            }
            if cancellation.is_cancelled() || Instant::now() >= deadline {
                return Ok(None);
            }
            let delay = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            let (next, _) = worker
                .control
                .changed
                .wait_timeout(state, delay)
                .expect("coding task control lock poisoned");
            state = next;
        }
    }

    pub(crate) fn take_prompt_update(&self, task_id: &str) -> Option<CodingTaskPromptUpdate> {
        self.worker(task_id)?
            .control
            .state
            .lock()
            .expect("coding task control lock poisoned")
            .prompt_updates
            .pop_front()
    }

    pub(crate) fn respond(&self, response: CodingTaskResponse) -> Result<(), String> {
        let worker = self
            .worker(&response.binding.task_id)
            .ok_or_else(|| "coding task has no live worker".to_owned())?;
        let mut state = worker
            .control
            .state
            .lock()
            .expect("coding task control lock poisoned");
        if state.stopped
            || state.routed_response.is_some()
            || state
                .prompt
                .as_ref()
                .is_none_or(|prompt| prompt.binding != response.binding)
        {
            return Err("coding task approval is no longer pending for this binding".to_owned());
        }
        worker
            .responses
            .try_send(CodingChildResponse {
                binding: response.binding.child.clone(),
                decision: response.decision,
                rejection_note: response.rejection_note.clone(),
            })
            .map_err(|error| format!("coding task response was not delivered: {error}"))?;
        state.routed_response = Some(response);
        Ok(())
    }

    pub(crate) fn queue_guidance(
        &self,
        task_id: &str,
        guidance: CodingTaskGuidance,
    ) -> Result<CodingGuidanceDelivery, String> {
        self.worker(task_id)
            .ok_or_else(|| "coding task has no live worker".to_owned())?
            .control
            .queue_guidance(guidance)
    }

    pub(crate) fn guidance_delivery(
        &self,
        task_id: &str,
        command: &CommandId,
    ) -> Option<CodingGuidanceDelivery> {
        self.worker(task_id)?.control.guidance_delivery(command)
    }

    pub(crate) fn cancel_and_join(&self, task_id: &str) -> Result<bool, String> {
        let Some(worker) = self.worker(task_id) else {
            return Ok(false);
        };
        worker.control.stop();
        let join = worker
            .join
            .lock()
            .expect("coding worker join lock poisoned")
            .take();
        if let Some(join) = join {
            join.join()
                .map_err(|_| "coding child worker panicked".to_owned())?;
        }
        Ok(true)
    }

    pub(crate) fn stop_all(&self) {
        for worker in self
            .handles
            .lock()
            .expect("coding task registry lock poisoned")
            .values()
        {
            worker.control.stop();
        }
    }

    pub(crate) fn join_completed(&self, task_id: &str) -> Result<(), String> {
        let Some(worker) = self.worker(task_id) else {
            return Ok(());
        };
        if worker
            .control
            .state
            .lock()
            .expect("coding task control lock poisoned")
            .completion
            .is_none()
        {
            return Err("coding child worker has not settled".to_owned());
        }
        let join = worker
            .join
            .lock()
            .expect("coding worker join lock poisoned")
            .take();
        if let Some(join) = join {
            join.join()
                .map_err(|_| "coding child worker panicked".to_owned())?;
        }
        Ok(())
    }

    pub(crate) fn remove(&self, task_id: &str) {
        self.handles
            .lock()
            .expect("coding task registry lock poisoned")
            .remove(task_id);
    }
}

impl Drop for BackgroundCodingTasks {
    fn drop(&mut self) {
        let workers = self
            .handles
            .get_mut()
            .expect("coding task registry lock poisoned");
        for worker in workers.values() {
            worker.control.stop();
        }
        for worker in workers.values() {
            if let Some(join) = worker
                .join
                .lock()
                .expect("coding worker join lock poisoned")
                .take()
            {
                let _ = join.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage_worker(
        task_id: &str,
    ) -> (
        Arc<CodingTaskControl>,
        mpsc::SyncSender<CodingChildResponse>,
        JoinHandle<()>,
        mpsc::Receiver<()>,
    ) {
        let (wake, started) = mpsc::channel();
        let control = Arc::new(CodingTaskControl::new(
            task_id.to_owned(),
            Instant::now() + Duration::from_secs(30),
            ProcessCancellation::default(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        ));
        let (responses, _receiver) = mpsc::sync_channel(1);
        let worker_control = Arc::clone(&control);
        let join = std::thread::spawn(move || {
            let _ = worker_control.submit_stage(CodingTaskStage::Published);
            worker_control.complete(BackgroundCodingCompletion {
                state: BackgroundCodingTaskState::Cancelled,
                terminal_json: "{}".to_owned(),
                observed_end_sequence: None,
            });
        });
        (control, responses, join, started)
    }

    #[test]
    fn registry_limits_distinct_workers_and_keeps_finished_slot_until_removal() {
        let tasks = BackgroundCodingTasks::new();
        let (control_a, responses_a, join_a, started_a) = stage_worker("task-a");
        if let Err((error, join)) = tasks.register(
            "task-a".to_owned(),
            "child-a".to_owned(),
            Arc::clone(&control_a),
            responses_a.clone(),
            join_a,
        ) {
            control_a.stop();
            join.join().unwrap();
            panic!("failed to register first worker: {error}");
        }
        started_a.recv_timeout(Duration::from_secs(2)).unwrap();

        let reject = |task: &str, child: &str, expected: &str| {
            let rejected = std::thread::spawn(|| {});
            let (error, join) = tasks
                .register(
                    task.to_owned(),
                    child.to_owned(),
                    Arc::clone(&control_a),
                    responses_a.clone(),
                    rejected,
                )
                .unwrap_err();
            join.join().unwrap();
            assert!(error.contains(expected), "{error}");
        };
        reject("task-a", "child-other", "already has a worker");
        reject("task-other", "child-a", "already has a coding worker");

        let (control_b, responses_b, join_b, started_b) = stage_worker("task-b");
        if let Err((error, join)) = tasks.register(
            "task-b".to_owned(),
            "child-b".to_owned(),
            Arc::clone(&control_b),
            responses_b,
            join_b,
        ) {
            control_b.stop();
            join.join().unwrap();
            panic!("failed to register second worker: {error}");
        }
        started_b.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!tasks.has_capacity());
        reject("task-c", "child-c", "no free coding worker slots");
        assert_eq!(tasks.task_ids(), ["task-a", "task-b"]);

        assert!(tasks.cancel_and_join("task-a").unwrap());
        assert!(tasks.completion("task-a").is_some());
        assert!(control_a.cancellation().is_cancelled());
        assert!(!control_b.cancellation().is_cancelled());
        assert!(!tasks.has_capacity());
        assert!(tasks.owns_child("child-a"));
        tasks.remove("task-a");
        assert!(tasks.has_capacity());
        assert!(tasks.cancel_and_join("task-b").unwrap());
        tasks.remove("task-b");
        assert!(!tasks.has_live_tasks());
    }

    #[test]
    fn guidance_delivery_is_queued_until_confirmed_and_same_command_is_not_resent() {
        let control = CodingTaskControl::new(
            "coding-task-guidance".to_owned(),
            Instant::now() + Duration::from_secs(30),
            ProcessCancellation::default(),
            Arc::new(|| {}),
        );
        control.state.lock().unwrap().start_confirmed = true;
        let first = CodingTaskGuidance {
            command_id: CommandId::new("guidance-a").unwrap(),
            turn_id: TurnId::new("original-turn").unwrap(),
            text: "check the second refund case".to_owned(),
        };
        let second = CodingTaskGuidance {
            command_id: CommandId::new("guidance-b").unwrap(),
            ..first.clone()
        };
        assert_eq!(
            control.queue_guidance(first.clone()).unwrap(),
            CodingGuidanceDelivery::Queued
        );
        assert_eq!(
            control.take_guidance().unwrap().command_id,
            first.command_id
        );
        assert_eq!(
            control.queue_guidance(first.clone()).unwrap(),
            CodingGuidanceDelivery::Queued
        );
        assert!(control.take_guidance().is_none());
        assert!(control.queue_guidance(second.clone()).is_err());
        let accepted = CodingGuidanceDelivery::Accepted {
            sequence: EventSequence(8),
            attempt_id: ModelAttemptId::new("guided-attempt").unwrap(),
        };
        control.finish_guidance(&first.command_id, accepted.clone());
        assert_eq!(
            control.queue_guidance(second.clone()).unwrap(),
            CodingGuidanceDelivery::Queued
        );
        assert_eq!(control.queue_guidance(first.clone()).unwrap(), accepted);
        assert_eq!(
            control.take_guidance().unwrap().command_id,
            second.command_id
        );
        control.stop();
        control.complete(BackgroundCodingCompletion {
            state: BackgroundCodingTaskState::Cancelled,
            terminal_json: "{}".to_owned(),
            observed_end_sequence: Some(8),
        });
        assert_eq!(control.guidance_delivery(&first.command_id), Some(accepted));
        assert_eq!(
            control.guidance_delivery(&second.command_id),
            Some(CodingGuidanceDelivery::Unrecorded)
        );
    }

    #[test]
    fn completed_operation_is_still_visible_when_stop_precedes_stage_report() {
        let control = Arc::new(CodingTaskControl::new(
            "coding-task-stage".to_owned(),
            Instant::now() + Duration::from_secs(1),
            ProcessCancellation::default(),
            Arc::new(|| {}),
        ));
        control.stop();
        assert!(control.submit_stage(CodingTaskStage::Published).is_err());
        let (stage, ack) = control
            .take_stage()
            .expect("the completed publish fact remains available");
        assert_eq!(stage, CodingTaskStage::Published);
        ack.reject("owner is reconciling cancellation");
        assert!(!control.first_send_allowed());
    }
}
