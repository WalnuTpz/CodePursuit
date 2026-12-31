use crate::coding_child::{
    CODING_CHILD_TIMEOUT, CodingChildBridge, CodingChildPrompt, CodingChildPromptBinding,
    CodingChildPromptUpdate, CodingChildResponse, MAX_CODING_CHILD_REQUESTS,
    coding_child_interrupt_command_id, coding_child_invocation_key, coding_child_start_command_id,
    coding_child_turn_id,
};
use crate::coding_tasks::{
    BackgroundCodingExecution, CodingGuidanceDelivery, CodingTaskControl, CodingTaskGuidance,
    CodingTaskPrompt, CodingTaskPromptBinding, CodingTaskResponse, CodingTaskStage,
};
use crate::interface::{InterfaceProblem, RuntimeCommand};
use crate::owner::{
    CancellableProviderPort, OwnerAction, OwnerAdapter, OwnerControl, OwnerEvent, serve_owner,
};
use crate::session::SessionRuntime;
use crate::usage::provider_usage_tokens;
use crate::view::{ProductViewContent, ToolViewState};
use codepursuit_core::{
    ProviderCancellationOutcome, ProviderEvent, ProviderPort, ProviderRequest, ProviderUsage,
    ReducerEvent, RuntimePortError, RuntimePortErrorKind, SemanticLedgerEntry, TurnTerminalState,
    UsageFinality, UserInput,
};
use codepursuit_platform::{ProcessCancellation, ProcessOutputChunk, ProcessOutputStream};
use codepursuit_protocol::{
    CommandId, EffectOutcome, EventSequence, ModelAttemptId, SessionId, ToolCallId, TurnId,
};
use codepursuit_storage::{
    GoalDispatchStart, GoalRequestContext, GoalRequestScope, GoalRequestTicket, GoalStorageError,
    SessionGoalStore,
};
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CHILD_MODEL_REQUESTS: u32 = 8;
const MONITOR_POLL: Duration = Duration::from_millis(20);

#[cfg(test)]
type GuidanceQueuedObserver = Box<dyn FnOnce(&SessionRuntime)>;
#[cfg(test)]
thread_local! {
    static GUIDANCE_QUEUED_OBSERVER: std::cell::RefCell<Option<GuidanceQueuedObserver>> = const { std::cell::RefCell::new(None) };
}

type GoalMeterBinding = Option<(SessionGoalStore, SessionId, GoalRequestContext)>;

struct GoalMeterTicket {
    store: SessionGoalStore,
    session_id: SessionId,
    ticket: GoalRequestTicket,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildOutcome {
    pub(crate) outcome: EffectOutcome,
    pub(crate) summary: String,
    pub(crate) model_requests: u32,
    pub(crate) tool_calls: usize,
    pub(crate) usage: Vec<ProviderUsage>,
}

pub(crate) fn validate_follow_up_state(runtime: &SessionRuntime, kind: &str) -> Result<(), String> {
    use codepursuit_core::ToolEffectPhase;

    let turn = runtime
        .projection()
        .current_turn()
        .ok_or_else(|| format!("{kind} child has no accepted Turn to continue"))?;
    match turn.terminal() {
        None => return Err(format!("{kind} child still has active work")),
        Some(TurnTerminalState::RecoveryRequired) => {
            return Err(format!("{kind} child has unresolved recovery work"));
        }
        Some(_) => {}
    }
    let has_unsettled_tool_work = turn.attempts().iter().any(|attempt| {
        attempt.tool_calls().iter().any(|call| {
            call.committed_outcome().is_none()
                && (call
                    .approval()
                    .is_some_and(|approval| approval.decision().is_none())
                    || call.effects().iter().any(|effect| {
                        matches!(
                            effect.phase(),
                            ToolEffectPhase::Prepared
                                | ToolEffectPhase::Started
                                | ToolEffectPhase::OutcomeRecorded(
                                    EffectOutcome::Applied | EffectOutcome::OutcomeUnknown
                                )
                        )
                    }))
        })
    });
    if has_unsettled_tool_work {
        return Err(format!("{kind} child has an unresolved tool effect"));
    }
    Ok(())
}

/// Run one independent, read-only research Session through the production owner loop.
///
/// The caller owns the child Session's construction and policy. This function only drives that
/// already-isolated runtime and never borrows or mutates a parent Session.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_child<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: impl Into<UserInput>,
    invocation_id: &str,
    cancellation: ProcessCancellation,
    timeout: Duration,
    emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    goal_meter: Option<(SessionGoalStore, SessionId, GoalRequestContext)>,
) -> Result<ChildOutcome, RuntimePortError> {
    let record_start = runtime.records().len();
    let (sender, receiver) = mpsc::sync_channel(1);
    let stop_monitor = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + timeout;

    let monitor = spawn_interrupt_monitor(
        sender.clone(),
        cancellation.clone(),
        deadline,
        Arc::clone(&stop_monitor),
    );

    let mut provider =
        BorrowedProvider::new(provider, emit.clone(), goal_meter, deadline, cancellation);
    let mut adapter = ChildAdapter::new(
        input.into(),
        invocation_id,
        runtime.projection().session_id(),
        emit,
    );
    let owner_result = serve_owner(runtime, &mut provider, &mut adapter, &sender, &receiver);

    // The monitor only has a bounded polling delay. Signal it before joining so it cannot outlive
    // this child invocation, even when the owner completed before the deadline.
    stop_monitor.store(true, Ordering::Release);
    drop(sender);
    if monitor.join().is_err() {
        return Err(RuntimePortError::new(
            "research child interruption monitor panicked",
        ));
    }
    owner_result.map_err(|error| child_owner_error("research", error))?;

    let outcome = interrupted_not_started_outcome(
        runtime,
        adapter.outcome(runtime),
        provider.interrupted_before_send,
        &mut adapter.interrupt_reason,
    );
    let (tool_calls, usage) =
        child_records_for_turn(runtime, &adapter.expected_turn_id, record_start);
    let summary = if provider.budget_exhausted {
        format!(
            "Research child reached its {MAX_CHILD_MODEL_REQUESTS}-request model budget; no additional request was sent."
        )
    } else {
        adapter.summary(runtime, outcome)
    };

    Ok(ChildOutcome {
        outcome,
        summary,
        model_requests: provider.requests,
        tool_calls,
        usage,
    })
}

pub(crate) fn run_coding_child<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: impl Into<UserInput>,
    cancellation: ProcessCancellation,
    emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    goal_meter: GoalMeterBinding,
    bridge: CodingChildBridge,
) -> Result<ChildOutcome, RuntimePortError> {
    run_coding_child_with_execution(
        runtime,
        provider,
        input.into(),
        cancellation,
        emit,
        goal_meter,
        bridge,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_background_coding_child<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: UserInput,
    cancellation: ProcessCancellation,
    emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    goal_meter: GoalMeterBinding,
    bridge: CodingChildBridge,
    execution: BackgroundCodingExecution,
) -> Result<ChildOutcome, RuntimePortError> {
    run_coding_child_with_execution(
        runtime,
        provider,
        input,
        cancellation,
        emit,
        goal_meter,
        bridge,
        Some(execution),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_coding_child_with_execution<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: UserInput,
    cancellation: ProcessCancellation,
    emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    goal_meter: GoalMeterBinding,
    bridge: CodingChildBridge,
    execution: Option<BackgroundCodingExecution>,
) -> Result<ChildOutcome, RuntimePortError> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let stop_monitor = Arc::new(AtomicBool::new(false));
    let CodingChildBridge {
        parent,
        responses,
        emit: emit_prompt,
    } = bridge;
    let expected_turn_id = coding_child_turn_id(runtime.projection().session_id(), &parent);
    let expected_command_id =
        coding_child_start_command_id(runtime.projection().session_id(), &parent);
    let record_start = runtime.records().len();
    runtime.attach_permission_review_goal_meter(goal_meter.clone());
    let deadline = execution.as_ref().map_or_else(
        || Instant::now() + CODING_CHILD_TIMEOUT,
        |execution| execution.deadline,
    );
    if execution.is_some() {
        runtime.set_coding_task_start_guard(expected_command_id.clone(), expected_turn_id.clone());
    }
    let monitor = spawn_coding_child_monitor(
        sender.clone(),
        cancellation.clone(),
        deadline,
        responses,
        execution
            .as_ref()
            .map(|execution| Arc::clone(&execution.control)),
        Arc::clone(&stop_monitor),
    );
    let mut provider = BorrowedProvider::for_coding_child(
        provider,
        emit.clone(),
        goal_meter,
        MAX_CODING_CHILD_REQUESTS,
        deadline,
        cancellation,
    );
    provider.start_control = execution
        .as_ref()
        .map(|execution| Arc::clone(&execution.control));
    let mut adapter = CodingChildAdapter::new(input, parent, expected_turn_id.clone(), emit_prompt);
    adapter.background = execution.clone();
    adapter.record_start = record_start;
    let owner_result = serve_owner(runtime, &mut provider, &mut adapter, &sender, &receiver);
    stop_monitor.store(true, Ordering::Release);
    drop(sender);
    if monitor.join().is_err() {
        return Err(RuntimePortError::new(
            "coding child interruption monitor panicked",
        ));
    }
    adapter.observe_guidance_acceptance(runtime);
    if let (Some(background), Some(response)) =
        (&adapter.background, adapter.pending_task_response.take())
    {
        background.control.publish_response(response, false);
    }
    if execution.is_some()
        && let Some(error) =
            runtime.take_coding_task_start_budget_error(&expected_command_id, &expected_turn_id)
    {
        let detail = match error {
            codepursuit_core::ContextError::BudgetExceeded {
                required,
                available,
            } => format!("byte budget: required {required}, available {available}"),
            codepursuit_core::ContextError::TokenBudgetExceeded {
                required,
                available,
            } => format!("token budget: required {required}, available {available}"),
            codepursuit_core::ContextError::ImageBudgetExceeded {
                required,
                available,
            } => format!("image byte budget: required {required}, available {available}"),
            other => other.to_string(),
        };
        return Ok(ChildOutcome {
            outcome: EffectOutcome::Failed,
            summary: format!(
                "This background coding task did not start; compact the context first. {detail}"
            ),
            model_requests: 0,
            tool_calls: 0,
            usage: Vec::new(),
        });
    }
    owner_result.map_err(|error| child_owner_error("coding", error))?;
    let outcome = interrupted_not_started_outcome(
        runtime,
        adapter.outcome(runtime),
        provider.interrupted_before_send,
        &mut adapter.interrupt_reason,
    );
    let (tool_calls, usage) = child_records_for_turn(runtime, &expected_turn_id, record_start);
    let summary = if provider.budget_exhausted {
        format!(
            "Coding child reached its {MAX_CODING_CHILD_REQUESTS}-request task model request limit; partial Workspace changes remain and must be inspected."
        )
    } else {
        adapter.summary(runtime, outcome)
    };
    Ok(ChildOutcome {
        outcome,
        summary,
        model_requests: provider.requests,
        tool_calls,
        usage,
    })
}

fn child_owner_error(child: &str, error: io::Error) -> RuntimePortError {
    let kind = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<RuntimePortError>())
        .map_or(RuntimePortErrorKind::Other, |source| source.kind().clone());
    RuntimePortError::with_kind(kind, format!("{child} child owner failed: {error}"))
}

enum CodingChildInput {
    Interrupt(ChildInterrupt),
    Response(Box<CodingChildResponse>),
    Guidance(CodingTaskGuidance),
}

fn spawn_coding_child_monitor(
    sender: SyncSender<OwnerEvent<CodingChildInput>>,
    cancellation: ProcessCancellation,
    deadline: Instant,
    responses: Receiver<CodingChildResponse>,
    background: Option<Arc<CodingTaskControl>>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut pending = None;
        loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let interrupt = child_interruption(&cancellation, deadline);
            if let Some(interrupt) = interrupt {
                pending = Some(CodingChildInput::Interrupt(interrupt));
            } else if pending.is_none() {
                match responses.try_recv() {
                    Ok(response) => pending = Some(CodingChildInput::Response(Box::new(response))),
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                        pending = background
                            .as_ref()
                            .and_then(|control| control.take_guidance())
                            .map(CodingChildInput::Guidance);
                    }
                }
            }
            if let Some(input) = pending.take() {
                match sender.try_send(OwnerEvent::Input(input)) {
                    Ok(()) => {
                        if interrupt.is_some() {
                            return;
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                    Err(TrySendError::Full(OwnerEvent::Input(input))) => {
                        pending = Some(input);
                    }
                    Err(TrySendError::Full(_)) => unreachable!("only child input is sent"),
                }
            }
            thread::sleep(MONITOR_POLL);
        }
    })
}

struct CodingChildAdapter {
    input: Option<UserInput>,
    parent: crate::coding_child::CodingChildLaunchBinding,
    expected_turn_id: TurnId,
    emit_prompt: crate::coding_child::CodingChildPromptEmitter,
    interrupt_reason: Option<ChildInterrupt>,
    latest_prompt: Option<CodingChildPrompt>,
    pending_response: Option<CodingChildResponse>,
    pending_task_response: Option<CodingTaskResponse>,
    problem_detail: Option<String>,
    background: Option<BackgroundCodingExecution>,
    record_start: usize,
    start_confirmed: bool,
    pending_guidance: Option<CodingTaskGuidance>,
}

impl CodingChildAdapter {
    fn new(
        input: UserInput,
        parent: crate::coding_child::CodingChildLaunchBinding,
        expected_turn_id: TurnId,
        emit_prompt: crate::coding_child::CodingChildPromptEmitter,
    ) -> Self {
        Self {
            input: Some(input),
            parent,
            expected_turn_id,
            emit_prompt,
            interrupt_reason: None,
            latest_prompt: None,
            pending_response: None,
            pending_task_response: None,
            problem_detail: None,
            background: None,
            record_start: 0,
            start_confirmed: false,
            pending_guidance: None,
        }
    }

    fn observe_guidance_acceptance(&mut self, runtime: &SessionRuntime) {
        let (Some(background), Some(guidance)) = (&self.background, &self.pending_guidance) else {
            return;
        };
        let accepted = runtime.records()[self.record_start..].iter()
            .filter(|transaction| transaction.command_id() == &guidance.command_id)
            .filter(|transaction| transaction.ledger().iter().any(|entry| matches!(entry,
                SemanticLedgerEntry::UserInputAccepted { turn_id, .. } if turn_id == &guidance.turn_id)))
            .find_map(|transaction| {
                let sequence = transaction.events().iter().find_map(|record| match record.event() {
                    ReducerEvent::TurnInputAccepted { turn_id } if turn_id == &guidance.turn_id => Some(record.sequence()),
                    _ => None,
                })?;
                let attempt_id = transaction.events().iter().find_map(|record| match record.event() {
                    ReducerEvent::ModelAttemptStarted { attempt_id, .. } if record.turn_id() == &guidance.turn_id => Some(attempt_id.clone()),
                    _ => None,
                })?;
                Some(CodingGuidanceDelivery::Accepted { sequence, attempt_id })
            });
        if let Some(delivery) = accepted {
            background
                .control
                .finish_guidance(&guidance.command_id, delivery);
            self.pending_guidance = None;
        }
    }

    fn emit_rejected_response(&self, response: CodingChildResponse) {
        (self.emit_prompt)(CodingChildPromptUpdate::ResponseRejected(Box::new(
            response,
        )));
    }

    fn prompt(&self, runtime: &SessionRuntime) -> Option<CodingChildPrompt> {
        let turn = runtime.projection().current_turn()?;
        let attempt = turn.attempts().last()?;
        let view = runtime.product_view();
        for call in attempt.tool_calls() {
            let Some(intent) = call.intent() else {
                continue;
            };
            let item = view
                .items
                .iter()
                .rev()
                .find_map(|item| match &item.content {
                    ProductViewContent::Tool(tool)
                        if tool.turn_id == *turn.id()
                            && tool.attempt_id == *attempt.id()
                            && tool.tool_call_id == *call.tool_call_id() =>
                    {
                        Some(tool.as_ref())
                    }
                    _ => None,
                });
            let Some(tool) = item else { continue };
            if call.committed_outcome().is_some() {
                continue;
            }
            let Some(approval) = call
                .approval()
                .filter(|approval| approval.decision().is_none())
                .filter(|_| tool.state == ToolViewState::ApprovalPending)
            else {
                continue;
            };
            let binding = CodingChildPromptBinding {
                parent: self.parent.clone(),
                child_session_id: runtime.projection().session_id().clone(),
                child_turn_id: turn.id().clone(),
                child_revision: runtime.projection().revision(),
                child_tool_call_id: call.tool_call_id().clone(),
                child_intent_digest: intent.digest().clone(),
                approval_id: approval.approval_id().clone(),
            };
            return Some(CodingChildPrompt {
                binding,
                operation: intent.normalized_operation().to_owned(),
                resources: intent.resources().to_vec(),
                egress: intent.egress_destinations().to_vec(),
                risk: {
                    let risk = crate::view::tool_risk_summary(tool);
                    match view.requested_process_scope(approval.approval_id()) {
                        Some(requested) => format!("{requested}. {risk}"),
                        None => risk,
                    }
                },
                managed_edit_preview: managed_edit_preview(call.proposal()),
                command_arguments: crate::tool_output::is_process(tool)
                    .then(|| crate::tool_output::display_arguments(tool).into_owned()),
            });
        }
        None
    }

    fn publish_prompt(&mut self, runtime: &SessionRuntime) -> Option<CodingChildPrompt> {
        let prompt = self.prompt(runtime);
        if prompt != self.latest_prompt {
            self.latest_prompt = prompt.clone();
            if let Some(background) = &self.background {
                let task_prompt = prompt.as_ref().and_then(|prompt| {
                    let turn = runtime
                        .projection()
                        .current_turn()
                        .filter(|turn| turn.id() == &self.expected_turn_id)?;
                    let attempt = turn.attempts().last()?;
                    let call = attempt
                        .tool_calls()
                        .iter()
                        .find(|call| call.tool_call_id() == &prompt.binding.child_tool_call_id)?;
                    let intent = call.intent()?;
                    Some(CodingTaskPrompt {
                        binding: CodingTaskPromptBinding {
                            task_id: background.task_id.clone(),
                            child_attempt_id: attempt.id().clone(),
                            planned_effect_ids: intent
                                .effects()
                                .iter()
                                .map(|effect| effect.effect_id().clone())
                                .collect(),
                            child: prompt.binding.clone(),
                        },
                        prompt: prompt.clone(),
                    })
                });
                background.control.publish_prompt(task_prompt);
            }
            (self.emit_prompt)(CodingChildPromptUpdate::changed(prompt.clone()));
        }
        prompt
    }

