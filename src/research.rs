use crate::mcp::{
    McpRegistry, ResearchMcpGrant, ResearchMcpLoadError, ResearchMcpSelection, ResearchMcpSources,
};
use crate::owner::{CancellableProviderPort, DispatchCancellation};
use crate::research_child::{ChildOutcome, run_child, validate_follow_up_state};
use crate::session::{
    BuiltinToolPolicy, SessionApproval, SessionRuntime, WorkspaceHandles,
    WorkspaceInstructionPolicy, inherit_instruction_exclusions,
};
use crate::tools::{
    GIT_DIFF_OPERATION, GIT_GLOB_OPERATION, GIT_READ_FILE_OPERATION, GIT_STATUS_OPERATION,
    REFERENCE_GLOB_OPERATION, REFERENCE_LIST_OPERATION, REFERENCE_READ_OPERATION,
    REFERENCE_SEARCH_OPERATION, WORKSPACE_GLOB_OPERATION, WORKSPACE_LIST_OPERATION,
    WORKSPACE_READ_OPERATION, WORKSPACE_SEARCH_OPERATION,
};
use codepursuit_core::{
    CasSensitivity, ContextAttachmentReader, EffectRecovery, FinalizedToolCall, InputAttachment,
    ModelContextLimits, PlannedEffect, ProviderEvent, ProviderPort, ProviderRequest,
    RuntimePortError, RuntimePortErrorKind, ToolHandlerReturn, ToolIntent, ToolPrincipal,
    ToolPrincipalKind, UserInput,
};
use codepursuit_extensions::SkillSource;
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessOutputChunk, ReferenceDirectory,
};
use codepursuit_protocol::{
    CommandId, EffectId, EffectOutcome, MAX_TOOL_RESULT_BYTES, ModelAttemptId,
    ReviewStartedPayload, SessionId, ToolCallId, ToolResult, ToolResultContent,
    ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
};
use codepursuit_providers::ProviderToolDefinition;
use codepursuit_storage::{
    GoalRequestContext, SessionDescriptor, SessionGoalStore, SqliteRuntimeJournal, ToolOutputStore,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const RESEARCH_OPERATION: &str = "agent.research";
pub(crate) const RESEARCH_STATUS_OPERATION: &str = "agent.research.status";
pub(crate) const RESEARCH_WAIT_OPERATION: &str = "agent.research.wait";
pub(crate) const RESEARCH_STOP_OPERATION: &str = "agent.research.stop";
pub(crate) const RESEARCH_RESULT_READ_OPERATION: &str = "agent.research.read";
const MAX_BACKGROUND_RESEARCH_TASKS: usize = codepursuit_storage::MAX_BACKGROUND_RESEARCH_TASKS;
const DEFAULT_RESEARCH_WAIT: Duration = Duration::from_secs(10);
const MAX_RESEARCH_WAIT: Duration = Duration::from_secs(30);
pub(crate) const RESEARCH_INSTRUCTION: &str = "This is an independent research subtask with a read-only Workspace. Investigate the supplied objective using Workspace discovery, search, read and fixed Git inspection, any selected web URLs, and any selected MCP search tools. Selected MCP tools may be called repeatedly using their existing parameters, including queries you generate; the remote service may produce external effects. Do not edit the Workspace, run commands, ask the user, or delegate. You have at most eight model requests and 120 seconds. Return a concise answer with relevant file paths and line references or web source URLs, distinguish findings from uncertainty, and report limitations. The parent conversation is not available.";
const MAX_TASK_BYTES: usize = 8 * 1024;
// JSON can encode one control byte as six bytes; leave room for eight usage records.
const MAX_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_RESEARCH_RESULT_READ_BYTES: u32 = 48 * 1024;
const RESEARCH_TIMEOUT: Duration = Duration::from_secs(120);
type GoalMeterBinding = Option<(SessionGoalStore, SessionId, GoalRequestContext)>;

// The product owns Provider creation. This object-safe view lets the child use the same
// owner as interactive sessions without putting concrete HTTPS types in the child runner.
pub(crate) trait ChildProvider: ProviderPort + Send {
    fn prepare_child_dispatch(&mut self) -> Box<dyn DispatchCancellation>;
    fn set_child_service_tier(
        &mut self,
        service_tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError>;
    fn set_child_anthropic_speed(
        &mut self,
        anthropic_speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError>;
    fn set_child_tool_directory(
        &mut self,
        tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError>;
    fn check_child_successor_request_ready(
        &mut self,
        not_before: Instant,
    ) -> Result<Option<String>, RuntimePortError>;
    fn child_request_interruption_pending(&self) -> bool;
    fn native_context_budget_consumer(
        &self,
        limits: Option<ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError>;
}

impl<P: CancellableProviderPort> ChildProvider for P
where
    P::Cancellation: 'static,
{
    fn prepare_child_dispatch(&mut self) -> Box<dyn DispatchCancellation> {
        Box::new(self.prepare_dispatch())
    }

    fn set_child_service_tier(
        &mut self,
        service_tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        CancellableProviderPort::set_service_tier(self, service_tier)
    }

    fn set_child_anthropic_speed(
        &mut self,
        anthropic_speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        CancellableProviderPort::set_anthropic_speed(self, anthropic_speed)
    }

    fn set_child_tool_directory(
        &mut self,
        tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        CancellableProviderPort::set_tool_directory(self, tools)
    }

    fn check_child_successor_request_ready(
        &mut self,
        not_before: Instant,
    ) -> Result<Option<String>, RuntimePortError> {
        CancellableProviderPort::check_successor_request_ready(self, not_before)
    }

    fn child_request_interruption_pending(&self) -> bool {
        CancellableProviderPort::request_interruption_pending(self)
    }

    fn native_context_budget_consumer(
        &self,
        limits: Option<ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        CancellableProviderPort::context_budget_consumer(self, limits)
    }
}

impl ProviderPort for Box<dyn ChildProvider> {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.as_mut().send(request)
    }
    fn cancel(
        &mut self,
        id: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.as_mut().cancel(id)
    }
}

impl DispatchCancellation for Box<dyn DispatchCancellation> {
    fn cancel(&self) {
        self.as_ref().cancel();
    }
}

impl CancellableProviderPort for Box<dyn ChildProvider> {
    type Cancellation = Box<dyn DispatchCancellation>;
    fn set_service_tier(
        &mut self,
        service_tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        self.as_mut().set_child_service_tier(service_tier)
    }
    fn set_anthropic_speed(
        &mut self,
        anthropic_speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        self.as_mut().set_child_anthropic_speed(anthropic_speed)
    }
    fn set_tool_directory(
        &mut self,
        tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.as_mut().set_child_tool_directory(tools)
    }
    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.as_mut().prepare_child_dispatch()
    }
    fn check_successor_request_ready(
        &mut self,
        not_before: Instant,
    ) -> Result<Option<String>, RuntimePortError> {
        self.as_mut()
            .check_child_successor_request_ready(not_before)
    }
    fn request_interruption_pending(&self) -> bool {
        self.as_ref().child_request_interruption_pending()
    }
    fn context_budget_consumer(
        &self,
        limits: Option<ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        self.as_ref().native_context_budget_consumer(limits)
    }
}

type ResearchProviderFactory = dyn Fn(
        &SessionDescriptor,
        &[String],
        &[String],
        &[ProviderToolDefinition],
    ) -> Result<Box<dyn ChildProvider>, RuntimePortError>
    + Send
    + Sync;

/// The current parent Turn's explicitly selected, already captured Skill.
/// The reader belongs to the parent CAS and can safely be moved to a worker.
pub(crate) struct CapturedSkillInput {
    pub(crate) name: String,
    pub(crate) source: SkillSource,
    pub(crate) attachment: InputAttachment,
    pub(crate) reader: Result<Arc<dyn ContextAttachmentReader>, String>,
}

impl CapturedSkillInput {
    pub(crate) fn normalized(&self) -> serde_json::Value {
        let blob = self.attachment.blob();
        let sensitivity = match blob.sensitivity() {
            CasSensitivity::Public => "Public",
            CasSensitivity::Workspace => "Workspace",
            CasSensitivity::Sensitive => "Sensitive",
        };
        let line_range = self
            .attachment
            .line_range()
            .map(|range| json!({"start": range.start(), "end": range.end()}));
        json!({
            "name": self.name,
            "source": match self.source {
                SkillSource::Workspace => "workspace",
                SkillSource::Personal => "personal",
            },
            "attachment": {
                "path": self.attachment.path().as_str(),
                "line_range": line_range,
                "blob": {
                    "digest_sha256": blob.digest().to_lower_hex(),
                    "size_bytes": blob.size_bytes(),
                    "media_type": blob.media_type(),
                    "sensitivity": sensitivity,
                },
            },
        })
    }

    /// Restore the attachment identity saved in a coding child's private grant.
    pub(crate) fn attachment_from_normalized(
        value: &serde_json::Value,
    ) -> Result<InputAttachment, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Skill {
            name: String,
            source: String,
            attachment: Attachment,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Attachment {
            path: String,
            line_range: Option<LineRange>,
            blob: Blob,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LineRange {
            start: u32,
            end: u32,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Blob {
            digest_sha256: String,
            size_bytes: u64,
            media_type: String,
            sensitivity: String,
        }

        let skill: Skill =
            serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
        let _identity = (skill.name, skill.source);
        let attachment = skill.attachment;
        let range = attachment
            .line_range
            .map(|range| {
                codepursuit_core::InputAttachmentLineRange::new(range.start, range.end)
                    .ok_or_else(|| "invalid captured Skill line range".to_owned())
            })
            .transpose()?;
        let sensitivity = match attachment.blob.sensitivity.as_str() {
            "Public" => CasSensitivity::Public,
            "Workspace" => CasSensitivity::Workspace,
            "Sensitive" => CasSensitivity::Sensitive,
            _ => return Err("invalid captured Skill sensitivity".to_owned()),
        };
        let digest = codepursuit_core::Sha256Digest::from_lower_hex(&attachment.blob.digest_sha256)
            .map_err(|error| error.to_string())?;
        let blob = codepursuit_core::CasBlobReferenceV1::new(
            digest,
            attachment.blob.size_bytes,
            attachment.blob.media_type,
            sensitivity,
        )
        .map_err(|error| error.to_string())?;
        let path = codepursuit_core::InputAttachmentPath::new(attachment.path)
            .map_err(|error| error.to_string())?;
        InputAttachment::new_with_range(path, range, blob).map_err(|error| error.to_string())
    }

    pub(crate) fn publish_to_child(
        &self,
        runtime: &mut SessionRuntime,
    ) -> Result<InputAttachment, RuntimePortError> {
        let reader = self.reader.as_ref().map_err(|error| {
            RuntimePortError::new(format!("parent Skill CAS reader is unavailable: {error}"))
        })?;
        let bytes = reader.read(self.attachment.blob()).map_err(|error| {
            RuntimePortError::new(format!(
                "could not read captured Skill from parent CAS: {error}"
            ))
        })?;
        runtime.publish_captured_attachment(&self.attachment, bytes)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ResearchRootGrant {
    linked_workspace: Option<ChildRootBinding>,
    references: Vec<ChildRootBinding>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChildRootBinding {
    pub(crate) id: String,
    pub(crate) root_identity: Vec<u8>,
}

#[derive(Clone)]
struct ResearchScope {
    grant: ResearchRootGrant,
    linked_workspace: Option<Arc<ManagedWorkspace>>,
    references: Arc<Vec<ReferenceDirectory>>,
    web_urls: Vec<String>,
    web_origins: Vec<String>,
    mcp_sources: ResearchMcpSources,
}

impl ResearchScope {
    fn with_web_urls(mut self, values: &[String]) -> Result<Self, RuntimePortError> {
        let mut seen_urls = BTreeSet::new();
        let mut seen_origins = BTreeSet::new();
        let mut web_urls = Vec::with_capacity(values.len());
        let mut web_origins = Vec::new();
        for value in values {
            let url = crate::web_fetch::canonicalize_url(value).map_err(planning_error)?;
            if !seen_urls.insert(url.full.clone()) {
                return Err(planning_error(format!(
                    "duplicate research URL: {}",
                    url.full
                )));
            }
            if seen_origins.insert(url.origin.clone()) {
                web_origins.push(url.origin);
            }
            web_urls.push(url.full);
        }
        self.web_urls = web_urls;
        self.web_origins = web_origins;
        Ok(self)
    }

    fn reference_ids(&self) -> Vec<String> {
        self.references
            .iter()
            .map(|reference| reference.id().to_owned())
            .collect()
    }

    fn revalidate(&self, workspace: &ManagedWorkspace) -> Result<(), RuntimePortError> {
        let mut workspaces = vec![workspace];
        if let Some(linked) = self.linked_workspace.as_deref() {
            workspaces.push(linked);
        }
        codepursuit_platform::reject_workspace_overlaps(&workspaces, &self.references)
            .map_err(planning_error)
    }
}

pub(crate) struct DirectReviewOutcome {
    pub(crate) child: ChildOutcome,
    /// Present only when the parent summary omits part of the answer.
    pub(crate) full_answer: Option<String>,
    pub(crate) coverage: Option<crate::review::coverage::ReviewCoverage>,
}

impl DirectReviewOutcome {
    fn before_child(outcome: EffectOutcome, summary: String) -> Self {
        Self {
            child: ChildOutcome {
                outcome,
                summary,
                model_requests: 0,
                tool_calls: 0,
                usage: Vec::new(),
            },
            full_answer: None,
            coverage: None,
        }
    }
}

#[derive(Clone)]
struct ResearchLaunchConfig {
    workspace: Arc<ManagedWorkspace>,
    scope: ResearchScope,
    state_root: PathBuf,
    instructions: WorkspaceInstructionPolicy,
    provider: Arc<ResearchProviderFactory>,
    goal_meter: GoalMeterBinding,
    skill_input: Option<Arc<CapturedSkillInput>>,
}

pub(crate) struct BackgroundResearchLaunch {
    pub(crate) task_id: String,
    pub(crate) child_session_id: SessionId,
    pub(crate) objective: String,
    pub(crate) model: String,
    pub(crate) effort: Option<String>,
    run: Option<BackgroundResearchRun>,
    prepared: Option<PreparedBackgroundResearch>,
}

struct BackgroundResearchRun {
    child_session_id: SessionId,
    objective: String,
    invocation_id: String,
    config: ResearchLaunchConfig,
    descriptor: SessionDescriptor,
}

struct PreparedBackgroundResearch {
    start: Option<mpsc::Sender<ResearchWorkerStart>>,
    handle: Option<JoinHandle<()>>,
}

struct ResearchWorkerStart {
    worker: Arc<ResearchWorker>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackgroundResearchCompletion {
    pub(crate) outcome: EffectOutcome,
    pub(crate) summary: String,
    pub(crate) model_requests: Option<u32>,
    pub(crate) tool_calls: Option<usize>,
    pub(crate) usage_json: Option<String>,
}

struct ResearchWorkerState {
    completion: Option<BackgroundResearchCompletion>,
}

struct ResearchWorker {
    cancellation: ProcessCancellation,
    state: Mutex<ResearchWorkerState>,
    completed: Condvar,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl PreparedBackgroundResearch {
    fn open(run: BackgroundResearchRun) -> Result<Self, RuntimePortError> {
        let (ready_sender, ready_receiver) = mpsc::sync_channel(0);
        let (start, start_receiver) = mpsc::channel::<ResearchWorkerStart>();
        let handle = thread::Builder::new()
            .name("codepursuit-research-worker".to_owned())
            .spawn(move || {
                let runtime = match open_follow_up_runtime(
                    &run.config.state_root,
                    &run.config.workspace,
                    &run.config.scope,
                    run.config.instructions,
                    &run.child_session_id,
                    &run.descriptor,
                ) {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_sender.send(Err(error.detail().to_owned()));
                        return;
                    }
                };
                if ready_sender.send(Ok(())).is_err() {
                    return;
                }
                if let Ok(start) = start_receiver.recv() {
                    finish_background_worker(run, Some(runtime), start.worker, start.wake);
                }
            })
            .map_err(planning_error)?;
        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                start: Some(start),
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(planning_error(error))
            }
            Err(error) => {
                let _ = handle.join();
                Err(planning_error(format!(
                    "research child preparation ended before admission: {error}"
                )))
            }
        }
    }

    fn start(
        mut self,
        worker: Arc<ResearchWorker>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<JoinHandle<()>, std::io::Error> {
        self.start
            .take()
            .expect("prepared research worker has a start channel")
            .send(ResearchWorkerStart { worker, wake })
            .map_err(|_| std::io::Error::other("prepared research worker exited before start"))?;
        Ok(self
            .handle
            .take()
            .expect("prepared research worker has a handle"))
    }
}

impl Drop for PreparedBackgroundResearch {
    fn drop(&mut self) {
        drop(self.start.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn finish_background_worker(
    run: BackgroundResearchRun,
    runtime: Option<SessionRuntime>,
    worker: Arc<ResearchWorker>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let completion = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run.run_background(worker.cancellation.clone(), runtime)
    }))
    .unwrap_or_else(|_| BackgroundResearchCompletion {
        outcome: EffectOutcome::OutcomeUnknown,
        summary: "Research child worker panicked; inspect the child Session. Its Provider request was not retried.".to_owned(),
        model_requests: None,
        tool_calls: None,
        usage_json: None,
    });
    worker
        .state
        .lock()
        .expect("research worker state lock poisoned")
        .completion = Some(completion);
    worker.completed.notify_all();
    wake();
}

pub(crate) struct BackgroundResearchTasks {
    handles: Mutex<BTreeMap<String, Arc<ResearchWorker>>>,
    durable: Mutex<BTreeMap<String, codepursuit_storage::BackgroundResearchTask>>,
}

impl BackgroundResearchTasks {
    fn new() -> Self {
        Self {
            handles: Mutex::new(BTreeMap::new()),
            durable: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn cache_task(&self, task: codepursuit_storage::BackgroundResearchTask) {
        self.durable
            .lock()
            .expect("research task cache lock poisoned")
            .insert(task.task_id.clone(), task);
    }

    pub(crate) fn durable_task(
        &self,
        task_id: &str,
    ) -> Option<codepursuit_storage::BackgroundResearchTask> {
        self.durable
            .lock()
            .expect("research task cache lock poisoned")
            .get(task_id)
            .cloned()
    }

    pub(crate) fn durable_tasks(&self) -> Vec<codepursuit_storage::BackgroundResearchTask> {
        self.durable
            .lock()
            .expect("research task cache lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    fn start(
        &self,
        task_id: &str,
        launch: BackgroundResearchLaunch,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), std::io::Error> {
        let worker = Arc::new(ResearchWorker {
            cancellation: ProcessCancellation::default(),
            state: Mutex::new(ResearchWorkerState { completion: None }),
            completed: Condvar::new(),
            join: Mutex::new(None),
        });
        {
            let mut handles = self
                .handles
                .lock()
                .expect("research task registry lock poisoned");
            if handles.len() >= MAX_BACKGROUND_RESEARCH_TASKS || handles.contains_key(task_id) {
                return Err(std::io::Error::other(
                    "research task registry is at capacity or task identity is already registered",
                ));
            }
            handles.insert(task_id.to_owned(), Arc::clone(&worker));
        }
        let task_id = task_id.to_owned();
        let worker_ref = Arc::clone(&worker);
        let handle = match if let Some(prepared) = launch.prepared {
            prepared.start(worker_ref, wake)
        } else {
            let run = launch.run.expect("new research launch has a run");
            thread::Builder::new()
                .name("codepursuit-research-worker".to_owned())
                .spawn(move || finish_background_worker(run, None, worker_ref, wake))
        } {
            Ok(handle) => handle,
            Err(error) => {
                self.handles
                    .lock()
                    .expect("research task registry lock poisoned")
                    .remove(&task_id);
                return Err(error);
            }
        };
        *worker
            .join
            .lock()
            .expect("research worker join lock poisoned") = Some(handle);
        Ok(())
    }

    pub(crate) fn task_ids(&self) -> Vec<String> {
        self.handles
            .lock()
            .expect("research task registry lock poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn has_live_tasks(&self) -> bool {
        !self
            .handles
            .lock()
            .expect("research task registry lock poisoned")
            .is_empty()
    }

    fn worker(&self, task_id: &str) -> Option<Arc<ResearchWorker>> {
        self.handles
            .lock()
            .expect("research task registry lock poisoned")
            .get(task_id)
            .cloned()
    }

    pub(crate) fn wait(
        &self,
        task_id: &str,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Option<BackgroundResearchCompletion> {
        let worker = self.worker(task_id)?;
        let deadline = Instant::now() + timeout;
        let mut state = worker
            .state
            .lock()
            .expect("research worker state lock poisoned");
        loop {
            if let Some(completion) = &state.completion {
                return Some(completion.clone());
            }
            if cancellation.is_cancelled() || Instant::now() >= deadline {
                return None;
            }
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            let (next, _) = worker
                .completed
                .wait_timeout(state, remaining)
                .expect("research worker state lock poisoned");
            state = next;
        }
    }

    fn terminal_payload(
        &self,
        operation: &str,
        task: &codepursuit_storage::BackgroundResearchTask,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Option<serde_json::Value> {
        if let Some(completion) = self.wait(&task.task_id, timeout, cancellation) {
            return Some(research_completion_payload(operation, task, completion));
        }
        // The owner can reap the worker between the initial lookup and wait,
        // including while stop is joining it. It publishes the terminal record first.
        let current = self.durable_task(&task.task_id)?;
        current
            .state
            .is_terminal()
            .then(|| research_status_payload(&current))
    }

    pub(crate) fn cancel_and_join(&self, task_id: &str) -> Result<bool, String> {
        let Some(worker) = self.worker(task_id) else {
            return Ok(false);
        };
        worker.cancellation.cancel();
        let join = worker
            .join
            .lock()
            .expect("research worker join lock poisoned")
            .take();
        if let Some(join) = join {
            join.join()
                .map_err(|_| "research child worker panicked".to_owned())?;
        }
        Ok(true)
    }

    pub(crate) fn join_completed(&self, task_id: &str) -> Result<(), String> {
        let Some(worker) = self.worker(task_id) else {
            return Ok(());
        };
        let join = worker
            .join
            .lock()
            .expect("research worker join lock poisoned")
            .take();
        if let Some(join) = join {
            join.join()
                .map_err(|_| "research child worker panicked".to_owned())?;
        }
        Ok(())
    }

    pub(crate) fn remove(&self, task_id: &str) {
        self.handles
            .lock()
            .expect("research task registry lock poisoned")
            .remove(task_id);
    }
}

impl Drop for BackgroundResearchTasks {
    fn drop(&mut self) {
        let handles = self
            .handles
            .get_mut()
            .expect("research task registry lock poisoned");
        for worker in handles.values() {
            worker.cancellation.cancel();
        }
        for worker in handles.values() {
            if let Some(join) = worker
                .join
                .lock()
                .expect("research worker join lock poisoned")
                .take()
            {
                let _ = join.join();
            }
        }
    }
}

pub(crate) struct ResearchRegistry {
    workspace: Arc<ManagedWorkspace>,
    linked_workspace: Option<Arc<ManagedWorkspace>>,
    references: Arc<Vec<ReferenceDirectory>>,
    state_root: PathBuf,
    parent_session_id: SessionId,
    descriptor: SessionDescriptor,
    instructions: WorkspaceInstructionPolicy,
    model_limits: BTreeMap<String, ModelContextLimits>,
    provider: Arc<ResearchProviderFactory>,
    tasks: Arc<BackgroundResearchTasks>,
    skill_input: Option<Arc<CapturedSkillInput>>,
    mcp_registry: Option<Arc<McpRegistry>>,
    parent_store: Option<ToolOutputStore>,
}

impl ResearchRegistry {
    pub(crate) fn new(
        workspace: Arc<ManagedWorkspace>,
        state_root: PathBuf,
        parent_session_id: SessionId,
        descriptor: SessionDescriptor,
        instructions: WorkspaceInstructionPolicy,
        provider: impl Fn(
            &SessionDescriptor,
            &[String],
            &[String],
            &[ProviderToolDefinition],
        ) -> Result<Box<dyn ChildProvider>, RuntimePortError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            workspace,
            linked_workspace: None,
            references: Arc::new(Vec::new()),
            state_root,
            parent_session_id,
            descriptor,
            instructions,
            model_limits: BTreeMap::new(),
            provider: Arc::new(provider),
            tasks: Arc::new(BackgroundResearchTasks::new()),
            skill_input: None,
            mcp_registry: None,
            parent_store: None,
        }
    }

    pub(crate) fn with_roots(
        mut self,
        linked_workspace: Option<Arc<ManagedWorkspace>>,
        references: Arc<Vec<ReferenceDirectory>>,
    ) -> Self {
        self.linked_workspace = linked_workspace;
        self.references = references;
        self
    }

    pub(crate) fn with_model_limits(
        mut self,
        model_limits: BTreeMap<String, ModelContextLimits>,
    ) -> Self {
        self.model_limits = model_limits;
        self
    }

    /// Rebind the registry to another parent Session while retaining the
    /// configured Workspace, child state root, descriptor, and Provider
    /// factory. A switched parent must not continue to identify research
    /// children as belonging to the Session that was active before it.
    pub(crate) fn for_session(&self, parent_session_id: SessionId) -> Arc<Self> {
        Arc::new(Self {
            workspace: Arc::clone(&self.workspace),
            linked_workspace: self.linked_workspace.clone(),
            references: Arc::clone(&self.references),
            state_root: self.state_root.clone(),
            parent_session_id,
            descriptor: self.descriptor.clone(),
            instructions: self.instructions,
            model_limits: self.model_limits.clone(),
            provider: Arc::clone(&self.provider),
            tasks: Arc::new(BackgroundResearchTasks::new()),
            skill_input: None,
            mcp_registry: self.mcp_registry.clone(),
            parent_store: None,
        })
    }

    /// Rebind the registry to the parent Session's durable model settings while
    /// retaining its Workspace, child state root, parent identity, instructions,
    /// and Provider factory.
    pub(crate) fn for_model_settings(&self, descriptor: SessionDescriptor) -> Arc<Self> {
        Arc::new(Self {
            workspace: Arc::clone(&self.workspace),
            linked_workspace: self.linked_workspace.clone(),
            references: Arc::clone(&self.references),
            state_root: self.state_root.clone(),
            parent_session_id: self.parent_session_id.clone(),
            descriptor,
            instructions: self.instructions,
            model_limits: self.model_limits.clone(),
            provider: Arc::clone(&self.provider),
            tasks: Arc::clone(&self.tasks),
            skill_input: self.skill_input.clone(),
            mcp_registry: self.mcp_registry.clone(),
            parent_store: self.parent_store.clone(),
        })
    }

    /// Pin one accepted input for planning, authorization, and worker launch.
    pub(crate) fn for_invocation(
        &self,
        skill_input: Option<Arc<CapturedSkillInput>>,
        mcp_registry: Option<Arc<McpRegistry>>,
        parent_store: ToolOutputStore,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace: Arc::clone(&self.workspace),
            linked_workspace: self.linked_workspace.clone(),
            references: Arc::clone(&self.references),
            state_root: self.state_root.clone(),
            parent_session_id: self.parent_session_id.clone(),
            descriptor: self.descriptor.clone(),
            instructions: self.instructions,
            model_limits: self.model_limits.clone(),
            provider: Arc::clone(&self.provider),
            tasks: Arc::clone(&self.tasks),
            skill_input,
            mcp_registry,
            parent_store: Some(parent_store),
        })
    }

    pub(crate) fn plan(&self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        match call.name() {
            RESEARCH_OPERATION => {
                let task: ResearchTask =
                    serde_json::from_str(call.arguments()).map_err(planning_error)?;
                let intent = self.intent(
                    call.tool_call_id().clone(),
                    &task.task,
                    task.background.unwrap_or(false),
                    task.child_session_id.as_deref(),
                    task.linked_workspace_id.as_deref(),
                    task.reference_ids.as_deref(),
                    task.web_urls.as_deref(),
                    task.mcp_search_sources.as_deref(),
                )?;
                if task.child_session_id.is_none() {
                    let grant = serde_json::from_str(intent.normalized_arguments())
                        .expect("planned research intent is canonical JSON");
                    child_descriptor(
                        &self.descriptor,
                        &self.parent_session_id,
                        call.attempt_id(),
                        intent.digest().as_str(),
                        grant,
                        effective_child_model_limits(&self.descriptor, &self.model_limits),
                    )
                    .map_err(planning_error)?;
                }
                Ok(intent)
            }
            RESEARCH_STATUS_OPERATION | RESEARCH_WAIT_OPERATION | RESEARCH_STOP_OPERATION => {
                let control: ResearchControl =
                    serde_json::from_str(call.arguments()).map_err(planning_error)?;
                self.control_intent(call.tool_call_id().clone(), call.name(), &control)
            }
            RESEARCH_RESULT_READ_OPERATION => {
                let arguments: ResearchResultRead =
                    serde_json::from_str(call.arguments()).map_err(planning_error)?;
                self.result_read_intent(call.tool_call_id().clone(), &arguments)
            }
            _ => Err(planning_error("unsupported research operation")),
        }
    }

    pub(crate) fn task_registry(&self) -> Arc<BackgroundResearchTasks> {
        Arc::clone(&self.tasks)
    }

    pub(crate) fn prepare_background_launch(
        &self,
        intent: &ToolIntent,
        attempt_id: &ModelAttemptId,
        goal_meter: GoalMeterBinding,
    ) -> Result<Option<BackgroundResearchLaunch>, RuntimePortError> {
        if intent.normalized_operation() != RESEARCH_OPERATION {
            return Ok(None);
        }
        let arguments: serde_json::Value = serde_json::from_str(intent.normalized_arguments())
            .expect("authorized research intent is canonical JSON");
        if arguments
            .get("background")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return Ok(None);
        }
        let objective = arguments["task"]
            .as_str()
            .expect("canonical research task is text")
            .to_owned();
        let invocation_id = self.child_identity(attempt_id, intent);
        let task_id = format!("research-task-{invocation_id}");
        let continuation = arguments
            .get("child_session_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let (child_session_id, descriptor, scope) = if let Some(value) = continuation.as_deref() {
            let child_id = canonical_research_child_session_id(value)?;
            let (descriptor, scope) = self.follow_up_descriptor(&child_id, &arguments)?;
            (child_id, descriptor, scope)
        } else {
            let child_id = SessionId::new(format!("research-{invocation_id}"))
                .expect("derived child Session ID is bounded ASCII");
            let scope = self.scope_for_grant(&arguments)?;
            let descriptor = child_descriptor(
                &self.descriptor,
                &self.parent_session_id,
                attempt_id,
                intent.digest().as_str(),
                arguments,
                effective_child_model_limits(&self.descriptor, &self.model_limits),
            )?;
            (child_id, descriptor, scope)
        };
        let model = descriptor.provider_target().model().as_str().to_owned();
        let effort = descriptor.reasoning_effort().map(str::to_owned);
        let run = BackgroundResearchRun {
            child_session_id: child_session_id.clone(),
            objective: objective.clone(),
            invocation_id,
            config: self.launch_config(goal_meter, scope),
            descriptor,
        };
        let (run, prepared) = if continuation.is_some() {
            (None, Some(PreparedBackgroundResearch::open(run)?))
        } else {
            (Some(run), None)
        };
        Ok(Some(BackgroundResearchLaunch {
            task_id,
            child_session_id,
            objective,
            model,
            effort,
            run,
            prepared,
        }))
    }

    pub(crate) fn start_background(
        &self,
        launch: BackgroundResearchLaunch,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), std::io::Error> {
        let task_id = launch.task_id.clone();
        self.tasks.start(&task_id, launch, wake)
    }

    pub(crate) fn research_tasks(&self) -> Arc<BackgroundResearchTasks> {
        Arc::clone(&self.tasks)
    }

    pub(crate) fn stop_research_task(&self, task_id: &str) -> Result<bool, String> {
        self.tasks.cancel_and_join(task_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn intent(
        &self,
        call_id: ToolCallId,
        task: &str,
        background: bool,
        child_session_id: Option<&str>,
        linked_workspace_id: Option<&str>,
        reference_ids: Option<&[String]>,
        web_urls: Option<&[String]>,
        mcp_search_sources: Option<&[ResearchMcpSelection]>,
    ) -> Result<ToolIntent, RuntimePortError> {
        if child_session_id.is_some() && (linked_workspace_id.is_some() || reference_ids.is_some())
        {
            return Err(planning_error(
                "root selection is only valid when creating research; a continued child keeps its original roots",
            ));
        }
        if child_session_id.is_some() && web_urls.is_some() {
            return Err(planning_error(
                "web_urls is only valid when creating research; a continued child keeps its original URLs",
            ));
        }
        if child_session_id.is_some() && mcp_search_sources.is_some() {
            return Err(planning_error(
                "mcp_search_sources is only valid when creating research; a continued child keeps its original sources",
            ));
        }
        let child_descriptor = if let Some(value) = child_session_id {
            let session_id = canonical_research_child_session_id(value)?;
            Some((
                session_id.clone(),
                self.read_follow_up_descriptor(&session_id)?,
            ))
        } else {
            None
        };
        let scope = if let Some((_, (_, scope))) = &child_descriptor {
            scope.clone()
        } else {
            let mut scope = self
                .resolve_scope(linked_workspace_id, reference_ids.unwrap_or_default(), None)?
                .with_web_urls(web_urls.unwrap_or_default())?;
            scope.mcp_sources = self.select_mcp_sources(mcp_search_sources.unwrap_or_default())?;
            scope
        };
        self.intent_for_scope(
            call_id,
            task,
            background,
            child_descriptor
                .as_ref()
                .map(|(session_id, (descriptor, _))| (session_id, descriptor)),
            &scope,
        )
    }

    fn intent_for_scope(
        &self,
        call_id: ToolCallId,
        task: &str,
        background: bool,
        child_descriptor: Option<(&SessionId, &SessionDescriptor)>,
        scope: &ResearchScope,
    ) -> Result<ToolIntent, RuntimePortError> {
        if task.trim().is_empty() || task.len() > MAX_TASK_BYTES {
            return Err(planning_error(
                "research task must be nonempty and at most 8192 UTF-8 bytes",
            ));
        }
        let effect_id = EffectId::new(format!("research-effect:{}", call_id.as_str()))
            .map_err(planning_error)?;
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::RuntimeSubagent,
            "research",
            self.workspace.binding().workspace_id().clone(),
        )
        .map_err(planning_error)?;
        let mut normalized = json!({"schema_version":1, "task":task, "scope":"read-only Workspace", "max_model_requests":8, "timeout_ms":RESEARCH_TIMEOUT.as_millis(), "max_summary_bytes":MAX_SUMMARY_BYTES, "depth":1});
        normalized["root_grant"] = json!(&scope.grant);
        if !scope.web_urls.is_empty() {
            normalized["web_urls"] = json!(&scope.web_urls);
        }
        if !scope.mcp_sources.grants().is_empty() {
            normalized["mcp_search_sources"] = json!(scope.mcp_sources.grants());
        }
        if let Some(skill_input) = &self.skill_input {
            normalized["skill_input"] = skill_input.normalized();
        }
        if background {
            normalized["background"] = json!(true);
        }
        if let Some((session_id, _)) = child_descriptor {
            normalized["child_session_id"] = json!(session_id);
        }
        let egress_descriptor =
            child_descriptor.map_or(&self.descriptor, |(_, descriptor)| descriptor);
        let mut resources = vec![crate::tools::workspace_resource(
            self.workspace.binding().workspace_id(),
            ".",
            "read",
        )];
        if let Some(linked) = &scope.linked_workspace {
            resources.push(crate::tools::workspace_resource(
                linked.binding().workspace_id(),
                ".",
                "read",
            ));
        }
        resources.extend(
            scope
                .references
                .iter()
                .map(|reference| crate::tools::reference_resource(reference, None, "read")),
        );
        resources.extend(scope.web_urls.iter().cloned());
        resources.extend(scope.mcp_sources.resources());
        let provider_origin = egress_descriptor.provider_target().endpoint().origin();
        let mut egress_destinations = vec![provider_origin.to_owned()];
        egress_destinations.extend(
            scope
                .web_origins
                .iter()
                .filter(|origin| origin.as_str() != provider_origin)
                .cloned(),
        );
        for destination in scope.mcp_sources.egress_destinations() {
            if !egress_destinations.contains(&destination) {
                egress_destinations.push(destination);
            }
        }
        ToolIntent::new(
            call_id,
            principal,
            RESEARCH_OPERATION,
            normalized.to_string(),
            resources,
            egress_destinations,
            vec![PlannedEffect::new(
                effect_id,
                EffectRecovery::ManualRecovery,
            )],
        )
        .map_err(planning_error)
    }

    pub(crate) fn authorizes(&self, intent: &ToolIntent) -> bool {
        if intent.principal().kind() != ToolPrincipalKind::RuntimeSubagent
            || intent.principal().id() != "research"
        {
            return false;
        }
        match intent.normalized_operation() {
            RESEARCH_OPERATION => {
                let Ok(arguments) =
                    serde_json::from_str::<serde_json::Value>(intent.normalized_arguments())
                else {
                    return false;
                };
                let Some(task) = arguments.get("task").and_then(serde_json::Value::as_str) else {
                    return false;
                };
                let background = arguments
                    .get("background")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let child_session_id = arguments
                    .get("child_session_id")
                    .and_then(serde_json::Value::as_str);
                let child_descriptor = if let Some(value) = child_session_id {
                    let Ok(session_id) = canonical_research_child_session_id(value) else {
                        return false;
                    };
                    let Ok((descriptor, scope)) = self.read_follow_up_descriptor(&session_id)
                    else {
                        return false;
                    };
                    Some((session_id, descriptor, scope))
                } else {
                    None
                };
                let scope = if let Some((_, _, scope)) = &child_descriptor {
                    scope.clone()
                } else {
                    let Ok(scope) = self.scope_for_grant(&arguments) else {
                        return false;
                    };
                    scope
                };
                self.intent_for_scope(
                    intent.tool_call_id().clone(),
                    task,
                    background,
                    child_descriptor
                        .as_ref()
                        .map(|(session_id, descriptor, _)| (session_id, descriptor)),
                    &scope,
                )
                .is_ok_and(|expected| expected == *intent)
            }
            RESEARCH_STATUS_OPERATION | RESEARCH_WAIT_OPERATION | RESEARCH_STOP_OPERATION => {
                let Ok(arguments) =
                    serde_json::from_str::<ResearchControl>(intent.normalized_arguments())
                else {
                    return false;
                };
                self.control_intent(
                    intent.tool_call_id().clone(),
                    intent.normalized_operation(),
                    &arguments,
                )
                .is_ok_and(|expected| expected == *intent)
            }
            RESEARCH_RESULT_READ_OPERATION => {
                let Ok(arguments) =
                    serde_json::from_str::<ResearchResultRead>(intent.normalized_arguments())
                else {
                    return false;
                };
                self.result_read_intent(intent.tool_call_id().clone(), &arguments)
                    .is_ok_and(|expected| expected == *intent)
            }
            _ => false,
        }
    }

    fn control_intent(
        &self,
        call_id: ToolCallId,
        operation: &str,
        arguments: &ResearchControl,
    ) -> Result<ToolIntent, RuntimePortError> {
        validate_task_id(&arguments.task_id)?;
        let (normalized, recovery) = match operation {
            RESEARCH_STATUS_OPERATION | RESEARCH_STOP_OPERATION => {
                if arguments.timeout_ms.is_some() {
                    return Err(planning_error(
                        "timeout_ms is only valid for agent.research.wait",
                    ));
                }
                (
                    json!({"task_id":arguments.task_id}),
                    if operation == RESEARCH_STOP_OPERATION {
                        EffectRecovery::ManualRecovery
                    } else {
                        EffectRecovery::SafeRetry
                    },
                )
            }
            RESEARCH_WAIT_OPERATION => {
                let timeout_ms = arguments
                    .timeout_ms
                    .unwrap_or(DEFAULT_RESEARCH_WAIT.as_millis() as u64);
                if !(1_000..=MAX_RESEARCH_WAIT.as_millis() as u64).contains(&timeout_ms) {
                    return Err(planning_error(
                        "agent.research.wait timeout_ms must be between 1000 and 30000",
                    ));
                }
                (
                    json!({"task_id":arguments.task_id,"timeout_ms":timeout_ms}),
                    EffectRecovery::SafeRetry,
                )
            }
            _ => return Err(planning_error("unsupported research control operation")),
        };
        let principal = research_principal(&self.workspace)?;
        let effect_id = EffectId::new(format!("research-control:{}", call_id.as_str()))
            .map_err(planning_error)?;
        ToolIntent::new(
            call_id,
            principal,
            operation,
            normalized.to_string(),
            vec![format!("research-task:{}", arguments.task_id)],
            Vec::new(),
            vec![PlannedEffect::new(effect_id, recovery)],
        )
        .map_err(planning_error)
    }

    fn result_read_intent(
        &self,
        call_id: ToolCallId,
        arguments: &ResearchResultRead,
    ) -> Result<ToolIntent, RuntimePortError> {
        if !(4..=MAX_RESEARCH_RESULT_READ_BYTES).contains(&arguments.byte_count) {
            return Err(planning_error(
                "agent.research.read byte_count must be between 4 and 49152",
            ));
        }
        let effect_id =
            EffectId::new(format!("research-read:{}", call_id.as_str())).map_err(planning_error)?;
        ToolIntent::new(
            call_id,
            research_principal(&self.workspace)?,
            RESEARCH_RESULT_READ_OPERATION,
            serde_json::to_string(arguments).map_err(planning_error)?,
            vec![format!(
                "research-result:{}:{}",
                arguments.attempt_id.as_str(),
                arguments.effect_id.as_str()
            )],
            Vec::new(),
            vec![PlannedEffect::new(effect_id, EffectRecovery::SafeRetry)],
        )
        .map_err(planning_error)
    }

    pub(crate) fn execute_result_read(
        &self,
        intent: &ToolIntent,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let arguments: ResearchResultRead = serde_json::from_str(intent.normalized_arguments())
            .expect("authorized research result read is canonical JSON");
        let text = match self.read_result(&arguments) {
            Ok(text) => text,
            Err(detail) => {
                let result = ToolResult::text(
                    format!(
                        "Research answer unavailable: {}",
                        crate::mcp::concise_issue(&detail)
                    ),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
                return Ok(ToolHandlerReturn::new(
                    intent.effect().effect_id().clone(),
                    EffectOutcome::Failed,
                    result,
                ));
            }
        };
        let result = ToolResult::text(
            text,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            intent.effect().effect_id().clone(),
            EffectOutcome::Applied,
            result,
        ))
    }

    fn read_result(&self, arguments: &ResearchResultRead) -> Result<String, String> {
        let store = self
            .parent_store
            .as_ref()
            .ok_or_else(|| "current parent research store is unavailable".to_owned())?;
        let source = store
            .read_research_invocation(&arguments.attempt_id, &arguments.effect_id)
            .map_err(|error| format!("original research invocation is unavailable: {error}"))?;
        if source.parent_session_id != self.parent_session_id
            || source.intent.normalized_operation() != RESEARCH_OPERATION
        {
            return Err(
                "original research invocation does not belong to the current parent".into(),
            );
        }
        let canonical: serde_json::Value =
            serde_json::from_str(source.intent.normalized_arguments())
                .map_err(|error| format!("original research intent is invalid: {error}"))?;
        let ToolResultContent::Json(result) = source.result.content() else {
            return Err("original research result is not JSON".into());
        };
        let result: serde_json::Value = serde_json::from_str(result)
            .map_err(|error| format!("original research result is invalid: {error}"))?;
        let invocation_id = self.child_identity(&arguments.attempt_id, &source.intent);
        let expected_child = match canonical.get("child_session_id") {
            Some(value) => value
                .as_str()
                .ok_or_else(|| "original research child Session is invalid".to_owned())?
                .to_owned(),
            None => format!("research-{invocation_id}"),
        };
        let child = canonical_research_child_session_id(&expected_child)
            .map_err(|error| error.detail().to_owned())?;
        if result.get("session_id").and_then(serde_json::Value::as_str) != Some(child.as_str()) {
            return Err("original research result does not match its child Session".into());
        }
        if let Some(task) = &source.background_task
            && (task.child_session_id != child.as_str()
                || task.attempt_id != arguments.attempt_id.as_str()
                || task.effect_id != arguments.effect_id.as_str())
        {
            return Err("original background research task does not match its source".into());
        }
        let prefix = format!("{}:research-child:{invocation_id}", child.as_str());
        let turn = TurnId::new(format!("{prefix}:turn")).map_err(|error| error.to_string())?;
        let start = CommandId::new(format!("{prefix}:start")).map_err(|error| error.to_string())?;
        let database = self
            .state_root
            .join(format!("{}.db", research_child_identity_from_id(&child)));
        let answer =
            codepursuit_storage::read_committed_turn_answer(&database, &child, &start, &turn)
                .map_err(|error| format!("original research answer is unavailable: {error}"))?;
        validate_research_child_grant(&child, &self.parent_session_id, &answer.descriptor)
            .map_err(|error| error.detail().to_owned())?;
        let text = answer
            .items
            .iter()
            .filter(|item| !item.text.trim().is_empty())
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        render_research_result_page(
            &source.parent_session_id,
            &source.parent_turn_id,
            arguments,
            source.intent.digest().as_str(),
            &invocation_id,
            &child,
            &turn,
            &answer.final_attempt_id,
            &text,
        )
    }

    pub(crate) fn execute_control(
        &self,
        intent: &ToolIntent,
        cancellation: ProcessCancellation,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let operation = intent.normalized_operation();
        let arguments: ResearchControl = serde_json::from_str(intent.normalized_arguments())
            .expect("authorized research control intent is canonical JSON");
        let task = self.tasks.durable_task(&arguments.task_id);
        let (outcome, payload) = match operation {
            RESEARCH_STATUS_OPERATION => match task {
                Some(task) => (EffectOutcome::Applied, research_status_payload(&task)),
                None => (
                    EffectOutcome::Failed,
                    json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"unavailable","error":"task_not_found"}),
                ),
            },
            RESEARCH_WAIT_OPERATION => {
                let timeout = Duration::from_millis(
                    arguments
                        .timeout_ms
                        .unwrap_or(DEFAULT_RESEARCH_WAIT.as_millis() as u64),
                );
                match task {
                    None => (
                        EffectOutcome::Failed,
                        json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"unavailable","error":"task_not_found"}),
                    ),
                    Some(task) if task.state.is_terminal() => {
                        (EffectOutcome::Applied, research_status_payload(&task))
                    }
                    Some(task) => {
                        match self
                            .tasks
                            .terminal_payload(operation, &task, timeout, &cancellation)
                        {
                            Some(payload) => (EffectOutcome::Applied, payload),
                            None if cancellation.is_cancelled() => (
                                EffectOutcome::Cancelled,
                                json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"wait_cancelled","task_cancelled":false}),
                            ),
                            None => (
                                EffectOutcome::Applied,
                                json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"running","wait_expired":true,"task_cancelled":false}),
                            ),
                        }
                    }
                }
            }
            RESEARCH_STOP_OPERATION => match task {
                None => (
                    EffectOutcome::Failed,
                    json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"unavailable","error":"task_not_found"}),
                ),
                Some(task) if task.state.is_terminal() => {
                    (EffectOutcome::Applied, research_status_payload(&task))
                }
                Some(task) => match self.tasks.cancel_and_join(&arguments.task_id) {
                    Ok(_) => match self.tasks.terminal_payload(
                        operation,
                        &task,
                        Duration::ZERO,
                        &cancellation,
                    ) {
                        Some(payload) => (EffectOutcome::Applied, payload),
                        None => (
                            EffectOutcome::OutcomeUnknown,
                            json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"outcome_unknown","confirmed_settlement":false}),
                        ),
                    },
                    Err(detail) => (
                        EffectOutcome::OutcomeUnknown,
                        json!({"schema_version":1,"operation":operation,"task_id":arguments.task_id,"state":"outcome_unknown","detail":crate::mcp::concise_issue(&detail)}),
                    ),
                },
            },
            _ => {
                return Err(RuntimePortError::new(
                    "unsupported research control operation",
                ));
            }
        };
        let result = ToolResult::json(
            payload.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            intent.effect().effect_id().clone(),
            outcome,
            result,
        ))
    }

    pub(crate) fn launch_task_result(
        task: &codepursuit_storage::BackgroundResearchTask,
        intent: &ToolIntent,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let result = ToolResult::json(
            json!({"schema_version":1,"operation":RESEARCH_OPERATION,"state":"accepted","task_id":task.task_id,"session_id":task.child_session_id}).to_string(),
            ToolResultSensitivity::Workspace, ToolResultInjectionBoundary::UntrustedExternal,
        ).map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            intent.effect().effect_id().clone(),
            EffectOutcome::Applied,
            result,
        ))
    }

    pub(crate) fn launch_spec(
        &self,
        launch: &BackgroundResearchLaunch,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        intent: &ToolIntent,
    ) -> codepursuit_storage::BackgroundResearchTaskSpec {
        codepursuit_storage::BackgroundResearchTaskSpec {
            task_id: launch.task_id.clone(),
            child_session_id: launch.child_session_id.as_str().to_owned(),
            turn_id: turn_id.as_str().to_owned(),
            attempt_id: attempt_id.as_str().to_owned(),
            tool_call_id: intent.tool_call_id().as_str().to_owned(),
            effect_id: intent.effect().effect_id().as_str().to_owned(),
            intent_digest: intent.digest().as_str().to_owned(),
            objective: launch.objective.clone(),
            model: launch.model.clone(),
            effort: launch.effort.clone(),
        }
    }

    fn child_identity(&self, attempt_id: &ModelAttemptId, intent: &ToolIntent) -> String {
        research_child_identity(
            &self.parent_session_id,
            attempt_id,
            intent.digest().as_str(),
        )
    }

    fn resolve_scope(
        &self,
        linked_id: Option<&str>,
        reference_ids: &[String],
        expected: Option<&ResearchRootGrant>,
    ) -> Result<ResearchScope, RuntimePortError> {
        let linked_workspace = match linked_id {
            Some(id) => Some(
                self.linked_workspace
                    .as_ref()
                    .filter(|workspace| workspace.binding().workspace_id().as_str() == id)
                    .cloned()
                    .ok_or_else(|| {
                        planning_error(format!("linked Workspace ID is not available: {id}"))
                    })?,
            ),
            None => None,
        };
        let mut seen = BTreeSet::new();
        let mut references = Vec::with_capacity(reference_ids.len());
        for id in reference_ids {
            if !seen.insert(id) {
                return Err(planning_error(format!("duplicate reference ID: {id}")));
            }
            references.push(
                self.references
                    .iter()
                    .find(|reference| reference.id() == id)
                    .cloned()
                    .ok_or_else(|| {
                        planning_error(format!("reference ID is not available: {id}"))
                    })?,
            );
        }
        let grant = ResearchRootGrant {
            linked_workspace: linked_workspace.as_ref().map(|workspace| ChildRootBinding {
                id: workspace.binding().workspace_id().as_str().to_owned(),
                root_identity: workspace.binding().root_identity().as_bytes().to_vec(),
            }),
            references: references
                .iter()
                .map(|reference| ChildRootBinding {
                    id: reference.id().to_owned(),
                    root_identity: reference.root_identity().as_bytes().to_vec(),
                })
                .collect(),
        };
        if expected.is_some_and(|original| original != &grant) {
            return Err(planning_error(
                "research root identity no longer matches its original grant",
            ));
        }
        Ok(ResearchScope {
            grant,
            linked_workspace,
            references: Arc::new(references),
            web_urls: Vec::new(),
            web_origins: Vec::new(),
            mcp_sources: ResearchMcpSources::default(),
        })
    }

    fn select_mcp_sources(
        &self,
        selections: &[ResearchMcpSelection],
    ) -> Result<ResearchMcpSources, RuntimePortError> {
        if selections.is_empty() {
            return Ok(ResearchMcpSources::default());
        }
        self.mcp_registry
            .as_ref()
            .ok_or_else(|| {
                planning_error("research MCP sources are unavailable in the parent session")
            })?
            .research_sources(selections)
            .map_err(planning_error)
    }

    fn scope_for_grant(
        &self,
        grant: &serde_json::Value,
    ) -> Result<ResearchScope, RuntimePortError> {
        let roots: ResearchRootGrant = match grant.get("root_grant") {
            Some(value) => serde_json::from_value(value.clone()).map_err(planning_error)?,
            None => ResearchRootGrant::default(),
        };
        let reference_ids = roots
            .references
            .iter()
            .map(|root| root.id.clone())
            .collect::<Vec<_>>();
        let web_urls = match grant.get("web_urls") {
            Some(value) => {
                serde_json::from_value::<Vec<String>>(value.clone()).map_err(planning_error)?
            }
            None => Vec::new(),
        };
        let mcp_grants = match grant.get("mcp_search_sources") {
            Some(value) => serde_json::from_value::<Vec<ResearchMcpGrant>>(value.clone())
                .map_err(planning_error)?,
            None => Vec::new(),
        };
        let selections: Vec<_> = mcp_grants
            .iter()
            .map(|grant| ResearchMcpSelection {
                server: grant.server.clone(),
                tool: grant.tool.clone(),
            })
            .collect();
        let mcp_sources = self.select_mcp_sources(&selections)?;
        if mcp_sources.grants() != mcp_grants.as_slice() {
            return Err(planning_error(
                "research MCP source no longer matches its original grant",
            ));
        }
        let mut scope = self
            .resolve_scope(
                roots.linked_workspace.as_ref().map(|root| root.id.as_str()),
                &reference_ids,
                Some(&roots),
            )?
            .with_web_urls(&web_urls)?;
        scope.mcp_sources = mcp_sources;
        Ok(scope)
    }

    fn read_follow_up_descriptor(
        &self,
        child_session_id: &SessionId,
    ) -> Result<(SessionDescriptor, ResearchScope), RuntimePortError> {
        let descriptor = SqliteRuntimeJournal::read_session_descriptor(
            self.state_root.join(format!(
                "{}.db",
                research_child_identity_from_id(child_session_id)
            )),
            child_session_id.clone(),
        )
        .map_err(planning_error)?;
        let grant =
            validate_research_child_grant(child_session_id, &self.parent_session_id, &descriptor)
                .map_err(planning_error)?;
        let scope = self.scope_for_grant(&grant)?;
        Ok((descriptor, scope))
    }

    fn follow_up_descriptor(
        &self,
        child_id: &SessionId,
        arguments: &serde_json::Value,
    ) -> Result<(SessionDescriptor, ResearchScope), RuntimePortError> {
        let (descriptor, scope) = self.read_follow_up_descriptor(child_id)?;
        let requested = self.scope_for_grant(arguments)?;
        if requested.grant != scope.grant {
            return Err(planning_error("research continuation root grant changed"));
        }
        if requested.web_urls != scope.web_urls {
            return Err(planning_error("research continuation URL grant changed"));
        }
        if requested.mcp_sources.grants() != scope.mcp_sources.grants() {
            return Err(planning_error("research continuation MCP grant changed"));
        }
        Ok((descriptor, scope))
    }

    fn launch_config(
        &self,
        goal_meter: GoalMeterBinding,
        scope: ResearchScope,
    ) -> ResearchLaunchConfig {
        ResearchLaunchConfig {
            workspace: Arc::clone(&self.workspace),
            scope,
            state_root: self.state_root.clone(),
            instructions: self.instructions,
            provider: Arc::clone(&self.provider),
            goal_meter,
            skill_input: self.skill_input.clone(),
        }
    }

    pub(crate) fn execute(
        &self,
        intent: &ToolIntent,
        attempt_id: &ModelAttemptId,
        cancellation: ProcessCancellation,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let deadline = Instant::now() + RESEARCH_TIMEOUT;
        if cancellation.is_cancelled() {
            return failed_result(
                intent,
                EffectOutcome::Cancelled,
                "Subtask cancelled before startup",
            );
        }
        let arguments: serde_json::Value = serde_json::from_str(intent.normalized_arguments())
            .expect("authorized research intent is canonical JSON");
        if arguments
            .get("background")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return Err(RuntimePortError::new(
                "background research launch must be admitted by the Session owner",
            ));
        }
        let task = arguments["task"]
            .as_str()
            .expect("authorized research task is text")
            .to_owned();
        let invocation_id = self.child_identity(attempt_id, intent);
        let (child_id, descriptor, scope, mut runtime) = if let Some(value) = arguments
            .get("child_session_id")
            .and_then(serde_json::Value::as_str)
        {
            let child_id = canonical_research_child_session_id(value)?;
            let (descriptor, scope) = match self.follow_up_descriptor(&child_id, &arguments) {
                Ok(descriptor) => descriptor,
                Err(error) => return failed_result(intent, EffectOutcome::Failed, error.detail()),
            };
            let runtime = match open_follow_up_runtime(
                &self.state_root,
                &self.workspace,
                &scope,
                self.instructions,
                &child_id,
                &descriptor,
            ) {
                Ok(runtime) => runtime,
                Err(error) => {
                    return failed_result(intent, EffectOutcome::Failed, error.detail());
                }
            };
            (child_id, descriptor, scope, runtime)
        } else {
            let child_id = SessionId::new(format!("research-{invocation_id}"))
                .expect("derived child Session ID is bounded ASCII");
            let scope = match self.scope_for_grant(&arguments) {
                Ok(scope) => scope,
                Err(error) => return failed_result(intent, EffectOutcome::Failed, error.detail()),
            };
            if let Err(error) = scope.revalidate(&self.workspace) {
                return failed_result(intent, EffectOutcome::Failed, error.detail());
            }
            let descriptor = match child_descriptor(
                &self.descriptor,
                &self.parent_session_id,
                attempt_id,
                intent.digest().as_str(),
                json!(arguments),
                effective_child_model_limits(&self.descriptor, &self.model_limits),
            ) {
                Ok(descriptor) => descriptor,
                Err(error) => return failed_result(intent, EffectOutcome::Failed, error.detail()),
            };
            let runtime = match SessionRuntime::create_in_workspaces(
                &self.state_root.join(format!("{invocation_id}.db")),
                WorkspaceHandles::new(self.workspace.clone(), scope.linked_workspace.clone()),
                child_id.clone(),
                &descriptor,
                BuiltinToolPolicy::Research,
                SessionApproval::AllowOnce,
                self.instructions,
            ) {
                Ok(runtime) => runtime,
                Err(error) => {
                    return failed_result(intent, EffectOutcome::Failed, &error.to_string());
                }
            };
            (child_id, descriptor, scope, runtime)
        };
        runtime.attach_reference_directories(Arc::clone(&scope.references));
        runtime.attach_research_web_urls(scope.web_urls.clone());
        runtime.attach_research_mcp_result_grant(!scope.mcp_sources.grants().is_empty());
        if let Err((outcome, detail)) = prepare_research_mcp(
            &mut runtime,
            &scope,
            Arc::clone(&self.workspace),
            &cancellation,
            deadline,
        ) {
            return failed_result(intent, outcome, &detail);
        }
        let input = match research_child_input(&mut runtime, task, self.skill_input.as_deref()) {
            Ok(input) => input,
            Err(error) => return failed_result(intent, EffectOutcome::Failed, error.detail()),
        };
        let mut provider = match (self.provider)(
            &descriptor,
            &scope.reference_ids(),
            &scope.web_urls,
            &scope.mcp_sources.provider_tools(),
        ) {
            Ok(provider) => provider,
            Err(error) => return failed_result(intent, EffectOutcome::Failed, error.detail()),
        };
        let budget_consumer = match provider
            .context_budget_consumer(runtime.effective_model_limits())
        {
            Ok(consumer) => consumer,
            Err(error) => return failed_result(intent, EffectOutcome::Failed, &error.to_string()),
        };
        if let Err(error) = runtime.attach_context_budget_consumer(budget_consumer) {
            return failed_result(intent, EffectOutcome::Failed, &error.to_string());
        }
        let remaining = match remaining_research_time(&cancellation, deadline) {
            Ok(remaining) => remaining,
            Err((outcome, detail)) => return failed_result(intent, outcome, &detail),
        };
        let child = run_child(
            &mut runtime,
            &mut provider,
            input,
            &invocation_id,
            cancellation,
            remaining,
            emit,
            goal_meter,
        )?;
        let (summary, _) = split_summary(child.summary);
        let mut payload = json!({"schema_version":1, "session_id":child_id, "summary":summary,
            "model_requests":child.model_requests, "tool_calls":child.tool_calls,
            "usage":crate::view::provider_usage_views(&child.usage)});
        if child.outcome == EffectOutcome::Applied {
            payload["result_source"] = json!({
                "attempt_id":attempt_id,
                "effect_id":intent.effect().effect_id(),
            });
        }
        let result = ToolResult::json(
            payload.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            intent.effect().effect_id().clone(),
            child.outcome,
            result,
        ))
    }

    /// Derive the child identity for the direct local review path. The
    /// identity is deterministic and can therefore be written to the parent
    /// journal before the child Provider is created.
    pub(crate) fn direct_child_id(&self, turn_id: &TurnId, review: &str) -> SessionId {
        let identity = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(self.parent_session_id.as_str(), turn_id.as_str(), review))
                    .expect("direct review child identity is serializable"),
            )
        );
        SessionId::new(format!("research-{identity}"))
            .expect("derived direct review child Session ID is bounded ASCII")
    }

    /// Execute a direct review using the same isolated Research child runner
    /// as `agent.research`, without manufacturing a parent ToolIntent or model
    /// attempt. The caller must have committed `ReviewStartedPayload` first.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_direct(
        &self,
        review: &ReviewStartedPayload,
        untracked_paths: &[String],
        manifest: Option<crate::review::manifest::Manifest>,
        selected_workspace: &ManagedWorkspace,
        cancellation: ProcessCancellation,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
    ) -> Result<DirectReviewOutcome, RuntimePortError> {
        if cancellation.is_cancelled() {
            return Ok(DirectReviewOutcome::before_child(
                EffectOutcome::Cancelled,
                "Review cancelled before child startup.".to_owned(),
            ));
        }
        let prepared: Result<_, RuntimePortError> = (|| {
            validate_direct_review_task(&review.task)?;
            let expected_child = self.direct_child_id(&review.turn_id, &review.task);
            if expected_child != review.child_session_id {
                return Err(planning_error(
                    "direct review child identity does not match its durable start barrier",
                ));
            }
            let linked_id = (review.workspace_id != *self.workspace.binding().workspace_id())
                .then_some(review.workspace_id.as_str());
            let scope = self
                .resolve_scope(linked_id, &[], None)
                .and_then(|scope| {
                    self.validate_direct_review_scope(review, &scope, selected_workspace)?;
                    Ok(scope)
                })
                .map_err(|error| {
                    planning_error(format!(
                        "Could not validate direct review Workspace: {}",
                        error.detail()
                    ))
                })?;
            let mut snapshot = json!({
                "parent_session_id": self.parent_session_id,
                "parent_review_turn_id": review.turn_id,
                "parent_target": review.target,
                "parent_intent": "local-review",
                "grant": direct_review_grant(review, &scope.grant),
            });
            inherit_instruction_exclusions(&self.descriptor, &mut snapshot)?;
            let descriptor = SessionDescriptor::new(
                self.descriptor.provider_target().clone(),
                snapshot.to_string(),
            )
            .map_err(planning_error)?;
            let descriptor = copy_child_settings(&self.descriptor, descriptor).with_model_limits(
                effective_child_model_limits(&self.descriptor, &self.model_limits),
            );
            let identity = research_child_identity_from_id(&expected_child);
            let runtime = SessionRuntime::create_in_workspaces(
                &self.state_root.join(format!("{identity}.db")),
                WorkspaceHandles::new(self.workspace.clone(), scope.linked_workspace.clone()),
                expected_child.clone(),
                &descriptor,
                BuiltinToolPolicy::Research,
                SessionApproval::AllowOnce,
                self.instructions,
            )
            .map_err(planning_error)?;
            Ok((descriptor, scope, runtime))
        })();
        let (descriptor, scope, runtime) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(DirectReviewOutcome::before_child(
                    EffectOutcome::Failed,
                    format!("Could not start direct review child: {}", error.detail()),
                ));
            }
        };
        let invocation_id = research_child_identity_from_id(&review.child_session_id);
        self.run_direct_child(
            review,
            untracked_paths,
            None,
            manifest,
            review.task.clone(),
            &descriptor,
            &scope,
            runtime,
            invocation_id,
            cancellation,
            emit,
            goal_meter,
        )
    }

    /// Continue a review in the original child Session.
    /// Both parent start barriers must already be durable.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_direct_follow_up(
        &self,
        original: &ReviewStartedPayload,
        review: &ReviewStartedPayload,
        original_finding_headers: &[String],
        manifest: Option<crate::review::manifest::Manifest>,
        selected_workspace: &ManagedWorkspace,
        cancellation: ProcessCancellation,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
    ) -> Result<DirectReviewOutcome, RuntimePortError> {
        if cancellation.is_cancelled() {
            return Ok(DirectReviewOutcome::before_child(
                EffectOutcome::Cancelled,
                "Review cancelled before child startup.".to_owned(),
            ));
        }
        let prepared: Result<_, RuntimePortError> = (|| {
            validate_direct_review_task(&review.task)?;
            if self.direct_child_id(&original.turn_id, &original.task) != original.child_session_id
            {
                return Err(planning_error(
                    "direct review child identity does not match its original start barrier",
                ));
            }
            let identity = research_child_identity_from_id(&original.child_session_id);
            let database = self.state_root.join(format!("{identity}.db"));
            let descriptor = SqliteRuntimeJournal::read_session_descriptor(
                &database,
                original.child_session_id.clone(),
            )
            .map_err(planning_error)?;
            let saved: DirectReviewChildGrant =
                serde_json::from_str(descriptor.configuration_snapshot())
                    .map_err(planning_error)?;
            if saved.parent_session_id != self.parent_session_id
                || saved.parent_review_turn_id != original.turn_id
                || saved.parent_target != original.target
                || saved.parent_intent != "local-review"
                || saved
                    .grant
                    .get("origin")
                    .and_then(serde_json::Value::as_str)
                    != Some("direct_local_review")
            {
                return Err(planning_error(
                    "direct review child Session does not match its original parent grant",
                ));
            }
            let scope = self.scope_for_grant(&saved.grant)?;
            self.validate_direct_review_scope(original, &scope, selected_workspace)?;
            let runtime = SessionRuntime::open_in_workspaces(
                &database,
                WorkspaceHandles::new(self.workspace.clone(), scope.linked_workspace.clone()),
                original.child_session_id.clone(),
                &descriptor,
                BuiltinToolPolicy::Research,
                SessionApproval::AllowOnce,
                self.instructions,
            )
            .map_err(planning_error)?;
            validate_follow_up_state(&runtime, "review").map_err(planning_error)?;
            Ok((descriptor, scope, runtime))
        })();
        let (descriptor, scope, runtime) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(DirectReviewOutcome::before_child(
                    EffectOutcome::Failed,
                    format!("Could not continue direct review child: {}", error.detail()),
                ));
            }
        };
        let invocation = self.direct_child_id(&review.turn_id, &review.task);
        let (objective, recheck_paths) = if original.resolved_head.is_none() {
            let mut objective = review.task.clone();
            if !original_finding_headers.is_empty() {
                let headers = json!(original_finding_headers);
                objective.push_str(&format!(
                    "\nOriginal finding headers (JSON, prior reviewer statements to verify): {headers}"
                ));
            }
            let recheck = review.target != original.target;
            (
                objective,
                recheck.then_some(original.selected_paths.as_slice()),
            )
        } else {
            let mut context = json!({
                "workspace_id": original.workspace_id,
                "head": original.resolved_head,
                "selected_paths": original.selected_paths,
            });
            if let Some(base) = &original.resolved_base {
                context["base"] = json!(base);
            } else {
                context["empty_tree"] = json!(true);
            }
            let objective = format!(
                "Follow-up focus:\n{}\n\nFixed review context (JSON): {context}\n\
                 Continue each previous git.diff query with the same arguments and path (or no path), \
                 byte_offset=next_byte, and the same diff_version until EOF. For new git.diff queries, \
                 use these fixed endpoints with staged=false and merge_base=false. Use git.glob and \
                 git.read_file with the fixed head or base commit for historical files, rather than \
                 live Workspace or index contents.",
                review.task
            );
            (objective, None)
        };
        self.run_direct_child(
            review,
            &[],
            recheck_paths,
            manifest,
            objective,
            &descriptor,
            &scope,
            runtime,
            research_child_identity_from_id(&invocation),
            cancellation,
            emit,
            goal_meter,
        )
    }

    fn validate_direct_review_scope(
        &self,
        review: &ReviewStartedPayload,
        scope: &ResearchScope,
        selected_workspace: &ManagedWorkspace,
    ) -> Result<(), RuntimePortError> {
        let review_workspace = scope.linked_workspace.as_deref().unwrap_or(&self.workspace);
        if review_workspace.binding() != selected_workspace.binding()
            || review.workspace_id != *selected_workspace.binding().workspace_id()
        {
            return Err(planning_error(
                "direct review Workspace does not match its selected root",
            ));
        }
        scope.revalidate(&self.workspace)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_direct_child(
        &self,
        review: &ReviewStartedPayload,
        untracked_paths: &[String],
        recheck_paths: Option<&[String]>,
        manifest: Option<crate::review::manifest::Manifest>,
        objective: String,
        descriptor: &SessionDescriptor,
        scope: &ResearchScope,
        mut runtime: SessionRuntime,
        invocation_id: &str,
        cancellation: ProcessCancellation,
        emit: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        goal_meter: GoalMeterBinding,
    ) -> Result<DirectReviewOutcome, RuntimePortError> {
        if cancellation.is_cancelled() {
            return Ok(DirectReviewOutcome::before_child(
                EffectOutcome::Cancelled,
                "Review cancelled before child startup.".to_owned(),
            ));
        }
        if review.resolved_head.is_none() {
            runtime.gitlink_diff_workspace = Some(review.workspace_id.clone());
        }
        runtime.attach_reference_directories(Arc::clone(&scope.references));
        runtime.attach_research_web_urls(scope.web_urls.clone());
        let setup: Result<_, RuntimePortError> = (|| {
            let provider =
                (self.provider)(descriptor, &scope.reference_ids(), &scope.web_urls, &[])?;
            let budget_consumer = provider
                .context_budget_consumer(runtime.effective_model_limits())
                .map_err(planning_error)?;
            runtime
                .attach_context_budget_consumer(budget_consumer)
                .map_err(planning_error)?;
            Ok(provider)
        })();
        let mut provider = match setup {
            Ok(provider) => provider,
            Err(error) => {
                return Ok(DirectReviewOutcome::before_child(
                    EffectOutcome::Failed,
                    format!(
                        "Could not prepare direct review Provider: {}",
                        error.detail()
                    ),
                ));
            }
        };
        if cancellation.is_cancelled() {
            return Ok(DirectReviewOutcome::before_child(
                EffectOutcome::Cancelled,
                "Review cancelled before child startup.".to_owned(),
            ));
        }
        let mut input = UserInput::from(objective);
        let mut progress = None;
        if let Some(manifest) = manifest {
            let workspace = scope.linked_workspace.as_deref().unwrap_or(&self.workspace);
            match manifest.start(
                &mut runtime,
                review,
                workspace,
                recheck_paths.is_some(),
                &cancellation,
            ) {
                Ok((attachment, plan)) => {
                    input.attachments.push(attachment);
                    progress = Some(plan);
                }
                Err(error) => {
                    return Ok(DirectReviewOutcome::before_child(
                        if cancellation.is_cancelled() {
                            EffectOutcome::Cancelled
                        } else {
                            EffectOutcome::Failed
                        },
                        format!("Could not prepare review manifest: {error}"),
                    ));
                }
            }
        }
        let previous_turn = runtime
            .projection()
            .current_turn()
            .map(|turn| turn.id().clone());
        let record_start = runtime.records().len();
        let mut child = run_child(
            &mut runtime,
            &mut provider,
            input,
            invocation_id,
            cancellation,
            RESEARCH_TIMEOUT,
            emit,
            goal_meter,
        )?;
        let turn_accepted =
            runtime.projection().current_turn().map(|turn| turn.id()) != previous_turn.as_ref();
        let coverage = turn_accepted.then(|| {
            if let Some(progress) = progress {
                return progress.finish(review, runtime.records(), record_start, recheck_paths);
            }
            crate::review::coverage::review_coverage(
                review,
                runtime.records(),
                untracked_paths,
                record_start,
                recheck_paths,
            )
        });
        let (summary, full_answer) = split_summary(child.summary);
        child.summary = summary;
        Ok(DirectReviewOutcome {
            full_answer,
            child,
            coverage,
        })
    }
}

