use crate::WorkspaceTrust;
use codepursuit_core::{
    EffectRecovery, PlannedEffect, ToolHandlerReturn, ToolIntent, ToolPrincipal, ToolPrincipalKind,
    WorkspaceRelativePathV1,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessExecutionError, ProcessFilesystemScope,
    ProcessIntent, ProcessNetworkPolicy, ProcessOutput, ProcessOutputChunk, ProcessSandboxLevel,
    ProcessStdin, ProcessTermination,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, InvalidToolResult, ModelAttemptId, SessionId, ToolCallId, ToolResult,
    ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const HOOK_OPERATION: &str = "hook.after_edit.v1";
pub const HOOK_READ_RESOURCE: &str = "workspace:read-only";
pub const HOOK_INPUT_MAX_BYTES: usize = 64 * 1024;

// A process captures both stdout and stderr and then wraps them in one ToolResult. Keep the
// per-stream bound comfortably below the result bound even when JSON has to escape control
// bytes. The live callback still receives every byte; this is only the retained result bound.
pub const HOOK_OUTPUT_MAX_BYTES: usize = 4 * 1024;
const HOOK_WIRE_SCHEMA_VERSION: u16 = 1;
const HOOK_MAX_TIMEOUT_MILLISECONDS: u64 = 120_000;
const HOOK_ID_MAX_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfterEditHook {
    id: String,
    command: Vec<String>,
    cwd: Option<WorkspaceRelativePathV1>,
    timeout_ms: u64,
}

impl AfterEditHook {
    pub fn new(
        id: String,
        command: Vec<String>,
        cwd: Option<WorkspaceRelativePathV1>,
        timeout: Duration,
    ) -> Result<Self, HookError> {
        if id.trim().is_empty() {
            return Err(HookError::InvalidConfiguration("Hook ID must not be empty"));
        }
        if id.len() > HOOK_ID_MAX_BYTES {
            return Err(HookError::InvalidConfiguration(
                "Hook ID exceeds its byte bound",
            ));
        }
        if command.is_empty() {
            return Err(HookError::InvalidConfiguration(
                "Hook command must not be empty",
            ));
        }
        if command[0].is_empty() || command[0].trim().is_empty() {
            return Err(HookError::InvalidConfiguration(
                "Hook command executable must not be empty",
            ));
        }
        if command.iter().any(|argument| argument.contains('\0')) {
            return Err(HookError::InvalidConfiguration(
                "Hook command arguments must not contain NUL bytes",
            ));
        }

        let minimum_timeout = Duration::from_millis(1);
        let maximum_timeout = Duration::from_millis(HOOK_MAX_TIMEOUT_MILLISECONDS);
        if timeout < minimum_timeout || timeout > maximum_timeout {
            return Err(HookError::InvalidConfiguration(
                "Hook timeout must be between 1 and 120000 milliseconds",
            ));
        }
        let timeout_ms = timeout.as_millis() as u64;
        Ok(Self {
            id,
            command,
            cwd,
            timeout_ms,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn command(&self) -> &[String] {
        &self.command
    }

    /// The configured working directory, relative to the Workspace root.
    /// No directory means the command starts at the root.
    pub fn cwd(&self) -> Option<&WorkspaceRelativePathV1> {
        self.cwd.as_ref()
    }

    /// The time limit for one invocation.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &self,
        workspace: &ManagedWorkspace,
        trust: WorkspaceTrust,
        tool_call_id: ToolCallId,
        effect_id: EffectId,
        session_id: &SessionId,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        changed_paths: Option<Vec<WorkspaceRelativePathV1>>,
    ) -> Result<ToolIntent, HookError> {
        if trust == WorkspaceTrust::Untrusted {
            return Err(HookError::UntrustedWorkspace);
        }
        if changed_paths
            .as_ref()
            .is_some_and(|paths| paths.windows(2).any(|window| window[0] >= window[1]))
        {
            return Err(HookError::InvalidIntent(
                "changed paths must be sorted and unique".to_owned(),
            ));
        }
        self.build_intent(
            workspace,
            tool_call_id,
            effect_id,
            HookInvocationWire {
                schema_version: HOOK_WIRE_SCHEMA_VERSION,
                event: HookEventWire::AfterEdit,
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                changed_paths: changed_paths.map(|paths| {
                    paths
                        .into_iter()
                        .map(|path| path.as_str().to_owned())
                        .collect()
                }),
                command: self.command.clone(),
                cwd: self.cwd.as_ref().map(|path| path.as_str().to_owned()),
                timeout_ms: self.timeout_ms,
            },
        )
    }

    /// Returns whether an intent is exactly the configured Hook scope for this Workspace.
    ///
    /// The event IDs are dynamic and are therefore reconstructed from the canonical intent
    /// arguments. Configuration, principal, operation, resources, egress, effect recovery, and
    /// command execution parameters are all compared as part of the reconstructed intent.
    pub fn authorizes(&self, workspace: &ManagedWorkspace, intent: &ToolIntent) -> bool {
        let Ok(invocation) =
            serde_json::from_str::<HookInvocationWire>(intent.normalized_arguments())
        else {
            return false;
        };
        if invocation.schema_version != HOOK_WIRE_SCHEMA_VERSION
            || invocation.event != HookEventWire::AfterEdit
            || invocation.command != self.command
            || invocation.timeout_ms != self.timeout_ms
        {
            return false;
        }
        if invocation.changed_paths.as_ref().is_some_and(|paths| {
            let mut previous = None;
            for path in paths {
                let Ok(path) = WorkspaceRelativePathV1::new(path.clone()) else {
                    return true;
                };
                if previous.as_ref().is_some_and(|previous| previous >= &path) {
                    return true;
                }
                previous = Some(path);
            }
            false
        }) {
            return false;
        }
        if invocation.cwd.as_deref() != self.cwd.as_ref().map(|path| path.as_str()) {
            return false;
        }
        let Ok(expected) = self.build_intent(
            workspace,
            intent.tool_call_id().clone(),
            intent.effect().effect_id().clone(),
            invocation,
        ) else {
            return false;
        };
        expected == *intent
    }

    fn build_intent(
        &self,
        workspace: &ManagedWorkspace,
        tool_call_id: ToolCallId,
        effect_id: EffectId,
        invocation: HookInvocationWire,
    ) -> Result<ToolIntent, HookError> {
        let mut invocation = invocation;
        let mut arguments = serde_json::to_string(&invocation)
            .map_err(|error| HookError::InvalidIntent(error.to_string()))?;
        if arguments.len() > HOOK_INPUT_MAX_BYTES && invocation.changed_paths.is_some() {
            invocation.changed_paths = None;
            arguments = serde_json::to_string(&invocation)
                .map_err(|error| HookError::InvalidIntent(error.to_string()))?;
        }
        if arguments.len() > HOOK_INPUT_MAX_BYTES {
            return Err(HookError::InputTooLarge {
                observed: arguments.len(),
                maximum: HOOK_INPUT_MAX_BYTES,
            });
        }
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::Hook,
            self.id.clone(),
            workspace.binding().workspace_id().clone(),
        )
        .map_err(|error| HookError::InvalidIntent(error.to_string()))?;
        let mut resources = vec![HOOK_READ_RESOURCE.to_owned()];
        resources.extend(workspace.process_toolchain_resources(ProcessSandboxLevel::Strong));
        ToolIntent::new(
            tool_call_id,
            principal,
            HOOK_OPERATION,
            arguments,
            resources,
            Vec::new(),
            vec![PlannedEffect::new(
                effect_id,
                EffectRecovery::ManualRecovery,
            )],
        )
        .map_err(|error| HookError::InvalidIntent(error.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookInvocationWire {
    schema_version: u16,
    event: HookEventWire,
    session_id: SessionId,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    changed_paths: Option<Vec<String>>,
    command: Vec<String>,
    cwd: Option<String>,
    timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HookEventWire {
    AfterEdit,
}

#[derive(Debug, Serialize)]
struct HookProcessResult {
    schema_version: u16,
    operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sandbox: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filesystem: Option<&'static str>,
    termination: &'static str,
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout_capture_end: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_capture_end: Option<&'static str>,
    stdout: String,
    stdout_truncated: bool,
    stdout_omitted_bytes: u64,
    stderr: String,
    stderr_truncated: bool,
    stderr_omitted_bytes: u64,
}

pub struct HookEffectExecutor<'a> {
    workspace: &'a ManagedWorkspace,
    hook: &'a AfterEditHook,
    trust: WorkspaceTrust,
    cancellation: ProcessCancellation,
    output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
}

impl<'a> HookEffectExecutor<'a> {
    pub fn new(
        workspace: &'a ManagedWorkspace,
        hook: &'a AfterEditHook,
        trust: WorkspaceTrust,
        cancellation: ProcessCancellation,
        output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    ) -> Self {
        Self {
            workspace,
            hook,
            trust,
            cancellation,
            output,
        }
    }

    pub fn execute_intent(&self, intent: &ToolIntent) -> Result<ToolHandlerReturn, HookError> {
        self.validate_intent(intent)?;
        let effect_id = intent.effect().effect_id().clone();
        let callback = Arc::clone(&self.output);
        let output = match self.workspace.execute_process(
            &ProcessIntent {
                intent_digest: intent.digest().clone(),
                argv: self.hook.command.clone(),
                cwd: self.hook.cwd.clone(),
                environment: self.workspace.process_environment(),
                // The command is executed directly; its bounded stdin is the canonical event
                // metadata, never a provider request, transcript, or secret-bearing payload.
                stdin: ProcessStdin::Bytes(intent.normalized_arguments().as_bytes().to_vec()),
                capture_limit_bytes: HOOK_OUTPUT_MAX_BYTES,
                timeout: Duration::from_millis(self.hook.timeout_ms),
                requested_network: ProcessNetworkPolicy::Denied,
                requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
            },
            ProcessSandboxLevel::Strong,
            &self.cancellation,
            move |chunk| callback(chunk),
        ) {
            Ok(output) => output,
            Err(ProcessExecutionError::CancelledBeforeStart) => {
                let result = process_result_for_startup_failure(
                    "cancelled",
                    "process was cancelled before it started",
                )?;
                return Ok(ToolHandlerReturn::new(
                    effect_id,
                    EffectOutcome::Cancelled,
                    result,
                ));
            }
            Err(error) if is_known_startup_failure(&error) => {
                let result = process_result_for_startup_failure("error", &error.to_string())?;
                return Ok(ToolHandlerReturn::new(
                    effect_id,
                    EffectOutcome::Failed,
                    result,
                ));
            }
            Err(error) => return Err(HookError::Process(error)),
        };

        let (outcome, termination, exit_code) = process_termination(output.termination());
        let result = process_result(&output, termination, exit_code)?;
        Ok(ToolHandlerReturn::new(effect_id, outcome, result))
    }

    fn validate_intent(&self, intent: &ToolIntent) -> Result<(), HookError> {
        if self.trust == WorkspaceTrust::Untrusted {
            return Err(HookError::UntrustedWorkspace);
        }
        if !self.hook.authorizes(self.workspace, intent) {
            return Err(HookError::IntentMismatch);
        }
        Ok(())
    }
}

fn process_result(
    output: &ProcessOutput,
    termination: &'static str,
    exit_code: Option<i32>,
) -> Result<ToolResult, HookError> {
    let result = HookProcessResult {
        schema_version: HOOK_WIRE_SCHEMA_VERSION,
        operation: HOOK_OPERATION,
        sandbox: Some("strong"),
        filesystem: Some("workspace_read_only"),
        termination,
        exit_code,
        stdout_capture_end: Some(output.stdout_capture_end().as_str()),
        stderr_capture_end: Some(output.stderr_capture_end().as_str()),
        stdout: render_captured_stream(output.stdout()),
        stdout_truncated: output.stdout().was_truncated(),
        stdout_omitted_bytes: output.stdout().omitted_bytes() as u64,
        stderr: render_captured_stream(output.stderr()),
        stderr_truncated: output.stderr().was_truncated(),
        stderr_omitted_bytes: output.stderr().omitted_bytes() as u64,
    };
    ToolResult::json(
        serde_json::to_string(&result)
            .map_err(|error| HookError::InvalidOutput(error.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .map_err(HookError::Result)
}

fn process_result_for_startup_failure(
    termination: &'static str,
    error: &str,
) -> Result<ToolResult, HookError> {
    let result = HookProcessResult {
        schema_version: HOOK_WIRE_SCHEMA_VERSION,
        operation: HOOK_OPERATION,
        sandbox: None,
        filesystem: None,
        termination,
        exit_code: None,
        stdout_capture_end: None,
        stderr_capture_end: None,
        stdout: String::new(),
        stdout_truncated: false,
        stdout_omitted_bytes: 0,
        stderr: error.to_owned(),
        stderr_truncated: false,
        stderr_omitted_bytes: 0,
    };
    ToolResult::json(
        serde_json::to_string(&result)
            .map_err(|serialization| HookError::InvalidOutput(serialization.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .map_err(HookError::Result)
}

fn process_termination(
    termination: ProcessTermination,
) -> (EffectOutcome, &'static str, Option<i32>) {
    match termination {
        ProcessTermination::Exited { code: Some(0) } => (EffectOutcome::Applied, "exited", Some(0)),
        ProcessTermination::Exited { code } => (EffectOutcome::Failed, "exited", code),
        ProcessTermination::TimedOut => (EffectOutcome::TimedOut, "timed_out", None),
        ProcessTermination::Cancelled => (EffectOutcome::Cancelled, "cancelled", None),
    }
}

fn render_captured_stream(stream: &codepursuit_platform::CapturedProcessStream) -> String {
    if !stream.was_truncated() {
        return String::from_utf8_lossy(stream.bytes()).into_owned();
    }
    format!(
        "{}\n... {} bytes omitted ...\n{}",
        String::from_utf8_lossy(stream.head_bytes()),
        stream.omitted_bytes(),
        String::from_utf8_lossy(stream.tail_bytes()),
    )
}

fn is_known_startup_failure(error: &ProcessExecutionError) -> bool {
    match error {
        ProcessExecutionError::EmptyArgv
        | ProcessExecutionError::ToolchainPathNotAbsolute { .. }
        | ProcessExecutionError::ToolchainWorkspaceOverlap { .. }
        | ProcessExecutionError::InvalidWorkspaceSelection { .. }
        | ProcessExecutionError::ReferenceDirectoriesRequireStrong
        | ProcessExecutionError::ReferenceDirectory(_)
        | ProcessExecutionError::StrongSandboxUnavailable
        | ProcessExecutionError::StrongNetworkPolicyUnsupported
        | ProcessExecutionError::StrongWorkspaceRequiredForCwd
        | ProcessExecutionError::InvalidPreviewCapability
        | ProcessExecutionError::BackgroundRequiresStrong
        | ProcessExecutionError::BackgroundStartFailed { .. }
        | ProcessExecutionError::Workspace(_)
        | ProcessExecutionError::StdinTooLarge => true,
        // I/O worker and process-supervision errors can leave the process state uncertain. Let
        // the existing effect pipeline preserve that uncertainty instead of fabricating a
        // terminal Hook result.
        ProcessExecutionError::Io { .. }
        | ProcessExecutionError::IoWorkerPanicked
        | ProcessExecutionError::SessionRequiresNullStdin
        | ProcessExecutionError::SessionClosed
        | ProcessExecutionError::SessionTerminated(_)
        | ProcessExecutionError::SessionEof
        | ProcessExecutionError::SessionFrameTooLarge { .. }
        | ProcessExecutionError::BackgroundStartupFailed { .. }
        | ProcessExecutionError::BackgroundTerminalUnavailable
        | ProcessExecutionError::InvalidTerminalSize { .. }
        | ProcessExecutionError::TerminalResizeCancelled
        | ProcessExecutionError::TerminalWriteCancelled
        | ProcessExecutionError::TerminalWriteTimedOut
        | ProcessExecutionError::CancelledBeforeStart => false,
    }
}

#[derive(Debug)]
pub enum HookError {
    InvalidConfiguration(&'static str),
    UntrustedWorkspace,
    InputTooLarge { observed: usize, maximum: usize },
    InvalidIntent(String),
    IntentMismatch,
    Process(ProcessExecutionError),
    InvalidOutput(String),
    Result(InvalidToolResult),
}

impl fmt::Display for HookError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(message) => write!(formatter, "invalid Hook: {message}"),
            Self::UntrustedWorkspace => write!(formatter, "Hooks require a trusted Workspace"),
            Self::InputTooLarge { observed, maximum } => write!(
                formatter,
                "Hook input is {observed} bytes; maximum is {maximum}"
            ),
            Self::InvalidIntent(message) => write!(formatter, "invalid Hook intent: {message}"),
            Self::IntentMismatch => write!(formatter, "ToolIntent does not match this Hook"),
            Self::Process(error) => write!(formatter, "Hook process failed: {error}"),
            Self::InvalidOutput(message) => write!(formatter, "invalid Hook output: {message}"),
            Self::Result(error) => write!(formatter, "Hook result failed: {error}"),
        }
    }
}

impl Error for HookError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Process(error) => Some(error),
            Self::Result(error) => Some(error),
            _ => None,
        }
    }
}

impl From<InvalidToolResult> for HookError {
    fn from(error: InvalidToolResult) -> Self {
        Self::Result(error)
    }
}