    fn outcome(&self, runtime: &SessionRuntime) -> EffectOutcome {
        match runtime
            .projection()
            .current_turn()
            .filter(|turn| turn.id() == &self.expected_turn_id)
            .and_then(|turn| turn.terminal())
        {
            Some(TurnTerminalState::Committed) => EffectOutcome::Applied,
            Some(TurnTerminalState::Interrupted) => self
                .interrupt_reason
                .map_or(EffectOutcome::Cancelled, ChildInterrupt::outcome),
            Some(TurnTerminalState::Failed) => EffectOutcome::Failed,
            Some(TurnTerminalState::RecoveryRequired) => EffectOutcome::OutcomeUnknown,
            None => EffectOutcome::Failed,
        }
    }

    fn summary(&self, runtime: &SessionRuntime, outcome: EffectOutcome) -> String {
        let invocation_turn_accepted = runtime
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.id() == &self.expected_turn_id);
        if !invocation_turn_accepted {
            return self.problem_detail.as_ref().map_or_else(
                || "Coding child failed before its new Turn was accepted.".to_owned(),
                |detail| format!("Coding child failed before its new Turn was accepted: {detail}"),
            );
        }
        if outcome == EffectOutcome::Applied {
            return committed_assistant_summary_for_turn(runtime, &self.expected_turn_id);
        }
        if outcome == EffectOutcome::OutcomeUnknown {
            return "Coding child stopped with an unresolved Provider or effect outcome. Inspect the child Session and Workspace before retrying.".to_owned();
        }
        if runtime
            .projection()
            .current_turn()
            .filter(|turn| turn.id() == &self.expected_turn_id)
            .and_then(|turn| turn.attempts().last())
            .is_some_and(|attempt| {
                attempt.outcome() == Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
            })
        {
            return "Coding child stopped; its last Provider request is unconfirmed and may still be billed. It was not retried. Inspect the child Session and actual Workspace diff.".to_owned();
        }
        if let Some(interrupt) = self.interrupt_reason {
            return format!("Coding child stopped by {}.", interrupt.label());
        }
        if let Some(detail) = &self.problem_detail {
            return format!("Coding child failed: {detail}");
        }
        if outcome == EffectOutcome::Failed
            && let Some(summary) =
                child_response_rejection_summary(runtime, &self.expected_turn_id, "Coding")
        {
            return summary;
        }
        if outcome == EffectOutcome::Failed
            && let Some(cause) = runtime
                .projection()
                .current_turn()
                .filter(|turn| turn.id() == &self.expected_turn_id)
                .and_then(|turn| turn.attempts().last())
                .filter(|attempt| {
                    attempt.outcome() == Some(codepursuit_core::ModelAttemptOutcome::Failed)
                })
                .and_then(|attempt| attempt.terminal_detail())
                .and_then(|terminal| terminal.cause())
        {
            return format!(
                "Coding child failed: {}",
                crate::view::terminal_cause_view(cause).summary()
            );
        }
        "Coding child stopped before a completed summary; inspect partial Workspace changes."
            .to_owned()
    }
}

impl OwnerAdapter for CodingChildAdapter {
    type Input = CodingChildInput;
    type Metadata = ();

    fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        Ok(OwnerControl::Continue)
    }

    fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        Ok(())
    }

    fn action(
        &mut self,
        input: Self::Input,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<Self::Metadata>> {
        match input {
            CodingChildInput::Guidance(guidance) => {
                let background = self
                    .background
                    .as_ref()
                    .expect("only background tasks receive guidance");
                let result = if guidance.turn_id != self.expected_turn_id {
                    Err("guidance targets a different coding task Turn".to_owned())
                } else {
                    runtime
                        .steer_turn_step(
                            guidance.command_id.clone(),
                            guidance.turn_id.clone(),
                            guidance.text.clone(),
                        )
                        .map_err(|error| crate::owner::session_problem(&error).message)
                };
                match result {
                    Ok(()) => {
                        self.pending_guidance = Some(guidance);
                        #[cfg(test)]
                        GUIDANCE_QUEUED_OBSERVER.with(|observer| {
                            if let Some(observer) = observer.borrow_mut().take() {
                                observer(runtime);
                            }
                        });
                    }
                    Err(detail) => background.control.finish_guidance(
                        &guidance.command_id,
                        CodingGuidanceDelivery::Rejected(detail),
                    ),
                }
                Ok(OwnerAction::Ignore)
            }
            CodingChildInput::Interrupt(interrupt) => {
                self.interrupt_reason = Some(interrupt);
                let revision = runtime.projection().revision();
                Ok(OwnerAction::Command {
                    command: RuntimeCommand::Interrupt {
                        command_id: coding_child_interrupt_command_id(
                            runtime.projection().session_id(),
                            &self.parent,
                        ),
                        expected_revision: revision,
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                })
            }
            CodingChildInput::Response(response) => {
                let response = *response;
                let task_response = self
                    .background
                    .as_ref()
                    .and_then(|background| background.control.take_routed_response(&response));
                let current = self.publish_prompt(runtime);
                if self.pending_response.is_some()
                    || current
                        .as_ref()
                        .is_none_or(|prompt| prompt.binding != response.binding)
                {
                    (self.emit_prompt)(CodingChildPromptUpdate::changed(current));
                    if let (Some(background), Some(task_response)) =
                        (&self.background, task_response)
                    {
                        background.control.publish_response(task_response, false);
                    }
                    self.emit_rejected_response(response);
                    return Ok(OwnerAction::Ignore);
                }
                let prompt = current.expect("binding check established a pending child prompt");
                let binding = prompt.binding.clone();
                let command = RuntimeCommand::Approval {
                    command_id: CommandId::new(format!(
                        "{}:coding-child:{}:approval:r{}",
                        binding.child_session_id.as_str(),
                        coding_child_invocation_key(&binding.parent),
                        binding.child_revision.0
                    ))
                    .expect("child approval command ID is bounded"),
                    expected_revision: binding.child_revision,
                    approval_id: binding.approval_id,
                    intent_digest: binding.child_intent_digest,
                    decision: response.decision,
                    rejection_note: response.rejection_note.clone(),
                };
                self.pending_response = Some(response);
                self.pending_task_response = task_response;
                Ok(OwnerAction::Command {
                    command,
                    cursor: runtime.cursor(),
                    metadata: (),
                })
            }
        }
    }

    fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
        Ok(())
    }

    fn turn_guidance_unapplied(
        &mut self,
        _runtime: &mut SessionRuntime,
        guidance: &codepursuit_core::PendingTurnGuidance,
    ) -> io::Result<()> {
        if let Some(background) = &self.background {
            background.control.finish_guidance(
                guidance.command_id(),
                CodingGuidanceDelivery::Rejected(
                    "the coding Turn ended before this guidance was durably accepted".to_owned(),
                ),
            );
        }
        self.pending_guidance = None;
        Ok(())
    }

    fn queued_follow_up(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
        let Some(input) = self.input.take() else {
            return Ok(None);
        };
        let session_id = runtime.projection().session_id();
        let command_id = coding_child_start_command_id(session_id, &self.parent);
        let turn_id = coding_child_turn_id(session_id, &self.parent);
        let action = if input.attachments.is_empty() {
            OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id,
                    expected_revision: runtime.projection().revision(),
                    turn_id,
                    input: input.text,
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: (),
            }
        } else {
            OwnerAction::CapturedStart {
                command_id,
                turn_id,
                input,
                cursor: runtime.cursor(),
                metadata: (),
            }
        };
        Ok(Some(action))
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        _cursor: EventSequence,
    ) -> io::Result<OwnerControl> {
        self.observe_guidance_acceptance(runtime);
        if let Some(background) = &self.background
            && !self.start_confirmed
        {
            let command =
                coding_child_start_command_id(runtime.projection().session_id(), &self.parent);
            let start_sequence = runtime.records()[self.record_start..]
                .iter()
                .filter(|transaction| transaction.command_id() == &command)
                .filter(|transaction| {
                    transaction.ledger().iter().any(|entry| {
                        matches!(entry, SemanticLedgerEntry::UserInputAccepted { turn_id, .. }
                        if turn_id == &self.expected_turn_id)
                    })
                })
                .flat_map(|transaction| transaction.events())
                .find(|event| {
                    event.turn_id() == &self.expected_turn_id
                        && matches!(event.event(), ReducerEvent::TurnStarted { turn_id }
                        if turn_id == &self.expected_turn_id)
                })
                .map(|event| event.sequence().0);
            if let Some(start_sequence) = start_sequence {
                if let Err(error) = background
                    .control
                    .submit_stage(CodingTaskStage::TurnStarted { start_sequence })
                {
                    // Owner can finish driving this step after an adapter error. Close the
                    // actual dispatch cancellation source before returning it.
                    background.control.stop();
                    return Err(io::Error::other(error));
                }
                self.start_confirmed = true;
            }
        }
        if let Some(response) = self.pending_response.take() {
            let accepted = coding_child_response_was_committed(runtime, &self.parent, &response);
            if let (Some(background), Some(task_response)) =
                (&self.background, self.pending_task_response.take())
            {
                background.control.publish_response(task_response, accepted);
            }
            if accepted {
                (self.emit_prompt)(CodingChildPromptUpdate::ResponseAccepted(Box::new(
                    response,
                )));
            } else {
                self.emit_rejected_response(response);
            }
        }
        self.publish_prompt(runtime);
        if let Some(turn) = runtime
            .projection()
            .current_turn()
            .filter(|turn| self.background.is_none() || turn.id() == &self.expected_turn_id)
        {
            if turn.terminal().is_some() {
                return Ok(OwnerControl::Exit);
            }
        } else if self.problem_detail.is_some() {
            return Ok(OwnerControl::Exit);
        }
        Ok(OwnerControl::Continue)
    }

    fn wants_process_output(&self) -> bool {
        true
    }

    fn process_output(&mut self, _output: crate::owner::ProcessLiveOutput) -> io::Result<()> {
        Ok(())
    }

    fn problem(
        &mut self,
        _runtime: &mut SessionRuntime,
        problem: &InterfaceProblem,
    ) -> io::Result<()> {
        self.problem_detail = Some(format!("{}: {}", problem.code, problem.message));
        Ok(())
    }
}

fn coding_child_response_was_committed(
    runtime: &SessionRuntime,
    parent: &crate::coding_child::CodingChildLaunchBinding,
    response: &CodingChildResponse,
) -> bool {
    let binding = &response.binding;
    if binding.parent != *parent || binding.child_session_id != *runtime.projection().session_id() {
        return false;
    }
    runtime
        .projection()
        .current_turn()
        .filter(|turn| turn.id() == &binding.child_turn_id)
        .into_iter()
        .flat_map(|turn| turn.attempts())
        .flat_map(|attempt| attempt.tool_calls())
        .any(|call| {
            call.tool_call_id() == &binding.child_tool_call_id
                && call
                    .intent()
                    .is_some_and(|intent| intent.digest() == &binding.child_intent_digest)
                && call.approval().is_some_and(|approval| {
                    approval.approval_id() == &binding.approval_id
                        && approval.decision() == Some(response.decision)
                        && approval.rejection_note() == response.rejection_note.as_deref()
                })
        })
}

fn managed_edit_preview(proposal: &codepursuit_core::ToolProposal) -> Option<String> {
    if !matches!(
        proposal.name(),
        crate::tools::WORKSPACE_WRITE_OPERATION
            | crate::tools::WORKSPACE_PATCH_OPERATION
            | crate::tools::WORKSPACE_DELETE_OPERATION
            | crate::tools::WORKSPACE_MOVE_OPERATION
    ) {
        return None;
    }
    let arguments: serde_json::Value = serde_json::from_str(proposal.finalized_arguments())
        .expect("planned managed edit proposal contains valid JSON");
    if proposal.name() == crate::tools::WORKSPACE_MOVE_OPERATION {
        let preview = format!(
            "source: {}\ndestination: {}\nchange: atomic no-overwrite file move\nthe source inode and ordinary permissions are preserved\n",
            arguments["source"].as_str().unwrap_or(""),
            arguments["destination"].as_str().unwrap_or(""),
        );
        return Some(preview);
    }
    let mut preview = format!("file: {}\n", arguments["path"].as_str().unwrap_or(""));
    if proposal.name() == crate::tools::WORKSPACE_DELETE_OPERATION {
        preview.push_str("change: delete file\noriginal bytes are retained for managed rewind\n");
        return Some(preview);
    }
    if proposal.name() == crate::tools::WORKSPACE_WRITE_OPERATION {
        preview.push_str("change: write file\ncontents:\n");
        preview.push_str(arguments["content"].as_str().unwrap_or(""));
        return Some(preview);
    }
    let edits = arguments["edits"]
        .as_array()
        .expect("planned patch proposal contains its edits");
    preview.push_str(&format!(
        "change: replace exact text ({} edits)\n",
        edits.len()
    ));
    for (index, edit) in edits.iter().enumerate() {
        preview.push_str(&format!(
            "edit {} replace this exact text:\n{}\nwith:\n{}\n",
            index + 1,
            edit["old_text"].as_str().unwrap_or(""),
            edit["new_text"].as_str().unwrap_or("")
        ));
    }
    Some(preview)
}

fn spawn_interrupt_monitor(
    sender: SyncSender<OwnerEvent<ChildInput>>,
    cancellation: ProcessCancellation,
    deadline: Instant,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let interrupt = child_interruption(&cancellation, deadline);
            let Some(interrupt) = interrupt else {
                thread::sleep(MONITOR_POLL);
                continue;
            };

            match sender.try_send(OwnerEvent::Input(ChildInput::Interrupt(interrupt))) {
                Ok(()) => return,
                Err(TrySendError::Disconnected(_)) => return,
                // Provider/effect completion shares this bounded owner channel.
                Err(TrySendError::Full(_)) => thread::sleep(MONITOR_POLL),
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildInterrupt {
    Cancelled,
    TimedOut,
}

fn child_interruption(
    cancellation: &ProcessCancellation,
    deadline: Instant,
) -> Option<ChildInterrupt> {
    if cancellation.is_cancelled() {
        Some(ChildInterrupt::Cancelled)
    } else if Instant::now() >= deadline {
        Some(ChildInterrupt::TimedOut)
    } else {
        None
    }
}

fn interrupted_not_started_outcome(
    runtime: &SessionRuntime,
    outcome: EffectOutcome,
    before_send: Option<ChildInterrupt>,
    observed: &mut Option<ChildInterrupt>,
) -> EffectOutcome {
    // The journal records the accepted attempt as NotStarted and fails its Turn.
    // The enclosing child effect still reports the actual monitor stop source.
    let Some(interrupt) = before_send else {
        return outcome;
    };
    if outcome != EffectOutcome::Failed
        || !runtime.projection().current_turn().is_some_and(|turn| {
            turn.attempts()
                .last()
                .is_some_and(|attempt| attempt.dispatch_not_started().is_some())
        })
    {
        return outcome;
    }
    observed.get_or_insert(interrupt).outcome()
}

impl ChildInterrupt {
    fn outcome(self) -> EffectOutcome {
        match self {
            Self::Cancelled => EffectOutcome::Cancelled,
            Self::TimedOut => EffectOutcome::TimedOut,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Cancelled => "cancellation",
            Self::TimedOut => "deadline",
        }
    }
}

enum ChildInput {
    Interrupt(ChildInterrupt),
}

struct ChildAdapter {
    input: Option<UserInput>,
    expected_turn_id: TurnId,
    start_command_id: CommandId,
    interrupt_command_id: CommandId,
    interrupt_reason: Option<ChildInterrupt>,
    reported_tools: HashSet<(ModelAttemptId, ToolCallId)>,
    emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    problem_detail: Option<String>,
}

impl ChildAdapter {
    fn new(
        input: UserInput,
        invocation_id: &str,
        session_id: &SessionId,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    ) -> Self {
        let prefix = format!("{}:research-child:{invocation_id}", session_id.as_str());
        Self {
            input: Some(input),
            expected_turn_id: TurnId::new(format!("{prefix}:turn"))
                .expect("research child turn ID is bounded ASCII"),
            start_command_id: CommandId::new(format!("{prefix}:start"))
                .expect("research child command ID is bounded ASCII"),
            interrupt_command_id: CommandId::new(format!("{prefix}:interrupt"))
                .expect("research child command ID is bounded ASCII"),
            interrupt_reason: None,
            reported_tools: HashSet::new(),
            emit,
            problem_detail: None,
        }
    }

    fn emit_activity(&self, message: impl Into<String>) {
        (self.emit)(ProcessOutputChunk {
            stream: ProcessOutputStream::Stdout,
            bytes: message.into().into_bytes(),
        });
    }

    fn outcome(&self, runtime: &SessionRuntime) -> EffectOutcome {
        match runtime
            .projection()
            .current_turn()
            .filter(|turn| turn.id() == &self.expected_turn_id)
            .and_then(|turn| turn.terminal())
        {
            Some(TurnTerminalState::Committed) => EffectOutcome::Applied,
            Some(TurnTerminalState::Interrupted) => self
                .interrupt_reason
                .map_or(EffectOutcome::Cancelled, ChildInterrupt::outcome),
            Some(TurnTerminalState::Failed) => EffectOutcome::Failed,
            // Unknown local effects cannot be reported as a successful cancellation.
            Some(TurnTerminalState::RecoveryRequired) => EffectOutcome::OutcomeUnknown,
            None => EffectOutcome::Failed,
        }
    }

    fn summary(&self, runtime: &SessionRuntime, outcome: EffectOutcome) -> String {
        let turn = runtime
            .projection()
            .current_turn()
            .filter(|turn| turn.id() == &self.expected_turn_id);
        if turn.is_none() {
            return self.problem_detail.as_ref().map_or_else(
                || "Research child failed before its new Turn was accepted.".to_owned(),
                |detail| {
                    format!("Research child failed before its new Turn was accepted: {detail}")
                },
            );
        }
        if outcome == EffectOutcome::Applied {
            return committed_assistant_summary_for_turn(runtime, &self.expected_turn_id);
        }
        if outcome == EffectOutcome::OutcomeUnknown {
            return match self.interrupt_reason {
                Some(interrupt) => format!(
                    "Research child interrupted by {}; local work stopped but the Provider/effect outcome is unresolved. Inspect the child Session before recovery.",
                    interrupt.label()
                ),
                None => "Research child outcome is unresolved; recovery is required.".to_owned(),
            };
        }
        if turn
            .and_then(|turn| turn.attempts().last())
            .is_some_and(|attempt| {
                attempt.outcome() == Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
            })
        {
            return "Research child stopped. Its last Provider request is unconfirmed and may still be billed; it was not retried.".to_owned();
        }
        if let Some(interrupt) = self.interrupt_reason {
            return format!("Research child stopped by {}.", interrupt.label());
        }
        if let Some(detail) = &self.problem_detail {
            return format!("Research child failed: {detail}");
        }
        if outcome == EffectOutcome::Failed
            && let Some(summary) =
                child_response_rejection_summary(runtime, &self.expected_turn_id, "Research")
        {
            return summary;
        }
        if let Some(cause) = turn
            .and_then(|turn| turn.attempts().last())
            .and_then(|attempt| attempt.terminal_detail())
            .and_then(|terminal| terminal.cause())
        {
            return format!(
                "Research child failed: {}",
                activity_label(&crate::view::terminal_cause_view(cause).summary())
            );
        }
        "Research child failed before producing a completed summary.".to_owned()
    }
}

impl OwnerAdapter for ChildAdapter {
    type Input = ChildInput;
    type Metadata = ();

    fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.emit_activity("research: started\n");
        Ok(OwnerControl::Continue)
    }

    fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        Ok(())
    }

    fn action(
        &mut self,
        input: Self::Input,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<Self::Metadata>> {
        match input {
            ChildInput::Interrupt(interrupt) => {
                self.interrupt_reason = Some(interrupt);
                self.emit_activity(format!("research: {} requested\n", interrupt.label()));
                let revision = runtime.projection().revision();
                Ok(OwnerAction::Command {
                    command: RuntimeCommand::Interrupt {
                        command_id: self.interrupt_command_id.clone(),
                        expected_revision: revision,
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                })
            }
        }
    }

    fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
        Ok(())
    }

    fn queued_follow_up(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
        let Some(input) = self.input.take() else {
            return Ok(None);
        };
        let action = if input.attachments.is_empty() {
            OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id: self.start_command_id.clone(),
                    expected_revision: runtime.projection().revision(),
                    turn_id: self.expected_turn_id.clone(),
                    input: input.text,
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: (),
            }
        } else {
            OwnerAction::CapturedStart {
                command_id: self.start_command_id.clone(),
                turn_id: self.expected_turn_id.clone(),
                input,
                cursor: runtime.cursor(),
                metadata: (),
            }
        };
        Ok(Some(action))
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        _cursor: EventSequence,
    ) -> io::Result<OwnerControl> {
        if let Some(turn) = runtime
            .projection()
            .current_turn()
            .filter(|turn| turn.id() == &self.expected_turn_id)
        {
            for (attempt, call) in turn
                .attempts()
                .iter()
                .flat_map(|attempt| attempt.tool_calls().iter().map(move |call| (attempt, call)))
            {
                if !self
                    .reported_tools
                    .insert((attempt.id().clone(), call.tool_call_id().clone()))
                {
                    continue;
                }
                let operation = call.intent().map_or_else(
                    || call.proposal().name(),
                    |intent| intent.normalized_operation(),
                );
                let resource = call
                    .intent()
                    .and_then(|intent| intent.resources().first())
                    .map_or("", String::as_str);
                let operation = activity_label(operation);
                let resource = activity_label(resource);
                if resource.is_empty() {
                    self.emit_activity(format!(
                        "research: tool #{} {}\n",
                        self.reported_tools.len(),
                        operation
                    ));
                } else {
                    self.emit_activity(format!(
                        "research: tool #{} {} {}\n",
                        self.reported_tools.len(),
                        operation,
                        resource
                    ));
                }
            }
        }

        Ok(
            if runtime
                .projection()
                .current_turn()
                .filter(|turn| turn.id() == &self.expected_turn_id)
                .and_then(|turn| turn.terminal())
                .is_some()
                || (self.problem_detail.is_some()
                    && runtime
                        .projection()
                        .current_turn()
                        .is_none_or(|turn| turn.id() != &self.expected_turn_id))
            {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            },
        )
    }

    fn wants_process_output(&self) -> bool {
        true
    }

    fn process_output(&mut self, output: crate::owner::ProcessLiveOutput) -> io::Result<()> {
        self.emit_activity(format!(
            "research: tool output updated (stdout={}B stderr={}B)\n",
            output.stdout.len(),
            output.stderr.len()
        ));
        Ok(())
    }

    fn problem(
        &mut self,
        _runtime: &mut SessionRuntime,
        problem: &InterfaceProblem,
    ) -> io::Result<()> {
        self.problem_detail = Some(format!(
            "{}: {}",
            activity_label(&problem.code),
            // Keep the parent Goal's pending count and warning after the denial reason.
            bounded_text(&problem.message, 256)
        ));
        self.emit_activity(format!(
            "research: runtime problem {}\n",
            activity_label(&problem.code)
        ));
        Ok(())
    }
}