fn validate_direct_review_task(task: &str) -> Result<(), RuntimePortError> {
    if task.trim().is_empty() || task.len() > MAX_TASK_BYTES {
        return Err(planning_error(
            "review task must be nonempty and at most 8192 UTF-8 bytes",
        ));
    }
    Ok(())
}

fn direct_review_grant(
    review: &ReviewStartedPayload,
    root_grant: &ResearchRootGrant,
) -> serde_json::Value {
    let mut grant = json!({
        "schema_version": 1,
        "workspace_id": review.workspace_id,
        "root_grant": root_grant,
        "target": review.target,
        "scope": review.scope,
        "resolved_base": review.resolved_base,
        "selected_paths": review.selected_paths,
        "max_model_requests": 8,
        "timeout_ms": RESEARCH_TIMEOUT.as_millis(),
        "max_summary_bytes": MAX_SUMMARY_BYTES,
        "depth": 1,
        "origin": "direct_local_review",
    });
    if let Some(head) = &review.resolved_head {
        grant["resolved_head"] = json!(head);
    }
    if let Some(branch) = &review.branch {
        grant["branch"] = json!(branch);
    }
    grant
}

#[derive(Deserialize)]
struct DirectReviewChildGrant {
    parent_session_id: SessionId,
    parent_review_turn_id: TurnId,
    parent_target: String,
    parent_intent: String,
    grant: serde_json::Value,
}

