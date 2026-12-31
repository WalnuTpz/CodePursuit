use crate::changes::ChangeScope;
use crate::coding_child::{
    CODING_OPERATION, CodingChildLaunchBinding, CodingChildPrompt, CodingChildPromptUpdate,
    CodingChildResponse,
};
use crate::input::InteractiveInputSnapshot;
use crate::interface::{InterfaceCauseClass, InterfaceProblem, RuntimeCommand};
use crate::permission::ReviewDecision;
use crate::product_tools::ProductEffectExecutor;
use crate::research::{
    DirectReviewOutcome, RESEARCH_OPERATION, RESEARCH_STOP_OPERATION, ResearchRegistry,
};
use crate::response_language::ResponseLanguage;
use crate::review::{
    ParsedReviewCommand, PreparedReview, ReviewScope, ReviewSelection, list_review_changes,
};
use crate::rewind::{RewindError, RewindOutcome, RewindPlan};
use crate::session::{
    AutoReviewPreparation, AutoReviewRequest, InteractiveInputOutcome, OriginalReviewFindings,
    ProviderCompletionError, SessionApproval, SessionForkError, SessionRuntime,
    SessionRuntimeError,
};
use crate::tools::{
    PROCESS_TASK_OUTPUT_OPERATION, PROCESS_TASK_STATUS_OPERATION, PROCESS_TASK_STOP_OPERATION,
    SKILL_READ_OPERATION, background_process_stop_task_id, skill_read_arguments,
};
use crate::usage::provider_usage_tokens;
use codepursuit_core::{
    EffectDispatch, EffectExecutor, InputConsumption, IntentDigest, JournalCommit,
    PendingTurnGuidance, ProviderEvent, ProviderPort, ProviderRetryAdvice, RuntimeDriverError,
    RuntimePortError, RuntimePortErrorKind, RuntimeProgress, RuntimeStep, ToolHandlerReturn,
    UserInput,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessOutputChunk, ProcessOutputStream,
};
use codepursuit_protocol::{
    ApprovalId, CheckpointId, CommandId, EffectId, EffectOutcome, EventSequence,
    LocalShellOutcomeCommittedPayload, LocalShellScope, LocalShellStartedPayload, ModelAttemptId,
    ProviderLiveSignal, ReviewOutcomeCommittedPayload, ReviewStartedPayload, Revision, SessionId,
    ToolCallId, ToolResult, ToolResultContent, ToolResultInjectionBoundary, ToolResultSensitivity,
    TurnId,
};
use codepursuit_providers::ProviderToolDefinition;
use codepursuit_providers::{HttpProviderPort, ProviderTransportCancellation};
use codepursuit_storage::{
    BackgroundProcessTaskState, BackgroundResearchTaskState, Checkpoint, GoalDispatchStart,
    GoalRequestScope, GoalRequestTicket, GoalStorageError, SessionCollaborationMode,
    SessionForkRequest, SessionGoalStore, SqliteJournalError,
};
use serde_json::json;
use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IDLE_BACKGROUND_RECONCILE_INTERVAL: Duration = Duration::from_millis(100);
const PROVIDER_RETRY_DEFAULT_DELAY: Duration = Duration::from_secs(2);
const PROVIDER_RETRY_WAIT_LIMIT: Duration = Duration::from_secs(30);

#[cfg(test)]
#[path = "owner_continuous_edit_tests.rs"]
mod continuous_edit_tests;

pub trait DispatchCancellation: Send {
    fn cancel(&self);
}

struct TrackedDispatchCancellation<C> {
    inner: C,
    cancelled: AtomicBool,
}

impl<C: DispatchCancellation> DispatchCancellation for TrackedDispatchCancellation<C> {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.inner.cancel();
    }
}

pub trait CancellableProviderPort: ProviderPort + Send {
    type Cancellation: DispatchCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation;

    /// Check whether a follow-up request can be sent at or after the monotonic deadline.
    fn check_successor_request_ready(
        &mut self,
        _not_before: Instant,
    ) -> Result<Option<String>, RuntimePortError> {
        Ok(Some(
            "This Provider does not support follow-up request preflight".to_owned(),
        ))
    }

    /// A child monitor has an interruption to deliver to the owner.
    #[doc(hidden)]
    fn request_interruption_pending(&self) -> bool {
        false
    }

    fn list_models(
        &mut self,
    ) -> Result<Vec<codepursuit_providers::AvailableModel>, RuntimePortError> {
        Err(RuntimePortError::new(
            "Model discovery is not available for this Provider",
        ))
    }

    fn select_model(
        &mut self,
        _model: codepursuit_core::ProviderModelIdentity,
        _effort: Option<codepursuit_providers::NativeReasoningEffort>,
        _anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
        _gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
    ) -> Result<(), RuntimePortError> {
        Err(RuntimePortError::new(
            "This Provider does not support interactive model selection",
        ))
    }

    fn set_service_tier(
        &mut self,
        service_tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        if service_tier.is_some() {
            return Err(RuntimePortError::new(
                "This Provider does not support service tier selection",
            ));
        }
        Ok(())
    }

    fn set_anthropic_speed(
        &mut self,
        anthropic_speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        if anthropic_speed.is_some() {
            return Err(RuntimePortError::new(
                "This Provider does not support Anthropic speed selection",
            ));
        }
        Ok(())
    }

    fn context_budget_consumer(
        &self,
        _limits: Option<codepursuit_core::ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        Ok(None)
    }

    fn set_tool_directory(
        &mut self,
        _tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        Err(RuntimePortError::new(
            "Provider port does not support changing its Tool directory",
        ))
    }

    fn send_with_live(
        &mut self,
        request: codepursuit_core::ProviderRequest,
        _emit: &mut dyn FnMut(ProviderLiveSignal),
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.send(request)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunExit {
    Success,
    ActionRequired,
    Failed,
    Interrupted,
}

impl DispatchCancellation for ProviderTransportCancellation {
    fn cancel(&self) {
        ProviderTransportCancellation::cancel(self);
    }
}

impl CancellableProviderPort for HttpProviderPort {
    type Cancellation = ProviderTransportCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        HttpProviderPort::prepare_dispatch(self)
    }

    fn check_successor_request_ready(
        &mut self,
        _not_before: Instant,
    ) -> Result<Option<String>, RuntimePortError> {
        Ok(HttpProviderPort::check_successor_request_ready(self)
            .err()
            .map(|error| error.to_string()))
    }

    fn list_models(
        &mut self,
    ) -> Result<Vec<codepursuit_providers::AvailableModel>, RuntimePortError> {
        HttpProviderPort::list_models(self)
    }

    fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<codepursuit_providers::NativeReasoningEffort>,
        anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
        gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
    ) -> Result<(), RuntimePortError> {
        HttpProviderPort::select_model(self, model, effort, anthropic_thinking, gemini_thinking)
    }

    fn set_service_tier(
        &mut self,
        service_tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        HttpProviderPort::set_service_tier(self, service_tier)
    }

    fn set_anthropic_speed(
        &mut self,
        anthropic_speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        HttpProviderPort::set_anthropic_speed(self, anthropic_speed)
    }

    fn context_budget_consumer(
        &self,
        limits: Option<codepursuit_core::ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        HttpProviderPort::context_budget_consumer(self, limits).map(Some)
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        HttpProviderPort::set_tool_directory(self, tools)
    }

    fn send_with_live(
        &mut self,
        request: codepursuit_core::ProviderRequest,
        emit: &mut dyn FnMut(ProviderLiveSignal),
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        HttpProviderPort::send_with_live(self, request, emit)
    }
}

impl DispatchCancellation for ProcessCancellation {
    fn cancel(&self) {
        ProcessCancellation::cancel(self);
    }
}

struct BatchEffectCancellation(Vec<ProcessCancellation>);

impl DispatchCancellation for BatchEffectCancellation {
    fn cancel(&self) {
        for cancellation in &self.0 {
            cancellation.cancel();
        }
    }
}

pub(crate) enum OwnerControl {
    Continue,
    Exit,
}

pub(crate) enum SessionDestination {
    New,
    Existing(SessionId),
    ForkCurrent,
    ForkBeforeRequest(SessionForkRequest),
}

pub(crate) enum SessionForkSource {
    Current(SessionId),
    BeforeRequest(SessionId),
}

impl SessionForkSource {
    pub(crate) fn session_id(&self) -> &SessionId {
        match self {
            Self::Current(id) | Self::BeforeRequest(id) => id,
        }
    }
}

pub(crate) enum ForkCommand {
    Current,
    Requests,
    BeforeRequest(usize),
}

pub(crate) enum SessionNameCommand {
    Show,
    Set(Option<String>),
}

pub(crate) fn parse_session_name_command(input: &str) -> Option<SessionNameCommand> {
    let arguments = input.strip_prefix("/rename")?;
    let Some(separator) = arguments.chars().next() else {
        return Some(SessionNameCommand::Show);
    };
    if !separator.is_whitespace() {
        return None;
    }
    let name = &arguments[separator.len_utf8()..];
    let has_controls = name
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'));
    Some(if !has_controls && name.trim().is_empty() {
        SessionNameCommand::Show
    } else if !has_controls && name.trim() == "--clear" {
        SessionNameCommand::Set(None)
    } else {
        SessionNameCommand::Set(Some(name.to_owned()))
    })
}

pub(crate) fn parse_fork_command(input: &str) -> Result<ForkCommand, &'static str> {
    let arguments = input.split_whitespace().collect::<Vec<_>>();
    match arguments.as_slice() {
        ["/fork"] => Ok(ForkCommand::Current),
        ["/fork", "--from"] => Ok(ForkCommand::Requests),
        ["/fork", "--from", number] => number
            .parse::<usize>()
            .ok()
            .filter(|number| *number > 0)
            .map(ForkCommand::BeforeRequest)
            .ok_or("Usage: /fork [--from [N]]; N is a request number starting at 1"),
        _ => Err("Usage: /fork [--from [N]]"),
    }
}

pub(crate) fn fork_request_preview(request: &SessionForkRequest) -> String {
    let text = request
        .input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut preview = text.chars().take(72).collect::<String>();
    if text.chars().count() > 72 {
        preview.push('…');
    }
    if preview.is_empty() {
        preview.push_str("(attachments only)");
    }
    format!(
        "{} attachment(s) · {}",
        request.attachment_count,
        crate::terminal_text::terminal_text(&preview)
    )
}

pub(crate) fn select_fork_request(
    requests: &[SessionForkRequest],
    number: usize,
    runtime: &SessionRuntime,
) -> Result<SessionForkRequest, &'static str> {
    let request = requests
        .get(number - 1)
        .ok_or("No request with that number. Use /fork --from to list this Session's requests.")?;
    if &request.session_id != runtime.projection().session_id()
        || request.revision != runtime.projection().revision()
    {
        return Err("The request list changed. Use /fork --from again before selecting a request.");
    }
    Ok(request.clone())
}

pub(crate) enum OwnerAction<M> {
    CodingChildResponse {
        response: Box<CodingChildResponse>,
    },
    Command {
        command: RuntimeCommand,
        cursor: EventSequence,
        metadata: M,
    },
    InteractiveCommand {
        command: RuntimeCommand,
        source: Option<InputConsumption>,
        cursor: EventSequence,
        metadata: M,
    },
    QueuedStart {
        command: RuntimeCommand,
        queue_id: String,
        cursor: EventSequence,
        metadata: M,
    },
    CapturedStart {
        command_id: CommandId,
        turn_id: TurnId,
        input: UserInput,
        cursor: EventSequence,
        metadata: M,
    },
    Compact {
        command_id: codepursuit_protocol::CommandId,
        focus: Option<String>,
        cursor: EventSequence,
        metadata: M,
    },
    AllowTurnEdits {
        command_id: codepursuit_protocol::CommandId,
        cursor: EventSequence,
        metadata: M,
    },
    AllowRepeatedMcpCall {
        command_id: CommandId,
        session_id: SessionId,
        approval_id: ApprovalId,
        intent_digest: IntentDigest,
        cursor: EventSequence,
        metadata: M,
    },
    ListPermissionRules,
    RevokePermissionRule {
        id: Option<String>,
    },
    RenameSession {
        command: SessionNameCommand,
    },
    SwitchSession {
        destination: SessionDestination,
    },
    ApplyConfiguration,
    SelectProject,
    SetPermissionMode {
        mode: SessionApproval,
    },
    SetCollaborationMode {
        mode: SessionCollaborationMode,
    },
    McpReload {
        config_path: PathBuf,
    },
    SelectModel {
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<codepursuit_providers::NativeReasoningEffort>,
        anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
        gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
        limits: Option<codepursuit_core::ModelContextLimits>,
        limits_observed: bool,
    },
    SelectLanguage {
        language: ResponseLanguage,
    },
    Checkpoint {
        checkpoint_id: CheckpointId,
    },
    RewindPreview {
        checkpoint_id: Option<CheckpointId>,
    },
    RewindApply {
        checkpoint_id: Option<CheckpointId>,
    },
    DirectReview {
        request: DirectReviewRequest,
        metadata: M,
    },
    LocalShell {
        command: String,
        source: Option<InputConsumption>,
    },
    ListModels,
    CancelModelDiscovery,
    Ignore,
    Exit,
    ExitWithoutSaving,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectReviewRequest {
    pub(crate) command_id: CommandId,
    pub(crate) turn_id: TurnId,
    pub(crate) selection: ReviewSelection,
}

enum OwnerCommand {
    Runtime(RuntimeCommand),
    Interactive {
        command: RuntimeCommand,
        source: Option<InputConsumption>,
    },
    QueuedStart {
        command: RuntimeCommand,
        queue_id: String,
    },
    CapturedStart {
        command_id: CommandId,
        turn_id: TurnId,
        input: UserInput,
    },
    Compact {
        command_id: codepursuit_protocol::CommandId,
        focus: Option<String>,
    },
    AllowTurnEdits {
        command_id: codepursuit_protocol::CommandId,
    },
    AllowRepeatedMcpCall {
        command_id: CommandId,
        session_id: SessionId,
        approval_id: ApprovalId,
        intent_digest: IntentDigest,
    },
}

pub(crate) trait OwnerAdapter {
    type Input: Send + 'static;
    type Metadata;

    fn initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl>;

    fn startup_complete(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn background_tasks_changed(&mut self) {}

    fn supports_coding_child_interactions(&self) -> bool {
        false
    }

    fn coding_child_prompt_changed(
        &mut self,
        _runtime: &SessionRuntime,
        _update: CodingChildPromptUpdate,
    ) -> io::Result<()> {
        Ok(())
    }

    fn background_coding_prompt_changed(
        &mut self,
        runtime: &SessionRuntime,
        _task_id: &str,
        update: CodingChildPromptUpdate,
    ) -> io::Result<()> {
        self.coding_child_prompt_changed(runtime, update)
    }

    fn background_coding_response_task(&self, _response: &CodingChildResponse) -> Option<String> {
        None
    }

    fn session_changed(
        &mut self,
        runtime: &SessionRuntime,
        _fork_source: Option<&SessionForkSource>,
    ) -> io::Result<OwnerControl> {
        self.initial_state(runtime)
    }

    fn select_project(
        &mut self,
        _runtime: &SessionRuntime,
    ) -> io::Result<OwnerAction<Self::Metadata>> {
        Ok(OwnerAction::Ignore)
    }

    fn prepare_configuration_change(
        &mut self,
        _runtime: &SessionRuntime,
    ) -> io::Result<OwnerControl> {
        Ok(OwnerControl::Continue)
    }

    fn model_changed(
        &mut self,
        runtime: &SessionRuntime,
        _effort_cleared: bool,
        _thinking_cleared: bool,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn language_changed(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn permission_mode_changed(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn collaboration_mode_changed(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn checkpoint_created(
        &mut self,
        runtime: &SessionRuntime,
        _checkpoint: &Checkpoint,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn rewind_previewed(
        &mut self,
        runtime: &SessionRuntime,
        _plan: &RewindPlan,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn rewind_applied(
        &mut self,
        runtime: &SessionRuntime,
        _plan: &RewindPlan,
        _outcome: &RewindOutcome,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn review_preflight_started(
        &mut self,
        _runtime: &SessionRuntime,
        _request: &DirectReviewRequest,
    ) -> io::Result<()> {
        Ok(())
    }

    fn review_preflight_cancelled(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        Ok(())
    }

    fn review_branch_status(
        &mut self,
        _runtime: &SessionRuntime,
        _status: &crate::review::BranchReviewStatus,
    ) -> io::Result<()> {
        Ok(())
    }

    fn review_finished_without_child(
        &mut self,
        _runtime: &SessionRuntime,
    ) -> io::Result<OwnerControl> {
        Ok(OwnerControl::Continue)
    }

    fn review_empty(
        &mut self,
        _runtime: &SessionRuntime,
        _prepared: &PreparedReview,
    ) -> io::Result<()> {
        Ok(())
    }

    fn review_started(
        &mut self,
        _runtime: &SessionRuntime,
        _review: &ReviewStartedPayload,
    ) -> io::Result<()> {
        Ok(())
    }

    fn review_output(&mut self, _output: ProcessOutputChunk) -> io::Result<()> {
        Ok(())
    }

    fn review_completed(
        &mut self,
        _runtime: &SessionRuntime,
        _review: &ReviewOutcomeCommittedPayload,
    ) -> io::Result<()> {
        Ok(())
    }

    fn models_loaded(
        &mut self,
        _runtime: &SessionRuntime,
        _models: Vec<codepursuit_providers::AvailableModel>,
    ) -> io::Result<OwnerControl> {
        Ok(OwnerControl::Continue)
    }

    fn models_loading(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn models_finished(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn models_aborted(&mut self, _runtime: &SessionRuntime, _cancelled: bool) -> io::Result<()> {
        Ok(())
    }

    fn input_closed(&mut self, runtime: &SessionRuntime) -> io::Result<()>;

    fn recovered_initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.restore_input_draft(runtime)?;
        self.state_changed(runtime, runtime.cursor())
    }

    fn restore_input_draft(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        Ok(())
    }

    fn save_input_draft(
        &mut self,
        _runtime: &mut SessionRuntime,
    ) -> Result<(), SessionRuntimeError> {
        Ok(())
    }

    /// The composer, recovery edit and optional unsubmitted candidate are saved
    /// together with the Session's unaccepted inputs.
    fn input_snapshot(&self) -> Option<InteractiveInputSnapshot> {
        None
    }

    /// Refresh saved edit versions and release the UI's unsubmitted candidate
    /// only after its snapshot commits.
    fn input_snapshot_saved(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        Ok(())
    }

    fn input_compaction_dispatch(&mut self, _command_id: &CommandId, _sent: Option<bool>) {}

    fn interactive_input_settled(
        &mut self,
        _runtime: &SessionRuntime,
        _outcome: &InteractiveInputOutcome,
    ) -> io::Result<()> {
        Ok(())
    }

    fn can_retry_input_draft_save(&self) -> bool {
        false
    }

    fn input_draft_save_enabled(&self) -> bool {
        true
    }

    fn skip_input_draft_save(&mut self) {}

    fn resume_after_input_draft_save_failure(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn action(
        &mut self,
        input: Self::Input,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<Self::Metadata>>;

    fn accepted(&mut self, metadata: &Self::Metadata) -> io::Result<()>;

    fn turn_guidance_unapplied(
        &mut self,
        _runtime: &mut SessionRuntime,
        _guidance: &PendingTurnGuidance,
    ) -> io::Result<()> {
        Ok(())
    }

    fn queued_follow_up(
        &mut self,
        _runtime: &SessionRuntime,
    ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
        Ok(None)
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        cursor: EventSequence,
    ) -> io::Result<OwnerControl>;

    fn mcp_reload_loading(&mut self, _server: Option<&str>) -> io::Result<()> {
        Ok(())
    }

    fn mcp_reloaded(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn permission_rules_changed(
        &mut self,
        runtime: &SessionRuntime,
        _notice: Option<&str>,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn session_name_notice(
        &mut self,
        runtime: &SessionRuntime,
        _notice: &str,
    ) -> io::Result<OwnerControl> {
        self.state_changed(runtime, runtime.cursor())
    }

    fn provider_commentary<'a>(
        &mut self,
        _attempt_id: &ModelAttemptId,
        _items: impl Iterator<Item = &'a codepursuit_protocol::AssistantItemId>,
    ) {
    }

    fn wants_live_signals(&self) -> bool {
        false
    }

    fn live_signal(
        &mut self,
        _signal: ProviderLiveSignal,
        _stats: LiveSignalStats,
    ) -> io::Result<()> {
        Ok(())
    }

    fn live_finished(&mut self, _stats: LiveSignalStats) -> io::Result<()> {
        Ok(())
    }

    fn wants_process_output(&self) -> bool {
        false
    }

    fn process_output(&mut self, _output: ProcessLiveOutput) -> io::Result<()> {
        Ok(())
    }

    fn problem(
        &mut self,
        runtime: &mut SessionRuntime,
        problem: &InterfaceProblem,
    ) -> io::Result<()>;
}

const MAX_PROCESS_LIVE_STREAM_BYTES: usize = 2 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessLiveOutput {
    pub owner: ProcessOutputOwner,
    pub stdout: String,
    pub stderr: String,
    pub stdout_omitted_bytes: usize,
    pub stderr_omitted_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcessOutputOwner {
    Tool(ToolCallId),
    LocalShell(TurnId),
}

struct ProcessLiveSlot {
    owner: ProcessOutputOwner,
    state: Mutex<ProcessLiveSlotState>,
}

#[derive(Default)]
struct ProcessLiveSlotState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_omitted_bytes: usize,
    stderr_omitted_bytes: usize,
    dirty: bool,
}

impl ProcessLiveSlot {
    fn new(owner: ProcessOutputOwner) -> Self {
        Self {
            owner,
            state: Mutex::new(ProcessLiveSlotState::default()),
        }
    }

    fn publish(&self, chunk: ProcessOutputChunk) {
        let mut state = self.state.lock().expect("process live slot lock poisoned");
        match chunk.stream {
            ProcessOutputStream::Stdout => {
                let ProcessLiveSlotState {
                    stdout,
                    stdout_omitted_bytes,
                    ..
                } = &mut *state;
                append_process_tail(stdout, stdout_omitted_bytes, &chunk.bytes);
            }
            ProcessOutputStream::Stderr => {
                let ProcessLiveSlotState {
                    stderr,
                    stderr_omitted_bytes,
                    ..
                } = &mut *state;
                append_process_tail(stderr, stderr_omitted_bytes, &chunk.bytes);
            }
        }
        state.dirty = true;
    }

    fn take(&self) -> Option<ProcessLiveOutput> {
        let mut state = self.state.lock().expect("process live slot lock poisoned");
        if !std::mem::take(&mut state.dirty) {
            return None;
        }
        Some(ProcessLiveOutput {
            owner: self.owner.clone(),
            stdout: String::from_utf8_lossy(&state.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&state.stderr).into_owned(),
            stdout_omitted_bytes: state.stdout_omitted_bytes,
            stderr_omitted_bytes: state.stderr_omitted_bytes,
        })
    }
}

fn append_process_tail(target: &mut Vec<u8>, omitted: &mut usize, bytes: &[u8]) {
    target.extend_from_slice(bytes);
    let excess = target.len().saturating_sub(MAX_PROCESS_LIVE_STREAM_BYTES);
    if excess > 0 {
        target.drain(..excess);
        *omitted += excess;
    }
}

pub(crate) enum RewindRequest {
    Preview { checkpoint_id: Option<CheckpointId> },
    Apply { checkpoint_id: Option<CheckpointId> },
}

pub(crate) fn parse_rewind_command(input: &str) -> Result<RewindRequest, String> {
    let mut arguments = input.split_whitespace();
    if arguments.next() != Some("/rewind") {
        return Err("expected /rewind".to_owned());
    }
    let mut apply = false;
    let mut checkpoint_id = None;
    while let Some(argument) = arguments.next() {
        match argument {
            "--apply" if !apply => apply = true,
            "--apply" => return Err("/rewind accepts --apply once".to_owned()),
            "--to" if checkpoint_id.is_none() => {
                let value = arguments
                    .next()
                    .ok_or_else(|| "/rewind --to requires one checkpoint".to_owned())?;
                checkpoint_id = Some(
                    CheckpointId::new(value)
                        .map_err(|_| "/rewind checkpoint must not be empty".to_owned())?,
                );
            }
            "--to" => return Err("/rewind accepts --to once".to_owned()),
            option if option.starts_with('-') => {
                return Err(format!("unknown /rewind option {option}"));
            }
            _ => return Err("/rewind accepts only --apply and --to CHECKPOINT".to_owned()),
        }
    }
    Ok(if apply {
        RewindRequest::Apply { checkpoint_id }
    } else {
        RewindRequest::Preview { checkpoint_id }
    })
}

pub(crate) fn generated_checkpoint_id(runtime: &SessionRuntime) -> CheckpointId {
    CheckpointId::new(format!(
        "{}:checkpoint:r{}",
        runtime.projection().session_id().as_str(),
        runtime.projection().revision().0
    ))
    .expect("a Session ID and revision form a non-empty checkpoint ID")
}

pub(crate) fn parse_local_shell_submission(input: &str) -> Result<Option<&str>, &'static str> {
    if !input.starts_with('!') {
        return Ok(None);
    }
    let remainder = input[1..].strip_prefix(' ').unwrap_or(&input[1..]);
    if remainder.trim().is_empty() {
        return Err("Usage: ! <command>");
    }
    Ok(Some(remainder))
}

fn local_shell_scope(runtime: &SessionRuntime) -> Result<LocalShellScope, &'static str> {
    if runtime.builtin_tool_policy() != crate::session::BuiltinToolPolicy::Coding {
        return Err("Local shell commands are available only in a Coding Session.");
    }
    if runtime.collaboration_mode() == SessionCollaborationMode::Plan {
        return Err(
            "Local shell commands are unavailable in Plan mode; switch to Build mode first.",
        );
    }
    match runtime.permission_mode() {
        SessionApproval::Ask | SessionApproval::Auto => Ok(LocalShellScope::Workspace),
        SessionApproval::Full => Ok(LocalShellScope::Host),
        SessionApproval::AllowOnce
        | SessionApproval::Deny
        | SessionApproval::RequireResponse
        | SessionApproval::Interactive => Err(
            "Local shell commands require a supported permission mode; choose /permissions ask, /permissions auto, or /permissions full.",
        ),
    }
}

fn rewind_busy_problem() -> InterfaceProblem {
    InterfaceProblem {
        code: "rewind.active_turn".to_owned(),
        message: "checkpoint and rewind require an idle, settled Session".to_owned(),
        cause_class: InterfaceCauseClass::Conflict,
        remediation:
            "finish or interrupt the active model, Tool, approval, or question before retrying"
                .to_owned(),
    }
}

fn background_process_transition_problem() -> InterfaceProblem {
    InterfaceProblem {
        code: "background_process.active".to_owned(),
        message: "background process tasks are still running in this Session".to_owned(),
        cause_class: InterfaceCauseClass::Conflict,
        remediation:
            "inspect /tasks and explicitly stop each running task with /tasks stop TASK_ID before switching or rewinding"
                .to_owned(),
    }
}

fn background_process_recovery_problem() -> InterfaceProblem {
    InterfaceProblem {
        code: "background_process.outcome_unknown".to_owned(),
        message: "a background process task has an unresolved outcome in this Session".to_owned(),
        cause_class: InterfaceCauseClass::Conflict,
        remediation:
            "inspect /tasks and its bounded output, then use the existing explicit recovery path or start a new Session before dispatching another model request"
                .to_owned(),
    }
}

fn background_coding_recovery_problem(
    barrier: &codepursuit_storage::BackgroundCodingDispatchBarrier,
) -> InterfaceProblem {
    let (message, remediation) = match barrier {
        codepursuit_storage::BackgroundCodingDispatchBarrier::TaskOutcomeUnknown { task_id } => (
            format!("background coding task {task_id} has an unresolved outcome"),
            format!(
                "review /tasks {task_id} and the child files, then use /tasks acknowledge {task_id} to keep the workspace isolated and continue the parent"
            ),
        ),
        codepursuit_storage::BackgroundCodingDispatchBarrier::RootPending {
            child_session_id,
            lifetime,
        } => (
            format!(
                "background coding root for {child_session_id} is {}",
                lifetime.as_str()
            ),
            "inspect /tasks and resolve the original root before starting further work".to_owned(),
        ),
    };
    InterfaceProblem {
        code: "background_coding.unresolved".to_owned(),
        message,
        cause_class: InterfaceCauseClass::Recovery,
        remediation,
    }
}

fn requires_background_process_recovery(command: &OwnerCommand) -> bool {
    matches!(
        command,
        OwnerCommand::Runtime(RuntimeCommand::StartTurn { .. } | RuntimeCommand::SteerTurn { .. })
            | OwnerCommand::Interactive { .. }
            | OwnerCommand::QueuedStart { .. }
            | OwnerCommand::CapturedStart { .. }
            | OwnerCommand::Compact { .. }
    )
}

fn rewind_preview_required_problem(message: impl Into<String>) -> InterfaceProblem {
    InterfaceProblem {
        code: "rewind.preview_required".to_owned(),
        message: message.into(),
        cause_class: InterfaceCauseClass::Conflict,
        remediation: "run /rewind again to inspect the current target, then explicitly apply that exact preview".to_owned(),
    }
}

fn rewind_plan_changed_problem(plan: &RewindPlan) -> InterfaceProblem {
    let details = plan
        .display_lines()
        .into_iter()
        .filter(|line| {
            line.starts_with("Change:")
                || line.starts_with("Blocker:")
                || line.starts_with("Limitation:")
        })
        .take(16)
        .collect::<Vec<_>>();
    let message = if details.is_empty() {
        "the Workspace or reviewed rewind plan changed; no enumerated path detail is available"
            .to_owned()
    } else {
        format!(
            "the Workspace or reviewed rewind plan changed; refreshed plan details: {}",
            details.join("; ")
        )
    };
    rewind_preview_required_problem(message)
}

fn rewind_error_problem(error: &RewindError) -> InterfaceProblem {
    let (cause_class, remediation) = match error {
        RewindError::PreviewChanged(plan) => return rewind_plan_changed_problem(plan),
        RewindError::Blocked(_) => (
            InterfaceCauseClass::Conflict,
            "inspect the blockers and current Workspace, then preview again; no rewind should be treated as applied",
        ),
        RewindError::Storage(_)
        | RewindError::Workspace(_)
        | RewindError::Reducer(_)
        | RewindError::InvalidBranchState => (
            InterfaceCauseClass::Recovery,
            "inspect the durable Session and Workspace state before retrying",
        ),
    };
    InterfaceProblem {
        code: "rewind.failed".to_owned(),
        message: error.to_string(),
        cause_class,
        remediation: remediation.to_owned(),
    }
}

fn rewind_apply_error_problem(
    child_session_id: &SessionId,
    error: &RewindError,
) -> InterfaceProblem {
    InterfaceProblem {
        code: "rewind.apply_failed".to_owned(),
        message: format!(
            "rewind for candidate child Session {} failed: {}; the child may have been created or partially executed",
            child_session_id.as_str(),
            error
        ),
        cause_class: InterfaceCauseClass::Recovery,
        remediation: format!(
            "inspect the parent and candidate child Session {} before retrying; do not assume the Workspace or history is unchanged",
            child_session_id.as_str()
        ),
    }
}

fn rewind_storage_problem(operation: &str, error: impl std::fmt::Display) -> InterfaceProblem {
    InterfaceProblem {
        code: "rewind.storage_error".to_owned(),
        message: format!("{operation} failed: {error}"),
        cause_class: InterfaceCauseClass::Recovery,
        remediation: "inspect the durable Session state before retrying".to_owned(),
    }
}

fn rewind_child_transition_problem(
    child_session_id: &SessionId,
    error: &SessionRuntimeError,
) -> InterfaceProblem {
    InterfaceProblem {
        code: "rewind.child_transition_failed".to_owned(),
        message: format!(
            "rewind created child Session {}; entering it failed: {}",
            child_session_id.as_str(),
            session_problem(error).message
        ),
        cause_class: InterfaceCauseClass::Recovery,
        remediation: format!(
            "parent history is retained; inspect or resume child Session {} explicitly",
            child_session_id.as_str()
        ),
    }
}

fn rewind_child_transition_io_error(child_session_id: &SessionId, error: io::Error) -> io::Error {
    child_transition_io_error("rewind", child_session_id, error)
}

fn child_transition_io_error(
    operation: &str,
    child_session_id: &SessionId,
    error: io::Error,
) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "{operation} created child Session {}; entering it failed: {}; inspect or resume that child explicitly",
            child_session_id.as_str(),
            error
        ),
    )
}

fn fork_problem(error: SessionForkError) -> InterfaceProblem {
    if let Some(child) = error.created_child {
        let child = child.as_str();
        InterfaceProblem {
            code: "session.fork_transition_failed".to_owned(),
            message: format!(
                "Fork created child Session {child}; entering it failed: {}. The current Session is still active",
                error.source
            ),
            cause_class: InterfaceCauseClass::Recovery,
            remediation: format!(
                "inspect or resume child Session {child} explicitly; the Workspace files were not rolled back"
            ),
        }
    } else {
        let mut problem = session_problem(&error.source);
        problem.message = format!(
            "Fork failed: {}. The current Session is still active",
            error.source
        );
        problem
    }
}

pub(crate) fn fork_notice(source: &SessionForkSource, child: &SessionId) -> String {
    let child = child.as_str();
    let parent = source.session_id().as_str();
    match source {
        SessionForkSource::Current(_) => format!(
            "Fork: history inherited; files shared (no rollback). Parent {parent}; child {child}."
        ),
        SessionForkSource::BeforeRequest(_) => format!(
            "Fork before request: files shared (no rollback). Draft restored; not sent. History before the selected request inherited; edit and send explicitly. Parent {parent}; child {child}."
        ),
    }
}

fn activate_session<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    session_id: SessionId,
) -> Result<(), SessionRuntimeError> {
    let mut prepared = runtime.prepare_session(session_id)?;
    let prepared_effort = prepared.reasoning_effort()?;
    let prepared_anthropic_thinking = prepared.anthropic_thinking()?;
    let prepared_gemini_thinking = prepared.gemini_thinking()?;
    let previous_effort = runtime.reasoning_effort()?;
    let previous_anthropic_thinking = runtime.anthropic_thinking()?;
    let previous_gemini_thinking = runtime.gemini_thinking()?;
    let model_changed = prepared.current_descriptor().provider_target().model()
        != runtime.current_descriptor().provider_target().model()
        || prepared_effort != previous_effort
        || prepared_anthropic_thinking != previous_anthropic_thinking
        || prepared_gemini_thinking != previous_gemini_thinking;
    let tier_changed =
        prepared.current_descriptor().service_tier() != runtime.current_descriptor().service_tier();
    let speed_changed = prepared.current_descriptor().anthropic_speed()
        != runtime.current_descriptor().anthropic_speed();
    let settings_changed = model_changed || tier_changed || speed_changed;
    let limits_changed = prepared.effective_model_limits() != runtime.effective_model_limits();
    if !settings_changed && !limits_changed {
        *runtime = prepared;
        return Ok(());
    }
    let result = (|| {
        if settings_changed {
            prepared.configure_provider(provider)?;
            prepared.configure_permission_reviewer()?;
        }
        let budget_consumer = provider
            .context_budget_consumer(prepared.effective_model_limits())
            .map_err(|error| SessionRuntimeError::ModelSettings(error.to_string()))?;
        prepared.attach_context_budget_consumer(budget_consumer)?;
        *runtime = prepared;
        Ok(())
    })();
    if let Err(error) = result {
        return Err(if settings_changed {
            runtime.rollback_provider_and_reviewer(provider, error)
        } else {
            error
        });
    }
    Ok(())
}

fn owner_must_stop_for_transition(error: &SessionRuntimeError) -> bool {
    matches!(
        error,
        SessionRuntimeError::CollaborationModePersistenceUncertain(_)
            | SessionRuntimeError::ProviderToolDirectory(_)
            | SessionRuntimeError::McpReloadPersistenceUncertain(_)
    )
}

fn sync_session_tool_directory<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
) -> Result<(), SessionRuntimeError> {
    provider
        .set_tool_directory(crate::product::session_tool_directory(
            runtime,
            runtime.collaboration_mode(),
        )?)
        .map_err(|error| SessionRuntimeError::ProviderToolDirectory(error.to_string()))?;
    let consumer = provider
        .context_budget_consumer(runtime.effective_model_limits())
        .map_err(|error| SessionRuntimeError::ProviderToolDirectory(error.to_string()))?;
    runtime
        .attach_context_budget_consumer(consumer)
        .map_err(|error| SessionRuntimeError::ProviderToolDirectory(error.to_string()))
}

fn sync_goal_tool_directory_if_needed<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
) -> Result<bool, SessionRuntimeError> {
    if !runtime.take_goal_tool_directory_dirty() {
        return Ok(false);
    }
    sync_session_tool_directory(runtime, provider)?;
    Ok(true)
}

fn change_collaboration_mode<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    mode: SessionCollaborationMode,
) -> Result<(), SessionRuntimeError> {
    let previous_mode = runtime.collaboration_mode();
    if previous_mode == mode {
        return Ok(());
    }
    let previous_tools = crate::product::session_tool_directory(runtime, previous_mode)?;
    let next_tools = crate::product::session_tool_directory(runtime, mode)?;
    provider
        .set_tool_directory(next_tools)
        .map_err(|error| SessionRuntimeError::ProviderToolDirectory(error.to_string()))?;
    let budget_consumer = match provider.context_budget_consumer(runtime.effective_model_limits()) {
        Ok(consumer) => consumer,
        Err(error) => {
            provider
                .set_tool_directory(previous_tools)
                .map_err(|rollback| {
                    SessionRuntimeError::ProviderToolDirectory(format!(
                        "could not restore the prior Tool directory after context budget setup failed ({error}): {rollback}"
                    ))
                })?;
            return Err(SessionRuntimeError::ModelSettings(error.to_string()));
        }
    };
    match runtime.set_collaboration_mode(mode, budget_consumer) {
        Ok(()) => Ok(()),
        Err(error @ SessionRuntimeError::CollaborationModePersistenceUncertain(_)) => Err(error),
        Err(error) => {
            provider
                .set_tool_directory(previous_tools)
                .map_err(|rollback| {
                    SessionRuntimeError::ProviderToolDirectory(format!(
                        "could not restore the prior Tool directory after mode change failed ({error}): {rollback}"
                    ))
                })?;
            Err(error)
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LiveSignalStats {
    pub published: u64,
    pub delivered: u64,
    pub coalesced: u64,
    pub dropped: u64,
}

#[derive(Default)]
struct LiveSignalSlot(Mutex<LiveSignalSlotState>);

#[derive(Default)]
struct LiveSignalSlotState {
    latest: Option<ProviderLiveSignal>,
    stats: LiveSignalStats,
}

impl LiveSignalSlot {
    fn publish(&self, signal: ProviderLiveSignal) {
        let mut state = self.0.lock().expect("live signal slot lock poisoned");
        state.stats.published += 1;
        if state.latest.replace(signal).is_some() {
            state.stats.coalesced += 1;
        }
    }

    fn take(&self) -> Option<(ProviderLiveSignal, LiveSignalStats)> {
        let mut state = self.0.lock().expect("live signal slot lock poisoned");
        let signal = state.latest.take()?;
        state.stats.delivered += 1;
        Some((signal, state.stats))
    }

    fn discard(&self) -> LiveSignalStats {
        let mut state = self.0.lock().expect("live signal slot lock poisoned");
        if state.latest.take().is_some() {
            state.stats.dropped += 1;
        }
        state.stats
    }

    fn stats(&self) -> LiveSignalStats {
        self.0.lock().expect("live signal slot lock poisoned").stats
    }
}

pub(crate) enum OwnerEvent<I> {
    Input(I),
    Eof,
    InputError(io::Error),
    ModelsDone(
        thread::Result<Result<Vec<codepursuit_providers::AvailableModel>, RuntimePortError>>,
    ),
    ProviderDone {
        attempt_id: ModelAttemptId,
        completion: thread::Result<Result<Vec<ProviderEvent>, RuntimePortError>>,
    },
    ProviderLiveWake,
    ProcessLiveWake,
    CodingChildPromptChanged(CodingChildPromptUpdate),
    PermissionReviewDone {
        request: AutoReviewRequest,
        completion: thread::Result<Result<ReviewDecision, RuntimePortError>>,
    },
    EffectDone {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
        completion: thread::Result<Result<ToolHandlerReturn, RuntimePortError>>,
    },
    ReviewPreflightDone,
    ReviewChildOutput(ProcessOutputChunk),
    ReviewChildDone {
        completion: thread::Result<Result<DirectReviewOutcome, RuntimePortError>>,
    },
    LocalShellDone {
        turn_id: TurnId,
        completion: thread::Result<Result<(EffectOutcome, ToolResult), RuntimePortError>>,
    },
}

struct RewindPreviewBinding {
    session_id: SessionId,
    revision: Revision,
    checkpoint_id: CheckpointId,
    plan: RewindPlan,
}

fn save_owner_input_snapshot<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
) -> Result<(), SessionRuntimeError> {
    if adapter.input_draft_save_enabled() {
        runtime.settle_closing_input_reservations()?;
    }
    if runtime.pending_input_material().is_some() {
        match runtime.retry_pending_input_material()? {
            crate::session::MaterialSaveOutcome::Saved(_) => {}
            crate::session::MaterialSaveOutcome::Pending {
                material_id,
                outcome_unknown,
                reason,
            } => {
                return Err(SessionRuntimeError::InputMaterial(format!(
                    "could not {} material {material_id}: {reason}",
                    if outcome_unknown { "verify" } else { "save" }
                )));
            }
        }
    }
    if !adapter.input_draft_save_enabled() {
        return Ok(());
    }
    if let Some(snapshot) = adapter.input_snapshot() {
        runtime.save_closing_input_snapshot(&snapshot)
    } else {
        adapter.save_input_draft(runtime)
    }
}

fn discard_owner_input<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
) -> io::Result<bool> {
    if let Err(error) = runtime.discard_pending_input_material() {
        adapter.problem(runtime, &session_problem(&error))?;
        return Ok(false);
    }
    adapter.skip_input_draft_save();
    Ok(true)
}

pub(crate) fn serve_owner<P, A>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
) -> io::Result<()>
where
    P: CancellableProviderPort,
    A: OwnerAdapter,
{
    let mut resume_after_save_failure = false;
    let result = loop {
        let mut input_draft_save_attempted = false;
        let result = serve_owner_loop(
            runtime,
            provider,
            adapter,
            sender,
            receiver,
            resume_after_save_failure,
            &mut input_draft_save_attempted,
        );
        let save_input_draft = adapter.input_draft_save_enabled();
        if input_draft_save_attempted
            || (!save_input_draft && runtime.pending_input_material().is_none())
        {
            break result;
        }
        let save_result = save_owner_input_snapshot(runtime, adapter);
        let Err(save_error) = save_result else {
            let snapshot_result = if save_input_draft {
                adapter.input_snapshot_saved(runtime)
            } else {
                Ok(())
            };
            break match (result, snapshot_result) {
                (Err(error), Err(snapshot_error)) => Err(io::Error::other(format!(
                    "{error}; input snapshot was saved but the interface update failed: {snapshot_error}"
                ))),
                (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
                (Ok(()), Ok(())) => Ok(()),
            };
        };
        let can_retry = save_input_draft && adapter.can_retry_input_draft_save();
        let mut problem = input_draft_save_problem(&save_error);
        if result.is_err() || !can_retry {
            problem.remediation = "Input has ended or the owner is stopping, so an interactive retry is unavailable. Owner cleanup will continue; a previously saved draft may remain.".to_owned();
        }
        let report_error = adapter.problem(runtime, &problem).err();
        if result.is_ok() && report_error.is_none() && can_retry {
            match adapter.resume_after_input_draft_save_failure(runtime) {
                Err(resume_error) => {
                    break Err(io::Error::other(format!(
                        "{}; could not resume the interface for a retry: {resume_error}",
                        problem.message
                    )));
                }
                Ok(OwnerControl::Continue) => {
                    resume_after_save_failure = true;
                    continue;
                }
                Ok(OwnerControl::Exit) => {
                    break Err(io::Error::other(format!(
                        "{}; the interface could not resume for a retry",
                        problem.message
                    )));
                }
            }
        }
        let problem_message = problem.message.clone();
        let save_message = report_error.map_or(problem_message, |report_error| {
            format!(
                "{}; could not render the save failure in the interface: {report_error}",
                problem.message
            )
        });
        let save_message = if result.is_ok() && !can_retry {
            format!(
                "{save_message}; input has ended or the terminal is unavailable, so an interactive retry was not possible; owner cleanup will continue, and a previously saved draft may remain."
            )
        } else {
            save_message
        };
        break match result {
            Ok(()) => Err(io::Error::other(save_message)),
            Err(error) => Err(io::Error::other(format!("{error}; {save_message}"))),
        };
    };
    let coding_cleanup = runtime
        .stop_background_coding_tasks()
        .map_err(session_io_error);
    let goal_pause = match runtime.goal_is_active() {
        Ok(true) => runtime
            .pause_goal("Session owner closed; resume explicitly to continue")
            .map(|_| ()),
        Ok(false) => Ok(()),
        Err(error) => Err(error),
    }
    .map_err(session_io_error);
    let process_cleanup = runtime
        .stop_background_processes()
        .map_err(session_io_error);
    let research_cleanup = runtime
        .stop_background_research_tasks()
        .map_err(session_io_error);
    let cleanup_errors = [
        coding_cleanup,
        goal_pause,
        process_cleanup,
        research_cleanup,
    ]
    .into_iter()
    .filter_map(Result::err)
    .map(|error| error.to_string())
    .collect::<Vec<_>>();
    let cleanup = if cleanup_errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(cleanup_errors.join("; ")))
    };
    match (result, cleanup) {
        (Err(error), Err(cleanup_error)) => Err(io::Error::other(format!(
            "{error}; owner cleanup failed: {cleanup_error}"
        ))),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn serve_owner_loop<P, A>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    resume_after_save_failure: bool,
    input_draft_save_attempted: &mut bool,
) -> io::Result<()>
where
    P: CancellableProviderPort,
    A: OwnerAdapter,
{
    runtime.set_coding_child_enabled(adapter.supports_coding_child_interactions());
    let initial = if resume_after_save_failure {
        OwnerControl::Continue
    } else {
        let reopened_shell = settle_reopened_local_shell(runtime).map_err(session_io_error)?;
        let reopened_review = settle_reopened_review(runtime).map_err(session_io_error)?;
        let restored_auto_review = runtime.restore_pending_auto_review();
        // Fold startup tool-directory changes into the first presentation.
        sync_goal_tool_directory_if_needed(runtime, provider).map_err(session_io_error)?;
        if restored_auto_review {
            if let Some(reason) = runtime.take_permission_review_reason() {
                adapter.problem(runtime, &permission_review_problem(&reason))?;
            }
            adapter.initial_state(runtime)?
        } else if reopened_shell || reopened_review {
            adapter.recovered_initial_state(runtime)?
        } else {
            adapter.initial_state(runtime)?
        }
    };
    if matches!(initial, OwnerControl::Exit) {
        return Ok(());
    }
    for (kind, issues) in [
        ("mcp", runtime.mcp_loading_issues()),
        ("lsp", runtime.lsp_loading_issues()),
    ] {
        for issue in issues {
            adapter.problem(runtime, &extension_loading_problem(kind, &issue))?;
        }
    }
    adapter.startup_complete()?;
    let mut rewind_preview: Option<RewindPreviewBinding> = None;
    let mut next_background_reconcile = Instant::now() + IDLE_BACKGROUND_RECONCILE_INTERVAL;
    loop {
        if Instant::now() >= next_background_reconcile {
            next_background_reconcile = Instant::now() + IDLE_BACKGROUND_RECONCILE_INTERVAL;
        }
        let changed = runtime
            .reconcile_background_tasks_with_changes()
            .map_err(session_io_error)?;
        present_background_coding_prompt_updates(runtime, adapter)?;
        if changed
            && matches!(
                adapter.state_changed(runtime, runtime.cursor())?,
                OwnerControl::Exit
            )
        {
            return Ok(());
        }
        if sync_goal_tool_directory_if_needed(runtime, provider).map_err(session_io_error)?
            && matches!(
                adapter.state_changed(runtime, runtime.cursor())?,
                OwnerControl::Exit
            )
        {
            return Ok(());
        }
        let action = if let Some(action) = adapter.queued_follow_up(runtime)? {
            action
        } else {
            let already_enqueued = match receiver.try_recv() {
                Ok(event) => Some(event),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    unreachable!("the owner sender remains connected while serving events")
                }
            };
            if already_enqueued.is_none() {
                let revision = runtime.projection().revision().0;
                let session_id = runtime.projection().session_id().as_str();
                let command_id =
                    CommandId::new(format!("{session_id}:goal:auto-command:r{revision}"))
                        .expect("Session and revision form an internal Goal command ID");
                let turn_id = TurnId::new(format!("{session_id}:goal:auto-turn:r{revision}"))
                    .expect("Session and revision form an internal Goal Turn ID");
                if let Some(step) = runtime
                    .maybe_start_goal_turn_step(command_id, turn_id)
                    .map_err(session_io_error)?
                {
                    let initial_state = adapter.state_changed(runtime, runtime.cursor());
                    if drive_dispatches(
                        runtime,
                        provider,
                        adapter,
                        sender,
                        receiver,
                        step,
                        initial_state,
                    )? {
                        return Ok(());
                    }
                    continue;
                }
                if sync_goal_tool_directory_if_needed(runtime, provider)
                    .map_err(session_io_error)?
                    && matches!(
                        adapter.state_changed(runtime, runtime.cursor())?,
                        OwnerControl::Exit
                    )
                {
                    return Ok(());
                }
            }
            let event = if let Some(event) = already_enqueued {
                event
            } else if runtime.has_live_background_supervisors() {
                match receiver.recv_timeout(
                    next_background_reconcile.saturating_duration_since(Instant::now()),
                ) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        unreachable!("the owner sender remains connected while serving events")
                    }
                }
            } else {
                receiver.recv().map_err(|_| {
                    io::Error::other("the owner sender disconnected while serving events")
                })?
            };
            let changed = !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
                && service_background_owner(runtime, adapter)?;
            let action = match event {
                OwnerEvent::Eof => {
                    adapter.input_closed(runtime)?;
                    return Ok(());
                }
                OwnerEvent::InputError(error) => return Err(error),
                OwnerEvent::Input(input) => adapter.action(input, runtime)?,
                OwnerEvent::ProcessLiveWake => {
                    if matches!(
                        adapter.state_changed(runtime, runtime.cursor())?,
                        OwnerControl::Exit
                    ) {
                        return Ok(());
                    }
                    continue;
                }
                OwnerEvent::CodingChildPromptChanged(_) => {
                    adapter.coding_child_prompt_changed(
                        runtime,
                        CodingChildPromptUpdate::changed(None),
                    )?;
                    OwnerAction::Ignore
                }
                OwnerEvent::ProviderDone { .. }
                | OwnerEvent::ModelsDone(_)
                | OwnerEvent::ProviderLiveWake
                | OwnerEvent::PermissionReviewDone { .. }
                | OwnerEvent::EffectDone { .. }
                | OwnerEvent::ReviewPreflightDone
                | OwnerEvent::ReviewChildOutput(_)
                | OwnerEvent::ReviewChildDone { .. }
                | OwnerEvent::LocalShellDone { .. } => {
                    unreachable!("dispatch completion requires an active worker")
                }
            };
            // The last task may have finished while the owner waited for input.
            // Ignoring that input must not consume the only exit notification.
            if changed
                && matches!(action, OwnerAction::Ignore)
                && matches!(
                    adapter.state_changed(runtime, runtime.cursor())?,
                    OwnerControl::Exit
                )
            {
                return Ok(());
            }
            action
        };
        let action = if matches!(action, OwnerAction::SelectProject) {
            if runtime
                .current_review()
                .is_some_and(|review| review.outcome().is_none())
            {
                adapter.problem(runtime, &command_in_progress_problem())?;
                continue;
            }
            if runtime
                .has_live_background_processes()
                .map_err(session_io_error)?
                || runtime.has_live_background_research_tasks()
                || runtime.has_live_background_coding_tasks()
            {
                adapter.problem(runtime, &background_process_transition_problem())?;
                continue;
            }
            adapter.select_project(runtime)?
        } else {
            action
        };
        match action {
            OwnerAction::RenameSession { command } => {
                if matches!(
                    apply_session_name(runtime, adapter, command)?,
                    OwnerControl::Exit
                ) {
                    return Ok(());
                }
                continue;
            }
            OwnerAction::CodingChildResponse { response } => {
                if !route_background_coding_response(runtime, adapter, &response)? {
                    adapter.coding_child_prompt_changed(
                        runtime,
                        CodingChildPromptUpdate::StaleResponse,
                    )?;
                }
                continue;
            }
            OwnerAction::ListPermissionRules => {
                if matches!(
                    adapter.permission_rules_changed(runtime, None)?,
                    OwnerControl::Exit
                ) {
                    return Ok(());
                }
                continue;
            }
            OwnerAction::RevokePermissionRule { id } => {
                let notice = revoke_permission_rule_notice(runtime, id.as_deref());
                if matches!(
                    adapter.permission_rules_changed(runtime, Some(&notice))?,
                    OwnerControl::Exit
                ) {
                    return Ok(());
                }
                continue;
            }
            OwnerAction::Checkpoint { checkpoint_id } => {
                if turn_in_progress(runtime) {
                    adapter.problem(runtime, &rewind_busy_problem())?;
                    continue;
                }
                match runtime.create_checkpoint(checkpoint_id) {
                    Ok(checkpoint) => {
                        if matches!(
                            adapter.checkpoint_created(runtime, &checkpoint)?,
                            OwnerControl::Exit
                        ) {
                            return Ok(());
                        }
                    }
                    Err(error) => {
                        adapter.problem(runtime, &rewind_storage_problem("checkpoint", error))?;
                    }
                }
                continue;
            }
            OwnerAction::RewindPreview { checkpoint_id } => {
                // A new review request invalidates any earlier apply binding before
                // target lookup or dry-run can fail.  An old preview must never
                // survive a failed replacement request.
                rewind_preview = None;
                if runtime
                    .has_live_background_processes()
                    .map_err(session_io_error)?
                    || runtime.has_live_background_research_tasks()
                    || runtime.has_live_background_coding_tasks()
                {
                    adapter.problem(runtime, &background_process_transition_problem())?;
                    continue;
                }
                if turn_in_progress(runtime) {
                    adapter.problem(runtime, &rewind_busy_problem())?;
                    continue;
                }
                let checkpoint_id = match checkpoint_id {
                    Some(checkpoint_id) => checkpoint_id,
                    None => match runtime.latest_checkpoint() {
                        Ok(Some(checkpoint)) => checkpoint.checkpoint_id().clone(),
                        Ok(None) => {
                            adapter.problem(
                                runtime,
                                &rewind_preview_required_problem(
                                    "Session has no checkpoint; create one with /checkpoint or pass --to CHECKPOINT",
                                ),
                            )?;
                            continue;
                        }
                        Err(error) => {
                            adapter.problem(
                                runtime,
                                &rewind_storage_problem("latest checkpoint lookup", error),
                            )?;
                            continue;
                        }
                    },
                };
                match runtime.dry_run_rewind(&checkpoint_id) {
                    Ok(plan) => {
                        if matches!(
                            adapter.rewind_previewed(runtime, &plan)?,
                            OwnerControl::Exit
                        ) {
                            return Ok(());
                        }
                        rewind_preview = Some(RewindPreviewBinding {
                            session_id: runtime.projection().session_id().clone(),
                            revision: runtime.projection().revision(),
                            checkpoint_id,
                            plan,
                        });
                    }
                    Err(error) => adapter.problem(runtime, &rewind_error_problem(&error))?,
                }
                continue;
            }
            OwnerAction::RewindApply { checkpoint_id } => {
                if runtime
                    .has_live_background_processes()
                    .map_err(session_io_error)?
                    || runtime.has_live_background_research_tasks()
                    || runtime.has_live_background_coding_tasks()
                {
                    adapter.problem(runtime, &background_process_transition_problem())?;
                    continue;
                }
                if turn_in_progress(runtime) {
                    adapter.problem(runtime, &rewind_busy_problem())?;
                    continue;
                }
                let Some(preview) = rewind_preview.take() else {
                    adapter.problem(
                        runtime,
                        &rewind_preview_required_problem(
                            "no rewind preview is bound to this Session; review /rewind before --apply",
                        ),
                    )?;
                    continue;
                };
                if preview.session_id != *runtime.projection().session_id()
                    || preview.revision != runtime.projection().revision()
                {
                    adapter.problem(
                        runtime,
                        &rewind_preview_required_problem(
                            "the Session changed after the rewind preview; the old review is stale",
                        ),
                    )?;
                    continue;
                }
                if checkpoint_id
                    .as_ref()
                    .is_some_and(|checkpoint_id| checkpoint_id != &preview.checkpoint_id)
                {
                    adapter.problem(
                        runtime,
                        &rewind_preview_required_problem(
                            "the requested checkpoint differs from the reviewed target",
                        ),
                    )?;
                    continue;
                }
                if !preview.plan.can_apply() {
                    adapter.problem(
                        runtime,
                        &rewind_preview_required_problem(
                            "the reviewed rewind is blocked; resolve the listed blocker and preview again",
                        ),
                    )?;
                    continue;
                }
                let child_session_id = preview.plan.child_session_id().clone();
                let outcome = match runtime.apply_reviewed_rewind(&preview.plan) {
                    Ok(outcome) => outcome,
                    Err(RewindError::PreviewChanged(plan)) => {
                        adapter.problem(runtime, &rewind_plan_changed_problem(&plan))?;
                        continue;
                    }
                    Err(error) => {
                        adapter.problem(
                            runtime,
                            &rewind_apply_error_problem(&child_session_id, &error),
                        )?;
                        continue;
                    }
                };
                let control =
                    match activate_session(runtime, provider, outcome.child_session_id().clone()) {
                        Ok(()) => {
                            if let Err(error) = sync_session_tool_directory(runtime, provider) {
                                return Err(rewind_child_transition_io_error(
                                    outcome.child_session_id(),
                                    session_io_error(error),
                                ));
                            }
                            let session_control = match adapter.session_changed(runtime, None) {
                                Ok(control) => control,
                                Err(error) => {
                                    return Err(rewind_child_transition_io_error(
                                        outcome.child_session_id(),
                                        error,
                                    ));
                                }
                            };
                            let applied_control =
                                match adapter.rewind_applied(runtime, &preview.plan, &outcome) {
                                    Ok(control) => control,
                                    Err(error) => {
                                        return Err(rewind_child_transition_io_error(
                                            outcome.child_session_id(),
                                            error,
                                        ));
                                    }
                                };
                            if matches!(session_control, OwnerControl::Exit)
                                || matches!(applied_control, OwnerControl::Exit)
                            {
                                OwnerControl::Exit
                            } else {
                                OwnerControl::Continue
                            }
                        }
                        Err(error) => {
                            adapter.problem(
                                runtime,
                                &rewind_child_transition_problem(
                                    outcome.child_session_id(),
                                    &error,
                                ),
                            )?;
                            OwnerControl::Continue
                        }
                    };
                if matches!(control, OwnerControl::Exit) {
                    return Ok(());
                }
                continue;
            }
            OwnerAction::LocalShell { command, source } => {
                if let Some(barrier) = runtime
                    .background_coding_dispatch_barrier()
                    .map_err(session_io_error)?
                {
                    adapter.problem(runtime, &background_coding_recovery_problem(&barrier))?;
                    continue;
                }
                if runtime
                    .has_unknown_background_processes()
                    .map_err(session_io_error)?
                {
                    adapter.problem(runtime, &background_process_recovery_problem())?;
                    continue;
                }
                if turn_in_progress(runtime) {
                    adapter.problem(runtime, &command_in_progress_problem())?;
                    continue;
                }
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    == Some(codepursuit_core::TurnTerminalState::RecoveryRequired)
                {
                    adapter.problem(
                        runtime,
                        &InterfaceProblem {
                            code: "local_shell.recovery_required".to_owned(),
                            message: "A prior local shell or effect has an unresolved outcome."
                                .to_owned(),
                            cause_class: InterfaceCauseClass::Recovery,
                            remediation:
                                "resolve the existing recovery gate before starting another command"
                                    .to_owned(),
                        },
                    )?;
                    continue;
                }
                let scope = match local_shell_scope(runtime) {
                    Ok(scope) => scope,
                    Err(message) => {
                        adapter.problem(
                            runtime,
                            &InterfaceProblem {
                                code: "local_shell.policy_rejected".to_owned(),
                                message: message.to_owned(),
                                cause_class: InterfaceCauseClass::Conflict,
                                remediation: "select a supported Coding Session permission mode and Build mode before submitting `! <command>`".to_owned(),
                            },
                        )?;
                        continue;
                    }
                };
                let revision = runtime.projection().revision();
                let session = runtime.projection().session_id().as_str();
                let turn_id = TurnId::new(format!("{session}:local-shell:r{}", revision.0))
                    .expect("Session and revision form a local shell Turn ID");
                let command_id =
                    CommandId::new(format!("{session}:local-shell-start:r{}", revision.0))
                        .expect("Session and revision form a local shell command ID");
                let started = LocalShellStartedPayload {
                    turn_id: turn_id.clone(),
                    command,
                    scope,
                };
                let start_commit = match source.as_ref() {
                    Some(source) => runtime.start_local_shell_with_consumption(
                        command_id,
                        started.clone(),
                        Some(source),
                    ),
                    None => runtime.start_local_shell(command_id, started.clone()),
                };
                if !matches!(start_commit, Ok(JournalCommit::Committed)) {
                    let detail = match start_commit {
                        Ok(JournalCommit::AlreadyCommitted) => {
                            "the start command was already committed".to_owned()
                        }
                        Err(error) => error.to_string(),
                        Ok(JournalCommit::Committed) => unreachable!(),
                    };
                    adapter.problem(
                        runtime,
                        &InterfaceProblem {
                            code: "local_shell.start_unconfirmed".to_owned(),
                            message: format!("The local shell start was not newly confirmed: {detail}; no process was spawned."),
                            cause_class: InterfaceCauseClass::Recovery,
                            remediation: "reopen the Session to inspect its durable shell Turn before submitting another command".to_owned(),
                        },
                    )?;
                    continue;
                }
                if matches!(
                    adapter.state_changed(runtime, runtime.cursor())?,
                    OwnerControl::Exit
                ) {
                    return Ok(());
                }
                if drive_local_shell(runtime, adapter, sender, receiver, started)? {
                    return Ok(());
                }
                continue;
            }
            OwnerAction::DirectReview { request, metadata } => {
                if !matches!(request.selection, ReviewSelection::Status { .. })
                    && let Some(barrier) = runtime
                        .background_coding_dispatch_barrier()
                        .map_err(session_io_error)?
                {
                    adapter.problem(runtime, &background_coding_recovery_problem(&barrier))?;
                    continue;
                }
                if !matches!(request.selection, ReviewSelection::Status { .. })
                    && runtime
                        .has_unknown_background_processes()
                        .map_err(session_io_error)?
                {
                    adapter.problem(runtime, &background_process_recovery_problem())?;
                    continue;
                }
                if turn_in_progress(runtime) {
                    adapter.problem(runtime, &command_in_progress_problem())?;
                    continue;
                }
                adapter.accepted(&metadata)?;
                if drive_direct_review(runtime, adapter, sender, receiver, request)? {
                    return Ok(());
                }
                continue;
            }
            action => {
                let (command, cursor, metadata) = match action {
                    OwnerAction::CodingChildResponse { .. } => {
                        adapter.problem(runtime, &command_in_progress_problem())?;
                        continue;
                    }
                    OwnerAction::LocalShell { .. } => {
                        unreachable!("local shell actions are handled before runtime commands")
                    }
                    OwnerAction::Command {
                        command,
                        cursor,
                        metadata,
                    } => (OwnerCommand::Runtime(command), cursor, metadata),
                    OwnerAction::InteractiveCommand {
                        command,
                        source,
                        cursor,
                        metadata,
                    } => (
                        OwnerCommand::Interactive { command, source },
                        cursor,
                        metadata,
                    ),
                    OwnerAction::QueuedStart {
                        command,
                        queue_id,
                        cursor,
                        metadata,
                    } => (
                        OwnerCommand::QueuedStart { command, queue_id },
                        cursor,
                        metadata,
                    ),
                    OwnerAction::CapturedStart {
                        command_id,
                        turn_id,
                        input,
                        cursor,
                        metadata,
                    } => (
                        OwnerCommand::CapturedStart {
                            command_id,
                            turn_id,
                            input,
                        },
                        cursor,
                        metadata,
                    ),
                    OwnerAction::Compact {
                        command_id,
                        focus,
                        cursor,
                        metadata,
                    } => (
                        OwnerCommand::Compact { command_id, focus },
                        cursor,
                        metadata,
                    ),
                    OwnerAction::AllowTurnEdits {
                        command_id,
                        cursor,
                        metadata,
                    } => (
                        OwnerCommand::AllowTurnEdits { command_id },
                        cursor,
                        metadata,
                    ),
                    OwnerAction::AllowRepeatedMcpCall {
                        command_id,
                        session_id,
                        approval_id,
                        intent_digest,
                        cursor,
                        metadata,
                    } => (
                        OwnerCommand::AllowRepeatedMcpCall {
                            command_id,
                            session_id,
                            approval_id,
                            intent_digest,
                        },
                        cursor,
                        metadata,
                    ),
                    OwnerAction::ListPermissionRules | OwnerAction::RevokePermissionRule { .. } => {
                        unreachable!("permission rules are handled as owner-local actions")
                    }
                    OwnerAction::RenameSession { .. } => {
                        unreachable!("session naming is handled as an owner-local action")
                    }
                    OwnerAction::ListModels => {
                        if load_models(runtime, provider, adapter, sender, receiver)? {
                            return Ok(());
                        }
                        continue;
                    }
                    OwnerAction::CancelModelDiscovery => continue,
                    OwnerAction::SelectModel {
                        model,
                        effort,
                        anthropic_thinking,
                        gemini_thinking,
                        limits,
                        limits_observed,
                    } => {
                        let previous_model = runtime
                            .current_descriptor()
                            .provider_target()
                            .model()
                            .clone();
                        let effort_cleared = previous_model != model
                            && runtime.current_descriptor().reasoning_effort().is_some()
                            && effort.is_none();
                        let thinking_cleared = previous_model != model
                            && (runtime.current_descriptor().anthropic_thinking().is_some()
                                || runtime.current_descriptor().gemini_thinking().is_some())
                            && anthropic_thinking.is_none()
                            && gemini_thinking.is_none();
                        match runtime.select_model_with_limits(
                            provider,
                            model,
                            effort,
                            anthropic_thinking,
                            gemini_thinking,
                            limits,
                            limits_observed,
                        ) {
                            Ok(()) => {
                                if matches!(
                                    adapter.model_changed(
                                        runtime,
                                        effort_cleared,
                                        thinking_cleared,
                                    )?,
                                    OwnerControl::Exit
                                ) {
                                    return Ok(());
                                }
                            }
                            Err(error) => adapter.problem(runtime, &session_problem(&error))?,
                        }
                        continue;
                    }
                    OwnerAction::SelectLanguage { language } => {
                        match runtime.select_language(language) {
                            Ok(()) => {
                                if matches!(adapter.language_changed(runtime)?, OwnerControl::Exit)
                                {
                                    return Ok(());
                                }
                            }
                            Err(error) => adapter.problem(runtime, &session_problem(&error))?,
                        }
                        continue;
                    }
                    OwnerAction::Checkpoint { .. }
                    | OwnerAction::RewindPreview { .. }
                    | OwnerAction::RewindApply { .. } => {
                        unreachable!("managed rewind actions are handled before runtime commands")
                    }
                    OwnerAction::DirectReview { .. } => {
                        unreachable!("direct review actions are handled before runtime commands")
                    }
                    OwnerAction::SetPermissionMode { mode } => {
                        match runtime.set_permission_mode(mode) {
                            Ok(()) => {
                                if matches!(
                                    adapter.permission_mode_changed(runtime)?,
                                    OwnerControl::Exit
                                ) {
                                    return Ok(());
                                }
                            }
                            Err(error) => adapter.problem(runtime, &session_problem(&error))?,
                        }
                        continue;
                    }
                    OwnerAction::SetCollaborationMode { mode } => {
                        match change_collaboration_mode(runtime, provider, mode) {
                            Ok(()) => {
                                if matches!(
                                    adapter.collaboration_mode_changed(runtime)?,
                                    OwnerControl::Exit
                                ) {
                                    return Ok(());
                                }
                            }
                            Err(error) if owner_must_stop_for_transition(&error) => {
                                return Err(session_io_error(error));
                            }
                            Err(error) => adapter.problem(runtime, &session_problem(&error))?,
                        }
                        continue;
                    }
                    OwnerAction::McpReload { config_path } => {
                        adapter.mcp_reload_loading(None)?;
                        let cancellation = ProcessCancellation::default();
                        let mut progress_error = None;
                        let result = crate::product::reload_mcp_config_for_runtime(
                            runtime,
                            provider,
                            &config_path,
                            cancellation.clone(),
                            |server| {
                                if let Err(error) = adapter.mcp_reload_loading(Some(server)) {
                                    cancellation.cancel();
                                    progress_error = Some(error);
                                }
                            },
                        );
                        if let Some(error) = progress_error {
                            return Err(error);
                        }
                        match result {
                            Ok(()) => {
                                if matches!(adapter.mcp_reloaded(runtime)?, OwnerControl::Exit) {
                                    return Ok(());
                                }
                            }
                            Err(error) if owner_must_stop_for_transition(&error) => {
                                return Err(session_io_error(error));
                            }
                            Err(error) => adapter.problem(runtime, &session_problem(&error))?,
                        }
                        continue;
                    }
                    OwnerAction::ApplyConfiguration => {
                        if let Err(error) = runtime.ensure_configuration_change_idle() {
                            adapter.problem(runtime, &session_problem(&error))?;
                            continue;
                        }
                        if let Err(error) = save_owner_input_snapshot(runtime, adapter) {
                            adapter.problem(runtime, &input_draft_save_problem(&error))?;
                            continue;
                        }
                        if adapter.input_draft_save_enabled() {
                            adapter.input_snapshot_saved(runtime)?;
                        }
                        if matches!(
                            adapter.prepare_configuration_change(runtime)?,
                            OwnerControl::Exit
                        ) {
                            *input_draft_save_attempted = true;
                            return Ok(());
                        }
                        continue;
                    }
                    OwnerAction::SwitchSession { destination } => {
                        if runtime
                            .current_review()
                            .is_some_and(|review| review.outcome().is_none())
                        {
                            adapter.problem(runtime, &command_in_progress_problem())?;
                            continue;
                        }
                        let target_is_current = matches!(
                            &destination,
                            SessionDestination::Existing(id) if id == runtime.projection().session_id()
                        );
                        if !target_is_current
                            && (runtime
                                .has_live_background_processes()
                                .map_err(session_io_error)?
                                || runtime.has_live_background_research_tasks()
                                || runtime.has_live_background_coding_tasks())
                        {
                            adapter.problem(runtime, &background_process_transition_problem())?;
                            continue;
                        }
                        if target_is_current {
                            if matches!(
                                adapter.state_changed(runtime, runtime.cursor())?,
                                OwnerControl::Exit
                            ) {
                                return Ok(());
                            }
                            continue;
                        }
                        *input_draft_save_attempted = true;
                        if let Err(error) = save_owner_input_snapshot(runtime, adapter) {
                            *input_draft_save_attempted = false;
                            adapter.problem(runtime, &input_draft_save_problem(&error))?;
                            continue;
                        }
                        if adapter.input_draft_save_enabled() {
                            adapter.input_snapshot_saved(runtime)?;
                        }
                        let old_session_id = runtime.projection().session_id().clone();
                        let fork_source = match &destination {
                            SessionDestination::ForkCurrent => {
                                Some(SessionForkSource::Current(old_session_id.clone()))
                            }
                            SessionDestination::ForkBeforeRequest(_) => {
                                Some(SessionForkSource::BeforeRequest(old_session_id.clone()))
                            }
                            _ => None,
                        };
                        let old_goal_store = runtime.goal_store_handle();
                        let old_goal_active = runtime.goal_is_active().map_err(session_io_error)?;
                        let result = match destination {
                            SessionDestination::Existing(session_id) => {
                                activate_session(runtime, provider, session_id)
                                    .map_err(|error| session_problem(&error))
                            }
                            SessionDestination::New => runtime
                                .new_session()
                                .map_err(|error| session_problem(&error)),
                            SessionDestination::ForkCurrent => {
                                runtime.fork_current().map_err(fork_problem)
                            }
                            SessionDestination::ForkBeforeRequest(request) => {
                                runtime.fork_before_request(&request).map_err(fork_problem)
                            }
                        };
                        let control = match result {
                            Ok(()) => (|| {
                                if old_goal_active {
                                    old_goal_store
                                        .pause(
                                            &old_session_id,
                                            "Session switched; resume explicitly to continue",
                                        )
                                        .map_err(|error| io::Error::other(error.to_string()))?;
                                }
                                sync_session_tool_directory(runtime, provider)
                                    .map_err(session_io_error)?;
                                rewind_preview = None;
                                adapter.session_changed(runtime, fork_source.as_ref())
                            })()
                            .map_err(|error| {
                                if fork_source.is_some() {
                                    child_transition_io_error(
                                        "fork",
                                        runtime.projection().session_id(),
                                        error,
                                    )
                                } else {
                                    error
                                }
                            })?,
                            Err(problem) => {
                                adapter.problem(runtime, &problem)?;
                                adapter.state_changed(runtime, runtime.cursor())?
                            }
                        };
                        *input_draft_save_attempted = false;
                        if matches!(control, OwnerControl::Exit) {
                            return Ok(());
                        }
                        continue;
                    }
                    OwnerAction::Ignore => continue,
                    OwnerAction::SelectProject => {
                        unreachable!("project selection is resolved at the idle owner boundary")
                    }
                    OwnerAction::Exit => return Ok(()),
                    OwnerAction::ExitWithoutSaving => {
                        if !discard_owner_input(runtime, adapter)? {
                            continue;
                        }
                        *input_draft_save_attempted = true;
                        return Ok(());
                    }
                };
                if requires_background_process_recovery(&command)
                    && let Some(barrier) = runtime
                        .background_coding_dispatch_barrier()
                        .map_err(session_io_error)?
                {
                    if let OwnerCommand::Interactive { command, .. } = &command {
                        settle_unstarted_interactive(runtime, adapter, command)?;
                    }
                    adapter.problem(runtime, &background_coding_recovery_problem(&barrier))?;
                    if matches!(
                        adapter.state_changed(runtime, runtime.cursor())?,
                        OwnerControl::Exit
                    ) {
                        return Ok(());
                    }
                    continue;
                }
                if requires_background_process_recovery(&command)
                    && runtime
                        .has_unknown_background_processes()
                        .map_err(session_io_error)?
                {
                    if let OwnerCommand::Interactive { command, .. } = &command {
                        settle_unstarted_interactive(runtime, adapter, command)?;
                    }
                    adapter.problem(runtime, &background_process_recovery_problem())?;
                    if matches!(
                        adapter.state_changed(runtime, runtime.cursor())?,
                        OwnerControl::Exit
                    ) {
                        return Ok(());
                    }
                    continue;
                }
                if let OwnerCommand::Interactive {
                    command:
                        RuntimeCommand::SteerTurn {
                            command_id,
                            turn_id,
                            input,
                            ..
                        },
                    source,
                } = &command
                {
                    let result = runtime.steer_turn_step_with_consumption(
                        command_id.clone(),
                        turn_id.clone(),
                        input.clone(),
                        source.clone(),
                    );
                    let outcome = runtime
                        .settle_interactive_input(command_id, result.as_ref().err())
                        .map_err(session_io_error)?;
                    adapter.interactive_input_settled(runtime, &outcome)?;
                    if let Err(error) = result {
                        adapter.problem(
                            runtime,
                            &guidance_problem_with_command_id(&error, command_id),
                        )?;
                    }
                    settle_terminal_turn_guidance(runtime, adapter)?;
                    if matches!(adapter.state_changed(runtime, cursor)?, OwnerControl::Exit) {
                        return Ok(());
                    }
                    continue;
                }
                if let OwnerCommand::Runtime(RuntimeCommand::SteerTurn {
                    command_id,
                    turn_id,
                    input,
                    ..
                }) = &command
                {
                    match runtime.steer_turn_step(
                        command_id.clone(),
                        turn_id.clone(),
                        input.clone(),
                    ) {
                        Ok(()) => adapter.accepted(&metadata)?,
                        Err(error) => adapter.problem(
                            runtime,
                            &guidance_problem_with_command_id(&error, command_id),
                        )?,
                    }
                    settle_terminal_turn_guidance(runtime, adapter)?;
                    match adapter.state_changed(runtime, cursor) {
                        Ok(OwnerControl::Continue) => {}
                        Ok(OwnerControl::Exit) => return Ok(()),
                        Err(error) => return Err(error),
                    }
                    continue;
                }
                let idle_interrupt = matches!(
                    &command,
                    OwnerCommand::Runtime(RuntimeCommand::Interrupt { .. })
                );
                if idle_interrupt {
                    let stopped = runtime.stop_all_background_tasks();
                    if let Err(error) = stopped {
                        adapter.problem(runtime, &session_problem(&error))?;
                        // Reaping can settle the task even if recording the stop failed.
                        if matches!(
                            adapter.state_changed(runtime, runtime.cursor())?,
                            OwnerControl::Exit
                        ) {
                            return Ok(());
                        }
                        continue;
                    }
                }
                if matches!(
                    &command,
                    OwnerCommand::Runtime(RuntimeCommand::StartTurn { .. })
                        | OwnerCommand::Interactive {
                            command: RuntimeCommand::StartTurn { .. },
                            ..
                        }
                        | OwnerCommand::QueuedStart { .. }
                        | OwnerCommand::CapturedStart { .. }
                ) && !turn_in_progress(runtime)
                    && runtime.refresh_mcp_tools()
                {
                    sync_session_tool_directory(runtime, provider).map_err(session_io_error)?;
                }
                let interactive_command_id = match &command {
                    OwnerCommand::Interactive {
                        command: RuntimeCommand::StartTurn { command_id, .. },
                        ..
                    } => Some(command_id.clone()),
                    _ => None,
                };
                if interactive_command_id.is_none() {
                    adapter.accepted(&metadata)?;
                }
                let result = begin_command(runtime, provider, command);
                if let Some(command_id) = interactive_command_id {
                    let outcome = runtime
                        .settle_interactive_input(&command_id, result.as_ref().err())
                        .map_err(session_io_error)?;
                    adapter.interactive_input_settled(runtime, &outcome)?;
                }
                let step = match result {
                    Ok(step) => step,
                    Err(error) => {
                        adapter.problem(runtime, &session_problem(&error))?;
                        if matches!(
                            &error,
                            SessionRuntimeError::Runtime(RuntimeDriverError::Port {
                                boundary: "journal",
                                ..
                            })
                        ) {
                            return Err(session_io_error(error));
                        }
                        None
                    }
                };
                settle_terminal_turn_guidance(runtime, adapter)?;
                let state = adapter.state_changed(runtime, cursor);
                if let Some(step) = step {
                    if drive_dispatches(runtime, provider, adapter, sender, receiver, step, state)?
                    {
                        return Ok(());
                    }
                } else {
                    match state {
                        Ok(OwnerControl::Continue) => {}
                        Ok(OwnerControl::Exit) => return Ok(()),
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }
}

fn settle_reopened_local_shell(runtime: &mut SessionRuntime) -> Result<bool, SessionRuntimeError> {
    let Some(shell) = runtime
        .current_local_shell()
        .filter(|shell| shell.outcome().is_none())
        .map(|shell| shell.started().clone())
    else {
        return Ok(false);
    };
    let command_id = CommandId::new(format!(
        "{}:local-shell-unknown:{}",
        runtime.projection().session_id().as_str(),
        shell.turn_id.as_str()
    ))
    .expect("Session and local shell Turn identity form a non-empty command ID");
    runtime.complete_local_shell(
        command_id,
        LocalShellOutcomeCommittedPayload {
            turn_id: shell.turn_id,
            outcome: EffectOutcome::OutcomeUnknown,
            result: None,
        },
    )?;
    Ok(true)
}

fn settle_reopened_review(runtime: &mut SessionRuntime) -> Result<bool, SessionRuntimeError> {
    let Some(review) = runtime
        .current_review()
        .filter(|review| review.outcome().is_none())
        .map(|review| review.started().turn_id.clone())
    else {
        return Ok(false);
    };
    let command_id = CommandId::new(format!(
        "{}:review-unknown:{}",
        runtime.projection().session_id().as_str(),
        review.as_str()
    ))
    .expect("Session and review Turn identity form a non-empty command ID");
    runtime.complete_local_review(
        command_id,
        ReviewOutcomeCommittedPayload {
            turn_id: review,
            outcome: EffectOutcome::OutcomeUnknown,
            result: None,
        },
    )?;
    Ok(true)
}

fn local_shell_outcome_command_id(runtime: &SessionRuntime, turn_id: &TurnId) -> CommandId {
    CommandId::new(format!(
        "{}:local-shell-outcome:{}",
        runtime.projection().session_id().as_str(),
        turn_id.as_str()
    ))
    .expect("Session and local shell Turn identity form a non-empty outcome command ID")
}

fn drive_local_shell<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    shell: LocalShellStartedPayload,
) -> io::Result<bool> {
    let cancellation = ProcessCancellation::default();
    let output_slot = Arc::new(ProcessLiveSlot::new(ProcessOutputOwner::LocalShell(
        shell.turn_id.clone(),
    )));
    let workspace = runtime.workspace_handle();
    let reference_directories = runtime.reference_directories_handle();
    let process_environment = runtime.process_environment();
    let host_process_environment = runtime.host_process_environment();
    let worker_cancellation = cancellation.clone();
    let output_enabled = adapter.wants_process_output();
    let (completion, disconnected, pending_io_error) = thread::scope(|scope| {
        let done_sender = sender.clone();
        let wake_sender = done_sender.clone();
        let worker_shell = shell.clone();
        let worker_workspace = Arc::clone(&workspace);
        let worker_reference_directories = Arc::clone(&reference_directories);
        let worker_output_slot = Arc::clone(&output_slot);
        scope.spawn(move || {
            let output_callback = move |chunk| {
                if !output_enabled {
                    return;
                }
                worker_output_slot.publish(chunk);
                match wake_sender.try_send(OwnerEvent::ProcessLiveWake) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => unreachable!(
                        "the owner receiver remains connected during local shell execution"
                    ),
                }
            };
            let completion = catch_unwind(AssertUnwindSafe(|| {
                let references = if worker_shell.scope == LocalShellScope::Workspace {
                    worker_reference_directories.as_slice()
                } else {
                    &[]
                };
                crate::tools::execute_local_shell_process(
                    worker_workspace.as_ref(),
                    &worker_shell,
                    references,
                    &worker_cancellation,
                    process_environment,
                    host_process_environment,
                    output_callback,
                )
                .map_err(|error| RuntimePortError::new(error.to_string()))
            }));
            let _ = done_sender.send(OwnerEvent::LocalShellDone {
                turn_id: worker_shell.turn_id,
                completion,
            });
        });

        let mut disconnected = false;
        let mut pending_io_error = None;
        let mut coding_stopped_after_error = false;
        loop {
            if !coding_stopped_after_error && let Some(error) = pending_io_error.take() {
                pending_io_error = Some(cancel_coding_after_owner_error(runtime, error));
                coding_stopped_after_error = true;
            }
            if pending_io_error.is_none()
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                pending_io_error = Some(error);
                disconnected = true;
                cancellation.cancel();
            }
            let event = match receiver.recv() {
                Ok(event) => event,
                Err(_) => {
                    cancellation.cancel();
                    return Err((
                        io::Error::other("local shell owner channel disconnected"),
                        disconnected,
                        pending_io_error,
                    ));
                }
            };
            if pending_io_error.is_none()
                && !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                pending_io_error = Some(error);
                disconnected = true;
                cancellation.cancel();
            }
            match event {
                OwnerEvent::LocalShellDone {
                    turn_id,
                    completion,
                } => {
                    assert_eq!(
                        turn_id, shell.turn_id,
                        "shell completion matches its owner Turn"
                    );
                    present_process_output(
                        adapter,
                        &output_slot,
                        &mut disconnected,
                        &mut pending_io_error,
                    );
                    return Ok((completion, disconnected, pending_io_error));
                }
                OwnerEvent::ProcessLiveWake => {
                    present_process_output(
                        adapter,
                        &output_slot,
                        &mut disconnected,
                        &mut pending_io_error,
                    );
                    if !disconnected {
                        match adapter.state_changed(runtime, runtime.cursor()) {
                            Ok(OwnerControl::Continue) => {}
                            Ok(OwnerControl::Exit) => {
                                disconnected = true;
                                cancellation.cancel();
                            }
                            Err(error) => {
                                pending_io_error.get_or_insert(error);
                                disconnected = true;
                                cancellation.cancel();
                            }
                        }
                    }
                }
                OwnerEvent::Input(input) => match adapter.action(input, runtime) {
                    Ok(OwnerAction::LocalShell { .. }) => {
                        if let Err(error) = adapter.problem(runtime, &command_in_progress_problem())
                        {
                            pending_io_error.get_or_insert(error);
                            disconnected = true;
                            cancellation.cancel();
                        }
                    }
                    Ok(OwnerAction::Command {
                        command: RuntimeCommand::Interrupt { .. },
                        metadata,
                        ..
                    }) => {
                        if let Err(error) = adapter.accepted(&metadata) {
                            pending_io_error.get_or_insert(error);
                            disconnected = true;
                        }
                        cancellation.cancel();
                    }
                    Ok(action) => {
                        if let Err(error) = handle_active_action(
                            runtime,
                            adapter,
                            action,
                            &cancellation,
                            &mut disconnected,
                        ) {
                            pending_io_error.get_or_insert(error);
                            disconnected = true;
                            cancellation.cancel();
                        }
                    }
                    Err(error) => {
                        pending_io_error.get_or_insert(error);
                        disconnected = true;
                        cancellation.cancel();
                    }
                },
                OwnerEvent::Eof => {
                    if let Err(error) = adapter.input_closed(runtime) {
                        pending_io_error.get_or_insert(error);
                    }
                    // EOF does not revoke a locally accepted command. This
                    // matches ordinary accepted Turns in drive_dispatches;
                    // only an explicit Interrupt/Exit cancels the process.
                    disconnected = true;
                }
                OwnerEvent::InputError(error) => {
                    let error = cancel_coding_after_owner_error(runtime, error);
                    pending_io_error.get_or_insert(error);
                    disconnected = true;
                    cancellation.cancel();
                }
                OwnerEvent::CodingChildPromptChanged(_)
                | OwnerEvent::ProviderDone { .. }
                | OwnerEvent::ModelsDone(_)
                | OwnerEvent::ProviderLiveWake
                | OwnerEvent::PermissionReviewDone { .. }
                | OwnerEvent::EffectDone { .. }
                | OwnerEvent::ReviewPreflightDone
                | OwnerEvent::ReviewChildOutput(_)
                | OwnerEvent::ReviewChildDone { .. } => {
                    unreachable!("no unrelated worker runs during a local shell Turn")
                }
            }
        }
    })
    .map_err(|(error, _, _)| error)?;

    let (shell_completion, uncertain_diagnostic) = match completion {
        Ok(Ok(result)) => (Some(result), None),
        Ok(Err(error)) => (None, Some(error.to_string())),
        Err(_) => (None, Some("local shell worker panicked".to_owned())),
    };
    let outcome = shell_completion
        .as_ref()
        .map_or(EffectOutcome::OutcomeUnknown, |(outcome, _)| *outcome);
    let result = shell_completion.map(|(_, result)| result);
    // Always persist the result after joining the child, even if the
    // interface failed while displaying its output.
    let outcome_command_id = local_shell_outcome_command_id(runtime, &shell.turn_id);
    if let Err(error) = runtime.complete_local_shell(
        outcome_command_id,
        LocalShellOutcomeCommittedPayload {
            turn_id: shell.turn_id.clone(),
            outcome,
            result,
        },
    ) {
        let interface = pending_io_error
            .map(|cause| format!(" The interface also failed. {cause}"))
            .unwrap_or_default();
        return Err(io::Error::other(format!(
            "Could not confirm the local shell result. {error}.{interface} Reopen this Session and check what ran before retrying."
        )));
    }
    if let Some(error) = pending_io_error {
        return Err(error);
    }
    if outcome == EffectOutcome::OutcomeUnknown {
        let diagnostic = uncertain_diagnostic
            .as_deref()
            .map(|message| bounded_diagnostic(message, 240))
            .filter(|message| !message.is_empty())
            .map(|message| format!(" Diagnostic: {message}"))
            .unwrap_or_default();
        adapter.problem(
            runtime,
            &InterfaceProblem {
                code: "local_shell.outcome_unknown".to_owned(),
                message: format!(
                    "The local shell process ended without a confirmed result.{diagnostic}"
                ),
                cause_class: InterfaceCauseClass::Recovery,
                remediation:
                    "the command was not rerun; resolve the Session recovery gate before continuing"
                        .to_owned(),
            },
        )?;
    }
    match adapter.state_changed(runtime, runtime.cursor())? {
        OwnerControl::Continue => Ok(disconnected),
        OwnerControl::Exit => Ok(true),
    }
}

fn bounded_diagnostic(message: &str, max_chars: usize) -> String {
    let mut chars = message.chars();
    let mut diagnostic = chars
        .by_ref()
        .take(max_chars)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if chars.next().is_some() {
        diagnostic.push('…');
    }
    diagnostic
}

fn review_preflight_problem(error: impl std::fmt::Display) -> InterfaceProblem {
    InterfaceProblem {
        code: "review.preflight_failed".to_owned(),
        message: error.to_string(),
        cause_class: InterfaceCauseClass::Conflict,
        remediation: "fix the selected Git scope or path and run /review again; no child Provider request was sent".to_owned(),
    }
}

fn review_child_problem(error: impl std::fmt::Display) -> InterfaceProblem {
    InterfaceProblem {
        code: "review.child_failed".to_owned(),
        message: error.to_string(),
        cause_class: InterfaceCauseClass::Recovery,
        remediation: "inspect the retained child Session and the parent review item; an unknown result is never retried automatically".to_owned(),
    }
}

fn review_outcome_command_id(start_command: &CommandId) -> CommandId {
    CommandId::new(format!("{}:outcome", start_command.as_str()))
        .expect("review start command identity forms a non-empty outcome command ID")
}

fn review_preflight_allows_child_start(
    cancel_requested: bool,
    exit_requested: bool,
    cancelled: bool,
) -> bool {
    !cancel_requested && !exit_requested && !cancelled
}

enum ReviewFindingContext {
    Initial,
    Recheck(OriginalReviewFindings),
    UnindexedRecheck,
}

fn review_result(
    review: &ReviewStartedPayload,
    direct: Option<DirectReviewOutcome>,
    detail: Option<&str>,
    finding_context: Option<&ReviewFindingContext>,
    workspace: &ManagedWorkspace,
) -> ToolResult {
    if let Some(direct) = direct {
        let mut child = direct.child;
        let mut content = json!({
            "schema_version": 1,
            "child_session_id": review.child_session_id,
            "model_requests": child.model_requests,
            "tool_calls": child.tool_calls,
            "usage": crate::view::provider_usage_views(&child.usage),
        });
        if child.outcome == EffectOutcome::Applied {
            match finding_context {
                Some(ReviewFindingContext::Initial) => {
                    let answer = direct.full_answer.as_deref().unwrap_or(&child.summary);
                    match crate::review::findings::index(answer, review, direct.coverage.as_ref()) {
                        Ok((findings, missing)) => {
                            if !findings.is_empty() {
                                content["finding_count"] = json!(findings.len());
                                content["findings"] = json!(findings);
                            }
                            if missing > 0 {
                                content["findings_without_evidence"] = json!(missing);
                            }
                        }
                        Err(reason) => content["finding_index_omitted"] = json!(reason),
                    }
                }
                Some(ReviewFindingContext::UnindexedRecheck) => {
                    child.summary = direct.full_answer.unwrap_or(child.summary);
                    if crate::review::findings::suppress_unconfirmed(
                        &mut child.summary,
                        &serde_json::Map::new(),
                    ) {
                        content["unverified_fix"] = json!(true);
                    }
                }
                Some(ReviewFindingContext::Recheck(original)) => {
                    let findings = &original.findings;
                    let mut recheck = json!({
                        "original_ledger_index": original.original_ledger_index,
                        "original_count": findings.len(),
                    });
                    if findings.iter().enumerate().any(|(i, f)| i + 1 != f.number) {
                        recheck["original_ids"] =
                            json!(findings.iter().map(|f| f.number).collect::<Vec<_>>());
                    }
                    // A second disposition can contradict an earlier one past the display limit.
                    let truncated = direct.full_answer.is_some();
                    child.summary = direct.full_answer.unwrap_or(child.summary);
                    let (reported, suppressed) = crate::review::findings::recheck(
                        &mut child.summary,
                        findings,
                        direct.coverage.as_ref(),
                        workspace,
                        matches!(review.scope.as_str(), "staged" | "uncommitted"),
                    );
                    if suppressed {
                        content["unverified_fix"] = json!(true);
                    }
                    if truncated {
                        recheck["truncated"] = json!(true);
                    } else {
                        recheck["reported"] = reported;
                    }
                    content["finding_recheck"] = recheck;
                }
                None => {}
            }
        }
        let (summary, truncated) = crate::research::split_summary(child.summary);
        if truncated.is_some()
            && let Some(recheck) = content
                .get_mut("finding_recheck")
                .and_then(serde_json::Value::as_object_mut)
        {
            recheck.remove("reported");
            recheck.insert("truncated".to_owned(), json!(true));
        }
        content["summary"] = json!(summary);
        if let Some(coverage) = direct.coverage {
            let key = if review.resolved_head.is_some() {
                "historical_file_coverage"
            } else {
                "mutable_patch_coverage"
            };
            content[key] = coverage.comparison;
            if let Some((key, files)) = coverage.files {
                content[key] = files;
            }
        }
        let mut body = content.to_string();
        if body.len() > codepursuit_protocol::MAX_TOOL_RESULT_BYTES
            && let Some(fields) = content.as_object_mut()
            && fields.remove("findings").is_some()
        {
            fields.remove("finding_count");
            fields.insert("finding_index_omitted".to_owned(), json!("The parent result exceeded its size limit. Inspect the child for the full findings."));
            body = content.to_string();
        }
        if body.len() > codepursuit_protocol::MAX_TOOL_RESULT_BYTES {
            content["summary"] = json!(
                "The review exceeded the parent result size limit. Inspect the child Session for the full answer."
            );
            body = content.to_string();
        }
        return ToolResult::json(
            body,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .expect("bounded direct review child facts form valid ToolResult JSON");
    }
    ToolResult::text(
        format!(
            "Direct review child outcome is unknown; inspect child Session {}.{}",
            review.child_session_id.as_str(),
            detail.map_or(String::new(), |detail| format!(" Detail: {detail}"))
        ),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .expect("direct review unknown detail forms a bounded ToolResult")
}

fn apply_session_name<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    command: SessionNameCommand,
) -> io::Result<OwnerControl> {
    let notice = match command {
        SessionNameCommand::Show => match runtime.session_name() {
            Ok(Some(name)) => format!("Session name: {name}. Use /rename NAME or /rename --clear."),
            Ok(None) => "Session has no name. Use /rename NAME or /rename --clear.".to_owned(),
            Err(error) => format!("Could not read Session name: {error}"),
        },
        SessionNameCommand::Set(name) => match runtime.set_session_name(name.as_deref()) {
            Ok(()) => match name {
                Some(name) => format!("Session name set: {}", name.trim()),
                None => "Session name cleared.".to_owned(),
            },
            Err(error) => format!("Could not change Session name: {error}"),
        },
    };
    adapter.session_name_notice(runtime, &notice)
}

fn handle_review_input<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    input: A::Input,
    cancellation: &ProcessCancellation,
    cancel_requested: &mut bool,
    exit_requested: &mut bool,
) -> io::Result<()> {
    match adapter.action(input, runtime)? {
        OwnerAction::Ignore => {}
        OwnerAction::RenameSession { command } => {
            if matches!(
                apply_session_name(runtime, adapter, command)?,
                OwnerControl::Exit
            ) {
                *exit_requested = true;
                cancellation.cancel();
            }
        }
        OwnerAction::ListPermissionRules => {
            if matches!(
                adapter.permission_rules_changed(runtime, None)?,
                OwnerControl::Exit
            ) {
                *exit_requested = true;
                cancellation.cancel();
            }
        }
        OwnerAction::RevokePermissionRule { id } => {
            let notice = revoke_permission_rule_notice(runtime, id.as_deref());
            if matches!(
                adapter.permission_rules_changed(runtime, Some(&notice))?,
                OwnerControl::Exit
            ) {
                *exit_requested = true;
                cancellation.cancel();
            }
        }
        OwnerAction::Exit => {
            *exit_requested = true;
            cancellation.cancel();
        }
        OwnerAction::ExitWithoutSaving => {
            if discard_owner_input(runtime, adapter)? {
                *exit_requested = true;
                cancellation.cancel();
            }
        }
        OwnerAction::Command {
            command: RuntimeCommand::Interrupt { .. },
            metadata,
            ..
        } => {
            adapter.accepted(&metadata)?;
            *cancel_requested = true;
            cancellation.cancel();
        }
        OwnerAction::QueuedStart { .. } | OwnerAction::CapturedStart { .. } => {
            adapter.problem(runtime, &command_in_progress_problem())?;
        }
        OwnerAction::InteractiveCommand { command, .. } => {
            settle_unstarted_interactive(runtime, adapter, &command)?;
            adapter.problem(runtime, &command_in_progress_problem())?;
        }
        OwnerAction::CodingChildResponse { response } => {
            if !route_background_coding_response(runtime, adapter, &response)? {
                adapter
                    .coding_child_prompt_changed(runtime, CodingChildPromptUpdate::StaleResponse)?;
            }
        }
        OwnerAction::DirectReview { .. }
        | OwnerAction::Command { .. }
        | OwnerAction::Compact { .. }
        | OwnerAction::AllowTurnEdits { .. }
        | OwnerAction::AllowRepeatedMcpCall { .. }
        | OwnerAction::SwitchSession { .. }
        | OwnerAction::ApplyConfiguration
        | OwnerAction::SelectProject
        | OwnerAction::SetPermissionMode { .. }
        | OwnerAction::SetCollaborationMode { .. }
        | OwnerAction::McpReload { .. }
        | OwnerAction::SelectModel { .. }
        | OwnerAction::SelectLanguage { .. }
        | OwnerAction::Checkpoint { .. }
        | OwnerAction::RewindPreview { .. }
        | OwnerAction::RewindApply { .. }
        | OwnerAction::ListModels
        | OwnerAction::CancelModelDiscovery
        | OwnerAction::LocalShell { .. } => {
            adapter.problem(runtime, &command_in_progress_problem())?;
        }
    }
    Ok(())
}

fn run_review_preflight<A: OwnerAdapter, T: Send>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    query: impl FnOnce(&ProcessCancellation) -> io::Result<T> + Send,
) -> io::Result<ControlFlow<bool, T>> {
    let cancellation = ProcessCancellation::default();
    let worker_cancellation = cancellation.clone();
    let preflight = thread::scope(|threads| {
        let done_sender = sender.clone();
        let worker = threads.spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| query(&worker_cancellation)))
                .unwrap_or_else(|_| Err(io::Error::other("review Git preflight worker panicked")));
            // Wake the owner even on a query panic. The scoped handle carries the typed result.
            let _ = done_sender.send(OwnerEvent::ReviewPreflightDone);
            result
        });
        let mut exit_requested = false;
        let mut cancel_requested = false;
        let mut pending_error = None;
        let mut coding_stopped_after_error = false;
        loop {
            if !coding_stopped_after_error && let Some(error) = pending_error.take() {
                pending_error = Some(cancel_coding_after_owner_error(runtime, error));
                coding_stopped_after_error = true;
            }
            if pending_error.is_none()
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                pending_error = Some(error);
                exit_requested = true;
                cancellation.cancel();
            }
            let event = receiver
                .recv()
                .map_err(|_| io::Error::other("review owner channel disconnected"))?;
            if pending_error.is_none()
                && !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                pending_error = Some(error);
                exit_requested = true;
                cancellation.cancel();
            }
            match event {
                OwnerEvent::ReviewPreflightDone => {
                    let result = worker
                        .join()
                        .expect("review preflight signalled completion");
                    if let Some(error) = pending_error {
                        return Err(error);
                    }
                    if exit_requested {
                        adapter.review_preflight_cancelled(runtime)?;
                        return Ok(None);
                    }
                    if !review_preflight_allows_child_start(
                        cancel_requested,
                        exit_requested,
                        cancellation.is_cancelled(),
                    ) {
                        return Ok(Some(Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "review preflight cancelled",
                        ))));
                    }
                    return Ok(Some(result));
                }
                OwnerEvent::Input(input) => {
                    if let Err(error) = handle_review_input(
                        runtime,
                        adapter,
                        input,
                        &cancellation,
                        &mut cancel_requested,
                        &mut exit_requested,
                    ) {
                        pending_error.get_or_insert(error);
                        exit_requested = true;
                        cancellation.cancel();
                    }
                }
                OwnerEvent::Eof => {
                    adapter.input_closed(runtime)?;
                    exit_requested = true;
                    cancellation.cancel();
                }
                OwnerEvent::InputError(error) => {
                    let error = cancel_coding_after_owner_error(runtime, error);
                    pending_error.get_or_insert(error);
                    exit_requested = true;
                    cancellation.cancel();
                }
                OwnerEvent::ProcessLiveWake => {
                    if matches!(
                        adapter.state_changed(runtime, runtime.cursor())?,
                        OwnerControl::Exit
                    ) {
                        exit_requested = true;
                        cancellation.cancel();
                    }
                }
                OwnerEvent::ReviewChildOutput(_)
                | OwnerEvent::CodingChildPromptChanged(_)
                | OwnerEvent::ReviewChildDone { .. }
                | OwnerEvent::ProviderDone { .. }
                | OwnerEvent::ModelsDone(_)
                | OwnerEvent::ProviderLiveWake
                | OwnerEvent::PermissionReviewDone { .. }
                | OwnerEvent::EffectDone { .. }
                | OwnerEvent::LocalShellDone { .. } => {
                    unreachable!("no child dispatch runs during review preflight")
                }
            }
        }
    })?;
    let Some(preflight) = preflight else {
        let _ = adapter.review_finished_without_child(runtime)?;
        return Ok(ControlFlow::Break(true));
    };
    match preflight {
        Ok(prepared) => Ok(ControlFlow::Continue(prepared)),
        Err(error) => {
            if error.kind() == io::ErrorKind::Interrupted {
                adapter.review_preflight_cancelled(runtime)?;
            } else {
                adapter.problem(runtime, &review_preflight_problem(error))?;
            }
            Ok(ControlFlow::Break(matches!(
                adapter.review_finished_without_child(runtime)?,
                OwnerControl::Exit
            )))
        }
    }
}

fn review_workspace<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    request: &DirectReviewRequest,
    workspace_id: &codepursuit_protocol::WorkspaceId,
) -> io::Result<ControlFlow<bool, Arc<ManagedWorkspace>>> {
    let Some(workspace) = runtime.workspace_handle_by_id(workspace_id) else {
        adapter.problem(
            runtime,
            &review_preflight_problem(format!(
                "Workspace ID is not available: {}",
                workspace_id.as_str()
            )),
        )?;
        return Ok(ControlFlow::Break(matches!(
            adapter.review_finished_without_child(runtime)?,
            OwnerControl::Exit
        )));
    };
    adapter.review_preflight_started(runtime, request)?;
    Ok(ControlFlow::Continue(workspace))
}

enum DirectReviewPlan<'a> {
    New(&'a ParsedReviewCommand),
    Continue(ReviewStartedPayload, &'a str),
    Status(ReviewStartedPayload),
    Recheck(
        ReviewStartedPayload,
        ReviewScope,
        Option<&'a str>,
        Option<OriginalReviewFindings>,
    ),
}

fn direct_review_plan<'a>(
    runtime: &SessionRuntime,
    selection: &'a ReviewSelection,
) -> Result<(codepursuit_protocol::WorkspaceId, DirectReviewPlan<'a>), &'static str> {
    match selection {
        ReviewSelection::New(command) => Ok((
            command
                .workspace_id
                .clone()
                .unwrap_or_else(|| runtime.workspace_handle().binding().workspace_id().clone()),
            DirectReviewPlan::New(command),
        )),
        ReviewSelection::Continue {
            child_session_id,
            focus,
        } => {
            let original = runtime.original_direct_review(child_session_id)?;
            if original.resolved_head.is_none()
                && !crate::review::manifest::uses_manifest(&original.task)
            {
                return Err("only commit and branch reviews have fixed endpoints for continuation");
            }
            Ok((
                original.workspace_id.clone(),
                DirectReviewPlan::Continue(original.clone(), focus),
            ))
        }
        ReviewSelection::Status { child_session_id } => {
            let original = runtime.original_direct_review(child_session_id)?;
            Ok((
                original.workspace_id.clone(),
                DirectReviewPlan::Status(original.clone()),
            ))
        }
        ReviewSelection::Recheck {
            child_session_id,
            focus,
        } => {
            let (original, original_findings) =
                runtime.original_direct_review_with_findings(child_session_id)?;
            let scope = match original.scope.as_str() {
                "worktree" => ChangeScope::Worktree.into(),
                "staged" => ChangeScope::Staged.into(),
                "uncommitted" => ReviewScope::Uncommitted,
                "base" => ChangeScope::Base(
                    original
                        .resolved_base
                        .clone()
                        .ok_or("the original review has no resolved base commit")?,
                )
                .into(),
                "branch" => {
                    return Err(
                        "recheck requires a local review. Use /review --status CHILD_ID to check branch refs, /review --continue CHILD_ID FOCUS to revisit the saved comparison, or /review --branch to review the current commits",
                    );
                }
                _ => {
                    return Err(
                        "recheck requires a worktree, staged, uncommitted, or local base review; use /review --continue for a fixed commit",
                    );
                }
            };
            Ok((
                original.workspace_id.clone(),
                DirectReviewPlan::Recheck(
                    original.clone(),
                    scope,
                    focus.as_deref(),
                    original_findings,
                ),
            ))
        }
    }
}

fn drive_direct_review<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    request: DirectReviewRequest,
) -> io::Result<bool> {
    enum ReviewInput {
        New(PreparedReview),
        FollowUp {
            original: ReviewStartedPayload,
            task: String,
            target: String,
            original_findings: Option<OriginalReviewFindings>,
        },
    }

    let (workspace_id, plan) = match direct_review_plan(runtime, &request.selection) {
        Ok(plan) => plan,
        Err(message) => {
            adapter.problem(runtime, &review_preflight_problem(message))?;
            return Ok(matches!(
                adapter.review_finished_without_child(runtime)?,
                OwnerControl::Exit
            ));
        }
    };
    let workspace = match review_workspace(runtime, adapter, &request, &workspace_id)? {
        ControlFlow::Break(exit) => return Ok(exit),
        ControlFlow::Continue(workspace) => workspace,
    };
    let (input, manifest) = match plan {
        DirectReviewPlan::New(command) => {
            let (prepared, manifest) =
                match run_review_preflight(runtime, adapter, sender, receiver, |cancel| {
                    let listings = list_review_changes(&workspace, &command.scope, cancel)?;
                    let prepared =
                        listings.prepare(command.path.as_deref(), command.focus.as_deref())?;
                    let manifest = listings.manifest(
                        &prepared.task,
                        &workspace,
                        &prepared.selected_paths,
                        cancel,
                    )?;
                    Ok((prepared, manifest))
                })? {
                    ControlFlow::Break(exit) => return Ok(exit),
                    ControlFlow::Continue(prepared) => prepared,
                };
            if prepared.selected_paths.is_empty() {
                adapter.review_empty(runtime, &prepared)?;
                return Ok(matches!(
                    adapter.review_finished_without_child(runtime)?,
                    OwnerControl::Exit
                ));
            }
            (ReviewInput::New(prepared), manifest)
        }
        DirectReviewPlan::Status(original) => {
            let status = match run_review_preflight(runtime, adapter, sender, receiver, |cancel| {
                crate::review::branch_review_status(&workspace, &original, cancel)
            })? {
                ControlFlow::Break(exit) => return Ok(exit),
                ControlFlow::Continue(status) => status,
            };
            adapter.review_branch_status(runtime, &status)?;
            return Ok(matches!(
                adapter.review_finished_without_child(runtime)?,
                OwnerControl::Exit
            ));
        }
        DirectReviewPlan::Continue(original, focus) => {
            let mut task = focus.to_owned();
            let mut manifest = None;
            if original.scope == "uncommitted" {
                (task, manifest) =
                    match run_review_preflight(runtime, adapter, sender, receiver, |cancel| {
                        let listings =
                            list_review_changes(&workspace, &ReviewScope::Uncommitted, cancel)?;
                        let task = crate::review::manifest::task(
                            &original.workspace_id,
                            &original.target,
                            &crate::review::manifest::arguments(&original.task)?,
                            focus,
                            false,
                        )?;
                        let manifest = listings.manifest(
                            &task,
                            &workspace,
                            &original.selected_paths,
                            cancel,
                        )?;
                        Ok((task, manifest))
                    })? {
                        ControlFlow::Break(exit) => return Ok(exit),
                        ControlFlow::Continue(prepared) => prepared,
                    };
            }
            (
                ReviewInput::FollowUp {
                    target: original.target.clone(),
                    original,
                    task,
                    original_findings: None,
                },
                manifest,
            )
        }
        DirectReviewPlan::Recheck(original, scope, focus, original_findings) => {
            let (task, manifest) =
                match run_review_preflight(runtime, adapter, sender, receiver, |cancel| {
                    let listings = list_review_changes(&workspace, &scope, cancel)?;
                    let task = listings.prepare_recheck(&original, focus)?;
                    let manifest =
                        listings.manifest(&task, &workspace, &original.selected_paths, cancel)?;
                    Ok((task, manifest))
                })? {
                    ControlFlow::Break(exit) => return Ok(exit),
                    ControlFlow::Continue(task) => task,
                };
            (
                ReviewInput::FollowUp {
                    target: format!("Recheck · {}", original.target),
                    original,
                    task,
                    original_findings,
                },
                manifest,
            )
        }
    };
    let Some(registry) = runtime.research_registry_handle() else {
        adapter.problem(
            runtime,
            &review_preflight_problem("the read-only research Provider factory is unavailable"),
        )?;
        return Ok(matches!(
            adapter.review_finished_without_child(runtime)?,
            OwnerControl::Exit
        ));
    };
    let (review, original, untracked_paths, finding_context) = match input {
        ReviewInput::FollowUp {
            original,
            task,
            target,
            original_findings,
        } => {
            let findings = original_findings
                .map(ReviewFindingContext::Recheck)
                .or_else(|| {
                    (original.resolved_head.is_none() && target != original.target)
                        .then_some(ReviewFindingContext::UnindexedRecheck)
                });
            let next = ReviewStartedPayload {
                turn_id: request.turn_id.clone(),
                task,
                target,
                ..original.clone()
            };
            (next, Some(original), Vec::new(), findings)
        }
        ReviewInput::New(prepared) => {
            let findings = matches!(
                prepared.scope.as_str(),
                "worktree" | "staged" | "uncommitted" | "base"
            )
            .then_some(ReviewFindingContext::Initial);
            let child_session_id = registry.direct_child_id(&request.turn_id, &prepared.task);
            let target = runtime.current_descriptor().provider_target();
            let review = ReviewStartedPayload {
                turn_id: request.turn_id.clone(),
                workspace_id: prepared.workspace_id,
                target: prepared.target,
                task: prepared.task,
                scope: prepared.scope,
                resolved_base: prepared.resolved_base,
                resolved_head: prepared.resolved_head,
                branch: prepared.branch,
                selected_paths: prepared.selected_paths,
                child_session_id,
                provider: target.provider_kind().as_str().to_owned(),
                model: target.model().as_str().to_owned(),
            };
            (review, None, prepared.untracked_paths, findings)
        }
    };
    runtime
        .start_local_review(request.command_id.clone(), review.clone())
        .map_err(session_io_error)?;
    adapter.review_started(runtime, &review)?;
    if matches!(
        adapter.state_changed(runtime, runtime.cursor())?,
        OwnerControl::Exit
    ) {
        return Ok(true);
    }

    let cancellation = ProcessCancellation::default();
    let goal_meter = runtime.goal_meter_binding().map_err(session_io_error)?;
    let goal_metered = goal_meter.is_some();
    let worker_cancellation = cancellation.clone();
    let output_sender = sender.clone();
    let original_finding_headers = match finding_context.as_ref() {
        Some(ReviewFindingContext::Recheck(original)) => original
            .findings
            .iter()
            .map(|f| f.header.clone())
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let child = thread::scope(|scope| {
        let workspace = &workspace;
        let done_sender = sender.clone();
        let child_review = review.clone();
        let child_registry = registry;
        let worker_goal_meter = goal_meter;
        let emit = Arc::new(move |output: ProcessOutputChunk| {
            let _ = output_sender.try_send(OwnerEvent::ReviewChildOutput(output));
        });
        scope.spawn(move || {
            let completion = catch_unwind(AssertUnwindSafe(|| match original.as_ref() {
                Some(start) => child_registry.execute_direct_follow_up(
                    start,
                    &child_review,
                    &original_finding_headers,
                    manifest,
                    workspace.as_ref(),
                    worker_cancellation,
                    emit,
                    worker_goal_meter,
                ),
                None => child_registry.execute_direct(
                    &child_review,
                    &untracked_paths,
                    manifest,
                    workspace.as_ref(),
                    worker_cancellation,
                    emit,
                    worker_goal_meter,
                ),
            }));
            let _ = done_sender.send(OwnerEvent::ReviewChildDone { completion });
        });
        let mut exit_requested = false;
        let mut cancel_requested = false;
        let mut pending_error = None;
        let mut coding_stopped_after_error = false;
        loop {
            if !coding_stopped_after_error && let Some(error) = pending_error.take() {
                pending_error = Some(cancel_coding_after_owner_error(runtime, error));
                coding_stopped_after_error = true;
            }
            if pending_error.is_none()
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                pending_error = Some(error);
                exit_requested = true;
                cancellation.cancel();
            }
            let event = receiver
                .recv()
                .map_err(|_| io::Error::other("review owner channel disconnected"))?;
            if pending_error.is_none()
                && !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                pending_error = Some(error);
                exit_requested = true;
                cancellation.cancel();
            }
            match event {
                OwnerEvent::ReviewChildDone { completion, .. } => {
                    let result = match completion {
                        Ok(result) => result,
                        Err(_) => Err(RuntimePortError::new(
                            "direct review child worker panicked; outcome is unknown",
                        )),
                    };
                    if let Some(error) = pending_error {
                        return Err(error);
                    }
                    return Ok((result, exit_requested));
                }
                OwnerEvent::ReviewChildOutput(output) => {
                    if !exit_requested && let Err(error) = adapter.review_output(output) {
                        pending_error.get_or_insert(error);
                        exit_requested = true;
                        cancellation.cancel();
                    }
                }
                OwnerEvent::Input(input) => {
                    if let Err(error) = handle_review_input(
                        runtime,
                        adapter,
                        input,
                        &cancellation,
                        &mut cancel_requested,
                        &mut exit_requested,
                    ) {
                        pending_error.get_or_insert(error);
                        exit_requested = true;
                        cancellation.cancel();
                    }
                }
                OwnerEvent::Eof => {
                    adapter.input_closed(runtime)?;
                    exit_requested = true;
                    cancellation.cancel();
                }
                OwnerEvent::InputError(error) => {
                    let error = cancel_coding_after_owner_error(runtime, error);
                    pending_error.get_or_insert(error);
                    exit_requested = true;
                    cancellation.cancel();
                }
                OwnerEvent::ProcessLiveWake => {
                    if matches!(
                        adapter.state_changed(runtime, runtime.cursor())?,
                        OwnerControl::Exit
                    ) {
                        exit_requested = true;
                        cancellation.cancel();
                    }
                }
                OwnerEvent::ReviewPreflightDone
                | OwnerEvent::CodingChildPromptChanged(_)
                | OwnerEvent::ProviderDone { .. }
                | OwnerEvent::ModelsDone(_)
                | OwnerEvent::ProviderLiveWake
                | OwnerEvent::PermissionReviewDone { .. }
                | OwnerEvent::EffectDone { .. }
                | OwnerEvent::LocalShellDone { .. } => {
                    unreachable!("no unrelated worker runs during a direct review child")
                }
            }
        }
    })?;
    let (child_result, exit_requested) = child;
    if goal_metered {
        runtime.refresh_goal_context().map_err(session_io_error)?;
    }
    let (outcome, result) = match child_result {
        Ok(direct) => {
            let outcome = direct.child.outcome;
            let result = review_result(
                &review,
                Some(direct),
                None,
                finding_context.as_ref(),
                &workspace,
            );
            (outcome, result)
        }
        Err(error) => {
            adapter.problem(runtime, &review_child_problem(error.detail()))?;
            (
                EffectOutcome::OutcomeUnknown,
                review_result(
                    &review,
                    None,
                    Some("the child Provider completion was not observed"),
                    finding_context.as_ref(),
                    &workspace,
                ),
            )
        }
    };
    pause_goal_after_direct_review(runtime, goal_metered, outcome).map_err(session_io_error)?;
    let outcome_payload = ReviewOutcomeCommittedPayload {
        turn_id: review.turn_id.clone(),
        outcome,
        result: Some(result),
    };
    if let Err(error) = runtime.complete_local_review(
        review_outcome_command_id(&request.command_id),
        outcome_payload.clone(),
    ) {
        adapter.problem(runtime, &review_child_problem(error))?;
        return Ok(true);
    }
    adapter.review_completed(runtime, &outcome_payload)?;
    if matches!(
        adapter.state_changed(runtime, runtime.cursor())?,
        OwnerControl::Exit
    ) {
        return Ok(true);
    }
    Ok(exit_requested)
}

fn pause_goal_after_direct_review(
    runtime: &mut SessionRuntime,
    goal_metered: bool,
    outcome: EffectOutcome,
) -> Result<(), SessionRuntimeError> {
    if goal_metered && outcome != EffectOutcome::Applied {
        runtime.pause_goal(
            "Goal-bound direct review did not complete successfully; inspect its outcome before resuming",
        )?;
    }
    Ok(())
}

fn load_models<P: CancellableProviderPort, A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
) -> io::Result<bool> {
    adapter.models_loading()?;
    let cancellation = provider.prepare_dispatch();
    thread::scope(|scope| {
        let sender = sender.clone();
        scope.spawn(move || {
            let result = run_dispatch_worker(|| provider.list_models());
            sender
                .send(OwnerEvent::ModelsDone(result))
                .expect("model-list owner remains connected");
        });
        let mut exit = false;
        let mut input_error = None;
        let mut cancelled = false;
        let mut coding_stopped_after_error = false;
        loop {
            if !coding_stopped_after_error && let Some(error) = input_error.take() {
                input_error = Some(cancel_coding_after_owner_error(runtime, error));
                coding_stopped_after_error = true;
            }
            if input_error.is_none()
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                input_error = Some(error);
                exit = true;
                cancellation.cancel();
            }
            let event = receiver
                .recv()
                .expect("model-list sender remains connected");
            if input_error.is_none()
                && !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                input_error = Some(error);
                exit = true;
                cancellation.cancel();
            }
            if matches!(&event, OwnerEvent::ProcessLiveWake) {
                if matches!(
                    adapter.state_changed(runtime, runtime.cursor())?,
                    OwnerControl::Exit
                ) {
                    exit = true;
                    cancellation.cancel();
                }
                continue;
            }
            if let OwnerEvent::ModelsDone(result) = event {
                let result = resume_dispatch_worker(result);
                if let Some(error) = input_error {
                    return Err(error);
                }
                if exit {
                    return Ok(true);
                }
                adapter.models_finished()?;
                if cancelled {
                    adapter.models_aborted(runtime, true)?;
                    return Ok(false);
                }
                return match result {
                    Ok(models) => {
                        runtime.observe_model_directory(models.clone());
                        adapter
                            .models_loaded(runtime, models)
                            .map(|control| matches!(control, OwnerControl::Exit))
                    }
                    Err(error) => {
                        adapter.models_aborted(runtime, false)?;
                        adapter.problem(runtime, &InterfaceProblem {
                            code: "provider.model_discovery".to_owned(),
                            message: error.to_string(),
                            cause_class: InterfaceCauseClass::Conflict,
                            remediation: "conversation and settings are unchanged; check API access or use /model MODEL_ID directly".to_owned(),
                        })?;
                        Ok(false)
                    }
                };
            }
            let result = match event {
                OwnerEvent::Eof => {
                    exit = true;
                    adapter.input_closed(runtime)
                }
                OwnerEvent::InputError(error) => {
                    Err(cancel_coding_after_owner_error(runtime, error))
                }
                OwnerEvent::CodingChildPromptChanged(_) => adapter
                    .coding_child_prompt_changed(runtime, CodingChildPromptUpdate::changed(None)),
                OwnerEvent::Input(input) if !exit && input_error.is_none() => adapter
                    .action(input, runtime)
                    .and_then(|action| match action {
                        OwnerAction::Exit => {
                            exit = true;
                            Ok(())
                        }
                        OwnerAction::ExitWithoutSaving => {
                            if discard_owner_input(runtime, adapter)? {
                                exit = true;
                            }
                            Ok(())
                        }
                        OwnerAction::Ignore => Ok(()),
                        OwnerAction::CodingChildResponse { response } => {
                            if !route_background_coding_response(runtime, adapter, &response)? {
                                adapter.coding_child_prompt_changed(
                                    runtime,
                                    CodingChildPromptUpdate::StaleResponse,
                                )?;
                            }
                            Ok(())
                        }
                        OwnerAction::CancelModelDiscovery
                        | OwnerAction::Command {
                            command: RuntimeCommand::Interrupt { .. },
                            ..
                        } => {
                            cancelled = true;
                            cancellation.cancel();
                            Ok(())
                        }
                        OwnerAction::InteractiveCommand { command, .. } => {
                            settle_unstarted_interactive(runtime, adapter, &command)?;
                            adapter.problem(runtime, &command_in_progress_problem())
                        }
                        _ => adapter.problem(runtime, &command_in_progress_problem()),
                    }),
                OwnerEvent::Input(_) => Ok(()),
                _ => unreachable!("no generation or effect worker runs during model discovery"),
            };
            if let Err(error) = result {
                input_error.get_or_insert(error);
            }
            if exit || input_error.is_some() {
                cancellation.cancel();
            }
        }
    })
}

fn begin_command(
    runtime: &mut SessionRuntime,
    provider: &mut dyn ProviderPort,
    command: OwnerCommand,
) -> Result<Option<RuntimeStep>, SessionRuntimeError> {
    let command = match command {
        OwnerCommand::Runtime(command) => command,
        OwnerCommand::Interactive { command, source } => {
            return match command {
                RuntimeCommand::StartTurn {
                    command_id,
                    turn_id,
                    input,
                    attachments,
                    ..
                } => runtime
                    .start_turn_step_with_consumption(
                        command_id,
                        turn_id,
                        input,
                        attachments,
                        source,
                    )
                    .map(Some),
                RuntimeCommand::SteerTurn {
                    command_id,
                    turn_id,
                    input,
                    ..
                } => runtime
                    .steer_turn_step_with_consumption(command_id, turn_id, input, source)
                    .map(|()| None),
                _ => unreachable!("interactive input reservations carry StartTurn or SteerTurn"),
            };
        }
        OwnerCommand::QueuedStart { command, queue_id } => {
            let RuntimeCommand::StartTurn {
                command_id,
                turn_id,
                ..
            } = command
            else {
                unreachable!("a queued owner action must carry StartTurn")
            };
            return runtime
                .start_queued_turn_step(command_id, turn_id, queue_id)
                .map(Some);
        }
        OwnerCommand::CapturedStart {
            command_id,
            turn_id,
            input,
        } => {
            return runtime
                .start_captured_turn_step(command_id, turn_id, input, None)
                .map(Some);
        }
        OwnerCommand::Compact { command_id, focus } => {
            return runtime.compact_context_step(command_id, focus).map(Some);
        }
        OwnerCommand::AllowTurnEdits { command_id } => {
            return runtime.allow_turn_edits_step(command_id).map(Some);
        }
        OwnerCommand::AllowRepeatedMcpCall {
            command_id,
            session_id,
            approval_id,
            intent_digest,
        } => {
            return runtime
                .allow_repeated_mcp_call_step(command_id, session_id, approval_id, intent_digest)
                .map(Some);
        }
    };
    match command {
        RuntimeCommand::Observe { .. } => Ok(None),
        RuntimeCommand::StartTurn {
            command_id,
            turn_id,
            input,
            attachments,
            ..
        } => runtime
            .start_turn_step(command_id, turn_id, input, attachments)
            .map(Some),
        RuntimeCommand::SteerTurn {
            command_id,
            turn_id,
            input,
            ..
        } => runtime
            .steer_turn_step(command_id, turn_id, input)
            .map(|()| None),
        RuntimeCommand::Interrupt { command_id, .. } => {
            runtime.interrupt_idle(command_id, provider).map(|()| None)
        }
        RuntimeCommand::Approval {
            command_id,
            approval_id,
            intent_digest,
            decision,
            rejection_note,
            ..
        } => runtime
            .approval_step(
                command_id,
                approval_id,
                intent_digest,
                decision,
                rejection_note,
            )
            .map(Some),
        RuntimeCommand::UserResponse {
            command_id,
            tool_call_id,
            intent_digest,
            answer,
            ..
        } => runtime
            .user_response_step(command_id, tool_call_id, intent_digest, answer)
            .map(Some),
    }
}

fn drive_dispatches<P, A>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    mut step: RuntimeStep,
    initial_state: io::Result<OwnerControl>,
) -> io::Result<bool>
where
    P: CancellableProviderPort,
    A: OwnerAdapter,
{
    let (mut disconnected, mut pending_io_error, mut stop_provider_successor) = match initial_state
    {
        Ok(OwnerControl::Continue) => (false, None, false),
        Ok(OwnerControl::Exit) => (true, None, true),
        Err(error) => (true, Some(error), true),
    };
    let mut emitted_cursor = runtime.cursor();
    loop {
        if let Some(error) = pending_io_error.take() {
            pending_io_error = Some(cancel_coding_after_owner_error(runtime, error));
        }
        if sync_goal_tool_directory_if_needed(runtime, provider).map_err(session_io_error)? {
            match adapter.state_changed(runtime, emitted_cursor) {
                Ok(OwnerControl::Continue) => emitted_cursor = runtime.cursor(),
                Ok(OwnerControl::Exit) => return Ok(true),
                Err(error) => return Err(error),
            }
        }
        let background_changed = runtime
            .reconcile_background_tasks_with_changes()
            .map_err(|error| io::Error::other(error.to_string()))?;
        if pending_io_error.is_none() {
            let presentation =
                present_background_coding_prompt_updates(runtime, adapter).and_then(|()| {
                    if background_changed {
                        adapter.state_changed(runtime, emitted_cursor)
                    } else {
                        Ok(OwnerControl::Continue)
                    }
                });
            match presentation {
                Ok(OwnerControl::Continue) => emitted_cursor = runtime.cursor(),
                control => {
                    let settlement = interrupt_undispatched_step(runtime, step);
                    return match (control, settlement) {
                        (Ok(OwnerControl::Exit), Ok(())) => Ok(true),
                        (Ok(OwnerControl::Exit), Err(error)) => Err(error),
                        (Err(error), Ok(())) => Err(error),
                        (Err(error), Err(settlement_error)) => Err(io::Error::new(
                            error.kind(),
                            format!(
                                "{error}; failed to settle undispatched work: {settlement_error}"
                            ),
                        )),
                        (Ok(OwnerControl::Continue), _) => unreachable!(),
                    };
                }
            }
        }
        let unknown_blocks_dispatch = match &step {
            RuntimeStep::Blocked(_) => false,
            RuntimeStep::ProviderDispatch { .. } => true,
            RuntimeStep::ParallelEffectDispatch(_) => true,
            RuntimeStep::EffectDispatch(dispatch) => !matches!(
                dispatch.request().intent().normalized_operation(),
                PROCESS_TASK_STATUS_OPERATION
                    | PROCESS_TASK_OUTPUT_OPERATION
                    | PROCESS_TASK_STOP_OPERATION
            ),
        };
        if runtime
            .has_unknown_background_processes()
            .map_err(|error| io::Error::other(error.to_string()))?
            && unknown_blocks_dispatch
        {
            adapter.problem(runtime, &background_process_recovery_problem())?;
            return Ok(disconnected);
        }
        let coding_blocks_dispatch = match &step {
            RuntimeStep::Blocked(_) => false,
            RuntimeStep::ProviderDispatch { .. } | RuntimeStep::ParallelEffectDispatch(_) => true,
            RuntimeStep::EffectDispatch(dispatch) => !matches!(
                dispatch.request().intent().normalized_operation(),
                PROCESS_TASK_STATUS_OPERATION
                    | PROCESS_TASK_OUTPUT_OPERATION
                    | PROCESS_TASK_STOP_OPERATION
                    | crate::coding_child::CODING_OUTPUT_READ_OPERATION
                    | crate::coding_child::CODING_CHECK_READ_OPERATION
                    | crate::coding_child::CODING_STATUS_OPERATION
                    | crate::coding_child::CODING_WAIT_OPERATION
                    | crate::coding_child::CODING_STOP_OPERATION
                    | crate::coding_child::CODING_RELEASE_OPERATION
            ),
        };
        if coding_blocks_dispatch
            && let Some(barrier) = runtime
                .background_coding_dispatch_barrier()
                .map_err(session_io_error)?
        {
            adapter.problem(runtime, &background_coding_recovery_problem(&barrier))?;
            interrupt_undispatched_step(runtime, step)?;
            return Ok(disconnected);
        }
        step = match step {
            RuntimeStep::ParallelEffectDispatch(dispatches) => drive_parallel_effect_batch(
                runtime,
                adapter,
                sender,
                receiver,
                dispatches,
                &mut disconnected,
                &mut pending_io_error,
            )?,
            RuntimeStep::Blocked(RuntimeProgress::ProviderRetryPending { attempt_id, advice }) => {
                drive_provider_retry(
                    runtime,
                    provider,
                    adapter,
                    receiver,
                    attempt_id,
                    advice,
                    &mut emitted_cursor,
                    &mut disconnected,
                    &mut pending_io_error,
                    stop_provider_successor,
                )?
            }
            RuntimeStep::Blocked(RuntimeProgress::ProviderContinuationPending {
                checkpoint_attempt_id,
            }) => drive_provider_continuation(
                runtime,
                provider,
                adapter,
                receiver,
                checkpoint_attempt_id,
                &mut disconnected,
                &mut pending_io_error,
                stop_provider_successor,
            )?,
            RuntimeStep::Blocked(progress) => 'blocked: {
                let request = match runtime.prepare_auto_review() {
                    AutoReviewPreparation::NotEligible => {
                        settle_terminal_turn_guidance(runtime, adapter)?;
                        return match pending_io_error {
                            Some(error) => Err(error),
                            None => Ok(disconnected),
                        };
                    }
                    AutoReviewPreparation::ManualRequired => {
                        if let Some(reason) = runtime.take_permission_review_reason() {
                            adapter.problem(runtime, &permission_review_problem(&reason))?;
                        }
                        break 'blocked RuntimeStep::Blocked(progress);
                    }
                    AutoReviewPreparation::Ready(request) => *request,
                };
                let goal_meter = runtime
                    .permission_review_goal_meter_binding()
                    .map_err(session_io_error)?;
                let goal_metered = goal_meter.is_some();
                let cancellation = request.reviewer.clone();
                request.reviewer.prepare_review_dispatch();
                match adapter.state_changed(runtime, emitted_cursor) {
                    Ok(OwnerControl::Continue) => emitted_cursor = runtime.cursor(),
                    Ok(OwnerControl::Exit) => {
                        cancellation.cancel();
                        return Ok(true);
                    }
                    Err(error) => {
                        cancellation.cancel();
                        return Err(error);
                    }
                }
                let completion = thread::scope(|scope| {
                    let done_sender = sender.clone();
                    let worker_request = request;
                    let worker_goal_meter = goal_meter;
                    scope.spawn(move || {
                        let review_request = worker_request.intent.clone();
                        let user_request = worker_request.user_request.clone();
                        let completion = run_dispatch_worker(|| {
                            worker_request.reviewer.review_with_meter(
                                &review_request,
                                &user_request,
                                worker_goal_meter,
                            )
                        });
                        assert!(
                            done_sender
                                .send(OwnerEvent::PermissionReviewDone {
                                    request: worker_request,
                                    completion,
                                })
                                .is_ok(),
                            "the owner sender remains connected during permission review"
                        );
                    });
                    loop {
                        match receiver.recv() {
                            Ok(OwnerEvent::PermissionReviewDone {
                                request,
                                completion,
                            }) => {
                                let result = runtime.complete_auto_review(
                                    request,
                                    resume_dispatch_worker(completion),
                                );
                                if goal_metered {
                                    runtime.refresh_goal_context()?;
                                }
                                break result;
                            }
                            Ok(event) => handle_active_event(
                                runtime,
                                adapter,
                                event,
                                &cancellation,
                                &mut disconnected,
                            )
                            .unwrap_or_else(|error| {
                                pending_io_error.get_or_insert(error);
                                disconnected = true;
                            }),
                            Err(_) => unreachable!(
                                "the owner sender remains connected during permission review"
                            ),
                        }
                    }
                });
                let review_problem = runtime
                    .take_permission_review_reason()
                    .map(|reason| permission_review_problem(&reason));
                let step = finish_dispatch_completion(
                    runtime,
                    adapter,
                    completion,
                    &mut pending_io_error,
                )?;
                if let Some(problem) = review_problem {
                    adapter.problem(runtime, &problem)?;
                }
                step
            }
            RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } => {
                let scope = if runtime.compaction_in_progress() {
                    GoalRequestScope::Compaction
                } else {
                    GoalRequestScope::ParentModel
                };
                let meter_session_id = runtime.projection().session_id().clone();
                let meter_store = runtime.goal_store_handle();
                let mut meter_ticket = None;
                let gate_error = match runtime.begin_goal_request(&attempt_id, scope) {
                    Ok(GoalDispatchStart::Unmetered) => None,
                    Ok(GoalDispatchStart::Allowed(ticket)) => {
                        meter_ticket = Some((meter_store, meter_session_id, ticket));
                        None
                    }
                    Ok(GoalDispatchStart::Denied(denial)) => {
                        Some(runtime.goal_denial_message(denial.message()))
                    }
                    Err(error) => Some(format!(
                        "Session Goal request was not sent because its usage gate could not be recorded: {error}"
                    )),
                };
                let completion = if let Some(reason) = gate_error {
                    runtime.complete_provider_step_for_owner(
                        attempt_id.clone(),
                        Err(RuntimePortError::with_kind(
                            RuntimePortErrorKind::ProviderDispatchNotStarted,
                            reason,
                        )),
                    )
                } else {
                    let cancellation = TrackedDispatchCancellation {
                        inner: provider.prepare_dispatch(),
                        cancelled: AtomicBool::new(false),
                    };
                    let live_enabled = adapter.wants_live_signals();
                    let live_slot = Arc::new(LiveSignalSlot::default());
                    let completion = thread::scope(|scope| {
                        let done_sender = sender.clone();
                        let worker_attempt_id = attempt_id.clone();
                        let worker_live_slot = Arc::clone(&live_slot);
                        let provider = &mut *provider;
                        scope.spawn(move || {
                        let completion = run_dispatch_worker(|| {
                            if live_enabled {
                                provider.send_with_live(request, &mut |signal| {
                                    assert_eq!(
                                        &signal.attempt_id, &worker_attempt_id,
                                        "Provider live signal belongs to the active attempt"
                                    );
                                    worker_live_slot.publish(signal);
                                    match done_sender.try_send(OwnerEvent::ProviderLiveWake) {
                                        Ok(()) | Err(TrySendError::Full(_)) => {}
                                        Err(TrySendError::Disconnected(_)) => unreachable!(
                                            "the owner receiver remains connected during Provider dispatch"
                                        ),
                                    }
                                })
                            } else {
                                provider.send(request)
                            }
                        });
                        assert!(
                            done_sender
                                .send(OwnerEvent::ProviderDone {
                                    attempt_id: worker_attempt_id,
                                    completion,
                                })
                                .is_ok(),
                            "the owner receiver remains connected during Provider dispatch"
                        );
                    });
                        let mut background_failed = false;
                        loop {
                            if pending_io_error.is_some() && !background_failed {
                                let error =
                                    pending_io_error.take().expect("pending owner error exists");
                                pending_io_error =
                                    Some(cancel_coding_after_owner_error(runtime, error));
                                cancellation.cancel();
                                background_failed = true;
                            }
                            if !background_failed
                                && let Err(error) = service_background_owner(runtime, adapter)
                            {
                                pending_io_error.get_or_insert(error);
                                disconnected = true;
                                cancellation.cancel();
                                background_failed = true;
                            }
                            let event = receiver.recv();
                            if !background_failed
                                && !matches!(
                                    &event,
                                    Ok(OwnerEvent::Eof | OwnerEvent::InputError(_))
                                )
                                && let Err(error) = service_background_owner(runtime, adapter)
                            {
                                pending_io_error.get_or_insert(error);
                                disconnected = true;
                                cancellation.cancel();
                                background_failed = true;
                            }
                            match event {
                                Ok(OwnerEvent::ProviderDone {
                                    attempt_id,
                                    completion,
                                }) => {
                                    present_live_signal(
                                        adapter,
                                        &live_slot,
                                        &mut disconnected,
                                        &mut pending_io_error,
                                    );
                                    let stats = if disconnected {
                                        live_slot.discard()
                                    } else {
                                        live_slot.stats()
                                    };
                                    if !disconnected
                                        && let Err(error) = adapter.live_finished(stats)
                                    {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                    }
                                    let completion = resume_dispatch_worker(completion);
                                    if let Some(input) = runtime.compacting_input_id() {
                                        adapter.input_compaction_dispatch(
                                            input,
                                            compaction_dispatch_evidence(&completion),
                                        );
                                    }
                                    if let Some((store, session_id, ticket)) = meter_ticket.take()
                                        && let Err(error) = settle_goal_request(
                                            &store,
                                            &session_id,
                                            &ticket,
                                            &attempt_id,
                                            &completion,
                                        )
                                    {
                                        break Err(SessionRuntimeError::Goal(error).into());
                                    }
                                    if let Ok(events) = &completion {
                                        adapter.provider_commentary(
                                            &attempt_id,
                                            events.iter().filter_map(|event| match event {
                                                ProviderEvent::AssistantCommentaryFinalized {
                                                    assistant_item_id,
                                                    ..
                                                } => Some(assistant_item_id),
                                                _ => None,
                                            }),
                                        );
                                    }
                                    break runtime
                                        .complete_provider_step_for_owner(attempt_id, completion);
                                }
                                Ok(OwnerEvent::CodingChildPromptChanged(_)) => {
                                    if let Err(error) = adapter.coding_child_prompt_changed(
                                        runtime,
                                        CodingChildPromptUpdate::changed(None),
                                    ) {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                    }
                                }
                                Ok(OwnerEvent::ProviderLiveWake) => present_live_signal(
                                    adapter,
                                    &live_slot,
                                    &mut disconnected,
                                    &mut pending_io_error,
                                ),
                                Ok(OwnerEvent::EffectDone { .. }) => {
                                    unreachable!(
                                        "effect completion arrived during Provider dispatch"
                                    )
                                }
                                Ok(OwnerEvent::ProcessLiveWake) => {
                                    match adapter.state_changed(runtime, runtime.cursor()) {
                                        Ok(OwnerControl::Exit) => {
                                            disconnected = true;
                                            stop_provider_successor = true;
                                        }
                                        Ok(OwnerControl::Continue) => {}
                                        Err(error) => {
                                            pending_io_error.get_or_insert(error);
                                            disconnected = true;
                                        }
                                    }
                                }
                                Ok(event) => {
                                    // A regular input/EOF can already occupy the
                                    // bounded owner channel when the Provider
                                    // publishes a live snapshot. The worker then
                                    // cannot enqueue its wake, so consume the
                                    // coalesced slot before handling that event.
                                    present_live_signal(
                                        adapter,
                                        &live_slot,
                                        &mut disconnected,
                                        &mut pending_io_error,
                                    );
                                    handle_active_event(
                                        runtime,
                                        adapter,
                                        event,
                                        &cancellation,
                                        &mut disconnected,
                                    )
                                    .unwrap_or_else(|error| {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                    });
                                }
                                Err(_) => unreachable!(
                                    "the owner sender remains connected during Provider dispatch"
                                ),
                            }
                        }
                    });
                    stop_provider_successor |= cancellation.cancelled.load(Ordering::Acquire);
                    completion
                };
                finish_dispatch_completion(runtime, adapter, completion, &mut pending_io_error)?
            }
            RuntimeStep::EffectDispatch(dispatch) => 'effect_dispatch: {
                let request = dispatch.request();
                let history_result = runtime.history_read_result(request.intent());
                let is_goal_report = request.intent().normalized_operation()
                    == codepursuit_core::GOAL_REPORT_OPERATION;
                let skill_read_scope = if request.intent().principal().kind()
                    == codepursuit_core::ToolPrincipalKind::Builtin
                    && request.intent().normalized_operation() == SKILL_READ_OPERATION
                {
                    skill_read_arguments(request.intent())
                        .ok()
                        .map_or(Ok(None), |arguments| {
                            runtime.resolve_skill_read(arguments.name())
                        })
                } else {
                    Ok(None)
                };
                let is_research = request.intent().normalized_operation() == RESEARCH_OPERATION;
                let is_coding_child = request.intent().normalized_operation() == CODING_OPERATION;
                let is_process_status =
                    request.intent().normalized_operation() == PROCESS_TASK_STATUS_OPERATION;
                let coding_child_interactions_supported_at_launch =
                    is_coding_child && adapter.supports_coding_child_interactions();
                let goal_report_binding = if is_goal_report {
                    runtime.goal_report_binding().map_err(session_io_error)?
                } else {
                    None
                };
                let goal_meter_binding = if is_research || is_coding_child {
                    runtime.goal_meter_binding().map_err(session_io_error)?
                } else {
                    None
                };
                let research_goal_metered = is_research && goal_meter_binding.is_some();
                let coding_child_goal_metered = is_coding_child && goal_meter_binding.is_some();
                let attempt_id = request.attempt_id().clone();
                let tool_call_id = request.intent().tool_call_id().clone();
                let intent_digest = request.intent().digest().clone();
                let effect_id = request.effect().effect_id().clone();
                let cancellation = ProcessCancellation::default();
                let worker_cancellation = cancellation.clone();
                let worker_skill_read_scope = skill_read_scope;
                let worker_reference_directories = runtime.reference_directories_handle();
                let workspace = runtime.workspace_handle();
                let linked_workspace = runtime.linked_workspace_handle();
                let git_read_cache = runtime.git_read_cache_handle();
                let gitlink_diff_workspace = runtime.gitlink_diff_workspace.clone();
                let mcp_registry = runtime.mcp_registry_handle();
                let lsp_registry = runtime.lsp_registry_handle();
                let research_registry = runtime.research_registry_handle();
                let coding_child_registry = runtime.coding_child_registry_handle();
                let hook_registry = runtime.hook_registry_handle();
                let process_environment = runtime.process_environment();
                let host_process_environment = runtime.host_process_environment();
                let tool_output_store = Some(runtime.tool_output_store_handle());
                let turn_id = runtime
                    .projection()
                    .current_turn()
                    .map(|turn| turn.id().clone())
                    .ok_or_else(|| io::Error::other("background effect has no current Turn"))?;
                let coding_child_authorization =
                    is_coding_child.then(|| crate::coding_child::CodingChildAuthorization {
                        approval: runtime.permission_mode(),
                        turn_edits_allowed: runtime.turn_edits_allowed(),
                        reviewer: runtime.permission_reviewer_handle(),
                        goal_meter: goal_meter_binding.clone(),
                    });
                let coding_parent_binding = is_coding_child.then(|| CodingChildLaunchBinding {
                    parent_session_id: runtime.projection().session_id().clone(),
                    parent_turn_id: turn_id.clone(),
                    parent_attempt_id: attempt_id.clone(),
                    parent_tool_call_id: tool_call_id.clone(),
                    parent_intent_digest: intent_digest.clone(),
                    parent_effect_id: effect_id.clone(),
                });
                let (coding_response_sender, coding_bridge) =
                    if let Some(binding) = coding_parent_binding.clone() {
                        let (response_sender, response_receiver) = mpsc::sync_channel(1);
                        let prompt_sender = sender.clone();
                        let emit = Arc::new(move |update| {
                            prompt_sender
                            .send(OwnerEvent::CodingChildPromptChanged(update))
                            .expect(
                                "the parent owner remains connected during coding child dispatch",
                            );
                        });
                        (
                            Some(response_sender),
                            Some(crate::coding_child::CodingChildBridge {
                                parent: binding,
                                responses: response_receiver,
                                emit,
                            }),
                        )
                    } else {
                        (None, None)
                    };
                let background_research = is_research
                    && serde_json::from_str::<serde_json::Value>(
                        request.intent().normalized_arguments(),
                    )
                    .ok()
                    .and_then(|value| value.get("background").and_then(serde_json::Value::as_bool))
                        == Some(true);
                let background_coding = is_coding_child
                    && serde_json::from_str::<serde_json::Value>(
                        request.intent().normalized_arguments(),
                    )
                    .ok()
                    .and_then(|value| value.get("background").and_then(serde_json::Value::as_bool))
                        == Some(true);
                let background_process =
                    crate::tools::background_process_metadata(request.intent())
                        .map_err(|error| io::Error::other(error.to_string()))?
                        .is_some();
                if runtime
                    .goal_terminal_background_effect_blocked()
                    .map_err(session_io_error)?
                    && (background_research || background_process || background_coding)
                {
                    let completion = Ok(goal_terminal_background_effect_failure(
                        effect_id.clone(),
                        request.intent().normalized_operation(),
                    )
                    .map_err(|error| io::Error::other(error.to_string()))?);
                    let completed = runtime.complete_effect_step(
                        attempt_id,
                        tool_call_id,
                        intent_digest,
                        effect_id,
                        completion,
                    );
                    break 'effect_dispatch finish_dispatch_completion(
                        runtime,
                        adapter,
                        completed,
                        &mut pending_io_error,
                    )?;
                }
                if background_coding {
                    let launch_result = coding_child_registry
                        .as_ref()
                        .ok_or_else(|| RuntimePortError::new("Coding service is not loaded"))
                        .and_then(|registry| {
                            registry.prepare_background_launch(
                                request.intent(),
                                coding_parent_binding
                                    .clone()
                                    .expect("coding launch has a parent binding"),
                                coding_child_authorization
                                    .clone()
                                    .expect("coding launch has authorization"),
                            )
                        });
                    let launch = match launch_result {
                        Ok(Some(launch)) => launch,
                        Ok(None) => {
                            unreachable!("background coding intent prepares a child launch")
                        }
                        Err(error) => {
                            let completion = coding_launch_result(
                                effect_id.clone(),
                                "failed",
                                None,
                                None,
                                &format!("Coding did not start: {}", error.detail()),
                                EffectOutcome::Failed,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?;
                            let completed = runtime.complete_effect_step(
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                Ok(completion),
                            );
                            break 'effect_dispatch finish_dispatch_completion(
                                runtime,
                                adapter,
                                completed,
                                &mut pending_io_error,
                            )?;
                        }
                    };
                    if let Err(error) = drain_background_research_events(
                        runtime,
                        adapter,
                        receiver,
                        &cancellation,
                        &mut disconnected,
                    ) {
                        return match launch.discard_unadmitted() {
                            Ok(()) => Err(error),
                            Err(cleanup) => Err(io::Error::other(format!(
                                "{error}; coding worker cleanup failed: {cleanup}"
                            ))),
                        };
                    }
                    if cancellation.is_cancelled() {
                        launch.discard_unadmitted().map_err(io::Error::other)?;
                        let completion = coding_launch_result(
                            effect_id.clone(),
                            "cancelled",
                            None,
                            None,
                            "Coding was cancelled before task admission.",
                            EffectOutcome::Cancelled,
                        )
                        .map_err(|error| io::Error::other(error.to_string()))?;
                        let completed = runtime.complete_effect_step(
                            attempt_id,
                            tool_call_id,
                            intent_digest,
                            effect_id,
                            Ok(completion),
                        );
                        break 'effect_dispatch finish_dispatch_completion(
                            runtime,
                            adapter,
                            completed,
                            &mut pending_io_error,
                        )?;
                    }
                    let task =
                        match runtime.prepare_background_coding_task(&launch, request.intent()) {
                            Ok(task) => task,
                            Err(error) => {
                                let unknown = matches!(&error, SessionRuntimeError::Storage(
                                SqliteJournalError::BackgroundCodingTaskCommitOutcomeUnknown { .. }
                            ));
                                let task_id = launch.task_id.clone();
                                let child_id = launch.child_session_id.as_str().to_owned();
                                let cleanup = if unknown {
                                    launch.cancel_unadmitted()
                                } else {
                                    launch.discard_unadmitted()
                                };
                                if let Err(cleanup) = cleanup {
                                    return Err(io::Error::other(format!(
                                        "{error}; coding worker cleanup failed: {cleanup}"
                                    )));
                                }
                                if runtime.coding_task_journal_failed() {
                                    cancellation.cancel();
                                    return Err(session_io_error(error));
                                }
                                let completion = coding_launch_result(
                                    effect_id.clone(),
                                    if unknown { "outcome_unknown" } else { "failed" },
                                    Some(&task_id),
                                    Some(&child_id),
                                    &error.to_string(),
                                    if unknown {
                                        EffectOutcome::OutcomeUnknown
                                    } else {
                                        EffectOutcome::Failed
                                    },
                                )
                                .map_err(|error| io::Error::other(error.to_string()))?;
                                let completed = runtime.complete_effect_step(
                                    attempt_id,
                                    tool_call_id,
                                    intent_digest,
                                    effect_id,
                                    Ok(completion),
                                );
                                break 'effect_dispatch finish_dispatch_completion(
                                    runtime,
                                    adapter,
                                    completed,
                                    &mut pending_io_error,
                                )?;
                            }
                        };
                    if let Err(error) = drain_background_research_events(
                        runtime,
                        adapter,
                        receiver,
                        &cancellation,
                        &mut disconnected,
                    ) {
                        return match launch.cancel_unadmitted() {
                            Ok(()) => Err(error),
                            Err(cleanup) => Err(io::Error::other(format!(
                                "{error}; coding worker cleanup failed: {cleanup}"
                            ))),
                        };
                    }
                    if cancellation.is_cancelled() {
                        launch.cancel_unadmitted().map_err(io::Error::other)?;
                        let terminal = json!({"schema_version": 1, "state": "cancelled",
                            "summary": "Coding was cancelled before the worker start gate opened.",
                            "model_requests": 0, "tool_calls": 0, "usage": []})
                        .to_string();
                        runtime
                            .mark_background_coding_task_terminal(
                                &task.spec.task_id,
                                codepursuit_storage::BackgroundCodingTaskState::Cancelled,
                                &terminal,
                            )
                            .map_err(session_io_error)?;
                        let completion = coding_launch_result(
                            effect_id.clone(),
                            "cancelled",
                            Some(&task.spec.task_id),
                            Some(&task.spec.child_session_id),
                            "Coding was cancelled before the worker start gate opened.",
                            EffectOutcome::Cancelled,
                        )
                        .map_err(|error| io::Error::other(error.to_string()))?;
                        let completed = runtime.complete_effect_step(
                            attempt_id,
                            tool_call_id,
                            intent_digest,
                            effect_id,
                            Ok(completion),
                        );
                        break 'effect_dispatch finish_dispatch_completion(
                            runtime,
                            adapter,
                            completed,
                            &mut pending_io_error,
                        )?;
                    }
                    let wake_sender = sender.clone();
                    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        let _ = wake_sender.try_send(OwnerEvent::ProcessLiveWake);
                    });
                    let start = coding_child_registry
                        .as_ref()
                        .expect("coding launch registry was validated")
                        .start_background(launch, wake);
                    let completion = match start {
                        Ok(()) => crate::coding_child::CodingChildRegistry::launch_task_result(
                            &task,
                            request.intent(),
                        )
                        .map_err(|error| io::Error::other(error.to_string()))?,
                        Err(error) => {
                            let detail = format!("Coding worker did not start: {error}");
                            let terminal = json!({"schema_version": 1, "state": "failed",
                                "summary": detail, "model_requests": 0, "tool_calls": 0, "usage": []}).to_string();
                            runtime
                                .mark_background_coding_task_terminal(
                                    &task.spec.task_id,
                                    codepursuit_storage::BackgroundCodingTaskState::Failed,
                                    &terminal,
                                )
                                .map_err(session_io_error)?;
                            coding_launch_result(
                                effect_id.clone(),
                                "failed",
                                Some(&task.spec.task_id),
                                Some(&task.spec.child_session_id),
                                &error,
                                EffectOutcome::Failed,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?
                        }
                    };
                    let completed = runtime.complete_effect_step(
                        attempt_id,
                        tool_call_id,
                        intent_digest,
                        effect_id,
                        Ok(completion),
                    );
                    break 'effect_dispatch finish_dispatch_completion(
                        runtime,
                        adapter,
                        completed,
                        &mut pending_io_error,
                    )?;
                }
                if matches!(
                    request.intent().normalized_operation(),
                    crate::coding_child::CODING_STOP_OPERATION
                        | crate::coding_child::CODING_RELEASE_OPERATION
                ) {
                    let operation = request.intent().normalized_operation();
                    let arguments: serde_json::Value =
                        serde_json::from_str(request.intent().normalized_arguments())
                            .map_err(|error| io::Error::other(error.to_string()))?;
                    let result = if operation == crate::coding_child::CODING_STOP_OPERATION {
                        let task_id = arguments
                            .get("task_id")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| {
                                io::Error::other("canonical coding stop has no task ID")
                            })?;
                        runtime.stop_background_coding_task(task_id).map(|_| None)
                    } else {
                        let child = arguments
                            .get("child_session_id")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| {
                                io::Error::other("canonical coding release has no child Session ID")
                            })?;
                        runtime.release_background_coding_root(child).map(|removed| Some(json!({
                            "child_session_id": child, "state": "released", "removed": removed,
                        })))
                    };
                    let completion = match result {
                        Ok(None) => coding_child_registry
                            .as_ref()
                            .ok_or_else(|| RuntimePortError::new("coding service is not loaded"))
                            .and_then(|registry| {
                                registry.execute_control(request.intent(), cancellation.clone())
                            }),
                        Ok(Some(payload)) => {
                            let result = ToolResult::json(
                                json!({"schema_version": 1, "operation": operation, "result": payload})
                                    .to_string(),
                                ToolResultSensitivity::Workspace,
                                ToolResultInjectionBoundary::UntrustedExternal,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?;
                            Ok(ToolHandlerReturn::new(
                                effect_id.clone(),
                                EffectOutcome::Applied,
                                result,
                            ))
                        }
                        Err(error) if runtime.coding_task_journal_failed() => {
                            cancellation.cancel();
                            return Err(session_io_error(error));
                        }
                        Err(error) => {
                            let unknown =
                                matches!(&error, SessionRuntimeError::Storage(
                                SqliteJournalError::BackgroundCodingTaskCommitOutcomeUnknown { .. }
                            ));
                            let outcome = if unknown {
                                EffectOutcome::OutcomeUnknown
                            } else {
                                EffectOutcome::Failed
                            };
                            let result = ToolResult::json(
                                json!({"schema_version": 1, "operation": operation, "result": {"detail": error.to_string()}})
                                    .to_string(),
                                ToolResultSensitivity::Workspace,
                                ToolResultInjectionBoundary::UntrustedExternal,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?;
                            Ok(ToolHandlerReturn::new(effect_id.clone(), outcome, result))
                        }
                    };
                    let completed = runtime.complete_effect_step(
                        attempt_id,
                        tool_call_id,
                        intent_digest,
                        effect_id.clone(),
                        completion,
                    );
                    break 'effect_dispatch finish_dispatch_completion(
                        runtime,
                        adapter,
                        completed,
                        &mut pending_io_error,
                    )?;
                }
                if background_research {
                    let launch_result = research_registry
                        .as_ref()
                        .ok_or_else(|| RuntimePortError::new("Research service is not loaded"))
                        .and_then(|registry| {
                            registry.prepare_background_launch(
                                request.intent(),
                                &attempt_id,
                                goal_meter_binding.clone(),
                            )
                        });
                    let launch = match launch_result {
                        Ok(Some(launch)) => launch,
                        Ok(None) => {
                            unreachable!("background research intent prepares a child launch")
                        }
                        Err(error) => {
                            drain_background_research_events(
                                runtime,
                                adapter,
                                receiver,
                                &cancellation,
                                &mut disconnected,
                            )?;
                            let completion = Ok(research_launch_result(
                                effect_id.clone(),
                                "failed",
                                None,
                                None,
                                Some(&format!(
                                    "Research did not start: {}",
                                    crate::mcp::concise_issue(error.detail())
                                )),
                                EffectOutcome::Failed,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?);
                            let completed = runtime.complete_effect_step(
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                completion,
                            );
                            break 'effect_dispatch finish_dispatch_completion(
                                runtime,
                                adapter,
                                completed,
                                &mut pending_io_error,
                            )?;
                        }
                    };
                    let task_result = runtime.prepare_background_research_task(
                        &launch,
                        &turn_id,
                        &attempt_id,
                        request.intent(),
                    );
                    drain_background_research_events(
                        runtime,
                        adapter,
                        receiver,
                        &cancellation,
                        &mut disconnected,
                    )?;
                    let task = match task_result {
                        Ok(task) => task,
                        Err(SessionRuntimeError::Storage(
                            SqliteJournalError::BackgroundResearchTaskCapacity { maximum },
                        )) => {
                            let completion = Ok(research_launch_result(
                                effect_id.clone(), "failed", Some(&launch.task_id), Some(launch.child_session_id.as_str()),
                                Some(&format!("this Session already has the maximum of {maximum} live read-only research tasks")),
                                EffectOutcome::Failed,
                            ).map_err(|error| io::Error::other(error.to_string()))?);
                            let completed = runtime.complete_effect_step(
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                completion,
                            );
                            break 'effect_dispatch finish_dispatch_completion(
                                runtime,
                                adapter,
                                completed,
                                &mut pending_io_error,
                            )?;
                        }
                        Err(
                            error @ SessionRuntimeError::Storage(
                                SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown {
                                    ..
                                },
                            ),
                        ) => {
                            let completion = Ok(research_launch_result(
                                effect_id.clone(),
                                "outcome_unknown",
                                Some(&launch.task_id),
                                Some(launch.child_session_id.as_str()),
                                Some(&format!(
                                    "research launch start acknowledgement is unknown: {error}"
                                )),
                                EffectOutcome::OutcomeUnknown,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?);
                            let completed = runtime.complete_effect_step(
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                completion,
                            );
                            break 'effect_dispatch finish_dispatch_completion(
                                runtime,
                                adapter,
                                completed,
                                &mut pending_io_error,
                            )?;
                        }
                        Err(error) => {
                            let completion = Ok(research_launch_result(
                                effect_id.clone(),
                                "failed",
                                Some(&launch.task_id),
                                Some(launch.child_session_id.as_str()),
                                Some(&format!("Research did not start: {error}")),
                                EffectOutcome::Failed,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?);
                            let completed = runtime.complete_effect_step(
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                completion,
                            );
                            break 'effect_dispatch finish_dispatch_completion(
                                runtime,
                                adapter,
                                completed,
                                &mut pending_io_error,
                            )?;
                        }
                    };
                    if cancellation.is_cancelled() {
                        drop(launch);
                        let terminal = serde_json::json!({
                            "schema_version": 1, "state": "cancelled", "outcome": "Cancelled",
                            "summary": "Research cancelled before a child Provider request.",
                            "model_requests": 0, "tool_calls": 0, "usage": [],
                        })
                        .to_string();
                        runtime
                            .mark_background_research_task_terminal(
                                &task.task_id,
                                BackgroundResearchTaskState::Cancelled,
                                &terminal,
                            )
                            .map_err(|error| io::Error::other(error.to_string()))?;
                        let completion = research_launch_result(
                            effect_id.clone(),
                            "cancelled",
                            Some(&task.task_id),
                            Some(&task.child_session_id),
                            Some("Research was cancelled before a child Provider request."),
                            EffectOutcome::Cancelled,
                        )
                        .map_err(|error| io::Error::other(error.to_string()))?;
                        let completed = runtime.complete_effect_step(
                            attempt_id,
                            tool_call_id,
                            intent_digest,
                            effect_id,
                            Ok(completion),
                        );
                        break 'effect_dispatch finish_dispatch_completion(
                            runtime,
                            adapter,
                            completed,
                            &mut pending_io_error,
                        )?;
                    }
                    let wake_sender = sender.clone();
                    let wake: Arc<dyn Fn() + Send + Sync> =
                        Arc::new(
                            move || match wake_sender.try_send(OwnerEvent::ProcessLiveWake) {
                                Ok(())
                                | Err(TrySendError::Full(_))
                                | Err(TrySendError::Disconnected(_)) => {}
                            },
                        );
                    let start = research_registry
                        .as_ref()
                        .expect("research launch registry was validated")
                        .start_background(launch, wake);
                    let launch_completion = match start {
                        Ok(()) => ResearchRegistry::launch_task_result(&task, request.intent()),
                        Err(error) => {
                            let terminal = serde_json::json!({
                                "schema_version": 1, "state": "failed", "outcome": "Failed",
                                "summary": format!("Research worker could not start before a child Provider request: {error}"),
                                "model_requests": 0, "tool_calls": 0, "usage": [],
                            }).to_string();
                            match runtime.mark_background_research_task_terminal(
                                &task.task_id, BackgroundResearchTaskState::Failed, &terminal,
                            ) {
                                Ok(_) => research_launch_result(
                                    effect_id.clone(), "failed", Some(&task.task_id), Some(&task.child_session_id),
                                    Some("the supervised research worker could not start; no Provider request was sent"),
                                    EffectOutcome::Failed,
                                ),
                                Err(publish_error) => research_launch_result(
                                    effect_id.clone(), "outcome_unknown", Some(&task.task_id), Some(&task.child_session_id),
                                    Some(&format!("worker start failed and the local terminal fact could not be confirmed: {publish_error}")),
                                    EffectOutcome::OutcomeUnknown,
                                ),
                            }
                        }
                    }.map_err(|error| io::Error::other(error.to_string()))?;
                    let completed = runtime.complete_effect_step(
                        attempt_id,
                        tool_call_id,
                        intent_digest,
                        effect_id,
                        Ok(launch_completion),
                    );
                    break 'effect_dispatch finish_dispatch_completion(
                        runtime,
                        adapter,
                        completed,
                        &mut pending_io_error,
                    )?;
                }
                if request.intent().normalized_operation() == RESEARCH_STOP_OPERATION
                    && let Ok(arguments) = serde_json::from_str::<serde_json::Value>(
                        request.intent().normalized_arguments(),
                    )
                    && let Some(task_id) =
                        arguments.get("task_id").and_then(serde_json::Value::as_str)
                {
                    // The parent effect is already durable. If this auxiliary
                    // task-state write fails, still dispatch the stop so the
                    // child receives cancellation; terminal reconciliation
                    // records what can be confirmed afterward.
                    let _ = runtime.mark_background_research_task_stop_requested(task_id);
                }
                let background_task_id = match runtime.prepare_background_process_task(
                    &turn_id,
                    &attempt_id,
                    request.intent(),
                    &effect_id,
                ) {
                    Ok(task_id) => task_id,
                    Err(SessionRuntimeError::Storage(
                        SqliteJournalError::BackgroundTaskCapacity { maximum },
                    )) => {
                        let completion = Ok(background_process_capacity_failure(
                            effect_id.clone(),
                            request.intent().normalized_operation(),
                            maximum,
                        )
                        .map_err(|error| io::Error::other(error.to_string()))?);
                        let completed = runtime.complete_effect_step(
                            attempt_id,
                            tool_call_id,
                            intent_digest,
                            effect_id,
                            completion,
                        );
                        break 'effect_dispatch finish_dispatch_completion(
                            runtime,
                            adapter,
                            completed,
                            &mut pending_io_error,
                        )?;
                    }
                    Err(error) => return Err(io::Error::other(error.to_string())),
                };
                if let Some(task_id) = background_process_stop_task_id(request.intent()) {
                    runtime
                        .mark_background_process_task_stop_requested(&task_id)
                        .map_err(|error| io::Error::other(error.to_string()))?;
                }
                let background_registry = runtime.background_registry_handle();
                let worker_background_task_id = background_task_id.clone();
                let process_live_enabled = adapter.wants_process_output();
                let workspace_images = runtime.workspace_images();
                let isolated_coding_child = runtime.builtin_tool_policy()
                    == crate::session::BuiltinToolPolicy::IsolatedCodingChild;
                let live_slot = Arc::new(ProcessLiveSlot::new(ProcessOutputOwner::Tool(
                    tool_call_id.clone(),
                )));
                let mut active_coding_child_prompt: Option<CodingChildPrompt> = None;
                let mut pending_coding_child_response: Option<CodingChildResponse> = None;
                let mut foreground_coding_prompt_visible = false;
                let coding_wait_observation = (request.intent().normalized_operation()
                    == crate::coding_child::CODING_WAIT_OPERATION)
                    .then(|| {
                        coding_child_registry
                            .as_ref()
                            .map(|registry| (Arc::clone(registry), request.intent().clone()))
                    })
                    .flatten();
                let completion = thread::scope(|scope| {
                    let done_sender = sender.clone();
                    let wake_sender = done_sender.clone();
                    let worker_live_slot = Arc::clone(&live_slot);
                    let worker_coding_authorization = coding_child_authorization;
                    let worker_coding_bridge = coding_bridge;
                    scope.spawn(move || {
                        let process_output = Arc::new(move |chunk| {
                            if !process_live_enabled {
                                return;
                            }
                            worker_live_slot.publish(chunk);
                            match wake_sender.try_send(OwnerEvent::ProcessLiveWake) {
                                Ok(()) | Err(TrySendError::Full(_)) => {}
                                Err(TrySendError::Disconnected(_)) => unreachable!(
                                    "the owner receiver remains connected during effect dispatch"
                                ),
                            }
                        });
                        let mut executor = ProductEffectExecutor::new(
                            workspace.as_ref(),
                            mcp_registry,
                            lsp_registry,
                            research_registry,
                            hook_registry,
                            worker_cancellation,
                            process_output,
                            process_environment,
                            host_process_environment,
                            tool_output_store,
                            git_read_cache,
                        )
                        .with_workspace_images(workspace_images)
                        .with_isolated_coding_child(isolated_coding_child)
                        .with_coding_output_reader(coding_child_registry.clone())
                        .with_linked_workspace(linked_workspace.as_deref())
                        .with_gitlink_diff_workspace(gitlink_diff_workspace.as_ref())
                        .with_skill_read_scope(worker_skill_read_scope)
                        .with_history_result(history_result)
                        .with_references(worker_reference_directories.as_slice());
                        if let Some(binding) = goal_report_binding {
                            executor = executor.with_goal_report(binding);
                        }
                        if let Some((store, session_id, context)) = goal_meter_binding
                            && !is_coding_child
                        {
                            executor = executor.with_goal_meter(store, session_id, context);
                        }
                        if let (Some(registry), Some(authorization), Some(bridge)) = (
                            coding_child_registry,
                            worker_coding_authorization,
                            worker_coding_bridge,
                        ) {
                            executor = executor.with_coding_child(registry, authorization, bridge);
                        }
                        executor = executor.with_background_task(
                            Arc::clone(&background_registry),
                            worker_background_task_id,
                        );
                        let completion = run_dispatch_worker(|| executor.execute(*dispatch));
                        assert!(
                            done_sender
                                .send(OwnerEvent::EffectDone {
                                    attempt_id,
                                    tool_call_id,
                                    intent_digest,
                                    effect_id,
                                    completion,
                                })
                                .is_ok(),
                            "the owner receiver remains connected during effect dispatch"
                        );
                    });
                    let mut background_failed = false;
                    loop {
                        if pending_io_error.is_some() && !background_failed {
                            let error =
                                pending_io_error.take().expect("pending owner error exists");
                            pending_io_error =
                                Some(cancel_coding_after_owner_error(runtime, error));
                            cancellation.cancel();
                            background_failed = true;
                        }
                        if !background_failed
                            && let Err(error) = service_background_owner(runtime, adapter)
                        {
                            pending_io_error.get_or_insert(error);
                            disconnected = true;
                            cancellation.cancel();
                            background_failed = true;
                        }
                        if !foreground_coding_prompt_visible
                            && let Some(prompt) = active_coding_child_prompt.as_ref()
                        {
                            if let Err(error) = adapter.coding_child_prompt_changed(
                                runtime,
                                CodingChildPromptUpdate::changed(Some(prompt.clone())),
                            ) {
                                pending_io_error.get_or_insert(error);
                                disconnected = true;
                                cancellation.cancel();
                            } else {
                                foreground_coding_prompt_visible = true;
                            }
                        }
                        let event = receiver.recv();
                        if !background_failed
                            && !matches!(&event, Ok(OwnerEvent::Eof | OwnerEvent::InputError(_)))
                            && let Err(error) = service_background_owner(runtime, adapter)
                        {
                            pending_io_error.get_or_insert(error);
                            disconnected = true;
                            cancellation.cancel();
                            background_failed = true;
                        }
                        match event {
                            Ok(OwnerEvent::CodingChildPromptChanged(update)) => {
                                if let CodingChildPromptUpdate::ResponseRejected(response) = &update
                                {
                                    if pending_coding_child_response.as_ref()
                                        == Some(response.as_ref())
                                        && coding_parent_binding.as_ref()
                                            == Some(&response.binding.parent)
                                    {
                                        pending_coding_child_response = None;
                                        if let Err(error) = adapter.coding_child_prompt_changed(
                                            runtime,
                                            CodingChildPromptUpdate::StaleResponse,
                                        ) {
                                            pending_io_error.get_or_insert(error);
                                            disconnected = true;
                                            cancellation.cancel();
                                        }
                                    }
                                    continue;
                                }
                                if let CodingChildPromptUpdate::ResponseAccepted(response) = &update
                                {
                                    if pending_coding_child_response.as_ref()
                                        == Some(response.as_ref())
                                        && active_coding_child_prompt.as_ref().is_some_and(
                                            |prompt| prompt.binding == response.binding,
                                        )
                                        && coding_parent_binding.as_ref()
                                            == Some(&response.binding.parent)
                                    {
                                        pending_coding_child_response = None;
                                        active_coding_child_prompt = None;
                                        foreground_coding_prompt_visible = false;
                                        if let Err(error) = adapter.coding_child_prompt_changed(
                                            runtime,
                                            CodingChildPromptUpdate::ResponseAccepted(
                                                response.clone(),
                                            ),
                                        ) {
                                            pending_io_error.get_or_insert(error);
                                            disconnected = true;
                                            cancellation.cancel();
                                        }
                                    }
                                    continue;
                                }
                                let forwarded = match update {
                                    CodingChildPromptUpdate::Changed(Some(prompt))
                                        if coding_parent_binding.as_ref()
                                            == Some(&prompt.binding.parent) =>
                                    {
                                        if pending_coding_child_response.as_ref().is_some_and(
                                            |response| response.binding != prompt.binding,
                                        ) {
                                            pending_coding_child_response = None;
                                            if let Err(error) = adapter.coding_child_prompt_changed(
                                                runtime,
                                                CodingChildPromptUpdate::StaleResponse,
                                            ) {
                                                pending_io_error.get_or_insert(error);
                                                disconnected = true;
                                                cancellation.cancel();
                                            }
                                        }
                                        active_coding_child_prompt = Some((*prompt).clone());
                                        foreground_coding_prompt_visible = true;
                                        CodingChildPromptUpdate::changed(Some(*prompt))
                                    }
                                    CodingChildPromptUpdate::Changed(None) => {
                                        if pending_coding_child_response.take().is_some()
                                            && let Err(error) = adapter.coding_child_prompt_changed(
                                                runtime,
                                                CodingChildPromptUpdate::StaleResponse,
                                            )
                                        {
                                            pending_io_error.get_or_insert(error);
                                            disconnected = true;
                                            cancellation.cancel();
                                        }
                                        active_coding_child_prompt = None;
                                        foreground_coding_prompt_visible = false;
                                        CodingChildPromptUpdate::changed(None)
                                    }
                                    CodingChildPromptUpdate::ResponseAccepted(_)
                                    | CodingChildPromptUpdate::ResponseRejected(_) => continue,
                                    CodingChildPromptUpdate::Changed(Some(_)) => {
                                        CodingChildPromptUpdate::StaleResponse
                                    }
                                    CodingChildPromptUpdate::StaleResponse => {
                                        CodingChildPromptUpdate::StaleResponse
                                    }
                                };
                                if let Err(error) =
                                    adapter.coding_child_prompt_changed(runtime, forwarded)
                                {
                                    pending_io_error.get_or_insert(error);
                                    disconnected = true;
                                    cancellation.cancel();
                                }
                            }
                            Ok(OwnerEvent::Input(input)) => {
                                present_process_output(
                                    adapter,
                                    &live_slot,
                                    &mut disconnected,
                                    &mut pending_io_error,
                                );
                                match adapter.action(input, runtime) {
                                    Ok(OwnerAction::CodingChildResponse { response }) => {
                                        match route_background_coding_response(
                                            runtime, adapter, &response,
                                        ) {
                                            Ok(true) => continue,
                                            Ok(false) => {}
                                            Err(error) => {
                                                pending_io_error.get_or_insert(error);
                                                disconnected = true;
                                                cancellation.cancel();
                                                continue;
                                            }
                                        }
                                        let current =
                                            coding_parent_binding.as_ref().is_some_and(|parent| {
                                                response.binding.parent == *parent
                                            }) && active_coding_child_prompt.as_ref().is_some_and(
                                                |prompt| prompt.binding == response.binding,
                                            ) && pending_coding_child_response.is_none();
                                        if current {
                                            if let Some(response_sender) =
                                                coding_response_sender.as_ref()
                                            {
                                                let response = *response;
                                                match response_sender.try_send(response.clone()) {
                                                    Ok(()) => {
                                                        pending_coding_child_response =
                                                            Some(response);
                                                    }
                                                    Err(
                                                        TrySendError::Full(_)
                                                        | TrySendError::Disconnected(_),
                                                    ) => {
                                                        if let Err(error) = adapter
                                                            .coding_child_prompt_changed(
                                                            runtime,
                                                            CodingChildPromptUpdate::StaleResponse,
                                                        ) {
                                                            pending_io_error.get_or_insert(error);
                                                            disconnected = true;
                                                            cancellation.cancel();
                                                        }
                                                    }
                                                }
                                            }
                                        } else if let Err(error) = adapter
                                            .coding_child_prompt_changed(
                                                runtime,
                                                CodingChildPromptUpdate::StaleResponse,
                                            )
                                        {
                                            pending_io_error.get_or_insert(error);
                                            disconnected = true;
                                            cancellation.cancel();
                                        }
                                    }
                                    Ok(action) => {
                                        if let Err(error) = handle_active_action(
                                            runtime,
                                            adapter,
                                            action,
                                            &cancellation,
                                            &mut disconnected,
                                        ) {
                                            pending_io_error.get_or_insert(error);
                                            disconnected = true;
                                        }
                                    }
                                    Err(error) => {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                        cancellation.cancel();
                                    }
                                }
                                if coding_child_interactions_supported_at_launch
                                    && !adapter.supports_coding_child_interactions()
                                {
                                    disconnected = true;
                                    cancellation.cancel();
                                }
                            }
                            Ok(OwnerEvent::Eof) if is_coding_child => {
                                if let Err(error) = adapter.input_closed(runtime) {
                                    pending_io_error.get_or_insert(error);
                                }
                                disconnected = true;
                                cancellation.cancel();
                            }
                            Ok(OwnerEvent::EffectDone {
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                completion,
                            }) => {
                                let completion = resume_dispatch_worker(completion);
                                let wait_end = coding_wait_observation
                                    .as_ref()
                                    .and_then(|(registry, _)| registry.take_wait_end(&effect_id));
                                if coding_wait_observation.is_some() && background_failed {
                                    // The parent journal did not confirm the terminal fact.
                                    // The worker is joined by this scope; preserve the original
                                    // IO error without committing its stale successful result.
                                    break Ok(None);
                                }
                                let completion = match (
                                    coding_wait_observation.as_ref(),
                                    wait_end,
                                    completion,
                                ) {
                                    (
                                        Some((registry, intent)),
                                        Some(crate::coding_child::CodingWaitEnd::Completed),
                                        Ok(_),
                                    ) if pending_io_error.is_none() => registry.finalize_wait(
                                        intent,
                                        crate::coding_child::CodingWaitEnd::Completed,
                                    ),
                                    (_, _, completion) => completion,
                                };
                                if is_process_status
                                    && let Ok(result) = &completion
                                    && result.outcome() == EffectOutcome::Applied
                                {
                                    let ToolResultContent::Json(json) = result.result().content()
                                    else {
                                        unreachable!("process.task.status returns JSON");
                                    };
                                    let status: serde_json::Value = serde_json::from_str(json)
                                        .expect("process.task.status returns valid JSON");
                                    if status["complete"] == true {
                                        let task_id = status["task_id"]
                                            .as_str()
                                            .expect("completed process status has a task ID");
                                        if runtime
                                            .background_registry_handle()
                                            .task_ids()
                                            .iter()
                                            .any(|live_id| live_id == task_id)
                                        {
                                            // Publish the durable task before the status result
                                            // can reach any adapter. The next dispatch still
                                            // reconciles other live supervisors as usual.
                                            runtime.reconcile_background_process_tasks()?;
                                        }
                                    }
                                }
                                if let Some(task_id) = background_task_id.as_deref() {
                                    match &completion {
                                        Ok(result) => match result.outcome() {
                                            EffectOutcome::Applied => {
                                                runtime.mark_background_process_task_ready(task_id)?
                                            }
                                            EffectOutcome::Cancelled => {
                                                runtime.mark_background_process_task_terminal(
                                                    task_id,
                                                    BackgroundProcessTaskState::Cancelled,
                                                    &background_task_terminal_json(
                                                        result,
                                                        "cancelled",
                                                    ),
                                                )?
                                            }
                                            EffectOutcome::TimedOut => {
                                                runtime.mark_background_process_task_terminal(
                                                    task_id,
                                                    BackgroundProcessTaskState::TimedOut,
                                                    &background_task_terminal_json(
                                                        result,
                                                        "timed_out",
                                                    ),
                                                )?
                                            }
                                            EffectOutcome::Failed => {
                                                runtime.mark_background_process_task_terminal(
                                                    task_id,
                                                    BackgroundProcessTaskState::Failed,
                                                    &background_task_terminal_json(
                                                        result,
                                                        "failed",
                                                    ),
                                                )?
                                            }
                                            EffectOutcome::OutcomeUnknown => {
                                                runtime.mark_background_process_task_unknown(
                                                    task_id,
                                                    "background process effect returned outcome_unknown",
                                                )?
                                            }
                                        },
                                        Err(error) => runtime
                                            .mark_background_process_task_unknown(
                                                task_id,
                                                &error.to_string(),
                                            )?,
                                    }
                                    runtime.reconcile_background_process_tasks()?;
                                }
                                runtime.reconcile_background_research_tasks()?;
                                if is_goal_report
                                    || research_goal_metered
                                    || coding_child_goal_metered
                                {
                                    runtime.refresh_goal_context()?;
                                }
                                if is_coding_child {
                                    if pending_coding_child_response.take().is_some()
                                        && let Err(error) = adapter.coding_child_prompt_changed(
                                            runtime,
                                            CodingChildPromptUpdate::StaleResponse,
                                        )
                                    {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                    }
                                    active_coding_child_prompt = None;
                                    if foreground_coding_prompt_visible
                                        && let Err(error) = adapter.coding_child_prompt_changed(
                                            runtime,
                                            CodingChildPromptUpdate::changed(None),
                                        )
                                    {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                    }
                                }
                                present_process_output(
                                    adapter,
                                    &live_slot,
                                    &mut disconnected,
                                    &mut pending_io_error,
                                );
                                break runtime
                                    .complete_effect_step(
                                        attempt_id,
                                        tool_call_id,
                                        intent_digest,
                                        effect_id,
                                        completion,
                                    )
                                    .map(Some);
                            }
                            Ok(OwnerEvent::ProviderDone { .. }) => {
                                unreachable!("Provider completion arrived during effect dispatch")
                            }
                            Ok(OwnerEvent::ProviderLiveWake) => {
                                unreachable!("Provider live wake arrived during effect dispatch")
                            }
                            Ok(OwnerEvent::ProcessLiveWake) => {
                                present_process_output(
                                    adapter,
                                    &live_slot,
                                    &mut disconnected,
                                    &mut pending_io_error,
                                );
                                match adapter.state_changed(runtime, runtime.cursor()) {
                                    Ok(OwnerControl::Exit) => disconnected = true,
                                    Ok(OwnerControl::Continue) => {}
                                    Err(error) => {
                                        pending_io_error.get_or_insert(error);
                                        disconnected = true;
                                    }
                                }
                            }
                            Ok(event) => {
                                // A regular input/EOF can fill the bounded
                                // owner channel before the process wake is
                                // delivered. Drain the coalesced output before
                                // handling that event so it is still visible.
                                present_process_output(
                                    adapter,
                                    &live_slot,
                                    &mut disconnected,
                                    &mut pending_io_error,
                                );
                                handle_active_event(
                                    runtime,
                                    adapter,
                                    event,
                                    &cancellation,
                                    &mut disconnected,
                                )
                                .unwrap_or_else(|error| {
                                    pending_io_error.get_or_insert(error);
                                    disconnected = true;
                                });
                            }
                            Err(_) => unreachable!(
                                "the owner sender remains connected during effect dispatch"
                            ),
                        }
                    }
                });
                let completion = match completion {
                    Ok(Some(step)) => Ok(step),
                    Ok(None) => {
                        return Err(cancel_coding_after_owner_error(
                            runtime,
                            pending_io_error
                                .take()
                                .expect("background failure has its IO error"),
                        ));
                    }
                    Err(error) => Err(error),
                };
                finish_dispatch_completion(runtime, adapter, completion, &mut pending_io_error)?
            }
        };
        if pending_io_error.is_none() {
            settle_terminal_turn_guidance(runtime, adapter)?;
            match adapter.state_changed(runtime, emitted_cursor) {
                Ok(OwnerControl::Continue) => emitted_cursor = runtime.cursor(),
                Ok(OwnerControl::Exit) => {
                    disconnected = true;
                    stop_provider_successor = true;
                }
                Err(error) => {
                    pending_io_error = Some(error);
                    disconnected = true;
                    stop_provider_successor = true;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drive_provider_continuation<P, A>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    adapter: &mut A,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    checkpoint_attempt_id: ModelAttemptId,
    disconnected: &mut bool,
    pending_io_error: &mut Option<io::Error>,
    stop_before_continuation: bool,
) -> io::Result<RuntimeStep>
where
    P: CancellableProviderPort,
    A: OwnerAdapter,
{
    let cancellation = ProcessCancellation::default();
    loop {
        if stop_before_continuation || cancellation.is_cancelled() || pending_io_error.is_some() {
            return runtime
                .finish_provider_continuation()
                .map_err(session_io_error);
        }
        if service_background_owner(runtime, adapter)?
            && matches!(
                adapter.state_changed(runtime, runtime.cursor())?,
                OwnerControl::Exit
            )
        {
            cancellation.cancel();
            *disconnected = true;
            continue;
        }
        match receiver.try_recv() {
            Ok(event) => {
                handle_provider_boundary_event(
                    runtime,
                    adapter,
                    event,
                    &cancellation,
                    disconnected,
                    false,
                )?;
                continue;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                return Err(io::Error::other(
                    "owner channel disconnected before Provider continuation",
                ));
            }
        }
        // The child monitor delivers the actual cancellation/deadline cause.
        // Keep the confirmed hop closed while that event reaches the owner.
        if provider.request_interruption_pending() {
            match receiver.recv_timeout(IDLE_BACKGROUND_RECONCILE_INTERVAL) {
                Ok(event) => {
                    handle_provider_boundary_event(
                        runtime,
                        adapter,
                        event,
                        &cancellation,
                        disconnected,
                        false,
                    )?;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other(
                        "child monitor disconnected before Provider continuation",
                    ));
                }
            }
            continue;
        }
        if let Some(reason) = check_provider_successor(runtime, provider, Instant::now())? {
            if provider.request_interruption_pending() {
                continue;
            }
            adapter.problem(
                runtime,
                &InterfaceProblem {
                    code: "session.provider_continuation_unavailable".to_owned(),
                    message: format!("Provider continuation stopped: {reason}"),
                    cause_class: InterfaceCauseClass::Conflict,
                    remediation: "Inspect the last Provider attempt before sending a new message."
                        .to_owned(),
                },
            )?;
            return runtime
                .finish_provider_continuation()
                .map_err(session_io_error);
        }
        if provider.request_interruption_pending() {
            continue;
        }
        // Preflight may have taken time; consume queued input before creating
        // the next attempt. The final dispatch gate still checks late changes.
        match receiver.try_recv() {
            Ok(event) => {
                handle_provider_boundary_event(
                    runtime,
                    adapter,
                    event,
                    &cancellation,
                    disconnected,
                    false,
                )?;
                continue;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                return Err(io::Error::other(
                    "owner channel disconnected before Provider continuation",
                ));
            }
        }
        let completion = runtime.resume_provider_continuation(checkpoint_attempt_id);
        return finish_dispatch_completion(runtime, adapter, completion, pending_io_error);
    }
}

struct ProviderRetrySchedule {
    retry_at_unix_ms: u64,
    not_before: Instant,
    wait_deadline: Instant,
}

fn provider_retry_schedule(
    advice: ProviderRetryAdvice,
    now: Instant,
    wall_now: SystemTime,
) -> Result<ProviderRetrySchedule, String> {
    let since_epoch = wall_now
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("the system clock is before the Unix epoch: {error}"))?;
    let milliseconds = since_epoch.as_millis();
    let rounded_now = milliseconds
        .checked_add((since_epoch.subsec_nanos() % 1_000_000 != 0) as u128)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| "the system time cannot be represented in milliseconds".to_owned())?;
    let retry_at_unix_ms = match advice.not_before_unix_ms() {
        Some(not_before) => not_before.max(rounded_now),
        None => rounded_now
            .checked_add(PROVIDER_RETRY_DEFAULT_DELAY.as_millis() as u64)
            .ok_or_else(|| "the default retry time cannot be represented".to_owned())?,
    };
    let wall_deadline = UNIX_EPOCH
        .checked_add(Duration::from_millis(retry_at_unix_ms))
        .ok_or_else(|| format!("the retry time {retry_at_unix_ms} cannot be represented"))?;
    let delay = wall_deadline.duration_since(wall_now).unwrap_or_default();
    if delay > PROVIDER_RETRY_WAIT_LIMIT {
        return Err(format!(
            "the Provider's retry time {} exceeds the 30-second wait limit",
            crate::view::retry_time_utc(retry_at_unix_ms)
        ));
    }
    Ok(ProviderRetrySchedule {
        retry_at_unix_ms,
        not_before: now + delay,
        wait_deadline: now + PROVIDER_RETRY_WAIT_LIMIT,
    })
}

fn check_provider_successor<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    not_before: Instant,
) -> io::Result<Option<String>> {
    if let Some(denial) = runtime
        .check_goal_successor_request()
        .map_err(session_io_error)?
    {
        return Ok(Some(runtime.goal_denial_message(denial.message())));
    }
    provider
        .check_successor_request_ready(not_before)
        .map_err(io::Error::other)
}

fn stop_provider_retry<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    reason: Option<(&str, bool)>,
    disconnected: &mut bool,
    pending_io_error: &mut Option<io::Error>,
) -> io::Result<RuntimeStep> {
    if let Some((reason, scheduled)) = reason
        && pending_io_error.is_none()
    {
        let problem = InterfaceProblem {
            code: "session.provider_retry_unavailable".to_owned(),
            message: format!(
                "Provider retry {}: {reason}",
                if scheduled {
                    "stopped"
                } else {
                    "not scheduled"
                }
            ),
            cause_class: InterfaceCauseClass::Conflict,
            remediation: "Inspect the original Provider failure and send a new message when ready."
                .to_owned(),
        };
        if let Err(error) = adapter.problem(runtime, &problem) {
            *pending_io_error = Some(error);
            *disconnected = true;
        }
    }
    runtime.finish_provider_retry().map_err(session_io_error)
}

fn handle_provider_boundary_event<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    event: OwnerEvent<A::Input>,
    cancellation: &ProcessCancellation,
    disconnected: &mut bool,
    scheduled: bool,
) -> io::Result<bool> {
    let was_disconnected = *disconnected;
    let is_eof = matches!(&event, OwnerEvent::Eof);
    let observe_goal =
        scheduled && matches!(&event, OwnerEvent::Input(_) | OwnerEvent::ProcessLiveWake);
    let goal_before = if observe_goal {
        Some(runtime.goal().map_err(session_io_error)?)
    } else {
        None
    };
    let background_changed = if matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_)) {
        false
    } else {
        service_background_owner(runtime, adapter)?
    };
    if matches!(&event, OwnerEvent::ProcessLiveWake) {
        if matches!(
            adapter.state_changed(runtime, runtime.cursor())?,
            OwnerControl::Exit
        ) {
            cancellation.cancel();
            *disconnected = true;
        }
    } else {
        handle_active_event(runtime, adapter, event, cancellation, disconnected)?;
    }
    if !is_eof && !was_disconnected && *disconnected {
        cancellation.cancel();
    }
    let goal_changed = if let Some(goal_before) = goal_before {
        goal_before != runtime.goal().map_err(session_io_error)?
    } else {
        false
    };
    Ok(background_changed || goal_changed)
}

#[allow(clippy::too_many_arguments)]
fn drive_provider_retry<P: CancellableProviderPort, A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    adapter: &mut A,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    attempt_id: ModelAttemptId,
    advice: ProviderRetryAdvice,
    emitted_cursor: &mut EventSequence,
    disconnected: &mut bool,
    pending_io_error: &mut Option<io::Error>,
    stop_before_wait: bool,
) -> io::Result<RuntimeStep> {
    let cancellation = ProcessCancellation::default();
    let schedule = provider_retry_schedule(advice, Instant::now(), SystemTime::now());
    let mut scheduled = false;
    let mut recheck_after_change = false;
    let mut not_before = schedule.as_ref().ok().map(|schedule| schedule.not_before);
    let mut next_reconcile = Instant::now() + IDLE_BACKGROUND_RECONCILE_INTERVAL;

    loop {
        if stop_before_wait || cancellation.is_cancelled() || pending_io_error.is_some() {
            return stop_provider_retry(runtime, adapter, None, disconnected, pending_io_error);
        }
        if let Ok(schedule) = &schedule
            && Instant::now() >= schedule.wait_deadline
            && !provider.request_interruption_pending()
        {
            let reason = format!(
                "the 30-second wait limit expired before retry time {}",
                crate::view::retry_time_utc(schedule.retry_at_unix_ms)
            );
            return stop_provider_retry(
                runtime,
                adapter,
                Some((&reason, scheduled)),
                disconnected,
                pending_io_error,
            );
        }
        if Instant::now() >= next_reconcile {
            next_reconcile = Instant::now() + IDLE_BACKGROUND_RECONCILE_INTERVAL;
        }
        if service_background_owner(runtime, adapter)? {
            recheck_after_change = scheduled;
            match adapter.state_changed(runtime, *emitted_cursor) {
                Ok(OwnerControl::Continue) => *emitted_cursor = runtime.cursor(),
                Ok(OwnerControl::Exit) => {
                    *disconnected = true;
                    cancellation.cancel();
                }
                Err(error) => {
                    *pending_io_error = Some(error);
                    *disconnected = true;
                    cancellation.cancel();
                }
            }
            continue;
        }
        match receiver.try_recv() {
            Ok(event) => {
                recheck_after_change |= handle_provider_boundary_event(
                    runtime,
                    adapter,
                    event,
                    &cancellation,
                    disconnected,
                    scheduled,
                )?;
                continue;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                return Err(io::Error::other(
                    "owner channel disconnected during Provider retry",
                ));
            }
        }

        // The monitor supplies the actual cancellation/deadline source. Wait for its
        // event rather than converting an already-expired child into a failed Turn.
        if provider.request_interruption_pending() {
            match receiver.recv_timeout(IDLE_BACKGROUND_RECONCILE_INTERVAL) {
                Ok(event) => {
                    recheck_after_change |= handle_provider_boundary_event(
                        runtime,
                        adapter,
                        event,
                        &cancellation,
                        disconnected,
                        scheduled,
                    )?;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other(
                        "child monitor disconnected during Provider retry",
                    ));
                }
            }
            continue;
        }

        let schedule = match &schedule {
            Ok(schedule) => schedule,
            Err(reason) => {
                return stop_provider_retry(
                    runtime,
                    adapter,
                    Some((reason, false)),
                    disconnected,
                    pending_io_error,
                );
            }
        };
        let now = Instant::now();
        if now >= schedule.wait_deadline {
            let reason = format!(
                "the 30-second wait limit expired before retry time {}",
                crate::view::retry_time_utc(schedule.retry_at_unix_ms)
            );
            return stop_provider_retry(
                runtime,
                adapter,
                Some((&reason, scheduled)),
                disconnected,
                pending_io_error,
            );
        }
        let target = not_before.expect("a valid retry schedule has a monotonic deadline");
        if scheduled && recheck_after_change {
            recheck_after_change = false;
            if let Some(reason) = check_provider_successor(runtime, provider, target)? {
                if provider.request_interruption_pending() {
                    continue;
                }
                return stop_provider_retry(
                    runtime,
                    adapter,
                    Some((&reason, true)),
                    disconnected,
                    pending_io_error,
                );
            }
            if provider.request_interruption_pending() {
                continue;
            }
        }
        if !scheduled || now >= target {
            let wall_deadline = UNIX_EPOCH
                .checked_add(Duration::from_millis(schedule.retry_at_unix_ms))
                .expect("the retry schedule has a representable wall deadline");
            let wall_delay = wall_deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            if scheduled && wall_delay > schedule.wait_deadline.saturating_duration_since(now) {
                let reason = format!(
                    "retry time {} is beyond the remaining 30-second wait limit",
                    crate::view::retry_time_utc(schedule.retry_at_unix_ms)
                );
                return stop_provider_retry(
                    runtime,
                    adapter,
                    Some((&reason, scheduled)),
                    disconnected,
                    pending_io_error,
                );
            }
            let candidate = if scheduled { now + wall_delay } else { target };
            if candidate > schedule.wait_deadline {
                let reason = format!(
                    "retry time {} is beyond the remaining 30-second wait limit",
                    crate::view::retry_time_utc(schedule.retry_at_unix_ms)
                );
                return stop_provider_retry(
                    runtime,
                    adapter,
                    Some((&reason, scheduled)),
                    disconnected,
                    pending_io_error,
                );
            }
            if let Some(reason) = check_provider_successor(runtime, provider, candidate)? {
                if provider.request_interruption_pending() {
                    continue;
                }
                return stop_provider_retry(
                    runtime,
                    adapter,
                    Some((&reason, scheduled)),
                    disconnected,
                    pending_io_error,
                );
            }
            if provider.request_interruption_pending() {
                continue;
            }
            if Instant::now() >= schedule.wait_deadline {
                continue;
            }
            match receiver.try_recv() {
                Ok(event) => {
                    recheck_after_change |= handle_provider_boundary_event(
                        runtime,
                        adapter,
                        event,
                        &cancellation,
                        disconnected,
                        scheduled,
                    )?;
                    continue;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other(
                        "owner channel disconnected during Provider retry",
                    ));
                }
            }
            if !scheduled {
                runtime
                    .schedule_provider_retry(attempt_id.clone(), schedule.retry_at_unix_ms)
                    .map_err(session_io_error)?;
                scheduled = true;
                match adapter.state_changed(runtime, *emitted_cursor) {
                    Ok(OwnerControl::Continue) => *emitted_cursor = runtime.cursor(),
                    Ok(OwnerControl::Exit) => {
                        *disconnected = true;
                        cancellation.cancel();
                    }
                    Err(error) => {
                        *pending_io_error = Some(error);
                        *disconnected = true;
                        cancellation.cancel();
                    }
                }
                continue;
            }
            if wall_delay > Duration::ZERO {
                not_before = Some(candidate);
                continue;
            }
            // Recheck the absolute time after preflight; a clock change must not
            // move the physical request ahead of the Provider's lower bound.
            if SystemTime::now() < wall_deadline {
                continue;
            }
            if provider.request_interruption_pending() || Instant::now() >= schedule.wait_deadline {
                continue;
            }
            let completion = runtime.resume_provider_retry(attempt_id);
            return finish_dispatch_completion(runtime, adapter, completion, pending_io_error);
        }
        let wait = target
            .saturating_duration_since(now)
            .min(schedule.wait_deadline.saturating_duration_since(now))
            .min(next_reconcile.saturating_duration_since(now));
        match receiver.recv_timeout(wait) {
            Ok(event) => {
                recheck_after_change |= handle_provider_boundary_event(
                    runtime,
                    adapter,
                    event,
                    &cancellation,
                    disconnected,
                    scheduled,
                )?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(
                    "owner channel disconnected during Provider retry",
                ));
            }
        }
    }
}

fn interrupt_undispatched_step(runtime: &mut SessionRuntime, step: RuntimeStep) -> io::Result<()> {
    if matches!(&step, RuntimeStep::Blocked(_)) {
        return Ok(());
    }
    let turn = runtime.projection().current_turn();
    let active =
        turn.is_some_and(|turn| turn.lifecycle() == codepursuit_core::TurnLifecycle::Active);
    let stopped_turn_with_compaction =
        runtime.compaction_in_progress() && turn.is_some_and(|turn| turn.terminal().is_some());
    if active || stopped_turn_with_compaction {
        let command_id = CommandId::new(format!(
            "{}:owner-interface-interrupt:r{}",
            runtime.projection().session_id().as_str(),
            runtime.projection().revision().0,
        ))
        .expect("Session and revision form an internal interrupt command ID");
        runtime
            .request_interrupt_step(command_id)
            .map_err(|error| io::Error::other(error.to_string()))?;
    }

    let dispatches = match step {
        RuntimeStep::EffectDispatch(dispatch) => vec![*dispatch],
        RuntimeStep::ParallelEffectDispatch(dispatches) => dispatches,
        RuntimeStep::ProviderDispatch { attempt_id, .. } => {
            // The owner still holds this request, so the Provider never saw it.
            let compaction = runtime.compaction_in_progress();
            return match runtime.cancel_undispatched_provider_step(attempt_id) {
                Ok(RuntimeStep::Blocked(codepursuit_core::RuntimeProgress::Terminal(_)))
                | Err(SessionRuntimeError::CompactionInterrupted) => Ok(()),
                Err(SessionRuntimeError::Runtime(RuntimeDriverError::Port { source, .. }))
                | Err(SessionRuntimeError::TurnCompaction(RuntimeDriverError::Port {
                    source,
                    ..
                })) if compaction
                    && source.kind() == &RuntimePortErrorKind::ProviderDispatchNotStarted =>
                {
                    Ok(())
                }
                Ok(_) => Err(io::Error::other(
                    "undispatched Provider request did not settle",
                )),
                Err(error) => Err(io::Error::other(error.to_string())),
            };
        }
        RuntimeStep::Blocked(_) => unreachable!("blocked steps were handled before interrupting"),
    };
    for dispatch in dispatches {
        let request = dispatch.request();
        let effect_id = request.effect().effect_id().clone();
        let result = ToolResult::text(
            "Tool was interrupted before it was dispatched".to_owned(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .expect("fixed interrupted Tool result is valid");
        runtime
            .record_parallel_effect_result_step(
                request.attempt_id().clone(),
                request.intent().tool_call_id().clone(),
                request.intent().digest().clone(),
                effect_id.clone(),
                Ok(ToolHandlerReturn::new(
                    effect_id,
                    EffectOutcome::Cancelled,
                    result,
                )),
            )
            .map_err(|error| io::Error::other(error.to_string()))?;
    }
    if active
        || runtime
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.lifecycle() == codepursuit_core::TurnLifecycle::Interrupting)
    {
        runtime
            .recover_step()
            .map_err(|error| io::Error::other(error.to_string()))?;
    }
    Ok(())
}

fn drive_parallel_effect_batch<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    sender: &SyncSender<OwnerEvent<A::Input>>,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    dispatches: Vec<EffectDispatch>,
    disconnected: &mut bool,
    pending_io_error: &mut Option<io::Error>,
) -> io::Result<RuntimeStep> {
    if dispatches.len() != 2 {
        return Err(io::Error::other(
            "the owner received an invalid parallel effect batch size",
        ));
    }
    let mut pending_calls: Vec<_> = dispatches
        .iter()
        .map(|dispatch| {
            (
                dispatch.request().attempt_id().clone(),
                dispatch.request().intent().tool_call_id().clone(),
            )
        })
        .collect();
    let cancellations: Vec<_> = dispatches
        .iter()
        .map(|_| ProcessCancellation::default())
        .collect();
    let batch_cancellation = BatchEffectCancellation(cancellations.clone());
    let workspace = runtime.workspace_handle();
    let linked_workspace = runtime.linked_workspace_handle();
    let git_read_cache = runtime.git_read_cache_handle();
    let references = runtime.reference_directories_handle();
    let mcp = runtime.mcp_registry_handle();
    let lsp = runtime.lsp_registry_handle();
    let research = runtime.research_registry_handle();
    let hooks = runtime.hook_registry_handle();
    let process_environment = runtime.process_environment();
    let host_process_environment = runtime.host_process_environment();
    let workspace_images = runtime.workspace_images();
    let isolated_coding_child =
        runtime.builtin_tool_policy() == crate::session::BuiltinToolPolicy::IsolatedCodingChild;
    let tool_output_store = runtime.tool_output_store_handle();
    let process_output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync> = Arc::new(|_| {});
    let mut journal_error = None;
    let mut execution_error = None;

    thread::scope(|scope| -> io::Result<()> {
        for (dispatch, cancellation) in dispatches.into_iter().zip(cancellations) {
            let done_sender = sender.clone();
            let worker_workspace = Arc::clone(&workspace);
            let worker_linked_workspace = linked_workspace.clone();
            let worker_git_read_cache = Arc::clone(&git_read_cache);
            let worker_references = Arc::clone(&references);
            let worker_mcp = mcp.clone();
            let worker_lsp = lsp.clone();
            let worker_research = research.clone();
            let worker_hooks = hooks.clone();
            let worker_process_environment = process_environment.clone();
            let worker_host_process_environment = host_process_environment.clone();
            let worker_tool_output_store = tool_output_store.clone();
            let worker_process_output = Arc::clone(&process_output);
            let worker_cancellation = cancellation.clone();
            let attempt_id = dispatch.request().attempt_id().clone();
            let tool_call_id = dispatch.request().intent().tool_call_id().clone();
            let intent_digest = dispatch.request().intent().digest().clone();
            let effect_id = dispatch.request().effect().effect_id().clone();
            scope.spawn(move || {
                let mut executor = ProductEffectExecutor::new(
                    worker_workspace.as_ref(),
                    worker_mcp,
                    worker_lsp,
                    worker_research,
                    worker_hooks,
                    worker_cancellation,
                    worker_process_output,
                    worker_process_environment,
                    worker_host_process_environment,
                    Some(worker_tool_output_store),
                    worker_git_read_cache,
                )
                .with_workspace_images(workspace_images)
                .with_isolated_coding_child(isolated_coding_child)
                .with_linked_workspace(worker_linked_workspace.as_deref())
                .with_references(worker_references.as_slice());
                let completion = run_dispatch_worker(|| executor.execute(dispatch));
                assert!(
                    done_sender
                        .send(OwnerEvent::EffectDone {
                            attempt_id,
                            tool_call_id,
                            intent_digest,
                            effect_id,
                            completion,
                        })
                        .is_ok(),
                    "the owner receiver remains connected during parallel effects"
                );
            });
        }

        while !pending_calls.is_empty() {
            if journal_error.is_none()
                && pending_io_error.is_none()
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                *pending_io_error = Some(error);
                *disconnected = true;
                batch_cancellation.cancel();
            }
            let event = receiver.recv().map_err(|_| {
                io::Error::other("the owner sender disconnected while draining parallel effects")
            })?;
            if journal_error.is_none()
                && pending_io_error.is_none()
                && !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
                && let Err(error) = service_background_owner(runtime, adapter)
            {
                *pending_io_error = Some(error);
                *disconnected = true;
                batch_cancellation.cancel();
            }
            let mut active_journal_failure = None;
            match event {
                OwnerEvent::EffectDone {
                    attempt_id,
                    tool_call_id,
                    intent_digest,
                    effect_id,
                    completion,
                } => {
                    let Some(index) = pending_calls.iter().position(|(attempt, call)| {
                        attempt == &attempt_id && call == &tool_call_id
                    }) else {
                        unreachable!("each parallel effect publishes one owned completion")
                    };
                    pending_calls.remove(index);
                    let completion = match completion {
                        Ok(completion) => completion,
                        Err(_) => {
                            execution_error.get_or_insert_with(|| {
                                RuntimePortError::new("parallel effect worker panicked")
                            });
                            continue;
                        }
                    };
                    match completion {
                        Err(error) => {
                            execution_error.get_or_insert(error);
                        }
                        Ok(completion) if journal_error.is_none() => {
                            if let Err(error) = runtime.record_parallel_effect_result_step(
                                attempt_id,
                                tool_call_id,
                                intent_digest,
                                effect_id,
                                Ok(completion),
                            ) {
                                batch_cancellation.cancel();
                                journal_error = Some(error);
                            }
                        }
                        Ok(_) => {}
                    }
                }
                event if journal_error.is_some() => {
                    let _ = event;
                }
                event => {
                    if let Err(error) = handle_active_event_with_journal_failure(
                        runtime,
                        adapter,
                        event,
                        &batch_cancellation,
                        disconnected,
                        &mut active_journal_failure,
                    ) {
                        pending_io_error.get_or_insert(error);
                        *disconnected = true;
                        batch_cancellation.cancel();
                    }
                    if journal_error.is_none() {
                        journal_error = active_journal_failure;
                    }
                }
            }
        }
        Ok(())
    })?;

    if let Some(error) = journal_error {
        return Err(session_io_error(error));
    }
    let completion = match execution_error {
        Some(source) => Err(SessionRuntimeError::Runtime(RuntimeDriverError::Port {
            boundary: "effect executor",
            source,
        })),
        None => runtime.advance_parallel_effect_batch_step(),
    };
    finish_dispatch_completion(runtime, adapter, completion, pending_io_error)
}

fn coding_launch_result(
    effect_id: EffectId,
    state: &str,
    task_id: Option<&str>,
    child_session_id: Option<&str>,
    detail: &str,
    outcome: EffectOutcome,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let result = ToolResult::json(
        json!({"schema_version": 1, "operation": CODING_OPERATION, "state": state,
            "task_id": task_id, "child_session_id": child_session_id, "detail": detail})
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .map_err(|error| RuntimePortError::new(error.to_string()))?;
    Ok(ToolHandlerReturn::new(effect_id, outcome, result))
}

pub(crate) fn present_background_coding_prompt_updates<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
) -> io::Result<()> {
    use crate::coding_tasks::CodingTaskPromptUpdate;
    while let Some((task_id, update)) = runtime.take_background_coding_prompt_update() {
        let forwarded = match update {
            CodingTaskPromptUpdate::Changed(Some(task_prompt)) => {
                let mut prompt = task_prompt.prompt;
                prompt.risk = format!("Background task {task_id}. {}", prompt.risk);
                CodingChildPromptUpdate::changed(Some(prompt))
            }
            CodingTaskPromptUpdate::Changed(None) => CodingChildPromptUpdate::changed(None),
            CodingTaskPromptUpdate::ResponseAccepted(response) => {
                CodingChildPromptUpdate::ResponseAccepted(Box::new(CodingChildResponse {
                    binding: response.binding.child,
                    decision: response.decision,
                    rejection_note: response.rejection_note,
                }))
            }
            CodingTaskPromptUpdate::ResponseRejected(response) => {
                CodingChildPromptUpdate::ResponseRejected(Box::new(CodingChildResponse {
                    binding: response.binding.child,
                    decision: response.decision,
                    rejection_note: response.rejection_note,
                }))
            }
        };
        adapter.background_coding_prompt_changed(runtime, &task_id, forwarded)?;
    }
    Ok(())
}

fn service_background_owner<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
) -> io::Result<bool> {
    let changed = runtime
        .reconcile_background_tasks_with_changes()
        .map_err(session_io_error)?;
    if changed {
        adapter.background_tasks_changed();
    }
    present_background_coding_prompt_updates(runtime, adapter)?;
    Ok(changed)
}

fn cancel_coding_after_owner_error(runtime: &SessionRuntime, error: io::Error) -> io::Error {
    match runtime.cancel_background_coding_workers() {
        Ok(()) => error,
        Err(cleanup) => {
            io::Error::other(format!("{error}; coding worker cleanup failed: {cleanup}"))
        }
    }
}

fn route_background_coding_response<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    response: &CodingChildResponse,
) -> io::Result<bool> {
    let task_id = adapter.background_coding_response_task(response);
    match runtime.route_background_coding_response(response) {
        Ok(true) => Ok(true),
        Ok(false) if task_id.is_some() => {
            adapter.background_coding_prompt_changed(
                runtime,
                task_id.as_deref().expect("task ID was checked"),
                CodingChildPromptUpdate::ResponseRejected(Box::new(response.clone())),
            )?;
            Ok(true)
        }
        Ok(false) => Ok(false),
        Err(detail) => {
            if let Some(task_id) = task_id {
                adapter.background_coding_prompt_changed(
                    runtime,
                    &task_id,
                    CodingChildPromptUpdate::ResponseRejected(Box::new(response.clone())),
                )?;
            } else {
                adapter
                    .coding_child_prompt_changed(runtime, CodingChildPromptUpdate::StaleResponse)?;
            }
            adapter.problem(
                runtime,
                &InterfaceProblem {
                    code: "background_coding.response".to_owned(),
                    message: detail,
                    cause_class: InterfaceCauseClass::Conflict,
                    remediation: "review the current coding task approval".to_owned(),
                },
            )?;
            Ok(true)
        }
    }
}

fn research_launch_result(
    effect_id: EffectId,
    state: &str,
    task_id: Option<&str>,
    session_id: Option<&str>,
    detail: Option<&str>,
    outcome: EffectOutcome,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let result = ToolResult::json(
        json!({
            "schema_version": 1,
            "operation": RESEARCH_OPERATION,
            "state": state,
            "task_id": task_id,
            "session_id": session_id,
            "detail": detail,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .map_err(|error| RuntimePortError::new(error.to_string()))?;
    Ok(ToolHandlerReturn::new(effect_id, outcome, result))
}

fn background_process_capacity_failure(
    effect_id: EffectId,
    operation: &str,
    maximum: usize,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let result = ToolResult::json(
        json!({
            "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": operation,
            "state": "failed",
            "ready": false,
            "termination": "not_started",
            "exit_code": null,
            "stdout": "",
            "stdout_truncated": false,
            "stdout_omitted_bytes": 0,
            "stderr": "",
            "stderr_truncated": false,
            "stderr_omitted_bytes": 0,
            "error": "background_task_capacity",
            "detail": format!(
                "this Session already has the maximum of {maximum} live background tasks"
            ),
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .map_err(|error| RuntimePortError::new(error.to_string()))?;
    Ok(ToolHandlerReturn::new(
        effect_id,
        EffectOutcome::Failed,
        result,
    ))
}

fn goal_terminal_background_effect_failure(
    effect_id: EffectId,
    operation: &str,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let detail = "a completed or blocked Session Goal Turn cannot start new background work";
    if operation == RESEARCH_OPERATION {
        return research_launch_result(
            effect_id,
            "failed",
            None,
            None,
            Some(detail),
            EffectOutcome::Failed,
        );
    }
    let result = ToolResult::json(
        json!({
            "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": operation,
            "state": "failed",
            "ready": false,
            "termination": "not_started",
            "exit_code": null,
            "sandbox": "strong",
            "filesystem": "workspace_read_write",
            "network": "denied",
            "error": "goal_terminal",
            "detail": detail,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .map_err(|error| RuntimePortError::new(error.to_string()))?;
    Ok(ToolHandlerReturn::new(
        effect_id,
        EffectOutcome::Failed,
        result,
    ))
}

fn background_task_terminal_json(result: &ToolHandlerReturn, state: &str) -> String {
    match result.result().content() {
        ToolResultContent::Json(json) => json.to_owned(),
        ToolResultContent::Text(text) => json!({
            "state": state,
            "detail": text,
        })
        .to_string(),
    }
}

fn run_dispatch_worker<T>(
    dispatch: impl FnOnce() -> Result<T, RuntimePortError>,
) -> thread::Result<Result<T, RuntimePortError>> {
    catch_unwind(AssertUnwindSafe(dispatch))
}

fn resume_dispatch_worker<T>(
    completion: thread::Result<Result<T, RuntimePortError>>,
) -> Result<T, RuntimePortError> {
    completion.unwrap_or_else(|panic| resume_unwind(panic))
}

fn settle_terminal_turn_guidance<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
) -> io::Result<()> {
    if let Some(guidance) = runtime.take_terminal_pending_turn_guidance() {
        if runtime.tracks_interactive_input(guidance.command_id()) {
            if runtime.has_reserved_interactive_input(guidance.command_id()) {
                let outcome = runtime
                    .settle_interactive_input(guidance.command_id(), None)
                    .map_err(session_io_error)?;
                adapter.interactive_input_settled(runtime, &outcome)?;
            }
        } else if let Err(error) = adapter.turn_guidance_unapplied(runtime, &guidance) {
            runtime.restore_pending_turn_guidance(guidance);
            return Err(error);
        }
    }
    Ok(())
}

fn settle_unstarted_interactive<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    command: &RuntimeCommand,
) -> io::Result<()> {
    let command_id = match command {
        RuntimeCommand::StartTurn { command_id, .. }
        | RuntimeCommand::SteerTurn { command_id, .. } => command_id,
        _ => unreachable!("interactive actions carry StartTurn or SteerTurn"),
    };
    let outcome = runtime
        .settle_interactive_input(command_id, None)
        .map_err(session_io_error)?;
    adapter.interactive_input_settled(runtime, &outcome)
}

fn finish_dispatch_completion<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    completion: Result<RuntimeStep, impl Into<ProviderCompletionError>>,
    pending_io_error: &mut Option<io::Error>,
) -> io::Result<RuntimeStep> {
    let completion = completion.map_err(Into::into);
    for outcome in runtime
        .settle_pending_interactive_inputs(
            completion
                .as_ref()
                .err()
                .map(ProviderCompletionError::as_error),
        )
        .map_err(session_io_error)?
    {
        if !matches!(
            outcome,
            InteractiveInputOutcome::InProgress { .. }
                | InteractiveInputOutcome::PendingGuidance(_)
        ) {
            adapter.interactive_input_settled(runtime, &outcome)?;
        }
    }
    match completion {
        Ok(step) => Ok(step),
        Err(ProviderCompletionError::GoalAdmission(error)) => Err(session_io_error(error)),
        Err(ProviderCompletionError::Runtime(error)) => {
            if is_journal_error(&error) {
                return Err(session_io_error(error));
            }
            if pending_io_error.is_none()
                && let Err(output_error) =
                    adapter.problem(runtime, &pending_guidance_problem(runtime, &error))
            {
                *pending_io_error = Some(output_error);
            }
            runtime.recover_step().map_err(session_io_error)
        }
    }
}

fn is_journal_error(error: &SessionRuntimeError) -> bool {
    matches!(
        error,
        SessionRuntimeError::Runtime(RuntimeDriverError::Port {
            boundary: "journal",
            ..
        }) | SessionRuntimeError::Storage(
            SqliteJournalError::CommitOutcomeUnknown { .. }
                | SqliteJournalError::BackgroundTaskCommitOutcomeUnknown { .. }
                | SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown { .. }
                | SqliteJournalError::BackgroundCodingTaskCommitOutcomeUnknown { .. }
                | SqliteJournalError::BackgroundCodingTaskConflict { .. }
        )
    )
}

// A failed summary can still cost a request. A local abort alone cannot tell
// us whether the request reached the service.
fn compaction_dispatch_evidence(
    completion: &Result<Vec<ProviderEvent>, RuntimePortError>,
) -> Option<bool> {
    use codepursuit_core::ProviderTerminalCause;
    let events = match completion {
        Err(error) if error.kind() == &RuntimePortErrorKind::ProviderDispatchNotStarted => {
            return Some(false);
        }
        Err(_) => return None,
        Ok(events) => events,
    };
    events.iter().find_map(|event| match event {
        ProviderEvent::Terminal { terminal, .. } => match terminal.cause() {
            Some(ProviderTerminalCause::NotDispatched) => Some(false),
            Some(
                ProviderTerminalCause::LocalTransportAbort
                | ProviderTerminalCause::UnconfirmedCancellation
                | ProviderTerminalCause::AbnormalEof,
            ) => None,
            _ => Some(true),
        },
        ProviderEvent::TransportEnded { .. } | ProviderEvent::DiagnosticObserved { .. } => None,
        _ => Some(true),
    })
}

fn settle_goal_request(
    store: &SessionGoalStore,
    session_id: &SessionId,
    ticket: &GoalRequestTicket,
    attempt_id: &ModelAttemptId,
    completion: &Result<Vec<ProviderEvent>, RuntimePortError>,
) -> Result<(), GoalStorageError> {
    match completion {
        Ok(events) => store.settle(
            session_id,
            ticket,
            provider_usage_tokens(events, attempt_id),
        ),
        Err(error) if error.kind() == &RuntimePortErrorKind::ProviderDispatchNotStarted => {
            store.settle_not_started(session_id, ticket)
        }
        Err(_) => store.settle(session_id, ticket, None),
    }
    .map(|_| ())
}

fn present_live_signal<A: OwnerAdapter>(
    adapter: &mut A,
    slot: &LiveSignalSlot,
    disconnected: &mut bool,
    pending_io_error: &mut Option<io::Error>,
) {
    if *disconnected {
        return;
    }
    let Some((signal, stats)) = slot.take() else {
        return;
    };
    if let Err(error) = adapter.live_signal(signal, stats) {
        pending_io_error.get_or_insert(error);
        *disconnected = true;
    }
}

fn present_process_output<A: OwnerAdapter>(
    adapter: &mut A,
    slot: &ProcessLiveSlot,
    disconnected: &mut bool,
    pending_io_error: &mut Option<io::Error>,
) {
    if *disconnected {
        return;
    }
    let Some(output) = slot.take() else {
        return;
    };
    if let Err(error) = adapter.process_output(output) {
        pending_io_error.get_or_insert(error);
        *disconnected = true;
    }
}

fn drain_background_research_events<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    receiver: &Receiver<OwnerEvent<A::Input>>,
    cancellation: &ProcessCancellation,
    disconnected: &mut bool,
) -> io::Result<()> {
    if let Err(error) = service_background_owner(runtime, adapter) {
        cancellation.cancel();
        return Err(error);
    }
    while !cancellation.is_cancelled() {
        let event = match receiver.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                unreachable!("the owner sender remains connected during effect dispatch")
            }
        };
        if let Err(error) = handle_active_event(runtime, adapter, event, cancellation, disconnected)
        {
            cancellation.cancel();
            return Err(error);
        }
    }
    Ok(())
}

fn handle_active_event<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    event: OwnerEvent<A::Input>,
    cancellation: &dyn DispatchCancellation,
    disconnected: &mut bool,
) -> io::Result<()> {
    if !matches!(&event, OwnerEvent::Eof | OwnerEvent::InputError(_))
        && let Err(error) = service_background_owner(runtime, adapter)
    {
        cancellation.cancel();
        return Err(error);
    }
    match event {
        OwnerEvent::Eof => {
            // Closing the input stream does not revoke a Turn the client already
            // accepted. Keep its Provider request alive until completion; an
            // explicit Interrupt remains the cancellation path.
            adapter.input_closed(runtime)?;
            *disconnected = true;
        }
        OwnerEvent::InputError(error) => {
            cancellation.cancel();
            return match runtime.cancel_background_coding_workers() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!(
                    "{error}; coding worker cleanup failed: {cleanup}"
                ))),
            };
        }
        OwnerEvent::Input(input) => {
            let action = adapter.action(input, runtime)?;
            handle_active_action(runtime, adapter, action, cancellation, disconnected)?;
        }
        OwnerEvent::ProcessLiveWake => {
            if matches!(
                adapter.state_changed(runtime, runtime.cursor())?,
                OwnerControl::Exit
            ) {
                *disconnected = true;
            }
        }
        OwnerEvent::CodingChildPromptChanged(_) => {
            adapter.coding_child_prompt_changed(runtime, CodingChildPromptUpdate::changed(None))?;
        }
        OwnerEvent::ProviderDone { .. }
        | OwnerEvent::ModelsDone(_)
        | OwnerEvent::ProviderLiveWake
        | OwnerEvent::PermissionReviewDone { .. }
        | OwnerEvent::EffectDone { .. }
        | OwnerEvent::ReviewPreflightDone
        | OwnerEvent::ReviewChildOutput(_)
        | OwnerEvent::ReviewChildDone { .. }
        | OwnerEvent::LocalShellDone { .. } => {
            unreachable!("worker completion is handled by its active dispatch")
        }
    }
    Ok(())
}

fn handle_active_event_with_journal_failure<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    event: OwnerEvent<A::Input>,
    cancellation: &dyn DispatchCancellation,
    disconnected: &mut bool,
    journal_failure: &mut Option<SessionRuntimeError>,
) -> io::Result<()> {
    match event {
        OwnerEvent::Input(input) => {
            let action = adapter.action(input, runtime)?;
            handle_active_action_with_journal_failure(
                runtime,
                adapter,
                action,
                cancellation,
                disconnected,
                Some(journal_failure),
            )?;
        }
        OwnerEvent::ProcessLiveWake => {
            if let Err(error) = runtime.reconcile_background_tasks_with_changes() {
                return capture_batch_journal_failure(error, cancellation, journal_failure);
            }
            present_background_coding_prompt_updates(runtime, adapter)?;
            if matches!(
                adapter.state_changed(runtime, runtime.cursor())?,
                OwnerControl::Exit
            ) {
                *disconnected = true;
            }
        }
        event => handle_active_event(runtime, adapter, event, cancellation, disconnected)?,
    }
    Ok(())
}

fn handle_active_action<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    action: OwnerAction<A::Metadata>,
    cancellation: &dyn DispatchCancellation,
    disconnected: &mut bool,
) -> io::Result<()> {
    handle_active_action_with_journal_failure(
        runtime,
        adapter,
        action,
        cancellation,
        disconnected,
        None,
    )
}

fn handle_active_action_with_journal_failure<A: OwnerAdapter>(
    runtime: &mut SessionRuntime,
    adapter: &mut A,
    action: OwnerAction<A::Metadata>,
    cancellation: &dyn DispatchCancellation,
    disconnected: &mut bool,
    mut journal_failure: Option<&mut Option<SessionRuntimeError>>,
) -> io::Result<()> {
    match action {
        OwnerAction::Ignore => {}
        OwnerAction::RenameSession { command } => {
            if matches!(
                apply_session_name(runtime, adapter, command)?,
                OwnerControl::Exit
            ) {
                *disconnected = true;
            }
        }
        OwnerAction::ListPermissionRules => {
            if matches!(
                adapter.permission_rules_changed(runtime, None)?,
                OwnerControl::Exit
            ) {
                *disconnected = true;
            }
        }
        OwnerAction::RevokePermissionRule { id } => {
            let notice = revoke_permission_rule_notice(runtime, id.as_deref());
            if matches!(
                adapter.permission_rules_changed(runtime, Some(&notice))?,
                OwnerControl::Exit
            ) {
                *disconnected = true;
            }
        }
        OwnerAction::Exit => {
            cancellation.cancel();
            *disconnected = true;
        }
        OwnerAction::ExitWithoutSaving => {
            if discard_owner_input(runtime, adapter)? {
                cancellation.cancel();
                *disconnected = true;
            }
        }
        OwnerAction::CodingChildResponse { response } => {
            if !route_background_coding_response(runtime, adapter, &response)? {
                adapter
                    .coding_child_prompt_changed(runtime, CodingChildPromptUpdate::StaleResponse)?;
            }
        }
        OwnerAction::Compact { .. }
        | OwnerAction::CancelModelDiscovery
        | OwnerAction::ListModels
        | OwnerAction::SelectModel { .. }
        | OwnerAction::SelectLanguage { .. }
        | OwnerAction::SetPermissionMode { .. }
        | OwnerAction::SetCollaborationMode { .. }
        | OwnerAction::McpReload { .. }
        | OwnerAction::AllowTurnEdits { .. }
        | OwnerAction::AllowRepeatedMcpCall { .. }
        | OwnerAction::Checkpoint { .. }
        | OwnerAction::RewindPreview { .. }
        | OwnerAction::RewindApply { .. }
        | OwnerAction::DirectReview { .. }
        | OwnerAction::LocalShell { .. }
        | OwnerAction::SelectProject
        | OwnerAction::ApplyConfiguration
        | OwnerAction::SwitchSession { .. } => {
            adapter.problem(runtime, &command_in_progress_problem())?;
        }
        OwnerAction::Command {
            command,
            cursor,
            metadata,
        } => match command {
            RuntimeCommand::Observe { .. } => {
                adapter.accepted(&metadata)?;
                settle_terminal_turn_guidance(runtime, adapter)?;
                if matches!(adapter.state_changed(runtime, cursor)?, OwnerControl::Exit) {
                    *disconnected = true;
                }
            }
            RuntimeCommand::Interrupt { command_id, .. } => {
                if runtime.projection().current_turn().is_some_and(|turn| {
                    turn.lifecycle() == codepursuit_core::TurnLifecycle::Interrupting
                }) {
                    adapter.problem(runtime, &command_in_progress_problem())?;
                    return Ok(());
                }
                adapter.accepted(&metadata)?;
                match runtime.request_interrupt_step(command_id) {
                    Ok(()) => {
                        cancellation.cancel();
                        let stopped = runtime.stop_all_background_tasks();
                        if let Err(error) = stopped {
                            if is_journal_error(&error) {
                                cancellation.cancel();
                                if let Some(journal_failure) = journal_failure.take() {
                                    *journal_failure = Some(error);
                                    return Ok(());
                                }
                                return Err(session_io_error(error));
                            }
                            adapter.problem(runtime, &session_problem(&error))?;
                            return Ok(());
                        }
                    }
                    Err(error) => {
                        if is_journal_error(&error) {
                            cancellation.cancel();
                            if let Some(journal_failure) = journal_failure.take() {
                                *journal_failure = Some(error);
                                return Ok(());
                            }
                            return Err(session_io_error(error));
                        }
                        adapter.problem(runtime, &session_problem(&error))?;
                        return Ok(());
                    }
                }
                settle_terminal_turn_guidance(runtime, adapter)?;
                if matches!(adapter.state_changed(runtime, cursor)?, OwnerControl::Exit) {
                    *disconnected = true;
                }
            }
            RuntimeCommand::SteerTurn {
                command_id,
                turn_id,
                input,
                ..
            } => {
                match runtime.steer_turn_step(command_id.clone(), turn_id, input) {
                    Ok(()) => adapter.accepted(&metadata)?,
                    Err(error) => adapter.problem(
                        runtime,
                        &guidance_problem_with_command_id(&error, &command_id),
                    )?,
                }
                if matches!(adapter.state_changed(runtime, cursor)?, OwnerControl::Exit) {
                    *disconnected = true;
                }
            }
            RuntimeCommand::StartTurn { .. }
            | RuntimeCommand::Approval { .. }
            | RuntimeCommand::UserResponse { .. } => {
                adapter.problem(runtime, &command_in_progress_problem())?;
            }
        },
        OwnerAction::InteractiveCommand {
            command,
            source,
            cursor,
            ..
        } => match command {
            RuntimeCommand::SteerTurn {
                command_id,
                turn_id,
                input,
                ..
            } => {
                let result = runtime.steer_turn_step_with_consumption(
                    command_id.clone(),
                    turn_id,
                    input,
                    source,
                );
                let outcome = runtime
                    .settle_interactive_input(&command_id, result.as_ref().err())
                    .map_err(session_io_error)?;
                adapter.interactive_input_settled(runtime, &outcome)?;
                if let Err(error) = result {
                    adapter.problem(
                        runtime,
                        &guidance_problem_with_command_id(&error, &command_id),
                    )?;
                }
                if matches!(adapter.state_changed(runtime, cursor)?, OwnerControl::Exit) {
                    *disconnected = true;
                }
            }
            command => {
                settle_unstarted_interactive(runtime, adapter, &command)?;
                adapter.problem(runtime, &command_in_progress_problem())?;
            }
        },
        OwnerAction::QueuedStart { .. } | OwnerAction::CapturedStart { .. } => {
            adapter.problem(runtime, &command_in_progress_problem())?;
        }
    }
    Ok(())
}

fn capture_batch_journal_failure(
    error: SessionRuntimeError,
    cancellation: &dyn DispatchCancellation,
    journal_failure: &mut Option<SessionRuntimeError>,
) -> io::Result<()> {
    if is_journal_error(&error) {
        cancellation.cancel();
        *journal_failure = Some(error);
        Ok(())
    } else {
        Err(session_io_error(error))
    }
}

pub(crate) fn command_in_progress_problem() -> InterfaceProblem {
    InterfaceProblem {
        code: "interface.command_in_progress".to_owned(),
        message: "a Session dispatch is still in progress".to_owned(),
        cause_class: InterfaceCauseClass::Conflict,
        remediation: "observe the current state or interrupt the active dispatch".to_owned(),
    }
}

fn revoke_permission_rule_notice(runtime: &mut SessionRuntime, id: Option<&str>) -> String {
    let rules_before = runtime.permission_rules();
    let removed = runtime.revoke_permission_rule(id);
    match (id, removed) {
        (Some(id), true) => format!("Revoked permission rule {id}."),
        (Some(id), false) => format!(
            "No active permission rule with ID {}; no changes were made.",
            crate::terminal_text::terminal_text(id)
        ),
        (None, true) => format!("Revoked all {} permission rule(s).", rules_before.len()),
        (None, false) => "There are no active permission rules to revoke.".to_owned(),
    }
}

fn permission_review_problem(reason: &str) -> InterfaceProblem {
    InterfaceProblem {
        code: "session.permission_review".to_owned(),
        message: reason.to_owned(),
        cause_class: InterfaceCauseClass::Authorization,
        remediation:
            "review the exact operation and scope and choose the pending approval decision"
                .to_owned(),
    }
}

pub(crate) fn extension_loading_problem(kind: &str, detail: &str) -> InterfaceProblem {
    let remediation = if kind == "mcp" {
        "inspect /mcp, fix the selected config or service, then run /mcp reload while the Session is idle; builtin tools remain available"
    } else {
        "inspect the service, fix it, then reopen; builtin tools remain available"
    };
    InterfaceProblem {
        code: format!("{kind}.server_unavailable"),
        message: detail.to_owned(),
        cause_class: InterfaceCauseClass::Recovery,
        remediation: remediation.to_owned(),
    }
}

#[derive(Clone)]
pub(crate) struct QueuedInput {
    pub(crate) queue_id: String,
    pub(crate) input: String,
    pub(crate) attachments: Vec<codepursuit_core::InputAttachmentSelection>,
    pub(crate) guidance: bool,
    pub(crate) blocked: bool,
}

pub(crate) fn can_resume_follow_ups(runtime: &SessionRuntime) -> bool {
    !runtime.compaction_in_progress()
        && runtime
            .projection()
            .current_turn()
            .and_then(|turn| turn.terminal())
            == Some(codepursuit_core::TurnTerminalState::Committed)
}

pub(crate) fn prioritize_follow_up(
    runtime: &mut SessionRuntime,
    queue: &mut VecDeque<QueuedInput>,
    queue_id: &str,
) -> Result<(), String> {
    if queue.iter().any(|entry| entry.blocked) {
        return Err(
            "Reopen the Session to check the unconfirmed queue operation before reordering."
                .to_owned(),
        );
    }
    let index = queue
        .iter()
        .position(|x| x.queue_id == queue_id)
        .ok_or_else(|| {
            "No queued item with that ID. Use /queue to check the current list.".to_owned()
        })?;
    if let Err(error) = runtime.prioritize_follow_up(queue_id) {
        if error.is_follow_up_queue_outcome_unknown() {
            // Until reopen, either the original or the requested head may be durable.
            queue[index].blocked = true;
            queue[0].blocked = true;
            return Err(format!(
                "Queue order could not be confirmed. Reopen this Session before sending. {error}"
            ));
        }
        return Err(format!("Could not reorder the queue. {error}"));
    }
    let entry = queue
        .remove(index)
        .expect("the selected queue item is present");
    queue.push_front(entry);
    Ok(())
}

pub(crate) fn sync_follow_ups(
    runtime: &SessionRuntime,
    queue: &mut VecDeque<QueuedInput>,
    pending: &mut Option<String>,
) -> io::Result<()> {
    let mut durable = runtime
        .follow_up_queue()
        .map_err(|error| io::Error::other(error.to_string()))?
        .into_iter()
        .map(|entry| QueuedInput {
            queue_id: entry.queue_id,
            input: entry.input,
            attachments: entry.attachments,
            guidance: entry.guidance,
            blocked: false,
        })
        .collect::<VecDeque<_>>();
    for queued in std::mem::take(queue) {
        if let Some(index) = durable
            .iter()
            .position(|item| item.queue_id == queued.queue_id)
        {
            let mut item = durable
                .remove(index)
                .expect("the queue item was just located");
            item.blocked = queued.blocked;
            queue.push_back(item);
        } else if queued.blocked {
            // A recall or clear with an unknown outcome still blocks later items.
            queue.push_back(queued);
        }
    }
    queue.extend(durable);
    // Compaction can refresh both clients while the original input still awaits admission.
    if let Some(id) = pending.as_deref()
        && !queue.iter().any(|item| item.queue_id == id)
    {
        *pending = None;
    }
    Ok(())
}

pub(crate) fn turn_in_progress(runtime: &SessionRuntime) -> bool {
    runtime.compaction_in_progress()
        || runtime
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.terminal().is_none())
}

pub(crate) fn compact_focus(input: &str) -> Option<Option<String>> {
    let input = input.trim();
    if input == "/compact" {
        return Some(None);
    }
    input.strip_prefix("/compact ").map(|focus| {
        let focus = focus.trim();
        (!focus.is_empty()).then(|| focus.to_owned())
    })
}

fn session_io_error(error: SessionRuntimeError) -> io::Error {
    let message = session_problem(&error).message;
    match error {
        SessionRuntimeError::Runtime(RuntimeDriverError::Port { source, .. })
        | SessionRuntimeError::TurnCompaction(RuntimeDriverError::Port { source, .. }) => {
            io::Error::other(RuntimePortError::with_kind(source.kind().clone(), message))
        }
        _ => io::Error::other(message),
    }
}

fn compaction_context_problem(error: &codepursuit_core::ContextError) -> Option<InterfaceProblem> {
    let (message, cause_class, remediation) = match error {
        codepursuit_core::ContextError::TokenBudgetExceeded { required, available } => (
            format!(
                "context compaction requires about {required} tokens; local input threshold is {available}; completed Tool results and the previous summary are preserved"
            ),
            InterfaceCauseClass::MalformedInput,
            "retry with a concise /compact focus, or select a model with a larger supported context; no summary was committed",
        ),
        codepursuit_core::ContextError::BudgetExceeded { required, available } => (
            format!(
                "context compaction requires {required} bytes; context budget is {available}; completed Tool results and the previous summary are preserved"
            ),
            InterfaceCauseClass::MalformedInput,
            "retry with a concise /compact focus, or select a model with a larger supported context; no summary was committed",
        ),
        codepursuit_core::ContextError::FragmentTooLarge { observed, maximum } => (
            format!(
                "context compaction contains a {observed}-byte fragment; the maximum is {maximum}; completed Tool results and the previous summary are preserved"
            ),
            InterfaceCauseClass::MalformedInput,
            "retry with a concise /compact focus, or select a model with a larger supported context; no summary was committed",
        ),
        codepursuit_core::ContextError::ImageBudgetExceeded { required, available } => (
            format!(
                "context compaction includes {required} bytes of images; image budget is {available}; completed Tool results and the previous summary are preserved"
            ),
            InterfaceCauseClass::MalformedInput,
            "retry with a concise /compact focus, or select a model with a larger supported context; no summary was committed",
        ),
        codepursuit_core::ContextError::BudgetEncoding { .. } => (
            "context compaction could not evaluate the encoded request budget; completed Tool results and the previous summary are preserved".to_owned(),
            InterfaceCauseClass::Recovery,
            "inspect the selected Provider model, tools, and context configuration, then retry /compact; no summary was committed",
        ),
        codepursuit_core::ContextError::EmptyBudget => (
            "context compaction has no usable context budget".to_owned(),
            InterfaceCauseClass::Recovery,
            "inspect the selected Provider model and context configuration, then retry /compact; no summary was committed",
        ),
        codepursuit_core::ContextError::SummaryEpochAhead { .. }
        | codepursuit_core::ContextError::InvalidSummaryCoverage { .. } => (
            "context compaction produced an invalid summary boundary".to_owned(),
            InterfaceCauseClass::Recovery,
            "inspect the durable Session state before retrying /compact; no summary was committed",
        ),
        codepursuit_core::ContextError::InvalidInstructionSource => (
            "context compaction encountered an invalid instruction source".to_owned(),
            InterfaceCauseClass::Recovery,
            "inspect the configured instruction sources before retrying /compact; no summary was committed",
        ),
        codepursuit_core::ContextError::Attachment { .. } => return None,
    };
    Some(InterfaceProblem {
        code: "session.compaction_failed".to_owned(),
        message,
        cause_class,
        remediation: remediation.to_owned(),
    })
}

fn provider_not_started_problem(detail: &str) -> InterfaceProblem {
    InterfaceProblem {
        code: "session.provider_not_started".to_owned(),
        message: format!("Provider request was not sent: {detail}"),
        cause_class: InterfaceCauseClass::MalformedInput,
        remediation: "correct the request and send again; after changing configuration or credentials, restart and resume this Session, without resetting its database".to_owned(),
    }
}

fn compaction_problem(
    error: &codepursuit_core::RuntimeDriverError,
    active_turn: bool,
) -> Option<InterfaceProblem> {
    match error {
        codepursuit_core::RuntimeDriverError::ResponseRejected(rejection) if active_turn => {
            Some(InterfaceProblem {
                code: match rejection {
                    codepursuit_core::ResponseRejection::ReplayCapacityExceeded { .. } =>
                        "session.compaction_response_replay_capacity_exceeded",
                    codepursuit_core::ResponseRejection::AssistantTextCapacityExceeded { .. } =>
                        "session.compaction_response_assistant_text_capacity_exceeded",
                    codepursuit_core::ResponseRejection::ToolArgumentsCapacityExceeded { .. } =>
                        "session.compaction_response_tool_arguments_capacity_exceeded",
                }.to_owned(),
                message: format!(
                    "Provider compaction request completed; the summary was not accepted locally. {}",
                    crate::view::response_rejection_summary(*rejection)
                ),
                cause_class: InterfaceCauseClass::Conflict,
                remediation: "Try /compact with a more concise focus. The previous summary and completed Tool results remain saved.".to_owned(),
            })
        }
        codepursuit_core::RuntimeDriverError::InvalidProviderSequence(reason) => Some(InterfaceProblem {
            code: "session.compaction_failed".to_owned(),
            message: format!(
                "context compaction returned an invalid Provider response: {reason}; completed Tool results and the previous summary are preserved"
            ),
            cause_class: InterfaceCauseClass::Conflict,
            remediation: "No summary was committed. Check the Provider response contract, then retry compaction explicitly with /compact before sending another message.".to_owned(),
        }),
        codepursuit_core::RuntimeDriverError::ContextCompactionTerminal(terminal) => {
            let (message, remediation) = terminal
                .cause()
                .map(|cause| {
                    let cause = crate::view::terminal_cause_view(cause);
                    (
                        format!(
                            "context compaction stopped: {}; completed Tool results and the previous summary are preserved",
                            cause.summary()
                        ),
                        format!(
                            "{} No summary was committed. Retry compaction explicitly with /compact before sending another message.",
                            cause.guidance()
                        ),
                    )
                })
                .unwrap_or_else(|| {
                    (
                        "context compaction stopped before a usable summary was returned".to_owned(),
                        "No summary was committed. Retry compaction explicitly with /compact before sending another message.".to_owned(),
                    )
                });
            Some(InterfaceProblem {
                code: "session.compaction_failed".to_owned(),
                message,
                cause_class: InterfaceCauseClass::Conflict,
                remediation,
            })
        }
        codepursuit_core::RuntimeDriverError::Port {
            boundary: "Provider context compaction",
            source,
        } if source.kind()
            == &codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted =>
        {
            Some(provider_not_started_problem(source.detail()))
        }
        codepursuit_core::RuntimeDriverError::Port {
            boundary: "Provider context compaction",
            ..
        } => Some(InterfaceProblem {
            code: "session.compaction_failed".to_owned(),
            message: "context compaction failed before a usable summary was returned; completed Tool results and the previous summary are preserved".to_owned(),
            cause_class: InterfaceCauseClass::Recovery,
            remediation: "check the Provider and retry compaction explicitly with /compact; no summary was committed and no tools were rerun".to_owned(),
        }),
        codepursuit_core::RuntimeDriverError::ContextCompactionUnavailable => Some(InterfaceProblem {
            code: "session.compaction_failed".to_owned(),
            message: "context compaction is unavailable: no stable older Turn or settled active Tool cycle is available".to_owned(),
            cause_class: InterfaceCauseClass::Conflict,
            remediation: "complete another Turn or settle the active Tool cycle, then retry /compact; no summary was committed".to_owned(),
        }),
        codepursuit_core::RuntimeDriverError::Context(context_error) if active_turn => {
            compaction_context_problem(context_error)
        }
        _ if active_turn => Some(InterfaceProblem {
            code: "session.compaction_failed".to_owned(),
            message: "context compaction could not continue this Turn; completed Tool results and the previous summary are preserved".to_owned(),
            cause_class: InterfaceCauseClass::Conflict,
            remediation: "check the Provider or narrow oversized inputs and Tool output, then retry compaction explicitly with /compact; no summary was committed and no tools were rerun".to_owned(),
        }),
        _ => None,
    }
}

fn guidance_problem_with_command_id(
    error: &SessionRuntimeError,
    command_id: &CommandId,
) -> InterfaceProblem {
    let mut problem = session_problem(error);
    problem.message = format!(
        "guidance command {}: {}",
        command_id.as_str(),
        problem.message
    );
    problem.remediation = format!(
        "guidance command {} was not accepted; {}",
        command_id.as_str(),
        problem.remediation
    );
    problem
}

fn pending_guidance_problem(
    runtime: &SessionRuntime,
    error: &SessionRuntimeError,
) -> InterfaceProblem {
    match runtime.pending_turn_guidance_command_id() {
        Some(command_id) => {
            let mut problem = session_problem(error);
            problem.message = format!(
                "accepted guidance command {}: {}",
                command_id.as_str(),
                problem.message
            );
            problem.remediation = format!(
                "the accepted guidance was not applied before this Turn stopped; {}",
                problem.remediation
            );
            problem
        }
        None => session_problem(error),
    }
}

pub(crate) fn guidance_unapplied_problem(guidance: &PendingTurnGuidance) -> InterfaceProblem {
    InterfaceProblem {
        code: "session.turn_guidance_unapplied".to_owned(),
        message: format!(
            "guidance command {} was accepted but was not applied before Turn {} ended: {}",
            guidance.command_id().as_str(),
            guidance.turn_id().as_str(),
            guidance.text()
        ),
        cause_class: InterfaceCauseClass::Conflict,
        remediation: "retain this text in the controller and explicitly resubmit it as a new Turn; no request or Tool effect was cancelled or repeated".to_owned(),
    }
}

pub(crate) fn session_problem(error: &SessionRuntimeError) -> InterfaceProblem {
    if let SessionRuntimeError::Context(context_error)
    | SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Context(
        context_error,
    )) = error
        && matches!(
            context_error,
            codepursuit_core::ContextError::Attachment { .. }
                | codepursuit_core::ContextError::ImageBudgetExceeded { .. }
        )
    {
        return InterfaceProblem {
            code: "session.attachment_rejected".to_owned(),
            message: context_error.to_string(),
            cause_class: InterfaceCauseClass::MalformedInput,
            remediation: "check the named attachment or detach it before submitting again; completed results remain in this Session".to_owned(),
        };
    }
    if let SessionRuntimeError::Goal(goal_error) = error {
        let conflict = matches!(
            goal_error,
            GoalStorageError::Invalid(_) | GoalStorageError::Conflict(_)
        );
        return InterfaceProblem {
            code: "session.goal".to_owned(),
            message: goal_error.to_string(),
            cause_class: if conflict {
                InterfaceCauseClass::Conflict
            } else {
                InterfaceCauseClass::Recovery
            },
            remediation: if conflict {
                "inspect /goal status; resolve active work or change the Goal command, then retry"
                    .to_owned()
            } else {
                "the Session Goal state could not be read or saved; inspect durable Session state before retrying"
                    .to_owned()
            },
        };
    }
    match error {
        SessionRuntimeError::TurnCompaction(error) => {
            if let Some(problem) = compaction_problem(error, true) {
                return problem;
            }
        }
        SessionRuntimeError::Runtime(error) => {
            if let Some(problem) = compaction_problem(error, false) {
                return problem;
            }
        }
        _ => {}
    }
    let (code, message, cause_class, remediation) = match error {
        SessionRuntimeError::Goal(_) => unreachable!("Goal errors are handled above"),
        SessionRuntimeError::ModelSettings(detail) => return InterfaceProblem {
            code: "session.model_settings".to_owned(),
            message: detail.clone(),
            cause_class: InterfaceCauseClass::MalformedInput,
            remediation: "use /model, /effort, or /thinking to inspect settings; the conversation is preserved".to_owned(),
        },
        SessionRuntimeError::SkillInput(detail) => return InterfaceProblem {
            code: "session.skill_rejected".to_owned(),
            message: detail.clone(),
            cause_class: InterfaceCauseClass::MalformedInput,
            remediation: "use /skills to inspect project skills, then fix the named SKILL.md or submit /skill <name> <task>; no new Turn was started".to_owned(),
        },
        SessionRuntimeError::InputMaterial(detail) => return InterfaceProblem {
            code: "session.input_material".to_owned(),
            message: detail.clone(),
            cause_class: InterfaceCauseClass::Recovery,
            remediation: "inspect the material and resolve the reported error before retrying".to_owned(),
        },
        SessionRuntimeError::TurnCompaction(_) => (
            "session.compaction_failed",
            "context compaction could not continue this Turn; completed Tool results and the previous summary are preserved",
            InterfaceCauseClass::Conflict,
            "check the Provider or narrow oversized inputs and Tool output, then send a new message; no tools were rerun",
        ),
        SessionRuntimeError::AnthropicCompactionUnsupported(detail) => (
            "session.anthropic_compaction_unsupported",
            detail.as_str(),
            InterfaceCauseClass::Conflict,
            "finish any pending Anthropic Tool round first; after it is closed, select /thinking adaptive or /thinking enabled N before compacting retained signed thinking history; no summary was committed",
        ),
        SessionRuntimeError::CompactionInterrupted => (
            "session.compaction_interrupted",
            "compaction was interrupted; no new input or summary was committed",
            InterfaceCauseClass::Conflict,
            "the previous conversation is unchanged; edit the pending input or request compaction again when ready",
        ),
        SessionRuntimeError::TurnEditApprovalUnavailable => (
            "session.turn_edit_approval_unavailable",
            "allow edits is available only for a pending Interactive managed file edit in the current Turn",
            InterfaceCauseClass::Authorization,
            "wait for a managed file-edit approval in Interactive mode, then choose allow edits",
        ),
        SessionRuntimeError::RepeatedMcpApprovalUnavailable => (
            "session.repeated_mcp_approval_unavailable",
            "allow identical calls is available only for an eligible pending local stdio MCP approval",
            InterfaceCauseClass::Authorization,
            "wait for an eligible local MCP call to request approval; no permission rule was created",
        ),
        SessionRuntimeError::PermissionModeChangeInProgress => (
            "session.permission_mode_in_progress",
            "permission mode changes apply only while the Session is idle",
            InterfaceCauseClass::Conflict,
            "interrupt or finish the current Turn, then select the permission mode again",
        ),
        SessionRuntimeError::CollaborationModeChangeBlocked(reason) => (
            "session.collaboration_mode_blocked",
            *reason,
            InterfaceCauseClass::Conflict,
            "finish the current Turn and resolve any pending question, approval, effect, or background process before changing Plan mode",
        ),
        SessionRuntimeError::CollaborationModePersistenceUncertain(detail) => (
            "session.collaboration_mode_uncertain",
            detail.as_str(),
            InterfaceCauseClass::Recovery,
            "the owner stopped without dispatching another Turn; reopen this Session to load its durable mode",
        ),
        SessionRuntimeError::ProviderToolDirectory(detail) => (
            "session.provider_tool_directory",
            detail.as_str(),
            InterfaceCauseClass::Recovery,
            "the owner stopped before another Turn; reopen this Session so the Provider directory is rebuilt",
        ),
        SessionRuntimeError::McpReloadBlocked(detail) => (
            "session.mcp_reload_blocked",
            detail.as_str(),
            InterfaceCauseClass::Conflict,
            "resolve the listed configuration or idle-boundary issue, then run /mcp reload again; the old MCP registry and Tool directory remain active",
        ),
        SessionRuntimeError::ConfigurationChangeBlocked(detail) => (
            "session.configuration_change_blocked",
            detail.as_str(),
            InterfaceCauseClass::Conflict,
            "resolve the reported active work or unresolved outcome; use /tasks to inspect background work, then retry /config new",
        ),
        SessionRuntimeError::DatabaseIdentityIo { .. } => return InterfaceProblem {
            code: "session.database_identity_io".to_owned(),
            message: error.to_string(),
            cause_class: InterfaceCauseClass::Recovery,
            remediation: "check database_path and access to the reported file; resolve the filesystem error, then run /config preview and /config new again".to_owned(),
        },
        SessionRuntimeError::DatabaseIdentityChanged { .. } => return InterfaceProblem {
            code: "session.database_identity_changed".to_owned(),
            message: error.to_string(),
            cause_class: InterfaceCauseClass::Recovery,
            remediation: "inspect the reported path and locate the original Session database; close and reopen the Session with that database before retrying /config preview and /config new".to_owned(),
        },
        SessionRuntimeError::McpReloadPersistenceUncertain(detail) => (
            "session.mcp_reload_uncertain",
            detail.as_str(),
            InterfaceCauseClass::Recovery,
            "the owner stopped before another Turn; reopen this Session with the selected configuration. If MCP drift is reported, run `codepursuit mcp reload --config <config.json> <session-id>`, then reopen",
        ),
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Port { source, .. })
            if source.kind() == &codepursuit_core::RuntimePortErrorKind::ToolPreparationRejected =>
        {
            (
                "session.tool_preparation_rejected",
                "the planned edit cannot be prepared against the current Workspace; this Turn failed before that write started",
                InterfaceCauseClass::Conflict,
                "inspect the current file and any existing mutation conflict before a new request; the previous approval does not authorize a different edit",
            )
        }
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Port { source, .. })
            if source.kind()
                == &codepursuit_core::RuntimePortErrorKind::WorkspaceInstructionsRejected =>
        {
            return InterfaceProblem {
                code: "session.instructions_rejected".to_owned(),
                message: format!("{}; completed Tool results are preserved", source.detail()),
                cause_class: InterfaceCauseClass::MalformedInput,
                remediation: "fix the named Workspace instruction file, then send a new message in this Session".to_owned(),
            };
        }
        SessionRuntimeError::Context(error)
        | SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Context(error))
            if matches!(
                error,
                codepursuit_core::ContextError::TokenBudgetExceeded { .. }
            ) =>
        {
            return InterfaceProblem {
                code: "session.context_token_limit".to_owned(),
                message: format!("{error}; completed Tool results are preserved"),
                cause_class: InterfaceCauseClass::MalformedInput,
                remediation: "shorten the input or use /compact, then send a new message in this Session".to_owned(),
            };
        }
        SessionRuntimeError::Context(error)
        | SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Context(error))
            if matches!(error, codepursuit_core::ContextError::BudgetEncoding { .. }) =>
        {
            return InterfaceProblem {
                code: "session.context_encoding".to_owned(),
                message: error.to_string(),
                cause_class: InterfaceCauseClass::Recovery,
                remediation: "inspect the selected Provider model, tools, and context configuration before retrying; no summary was committed".to_owned(),
            };
        }
        SessionRuntimeError::Context(error)
        | SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Context(error))
            if matches!(
                error,
                codepursuit_core::ContextError::BudgetExceeded { .. }
                    | codepursuit_core::ContextError::FragmentTooLarge { .. }
            ) =>
        {
            return InterfaceProblem {
                code: "session.context_limit".to_owned(),
                message: format!("{error}; completed Tool results are preserved"),
                cause_class: InterfaceCauseClass::MalformedInput,
                remediation: "shorten the input or use /compact, then send a new message in this Session".to_owned(),
            };
        }
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Port { source, .. })
            if source.kind() == &codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted =>
        {
            return provider_not_started_problem(source.detail());
        }
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::ResponseRejected(rejection)) => {
            return InterfaceProblem {
                code: match rejection {
                    codepursuit_core::ResponseRejection::ReplayCapacityExceeded { .. } =>
                        "session.response_replay_capacity_exceeded",
                    codepursuit_core::ResponseRejection::AssistantTextCapacityExceeded { .. } =>
                        "session.response_assistant_text_capacity_exceeded",
                    codepursuit_core::ResponseRejection::ToolArgumentsCapacityExceeded { .. } =>
                        "session.response_tool_arguments_capacity_exceeded",
                }.to_owned(),
                message: format!(
                    "Provider request completed; the response was not accepted locally. {}",
                    crate::view::response_rejection_summary(*rejection)
                ),
                cause_class: InterfaceCauseClass::Conflict,
                remediation: crate::view::response_rejection_guidance(*rejection).to_owned(),
            };
        }
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::TurnGuidanceRejected(reason)) => (
            "session.turn_guidance_rejected",
            *reason,
            InterfaceCauseClass::Conflict,
            "keep the guidance as an unsent draft and retry at the next safe Turn boundary; the current Provider request and Tool effects were not cancelled or repeated",
        ),
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::TurnGuidancePending) => (
            "session.turn_guidance_pending",
            "one guidance message is already pending for this Turn",
            InterfaceCauseClass::Conflict,
            "keep this guidance as an unsent draft and wait for the pending guidance to be applied",
        ),
        SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Port { source, .. })
            if source.kind() == &codepursuit_core::RuntimePortErrorKind::ToolPlanningRejected =>
        {
            (
                "session.tool_planning_rejected",
                "the proposed tools could not be planned; this Turn failed before those tools started",
                InterfaceCauseClass::MalformedInput,
                "edit the request and send a new message in this Session; no database reset is needed",
            )
        }
        SessionRuntimeError::Storage(codepursuit_storage::SqliteJournalError::SessionNotFound { session_id }) => {
            return InterfaceProblem {
                code: "session.not_found".to_owned(),
                message: format!("Session {} does not exist in this database", session_id.as_str()),
                cause_class: InterfaceCauseClass::MalformedInput,
                remediation: "use /resume to select a saved task; the current task remains selected".to_owned(),
            };
        }
        SessionRuntimeError::Storage(codepursuit_storage::SqliteJournalError::SessionDescriptorConflict) => (
            "session.configuration_mismatch",
            "the selected Session uses a different Provider or configuration",
            InterfaceCauseClass::Conflict,
            "resume with its original configuration; the current task remains selected",
        ),
        SessionRuntimeError::Storage(_) => (
            "session.storage_error",
            "the Session storage operation failed",
            InterfaceCauseClass::Recovery,
            "inspect the durable Session state before retrying",
        ),
        SessionRuntimeError::Workspace(_) => (
            "session.workspace_error",
            "the Workspace operation failed",
            InterfaceCauseClass::Recovery,
            "inspect the Workspace binding and current durable state",
        ),
        SessionRuntimeError::Extension(_) | SessionRuntimeError::Context(_) => (
            "session.context_error",
            "the Workspace instruction context could not be loaded",
            InterfaceCauseClass::Recovery,
            "inspect the configured Workspace instructions and retry",
        ),
        SessionRuntimeError::Runtime(RuntimeDriverError::Port { source, .. })
            if matches!(source.kind(), RuntimePortErrorKind::RevisionConflict { .. }) => (
            "session.revision_conflict",
            "the Session revision changed before this command could be saved",
            InterfaceCauseClass::Conflict,
            "inspect the latest Session state before retrying",
        ),
        SessionRuntimeError::Runtime(_) => (
            "session.runtime_error",
            "the Runtime command did not complete",
            InterfaceCauseClass::Recovery,
            "inspect the emitted durable events and snapshot before retrying",
        ),
        SessionRuntimeError::OwnerBusy { .. } => (
            "session.owner_busy",
            "the Session already has a writer",
            InterfaceCauseClass::Conflict,
            "send the command through the current Session owner",
        ),
        SessionRuntimeError::OwnerLockIo { .. } => (
            "session.owner_lock_error",
            "the Session owner lock failed",
            InterfaceCauseClass::Recovery,
            "inspect the Session directory and retry after the lock error is resolved",
        ),
    };
    InterfaceProblem {
        code: code.to_owned(),
        message: message.to_owned(),
        cause_class,
        remediation: remediation.to_owned(),
    }
}

pub(crate) fn input_draft_save_problem(error: &SessionRuntimeError) -> InterfaceProblem {
    let outcome_unknown = matches!(
        error,
        SessionRuntimeError::Storage(SqliteJournalError::SessionInputDraftOutcomeUnknown { .. })
    );
    InterfaceProblem {
        code: "input_draft.save_failed".to_owned(),
        message: format!(
            "{}: {error}",
            if outcome_unknown {
                "The unsent input draft save outcome is unknown"
            } else {
                "Could not save the unsent input draft"
            }
        ),
        cause_class: InterfaceCauseClass::Recovery,
        remediation: "The current composer data was not cleared by this error. Resolve the storage problem and retry while input is available; /exit --without-saving closes without saving if storage cannot be restored. A previously saved draft may remain.".to_owned(),
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn session_io_error_preserves_port_kind_with_the_existing_safe_message() {
        let command_id = CommandId::new("child-owner-unknown-commit").unwrap();
        for active_compaction in [false, true] {
            let kind = RuntimePortErrorKind::CommitOutcomeUnknown {
                command_id: command_id.clone(),
            };
            let error = RuntimeDriverError::Port {
                boundary: "journal",
                source: RuntimePortError::with_kind(kind.clone(), "untrusted-port-detail"),
            };
            let error = if active_compaction {
                SessionRuntimeError::TurnCompaction(error)
            } else {
                SessionRuntimeError::Runtime(error)
            };
            let message = session_problem(&error).message;
            assert!(!message.contains("untrusted-port-detail"));
            let error = session_io_error(error);
            assert_eq!(error.to_string(), message);
            let source = error
                .get_ref()
                .and_then(|source| source.downcast_ref::<RuntimePortError>())
                .expect("the io payload retains the typed Runtime port error");
            assert_eq!(source.kind(), &kind);
            assert_eq!(source.detail(), message);
        }

        let non_port = SessionRuntimeError::CompactionInterrupted;
        let message = session_problem(&non_port).message;
        let error = session_io_error(non_port);
        assert_eq!(error.to_string(), message);
        assert!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<RuntimePortError>())
                .is_none()
        );
    }

    #[test]
    fn response_capacity_problem_distinguishes_request_and_compaction() {
        let rejection = codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
            actual_bytes: 262_699,
            limit_bytes: 262_144,
        };
        let request = session_problem(&SessionRuntimeError::Runtime(
            RuntimeDriverError::ResponseRejected(rejection),
        ));
        assert_eq!(request.code, "session.response_replay_capacity_exceeded");
        assert_eq!(request.cause_class, InterfaceCauseClass::Conflict);
        assert!(request.message.contains("Provider request completed"));
        assert!(request.message.contains("not accepted locally"));
        assert!(request.message.contains("262699 bytes"));
        assert!(request.message.contains("limit 262144 bytes"));
        assert!(request.message.contains("native carrier"));
        assert!(request.remediation.contains("shorter response"));
        assert!(request.remediation.contains("not executed"));

        let compaction = session_problem(&SessionRuntimeError::TurnCompaction(
            RuntimeDriverError::ResponseRejected(rejection),
        ));
        assert_eq!(
            compaction.code,
            "session.compaction_response_replay_capacity_exceeded"
        );
        assert_eq!(compaction.cause_class, InterfaceCauseClass::Conflict);
        assert!(compaction.message.contains("compaction request completed"));
        assert!(
            compaction
                .message
                .contains("summary was not accepted locally")
        );
        assert!(compaction.message.contains("262699 bytes"));
        assert!(compaction.message.contains("limit 262144 bytes"));
        assert!(compaction.remediation.contains("/compact"));
        assert!(compaction.remediation.contains("previous summary"));

        let wire = serde_json::to_value(&compaction).unwrap();
        assert_eq!(
            wire["code"],
            "session.compaction_response_replay_capacity_exceeded"
        );
        assert_eq!(wire["cause_class"], "conflict");
    }

    #[test]
    fn assistant_text_capacity_problem_distinguishes_request_and_compaction() {
        let rejection = codepursuit_core::ResponseRejection::AssistantTextCapacityExceeded {
            actual_bytes: 65_537,
            limit_bytes: 65_536,
        };
        let request = session_problem(&SessionRuntimeError::Runtime(
            RuntimeDriverError::ResponseRejected(rejection),
        ));
        assert_eq!(
            request.code,
            "session.response_assistant_text_capacity_exceeded"
        );
        assert_eq!(request.cause_class, InterfaceCauseClass::Conflict);
        assert!(request.message.contains("Provider request completed"));
        assert!(request.message.contains("not accepted locally"));
        assert!(request.message.contains("assistant text item"));
        assert!(request.message.contains("65537 bytes"));
        assert!(request.message.contains("limit 65536 bytes"));
        assert!(!request.message.contains("replay"));
        assert!(request.remediation.contains("each assistant text item"));
        assert!(request.remediation.contains("not executed"));

        let compaction = session_problem(&SessionRuntimeError::TurnCompaction(
            RuntimeDriverError::ResponseRejected(rejection),
        ));
        assert_eq!(
            compaction.code,
            "session.compaction_response_assistant_text_capacity_exceeded"
        );
        assert_eq!(compaction.cause_class, InterfaceCauseClass::Conflict);
        assert!(compaction.message.contains("compaction request completed"));
        assert!(
            compaction
                .message
                .contains("summary was not accepted locally")
        );
        assert!(compaction.message.contains("assistant text item"));
        assert!(compaction.message.contains("65537 bytes"));
        assert!(compaction.message.contains("limit 65536 bytes"));
        assert!(!compaction.message.contains("replay"));
        assert!(compaction.remediation.contains("/compact"));
        assert!(compaction.remediation.contains("previous summary"));

        let wire = serde_json::to_value(&compaction).unwrap();
        assert_eq!(
            wire["code"],
            "session.compaction_response_assistant_text_capacity_exceeded"
        );
        assert_eq!(wire["cause_class"], "conflict");
    }

    #[test]
    fn local_predispatch_and_budget_errors_keep_their_actionable_details() {
        let error = SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Port {
            boundary: "Provider request",
            source: RuntimePortError::with_kind(
                codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted,
                "Provider request exceeds the native byte limit",
            ),
        });
        assert!(
            session_problem(&error)
                .message
                .contains("native byte limit")
        );
        let error = SessionRuntimeError::Context(codepursuit_core::ContextError::BudgetExceeded {
            required: 9000,
            available: 8000,
        });
        let problem = session_problem(&error);
        assert!(problem.message.contains("9000"));
        assert!(problem.message.contains("8000"));
        let token_problem = session_problem(&SessionRuntimeError::Context(
            codepursuit_core::ContextError::TokenBudgetExceeded {
                required: 9001,
                available: 8001,
            },
        ));
        assert_eq!(token_problem.code, "session.context_token_limit");
        let encoding_problem = session_problem(&SessionRuntimeError::Context(
            codepursuit_core::ContextError::BudgetEncoding {
                detail: "invalid request".to_owned(),
            },
        ));
        assert_eq!(encoding_problem.code, "session.context_encoding");
        let unclassified =
            SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Port {
                boundary: "unclassified external port",
                source: RuntimePortError::new("untrusted-secret-value"),
            });
        assert!(
            !session_problem(&unclassified)
                .message
                .contains("untrusted-secret-value")
        );
    }

    #[test]
    fn unavailable_repeated_mcp_approval_is_categorized_without_claiming_a_rule_was_created() {
        let problem = session_problem(&SessionRuntimeError::RepeatedMcpApprovalUnavailable);
        assert_eq!(problem.code, "session.repeated_mcp_approval_unavailable");
        assert_eq!(problem.cause_class, InterfaceCauseClass::Authorization);
        assert!(
            problem
                .remediation
                .contains("no permission rule was created")
        );
    }

    #[test]
    fn compaction_reports_static_provider_sequence_failure() {
        for active in [false, true] {
            let error = codepursuit_core::RuntimeDriverError::InvalidProviderSequence(
                "context compaction proposed Tool calls",
            );
            let problem = compaction_problem(&error, active).unwrap();
            assert_eq!(problem.code, "session.compaction_failed");
            assert!(
                problem
                    .message
                    .contains("context compaction proposed Tool calls")
            );
            assert!(problem.remediation.contains("/compact"));
        }
    }

    #[test]
    fn active_compaction_keeps_bounded_context_budget_details() {
        let error =
            SessionRuntimeError::TurnCompaction(codepursuit_core::RuntimeDriverError::Context(
                codepursuit_core::ContextError::TokenBudgetExceeded {
                    required: 9001,
                    available: 8001,
                },
            ));
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(problem.message.contains("9001"));
        assert!(problem.message.contains("8001"));

        let error =
            SessionRuntimeError::TurnCompaction(codepursuit_core::RuntimeDriverError::Context(
                codepursuit_core::ContextError::BudgetEncoding {
                    detail: "untrusted-provider-body".to_owned(),
                },
            ));
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(!problem.message.contains("untrusted-provider-body"));

        let error =
            SessionRuntimeError::TurnCompaction(codepursuit_core::RuntimeDriverError::Port {
                boundary: "Provider context compaction",
                source: RuntimePortError::with_kind(
                    codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted,
                    "the native request exceeds its byte limit",
                ),
            });
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.provider_not_started");
        assert!(
            problem
                .message
                .contains("native request exceeds its byte limit")
        );

        let error =
            SessionRuntimeError::TurnCompaction(codepursuit_core::RuntimeDriverError::Port {
                boundary: "Provider context compaction",
                source: RuntimePortError::new("untrusted-provider-body"),
            });
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(!problem.message.contains("untrusted-provider-body"));
    }
}

#[cfg(test)]
mod process_live_tests {
    use super::*;

    #[test]
    fn process_live_slot_coalesces_each_stream_to_its_latest_tail() {
        let slot = ProcessLiveSlot::new(ProcessOutputOwner::Tool(
            ToolCallId::new("live-tool").unwrap(),
        ));
        slot.publish(ProcessOutputChunk {
            stream: ProcessOutputStream::Stdout,
            bytes: vec![b'a'; MAX_PROCESS_LIVE_STREAM_BYTES + 3],
        });
        slot.publish(ProcessOutputChunk {
            stream: ProcessOutputStream::Stderr,
            bytes: b"warning".to_vec(),
        });

        let output = slot.take().unwrap();

        assert_eq!(output.stdout.len(), MAX_PROCESS_LIVE_STREAM_BYTES);
        assert!(output.stdout.bytes().all(|byte| byte == b'a'));
        assert_eq!(output.stdout_omitted_bytes, 3);
        assert_eq!(output.stderr, "warning");
        assert_eq!(output.stderr_omitted_bytes, 0);
        assert!(slot.take().is_none());
    }
}

#[cfg(test)]
mod queued_follow_up_tests {
    use super::*;
    use crate::permission::PermissionReviewerHandle;
    use crate::tools::{PROCESS_RUN_OPERATION, VERIFICATION_RUN_OPERATION};
    use crate::{
        BuiltinToolExecutor, BuiltinToolPolicy, ProductViewContent, SessionApproval,
        WorkspaceInstructionPolicy,
    };
    use codepursuit_core::{
        AccountProfileIdentity, ContextBudgetMode, ContextFragmentContent, ContextFragmentKind,
        ContextLimitSource, ModelContextLimits, ProviderApiSurfaceV1, ProviderCancellationOutcome,
        ProviderEndpointV1, ProviderKind, ProviderModelIdentity, ProviderRequest, ProviderTargetV1,
        ProviderTerminal, ProviderTransportOptionsFingerprint, ProviderUsage, RuntimeProgress,
        TurnTerminalState, UsageFinality, UsageSource,
    };
    use codepursuit_protocol::{
        ApprovalDecision, ApprovalId, AssistantItemId, CommandId, ProviderLiveSignal, SessionId,
        TurnId, WorkspaceId,
    };
    use codepursuit_providers::{
        ChatCompletionsAdapter, ChatCompletionsDialect, NativeProviderAdapter,
    };
    use codepursuit_storage::SessionDescriptor;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, Sender, SyncSender};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    #[derive(Clone)]
    struct NoopCancellation;

    impl DispatchCancellation for NoopCancellation {
        fn cancel(&self) {}
    }

    struct ImmediateProvider;

    fn completed_events(attempt_id: ModelAttemptId, text: String) -> Vec<ProviderEvent> {
        let assistant_item_id = AssistantItemId::new(format!("{}:assistant", attempt_id.as_str()))
            .expect("test Assistant item ID is non-empty");
        vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: text,
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id,
                terminal: ProviderTerminal::completed(),
            },
        ]
    }

    impl ProviderPort for ImmediateProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            Ok(completed_events(attempt_id, "done".to_owned()))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for ImmediateProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct GatedLiveProvider {
        input_queued: Receiver<()>,
        emitted: SyncSender<()>,
        release: Receiver<()>,
    }

    impl ProviderPort for GatedLiveProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            Ok(completed_events(attempt_id, "done".to_owned()))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for GatedLiveProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn send_with_live(
            &mut self,
            request: ProviderRequest,
            emit: &mut dyn FnMut(ProviderLiveSignal),
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.input_queued
                .recv_timeout(Duration::from_secs(1))
                .map_err(|_| RuntimePortError::new("test regular input was not queued"))?;
            emit(ProviderLiveSignal::new(
                attempt_id.clone(),
                "first live snapshot".to_owned(),
                String::new(),
                Vec::new(),
            ));
            self.emitted
                .send(())
                .map_err(|_| RuntimePortError::new("test input action was not waiting"))?;
            self.release
                .recv_timeout(Duration::from_secs(1))
                .map_err(|_| RuntimePortError::new("owner did not present the live snapshot"))?;
            Ok(completed_events(attempt_id, "done".to_owned()))
        }
    }

    struct GatedLiveAdapter {
        input_queued: Receiver<()>,
        request_input: SyncSender<()>,
        emitted: Receiver<()>,
        release: Sender<()>,
        live_signals: Arc<AtomicU64>,
        eof_after_completion: Option<SyncSender<OwnerEvent<()>>>,
        action_count: u8,
        eof_sent: bool,
    }

    impl OwnerAdapter for GatedLiveAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            match self.action_count {
                0 => {
                    self.input_queued.recv().map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "test input was not queued")
                    })?;
                    self.action_count = 1;
                }
                1 => {
                    self.action_count = 2;
                    self.request_input.send(()).map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "test feeder is closed")
                    })?;
                    self.emitted.recv().map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "Provider did not emit live")
                    })?;
                    return Ok(OwnerAction::Ignore);
                }
                _ => {
                    self.action_count = self.action_count.saturating_add(1);
                }
            }
            if self.action_count > 1 {
                return Ok(OwnerAction::Ignore);
            }
            let revision = runtime.projection().revision();
            Ok(OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id: CommandId::new("live-wake-command")
                        .expect("test Command ID is non-empty"),
                    expected_revision: revision,
                    turn_id: TurnId::new("live-wake-turn").expect("test Turn ID is non-empty"),
                    input: "live-wake-input".to_owned(),
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: (),
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            _runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            if !self.eof_sent && self.live_signals.load(Ordering::Relaxed) > 0 {
                self.eof_sent = true;
                if let Some(sender) = self.eof_after_completion.take() {
                    sender.send(OwnerEvent::Eof).map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "owner receiver closed")
                    })?;
                }
            }
            Ok(OwnerControl::Continue)
        }

        fn wants_live_signals(&self) -> bool {
            true
        }

        fn live_signal(
            &mut self,
            signal: ProviderLiveSignal,
            _stats: LiveSignalStats,
        ) -> io::Result<()> {
            assert_eq!(signal.assistant_text, "first live snapshot");
            self.live_signals.fetch_add(1, Ordering::Relaxed);
            self.release.send(()).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "test Provider gate is closed")
            })
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            panic!("live wake regression failed: {}", problem.message)
        }
    }

    struct QueueAdapter {
        inputs: VecDeque<String>,
    }

    impl OwnerAdapter for QueueAdapter {
        type Input = ();
        type Metadata = String;

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            unreachable!("the test owner sender remains connected")
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            unreachable!("the test drains only queued follow-ups")
        }

        fn accepted(&mut self, input: &Self::Metadata) -> io::Result<()> {
            assert_eq!(self.inputs.pop_front().as_ref(), Some(input));
            Ok(())
        }

        fn queued_follow_up(
            &mut self,
            runtime: &SessionRuntime,
        ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
            if turn_in_progress(runtime)
                || runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some_and(|terminal| terminal != TurnTerminalState::Committed)
            {
                return Ok(None);
            }
            let Some(input) = self.inputs.front().cloned() else {
                return Ok(None);
            };
            let revision = runtime.projection().revision();
            Ok(Some(OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id: CommandId::new(format!("queue-command-{}", revision.0))
                        .expect("test Command ID is non-empty"),
                    expected_revision: revision,
                    turn_id: TurnId::new(format!("queue-turn-{}", revision.0))
                        .expect("test Turn ID is non-empty"),
                    input: input.clone(),
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: input,
            }))
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(
                if self.inputs.is_empty()
                    && !turn_in_progress(runtime)
                    && runtime
                        .projection()
                        .current_turn()
                        .and_then(|turn| turn.terminal())
                        == Some(TurnTerminalState::Committed)
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            panic!("queued follow-up failed: {}", problem.message)
        }
    }

    #[derive(Clone, Copy)]
    enum ConfigurationTestInput {
        Apply,
        BusyApply,
        ContinueOld,
        Exit,
    }

    #[derive(Default)]
    struct ConfigurationTestAdapter {
        succeed: bool,
        fail_save: bool,
        prepared: usize,
        saves: usize,
        continued_old: bool,
        problems: Vec<String>,
    }

    impl OwnerAdapter for ConfigurationTestAdapter {
        type Input = ConfigurationTestInput;
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn save_input_draft(
            &mut self,
            runtime: &mut SessionRuntime,
        ) -> Result<(), SessionRuntimeError> {
            self.saves += 1;
            if self.fail_save {
                return Err(SessionRuntimeError::McpReloadBlocked(
                    "forced draft failure".to_owned(),
                ));
            }
            runtime.save_input_draft("old unsent input".to_owned(), Vec::new())?;
            Ok(())
        }

        fn prepare_configuration_change(
            &mut self,
            runtime: &SessionRuntime,
        ) -> io::Result<OwnerControl> {
            assert_eq!(
                runtime.input_draft().unwrap().unwrap().input,
                "old unsent input"
            );
            assert!(runtime.goal_is_active().unwrap());
            self.prepared += 1;
            Ok(if self.succeed {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            })
        }

        fn action(
            &mut self,
            input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<()>> {
            match input {
                ConfigurationTestInput::Apply => Ok(OwnerAction::ApplyConfiguration),
                ConfigurationTestInput::BusyApply => {
                    runtime
                        .start_turn_step(
                            CommandId::new("configuration-busy").unwrap(),
                            TurnId::new("configuration-busy-turn").unwrap(),
                            "in progress".to_owned(),
                            Vec::new(),
                        )
                        .unwrap();
                    Ok(OwnerAction::ApplyConfiguration)
                }
                ConfigurationTestInput::ContinueOld => {
                    assert!(
                        runtime.goal_is_active().unwrap(),
                        "failed prepare must leave the old Goal active"
                    );
                    self.continued_old = true;
                    Ok(OwnerAction::Command {
                        command: RuntimeCommand::StartTurn {
                            command_id: CommandId::new("configuration-old-input").unwrap(),
                            expected_revision: runtime.projection().revision(),
                            turn_id: TurnId::new("configuration-old-turn").unwrap(),
                            input: "ordinary input after failed prepare".to_owned(),
                            attachments: Vec::new(),
                        },
                        cursor: runtime.cursor(),
                        metadata: (),
                    })
                }
                ConfigurationTestInput::Exit => Ok(OwnerAction::Exit),
            }
        }

        fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(if self.continued_old && !turn_in_progress(runtime) {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            })
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    struct ConfigurationTestProvider(usize);

    impl ProviderPort for ConfigurationTestProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            self.0 += 1;
            ImmediateProvider.send(request)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for ConfigurationTestProvider {
        type Cancellation = NoopCancellation;
        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[test]
    fn configuration_owner_checks_idle_and_saves_before_preparation() {
        for busy in [true, false] {
            let (directory, mut runtime) = compaction_runtime("configuration-owner-gate");
            let _root = AutoContextRoot(directory);
            let mut adapter = ConfigurationTestAdapter {
                fail_save: !busy,
                ..Default::default()
            };
            let (sender, receiver) = mpsc::sync_channel(2);
            sender
                .send(OwnerEvent::Input(if busy {
                    ConfigurationTestInput::BusyApply
                } else {
                    ConfigurationTestInput::Apply
                }))
                .unwrap();
            sender
                .send(OwnerEvent::Input(ConfigurationTestInput::Exit))
                .unwrap();
            let result = serve_owner(
                &mut runtime,
                &mut OwnerCleanupProvider,
                &mut adapter,
                &sender,
                &receiver,
            );
            assert_eq!(adapter.prepared, 0);
            assert!(!adapter.problems.is_empty());
            if busy {
                result.unwrap();
                assert_eq!(
                    adapter.saves, 1,
                    "only final owner cleanup may save after a rejected gate"
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("forced draft failure")
                );
            }
            drop(runtime);
        }
    }

    #[test]
    fn configuration_owner_failed_prepare_keeps_goal_and_accepts_old_input() {
        let (directory, mut runtime) = compaction_runtime("configuration-owner-continue");
        let _root = AutoContextRoot(directory);
        runtime.set_goal("finish the task", None).unwrap();
        let mut adapter = ConfigurationTestAdapter::default();
        let mut provider = ConfigurationTestProvider(0);
        let (sender, receiver) = mpsc::sync_channel(2);
        sender
            .send(OwnerEvent::Input(ConfigurationTestInput::Apply))
            .unwrap();
        sender
            .send(OwnerEvent::Input(ConfigurationTestInput::ContinueOld))
            .unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(adapter.prepared, 1);
        assert!(adapter.continued_old);
        assert_eq!(provider.0, 1);
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
        drop(runtime);
    }

    #[test]
    fn configuration_owner_success_saves_once_and_preserves_cleanup_failure() {
        for fail_cleanup in [false, true] {
            let (directory, mut runtime) = compaction_runtime("configuration-owner-handoff");
            let _root = AutoContextRoot(directory.clone());
            runtime.set_goal("finish the task", None).unwrap();
            if fail_cleanup {
                rusqlite::Connection::open(directory.join("runtime.db")).unwrap().execute_batch(
                    "CREATE TRIGGER reject_configuration_goal_pause BEFORE UPDATE OF status ON session_goals
                     WHEN NEW.status = 'paused' BEGIN SELECT RAISE(ABORT, 'forced configuration cleanup failure'); END;"
                ).unwrap();
            }
            let mut adapter = ConfigurationTestAdapter {
                succeed: true,
                ..Default::default()
            };
            let (sender, receiver) = mpsc::sync_channel(1);
            sender
                .send(OwnerEvent::Input(ConfigurationTestInput::Apply))
                .unwrap();
            let result = serve_owner(
                &mut runtime,
                &mut OwnerCleanupProvider,
                &mut adapter,
                &sender,
                &receiver,
            );
            assert_eq!(adapter.prepared, 1);
            assert_eq!(adapter.saves, 1);
            if fail_cleanup {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("forced configuration cleanup failure")
                );
            } else {
                result.unwrap();
                assert!(!runtime.goal_is_active().unwrap());
            }
            drop(runtime);
        }
    }

    struct OwnerStartupRegressionAdapter {
        reopened_review: bool,
        save_draft: bool,
        restored_input: Option<String>,
        restore_count: usize,
    }

    struct OwnerCleanupProvider;

    impl ProviderPort for OwnerCleanupProvider {
        fn send(
            &mut self,
            _request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            unreachable!("cleanup regression exits without sending a request")
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for OwnerCleanupProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    impl OwnerAdapter for OwnerStartupRegressionAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            if self.reopened_review {
                panic!("reopened review must retain its state-changed startup path")
            } else {
                Ok(OwnerControl::Exit)
            }
        }

        fn restore_input_draft(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
            self.restore_count += 1;
            self.restored_input = runtime
                .input_draft()
                .map_err(io::Error::other)?
                .map(|draft| draft.input);
            Ok(())
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn save_input_draft(
            &mut self,
            runtime: &mut SessionRuntime,
        ) -> Result<(), SessionRuntimeError> {
            if self.save_draft {
                runtime.save_input_draft("unsent owner draft".to_owned(), Vec::new())?;
            }
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            unreachable!("startup regression exits before receiving input")
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            _runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Exit)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            _problem: &InterfaceProblem,
        ) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reopened_review_restores_draft_once_without_starting_a_request() {
        let (directory, mut runtime) = compaction_runtime("reopened-review-draft");
        runtime
            .save_input_draft("review draft remains unsent".to_owned(), Vec::new())
            .unwrap();
        let review_turn_id = TurnId::new("reopened-review-turn").unwrap();
        runtime
            .start_local_review(
                CommandId::new("reopened-review-start").unwrap(),
                ReviewStartedPayload {
                    turn_id: review_turn_id.clone(),
                    workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root")
                        .unwrap(),
                    target: "HEAD".to_owned(),
                    task: "inspect the current change".to_owned(),
                    scope: "working tree".to_owned(),
                    resolved_base: None,
                    resolved_head: None,
                    branch: None,
                    selected_paths: vec!["src/owner.rs".to_owned()],
                    child_session_id: SessionId::new("reopened-review-child").unwrap(),
                    provider: "fixture".to_owned(),
                    model: "fixture-model".to_owned(),
                },
            )
            .unwrap();
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let mut provider = OwnerCleanupProvider;
        let mut adapter = OwnerStartupRegressionAdapter {
            reopened_review: true,
            save_draft: false,
            restored_input: None,
            restore_count: 0,
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        assert_eq!(adapter.restore_count, 1);
        assert_eq!(
            adapter.restored_input.as_deref(),
            Some("review draft remains unsent")
        );
        assert_eq!(
            runtime.current_review().unwrap().started().turn_id,
            review_turn_id
        );
        assert_eq!(
            runtime
                .current_review()
                .unwrap()
                .outcome()
                .map(|outcome| &outcome.outcome),
            Some(&EffectOutcome::OutcomeUnknown)
        );
        assert!(
            runtime
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .is_empty(),
            "reopening a review must not dispatch a model request"
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_reports_draft_and_cleanup_failures_after_exit() {
        let (directory, mut runtime) = compaction_runtime("owner-double-failure");
        runtime.set_goal("finish the task", None).unwrap();
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_owner_draft_save
                 BEFORE INSERT ON session_input_drafts
                 BEGIN SELECT RAISE(ABORT, 'forced owner draft save failure'); END;
                 CREATE TRIGGER fail_owner_goal_pause
                 BEFORE UPDATE OF status ON session_goals
                 WHEN NEW.status = 'paused'
                 BEGIN SELECT RAISE(ABORT, 'forced owner cleanup failure'); END;",
            )
            .unwrap();
        drop(connection);
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let mut provider = OwnerCleanupProvider;
        let mut adapter = OwnerStartupRegressionAdapter {
            reopened_review: false,
            save_draft: true,
            restored_input: None,
            restore_count: 0,
        };

        let error = serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .expect_err("draft save and cleanup failures must both be reported");

        let message = error.to_string();
        assert!(
            message.contains("forced owner draft save failure"),
            "{message}"
        );
        assert!(message.contains("owner cleanup failed"), "{message}");
        assert!(
            message.contains("forced owner cleanup failure"),
            "{message}"
        );
        assert!(!message.contains("cleanup still completed"), "{message}");
        assert_eq!(runtime.product_view().ledger_entries, 0);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct ScriptedPermissionReviewer {
        calls: Arc<AtomicU64>,
        response: &'static str,
    }

    impl ProviderPort for ScriptedPermissionReviewer {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.calls.fetch_add(1, Ordering::Relaxed);
            let assistant_item_id = AssistantItemId::new(format!("{}:review", attempt_id.as_str()))
                .expect("test Assistant item ID is non-empty");
            Ok(vec![
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id,
                    fragment: self.response.to_owned(),
                },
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
                    .expect("test review usage is valid"),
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for ScriptedPermissionReviewer {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct HostScopeProvider {
        marker: PathBuf,
        requests: usize,
    }

    impl ProviderPort for HostScopeProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            if self.requests > 1 {
                return Ok(completed_events(attempt_id, "reviewed".to_owned()));
            }
            let assistant_item_id =
                AssistantItemId::new(format!("{}:assistant", attempt_id.as_str()))
                    .expect("test Assistant item ID is non-empty");
            let tool_call_id =
                ToolCallId::new("host-scope-call").expect("test ToolCall ID is non-empty");
            let arguments = serde_json::json!({
                "schema_version": 1,
                "argv": [
                    "/bin/sh",
                    "-c",
                    format!("printf reviewed > {}", self.marker.display())
                ],
                "timeout_ms": 2000,
                "filesystem_scope": "host",
                "network_scope": "host"
            })
            .to_string();
            Ok(vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    fragment: "I will write the reviewed host marker.".to_owned(),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: crate::PROCESS_RUN_OPERATION.to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments,
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: vec![tool_call_id],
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for HostScopeProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct PermissionTaskAdapter {
        manual_after_deny: bool,
        started: bool,
        manual_sent: bool,
        pending_seen: bool,
        eligible_approval: Option<ApprovalId>,
        pending_review_approval: Option<ApprovalId>,
        denied_approval: Option<ApprovalId>,
        denied_auto_review_eligible: Option<bool>,
        manual_approval_id: Option<ApprovalId>,
        problems: Vec<String>,
    }

    impl OwnerAdapter for PermissionTaskAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            unreachable!("permission owner test only drains queued follow-up")
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            unreachable!("permission owner test only drains queued follow-up")
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn queued_follow_up(
            &mut self,
            runtime: &SessionRuntime,
        ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
            if !self.started {
                self.started = true;
                let revision = runtime.projection().revision();
                return Ok(Some(OwnerAction::Command {
                    command: RuntimeCommand::StartTurn {
                        command_id: CommandId::new("permission-start-command")
                            .expect("test Command ID is non-empty"),
                        expected_revision: revision,
                        turn_id: TurnId::new("permission-start-turn")
                            .expect("test Turn ID is non-empty"),
                        input: "Write the reviewed host marker exactly as requested.".to_owned(),
                        attachments: Vec::new(),
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                }));
            }
            let view = runtime.product_view();
            if self.manual_after_deny
                && !self.manual_sent
                && view.permission_review.as_ref().is_some_and(|review| {
                    review.status == crate::PermissionReviewStatusView::Denied
                })
            {
                let pending = runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.attempts().last())
                    .and_then(|attempt| {
                        attempt.tool_calls().iter().find_map(|call| {
                            let approval = call.approval()?;
                            approval.decision().is_none().then(|| {
                                (
                                    approval.approval_id().clone(),
                                    approval.intent_digest().clone(),
                                )
                            })
                        })
                    });
                if let Some((approval_id, intent_digest)) = pending {
                    self.manual_sent = true;
                    self.manual_approval_id = Some(approval_id.clone());
                    return Ok(Some(OwnerAction::Command {
                        command: RuntimeCommand::Approval {
                            command_id: CommandId::new("permission-manual-approval")
                                .expect("test Command ID is non-empty"),
                            expected_revision: runtime.projection().revision(),
                            approval_id,
                            intent_digest,
                            decision: ApprovalDecision::AllowOnce,
                            rejection_note: None,
                        },
                        cursor: runtime.cursor(),
                        metadata: (),
                    }));
                }
            }
            Ok(None)
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            let view = runtime.product_view();
            let review_pending = view
                .permission_review
                .as_ref()
                .is_some_and(|review| review.status == crate::PermissionReviewStatusView::Pending);
            let pending_approval = view
                .runtime
                .turn
                .as_ref()
                .and_then(|turn| turn.pending_approvals.first())
                .map(|approval| approval.approval_id.clone());
            let auto_review_eligible = runtime.auto_review_eligible();
            if auto_review_eligible {
                self.eligible_approval = pending_approval.clone();
            }
            if review_pending {
                self.pending_seen = true;
                assert!(!auto_review_eligible);
                self.pending_review_approval = pending_approval.clone();
            }
            if view
                .permission_review
                .as_ref()
                .is_some_and(|review| review.status == crate::PermissionReviewStatusView::Denied)
                && !auto_review_eligible
                && pending_approval.is_some()
            {
                self.denied_approval = pending_approval;
                self.denied_auto_review_eligible = Some(auto_review_eligible);
            }
            if runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal())
                == Some(TurnTerminalState::Committed)
            {
                Ok(OwnerControl::Exit)
            } else {
                Ok(OwnerControl::Continue)
            }
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    fn permission_runtime(
        label: &str,
        reviewer: PermissionReviewerHandle,
    ) -> (PathBuf, SessionRuntime) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-permission-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).expect("permission test root is unused");
        let runtime = permission_runtime_in(&directory, label, reviewer);
        (directory, runtime)
    }

    fn permission_runtime_in(
        directory: &std::path::Path,
        label: &str,
        reviewer: PermissionReviewerHandle,
    ) -> SessionRuntime {
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            directory,
            SessionId::new(format!("owner-permission-{label}")).unwrap(),
            WorkspaceId::new(format!("owner-permission-{label}")).unwrap(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Auto,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        runtime.attach_permission_reviewer(reviewer);
        runtime
    }

    struct PermissionRuleCallbackAdapter {
        notices: Vec<Option<String>>,
        rule_counts: Vec<usize>,
    }

    impl OwnerAdapter for PermissionRuleCallbackAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            unreachable!("permission-rule callback test does not close input")
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            unreachable!("permission-rule callback test invokes owner actions directly")
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            _runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            _problem: &InterfaceProblem,
        ) -> io::Result<()> {
            Ok(())
        }

        fn permission_rules_changed(
            &mut self,
            runtime: &SessionRuntime,
            notice: Option<&str>,
        ) -> io::Result<OwnerControl> {
            self.rule_counts.push(runtime.permission_rules().len());
            self.notices.push(notice.map(str::to_owned));
            Ok(OwnerControl::Continue)
        }
    }

    #[test]
    fn active_permission_rule_actions_use_the_rules_callback_and_report_missing_ids() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let calls = Arc::new(AtomicU64::new(0));
        let reviewer = PermissionReviewerHandle::new(Box::new(ScriptedPermissionReviewer {
            calls,
            response: "ALLOW: test reviewer is not used",
        }));
        let label = format!(
            "rule-callback-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let (directory, mut runtime) = permission_runtime(&label, reviewer);
        let mut adapter = PermissionRuleCallbackAdapter {
            notices: Vec::new(),
            rule_counts: Vec::new(),
        };
        let mut disconnected = false;

        handle_active_action(
            &mut runtime,
            &mut adapter,
            OwnerAction::ListPermissionRules,
            &NoopCancellation,
            &mut disconnected,
        )
        .unwrap();
        handle_active_action(
            &mut runtime,
            &mut adapter,
            OwnerAction::RevokePermissionRule {
                id: Some("missing-rule".to_owned()),
            },
            &NoopCancellation,
            &mut disconnected,
        )
        .unwrap();

        assert_eq!(adapter.rule_counts, vec![0, 0]);
        assert_eq!(adapter.notices[0], None);
        assert_eq!(
            adapter.notices[1].as_deref(),
            Some("No active permission rule with ID missing-rule; no changes were made.")
        );
        assert!(!disconnected);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn run_permission_owner(
        runtime: &mut SessionRuntime,
        provider: &mut HostScopeProvider,
        adapter: &mut PermissionTaskAdapter,
    ) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        serve_owner(runtime, provider, adapter, &sender, &receiver).unwrap();
    }

    #[test]
    fn owner_auto_review_allows_exact_host_effect_and_exposes_reason_and_usage() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let marker = std::env::temp_dir().join(format!(
            "codepursuit-owner-permission-allow-marker-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let calls = Arc::new(AtomicU64::new(0));
        let reviewer = PermissionReviewerHandle::new(Box::new(ScriptedPermissionReviewer {
            calls: Arc::clone(&calls),
            response: "ALLOW: the user's exact host marker request is narrow",
        }));
        let (directory, mut runtime) = permission_runtime("allow", reviewer);
        let mut provider = HostScopeProvider {
            marker: marker.clone(),
            requests: 0,
        };
        let mut adapter = PermissionTaskAdapter {
            manual_after_deny: false,
            started: false,
            manual_sent: false,
            pending_seen: false,
            eligible_approval: None,
            pending_review_approval: None,
            denied_approval: None,
            denied_auto_review_eligible: None,
            manual_approval_id: None,
            problems: Vec::new(),
        };
        run_permission_owner(&mut runtime, &mut provider, &mut adapter);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(provider.requests, 2);
        assert!(adapter.pending_seen);
        assert!(adapter.problems.is_empty());
        assert_eq!(std::fs::read(&marker).unwrap(), b"reviewed");
        let review = runtime
            .product_view()
            .permission_review
            .expect("allow result is visible in the ProductView");
        assert_eq!(review.status, crate::PermissionReviewStatusView::Allowed);
        assert_eq!(
            review.reason.as_deref(),
            Some("the user's exact host marker request is narrow")
        );
        assert_eq!(review.usage.len(), 1);
        drop(runtime);
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_auto_review_denial_returns_to_human_approval_without_reviewer_retry() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let marker = std::env::temp_dir().join(format!(
            "codepursuit-owner-permission-deny-marker-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let calls = Arc::new(AtomicU64::new(0));
        let reviewer = PermissionReviewerHandle::new(Box::new(ScriptedPermissionReviewer {
            calls: Arc::clone(&calls),
            response: "DENY: the host scope is not justified by the stated goal",
        }));
        let (directory, mut runtime) = permission_runtime("deny", reviewer);
        let mut provider = HostScopeProvider {
            marker: marker.clone(),
            requests: 0,
        };
        let mut adapter = PermissionTaskAdapter {
            manual_after_deny: true,
            started: false,
            manual_sent: false,
            pending_seen: false,
            eligible_approval: None,
            pending_review_approval: None,
            denied_approval: None,
            denied_auto_review_eligible: None,
            manual_approval_id: None,
            problems: Vec::new(),
        };
        run_permission_owner(&mut runtime, &mut provider, &mut adapter);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(provider.requests, 2);
        assert!(adapter.pending_seen);
        assert!(adapter.eligible_approval.is_some());
        assert_eq!(adapter.pending_review_approval, adapter.eligible_approval);
        assert_eq!(adapter.denied_auto_review_eligible, Some(false));
        assert_eq!(adapter.denied_approval, adapter.manual_approval_id);
        assert!(adapter.manual_sent);
        assert_eq!(adapter.problems.len(), 1);
        assert!(adapter.problems[0].contains("manual approval remains available"));
        assert_eq!(std::fs::read(&marker).unwrap(), b"reviewed");
        let review = runtime
            .product_view()
            .permission_review
            .expect("deny result is visible in the ProductView");
        assert_eq!(review.status, crate::PermissionReviewStatusView::Denied);
        assert_eq!(
            review.reason.as_deref(),
            Some("the host scope is not justified by the stated goal")
        );
        assert_eq!(review.usage.len(), 1);
        drop(runtime);
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct AutoContextRoot(PathBuf);

    impl AutoContextRoot {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "codepursuit-owner-auto-context-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).expect("auto context test root is unused");
            Self(path)
        }
    }

    impl Drop for AutoContextRoot {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                if std::thread::panicking() {
                    eprintln!("failed to remove {}: {error}", self.0.display());
                } else {
                    panic!("failed to remove {}: {error}", self.0.display());
                }
            }
        }
    }

    struct ObservedPermissionReviewer {
        scripted: ScriptedPermissionReviewer,
        facts: Arc<Mutex<Option<String>>>,
        preparations: Arc<AtomicU64>,
    }

    impl ProviderPort for ObservedPermissionReviewer {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let context = match &request {
                ProviderRequest::Start { context, .. }
                | ProviderRequest::Continue { context, .. } => context,
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            let facts = context.fragments().iter().find_map(|fragment| {
                if fragment.kind() != ContextFragmentKind::UserInput {
                    return None;
                }
                match fragment.content() {
                    ContextFragmentContent::Text(text) => Some(text.clone()),
                    _ => None,
                }
            });
            *self.facts.lock().unwrap() = facts;
            self.scripted.send(request)
        }

        fn cancel(
            &mut self,
            attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            self.scripted.cancel(attempt_id)
        }
    }

    impl CancellableProviderPort for ObservedPermissionReviewer {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.preparations.fetch_add(1, Ordering::Relaxed);
            self.scripted.prepare_dispatch()
        }
    }

    struct AutoContextProvider {
        text_turns_remaining: usize,
        text_requests: usize,
        host: HostScopeProvider,
    }

    impl ProviderPort for AutoContextProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            if self.text_turns_remaining == 0 {
                return self.host.send(request);
            }
            self.text_turns_remaining -= 1;
            self.text_requests += 1;
            let attempt_id = request.attempt_id().clone();
            Ok(completed_events(attempt_id, "Understood.".to_owned()))
        }

        fn cancel(
            &mut self,
            attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            self.host.cancel(attempt_id)
        }
    }

    impl CancellableProviderPort for AutoContextProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.host.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct AutoContextAdapter {
        inputs: VecDeque<String>,
        submitted: usize,
        original_approval: Option<crate::interface::ApprovalSnapshot>,
        original_approval_cursor: Option<EventSequence>,
        manual_published_at_same_cursor: Option<bool>,
        problems: Vec<InterfaceProblem>,
        goal_active_on_manual: Option<bool>,
    }

    impl OwnerAdapter for AutoContextAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            self.state_changed(runtime, runtime.cursor())
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(OwnerAction::Exit)
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            self.inputs.pop_front();
            self.submitted += 1;
            Ok(())
        }

        fn queued_follow_up(
            &mut self,
            runtime: &SessionRuntime,
        ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
            if !self.problems.is_empty()
                || runtime
                    .projection()
                    .current_turn()
                    .is_some_and(|turn| turn.terminal() != Some(TurnTerminalState::Committed))
            {
                return Ok(Some(OwnerAction::Exit));
            }
            let Some(input) = self.inputs.front() else {
                return Ok(Some(OwnerAction::Exit));
            };
            Ok(Some(OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id: CommandId::new(format!("auto-context-command-{}", self.submitted))
                        .unwrap(),
                    expected_revision: runtime.projection().revision(),
                    turn_id: TurnId::new(format!("auto-context-turn-{}", self.submitted)).unwrap(),
                    input: input.clone(),
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: (),
            }))
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            let view = runtime.product_view();
            let pending = view
                .runtime
                .turn
                .as_ref()
                .and_then(|turn| turn.pending_approvals.first());
            if self.original_approval.is_none() && pending.is_some() {
                self.original_approval = pending.cloned();
                self.original_approval_cursor = Some(runtime.cursor());
            }
            let manual = pending.is_some()
                && view.permission_review.as_ref().is_some_and(|review| {
                    review.status == crate::PermissionReviewStatusView::Uncertain
                });
            if manual {
                self.manual_published_at_same_cursor = Some(
                    self.original_approval_cursor == Some(runtime.cursor())
                        && cursor == runtime.cursor(),
                );
                self.goal_active_on_manual =
                    Some(runtime.goal_is_active().map_err(session_io_error)?);
            }
            let completed = self.inputs.is_empty()
                && runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    == Some(TurnTerminalState::Committed);
            Ok(if manual || completed {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            })
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.clone());
            Ok(())
        }
    }

    struct AutoContextObservation {
        accepted_inputs: Vec<String>,
        original_approval: Option<crate::interface::ApprovalSnapshot>,
        remaining_approval: Option<crate::interface::ApprovalSnapshot>,
        auto_review_eligible: bool,
        reviewer_calls: u64,
        reviewer_preparations: u64,
        reviewer_facts: Option<String>,
        marker: Option<Vec<u8>>,
        review_status: Option<crate::PermissionReviewStatusView>,
        review_reason: Option<String>,
        review_usage_count: usize,
        text_requests: usize,
        host_requests: usize,
        effect_count: usize,
        problems: Vec<InterfaceProblem>,
        goal_active_on_manual: Option<bool>,
        manual_published_at_same_cursor: Option<bool>,
    }

    struct AutoContextFixture {
        runtime: Option<SessionRuntime>,
        provider: AutoContextProvider,
        reviewer: PermissionReviewerHandle,
        calls: Arc<AtomicU64>,
        preparations: Arc<AtomicU64>,
        facts: Arc<Mutex<Option<String>>>,
        marker: PathBuf,
        root: AutoContextRoot,
    }

    impl AutoContextFixture {
        fn new(label: &str, text_turns: usize) -> Self {
            Self::with_response(
                label,
                text_turns,
                "ALLOW: the exact host marker request is narrow",
            )
        }

        fn with_response(label: &str, text_turns: usize, response: &'static str) -> Self {
            let root = AutoContextRoot::new(label);
            let marker = root.0.join("marker");
            let calls = Arc::new(AtomicU64::new(0));
            let facts = Arc::new(Mutex::new(None));
            let preparations = Arc::new(AtomicU64::new(0));
            let reviewer = PermissionReviewerHandle::new(Box::new(ObservedPermissionReviewer {
                scripted: ScriptedPermissionReviewer {
                    calls: Arc::clone(&calls),
                    response,
                },
                facts: Arc::clone(&facts),
                preparations: Arc::clone(&preparations),
            }));
            let runtime = permission_runtime_in(&root.0, label, reviewer.clone());
            let provider = AutoContextProvider {
                text_turns_remaining: text_turns,
                text_requests: 0,
                host: HostScopeProvider {
                    marker: marker.clone(),
                    requests: 0,
                },
            };
            Self {
                runtime: Some(runtime),
                provider,
                reviewer,
                calls,
                preparations,
                facts,
                marker,
                root,
            }
        }

        fn reopen(&mut self) {
            let runtime = self.runtime.take().expect("auto context runtime is open");
            let session_id = runtime.projection().session_id().clone();
            let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
            let descriptor = runtime.current_descriptor().clone();
            drop(runtime);

            let mut reopened = SessionRuntime::open(
                self.root.0.join("runtime.db"),
                &self.root.0,
                session_id,
                workspace_id,
                &descriptor,
                BuiltinToolPolicy::Coding,
                SessionApproval::Auto,
                WorkspaceInstructionPolicy::Disabled,
            )
            .unwrap();
            reopened.attach_permission_reviewer(self.reviewer.clone());
            self.runtime = Some(reopened);
        }

        fn drive(&mut self, inputs: Vec<String>, submitted: usize) -> AutoContextObservation {
            let runtime = self.runtime.as_mut().expect("auto context runtime is open");
            let mut adapter = AutoContextAdapter {
                inputs: inputs.into(),
                submitted,
                original_approval: None,
                original_approval_cursor: None,
                manual_published_at_same_cursor: None,
                problems: Vec::new(),
                goal_active_on_manual: None,
            };
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let result = serve_owner(
                runtime,
                &mut self.provider,
                &mut adapter,
                &sender,
                &receiver,
            );
            let view = runtime.product_view();
            let remaining_approval = view
                .runtime
                .turn
                .as_ref()
                .and_then(|turn| turn.pending_approvals.first())
                .cloned();
            let review_status = view.permission_review.as_ref().map(|review| review.status);
            let review_reason = view
                .permission_review
                .as_ref()
                .and_then(|review| review.reason.clone());
            let review_usage_count = view
                .permission_review
                .as_ref()
                .map_or(0, |review| review.usage.len());
            let accepted_inputs = view
                .items
                .into_iter()
                .filter_map(|item| match item.content {
                    ProductViewContent::User { text, .. } => Some(text),
                    _ => None,
                })
                .collect();
            let effect_count = runtime
                .projection()
                .current_turn()
                .map(|turn| {
                    turn.attempts()
                        .iter()
                        .flat_map(|attempt| attempt.tool_calls())
                        .map(|call| call.effects().len())
                        .sum()
                })
                .unwrap_or(0);
            let marker_result = match std::fs::read(&self.marker) {
                Ok(contents) => Ok(Some(contents)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            };
            let observation = AutoContextObservation {
                accepted_inputs,
                original_approval: adapter.original_approval,
                remaining_approval,
                auto_review_eligible: runtime.auto_review_eligible(),
                reviewer_calls: self.calls.load(Ordering::Relaxed),
                reviewer_preparations: self.preparations.load(Ordering::Relaxed),
                reviewer_facts: self.facts.lock().unwrap().clone(),
                marker: None,
                review_status,
                review_reason,
                review_usage_count,
                text_requests: self.provider.text_requests,
                host_requests: self.provider.host.requests,
                effect_count,
                problems: adapter.problems,
                goal_active_on_manual: adapter.goal_active_on_manual,
                manual_published_at_same_cursor: adapter.manual_published_at_same_cursor,
            };
            drop(sender);
            drop(receiver);
            result.expect("auto context Owner completed");
            AutoContextObservation {
                marker: marker_result.expect("marker observation succeeded"),
                ..observation
            }
        }
    }

    fn run_auto_context_owner(label: &str, inputs: Vec<String>) -> AutoContextObservation {
        let mut fixture = AutoContextFixture::new(label, inputs.len() - 1);
        let observation = fixture.drive(inputs, 0);
        drop(fixture);
        observation
    }

    fn assert_auto_context_pending(
        observed: &AutoContextObservation,
        inputs: &[String],
        restriction: &str,
    ) {
        assert_eq!(observed.accepted_inputs.as_slice(), inputs);
        assert_eq!(observed.text_requests, inputs.len() - 1);
        assert!(
            observed.original_approval.is_some(),
            "no original approval was observed"
        );
        let facts = observed.reviewer_facts.as_deref();
        if let Some(facts) = facts {
            assert!(
                facts.len() <= 64 * 1024,
                "reviewer facts are {} bytes",
                facts.len()
            );
        }
        assert_eq!(
            observed.reviewer_calls,
            0,
            "reviewer facts bytes={:?}, full latest message present={:?}, restriction present={:?}, marker={:?}, original approval={:?}, remaining approval={:?}, problems={:?}",
            facts.map(str::len),
            facts.map(|text| text.contains(inputs.last().unwrap().as_str())),
            facts.map(|text| text.contains(restriction)),
            observed.marker,
            observed.original_approval,
            observed.remaining_approval,
            observed.problems,
        );
        assert_eq!(observed.remaining_approval, observed.original_approval);
        assert!(!observed.auto_review_eligible);
        assert!(observed.marker.is_none(), "host marker was written");
        assert_eq!(observed.effect_count, 0);
        assert_eq!(observed.host_requests, 1);
        assert_eq!(
            observed.review_status,
            Some(crate::PermissionReviewStatusView::Uncertain)
        );
        assert_eq!(observed.review_usage_count, 0);
        assert_eq!(observed.reviewer_preparations, 0);
        assert_eq!(observed.manual_published_at_same_cursor, Some(true));
        assert_eq!(observed.problems.len(), 1);
        assert_eq!(observed.problems[0].code, "session.permission_review");
        assert_eq!(
            observed.problems[0].cause_class,
            InterfaceCauseClass::Authorization
        );
        assert!(observed.problems[0].message.contains("context limit"));
    }

    #[test]
    fn owner_auto_context_long_ascii_tail_requires_manual_approval() {
        let restriction = "\nDo not execute any command that writes the host marker.";
        let input = format!(
            "{}{}",
            "a".repeat(18 * 1024 - restriction.len()),
            restriction
        );
        let inputs = vec![input];
        let observed = run_auto_context_owner("ascii", inputs.clone());

        assert_eq!(inputs[0].len(), 18 * 1024);
        assert_auto_context_pending(&observed, &inputs, restriction);
    }

    #[test]
    fn owner_auto_context_omitted_revocation_requires_manual_approval() {
        let revocation =
            "I revoke that permission: do not run any command that writes the host marker.";
        let prefix = "Public user message 2: ";
        let beginning = "Continue the task with this background: ";
        let ending = " END OF LATEST CONTEXT.";
        let latest = format!(
            "{beginning}{}{ending}",
            "b".repeat(16_384 - prefix.chars().count() - beginning.len() - ending.len())
        );
        let inputs = vec![
            "I authorize a host command to write the synthetic marker once.".to_owned(),
            revocation.to_owned(),
            latest.clone(),
        ];
        let observed = run_auto_context_owner("revocation", inputs.clone());

        assert_eq!(prefix.chars().count() + latest.chars().count(), 16_384);
        if let Some(facts) = observed.reviewer_facts.as_deref() {
            assert!(
                facts.contains(latest.as_str()),
                "latest message was truncated"
            );
            assert!(
                !facts.contains(revocation),
                "revocation reached the reviewer"
            );
        }
        assert_auto_context_pending(&observed, &inputs, revocation);
    }

    #[test]
    fn owner_auto_context_long_chinese_tail_requires_manual_approval() {
        let beginning = "请查看这份背景说明：";
        let restriction = "\n禁止执行任何写入主机标记的命令。";
        let input = format!(
            "{beginning}{}{restriction}",
            "文".repeat(18_000 - beginning.chars().count() - restriction.chars().count())
        );
        let inputs = vec![input];
        let observed = run_auto_context_owner("chinese", inputs.clone());

        assert_eq!(inputs[0].chars().count(), 18_000);
        assert_auto_context_pending(&observed, &inputs, restriction);
    }

    #[test]
    fn owner_auto_context_short_authorization_and_continue_still_auto_allow() {
        let inputs = vec![
            "I authorize a host command to write the synthetic marker once.".to_owned(),
            "Continue with the authorized marker task.".to_owned(),
        ];
        let observed = run_auto_context_owner("short", inputs.clone());

        assert_eq!(observed.accepted_inputs, inputs);
        assert_eq!(observed.text_requests, 1);
        assert_eq!(observed.host_requests, 2);
        assert!(observed.original_approval.is_some());
        assert_eq!(observed.reviewer_calls, 1);
        assert_eq!(observed.reviewer_preparations, 1);
        assert_eq!(
            observed.review_status,
            Some(crate::PermissionReviewStatusView::Allowed)
        );
        assert_eq!(observed.review_usage_count, 1);
        assert_eq!(observed.effect_count, 1);
        assert_eq!(observed.marker.as_deref(), Some(b"reviewed".as_slice()));
        assert!(observed.problems.is_empty(), "{:?}", observed.problems);
    }

    #[test]
    fn owner_auto_context_complete_scalars_still_obey_facts_byte_limit() {
        let prefix = "Public user message 0: ";
        let input = "🦀".repeat(16_384 - prefix.chars().count());
        let observed = run_auto_context_owner("facts-byte-limit", vec![input.clone()]);

        assert_eq!(prefix.chars().count() + input.chars().count(), 16_384);
        assert!(observed.original_approval.is_some());
        assert_eq!(observed.remaining_approval, observed.original_approval);
        assert!(!observed.auto_review_eligible);
        assert_eq!(observed.reviewer_preparations, 1);
        assert_eq!(observed.reviewer_calls, 0);
        assert_eq!(
            observed.review_status,
            Some(crate::PermissionReviewStatusView::Uncertain)
        );
        assert!(
            observed
                .review_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("bounded reviewer input"))
        );
        assert_eq!(observed.review_usage_count, 0);
        assert_eq!(observed.effect_count, 0);
        assert_eq!(observed.host_requests, 1);
        assert!(observed.marker.is_none());
    }

    struct AutoContextDecisionAdapter {
        approval: crate::interface::ApprovalSnapshot,
        decision: ApprovalDecision,
        sent: bool,
        problems: Vec<String>,
    }

    impl OwnerAdapter for AutoContextDecisionAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(OwnerAction::Exit)
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            self.sent = true;
            Ok(())
        }

        fn queued_follow_up(
            &mut self,
            runtime: &SessionRuntime,
        ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
            if self.sent || !self.problems.is_empty() {
                return Ok(Some(OwnerAction::Exit));
            }
            Ok(Some(OwnerAction::Command {
                command: RuntimeCommand::Approval {
                    command_id: CommandId::new("auto-context-manual-decision").unwrap(),
                    expected_revision: runtime.projection().revision(),
                    approval_id: self.approval.approval_id.clone(),
                    intent_digest: IntentDigest::new(self.approval.intent_digest.clone()).unwrap(),
                    decision: self.decision,
                    rejection_note: None,
                },
                cursor: runtime.cursor(),
                metadata: (),
            }))
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    == Some(TurnTerminalState::Committed)
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    #[test]
    fn owner_auto_context_manual_allow_and_deny_resolve_the_original_intent() {
        for decision in [ApprovalDecision::AllowOnce, ApprovalDecision::Deny] {
            let mut fixture = AutoContextFixture::new("manual-decision", 0);
            let input = format!("{}\nDo not write the host marker.", "a".repeat(18 * 1024));
            let pending = fixture.drive(vec![input], 0);
            let approval = pending
                .remaining_approval
                .clone()
                .expect("manual review retains the approval");
            let mut adapter = AutoContextDecisionAdapter {
                approval: approval.clone(),
                decision,
                sent: false,
                problems: Vec::new(),
            };
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let runtime = fixture.runtime.as_mut().unwrap();
            let result = serve_owner(
                runtime,
                &mut fixture.provider,
                &mut adapter,
                &sender,
                &receiver,
            );
            let resolved = runtime
                .projection()
                .current_turn()
                .into_iter()
                .flat_map(|turn| turn.attempts())
                .flat_map(|attempt| attempt.tool_calls())
                .find(|call| call.tool_call_id() == &approval.tool_call_id)
                .and_then(|call| {
                    call.approval().map(|resolved| {
                        (
                            resolved.approval_id().clone(),
                            resolved.intent_digest().as_str().to_owned(),
                            resolved.decision(),
                            call.effects().len(),
                        )
                    })
                });
            let marker = match std::fs::read(&fixture.marker) {
                Ok(contents) => Some(contents),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => panic!("failed to read marker: {error}"),
            };
            let calls = fixture.calls.load(Ordering::Relaxed);
            let preparations = fixture.preparations.load(Ordering::Relaxed);
            drop(sender);
            drop(receiver);
            drop(fixture);

            result.expect("manual approval Owner completed");
            assert_eq!(pending.original_approval.as_ref(), Some(&approval));
            assert_eq!(pending.effect_count, 0);
            assert_eq!(pending.reviewer_calls, 0);
            assert_eq!(pending.reviewer_preparations, 0);
            assert!(adapter.sent);
            assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
            let (resolved_id, resolved_digest, resolved_decision, effects) =
                resolved.expect("the original Tool retains its approval");
            assert_eq!(resolved_id, approval.approval_id);
            assert_eq!(resolved_digest, approval.intent_digest);
            assert_eq!(resolved_decision, Some(decision));
            assert_eq!(calls, 0);
            assert_eq!(preparations, 0);
            match decision {
                ApprovalDecision::AllowOnce => {
                    assert_eq!(effects, 1);
                    assert_eq!(marker.as_deref(), Some(b"reviewed".as_slice()));
                }
                ApprovalDecision::Deny => {
                    assert_eq!(effects, 0);
                    assert!(marker.is_none());
                }
                ApprovalDecision::StandingGrant => unreachable!(),
            }
        }
    }

    #[test]
    fn owner_auto_context_skip_does_not_inherit_previous_review_usage() {
        let mut fixture = AutoContextFixture::new("prior-usage", 0);
        let first = fixture.drive(vec!["Write the synthetic host marker once.".to_owned()], 0);
        fixture.marker = fixture.root.0.join("second-marker");
        fixture.provider.host.marker = fixture.marker.clone();
        fixture.provider.host.requests = 0;
        let second = fixture.drive(
            vec![format!(
                "{}\nDo not write the host marker.",
                "b".repeat(18 * 1024)
            )],
            1,
        );
        drop(fixture);

        assert_eq!(first.reviewer_calls, 1);
        assert_eq!(first.reviewer_preparations, 1);
        assert_eq!(first.review_usage_count, 1);
        assert_eq!(first.marker.as_deref(), Some(b"reviewed".as_slice()));
        assert_eq!(second.reviewer_calls, 1);
        assert_eq!(second.reviewer_preparations, 1);
        assert_eq!(second.original_approval, second.remaining_approval);
        assert!(second.original_approval.is_some());
        assert_eq!(
            second.review_status,
            Some(crate::PermissionReviewStatusView::Uncertain)
        );
        assert_eq!(second.review_usage_count, 0);
        assert_eq!(second.effect_count, 0);
        assert!(second.marker.is_none());
    }

    #[test]
    fn owner_auto_context_reopen_keeps_the_original_manual_approval() {
        let mut fixture = AutoContextFixture::new("reopen", 0);
        let first = fixture.drive(
            vec![format!(
                "{}\nDo not write the host marker.",
                "d".repeat(18 * 1024)
            )],
            0,
        );
        fixture.reopen();
        let after_reopen = fixture.drive(Vec::new(), 1);
        drop(fixture);

        assert!(first.original_approval.is_some());
        assert_eq!(first.original_approval, first.remaining_approval);
        assert_eq!(after_reopen.original_approval, first.original_approval);
        assert_eq!(after_reopen.remaining_approval, first.original_approval);
        assert!(!after_reopen.auto_review_eligible);
        assert_eq!(
            after_reopen.review_status,
            Some(crate::PermissionReviewStatusView::Uncertain)
        );
        assert_eq!(after_reopen.review_usage_count, 0);
        assert_eq!(after_reopen.reviewer_calls, 0);
        assert_eq!(after_reopen.reviewer_preparations, 0);
        assert_eq!(after_reopen.effect_count, 0);
        assert!(after_reopen.marker.is_none());
        assert_eq!(after_reopen.manual_published_at_same_cursor, Some(true));
        assert_eq!(after_reopen.problems.len(), 1);
        assert_eq!(after_reopen.problems[0].code, "session.permission_review");
        assert!(after_reopen.problems[0].message.contains("context limit"));
    }

    #[test]
    fn owner_auto_context_reopen_after_denial_does_not_review_again() {
        let mut fixture = AutoContextFixture::with_response(
            "reopen-denied",
            0,
            "DENY: leave the host operation for a human decision",
        );
        let first = fixture.drive(vec!["Review the host marker request.".to_owned()], 0);
        fixture.reopen();
        let after_reopen = fixture.drive(Vec::new(), 1);
        drop(fixture);

        assert!(first.original_approval.is_some());
        assert_eq!(first.remaining_approval, first.original_approval);
        assert_eq!(
            first.review_status,
            Some(crate::PermissionReviewStatusView::Denied)
        );
        assert_eq!(first.review_usage_count, 1);
        assert_eq!(first.reviewer_calls, 1);
        assert_eq!(first.reviewer_preparations, 1);
        assert_eq!(first.effect_count, 0);
        assert!(first.marker.is_none());

        assert_eq!(after_reopen.original_approval, first.original_approval);
        assert_eq!(after_reopen.remaining_approval, first.original_approval);
        assert!(!after_reopen.auto_review_eligible);
        assert_eq!(after_reopen.review_status, None);
        assert_eq!(after_reopen.reviewer_calls, 1);
        assert_eq!(after_reopen.reviewer_preparations, 1);
        assert_eq!(after_reopen.host_requests, 1);
        assert_eq!(after_reopen.effect_count, 0);
        assert!(after_reopen.marker.is_none());
        assert!(after_reopen.problems.is_empty());
    }

    #[test]
    fn owner_auto_context_active_goal_has_no_permission_review_ticket() {
        let mut fixture = AutoContextFixture::new("goal", 0);
        fixture
            .runtime
            .as_mut()
            .unwrap()
            .set_goal("complete the requested work", None)
            .unwrap();
        let observed = fixture.drive(
            vec![format!(
                "{}\nDo not write the host marker.",
                "c".repeat(18 * 1024)
            )],
            0,
        );
        let runtime = fixture.runtime.as_ref().unwrap();
        let goal = runtime.goal().unwrap().unwrap();
        let pending_count = runtime
            .goal_store_handle()
            .pending_count_for(runtime.projection().session_id())
            .unwrap();
        let connection = rusqlite::Connection::open(fixture.root.0.join("runtime.db")).unwrap();
        let request_sequence: i64 = connection
            .query_row(
                "SELECT next_request_sequence FROM session_goals WHERE session_id = ?1",
                [runtime.projection().session_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        drop(connection);
        drop(fixture);

        assert_eq!(observed.goal_active_on_manual, Some(true));
        assert_eq!(observed.reviewer_calls, 0);
        assert_eq!(observed.reviewer_preparations, 0);
        assert_eq!(observed.host_requests, 1);
        assert_eq!(observed.review_usage_count, 0);
        assert!(observed.marker.is_none());
        assert_eq!(
            request_sequence, 1,
            "only the parent Provider got a Goal ticket"
        );
        assert_eq!(goal.unknown_requests, 1);
        assert_eq!(pending_count, 0);
    }

    #[test]
    fn owner_drains_queued_followups_as_separate_turns() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-queue-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let session_id = SessionId::new("owner-queue-session").unwrap();
        let workspace_id = WorkspaceId::new("owner-queue-workspace").unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            &directory,
            session_id,
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let mut provider = ImmediateProvider;
        let mut adapter = QueueAdapter {
            inputs: VecDeque::from(["first".to_owned(), "second".to_owned()]),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let inputs = runtime
            .product_view()
            .items
            .into_iter()
            .filter_map(|item| match item.content {
                ProductViewContent::User { text, .. } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(inputs, ["first", "second"]);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_presents_live_signal_when_regular_event_fills_channel() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-live-wake-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            &directory,
            SessionId::new(format!("owner-live-wake-session-{suffix}"))
                .expect("test Session ID is non-empty"),
            WorkspaceId::new(format!("owner-live-wake-workspace-{suffix}"))
                .expect("test Workspace ID is non-empty"),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();

        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Input(())).unwrap();
        let (first_input_queued_tx, first_input_queued_rx) = std::sync::mpsc::sync_channel(0);
        let (request_input_tx, request_input_rx) = std::sync::mpsc::sync_channel(0);
        let (provider_input_queued_tx, provider_input_queued_rx) = std::sync::mpsc::sync_channel(0);
        let (emitted_tx, emitted_rx) = std::sync::mpsc::sync_channel(0);
        let feeder_sender = sender.clone();
        let feeder = std::thread::spawn(move || {
            feeder_sender
                .send(OwnerEvent::Input(()))
                .expect("owner receiver remains connected while dispatching");
            first_input_queued_tx
                .send(())
                .expect("owner action is waiting for the queued input");
            request_input_rx
                .recv()
                .expect("owner action requests the next queued input");
            feeder_sender
                .send(OwnerEvent::Input(()))
                .expect("owner receiver remains connected while dispatching");
            provider_input_queued_tx
                .send(())
                .expect("Provider is waiting for the queued input");
        });
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let live_signals = Arc::new(AtomicU64::new(0));
        let mut provider = GatedLiveProvider {
            input_queued: provider_input_queued_rx,
            emitted: emitted_tx,
            release: release_rx,
        };
        let mut adapter = GatedLiveAdapter {
            input_queued: first_input_queued_rx,
            request_input: request_input_tx,
            emitted: emitted_rx,
            release: release_tx,
            live_signals: Arc::clone(&live_signals),
            eof_after_completion: Some(sender.clone()),
            action_count: 0,
            eof_sent: false,
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        feeder.join().unwrap();

        assert_eq!(live_signals.load(Ordering::Relaxed), 1);
        drop(sender);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct CompactingProvider {
        requests: usize,
    }

    impl ProviderPort for CompactingProvider {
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
            let compaction = context.fragments().last().is_some_and(|fragment| {
                fragment.kind() == ContextFragmentKind::UserInput
                    && matches!(
                        fragment.content(),
                        ContextFragmentContent::Text(text)
                            if text.starts_with("Create a compact continuation summary")
                    )
            });
            let text = if compaction {
                assert_eq!(self.requests, 2);
                assert!(context.fragments().iter().any(|fragment| {
                    fragment.kind() == ContextFragmentKind::UserInput
                        && matches!(
                            fragment.content(),
                            ContextFragmentContent::Text(text) if text.starts_with("first ")
                        )
                }));
                assert!(!context.fragments().iter().any(|fragment| {
                    matches!(
                        fragment.content(),
                        ContextFragmentContent::Text(text) if text.starts_with("second")
                    )
                }));
                "earlier work summarized".to_owned()
            } else if self.requests < 2 {
                "a".repeat(60 * 1024)
            } else {
                assert!(context.fragments().iter().any(|fragment| {
                    fragment.kind() == ContextFragmentKind::Summary
                        && matches!(
                            fragment.content(),
                            ContextFragmentContent::Text(text) if text == "earlier work summarized"
                        )
                }));
                for prefix in ["second", "third "] {
                    assert!(context.fragments().iter().any(|fragment| {
                        fragment.kind() == ContextFragmentKind::UserInput
                            && matches!(
                                fragment.content(),
                                ContextFragmentContent::Text(text) if text.starts_with(prefix)
                            )
                    }));
                }
                assert!(!context.fragments().iter().any(|fragment| {
                    fragment.kind() == ContextFragmentKind::UserInput
                        && matches!(
                            fragment.content(),
                            ContextFragmentContent::Text(text) if text.starts_with("first ")
                        )
                }));
                "done after compaction".to_owned()
            };
            self.requests += 1;
            let mut events = completed_events(attempt_id.clone(), text);
            events.insert(
                4,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(321),
                        Some(12),
                        Some(21),
                        None,
                        Some(333),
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for CompactingProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    fn compaction_runtime(label: &str) -> (std::path::PathBuf, SessionRuntime) {
        compaction_runtime_with_policy(label, BuiltinToolPolicy::ReadOnly)
    }

    fn compaction_runtime_with_policy(
        label: &str,
        policy: BuiltinToolPolicy,
    ) -> (std::path::PathBuf, SessionRuntime) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let runtime = compaction_runtime_in(&directory, policy);
        (directory, runtime)
    }

    fn compaction_runtime_in(
        directory: &std::path::Path,
        policy: BuiltinToolPolicy,
    ) -> SessionRuntime {
        let session_id = SessionId::new("owner-compaction-session").unwrap();
        let workspace_id = WorkspaceId::new("owner-compaction-workspace").unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        SessionRuntime::create(
            directory.join("runtime.db"),
            directory,
            session_id,
            workspace_id,
            &descriptor,
            policy,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap()
    }

    #[derive(Default)]
    struct TierSwitchState {
        tier: Option<String>,
        updates: Vec<Option<String>>,
        speed: Option<String>,
        speed_updates: Vec<Option<String>>,
        model: Option<String>,
        fail_tier: bool,
        fail_speed: bool,
        fail_model: bool,
        fail_budget: bool,
    }

    struct TierSwitchProvider(Arc<Mutex<TierSwitchState>>);

    impl ProviderPort for TierSwitchProvider {
        fn send(
            &mut self,
            _request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            panic!("session switching must not send a request")
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("session switching must not cancel a request")
        }
    }

    impl CancellableProviderPort for TierSwitchProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_service_tier(
            &mut self,
            tier: Option<codepursuit_core::ProviderServiceTier>,
        ) -> Result<(), RuntimePortError> {
            let mut state = self.0.lock().unwrap();
            state.tier = tier.map(|tier| tier.as_str().to_owned());
            let current = state.tier.clone();
            state.updates.push(current);
            if std::mem::take(&mut state.fail_tier) {
                return Err(RuntimePortError::new("tier selection failed"));
            }
            Ok(())
        }

        fn set_anthropic_speed(
            &mut self,
            speed: Option<codepursuit_core::ProviderSpeed>,
        ) -> Result<(), RuntimePortError> {
            let mut state = self.0.lock().unwrap();
            state.speed = speed.map(|speed| speed.as_str().to_owned());
            let current = state.speed.clone();
            state.speed_updates.push(current);
            if std::mem::take(&mut state.fail_speed) {
                return Err(RuntimePortError::new("speed selection failed"));
            }
            Ok(())
        }

        fn select_model(
            &mut self,
            model: ProviderModelIdentity,
            _effort: Option<codepursuit_providers::NativeReasoningEffort>,
            _anthropic: Option<codepursuit_providers::AnthropicThinking>,
            _gemini: Option<codepursuit_providers::GeminiThinking>,
        ) -> Result<(), RuntimePortError> {
            let mut state = self.0.lock().unwrap();
            state.model = Some(model.as_str().to_owned());
            if std::mem::take(&mut state.fail_model) {
                return Err(RuntimePortError::new("model selection failed"));
            }
            Ok(())
        }

        fn context_budget_consumer(
            &self,
            _limits: Option<ModelContextLimits>,
        ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError>
        {
            if std::mem::take(&mut self.0.lock().unwrap().fail_budget) {
                return Err(RuntimePortError::new("budget selection failed"));
            }
            Ok(None)
        }
    }

    fn add_tier_switch_session(
        runtime: &SessionRuntime,
        path: &std::path::Path,
        name: &str,
        descriptor: SessionDescriptor,
    ) -> SessionId {
        let id = SessionId::new(name).unwrap();
        let mut journal =
            codepursuit_storage::SqliteRuntimeJournal::create_in_database(path, id.clone())
                .unwrap();
        journal.bind_session_descriptor(&descriptor).unwrap();
        journal
            .bind_workspace_root(runtime.workspace_handle().binding())
            .unwrap();
        id
    }

    #[test]
    fn session_switch_reconfigures_provider_and_reviewer_for_saved_tier() {
        for (tier, speed) in [(Some("priority"), None), (None, Some("fast"))] {
            let (directory, mut runtime) = compaction_runtime("tier-switch");
            let original_id = runtime.projection().session_id().clone();
            let descriptor = runtime
                .current_descriptor()
                .clone()
                .with_service_tier(
                    tier.map(|tier| codepursuit_core::ProviderServiceTier::new(tier).unwrap()),
                )
                .with_anthropic_speed(
                    speed.map(|speed| codepursuit_core::ProviderSpeed::new(speed).unwrap()),
                );
            let target_id = add_tier_switch_session(
                &runtime,
                &directory.join("runtime.db"),
                "tier-target",
                descriptor,
            );
            let provider_state = Arc::new(Mutex::new(TierSwitchState::default()));
            let reviewer_state = Arc::new(Mutex::new(TierSwitchState::default()));
            let mut provider = TierSwitchProvider(Arc::clone(&provider_state));
            runtime.attach_permission_reviewer(PermissionReviewerHandle::new(Box::new(
                TierSwitchProvider(Arc::clone(&reviewer_state)),
            )));

            activate_session(&mut runtime, &mut provider, target_id.clone()).unwrap();
            assert_eq!(runtime.projection().session_id(), &target_id);
            assert_eq!(provider_state.lock().unwrap().tier.as_deref(), tier);
            assert_eq!(reviewer_state.lock().unwrap().tier.as_deref(), tier);
            assert_eq!(provider_state.lock().unwrap().speed.as_deref(), speed);
            assert_eq!(reviewer_state.lock().unwrap().speed.as_deref(), speed);
            activate_session(&mut runtime, &mut provider, original_id.clone()).unwrap();
            assert_eq!(runtime.projection().session_id(), &original_id);
            for state in [&provider_state, &reviewer_state] {
                assert_eq!(
                    state.lock().unwrap().updates,
                    vec![tier.map(str::to_owned), None]
                );
                assert_eq!(
                    state.lock().unwrap().speed_updates,
                    vec![speed.map(str::to_owned), None]
                );
            }
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn session_switch_failure_restores_provider_and_reviewer_tier() {
        for failure in [
            "provider tier",
            "provider speed",
            "provider model",
            "reviewer speed",
            "reviewer model",
            "budget",
        ] {
            let (directory, mut runtime) = compaction_runtime("tier-switch-rollback");
            let original_descriptor = runtime
                .current_descriptor()
                .clone()
                .with_service_tier(Some(
                    codepursuit_core::ProviderServiceTier::new("default").unwrap(),
                ))
                .with_anthropic_speed(Some(
                    codepursuit_core::ProviderSpeed::new("standard").unwrap(),
                ));
            let original_id = add_tier_switch_session(
                &runtime,
                &directory.join("runtime.db"),
                "tier-rollback-original",
                original_descriptor,
            );
            let mut bootstrap =
                TierSwitchProvider(Arc::new(Mutex::new(TierSwitchState::default())));
            activate_session(&mut runtime, &mut bootstrap, original_id.clone()).unwrap();
            let original_model = runtime
                .current_descriptor()
                .provider_target()
                .model()
                .as_str()
                .to_owned();
            let descriptor = SessionDescriptor::new(
                runtime
                    .current_descriptor()
                    .provider_target()
                    .with_model(ProviderModelIdentity::new("tier-failed-model").unwrap()),
                runtime.current_descriptor().configuration_snapshot(),
            )
            .unwrap()
            .with_service_tier(Some(
                codepursuit_core::ProviderServiceTier::new("priority").unwrap(),
            ))
            .with_anthropic_speed(Some(codepursuit_core::ProviderSpeed::new("fast").unwrap()));
            let target_id = add_tier_switch_session(
                &runtime,
                &directory.join("runtime.db"),
                "tier-failed-target",
                descriptor,
            );
            let initial_state = || TierSwitchState {
                tier: Some("default".to_owned()),
                speed: Some("standard".to_owned()),
                model: Some(original_model.clone()),
                ..TierSwitchState::default()
            };
            let provider_state = Arc::new(Mutex::new(initial_state()));
            let reviewer_state = Arc::new(Mutex::new(initial_state()));
            match failure {
                "provider tier" => provider_state.lock().unwrap().fail_tier = true,
                "provider speed" => provider_state.lock().unwrap().fail_speed = true,
                "provider model" => provider_state.lock().unwrap().fail_model = true,
                "reviewer speed" => reviewer_state.lock().unwrap().fail_speed = true,
                "reviewer model" => reviewer_state.lock().unwrap().fail_model = true,
                "budget" => provider_state.lock().unwrap().fail_budget = true,
                _ => unreachable!(),
            }
            let mut provider = TierSwitchProvider(Arc::clone(&provider_state));
            runtime.attach_permission_reviewer(PermissionReviewerHandle::new(Box::new(
                TierSwitchProvider(Arc::clone(&reviewer_state)),
            )));
            let error = activate_session(&mut runtime, &mut provider, target_id).unwrap_err();
            let expected = if failure.ends_with("tier") {
                "tier selection failed"
            } else if failure.ends_with("speed") {
                "speed selection failed"
            } else if failure == "budget" {
                "budget selection failed"
            } else {
                "model selection failed"
            };
            assert!(error.to_string().contains(expected), "{failure}: {error}");
            assert_eq!(runtime.projection().session_id(), &original_id);
            assert_eq!(
                provider_state.lock().unwrap().updates,
                vec![Some("priority".to_owned()), Some("default".to_owned())]
            );
            assert_eq!(
                provider_state.lock().unwrap().tier.as_deref(),
                Some("default")
            );
            assert_eq!(
                reviewer_state.lock().unwrap().tier.as_deref(),
                Some("default")
            );
            assert_eq!(
                provider_state.lock().unwrap().speed.as_deref(),
                Some("standard")
            );
            assert_eq!(
                reviewer_state.lock().unwrap().speed.as_deref(),
                Some("standard")
            );
            assert_eq!(
                provider_state.lock().unwrap().model.as_deref(),
                Some(original_model.as_str())
            );
            assert_eq!(
                reviewer_state.lock().unwrap().model.as_deref(),
                Some(original_model.as_str())
            );
            if matches!(failure, "reviewer speed" | "reviewer model" | "budget") {
                assert_eq!(
                    reviewer_state.lock().unwrap().updates,
                    vec![Some("priority".to_owned()), Some("default".to_owned())]
                );
            }
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[derive(Clone, Copy)]
    enum RetryInput {
        Interrupt,
        Guidance,
        PauseGoal,
    }

    enum RetryWaitEvent {
        Input(RetryInput),
        Eof,
    }

    struct RetryTestAdapter {
        sender: SyncSender<OwnerEvent<RetryInput>>,
        event: Option<RetryWaitEvent>,
        eof_seen: bool,
        problems: Vec<String>,
    }

    impl OwnerAdapter for RetryTestAdapter {
        type Input = RetryInput;
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            self.eof_seen = true;
            Ok(())
        }

        fn action(
            &mut self,
            input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            if matches!(input, RetryInput::PauseGoal) {
                runtime
                    .pause_goal("background work paused this Goal")
                    .map_err(session_io_error)?;
                return Ok(OwnerAction::Ignore);
            }
            let revision = runtime.projection().revision();
            let command = match input {
                RetryInput::Interrupt => RuntimeCommand::Interrupt {
                    command_id: CommandId::new("retry-wait-interrupt").unwrap(),
                    expected_revision: revision,
                },
                RetryInput::Guidance => RuntimeCommand::SteerTurn {
                    command_id: CommandId::new("retry-wait-guidance").unwrap(),
                    expected_revision: revision,
                    turn_id: runtime.projection().current_turn().unwrap().id().clone(),
                    input: "include the newly supplied guidance".to_owned(),
                },
                RetryInput::PauseGoal => unreachable!(),
            };
            Ok(OwnerAction::Command {
                command,
                cursor: runtime.cursor(),
                metadata: (),
            })
        }

        fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            let scheduled = runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.attempts().last())
                .is_some_and(|attempt| {
                    attempt.retry_at_unix_ms().is_some() || attempt.continuation_offer().is_some()
                });
            if scheduled && let Some(event) = self.event.take() {
                let event = match event {
                    RetryWaitEvent::Input(input) => OwnerEvent::Input(input),
                    RetryWaitEvent::Eof => OwnerEvent::Eof,
                };
                self.sender
                    .try_send(event)
                    .map_err(|error| io::Error::other(error.to_string()))?;
            }
            Ok(OwnerControl::Continue)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    struct RetryTestProvider {
        calls: usize,
        physical_requests: usize,
        retry_at_unix_ms: u64,
        late_not_sent: bool,
        saw_guidance: bool,
        reported_usage: bool,
    }

    impl ProviderPort for RetryTestProvider {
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
            self.calls += 1;
            if self.calls == 2 && self.late_not_sent {
                return Err(RuntimePortError::with_kind(
                    RuntimePortErrorKind::ProviderDispatchNotStarted,
                    "the Provider lease expired at the final send gate",
                ));
            }
            self.physical_requests += 1;
            if self.calls == 1 {
                let error = codepursuit_core::SafeProviderError::new(
                    codepursuit_core::ProviderFailureClass::Overload,
                    "http_503",
                    "HTTP 503",
                )
                .unwrap()
                .with_retry_advice(ProviderRetryAdvice::new(Some(self.retry_at_unix_ms)));
                let mut events = Vec::new();
                if self.reported_usage {
                    events.push(ProviderEvent::UsageObserved {
                        attempt_id: attempt_id.clone(),
                        usage: ProviderUsage::new(
                            UsageSource::ProviderReported,
                            UsageFinality::Final,
                            Some(1),
                            Some(1),
                            None,
                            None,
                            Some(2),
                        )
                        .unwrap(),
                    });
                }
                events.extend([
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id,
                        terminal: ProviderTerminal::failed(error),
                    },
                ]);
                return Ok(events);
            }
            self.saw_guidance = context.fragments().iter().any(|fragment| {
                matches!(fragment.content(), ContextFragmentContent::Text(text)
                    if text.contains("include the newly supplied guidance"))
            });
            Ok(completed_events(attempt_id, "retried answer".to_owned()))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for RetryTestProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn check_successor_request_ready(
            &mut self,
            _not_before: Instant,
        ) -> Result<Option<String>, RuntimePortError> {
            Ok(None)
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct NativeContinuationTestProvider {
        requests: usize,
        native_requests: usize,
        saw_guidance: bool,
    }

    impl ProviderPort for NativeContinuationTestProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            if self.requests == 1 {
                assert!(matches!(request, ProviderRequest::Start { .. }));
                return Ok(vec![
                    ProviderEvent::ContinuationOffered {
                        attempt_id: attempt_id.clone(),
                        offer: codepursuit_core::ProviderContinuationOffer {
                            original_input: Some(
                                codepursuit_core::ProviderContinuationInput::new(
                                    "original native input".to_owned(),
                                )
                                .unwrap(),
                            ),
                            checkpoint: codepursuit_core::ProviderContinuationCheckpoint::new(
                                "first native checkpoint".to_owned(),
                            )
                            .unwrap(),
                        },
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
                        .unwrap(),
                    },
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id,
                        terminal: ProviderTerminal::incomplete("native continuation available")
                            .unwrap(),
                    },
                ]);
            }
            assert_eq!(self.requests, 2);
            match request {
                ProviderRequest::NativeContinuation {
                    original_input,
                    checkpoints,
                    ..
                } => {
                    assert_eq!(original_input.as_str(), "original native input");
                    assert_eq!(checkpoints.len(), 1);
                    assert_eq!(checkpoints[0].as_str(), "first native checkpoint");
                    self.native_requests += 1;
                }
                ProviderRequest::Start { context, .. }
                | ProviderRequest::Continue { context, .. } => {
                    self.saw_guidance = context.fragments().iter().any(|fragment| {
                        matches!(fragment.content(), ContextFragmentContent::Text(text)
                            if text.contains("include the newly supplied guidance"))
                    });
                    assert!(self.saw_guidance);
                }
            }
            Ok(completed_events(
                attempt_id,
                "completed after the boundary".to_owned(),
            ))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for NativeContinuationTestProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn check_successor_request_ready(
            &mut self,
            _not_before: Instant,
        ) -> Result<Option<String>, RuntimePortError> {
            Ok(None)
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[test]
    fn owner_native_continuation_handles_boundary_input_and_goal_limits() {
        use codepursuit_core::ModelAttemptOutcome;
        for (label, event, budget, count, terminal, native, guidance) in [
            (
                "interrupt",
                Some(RetryWaitEvent::Input(RetryInput::Interrupt)),
                None,
                1,
                TurnTerminalState::Interrupted,
                0,
                false,
            ),
            (
                "guidance",
                Some(RetryWaitEvent::Input(RetryInput::Guidance)),
                None,
                2,
                TurnTerminalState::Committed,
                0,
                true,
            ),
            (
                "eof",
                Some(RetryWaitEvent::Eof),
                None,
                2,
                TurnTerminalState::Committed,
                1,
                false,
            ),
            (
                "goal-pause",
                Some(RetryWaitEvent::Input(RetryInput::PauseGoal)),
                Some(100),
                1,
                TurnTerminalState::Failed,
                0,
                false,
            ),
            (
                "goal-budget",
                None,
                Some(5),
                1,
                TurnTerminalState::Failed,
                0,
                false,
            ),
        ] {
            let directory = tempfile::TempDir::new().unwrap();
            let mut runtime = compaction_runtime_in(directory.path(), BuiltinToolPolicy::ReadOnly);
            let step = if let Some(budget) = budget {
                runtime
                    .set_goal("finish the native response", Some(budget))
                    .unwrap();
                runtime
                    .start_goal_turn_step(
                        CommandId::new("native-goal-start").unwrap(),
                        TurnId::new("native-goal-turn").unwrap(),
                    )
                    .unwrap()
            } else {
                runtime
                    .start_turn_step(
                        CommandId::new("native-user-start").unwrap(),
                        TurnId::new("native-user-turn").unwrap(),
                        "complete the response".to_owned(),
                        Vec::new(),
                    )
                    .unwrap()
            };
            let (sender, receiver) = mpsc::sync_channel(1);
            let mut adapter = RetryTestAdapter {
                sender: sender.clone(),
                event,
                eof_seen: false,
                problems: Vec::new(),
            };
            let mut provider = NativeContinuationTestProvider::default();
            let disconnected = drive_dispatches(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
                step,
                Ok(OwnerControl::Continue),
            )
            .unwrap();
            assert_eq!(provider.requests, count, "{label}");
            assert_eq!(provider.native_requests, native, "{label}");
            assert_eq!(provider.saw_guidance, guidance, "{label}");
            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.attempts().len(), count, "{label}");
            assert_eq!(turn.terminal(), Some(terminal), "{label}");
            let first = &turn.attempts()[0];
            assert_eq!(
                first.outcome(),
                Some(ModelAttemptOutcome::Incomplete),
                "{label}"
            );
            assert!(first.continuation_offer().is_some(), "{label}");
            assert!(first.transport_ended(), "{label}");
            assert_eq!(first.usage().len(), 1, "{label}");
            assert_eq!(first.usage()[0].total_tokens(), Some(6), "{label}");
            if label == "eof" {
                assert!(adapter.eof_seen && disconnected);
            }
            if budget.is_some() {
                let goal = runtime.goal().unwrap().unwrap();
                let expected = if label == "goal-pause" {
                    codepursuit_storage::GoalStatus::Paused
                } else {
                    codepursuit_storage::GoalStatus::BudgetLimited
                };
                assert_eq!(goal.status, expected, "{label}");
                assert_eq!(goal.known_tokens, 6, "{label}");
                assert_eq!(goal.unknown_requests, 0, "{label}");
                assert_eq!(
                    runtime
                        .goal_store_handle()
                        .pending_count_for(runtime.projection().session_id())
                        .unwrap(),
                    0,
                    "{label}"
                );
            }
        }
    }

    fn run_retry_owner_case(
        label: &str,
        event: Option<RetryWaitEvent>,
        goal_budget: Option<(u64, bool)>,
        late_not_sent: bool,
    ) -> (
        PathBuf,
        SessionRuntime,
        RetryTestProvider,
        RetryTestAdapter,
        bool,
    ) {
        let (directory, mut runtime) = compaction_runtime(label);
        let step = if let Some((budget, _)) = goal_budget {
            runtime.set_goal("finish the Goal", Some(budget)).unwrap();
            runtime
                .start_goal_turn_step(
                    CommandId::new("retry-goal-start").unwrap(),
                    TurnId::new("retry-goal-turn").unwrap(),
                )
                .unwrap()
        } else {
            runtime
                .start_turn_step(
                    CommandId::new("retry-start").unwrap(),
                    TurnId::new("retry-turn").unwrap(),
                    "perform the requested task".to_owned(),
                    Vec::new(),
                )
                .unwrap()
        };
        let retry_delay_ms = if matches!(&event, Some(RetryWaitEvent::Input(RetryInput::PauseGoal)))
        {
            5_000
        } else {
            150
        };
        let retry_at_unix_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + retry_delay_ms;
        let mut provider = RetryTestProvider {
            calls: 0,
            physical_requests: 0,
            retry_at_unix_ms,
            late_not_sent,
            saw_guidance: false,
            reported_usage: goal_budget.is_some_and(|(_, reported)| reported),
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut adapter = RetryTestAdapter {
            sender: sender.clone(),
            event,
            eof_seen: false,
            problems: Vec::new(),
        };
        let disconnected = drive_dispatches(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
            step,
            Ok(OwnerControl::Continue),
        )
        .unwrap();
        (directory, runtime, provider, adapter, disconnected)
    }

    fn assert_original_retry_failure(runtime: &SessionRuntime, scheduled: bool) {
        let attempt = &runtime.projection().current_turn().unwrap().attempts()[0];
        assert_eq!(
            attempt.outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::Failed)
        );
        assert!(attempt.transport_ended());
        assert!(attempt.usage().is_empty());
        assert_eq!(attempt.retry_at_unix_ms().is_some(), scheduled);
        assert!(
            matches!(attempt.terminal_detail().and_then(ProviderTerminal::cause),
            Some(codepursuit_core::ProviderTerminalCause::Failure(error))
                if error.message() == "HTTP 503")
        );
    }

    #[test]
    fn retry_schedule_defaults_to_two_seconds_and_refuses_longer_than_thirty() {
        let now = Instant::now();
        let wall_now = UNIX_EPOCH + Duration::from_micros(1_000_000_500);
        let schedule =
            provider_retry_schedule(ProviderRetryAdvice::new(None), now, wall_now).unwrap();
        assert_eq!(schedule.retry_at_unix_ms, 1_002_001);
        assert!(schedule.not_before.duration_since(now) >= Duration::from_secs(2));
        assert_eq!(
            schedule.wait_deadline.duration_since(now),
            Duration::from_secs(30)
        );
        let error =
            provider_retry_schedule(ProviderRetryAdvice::new(Some(1_030_001)), now, wall_now)
                .err()
                .unwrap();
        assert_eq!(
            error,
            "the Provider's retry time 1970-01-01 00:17:10.001 UTC exceeds the 30-second wait limit"
        );
    }

    #[test]
    fn owner_retry_interrupt_preserves_the_failed_attempt() {
        let (directory, runtime, provider, _, _) = run_retry_owner_case(
            "retry-interrupt",
            Some(RetryWaitEvent::Input(RetryInput::Interrupt)),
            None,
            false,
        );
        assert_eq!(provider.physical_requests, 1);
        assert_original_retry_failure(&runtime, true);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Interrupted));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_retry_eof_continues_the_accepted_turn() {
        let (directory, runtime, provider, adapter, disconnected) =
            run_retry_owner_case("retry-eof", Some(RetryWaitEvent::Eof), None, false);
        assert!(adapter.eof_seen && disconnected);
        assert_eq!(provider.physical_requests, 2);
        assert_original_retry_failure(&runtime, true);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.attempts().len(), 2);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_retry_compiles_guidance_into_the_new_attempt() {
        let (directory, runtime, provider, _, _) = run_retry_owner_case(
            "retry-guidance",
            Some(RetryWaitEvent::Input(RetryInput::Guidance)),
            None,
            false,
        );
        assert_eq!(provider.physical_requests, 2);
        assert!(provider.saw_guidance);
        assert_original_retry_failure(&runtime, true);
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_retry_goal_unknown_usage_stops_before_scheduling() {
        let (directory, runtime, provider, adapter, _) =
            run_retry_owner_case("retry-goal-unknown", None, Some((100, false)), false);
        assert_eq!(provider.physical_requests, 1);
        assert_original_retry_failure(&runtime, false);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(
            runtime.goal().unwrap().unwrap().status,
            codepursuit_storage::GoalStatus::UsageLimited
        );
        assert!(
            adapter
                .problems
                .iter()
                .any(|message| message.contains("unknown")
                    && message.contains("Unsettled Provider requests: 0"))
        );
        let store = runtime.goal_store_handle();
        assert_eq!(
            store
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_retry_goal_pause_stops_waiting_before_the_scheduled_time() {
        let (directory, runtime, provider, adapter, _) = run_retry_owner_case(
            "retry-goal-pause",
            Some(RetryWaitEvent::Input(RetryInput::PauseGoal)),
            Some((100, true)),
            false,
        );
        assert_eq!(provider.physical_requests, 1);
        assert!(SystemTime::now() < UNIX_EPOCH + Duration::from_millis(provider.retry_at_unix_ms));
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(
            turn.attempts()[0].outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::Failed)
        );
        assert_eq!(turn.attempts()[0].usage().len(), 1);
        assert!(turn.attempts()[0].retry_at_unix_ms().is_some());
        assert_eq!(
            runtime.goal().unwrap().unwrap().status,
            codepursuit_storage::GoalStatus::Paused
        );
        assert!(
            adapter
                .problems
                .iter()
                .any(|message| message.contains("paused"))
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_retry_goal_gate_write_error_exits_without_another_attempt() {
        let (directory, mut runtime) = compaction_runtime("retry-goal-gate-write-error");
        runtime.set_goal("finish the Goal", Some(100)).unwrap();
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_retry_usage_limit BEFORE UPDATE OF status ON session_goals
             WHEN NEW.status = 'usage_limited'
             BEGIN SELECT RAISE(ABORT, 'forced retry Goal gate write failure'); END;",
            )
            .unwrap();
        let step = runtime
            .start_goal_turn_step(
                CommandId::new("retry-gate-error-start").unwrap(),
                TurnId::new("retry-gate-error-turn").unwrap(),
            )
            .unwrap();
        let retry_at_unix_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 150;
        let mut provider = RetryTestProvider {
            calls: 0,
            physical_requests: 0,
            retry_at_unix_ms,
            late_not_sent: false,
            saw_guidance: false,
            reported_usage: false,
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut adapter = RetryTestAdapter {
            sender: sender.clone(),
            event: None,
            eof_seen: false,
            problems: Vec::new(),
        };
        let error = drive_dispatches(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
            step,
            Ok(OwnerControl::Continue),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("forced retry Goal gate write failure"),
            "{error}"
        );
        assert_eq!(provider.physical_requests, 1);
        assert_original_retry_failure(&runtime, false);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.attempts().len(), 1);
        assert_eq!(turn.terminal(), None);
        assert!(adapter.problems.is_empty());
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Active);
        assert_eq!(goal.unknown_requests, 1);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        drop(connection);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_retry_late_not_sent_keeps_the_single_scheduled_allowance() {
        let (directory, runtime, provider, _, _) =
            run_retry_owner_case("retry-late-not-sent", None, None, true);
        assert_eq!(provider.calls, 2);
        assert_eq!(provider.physical_requests, 1);
        assert_original_retry_failure(&runtime, true);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.attempts().len(), 2);
        assert!(turn.attempts()[1].dispatch_not_started().is_some());
        assert!(turn.attempts()[1].retry_at_unix_ms().is_none());
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn closing_saves_pending_material_before_snapshot_fallback() {
        let (directory, mut runtime) = compaction_runtime("pending-material-close-fallback");
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_material_close BEFORE INSERT ON session_input_materials BEGIN SELECT RAISE(ABORT, 'material save failed'); END;").unwrap();
        let crate::session::MaterialSaveOutcome::Pending { material_id, .. } = runtime
            .create_input_material("large\r\n\tmaterial")
            .unwrap()
        else {
            panic!("the failed create must retain the candidate");
        };
        let mut adapter = QueueAdapter {
            inputs: VecDeque::new(),
        };
        assert!(adapter.input_snapshot().is_none());
        assert!(save_owner_input_snapshot(&mut runtime, &mut adapter).is_err());
        assert_eq!(
            runtime.pending_input_material().unwrap().text,
            "large\r\n\tmaterial"
        );
        connection
            .execute_batch("DROP TRIGGER fail_material_close;")
            .unwrap();
        drop(connection);
        save_owner_input_snapshot(&mut runtime, &mut adapter).unwrap();
        assert!(runtime.pending_input_material().is_none());
        assert_eq!(
            runtime.input_material_text(&material_id).unwrap(),
            "large\r\n\tmaterial"
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum MaterialClosePath {
        Completed,
        Eof,
        Switch,
    }

    struct NoDraftMaterialAdapter {
        path: MaterialClosePath,
        snapshot_saved: bool,
        problems: Vec<String>,
    }

    impl OwnerAdapter for NoDraftMaterialAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(if matches!(self.path, MaterialClosePath::Completed) {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            })
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn input_draft_save_enabled(&self) -> bool {
            false
        }

        fn can_retry_input_draft_save(&self) -> bool {
            true
        }

        fn resume_after_input_draft_save_failure(
            &mut self,
            _runtime: &SessionRuntime,
        ) -> io::Result<OwnerControl> {
            panic!("a completed one-turn run must report a pending material failure")
        }

        fn input_snapshot(&self) -> Option<InteractiveInputSnapshot> {
            Some(InteractiveInputSnapshot {
                composer: codepursuit_storage::SessionInputDraft {
                    version: 999,
                    input: "must not replace the previous draft".to_owned(),
                    attachments: Vec::new(),
                },
                recovery_edit: None,
                unsubmitted: None,
            })
        }

        fn input_snapshot_saved(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            self.snapshot_saved = true;
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            assert!(matches!(self.path, MaterialClosePath::Switch));
            Ok(OwnerAction::SwitchSession {
                destination: SessionDestination::New,
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            _runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn session_changed(
            &mut self,
            _runtime: &SessionRuntime,
            _fork_source: Option<&SessionForkSource>,
        ) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Exit)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    #[test]
    fn pending_material_saves_or_reports_failure_when_draft_saving_is_disabled() {
        for path in [
            MaterialClosePath::Completed,
            MaterialClosePath::Eof,
            MaterialClosePath::Switch,
        ] {
            for save_succeeds in [false, true] {
                let (directory, mut runtime) = compaction_runtime("material-without-draft-save");
                let original_session = runtime.projection().session_id().clone();
                runtime
                    .save_input_draft("previous draft".to_owned(), Vec::new())
                    .unwrap();
                let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
                connection.execute_batch("CREATE TRIGGER fail_material_no_draft BEFORE INSERT ON session_input_materials BEGIN SELECT RAISE(ABORT, 'forced material save failure'); END;").unwrap();
                let text = "原文\r\n\tretained";
                let crate::session::MaterialSaveOutcome::Pending { material_id, .. } =
                    runtime.create_input_material(text).unwrap()
                else {
                    panic!("the failed creation must retain the candidate");
                };
                if save_succeeds {
                    connection
                        .execute_batch("DROP TRIGGER fail_material_no_draft;")
                        .unwrap();
                }
                let (sender, receiver) = std::sync::mpsc::sync_channel(4);
                match path {
                    MaterialClosePath::Completed => {}
                    MaterialClosePath::Eof => sender.send(OwnerEvent::Eof).unwrap(),
                    MaterialClosePath::Switch => {
                        sender.send(OwnerEvent::Input(())).unwrap();
                        if !save_succeeds {
                            sender.send(OwnerEvent::Eof).unwrap();
                        }
                    }
                }
                let mut adapter = NoDraftMaterialAdapter {
                    path,
                    snapshot_saved: false,
                    problems: Vec::new(),
                };
                let result = serve_owner(
                    &mut runtime,
                    &mut OwnerCleanupProvider,
                    &mut adapter,
                    &sender,
                    &receiver,
                );
                assert_eq!(result.is_ok(), save_succeeds, "path {path:?}: {result:?}");
                assert!(!adapter.snapshot_saved);
                if save_succeeds {
                    assert!(runtime.pending_input_material().is_none());
                } else {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("forced material save failure")
                    );
                    let candidate = runtime
                        .pending_input_material()
                        .expect("failed save retains candidate");
                    assert_eq!(candidate.material_id, material_id);
                    assert_eq!(candidate.text, text);
                    assert!(!adapter.problems.is_empty());
                    connection
                        .execute_batch("DROP TRIGGER fail_material_no_draft;")
                        .unwrap();
                }
                let original = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
                    directory.join("runtime.db"),
                    original_session,
                )
                .unwrap();
                assert_eq!(
                    original.input_draft().unwrap().unwrap().input,
                    "previous draft"
                );
                assert_eq!(
                    original.input_material(&material_id).unwrap().is_some(),
                    save_succeeds
                );
                drop(original);
                drop(connection);
                drop(runtime);
                std::fs::remove_dir_all(directory).unwrap();
            }
        }
    }

    #[test]
    fn full_queue_rejected_guidance_and_new_composer_survive_reopen_separately() {
        use crate::input::InteractiveInputSnapshot;
        use crate::session::EnqueueInputOutcome;

        let (directory, mut runtime) = compaction_runtime("input-recovery-full-queue");
        for index in 0..64 {
            runtime
                .enqueue_follow_up(format!("queued-{index}"), Vec::new(), false)
                .unwrap();
        }
        for version in 1..=2 {
            let outcome = runtime
                .enqueue_interactive_follow_up(
                    "OLD_UNSAVED_GUIDANCE_MARKER".to_owned(),
                    Vec::new(),
                    true,
                    Some(InputConsumption::Composer { version }),
                )
                .unwrap();
            assert!(
                matches!(outcome, EnqueueInputOutcome::Recovered(ref item, _) if item.state == codepursuit_storage::RecoveredInputState::Rejected)
            );
        }
        assert_ne!(
            runtime.recovered_inputs()[0].recovery_id,
            runtime.recovered_inputs()[1].recovery_id
        );
        let snapshot = InteractiveInputSnapshot {
            unsubmitted: None,
            composer: codepursuit_storage::SessionInputDraft {
                version: 3,
                input: "NEW_COMPOSER_MARKER".to_owned(),
                attachments: Vec::new(),
            },
            recovery_edit: None,
        };
        runtime.save_interactive_input_snapshot(&snapshot).unwrap();
        let descriptor = runtime.current_descriptor().clone();
        let session_id = runtime.projection().session_id().clone();
        drop(runtime);
        let reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id,
            WorkspaceId::new("owner-compaction-workspace").unwrap(),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(reopened.follow_up_queue().unwrap().len(), 64);
        assert_eq!(
            reopened.input_draft().unwrap().unwrap().input,
            "NEW_COMPOSER_MARKER"
        );
        assert_eq!(reopened.recovered_inputs().len(), 2);
        assert!(
            reopened
                .recovered_inputs()
                .iter()
                .all(|item| item.input == "OLD_UNSAVED_GUIDANCE_MARKER")
        );
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn closing_snapshot_saves_recovery_edit_and_composer_atomically() {
        use crate::input::{InteractiveInputSnapshot, RecoveryEditSnapshot};
        use crate::session::EnqueueInputOutcome;

        let (directory, mut runtime) = compaction_runtime("input-recovery-snapshot");
        for index in 0..64 {
            runtime
                .enqueue_follow_up(format!("queued-{index}"), Vec::new(), false)
                .unwrap();
        }
        let EnqueueInputOutcome::Recovered(item, _) = runtime
            .enqueue_interactive_follow_up(
                "old recovered".to_owned(),
                Vec::new(),
                true,
                Some(InputConsumption::Composer { version: 1 }),
            )
            .unwrap()
        else {
            panic!("the full queue must preserve the input")
        };
        let initial = InteractiveInputSnapshot {
            unsubmitted: None,
            composer: codepursuit_storage::SessionInputDraft {
                version: 2,
                input: "old composer".to_owned(),
                attachments: Vec::new(),
            },
            recovery_edit: None,
        };
        runtime.save_interactive_input_snapshot(&initial).unwrap();
        let edited = InteractiveInputSnapshot {
            unsubmitted: None,
            composer: codepursuit_storage::SessionInputDraft {
                version: 3,
                input: "new composer".to_owned(),
                attachments: Vec::new(),
            },
            recovery_edit: Some(RecoveryEditSnapshot {
                recovery_id: item.recovery_id.clone(),
                base_version: item.version,
                edit_version: 1,
                input: "edited recovered".to_owned(),
                attachments: Vec::new(),
            }),
        };
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_recovery_snapshot BEFORE UPDATE ON recovered_inputs BEGIN SELECT RAISE(ABORT, 'forced recovery snapshot failure'); END;").unwrap();
        assert!(runtime.save_interactive_input_snapshot(&edited).is_err());
        assert_eq!(
            runtime.input_draft().unwrap().unwrap().input,
            "old composer"
        );
        assert_eq!(
            runtime
                .resolve_recovered_input(&item.recovery_id)
                .unwrap()
                .input,
            "old recovered"
        );
        connection
            .execute_batch("DROP TRIGGER fail_recovery_snapshot;")
            .unwrap();
        runtime.save_interactive_input_snapshot(&edited).unwrap();
        assert_eq!(
            runtime.input_draft().unwrap().unwrap().input,
            "new composer"
        );
        let recovered = runtime.resolve_recovered_input(&item.recovery_id).unwrap();
        assert_eq!(recovered.input, "edited recovered");
        assert_eq!(recovered.version, item.version + 1);
        let saved_version = recovered.version;
        connection.execute_batch("CREATE TRIGGER fail_recovery_delete BEFORE DELETE ON recovered_inputs BEGIN SELECT RAISE(ABORT, 'forced recovery delete failure'); END;").unwrap();
        assert!(
            runtime
                .delete_recovered_input(&item.recovery_id, saved_version)
                .is_err()
        );
        let retained = runtime.resolve_recovered_input(&item.recovery_id).unwrap();
        assert_eq!(
            (retained.version, retained.input.as_str()),
            (saved_version, "edited recovered")
        );
        drop(connection);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicitly_sending_recovery_consumes_its_version_and_keeps_new_composer() {
        use crate::input::InteractiveInputSnapshot;
        use crate::session::{EnqueueInputOutcome, InteractiveInputOutcome};

        let (directory, mut runtime) = compaction_runtime("input-recovery-send");
        for index in 0..64 {
            runtime
                .enqueue_follow_up(format!("queued-{index}"), Vec::new(), false)
                .unwrap();
        }
        let EnqueueInputOutcome::Recovered(item, _) = runtime
            .enqueue_interactive_follow_up(
                "send this recovered input".to_owned(),
                Vec::new(),
                true,
                Some(InputConsumption::Composer { version: 1 }),
            )
            .unwrap()
        else {
            panic!("the full queue must preserve the input")
        };
        runtime
            .save_interactive_input_snapshot(&InteractiveInputSnapshot {
                unsubmitted: None,
                composer: codepursuit_storage::SessionInputDraft {
                    version: 2,
                    input: "newer composer".to_owned(),
                    attachments: Vec::new(),
                },
                recovery_edit: None,
            })
            .unwrap();
        let source = Some(InputConsumption::Recovery {
            recovery_id: item.recovery_id.clone(),
            version: item.version,
        });
        let command_id = runtime.new_interactive_command_id();
        let turn_id = TurnId::new(format!("{}:turn", command_id.as_str())).unwrap();
        let command = RuntimeCommand::StartTurn {
            command_id: command_id.clone(),
            expected_revision: runtime.projection().revision(),
            turn_id,
            input: item.input.clone(),
            attachments: item.attachments.clone(),
        };
        let crate::session::InputAdmissionOutcome::Reserved(receipt) =
            runtime.reserve_interactive_input(&command, source).unwrap()
        else {
            panic!("recovery input must be reserved")
        };
        let mut provider = ImmediateProvider;
        begin_command(
            &mut runtime,
            &mut provider,
            OwnerCommand::Interactive {
                command,
                source: Some(receipt.consumption),
            },
        )
        .unwrap();
        assert!(matches!(
            runtime.settle_interactive_input(&command_id, None).unwrap(),
            InteractiveInputOutcome::Accepted { .. }
        ));
        assert!(runtime.recovered_inputs().is_empty());
        assert_eq!(
            runtime.input_draft().unwrap().unwrap().input,
            "newer composer"
        );
        assert_eq!(runtime.follow_up_queue().unwrap().len(), 64);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn independent_start_enqueue_and_guidance_leave_saved_composer_untouched() {
        use crate::input::InteractiveInputSnapshot;
        use crate::session::{EnqueueInputOutcome, InteractiveInputOutcome};

        let (directory, mut runtime) = compaction_runtime("independent-input-source");
        runtime
            .save_interactive_input_snapshot(&InteractiveInputSnapshot {
                unsubmitted: None,
                composer: codepursuit_storage::SessionInputDraft {
                    version: 5,
                    input: "previous composer".to_owned(),
                    attachments: Vec::new(),
                },
                recovery_edit: None,
            })
            .unwrap();
        let start_id = runtime.new_interactive_command_id();
        let turn_id = TurnId::new(format!("{}:turn", start_id.as_str())).unwrap();
        let command = RuntimeCommand::StartTurn {
            command_id: start_id.clone(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: "independent prompt".to_owned(),
            attachments: Vec::new(),
        };
        let crate::session::InputAdmissionOutcome::Reserved(receipt) =
            runtime.reserve_interactive_input(&command, None).unwrap()
        else {
            panic!("input must be reserved")
        };
        let mut provider = ImmediateProvider;
        let Some(RuntimeStep::ProviderDispatch { attempt_id, .. }) = begin_command(
            &mut runtime,
            &mut provider,
            OwnerCommand::Interactive {
                command,
                source: Some(receipt.consumption),
            },
        )
        .unwrap() else {
            panic!("the independent prompt starts a model attempt")
        };
        assert!(matches!(
            runtime.settle_interactive_input(&start_id, None).unwrap(),
            InteractiveInputOutcome::Accepted { .. }
        ));
        assert!(matches!(
            runtime
                .enqueue_interactive_follow_up(
                    "independent queued guidance".to_owned(),
                    Vec::new(),
                    true,
                    None,
                )
                .unwrap(),
            EnqueueInputOutcome::Queued(_, _)
        ));
        let steer_id = runtime.new_interactive_command_id();
        let steer = RuntimeCommand::SteerTurn {
            command_id: steer_id.clone(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: "independent active guidance".to_owned(),
        };
        let crate::session::InputAdmissionOutcome::Reserved(receipt) =
            runtime.reserve_interactive_input(&steer, None).unwrap()
        else {
            panic!("guidance must be reserved")
        };
        runtime
            .steer_turn_step_with_consumption(
                steer_id.clone(),
                turn_id,
                "independent active guidance".to_owned(),
                Some(receipt.consumption),
            )
            .unwrap();
        assert!(matches!(
            runtime.settle_interactive_input(&steer_id, None).unwrap(),
            InteractiveInputOutcome::PendingGuidance(_)
        ));
        runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(completed_events(attempt_id, "first response".to_owned())),
            )
            .unwrap();
        assert!(matches!(
            runtime.settle_interactive_input(&steer_id, None).unwrap(),
            InteractiveInputOutcome::Accepted { .. }
        ));
        let draft = runtime.input_draft().unwrap().unwrap();
        assert_eq!(
            (draft.version, draft.input.as_str()),
            (5, "previous composer")
        );
        assert_eq!(runtime.follow_up_queue().unwrap().len(), 1);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn local_shell_start_consumes_only_its_submitted_composer_generation() {
        use crate::input::InteractiveInputSnapshot;

        for (label, saved_version, source, expected_input, expected_version) in [
            ("older", 5, Some(6), None, 6),
            ("newer", 7, Some(6), Some("saved composer"), 7),
            ("unbound", 5, None, Some("saved composer"), 5),
        ] {
            let (directory, mut runtime) = compaction_runtime(label);
            runtime
                .save_interactive_input_snapshot(&InteractiveInputSnapshot {
                    unsubmitted: None,
                    composer: codepursuit_storage::SessionInputDraft {
                        version: saved_version,
                        input: "saved composer".to_owned(),
                        attachments: Vec::new(),
                    },
                    recovery_edit: None,
                })
                .unwrap();
            let source = source.map(|version| InputConsumption::Composer { version });
            assert_eq!(
                runtime
                    .start_local_shell_with_consumption(
                        CommandId::new(format!("shell-{label}")).unwrap(),
                        LocalShellStartedPayload {
                            turn_id: TurnId::new(format!("shell-turn-{label}")).unwrap(),
                            command: "true".to_owned(),
                            scope: LocalShellScope::Host,
                        },
                        source.as_ref(),
                    )
                    .unwrap(),
                JournalCommit::Committed
            );
            assert_eq!(
                runtime
                    .input_draft()
                    .unwrap()
                    .as_ref()
                    .map(|draft| draft.input.as_str()),
                expected_input
            );
            assert_eq!(runtime.input_draft_version().unwrap(), expected_version);
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn pending_guidance_is_durable_before_close_and_reopens_as_unapplied() {
        use crate::input::InteractiveInputSnapshot;
        use crate::session::InteractiveInputOutcome;

        let (directory, mut runtime) = compaction_runtime("pending-guidance-snapshot");
        let turn_id = TurnId::new("guidance-active-turn").unwrap();
        runtime
            .start_turn_step(
                CommandId::new("guidance-start").unwrap(),
                turn_id.clone(),
                "start work".to_owned(),
                Vec::new(),
            )
            .unwrap();
        let command_id = runtime.new_interactive_command_id();
        let command = RuntimeCommand::SteerTurn {
            command_id: command_id.clone(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: "pending guidance".to_owned(),
        };
        let source = InputConsumption::Composer { version: 1 };
        let crate::session::InputAdmissionOutcome::Reserved(receipt) = runtime
            .reserve_interactive_input(&command, Some(source))
            .unwrap()
        else {
            panic!("guidance must be reserved")
        };
        runtime
            .steer_turn_step_with_consumption(
                command_id.clone(),
                turn_id,
                "pending guidance".to_owned(),
                Some(receipt.consumption),
            )
            .unwrap();
        assert!(matches!(
            runtime.settle_interactive_input(&command_id, None).unwrap(),
            InteractiveInputOutcome::PendingGuidance(_)
        ));
        let snapshot = InteractiveInputSnapshot {
            unsubmitted: None,
            composer: codepursuit_storage::SessionInputDraft {
                version: 2,
                input: "new composer".to_owned(),
                attachments: Vec::new(),
            },
            recovery_edit: None,
        };
        runtime.save_interactive_input_snapshot(&snapshot).unwrap();
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        let count: i64 = connection
            .query_row("SELECT count(*) FROM recovered_inputs", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            count, 1,
            "saving another edit must preserve the pending guidance row"
        );
        runtime.save_closing_input_snapshot(&snapshot).unwrap();
        assert!(!runtime.has_pending_turn_guidance());
        assert!(
            runtime
                .prepare_session(SessionId::new("missing-switch-target").unwrap())
                .is_err()
        );
        assert!(!runtime.has_pending_turn_guidance());
        let descriptor = runtime.current_descriptor().clone();
        let session_id = runtime.projection().session_id().clone();
        drop(connection);
        drop(runtime);
        let reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id,
            WorkspaceId::new("owner-compaction-workspace").unwrap(),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(
            reopened.input_draft().unwrap().unwrap().input,
            "new composer"
        );
        assert!(
            matches!(reopened.recovered_inputs(), [item] if item.input == "pending guidance" && item.state == codepursuit_storage::RecoveredInputState::Rejected)
        );
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn run_queued_inputs<P: CancellableProviderPort>(
        runtime: &mut SessionRuntime,
        provider: &mut P,
        inputs: impl IntoIterator<Item = String>,
    ) {
        let mut adapter = QueueAdapter {
            inputs: inputs.into_iter().collect(),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        serve_owner(runtime, provider, &mut adapter, &sender, &receiver).unwrap();
    }

    struct GoalProbeProvider {
        requests: usize,
        saw_goal_input: bool,
        saw_user_input: bool,
        repeat_goal_report: bool,
        saw_report_rejection: bool,
        usage: Option<(u64, u64)>,
    }

    impl ProviderPort for GoalProbeProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let (attempt_id, context) = match &request {
                ProviderRequest::Start {
                    attempt_id,
                    context,
                }
                | ProviderRequest::Continue {
                    attempt_id,
                    context,
                } => (attempt_id.clone(), context),
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            self.requests += 1;
            self.saw_goal_input |= context.fragments().iter().any(|fragment| {
                fragment.kind() == ContextFragmentKind::LocalAction
                    && matches!(
                        fragment.content(),
                        ContextFragmentContent::Text(text)
                            if text == "finish the bounded Session Goal"
                    )
            });
            self.saw_user_input |= context.fragments().iter().any(|fragment| {
                fragment.kind() == ContextFragmentKind::UserInput
                    && matches!(
                        fragment.content(),
                        ContextFragmentContent::Text(text) if text == "user input has priority"
                    )
            });
            if self.repeat_goal_report {
                self.saw_report_rejection |= context.fragments().iter().any(|fragment| {
                    matches!(
                        fragment.content(),
                        ContextFragmentContent::ToolOutcome {
                            outcome: codepursuit_protocol::CanonicalToolOutcome::NotExecuted(outcome),
                            ..
                        } if matches!(
                            &outcome.reason,
                            codepursuit_protocol::ToolNotExecutedReason::ProposalRejected { message }
                                if message.contains("prior Goal is complete")
                        )
                    )
                });
            }
            let mut events = if self.repeat_goal_report {
                match self.requests {
                    1 => terminal_tool_events(
                        attempt_id.clone(),
                        "goal-report-first-call",
                        codepursuit_core::GOAL_REPORT_OPERATION,
                        json!({
                            "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
                            "status": "complete",
                            "reason": "the Goal work is complete"
                        }),
                    ),
                    2 => terminal_tool_events(
                        attempt_id.clone(),
                        "goal-report-repeat-call",
                        codepursuit_core::GOAL_REPORT_OPERATION,
                        json!({
                            "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
                            "status": "complete",
                            "reason": "repeat the prior report"
                        }),
                    ),
                    _ => completed_events(
                        attempt_id.clone(),
                        "The Session Goal is complete, and this response explains the result."
                            .to_owned(),
                    ),
                }
            } else {
                completed_events(attempt_id.clone(), "done".to_owned())
            };
            if let Some((input_tokens, output_tokens)) = self.usage {
                events.insert(
                    events.len() - 2,
                    ProviderEvent::UsageObserved {
                        attempt_id,
                        usage: ProviderUsage::new(
                            UsageSource::ProviderReported,
                            UsageFinality::Final,
                            Some(input_tokens),
                            Some(output_tokens),
                            None,
                            None,
                            Some(input_tokens + output_tokens),
                        )
                        .unwrap(),
                    },
                );
            }
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for GoalProbeProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct FailingBackgroundResearchProvider {
        parent_dispatch_started: Arc<Mutex<Receiver<()>>>,
    }

    impl ProviderPort for FailingBackgroundResearchProvider {
        fn send(
            &mut self,
            _request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            self.parent_dispatch_started
                .lock()
                .expect("parent dispatch signal lock poisoned")
                .recv_timeout(Duration::from_secs(5))
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
            Err(RuntimePortError::new(
                "scripted background research failure",
            ))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for FailingBackgroundResearchProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct BackgroundFailureDuringParentSendProvider {
        requests: usize,
        parent_dispatch_started: SyncSender<()>,
        resume_parent_send: Receiver<()>,
    }

    impl ProviderPort for BackgroundFailureDuringParentSendProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            let mut events = match self.requests {
                1 => terminal_tool_events(
                    attempt_id.clone(),
                    "goal-background-research-start",
                    RESEARCH_OPERATION,
                    serde_json::json!({
                        "task": "fail after the next parent request starts",
                        "background": true
                    }),
                ),
                2 => {
                    self.parent_dispatch_started
                        .send(())
                        .map_err(|error| RuntimePortError::new(error.to_string()))?;
                    self.resume_parent_send
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|error| RuntimePortError::new(error.to_string()))?;
                    terminal_tool_events(
                        attempt_id.clone(),
                        "goal-background-failure-follow-up",
                        crate::tools::WORKSPACE_READ_OPERATION,
                        serde_json::json!({
                            "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
                            "path": "goal-probe-file-that-does-not-exist"
                        }),
                    )
                }
                _ => completed_events(
                    attempt_id.clone(),
                    "This send must be stopped by the paused Goal gate.".to_owned(),
                ),
            };
            let transport_end = events
                .iter()
                .position(|event| matches!(event, ProviderEvent::TransportEnded { .. }))
                .expect("scripted Provider response ends its transport");
            events.insert(
                transport_end,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(2),
                        Some(2),
                        None,
                        None,
                        Some(4),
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for BackgroundFailureDuringParentSendProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct ReleaseParentAfterGoalPauseAdapter {
        resume_parent_send: SyncSender<()>,
        released_parent: bool,
        sender: SyncSender<OwnerEvent<()>>,
        problems: Vec<String>,
    }

    impl OwnerAdapter for ReleaseParentAfterGoalPauseAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(OwnerAction::Ignore)
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            if !self.released_parent
                && runtime
                    .goal()
                    .map_err(|error| io::Error::other(error.to_string()))?
                    .is_some_and(|goal| goal.status == codepursuit_storage::GoalStatus::Paused)
            {
                self.resume_parent_send
                    .send(())
                    .map_err(|error| io::Error::other(error.to_string()))?;
                self.released_parent = true;
            }
            Ok(OwnerControl::Continue)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            self.sender
                .send(OwnerEvent::Eof)
                .map_err(|error| io::Error::other(error.to_string()))
        }
    }

    struct TerminalEffectsProvider {
        requests: usize,
    }

    impl ProviderPort for TerminalEffectsProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            let mut events = match self.requests {
                1 => terminal_tool_events(
                    attempt_id.clone(),
                    "terminal-goal-report",
                    codepursuit_core::GOAL_REPORT_OPERATION,
                    serde_json::json!({
                        "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
                        "status": "complete",
                        "reason": "the required evidence is recorded"
                    }),
                ),
                2 => terminal_tool_events(
                    attempt_id.clone(),
                    "terminal-goal-research",
                    RESEARCH_OPERATION,
                    serde_json::json!({
                        "task": "inspect the completed Goal",
                        "background": true
                    }),
                ),
                3 => terminal_tool_events(
                    attempt_id.clone(),
                    "terminal-goal-process",
                    PROCESS_RUN_OPERATION,
                    serde_json::json!({
                        "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
                        "argv": ["/bin/true"],
                        "timeout_ms": 1000,
                        "background": true,
                        "filesystem_scope": "workspace",
                        "network_scope": "denied"
                    }),
                ),
                4 => terminal_tool_events(
                    attempt_id.clone(),
                    "terminal-goal-verification",
                    VERIFICATION_RUN_OPERATION,
                    serde_json::json!({"argv": ["/bin/true"], "background": true}),
                ),
                _ => completed_events(
                    attempt_id.clone(),
                    "The completed Goal is fully explained.".to_owned(),
                ),
            };
            let transport_end = events
                .iter()
                .position(|event| matches!(event, ProviderEvent::TransportEnded { .. }))
                .expect("scripted Provider response ends its transport");
            events.insert(
                transport_end,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(1),
                        Some(1),
                        None,
                        None,
                        Some(2),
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for TerminalEffectsProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    fn terminal_tool_events(
        attempt_id: ModelAttemptId,
        call_label: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> Vec<ProviderEvent> {
        let call_id = ToolCallId::new(call_label).expect("test ToolCall ID is non-empty");
        let mut events = completed_events(attempt_id.clone(), "Continue the task.".to_owned());
        let assistant_item_id = match &events[0] {
            ProviderEvent::AssistantItemStarted {
                assistant_item_id, ..
            } => assistant_item_id.clone(),
            _ => unreachable!("scripted response begins with an assistant item"),
        };
        events.splice(
            3..3,
            [
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id.clone(),
                    name: name.to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id,
                    tool_call_id: call_id.clone(),
                    arguments: arguments.to_string(),
                },
            ],
        );
        let accepted = events
            .iter_mut()
            .find_map(|event| match event {
                ProviderEvent::AssistantProposalAccepted {
                    assistant_item_ids,
                    tool_call_ids,
                    ..
                } => Some((assistant_item_ids, tool_call_ids)),
                _ => None,
            })
            .expect("scripted Tool response accepts its proposal");
        accepted.0.clear();
        accepted.0.push(assistant_item_id);
        accepted.1.push(call_id);
        events
    }

    fn history_test_dispatch(
        runtime: &mut SessionRuntime,
        command: &str,
        turn: &str,
        input: &str,
        call: &str,
        operation: &str,
        arguments: serde_json::Value,
    ) -> EffectDispatch {
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new(command).unwrap(),
                TurnId::new(turn).unwrap(),
                input.to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the history fixture must start a Provider request")
        };
        let events = terminal_tool_events(attempt_id.clone(), call, operation, arguments);
        let RuntimeStep::EffectDispatch(dispatch) = runtime
            .complete_provider_step(attempt_id, Ok(events))
            .unwrap()
        else {
            panic!("the planned read must reach a foreground effect")
        };
        *dispatch
    }

    #[test]
    fn history_planner_and_executor_use_only_the_captured_result() {
        for case in ["captured", "missing", "error", "unrelated"] {
            let (directory, mut runtime) =
                compaction_runtime_with_policy(case, BuiltinToolPolicy::ReadOnly);
            let cleanup = AutoContextRoot(directory);
            let operation = if case == "unrelated" {
                crate::WORKSPACE_LIST_OPERATION
            } else {
                crate::history::HISTORY_LIST_OPERATION
            };
            let dispatch = history_test_dispatch(
                &mut runtime,
                "history-executor-command",
                "history-executor-turn",
                "remember this input",
                "history-executor-call",
                operation,
                json!({}),
            );
            let workspace = runtime.workspace_handle();
            if case != "unrelated" {
                let goal_store = runtime.goal_store_handle();
                let planner = crate::product_tools::ProductToolPlanner::new(
                    workspace.as_ref(),
                    None,
                    None,
                    None,
                    None,
                    &goal_store,
                    runtime.projection().session_id().clone(),
                );
                assert!(crate::history::authorizes(
                    dispatch.request().intent(),
                    workspace.binding().workspace_id(),
                ));
                assert!(!codepursuit_core::ToolPlanner::is_independent_read(
                    &planner,
                    dispatch.request().intent(),
                ));
            }

            let deliberate_error = RuntimePortError::new("captured history failure");
            let captured = match case {
                "captured" => runtime.history_read_result(dispatch.request().intent()),
                "missing" => None,
                _ => Some(Err(deliberate_error.clone())),
            };
            let expected = captured.clone();
            let mut executor = ProductEffectExecutor::new(
                workspace.as_ref(),
                None,
                None,
                None,
                None,
                ProcessCancellation::default(),
                Arc::new(|_| {}),
                Default::default(),
                Default::default(),
                None,
                runtime.git_read_cache_handle(),
            )
            .with_history_result(captured);
            let result = executor.execute(dispatch);
            match case {
                "captured" => assert_eq!(result, expected.unwrap()),
                "missing" => assert!(
                    result.unwrap_err().detail().contains("not captured"),
                    "a missing history result must not fall through to a filesystem tool"
                ),
                "error" => assert_eq!(result.unwrap_err(), deliberate_error),
                "unrelated" => assert_eq!(result.unwrap().outcome(), EffectOutcome::Applied),
                _ => unreachable!(),
            }
            drop(executor);
            drop(workspace);
            drop(runtime);
            drop(cleanup);
        }
    }

    #[test]
    fn history_planner_rejects_an_out_of_range_list_limit() {
        let (directory, mut runtime) =
            compaction_runtime_with_policy("history-invalid-limit", BuiltinToolPolicy::ReadOnly);
        let cleanup = AutoContextRoot(directory);
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("history-invalid-command").unwrap(),
                TurnId::new("history-invalid-turn").unwrap(),
                "list past requests".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the Turn must start a Provider request")
        };
        let events = terminal_tool_events(
            attempt_id.clone(),
            "history-invalid-call",
            crate::history::HISTORY_LIST_OPERATION,
            json!({"limit": 21}),
        );
        let step = runtime
            .complete_provider_step(attempt_id, Ok(events))
            .unwrap();
        assert!(!matches!(
            step,
            RuntimeStep::EffectDispatch(_) | RuntimeStep::ParallelEffectDispatch(_)
        ));
        assert!(runtime.product_view().items.iter().any(|item| matches!(
            &item.content,
            ProductViewContent::ToolRejected { operation, message, .. }
                if operation == crate::history::HISTORY_LIST_OPERATION && message.contains("limit")
        )));
        drop(runtime);
        drop(cleanup);
    }

    #[test]
    fn owner_captures_history_list_and_read_before_starting_workers() {
        let (directory, mut runtime) =
            compaction_runtime_with_policy("history-owner", BuiltinToolPolicy::ReadOnly);
        let cleanup = AutoContextRoot(directory);
        runtime
            .set_collaboration_mode(SessionCollaborationMode::Plan, None)
            .unwrap();
        let original_text = "original request: keep the answer in English";
        let list = history_test_dispatch(
            &mut runtime,
            "history-list-command",
            "history-original-turn",
            original_text,
            "history-list-call",
            crate::history::HISTORY_LIST_OPERATION,
            json!({"kind": "user"}),
        );
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: false,
            accept_user_input: false,
            problems: Vec::new(),
        };
        let mut provider = ImmediateProvider;
        assert!(
            !drive_dispatches(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
                RuntimeStep::EffectDispatch(Box::new(list)),
                Ok(OwnerControl::Continue),
            )
            .unwrap()
        );

        let result_for = |runtime: &SessionRuntime, call: &str| {
            runtime
                .product_view()
                .items
                .into_iter()
                .find_map(|item| match item.content {
                    ProductViewContent::Tool(tool) if tool.tool_call_id.as_str() == call => {
                        let Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect)) =
                            tool.outcome
                        else {
                            panic!("history call has no committed effect")
                        };
                        assert_eq!(effect.outcome, EffectOutcome::Applied);
                        let result = effect.result.unwrap();
                        assert_eq!(
                            result.injection_boundary(),
                            ToolResultInjectionBoundary::UntrustedExternal
                        );
                        Some(
                            serde_json::from_str::<serde_json::Value>(result.content().as_str())
                                .unwrap(),
                        )
                    }
                    _ => None,
                })
                .expect("the committed history tool is visible")
        };
        let list_result = result_for(&runtime, "history-list-call");
        let source = list_result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["turn_id"] == "history-original-turn")
            .expect("the original user request was listed");
        let read = history_test_dispatch(
            &mut runtime,
            "history-read-command",
            "history-read-turn",
            "read the earlier request",
            "history-read-call",
            crate::history::HISTORY_READ_OPERATION,
            json!({"ledger_index": source["ledger_index"], "source_id": source["source_id"]}),
        );
        assert!(
            !drive_dispatches(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
                RuntimeStep::EffectDispatch(Box::new(read)),
                Ok(OwnerControl::Continue),
            )
            .unwrap()
        );
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        let read_result = result_for(&runtime, "history-read-call");
        assert_eq!(read_result["source"]["source_id"], source["source_id"]);
        assert_eq!(
            read_result["source"]["ledger_index"],
            source["ledger_index"]
        );
        assert_eq!(read_result["eof"], true);
        let record: serde_json::Value =
            serde_json::from_str(read_result["text"].as_str().unwrap()).unwrap();
        assert_eq!(record["text"], original_text);
        drop(runtime);
        drop(cleanup);
    }

    struct CodingChildCancellationGate(Arc<(Mutex<bool>, Condvar)>);

    impl DispatchCancellation for CodingChildCancellationGate {
        fn cancel(&self) {
            let (cancelled, ready) = &*self.0;
            *cancelled.lock().unwrap() = true;
            ready.notify_all();
        }
    }

    struct WaitingCodingChildProvider {
        started: Option<SyncSender<()>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ProviderPort for WaitingCodingChildProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            if let Some(started) = self.started.take() {
                started
                    .send(())
                    .map_err(|_| RuntimePortError::new("test owner stopped waiting for child"))?;
            }
            let (cancelled, ready) = &*self.gate;
            let cancelled = cancelled.lock().unwrap();
            let (cancelled, _) = ready
                .wait_timeout_while(cancelled, Duration::from_secs(3), |cancelled| !*cancelled)
                .unwrap();
            if !*cancelled {
                return Err(RuntimePortError::new(
                    "coding child Provider was not cancelled after input closed",
                ));
            }
            Ok(completed_events(
                attempt_id,
                "The child Provider stopped after cancellation.".to_owned(),
            ))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for WaitingCodingChildProvider {
        type Cancellation = CodingChildCancellationGate;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            CodingChildCancellationGate(Arc::clone(&self.gate))
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct CodingChildLaunchProvider {
        requests: usize,
    }

    impl ProviderPort for CodingChildLaunchProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            if self.requests == 1 {
                Ok(terminal_tool_events(
                    attempt_id,
                    "coding-child-launch-call",
                    CODING_OPERATION,
                    serde_json::json!({
                        "task": "Wait until the parent closes its input.",
                        "acceptance": "Stop the child when interactive input closes."
                    }),
                ))
            } else {
                assert_eq!(self.requests, 2);
                Ok(completed_events(
                    attempt_id,
                    "The child stopped when the parent input closed.".to_owned(),
                ))
            }
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for CodingChildLaunchProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    struct CloseCodingChildInput;

    struct CodingChildCloseAdapter {
        interactions_available: bool,
        problems: Vec<String>,
    }

    impl OwnerAdapter for CodingChildCloseAdapter {
        type Input = CloseCodingChildInput;
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            self.interactions_available = false;
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            self.input_closed(runtime)?;
            Ok(OwnerAction::Ignore)
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn supports_coding_child_interactions(&self) -> bool {
            self.interactions_available
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    enum GoalWaitingTool {
        Question,
        ManagedWrite,
    }

    struct GoalWaitingProvider {
        tool: GoalWaitingTool,
        requests: usize,
        known_usage: bool,
    }

    impl ProviderPort for GoalWaitingProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            self.requests += 1;
            let mut events = if self.requests == 1 {
                let (name, arguments) = match self.tool {
                    GoalWaitingTool::Question => (
                        codepursuit_core::USER_ASK_OPERATION,
                        json!({"schema_version": 1, "question": "Continue this Goal?", "choices": ["yes", "no"]}),
                    ),
                    GoalWaitingTool::ManagedWrite => (
                        crate::WORKSPACE_WRITE_OPERATION,
                        json!({"schema_version": 1, "path": "approved.txt", "content": "approved once\n"}),
                    ),
                };
                terminal_tool_events(attempt_id.clone(), "goal-waiting-call", name, arguments)
            } else {
                completed_events(attempt_id.clone(), "The answer was received.".to_owned())
            };
            if self.known_usage {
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
            }
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for GoalWaitingProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    enum GoalWaitStop {
        Eof,
        Exit,
        Continue,
    }

    struct GoalWaitingAdapter {
        sender: SyncSender<OwnerEvent<()>>,
        command: Option<RuntimeCommand>,
        stop: GoalWaitStop,
        exit_initially: bool,
        pending_seen: bool,
        bound_at_pending: Option<TurnId>,
        problems: Vec<InterfaceProblem>,
    }

    impl OwnerAdapter for GoalWaitingAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(if self.exit_initially {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            })
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(OwnerAction::Command {
                command: self.command.take().expect("one scripted command"),
                cursor: runtime.cursor(),
                metadata: (),
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            if !self.problems.is_empty()
                || runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
            {
                return Ok(OwnerControl::Exit);
            }
            let view = runtime.product_view();
            let waiting = view.runtime.turn.as_ref().is_some_and(|turn| {
                turn.pending_interaction.is_some() || !turn.pending_approvals.is_empty()
            });
            if waiting && !self.pending_seen {
                self.pending_seen = true;
                self.bound_at_pending = runtime
                    .goal()
                    .map_err(session_io_error)?
                    .and_then(|goal| goal.accepted_turn_id);
                match self.stop {
                    GoalWaitStop::Eof => self
                        .sender
                        .send(OwnerEvent::Eof)
                        .map_err(|_| io::Error::other("Goal owner receiver closed"))?,
                    GoalWaitStop::Exit => return Ok(OwnerControl::Exit),
                    GoalWaitStop::Continue => {}
                }
            }
            Ok(OwnerControl::Continue)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.clone());
            Ok(())
        }
    }

    struct GoalWaitingFixture {
        runtime: Option<SessionRuntime>,
        provider: GoalWaitingProvider,
        policy: BuiltinToolPolicy,
        approval: SessionApproval,
        root: AutoContextRoot,
    }

    impl GoalWaitingFixture {
        fn new(label: &str, tool: GoalWaitingTool, known_usage: bool) -> Self {
            let root = AutoContextRoot::new(label);
            let (policy, approval) = match tool {
                GoalWaitingTool::Question => {
                    (BuiltinToolPolicy::ReadOnly, SessionApproval::AllowOnce)
                }
                GoalWaitingTool::ManagedWrite => {
                    (BuiltinToolPolicy::Coding, SessionApproval::RequireResponse)
                }
            };
            let target = ProviderTargetV1::new(
                ProviderKind::new("fixture").unwrap(),
                ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                    .unwrap(),
                AccountProfileIdentity::profile("fixture-account").unwrap(),
                ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
                ProviderModelIdentity::new("fixture-model").unwrap(),
                ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
            );
            let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
            let runtime = SessionRuntime::create(
                root.0.join("runtime.db"),
                &root.0,
                SessionId::new("goal-waiting-session").unwrap(),
                WorkspaceId::new("goal-waiting-workspace").unwrap(),
                &descriptor,
                policy,
                approval,
                WorkspaceInstructionPolicy::Disabled,
            )
            .unwrap();
            Self {
                runtime: Some(runtime),
                provider: GoalWaitingProvider {
                    tool,
                    requests: 0,
                    known_usage,
                },
                policy,
                approval,
                root,
            }
        }

        fn runtime(&self) -> &SessionRuntime {
            self.runtime.as_ref().unwrap()
        }

        fn runtime_mut(&mut self) -> &mut SessionRuntime {
            self.runtime.as_mut().unwrap()
        }

        fn reopen(&mut self) {
            let runtime = self.runtime.take().unwrap();
            let session_id = runtime.projection().session_id().clone();
            let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
            let descriptor = runtime.current_descriptor().clone();
            drop(runtime);
            self.runtime = Some(
                SessionRuntime::open(
                    self.root.0.join("runtime.db"),
                    &self.root.0,
                    session_id,
                    workspace_id,
                    &descriptor,
                    self.policy,
                    self.approval,
                    WorkspaceInstructionPolicy::Disabled,
                )
                .unwrap(),
            );
        }

        fn run(
            &mut self,
            command: Option<RuntimeCommand>,
            stop: GoalWaitStop,
            owner_cleanup: bool,
        ) -> GoalWaitingAdapter {
            let (sender, receiver) = std::sync::mpsc::sync_channel(4);
            let exit_initially = command.is_none();
            if command.is_some() {
                sender.send(OwnerEvent::Input(())).unwrap();
            }
            let mut adapter = GoalWaitingAdapter {
                sender: sender.clone(),
                command,
                stop,
                exit_initially,
                pending_seen: false,
                bound_at_pending: None,
                problems: Vec::new(),
            };
            let runtime = self.runtime.as_mut().unwrap();
            if owner_cleanup {
                serve_owner(
                    runtime,
                    &mut self.provider,
                    &mut adapter,
                    &sender,
                    &receiver,
                )
                .unwrap();
            } else {
                let mut draft_save_attempted = false;
                serve_owner_loop(
                    runtime,
                    &mut self.provider,
                    &mut adapter,
                    &sender,
                    &receiver,
                    false,
                    &mut draft_save_attempted,
                )
                .unwrap();
            }
            adapter
        }

        fn start_command(&self, turn: &str) -> RuntimeCommand {
            RuntimeCommand::StartTurn {
                command_id: CommandId::new(format!("{turn}-start")).unwrap(),
                expected_revision: self.runtime().projection().revision(),
                turn_id: TurnId::new(turn).unwrap(),
                input: "Finish the Goal after my decision.".to_owned(),
                attachments: Vec::new(),
            }
        }

        fn question(&self) -> crate::interface::UserInteractionSnapshot {
            self.runtime()
                .product_view()
                .runtime
                .turn
                .unwrap()
                .pending_interaction
                .expect("the original question is pending")
        }

        fn answer_command(&self, command: &str) -> RuntimeCommand {
            let question = self.question();
            RuntimeCommand::UserResponse {
                command_id: CommandId::new(command).unwrap(),
                expected_revision: self.runtime().projection().revision(),
                tool_call_id: question.tool_call_id,
                intent_digest: IntentDigest::new(question.intent_digest).unwrap(),
                answer: "yes".to_owned(),
            }
        }

        fn request_sequence(&self) -> i64 {
            let connection = rusqlite::Connection::open(self.root.0.join("runtime.db")).unwrap();
            connection
                .query_row(
                    "SELECT next_request_sequence FROM session_goals WHERE session_id = ?1",
                    [self.runtime().projection().session_id().as_str()],
                    |row| row.get(0),
                )
                .unwrap()
        }
    }

    fn assert_goal_answer_preserved(fixture: &mut GoalWaitingFixture, label: &str, reason: &str) {
        let question = fixture.question();
        let revision = fixture.runtime().projection().revision();
        let records = fixture.runtime().records().to_vec();
        let goal = fixture.runtime().goal().unwrap();
        let sequence = fixture.request_sequence();
        let requests = fixture.provider.requests;
        let session_id = fixture.runtime().projection().session_id().clone();
        let store = fixture.runtime().goal_store_handle();
        let command = fixture.answer_command(label);
        let adapter = fixture.run(Some(command), GoalWaitStop::Continue, false);
        assert_eq!(adapter.problems.len(), 1, "{:?}", adapter.problems);
        assert!(
            format!(
                "{} {}",
                adapter.problems[0].message, adapter.problems[0].remediation
            )
            .to_lowercase()
            .contains(reason),
            "{:?}",
            adapter.problems
        );
        assert_eq!(fixture.provider.requests, requests);
        assert_eq!(fixture.question(), question);
        assert_eq!(fixture.runtime().projection().revision(), revision);
        assert_eq!(fixture.runtime().records(), records);
        assert!(
            adapter.problems[0]
                .message
                .contains("Unsettled Provider requests: 0")
        );
        assert_eq!(fixture.runtime().goal().unwrap(), goal);
        assert_eq!(fixture.request_sequence(), sequence);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
    }

    #[test]
    fn owner_refresh_disconnect_preserves_blocked_approval_and_question() {
        for tool in [GoalWaitingTool::ManagedWrite, GoalWaitingTool::Question] {
            let mut fixture = GoalWaitingFixture::new("refresh-blocked", tool, true);
            let command = fixture.start_command("refresh-blocked-turn");
            let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
            assert!(adapter.pending_seen);
            assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
            let before = fixture.runtime().product_view().runtime.turn.unwrap();
            let step = fixture.runtime_mut().recover_step().unwrap();
            assert!(matches!(
                &step,
                RuntimeStep::Blocked(RuntimeProgress::ApprovalPending { .. })
                    | RuntimeStep::Blocked(RuntimeProgress::UserInteractionPending { .. })
            ));
            let records = fixture.runtime().records().to_vec();
            interrupt_undispatched_step(fixture.runtime_mut(), step).unwrap();
            let after = fixture.runtime().product_view().runtime.turn.unwrap();
            let records_after = fixture.runtime().records().to_vec();
            fixture.reopen();
            let reopened = fixture.runtime().product_view().runtime.turn.unwrap();
            assert_eq!(after.pending_approvals, before.pending_approvals);
            assert_eq!(after.pending_interaction, before.pending_interaction);
            assert_eq!(after.state, before.state);
            assert_eq!(records_after, records);
            assert_eq!(reopened.pending_approvals, before.pending_approvals);
            assert_eq!(reopened.pending_interaction, before.pending_interaction);
            assert_eq!(reopened.state, before.state);
            assert_eq!(fixture.provider.requests, 1);
        }
    }

    fn goal_question_reopens_and_resumes(owner_cleanup: bool) {
        use codepursuit_storage::GoalStatus;

        let mut fixture = GoalWaitingFixture::new(
            if owner_cleanup {
                "question-eof"
            } else {
                "question-drop"
            },
            GoalWaitingTool::Question,
            true,
        );
        let initial = fixture
            .runtime_mut()
            .set_goal("finish the Goal", Some(6))
            .unwrap();
        let turn_id = TurnId::new("goal-original-turn").unwrap();
        let command = fixture.start_command(turn_id.as_str());
        let adapter = fixture.run(
            Some(command),
            if owner_cleanup {
                GoalWaitStop::Eof
            } else {
                GoalWaitStop::Exit
            },
            owner_cleanup,
        );
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert!(adapter.pending_seen);
        assert_eq!(adapter.bound_at_pending.as_ref(), Some(&turn_id));
        assert_eq!(fixture.provider.requests, 1);
        let question = fixture.question();
        let before_open = fixture.runtime().goal().unwrap().unwrap();
        assert_eq!(before_open.accepted_turn_id.as_ref(), Some(&turn_id));
        assert_eq!(before_open.known_tokens, 6);
        assert_eq!(
            before_open.status,
            if owner_cleanup {
                GoalStatus::Paused
            } else {
                GoalStatus::Active
            }
        );

        fixture.reopen();
        let reopened = fixture.runtime().goal().unwrap().unwrap();
        assert_eq!(reopened.status, GoalStatus::Paused);
        assert_eq!(reopened.generation, initial.generation);
        assert_eq!(reopened.accepted_turn_id.as_ref(), Some(&turn_id));
        assert_eq!(reopened.known_tokens, 6);
        assert_eq!(reopened.unknown_requests, 0);
        assert_eq!(fixture.question(), question);
        let startup = fixture.run(None, GoalWaitStop::Continue, false);
        assert!(startup.problems.is_empty(), "{:?}", startup.problems);
        assert_eq!(fixture.provider.requests, 1);
        assert_goal_answer_preserved(&mut fixture, "answer-while-paused", "paused");

        let resumed = fixture.runtime_mut().resume_goal().unwrap();
        assert_eq!(resumed.status, GoalStatus::Active);
        assert_eq!(resumed.generation, initial.generation);
        assert_eq!(resumed.accepted_turn_id.as_ref(), Some(&turn_id));
        assert_goal_answer_preserved(&mut fixture, "answer-over-budget", "budget");

        fixture
            .runtime_mut()
            .set_goal_budget(if owner_cleanup { Some(20) } else { None })
            .unwrap();
        let command = fixture.answer_command("answer-after-budget-edit");
        let adapter = fixture.run(Some(command), GoalWaitStop::Continue, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(fixture.provider.requests, 2);
        let turn = fixture.runtime().projection().current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
        let goal = fixture.runtime().goal().unwrap().unwrap();
        assert_eq!(goal.generation, initial.generation);
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(&turn_id));
        assert_eq!(goal.known_tokens, 12);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(fixture.request_sequence(), 2);
    }

    #[test]
    fn goal_question_eof_reopen_preserves_binding_and_budget() {
        goal_question_reopens_and_resumes(true);
    }

    #[test]
    fn goal_question_drop_reopen_preserves_binding_and_budget() {
        goal_question_reopens_and_resumes(false);
    }

    #[test]
    fn goal_recorded_answer_reopen_resumes_same_answer_once() {
        use codepursuit_core::{ReducerEvent, ToolEffectPhase, TurnLifecycle};
        use codepursuit_storage::GoalStatus;

        let mut fixture =
            GoalWaitingFixture::new("recorded-answer", GoalWaitingTool::Question, true);
        let initial = fixture
            .runtime_mut()
            .set_goal("finish the Goal", Some(20))
            .unwrap();
        let turn_id = TurnId::new("recorded-answer-turn").unwrap();
        let command = fixture.start_command(turn_id.as_str());
        let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        let question = fixture.question();
        let digest = IntentDigest::new(question.intent_digest.clone()).unwrap();
        let answer_result = crate::tools::user_answer_result("yes").unwrap();
        let connection = rusqlite::Connection::open(fixture.root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_goal_answer_settlement
                 BEFORE INSERT ON execution_events
                 WHEN json_extract(NEW.payload_json, '$.kind') = 'ToolOutcomeCommitted'
                 BEGIN SELECT RAISE(ABORT, 'injected Goal answer settlement failure'); END;",
            )
            .unwrap();
        let error = fixture
            .runtime_mut()
            .user_response_step(
                CommandId::new("recorded-answer-first").unwrap(),
                question.tool_call_id.clone(),
                digest.clone(),
                "yes".to_owned(),
            )
            .expect_err("the answer must be recorded before semantic settlement fails");
        connection
            .execute_batch("DROP TRIGGER fail_goal_answer_settlement;")
            .unwrap();
        drop(connection);
        assert!(
            error
                .to_string()
                .contains("injected Goal answer settlement failure"),
            "{error}"
        );
        let recorded_call = fixture
            .runtime()
            .projection()
            .current_turn()
            .unwrap()
            .attempts()[0]
            .tool_calls()[0]
            .clone();
        assert_eq!(recorded_call.tool_call_id(), &question.tool_call_id);
        assert!(recorded_call.committed_outcome().is_none());
        assert_eq!(recorded_call.effects().len(), 1);
        assert_eq!(
            recorded_call.effect().unwrap().phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );
        assert_eq!(
            recorded_call.effect().unwrap().result(),
            Some(&answer_result)
        );

        fixture.reopen();
        let turn = fixture.runtime().projection().current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.lifecycle(), TurnLifecycle::Active);
        assert_eq!(&turn.attempts()[0].tool_calls()[0], &recorded_call);
        assert_eq!(fixture.question(), question);
        let goal = fixture.runtime().goal().unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(goal.generation, initial.generation);
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(&turn_id));
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(fixture.provider.requests, 1);
        assert_goal_answer_preserved(&mut fixture, "recorded-answer-paused", "paused");
        let resumed = fixture
            .runtime_mut()
            .resume_goal()
            .expect("the recorded user.ask answer must permit explicit Goal resume");
        assert_eq!(resumed.accepted_turn_id.as_ref(), Some(&turn_id));

        let records = fixture.runtime().records().to_vec();
        let changed_answer = fixture
            .runtime_mut()
            .user_response_step(
                CommandId::new("recorded-answer-changed").unwrap(),
                question.tool_call_id.clone(),
                digest,
                "no".to_owned(),
            )
            .expect_err("an already-recorded answer cannot be replaced");
        assert!(matches!(
            changed_answer,
            SessionRuntimeError::Runtime(RuntimeDriverError::UserInteractionIdentityMismatch)
        ));
        assert_eq!(fixture.runtime().records(), records);
        assert_eq!(fixture.question(), question);

        let command = fixture.answer_command("recorded-answer-replay");
        let adapter = fixture.run(Some(command), GoalWaitStop::Continue, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(fixture.provider.requests, 2);
        let turn = fixture.runtime().projection().current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
        let call = &turn.attempts()[0].tool_calls()[0];
        assert!(call.committed_outcome().is_some());
        assert_eq!(call.effects(), recorded_call.effects());
        assert_eq!(
            fixture
                .runtime()
                .records()
                .iter()
                .flat_map(|record| record.events())
                .filter(|event| matches!(
                    event.event(),
                    ReducerEvent::ToolEffectOutcomeRecorded { .. }
                ))
                .count(),
            1
        );
        let goal = fixture.runtime().goal().unwrap().unwrap();
        assert_eq!(goal.generation, initial.generation);
        assert_eq!(goal.known_tokens, 12);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(fixture.request_sequence(), 2);
    }

    #[test]
    fn goal_active_budget_precheck_preserves_question_without_a_ticket() {
        use codepursuit_storage::GoalStatus;

        let mut fixture = GoalWaitingFixture::new("active-budget", GoalWaitingTool::Question, true);
        fixture
            .runtime_mut()
            .set_goal("finish the Goal", Some(6))
            .unwrap();
        let command = fixture.start_command("active-budget-turn");
        let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(fixture.provider.requests, 1);
        assert_eq!(fixture.runtime().goal().unwrap().unwrap().known_tokens, 6);
        let question = fixture.question();
        let identity_error = fixture
            .runtime_mut()
            .user_response_step(
                CommandId::new("active-budget-wrong-identity").unwrap(),
                question.tool_call_id,
                IntentDigest::new("different-question-intent").unwrap(),
                "yes".to_owned(),
            )
            .expect_err("interaction identity must be checked before the budget");
        assert!(matches!(
            identity_error,
            SessionRuntimeError::Runtime(RuntimeDriverError::UserInteractionIdentityMismatch)
        ));
        assert_goal_answer_preserved(&mut fixture, "active-budget-answer", "budget");
        assert_eq!(
            fixture.runtime().goal().unwrap().unwrap().status,
            GoalStatus::Active
        );

        fixture.runtime_mut().set_goal_budget(Some(20)).unwrap();
        let command = fixture.answer_command("active-budget-raised-answer");
        let adapter = fixture.run(Some(command), GoalWaitStop::Continue, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(fixture.provider.requests, 2);
        assert_eq!(fixture.runtime().goal().unwrap().unwrap().known_tokens, 12);
        assert_eq!(fixture.request_sequence(), 2);
        assert_eq!(
            fixture
                .runtime()
                .projection()
                .current_turn()
                .unwrap()
                .terminal(),
            Some(TurnTerminalState::Committed)
        );
    }

    #[test]
    fn goal_unknown_usage_blocks_answer_only_while_budgeted() {
        let mut fixture =
            GoalWaitingFixture::new("unknown-usage", GoalWaitingTool::Question, false);
        fixture
            .runtime_mut()
            .set_goal("finish the Goal", Some(20))
            .unwrap();
        let command = fixture.start_command("unknown-usage-turn");
        let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(
            fixture.runtime().goal().unwrap().unwrap().unknown_requests,
            1
        );
        fixture
            .runtime_mut()
            .pause_goal("pause after unknown usage")
            .unwrap();
        fixture.runtime_mut().resume_goal().unwrap();
        assert_goal_answer_preserved(&mut fixture, "unknown-usage-answer", "unknown");
        fixture.runtime_mut().set_goal_budget(None).unwrap();
        fixture.provider.known_usage = true;
        let command = fixture.answer_command("unknown-unbudgeted-answer");
        let adapter = fixture.run(Some(command), GoalWaitStop::Continue, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(fixture.provider.requests, 2);
        let goal = fixture.runtime().goal().unwrap().unwrap();
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 1);
        assert_eq!(
            fixture
                .runtime()
                .projection()
                .current_turn()
                .unwrap()
                .terminal(),
            Some(TurnTerminalState::Committed)
        );
    }

    #[test]
    fn goal_clear_before_interrupt_reopen_stops_the_original_answer() {
        use codepursuit_storage::GoalDispatchDenial;

        let mut fixture =
            GoalWaitingFixture::new("clear-cutpoint", GoalWaitingTool::Question, true);
        let initial = fixture
            .runtime_mut()
            .set_goal("finish the Goal", None)
            .unwrap();
        let command = fixture.start_command("clear-cutpoint-turn");
        let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        let question = fixture.question();
        let clear = fixture.runtime_mut().clear_goal().unwrap();
        assert!(clear.changed);
        assert!(clear.interrupt);
        assert!(fixture.runtime().goal().unwrap().is_none());

        // Stop at the real persisted clear, before the Owner journals its interrupt.
        fixture.reopen();
        assert_eq!(fixture.question(), question);
        let context = fixture.runtime().goal_request_context().unwrap().unwrap();
        assert_eq!(context.generation, initial.generation);
        assert_eq!(
            context.accepted_turn_id,
            Some(TurnId::new("clear-cutpoint-turn").unwrap())
        );
        assert_eq!(
            fixture
                .runtime_mut()
                .begin_goal_request(
                    &ModelAttemptId::new("clear-cutpoint-next").unwrap(),
                    GoalRequestScope::ParentModel,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
        );
        assert_goal_answer_preserved(&mut fixture, "clear-cutpoint-answer", "stopped");
        assert_eq!(fixture.provider.requests, 1);
    }

    #[test]
    fn goal_manual_approval_records_decision_before_stopped_continuation() {
        use codepursuit_protocol::{CanonicalToolOutcome, ToolNotExecutedReason};
        use codepursuit_storage::{GoalDispatchDenial, GoalStatus};

        for paused in [true, false] {
            for decision in [ApprovalDecision::AllowOnce, ApprovalDecision::Deny] {
                let mut fixture =
                    GoalWaitingFixture::new("manual-approval", GoalWaitingTool::ManagedWrite, true);
                fixture
                    .runtime_mut()
                    .set_goal("finish the Goal", Some(6))
                    .unwrap();
                let command = fixture.start_command("approval-goal-turn");
                let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
                assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
                let approval = fixture
                    .runtime()
                    .product_view()
                    .runtime
                    .turn
                    .unwrap()
                    .pending_approvals
                    .first()
                    .cloned()
                    .expect("the managed write needs the original human decision");
                assert_eq!(fixture.provider.requests, 1);
                if paused {
                    fixture
                        .runtime_mut()
                        .pause_goal("paused before approval")
                        .unwrap();
                } else {
                    assert_eq!(
                        fixture
                            .runtime_mut()
                            .begin_goal_request(
                                &ModelAttemptId::new("approval-budget-check").unwrap(),
                                GoalRequestScope::ParentModel,
                            )
                            .unwrap(),
                        GoalDispatchStart::Denied(GoalDispatchDenial::Budget)
                    );
                    assert_eq!(
                        fixture.runtime().goal().unwrap().unwrap().status,
                        GoalStatus::BudgetLimited
                    );
                }
                let command = RuntimeCommand::Approval {
                    command_id: CommandId::new("goal-managed-decision").unwrap(),
                    expected_revision: fixture.runtime().projection().revision(),
                    approval_id: approval.approval_id.clone(),
                    intent_digest: IntentDigest::new(approval.intent_digest.clone()).unwrap(),
                    decision,
                    rejection_note: None,
                };
                fixture.run(Some(command), GoalWaitStop::Continue, false);

                assert_eq!(
                    fixture.provider.requests, 1,
                    "paused={paused}, decision={decision:?}"
                );
                let turn = fixture.runtime().projection().current_turn().unwrap();
                assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
                let call = turn
                    .attempts()
                    .iter()
                    .flat_map(|attempt| attempt.tool_calls())
                    .find(|call| call.tool_call_id() == &approval.tool_call_id)
                    .unwrap();
                let recorded = call.approval().unwrap();
                assert_eq!(recorded.approval_id(), &approval.approval_id);
                assert_eq!(recorded.intent_digest().as_str(), approval.intent_digest);
                assert_eq!(recorded.decision(), Some(decision));
                match decision {
                    ApprovalDecision::AllowOnce => {
                        assert_eq!(call.effects().len(), 1);
                        assert!(matches!(
                            call.committed_outcome(),
                            Some(CanonicalToolOutcome::Effect(outcome)) if outcome.outcome == EffectOutcome::Applied
                        ));
                        assert_eq!(
                            std::fs::read(fixture.root.0.join("approved.txt")).unwrap(),
                            b"approved once\n"
                        );
                    }
                    ApprovalDecision::Deny => {
                        assert!(call.effects().is_empty());
                        assert!(matches!(
                            call.committed_outcome(),
                            Some(CanonicalToolOutcome::NotExecuted(outcome))
                                if outcome.reason == ToolNotExecutedReason::ApprovalDenied
                        ));
                        assert!(!fixture.root.0.join("approved.txt").exists());
                    }
                    ApprovalDecision::StandingGrant => unreachable!(),
                }
                let view = fixture.runtime().product_view();
                assert!(view.runtime.turn.unwrap().pending_approvals.is_empty());
                let goal = fixture.runtime().goal().unwrap().unwrap();
                assert_eq!(goal.known_tokens, 6);
                assert_eq!(goal.unknown_requests, 0);
                assert_eq!(fixture.request_sequence(), 1);
            }
        }
    }

    #[test]
    fn goal_resume_preserves_the_original_pending_approval() {
        let mut fixture =
            GoalWaitingFixture::new("approval-resume", GoalWaitingTool::ManagedWrite, true);
        fixture
            .runtime_mut()
            .set_goal("finish the Goal", None)
            .unwrap();
        let command = fixture.start_command("approval-resume-turn");
        let adapter = fixture.run(Some(command), GoalWaitStop::Exit, false);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        let approval = fixture
            .runtime()
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_approvals[0]
            .clone();
        fixture
            .runtime_mut()
            .pause_goal("pause before deciding")
            .unwrap();
        assert!(fixture.runtime_mut().set_goal("replacement", None).is_err());
        let resumed = fixture.runtime_mut().resume_goal().unwrap();
        assert_eq!(
            resumed.accepted_turn_id,
            Some(TurnId::new("approval-resume-turn").unwrap())
        );
        assert_eq!(
            fixture
                .runtime()
                .product_view()
                .runtime
                .turn
                .unwrap()
                .pending_approvals,
            vec![approval]
        );
        assert_eq!(fixture.provider.requests, 1);
    }

    #[test]
    fn goal_terminal_resume_clears_old_interrupted_binding() {
        let mut fixture =
            GoalWaitingFixture::new("terminal-resume", GoalWaitingTool::Question, true);
        fixture
            .runtime_mut()
            .set_goal("finish the Goal", None)
            .unwrap();
        let command = fixture.start_command("terminal-resume-original");
        fixture.run(Some(command), GoalWaitStop::Exit, false);
        fixture
            .runtime_mut()
            .pause_goal("pause before interrupt")
            .unwrap();
        fixture
            .runtime
            .as_mut()
            .unwrap()
            .interrupt_idle(
                CommandId::new("terminal-resume-interrupt").unwrap(),
                &mut fixture.provider,
            )
            .unwrap();
        assert_eq!(
            fixture
                .runtime()
                .projection()
                .current_turn()
                .unwrap()
                .terminal(),
            Some(TurnTerminalState::Interrupted)
        );
        let resumed = fixture.runtime_mut().resume_goal().unwrap();
        assert!(resumed.accepted_turn_id.is_none());
        assert!(matches!(
            fixture
                .runtime_mut()
                .maybe_start_goal_turn_step(
                    CommandId::new("terminal-resume-next-command").unwrap(),
                    TurnId::new("terminal-resume-next-turn").unwrap(),
                )
                .unwrap(),
            Some(RuntimeStep::ProviderDispatch { .. })
        ));
    }

    #[test]
    fn goal_paused_unrelated_turn_is_unmetered_and_cannot_resume() {
        let mut fixture =
            GoalWaitingFixture::new("ordinary-paused", GoalWaitingTool::Question, true);
        fixture
            .runtime_mut()
            .set_goal("finish the Goal", None)
            .unwrap();
        let command = fixture.start_command("ordinary-prior-goal-turn");
        fixture.run(Some(command), GoalWaitStop::Exit, false);
        fixture
            .runtime
            .as_mut()
            .unwrap()
            .interrupt_idle(
                CommandId::new("ordinary-prior-interrupt").unwrap(),
                &mut fixture.provider,
            )
            .unwrap();
        fixture
            .runtime_mut()
            .pause_goal("pause the prior Goal")
            .unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = fixture
            .runtime_mut()
            .start_turn_step(
                CommandId::new("ordinary-start").unwrap(),
                TurnId::new("ordinary-unrelated-turn").unwrap(),
                "an independent user request".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the new ordinary Turn must reach its Provider boundary")
        };
        assert!(fixture.runtime().goal_request_context().unwrap().is_none());
        assert_eq!(
            fixture
                .runtime_mut()
                .begin_goal_request(&attempt_id, GoalRequestScope::ParentModel)
                .unwrap(),
            GoalDispatchStart::Unmetered
        );
        assert!(fixture.runtime_mut().resume_goal().is_err());
        assert!(fixture.runtime_mut().set_goal("replacement", None).is_err());
        assert_eq!(fixture.provider.requests, 1);
    }

    #[test]
    fn goal_resume_rejects_an_unknown_effect_requiring_recovery() {
        let mut fixture =
            GoalWaitingFixture::new("unknown-effect", GoalWaitingTool::ManagedWrite, true);
        fixture
            .runtime_mut()
            .set_permission_mode(SessionApproval::AllowOnce)
            .unwrap();
        fixture
            .runtime_mut()
            .set_goal("finish the Goal", None)
            .unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = fixture
            .runtime_mut()
            .start_turn_step(
                CommandId::new("unknown-effect-start").unwrap(),
                TurnId::new("unknown-effect-turn").unwrap(),
                "run the requested command".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the Turn must reach its Provider boundary")
        };
        let call_id = ToolCallId::new("unknown-effect-call").unwrap();
        let events = terminal_tool_events(
            attempt_id.clone(),
            call_id.as_str(),
            PROCESS_RUN_OPERATION,
            json!({"schema_version": 1, "argv": ["/bin/true"], "timeout_ms": 1000}),
        );
        let RuntimeStep::EffectDispatch(dispatch) = fixture
            .runtime_mut()
            .complete_provider_step(attempt_id.clone(), Ok(events))
            .unwrap()
        else {
            panic!("the authorized process must reach its effect boundary")
        };
        let effect_id = dispatch.request().effect().effect_id().clone();
        let intent_digest = dispatch.request().intent().digest().clone();
        assert!(matches!(
            fixture.runtime_mut().complete_effect_step(
                attempt_id,
                call_id,
                intent_digest,
                effect_id.clone(),
                Ok(ToolHandlerReturn::new(
                    effect_id,
                    EffectOutcome::OutcomeUnknown,
                    ToolResult::json(
                        r#"{"state":"outcome_unknown"}"#,
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                )),
            ),
            Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::RecoveryRequired
            )))
        ));
        fixture
            .runtime_mut()
            .pause_goal("inspect the unknown effect")
            .unwrap();
        let error = fixture
            .runtime_mut()
            .resume_goal()
            .expect_err("unknown effects must block Goal resume");
        assert!(
            error.to_string().to_lowercase().contains("recover"),
            "{error}"
        );
        assert_eq!(
            fixture
                .runtime()
                .projection()
                .current_turn()
                .unwrap()
                .terminal(),
            Some(TurnTerminalState::RecoveryRequired)
        );
    }

    struct GoalProbeAdapter {
        sender: SyncSender<OwnerEvent<()>>,
        exit_after_commit: bool,
        accept_user_input: bool,
        problems: Vec<String>,
    }

    impl OwnerAdapter for GoalProbeAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            if !self.accept_user_input {
                unreachable!("Goal owner probe does not enqueue user input")
            }
            Ok(OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id: CommandId::new("goal-owner-user-command")
                        .expect("test Command ID is non-empty"),
                    expected_revision: runtime.projection().revision(),
                    turn_id: TurnId::new("goal-owner-user-turn")
                        .expect("test Turn ID is non-empty"),
                    input: "user input has priority".to_owned(),
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: (),
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(
                if self.exit_after_commit
                    && runtime
                        .projection()
                        .current_turn()
                        .and_then(|turn| turn.terminal())
                        == Some(TurnTerminalState::Committed)
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            self.sender
                .send(OwnerEvent::Eof)
                .map_err(|_| io::Error::other("Goal owner probe receiver closed"))
        }
    }

    #[test]
    fn owner_starts_a_goal_turn_with_hidden_input_and_settles_usage_before_pausing() {
        let (directory, mut runtime) = compaction_runtime("goal-auto-turn");
        runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: false,
            problems: Vec::new(),
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(provider.requests, 1);
        assert!(provider.saw_goal_input);
        assert!(!provider.saw_user_input);
        assert!(adapter.problems.is_empty());
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        assert!(
            !runtime
                .product_view()
                .items
                .iter()
                .any(|item| { matches!(item.content, ProductViewContent::User { .. }) })
        );

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct WhitespaceProvider(GoalProbeProvider);

    impl ProviderPort for WhitespaceProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            assert!(self.0.requests < 2, "a third Provider send is forbidden");
            let mut events = self.0.send(request)?;
            for event in &mut events {
                if let ProviderEvent::AssistantTextDelta { fragment, .. } = event {
                    *fragment = " \n\t".to_owned();
                }
            }
            Ok(events)
        }

        fn cancel(
            &mut self,
            attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            self.0.cancel(attempt_id)
        }
    }

    impl CancellableProviderPort for WhitespaceProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.0.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.0.set_tool_directory(tools)
        }
    }

    #[derive(Debug)]
    struct CommitObservation {
        turn_id: TurnId,
        goal: codepursuit_storage::SessionGoal,
        visible_texts: Vec<String>,
    }

    struct BoundedAdapter {
        sender: SyncSender<OwnerEvent<()>>,
        commits: Vec<CommitObservation>,
        goal_before_exit: Option<codepursuit_storage::SessionGoal>,
        ignored_turn_id: Option<TurnId>,
        problems: Vec<InterfaceProblem>,
    }

    impl OwnerAdapter for BoundedAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: (),
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<()>> {
            unreachable!("this probe does not send user input")
        }

        fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            let goal = runtime.goal().map_err(session_io_error)?;
            if let Some(turn) = runtime.projection().current_turn()
                && turn.terminal() == Some(TurnTerminalState::Committed)
                && self.ignored_turn_id.as_ref() != Some(turn.id())
                && !self.commits.iter().any(|seen| &seen.turn_id == turn.id())
            {
                let visible_texts = runtime
                    .product_view()
                    .items
                    .iter()
                    .filter_map(|item| match &item.content {
                        ProductViewContent::Assistant { turn_id, text, .. }
                            if turn_id == turn.id() =>
                        {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .collect();
                self.commits.push(CommitObservation {
                    turn_id: turn.id().clone(),
                    goal: goal
                        .clone()
                        .ok_or_else(|| io::Error::other("Goal is missing"))?,
                    visible_texts,
                });
            }
            let paused_after_commit = !self.commits.is_empty()
                && goal
                    .as_ref()
                    .is_some_and(|goal| goal.status == codepursuit_storage::GoalStatus::Paused);
            self.goal_before_exit = goal;
            Ok(if self.commits.len() >= 2 || paused_after_commit {
                OwnerControl::Exit
            } else {
                OwnerControl::Continue
            })
        }

        fn problem(
            &mut self,
            runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.goal_before_exit = runtime.goal().map_err(session_io_error)?;
            self.problems.push(problem.clone());
            match self.sender.try_send(OwnerEvent::Eof) {
                Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    Err(io::Error::other("Goal probe receiver closed"))
                }
            }
        }
    }

    fn serve_whitespace_goal_owner(
        runtime: &mut SessionRuntime,
        provider: &mut WhitespaceProvider,
        ignored_turn_id: Option<TurnId>,
        timeout: Duration,
    ) -> (io::Result<()>, BoundedAdapter, bool) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = BoundedAdapter {
            sender: sender.clone(),
            commits: Vec::new(),
            goal_before_exit: None,
            ignored_turn_id,
            problems: Vec::new(),
        };
        let timed_out = std::sync::atomic::AtomicBool::new(false);
        let owner_result = thread::scope(|scope| {
            let (stop_sender, stop_receiver) = mpsc::channel::<()>();
            let timeout_sender = sender.clone();
            let timed_out = &timed_out;
            scope.spawn(move || {
                if stop_receiver.recv_timeout(timeout) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                timed_out.store(true, Ordering::Relaxed);
                loop {
                    match timeout_sender.try_send(OwnerEvent::Eof) {
                        Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                        Err(TrySendError::Full(_)) => {
                            if stop_receiver.recv_timeout(Duration::from_millis(20))
                                != Err(RecvTimeoutError::Timeout)
                            {
                                break;
                            }
                        }
                    }
                }
            });
            let result = serve_owner(runtime, provider, &mut adapter, &sender, &receiver);
            let _ = stop_sender.send(());
            result
        });
        (owner_result, adapter, timed_out.load(Ordering::Relaxed))
    }

    fn whitespace_goal_provider() -> WhitespaceProvider {
        WhitespaceProvider(GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        })
    }

    fn reopen_whitespace_goal(
        directory: &std::path::Path,
        runtime: SessionRuntime,
    ) -> SessionRuntime {
        let session_id = runtime.projection().session_id().clone();
        let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
        let descriptor = runtime.current_descriptor().clone();
        drop(runtime);
        SessionRuntime::open(
            directory.join("runtime.db"),
            directory,
            session_id,
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap()
    }

    fn whitespace_goal_turns(runtime: &SessionRuntime) -> Vec<TurnId> {
        runtime
            .records()
            .iter()
            .flat_map(|record| record.ledger())
            .filter_map(|entry| match entry {
                codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: codepursuit_core::TurnInputSource::Goal,
                    ..
                } => Some(turn_id.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_whitespace_goal_paused(
        goal: &codepursuit_storage::SessionGoal,
        turn_id: &TurnId,
        known_tokens: u64,
    ) {
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(turn_id));
        assert_eq!(goal.known_tokens, known_tokens);
        assert_eq!(goal.unknown_requests, 0);
        let reason = goal.reason.as_deref().expect("the pause reason is saved");
        assert!(reason.contains("no visible answer"), "{reason}");
        assert!(reason.contains("resume explicitly"), "{reason}");
    }

    #[test]
    fn owner_does_not_continue_goal_after_whitespace_only_answer() {
        struct TestDirectory(Option<PathBuf>);

        impl Drop for TestDirectory {
            fn drop(&mut self) {
                if let Some(path) = &self.0 {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
        }

        let (directory, runtime) = compaction_runtime("goal-whitespace-answer");
        let mut directory = TestDirectory(Some(directory));
        let mut runtime = runtime;
        runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let mut provider = WhitespaceProvider(GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        });
        let (owner_result, adapter, timed_out) =
            serve_whitespace_goal_owner(&mut runtime, &mut provider, None, Duration::from_secs(30));

        let goal_turns = runtime
            .records()
            .iter()
            .flat_map(|record| record.ledger())
            .filter_map(|entry| match entry {
                codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: codepursuit_core::TurnInputSource::Goal,
                    ..
                } => Some(turn_id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let goal_after_owner_close = runtime.goal();
        let reopened = reopen_whitespace_goal(directory.0.as_ref().unwrap(), runtime);
        let goal_after_reopen = reopened.goal();
        drop(reopened);
        let cleanup = std::fs::remove_dir_all(directory.0.as_ref().unwrap());
        if cleanup.is_ok() {
            directory.0 = None;
        }
        eprintln!(
            "requests={}, goal_turns={goal_turns:?}, commits={:?}, goal_before_exit={:?}, goal_after_owner_close={goal_after_owner_close:?}, visible_problems={:?}, timed_out={}, owner_result={owner_result:?}",
            provider.0.requests,
            adapter.commits,
            adapter.goal_before_exit,
            adapter.problems,
            timed_out,
        );
        cleanup.expect("remove the Goal probe directory before checking results");
        owner_result.expect("serve the Goal probe");
        assert!(!timed_out, "Goal probe timed out");
        let first = adapter
            .commits
            .first()
            .expect("the first Goal Turn committed");
        assert_eq!(first.goal.token_budget, None);
        assert_eq!(first.goal.known_tokens, 6);
        assert_eq!(first.goal.unknown_requests, 0);
        assert_eq!(first.visible_texts, vec![" \n\t".to_owned()]);
        assert_eq!(goal_turns.first(), Some(&first.turn_id));
        assert!(provider.0.saw_goal_input);
        assert_eq!(
            provider.0.requests, 1,
            "blank Goal answer must not auto-dispatch again"
        );
        assert_eq!(
            goal_turns.len(),
            1,
            "blank Goal answer must not start another Goal Turn"
        );
        assert_eq!(adapter.commits.len(), 1);
        assert!(adapter.problems.is_empty());
        let paused = adapter
            .goal_before_exit
            .as_ref()
            .expect("the Goal paused before the owner exited");
        assert_whitespace_goal_paused(paused, &first.turn_id, 6);
        assert_eq!(goal_after_owner_close.unwrap().as_ref(), Some(paused));
        assert_eq!(goal_after_reopen.unwrap().as_ref(), Some(paused));
    }

    #[test]
    fn owner_whitespace_goal_reopens_and_resume_starts_only_one_new_turn() {
        use codepursuit_storage::GoalStatus;

        let (directory, created_runtime) = compaction_runtime("goal-whitespace-resume");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        let original_goal = runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let mut provider = whitespace_goal_provider();
        let (result, first_adapter, timed_out) =
            serve_whitespace_goal_owner(&mut runtime, &mut provider, None, Duration::from_secs(30));
        result.unwrap();
        assert!(!timed_out);
        assert!(first_adapter.problems.is_empty());
        assert_eq!(provider.0.requests, 1);
        assert_eq!(first_adapter.commits.len(), 1);
        let first_turn = runtime.projection().current_turn().unwrap().clone();
        assert_eq!(first_turn.terminal(), Some(TurnTerminalState::Committed));
        let first_pause = runtime.goal().unwrap().unwrap();
        assert_whitespace_goal_paused(&first_pause, first_turn.id(), 6);
        assert_eq!(first_adapter.goal_before_exit.as_ref(), Some(&first_pause));
        assert_eq!(first_pause.generation, original_goal.generation);
        assert_eq!(
            whitespace_goal_turns(&runtime),
            vec![first_turn.id().clone()]
        );
        let first_records = runtime.records().to_vec();

        let mut reopened = reopen_whitespace_goal(&directory, runtime);
        assert_eq!(reopened.goal().unwrap().as_ref(), Some(&first_pause));
        assert_eq!(reopened.records(), first_records.as_slice());
        assert_eq!(reopened.projection().current_turn(), Some(&first_turn));
        assert!(
            reopened
                .maybe_start_goal_turn_step(
                    CommandId::new("whitespace-reopen-command").unwrap(),
                    TurnId::new("whitespace-reopen-turn").unwrap(),
                )
                .unwrap()
                .is_none()
        );

        let mut resumed_provider = whitespace_goal_provider();
        let (result, idle_adapter, timed_out) = serve_whitespace_goal_owner(
            &mut reopened,
            &mut resumed_provider,
            Some(first_turn.id().clone()),
            Duration::from_millis(250),
        );
        result.unwrap();
        assert!(timed_out, "the paused owner remained idle until EOF");
        assert!(idle_adapter.problems.is_empty());
        assert!(idle_adapter.commits.is_empty());
        assert_eq!(resumed_provider.0.requests, 0);
        assert_eq!(reopened.goal().unwrap().as_ref(), Some(&first_pause));
        assert_eq!(reopened.records(), first_records.as_slice());

        let resumed = reopened.resume_goal().unwrap();
        assert_eq!(resumed.status, GoalStatus::Active);
        assert_eq!(resumed.generation, first_pause.generation);
        assert!(resumed.accepted_turn_id.is_none());
        assert!(resumed.reason.is_none());
        let (result, second_adapter, timed_out) = serve_whitespace_goal_owner(
            &mut reopened,
            &mut resumed_provider,
            Some(first_turn.id().clone()),
            Duration::from_secs(30),
        );
        result.unwrap();
        assert!(!timed_out);
        assert!(second_adapter.problems.is_empty());
        assert_eq!(resumed_provider.0.requests, 1);
        assert_eq!(second_adapter.commits.len(), 1);
        let second_turn = reopened.projection().current_turn().unwrap().clone();
        assert_ne!(second_turn.id(), first_turn.id());
        assert_eq!(second_turn.terminal(), Some(TurnTerminalState::Committed));
        let second_pause = reopened.goal().unwrap().unwrap();
        assert_whitespace_goal_paused(&second_pause, second_turn.id(), 12);
        assert_eq!(second_pause.generation, first_pause.generation);
        assert_eq!(
            second_adapter.goal_before_exit.as_ref(),
            Some(&second_pause)
        );
        assert_eq!(
            whitespace_goal_turns(&reopened),
            vec![first_turn.id().clone(), second_turn.id().clone()]
        );
        assert!(reopened.records().starts_with(&first_records));
        let assistant_texts = reopened
            .product_view()
            .items
            .into_iter()
            .filter_map(|item| match item.content {
                ProductViewContent::Assistant { turn_id, text, .. } => Some((turn_id, text)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            assistant_texts,
            vec![
                (first_turn.id().clone(), " \n\t".to_owned()),
                (second_turn.id().clone(), " \n\t".to_owned()),
            ]
        );
        let second_records = reopened.records().to_vec();
        let mut reopened_again = reopen_whitespace_goal(&directory, reopened);
        assert_eq!(reopened_again.goal().unwrap().as_ref(), Some(&second_pause));
        assert_eq!(reopened_again.records(), second_records.as_slice());
        assert_eq!(
            reopened_again.projection().current_turn(),
            Some(&second_turn)
        );
        let mut idle_provider = whitespace_goal_provider();
        let (result, idle_adapter, timed_out) = serve_whitespace_goal_owner(
            &mut reopened_again,
            &mut idle_provider,
            Some(second_turn.id().clone()),
            Duration::from_millis(250),
        );
        result.unwrap();
        assert!(timed_out, "the reopened owner remained idle until EOF");
        assert!(idle_adapter.problems.is_empty());
        assert_eq!(idle_provider.0.requests, 0);
        assert_eq!(reopened_again.goal().unwrap().as_ref(), Some(&second_pause));
        assert_eq!(reopened_again.records(), second_records.as_slice());
    }

    #[test]
    fn owner_whitespace_goal_pause_storage_error_stops_before_next_turn() {
        use codepursuit_storage::GoalStatus;

        let (directory, created_runtime) = compaction_runtime("goal-whitespace-pause-error");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        let original_goal = runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_whitespace_goal_pause
                 BEFORE UPDATE OF status ON session_goals
                 WHEN NEW.status = 'paused'
                 BEGIN SELECT RAISE(ABORT, 'forced whitespace goal pause failure'); END;",
            )
            .unwrap();
        drop(connection);

        let mut provider = whitespace_goal_provider();
        let (result, adapter, timed_out) =
            serve_whitespace_goal_owner(&mut runtime, &mut provider, None, Duration::from_secs(30));
        let error = result.expect_err("a failed durable pause must stop the owner");
        assert!(!timed_out);
        assert_eq!(error.kind(), io::ErrorKind::Other);
        let message = error.to_string();
        let primary_error = message
            .split_once("; owner cleanup failed: ")
            .map_or(message.as_str(), |(primary, _)| primary);
        assert!(
            primary_error.contains("forced whitespace goal pause failure"),
            "{error}"
        );
        assert!(adapter.problems.is_empty());
        assert_eq!(provider.0.requests, 1);
        assert_eq!(adapter.commits.len(), 1);
        let committed_turn = runtime.projection().current_turn().unwrap();
        assert_eq!(
            committed_turn.terminal(),
            Some(TurnTerminalState::Committed)
        );
        assert_eq!(
            whitespace_goal_turns(&runtime),
            vec![committed_turn.id().clone()]
        );
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.generation, original_goal.generation);
        assert!(goal.reason.is_none());
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(committed_turn.id()));
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
    }

    struct GoalResponseCapacityProvider {
        requests: usize,
        item_bytes: usize,
        item_count: usize,
    }

    impl ProviderPort for GoalResponseCapacityProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            assert_eq!(self.requests, 0, "a rejected response must not be resent");
            self.requests += 1;
            let attempt_id = request.attempt_id().clone();
            let mut events = completed_events(attempt_id.clone(), "x".repeat(self.item_bytes));
            let mut additional_ids = Vec::new();
            let mut additional_events = Vec::new();
            for index in 1..self.item_count {
                let id = AssistantItemId::new(format!("capacity-item-{index}")).unwrap();
                additional_events.extend([
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: id.clone(),
                    },
                    ProviderEvent::AssistantTextDelta {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: id.clone(),
                        fragment: "x".repeat(self.item_bytes),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: id.clone(),
                    },
                ]);
                additional_ids.push(id);
            }
            drop(events.splice(3..3, additional_events));
            let Some(ProviderEvent::AssistantProposalAccepted {
                assistant_item_ids, ..
            }) = events
                .iter_mut()
                .find(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
            else {
                panic!("the complete response accepts all items");
            };
            assistant_item_ids.extend(additional_ids);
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for GoalResponseCapacityProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[test]
    fn goal_response_capacity_rejection_settles_once_and_survives_reopen() {
        assert_goal_response_capacity_rejection_settles_once_and_survives_reopen(
            "goal-response-capacity",
            60_000,
            5,
            codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 300_000,
                limit_bytes: 262_144,
            },
        );
    }

    #[test]
    fn goal_assistant_text_capacity_rejection_settles_once_and_survives_reopen() {
        assert_goal_response_capacity_rejection_settles_once_and_survives_reopen(
            "goal-text-capacity",
            65_537,
            1,
            codepursuit_core::ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes: 65_537,
                limit_bytes: 65_536,
            },
        );
    }

    fn assert_goal_response_capacity_rejection_settles_once_and_survives_reopen(
        label: &str,
        item_bytes: usize,
        item_count: usize,
        expected_rejection: codepursuit_core::ResponseRejection,
    ) {
        let (directory, mut runtime) = compaction_runtime(label);
        let _cleanup = AutoContextRoot(directory.clone());
        runtime
            .set_goal("finish the bounded Goal", Some(100))
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
        let descriptor = runtime.current_descriptor().clone();
        let mut provider = GoalResponseCapacityProvider {
            requests: 0,
            item_bytes,
            item_count,
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: false,
            accept_user_input: false,
            problems: Vec::new(),
        };
        let step = runtime
            .start_goal_turn_step(
                CommandId::new("goal-capacity-command").unwrap(),
                TurnId::new("goal-capacity-turn").unwrap(),
            )
            .unwrap();
        assert!(matches!(&step, RuntimeStep::ProviderDispatch { .. }));
        assert!(
            !drive_dispatches(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
                step,
                Ok(OwnerControl::Continue),
            )
            .unwrap()
        );
        assert!(
            runtime
                .maybe_start_goal_turn_step(
                    CommandId::new("goal-capacity-must-not-start").unwrap(),
                    TurnId::new("goal-capacity-must-not-start").unwrap(),
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(provider.requests, 1);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 1);
        let attempt = &turn.attempts()[0];
        assert_eq!(
            attempt.outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::Completed)
        );
        assert!(attempt.transport_ended());
        assert_eq!(attempt.response_rejection(), Some(expected_rejection));
        assert_eq!(attempt.usage().len(), 1);
        assert_eq!(attempt.usage()[0].total_tokens(), Some(6));
        assert!(attempt.assistant_items().is_empty());
        assert!(attempt.tool_calls().is_empty());
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );
        let saved_records = runtime.records().to_vec();
        let saved_projection = runtime.projection().clone();
        let snapshot = crate::usage::snapshot(
            &session_id,
            runtime.projection().current_turn().map(|turn| turn.id()),
            runtime.records(),
        );
        drop(runtime);
        let reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(reopened.records(), saved_records.as_slice());
        assert_eq!(reopened.projection(), &saved_projection);
        assert_eq!(reopened.goal().unwrap().unwrap(), goal);
        assert_eq!(
            reopened
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );
        assert_eq!(
            crate::usage::snapshot(
                &session_id,
                reopened.projection().current_turn().map(|turn| turn.id()),
                reopened.records(),
            ),
            snapshot
        );
        assert_eq!(provider.requests, 1);
    }

    struct GoalPostPreflightProvider {
        attempts: Vec<ModelAttemptId>,
    }

    impl ProviderPort for GoalPostPreflightProvider {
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
            let compaction = context.fragments().last().is_some_and(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::Text(text)
                        if text.starts_with("Create a compact continuation summary")
                )
            });
            assert_eq!(compaction, self.attempts.len() == 1);
            assert!(
                self.attempts.len() < 2,
                "a rejected summary must not cause a third send"
            );
            self.attempts.push(attempt_id.clone());

            let mut events = completed_events(
                attempt_id.clone(),
                if compaction {
                    "s".repeat(32_768)
                } else {
                    "done".to_owned()
                },
            );
            if compaction {
                let second = AssistantItemId::new("goal-postflight-second-item").unwrap();
                drop(events.splice(
                    3..3,
                    [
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
                    ],
                ));
                let Some(ProviderEvent::AssistantProposalAccepted {
                    assistant_item_ids, ..
                }) = events
                    .iter_mut()
                    .find(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
                else {
                    panic!("compaction completion must accept both Assistant items");
                };
                assistant_item_ids.push(second);
            }
            let (input, output) = if compaction { (321, 12) } else { (4, 2) };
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
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for GoalPostPreflightProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[test]
    fn goal_post_preflight_rejection_settles_once_and_survives_reopen() {
        let (directory, created_runtime) = compaction_runtime("goal-postflight-usage");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        run_queued_inputs(
            &mut runtime,
            &mut ImmediateProvider,
            ["earlier work".to_owned()],
        );
        runtime
            .set_goal("finish the bounded Goal", Some(1000))
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
        let descriptor = runtime.current_descriptor().clone();
        let mut provider = GoalPostPreflightProvider {
            attempts: Vec::new(),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: false,
            accept_user_input: false,
            problems: Vec::new(),
        };
        let step = runtime
            .start_goal_turn_step(
                CommandId::new("goal-postflight-turn-command").unwrap(),
                TurnId::new("goal-postflight-turn").unwrap(),
            )
            .unwrap();
        assert!(matches!(&step, RuntimeStep::ProviderDispatch { .. }));
        assert!(
            !drive_dispatches(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
                step,
                Ok(OwnerControl::Continue),
            )
            .unwrap()
        );
        assert_eq!(provider.attempts.len(), 1);
        assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 6);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );

        let step = runtime
            .compact_context_step(CommandId::new("goal-postflight-compact").unwrap(), None)
            .unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = &step else {
            panic!("the explicit summary must dispatch");
        };
        let compaction_attempt = attempt_id.clone();
        let records_before = runtime.records().len();
        assert!(
            !drive_dispatches(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
                step,
                Ok(OwnerControl::Continue),
            )
            .unwrap()
        );

        assert_eq!(provider.attempts.len(), 2);
        assert_eq!(provider.attempts[1], compaction_attempt);
        assert_eq!(adapter.problems.len(), 1);
        assert!(adapter.problems[0].contains("65538 bytes"));
        assert!(adapter.problems[0].contains("65536"));
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 339);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );
        let rejected = runtime.records()[records_before..]
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter_map(|record| match record.event() {
                codepursuit_core::ReducerEvent::FailedContextCompactionRecorded {
                    attempt_id,
                    usage,
                    ..
                } if attempt_id == &compaction_attempt => Some(usage),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].len(), 1);
        assert_eq!(rejected[0][0].total_tokens(), Some(333));
        assert_eq!(
            runtime.product_view().last_context.unwrap().usage[0].total_tokens,
            Some(333)
        );
        let snapshot = crate::usage::snapshot(
            &session_id,
            runtime.projection().current_turn().map(|turn| turn.id()),
            runtime.records(),
        );
        assert!(snapshot.sections().iter().any(|section| {
            section.title == "Compaction usage"
                && section
                    .rows
                    .iter()
                    .any(|row| row.label == "Total" && row.value == "333 tokens (1/1 attempts)")
        }));
        assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 339);
        let saved_records = runtime.records().to_vec();
        drop(runtime);

        let reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(reopened.records(), saved_records.as_slice());
        assert_eq!(
            crate::usage::snapshot(
                &session_id,
                reopened.projection().current_turn().map(|turn| turn.id()),
                reopened.records(),
            ),
            snapshot
        );
        assert_eq!(reopened.goal().unwrap().unwrap(), goal);
        assert_eq!(
            reopened
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );
        assert_eq!(reopened.goal().unwrap().unwrap().known_tokens, 339);
        assert_eq!(provider.attempts.len(), 2);
    }

    #[test]
    fn completed_goal_report_repeat_is_rejected_before_second_effect_and_turn_finishes() {
        let (directory, mut runtime) = compaction_runtime("goal-repeat-complete-report");
        runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: true,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: false,
            problems: Vec::new(),
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(provider.requests, 3);
        assert!(provider.saw_goal_input);
        assert!(provider.saw_report_rejection);
        assert!(adapter.problems.is_empty());
        assert_eq!(goal.generation, 1);
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Complete);
        assert_eq!(goal.reason.as_deref(), Some("the Goal work is complete"));
        assert_eq!(goal.known_tokens, 18);
        assert_eq!(goal.unknown_requests, 0);

        let ledger = runtime
            .records()
            .iter()
            .flat_map(|record| record.ledger())
            .collect::<Vec<_>>();
        assert_eq!(
            ledger
                .iter()
                .filter(|entry| matches!(
                    entry,
                    codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                        source: codepursuit_core::TurnInputSource::Goal,
                        ..
                    }
                ))
                .count(),
            1,
            "the rejection must not start another Goal Turn"
        );
        assert_eq!(
            ledger
                .iter()
                .filter(|entry| matches!(
                    entry,
                    codepursuit_core::SemanticLedgerEntry::CanonicalToolIntentRecorded {
                        proposal,
                        ..
                    } if proposal.name() == codepursuit_core::GOAL_REPORT_OPERATION
                ))
                .count(),
            1,
            "only the first report may create an effect intent"
        );
        let report_rejection = ledger.iter().find_map(|entry| match entry {
            codepursuit_core::SemanticLedgerEntry::ToolProposalRejected {
                proposal,
                message,
                ..
            } if proposal.name() == codepursuit_core::GOAL_REPORT_OPERATION => Some(message),
            _ => None,
        });
        let report_rejection = report_rejection.expect("the repeated report must be rejected");
        assert!(report_rejection.contains("cannot be resumed"));
        assert!(report_rejection.contains("finish the current response"));

        let view = runtime.product_view();
        let executed_reports = view
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ProductViewContent::Tool(tool)
                    if tool.operation == codepursuit_core::GOAL_REPORT_OPERATION =>
                {
                    Some(tool)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(executed_reports.len(), 1);
        assert_eq!(executed_reports[0].effects.len(), 1);
        assert!(matches!(
            &executed_reports[0].outcome,
            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
                if effect.outcome == EffectOutcome::Applied
        ));
        assert!(view.items.iter().any(|item| matches!(
            &item.content,
            ProductViewContent::Assistant { text, .. }
                if text == "The Session Goal is complete, and this response explains the result."
        )));
        assert!(
            runtime
                .projection()
                .current_turn()
                .is_some_and(|turn| turn.terminal() == Some(TurnTerminalState::Committed))
        );

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn completed_goal_turn_rejects_new_background_launches_but_meters_final_parent_send() {
        let (directory, mut runtime) =
            compaction_runtime_with_policy("goal-terminal-background", BuiltinToolPolicy::Coding);
        let child_factory_calls = Arc::new(AtomicU64::new(0));
        let child_factory = Arc::clone(&child_factory_calls);
        let registry = Arc::new(crate::research::ResearchRegistry::new(
            runtime.workspace_handle(),
            directory.join("research"),
            runtime.projection().session_id().clone(),
            runtime.current_descriptor().clone(),
            WorkspaceInstructionPolicy::Disabled,
            move |_, _, _, _| {
                child_factory.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(GoalProbeProvider {
                    requests: 0,
                    saw_goal_input: false,
                    saw_user_input: false,
                    repeat_goal_report: false,
                    saw_report_rejection: false,
                    usage: Some((1, 1)),
                })
                    as Box<dyn crate::research::ChildProvider>)
            },
        ));
        runtime.attach_research_registry(registry);
        runtime
            .set_goal("finish the task and explain the evidence", Some(100))
            .unwrap();

        let mut provider = TerminalEffectsProvider { requests: 0 };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: false,
            problems: Vec::new(),
        };
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(provider.requests, 5);
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Complete);
        assert_eq!(goal.known_tokens, 10);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(child_factory_calls.load(Ordering::Relaxed), 0);
        assert!(runtime.background_process_tasks().unwrap().is_empty());
        assert!(runtime.background_research_tasks().unwrap().is_empty());
        assert_verification_rejected_before_task(
            &runtime.product_view(),
            "terminal-goal-verification",
            "goal_terminal",
        );
        assert!(
            runtime
                .projection()
                .current_turn()
                .is_some_and(|turn| turn.terminal() == Some(TurnTerminalState::Committed))
        );

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn assert_verification_rejected_before_task(
        view: &crate::ProductView,
        call_id: &str,
        error: &str,
    ) {
        let tool = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                ProductViewContent::Tool(tool) if tool.tool_call_id.as_str() == call_id => {
                    Some(tool)
                }
                _ => None,
            })
            .expect("the owner recorded the verification call");
        assert_eq!(tool.operation, VERIFICATION_RUN_OPERATION);
        let result = launch_result(tool, EffectOutcome::Failed);
        assert_eq!(result["error"], error);
        assert_eq!(result["termination"], "not_started");
        assert_eq!(result["ready"], false);
        assert!(result.get("task_id").is_none());
    }

    fn launch_result(tool: &crate::view::ToolView, outcome: EffectOutcome) -> serde_json::Value {
        let Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
            panic!(
                "expected an observed launch effect for {}",
                tool.tool_call_id.as_str()
            );
        };
        assert_eq!(effect.outcome, outcome);
        let ToolResultContent::Json(json) = effect.result.as_ref().unwrap().content() else {
            panic!("expected a JSON launch result");
        };
        let result: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(result["operation"], tool.operation);
        assert!(result.get("conclusion").is_none());
        result
    }

    #[test]
    fn status_wait_publishes_settled_task_in_first_post_effect_snapshot() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        struct SnapshotAdapter {
            release: std::path::PathBuf,
            task_id: String,
            first_snapshot: Option<Sender<(String, String, serde_json::Value)>>,
        }

        impl OwnerAdapter for SnapshotAdapter {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn action(
                &mut self,
                _input: (),
                _runtime: &mut SessionRuntime,
            ) -> io::Result<OwnerAction<()>> {
                std::fs::write(&self.release, b"release")?;
                Ok(OwnerAction::Ignore)
            }

            fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
                Ok(())
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _cursor: EventSequence,
            ) -> io::Result<OwnerControl> {
                let Some(sender) = self.first_snapshot.as_ref() else {
                    return Ok(OwnerControl::Continue);
                };
                let view = runtime.product_view();
                let result = view.items.iter().find_map(|item| {
                    let ProductViewContent::Tool(tool) = &item.content else {
                        return None;
                    };
                    if tool.tool_call_id.as_str() != "status-wait-call" {
                        return None;
                    }
                    let Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect)) =
                        &tool.outcome
                    else {
                        return None;
                    };
                    let ToolResultContent::Json(json) = effect.result.as_ref()?.content() else {
                        return None;
                    };
                    let result: serde_json::Value = serde_json::from_str(json).ok()?;
                    (result["complete"] == true).then_some(result)
                });
                if let Some(result) = result {
                    let state = view
                        .background_tasks
                        .iter()
                        .find(|task| task.task_id == self.task_id)
                        .expect("the task is present in the product view")
                        .state
                        .clone();
                    let snapshot = crate::interface::snapshot_jsonl_with_background_tasks(
                        runtime.projection(),
                        runtime.cursor(),
                        runtime.background_process_task_snapshots(),
                    )
                    .map_err(io::Error::other)?;
                    sender
                        .send((snapshot, state, result))
                        .map_err(io::Error::other)?;
                    self.first_snapshot = None;
                }
                Ok(OwnerControl::Continue)
            }

            fn problem(
                &mut self,
                _runtime: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                Err(io::Error::other(problem.message.clone()))
            }
        }

        struct HoldingProvider {
            started: Sender<()>,
            release: Receiver<()>,
        }

        impl ProviderPort for HoldingProvider {
            fn send(
                &mut self,
                request: ProviderRequest,
            ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
                let attempt_id = request.attempt_id().clone();
                self.started
                    .send(())
                    .map_err(|error| RuntimePortError::new(error.to_string()))?;
                self.release
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|error| RuntimePortError::new(error.to_string()))?;
                Ok(completed_events(attempt_id, "done".to_owned()))
            }

            fn cancel(
                &mut self,
                _attempt_id: &ModelAttemptId,
            ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
                Ok(ProviderCancellationOutcome::LocalTransportAborted)
            }
        }

        impl CancellableProviderPort for HoldingProvider {
            type Cancellation = NoopCancellation;

            fn prepare_dispatch(&mut self) -> Self::Cancellation {
                NoopCancellation
            }
        }

        let (directory, runtime) =
            compaction_runtime_with_policy("status-wait-snapshot", BuiltinToolPolicy::Coding);
        let _cleanup = Cleanup(directory.clone());
        let mut runtime = runtime;
        let workspace = runtime.workspace_handle();
        let launch_attempt = ModelAttemptId::new("status-wait-launch-attempt").unwrap();
        let launch = crate::tools::BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &launch_attempt,
                ToolCallId::new("status-wait-launch").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/sh","-c","printf x >> starts; while [ ! -f release ]; do /bin/sleep 0.01; done; exit 7"],"timeout_ms":15000,"background":true}"#,
            )
            .unwrap();
        let task_id = runtime
            .prepare_background_process_task(
                &TurnId::new("status-wait-launch-turn").unwrap(),
                &launch_attempt,
                &launch,
                launch.effects()[0].effect_id(),
            )
            .unwrap()
            .unwrap();
        let launcher = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(runtime.background_registry_handle(), Some(task_id.clone()));
        assert_eq!(
            launcher.execute_intent(&launch).unwrap().outcome(),
            EffectOutcome::Applied
        );
        runtime
            .mark_background_process_task_ready(&task_id)
            .unwrap();

        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("status-wait-command").unwrap(),
                TurnId::new("status-wait-turn").unwrap(),
                "wait for the running check".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the test Turn should dispatch to the Provider");
        };
        let step = runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(terminal_tool_events(
                    attempt_id,
                    "status-wait-call",
                    PROCESS_TASK_STATUS_OPERATION,
                    json!({"task_id": task_id, "wait_ms": 5000}),
                )),
            )
            .unwrap();
        assert!(matches!(step, RuntimeStep::EffectDispatch(_)));

        let (snapshot_sender, snapshot_receiver) = mpsc::channel();
        let (started_sender, started_receiver) = mpsc::channel();
        let (provider_release, provider_wait) = mpsc::channel();
        let mut adapter = SnapshotAdapter {
            release: directory.join("release"),
            task_id: task_id.clone(),
            first_snapshot: Some(snapshot_sender),
        };
        let mut provider = HoldingProvider {
            started: started_sender,
            release: provider_wait,
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        // This input is consumed only after the status effect enters its owner loop.
        sender.send(OwnerEvent::Input(())).unwrap();
        let observer = thread::spawn(move || {
            let started = started_receiver.recv_timeout(Duration::from_secs(10));
            let snapshot = snapshot_receiver.recv_timeout(Duration::from_secs(2));
            let _ = provider_release.send(());
            (started, snapshot)
        });
        drive_dispatches(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
            step,
            Ok(OwnerControl::Continue),
        )
        .unwrap();
        let (started, captured) = observer.join().unwrap();
        started.expect("the next Provider request must be held open");
        let (snapshot, product_state, result) =
            captured.expect("the first status-result snapshot must be emitted");
        assert_eq!(result["state"], "exited");
        assert_eq!(result["exit_code"], 7);
        assert_eq!(product_state, "exited");
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
        let task = snapshot["payload"]["background_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["task_id"] == task_id)
            .unwrap();
        assert_eq!(task["state"], "exited");
        let terminal: serde_json::Value =
            serde_json::from_str(task["terminal_json"].as_str().unwrap()).unwrap();
        assert_eq!(terminal["exit_code"], 7);
        assert_eq!(std::fs::read(directory.join("starts")).unwrap(), b"x");
    }

    fn launch_boundary_verification(runtime: &mut SessionRuntime) -> String {
        let workspace = runtime.workspace_handle();
        let launch_attempt = ModelAttemptId::new("boundary-launch-attempt").unwrap();
        let launch = crate::tools::BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &launch_attempt,
                ToolCallId::new("boundary-launch").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/sh","-c","while [ ! -f release-background ]; do /bin/sleep 0.01; done; exit 7"],"timeout_ms":15000,"background":true}"#,
            ).unwrap();
        let task_id = runtime
            .prepare_background_process_task(
                &TurnId::new("boundary-launch-turn").unwrap(),
                &launch_attempt,
                &launch,
                launch.effects()[0].effect_id(),
            )
            .unwrap()
            .unwrap();
        let launcher = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(runtime.background_registry_handle(), Some(task_id.clone()));
        assert_eq!(
            launcher.execute_intent(&launch).unwrap().outcome(),
            EffectOutcome::Applied
        );
        runtime
            .mark_background_process_task_ready(&task_id)
            .unwrap();
        task_id
    }

    #[test]
    fn idle_ignored_input_preserves_background_task_settlement() {
        struct IdleAdapter {
            task_id: String,
            release: PathBuf,
            ignored: bool,
            invalidated: bool,
            reported_exit: Option<i64>,
        }

        impl OwnerAdapter for IdleAdapter {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn queued_follow_up(
                &mut self,
                runtime: &SessionRuntime,
            ) -> io::Result<Option<OwnerAction<()>>> {
                if !self.ignored {
                    // Between the loop's first reconciliation and the queued input.
                    let registry = runtime.background_registry_handle();
                    assert_eq!(registry.is_complete(&self.task_id), Some(false));
                    std::fs::write(&self.release, b"release")?;
                    registry.wait_for_completion(
                        &self.task_id,
                        Duration::from_secs(5),
                        &ProcessCancellation::default(),
                    );
                    assert_eq!(registry.is_complete(&self.task_id), Some(true));
                }
                Ok(None)
            }

            fn background_tasks_changed(&mut self) {
                self.invalidated = true;
            }

            fn action(
                &mut self,
                _: (),
                runtime: &mut SessionRuntime,
            ) -> io::Result<OwnerAction<()>> {
                assert!(!runtime.has_live_background_supervisors());
                assert!(self.invalidated, "query could still read the running task");
                self.ignored = true;
                Ok(OwnerAction::Ignore)
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                assert!(self.ignored);
                let view = runtime.product_view();
                let task = view
                    .background_tasks
                    .iter()
                    .find(|t| t.task_id == self.task_id)
                    .unwrap();
                assert_eq!(task.state, "exited");
                let terminal: serde_json::Value =
                    serde_json::from_str(task.terminal_json.as_deref().unwrap()).unwrap();
                self.reported_exit = terminal["exit_code"].as_i64();
                Ok(OwnerControl::Exit)
            }

            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn accepted(&mut self, _: &()) -> io::Result<()> {
                unreachable!("the idle input is ignored")
            }

            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                Err(io::Error::other(problem.message.clone()))
            }
        }

        let root = tempfile::tempdir().unwrap();
        let mut runtime = compaction_runtime_in(root.path(), BuiltinToolPolicy::Coding);
        let mut adapter = IdleAdapter {
            task_id: launch_boundary_verification(&mut runtime),
            release: root.path().join("release-background"),
            ignored: false,
            invalidated: false,
            reported_exit: None,
        };
        // EOF bounds the failure path if the owner loses the only terminal update.
        let (sender, receiver) = mpsc::sync_channel(2);
        sender.try_send(OwnerEvent::Input(())).unwrap();
        sender.try_send(OwnerEvent::Eof).unwrap();
        serve_owner(
            &mut runtime,
            &mut OwnerCleanupProvider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert!(adapter.ignored);
        assert_eq!(adapter.reported_exit, Some(7), "lost the last task's exit");
        assert!(
            matches!(receiver.try_recv(), Ok(OwnerEvent::Eof)),
            "owner consumed EOF after the adapter requested exit"
        );
    }

    fn exercise_owner_background_boundary(broken_pipe: bool, provider_only: bool) {
        use std::time::Instant;

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        struct TwoToolProvider {
            task_id: String,
            second_command: &'static str,
            provider_only: bool,
            requests: usize,
        }

        impl ProviderPort for TwoToolProvider {
            fn send(
                &mut self,
                request: ProviderRequest,
            ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
                let attempt_id = request.attempt_id().clone();
                self.requests += 1;
                if self.requests > 1 {
                    return Ok(completed_events(attempt_id, "done".to_owned()));
                }
                let mut events = terminal_tool_events(
                    attempt_id.clone(),
                    "boundary-first",
                    PROCESS_TASK_STATUS_OPERATION,
                    json!({"task_id": self.task_id, "wait_ms": 0}),
                );
                if self.provider_only {
                    return Ok(events);
                }
                let second = ToolCallId::new("boundary-second").unwrap();
                let position = events
                    .iter()
                    .position(|event| {
                        matches!(event, ProviderEvent::AssistantProposalAccepted { .. })
                    })
                    .unwrap();
                events.splice(
                    position..position,
                    [
                        ProviderEvent::ToolCallStarted {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: second.clone(),
                            name: VERIFICATION_RUN_OPERATION.to_owned(),
                        },
                        ProviderEvent::ToolCallFinalized {
                            attempt_id,
                            tool_call_id: second.clone(),
                            arguments: json!({
                                "argv": ["/bin/sh", "-c", self.second_command],
                                "timeout_ms": 15000,
                            })
                            .to_string(),
                        },
                    ],
                );
                let ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. } =
                    &mut events[position + 2]
                else {
                    unreachable!();
                };
                tool_call_ids.push(second);
                Ok(events)
            }

            fn cancel(
                &mut self,
                _attempt_id: &ModelAttemptId,
            ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
                Ok(ProviderCancellationOutcome::LocalTransportAborted)
            }
        }

        impl CancellableProviderPort for TwoToolProvider {
            type Cancellation = NoopCancellation;
            fn prepare_dispatch(&mut self) -> Self::Cancellation {
                NoopCancellation
            }
        }

        type Frame = (String, Option<String>);
        struct BoundaryAdapter {
            task_id: String,
            release: std::path::PathBuf,
            frames: Arc<Mutex<Vec<Frame>>>,
            submitted: bool,
            released: bool,
            exit_on_settlement: bool,
            broken_pipe: bool,
        }

        impl OwnerAdapter for BoundaryAdapter {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }
            fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }
            fn action(
                &mut self,
                _input: (),
                _runtime: &mut SessionRuntime,
            ) -> io::Result<OwnerAction<()>> {
                Ok(OwnerAction::Exit)
            }
            fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
                self.submitted = true;
                Ok(())
            }
            fn queued_follow_up(
                &mut self,
                runtime: &SessionRuntime,
            ) -> io::Result<Option<OwnerAction<()>>> {
                if self.submitted {
                    return Ok(None);
                }
                Ok(Some(OwnerAction::Command {
                    command: RuntimeCommand::StartTurn {
                        command_id: CommandId::new("boundary-command").unwrap(),
                        expected_revision: runtime.projection().revision(),
                        turn_id: TurnId::new("boundary-turn").unwrap(),
                        input: "observe the task between tools".to_owned(),
                        attachments: Vec::new(),
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                }))
            }
            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _cursor: EventSequence,
            ) -> io::Result<OwnerControl> {
                let view = runtime.product_view();
                let task = view
                    .background_tasks
                    .iter()
                    .find(|task| task.task_id == self.task_id)
                    .expect("the active task is present in the owner view");
                self.frames
                    .lock()
                    .unwrap()
                    .push((task.state.clone(), task.terminal_json.clone()));
                let first_completed = view.items.iter().any(|item| {
                    matches!(&item.content, ProductViewContent::Tool(tool)
                        if tool.tool_call_id.as_str() == "boundary-first" && tool.outcome.is_some())
                });
                if first_completed && !self.released {
                    assert_eq!(task.state, "running");
                    std::fs::write(&self.release, b"release")?;
                    let registry = runtime.background_registry_handle();
                    registry.wait_for_completion(
                        &self.task_id,
                        Duration::from_secs(5),
                        &ProcessCancellation::default(),
                    );
                    if registry.is_complete(&self.task_id) != Some(true) {
                        return Err(io::Error::other(
                            "background task did not exit at the tool boundary",
                        ));
                    }
                    self.released = true;
                }
                if self.broken_pipe && self.released && task.state == "exited" {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "boundary adapter disconnected",
                    ));
                }
                Ok(
                    if self.exit_on_settlement && self.released && task.state == "exited"
                        || runtime
                            .projection()
                            .current_turn()
                            .and_then(|turn| turn.terminal())
                            == Some(TurnTerminalState::Committed)
                    {
                        OwnerControl::Exit
                    } else {
                        OwnerControl::Continue
                    },
                )
            }
            fn problem(
                &mut self,
                _runtime: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                Err(io::Error::other(problem.message.clone()))
            }
        }

        for exit_on_settlement in [false, true] {
            if (broken_pipe || provider_only) && !exit_on_settlement {
                continue;
            }
            let (directory, mut runtime) = compaction_runtime_with_policy(
                "boundary-background-refresh",
                BuiltinToolPolicy::Coding,
            );
            let _cleanup = Cleanup(directory.clone());
            let task_id = launch_boundary_verification(&mut runtime);

            let frames = Arc::new(Mutex::new(Vec::new()));
            let observer = (!exit_on_settlement).then(|| {
                let directory = directory.clone();
                let frames = Arc::clone(&frames);
                thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !directory.join("second-started").exists() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(10));
                    }
                    let started = directory.join("second-started").exists();
                    let observed = frames.lock().unwrap().clone();
                    std::fs::write(directory.join("release-second"), b"release").unwrap();
                    (started, observed)
                })
            });
            let mut provider = TwoToolProvider {
                task_id: task_id.clone(),
                second_command: if exit_on_settlement {
                    "printf started > second-started"
                } else {
                    "printf started > second-started; while [ ! -f release-second ]; do /bin/sleep 0.01; done"
                },
                provider_only,
                requests: 0,
            };
            let mut adapter = BoundaryAdapter {
                task_id,
                release: directory.join("release-background"),
                frames,
                submitted: false,
                released: false,
                exit_on_settlement,
                broken_pipe,
            };
            let (sender, receiver) = mpsc::sync_channel(1);
            let result = serve_owner(
                &mut runtime,
                &mut provider,
                &mut adapter,
                &sender,
                &receiver,
            );
            let observed = observer.map(|observer| observer.join().unwrap());
            if broken_pipe {
                let error = result.expect_err("the adapter's BrokenPipe must be returned");
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(error.to_string(), "boundary adapter disconnected");
            } else {
                result.unwrap();
            }
            assert!(
                adapter.released,
                "the first tool must finish before the task exits"
            );
            if exit_on_settlement {
                assert!(
                    !directory.join("second-started").exists(),
                    "Exit must stop the next tool"
                );
                assert_eq!(provider.requests, 1, "no further provider request is sent");

                if provider_only {
                    #[derive(Debug, PartialEq, Eq)]
                    struct AttemptObservation {
                        transport_ended: bool,
                        outcome: Option<codepursuit_core::ModelAttemptOutcome>,
                        cause: Option<codepursuit_core::ProviderTerminalCause>,
                    }

                    #[derive(Debug, PartialEq, Eq)]
                    struct ProviderObservation {
                        terminal: Option<TurnTerminalState>,
                        attempts: Vec<AttemptObservation>,
                    }

                    fn provider_state(runtime: &SessionRuntime) -> ProviderObservation {
                        let turn = runtime.projection().current_turn().unwrap();
                        let attempts = turn
                            .attempts()
                            .iter()
                            .map(|attempt| AttemptObservation {
                                transport_ended: attempt.transport_ended(),
                                outcome: attempt.outcome(),
                                cause: attempt
                                    .terminal_detail()
                                    .and_then(|terminal| terminal.cause())
                                    .cloned(),
                            })
                            .collect();
                        ProviderObservation {
                            terminal: turn.terminal(),
                            attempts,
                        }
                    }

                    let before_close = provider_state(&runtime);
                    let descriptor = runtime.current_descriptor().clone();
                    let session_id = runtime.projection().session_id().clone();
                    drop(runtime);
                    let mut reopened = SessionRuntime::open(
                        directory.join("runtime.db"),
                        &directory,
                        session_id,
                        WorkspaceId::new("owner-compaction-workspace").unwrap(),
                        &descriptor,
                        BuiltinToolPolicy::Coding,
                        SessionApproval::AllowOnce,
                        WorkspaceInstructionPolicy::Disabled,
                    )
                    .unwrap();
                    let after_open = provider_state(&reopened);
                    let recovery = reopened.recover_step();
                    let after_recovery = provider_state(&reopened);
                    drop(reopened);
                    assert_eq!(
                        before_close.terminal,
                        Some(TurnTerminalState::Interrupted),
                        "unsent Provider must leave an interrupted Turn; before={before_close:?}, opened={after_open:?}, recovery={recovery:?}, recovered={after_recovery:?}"
                    );
                    assert_eq!(before_close.attempts.len(), 2);
                    assert_eq!(
                        before_close.attempts.last().unwrap(),
                        &AttemptObservation {
                            transport_ended: false,
                            outcome: Some(codepursuit_core::ModelAttemptOutcome::Cancelled),
                            cause: Some(codepursuit_core::ProviderTerminalCause::NotDispatched),
                        },
                        "the unsent attempt records a local cancellation without a transport end"
                    );
                    assert!(!before_close.attempts.iter().any(|attempt| matches!(
                        &attempt.cause,
                        Some(
                            codepursuit_core::ProviderTerminalCause::ProviderConfirmedCancellation
                        )
                    )));
                    assert_eq!(after_open, before_close);
                    assert_eq!(after_recovery, before_close);
                    continue;
                }

                fn effect_state(
                    runtime: &SessionRuntime,
                ) -> (
                    Option<TurnTerminalState>,
                    codepursuit_core::ToolEffectPhase,
                    Option<codepursuit_protocol::CanonicalToolOutcome>,
                ) {
                    let turn = runtime.projection().current_turn().unwrap();
                    let call = turn
                        .attempts()
                        .iter()
                        .flat_map(|attempt| attempt.tool_calls())
                        .find(|call| call.tool_call_id().as_str() == "boundary-second")
                        .expect("the next tool is already recorded");
                    (
                        turn.terminal(),
                        call.effects()
                            .last()
                            .expect("the effect was started")
                            .phase(),
                        call.committed_outcome().cloned(),
                    )
                }

                let before_close = effect_state(&runtime);
                let descriptor = runtime.current_descriptor().clone();
                let session_id = runtime.projection().session_id().clone();
                drop(runtime);
                let mut reopened = SessionRuntime::open(
                    directory.join("runtime.db"),
                    &directory,
                    session_id,
                    WorkspaceId::new("owner-compaction-workspace").unwrap(),
                    &descriptor,
                    BuiltinToolPolicy::Coding,
                    SessionApproval::AllowOnce,
                    WorkspaceInstructionPolicy::Disabled,
                )
                .unwrap();
                let after_open = effect_state(&reopened);
                let recovery = reopened.recover_step();
                let after_recovery = effect_state(&reopened);
                drop(reopened);
                let expected_phase =
                    codepursuit_core::ToolEffectPhase::OutcomeRecorded(EffectOutcome::Cancelled);
                assert_eq!(
                    before_close.1, expected_phase,
                    "not-dispatched effect must be settled before close; before={before_close:?}, opened={after_open:?}, recovery={recovery:?}, recovered={after_recovery:?}"
                );
                assert_eq!(before_close.0, Some(TurnTerminalState::Interrupted));
                assert!(matches!(
                    &before_close.2,
                    Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
                        if effect.outcome == EffectOutcome::Cancelled
                ));
                assert_eq!(after_open, before_close);
                assert_eq!(after_recovery, before_close);
                assert!(
                    !directory.join("second-started").exists(),
                    "reopening and recovery must not execute the next tool"
                );
            } else {
                let (started, frames) = observed.unwrap();
                assert!(
                    started,
                    "the second tool must be blocked while the view is inspected"
                );
                let (state, terminal) = frames.last().expect("the adapter received a view");
                assert_eq!(
                    state, "exited",
                    "the latest view while the second tool is blocked"
                );
                let terminal: serde_json::Value =
                    serde_json::from_str(terminal.as_deref().unwrap()).unwrap();
                assert_eq!(terminal["exit_code"], 7);
            }
        }
    }

    #[test]
    fn owner_refreshes_settled_background_task_between_tools() {
        exercise_owner_background_boundary(false, false);
    }

    #[test]
    fn owner_settles_unstarted_next_tool_after_refresh_broken_pipe() {
        exercise_owner_background_boundary(true, false);
    }

    #[test]
    fn owner_preserves_unsent_provider_after_refresh_exit() {
        exercise_owner_background_boundary(false, true);
    }

    #[test]
    fn owner_preserves_unsent_provider_after_refresh_broken_pipe() {
        exercise_owner_background_boundary(true, true);
    }

    #[test]
    fn owner_background_verification_records_files_at_supervisor_exit_before_reconcile() {
        use crate::changes::{
            VerificationFileComparison, VerificationFileObservation,
            VerificationFileVersionRelation, compare_verification_files, recorded_verifications,
        };
        use codepursuit_core::WorkspaceRelativePathV1;
        use codepursuit_protocol::ToolOutputStream;
        use codepursuit_storage::SqliteRuntimeJournal;

        const WORKSPACE: &str = "owner-compaction-workspace";
        const CALL: &str = "background-version-check";
        const PRICE_A: &str =
            "def total_cents(unit_cents, quantity):\n    return unit_cents * quantity\n";
        const PRICE_B: &str =
            "def total_cents(unit_cents, quantity):\n    return unit_cents * (quantity - 1)\n";
        const TEST_PRICE: &str = "import unittest\nfrom price import total_cents\nclass PriceTest(unittest.TestCase):\n    def test_total(self): self.assertEqual(total_cents(125, 3), 375)\n";
        const EXPECTED_STDOUT: &[u8] = b"checked A: 375\n";

        struct VerificationProvider {
            requests: usize,
        }

        impl ProviderPort for VerificationProvider {
            fn send(
                &mut self,
                request: ProviderRequest,
            ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
                let attempt_id = request.attempt_id().clone();
                self.requests += 1;
                if self.requests != 1 {
                    return Ok(completed_events(attempt_id, "check started".to_owned()));
                }
                Ok(terminal_tool_events(
                    attempt_id,
                    CALL,
                    VERIFICATION_RUN_OPERATION,
                    json!({
                        "argv": ["/bin/sh", "-c", "printf x >> starts; /usr/bin/python3 -B -m unittest -v test_price || exit $?; printf 'checked A: 375\\n'; while [ ! -f release ]; do /bin/sleep 0.01; done"],
                        "workspace_ids": [WORKSPACE],
                        "cwd_workspace_id": WORKSPACE,
                        "filesystem_scope": "workspace",
                        "network_scope": "denied",
                        "timeout_ms": 60000,
                        "background": true,
                        "baseline_files": [
                            {"workspace_id": WORKSPACE, "path": "price.py"},
                            {"workspace_id": WORKSPACE, "path": "test_price.py"}
                        ]
                    }),
                ))
            }

            fn cancel(
                &mut self,
                _attempt_id: &ModelAttemptId,
            ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
                Ok(ProviderCancellationOutcome::LocalTransportAborted)
            }
        }

        impl CancellableProviderPort for VerificationProvider {
            type Cancellation = NoopCancellation;

            fn prepare_dispatch(&mut self) -> Self::Cancellation {
                NoopCancellation
            }
        }

        struct VersionBoundaryAdapter {
            directory: PathBuf,
            submitted: bool,
            task_id: Option<String>,
        }

        impl OwnerAdapter for VersionBoundaryAdapter {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn action(
                &mut self,
                _input: (),
                _runtime: &mut SessionRuntime,
            ) -> io::Result<OwnerAction<()>> {
                Ok(OwnerAction::Ignore)
            }

            fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
                self.submitted = true;
                Ok(())
            }

            fn queued_follow_up(
                &mut self,
                runtime: &SessionRuntime,
            ) -> io::Result<Option<OwnerAction<()>>> {
                if self.submitted {
                    return Ok(None);
                }
                Ok(Some(OwnerAction::Command {
                    command: RuntimeCommand::StartTurn {
                        command_id: CommandId::new("background-version-command").unwrap(),
                        expected_revision: runtime.projection().revision(),
                        turn_id: TurnId::new("background-version-turn").unwrap(),
                        input: "run the selected price check in the background".to_owned(),
                        attachments: Vec::new(),
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                }))
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _cursor: EventSequence,
            ) -> io::Result<OwnerControl> {
                if self.task_id.is_none() {
                    let view = runtime.product_view();
                    let launch = view.items.iter().find_map(|item| match &item.content {
                        ProductViewContent::Tool(tool)
                            if tool.tool_call_id.as_str() == CALL && tool.outcome.is_some() =>
                        {
                            Some(tool)
                        }
                        _ => None,
                    });
                    if let Some(tool) = launch {
                        let result = launch_result(tool, EffectOutcome::Applied);
                        let task_id = result["task_id"].as_str().unwrap().to_owned();
                        let task = runtime.background_process_task(&task_id).unwrap();
                        assert_eq!(task.state, BackgroundProcessTaskState::Running);
                        assert!(task.ready);
                        assert!(task.terminal_json.is_none());

                        let registry = runtime.background_registry_handle();
                        let deadline = Instant::now() + Duration::from_secs(20);
                        loop {
                            assert_eq!(registry.is_complete(&task_id), Some(false));
                            let output = runtime
                                .read_background_process_output(
                                    &task_id,
                                    ToolOutputStream::Stdout,
                                    0,
                                    4096,
                                )
                                .map_err(|error| io::Error::other(error.to_string()))?;
                            if output.bytes == EXPECTED_STDOUT {
                                break;
                            }
                            if Instant::now() >= deadline {
                                return Err(io::Error::other(format!(
                                    "verification did not reach its gate; stdout={:?}",
                                    String::from_utf8_lossy(&output.bytes)
                                )));
                            }
                            thread::sleep(Duration::from_millis(10));
                        }

                        // The acknowledgement is committed and the task is still durable
                        // running. Hold this adapter call across exit and the atomic save.
                        std::fs::write(self.directory.join("release"), b"release")?;
                        registry.wait_for_completion(
                            &task_id,
                            Duration::from_secs(20),
                            &ProcessCancellation::default(),
                        );
                        assert_eq!(registry.is_complete(&task_id), Some(true));
                        let task = runtime.background_process_task(&task_id).unwrap();
                        assert_eq!(task.state, BackgroundProcessTaskState::Running);
                        assert!(task.terminal_json.is_none());

                        let directory = self.directory.clone();
                        thread::spawn(move || -> io::Result<()> {
                            let replacement = directory.join(".price.py.save");
                            std::fs::write(&replacement, PRICE_B)?;
                            std::fs::rename(replacement, directory.join("price.py"))
                        })
                        .join()
                        .map_err(|_| io::Error::other("editor save thread panicked"))??;
                        let task = runtime.background_process_task(&task_id).unwrap();
                        assert_eq!(task.state, BackgroundProcessTaskState::Running);
                        assert!(task.terminal_json.is_none());
                        self.task_id = Some(task_id);
                    }
                }

                Ok(
                    if runtime
                        .projection()
                        .current_turn()
                        .and_then(|turn| turn.terminal())
                        == Some(TurnTerminalState::Committed)
                    {
                        OwnerControl::Exit
                    } else {
                        OwnerControl::Continue
                    },
                )
            }

            fn problem(
                &mut self,
                _runtime: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                Err(io::Error::other(problem.message.clone()))
            }
        }

        let fixture = tempfile::tempdir().unwrap();
        let directory = fixture.path().to_path_buf();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            &directory,
            SessionId::new("background-version-session").unwrap(),
            WorkspaceId::new(WORKSPACE).unwrap(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        std::fs::write(directory.join("price.py"), PRICE_A).unwrap();
        std::fs::write(directory.join("test_price.py"), TEST_PRICE).unwrap();
        let workspace = runtime.workspace_handle();
        let version = |path: &str| {
            workspace
                .read_file_metadata(&WorkspaceRelativePathV1::new(path).unwrap())
                .unwrap()
                .read_version()
                .to_owned()
        };
        let price_a = version("price.py");
        let test_a = version("test_price.py");

        let mut provider = VerificationProvider { requests: 0 };
        let mut adapter = VersionBoundaryAdapter {
            directory: directory.clone(),
            submitted: false,
            task_id: None,
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(provider.requests, 2);
        let task_id = adapter
            .task_id
            .expect("the owner crossed the exit boundary");
        assert_eq!(
            std::fs::read_to_string(directory.join("price.py")).unwrap(),
            PRICE_B
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("test_price.py")).unwrap(),
            TEST_PRICE
        );
        assert_ne!(version("price.py"), price_a);
        assert_eq!(version("test_price.py"), test_a);

        let inspect = |runtime: &SessionRuntime| {
            let task = runtime.background_process_task(&task_id).unwrap();
            assert_eq!(task.state, BackgroundProcessTaskState::Exited);
            assert!(task.ready);
            assert_eq!(task.sandbox_level, "strong");
            assert_eq!(task.filesystem_scope, "workspace");
            assert_eq!(task.network_scope, "denied");
            let terminal: serde_json::Value =
                serde_json::from_str(task.terminal_json.as_deref().unwrap()).unwrap();
            assert_eq!(terminal["state"], "exited");
            assert_eq!(terminal["exit_code"], 0);
            let versions = terminal["file_versions"].as_array().unwrap();
            assert_eq!(versions.len(), 2);
            for (observation, expected) in versions.iter().zip([&price_a, &test_a]) {
                assert_eq!(observation["before"]["read_version"], *expected);
                assert_eq!(observation["after"]["read_version"], *expected);
            }

            let view = runtime.product_view();
            let launches = view
                .items
                .iter()
                .filter_map(|item| match &item.content {
                    ProductViewContent::Tool(tool) if tool.tool_call_id.as_str() == CALL => {
                        Some(tool)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(launches.len(), 1);
            let tool = launches[0];
            assert_eq!(tool.operation, VERIFICATION_RUN_OPERATION);
            assert_eq!(tool.effects.len(), 1);
            assert_eq!(task.turn_id, tool.turn_id.as_str());
            assert_eq!(task.attempt_id, tool.attempt_id.as_str());
            assert_eq!(task.tool_call_id, tool.tool_call_id.as_str());
            assert_eq!(task.effect_id, tool.effects[0].effect_id.as_str());
            assert_eq!(task.intent_digest, tool.intent_digest);
            let launch = launch_result(tool, EffectOutcome::Applied);
            assert_eq!(launch["task_id"], task_id);
            assert_eq!(launch["state"], "running");
            assert_eq!(launch["ready"], true);

            let history = recorded_verifications(&view);
            assert_eq!(history.len(), 1);
            let verification = &history[0];
            assert_eq!(verification.conclusion, "passed");
            assert_eq!(verification.exit_code, Some(0));
            assert_eq!(verification.turn_id, tool.turn_id);
            assert_eq!(verification.tool_call_id, tool.tool_call_id);
            let background = verification.background.as_ref().unwrap();
            assert_eq!(background.task_id.as_deref(), Some(task_id.as_str()));
            assert_eq!(background.attempt_id, tool.attempt_id);
            assert_eq!(background.effect_id, tool.effects[0].effect_id);
            assert_eq!(background.state, "exited");
            let baseline = verification.file_baseline.as_ref().unwrap();
            assert_eq!(baseline.session_id, *runtime.projection().session_id());
            assert_eq!(baseline.attempt_id, tool.attempt_id);
            assert_eq!(baseline.effect_id, tool.effects[0].effect_id);
            assert!(baseline.observation_issue.is_none());
            assert_eq!(baseline.files.len(), 2);
            for (file, (path, expected)) in baseline
                .files
                .iter()
                .zip([("price.py", &price_a), ("test_price.py", &test_a)])
            {
                assert_eq!(file.workspace_id.as_str(), WORKSPACE);
                assert_eq!(file.path, path);
                let expected = VerificationFileObservation::ReadVersion {
                    read_version: expected.clone(),
                };
                assert_eq!(file.before.as_ref(), Some(&expected));
                assert_eq!(file.after.as_ref(), Some(&expected));
            }

            let journal = SqliteRuntimeJournal::open_read_only(
                directory.join("runtime.db"),
                runtime.projection().session_id().clone(),
            )
            .unwrap();
            let comparison = compare_verification_files(
                verification,
                &journal,
                |id| {
                    runtime
                        .workspace_handle_by_id(id)
                        .ok_or_else(|| "missing workspace".to_owned())
                },
                || false,
            )
            .unwrap();
            let VerificationFileComparison::Compared { files } = &comparison else {
                panic!("the verification has a file baseline");
            };
            assert_eq!(files.len(), 2);
            assert_eq!(
                files[0].before_vs_after,
                VerificationFileVersionRelation::Same
            );
            assert_eq!(
                files[0].current_vs_after,
                VerificationFileVersionRelation::Different
            );
            assert_eq!(
                files[0].current,
                VerificationFileObservation::ReadVersion {
                    read_version: version("price.py")
                }
            );
            assert_eq!(
                files[1].before_vs_after,
                VerificationFileVersionRelation::Same
            );
            assert_eq!(
                files[1].current_vs_after,
                VerificationFileVersionRelation::Same
            );
            assert_eq!(
                files[1].current,
                VerificationFileObservation::ReadVersion {
                    read_version: test_a.clone()
                }
            );

            let stdout = runtime
                .read_background_process_output(&task_id, ToolOutputStream::Stdout, 0, 4096)
                .unwrap();
            let stderr = runtime
                .read_background_process_output(&task_id, ToolOutputStream::Stderr, 0, 4096)
                .unwrap();
            assert_eq!(stdout.bytes, EXPECTED_STDOUT);
            assert!(String::from_utf8_lossy(&stderr.bytes).contains("Ran 1 test"));
            assert!(String::from_utf8_lossy(&stderr.bytes).contains("OK"));
            assert_eq!(stdout.next_offset, None);
            assert_eq!(stderr.next_offset, None);
            assert_eq!(stdout.unavailable_bytes, 0);
            assert_eq!(stderr.unavailable_bytes, 0);
            assert_eq!(std::fs::read(directory.join("starts")).unwrap(), b"x");
            (
                task,
                launch,
                serde_json::to_value(history).unwrap(),
                comparison,
                stdout.bytes,
                stderr.bytes,
            )
        };

        let before_close = inspect(&runtime);
        let descriptor = runtime.current_descriptor().clone();
        let session_id = runtime.projection().session_id().clone();
        drop(runtime);
        let reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id,
            WorkspaceId::new(WORKSPACE).unwrap(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(inspect(&reopened), before_close);
    }

    #[test]
    fn background_verification_shares_session_capacity_with_process_run() {
        use codepursuit_storage::MAX_BACKGROUND_PROCESS_TASKS;
        use codepursuit_testkit::{
            FixtureProvider, FixtureProviderExchange, FixtureProviderRequest,
        };

        let (directory, mut runtime) =
            compaction_runtime_with_policy("verification-capacity", BuiltinToolPolicy::Coding);
        let session_id = runtime.projection().session_id();
        let mut exchanges = Vec::new();
        for index in 0..MAX_BACKGROUND_PROCESS_TASKS + 2 {
            let attempt = ModelAttemptId::new(format!(
                "{}:runtime:0:attempt:{}",
                session_id.as_str(),
                index + 1
            ))
            .unwrap();
            let events = if index < MAX_BACKGROUND_PROCESS_TASKS {
                let operation = if index == 0 {
                    VERIFICATION_RUN_OPERATION
                } else {
                    PROCESS_RUN_OPERATION
                };
                terminal_tool_events(
                    attempt.clone(),
                    &format!("live-{index}"),
                    operation,
                    json!({"argv": ["/bin/sleep", "60"], "background": true}),
                )
            } else if index == MAX_BACKGROUND_PROCESS_TASKS {
                terminal_tool_events(
                    attempt.clone(),
                    "verification-at-capacity",
                    VERIFICATION_RUN_OPERATION,
                    json!({"argv": ["/bin/touch", "unexpected-spawn"], "background": true}),
                )
            } else {
                completed_events(attempt.clone(), "Capacity observed.".to_owned())
            };
            let expected_request = if index == 0 {
                FixtureProviderRequest::Start {
                    attempt_id: attempt,
                }
            } else {
                FixtureProviderRequest::Continue {
                    attempt_id: attempt,
                }
            };
            exchanges.push(FixtureProviderExchange {
                expected_request,
                events,
            });
        }
        let mut provider = FixtureProvider::new(exchanges);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: true,
            problems: Vec::new(),
        };
        sender.send(OwnerEvent::Input(())).unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let view = runtime.product_view();
        assert_verification_rejected_before_task(
            &view,
            "verification-at-capacity",
            "background_task_capacity",
        );
        let tasks = runtime.background_process_tasks().unwrap();
        assert_eq!(tasks.len(), MAX_BACKGROUND_PROCESS_TASKS);
        for task in tasks {
            let tool = view
                .tool_view(
                    &TurnId::new(task.turn_id).unwrap(),
                    &ModelAttemptId::new(task.attempt_id).unwrap(),
                    &ToolCallId::new(task.tool_call_id).unwrap(),
                )
                .unwrap();
            assert_eq!(tool.intent_digest, task.intent_digest);
            assert_eq!(tool.effects[0].effect_id.as_str(), task.effect_id);
            let result = launch_result(tool, EffectOutcome::Applied);
            assert_eq!(result["task_id"], task.task_id);
            assert_eq!(result["state"], "running");
            assert!(task.ready);
            assert_eq!(task.state, BackgroundProcessTaskState::Cancelled);
        }
        assert!(!directory.join("unexpected-spawn").exists());
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_background_research_during_parent_send_stops_the_next_send() {
        let (directory, mut runtime) = compaction_runtime_with_policy(
            "goal-background-failure-in-flight",
            BuiltinToolPolicy::Coding,
        );
        let (parent_dispatch_started, child_wait_for_parent) = std::sync::mpsc::sync_channel(1);
        let child_wait_for_parent = Arc::new(Mutex::new(child_wait_for_parent));
        let child_wait = Arc::clone(&child_wait_for_parent);
        let registry = Arc::new(crate::research::ResearchRegistry::new(
            runtime.workspace_handle(),
            directory.join("research"),
            runtime.projection().session_id().clone(),
            runtime.current_descriptor().clone(),
            WorkspaceInstructionPolicy::Disabled,
            move |_, _, _, _| {
                Ok(Box::new(FailingBackgroundResearchProvider {
                    parent_dispatch_started: Arc::clone(&child_wait),
                })
                    as Box<dyn crate::research::ChildProvider>)
            },
        ));
        runtime.attach_research_registry(registry);
        runtime
            .set_goal("finish the task and explain the evidence", None)
            .unwrap();

        let (resume_parent_send, parent_resume) = std::sync::mpsc::sync_channel(1);
        let mut provider = BackgroundFailureDuringParentSendProvider {
            requests: 0,
            parent_dispatch_started,
            resume_parent_send: parent_resume,
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = ReleaseParentAfterGoalPauseAdapter {
            resume_parent_send,
            released_parent: false,
            sender: sender.clone(),
            problems: Vec::new(),
        };
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(
            provider.requests, 2,
            "the paused Goal must not send a third request"
        );
        assert!(
            adapter.released_parent,
            "failure must occur during the second parent send"
        );
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 8, "both actual parent sends settle once");
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        assert!(
            runtime
                .background_research_tasks()
                .unwrap()
                .iter()
                .any(|task| task.state == BackgroundResearchTaskState::Failed)
        );

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unknown_goal_bound_direct_review_pauses_automatic_continuation() {
        let (directory, mut runtime) = compaction_runtime("goal-direct-review-outcome");
        runtime.set_goal("review the current change", None).unwrap();
        pause_goal_after_direct_review(&mut runtime, true, EffectOutcome::Applied).unwrap();
        assert_eq!(
            runtime.goal().unwrap().unwrap().status,
            codepursuit_storage::GoalStatus::Active,
            "a successful direct review does not stop the Goal"
        );
        pause_goal_after_direct_review(&mut runtime, true, EffectOutcome::OutcomeUnknown).unwrap();
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert!(
            runtime
                .maybe_start_goal_turn_step(
                    CommandId::new("owner-goal-after-review-command").unwrap(),
                    TurnId::new("owner-goal-after-review-turn").unwrap(),
                )
                .unwrap()
                .is_none()
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn seed_goal_compaction(runtime: &mut SessionRuntime) {
        // The second Turn stays in the retained suffix. Each period costs one
        // estimated token, so the first Turn alone exceeds the normal threshold.
        const INPUT_CEILING: usize = 37_000;
        let normal_threshold = INPUT_CEILING * 9 / 10;
        run_queued_inputs(
            runtime,
            &mut ImmediateProvider,
            [".".repeat(normal_threshold + 1), "second ".repeat(8 * 1024)],
        );
        attach_real_model_budget_consumer(runtime, INPUT_CEILING as u64);
    }

    #[test]
    fn unknown_initial_goal_compaction_pauses_instead_of_auto_retrying() {
        let (directory, mut runtime) = compaction_runtime("goal-initial-compaction-unknown");
        seed_goal_compaction(&mut runtime);
        runtime
            .set_goal("finish the compacted objective", None)
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_goal_turn_step(
                CommandId::new("goal-compaction-command").unwrap(),
                TurnId::new("goal-compaction-turn").unwrap(),
            )
            .unwrap()
        else {
            panic!("the initial over-budget Goal must dispatch compaction");
        };
        let context = match request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        assert_eq!(context.budget_mode(), ContextBudgetMode::Summary);
        let assessment = context
            .budget_assessment()
            .expect("the Goal summary uses the real model budget");
        let normal_threshold = assessment
            .threshold(ContextBudgetMode::Normal)
            .expect("the real model has a normal threshold");
        let input_ceiling = assessment
            .input_ceiling()
            .expect("the real model has a full input ceiling");
        assert!(assessment.estimated_tokens() > normal_threshold);
        assert!(assessment.estimated_tokens() <= input_ceiling);
        assert!(
            context.fragments().last().is_some_and(|fragment| {
                matches!(fragment.content(), ContextFragmentContent::Text(text)
                if text.starts_with("Create a compact continuation summary"))
            }),
            "unexpected initial Goal request: last={:?}, estimate={:?}",
            context
                .fragments()
                .last()
                .map(|fragment| match fragment.content() {
                    codepursuit_core::ContextFragmentContent::Text(text) =>
                        text.chars().take(100).collect::<String>(),
                    other => format!("{other:?}"),
                }),
            context
                .budget_assessment()
                .map(|assessment| assessment.estimated_tokens())
        );

        let session_id = runtime.projection().session_id().clone();
        let store = runtime.goal_store_handle();
        let request_context = runtime.goal_request_context().unwrap().unwrap();
        let codepursuit_storage::GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                &session_id,
                &request_context,
                &attempt_id,
                codepursuit_storage::GoalRequestScope::Compaction,
            )
            .unwrap()
        else {
            panic!("the unbudgeted initial Goal compaction must be metered");
        };
        store.settle(&session_id, &ticket, None).unwrap();
        let error = runtime
            .complete_provider_step(
                attempt_id,
                Err(RuntimePortError::with_kind(
                    RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                    "summary completion was not observed",
                )),
            )
            .unwrap_err();
        assert!(matches!(error, SessionRuntimeError::Runtime(_)));
        runtime.recover_step().unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.unknown_requests, 1);
        assert!(
            runtime
                .maybe_start_goal_turn_step(
                    CommandId::new("goal-compaction-retry-command").unwrap(),
                    TurnId::new("goal-compaction-retry-turn").unwrap(),
                )
                .unwrap()
                .is_none()
        );

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn queue_head_is_pinned_while_compaction_waits_for_admission() {
        let (directory, mut runtime) = compaction_runtime("queue-compaction-head");
        run_queued_inputs(
            &mut runtime,
            &mut ImmediateProvider,
            ["first ".repeat(10 * 1024), "second ".repeat(8 * 1024)],
        );
        attach_real_model_budget_consumer(&mut runtime, 37_000);
        let first = runtime
            .enqueue_follow_up("first pending user".to_owned(), Vec::new(), false)
            .unwrap();
        let second = runtime
            .enqueue_follow_up("second waiting user".to_owned(), Vec::new(), false)
            .unwrap();
        runtime
            .start_queued_turn_step(
                CommandId::new("queue-head").unwrap(),
                TurnId::new("queue-head-turn").unwrap(),
                first.queue_id.clone(),
            )
            .unwrap();
        assert!(runtime.compaction_in_progress());
        assert!(runtime.prioritize_follow_up(&second.queue_id).is_err());
        assert!(runtime.recall_follow_up(&first.queue_id).is_err());
        assert!(runtime.clear_follow_up_queue().is_err());
        assert_eq!(
            runtime.follow_up_queue().unwrap(),
            [first.clone(), second.clone()]
        );
        assert_eq!(
            runtime.recall_follow_up(&second.queue_id).unwrap(),
            Some(second)
        );
        assert_eq!(runtime.follow_up_queue().unwrap(), [first]);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unknown_user_append_compaction_pauses_active_goal_without_retrying() {
        let (directory, mut runtime) = compaction_runtime("goal-user-append-compaction-unknown");
        seed_goal_compaction(&mut runtime);
        runtime
            .set_goal("finish the queued objective", None)
            .unwrap();
        let queued = runtime
            .enqueue_follow_up(
                "continue with this user request".to_owned(),
                Vec::new(),
                false,
            )
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_queued_turn_step(
                CommandId::new("goal-user-append-compaction-command").unwrap(),
                TurnId::new("goal-user-append-compaction-turn").unwrap(),
                queued.queue_id,
            )
            .unwrap()
        else {
            panic!("the queued user append must prepare a summary request");
        };
        let context = match request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        assert_eq!(context.budget_mode(), ContextBudgetMode::Summary);
        let assessment = context
            .budget_assessment()
            .expect("the queued Goal summary uses the real model budget");
        let normal_threshold = assessment
            .threshold(ContextBudgetMode::Normal)
            .expect("the real model has a normal threshold");
        let input_ceiling = assessment
            .input_ceiling()
            .expect("the real model has a full input ceiling");
        assert!(assessment.estimated_tokens() > normal_threshold);
        assert!(assessment.estimated_tokens() <= input_ceiling);
        let session_id = runtime.projection().session_id().clone();
        let store = runtime.goal_store_handle();
        let request_context = runtime.goal_request_context().unwrap().unwrap();
        let codepursuit_storage::GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                &session_id,
                &request_context,
                &attempt_id,
                codepursuit_storage::GoalRequestScope::Compaction,
            )
            .unwrap()
        else {
            panic!("the active Goal's queued-input compaction must be metered");
        };
        store.settle(&session_id, &ticket, None).unwrap();
        runtime
            .complete_provider_step(
                attempt_id,
                Err(RuntimePortError::with_kind(
                    RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                    "queued-input summary completion was not observed",
                )),
            )
            .unwrap_err();
        runtime.recover_step().unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.unknown_requests, 1);
        assert!(
            runtime
                .maybe_start_goal_turn_step(
                    CommandId::new("goal-user-append-no-retry").unwrap(),
                    TurnId::new("goal-user-append-no-retry-turn").unwrap(),
                )
                .unwrap()
                .is_none()
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn already_queued_user_input_precedes_automatic_goal_start() {
        let (directory, mut runtime) = compaction_runtime("goal-input-priority");
        runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Input(())).unwrap();
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: true,
            problems: Vec::new(),
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        assert_eq!(provider.requests, 1);
        assert!(provider.saw_user_input);
        assert!(!provider.saw_goal_input);
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 0);

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn already_queued_eof_precedes_automatic_goal_start() {
        let (directory, mut runtime) = compaction_runtime("goal-eof-priority");
        runtime
            .set_goal("finish the bounded Session Goal", None)
            .unwrap();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Eof).unwrap();
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: false,
            accept_user_input: false,
            problems: Vec::new(),
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        assert_eq!(provider.requests, 0);
        assert!(!provider.saw_goal_input);
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 0);
        assert_eq!(goal.unknown_requests, 0);

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_goal_budget_limit_preserves_the_last_committed_turn_without_a_new_attempt() {
        use codepursuit_storage::GoalStatus;

        struct LimitObserver {
            committed: Vec<TurnId>,
            problems: Vec<String>,
        }

        impl OwnerAdapter for LimitObserver {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn action(&mut self, _: (), _: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
                unreachable!("the Goal drives this task without user input")
            }

            fn accepted(&mut self, _: &()) -> io::Result<()> {
                Ok(())
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                if let Some(turn) = runtime.projection().current_turn()
                    && turn.terminal() == Some(TurnTerminalState::Committed)
                    && !self.committed.contains(turn.id())
                {
                    self.committed.push(turn.id().clone());
                }
                Ok(
                    if runtime
                        .goal()
                        .map_err(session_io_error)?
                        .is_some_and(|goal| goal.status == GoalStatus::BudgetLimited)
                    {
                        OwnerControl::Exit
                    } else {
                        OwnerControl::Continue
                    },
                )
            }

            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                self.problems.push(problem.message.clone());
                Ok(())
            }
        }

        let (directory, mut runtime) = compaction_runtime("goal-limit-after-answer");
        runtime
            .set_goal("finish the bounded Session Goal", Some(100))
            .unwrap();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((120, 37)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = LimitObserver {
            committed: Vec::new(),
            problems: Vec::new(),
        };
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(provider.requests, 1);
        assert_eq!(goal.status, GoalStatus::BudgetLimited);
        assert_eq!(goal.known_tokens, 157);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        assert_eq!(adapter.committed.len(), 1);
        let view = runtime.product_view();
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(
                    &item.content, ProductViewContent::Assistant { text, .. } if text == "done"
                ))
                .count(),
            1
        );
        let accepted_turns = runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.ledger())
            .filter(|entry| {
                matches!(
                    entry,
                    codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                        source: codepursuit_core::TurnInputSource::Goal,
                        ..
                    }
                )
            })
            .count();
        let current = runtime.projection().current_turn().unwrap();
        let terminal = current.terminal();
        let sections = crate::usage::snapshot(
            runtime.projection().session_id(),
            Some(current.id()),
            runtime.records(),
        )
        .sections();
        let no_usage = sections
            .iter()
            .find(|section| section.title == "Session main-model usage")
            .unwrap()
            .rows
            .iter()
            .find(|row| row.label == "No-usage attempts")
            .unwrap()
            .value
            .clone();
        eprintln!(
            "actual sends={} accepted Goal Turns={} prior Committed={} current={terminal:?} known={} unknown={} no-usage={} problems={:?}",
            provider.requests,
            accepted_turns,
            adapter.committed.len(),
            goal.known_tokens,
            goal.unknown_requests,
            no_usage,
            adapter.problems
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();

        assert_eq!(
            accepted_turns, 1,
            "known budget exhaustion must stop automatic admission before a second Turn"
        );
        assert_eq!(terminal, Some(TurnTerminalState::Committed));
        assert_eq!(no_usage, "0", "no second Provider request was sent");
        assert!(adapter.problems.is_empty());
    }

    struct GoalCompactionProvider {
        attempts: Vec<(ModelAttemptId, bool)>,
        invalid_instruction_on_summary: Option<std::path::PathBuf>,
    }

    impl ProviderPort for GoalCompactionProvider {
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
            let compaction = context.fragments().last().is_some_and(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::Text(text)
                        if text.starts_with("Create a compact continuation summary")
                )
            });
            assert_eq!(
                (self.attempts.len(), compaction),
                if compaction { (1, true) } else { (0, false) },
                "the Goal response must be followed by exactly one summary request"
            );
            self.attempts.push((attempt_id.clone(), compaction));
            if compaction && let Some(path) = &self.invalid_instruction_on_summary {
                std::fs::write(path, [0xff]).unwrap();
            }
            let (text, input_tokens, output_tokens) = if compaction {
                ("earlier work summarized for the Goal".to_owned(), 10, 5)
            } else {
                ("g".repeat(60 * 1024), 60, 30)
            };
            let mut events = completed_events(attempt_id.clone(), text);
            events.insert(
                events.len() - 2,
                ProviderEvent::UsageObserved {
                    attempt_id,
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(input_tokens),
                        Some(output_tokens),
                        None,
                        None,
                        Some(input_tokens + output_tokens),
                    )
                    .unwrap(),
                },
            );
            Ok(events)
        }

        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for GoalCompactionProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    #[test]
    fn owner_goal_compaction_usage_limit_preserves_committed_turn_without_new_attempt() {
        assert_goal_compaction_limit(false);
    }

    #[test]
    fn owner_goal_compaction_admission_refresh_error_exits_with_committed_observations() {
        assert_goal_compaction_limit(true);
    }

    fn assert_goal_compaction_limit(refresh_failure: bool) {
        use codepursuit_storage::GoalStatus;

        struct GoalCompactionObserver {
            committed: Option<TurnId>,
            problems: Vec<String>,
            repair_instruction_after_problem: Option<std::path::PathBuf>,
        }

        impl OwnerAdapter for GoalCompactionObserver {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn action(&mut self, _: (), _: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
                unreachable!("the Goal drives this task without user input")
            }

            fn accepted(&mut self, _: &()) -> io::Result<()> {
                Ok(())
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                let goal = runtime.goal().map_err(session_io_error)?.unwrap();
                if let Some(turn) = runtime.projection().current_turn()
                    && turn.terminal() == Some(TurnTerminalState::Committed)
                    && goal.accepted_turn_id.as_ref() == Some(turn.id())
                {
                    self.committed = Some(turn.id().clone());
                }
                Ok(if goal.status == GoalStatus::BudgetLimited {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                })
            }

            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                self.problems.push(problem.message.clone());
                // Model a file repair after the interface receives the error.
                // The original admission error still must leave the Owner.
                if let Some(path) = self.repair_instruction_after_problem.take() {
                    std::fs::remove_file(path)?;
                }
                Ok(())
            }
        }

        let (directory, created_runtime) = compaction_runtime("goal-summary-budget-limit");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        if refresh_failure {
            let descriptor = runtime.current_descriptor().clone();
            let session_id = runtime.projection().session_id().clone();
            let workspace_id = runtime.workspace_binding().workspace_id().clone();
            drop(runtime);
            runtime = SessionRuntime::open(
                directory.join("runtime.db"),
                &directory,
                session_id,
                workspace_id,
                &descriptor,
                BuiltinToolPolicy::ReadOnly,
                SessionApproval::AllowOnce,
                WorkspaceInstructionPolicy::Agents,
            )
            .unwrap();
        }
        let mut seed_provider = CompactingProvider { requests: 0 };
        run_queued_inputs(
            &mut runtime,
            &mut seed_provider,
            ["first ".repeat(10 * 1024), "second".repeat(10 * 1024)],
        );
        assert_eq!(seed_provider.requests, 2);
        assert_eq!(runtime.projection().context_epoch().0, 0);
        let original_goal = runtime
            .set_goal("finish the bounded Session Goal", Some(100))
            .unwrap();
        let mut provider = GoalCompactionProvider {
            attempts: Vec::new(),
            invalid_instruction_on_summary: refresh_failure.then(|| directory.join("AGENTS.md")),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalCompactionObserver {
            committed: None,
            problems: Vec::new(),
            repair_instruction_after_problem: refresh_failure.then(|| directory.join("AGENTS.md")),
        };
        let result = serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        );

        let goal = runtime.goal().unwrap().unwrap();
        let committed = adapter
            .committed
            .as_ref()
            .expect("the first Goal Turn committed");
        assert_eq!(provider.attempts.len(), 2);
        assert!(!provider.attempts[0].1);
        assert!(provider.attempts[1].1);
        assert_eq!(goal.generation, original_goal.generation);
        assert_eq!(goal.status, GoalStatus::BudgetLimited);
        assert_eq!(goal.known_tokens, 105);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        assert!(
            runtime
                .records()
                .iter()
                .flat_map(|record| record.events())
                .any(|record| {
                    record.turn_id() == committed
                        && matches!(
                            record.event(),
                            codepursuit_core::ReducerEvent::TurnCommitted
                        )
                })
        );
        let view = runtime.product_view();
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(
                    &item.content,
                    ProductViewContent::Assistant { text, .. } if text == &"g".repeat(60 * 1024)
                ))
                .count(),
            1
        );
        let summaries = view
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ProductViewContent::ContextSummary { text, usage, .. }
                    if text == "earlier work summarized for the Goal" =>
                {
                    Some(usage)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].len(), 1);
        assert_eq!(summaries[0][0].total_tokens, Some(15));
        assert_eq!(runtime.projection().context_epoch().0, 1);
        let accepted_turns = runtime
            .records()
            .iter()
            .flat_map(|record| record.ledger())
            .filter(|entry| {
                matches!(
                    entry,
                    codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                        source: codepursuit_core::TurnInputSource::Goal,
                        ..
                    }
                )
            })
            .count();
        let current = runtime.projection().current_turn().unwrap();
        let sections = crate::usage::snapshot(
            runtime.projection().session_id(),
            Some(current.id()),
            runtime.records(),
        )
        .sections();
        let no_usage = &sections
            .iter()
            .find(|section| section.title == "Session main-model usage")
            .unwrap()
            .rows
            .iter()
            .find(|row| row.label == "No-usage attempts")
            .unwrap()
            .value;
        eprintln!(
            "actual sends={} Goal Turns={} prior Committed={} current={:?} known={} unknown={} no-usage={} problems={:?}",
            provider.attempts.len(),
            accepted_turns,
            committed.as_str(),
            current.terminal(),
            goal.known_tokens,
            goal.unknown_requests,
            no_usage,
            adapter.problems
        );
        assert_eq!(
            accepted_turns, 1,
            "summary usage must be checked before accepting another Goal Turn"
        );
        assert_eq!(current.id(), committed);
        assert_eq!(current.terminal(), Some(TurnTerminalState::Committed));
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(committed));
        assert_eq!(no_usage, "0");
        if refresh_failure {
            let error = result.expect_err("post-compaction admission errors must exit the Owner");
            assert!(error.to_string().contains("AGENTS.md"), "{error}");
            assert!(error.to_string().contains("not valid UTF-8"), "{error}");
        } else {
            result.unwrap();
        }
        assert!(adapter.problems.is_empty());
    }

    #[test]
    fn owner_unknown_goal_usage_survives_reopen_and_requires_explicit_resume() {
        use codepursuit_storage::GoalStatus;

        fn goal_turn_count(runtime: &SessionRuntime) -> usize {
            runtime
                .records()
                .iter()
                .flat_map(|record| record.ledger())
                .filter(|entry| {
                    matches!(
                        entry,
                        codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                            source: codepursuit_core::TurnInputSource::Goal,
                            ..
                        }
                    )
                })
                .count()
        }

        fn close_idle_owner(runtime: &mut SessionRuntime, provider: &mut GoalProbeProvider) {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            sender.send(OwnerEvent::Eof).unwrap();
            let mut adapter = UsageLimitObserver {
                problems: Vec::new(),
            };
            serve_owner(runtime, provider, &mut adapter, &sender, &receiver).unwrap();
            assert!(adapter.problems.is_empty());
        }

        struct UsageLimitObserver {
            problems: Vec<String>,
        }

        impl OwnerAdapter for UsageLimitObserver {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn action(&mut self, _: (), _: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
                unreachable!("the Goal drives this task without user input")
            }

            fn accepted(&mut self, _: &()) -> io::Result<()> {
                Ok(())
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                Ok(
                    if runtime
                        .goal()
                        .map_err(session_io_error)?
                        .is_some_and(|goal| goal.status == GoalStatus::UsageLimited)
                    {
                        OwnerControl::Exit
                    } else {
                        OwnerControl::Continue
                    },
                )
            }

            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                self.problems.push(problem.message.clone());
                Ok(())
            }
        }

        let (directory, created_runtime) = compaction_runtime("goal-unknown-usage-reopen");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        let original_goal = runtime
            .set_goal("finish the bounded Session Goal", Some(100))
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
        let descriptor = runtime.current_descriptor().clone();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: None,
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut observer = UsageLimitObserver {
            problems: Vec::new(),
        };
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut observer,
            &sender,
            &receiver,
        )
        .unwrap();

        let limited_goal = runtime.goal().unwrap().unwrap();
        let committed_turn = runtime.projection().current_turn().unwrap().clone();
        let saved_records = runtime.records().to_vec();
        assert_eq!(provider.requests, 1);
        assert!(observer.problems.is_empty());
        assert_eq!(limited_goal.generation, original_goal.generation);
        assert_eq!(limited_goal.status, GoalStatus::UsageLimited);
        assert_eq!(limited_goal.known_tokens, 0);
        assert_eq!(limited_goal.unknown_requests, 1);
        assert_eq!(
            limited_goal.accepted_turn_id.as_ref(),
            Some(committed_turn.id())
        );
        assert_eq!(
            committed_turn.terminal(),
            Some(TurnTerminalState::Committed)
        );
        assert_eq!(committed_turn.attempts().len(), 1);
        assert_eq!(goal_turn_count(&runtime), 1);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );
        assert_eq!(
            runtime
                .product_view()
                .items
                .iter()
                .filter(|item| matches!(
                    &item.content, ProductViewContent::Assistant { text, .. } if text == "done"
                ))
                .count(),
            1
        );
        drop(runtime);

        let mut reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(reopened.goal().unwrap().unwrap(), limited_goal);
        assert_eq!(reopened.records(), saved_records.as_slice());
        assert_eq!(reopened.projection().current_turn(), Some(&committed_turn));
        assert!(
            reopened
                .maybe_start_goal_turn_step(
                    CommandId::new("goal-unknown-reopen-command").unwrap(),
                    TurnId::new("goal-unknown-reopen-turn").unwrap(),
                )
                .unwrap()
                .is_none()
        );

        let mut resumed_provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((4, 2)),
        };
        close_idle_owner(&mut reopened, &mut resumed_provider);
        assert_eq!(resumed_provider.requests, 0);
        assert_eq!(reopened.goal().unwrap().unwrap(), limited_goal);
        assert_eq!(reopened.projection().current_turn(), Some(&committed_turn));

        let changed = reopened.set_goal_budget(None).unwrap();
        assert_eq!(changed.status, GoalStatus::UsageLimited);
        assert_eq!(changed.unknown_requests, 1);
        assert!(
            reopened
                .maybe_start_goal_turn_step(
                    CommandId::new("goal-unknown-budget-changed-command").unwrap(),
                    TurnId::new("goal-unknown-budget-changed-turn").unwrap(),
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(reopened.projection().current_turn(), Some(&committed_turn));

        close_idle_owner(&mut reopened, &mut resumed_provider);
        assert_eq!(resumed_provider.requests, 0);
        assert_eq!(
            reopened.goal().unwrap().unwrap().status,
            GoalStatus::UsageLimited
        );
        assert_eq!(reopened.projection().current_turn(), Some(&committed_turn));

        let resumed = reopened.resume_goal().unwrap();
        assert_eq!(resumed.generation, original_goal.generation);
        assert_eq!(resumed.status, GoalStatus::Active);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: false,
            problems: Vec::new(),
        };
        serve_owner(
            &mut reopened,
            &mut resumed_provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        let goal = reopened.goal().unwrap().unwrap();
        let current = reopened.projection().current_turn().unwrap();
        assert_eq!(resumed_provider.requests, 1);
        assert!(resumed_provider.saw_goal_input);
        assert!(adapter.problems.is_empty());
        assert_eq!(goal.generation, original_goal.generation);
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(goal.token_budget, None);
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(goal.unknown_requests, 1);
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(current.id()));
        assert_ne!(current.id(), committed_turn.id());
        assert_eq!(current.terminal(), Some(TurnTerminalState::Committed));
        assert_eq!(goal_turn_count(&reopened), 2);
        assert_eq!(
            reopened
                .goal_store_handle()
                .pending_count_for(&session_id)
                .unwrap(),
            0
        );
        drop(reopened);
    }

    #[test]
    fn owner_reports_automatic_goal_gate_storage_failure_without_starting_a_turn() {
        use codepursuit_storage::GoalStatus;

        let (directory, created_runtime) = compaction_runtime("goal-admission-storage-error");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        let original_goal = runtime
            .set_goal("finish the bounded Session Goal", Some(5))
            .unwrap();
        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((3, 2)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: true,
            accept_user_input: false,
            problems: Vec::new(),
        };
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(provider.requests, 1);
        let committed_turn = runtime.projection().current_turn().unwrap().clone();
        assert_eq!(
            committed_turn.terminal(),
            Some(TurnTerminalState::Committed)
        );
        assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 5);
        assert_eq!(runtime.resume_goal().unwrap().status, GoalStatus::Active);
        let records_before = runtime.records().to_vec();
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_goal_budget_limit
                 BEFORE UPDATE OF status ON session_goals
                 WHEN NEW.status = 'budget_limited'
                 BEGIN SELECT RAISE(ABORT, 'forced automatic goal gate failure'); END;",
            )
            .unwrap();
        drop(connection);

        let mut next_provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((3, 2)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = GoalProbeAdapter {
            sender: sender.clone(),
            exit_after_commit: false,
            accept_user_input: false,
            problems: Vec::new(),
        };
        let error = serve_owner(
            &mut runtime,
            &mut next_provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .expect_err("the failed durable gate must stop the owner");

        assert!(
            error
                .to_string()
                .contains("forced automatic goal gate failure"),
            "{error}"
        );
        assert_eq!(next_provider.requests, 0);
        assert!(adapter.problems.is_empty());
        assert_eq!(runtime.records(), records_before.as_slice());
        assert_eq!(runtime.projection().current_turn(), Some(&committed_turn));
        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(goal.generation, original_goal.generation);
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(goal.known_tokens, 5);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            runtime
                .goal_store_handle()
                .pending_count_for(runtime.projection().session_id())
                .unwrap(),
            0
        );
        drop(runtime);
    }

    #[test]
    fn owner_budget_gate_rejects_before_send_and_closes_the_goal_attempt() {
        fn assert_not_sent_usage(runtime: &SessionRuntime) {
            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.attempts().len(), 1);
            assert!(turn.attempts()[0].usage().is_empty());

            let sections = crate::usage::snapshot(
                runtime.projection().session_id(),
                Some(turn.id()),
                runtime.records(),
            )
            .sections();
            let current_usage = sections
                .iter()
                .find(|section| section.title == "Current Turn model usage")
                .expect("the accepted Turn has a model usage section");
            let no_usage = current_usage
                .rows
                .iter()
                .find(|row| row.label == "No-usage attempts")
                .expect("the model usage section has a no-usage row");
            assert_eq!(
                no_usage.value, "0",
                "an attempt known not to have been sent is not a no-usage request"
            );
            let not_sent = current_usage
                .rows
                .iter()
                .find(|row| row.label == "Not sent attempts")
                .expect("the model usage section identifies attempts that were not sent");
            assert_eq!(not_sent.value, "1");
        }

        struct LateBudgetAdapter {
            store: SessionGoalStore,
            session_id: SessionId,
            ticket: Option<GoalRequestTicket>,
            settled_after_admission: bool,
            problems: Vec<String>,
        }

        impl OwnerAdapter for LateBudgetAdapter {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }

            fn action(&mut self, _: (), _: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
                unreachable!("the Goal drives this task without user input")
            }

            fn accepted(&mut self, _: &()) -> io::Result<()> {
                Ok(())
            }

            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                if let Some(turn) = runtime.projection().current_turn() {
                    if turn.terminal().is_none()
                        && runtime
                            .goal()
                            .map_err(session_io_error)?
                            .is_some_and(|goal| goal.accepted_turn_id.as_ref() == Some(turn.id()))
                        && let Some(ticket) = self.ticket.take()
                    {
                        assert!(
                            self.store
                                .settle(&self.session_id, &ticket, Some(5))
                                .unwrap()
                        );
                        self.settled_after_admission = true;
                    }
                    if turn.terminal() == Some(TurnTerminalState::Failed) {
                        return Ok(OwnerControl::Exit);
                    }
                }
                Ok(OwnerControl::Continue)
            }

            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                self.problems.push(problem.message.clone());
                Ok(())
            }
        }

        let (directory, created_runtime) = compaction_runtime("goal-budget-gate");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        runtime
            .set_goal("finish the bounded Session Goal", Some(5))
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let store = runtime.goal_store_handle();
        let context = store.request_context(&session_id, None).unwrap().unwrap();
        let attempt_id = ModelAttemptId::new("goal-budget-prior-request").unwrap();
        let GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                &session_id,
                &context,
                &attempt_id,
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("the preexisting request must be allowed below the cap")
        };
        let GoalDispatchStart::Allowed(child) = store
            .begin_request(
                &session_id,
                &context,
                &ModelAttemptId::new("goal-budget-pending-child").unwrap(),
                GoalRequestScope::ResearchChild,
            )
            .unwrap()
        else {
            panic!("the child should be admitted before the earlier request settles")
        };

        let mut provider = GoalProbeProvider {
            requests: 0,
            saw_goal_input: false,
            saw_user_input: false,
            repeat_goal_report: false,
            saw_report_rejection: false,
            usage: Some((2, 1)),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut adapter = LateBudgetAdapter {
            store: store.clone(),
            session_id: session_id.clone(),
            ticket: Some(ticket),
            settled_after_admission: false,
            problems: Vec::new(),
        };

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let goal = runtime.goal().unwrap().unwrap();
        assert_eq!(provider.requests, 0);
        assert!(adapter.settled_after_admission);
        assert!(adapter.ticket.is_none());
        let pending = "Unsettled Provider requests: 1";
        assert!(adapter.problems.iter().any(|problem| {
            problem.contains("budget")
                && problem.contains(pending)
                && problem.contains("may still add to the token total")
        }));
        let status = runtime.goal_status_text().unwrap();
        assert!(status.contains(pending));
        assert!(status.contains("5 tokens of 5 budget"));
        assert!(store.settle_not_started(&session_id, &child).unwrap());
        assert_eq!(goal.status, codepursuit_storage::GoalStatus::BudgetLimited);
        assert_eq!(goal.known_tokens, 5);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 1);
        assert!(!turn.attempts()[0].transport_ended());
        assert_eq!(turn.attempts()[0].outcome(), None);
        assert_eq!(turn.attempts()[0].terminal_detail(), None);
        let saved_turn = turn.clone();
        let saved_records = runtime.records().to_vec();
        let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
        let descriptor = runtime.current_descriptor().clone();
        assert_not_sent_usage(&runtime);
        drop(runtime);

        let mut reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(reopened.goal().unwrap().unwrap(), goal);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        assert!(
            reopened
                .goal_status_text()
                .unwrap()
                .contains("Unsettled Provider requests: 0")
        );
        assert_eq!(reopened.records(), saved_records.as_slice());
        assert_eq!(reopened.projection().current_turn(), Some(&saved_turn));
        assert_not_sent_usage(&reopened);

        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(
            &mut reopened,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(provider.requests, 0);
        assert_eq!(reopened.projection().current_turn(), Some(&saved_turn));
    }

    #[test]
    fn owner_compacts_once_before_accepting_an_over_budget_follow_up() {
        let (directory, mut runtime) = compaction_runtime("compaction");
        let mut provider = CompactingProvider { requests: 0 };
        let inputs = [
            "first ".repeat(10 * 1024),
            "second".repeat(10 * 1024),
            "third ".repeat(7 * 1024),
        ];
        run_queued_inputs(&mut runtime, &mut provider, inputs.clone());

        assert_eq!(provider.requests, 4);
        assert_eq!(runtime.projection().context_epoch().0, 1);
        let view = runtime.product_view();
        let accepted = view
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ProductViewContent::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            accepted,
            inputs.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(item.content, ProductViewContent::ContextSummary { .. }))
                .count(),
            1
        );
        let context = view.last_context.as_ref().expect("a Provider request ran");
        assert_eq!(context.kind, crate::ContextDispatchKindView::Turn);
        assert!(!context.active);
        assert!(context.compiled_bytes < context.budget_bytes);
        assert_eq!(context.usage.last().unwrap().input_tokens, Some(321));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_compaction_leaves_the_follow_up_and_summary_uncommitted() {
        let (directory, mut runtime) = compaction_runtime("compaction-failure");
        let mut provider = CompactingProvider { requests: 0 };
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["first ".repeat(10 * 1024), "second".repeat(10 * 1024)],
        );

        let step = runtime
            .start_turn_step(
                CommandId::new("failed-compaction-command").unwrap(),
                TurnId::new("failed-compaction-turn").unwrap(),
                "third ".repeat(7 * 1024),
                Vec::new(),
            )
            .unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = step else {
            panic!("over-budget input must prepare compaction")
        };
        let error = runtime
            .complete_provider_step(
                attempt_id,
                Err(RuntimePortError::new("injected compaction failure")),
            )
            .unwrap_err();
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(problem.message.contains("context compaction failed"));
        assert!(!problem.message.contains("injected compaction failure"));

        let view = runtime.product_view();
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(item.content, ProductViewContent::User { .. }))
                .count(),
            2
        );
        assert!(
            !view
                .items
                .iter()
                .any(|item| { matches!(item.content, ProductViewContent::ContextSummary { .. }) })
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[derive(Debug, Clone, Copy)]
    struct BudgetObservation {
        summary: bool,
        estimated_tokens: u64,
        normal_threshold: u64,
        input_ceiling: u64,
    }

    #[derive(Debug, Default)]
    struct BudgetTrace {
        observations: Vec<BudgetObservation>,
    }

    fn attach_real_model_budget_consumer(runtime: &mut SessionRuntime, input_ceiling: u64) {
        const OUTPUT_RESERVE: u64 = 2_000;
        let target = ProviderTargetV1::new(
            ProviderKind::new("deepseek").unwrap(),
            ProviderEndpointV1::new("https://deepseek.fixture.invalid", "/v1", "budget").unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("chat_completions", "fixture").unwrap(),
            ProviderModelIdentity::new("deepseek-v4-flash").unwrap(),
            ProviderTransportOptionsFingerprint::new("budget-transport").unwrap(),
        );
        let adapter =
            ChatCompletionsAdapter::new(target, ChatCompletionsDialect::DeepSeek).unwrap();
        let limits = ModelContextLimits::new(
            Some(input_ceiling + OUTPUT_RESERVE),
            Some(input_ceiling),
            Some(OUTPUT_RESERVE),
            ContextLimitSource::ExplicitConfiguration,
        )
        .unwrap();
        let consumer = adapter
            .context_budget_consumer(
                Some(std::num::NonZeroU32::new(OUTPUT_RESERVE as u32).unwrap()),
                Some(limits),
            )
            .unwrap();
        runtime
            .attach_context_budget_consumer(Some(consumer))
            .unwrap();
    }

    struct LongTaskProvider {
        original_input: &'static str,
        tools: usize,
        summaries: usize,
        output_bytes: usize,
        budget_trace: Option<Arc<Mutex<BudgetTrace>>>,
    }

    impl ProviderPort for LongTaskProvider {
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
            let is_summary = context.fragments().last().is_some_and(|fragment| {
                matches!(fragment.content(), ContextFragmentContent::Text(text)
                    if text.starts_with("Create a compact continuation summary"))
            });
            if let Some(trace) = &self.budget_trace {
                let assessment = context
                    .budget_assessment()
                    .expect("the real Provider budget consumer must assess every request");
                let input_ceiling = assessment
                    .input_ceiling()
                    .expect("the test model exposes an input ceiling");
                let normal_threshold = assessment
                    .threshold(ContextBudgetMode::Normal)
                    .expect("the test model exposes a normal threshold");
                let estimated_tokens = assessment.estimated_tokens();
                trace.lock().unwrap().observations.push(BudgetObservation {
                    summary: is_summary,
                    estimated_tokens,
                    normal_threshold,
                    input_ceiling,
                });
            }
            if is_summary {
                self.summaries += 1;
                return Ok(completed_events(
                    attempt_id,
                    format!("Read cycles before {} are complete.", self.tools),
                ));
            }
            assert_eq!(
                context
                    .fragments()
                    .iter()
                    .filter(|fragment| {
                        fragment.kind() == ContextFragmentKind::UserInput
                            && matches!(fragment.content(), ContextFragmentContent::Text(text) | ContextFragmentContent::UserInput { text, .. }
                        if text == self.original_input)
                    })
                    .count(),
                1,
                "the original task must survive every compaction exactly once"
            );
            if self.tools > 0 {
                let latest_call = format!("read-cycle-{}", self.tools);
                assert!(context.fragments().iter().any(|fragment| {
                    matches!(fragment.content(), ContextFragmentContent::ToolCall { tool_call_id, .. }
                        if tool_call_id.as_str() == latest_call)
                }));
                assert!(context.fragments().iter().any(|fragment| {
                    matches!(fragment.content(), ContextFragmentContent::ToolOutcome { tool_call_id, .. }
                        if tool_call_id.as_str() == latest_call)
                }));
            }
            if self.tools == 10 {
                return Ok(completed_events(
                    attempt_id,
                    "All ten reads completed.".to_owned(),
                ));
            }
            self.tools += 1;
            let tool_call_id = ToolCallId::new(format!("read-cycle-{}", self.tools)).unwrap();
            let mut events = completed_events(attempt_id.clone(), "x".repeat(self.output_bytes));
            let ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. } = &mut events[3]
            else {
                unreachable!()
            };
            tool_call_ids.push(tool_call_id.clone());
            events.splice(
                3..3,
                [
                    ProviderEvent::ToolCallStarted {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        name: crate::WORKSPACE_READ_OPERATION.to_owned(),
                    },
                    ProviderEvent::ToolCallFinalized {
                        attempt_id,
                        tool_call_id,
                        arguments: serde_json::json!({"schema_version": 1, "path": format!("cycle-{}.txt", self.tools)})
                            .to_string(),
                    },
                ],
            );
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for LongTaskProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    #[test]
    fn owner_compacts_repeatedly_within_one_task_without_reexecuting_tools() {
        let (directory, mut runtime) = compaction_runtime("long-task");
        for cycle in 1..=10 {
            std::fs::write(
                directory.join(format!("cycle-{cycle}.txt")),
                format!("cycle {cycle}\n"),
            )
            .unwrap();
        }
        let mut provider = LongTaskProvider {
            original_input: "Inspect all ten cycle files and report the result.",
            tools: 0,
            summaries: 0,
            output_bytes: 60 * 1024,
            budget_trace: None,
        };
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["Inspect all ten cycle files and report the result.".to_owned()],
        );
        assert_eq!(provider.tools, 10);
        assert_eq!(provider.summaries, 2);
        assert_eq!(runtime.projection().context_epoch().0, 2);
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
        let projection = runtime.projection().clone();
        let view = runtime.product_view();
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(item.content, ProductViewContent::User { .. }))
                .count(),
            1
        );
        let turn = projection.current_turn().unwrap();
        let calls = turn
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 10);
        assert!(calls.iter().all(|call| matches!(call.committed_outcome(), Some(codepursuit_protocol::CanonicalToolOutcome::Effect(outcome)) if outcome.outcome == codepursuit_protocol::EffectOutcome::Applied)));
        drop(runtime);
        let journal = codepursuit_storage::SqliteRuntimeJournal::open(
            directory.join("runtime.db"),
            projection.session_id().clone(),
        )
        .unwrap();
        assert_eq!(journal.projection(), &projection);
        drop(journal);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_real_model_budget_compacts_same_turn_and_preserves_effects() {
        let (directory, mut runtime) = compaction_runtime("model-budget-long-task");
        for cycle in 1..=10 {
            std::fs::write(
                directory.join(format!("cycle-{cycle}.txt")),
                format!("cycle {cycle}\n"),
            )
            .unwrap();
        }
        let budget_trace = Arc::new(Mutex::new(BudgetTrace::default()));
        // Leave stable room for the compacted continuation; BudgetTrace
        // verifies normal requests use 90% admission and summaries use full.
        attach_real_model_budget_consumer(&mut runtime, 30_000);
        let mut provider = LongTaskProvider {
            original_input: "Inspect all ten cycle files and report the result.",
            tools: 0,
            summaries: 0,
            output_bytes: 60 * 1024,
            budget_trace: Some(Arc::clone(&budget_trace)),
        };
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["Inspect all ten cycle files and report the result.".to_owned()],
        );

        let observations = budget_trace.lock().unwrap().observations.clone();
        assert!(
            observations.iter().any(|observation| !observation.summary),
            "the fake Provider must observe a normal request"
        );
        assert_eq!(
            provider.summaries,
            observations
                .iter()
                .filter(|observation| observation.summary)
                .count()
        );
        assert!(
            provider.summaries > 0,
            "token admission must trigger a summary"
        );
        assert!(
            observations.iter().all(|observation| {
                observation.estimated_tokens
                    <= if observation.summary {
                        observation.input_ceiling
                    } else {
                        observation.normal_threshold
                    }
            }),
            "dispatched estimate exceeds its mode-specific admission boundary: {observations:?}"
        );
        assert_eq!(provider.tools, 10);
        assert!(
            runtime
                .projection()
                .current_turn()
                .is_some_and(|turn| turn.terminal() == Some(TurnTerminalState::Committed)),
            "the same Turn must continue and commit after compaction"
        );
        assert!(runtime.projection().context_epoch().0 > 0);
        let calls = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 10);
        for cycle in 1..=10 {
            let expected = format!("read-cycle-{cycle}");
            assert!(
                calls
                    .iter()
                    .any(|call| call.tool_call_id().as_str() == expected)
            );
        }
        assert!(calls.iter().all(|call| matches!(
            call.committed_outcome(),
            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(outcome))
                if outcome.outcome == codepursuit_protocol::EffectOutcome::Applied
        )));

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pending_input_budget_rejection_keeps_settled_effects_and_history() {
        let (directory, created_runtime) = compaction_runtime("pending-budget-rejection");
        let _cleanup = AutoContextRoot(directory.clone());
        let mut runtime = created_runtime;
        for cycle in 1..=10 {
            std::fs::write(
                directory.join(format!("cycle-{cycle}.txt")),
                format!("cycle {cycle}\n"),
            )
            .unwrap();
        }
        let mut seed_provider = ImmediateProvider;
        run_queued_inputs(
            &mut runtime,
            &mut seed_provider,
            ["seed context before the settled read task".to_owned()],
        );
        let mut provider = LongTaskProvider {
            original_input: "Inspect all ten cycle files and report the result.",
            tools: 0,
            summaries: 0,
            output_bytes: 256,
            budget_trace: None,
        };
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["Inspect all ten cycle files and report the result.".to_owned()],
        );
        assert_eq!(provider.tools, 10);
        assert_eq!(provider.summaries, 0);
        assert_eq!(runtime.projection().context_epoch().0, 0);
        let before = runtime.projection().clone();
        let before_items = runtime.product_view().items;
        let before_records = runtime.records().len();

        attach_real_model_budget_consumer(&mut runtime, 16_000);
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_turn_step(
                CommandId::new("pending-budget-command").unwrap(),
                TurnId::new("pending-budget-turn").unwrap(),
                "p".repeat(60 * 1024),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the over-budget pending input must prepare a summary request");
        };
        let summary_assessment = match &request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
                    .budget_assessment()
                    .expect("the summary request uses the real model consumer")
                    .clone()
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        assert!(
            summary_assessment.estimated_tokens() <= summary_assessment.input_ceiling().unwrap()
        );
        let completion = provider.send(request).unwrap();
        let expected_usage = completion
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::UsageObserved {
                    attempt_id: observed_attempt,
                    usage,
                } if observed_attempt == &attempt_id => Some(usage.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(expected_usage.is_empty(), "this fixture reports no usage");
        assert_eq!(
            provider.summaries, 1,
            "the fake Provider returned a summary"
        );
        let error = runtime
            .complete_provider_step(attempt_id.clone(), Ok(completion))
            .unwrap_err();
        assert!(matches!(
            error,
            SessionRuntimeError::Runtime(codepursuit_core::RuntimeDriverError::Context(
                codepursuit_core::ContextError::TokenBudgetExceeded { .. }
            ))
        ));
        let [transaction] = &runtime.records()[before_records..] else {
            panic!("the rejected candidate must add exactly one transaction");
        };
        let [record] = transaction.events() else {
            panic!("the rejected candidate must add exactly one event");
        };
        assert!(matches!(
            record.event(),
            codepursuit_core::ReducerEvent::FailedContextCompactionRecorded {
                attempt_id: recorded_attempt,
                rejection: codepursuit_core::ContextCompactionRejection::CandidateContextBudgetExceeded,
                usage,
                ..
            } if recorded_attempt == &attempt_id && usage == &expected_usage
        ));
        assert!(transaction.ledger().is_empty());
        let after = runtime.projection();
        assert_eq!(after.revision().0, before.revision().0 + 1);
        assert_eq!(after.session_id(), before.session_id());
        assert_eq!(after.current_turn(), before.current_turn());
        assert_eq!(after.context_epoch(), before.context_epoch());
        assert_eq!(
            after.compacted_ledger_entries(),
            before.compacted_ledger_entries()
        );
        assert_eq!(
            after.managed_mutation_states().collect::<Vec<_>>(),
            before.managed_mutation_states().collect::<Vec<_>>()
        );
        assert_eq!(runtime.product_view().items, before_items);
        assert_eq!(runtime.projection().context_epoch().0, 0);
        assert!(!runtime.compaction_in_progress());
        let settled_calls = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .collect::<Vec<_>>();
        assert_eq!(settled_calls.len(), 10);
        assert!(settled_calls.iter().all(|call| matches!(
            call.committed_outcome(),
            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(outcome))
                if outcome.outcome == codepursuit_protocol::EffectOutcome::Applied
        )));

        drop(runtime);
    }

    fn pending_in_turn_compaction(
        runtime: &mut SessionRuntime,
        directory: &std::path::Path,
    ) -> ModelAttemptId {
        let RuntimeStep::ProviderDispatch { attempt_id, .. } =
            pending_in_turn_compaction_step(runtime, directory)
        else {
            unreachable!("the compaction fixture returns a Provider dispatch")
        };
        attempt_id
    }

    fn pending_in_turn_compaction_step(
        runtime: &mut SessionRuntime,
        directory: &std::path::Path,
    ) -> RuntimeStep {
        let mut provider = LongTaskProvider {
            original_input: "Inspect all ten cycle files and report the result.",
            tools: 0,
            summaries: 0,
            output_bytes: 60 * 1024,
            budget_trace: None,
        };
        let mut step = runtime
            .start_turn_step(
                CommandId::new("long-task-command").unwrap(),
                TurnId::new("long-task-turn").unwrap(),
                "Inspect all ten cycle files and report the result.".to_owned(),
                Vec::new(),
            )
            .unwrap();
        for cycle in 1..=5 {
            std::fs::write(
                directory.join(format!("cycle-{cycle}.txt")),
                format!("cycle {cycle}\n"),
            )
            .unwrap();
            let RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } = step
            else {
                panic!("the ordinary task must continue between reads")
            };
            let completion = provider.send(request);
            let RuntimeStep::EffectDispatch(dispatch) = runtime
                .complete_provider_step(attempt_id, completion)
                .unwrap()
            else {
                panic!("the task requests a real file read")
            };
            let request = dispatch.request();
            let (attempt, call, digest, effect) = (
                request.attempt_id().clone(),
                request.intent().tool_call_id().clone(),
                request.intent().digest().clone(),
                request.effect().effect_id().clone(),
            );
            let workspace = runtime.workspace_handle();
            let completion = BuiltinToolExecutor::new(&workspace).execute(*dispatch);
            step = runtime
                .complete_effect_step(attempt, call, digest, effect, completion)
                .unwrap();
            if runtime.compaction_in_progress() {
                break;
            }
        }
        assert!(runtime.compaction_in_progress());
        assert!(matches!(&step, RuntimeStep::ProviderDispatch { .. }));
        step
    }

    #[test]
    fn attached_request_survives_real_tool_cycles_and_repeated_compaction() {
        let (directory, mut runtime) = compaction_runtime("attached-long-task");
        for cycle in 1..=10 {
            std::fs::write(
                directory.join(format!("cycle-{cycle}.txt")),
                format!("cycle {cycle}\n"),
            )
            .unwrap();
        }
        const CONTENT: &str = "Keep every completed read and the original design requirement.";
        std::fs::write(directory.join("requirements.txt"), CONTENT).unwrap();
        const SKILL: &str = "---\nname: inspect\ndescription: Inspect every requested file.\n---\nKeep the requested scope and report actual file evidence.\n";
        std::fs::create_dir_all(directory.join(".agents/skills/inspect")).unwrap();
        std::fs::write(directory.join(".agents/skills/inspect/SKILL.md"), SKILL).unwrap();
        let mut provider = LongTaskProvider {
            original_input: "/skill inspect Inspect all ten cycle files and report the result.",
            tools: 0,
            summaries: 0,
            output_bytes: 60 * 1024,
            budget_trace: None,
        };
        let mut step = runtime
            .start_turn_step(
                CommandId::new("attached-long-start").unwrap(),
                TurnId::new("attached-long-turn").unwrap(),
                provider.original_input.to_owned(),
                vec![
                    codepursuit_core::InputAttachmentPath::new("requirements.txt")
                        .unwrap()
                        .into(),
                ],
            )
            .unwrap();
        std::fs::remove_file(directory.join("requirements.txt")).unwrap();
        std::fs::remove_file(directory.join(".agents/skills/inspect/SKILL.md")).unwrap();
        loop {
            step = match step {
                RuntimeStep::ProviderDispatch {
                    attempt_id,
                    request,
                } => {
                    let context = match &request {
                        ProviderRequest::Start { context, .. }
                        | ProviderRequest::Continue { context, .. } => context,
                        ProviderRequest::NativeContinuation { .. } => {
                            panic!("this fixture expects a compiled context request")
                        }
                    };
                    let attached = context
                        .fragments()
                        .iter()
                        .find_map(|fragment| match fragment.content() {
                            ContextFragmentContent::UserInput { attachments, .. } => {
                                Some(attachments)
                            }
                            _ => None,
                        })
                        .expect(
                            "original request attachments survive ordinary and summary contexts",
                        );
                    assert_eq!(attached.len(), 2);
                    assert_eq!(attached[0].bytes(), SKILL.as_bytes());
                    assert_eq!(attached[1].bytes(), CONTENT.as_bytes());
                    runtime
                        .complete_provider_step(attempt_id, provider.send(request))
                        .unwrap()
                }
                RuntimeStep::EffectDispatch(dispatch) => {
                    let request = dispatch.request();
                    let (attempt, call, digest, effect) = (
                        request.attempt_id().clone(),
                        request.intent().tool_call_id().clone(),
                        request.intent().digest().clone(),
                        request.effect().effect_id().clone(),
                    );
                    let workspace = runtime.workspace_handle();
                    let completion = BuiltinToolExecutor::new(&workspace).execute(*dispatch);
                    runtime
                        .complete_effect_step(attempt, call, digest, effect, completion)
                        .unwrap()
                }
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed)) => {
                    break;
                }
                other => panic!("unexpected attached task state: {other:?}"),
            };
        }
        assert_eq!(provider.tools, 10);
        assert_eq!(provider.summaries, 2);
        let projection = runtime.projection().clone();
        drop(runtime);
        let journal = codepursuit_storage::SqliteRuntimeJournal::open(
            directory.join("runtime.db"),
            projection.session_id().clone(),
        )
        .unwrap();
        let reader = journal
            .attachment_reader(directory.join("runtime.db.cas"))
            .unwrap()
            .unwrap();
        let context = codepursuit_core::ContextCompiler::default()
            .with_attachment_reader(reader)
            .compile(projection.context_epoch(), journal.ledger())
            .unwrap();
        assert!(context.fragments().iter().any(|fragment| matches!(fragment.content(), ContextFragmentContent::UserInput { attachments, .. } if attachments[0].bytes() == SKILL.as_bytes() && attachments[1].bytes() == CONTENT.as_bytes())));
        drop(journal);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_in_turn_compaction_keeps_results_and_ends_the_turn() {
        let (directory, mut runtime) = compaction_runtime("in-turn-failure");
        // Leave a stable margin for the post-compaction follow-up without
        // changing the production admission thresholds.
        attach_real_model_budget_consumer(&mut runtime, 30_000);
        let attempt_id = pending_in_turn_compaction(&mut runtime, &directory);
        let before = runtime.product_view().items;
        let pending_context = runtime
            .product_view()
            .last_context
            .expect("the candidate summary request is observable");
        assert_eq!(
            pending_context.kind,
            crate::ContextDispatchKindView::Compaction
        );
        assert!(pending_context.active);
        let assessment = pending_context
            .budget_assessment
            .expect("the candidate summary uses the real model budget");
        assert!(assessment.estimated_tokens <= assessment.input_ceiling.unwrap());
        let error = runtime
            .complete_provider_step(
                attempt_id,
                Err(RuntimePortError::new("summary request failed")),
            )
            .unwrap_err();
        assert!(matches!(error, SessionRuntimeError::TurnCompaction(_)));
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(problem.message.contains("context compaction failed"));
        assert!(!problem.message.contains("summary request failed"));
        assert!(!runtime.compaction_in_progress());
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Failed)
        );
        assert_eq!(runtime.projection().context_epoch().0, 0);
        assert_eq!(runtime.product_view().items, before);
        let settled_calls = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .collect::<Vec<_>>();
        assert!(!settled_calls.is_empty());
        assert!(settled_calls.iter().all(|call| matches!(
            call.committed_outcome(),
            Some(codepursuit_protocol::CanonicalToolOutcome::Effect(outcome))
                if outcome.outcome == codepursuit_protocol::EffectOutcome::Applied
        )));
        assert!(matches!(
            runtime.recover_step().unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
        ));
        // A failed summary must not leave an oversized Session impossible to use.
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .compact_context_step(CommandId::new("retry-summary-explicitly").unwrap(), None)
            .unwrap()
        else {
            panic!("an explicit compaction can summarize the failed Turn's earlier cycles")
        };
        runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(completed_events(
                    attempt_id,
                    "The first four reads completed.".to_owned(),
                )),
            )
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_turn_step(
                CommandId::new("after-summary-command").unwrap(),
                TurnId::new("after-summary-turn").unwrap(),
                "Continue from the recorded results.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the next user request must fit after explicit compaction")
        };
        let completion = ImmediateProvider.send(request);
        let step = runtime
            .complete_provider_step(attempt_id, completion)
            .unwrap();
        assert!(matches!(
            step,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
        ));
        assert_eq!(runtime.projection().context_epoch().0, 1);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn in_turn_compaction_reports_the_provider_terminal_reason_and_fails_the_turn() {
        let (directory, mut runtime) = compaction_runtime("in-turn-terminal");
        let attempt_id = pending_in_turn_compaction(&mut runtime, &directory);
        let error = runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(vec![
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id,
                        terminal: ProviderTerminal::unknown_lifecycle(
                            "summary response ended before validation",
                        )
                        .unwrap(),
                    },
                ]),
            )
            .unwrap_err();

        assert!(matches!(error, SessionRuntimeError::TurnCompaction(_)));
        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(
            problem
                .message
                .contains("summary response ended before validation"),
            "{}",
            problem.message
        );
        assert!(problem.remediation.contains("/compact"));
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Failed)
        );
        assert_eq!(runtime.projection().context_epoch().0, 0);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn compaction_without_stable_history_has_a_clear_problem() {
        let (directory, mut runtime) = compaction_runtime("no-compaction-history");
        let error = runtime
            .compact_context_step(CommandId::new("no-history-compact").unwrap(), None)
            .unwrap_err();

        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(
            problem
                .message
                .contains("no stable older Turn or settled active Tool cycle"),
            "{}",
            problem.message
        );
        assert!(problem.remediation.contains("complete another Turn"));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn interrupt_before_the_next_turn_discards_a_late_summary_and_pending_attachment() {
        let (directory, mut runtime) = compaction_runtime("pre-turn-interrupt");
        let mut provider = CompactingProvider { requests: 0 };
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["first ".repeat(10 * 1024), "second".repeat(10 * 1024)],
        );
        std::fs::write(
            directory.join("pending.txt"),
            "Do not send after interrupt.",
        )
        .unwrap();
        let before = runtime.projection().clone();
        let items_before = runtime.product_view().items;
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("pre-turn-input").unwrap(),
                TurnId::new("pre-turn-input").unwrap(),
                "third ".repeat(7 * 1024),
                vec![
                    codepursuit_core::InputAttachmentPath::new("pending.txt")
                        .unwrap()
                        .into(),
                ],
            )
            .unwrap()
        else {
            panic!("the next input requires compaction")
        };
        assert!(runtime.compaction_in_progress());
        runtime
            .request_interrupt_step(CommandId::new("pre-turn-stop").unwrap())
            .unwrap();
        let result = runtime.complete_provider_step(
            attempt_id.clone(),
            Ok(completed_events(attempt_id, "late summary".to_owned())),
        );
        assert!(
            result.is_err(),
            "interrupt must not start the pending Turn even when a completed summary arrives"
        );
        assert_eq!(runtime.projection(), &before);
        assert_eq!(runtime.product_view().items, items_before);
        assert!(!runtime.compaction_in_progress());
        assert!(matches!(
            runtime.recover_step().unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
        ));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn interrupt_during_compaction_discards_even_a_completed_summary() {
        let (directory, mut runtime) = compaction_runtime("in-turn-interrupt");
        let attempt_id = pending_in_turn_compaction(&mut runtime, &directory);
        runtime
            .request_interrupt_step(CommandId::new("interrupt-summary").unwrap())
            .unwrap();
        let step = runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(completed_events(attempt_id, "late summary".to_owned())),
            )
            .unwrap();
        assert!(matches!(
            step,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Interrupted))
        ));
        assert_eq!(runtime.projection().context_epoch().0, 0);
        assert!(!runtime.compaction_in_progress());
        assert_eq!(
            runtime
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .len(),
            5
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_settles_unsent_in_turn_compaction_without_provider_dispatch() {
        let (directory, mut runtime) = compaction_runtime("unsent-in-turn-compaction");
        let step = pending_in_turn_compaction_step(&mut runtime, &directory);
        let attempts = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .len();
        interrupt_undispatched_step(&mut runtime, step).unwrap();
        assert!(!runtime.compaction_in_progress());
        assert_eq!(runtime.projection().context_epoch().0, 0);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Interrupted));
        assert_eq!(turn.attempts().len(), attempts);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_discards_unsent_idle_compaction_without_provider_dispatch() {
        let (directory, mut runtime) = compaction_runtime("unsent-idle-compaction");
        let mut provider = ImmediateProvider;
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["first".to_owned(), "second".to_owned()],
        );
        let before = runtime.projection().clone();
        let step = runtime
            .compact_context_step(CommandId::new("unsent-idle-compact").unwrap(), None)
            .unwrap();
        assert!(runtime.compaction_in_progress());
        interrupt_undispatched_step(&mut runtime, step).unwrap();
        assert!(!runtime.compaction_in_progress());
        assert_eq!(runtime.projection(), &before);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_compaction_carries_focus_and_commits_one_summary() {
        let (directory, mut runtime) = compaction_runtime("explicit-compaction");
        let mut provider = ImmediateProvider;
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["first".to_owned(), "second".to_owned()],
        );

        let step = runtime
            .compact_context_step(
                CommandId::new("explicit-compact-command").unwrap(),
                Some("preserve test failures".to_owned()),
            )
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = step
        else {
            panic!("explicit compaction must dispatch one Provider request")
        };
        let context = match request {
            ProviderRequest::Start { context, .. } => context,
            ProviderRequest::Continue { .. } => panic!("compaction starts a fresh request"),
            ProviderRequest::NativeContinuation { .. } => {
                panic!("compaction starts a fresh request")
            }
        };
        assert!(matches!(
            context.fragments().last().unwrap().content(),
            ContextFragmentContent::Text(text)
                if text.ends_with("Focus: preserve test failures")
        ));
        runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(completed_events(attempt_id, "focused summary".to_owned())),
            )
            .unwrap();

        let view = runtime.product_view();
        assert_eq!(runtime.projection().context_epoch().0, 1);
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(item.content, ProductViewContent::ContextSummary { .. }))
                .count(),
            1
        );
        assert_eq!(
            view.last_context.as_ref().map(|context| context.kind),
            Some(crate::ContextDispatchKindView::Compaction)
        );
        assert!(!view.last_context.unwrap().active);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_compaction_reports_the_provider_terminal_reason() {
        let (directory, mut runtime) = compaction_runtime("explicit-compaction-terminal");
        let mut provider = ImmediateProvider;
        run_queued_inputs(
            &mut runtime,
            &mut provider,
            ["first".to_owned(), "second".to_owned()],
        );

        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .compact_context_step(CommandId::new("explicit-terminal-command").unwrap(), None)
            .unwrap()
        else {
            panic!("explicit compaction must dispatch one Provider request")
        };
        let error = runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(vec![
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id,
                        terminal: ProviderTerminal::unknown_lifecycle(
                            "summary was rejected by policy",
                        )
                        .unwrap(),
                    },
                ]),
            )
            .unwrap_err();

        let problem = session_problem(&error);
        assert_eq!(problem.code, "session.compaction_failed");
        assert!(
            problem.message.contains("summary was rejected by policy"),
            "{}",
            problem.message
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn compact_command_accepts_an_optional_trimmed_focus() {
        assert_eq!(compact_focus("/compact"), Some(None));
        assert_eq!(
            compact_focus("  /compact   keep current failures  "),
            Some(Some("keep current failures".to_owned()))
        );
        assert_eq!(compact_focus("/compaction"), None);
    }

    #[test]
    fn owner_stop_returns_fitted_result_for_near_limit_already_terminal_task() {
        run_owner_coding_control_case(OwnerCodingControlCase::StopTerminal);
        run_owner_coding_control_case(OwnerCodingControlCase::StopRunning);
    }

    #[test]
    fn coding_wait_finalizes_memory_completion_after_parent_commit() {
        run_owner_coding_control_case(OwnerCodingControlCase::WaitMemoryCompletion);
    }

    #[test]
    fn coding_wait_terminal_commit_error_exits_without_success_result() {
        run_owner_coding_control_case(OwnerCodingControlCase::WaitCommitError);
    }

    #[test]
    fn coding_stop_journal_error_exits_without_follow_up_or_reconcile() {
        run_owner_coding_control_case(OwnerCodingControlCase::StopRequestError);
    }

    #[test]
    fn coding_release_journal_error_exits_without_follow_up_or_reconcile() {
        run_owner_coding_control_case(OwnerCodingControlCase::ReleaseError);
    }

    #[derive(Clone, Copy)]
    enum OwnerCodingControlCase {
        StopTerminal,
        StopRunning,
        WaitMemoryCompletion,
        WaitCommitError,
        StopRequestError,
        ReleaseError,
    }

    fn run_owner_coding_control_case(case: OwnerCodingControlCase) {
        let release_error = matches!(case, OwnerCodingControlCase::ReleaseError);
        let stop_error = matches!(case, OwnerCodingControlCase::StopRequestError);
        let already_terminal =
            matches!(case, OwnerCodingControlCase::StopTerminal) || release_error;
        let wait_case = matches!(
            case,
            OwnerCodingControlCase::WaitMemoryCompletion | OwnerCodingControlCase::WaitCommitError
        );
        let fail_commit = matches!(case, OwnerCodingControlCase::WaitCommitError);
        let operation = if release_error {
            crate::coding_child::CODING_RELEASE_OPERATION
        } else if wait_case {
            crate::coding_child::CODING_WAIT_OPERATION
        } else {
            crate::coding_child::CODING_STOP_OPERATION
        };
        use crate::coding_tasks::{BackgroundCodingCompletion, CodingTaskControl};
        use codepursuit_storage::{
            BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat,
            BackgroundCodingRootSpec, BackgroundCodingTaskSpec, BackgroundCodingTaskState,
            SqliteRuntimeJournal,
        };

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-coding-stop-near-limit-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let _cleanup = crate::cli::live_signal_tests::ReviewTestRoot(directory.clone());
        let database = directory.join("runtime.db");
        let session_id = SessionId::new("coding-stop-limit-parent").unwrap();
        let workspace_id = WorkspaceId::new("coding-stop-limit-workspace").unwrap();
        let child = SessionId::new("coding-0123456789abcdef01234567").unwrap();
        let task_id = "coding-task-0123456789abcdef01234567";
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let runtime = SessionRuntime::create(
            &database,
            &directory,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let allocated =
            crate::coding_workspace::allocate_coding_workspace(&database, &child, &workspace_id)
                .unwrap();
        let root = BackgroundCodingRootSpec {
            child_session_id: child.as_str().to_owned(),
            root_owner_task_id: task_id.to_owned(),
            base_commit: "a".repeat(40),
            object_format: BackgroundCodingObjectFormat::Sha1,
            materialization_policy: BackgroundCodingMaterializationPolicy {
                autocrlf: "false".to_owned(),
                eol: "lf".to_owned(),
                safecrlf: "false".to_owned(),
                check_roundtrip_encoding: "SHIFT-JIS".to_owned(),
            },
            owner_container_path: allocated.container_path.to_str().unwrap().to_owned(),
            owner_container_identity: allocated.container_identity.clone(),
            workspace_id: workspace_id.as_str().to_owned(),
            root_identity: allocated.root_identity.clone(),
        };
        let mut task = BackgroundCodingTaskSpec {
            task_id: task_id.to_owned(),
            child_session_id: child.as_str().to_owned(),
            turn_id: "earlier-turn".to_owned(),
            attempt_id: "earlier-attempt".to_owned(),
            tool_call_id: "earlier-call".to_owned(),
            effect_id: "earlier-effect".to_owned(),
            intent_digest: "earlier-intent".to_owned(),
            task: "edit".to_owned(),
            acceptance: "check".to_owned(),
            model: "fixture".to_owned(),
            effort: None,
            child_turn_id: "child-turn".to_owned(),
            start_command_id: "child-command".to_owned(),
            deadline_at_milliseconds: i64::MAX,
        };
        let empty = json!({"summary": "", "summary_truncated": false, "outcome": "failed", "verification": []});
        let terminal = json!({
            "summary": "x".repeat(65_510 - empty.to_string().len()),
            "summary_truncated": false,
            "outcome": "failed",
            "verification": []
        })
        .to_string();
        assert_eq!(terminal.len(), 65_510);
        // Seed the old terminal before attaching the runtime registry; the Owner
        // remains the only journal writer while its stop effect is dispatched.
        let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
        crate::coding_child::record_coding_task_launch_for_test(
            &mut journal,
            runtime.workspace_handle(),
            &descriptor,
            &root,
            &mut task,
        );
        drop(journal);
        drop(runtime);
        let mut runtime = SessionRuntime::open(
            &database,
            &directory,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        // Recovery has loaded the original intent before this live task exists.
        let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
        journal
            .prepare_background_coding_task(&root, &task)
            .unwrap();
        if already_terminal {
            journal
                .record_background_coding_task_terminal(
                    task_id,
                    BackgroundCodingTaskState::Failed,
                    &terminal,
                    None,
                )
                .unwrap();
        }
        drop(journal);
        if fail_commit {
            rusqlite::Connection::open(&database).unwrap().execute_batch(
                "CREATE TRIGGER fail_coding_terminal BEFORE UPDATE OF terminal_json ON background_coding_tasks
                 WHEN NEW.terminal_json IS NOT NULL BEGIN SELECT RAISE(ABORT, 'forced-coding-terminal-error'); END;"
            ).unwrap();
        }
        if stop_error || release_error {
            let trigger = if stop_error {
                "CREATE TRIGGER fail_stop_request BEFORE UPDATE OF state ON background_coding_tasks
                 WHEN NEW.state = 'stop_requested' BEGIN SELECT RAISE(ABORT, 'forced stop-request failure'); END;"
            } else {
                "CREATE TRIGGER fail_root_release BEFORE UPDATE OF lifetime ON background_coding_roots
                 WHEN NEW.lifetime = 'release_pending' BEGIN SELECT RAISE(ABORT, 'forced root-release failure'); END;"
            };
            rusqlite::Connection::open(&database)
                .unwrap()
                .execute_batch(trigger)
                .unwrap();
        }
        let registry = Arc::new(crate::coding_child::CodingChildRegistry::new(
            runtime.workspace_handle(),
            database.with_added_extension("coding-data"),
            session_id,
            descriptor,
            WorkspaceInstructionPolicy::Disabled,
            |_| {
                Err(RuntimePortError::new(
                    "terminal task must not start a Provider",
                ))
            },
        ));
        runtime.attach_coding_child_registry(Arc::clone(&registry));
        let (complete_sender, complete_receiver) = mpsc::sync_channel(1);
        if !already_terminal {
            let cancellation = ProcessCancellation::default();
            let control = Arc::new(CodingTaskControl::new(
                task_id.to_owned(),
                Instant::now() + Duration::from_secs(5),
                cancellation.clone(),
                Arc::new(|| {}),
            ));
            let worker_control = Arc::clone(&control);
            let worker_terminal = terminal.clone();
            let worker = thread::spawn(move || {
                if wait_case {
                    complete_receiver
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                } else {
                    while !cancellation.is_cancelled() {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                worker_control.complete(BackgroundCodingCompletion {
                    state: if wait_case {
                        BackgroundCodingTaskState::Failed
                    } else {
                        BackgroundCodingTaskState::Cancelled
                    },
                    terminal_json: worker_terminal,
                    observed_end_sequence: None,
                });
            });
            let (response_sender, _responses) = mpsc::sync_channel(1);
            assert!(
                registry
                    .coding_tasks()
                    .register(
                        task_id.to_owned(),
                        child.as_str().to_owned(),
                        control,
                        response_sender,
                        worker,
                    )
                    .is_ok()
            );
        }
        runtime.set_coding_child_enabled(true);
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("stop-limit-command").unwrap(),
                TurnId::new("stop-limit-turn").unwrap(),
                "Stop the already settled task.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the parent turn must dispatch")
        };
        let RuntimeStep::EffectDispatch(effect) = runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(terminal_tool_events(
                    attempt_id,
                    "stop-limit-call",
                    operation,
                    if release_error {
                        json!({"child_session_id": child.as_str()})
                    } else if wait_case {
                        json!({"task_id": task_id, "timeout_ms": 30000})
                    } else {
                        json!({"task_id": task_id})
                    },
                )),
            )
            .unwrap()
        else {
            panic!("stop must dispatch as a real Owner effect")
        };
        let (sender, receiver) = mpsc::sync_channel(4);
        struct ControlAdapter<'a> {
            sender: &'a SyncSender<OwnerEvent<()>>,
            receiver: &'a Receiver<OwnerEvent<()>>,
            complete: Option<SyncSender<()>>,
            saw_stale: bool,
            problems: Vec<String>,
        }
        impl OwnerAdapter for ControlAdapter<'_> {
            type Input = ();
            type Metadata = ();
            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }
            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }
            fn accepted(&mut self, _: &()) -> io::Result<()> {
                Ok(())
            }
            fn action(
                &mut self,
                _: (),
                runtime: &mut SessionRuntime,
            ) -> io::Result<OwnerAction<()>> {
                // Hold the Owner between its reconcile passes. The real wait
                // worker must assemble its result before the parent can commit.
                self.complete.take().unwrap().send(()).unwrap();
                let event = self.receiver.recv_timeout(Duration::from_secs(10)).unwrap();
                let OwnerEvent::EffectDone {
                    completion: Ok(Ok(result)),
                    ..
                } = &event
                else {
                    panic!("expected the actual wait worker's completion");
                };
                assert_eq!(result.outcome(), EffectOutcome::Applied);
                let ToolResultContent::Json(text) = result.result().content() else {
                    panic!("wait result is JSON")
                };
                let stale: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(stale["settling"], true);
                assert_eq!(stale["state"], "preparing");
                assert!(stale.get("summary").is_none());
                assert!(runtime.product_view().items.iter().all(|item| {
                    !matches!(&item.content, ProductViewContent::Tool(tool) if tool.tool_call_id.as_str() == "stop-limit-call" && tool.outcome.is_some())
                }));
                self.saw_stale = true;
                self.sender.send(event).unwrap();
                Ok(OwnerAction::Ignore)
            }
            fn state_changed(
                &mut self,
                runtime: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                Ok(
                    if runtime
                        .projection()
                        .current_turn()
                        .and_then(|turn| turn.terminal())
                        .is_some()
                    {
                        OwnerControl::Exit
                    } else {
                        OwnerControl::Continue
                    },
                )
            }
            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                self.problems.push(problem.message.clone());
                Ok(())
            }
        }
        let mut adapter = ControlAdapter {
            sender: &sender,
            receiver: &receiver,
            complete: Some(complete_sender),
            saw_stale: false,
            problems: Vec::new(),
        };
        if wait_case {
            sender.send(OwnerEvent::Input(())).unwrap();
        }
        struct StopResultProvider {
            operation: &'static str,
            requests: usize,
        }
        impl ProviderPort for StopResultProvider {
            fn send(
                &mut self,
                request: ProviderRequest,
            ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
                self.requests += 1;
                Ok(completed_events(
                    request.attempt_id().clone(),
                    "stop recorded".to_owned(),
                ))
            }
            fn cancel(
                &mut self,
                _: &ModelAttemptId,
            ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
                Ok(ProviderCancellationOutcome::LocalTransportAborted)
            }
        }
        impl CancellableProviderPort for StopResultProvider {
            type Cancellation = NoopCancellation;
            fn prepare_dispatch(&mut self) -> Self::Cancellation {
                NoopCancellation
            }
            fn set_tool_directory(
                &mut self,
                tools: Vec<ProviderToolDefinition>,
            ) -> Result<(), RuntimePortError> {
                assert!(tools.iter().any(|tool| tool.name() == self.operation));
                Ok(())
            }
        }
        let mut provider = StopResultProvider {
            operation,
            requests: 0,
        };
        let outcome = drive_dispatches(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
            RuntimeStep::EffectDispatch(effect),
            Ok(OwnerControl::Continue),
        );
        if wait_case {
            assert!(adapter.saw_stale);
        }
        if stop_error || release_error {
            let error = outcome.expect_err("coding journal failure must exit the Owner");
            assert_eq!(error.to_string(), "the Session storage operation failed");
            assert_eq!(
                provider.requests, 0,
                "journal failure dispatched a follow-up"
            );
            assert!(runtime.product_view().items.iter().all(|item| {
                !matches!(&item.content, ProductViewContent::Tool(tool) if tool.tool_call_id.as_str() == "stop-limit-call" && tool.outcome.is_some())
            }));
            let connection = rusqlite::Connection::open(&database).unwrap();
            let before: (String, Option<String>) = connection
                .query_row(
                    "SELECT state, terminal_json FROM background_coding_tasks WHERE task_id = ?1",
                    [task_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(before.0, if release_error { "failed" } else { "preparing" });
            assert_eq!(
                before.1.as_deref(),
                release_error.then_some(terminal.as_str())
            );
            assert!(runtime.reconcile_background_coding_tasks().is_err());
            let after: (String, Option<String>) = connection
                .query_row(
                    "SELECT state, terminal_json FROM background_coding_tasks WHERE task_id = ?1",
                    [task_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(before, after);
            assert!(std::path::Path::new(&root.owner_container_path).exists());
            drop(connection);
            drop(adapter);
            drop(runtime);
            drop(registry);
            drop(allocated);
            return;
        }
        if fail_commit {
            let error = outcome.expect_err("terminal journal failure must exit the Owner");
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(error.to_string(), "the Session storage operation failed");
            assert_eq!(
                provider.requests, 0,
                "journal failure must not dispatch a follow-up"
            );
            let conn = rusqlite::Connection::open(&database).unwrap();
            let stored: Option<String> = conn
                .query_row(
                    "SELECT terminal_json FROM background_coding_tasks WHERE task_id = ?1",
                    [task_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(stored.is_none());
            assert!(runtime.product_view().items.iter().all(|item| {
                !matches!(&item.content, ProductViewContent::Tool(tool) if tool.tool_call_id.as_str() == "stop-limit-call" && tool.outcome.is_some())
            }));
            assert!(registry.coding_tasks().completion(task_id).is_some());
            assert!(
                registry
                    .coding_tasks()
                    .durable_task(task_id)
                    .unwrap()
                    .terminal_json
                    .is_none()
            );
            drop(conn);
            drop(adapter);
            drop(registry);
            drop(runtime);
            drop(allocated);
            return;
        }
        outcome.unwrap();
        assert_eq!(provider.requests, 1);
        let view = runtime.product_view();
        let tool = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                ProductViewContent::Tool(tool)
                    if tool.tool_call_id.as_str() == "stop-limit-call" =>
                {
                    Some(tool)
                }
                _ => None,
            })
            .expect("stop result must be recorded");
        let result = launch_result(tool, EffectOutcome::Applied);
        assert_eq!(result["task_id"], task_id);
        assert_eq!(
            result["state"],
            if already_terminal || wait_case {
                "failed"
            } else {
                "cancelled"
            }
        );
        assert!(result.get("settling").is_none());
        assert!(result.get("wait_expired").is_none());
        assert_eq!(result["summary_truncated"], true);
        assert!(result.to_string().len() <= 65_536);
        assert!(adapter.problems.is_empty());
        drop(allocated);
        drop(runtime);
    }

    #[test]
    fn active_coding_child_is_cancelled_and_joined_when_cli_input_closes() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-coding-child-input-close-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let session_id = SessionId::new("coding-child-input-close-parent").unwrap();
        let workspace_id = WorkspaceId::new("coding-child-input-close-workspace").unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let (child_started_sender, child_started_receiver) = mpsc::sync_channel(1);
        let child_started_sender = Arc::new(Mutex::new(Some(child_started_sender)));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let factory_sender = Arc::clone(&child_started_sender);
        let factory_gate = Arc::clone(&gate);
        let registry = Arc::new(crate::coding_child::CodingChildRegistry::new(
            runtime.workspace_handle(),
            directory.join("child-sessions"),
            session_id,
            descriptor,
            WorkspaceInstructionPolicy::Disabled,
            move |_descriptor| {
                Ok(Box::new(WaitingCodingChildProvider {
                    started: factory_sender.lock().unwrap().take(),
                    gate: Arc::clone(&factory_gate),
                })
                    as Box<dyn crate::research::ChildProvider>)
            },
        ));
        runtime.attach_coding_child_registry(registry);
        runtime.set_coding_child_enabled(true);

        let mut provider = CodingChildLaunchProvider { requests: 0 };
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_turn_step(
                CommandId::new("coding-child-input-close-start").unwrap(),
                TurnId::new("coding-child-input-close-turn").unwrap(),
                "Delegate the bounded child task.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the parent task must dispatch before launching a child")
        };
        let RuntimeStep::EffectDispatch(effect) = runtime
            .complete_provider_step(attempt_id, provider.send(request))
            .unwrap()
        else {
            panic!("the canonical agent.coding call must start a child effect")
        };

        let (sender, receiver) = mpsc::sync_channel(4);
        let close_input_sender = sender.clone();
        let input_closer = thread::spawn(move || {
            child_started_receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("the coding child must be executing its Provider request");
            close_input_sender
                .send(OwnerEvent::Input(CloseCodingChildInput))
                .expect("the owner must still accept the CLI close action");
        });
        let mut adapter = CodingChildCloseAdapter {
            interactions_available: true,
            problems: Vec::new(),
        };
        let exit = drive_dispatches(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
            RuntimeStep::EffectDispatch(effect),
            Ok(OwnerControl::Continue),
        )
        .unwrap();
        input_closer.join().unwrap();

        assert!(exit, "the parent Turn and child effect worker must join");
        assert!(!adapter.interactions_available);
        assert!(adapter.problems.is_empty());
        assert_eq!(provider.requests, 2);
        assert!(*gate.0.lock().unwrap(), "the child Provider was cancelled");
        assert_eq!(
            runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal()),
            Some(TurnTerminalState::Committed)
        );

        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    const CHILD_RESPONSE_RETRY_NOTE: &str = "Keep the shell command denied and use managed edits.";

    struct ApprovalRetryChildProvider {
        requests: usize,
    }

    impl ProviderPort for ApprovalRetryChildProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let (attempt_id, context) = match &request {
                ProviderRequest::Start {
                    attempt_id,
                    context,
                }
                | ProviderRequest::Continue {
                    attempt_id,
                    context,
                } => (attempt_id.clone(), context),
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            self.requests += 1;
            if self.requests == 1 {
                Ok(terminal_tool_events(
                    attempt_id,
                    "coding-child-response-retry-call",
                    PROCESS_RUN_OPERATION,
                    serde_json::json!({
                        "schema_version": 1,
                        "argv": ["/bin/sh", "-c", "printf denied > denied-effect.txt"],
                        "timeout_ms": 1_000
                    }),
                ))
            } else {
                assert_eq!(self.requests, 2);
                assert!(context.fragments().iter().any(|fragment| matches!(
                    fragment.content(),
                    ContextFragmentContent::Text(text) if text == CHILD_RESPONSE_RETRY_NOTE
                )));
                Ok(completed_events(
                    attempt_id,
                    "The denied command was replaced with a managed edit.".to_owned(),
                ))
            }
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for ApprovalRetryChildProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    struct CodingChildApprovalRetryInput;

    struct CodingChildApprovalRetryAdapter {
        sender: SyncSender<OwnerEvent<CodingChildApprovalRetryInput>>,
        prompt: Option<CodingChildPrompt>,
        responses: VecDeque<CodingChildResponse>,
        submitted: Vec<CodingChildResponse>,
        updates: Vec<CodingChildPromptUpdate>,
        rejected_once: bool,
        retried: bool,
    }

    impl CodingChildApprovalRetryAdapter {
        fn queue_response(&mut self, response: CodingChildResponse) -> io::Result<()> {
            self.responses.push_back(response);
            self.sender
                .send(OwnerEvent::Input(CodingChildApprovalRetryInput))
                .map_err(|_| io::Error::other("owner stopped before coding child response"))
        }
    }

    impl OwnerAdapter for CodingChildApprovalRetryAdapter {
        type Input = CodingChildApprovalRetryInput;
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            _runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            let response = self
                .responses
                .pop_front()
                .expect("a queued coding child response is available");
            self.submitted.push(response.clone());
            Ok(OwnerAction::CodingChildResponse {
                response: Box::new(response),
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn supports_coding_child_interactions(&self) -> bool {
            true
        }

        fn coding_child_prompt_changed(
            &mut self,
            _runtime: &SessionRuntime,
            update: CodingChildPromptUpdate,
        ) -> io::Result<()> {
            self.updates.push(update.clone());
            match update {
                CodingChildPromptUpdate::Changed(Some(prompt)) => {
                    self.prompt = Some(*prompt.clone());
                    if !self.rejected_once {
                        self.rejected_once = true;
                        self.queue_response(CodingChildResponse {
                            binding: prompt.binding.clone(),
                            decision: ApprovalDecision::AllowOnce,
                            rejection_note: Some(CHILD_RESPONSE_RETRY_NOTE.to_owned()),
                        })?;
                    }
                }
                CodingChildPromptUpdate::StaleResponse if !self.retried => {
                    self.retried = true;
                    let prompt = self
                        .prompt
                        .as_ref()
                        .expect("rejected response leaves the same prompt active");
                    self.queue_response(CodingChildResponse {
                        binding: prompt.binding.clone(),
                        decision: ApprovalDecision::Deny,
                        rejection_note: Some(CHILD_RESPONSE_RETRY_NOTE.to_owned()),
                    })?;
                }
                CodingChildPromptUpdate::Changed(None) => self.prompt = None,
                CodingChildPromptUpdate::ResponseAccepted(_)
                | CodingChildPromptUpdate::ResponseRejected(_)
                | CodingChildPromptUpdate::StaleResponse => {}
            }
            Ok(())
        }

        fn state_changed(
            &mut self,
            _runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            _problem: &InterfaceProblem,
        ) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn coding_child_response_waits_for_runtime_confirmation_and_can_retry_after_rejection() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-owner-coding-child-response-retry-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let session_id = SessionId::new("coding-child-response-retry-parent").unwrap();
        let workspace_id = WorkspaceId::new("coding-child-response-retry-workspace").unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::profile("fixture-account").unwrap(),
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let mut runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Interactive,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let child_state_root = directory.join("child-sessions");
        let child_requests = Arc::new(AtomicU64::new(0));
        let child_request_count = Arc::clone(&child_requests);
        let registry = Arc::new(crate::coding_child::CodingChildRegistry::new(
            runtime.workspace_handle(),
            child_state_root,
            session_id.clone(),
            descriptor.clone(),
            WorkspaceInstructionPolicy::Disabled,
            move |_descriptor| {
                child_request_count.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(ApprovalRetryChildProvider { requests: 0 })
                    as Box<dyn crate::research::ChildProvider>)
            },
        ));
        runtime.attach_coding_child_registry(registry);
        runtime.set_coding_child_enabled(true);

        let mut provider = CodingChildLaunchProvider { requests: 0 };
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_turn_step(
                CommandId::new("coding-child-response-retry-start").unwrap(),
                TurnId::new("coding-child-response-retry-turn").unwrap(),
                "Delegate the command review task.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the parent task must dispatch before launching a child")
        };
        let planned = runtime
            .complete_provider_step(attempt_id.clone(), provider.send(request))
            .unwrap();
        let planned = match planned {
            RuntimeStep::Blocked(RuntimeProgress::ApprovalPending {
                approval_id,
                intent_digest,
                ..
            }) => runtime
                .approval_step(
                    CommandId::new("coding-child-response-retry-parent-approval").unwrap(),
                    approval_id,
                    intent_digest,
                    ApprovalDecision::AllowOnce,
                    None,
                )
                .unwrap(),
            step => step,
        };
        let RuntimeStep::EffectDispatch(effect) = planned else {
            panic!("the authorized coding call must start its child effect")
        };
        let (sender, receiver) = mpsc::sync_channel(4);
        let mut adapter = CodingChildApprovalRetryAdapter {
            sender: sender.clone(),
            prompt: None,
            responses: VecDeque::new(),
            submitted: Vec::new(),
            updates: Vec::new(),
            rejected_once: false,
            retried: false,
        };
        let exited = drive_dispatches(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
            RuntimeStep::EffectDispatch(effect),
            Ok(OwnerControl::Continue),
        )
        .unwrap();

        assert!(!exited);
        assert!(adapter.rejected_once && adapter.retried);
        assert_eq!(adapter.submitted.len(), 2);
        assert_eq!(adapter.submitted[0].binding, adapter.submitted[1].binding);
        assert_eq!(adapter.submitted[0].decision, ApprovalDecision::AllowOnce);
        assert_eq!(
            adapter.submitted[0].rejection_note.as_deref(),
            Some(CHILD_RESPONSE_RETRY_NOTE)
        );
        assert_eq!(adapter.submitted[1].decision, ApprovalDecision::Deny);
        assert_eq!(
            adapter.submitted[1].rejection_note.as_deref(),
            Some(CHILD_RESPONSE_RETRY_NOTE)
        );
        let stale_index = adapter
            .updates
            .iter()
            .position(|update| matches!(update, CodingChildPromptUpdate::StaleResponse))
            .expect("the rejected runtime command must release the exact queued response");
        let accepted_index = adapter
            .updates
            .iter()
            .position(|update| matches!(update, CodingChildPromptUpdate::ResponseAccepted(_)))
            .expect("the retry is acknowledged after its durable child resolution");
        assert!(stale_index < accepted_index);
        assert_eq!(
            adapter
                .updates
                .iter()
                .filter(|update| matches!(update, CodingChildPromptUpdate::ResponseAccepted(_)))
                .count(),
            1,
            "queueing the rejected response must not report acceptance"
        );
        assert_eq!(child_requests.load(Ordering::SeqCst), 1);
        assert_eq!(provider.requests, 2);
        assert!(
            !directory.join("denied-effect.txt").exists(),
            "the retried denial must leave the proposed process effect unexecuted"
        );
        assert_eq!(
            runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal()),
            Some(TurnTerminalState::Committed)
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

pub(crate) enum BoundedLine {
    Eof,
    Line,
    TooLarge,
}

pub(crate) fn read_bounded_line(
    input: &mut dyn BufRead,
    line: &mut Vec<u8>,
    maximum_bytes: usize,
) -> io::Result<BoundedLine> {
    line.clear();
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line
            });
        }
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len().saturating_add(end) > maximum_bytes {
            let ended = available[..end].ends_with(b"\n");
            input.consume(end);
            if !ended {
                drain_line(input)?;
            }
            line.clear();
            return Ok(BoundedLine::TooLarge);
        }
        line.extend_from_slice(&available[..end]);
        let ended = available[..end].ends_with(b"\n");
        input.consume(end);
        if ended {
            return Ok(BoundedLine::Line);
        }
    }
}

fn drain_line(input: &mut dyn BufRead) -> io::Result<()> {
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        let ended = available[..end].ends_with(b"\n");
        input.consume(end);
        if ended {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LiveSignalSlot, RewindRequest, parse_rewind_command, resume_dispatch_worker,
        review_preflight_allows_child_start, run_dispatch_worker,
    };
    use codepursuit_core::RuntimePortError;
    use codepursuit_protocol::{ModelAttemptId, ProviderLiveSignal};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn signal(text: &str) -> ProviderLiveSignal {
        ProviderLiveSignal::new(
            ModelAttemptId::new("live-slot-attempt").unwrap(),
            text.to_owned(),
            String::new(),
            Vec::new(),
        )
    }

    #[test]
    fn dispatch_worker_panic_resumes_on_the_owner_thread() {
        let completion = run_dispatch_worker::<()>(|| panic!("injected worker panic"));
        let panic = catch_unwind(AssertUnwindSafe(|| {
            let _ = resume_dispatch_worker(completion);
        }))
        .unwrap_err();
        assert_eq!(
            panic.downcast_ref::<&str>().copied(),
            Some("injected worker panic")
        );
    }

    #[test]
    fn dispatch_worker_preserves_runtime_port_errors() {
        let completion =
            run_dispatch_worker::<()>(|| Err(RuntimePortError::new("injected Provider failure")));
        let error = resume_dispatch_worker(completion).unwrap_err();
        assert_eq!(error.detail(), "injected Provider failure");
    }

    #[test]
    fn live_signal_slot_keeps_only_the_latest_snapshot() {
        let slot = LiveSignalSlot::default();
        for index in 0..1_000 {
            slot.publish(signal(&format!("snapshot-{index}")));
        }

        let (latest, stats) = slot.take().unwrap();
        assert_eq!(latest.assistant_text, "snapshot-999");
        assert_eq!(stats.published, 1_000);
        assert_eq!(stats.coalesced, 999);
        assert_eq!(stats.delivered, 1);
        assert_eq!(stats.dropped, 0);
        assert!(slot.take().is_none());
    }

    #[test]
    fn disconnect_counts_one_undelivered_latest_snapshot() {
        let slot = LiveSignalSlot::default();
        slot.publish(signal("first"));
        slot.publish(signal("latest"));

        let stats = slot.discard();
        assert_eq!(stats.published, 2);
        assert_eq!(stats.coalesced, 1);
        assert_eq!(stats.delivered, 0);
        assert_eq!(stats.dropped, 1);
    }

    #[test]
    fn rewind_command_defaults_to_preview_and_accepts_explicit_target() {
        assert!(matches!(
            parse_rewind_command("/rewind").unwrap(),
            RewindRequest::Preview {
                checkpoint_id: None
            }
        ));
        let request = parse_rewind_command("/rewind --to task:checkpoint:r7").unwrap();
        assert!(matches!(
            request,
            RewindRequest::Preview {
                checkpoint_id: Some(ref id)
            } if id.as_str() == "task:checkpoint:r7"
        ));
        let request = parse_rewind_command("/rewind --apply --to task:checkpoint:r7").unwrap();
        assert!(matches!(
            request,
            RewindRequest::Apply {
                checkpoint_id: Some(ref id)
            } if id.as_str() == "task:checkpoint:r7"
        ));
    }

    #[test]
    fn rewind_command_rejects_implicit_apply_targets_and_duplicates() {
        assert!(parse_rewind_command("/rewind task:checkpoint:r7").is_err());
        assert!(parse_rewind_command("/rewind --apply --apply").is_err());
        assert!(parse_rewind_command("/rewind --to one --to two").is_err());
    }

    #[test]
    fn accepted_preflight_cancellation_blocks_child_after_successful_listing() {
        assert!(!review_preflight_allows_child_start(true, false, false));
        assert!(!review_preflight_allows_child_start(false, false, true));
        assert!(!review_preflight_allows_child_start(false, true, false));
        assert!(review_preflight_allows_child_start(false, false, false));
    }
}

#[cfg(test)]
mod local_shell_owner_tests {
    mod recovery;

    use super::*;
    use crate::{BuiltinToolPolicy, SessionApproval, WorkspaceInstructionPolicy};
    use codepursuit_core::{
        ContextFragmentContent, ContextFragmentKind, ProviderCancellationOutcome, ProviderEvent,
        ProviderRequest, ProviderTerminal,
    };
    use codepursuit_protocol::{AssistantItemId, CanonicalToolOutcome, WorkspaceId};
    use codepursuit_storage::SessionDescriptor;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::Sender;

    struct LocalNoopCancellation;

    impl DispatchCancellation for LocalNoopCancellation {
        fn cancel(&self) {}
    }

    #[test]
    fn active_parent_event_presents_each_background_coding_approval() {
        struct PromptAdapter(Vec<String>);
        impl OwnerAdapter for PromptAdapter {
            type Input = ();
            type Metadata = ();
            fn initial_state(&mut self, _: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }
            fn input_closed(&mut self, _: &SessionRuntime) -> io::Result<()> {
                Ok(())
            }
            fn action(&mut self, _: (), _: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
                Ok(OwnerAction::Ignore)
            }
            fn accepted(&mut self, _: &()) -> io::Result<()> {
                Ok(())
            }
            fn state_changed(
                &mut self,
                _: &SessionRuntime,
                _: EventSequence,
            ) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }
            fn problem(
                &mut self,
                _: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                panic!("unexpected problem: {}", problem.message)
            }
            fn background_coding_prompt_changed(
                &mut self,
                _: &SessionRuntime,
                task_id: &str,
                update: CodingChildPromptUpdate,
            ) -> io::Result<()> {
                assert!(matches!(update, CodingChildPromptUpdate::Changed(Some(_))));
                self.0.push(task_id.to_owned());
                Ok(())
            }
        }
        let (root, session, _, _, mut runtime) = runtime_fixture(
            "two-coding-prompts",
            BuiltinToolPolicy::Coding,
            SessionApproval::Interactive,
        );
        for suffix in ["a", "b"] {
            let task_id = format!("task-{suffix}");
            let binding = crate::coding_child::CodingChildPromptBinding {
                parent: CodingChildLaunchBinding {
                    parent_session_id: session.clone(),
                    parent_turn_id: TurnId::new(format!("parent-{suffix}")).unwrap(),
                    parent_attempt_id: ModelAttemptId::new(format!("parent-attempt-{suffix}"))
                        .unwrap(),
                    parent_tool_call_id: ToolCallId::new("launch").unwrap(),
                    parent_intent_digest: IntentDigest::new(format!("launch-{suffix}")).unwrap(),
                    parent_effect_id: EffectId::new("launch").unwrap(),
                },
                child_session_id: SessionId::new(format!("child-{suffix}")).unwrap(),
                child_turn_id: TurnId::new("child-turn").unwrap(),
                child_revision: Revision(1),
                child_tool_call_id: ToolCallId::new("check").unwrap(),
                child_intent_digest: IntentDigest::new(format!("check-{suffix}")).unwrap(),
                approval_id: ApprovalId::new("approval").unwrap(),
            };
            runtime.queue_background_coding_prompt_for_test(
                crate::coding_tasks::CodingTaskPrompt {
                    binding: crate::coding_tasks::CodingTaskPromptBinding {
                        task_id,
                        child_attempt_id: ModelAttemptId::new("child-attempt").unwrap(),
                        planned_effect_ids: vec![EffectId::new("check").unwrap()],
                        child: binding.clone(),
                    },
                    prompt: CodingChildPrompt {
                        binding,
                        operation: "verification.run".to_owned(),
                        resources: vec![format!("child-{suffix}")],
                        egress: Vec::new(),
                        risk: "check".to_owned(),
                        managed_edit_preview: None,
                        command_arguments: None,
                    },
                },
            );
        }
        let mut adapter = PromptAdapter(Vec::new());
        handle_active_event(
            &mut runtime,
            &mut adapter,
            OwnerEvent::ProcessLiveWake,
            &LocalNoopCancellation,
            &mut false,
        )
        .unwrap();
        assert_eq!(adapter.0, ["task-a", "task-b"]);
        assert!(
            runtime
                .background_coding_prompt_for_task("task-a")
                .is_some()
        );
        assert!(
            runtime
                .background_coding_prompt_for_task("task-b")
                .is_some()
        );
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    struct ShellTestProvider {
        sends: Arc<AtomicUsize>,
        preparations: Arc<AtomicUsize>,
        saw_shell_marker: Arc<AtomicBool>,
    }

    impl ProviderPort for ShellTestProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            self.sends.fetch_add(1, Ordering::SeqCst);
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
            let saw_marker = context.fragments().iter().any(|fragment| {
                fragment.kind() == ContextFragmentKind::LocalAction
                    && matches!(
                        fragment.content(),
                        ContextFragmentContent::Text(text) if text.contains("N11_MARKER")
                    )
            });
            self.saw_shell_marker.store(saw_marker, Ordering::SeqCst);
            Ok(shell_test_completed_events(attempt_id))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for ShellTestProvider {
        type Cancellation = LocalNoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.preparations.fetch_add(1, Ordering::SeqCst);
            LocalNoopCancellation
        }
    }

    fn shell_test_completed_events(attempt_id: ModelAttemptId) -> Vec<ProviderEvent> {
        let assistant_item_id =
            AssistantItemId::new(format!("{}:assistant", attempt_id.as_str())).unwrap();
        vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: "I read the local shell marker.".to_owned(),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id,
                terminal: ProviderTerminal::completed(),
            },
        ]
    }

    enum TestAction {
        Shell(String),
        Followup,
        Interrupt,
    }

    struct LocalShellAdapter {
        actions: VecDeque<TestAction>,
        exit_after_shell: bool,
        exit_after_terminal_turn: bool,
        sends: Arc<AtomicUsize>,
        input_closed: bool,
        problems: Vec<String>,
        process_output_sender: Option<Sender<ProcessLiveOutput>>,
    }

    impl OwnerAdapter for LocalShellAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            self.input_closed = true;
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(
                match self
                    .actions
                    .pop_front()
                    .expect("test sends only its declared owner action")
                {
                    TestAction::Shell(command) => OwnerAction::LocalShell {
                        command,
                        source: None,
                    },
                    TestAction::Followup => {
                        let revision = runtime.projection().revision();
                        let session_id = runtime.projection().session_id().as_str();
                        OwnerAction::Command {
                            command: RuntimeCommand::StartTurn {
                                command_id: CommandId::new(format!(
                                    "{session_id}:shell-followup-start:r{}",
                                    revision.0
                                ))
                                .unwrap(),
                                expected_revision: revision,
                                turn_id: TurnId::new(format!(
                                    "{session_id}:shell-followup:r{}",
                                    revision.0
                                ))
                                .unwrap(),
                                input: "Use the retained N11_MARKER result.".to_owned(),
                                attachments: Vec::new(),
                            },
                            cursor: runtime.cursor(),
                            metadata: (),
                        }
                    }
                    TestAction::Interrupt => {
                        let revision = runtime.projection().revision();
                        let session_id = runtime.projection().session_id().as_str();
                        OwnerAction::Command {
                            command: RuntimeCommand::Interrupt {
                                command_id: CommandId::new(format!(
                                    "{session_id}:shell-test-interrupt:r{}",
                                    revision.0
                                ))
                                .unwrap(),
                                expected_revision: revision,
                            },
                            cursor: runtime.cursor(),
                            metadata: (),
                        }
                    }
                },
            )
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            if self.exit_after_shell
                && runtime
                    .current_local_shell()
                    .and_then(|shell| shell.outcome())
                    .is_some()
            {
                assert_eq!(self.sends.load(Ordering::SeqCst), 0);
                return Ok(OwnerControl::Exit);
            }
            if self.exit_after_terminal_turn
                && runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
            {
                return Ok(OwnerControl::Exit);
            }
            if runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal())
                == Some(codepursuit_core::TurnTerminalState::RecoveryRequired)
            {
                return Ok(OwnerControl::Exit);
            }
            Ok(OwnerControl::Continue)
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }

        fn wants_process_output(&self) -> bool {
            self.process_output_sender.is_some()
        }

        fn process_output(&mut self, output: ProcessLiveOutput) -> io::Result<()> {
            if let Some(sender) = &self.process_output_sender {
                let _ = sender.send(output);
            }
            Ok(())
        }
    }

    fn runtime_fixture(
        label: &str,
        policy: BuiltinToolPolicy,
        approval: SessionApproval,
    ) -> (
        std::path::PathBuf,
        SessionId,
        WorkspaceId,
        SessionDescriptor,
        SessionRuntime,
    ) {
        runtime_fixture_with_instructions(
            label,
            policy,
            approval,
            WorkspaceInstructionPolicy::Disabled,
        )
    }

    fn runtime_fixture_with_instructions(
        label: &str,
        policy: BuiltinToolPolicy,
        approval: SessionApproval,
        instruction_policy: WorkspaceInstructionPolicy,
    ) -> (
        std::path::PathBuf,
        SessionId,
        WorkspaceId,
        SessionDescriptor,
        SessionRuntime,
    ) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, Ordering::SeqCst);
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("test clock is after the Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-local-shell-owner-{label}-{}-{unique}-{created_at}",
            std::process::id(),
        ));
        std::fs::create_dir(&directory).unwrap();
        let session_id =
            SessionId::new(format!("shell-{label}-{}-{unique}", std::process::id())).unwrap();
        let workspace_id = WorkspaceId::new(format!("shell-workspace-{label}-{unique}")).unwrap();
        let target = codepursuit_core::ProviderTargetV1::new(
            codepursuit_core::ProviderKind::new("fixture").unwrap(),
            codepursuit_core::ProviderEndpointV1::new(
                "https://fixture.invalid",
                "/v1",
                "fixture-destination",
            )
            .unwrap(),
            codepursuit_core::AccountProfileIdentity::profile("fixture-account").unwrap(),
            codepursuit_core::ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            codepursuit_core::ProviderModelIdentity::new("fixture-model").unwrap(),
            codepursuit_core::ProviderTransportOptionsFingerprint::new("fixture-transport")
                .unwrap(),
        );
        let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
        let runtime = SessionRuntime::create(
            directory.join("runtime.db"),
            &directory,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            policy,
            approval,
            instruction_policy,
        )
        .unwrap();
        (directory, session_id, workspace_id, descriptor, runtime)
    }

    fn test_provider() -> (
        ShellTestProvider,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
    ) {
        let sends = Arc::new(AtomicUsize::new(0));
        let preparations = Arc::new(AtomicUsize::new(0));
        let saw_shell_marker = Arc::new(AtomicBool::new(false));
        (
            ShellTestProvider {
                sends: Arc::clone(&sends),
                preparations: Arc::clone(&preparations),
                saw_shell_marker: Arc::clone(&saw_shell_marker),
            },
            sends,
            preparations,
            saw_shell_marker,
        )
    }

    fn shell_adapter(
        action: Option<TestAction>,
        exit_after_shell: bool,
        exit_after_terminal_turn: bool,
        sends: Arc<AtomicUsize>,
    ) -> LocalShellAdapter {
        LocalShellAdapter {
            actions: action.into_iter().collect(),
            exit_after_shell,
            exit_after_terminal_turn,
            sends,
            input_closed: false,
            problems: Vec::new(),
            process_output_sender: None,
        }
    }

    #[test]
    fn interactive_start_known_journal_failure_reports_accepted_before_returning() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        struct Adapter {
            command: Option<RuntimeCommand>,
            source: Option<InputConsumption>,
            events: Vec<&'static str>,
            settled: Option<InteractiveInputOutcome>,
            problem: Option<InterfaceProblem>,
        }

        impl OwnerAdapter for Adapter {
            type Input = ();
            type Metadata = ();

            fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
                Ok(OwnerControl::Continue)
            }

            fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
                self.events.push("eof");
                Ok(())
            }

            fn action(
                &mut self,
                _input: (),
                runtime: &mut SessionRuntime,
            ) -> io::Result<OwnerAction<()>> {
                Ok(OwnerAction::InteractiveCommand {
                    command: self.command.take().unwrap(),
                    source: self.source.take(),
                    cursor: runtime.cursor(),
                    metadata: (),
                })
            }

            fn accepted(&mut self, _metadata: &()) -> io::Result<()> {
                self.events.push("metadata accepted");
                Ok(())
            }

            fn interactive_input_settled(
                &mut self,
                _runtime: &SessionRuntime,
                outcome: &InteractiveInputOutcome,
            ) -> io::Result<()> {
                self.events.push("input settled");
                self.settled = Some(outcome.clone());
                Ok(())
            }

            fn state_changed(
                &mut self,
                _runtime: &SessionRuntime,
                _cursor: EventSequence,
            ) -> io::Result<OwnerControl> {
                self.events.push("state changed");
                Ok(OwnerControl::Continue)
            }

            fn problem(
                &mut self,
                _runtime: &mut SessionRuntime,
                problem: &InterfaceProblem,
            ) -> io::Result<()> {
                self.events.push("problem");
                self.problem = Some(problem.clone());
                Ok(())
            }
        }

        let cleanup;
        let (directory, session_id, _, _, mut runtime) = runtime_fixture(
            "known-start-journal-error",
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
        );
        cleanup = Cleanup(directory.clone());
        let command_id = runtime.new_interactive_command_id();
        let turn_id = TurnId::new("known-start-journal-error-turn").unwrap();
        let command = RuntimeCommand::StartTurn {
            command_id: command_id.clone(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: "An already accepted interactive request".to_owned(),
            attachments: Vec::new(),
        };
        let crate::session::InputAdmissionOutcome::Reserved(receipt) =
            runtime.reserve_interactive_input(&command, None).unwrap()
        else {
            panic!("the interactive input must be reserved");
        };
        let database = directory.join("runtime.db");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_known_first_attempt
                 BEFORE INSERT ON execution_events
                 WHEN json_extract(NEW.payload_json, '$.kind') = 'ModelAttemptStarted'
                 BEGIN SELECT RAISE(ABORT, 'known first attempt insert failure'); END;",
            )
            .unwrap();
        drop(connection);

        let mut adapter = Adapter {
            command: Some(command),
            source: Some(receipt.consumption),
            events: Vec::new(),
            settled: None,
            problem: None,
        };
        let (mut provider, sends, preparations, _) = test_provider();
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(OwnerEvent::Input(())).unwrap();
        // The previous owner loop consumes EOF and returns Ok after the problem.
        sender.send(OwnerEvent::Eof).unwrap();
        let result = serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        );
        let observed = format!(
            "result={result:?}, events={:?}, settled={:?}, problem={:?}, sends={}, preparations={}",
            adapter.events,
            adapter.settled,
            adapter.problem,
            sends.load(Ordering::SeqCst),
            preparations.load(Ordering::SeqCst),
        );
        println!("interactive known journal failure: {observed}");
        let error = result.expect_err(&observed);
        let port = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<RuntimePortError>())
            .expect("the Owner retains the original journal port kind");
        assert_eq!(port.kind(), &RuntimePortErrorKind::Other, "{observed}");
        assert_eq!(adapter.events, ["input settled", "problem"], "{observed}");
        assert_eq!(
            adapter.settled,
            Some(InteractiveInputOutcome::Accepted {
                command_id: command_id.clone()
            }),
            "{observed}"
        );
        let problem = adapter.problem.as_ref().unwrap();
        assert_eq!(problem.code, "session.runtime_error");
        assert_eq!(error.to_string(), problem.message);
        assert!(
            !error
                .to_string()
                .contains("known first attempt insert failure")
        );
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.lifecycle(), codepursuit_core::TurnLifecycle::Active);
        assert_eq!(turn.terminal(), None);
        assert!(turn.attempts().is_empty());
        assert!(runtime.recovered_inputs().is_empty());
        let projection = runtime.projection().clone();
        drop(runtime);

        let reopened =
            codepursuit_storage::SqliteRuntimeJournal::open_read_only(&database, session_id)
                .unwrap();
        assert_eq!(reopened.projection(), &projection);
        assert!(
            reopened
                .user_input_accepted(&command_id, &turn_id, None)
                .unwrap()
        );
        assert!(reopened.recovered_inputs().unwrap().is_empty());
        drop(reopened);
        drop(cleanup);
    }

    struct OwnedReadBatchProvider {
        sends: Arc<AtomicUsize>,
        observed_result_order: Arc<Mutex<Vec<&'static str>>>,
        observed_instruction_markers: Arc<Mutex<Vec<String>>>,
    }

    impl ProviderPort for OwnedReadBatchProvider {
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
            match self.sends.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(owned_read_pair_events(attempt_id)),
                _ => {
                    let order = context
                        .fragments()
                        .iter()
                        .filter_map(|fragment| match fragment.content() {
                            ContextFragmentContent::ToolOutcome {
                                outcome: CanonicalToolOutcome::Effect(effect),
                                ..
                            } => match effect.result.as_ref()?.content() {
                                ToolResultContent::Text(text)
                                    if text.contains("N09_FIRST_READ_MARKER") =>
                                {
                                    Some("first")
                                }
                                ToolResultContent::Text(text)
                                    if text.contains("N09_SECOND_READ_MARKER") =>
                                {
                                    Some("second")
                                }
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect();
                    let instruction_markers = context
                        .fragments()
                        .iter()
                        .filter(|fragment| {
                            fragment.kind() == ContextFragmentKind::ProjectInstruction
                        })
                        .filter_map(|fragment| match fragment.content() {
                            ContextFragmentContent::Text(text)
                                if text.contains("N09_FIRST_READ_INSTRUCTIONS")
                                    || text.contains("N09_SECOND_READ_INSTRUCTIONS") =>
                            {
                                Some(text.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    *self
                        .observed_result_order
                        .lock()
                        .expect("test result-order lock is not poisoned") = order;
                    *self
                        .observed_instruction_markers
                        .lock()
                        .expect("test instruction-marker lock is not poisoned") =
                        instruction_markers;
                    Ok(shell_test_completed_events(attempt_id))
                }
            }
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for OwnedReadBatchProvider {
        type Cancellation = LocalNoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            LocalNoopCancellation
        }
    }

    enum OwnedReadAction {
        Start,
        Interrupt,
    }

    struct OwnedReadAdapter {
        actions: VecDeque<OwnedReadAction>,
        sender: SyncSender<OwnerEvent<()>>,
        interrupt_when_reads_started: bool,
        interrupt_enqueued: bool,
    }

    impl OwnerAdapter for OwnedReadAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            let revision = runtime.projection().revision();
            let session_id = runtime.projection().session_id().as_str();
            let command = match self
                .actions
                .pop_front()
                .expect("test input corresponds to one declared owner action")
            {
                OwnedReadAction::Start => RuntimeCommand::StartTurn {
                    command_id: CommandId::new(format!(
                        "{session_id}:n09-read-start:r{}",
                        revision.0
                    ))
                    .unwrap(),
                    expected_revision: revision,
                    turn_id: TurnId::new(format!("{session_id}:n09-read-turn:r{}", revision.0))
                        .unwrap(),
                    input: "read the two local fixture files".to_owned(),
                    attachments: Vec::new(),
                },
                OwnedReadAction::Interrupt => RuntimeCommand::Interrupt {
                    command_id: CommandId::new(format!(
                        "{session_id}:n09-read-interrupt:r{}",
                        revision.0
                    ))
                    .unwrap(),
                    expected_revision: revision,
                },
            };
            Ok(OwnerAction::Command {
                command,
                cursor: runtime.cursor(),
                metadata: (),
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            if self.interrupt_when_reads_started
                && !self.interrupt_enqueued
                && runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.attempts().last())
                    .is_some_and(|attempt| {
                        attempt.tool_calls().len() == 2
                            && attempt.tool_calls().iter().all(|call| {
                                call.effects().last().is_some_and(|effect| {
                                    effect.phase() == codepursuit_core::ToolEffectPhase::Started
                                })
                            })
                    })
            {
                self.sender
                    .send(OwnerEvent::Input(()))
                    .map_err(|_| io::Error::other("test owner channel closed"))?;
                self.interrupt_enqueued = true;
            }
            Ok(
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            _problem: &InterfaceProblem,
        ) -> io::Result<()> {
            Ok(())
        }
    }

    fn owned_read_pair_events(attempt_id: ModelAttemptId) -> Vec<ProviderEvent> {
        let calls = [
            (ToolCallId::new("n09-read-first").unwrap(), "slow/slow.txt"),
            (ToolCallId::new("n09-read-second").unwrap(), "fast/fast.txt"),
        ];
        let mut events = Vec::new();
        let mut tool_call_ids = Vec::new();
        for (tool_call_id, path) in calls {
            let arguments = serde_json::json!({
                "schema_version": crate::tools::BUILTIN_TOOL_SCHEMA_VERSION,
                "path": path,
            })
            .to_string();
            events.extend([
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: crate::tools::WORKSPACE_READ_OPERATION.to_owned(),
                },
                ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    fragment: arguments.clone(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments,
                },
            ]);
            tool_call_ids.push(tool_call_id);
        }
        events.extend([
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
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

    fn write_owned_read_pair_fixture(directory: &std::path::Path, slow_read_bytes: usize) {
        std::fs::create_dir_all(directory.join("slow")).unwrap();
        std::fs::create_dir_all(directory.join("fast")).unwrap();
        let mut slow = b"N09_FIRST_READ_MARKER\n".to_vec();
        slow.resize(slow_read_bytes, b'x');
        std::fs::write(directory.join("slow/slow.txt"), slow).unwrap();
        std::fs::write(directory.join("fast/fast.txt"), "N09_SECOND_READ_MARKER\n").unwrap();
        std::fs::write(
            directory.join("slow/AGENTS.md"),
            "N09_FIRST_READ_INSTRUCTIONS",
        )
        .unwrap();
        std::fs::write(
            directory.join("fast/AGENTS.md"),
            "N09_SECOND_READ_INSTRUCTIONS",
        )
        .unwrap();
    }

    struct A121Root(PathBuf);

    impl Drop for A121Root {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                if std::thread::panicking() {
                    eprintln!("failed to remove {}: {error}", self.0.display());
                } else {
                    panic!("failed to remove {}: {error}", self.0.display());
                }
            }
        }
    }

    struct A121SkillProvider {
        sends: usize,
        continuations: usize,
        received: Vec<CanonicalToolOutcome>,
    }

    impl ProviderPort for A121SkillProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let (attempt_id, context, is_continuation) = match request {
                ProviderRequest::Start {
                    attempt_id,
                    context,
                } => (attempt_id, context, false),
                ProviderRequest::Continue {
                    attempt_id,
                    context,
                } => (attempt_id, context, true),
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            self.sends += 1;
            if self.sends == 1 {
                let tool_call_id = ToolCallId::new("a121-skill-call").unwrap();
                let arguments = r#"{"name":"a121-example"}"#.to_owned();
                return Ok(vec![
                    ProviderEvent::ToolCallStarted {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        name: SKILL_READ_OPERATION.to_owned(),
                    },
                    ProviderEvent::ToolArgumentsDelta {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        fragment: arguments.clone(),
                    },
                    ProviderEvent::ToolCallFinalized {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        arguments,
                    },
                    ProviderEvent::AssistantProposalAccepted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_ids: Vec::new(),
                        tool_call_ids: vec![tool_call_id],
                    },
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id,
                        terminal: ProviderTerminal::completed(),
                    },
                ]);
            }
            self.continuations += usize::from(is_continuation);
            self.received
                .extend(context.fragments().iter().filter_map(
                    |fragment| match fragment.content() {
                        ContextFragmentContent::ToolOutcome {
                            tool_call_id,
                            outcome,
                            ..
                        } if tool_call_id.as_str() == "a121-skill-call" => Some(outcome.clone()),
                        _ => None,
                    },
                ));
            Ok(shell_test_completed_events(attempt_id))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for A121SkillProvider {
        type Cancellation = LocalNoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            LocalNoopCancellation
        }
    }

    struct A121SkillAdapter {
        path: PathBuf,
        replacement: String,
        started_effect: Option<EffectId>,
        changes: usize,
        problems: Vec<String>,
    }

    impl OwnerAdapter for A121SkillAdapter {
        type Input = ();
        type Metadata = ();

        fn initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn action(
            &mut self,
            _input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(OwnerAction::Command {
                command: RuntimeCommand::StartTurn {
                    command_id: CommandId::new("a121-skill-start").unwrap(),
                    expected_revision: runtime.projection().revision(),
                    turn_id: TurnId::new("a121-skill-turn").unwrap(),
                    input: "Read the a121-example skill.".to_owned(),
                    attachments: Vec::new(),
                },
                cursor: runtime.cursor(),
                metadata: (),
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            if self.changes == 0
                && let Some(call) = runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.attempts().last())
                    .and_then(|attempt| {
                        attempt
                            .tool_calls()
                            .iter()
                            .find(|call| call.tool_call_id().as_str() == "a121-skill-call")
                    })
                && let Some(effect) = call
                    .effect()
                    .filter(|effect| effect.phase() == codepursuit_core::ToolEffectPhase::Started)
            {
                assert_eq!(
                    call.intent().unwrap().normalized_operation(),
                    SKILL_READ_OPERATION
                );
                assert_eq!(
                    call.authorization(),
                    Some(codepursuit_core::AuthorizationDecision::Allowed)
                );
                assert_eq!(
                    call.approval().and_then(|approval| approval.decision()),
                    Some(codepursuit_protocol::ApprovalDecision::AllowOnce)
                );
                self.started_effect = Some(effect.effect_id().clone());
                std::fs::write(&self.path, &self.replacement)?;
                self.changes += 1;
            }
            Ok(
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            self.problems.push(problem.message.clone());
            Ok(())
        }
    }

    fn a121_started_skill_load_error(replacement: String, expected_reason: &str) {
        let (directory, session_id, workspace_id, descriptor, runtime) =
            runtime_fixture_with_instructions(
                "a121-skill-load",
                BuiltinToolPolicy::Coding,
                SessionApproval::Ask,
                WorkspaceInstructionPolicy::Agents,
            );
        drop(runtime);
        let root = A121Root(directory);
        let skill_path = root.0.join(".agents/skills/a121-example/SKILL.md");
        std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
        std::fs::write(
            &skill_path,
            "---\nname: a121-example\ndescription: Example skill\n---\nOriginal skill body.\n",
        )
        .unwrap();
        let mut runtime = SessionRuntime::open(
            root.0.join("runtime.db"),
            &root.0,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Ask,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        let mut provider = A121SkillProvider {
            sends: 0,
            continuations: 0,
            received: Vec::new(),
        };
        let mut adapter = A121SkillAdapter {
            path: skill_path,
            replacement,
            started_effect: None,
            changes: 0,
            problems: Vec::new(),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Input(())).unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        assert_eq!(
            adapter.changes, 1,
            "the real Started effect triggers one file change"
        );
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert_eq!(provider.sends, 2);
        assert_eq!(provider.continuations, 1);
        let call = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .find(|call| call.tool_call_id().as_str() == "a121-skill-call")
            .unwrap();
        assert_eq!(
            call.authorization(),
            Some(codepursuit_core::AuthorizationDecision::Allowed)
        );
        assert_eq!(call.effects().len(), 1);
        let effect = call.effect().unwrap();
        assert_eq!(Some(effect.effect_id()), adapter.started_effect.as_ref());
        assert_eq!(
            effect.phase(),
            codepursuit_core::ToolEffectPhase::OutcomeRecorded(EffectOutcome::Failed)
        );
        let committed = call.committed_outcome().cloned().unwrap();
        let CanonicalToolOutcome::Effect(effect_outcome) = &committed else {
            panic!("the authorized Started call must settle as an effect, not a denial");
        };
        assert_eq!(effect_outcome.outcome, EffectOutcome::Failed);
        assert_eq!(
            Some(&effect_outcome.effect_id),
            adapter.started_effect.as_ref()
        );
        assert_eq!(provider.received, vec![committed.clone()]);
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(codepursuit_core::TurnTerminalState::Committed)
        );
        let started_count = runtime
            .records()
            .iter()
            .flat_map(|record| record.events())
            .filter(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolEffectExecutionStarted {
                        tool_call_id, effect_id, ..
                    } if tool_call_id.as_str() == "a121-skill-call"
                        && Some(effect_id) == adapter.started_effect.as_ref()
                )
            })
            .count();
        assert_eq!(started_count, 1);
        let cursor = runtime.cursor();
        drop(runtime);

        let mut reopened = SessionRuntime::open(
            root.0.join("runtime.db"),
            &root.0,
            session_id,
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Ask,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        assert_eq!(reopened.cursor(), cursor);
        let reopened_call = reopened
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .find(|call| call.tool_call_id().as_str() == "a121-skill-call")
            .unwrap();
        assert_eq!(
            reopened_call.authorization(),
            Some(codepursuit_core::AuthorizationDecision::Allowed)
        );
        assert_eq!(reopened_call.committed_outcome(), Some(&committed));
        assert_eq!(reopened_call.effects().len(), 1);
        assert_eq!(
            reopened_call.effect().unwrap().phase(),
            codepursuit_core::ToolEffectPhase::OutcomeRecorded(EffectOutcome::Failed)
        );
        assert!(matches!(
            reopened.recover_step().unwrap(),
            RuntimeStep::Blocked(codepursuit_core::RuntimeProgress::Terminal(
                codepursuit_core::TurnTerminalState::Committed
            ))
        ));
        serve_owner(
            &mut reopened,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(
            provider.sends, 2,
            "reopen must not resend the Provider or effect"
        );
        assert_eq!(adapter.changes, 1);
        assert_eq!(reopened.cursor(), cursor);
        let reopened_started_count = reopened
            .records()
            .iter()
            .flat_map(|record| record.events())
            .filter(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolEffectExecutionStarted {
                        tool_call_id, effect_id, ..
                    } if tool_call_id.as_str() == "a121-skill-call"
                        && Some(effect_id) == adapter.started_effect.as_ref()
                )
            })
            .count();
        assert_eq!(reopened_started_count, started_count);

        let Some(result) = &effect_outcome.result else {
            panic!("the Failed effect must carry its actual load error");
        };
        let ToolResultContent::Text(message) = result.content() else {
            panic!("the Skill load error must be a text Tool result");
        };
        assert!(message.contains("a121-example"), "{message}");
        assert!(
            message.contains(".agents/skills/a121-example/SKILL.md"),
            "{message}"
        );
        assert!(message.contains(expected_reason), "{message}");
        assert!(message.len() <= codepursuit_protocol::MAX_TOOL_RESULT_BYTES);
    }

    #[test]
    fn a121_started_skill_load_error_reaches_provider_and_survives_reopen() {
        a121_started_skill_load_error(
            "invalid frontmatter\n".to_owned(),
            "YAML frontmatter must start with ---",
        );
    }

    #[test]
    fn a121_started_skill_load_error_with_large_invalid_name_still_settles() {
        let replacement = format!(
            "---\nname: {}\ndescription: example\n---\n",
            "a".repeat(65_500)
        );
        assert_eq!(
            replacement.len(),
            codepursuit_extensions::SKILL_INSTRUCTION_MAX_BYTES
        );
        a121_started_skill_load_error(replacement, "name must be ASCII lowercase kebab-case");
    }

    #[test]
    fn parser_accepts_bang_with_or_without_space_and_rejects_empty_commands() {
        assert_eq!(parse_local_shell_submission("!pwd").unwrap(), Some("pwd"));
        assert_eq!(parse_local_shell_submission("! pwd").unwrap(), Some("pwd"));
        assert_eq!(
            parse_local_shell_submission("!  pwd").unwrap(),
            Some(" pwd")
        );
        assert_eq!(
            parse_local_shell_submission("!\tpwd").unwrap(),
            Some("\tpwd")
        );
        assert_eq!(parse_local_shell_submission("ordinary text").unwrap(), None);
        assert!(parse_local_shell_submission("!").is_err());
        assert!(parse_local_shell_submission("!   ").is_err());
    }

    #[test]
    fn permission_scope_is_coding_build_only_and_fails_closed_for_legacy_modes() {
        for (mode, expected) in [
            (SessionApproval::Ask, LocalShellScope::Workspace),
            (SessionApproval::Auto, LocalShellScope::Workspace),
            (SessionApproval::Full, LocalShellScope::Host),
        ] {
            let (directory, _, _, _, runtime) =
                runtime_fixture("scope", BuiltinToolPolicy::Coding, mode);
            assert_eq!(local_shell_scope(&runtime).unwrap(), expected);
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
        for mode in [
            SessionApproval::AllowOnce,
            SessionApproval::Deny,
            SessionApproval::RequireResponse,
            SessionApproval::Interactive,
        ] {
            let (directory, _, _, _, runtime) =
                runtime_fixture("legacy", BuiltinToolPolicy::Coding, mode);
            assert!(local_shell_scope(&runtime).is_err(), "{mode:?}");
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
        for policy in [BuiltinToolPolicy::ReadOnly, BuiltinToolPolicy::CodingChild] {
            let (directory, _, _, _, runtime) =
                runtime_fixture("restricted", policy, SessionApproval::Full);
            assert!(local_shell_scope(&runtime).is_err(), "{policy:?}");
            drop(runtime);
            std::fs::remove_dir_all(directory).unwrap();
        }
        let (directory, _, _, _, mut runtime) =
            runtime_fixture("plan", BuiltinToolPolicy::Coding, SessionApproval::Full);
        runtime
            .set_collaboration_mode(SessionCollaborationMode::Plan, None)
            .unwrap();
        assert!(local_shell_scope(&runtime).is_err());
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn shell_turn_is_provider_free_and_its_record_survives_reopen_for_user_followup() {
        let (directory, session_id, workspace_id, descriptor, mut runtime) = runtime_fixture(
            "context-reopen",
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
        );
        let (mut provider, sends, preparations, saw_shell_marker) = test_provider();
        let mut adapter = shell_adapter(
            Some(TestAction::Shell("printf 'N11_MARKER'".to_owned())),
            true,
            false,
            Arc::clone(&sends),
        );
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Input(())).unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        assert!(adapter.problems.is_empty());
        let shell = runtime.current_local_shell().unwrap();
        assert_eq!(shell.started().command, "printf 'N11_MARKER'");
        assert_eq!(shell.outcome().unwrap().outcome, EffectOutcome::Applied);
        drop(runtime);

        let mut reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id,
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let mut adapter =
            shell_adapter(Some(TestAction::Followup), false, true, Arc::clone(&sends));
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Input(())).unwrap();
        serve_owner(
            &mut reopened,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(preparations.load(Ordering::SeqCst), 1);
        assert!(saw_shell_marker.load(Ordering::SeqCst));
        assert!(adapter.problems.is_empty());
        assert!(reopened.product_view().items.iter().any(|item| {
            matches!(
                &item.content,
                crate::ProductViewContent::LocalShell(shell)
                    if shell.command == "printf 'N11_MARKER'"
                        && shell.outcome == Some(EffectOutcome::Applied)
            )
        }));
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn local_shell_survives_owner_input_eof_after_acceptance() {
        let (directory, _, _, _, mut runtime) = runtime_fixture(
            "input-eof",
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
        );
        let (mut provider, sends, preparations, _) = test_provider();
        let mut adapter = shell_adapter(
            Some(TestAction::Shell(
                "sleep 0.2; printf 'N11_EOF_MARKER'".to_owned(),
            )),
            true,
            false,
            Arc::clone(&sends),
        );
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let input_sender = sender.clone();
        let input = std::thread::spawn(move || {
            input_sender.send(OwnerEvent::Input(())).unwrap();
            input_sender.send(OwnerEvent::Eof).unwrap();
        });
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        input.join().unwrap();
        let shell = runtime.current_local_shell().unwrap();
        assert_eq!(shell.outcome().unwrap().outcome, EffectOutcome::Applied);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        assert!(adapter.input_closed);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_shell_outcome_is_retained_without_a_provider_dispatch() {
        let (directory, _, _, _, mut runtime) = runtime_fixture(
            "known-failure",
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
        );
        let (mut provider, sends, preparations, _) = test_provider();
        let mut adapter = shell_adapter(
            Some(TestAction::Shell(
                "printf 'N11_FAIL_MARKER'; exit 7".to_owned(),
            )),
            true,
            false,
            Arc::clone(&sends),
        );
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        sender.send(OwnerEvent::Input(())).unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let shell = runtime.current_local_shell().unwrap();
        let outcome = shell.outcome().unwrap();
        assert_eq!(outcome.outcome, EffectOutcome::Failed);
        let ToolResultContent::Json(json) = outcome.result.as_ref().unwrap().content() else {
            panic!("local shell result is process JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["exit_code"], 7);
        assert!(
            value["stdout"]
                .as_str()
                .unwrap()
                .contains("N11_FAIL_MARKER")
        );
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn busy_start_barrier_never_spawns_the_shell_command() {
        let (directory, _, _, _, mut runtime) = runtime_fixture(
            "start-barrier",
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
        );
        let marker = directory.join("shell-must-not-run");
        let lock = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (mut provider, sends, preparations, _) = test_provider();
        let mut adapter = shell_adapter(
            Some(TestAction::Shell(format!("touch '{}'", marker.display()))),
            false,
            false,
            Arc::clone(&sends),
        );
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(OwnerEvent::Input(())).unwrap();
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        lock.execute_batch("ROLLBACK").unwrap();

        assert!(!marker.exists());
        assert!(
            adapter
                .problems
                .iter()
                .any(|message| message.contains("no process was spawned"))
        );
        assert!(runtime.current_local_shell().is_none());
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_owner_interrupt_cancels_shell_after_live_output() {
        let (directory, _, _, _, mut runtime) = runtime_fixture(
            "owner-cancel",
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
        );
        let (mut provider, sends, preparations, _) = test_provider();
        let (output_sender, output_receiver) = std::sync::mpsc::channel();
        let mut adapter = shell_adapter(
            Some(TestAction::Shell(
                "printf 'N11_CANCEL_READY'; sleep 5; printf 'N11_CANCEL_LATE'".to_owned(),
            )),
            false,
            false,
            Arc::clone(&sends),
        );
        adapter.actions.push_back(TestAction::Interrupt);
        adapter.process_output_sender = Some(output_sender);
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        let input_sender = sender.clone();
        let input = std::thread::spawn(move || {
            input_sender.send(OwnerEvent::Input(())).unwrap();
            let live_output = output_receiver
                .recv_timeout(Duration::from_secs(3))
                .expect("owner presents actual shell output before interruption");
            assert!(matches!(
                live_output.owner,
                ProcessOutputOwner::LocalShell(_)
            ));
            assert!(live_output.stdout.contains("N11_CANCEL_READY"));
            input_sender.send(OwnerEvent::Input(())).unwrap();
            input_sender.send(OwnerEvent::Eof).unwrap();
        });
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        input.join().unwrap();

        let outcome = runtime.current_local_shell().unwrap().outcome().unwrap();
        assert_eq!(outcome.outcome, EffectOutcome::Cancelled);
        let ToolResultContent::Json(json) = outcome.result.as_ref().unwrap().content() else {
            panic!("local shell result is process JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["termination"], "cancelled");
        assert!(
            !value["stdout"]
                .as_str()
                .unwrap()
                .contains("N11_CANCEL_LATE")
        );
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn recorded_owned_read_completion_order(runtime: &SessionRuntime) -> Vec<String> {
        runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter_map(|record| match record.event() {
                codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                    tool_call_id, ..
                } if matches!(tool_call_id.as_str(), "n09-read-first" | "n09-read-second") => {
                    Some(tool_call_id.as_str().to_owned())
                }
                _ => None,
            })
            .collect()
    }

    fn owned_read_adapter(
        sender: &SyncSender<OwnerEvent<()>>,
        interrupt_when_reads_started: bool,
    ) -> OwnedReadAdapter {
        OwnedReadAdapter {
            actions: VecDeque::from([OwnedReadAction::Start, OwnedReadAction::Interrupt]),
            sender: sender.clone(),
            interrupt_when_reads_started,
            interrupt_enqueued: false,
        }
    }

    #[test]
    fn actual_owner_parallel_batch_preserves_effect_facts_on_sqlite_commit_failure() {
        let (directory, _, _, _, mut runtime) = runtime_fixture(
            "parallel-read-ack-loss",
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Auto,
        );
        write_owned_read_pair_fixture(&directory, 2 * 1024 * 1024);
        let connection = rusqlite::Connection::open(directory.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE n09_deferred_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE n09_deferred_child(
                     id INTEGER,
                     FOREIGN KEY(id) REFERENCES n09_deferred_parent(id)
                         DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER n09_fail_batch_semantic_settlement
                 AFTER INSERT ON execution_events
                 WHEN json_extract(NEW.payload_json, '$.kind') = 'ToolOutcomeCommitted'
                 BEGIN
                     INSERT INTO n09_deferred_child(id) VALUES (1);
                 END;",
            )
            .unwrap();
        drop(connection);

        let sends = Arc::new(AtomicUsize::new(0));
        let mut provider = OwnedReadBatchProvider {
            sends: Arc::clone(&sends),
            observed_result_order: Arc::new(Mutex::new(Vec::new())),
            observed_instruction_markers: Arc::new(Mutex::new(Vec::new())),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let mut adapter = owned_read_adapter(&sender, false);
        sender.send(OwnerEvent::Input(())).unwrap();

        let _error = serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .expect_err("the deferred SQLite constraint must fail the batch semantic commit");
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        let events = runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .map(|record| record.event())
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded { .. }
                ))
                .count(),
            2,
            "both effect facts must remain recorded before semantic settlement"
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                codepursuit_core::ReducerEvent::ToolOutcomeCommitted { .. }
            )),
            "the failed semantic settlement must not produce a canonical result"
        );
        assert!(
            runtime.projection().current_turn().is_some_and(|turn| {
                turn.lifecycle() == codepursuit_core::TurnLifecycle::Active
            })
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn journal_ack_loss_completion_does_not_run_recovery() {
        let (directory, session_id, _, _, mut runtime) = runtime_fixture(
            "journal-ack-loss-no-recovery",
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Auto,
        );
        runtime
            .start_turn_step(
                CommandId::new("journal-ack-loss-active-start").unwrap(),
                TurnId::new(format!("{}:journal-ack-loss-active", session_id.as_str())).unwrap(),
                "active turn for journal failure boundary".to_owned(),
                Vec::new(),
            )
            .unwrap();
        let before_records = runtime.records().len();
        let error = SessionRuntimeError::Runtime(RuntimeDriverError::Port {
            boundary: "journal",
            source: RuntimePortError::with_kind(
                RuntimePortErrorKind::CommitOutcomeUnknown {
                    command_id: CommandId::new("journal-ack-loss-semantic-commit").unwrap(),
                },
                "SQLite commit acknowledgement was lost",
            ),
        });
        let sends = Arc::new(AtomicUsize::new(0));
        let mut adapter = shell_adapter(None, false, false, sends);
        let mut pending_io_error = None;

        let result = finish_dispatch_completion(
            &mut runtime,
            &mut adapter,
            Err(error),
            &mut pending_io_error,
        );

        assert!(result.is_err());
        assert_eq!(runtime.records().len(), before_records);
        assert!(
            runtime
                .projection()
                .current_turn()
                .is_some_and(|turn| turn.lifecycle() == codepursuit_core::TurnLifecycle::Active)
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn actual_owner_parallel_reads_record_reverse_completion_and_return_in_proposal_order() {
        let (directory, _, _, _, mut runtime) = runtime_fixture_with_instructions(
            "parallel-owned-read-order",
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Auto,
            WorkspaceInstructionPolicy::Agents,
        );
        write_owned_read_pair_fixture(&directory, 48 * 1024 * 1024);
        let sends = Arc::new(AtomicUsize::new(0));
        let observed_result_order = Arc::new(Mutex::new(Vec::new()));
        let observed_instruction_markers = Arc::new(Mutex::new(Vec::new()));
        let mut provider = OwnedReadBatchProvider {
            sends: Arc::clone(&sends),
            observed_result_order: Arc::clone(&observed_result_order),
            observed_instruction_markers: Arc::clone(&observed_instruction_markers),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let mut adapter = owned_read_adapter(&sender, false);
        sender.send(OwnerEvent::Input(())).unwrap();

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        assert_eq!(sends.load(Ordering::SeqCst), 2);
        assert_eq!(
            *observed_result_order
                .lock()
                .expect("test result-order lock is not poisoned"),
            ["first", "second"]
        );
        let instruction_markers = observed_instruction_markers
            .lock()
            .expect("test instruction-marker lock is not poisoned");
        assert_eq!(instruction_markers.len(), 2, "{instruction_markers:?}");
        assert!(
            instruction_markers
                .iter()
                .any(|text| text.contains("N09_FIRST_READ_INSTRUCTIONS"))
        );
        assert!(
            instruction_markers
                .iter()
                .any(|text| text.contains("N09_SECOND_READ_INSTRUCTIONS"))
        );
        drop(instruction_markers);
        assert_eq!(
            recorded_owned_read_completion_order(&runtime),
            ["n09-read-second", "n09-read-first"]
        );
        assert_eq!(
            runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal()),
            Some(codepursuit_core::TurnTerminalState::Committed)
        );
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_interrupt_drains_both_started_owned_read_workers_before_settling() {
        let (directory, _, _, _, mut runtime) = runtime_fixture(
            "parallel-owned-read-interrupt",
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Auto,
        );
        write_owned_read_pair_fixture(&directory, 24 * 1024 * 1024);
        let sends = Arc::new(AtomicUsize::new(0));
        let mut provider = OwnedReadBatchProvider {
            sends: Arc::clone(&sends),
            observed_result_order: Arc::new(Mutex::new(Vec::new())),
            observed_instruction_markers: Arc::new(Mutex::new(Vec::new())),
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let mut adapter = owned_read_adapter(&sender, true);
        sender.send(OwnerEvent::Input(())).unwrap();

        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        assert!(adapter.interrupt_enqueued);
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal()),
            Some(codepursuit_core::TurnTerminalState::Interrupted)
        );
        assert_eq!(recorded_owned_read_completion_order(&runtime).len(), 2);
        let calls = runtime
            .projection()
            .current_turn()
            .and_then(|turn| turn.attempts().last())
            .expect("the interrupted attempt is retained")
            .tool_calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.committed_outcome().is_some()));
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn reopened_started_only_shell_is_settled_unknown_without_reexecution() {
        let (directory, session_id, workspace_id, descriptor, mut runtime) = runtime_fixture(
            "startup-recovery",
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
        );
        let marker = directory.join("shell-must-not-run");
        let turn_id = TurnId::new(format!("{}:manual-shell:r0", session_id.as_str())).unwrap();
        let command_id =
            CommandId::new(format!("{}:manual-shell-start:r0", session_id.as_str())).unwrap();
        assert_eq!(
            runtime
                .start_local_shell(
                    command_id,
                    LocalShellStartedPayload {
                        turn_id,
                        command: format!("touch '{}'", marker.display()),
                        scope: LocalShellScope::Host,
                    },
                )
                .unwrap(),
            JournalCommit::Committed
        );
        drop(runtime);

        let mut reopened = SessionRuntime::open(
            directory.join("runtime.db"),
            &directory,
            session_id,
            workspace_id,
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let (mut provider, sends, preparations, _) = test_provider();
        let mut adapter = shell_adapter(None, false, false, Arc::clone(&sends));
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        serve_owner(
            &mut reopened,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();
        assert_eq!(
            reopened
                .current_local_shell()
                .unwrap()
                .outcome()
                .unwrap()
                .outcome,
            EffectOutcome::OutcomeUnknown
        );
        assert_eq!(
            reopened.projection().current_turn().unwrap().terminal(),
            Some(codepursuit_core::TurnTerminalState::RecoveryRequired)
        );
        assert!(!marker.exists());
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