fn activity_label(value: &str) -> String {
    bounded_text(value, 160)
}

fn bounded_text(value: &str, limit: usize) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(limit)
        .collect()
}

fn child_response_rejection_summary(
    runtime: &SessionRuntime,
    expected_turn_id: &TurnId,
    kind: &str,
) -> Option<String> {
    let rejection = runtime
        .projection()
        .current_turn()
        .filter(|turn| turn.id() == expected_turn_id)?
        .attempts()
        .last()?
        .response_rejection()?;
    Some(format!(
        "{kind} child failed: Provider request completed, but the response was not accepted locally. {}. {}",
        crate::view::response_rejection_summary(rejection),
        crate::view::response_rejection_guidance(rejection),
    ))
}

fn child_records_for_turn(
    runtime: &SessionRuntime,
    expected_turn_id: &TurnId,
    record_start: usize,
) -> (usize, Vec<ProviderUsage>) {
    let turn = runtime
        .projection()
        .current_turn()
        .filter(|turn| turn.id() == expected_turn_id);
    let mut attempts = HashMap::new();
    let mut tool_calls = 0;
    if let Some(turn) = turn {
        for attempt in turn.attempts() {
            tool_calls += attempt.tool_calls().len();
            attempts.insert(attempt.id(), attempt.usage());
        }
    }
    // A summary can precede admission or separate two attempts in this Turn.
    // Keep its position in this invocation's journal, even on rejection.
    let usage = runtime.records()[record_start..]
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| match record.event() {
            ReducerEvent::ModelAttemptStarted { attempt_id } => attempts.get(attempt_id).copied(),
            ReducerEvent::ContextCompacted { summary } => Some(summary.usage()),
            ReducerEvent::FailedContextCompactionRecorded { usage, .. } => Some(usage.as_slice()),
            _ => None,
        })
        .filter_map(|observations| {
            observations
                .iter()
                .rev()
                .find(|usage| usage.finality() == UsageFinality::Final)
                .or_else(|| observations.last())
                .cloned()
        })
        .collect();
    (tool_calls, usage)
}

fn committed_assistant_summary_for_turn(
    runtime: &SessionRuntime,
    expected_turn_id: &TurnId,
) -> String {
    // A committed Turn has a completed final attempt with accepted assistant items.
    let attempt = runtime
        .projection()
        .current_turn()
        .expect("an applied child has a committed Turn")
        .attempts()
        .last()
        .expect("a committed child Turn has a final attempt");
    let mut messages = runtime
        .records()
        .iter()
        .rev()
        .flat_map(|transaction| transaction.ledger().iter().rev())
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                text,
                ..
            } if turn_id == expected_turn_id && attempt_id == attempt.id() => Some(text.as_str()),
            _ => None,
        })
        .take(attempt.assistant_items().len())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    messages.reverse();
    messages.join("\n\n")
}

struct BorrowedProvider<'a, P> {
    inner: &'a mut P,
    requests: u32,
    budget_exhausted: bool,
    emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    goal_meter: GoalMeterBinding,
    request_scope: GoalRequestScope,
    max_requests: u32,
    label: &'static str,
    emit_request_count: bool,
    deadline: Instant,
    cancellation: ProcessCancellation,
    interrupted_before_send: Option<ChildInterrupt>,
    start_control: Option<Arc<crate::coding_tasks::CodingTaskControl>>,
}

impl<'a, P> BorrowedProvider<'a, P> {
    fn new(
        inner: &'a mut P,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
        deadline: Instant,
        cancellation: ProcessCancellation,
    ) -> Self {
        Self::with_budget(
            inner,
            emit,
            goal_meter,
            GoalRequestScope::ResearchChild,
            MAX_CHILD_MODEL_REQUESTS,
            "research child",
            true,
            deadline,
            cancellation,
        )
    }

    fn for_coding_child(
        inner: &'a mut P,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
        max_requests: u32,
        deadline: Instant,
        cancellation: ProcessCancellation,
    ) -> Self {
        Self::with_budget(
            inner,
            emit,
            goal_meter,
            GoalRequestScope::CodingChild,
            max_requests,
            "coding child",
            false,
            deadline,
            cancellation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_budget(
        inner: &'a mut P,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
        request_scope: GoalRequestScope,
        max_requests: u32,
        label: &'static str,
        emit_request_count: bool,
        deadline: Instant,
        cancellation: ProcessCancellation,
    ) -> Self {
        Self {
            inner,
            requests: 0,
            budget_exhausted: false,
            emit,
            goal_meter,
            request_scope,
            max_requests,
            label,
            emit_request_count,
            deadline,
            cancellation,
            interrupted_before_send: None,
            start_control: None,
        }
    }

    fn begin_goal_request(
        &self,
        attempt_id: &ModelAttemptId,
    ) -> Result<Option<GoalMeterTicket>, RuntimePortError> {
        let Some((store, session_id, context)) = &self.goal_meter else {
            return Ok(None);
        };
        match store.begin_request(session_id, context, attempt_id, self.request_scope) {
            Ok(GoalDispatchStart::Unmetered) => Ok(None),
            Ok(GoalDispatchStart::Allowed(ticket)) => Ok(Some(GoalMeterTicket {
                store: store.clone(),
                session_id: session_id.clone(),
                ticket,
            })),
            Ok(GoalDispatchStart::Denied(denial)) => Err(RuntimePortError::with_kind(
                RuntimePortErrorKind::ProviderDispatchNotStarted,
                crate::usage::goal_denial_for(store, session_id, denial.message()),
            )),
            Err(error) => Err(goal_meter_start_error(error, self.label)),
        }
    }

    fn settle_goal_request(
        meter_ticket: Option<GoalMeterTicket>,
        attempt_id: &ModelAttemptId,
        completion: &Result<Vec<ProviderEvent>, RuntimePortError>,
    ) -> Result<(), RuntimePortError> {
        let Some(GoalMeterTicket {
            store,
            session_id,
            ticket,
        }) = meter_ticket
        else {
            return Ok(());
        };
        let settled = match completion {
            Ok(events) => store.settle(
                &session_id,
                &ticket,
                provider_usage_tokens(events, attempt_id),
            ),
            Err(error) if error.kind() == &RuntimePortErrorKind::ProviderDispatchNotStarted => {
                store.settle_not_started(&session_id, &ticket)
            }
            Err(_) => store.settle(&session_id, &ticket, None),
        };
        settled.map(|_| ()).map_err(|error| {
            let (kind, boundary) = match completion {
                Err(dispatch_error)
                    if dispatch_error.kind()
                        == &RuntimePortErrorKind::ProviderDispatchNotStarted =>
                {
                    (
                        RuntimePortErrorKind::ProviderDispatchNotStarted,
                        "before child Provider dispatch",
                    )
                }
                _ => (
                    RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                    "after child Provider dispatch",
                ),
            };
            RuntimePortError::with_kind(
                kind,
                format!("Session Goal usage could not be settled {boundary}: {error}"),
            )
        })
    }

    fn reserve_request(&mut self) -> Result<(), RuntimePortError> {
        if self.requests >= self.max_requests {
            self.budget_exhausted = true;
            return Err(RuntimePortError::with_kind(
                RuntimePortErrorKind::ProviderDispatchNotStarted,
                format!(
                    "{} model request budget exceeded (maximum {})",
                    self.label, self.max_requests
                ),
            ));
        }
        self.requests += 1;
        if self.emit_request_count {
            (self.emit)(ProcessOutputChunk {
                stream: ProcessOutputStream::Stdout,
                bytes: format!("research: model request #{}\n", self.requests).into_bytes(),
            });
        }
        Ok(())
    }

    fn reject_interrupted_request(
        &mut self,
        attempt_id: &ModelAttemptId,
        ticket: Option<GoalMeterTicket>,
        interrupt: ChildInterrupt,
    ) -> Result<Option<GoalMeterTicket>, RuntimePortError> {
        let error = RuntimePortError::with_kind(
            RuntimePortErrorKind::ProviderDispatchNotStarted,
            format!(
                "{} stopped by {} before Provider dispatch",
                self.label,
                interrupt.label()
            ),
        );
        Self::settle_goal_request(ticket, attempt_id, &Err(error.clone()))?;
        self.interrupted_before_send = Some(interrupt);
        Err(error)
    }

    fn prepare_request(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<Option<GoalMeterTicket>, RuntimePortError> {
        // Avoid issuing a Goal ticket when the child has already stopped.
        if let Some(interrupt) = child_interruption(&self.cancellation, self.deadline) {
            return self.reject_interrupted_request(attempt_id, None, interrupt);
        }
        if let Some(control) = &self.start_control
            && !control.first_send_allowed()
        {
            control.stop();
            return Err(RuntimePortError::with_kind(
                RuntimePortErrorKind::ProviderDispatchNotStarted,
                "background coding child start was not confirmed before Provider dispatch",
            ));
        }
        let ticket = self.begin_goal_request(attempt_id)?;
        // Goal storage may have blocked while the child stopped.
        if let Some(interrupt) = child_interruption(&self.cancellation, self.deadline) {
            return self.reject_interrupted_request(attempt_id, ticket, interrupt);
        }
        if let Err(error) = self.reserve_request() {
            Self::settle_goal_request(ticket, attempt_id, &Err(error.clone()))?;
            return Err(error);
        }
        // reserve_request can invoke the research activity callback, so check
        // once more before handing the request to the underlying Provider.
        if let Some(interrupt) = child_interruption(&self.cancellation, self.deadline) {
            if self.emit_request_count {
                (self.emit)(ProcessOutputChunk {
                    stream: ProcessOutputStream::Stdout,
                    bytes: format!(
                        "research: model request #{} was not sent ({}).\n",
                        self.requests,
                        interrupt.label()
                    )
                    .into_bytes(),
                });
            }
            self.requests -= 1;
            return self.reject_interrupted_request(attempt_id, ticket, interrupt);
        }
        // The adapter's state_changed error can be observed after the current
        // dispatch step was built. This is the last gate before the real send.
        if let Some(control) = &self.start_control
            && !control.first_send_allowed()
        {
            control.stop();
            self.requests -= 1;
            let error = RuntimePortError::with_kind(
                RuntimePortErrorKind::ProviderDispatchNotStarted,
                "background coding child start was not confirmed before Provider dispatch",
            );
            Self::settle_goal_request(ticket, attempt_id, &Err(error.clone()))?;
            return Err(error);
        }
        Ok(ticket)
    }
}

impl<P: ProviderPort> ProviderPort for BorrowedProvider<'_, P> {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = provider_request_attempt_id(&request).clone();
        let meter_ticket = self.prepare_request(&attempt_id)?;
        let completion = self.inner.send(request);
        Self::settle_goal_request(meter_ticket, &attempt_id, &completion)?;
        completion
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt_id)
    }
}

impl<P: CancellableProviderPort> CancellableProviderPort for BorrowedProvider<'_, P> {
    type Cancellation = P::Cancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.inner.prepare_dispatch()
    }

    fn set_service_tier(
        &mut self,
        service_tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        self.inner.set_service_tier(service_tier)
    }

    fn set_anthropic_speed(
        &mut self,
        anthropic_speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        self.inner.set_anthropic_speed(anthropic_speed)
    }

    fn check_successor_request_ready(
        &mut self,
        not_before: Instant,
    ) -> Result<Option<String>, RuntimePortError> {
        if self.request_interruption_pending() {
            return Ok(Some(format!(
                "{} was cancelled or its deadline elapsed",
                self.label
            )));
        }
        if not_before >= self.deadline {
            return Ok(Some(format!(
                "the next request time is beyond the {} deadline",
                self.label
            )));
        }
        if self.requests >= self.max_requests {
            self.budget_exhausted = true;
            return Ok(Some(format!(
                "{} model request budget exceeded (maximum {})",
                self.label, self.max_requests
            )));
        }
        if let Some((store, session_id, context)) = &self.goal_meter {
            let denial = store
                .check_successor_request(session_id, context, self.request_scope)
                .map_err(|error| {
                    RuntimePortError::new(format!(
                        "Session Goal request eligibility could not be checked for {}: {error}",
                        self.label
                    ))
                })?;
            if let Some(denial) = denial {
                return Ok(Some(crate::usage::goal_denial_for(
                    store,
                    session_id,
                    denial.message(),
                )));
            }
        }
        self.inner.check_successor_request_ready(not_before)
    }

    fn request_interruption_pending(&self) -> bool {
        self.cancellation.is_cancelled()
            || Instant::now() >= self.deadline
            || self.inner.request_interruption_pending()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.inner.set_tool_directory(tools)
    }

    fn send_with_live(
        &mut self,
        request: ProviderRequest,
        emit: &mut dyn FnMut(codepursuit_protocol::ProviderLiveSignal),
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = provider_request_attempt_id(&request).clone();
        let meter_ticket = self.prepare_request(&attempt_id)?;
        let completion = self.inner.send_with_live(request, emit);
        Self::settle_goal_request(meter_ticket, &attempt_id, &completion)?;
        completion
    }
}

fn provider_request_attempt_id(request: &ProviderRequest) -> &ModelAttemptId {
    request.attempt_id()
}