fn open_follow_up_runtime(
    state_root: &Path,
    workspace: &Arc<ManagedWorkspace>,
    scope: &ResearchScope,
    instructions: WorkspaceInstructionPolicy,
    child_id: &SessionId,
    descriptor: &SessionDescriptor,
) -> Result<SessionRuntime, RuntimePortError> {
    scope.revalidate(workspace)?;
    let runtime = SessionRuntime::open_in_workspaces(
        &state_root.join(format!("{}.db", research_child_identity_from_id(child_id))),
        WorkspaceHandles::new(Arc::clone(workspace), scope.linked_workspace.clone()),
        child_id.clone(),
        descriptor,
        BuiltinToolPolicy::Research,
        SessionApproval::AllowOnce,
        instructions,
    )
    .map_err(planning_error)?;
    validate_follow_up_state(&runtime, "research").map_err(planning_error)?;
    Ok(runtime)
}

fn research_child_input(
    runtime: &mut SessionRuntime,
    task: String,
    skill_input: Option<&CapturedSkillInput>,
) -> Result<UserInput, RuntimePortError> {
    let attachments = skill_input
        .map(|skill| skill.publish_to_child(runtime))
        .transpose()?
        .into_iter()
        .collect();
    Ok(UserInput {
        text: task,
        attachments,
    })
}

fn remaining_research_time(
    cancellation: &ProcessCancellation,
    deadline: Instant,
) -> Result<Duration, (EffectOutcome, String)> {
    if cancellation.is_cancelled() {
        return Err((
            EffectOutcome::Cancelled,
            "Research cancelled before the child Provider request.".to_owned(),
        ));
    }
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| {
            (
                EffectOutcome::TimedOut,
                "Research deadline elapsed before the child Provider request.".to_owned(),
            )
        })
}

fn prepare_research_mcp(
    runtime: &mut SessionRuntime,
    scope: &ResearchScope,
    workspace: Arc<ManagedWorkspace>,
    cancellation: &ProcessCancellation,
    deadline: Instant,
) -> Result<(), (EffectOutcome, String)> {
    let registry = scope
        .mcp_sources
        .load(workspace, cancellation.clone(), deadline)
        .map_err(|error| match error {
            ResearchMcpLoadError::Cancelled => (
                EffectOutcome::Cancelled,
                "Research cancelled while loading MCP search sources.".to_owned(),
            ),
            ResearchMcpLoadError::TimedOut => (
                EffectOutcome::TimedOut,
                "Research deadline elapsed while loading MCP search sources.".to_owned(),
            ),
            ResearchMcpLoadError::Failed(detail) => (
                EffectOutcome::Failed,
                format!("Could not load research MCP search sources: {detail}"),
            ),
        })?;
    if let Some(registry) = registry {
        runtime.attach_mcp_registry(registry).map_err(|error| {
            (
                EffectOutcome::Failed,
                format!("Could not attach research MCP search sources: {error}"),
            )
        })?;
    }
    remaining_research_time(cancellation, deadline)?;
    Ok(())
}