fn goal_meter_start_error(error: GoalStorageError, label: &str) -> RuntimePortError {
    RuntimePortError::with_kind(
        RuntimePortErrorKind::ProviderDispatchNotStarted,
        format!("Session Goal could not authorize {label} dispatch: {error}"),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coding_child::CodingChildLaunchBinding;
    use crate::session::{BuiltinToolPolicy, SessionApproval, WorkspaceInstructionPolicy};
    use codepursuit_core::{
        AccountProfileIdentity, ProviderApiSurfaceV1, ProviderContinuationCheckpoint,
        ProviderContinuationInput, ProviderContinuationOffer, ProviderDiagnostic,
        ProviderDiagnosticDisposition, ProviderFailureClass, ProviderKind, ProviderModelIdentity,
        ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint, RuntimeStep,
        SafeProviderError, UsageSource,
    };
    use codepursuit_protocol::{AssistantItemId, SessionId, WorkspaceId};
    use codepursuit_storage::{SessionDescriptor, SqliteRuntimeJournal};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn child_owner_error_preserves_only_a_direct_typed_io_payload() {
        let kind = RuntimePortErrorKind::CommitOutcomeUnknown {
            command_id: CommandId::new("child-owner-unknown-commit").unwrap(),
        };
        for child in ["research", "coding"] {
            let typed = io::Error::other(RuntimePortError::with_kind(kind.clone(), "safe message"));
            let error = child_owner_error(child, typed);
            assert_eq!(error.kind(), &kind);
            assert_eq!(
                error.detail(),
                format!("{child} child owner failed: safe message")
            );

            let ordinary = child_owner_error(child, io::Error::other("ordinary I/O failure"));
            assert_eq!(ordinary.kind(), &RuntimePortErrorKind::Other);
            assert_eq!(
                ordinary.detail(),
                format!("{child} child owner failed: ordinary I/O failure")
            );
        }
    }

    #[test]
    fn coding_child_managed_write_preview_keeps_full_proposal() {
        let last_line = "final write marker 终点\n";
        let mut content = "managed write line\n".repeat(300);
        content.push_str(&"x".repeat(6650 - content.len() - last_line.len() - 1));
        content.push('\n');
        content.push_str(last_line);
        assert_eq!(content.len(), 6650);
        let proposal = codepursuit_core::ToolProposal::new(
            ToolCallId::new("long-write-preview").unwrap(),
            crate::tools::WORKSPACE_WRITE_OPERATION,
            serde_json::json!({"path": "notes.md", "content": content}).to_string(),
        )
        .unwrap();

        let preview = managed_edit_preview(&proposal).unwrap();
        assert!(
            preview.ends_with(last_line),
            "the final write line was lost"
        );
        assert!(
            preview.ends_with(&content),
            "the proposed bytes must be shown"
        );
        assert!(preview.starts_with("file: notes.md\nchange: write file\ncontents:\n"));
        assert!(!preview.contains("preview truncated"));
    }

    #[test]
    fn coding_child_managed_patch_preview_keeps_every_replacement() {
        let first_old = "first old line\n".repeat(150);
        let first_new = "first new line\n".repeat(150);
        let last_old = "final old match 终点";
        let last_line = "final replacement marker 终点";
        let last_new = format!(
            "{}{last_line}",
            "x".repeat(6650 - first_old.len() - first_new.len() - last_old.len() - last_line.len())
        );
        let proposal = codepursuit_core::ToolProposal::new(
            ToolCallId::new("long-patch-preview").unwrap(),
            crate::tools::WORKSPACE_PATCH_OPERATION,
            serde_json::json!({
                "path": "notes.md",
                "edits": [
                    {"old_text": first_old, "new_text": first_new},
                    {"old_text": last_old, "new_text": last_new},
                ]
            })
            .to_string(),
        )
        .unwrap();

        let preview = managed_edit_preview(&proposal).unwrap();
        assert!(
            preview.ends_with(&format!("{last_new}\n")),
            "the final replacement was lost"
        );
        assert!(preview.contains(&first_old));
        assert!(preview.contains(&first_new));
        assert!(preview.contains(&format!(
            "edit 2 replace this exact text:\n{last_old}\nwith:\n"
        )));
        assert!(!preview.contains("preview truncated"));
    }

    fn test_runtime(label: &str) -> (std::path::PathBuf, SessionRuntime) {
        test_runtime_with_policy(
            label,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
        )
    }

    fn test_runtime_with_policy(
        label: &str,
        policy: BuiltinToolPolicy,
        approval: SessionApproval,
    ) -> (std::path::PathBuf, SessionRuntime) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-research-child-{label}-{}-{}-{unique}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("research test root is unused");
        let runtime = test_runtime_at(&directory, label, policy, approval);
        (directory, runtime)
    }

    fn test_runtime_at(
        directory: &std::path::Path,
        label: &str,
        policy: BuiltinToolPolicy,
        approval: SessionApproval,
    ) -> SessionRuntime {
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            codepursuit_core::ProviderEndpointV1::new(
                "https://fixture.invalid",
                "/v1",
                "fixture-destination",
            )
            .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let session_id = SessionId::new(format!("research-child-session-{label}")).unwrap();
        let workspace_id = WorkspaceId::new(format!("research-child-workspace-{label}")).unwrap();
        SessionRuntime::create(
            directory.join("runtime.db"),
            directory,
            session_id,
            workspace_id,
            &descriptor,
            policy,
            approval,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap()
    }

    fn completed_events(
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        text: &str,
        tool: Option<(&str, &str)>,
    ) -> Vec<ProviderEvent> {
        let mut events = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: text.to_owned(),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
        ];
        let mut tool_call_ids = Vec::new();
        if let Some((call_id, path)) = tool {
            let tool_call_id = ToolCallId::new(call_id.to_owned()).unwrap();
            tool_call_ids.push(tool_call_id.clone());
            events.extend([
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: crate::tools::WORKSPACE_READ_OPERATION.to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id,
                    arguments: serde_json::json!({
                        "schema_version": 1,
                        "path": path,
                    })
                    .to_string(),
                },
            ]);
        }
        events.extend([
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids,
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id,
                terminal: ProviderTerminal::completed(),
            },
        ]);
        events
    }

    #[derive(Clone)]
    pub(crate) struct NoopCancellation;

    impl crate::owner::DispatchCancellation for NoopCancellation {
        fn cancel(&self) {}
    }

    enum NativeBoundaryStop {
        Cancel(ProcessCancellation),
        Deadline,
    }

    #[derive(Default)]
    struct NativeHopProvider {
        attempts: Vec<ModelAttemptId>,
        stop_at_boundary: Option<NativeBoundaryStop>,
        successor_checks: usize,
    }

    fn native_hop_usage(index: usize) -> ProviderUsage {
        let index = u64::try_from(index).unwrap();
        ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(2),
            Some(index + 1),
            None,
            None,
            Some(index + 3),
        )
        .unwrap()
    }

    impl ProviderPort for NativeHopProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            match &request {
                ProviderRequest::Start { .. } if self.attempts.is_empty() => {}
                ProviderRequest::NativeContinuation {
                    original_input,
                    checkpoints,
                    ..
                } if !self.attempts.is_empty() => {
                    assert_eq!(original_input.as_str(), "original native request");
                    assert_eq!(checkpoints.len(), self.attempts.len());
                    for (index, checkpoint) in checkpoints.iter().enumerate() {
                        assert_eq!(checkpoint.as_str(), format!("checkpoint-{}", index + 1));
                    }
                }
                _ => panic!("each later child request must continue the original native chain"),
            }
            self.attempts.push(attempt_id.clone());
            let hop = self.attempts.len();
            Ok(vec![
                ProviderEvent::UsageObserved {
                    attempt_id: attempt_id.clone(),
                    usage: native_hop_usage(hop),
                },
                ProviderEvent::ContinuationOffered {
                    attempt_id: attempt_id.clone(),
                    offer: ProviderContinuationOffer {
                        original_input: (hop == 1).then(|| {
                            ProviderContinuationInput::new("original native request".to_owned())
                                .unwrap()
                        }),
                        checkpoint: ProviderContinuationCheckpoint::new(format!(
                            "checkpoint-{hop}"
                        ))
                        .unwrap(),
                    },
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::incomplete("native continuation available")
                        .unwrap(),
                },
            ])
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for NativeHopProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn check_successor_request_ready(
            &mut self,
            _not_before: Instant,
        ) -> Result<Option<String>, RuntimePortError> {
            self.successor_checks += 1;
            match self.stop_at_boundary.take() {
                Some(NativeBoundaryStop::Cancel(cancellation)) => cancellation.cancel(),
                Some(NativeBoundaryStop::Deadline) => thread::sleep(Duration::from_millis(2_200)),
                None => {}
            }
            Ok(None)
        }
    }

    #[test]
    fn child_native_hops_obey_research_and_coding_request_budgets() {
        for (coding, expected) in [(false, 8_usize), (true, 32_usize)] {
            let label = if coding {
                "native-budget-coding"
            } else {
                "native-budget-research"
            };
            let policy = if coding {
                BuiltinToolPolicy::CodingChild
            } else {
                BuiltinToolPolicy::Research
            };
            let directory = tempfile::tempdir().unwrap();
            let mut runtime =
                test_runtime_at(directory.path(), label, policy, SessionApproval::AllowOnce);
            let (goal_store, parent_session_id, goal_context) =
                parent_goal_meter(directory.path(), label);
            let mut provider = NativeHopProvider::default();
            let meter = Some((goal_store.clone(), parent_session_id.clone(), goal_context));
            let result = if coding {
                run_coding_child(
                    &mut runtime,
                    &mut provider,
                    "complete the task",
                    ProcessCancellation::default(),
                    Arc::new(|_| {}),
                    meter,
                    coding_bridge(),
                )
            } else {
                run_child(
                    &mut runtime,
                    &mut provider,
                    "complete the task",
                    label,
                    ProcessCancellation::default(),
                    Duration::from_secs(30),
                    Arc::new(|_| {}),
                    meter,
                )
            }
            .unwrap();
            assert_eq!(result.outcome, EffectOutcome::Failed);
            assert_eq!(result.model_requests, u32::try_from(expected).unwrap());
            assert_eq!(provider.attempts.len(), expected);
            assert_eq!(result.tool_calls, 0);
            let expected_summary = if coding {
                "32-request task model request limit"
            } else {
                "8-request model budget"
            };
            assert!(
                result.summary.contains(expected_summary),
                "{}",
                result.summary
            );

            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
            assert_eq!(
                turn.attempts().len(),
                expected,
                "no extra attempt is created"
            );
            assert_eq!(result.usage.len(), expected);
            for (index, attempt) in turn.attempts().iter().enumerate() {
                let usage = native_hop_usage(index + 1);
                assert_eq!(attempt.id(), &provider.attempts[index]);
                assert_eq!(
                    attempt.outcome(),
                    Some(codepursuit_core::ModelAttemptOutcome::Incomplete)
                );
                assert!(attempt.transport_ended());
                assert_eq!(attempt.usage(), std::slice::from_ref(&usage));
                assert_eq!(result.usage[index], usage);
                assert!(attempt.tool_calls().is_empty());
                if index == 0 {
                    assert!(attempt.selected_checkpoint_attempt_id().is_none());
                    assert!(
                        attempt
                            .continuation_offer()
                            .unwrap()
                            .original_input
                            .is_some()
                    );
                } else {
                    assert_eq!(
                        attempt.selected_checkpoint_attempt_id(),
                        Some(&provider.attempts[index - 1])
                    );
                    assert!(
                        attempt
                            .continuation_offer()
                            .unwrap()
                            .original_input
                            .is_none()
                    );
                }
            }
            let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
            let total: u64 = (1..=expected)
                .map(|index| u64::try_from(index).unwrap() + 3)
                .sum();
            assert_eq!(goal.known_tokens, total);
            assert_eq!(goal.unknown_requests, 0);
            assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);
            drop(runtime);
            drop(goal_store);
            directory.close().unwrap();
        }
    }

    #[test]
    fn child_native_hop_boundary_delivers_deadline_and_cancel_before_next_attempt() {
        for timed_out in [false, true] {
            let label = if timed_out {
                "native-boundary-deadline"
            } else {
                "native-boundary-cancel"
            };
            let directory = tempfile::tempdir().unwrap();
            let mut runtime = test_runtime_at(
                directory.path(),
                label,
                BuiltinToolPolicy::Research,
                SessionApproval::AllowOnce,
            );
            let cancellation = ProcessCancellation::default();
            let mut provider = NativeHopProvider {
                stop_at_boundary: Some(if timed_out {
                    NativeBoundaryStop::Deadline
                } else {
                    NativeBoundaryStop::Cancel(cancellation.clone())
                }),
                ..NativeHopProvider::default()
            };
            let result = run_child(
                &mut runtime,
                &mut provider,
                "complete the task",
                label,
                cancellation,
                Duration::from_secs(2),
                Arc::new(|_| {}),
                None,
            )
            .unwrap();
            assert_eq!(provider.successor_checks, 1);
            assert_eq!(provider.attempts.len(), 1);
            assert_eq!(result.model_requests, 1);
            assert_eq!(
                result.outcome,
                if timed_out {
                    EffectOutcome::TimedOut
                } else {
                    EffectOutcome::Cancelled
                }
            );
            assert!(
                result.summary.contains(if timed_out {
                    "deadline"
                } else {
                    "cancellation"
                }),
                "{}",
                result.summary
            );
            assert_eq!(result.usage, vec![native_hop_usage(1)]);
            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.terminal(), Some(TurnTerminalState::Interrupted));
            assert_eq!(turn.attempts().len(), 1, "no second attempt is created");
            let first = &turn.attempts()[0];
            assert_eq!(first.id(), &provider.attempts[0]);
            assert_eq!(
                first.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Incomplete)
            );
            assert_eq!(first.usage(), std::slice::from_ref(&native_hop_usage(1)));
            assert!(first.transport_ended());
            drop(runtime);
            directory.close().unwrap();
        }
    }

    struct ScriptProvider {
        requests: usize,
    }

    impl ProviderPort for ScriptProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            let assistant =
                AssistantItemId::new(format!("research-assistant-{}", self.requests)).unwrap();
            let mut events = match self.requests {
                1 => completed_events(
                    attempt_id.clone(),
                    assistant,
                    "Reading first file.",
                    Some(("research-read-one", "one.txt")),
                ),
                2 => completed_events(
                    attempt_id.clone(),
                    assistant,
                    "Reading second file.",
                    Some(("research-read-two", "two.txt")),
                ),
                3 => completed_events(attempt_id.clone(), assistant, "All files read.", None),
                _ => panic!("the scripted research task exceeded its expected requests"),
            };
            events.insert(
                events.len() - 2,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(4),
                        Some(2),
                        None,
                        None,
                        Some(6),
                    )
                    .unwrap(),
                },
            );
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for ScriptProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    #[test]
    fn research_child_owner_preserves_unknown_journal_commit() {
        let cleanup;
        let (directory, mut runtime) = test_runtime("owner-unknown-commit");
        cleanup = SummaryFixtureCleanup(directory.clone());
        std::fs::write(directory.join("one.txt"), "research evidence\n").unwrap();
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE research_deferred_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE research_deferred_child(
                     id INTEGER,
                     FOREIGN KEY(id) REFERENCES research_deferred_parent(id)
                         DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER research_fail_next_attempt
                 AFTER INSERT ON execution_events
                 WHEN json_extract(NEW.payload_json, '$.kind') = 'ModelAttemptStarted'
                   AND EXISTS (
                       SELECT 1 FROM execution_events AS prior
                       WHERE prior.session_id = NEW.session_id
                         AND prior.turn_id = NEW.turn_id
                         AND json_extract(prior.payload_json, '$.kind') = 'ToolOutcomeCommitted'
                         AND json_extract(prior.payload_json, '$.payload.tool_call_id') = 'research-read-one'
                   )
                 BEGIN
                     INSERT INTO research_deferred_child(id) VALUES (1);
                 END;",
            )
            .unwrap();
        drop(connection);

        let mut provider = ScriptProvider { requests: 0 };
        let error = run_child(
            &mut runtime,
            &mut provider,
            "Read the evidence.",
            "owner-unknown-commit",
            ProcessCancellation::default(),
            Duration::from_secs(10),
            Arc::new(|_| {}),
            None,
        )
        .unwrap_err();
        assert!(matches!(
            error.kind(),
            RuntimePortErrorKind::CommitOutcomeUnknown { .. }
        ));
        assert_eq!(
            error.detail(),
            "research child owner failed: the Runtime command did not complete"
        );
        assert_eq!(provider.requests, 1);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), None);
        assert_eq!(turn.attempts().len(), 1);
        let read = &turn.attempts()[0].tool_calls()[0];
        assert_eq!(read.tool_call_id().as_str(), "research-read-one");
        assert!(matches!(
            read.committed_outcome(),
            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
                if effect.outcome == EffectOutcome::Applied
        ));
        drop(runtime);
        drop(cleanup);
    }

    #[test]
    fn research_child_first_attempt_commit_failure_returns_unknown() {
        const INPUT: &str = "Read the evidence.";
        const INVOCATION: &str = "first-attempt-commit";
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("runtime.db");
        let session_id = SessionId::new("research-first-attempt-commit").unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            codepursuit_core::ProviderEndpointV1::new(
                "https://fixture.invalid",
                "/v1",
                "fixture-destination",
            )
            .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            &database,
            directory.path(),
            session_id.clone(),
            WorkspaceId::new("research-first-attempt-workspace").unwrap(),
            &descriptor,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let revision = runtime.projection().revision().0;
        let turn_id = TurnId::new(format!(
            "{}:research-child:{INVOCATION}:turn",
            session_id.as_str()
        ))
        .unwrap();
        let start_command = CommandId::new(format!(
            "{}:research-child:{INVOCATION}:start",
            session_id.as_str()
        ))
        .unwrap();
        let attempt_command = CommandId::new(format!(
            "{}:runtime:{revision}:command:1",
            session_id.as_str()
        ))
        .unwrap();

        let mut connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE first_attempt_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE first_attempt_child(
                     id INTEGER,
                     FOREIGN KEY(id) REFERENCES first_attempt_parent(id)
                         DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER fail_first_attempt
                 AFTER INSERT ON execution_events
                 WHEN json_extract(NEW.payload_json, '$.kind') = 'ModelAttemptStarted'
                   AND EXISTS (
                       SELECT 1 FROM execution_events AS prior
                       WHERE prior.session_id = NEW.session_id
                         AND prior.turn_id = NEW.turn_id
                         AND json_extract(prior.payload_json, '$.kind') = 'TurnStarted'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM execution_events AS prior
                       WHERE prior.session_id = NEW.session_id
                         AND prior.turn_id = NEW.turn_id
                         AND prior.sequence < NEW.sequence
                         AND json_extract(prior.payload_json, '$.kind') = 'ModelAttemptStarted'
                   )
                 BEGIN
                     INSERT INTO first_attempt_child(id) VALUES (1);
                 END;",
            )
            .unwrap();
        // Establish that this fixture rejects COMMIT, rather than the INSERT.
        let transaction = connection.transaction().unwrap();
        transaction
            .execute("INSERT INTO first_attempt_child(id) VALUES (1)", [])
            .unwrap();
        let probe = transaction.commit().unwrap_err();
        assert!(matches!(
            &probe,
            rusqlite::Error::SqliteFailure(error, _)
                if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        ));
        drop(connection);

        let activity = Arc::new(std::sync::Mutex::new(Vec::<(Duration, String)>::new()));
        let activity_sink = Arc::clone(&activity);
        let started = Instant::now();
        let emit = Arc::new(move |chunk: ProcessOutputChunk| {
            activity_sink.lock().unwrap().push((
                started.elapsed(),
                String::from_utf8_lossy(&chunk.bytes).into_owned(),
            ));
        });
        let mut provider = ScriptProvider { requests: 0 };
        let result = run_child(
            &mut runtime,
            &mut provider,
            INPUT,
            INVOCATION,
            ProcessCancellation::default(),
            Duration::from_secs(1),
            emit,
            None,
        );
        let elapsed = started.elapsed();
        let activity = activity.lock().unwrap().clone();
        let turn = runtime.projection().current_turn();
        let accepted_inputs = runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.ledger())
            .filter(|entry| {
                matches!(entry,
                    SemanticLedgerEntry::UserInputAccepted {
                        turn_id: accepted_turn,
                        source: codepursuit_core::TurnInputSource::User,
                        input,
                        attachments,
                    } if accepted_turn == &turn_id && input == INPUT && attachments.is_empty())
            })
            .count();
        let connection = rusqlite::Connection::open(&database).unwrap();
        let (turn_events, attempt_events): (i64, i64) = connection
            .query_row(
                "SELECT
                     count(*) FILTER (WHERE json_extract(payload_json, '$.kind') = 'TurnStarted'),
                     count(*) FILTER (WHERE json_extract(payload_json, '$.kind') = 'ModelAttemptStarted')
                 FROM execution_events WHERE session_id = ?1 AND turn_id = ?2",
                rusqlite::params![session_id.as_str(), turn_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let command_count = |command: &CommandId| -> i64 {
            connection
                .query_row(
                    "SELECT count(*) FROM runtime_commands WHERE session_id = ?1 AND command_id = ?2",
                    rusqlite::params![session_id.as_str(), command.as_str()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let start_commands = command_count(&start_command);
        let attempt_commands = command_count(&attempt_command);
        let deferred_rows: i64 = connection
            .query_row("SELECT count(*) FROM first_attempt_child", [], |row| {
                row.get(0)
            })
            .unwrap();
        let observed = format!(
            "result={result:?}, elapsed={elapsed:?}, lifecycle={:?}, terminal={:?}, attempts={:?}, \
             accepted_inputs={accepted_inputs}, turn_events={turn_events}, attempt_events={attempt_events}, \
             start_commands={start_commands}, attempt_commands={attempt_commands}, \
             deferred_rows={deferred_rows}, provider_requests={}, fk_commit_probe={probe:?}, \
             activity={activity:?}",
            turn.map(|turn| turn.lifecycle()),
            turn.and_then(|turn| turn.terminal()),
            turn.map(|turn| turn.attempts().len()),
            provider.requests,
        );
        println!("first-attempt commit: {observed}");
        assert_eq!(turn.map(|turn| turn.id()), Some(&turn_id), "{observed}");
        assert_eq!(provider.requests, 0, "{observed}");
        assert_eq!(
            turn.map(|turn| turn.attempts().len()),
            Some(0),
            "{observed}"
        );
        assert_eq!(accepted_inputs, 1, "{observed}");
        assert_eq!((turn_events, attempt_events), (1, 0), "{observed}");
        assert_eq!(
            (start_commands, attempt_commands, deferred_rows),
            (1, 0, 0),
            "{observed}"
        );

        let problem_at = activity.iter().find_map(|(time, message)| {
            message
                .contains("research: runtime problem session.runtime_error")
                .then_some(*time)
        });
        if result.is_ok() {
            assert!(
                problem_at.is_some_and(|time| time < Duration::from_secs(1)),
                "{observed}"
            );
            assert!(
                activity
                    .iter()
                    .any(|(_, message)| message.contains("deadline requested")),
                "{observed}"
            );
        } else {
            assert!(elapsed < Duration::from_secs(1), "{observed}");
        }
        let error = result.expect_err(&observed);
        assert!(
            matches!(error.kind(),
                RuntimePortErrorKind::CommitOutcomeUnknown { command_id } if command_id == &attempt_command
            ),
            "{observed}"
        );
        assert_eq!(
            turn.map(|turn| turn.lifecycle()),
            Some(codepursuit_core::TurnLifecycle::Active),
            "{observed}"
        );
        assert_eq!(turn.and_then(|turn| turn.terminal()), None, "{observed}");
        let projection = runtime.projection().clone();
        drop(connection);
        drop(runtime);
        let reopened = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
        assert_eq!(reopened.projection(), &projection);
        assert!(
            reopened
                .user_input_accepted(&start_command, &turn_id, None)
                .unwrap()
        );
    }

    struct RetryBoundaryProvider {
        requests: usize,
        retry_at_unix_ms: u64,
        cancel_in_preflight: Option<ProcessCancellation>,
    }

    impl ProviderPort for RetryBoundaryProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = provider_request_attempt_id(&request).clone();
            self.requests += 1;
            if self.requests > 1 {
                return Ok(completed_events(
                    attempt_id,
                    AssistantItemId::new("unexpected-child-retry").unwrap(),
                    "unexpected second physical request",
                    None,
                ));
            }
            let error =
                SafeProviderError::new(ProviderFailureClass::Overload, "http_503", "HTTP 503")
                    .unwrap()
                    .with_retry_advice(codepursuit_core::ProviderRetryAdvice::new(Some(
                        self.retry_at_unix_ms,
                    )));
            Ok(vec![
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::failed(error),
                },
            ])
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for RetryBoundaryProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn check_successor_request_ready(
            &mut self,
            _not_before: Instant,
        ) -> Result<Option<String>, RuntimePortError> {
            if let Some(cancellation) = self.cancel_in_preflight.take() {
                cancellation.cancel();
                return Ok(Some("child cancellation reached preflight".to_owned()));
            }
            Ok(None)
        }
    }

    #[test]
    fn child_retry_beyond_remaining_deadline_keeps_original_failure() {
        let (directory, mut runtime) = test_runtime("retry-deadline-insufficient");
        let retry_at_unix_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 20_000;
        let mut provider = RetryBoundaryProvider {
            requests: 0,
            retry_at_unix_ms,
            cancel_in_preflight: None,
        };
        let result = run_child(
            &mut runtime,
            &mut provider,
            "answer the task",
            "retry-deadline-insufficient",
            ProcessCancellation::default(),
            Duration::from_secs(10),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert!(result.summary.contains("deadline"), "{}", result.summary);
        assert_eq!(result.model_requests, 1);
        assert_eq!(provider.requests, 1);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(
            turn.attempts()[0].outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::Failed)
        );
        assert!(turn.attempts()[0].retry_at_unix_ms().is_none());
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn child_retry_cancellation_during_preflight_uses_monitor_source() {
        let (directory, mut runtime) = test_runtime("retry-cancel-in-preflight");
        let cancellation = ProcessCancellation::default();
        let retry_at_unix_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 2_000;
        let mut provider = RetryBoundaryProvider {
            requests: 0,
            retry_at_unix_ms,
            cancel_in_preflight: Some(cancellation.clone()),
        };
        let result = run_child(
            &mut runtime,
            &mut provider,
            "answer the task",
            "retry-cancel-in-preflight",
            cancellation,
            Duration::from_secs(10),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
        assert_eq!(result.outcome, EffectOutcome::Cancelled);
        assert!(
            result.summary.contains("cancellation"),
            "{}",
            result.summary
        );
        assert_eq!(result.model_requests, 1);
        assert_eq!(provider.requests, 1);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Interrupted));
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(
            turn.attempts()[0].outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::Failed)
        );
        assert!(turn.attempts()[0].retry_at_unix_ms().is_none());
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn child_send_and_retry_denials_report_unsettled_parent_requests() {
        for (label, expected_sends, reason) in [
            ("goal-send", 0, "token budget reached"),
            ("goal-retry", 1, "usage that is unknown"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut runtime = test_runtime_at(
                directory.path(),
                label,
                BuiltinToolPolicy::Research,
                SessionApproval::AllowOnce,
            );
            let (store, parent, context) = parent_goal_meter(directory.path(), label);
            let begin = |name| {
                let GoalDispatchStart::Allowed(ticket) = store
                    .begin_request(
                        &parent,
                        &context,
                        &ModelAttemptId::new(name).unwrap(),
                        GoalRequestScope::CodingChild,
                    )
                    .unwrap()
                else {
                    panic!("sibling should be admitted before the budget is reached")
                };
                ticket
            };
            let sibling = begin("still-running");
            if expected_sends == 0 {
                let finished = begin("finished");
                assert!(store.settle(&parent, &finished, Some(1_000)).unwrap());
            }
            // On the retry path the first 503 has no usage, so the budget blocks a retry.
            let mut provider = RetryBoundaryProvider {
                requests: 0,
                retry_at_unix_ms: 0,
                cancel_in_preflight: None,
            };
            let result = run_child(
                &mut runtime,
                &mut provider,
                "answer the task",
                label,
                ProcessCancellation::default(),
                Duration::from_secs(10),
                Arc::new(|_| {}),
                Some((store.clone(), parent.clone(), context)),
            )
            .unwrap();
            assert_eq!(result.outcome, EffectOutcome::Failed);
            assert_eq!(provider.requests, expected_sends);
            assert!(result.summary.contains(reason), "{}", result.summary);
            assert!(
                result.summary.contains("Unsettled Provider requests: 1.")
                    && result.summary.contains("may still add to the token total."),
                "{}",
                result.summary
            );
            assert_eq!(store.pending_count_for(&parent).unwrap(), 1);
            assert!(store.settle(&parent, &sibling, Some(7)).unwrap());
        }
    }

    #[test]
    fn child_retry_parent_goal_gate_write_error_exits_without_another_attempt() {
        let (directory, mut runtime) = test_runtime("retry-parent-goal-error");
        let (goal_store, parent_session_id, goal_context) =
            parent_goal_meter(&directory, "retry-check-error");
        let connection =
            rusqlite::Connection::open(directory.join("parent-meter-retry-check-error.db"))
                .unwrap();
        connection.execute_batch(
            "CREATE TRIGGER reject_child_retry_usage_limit BEFORE UPDATE OF status ON session_goals
             WHEN NEW.status = 'usage_limited'
             BEGIN SELECT RAISE(ABORT, 'forced child retry Goal gate failure'); END;"
        ).unwrap();
        let retry_at_unix_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 2_000;
        let mut provider = RetryBoundaryProvider {
            requests: 0,
            retry_at_unix_ms,
            cancel_in_preflight: None,
        };
        let error = run_child(
            &mut runtime,
            &mut provider,
            "answer the task",
            "retry-parent-goal-error",
            ProcessCancellation::default(),
            Duration::from_secs(10),
            Arc::new(|_| {}),
            Some((goal_store.clone(), parent_session_id.clone(), goal_context)),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("forced child retry Goal gate failure"),
            "{error}"
        );
        assert_eq!(provider.requests, 1);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), None);
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(
            turn.attempts()[0].outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::Failed)
        );
        assert!(turn.attempts()[0].retry_at_unix_ms().is_none());
        let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Active);
        assert_eq!(goal.unknown_requests, 1);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);
        drop(connection);
        drop(goal_store);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn child_retry_final_send_gate_preserves_not_started_and_actual_stop_source() {
        for timed_out in [false, true] {
            let label = if timed_out {
                "retry-final-deadline"
            } else {
                "retry-final-cancel"
            };
            let (directory, mut runtime) = test_runtime(label);
            let (goal_store, parent_session_id, _) = parent_goal_meter(&directory, label);
            goal_store
                .set(&parent_session_id, "finish the task", None)
                .unwrap();
            let goal_context = goal_store
                .request_context(&parent_session_id, None)
                .unwrap()
                .unwrap();
            let cancellation = ProcessCancellation::default();
            let stop_from_emit = cancellation.clone();
            let crossed_gate = Arc::new(AtomicBool::new(false));
            let crossed_gate_for_emit = Arc::clone(&crossed_gate);
            let emit = Arc::new(move |chunk: ProcessOutputChunk| {
                if chunk.bytes == b"research: model request #2\n" {
                    crossed_gate_for_emit.store(true, Ordering::Release);
                    if timed_out {
                        // This callback runs after dispatch preparation and the new attempt,
                        // and holds the worker until the real child monitor deadline passes.
                        thread::sleep(Duration::from_millis(1_100));
                    } else {
                        stop_from_emit.cancel();
                    }
                }
            });
            let retry_at_unix_ms = u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap()
                + 10;
            let mut provider = RetryBoundaryProvider {
                requests: 0,
                retry_at_unix_ms,
                cancel_in_preflight: None,
            };
            let result = run_child(
                &mut runtime,
                &mut provider,
                "answer the task",
                label,
                cancellation,
                Duration::from_secs(1),
                emit,
                Some((goal_store.clone(), parent_session_id.clone(), goal_context)),
            )
            .unwrap();
            assert!(
                crossed_gate.load(Ordering::Acquire),
                "the second attempt reached the final send gate"
            );
            assert_eq!(
                provider.requests, 1,
                "the second physical request was not sent"
            );
            assert_eq!(result.model_requests, 1);
            assert_eq!(
                result.outcome,
                if timed_out {
                    EffectOutcome::TimedOut
                } else {
                    EffectOutcome::Cancelled
                }
            );
            assert!(result.summary.contains(if timed_out {
                "deadline"
            } else {
                "cancellation"
            }));
            assert!(result.usage.is_empty());
            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
            assert_eq!(turn.attempts().len(), 2);
            let original = &turn.attempts()[0];
            assert_eq!(
                original.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Failed)
            );
            assert!(original.transport_ended());
            assert!(original.usage().is_empty());
            assert!(original.retry_at_unix_ms().is_some());
            let unsent = &turn.attempts()[1];
            assert!(unsent.dispatch_not_started().is_some());
            assert!(unsent.terminal_detail().is_none());
            assert_eq!(unsent.outcome(), None);
            assert!(!unsent.transport_ended());
            assert!(unsent.usage().is_empty());
            let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
            assert_eq!(goal.known_tokens, 0);
            assert_eq!(goal.unknown_requests, 1);
            assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);
            drop(goal_store);
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    struct CapacityRejectionProvider {
        requests: usize,
    }

    impl ProviderPort for CapacityRejectionProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            let (item_id, text, call, input, output) = match self.requests {
                1 => (
                    "capacity-prior-item",
                    "read",
                    ("capacity-prior-read", "one.txt"),
                    4,
                    2,
                ),
                2 => (
                    "capacity-rejected-item",
                    "x",
                    ("capacity-rejected-read", "never-read.txt"),
                    20,
                    30_000,
                ),
                _ => panic!("the capacity fixture sends exactly two requests"),
            };
            let assistant_item_id = AssistantItemId::new(item_id).unwrap();
            let mut events = completed_events(
                attempt_id.clone(),
                assistant_item_id.clone(),
                text,
                Some(call),
            );
            if self.requests == 2 {
                events.insert(
                    2,
                    ProviderEvent::AssistantContinuation {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id,
                        continuation: codepursuit_core::AssistantContinuation::new(
                            "r".repeat(codepursuit_core::MAX_RESPONSE_REPLAY_BYTES),
                        ),
                    },
                );
            }
            events.insert(
                events.len() - 2,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(input),
                        Some(output),
                        None,
                        None,
                        Some(input + output),
                    )
                    .unwrap(),
                },
            );
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for CapacityRejectionProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    const PREVIOUS_ATTEMPT_TEXT: &str = "Earlier inspection, not a final conclusion.";
    const FIRST_FINAL_MESSAGE: &str = "[P1] billing/refund.rs:7\nFirst finding.\n";
    const SECOND_FINAL_MESSAGE: &str = "  [P2] billing/tax.rs:14\nSecond finding.";

    #[derive(Clone, Copy)]
    enum FinalSummaryFixture {
        MultipleMessages,
        EmptyCarrier,
    }

    struct FinalSummaryProvider {
        requests: usize,
        final_response: FinalSummaryFixture,
    }

    impl ProviderPort for FinalSummaryProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            if self.requests == 1 {
                return Ok(completed_events(
                    attempt_id,
                    AssistantItemId::new("earlier-inspection").unwrap(),
                    PREVIOUS_ATTEMPT_TEXT,
                    Some(("summary-read", "one.txt")),
                ));
            }
            assert_eq!(self.requests, 2, "unexpected extra child Provider request");

            let first = AssistantItemId::new("final-message-one").unwrap();
            let mut events = vec![ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first.clone(),
            }];
            let mut accepted = vec![first.clone()];
            match self.final_response {
                FinalSummaryFixture::MultipleMessages => {
                    let second = AssistantItemId::new("final-message-two").unwrap();
                    events.extend([
                        ProviderEvent::AssistantItemStarted {
                            attempt_id: attempt_id.clone(),
                            assistant_item_id: second.clone(),
                        },
                        ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt_id.clone(),
                            assistant_item_id: first.clone(),
                            fragment: FIRST_FINAL_MESSAGE.to_owned(),
                        },
                        ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt_id.clone(),
                            assistant_item_id: second.clone(),
                            fragment: SECOND_FINAL_MESSAGE.to_owned(),
                        },
                        ProviderEvent::AssistantItemFinalized {
                            attempt_id: attempt_id.clone(),
                            assistant_item_id: second.clone(),
                        },
                    ]);
                    accepted.push(second);
                }
                FinalSummaryFixture::EmptyCarrier => {
                    events.push(ProviderEvent::AssistantContinuation {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: first.clone(),
                        continuation: codepursuit_core::AssistantContinuation::new(
                            "opaque provider continuation".to_owned(),
                        ),
                    });
                }
            }
            events.extend([
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: first,
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: accepted,
                    tool_call_ids: Vec::new(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::completed(),
                },
            ]);
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for FinalSummaryProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct SummaryFixtureCleanup(std::path::PathBuf);

    impl Drop for SummaryFixtureCleanup {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove child summary fixture");
        }
    }

    fn run_final_summary_fixture(
        coding: bool,
        final_response: FinalSummaryFixture,
    ) -> ChildOutcome {
        // Declared before the runtime so cleanup also follows runtime drop on assertion failure.
        let cleanup;
        let label = if coding {
            "summary-coding"
        } else {
            "summary-research"
        };
        let policy = if coding {
            BuiltinToolPolicy::CodingChild
        } else {
            BuiltinToolPolicy::Research
        };
        let (directory, mut runtime) =
            test_runtime_with_policy(label, policy, SessionApproval::AllowOnce);
        cleanup = SummaryFixtureCleanup(directory.clone());
        std::fs::write(directory.join("one.txt"), "evidence\n").unwrap();
        let mut provider = FinalSummaryProvider {
            requests: 0,
            final_response,
        };
        let result = if coding {
            run_coding_child(
                &mut runtime,
                &mut provider,
                "Read the file and report findings.".to_owned(),
                ProcessCancellation::default(),
                Arc::new(|_| {}),
                None,
                coding_bridge(),
            )
        } else {
            run_child(
                &mut runtime,
                &mut provider,
                "Read the file and report findings.".to_owned(),
                "summary-boundary",
                ProcessCancellation::default(),
                Duration::from_secs(10),
                Arc::new(|_| {}),
                None,
            )
        }
        .unwrap();
        assert_eq!(provider.requests, 2);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
        assert_eq!(turn.attempts().len(), 2);
        assert_ne!(turn.attempts()[0].id(), turn.attempts()[1].id());
        assert!(runtime.product_view().items.iter().any(|item| matches!(
            &item.content,
            ProductViewContent::Tool(tool)
                if tool.operation == crate::tools::WORKSPACE_READ_OPERATION
                    && matches!(
                        &tool.outcome,
                        Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
                            if effect.outcome == EffectOutcome::Applied
                    )
        )));
        drop(runtime);
        drop(cleanup);
        result
    }

    pub(crate) struct CodingScriptProvider {
        pub(crate) requests: u32,
        pub(crate) compaction_requests: Arc<AtomicU64>,
    }

    impl ProviderPort for CodingScriptProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let (attempt_id, context) = match request {
                ProviderRequest::Start {
                    attempt_id,
                    context,
                }
                | ProviderRequest::Continue {
                    attempt_id,
                    context,
                } => (attempt_id, context),
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            let is_compaction = context.fragments().iter().any(|fragment| {
                matches!(
                    fragment.content(),
                    codepursuit_core::ContextFragmentContent::Text(text)
                        if text.starts_with("Create a compact continuation summary")
                )
            });
            if is_compaction {
                self.compaction_requests.fetch_add(1, Ordering::Relaxed);
            }
            self.requests += 1;
            let assistant = AssistantItemId::new(format!("coding-assistant-{}", self.requests))
                .expect("test Assistant item ID is non-empty");
            let mut events = match self.requests {
                1 => completed_events(
                    attempt_id.clone(),
                    assistant,
                    "Reading the task file.",
                    Some(("coding-read", "note.txt")),
                ),
                2 if is_compaction => completed_events(
                    attempt_id.clone(),
                    assistant,
                    "Keep the task and facts.",
                    None,
                ),
                2 => panic!("the second child request should be compaction"),
                3 => completed_events(
                    attempt_id.clone(),
                    assistant,
                    "Finished after compaction.",
                    None,
                ),
                _ => panic!("the coding child exceeded its expected task requests"),
            };
            let usage_events = if is_compaction {
                vec![
                    ProviderEvent::UsageObserved {
                        attempt_id: attempt_id.clone(),
                        usage: ProviderUsage::new(
                            UsageSource::ProviderReported,
                            UsageFinality::Provisional,
                            Some(2),
                            Some(1),
                            None,
                            None,
                            Some(3),
                        )
                        .expect("test provisional coding usage is valid"),
                    },
                    ProviderEvent::UsageObserved {
                        attempt_id,
                        usage: ProviderUsage::new(
                            UsageSource::ProviderReported,
                            UsageFinality::Final,
                            Some(4),
                            Some(2),
                            Some(u64::from(self.requests)),
                            None,
                            Some(6),
                        )
                        .expect("test final coding usage is valid"),
                    },
                ]
            } else {
                vec![ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(4),
                        Some(2),
                        Some(u64::from(self.requests)),
                        None,
                        Some(6),
                    )
                    .expect("test coding usage is valid"),
                }]
            };
            events.splice(events.len() - 2..events.len() - 2, usage_events);
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for CodingScriptProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum RejectedCompactionUsage {
        Final,
        Provisional,
        Missing,
    }

    pub(crate) struct RejectedCompactionProvider {
        pub(crate) rejection: codepursuit_core::ContextCompactionRejection,
        pub(crate) usage: RejectedCompactionUsage,
        pub(crate) requests: Arc<AtomicU64>,
        pub(crate) invocation_requests: u32,
    }

    impl ProviderPort for RejectedCompactionProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            use codepursuit_core::ContextCompactionRejection;

            let (attempt_id, context) = match request {
                ProviderRequest::Start {
                    attempt_id,
                    context,
                }
                | ProviderRequest::Continue {
                    attempt_id,
                    context,
                } => (attempt_id, context),
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            let is_compaction = context.fragments().iter().any(|fragment| {
                matches!(
                    fragment.content(),
                    codepursuit_core::ContextFragmentContent::Text(text)
                        if text.starts_with("Create a compact continuation summary")
                )
            });
            self.requests.fetch_add(1, Ordering::Relaxed);
            self.invocation_requests += 1;
            if self.invocation_requests == 1 {
                assert!(!is_compaction);
                let mut events = completed_events(
                    attempt_id.clone(),
                    AssistantItemId::new("rejected-compaction-task").unwrap(),
                    "Reading the task file.",
                    Some(("rejected-compaction-read", "note.txt")),
                );
                events.insert(
                    events.len() - 2,
                    ProviderEvent::UsageObserved {
                        attempt_id,
                        usage: ProviderUsage::new(
                            UsageSource::ProviderReported,
                            UsageFinality::Final,
                            Some(4),
                            Some(2),
                            None,
                            None,
                            Some(6),
                        )
                        .unwrap(),
                    },
                );
                return Ok(events);
            }

            assert_eq!(self.invocation_requests, 2, "no automatic third send");
            assert!(is_compaction, "the second request must be compaction");
            let assistant = AssistantItemId::new("rejected-compaction-summary").unwrap();
            let tool = ToolCallId::new("rejected-compaction-tool").unwrap();
            let summary = match self.rejection {
                ContextCompactionRejection::EmptySummary => "  \n ".to_owned(),
                ContextCompactionRejection::SummaryTooLarge => "s".repeat(32_768),
                ContextCompactionRejection::CandidateContextBudgetExceeded => "s".repeat(4_096),
                _ => "Partial summary.".to_owned(),
            };
            let mut events = vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant.clone(),
                    fragment: summary,
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant.clone(),
                },
            ];
            let mut assistants = vec![assistant];
            if self.rejection == ContextCompactionRejection::SummaryTooLarge {
                let second = AssistantItemId::new("rejected-compaction-second-summary").unwrap();
                events.extend([
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: second.clone(),
                    },
                    ProviderEvent::AssistantTextDelta {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: second.clone(),
                        fragment: "s".repeat(32_768),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: second.clone(),
                    },
                ]);
                assistants.push(second);
            }
            if self.rejection == ContextCompactionRejection::ToolCallsProposed {
                events.extend([
                    ProviderEvent::ToolCallStarted {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool.clone(),
                        name: "process.run".to_owned(),
                    },
                    ProviderEvent::ToolCallFinalized {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool.clone(),
                        arguments: "{}".to_owned(),
                    },
                ]);
            }
            if self.rejection != ContextCompactionRejection::AbnormalTerminal {
                events.push(ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: assistants,
                    tool_call_ids: if self.rejection
                        == ContextCompactionRejection::ToolCallsProposed
                    {
                        vec![tool]
                    } else {
                        Vec::new()
                    },
                });
            }
            let observed = |finality, input, output, total| ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage: ProviderUsage::new(
                    UsageSource::ProviderReported,
                    finality,
                    Some(input),
                    Some(output),
                    None,
                    None,
                    Some(total),
                )
                .unwrap(),
            };
            match self.usage {
                RejectedCompactionUsage::Final => {
                    events.push(observed(UsageFinality::Final, 10, 1, 11));
                    events.push(observed(UsageFinality::Final, 321, 12, 333));
                    events.push(observed(UsageFinality::Provisional, 1, 1, 2));
                }
                RejectedCompactionUsage::Provisional => {
                    events.push(observed(UsageFinality::Provisional, 10, 1, 11));
                    events.push(observed(UsageFinality::Provisional, 321, 12, 333));
                }
                RejectedCompactionUsage::Missing => {}
            }
            events.extend([
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: if self.rejection == ContextCompactionRejection::AbnormalTerminal {
                        ProviderTerminal::incomplete("output limit reached").unwrap()
                    } else {
                        ProviderTerminal::completed()
                    },
                },
            ]);
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for RejectedCompactionProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn context_budget_consumer(
            &self,
            _limits: Option<codepursuit_core::ModelContextLimits>,
        ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError>
        {
            Ok(Some(rejected_compaction_budget(self.rejection)))
        }
    }

    pub(crate) struct FollowUpSuccessProvider {
        pub(crate) requests: Arc<AtomicU64>,
    }

    impl ProviderPort for FollowUpSuccessProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests.fetch_add(1, Ordering::Relaxed);
            let mut events = completed_events(
                attempt_id.clone(),
                AssistantItemId::new("rejected-compaction-follow-up").unwrap(),
                "Follow-up completed.",
                None,
            );
            events.insert(
                events.len() - 2,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(4),
                        Some(2),
                        None,
                        None,
                        Some(6),
                    )
                    .unwrap(),
                },
            );
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for FollowUpSuccessProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct InvalidToolArgumentsProvider {
        requests: usize,
    }

    impl ProviderPort for InvalidToolArgumentsProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            Ok(vec![
                ProviderEvent::DiagnosticObserved {
                    attempt_id: attempt_id.clone(),
                    diagnostic: ProviderDiagnostic::new(
                        "chat_completions.protocol_failure",
                        ProviderDiagnosticDisposition::RejectedUnsafe,
                    )
                    .expect("the static test Provider diagnostic is valid"),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::failed(
                        SafeProviderError::new(
                            ProviderFailureClass::UnsupportedCapability,
                            "unsupported_capability",
                            "Chat Completions Tool arguments are invalid JSON",
                        )
                        .expect("the static test Provider failure is valid"),
                    ),
                },
            ])
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for InvalidToolArgumentsProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct AutoReviewedCodingProvider {
        requests: u32,
    }

    impl ProviderPort for AutoReviewedCodingProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            let mut events = if self.requests == 1 {
                let assistant = AssistantItemId::new("coding-host-assistant").unwrap();
                let tool_call = ToolCallId::new("coding-host-call").unwrap();
                vec![
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: assistant.clone(),
                    },
                    ProviderEvent::AssistantTextDelta {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: assistant.clone(),
                        fragment: "Run the requested narrow local verification command.".to_owned(),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: assistant.clone(),
                    },
                    ProviderEvent::ToolCallStarted {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call.clone(),
                        name: crate::tools::PROCESS_RUN_OPERATION.to_owned(),
                    },
                    ProviderEvent::ToolCallFinalized {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call.clone(),
                        arguments: serde_json::json!({
                            "schema_version": 1,
                            "argv": ["/bin/true"],
                            "timeout_ms": 2000,
                            "filesystem_scope": "host",
                            "network_scope": "host"
                        })
                        .to_string(),
                    },
                    ProviderEvent::AssistantProposalAccepted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_ids: vec![assistant],
                        tool_call_ids: vec![tool_call],
                    },
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id: attempt_id.clone(),
                        terminal: ProviderTerminal::completed(),
                    },
                ]
            } else {
                assert_eq!(
                    self.requests, 2,
                    "the coding task should finish after approval"
                );
                completed_events(
                    attempt_id.clone(),
                    AssistantItemId::new("coding-after-review-assistant").unwrap(),
                    "The verification command completed.",
                    None,
                )
            };
            events.insert(
                events.len() - 2,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(4),
                        Some(2),
                        None,
                        None,
                        Some(6),
                    )
                    .expect("test task usage is valid"),
                },
            );
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for AutoReviewedCodingProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct AutoReviewProvider {
        calls: Arc<AtomicU64>,
    }

    impl ProviderPort for AutoReviewProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.calls.fetch_add(1, Ordering::Relaxed);
            let assistant = AssistantItemId::new("coding-review-assistant").unwrap();
            Ok(vec![
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant,
                    fragment: "ALLOW: the exact local verification command is narrow".to_owned(),
                },
                ProviderEvent::UsageObserved {
                    attempt_id: attempt_id.clone(),
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(4),
                        Some(2),
                        None,
                        None,
                        Some(6),
                    )
                    .expect("test reviewer usage is valid"),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::completed(),
                },
            ])
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for AutoReviewProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[derive(Debug)]
    pub(crate) struct ContinuationBudget(pub(crate) AtomicU64);

    impl codepursuit_core::ContextBudgetConsumer for ContinuationBudget {
        fn assess(
            &self,
            _context: &codepursuit_core::CompiledContext,
        ) -> Result<codepursuit_core::ContextBudgetAssessment, codepursuit_core::ContextBudgetError>
        {
            let dispatch = self.0.fetch_add(1, Ordering::Relaxed);
            let (estimated, ceiling) = if dispatch == 1 { (100, 1) } else { (1, 100) };
            Ok(codepursuit_core::ContextBudgetAssessment::new(
                estimated,
                Some(ceiling),
                None,
                codepursuit_core::ContextReserveSource::Unknown,
                None,
                0,
                false,
            ))
        }
    }

    #[derive(Debug)]
    struct RejectedCandidateBudget(AtomicU64);

    impl codepursuit_core::ContextBudgetConsumer for RejectedCandidateBudget {
        fn assess(
            &self,
            context: &codepursuit_core::CompiledContext,
        ) -> Result<codepursuit_core::ContextBudgetAssessment, codepursuit_core::ContextBudgetError>
        {
            let dispatch = self.0.fetch_add(1, Ordering::Relaxed);
            let has_summary = context
                .fragments()
                .iter()
                .any(|fragment| fragment.kind() == codepursuit_core::ContextFragmentKind::Summary);
            let (estimated, ceiling) = if has_summary {
                (u64::try_from(context.total_bytes()).unwrap(), 4_096)
            } else if dispatch == 1 {
                (100, 1)
            } else {
                (1, 100)
            };
            Ok(codepursuit_core::ContextBudgetAssessment::new(
                estimated,
                Some(ceiling),
                None,
                codepursuit_core::ContextReserveSource::Unknown,
                None,
                0,
                false,
            ))
        }
    }

    fn rejected_compaction_budget(
        rejection: codepursuit_core::ContextCompactionRejection,
    ) -> Arc<dyn codepursuit_core::ContextBudgetConsumer> {
        if rejection == codepursuit_core::ContextCompactionRejection::CandidateContextBudgetExceeded
        {
            Arc::new(RejectedCandidateBudget(AtomicU64::new(0)))
        } else {
            Arc::new(ContinuationBudget(AtomicU64::new(0)))
        }
    }

    #[derive(Debug)]
    struct AlwaysOverBudget;

    impl codepursuit_core::ContextBudgetConsumer for AlwaysOverBudget {
        fn assess(
            &self,
            _context: &codepursuit_core::CompiledContext,
        ) -> Result<codepursuit_core::ContextBudgetAssessment, codepursuit_core::ContextBudgetError>
        {
            Ok(codepursuit_core::ContextBudgetAssessment::new(
                100,
                Some(1),
                None,
                codepursuit_core::ContextReserveSource::Unknown,
                None,
                0,
                false,
            ))
        }
    }

    fn coding_bridge() -> CodingChildBridge {
        let (response_sender, responses) = mpsc::sync_channel(1);
        drop(response_sender);
        let parent = CodingChildLaunchBinding {
            parent_session_id: SessionId::new("parent-coding-session").unwrap(),
            parent_turn_id: TurnId::new("parent-coding-turn").unwrap(),
            parent_attempt_id: ModelAttemptId::new("parent-coding-attempt").unwrap(),
            parent_tool_call_id: ToolCallId::new("parent-coding-call").unwrap(),
            parent_intent_digest: codepursuit_core::IntentDigest::new("parent-coding-digest")
                .unwrap(),
            parent_effect_id: codepursuit_protocol::EffectId::new("parent-coding-effect").unwrap(),
        };
        CodingChildBridge {
            parent,
            responses,
            emit: Arc::new(|_| {}),
        }
    }

    fn parent_goal_meter(
        directory: &std::path::Path,
        label: &str,
    ) -> (SessionGoalStore, SessionId, GoalRequestContext) {
        let session_id = SessionId::new(format!("parent-meter-{label}")).unwrap();
        let database = directory.join(format!("parent-meter-{label}.db"));
        drop(SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap());
        let store = SessionGoalStore::open(database).unwrap();
        store
            .set(&session_id, "finish the coding task", Some(1_000))
            .unwrap();
        let context = store.request_context(&session_id, None).unwrap().unwrap();
        (store, session_id, context)
    }

    fn rejected_compaction_child_result(
        rejection: codepursuit_core::ContextCompactionRejection,
        compaction_usage: RejectedCompactionUsage,
    ) {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let (directory, mut runtime) = test_runtime("rejected-compaction-meter");
        let _cleanup = Cleanup(directory.clone());
        std::fs::write(directory.join("note.txt"), "task facts\n").unwrap();
        runtime
            .attach_context_budget_consumer(Some(rejected_compaction_budget(rejection)))
            .unwrap();
        let (goal_store, parent_session_id, goal_context) =
            parent_goal_meter(&directory, "rejected-compaction");
        let requests = Arc::new(AtomicU64::new(0));
        let mut provider = RejectedCompactionProvider {
            rejection,
            usage: compaction_usage,
            requests: Arc::clone(&requests),
            invocation_requests: 0,
        };
        let result = run_child(
            &mut runtime,
            &mut provider,
            "Read note.txt and report its contents.".to_owned(),
            "rejected-compaction-test",
            ProcessCancellation::default(),
            Duration::from_secs(30),
            Arc::new(|_| {}),
            Some((goal_store.clone(), parent_session_id.clone(), goal_context)),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Failed, "{}", result.summary);
        assert_eq!(result.model_requests, 2, "{}", result.summary);
        assert_eq!(requests.load(Ordering::Relaxed), 2, "{}", result.summary);
        assert_eq!(result.tool_calls, 1, "{}", result.summary);
        let failed_events = |records: &[codepursuit_core::ExecutionTransaction]| {
            records
                .iter()
                .flat_map(|transaction| transaction.events())
                .filter_map(|record| match record.event() {
                    codepursuit_core::ReducerEvent::FailedContextCompactionRecorded {
                        rejection,
                        usage,
                        ..
                    } => Some((*rejection, usage.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let saved_failed = failed_events(runtime.records());
        assert_eq!(
            saved_failed.len(),
            1,
            "{}; committed summaries: {}",
            result.summary,
            runtime
                .records()
                .iter()
                .flat_map(|transaction| transaction.events())
                .filter(|record| matches!(record.event(), ReducerEvent::ContextCompacted { .. }))
                .count()
        );
        assert!(
            result.summary.contains("session.compaction_failed"),
            "{}",
            result.summary
        );
        match rejection {
            codepursuit_core::ContextCompactionRejection::SummaryTooLarge => {
                assert!(
                    result.summary.contains("65538-byte fragment"),
                    "{}",
                    result.summary
                );
                assert!(
                    result.summary.contains("maximum is 65536"),
                    "{}",
                    result.summary
                );
            }
            codepursuit_core::ContextCompactionRejection::CandidateContextBudgetExceeded => {
                assert!(
                    result.summary.contains("local input threshold is 3687"),
                    "{}",
                    result.summary
                );
            }
            _ => {}
        }
        assert_eq!(saved_failed[0].0, rejection);
        assert_eq!(
            saved_failed[0].1.len(),
            match compaction_usage {
                RejectedCompactionUsage::Final => 3,
                RejectedCompactionUsage::Provisional => 2,
                RejectedCompactionUsage::Missing => 0,
            }
        );
        assert!(runtime.product_view().items.iter().any(|item| {
            matches!(
                &item.content,
                ProductViewContent::Tool(tool)
                    if tool.operation == crate::tools::WORKSPACE_READ_OPERATION
                        && matches!(
                            &tool.outcome,
                            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
                                if effect.outcome == EffectOutcome::Applied
                                    && effect.result.as_ref().is_some_and(|result| {
                                        result.content().as_str().contains("task facts")
                                    })
                        )
            )
        }));
        assert!(
            !runtime
                .product_view()
                .items
                .iter()
                .any(|item| { matches!(item.content, ProductViewContent::ContextSummary { .. }) })
        );
        let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        let (known_tokens, unknown_requests) = match compaction_usage {
            RejectedCompactionUsage::Final => (339, 0),
            RejectedCompactionUsage::Provisional | RejectedCompactionUsage::Missing => (6, 1),
        };
        assert_eq!(goal.known_tokens, known_tokens);
        assert_eq!(goal.unknown_requests, unknown_requests);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);

        let child_session_id = runtime.projection().session_id().clone();
        drop(runtime);
        drop(goal_store);
        let journal =
            SqliteRuntimeJournal::open_read_only(directory.join("runtime.db"), child_session_id)
                .unwrap();
        assert_eq!(failed_events(journal.records()), saved_failed);
        drop(journal);
        let goal_store =
            SessionGoalStore::open(directory.join("parent-meter-rejected-compaction.db")).unwrap();
        let reopened_goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        assert_eq!(reopened_goal.known_tokens, known_tokens);
        assert_eq!(reopened_goal.unknown_requests, unknown_requests);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        let totals: Vec<_> = result
            .usage
            .iter()
            .map(ProviderUsage::total_tokens)
            .collect();
        match compaction_usage {
            RejectedCompactionUsage::Final => {
                assert_eq!(totals, [Some(6), Some(333)]);
                assert_eq!(result.usage[1].finality(), UsageFinality::Final);
                assert_eq!(result.usage[1].input_tokens(), Some(321));
            }
            RejectedCompactionUsage::Provisional => {
                assert_eq!(totals, [Some(6), Some(333)]);
                assert_eq!(result.usage[1].finality(), UsageFinality::Provisional);
            }
            RejectedCompactionUsage::Missing => assert_eq!(totals, [Some(6)]),
        }
    }

    #[test]
    fn rejected_compaction_child_usage_abnormal_terminal() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::AbnormalTerminal,
            RejectedCompactionUsage::Final,
        );
    }

    #[test]
    fn rejected_compaction_child_usage_tool_calls() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::ToolCallsProposed,
            RejectedCompactionUsage::Final,
        );
    }

    #[test]
    fn rejected_compaction_child_usage_empty_summary() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::EmptySummary,
            RejectedCompactionUsage::Final,
        );
    }

    #[test]
    fn rejected_compaction_child_usage_oversized_joined_summary() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::SummaryTooLarge,
            RejectedCompactionUsage::Final,
        );
    }

    #[test]
    fn rejected_compaction_child_usage_candidate_token_budget() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::CandidateContextBudgetExceeded,
            RejectedCompactionUsage::Final,
        );
    }

    #[test]
    fn rejected_compaction_child_usage_last_provisional() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::EmptySummary,
            RejectedCompactionUsage::Provisional,
        );
    }

    #[test]
    fn rejected_compaction_child_usage_missing_stays_missing() {
        rejected_compaction_child_result(
            codepursuit_core::ContextCompactionRejection::EmptySummary,
            RejectedCompactionUsage::Missing,
        );
    }

    #[test]
    fn research_child_task_and_compaction_usage_matches_parent_goal_after_reopen() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let (directory, runtime) = test_runtime("research-compaction-meter");
        let _cleanup = Cleanup(directory.clone());
        let mut runtime = runtime;
        std::fs::write(directory.join("note.txt"), "task facts\n").unwrap();
        runtime
            .attach_context_budget_consumer(Some(Arc::new(ContinuationBudget(AtomicU64::new(0)))))
            .unwrap();
        let (goal_store, parent_session_id, goal_context) =
            parent_goal_meter(&directory, "research-compaction");
        let compactions = Arc::new(AtomicU64::new(0));
        let mut provider = CodingScriptProvider {
            requests: 0,
            compaction_requests: Arc::clone(&compactions),
        };
        let result = run_child(
            &mut runtime,
            &mut provider,
            "Read note.txt and report its contents.".to_owned(),
            "compaction-test",
            ProcessCancellation::default(),
            Duration::from_secs(30),
            Arc::new(|_| {}),
            Some((goal_store.clone(), parent_session_id.clone(), goal_context)),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Applied, "{}", result.summary);
        assert_eq!(provider.requests, 3);
        assert_eq!(result.model_requests, 3);
        assert_eq!(result.tool_calls, 1);
        assert_eq!(compactions.load(Ordering::Relaxed), 1);
        let summary_usage = |view: crate::ProductView| {
            view.items
                .into_iter()
                .filter_map(|item| match item.content {
                    ProductViewContent::ContextSummary { usage, .. } => Some(usage),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let saved_summaries = summary_usage(runtime.product_view());
        assert_eq!(saved_summaries.len(), 1);
        assert_eq!(saved_summaries[0].len(), 2);
        assert_eq!(
            saved_summaries[0][0].finality,
            crate::view::UsageFinalityView::Provisional
        );
        assert_eq!(saved_summaries[0][0].total_tokens, Some(3));
        assert_eq!(
            saved_summaries[0][1].finality,
            crate::view::UsageFinalityView::Final
        );
        assert_eq!(saved_summaries[0][1].total_tokens, Some(6));
        let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        assert_eq!(goal.known_tokens, 18);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);

        let child_session_id = runtime.projection().session_id().clone();
        drop(runtime);
        drop(goal_store);
        let journal =
            SqliteRuntimeJournal::open_read_only(directory.join("runtime.db"), child_session_id)
                .unwrap();
        assert_eq!(
            summary_usage(crate::ProductView::from_journal(&journal)),
            saved_summaries
        );
        drop(journal);
        let goal_store =
            SessionGoalStore::open(directory.join("parent-meter-research-compaction.db")).unwrap();
        let reopened_goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        assert_eq!(reopened_goal.known_tokens, 18);
        assert_eq!(reopened_goal.unknown_requests, 0);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);

        assert_eq!(
            result.usage.len(),
            3,
            "the child result includes one observation for each actual request"
        );
        assert_eq!(
            result
                .usage
                .iter()
                .map(ProviderUsage::cached_input_tokens)
                .collect::<Vec<_>>(),
            [Some(1), Some(2), Some(3)],
            "compaction must stay between the initial request and its follow-up"
        );
        assert!(result.usage.iter().all(|usage| {
            usage.source() == UsageSource::ProviderReported
                && usage.finality() == UsageFinality::Final
                && usage.input_tokens() == Some(4)
                && usage.output_tokens() == Some(2)
                && usage.total_tokens() == Some(6)
        }));
        assert_eq!(
            result
                .usage
                .iter()
                .filter_map(ProviderUsage::total_tokens)
                .sum::<u64>(),
            18
        );
    }

    #[test]
    fn coding_child_task_and_compaction_sends_share_the_captured_parent_goal_meter() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "coding-compaction-meter",
            BuiltinToolPolicy::CodingChild,
            SessionApproval::AllowOnce,
        );
        std::fs::write(directory.join("note.txt"), "task facts\n").unwrap();
        runtime
            .attach_context_budget_consumer(Some(Arc::new(ContinuationBudget(AtomicU64::new(0)))))
            .unwrap();
        let (goal_store, parent_session_id, goal_context) =
            parent_goal_meter(&directory, "coding-compaction");
        let compactions = Arc::new(AtomicU64::new(0));
        let mut provider = CodingScriptProvider {
            requests: 0,
            compaction_requests: Arc::clone(&compactions),
        };
        let result = run_coding_child(
            &mut runtime,
            &mut provider,
            "Read note.txt and report its contents.".to_owned(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            Some((goal_store.clone(), parent_session_id.clone(), goal_context)),
            coding_bridge(),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Applied, "{}", result.summary);
        assert_eq!(provider.requests, 3);
        assert_eq!(
            result.model_requests, 3,
            "the compaction send counts as a task request"
        );
        assert_eq!(
            result.usage.len(),
            3,
            "task and compaction usage are scoped to this invocation"
        );
        assert_eq!(
            result
                .usage
                .iter()
                .filter_map(ProviderUsage::total_tokens)
                .sum::<u64>(),
            18,
            "the result includes all three task-model sends, including the separately stored compaction"
        );
        assert_eq!(compactions.load(Ordering::Relaxed), 1);
        let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        assert_eq!(
            goal.known_tokens, 18,
            "all three actual sends use the parent binding"
        );
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);
        drop(runtime);
        drop(goal_store);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn coding_child_auto_reviewer_uses_parent_meter_without_using_task_budget() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "coding-review-meter",
            BuiltinToolPolicy::CodingChild,
            SessionApproval::Auto,
        );
        let (goal_store, parent_session_id, goal_context) =
            parent_goal_meter(&directory, "coding-review");
        let reviewer_calls = Arc::new(AtomicU64::new(0));
        runtime.attach_permission_reviewer(crate::permission::PermissionReviewerHandle::new(
            Box::new(AutoReviewProvider {
                calls: Arc::clone(&reviewer_calls),
            }),
        ));
        let mut provider = AutoReviewedCodingProvider { requests: 0 };
        let result = run_coding_child(
            &mut runtime,
            &mut provider,
            "Run the narrow local /bin/true verification command with host scope because the task explicitly requires it.".to_owned(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            Some((goal_store.clone(), parent_session_id.clone(), goal_context)),
            coding_bridge(),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Applied, "{}", result.summary);
        assert_eq!(provider.requests, 2);
        assert_eq!(
            result.model_requests, 2,
            "the reviewer is outside the 32 task-send counter"
        );
        assert_eq!(reviewer_calls.load(Ordering::Relaxed), 1);
        let goal = goal_store.get(&parent_session_id).unwrap().unwrap();
        assert_eq!(
            goal.known_tokens, 18,
            "two task sends plus one reviewer send are parent-metered"
        );
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(goal_store.pending_count_for(&parent_session_id).unwrap(), 0);
        drop(runtime);
        drop(goal_store);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn research_failure_summary_keeps_the_provider_message() {
        let (directory, mut runtime) = test_runtime("research-provider-terminal-summary");
        let mut provider = InvalidToolArgumentsProvider { requests: 0 };
        let result = run_child(
            &mut runtime,
            &mut provider,
            "Inspect the draft",
            "research-provider-terminal-summary",
            ProcessCancellation::default(),
            Duration::from_secs(10),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert_eq!(provider.requests, 1);
        assert!(
            result.summary.contains("invalid JSON"),
            "{}",
            result.summary
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn coding_child_failure_summary_reports_the_stored_failed_terminal_cause() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "coding-provider-terminal-summary",
            BuiltinToolPolicy::CodingChild,
            SessionApproval::AllowOnce,
        );
        let mut provider = InvalidToolArgumentsProvider { requests: 0 };
        let result = run_coding_child(
            &mut runtime,
            &mut provider,
            "Continue the coding task and report the result.".to_owned(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
            coding_bridge(),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert_eq!(provider.requests, 1);
        assert!(result.summary.contains("invalid JSON"));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn coding_child_exits_after_a_preaccept_budget_failure_without_a_turn() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "coding-preaccept-budget",
            BuiltinToolPolicy::CodingChild,
            SessionApproval::AllowOnce,
        );
        runtime
            .attach_context_budget_consumer(Some(Arc::new(AlwaysOverBudget)))
            .unwrap();
        let mut provider = CodingScriptProvider {
            requests: 0,
            compaction_requests: Arc::new(AtomicU64::new(0)),
        };
        let result = run_coding_child(
            &mut runtime,
            &mut provider,
            "Small task whose context cannot be admitted.".to_owned(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
            coding_bridge(),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert_eq!(provider.requests, 0);
        assert_eq!(result.model_requests, 0);
        assert!(result.summary.contains("Coding child failed"));
        assert!(runtime.projection().current_turn().is_none());
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn background_coding_first_send_requires_this_turns_durable_start_ack() {
        for action in ["confirm", "reject", "cancel"] {
            let (directory, mut runtime) = test_runtime_with_policy(
                &format!("background-start-{action}"),
                BuiltinToolPolicy::IsolatedCodingChild,
                SessionApproval::AllowOnce,
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            let cancellation = ProcessCancellation::default();
            let (wake_sender, wake_receiver) = mpsc::sync_channel(1);
            let control = Arc::new(crate::coding_tasks::CodingTaskControl::new(
                "coding-task-test".to_owned(),
                deadline,
                cancellation.clone(),
                Arc::new(move || {
                    let _ = wake_sender.try_send(());
                }),
            ));
            let controller = Arc::clone(&control);
            let action = action.to_owned();
            let action_for_thread = action.clone();
            let ack_thread = thread::spawn(move || {
                wake_receiver.recv_timeout(Duration::from_secs(3)).unwrap();
                let (stage, ack) = controller.take_stage().expect("actual TurnStarted stage");
                assert!(
                    matches!(stage, CodingTaskStage::TurnStarted { start_sequence } if start_sequence > 0)
                );
                assert!(!controller.first_send_allowed());
                match action_for_thread.as_str() {
                    "confirm" => ack.confirm(),
                    "reject" => ack.reject("parent journal commit failed"),
                    "cancel" => {
                        controller.stop();
                        drop(ack);
                    }
                    _ => unreachable!(),
                }
            });
            let sends = Arc::new(AtomicU64::new(0));
            let mut provider = FollowUpSuccessProvider {
                requests: Arc::clone(&sends),
            };
            let bridge = coding_bridge();
            let expected_turn =
                coding_child_turn_id(runtime.projection().session_id(), &bridge.parent);
            let result = run_background_coding_child(
                &mut runtime,
                &mut provider,
                UserInput {
                    text: "Complete this coding task.".to_owned(),
                    attachments: Vec::new(),
                },
                cancellation,
                Arc::new(|_| {}),
                None,
                bridge,
                BackgroundCodingExecution {
                    task_id: "coding-task-test".to_owned(),
                    deadline,
                    control,
                },
            );
            ack_thread.join().unwrap();
            let turn = runtime
                .projection()
                .current_turn()
                .expect("new child Turn was accepted");
            assert_eq!(turn.id(), &expected_turn);
            if action == "confirm" {
                assert_eq!(sends.load(Ordering::SeqCst), 1);
                assert_eq!(result.unwrap().outcome, EffectOutcome::Applied);
            } else {
                assert_eq!(sends.load(Ordering::SeqCst), 0);
                let attempt = turn
                    .attempts()
                    .first()
                    .expect("the actual local attempt was retained");
                assert!(attempt.dispatch_not_started().is_some());
            }
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn background_coding_guidance_preserves_pending_approval_and_rejects_wrong_turn() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "guidance-approval",
            BuiltinToolPolicy::IsolatedCodingChild,
            SessionApproval::RequireResponse,
        );
        std::fs::write(directory.join("note.txt"), "original material").unwrap();
        let bridge = coding_bridge();
        let child = runtime.projection().session_id().clone();
        let turn = coding_child_turn_id(&child, &bridge.parent);
        let command = coding_child_start_command_id(&child, &bridge.parent);
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                command,
                turn.clone(),
                "Read original material".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the actual child Turn must start");
        };
        let step = runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(completed_events(
                    attempt_id,
                    AssistantItemId::new("approval-answer").unwrap(),
                    "Read original material",
                    Some(("read", "note.txt")),
                )),
            )
            .unwrap();
        assert!(
            matches!(
                step,
                RuntimeStep::Blocked(codepursuit_core::RuntimeProgress::ApprovalPending { .. })
            ),
            "{step:?}"
        );
        let before = runtime.cursor();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (wake, started) = mpsc::sync_channel(1);
        let control = Arc::new(CodingTaskControl::new(
            "guidance-approval".to_owned(),
            deadline,
            ProcessCancellation::default(),
            Arc::new(move || {
                let _ = wake.try_send(());
            }),
        ));
        let confirmation = Arc::clone(&control);
        let ack = thread::spawn(move || {
            started.recv_timeout(Duration::from_secs(3)).unwrap();
            confirmation.take_stage().unwrap().1.confirm();
        });
        control
            .submit_stage(CodingTaskStage::TurnStarted {
                start_sequence: before.0,
            })
            .unwrap();
        ack.join().unwrap();
        let mut adapter = CodingChildAdapter::new(
            UserInput {
                text: "original task".to_owned(),
                attachments: Vec::new(),
            },
            bridge.parent,
            turn.clone(),
            bridge.emit,
        );
        adapter.background = Some(BackgroundCodingExecution {
            task_id: "guidance-approval".to_owned(),
            deadline,
            control: Arc::clone(&control),
        });
        for (target, expected) in [
            (TurnId::new("wrong-turn").unwrap(), "different"),
            (turn, "approval is pending"),
        ] {
            let guidance = CodingTaskGuidance {
                command_id: CommandId::new(format!("guide-{}", target.as_str())).unwrap(),
                turn_id: target,
                text: "Try another case".to_owned(),
            };
            assert_eq!(
                control.queue_guidance(guidance.clone()).unwrap(),
                CodingGuidanceDelivery::Queued
            );
            let routed = control.take_guidance().unwrap();
            assert!(matches!(
                adapter
                    .action(CodingChildInput::Guidance(routed), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
            let Some(CodingGuidanceDelivery::Rejected(reason)) =
                control.guidance_delivery(&guidance.command_id)
            else {
                panic!("the original rejection must be visible");
            };
            assert!(reason.contains(expected), "{reason}");
            assert_eq!(
                control.queue_guidance(guidance).unwrap(),
                CodingGuidanceDelivery::Rejected(reason)
            );
            assert!(control.take_guidance().is_none());
            assert_eq!(runtime.cursor(), before);
            assert!(runtime.pending_turn_guidance_command_id().is_none());
        }
        assert!(
            runtime
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .last()
                .unwrap()
                .tool_calls()[0]
                .approval()
                .unwrap()
                .decision()
                .is_none()
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct GuidedCodingProvider {
        requests: usize,
        control: Arc<CodingTaskControl>,
        guidance: CodingTaskGuidance,
        release: Receiver<()>,
    }

    impl ProviderPort for GuidedCodingProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            self.requests += 1;
            let attempt = request.attempt_id().clone();
            if self.requests == 1 {
                assert_eq!(
                    self.control.queue_guidance(self.guidance.clone()).unwrap(),
                    CodingGuidanceDelivery::Queued
                );
                self.release.recv_timeout(Duration::from_secs(3)).unwrap();
                return Ok(completed_events(
                    attempt,
                    AssistantItemId::new("first-answer").unwrap(),
                    "Read the original material.",
                    Some(("original-read", "note.txt")),
                ));
            }
            assert_eq!(self.requests, 2);
            let context = match request {
                ProviderRequest::Start { context, .. }
                | ProviderRequest::Continue { context, .. } => context,
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("guidance uses the canonical request")
                }
            };
            let count = context
                .fragments()
                .iter()
                .filter(|fragment| {
                    fragment.kind() == codepursuit_core::ContextFragmentKind::UserInput
                })
                .filter(|fragment| match fragment.content() {
                    codepursuit_core::ContextFragmentContent::Text(text)
                    | codepursuit_core::ContextFragmentContent::UserInput { text, .. } => {
                        text == &self.guidance.text
                    }
                    _ => false,
                })
                .count();
            assert_eq!(count, 1, "the original guidance is accepted once");
            Ok(completed_events(
                attempt,
                AssistantItemId::new("guided-answer").unwrap(),
                "Finished the guided task.",
                None,
            ))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for GuidedCodingProvider {
        type Cancellation = NoopCancellation;
        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    #[test]
    fn background_coding_guidance_is_queued_before_its_original_transaction_is_durable() {
        run_background_guidance_case(false);
    }

    #[test]
    fn background_coding_guidance_journal_failure_has_no_acceptance_or_successor_request() {
        run_background_guidance_case(true);
    }

    fn run_background_guidance_case(reject_acceptance: bool) {
        let (directory, mut runtime) = test_runtime_with_policy(
            "background-guidance",
            BuiltinToolPolicy::IsolatedCodingChild,
            SessionApproval::Full,
        );
        std::fs::write(directory.join("note.txt"), "original material").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancellation = ProcessCancellation::default();
        let (wake, started) = mpsc::sync_channel(1);
        let control = Arc::new(CodingTaskControl::new(
            "coding-task-test".to_owned(),
            deadline,
            cancellation.clone(),
            Arc::new(move || {
                let _ = wake.try_send(());
            }),
        ));
        let bridge = coding_bridge();
        let child = runtime.projection().session_id().clone();
        let turn = coding_child_turn_id(&child, &bridge.parent);
        let start = coding_child_start_command_id(&child, &bridge.parent);
        let guidance = CodingTaskGuidance {
            command_id: CommandId::new("coding-guidance-owner-test").unwrap(),
            turn_id: turn.clone(),
            text: "Also check the second refund case.".to_owned(),
        };
        let (release, receiver) = mpsc::sync_channel(1);
        let database = directory.join("runtime.db");
        let queued_command = guidance.command_id.clone();
        GUIDANCE_QUEUED_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Box::new(move |runtime| {
                assert_eq!(
                    runtime.pending_turn_guidance_command_id().as_ref(),
                    Some(&queued_command)
                );
                assert!(
                    runtime
                        .records()
                        .iter()
                        .all(|record| record.command_id() != &queued_command)
                );
                if reject_acceptance {
                    rusqlite::Connection::open(database)
                        .unwrap()
                        .execute_batch(
                            "CREATE TRIGGER reject_guidance BEFORE INSERT ON execution_events
                     WHEN json_extract(NEW.payload_json, '$.kind') = 'TurnInputAccepted'
                     BEGIN SELECT RAISE(ABORT, 'guidance acceptance fixture'); END;",
                        )
                        .unwrap();
                }
                release.send(()).unwrap();
            }))
        });
        let controller = Arc::clone(&control);
        let ack = thread::spawn(move || {
            started.recv_timeout(Duration::from_secs(3)).unwrap();
            let (stage, ack) = controller.take_stage().unwrap();
            let CodingTaskStage::TurnStarted { start_sequence } = stage else {
                panic!("original Turn start");
            };
            ack.confirm();
            start_sequence
        });
        let mut provider = GuidedCodingProvider {
            requests: 0,
            control: Arc::clone(&control),
            guidance: guidance.clone(),
            release: receiver,
        };
        let result = run_background_coding_child(
            &mut runtime,
            &mut provider,
            UserInput {
                text: "Read note.txt and complete the task.".to_owned(),
                attachments: Vec::new(),
            },
            cancellation,
            Arc::new(|_| {}),
            None,
            bridge,
            BackgroundCodingExecution {
                task_id: "coding-task-test".to_owned(),
                deadline,
                control: Arc::clone(&control),
            },
        );
        let start_sequence = ack.join().unwrap();
        let read = || {
            codepursuit_storage::read_coding_guidance(
                directory.join("runtime.db"),
                codepursuit_storage::CodingGuidanceReadRequest {
                    child_session_id: &child,
                    child_turn_id: &turn,
                    start_command_id: &start,
                    start_sequence: EventSequence(start_sequence),
                    guidance_command_id: &guidance.command_id,
                },
            )
            .unwrap()
        };
        if reject_acceptance {
            assert!(
                result.is_err(),
                "a failed guidance commit must preserve the Owner error"
            );
            assert_eq!(provider.requests, 1);
            assert_eq!(read().acceptance, None);
            assert!(
                runtime
                    .records()
                    .iter()
                    .all(|record| record.command_id() != &guidance.command_id)
            );
            drop(runtime);
            assert_eq!(read().acceptance, None);
            std::fs::remove_dir_all(directory).unwrap();
            return;
        }
        let result = result.unwrap();
        assert_eq!(result.outcome, EffectOutcome::Applied, "{}", result.summary);
        assert_eq!(result.model_requests, 2);
        assert_eq!(result.tool_calls, 1);
        assert_eq!(runtime.projection().current_turn().unwrap().attempts().iter().flat_map(|attempt| attempt.tool_calls()).filter(|call| matches!(call.committed_outcome(), Some(codepursuit_protocol::CanonicalToolOutcome::Effect(outcome)) if outcome.outcome == EffectOutcome::Applied)).count(), 1);
        let delivery = control.guidance_delivery(&guidance.command_id).unwrap();
        let CodingGuidanceDelivery::Accepted {
            sequence,
            attempt_id,
        } = delivery
        else {
            panic!("guidance must have durable evidence");
        };
        let original = read().acceptance.unwrap();
        assert_eq!(original.accepted_sequence, sequence);
        assert_eq!(original.attempt_id, attempt_id);
        drop(runtime);
        assert_eq!(read().acceptance.unwrap().attempt_id, attempt_id);
        assert_eq!(provider.requests, 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn background_coding_budget_guard_preserves_old_turn_and_never_compacts() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "background-budget-after-history",
            BuiltinToolPolicy::IsolatedCodingChild,
            SessionApproval::AllowOnce,
        );
        let old_turn = TurnId::new("old-background-child-turn").unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("old-background-child-start").unwrap(),
                old_turn.clone(),
                "Previous task".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("old turn must start")
        };
        runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(completed_events(
                    attempt_id,
                    AssistantItemId::new("old-background-answer").unwrap(),
                    "OLD_RESULT",
                    None,
                )),
            )
            .unwrap();
        runtime
            .attach_context_budget_consumer(Some(Arc::new(AlwaysOverBudget)))
            .unwrap();
        let records_before = runtime.records().len();
        let sends = Arc::new(AtomicU64::new(0));
        let mut provider = FollowUpSuccessProvider {
            requests: Arc::clone(&sends),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancellation = ProcessCancellation::default();
        let control = Arc::new(crate::coding_tasks::CodingTaskControl::new(
            "coding-task-budget".to_owned(),
            deadline,
            cancellation.clone(),
            Arc::new(|| {}),
        ));
        let result = run_background_coding_child(
            &mut runtime,
            &mut provider,
            UserInput {
                text: "New task".to_owned(),
                attachments: Vec::new(),
            },
            cancellation,
            Arc::new(|_| {}),
            None,
            coding_bridge(),
            BackgroundCodingExecution {
                task_id: "coding-task-budget".to_owned(),
                deadline,
                control: Arc::clone(&control),
            },
        )
        .unwrap();
        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert!(result.summary.contains("did not start"));
        assert!(result.summary.contains("100") && result.summary.contains('1'));
        assert!(!result.summary.contains("OLD_RESULT"));
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.records().len(), records_before);
        assert_eq!(runtime.projection().current_turn().unwrap().id(), &old_turn);
        assert!(control.take_stage().is_none());
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn coding_child_preaccept_failure_does_not_reuse_the_previous_turn_result() {
        let (directory, mut runtime) = test_runtime_with_policy(
            "coding-preaccept-after-history",
            BuiltinToolPolicy::CodingChild,
            SessionApproval::AllowOnce,
        );
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("coding-old-turn-start").unwrap(),
                TurnId::new("coding-old-completed-turn").unwrap(),
                "The earlier coding invocation completed successfully.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the historical coding Turn must dispatch")
        };
        let mut old_events = completed_events(
            attempt_id.clone(),
            AssistantItemId::new("coding-old-assistant").unwrap(),
            "OLD_CHILD_SUMMARY_SENTINEL",
            None,
        );
        old_events.insert(
            old_events.len() - 2,
            ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage: ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(7),
                    Some(3),
                    None,
                    None,
                    Some(10),
                )
                .unwrap(),
            },
        );
        runtime
            .complete_provider_step(attempt_id, Ok(old_events))
            .unwrap();
        assert_eq!(
            runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal()),
            Some(TurnTerminalState::Committed)
        );

        runtime
            .attach_context_budget_consumer(Some(Arc::new(AlwaysOverBudget)))
            .unwrap();
        let mut provider = CodingScriptProvider {
            requests: 0,
            compaction_requests: Arc::new(AtomicU64::new(0)),
        };
        let result = run_coding_child(
            &mut runtime,
            &mut provider,
            "This new input cannot fit in the available context.".to_owned(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
            coding_bridge(),
        )
        .unwrap();

        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert_eq!(provider.requests, 0);
        assert_eq!(result.model_requests, 0);
        assert_eq!(result.tool_calls, 0);
        assert!(result.usage.is_empty());
        assert!(!result.summary.contains("OLD_CHILD_SUMMARY_SENTINEL"));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn research_preaccept_failure_does_not_reuse_the_previous_turn_result() {
        let (directory, mut runtime) = test_runtime("research-preaccept-after-history");
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("research-old-turn-start").unwrap(),
                TurnId::new("research-old-completed-turn").unwrap(),
                "The earlier research invocation completed successfully.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the historical research Turn must dispatch")
        };
        let mut old_events = completed_events(
            attempt_id.clone(),
            AssistantItemId::new("research-old-assistant").unwrap(),
            "OLD_RESEARCH_SUMMARY_SENTINEL",
            None,
        );
        old_events.insert(
            old_events.len() - 2,
            ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage: ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(7),
                    Some(3),
                    None,
                    None,
                    Some(10),
                )
                .unwrap(),
            },
        );
        runtime
            .complete_provider_step(attempt_id, Ok(old_events))
            .unwrap();
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
        runtime
            .attach_context_budget_consumer(Some(Arc::new(AlwaysOverBudget)))
            .unwrap();
        let mut provider = CodingScriptProvider {
            requests: 0,
            compaction_requests: Arc::new(AtomicU64::new(0)),
        };
        let result = run_child(
            &mut runtime,
            &mut provider,
            "This new input cannot fit in the available context.".to_owned(),
            "research-preaccept-new-invocation",
            ProcessCancellation::default(),
            Duration::from_secs(10),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert_eq!(provider.requests, 0);
        assert_eq!(result.model_requests, 0);
        assert_eq!(result.tool_calls, 0);
        assert!(result.usage.is_empty());
        assert!(result.summary.contains("before its new Turn was accepted"));
        assert!(!result.summary.contains("OLD_RESEARCH_SUMMARY_SENTINEL"));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn child_capacity_rejection_summary_preserves_prior_effect_and_usage() {
        for coding in [false, true] {
            let cleanup;
            let kind = if coding { "Coding" } else { "Research" };
            let policy = if coding {
                BuiltinToolPolicy::CodingChild
            } else {
                BuiltinToolPolicy::Research
            };
            let (directory, mut runtime) = test_runtime_with_policy(
                if coding {
                    "capacity-coding"
                } else {
                    "capacity-research"
                },
                policy,
                SessionApproval::AllowOnce,
            );
            cleanup = SummaryFixtureCleanup(directory.clone());
            std::fs::write(directory.join("one.txt"), "earlier evidence\n").unwrap();
            let mut provider = CapacityRejectionProvider { requests: 0 };
            let result = if coding {
                run_coding_child(
                    &mut runtime,
                    &mut provider,
                    "Read the file and report findings.".to_owned(),
                    ProcessCancellation::default(),
                    Arc::new(|_| {}),
                    None,
                    coding_bridge(),
                )
            } else {
                run_child(
                    &mut runtime,
                    &mut provider,
                    "Read the file and report findings.".to_owned(),
                    "capacity-summary",
                    ProcessCancellation::default(),
                    Duration::from_secs(10),
                    Arc::new(|_| {}),
                    None,
                )
            }
            .unwrap();

            assert_eq!(result.outcome, EffectOutcome::Failed);
            assert_eq!(result.model_requests, 2);
            assert_eq!(provider.requests, 2);
            assert_eq!(result.tool_calls, 1);
            assert!(result.summary.contains(&format!("{kind} child failed")));
            assert!(result.summary.contains("Provider request completed"));
            assert!(result.summary.contains("response was not accepted locally"));
            assert!(result.summary.contains("262145 bytes"));
            assert!(result.summary.contains("limit 262144 bytes"));
            assert!(
                result
                    .summary
                    .contains("Tool proposals in the rejected response were not executed")
            );
            assert_eq!(
                result
                    .usage
                    .iter()
                    .map(ProviderUsage::total_tokens)
                    .collect::<Vec<_>>(),
                [Some(6), Some(30_020)]
            );
            assert!(result.usage.iter().all(|usage| {
                usage.source() == UsageSource::ProviderReported
                    && usage.finality() == UsageFinality::Final
            }));

            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
            assert_eq!(turn.attempts().len(), 2);
            let last = turn.attempts().last().unwrap();
            assert_eq!(
                last.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Completed)
            );
            assert_eq!(
                last.response_rejection(),
                Some(
                    codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
                        actual_bytes: codepursuit_core::MAX_RESPONSE_REPLAY_BYTES + 1,
                        limit_bytes: codepursuit_core::MAX_RESPONSE_REPLAY_BYTES,
                    }
                )
            );
            assert!(last.tool_calls().is_empty());
            assert!(last.assistant_items().is_empty());
            assert!(runtime.product_view().items.iter().any(|item| matches!(
                &item.content,
                ProductViewContent::Tool(tool)
                    if tool.tool_call_id.as_str() == "capacity-prior-read"
                        && matches!(
                            &tool.outcome,
                            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
                                if effect.outcome == EffectOutcome::Applied
                        )
            )));
            assert!(!runtime.records().iter().flat_map(|record| record.events()).any(
                |record| matches!(record.event(), ReducerEvent::ToolProposalRecorded { proposal, .. }
                    if proposal.tool_call_id().as_str() == "capacity-rejected-read")
            ));
            assert!(
                child_response_rejection_summary(
                    &runtime,
                    &TurnId::new("different-child-turn").unwrap(),
                    kind,
                )
                .is_none()
            );
            drop(runtime);
            drop(cleanup);
        }
    }

    #[test]
    fn child_final_summary_keeps_all_messages_in_accepted_order() {
        let results = [false, true].map(|coding| {
            (
                coding,
                run_final_summary_fixture(coding, FinalSummaryFixture::MultipleMessages),
            )
        });
        for (coding, result) in results {
            assert_eq!(result.outcome, EffectOutcome::Applied);
            assert_eq!(result.model_requests, 2);
            assert_eq!(result.tool_calls, 1);
            assert_eq!(
                result.summary,
                format!("{FIRST_FINAL_MESSAGE}\n\n{SECOND_FINAL_MESSAGE}"),
                "coding={coding}"
            );
        }
    }

    #[test]
    fn child_empty_final_summary_does_not_reuse_an_earlier_attempt() {
        let results = [false, true].map(|coding| {
            (
                coding,
                run_final_summary_fixture(coding, FinalSummaryFixture::EmptyCarrier),
            )
        });
        for (coding, result) in results {
            assert_eq!(result.outcome, EffectOutcome::Applied);
            assert_eq!(result.model_requests, 2);
            assert_eq!(result.tool_calls, 1);
            assert_eq!(result.summary, "", "coding={coding}");
        }
    }

    #[test]
    fn child_runs_a_bounded_read_only_multi_file_provider_loop() {
        let (directory, mut runtime) = test_runtime("script");
        std::fs::write(directory.join("one.txt"), "one\n").unwrap();
        std::fs::write(directory.join("two.txt"), "two\n").unwrap();
        let goal_store = runtime.goal_store_handle();
        let session_id = SessionId::new("research-parent-goal").unwrap();
        drop(
            SqliteRuntimeJournal::create_in_database(
                directory.join("runtime.db"),
                session_id.clone(),
            )
            .unwrap(),
        );
        goal_store
            .set(&session_id, "read both files", Some(100))
            .unwrap();
        let goal_context = goal_store
            .request_context(&session_id, None)
            .unwrap()
            .unwrap();
        let mut provider = ScriptProvider { requests: 0 };
        let activity = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let activity_sink = Arc::clone(&activity);
        let emit = Arc::new(move |chunk: ProcessOutputChunk| {
            activity_sink
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&chunk.bytes).into_owned());
        });

        let result = run_child(
            &mut runtime,
            &mut provider,
            "Read both files and report what they contain.".to_owned(),
            "read-test",
            ProcessCancellation::default(),
            Duration::from_secs(10),
            emit,
            Some((goal_store.clone(), session_id.clone(), goal_context)),
        )
        .unwrap();

        assert_eq!(provider.requests, 3);
        assert_eq!(result.outcome, EffectOutcome::Applied);
        assert_eq!(result.summary, "All files read.");
        assert_eq!(result.model_requests, 3);
        assert_eq!(result.tool_calls, 2);
        let goal = goal_store.get(&session_id).unwrap().unwrap();
        assert_eq!(goal.known_tokens, 18);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(goal_store.pending_count_for(&session_id).unwrap(), 0);
        let activity = activity.lock().unwrap().join("");
        assert!(activity.contains("one.txt"), "activity: {activity}");
        assert!(activity.contains("two.txt"), "activity: {activity}");
        assert!(
            activity.contains("model request #3"),
            "activity: {activity}"
        );

        drop(runtime);
        drop(goal_store);
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct BlockingProvider {
        entered: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
    }

    #[derive(Clone)]
    struct BlockingCancellation(Arc<AtomicBool>);

    impl crate::owner::DispatchCancellation for BlockingCancellation {
        fn cancel(&self) {
            self.0.store(true, Ordering::Release);
        }
    }

    impl ProviderPort for BlockingProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.entered.store(true, Ordering::Release);
            while !self.cancelled.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(vec![
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::provider_confirmed_cancelled(),
                },
            ])
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            self.cancelled.store(true, Ordering::Release);
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for BlockingProvider {
        type Cancellation = BlockingCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            BlockingCancellation(Arc::clone(&self.cancelled))
        }
    }

    #[test]
    fn parent_cancellation_interrupts_a_blocking_provider() {
        let entered = Arc::new(AtomicBool::new(false));
        let provider_cancelled = Arc::new(AtomicBool::new(false));
        let parent_cancellation = ProcessCancellation::default();
        let cancellation_for_child = parent_cancellation.clone();
        let activity = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let activity_sink = Arc::clone(&activity);
        let emit = Arc::new(move |chunk: ProcessOutputChunk| {
            activity_sink
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&chunk.bytes).into_owned());
        });

        let entered_for_worker = Arc::clone(&entered);
        let cancelled_for_worker = Arc::clone(&provider_cancelled);
        let worker = thread::spawn(move || {
            let (directory, mut runtime) = test_runtime("cancel");
            let mut provider = BlockingProvider {
                entered: entered_for_worker,
                cancelled: cancelled_for_worker,
            };
            let result = run_child(
                &mut runtime,
                &mut provider,
                "Wait for the blocking provider.".to_owned(),
                "blocking-test",
                cancellation_for_child,
                Duration::from_secs(10),
                emit,
                None,
            );
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
            result
        });
        while !entered.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
        parent_cancellation.cancel();
        let result = worker.join().unwrap().unwrap();
        assert!(provider_cancelled.load(Ordering::Acquire));
        assert_eq!(result.outcome, EffectOutcome::Cancelled);
        assert!(result.summary.contains("cancellation"));
        assert_eq!(result.model_requests, 1);
        assert!(
            activity
                .lock()
                .unwrap()
                .iter()
                .any(|item| { item.contains("cancellation requested") })
        );
    }
}