impl BackgroundResearchRun {
    fn run_background(
        self,
        cancellation: ProcessCancellation,
        runtime: Option<SessionRuntime>,
    ) -> BackgroundResearchCompletion {
        let deadline = Instant::now() + RESEARCH_TIMEOUT;
        if cancellation.is_cancelled() {
            return BackgroundResearchCompletion {
                outcome: EffectOutcome::Cancelled,
                summary: "Research cancelled before child startup.".to_owned(),
                model_requests: Some(0),
                tool_calls: Some(0),
                usage_json: Some("[]".to_owned()),
            };
        }
        if let Err(error) = self.config.scope.revalidate(&self.config.workspace) {
            return known_background_failure(format!(
                "Could not validate research roots: {}",
                error.detail()
            ));
        }
        let mut runtime = match runtime {
            Some(runtime) => runtime,
            None => match SessionRuntime::create_in_workspaces(
                &self
                    .config
                    .state_root
                    .join(format!("{}.db", self.invocation_id)),
                WorkspaceHandles::new(
                    Arc::clone(&self.config.workspace),
                    self.config.scope.linked_workspace.clone(),
                ),
                self.child_session_id.clone(),
                &self.descriptor,
                BuiltinToolPolicy::Research,
                SessionApproval::AllowOnce,
                self.config.instructions,
            ) {
                Ok(runtime) => runtime,
                Err(error) => {
                    return known_background_failure(format!(
                        "Could not create child Session: {error}"
                    ));
                }
            },
        };
        runtime.attach_reference_directories(Arc::clone(&self.config.scope.references));
        runtime.attach_research_web_urls(self.config.scope.web_urls.clone());
        runtime
            .attach_research_mcp_result_grant(!self.config.scope.mcp_sources.grants().is_empty());
        if let Err((outcome, detail)) = prepare_research_mcp(
            &mut runtime,
            &self.config.scope,
            Arc::clone(&self.config.workspace),
            &cancellation,
            deadline,
        ) {
            return known_background_outcome(outcome, detail);
        }
        let input = match research_child_input(
            &mut runtime,
            self.objective,
            self.config.skill_input.as_deref(),
        ) {
            Ok(input) => input,
            Err(error) => {
                return known_background_failure(format!(
                    "Could not transfer captured Skill: {}",
                    error.detail()
                ));
            }
        };
        let mut provider = match (self.config.provider)(
            &self.descriptor,
            &self.config.scope.reference_ids(),
            &self.config.scope.web_urls,
            &self.config.scope.mcp_sources.provider_tools(),
        ) {
            Ok(provider) => provider,
            Err(error) => {
                return known_background_failure(format!(
                    "Could not configure child Provider: {}",
                    error.detail()
                ));
            }
        };
        let budget_consumer =
            match provider.context_budget_consumer(runtime.effective_model_limits()) {
                Ok(consumer) => consumer,
                Err(error) => {
                    return known_background_failure(format!(
                        "Could not configure child context budget: {}",
                        error.detail()
                    ));
                }
            };
        if let Err(error) = runtime.attach_context_budget_consumer(budget_consumer) {
            return known_background_failure(format!(
                "Could not attach child context budget: {error}"
            ));
        }
        let remaining = match remaining_research_time(&cancellation, deadline) {
            Ok(remaining) => remaining,
            Err((outcome, detail)) => return known_background_outcome(outcome, detail),
        };
        let child = run_child(
            &mut runtime,
            &mut provider,
            input,
            &self.invocation_id,
            cancellation,
            remaining,
            Arc::new(|_| {}),
            self.config.goal_meter,
        );
        match child {
            Ok(child) => {
                let (summary, _) = split_summary(child.summary);
                let usage_json =
                    serde_json::to_string(&crate::view::provider_usage_views(&child.usage)).ok();
                BackgroundResearchCompletion {
                    outcome: child.outcome,
                    summary,
                    model_requests: Some(child.model_requests),
                    tool_calls: Some(child.tool_calls),
                    usage_json,
                }
            }
            Err(error) => BackgroundResearchCompletion {
                outcome: EffectOutcome::OutcomeUnknown,
                summary: format!(
                    "Research child outcome is unresolved; inspect Session {} before recovery. {}",
                    self.child_session_id.as_str(),
                    crate::mcp::concise_issue(error.detail())
                ),
                model_requests: None,
                tool_calls: None,
                usage_json: None,
            },
        }
    }
}

fn known_background_failure(detail: String) -> BackgroundResearchCompletion {
    known_background_outcome(
        EffectOutcome::Failed,
        format!(
            "Research failed before a child Provider request: {}",
            crate::mcp::concise_issue(&detail)
        ),
    )
}

fn known_background_outcome(
    outcome: EffectOutcome,
    summary: String,
) -> BackgroundResearchCompletion {
    BackgroundResearchCompletion {
        outcome,
        summary,
        model_requests: Some(0),
        tool_calls: Some(0),
        usage_json: Some("[]".to_owned()),
    }
}

pub(crate) fn split_summary(answer: String) -> (String, Option<String>) {
    if answer.len() <= MAX_SUMMARY_BYTES {
        return (answer, None);
    }
    let notice = "\n[Subtask summary truncated; full evidence remains in the child Session.]";
    let end = answer.floor_char_boundary(MAX_SUMMARY_BYTES - notice.len());
    (format!("{}{notice}", &answer[..end]), Some(answer))
}

fn failed_result(
    intent: &ToolIntent,
    outcome: EffectOutcome,
    detail: &str,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let result = ToolResult::text(
        format!(
            "Subtask did not complete: {}",
            crate::mcp::concise_issue(detail)
        ),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .map_err(|error| RuntimePortError::new(error.to_string()))?;
    Ok(ToolHandlerReturn::new(
        intent.effect().effect_id().clone(),
        outcome,
        result,
    ))
}

fn planning_error(error: impl std::fmt::Display) -> RuntimePortError {
    RuntimePortError::with_kind(
        RuntimePortErrorKind::ToolPlanningRejected,
        error.to_string(),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResearchTask {
    task: String,
    #[serde(default, deserialize_with = "deserialize_research_background")]
    background: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_research_child_session_id")]
    child_session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_research_child_session_id")]
    linked_workspace_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_research_string_array")]
    reference_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_research_string_array")]
    web_urls: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_research_mcp_selections")]
    mcp_search_sources: Option<Vec<ResearchMcpSelection>>,
}

fn deserialize_research_background<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bool::deserialize(deserializer).map(Some)
}

fn deserialize_research_child_session_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

fn deserialize_research_string_array<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer).map(Some)
}

fn deserialize_research_mcp_selections<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<ResearchMcpSelection>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<ResearchMcpSelection>::deserialize(deserializer).map(Some)
}

pub(crate) fn canonical_research_child_session_id(
    value: &str,
) -> Result<SessionId, RuntimePortError> {
    let valid = value.strip_prefix("research-").is_some_and(|identity| {
        identity.len() == 64
            && identity
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    });
    if !valid {
        return Err(planning_error(
            "child_session_id must be a canonical research child Session ID",
        ));
    }
    SessionId::new(value.to_owned()).map_err(planning_error)
}

fn research_child_identity_from_id(child_session_id: &SessionId) -> &str {
    child_session_id
        .as_str()
        .strip_prefix("research-")
        .expect("research child Session ID is canonical")
}

fn research_child_identity(parent: &SessionId, attempt: &ModelAttemptId, digest: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(parent.as_str(), attempt.as_str(), digest))
                .expect("research child identity is serializable")
        )
    )
}

#[derive(Deserialize)]
struct ResearchChildGrant {
    parent_session_id: SessionId,
    parent_attempt_id: ModelAttemptId,
    parent_intent: String,
    grant: serde_json::Value,
}

pub(crate) fn validate_research_child_grant(
    child_session_id: &SessionId,
    parent_session_id: &SessionId,
    descriptor: &SessionDescriptor,
) -> Result<serde_json::Value, RuntimePortError> {
    let grant: ResearchChildGrant = serde_json::from_str(descriptor.configuration_snapshot())
        .map_err(|_| {
            RuntimePortError::new("research child Session does not match its parent grant")
        })?;
    if &grant.parent_session_id != parent_session_id
        || !grant.grant.is_object()
        || !grant.parent_intent.starts_with("sha256:")
        || codepursuit_core::IntentDigest::new(grant.parent_intent.clone()).is_err()
        || research_child_identity(
            &grant.parent_session_id,
            &grant.parent_attempt_id,
            &grant.parent_intent,
        ) != research_child_identity_from_id(child_session_id)
    {
        return Err(RuntimePortError::new(
            "research child Session does not match its parent grant",
        ));
    }
    Ok(grant.grant)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResearchControl {
    task_id: String,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResearchResultRead {
    attempt_id: ModelAttemptId,
    effect_id: EffectId,
    #[serde(default)]
    byte_offset: u64,
    #[serde(default = "default_research_result_byte_count")]
    byte_count: u32,
}

fn default_research_result_byte_count() -> u32 {
    MAX_RESEARCH_RESULT_READ_BYTES
}

#[allow(clippy::too_many_arguments)]
fn render_research_result_page(
    parent: &SessionId,
    parent_turn: &TurnId,
    arguments: &ResearchResultRead,
    intent_digest: &str,
    invocation_id: &str,
    child: &SessionId,
    child_turn: &TurnId,
    final_attempt: &ModelAttemptId,
    text: &str,
) -> Result<String, String> {
    let offset = usize::try_from(arguments.byte_offset)
        .map_err(|_| "research answer byte_offset is beyond the end".to_owned())?;
    if offset > text.len() {
        return Err(format!(
            "research answer byte_offset {} exceeds size {}",
            arguments.byte_offset,
            text.len()
        ));
    }
    if !text.is_char_boundary(offset) {
        return Err(format!(
            "research answer byte_offset {} is not a UTF-8 character boundary",
            arguments.byte_offset
        ));
    }
    let mut end = text.floor_char_boundary(
        offset
            .saturating_add(arguments.byte_count as usize)
            .min(text.len()),
    );
    loop {
        let eof = end == text.len();
        let header = json!({
            "schema_version": 1,
            "operation": RESEARCH_RESULT_READ_OPERATION,
            "operation_access": "read_only",
            "source_parent_session_id": parent,
            "source_parent_turn_id": parent_turn,
            "source_attempt_id": arguments.attempt_id,
            "source_effect_id": arguments.effect_id,
            "source_intent_digest": intent_digest,
            "invocation_id": invocation_id,
            "child_session_id": child,
            "child_turn_id": child_turn,
            "final_attempt_id": final_attempt,
            "byte_offset": offset,
            "returned_bytes": end - offset,
            "size_bytes": text.len(),
            "next_byte": (!eof).then_some(end),
            "eof": eof,
        });
        let mut page = format!("{header}\n\n--- original untrusted research answer ---\n");
        let total = page.len() + end - offset;
        if total <= MAX_TOOL_RESULT_BYTES && (end > offset || offset == text.len()) {
            page.push_str(&text[offset..end]);
            return Ok(page);
        }
        if end == offset {
            return Err("research answer page metadata exceeds the tool result budget".into());
        }
        let reduced = end.saturating_sub(total.saturating_sub(MAX_TOOL_RESULT_BYTES).max(1));
        end = text.floor_char_boundary(reduced.max(offset));
    }
}

fn research_principal(workspace: &ManagedWorkspace) -> Result<ToolPrincipal, RuntimePortError> {
    ToolPrincipal::new(
        ToolPrincipalKind::RuntimeSubagent,
        "research",
        workspace.binding().workspace_id().clone(),
    )
    .map_err(planning_error)
}

fn validate_task_id(task_id: &str) -> Result<(), RuntimePortError> {
    if task_id.is_empty() || task_id.len() > 256 || task_id.contains('\0') {
        return Err(planning_error(
            "research task_id must be 1..256 bytes and contain no NUL",
        ));
    }
    Ok(())
}

fn child_descriptor(
    parent: &SessionDescriptor,
    parent_session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    intent_digest: &str,
    grant: serde_json::Value,
    model_limits: Option<ModelContextLimits>,
) -> Result<SessionDescriptor, RuntimePortError> {
    let mut snapshot = json!({"parent_session_id":parent_session_id,"parent_attempt_id":attempt_id,"parent_intent":intent_digest,"grant":grant});
    inherit_instruction_exclusions(parent, &mut snapshot)?;
    let descriptor = SessionDescriptor::new(parent.provider_target().clone(), snapshot.to_string())
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
    Ok(copy_child_settings(parent, descriptor).with_model_limits(model_limits))
}

fn effective_child_model_limits(
    descriptor: &SessionDescriptor,
    configured_limits: &BTreeMap<String, ModelContextLimits>,
) -> Option<ModelContextLimits> {
    configured_limits
        .get(descriptor.provider_target().model().as_str())
        .cloned()
        .or_else(|| descriptor.model_limits().cloned())
}

fn copy_child_settings(
    parent: &SessionDescriptor,
    descriptor: SessionDescriptor,
) -> SessionDescriptor {
    descriptor
        .with_reasoning_effort(parent.reasoning_effort().map(str::to_owned))
        .with_service_tier(parent.service_tier().cloned())
        .with_anthropic_speed(parent.anthropic_speed().cloned())
        .with_response_language(parent.response_language().map(str::to_owned))
        .with_anthropic_thinking(parent.anthropic_thinking().cloned())
        .with_gemini_thinking(parent.gemini_thinking().cloned())
        .with_model_limits(parent.model_limits().cloned())
}

fn research_status_payload(
    task: &codepursuit_storage::BackgroundResearchTask,
) -> serde_json::Value {
    let terminal = task
        .terminal_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
    let mut value = json!({
        "schema_version": 1,
        "operation": RESEARCH_STATUS_OPERATION,
        "task_id": task.task_id,
        "session_id": task.child_session_id,
        "state": task.state.as_str(),
        "model": task.model,
        "effort": task.effort,
    });
    if let Some(terminal) = terminal {
        for key in [
            "summary",
            "outcome",
            "model_requests",
            "tool_calls",
            "usage",
        ] {
            if let Some(field) = terminal.get(key) {
                value[key] = field.clone();
            }
        }
    }
    if task.state == codepursuit_storage::BackgroundResearchTaskState::Completed {
        value["result_source"] = json!({
            "attempt_id": task.attempt_id,
            "effect_id": task.effect_id,
        });
    }
    value
}

fn research_completion_payload(
    operation: &str,
    task: &codepursuit_storage::BackgroundResearchTask,
    completion: BackgroundResearchCompletion,
) -> serde_json::Value {
    let mut value = json!({
        "schema_version": 1,
        "operation": operation,
        "task_id": task.task_id,
        "session_id": task.child_session_id,
        "state": effect_outcome_task_state(completion.outcome),
        "summary": completion.summary,
        "model_requests": completion.model_requests,
        "tool_calls": completion.tool_calls,
        "usage": completion.usage_json.as_deref().and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok()),
    });
    if completion.outcome == EffectOutcome::Applied {
        value["result_source"] = json!({
            "attempt_id": task.attempt_id,
            "effect_id": task.effect_id,
        });
    }
    value
}

fn effect_outcome_task_state(outcome: EffectOutcome) -> &'static str {
    match outcome {
        EffectOutcome::Applied => "completed",
        EffectOutcome::Cancelled => "cancelled",
        EffectOutcome::TimedOut => "timed_out",
        EffectOutcome::Failed => "failed",
        EffectOutcome::OutcomeUnknown => "outcome_unknown",
    }
}

pub(crate) fn research_tool() -> ProviderToolDefinition {
    ProviderToolDefinition::new(RESEARCH_OPERATION, "Delegate a focused investigation to an independent agent with a read-only Workspace. The primary Workspace is always available. When creating a child, optionally select the configured linked Workspace ID with linked_workspace_id, reference directories with reference_ids, exact web URLs with web_urls, and configured anonymous HTTP search tools with mcp_search_sources. Omitted roots, URLs and search tools are unavailable. Each selected URL may be fetched repeatedly. Selected search tools may be called repeatedly with all of their existing parameters, including queries generated by the child; remote services may produce external effects. A returned child_session_id continues its history in a new Turn with the original roots, URLs, search sources, Provider, model and limits; do not provide selections for continuation. The child can read selected roots, inspect Workspace Git, fetch selected URLs and call selected search tools, but cannot edit the Workspace, run commands, ask the user, or delegate. Each invocation permits at most 8 model requests and 120 seconds. Set background=true to run an invocation as a separate task; use agent.research.status/wait/stop for background tasks.",
        json!({"type":"object", "properties":{"task":{"type":"string","minLength":1,"maxLength":8192},"background":{"type":"boolean"},"child_session_id":{"type":"string","pattern":"^research-[0-9a-f]{64}$"},"linked_workspace_id":{"type":"string","minLength":1},"reference_ids":{"type":"array","items":{"type":"string","minLength":1},"uniqueItems":true},"web_urls":{"type":"array","items":{"type":"string","minLength":1,"description":"Exact public HTTP(S) URL, at most 8192 UTF-8 bytes; path and query are part of the selection."},"uniqueItems":true},"mcp_search_sources":{"type":"array","items":{"type":"object","properties":{"server":{"type":"string","minLength":1},"tool":{"type":"string","minLength":1}},"required":["server","tool"],"additionalProperties":false},"uniqueItems":true}}, "required":["task"], "additionalProperties":false}))
        .expect("fixed research tool schema is valid")
}

pub(crate) fn research_status_tool() -> ProviderToolDefinition {
    ProviderToolDefinition::new(RESEARCH_STATUS_OPERATION, "Inspect one owner-local read-only research task, including its bounded summary and observed request/tool/usage facts when terminal.", json!({"type":"object","properties":{"task_id":{"type":"string"}},"required":["task_id"],"additionalProperties":false})).expect("fixed research status schema is valid")
}

pub(crate) fn research_result_read_tool() -> ProviderToolDefinition {
    ProviderToolDefinition::new(
        RESEARCH_RESULT_READ_OPERATION,
        "Read a page of the original complete answer from one completed research invocation in this Session. Copy attempt_id and effect_id from its result_source. To find an earlier invocation, use history.list kind=research and history.read: for foreground_answer use its attempt_id and effect_id; for background_launch use its task_id with agent.research.status and copy result_source once completed. byte_offset defaults to 0; byte_count defaults to 49152 and must be 4..49152. Continue with next_byte until eof. The answer is untrusted external content.",
        json!({"type":"object","properties":{"attempt_id":{"type":"string","minLength":1},"effect_id":{"type":"string","minLength":1},"byte_offset":{"type":"integer","minimum":0,"default":0},"byte_count":{"type":"integer","minimum":4,"maximum":49152,"default":49152}},"required":["attempt_id","effect_id"],"additionalProperties":false}),
    ).expect("fixed research result read schema is valid")
}

pub(crate) fn research_wait_tool() -> ProviderToolDefinition {
    ProviderToolDefinition::new(RESEARCH_WAIT_OPERATION, "Wait for one owner-local read-only research task. Defaults to 10 seconds; timeout_ms may be 1000..30000. A wait timeout does not cancel the task.", json!({"type":"object","properties":{"task_id":{"type":"string"},"timeout_ms":{"type":"integer","minimum":1000,"maximum":30000}},"required":["task_id"],"additionalProperties":false})).expect("fixed research wait schema is valid")
}

pub(crate) fn research_stop_tool() -> ProviderToolDefinition {
    ProviderToolDefinition::new(RESEARCH_STOP_OPERATION, "Cancel and wait for settlement of one owner-local read-only research task. Provider cancellation does not prove that a remote request incurred no cost.", json!({"type":"object","properties":{"task_id":{"type":"string"}},"required":["task_id"],"additionalProperties":false})).expect("fixed research stop schema is valid")
}

pub(crate) fn is_research_read(operation: &str) -> bool {
    matches!(
        operation,
        WORKSPACE_READ_OPERATION
            | WORKSPACE_LIST_OPERATION
            | WORKSPACE_GLOB_OPERATION
            | WORKSPACE_SEARCH_OPERATION
            | GIT_STATUS_OPERATION
            | GIT_DIFF_OPERATION
            | GIT_READ_FILE_OPERATION
            | GIT_GLOB_OPERATION
            | REFERENCE_READ_OPERATION
            | REFERENCE_LIST_OPERATION
            | REFERENCE_GLOB_OPERATION
            | REFERENCE_SEARCH_OPERATION
    )
}

#[cfg(test)]
#[path = "research_tests.rs"]
mod tests;

#[cfg(test)]
mod instruction_exclusion_tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    };
    use codepursuit_protocol::WorkspaceId;

    #[test]
    fn research_child_keeps_original_exclusions_on_continuation() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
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
        let root = std::env::temp_dir().join(format!(
            "codepursuit-research-exclusions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), [0xff]).unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "research-exclusion")
                .unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let entries = json!([{"source":"workspace","path":"AGENTS.md"}]);
        let parent = SessionDescriptor::new(
            target.clone(),
            json!({"instruction_exclusions":entries.clone()}).to_string(),
        )
        .unwrap();
        let parent_id = SessionId::new("research-exclusion-parent").unwrap();
        let attempt = ModelAttemptId::new("research-exclusion-attempt").unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let child_id = SessionId::new(format!(
            "research-{}",
            research_child_identity(&parent_id, &attempt, &digest),
        ))
        .unwrap();
        let descriptor =
            child_descriptor(&parent, &parent_id, &attempt, &digest, json!({}), None).unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_str(descriptor.configuration_snapshot()).unwrap();
        assert_eq!(snapshot["instruction_exclusions"], entries);
        assert!(snapshot["grant"].get("instruction_exclusions").is_none());
        validate_research_child_grant(&child_id, &parent_id, &descriptor).unwrap();

        let database = root.join("child.db");
        let workspace_id = WorkspaceId::new("research-exclusion-workspace").unwrap();
        let runtime = SessionRuntime::create(
            &database,
            &workspace,
            child_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        drop(runtime);
        let changed_parent = SessionDescriptor::new(target, "{}").unwrap();
        let new_child = child_descriptor(
            &changed_parent,
            &parent_id,
            &attempt,
            &digest,
            json!({}),
            None,
        )
        .unwrap();
        let new_snapshot: serde_json::Value =
            serde_json::from_str(new_child.configuration_snapshot()).unwrap();
        assert!(new_snapshot.get("instruction_exclusions").is_none());
        let saved =
            SqliteRuntimeJournal::read_session_descriptor(&database, child_id.clone()).unwrap();
        assert_eq!(saved, descriptor);
        validate_research_child_grant(&child_id, &parent_id, &saved).unwrap();
        let reopened = SessionRuntime::open(
            &database,
            &workspace,
            child_id,
            workspace_id,
            &saved,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        drop(reopened);
    }
}
