use crate::background::{BackgroundProcessRegistry, BoundBaselineFile, terminal_mode_from_json};
use crate::git_diff::{
    DiffCapture, DiffWindow, GitCommitQueryError, MAX_DIFF_PAGE_BYTES, full_oid,
    git_commit_query_result,
};
mod git_diff_snapshot;
mod git_glob;
mod git_read_file;
mod mcp_result;
pub(crate) mod output_text;
mod provider_output;
mod search_line;
mod web_source;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, CasSensitivity, EffectCancellationRequest, EffectDispatch,
    EffectExecutor, EffectRecovery, ExpectedWorkspaceBaseV1, FinalizedToolCall,
    GOAL_REPORT_OPERATION, IntentDigest, MANAGED_MUTATION_OPERATION_NAME_V1,
    ManagedMutationOperation, PlannedEffect, RuntimePortError, RuntimePortErrorKind, Sha256Digest,
    TASK_PLAN_OPERATION, ToolHandlerReturn, ToolIntent, ToolIntentBindingV1, ToolPlanner,
    ToolPrincipal, ToolPrincipalKind, ToolProposal, USER_ASK_OPERATION, WorkspaceRelativePathV1,
};
use codepursuit_extensions::valid_skill_name;
use codepursuit_platform::{
    CapturedProcessStream, HeadTailCapture, ManagedWorkspace, ProcessCancellation,
    ProcessCaptureEnd, ProcessExecutionError, ProcessFilesystemScope, ProcessIntent,
    ProcessNetworkPolicy, ProcessOutput, ProcessOutputChunk, ProcessSandboxLevel, ProcessStdin,
    ProcessTermination, ReferenceDirectory, WorkspaceEntryKind, WorkspaceFsError,
    WorkspaceLineWindow,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, InvalidToolResult, LocalShellScope, LocalShellStartedPayload,
    MAX_TOOL_RESULT_BYTES, ModelAttemptId, SessionId, ToolCallId, ToolOutputReference,
    ToolOutputStream, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
    WorkspaceId, WorkspaceMutationId,
};
use codepursuit_providers::ProviderToolDefinition;
use codepursuit_storage::{
    MutationBlobInput, PrepareMutationRequest, SqliteJournalError, ToolOutputPage, ToolOutputStore,
};
use globset::{GlobBuilder, GlobMatcher};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use regex::bytes::Regex;
use search_line::{DiscoveryLineStatus, LongMatch, SearchMatcher, read_discovery_line};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::io::{self, BufRead, BufReader};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(test)]
pub(crate) use web_source::finish_fetch;

#[derive(Default)]
pub(crate) struct GitReadCache {
    blobs: git_read_file::GitBlobCache,
    glob: git_glob::GitGlobCache,
    diff: git_diff_snapshot::GitDiffSnapshotCache,
}

pub const WORKSPACE_READ_OPERATION: &str = "workspace.read";
pub const WORKSPACE_LIST_OPERATION: &str = "workspace.list";
pub const WORKSPACE_GLOB_OPERATION: &str = "workspace.glob";
pub const WORKSPACE_WRITE_OPERATION: &str = "workspace.write";
pub const WORKSPACE_PATCH_OPERATION: &str = "workspace.patch";
pub const WORKSPACE_DELETE_OPERATION: &str = "workspace.delete";
pub const WORKSPACE_MOVE_OPERATION: &str = "workspace.move";
pub const WORKSPACE_SEARCH_OPERATION: &str = "workspace.search";
pub const REFERENCE_READ_OPERATION: &str = "reference.read";
pub const REFERENCE_LIST_OPERATION: &str = "reference.list";
pub const REFERENCE_GLOB_OPERATION: &str = "reference.glob";
pub const REFERENCE_SEARCH_OPERATION: &str = "reference.search";
pub const SKILL_READ_OPERATION: &str = "skill.read";
pub const GIT_STATUS_OPERATION: &str = "git.status";
pub const GIT_DIFF_OPERATION: &str = "git.diff";
pub const GIT_GLOB_OPERATION: &str = "git.glob";
pub const GIT_READ_FILE_OPERATION: &str = "git.read_file";
pub const PROCESS_RUN_OPERATION: &str = "process.run";
pub const VERIFICATION_RUN_OPERATION: &str = "verification.run";
pub const PROCESS_OUTPUT_READ_OPERATION: &str = "process.output.read";
pub const PROCESS_TASK_STATUS_OPERATION: &str = "process.task.status";
pub const PROCESS_TASK_OUTPUT_OPERATION: &str = "process.task.output";
pub const PROCESS_TASK_STOP_OPERATION: &str = "process.task.stop";
pub const PROCESS_TASK_WRITE_OPERATION: &str = "process.task.write";
pub const PROCESS_TASK_RESIZE_OPERATION: &str = "process.task.resize";
pub(crate) const WEB_FETCH_OPERATION: &str = "web.fetch";
pub(crate) const WEB_READ_OPERATION: &str = "web.read";
pub(crate) const MCP_RESULT_READ_OPERATION: &str = "mcp_result.read";
pub(crate) const PROVIDER_OUTPUT_READ_OPERATION: &str = "provider.output.read";
pub(crate) const MIN_PROVIDER_OUTPUT_READ_BYTES: u32 =
    codepursuit_storage::MIN_PROVIDER_OUTPUT_READ_BYTES;
pub(crate) const DEFAULT_PROVIDER_OUTPUT_READ_BYTES: u32 = 4096;
pub(crate) const MAX_PROVIDER_OUTPUT_READ_BYTES: u32 =
    codepursuit_storage::MAX_PROVIDER_OUTPUT_READ_BYTES;
pub const BUILTIN_TOOL_SCHEMA_VERSION: u16 = 1;
pub const MAX_WORKSPACE_READ_BYTES: usize = 59 * 1024;
pub(crate) const MAX_WORKSPACE_BYTE_READ_BYTES: usize = 48 * 1024;
pub const DEFAULT_WORKSPACE_READ_LINES: usize = 200;
pub const MAX_WORKSPACE_READ_LINES: usize = 2_000;
const WORKSPACE_READ_LINE_PREFIX_BYTES: usize = 24;
pub const MAX_WORKSPACE_LIST_ENTRIES: usize = 128;
// The 4096-byte Workspace-relative path limit plus the cursor header fits after base64url encoding.
pub(crate) const MAX_LIST_CURSOR_BYTES: usize = 8192;
pub const MAX_PROCESS_CAPTURE_BYTES: usize = codepursuit_storage::MAX_TOOL_OUTPUT_ARTIFACT_BYTES;
pub const MAX_PROCESS_INLINE_BYTES: usize = 4 * 1024;
pub(crate) const MAX_VERIFICATION_BASELINE_FILES: usize = 8;
pub(crate) const MAX_VERIFICATION_BASELINE_SELECTION_BYTES: usize = 8 * 1024;
pub const DEFAULT_PROCESS_OUTPUT_READ_BYTES: u32 =
    codepursuit_storage::DEFAULT_TOOL_OUTPUT_PAGE_BYTES;
pub const MAX_PROCESS_OUTPUT_READ_BYTES: u32 = codepursuit_storage::MAX_TOOL_OUTPUT_PAGE_BYTES;
pub const MAX_PROCESS_TASK_WRITE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS: u64 = 30_000;
pub const MAX_PROCESS_TIMEOUT_MILLISECONDS: u64 = 600_000;
pub const MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS: u64 =
    codepursuit_storage::MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS;
const DEFAULT_PROCESS_TIMEOUT_MILLISECONDS: u64 = 120_000;
const MAX_READ_ONLY_COMMAND_CAPTURE_BYTES: usize = 10 * 1024;
const MAX_BACKGROUND_COMMAND_BYTES: usize = 4 * 1024;
const MAX_DISCOVERY_LINE_BYTES: usize = 64 * 1024;
const MAX_DISCOVERY_OMITTED_LINES: usize = 8;
const WORKSPACE_ID_PERCENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');
const MAX_DISCOVERY_OMITTED_LINE_BYTES: usize = 2 * 1024;
pub const UNMANAGED_PROCESS_MUTATION_COVERAGE: &str =
    "Workspace writes by this process are outside managed-mutation rollback and recovery coverage.";

pub(crate) fn reference_tool_definitions(ids: &[String]) -> Vec<ProviderToolDefinition> {
    if ids.is_empty() {
        return Vec::new();
    }
    let reference = serde_json::json!({
        "type": "string",
        "enum": ids,
        "description": "The short ID of an available read-only reference directory."
    });
    vec![
        ProviderToolDefinition::new(
            REFERENCE_READ_OPERATION,
            "Read UTF-8 lines, a byte window, or metadata from a read-only reference directory. Use next_line with content_version for line pages; if final_line_truncated is true, continue with byte_offset=next_byte and content_version, then use each byte page's next_byte until eof. Byte pages preserve original newlines and end at UTF-8 boundaries. Use byte_offset=0 to start a byte read; byte_count defaults to 48 KiB and ranges from 4 bytes to 48 KiB. Byte arguments cannot be combined with line arguments or metadata_only; nonzero byte_offset requires content_version. If version_changed, restart from the beginning. The reference path stays confined; returned content is ordinary tool output and does not load Skills or agent instructions. In Strong process.run/verification.run and Workspace-scoped local shell, this root is mounted read-only at /references/<reference>; host paths are not exposed.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "reference": reference.clone(),
                    "path": { "type": "string", "minLength": 1 },
                    "line_start": { "type": "integer", "minimum": 1 },
                    "line_count": { "type": "integer", "minimum": 1, "maximum": MAX_WORKSPACE_READ_LINES },
                    "byte_offset": { "type": "integer", "minimum": 0 },
                    "byte_count": { "type": "integer", "minimum": 4, "maximum": MAX_WORKSPACE_BYTE_READ_BYTES, "default": MAX_WORKSPACE_BYTE_READ_BYTES },
                    "content_version": { "type": "string", "pattern": "^reference-sha256:[0-9a-f]{64}$" },
                    "metadata_only": { "type": "boolean" }
                },
                "required": ["reference", "path"],
                "additionalProperties": false
            }),
        )
        .expect("fixed reference.read schema is valid"),
        ProviderToolDefinition::new(
            REFERENCE_LIST_OPERATION,
            "List bounded immediate entries under a read-only reference directory. When truncated is true, pass next_cursor as cursor with the same reference and path to continue; if version_changed, restart without a cursor. Paths are confined to the selected reference root. In Strong process.run/verification.run and Workspace-scoped local shell, this root is mounted read-only at /references/<reference>; host paths are not exposed.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "reference": reference.clone(),
                    "path": { "type": "string", "minLength": 1 },
                    "cursor": { "type": "string", "minLength": 1, "maxLength": MAX_LIST_CURSOR_BYTES, "description": "Pass next_cursor from the previous page with the same reference and path." }
                },
                "required": ["reference"],
                "additionalProperties": false
            }),
        )
        .expect("fixed reference.list schema is valid"),
        ProviderToolDefinition::new(
            REFERENCE_GLOB_OPERATION,
            "Find bounded paths by a reference-root-relative glob in a read-only reference directory. In Strong process.run/verification.run and Workspace-scoped local shell, this root is mounted read-only at /references/<reference>; host paths are not exposed.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "reference": reference.clone(),
                    "pattern": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "minLength": 1 }
                },
                "required": ["reference", "pattern"],
                "additionalProperties": false
            }),
        )
        .expect("fixed reference.glob schema is valid"),
        ProviderToolDefinition::new(
            REFERENCE_SEARCH_OPERATION,
            "Search files line by line with a Rust bytes regular expression, including non-UTF-8 bytes. Set locations_only=true for path:line records. Start at byte_offset=0 to page through every matching record or location; continue with next_byte and the same search_version until eof. On version_changed, restart from zero. A page can split a record. Directory discovery includes hidden files and applies .gitignore rules within the reference root; an explicitly named file bypasses ignores, with include matched relative to its containing directory. A NUL byte stops scanning that file. Literal patterns also match lines over 65536 bytes excluding LF. Long matches show a short excerpt unless locations_only=true. For UTF-8 context call reference.read with the same reference and the path, byte_offset and content_version from first_long_match when present. Narrow path for another file. Other regexes skip oversized lines. scan_complete=false indicates skipped lines or cancellation. Up to 8 omitted_line locations fit within 2 KiB. Set omissions_only=true and byte_offset=0 to page through every skipped path:line separately. To inspect a skipped line, first call reference.read with metadata_only=true, then pass content_version, line_start and line_count=1. Continue a truncated line with byte_offset=next_byte and the same version. output_truncated reports result clipping separately. Paths are confined to the reference root. In Strong process.run/verification.run and Workspace-scoped local shell, this root is mounted read-only at /references/<reference>; host paths are not exposed.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "reference": reference,
                    "pattern": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "minLength": 1 },
                    "include": { "type": "string", "minLength": 1 },
                    "locations_only": {"type": "boolean", "default": false, "description": "Emit each matching line as an escaped reference-relative path and one-based line number."},
                    "omissions_only": {"type": "boolean", "default": false, "description": "List skipped path:line locations instead of matches. Start this list with byte_offset=0 and use its own search_version."},
                    "byte_offset": {"type": "integer", "minimum": 0, "description": "UTF-8 byte offset in the displayed results. Omit for the bounded summary."},
                    "byte_count": {"type": "integer", "minimum": 4, "maximum": MAX_DIFF_PAGE_BYTES, "default": MAX_DIFF_PAGE_BYTES},
                    "search_version": {"type": "string", "pattern": "^sha256:[0-9a-f]{64}$", "description": "Pass the version from the first page with every nonzero byte_offset."}
                },
                "required": ["reference", "pattern"],
                "additionalProperties": false
            }),
        )
        .expect("fixed reference.search schema is valid"),
    ]
}

/// Execute one user-submitted shell command with its already selected process
/// boundary. The digest binds ProcessIntent to the local Turn and exact command;
/// it does not create a model Tool identity or permission grant.
pub(crate) fn execute_local_shell_process(
    workspace: &ManagedWorkspace,
    shell: &LocalShellStartedPayload,
    references: &[ReferenceDirectory],
    cancellation: &ProcessCancellation,
    process_environment: BTreeMap<String, String>,
    host_process_environment: BTreeMap<String, String>,
    output_callback: impl Fn(ProcessOutputChunk) + Send + Sync + 'static,
) -> Result<(EffectOutcome, ToolResult), BuiltinToolError> {
    let scope = shell.scope;
    let (sandbox, filesystem, network, environment) = match scope {
        LocalShellScope::Workspace => (
            ProcessSandboxLevel::Strong,
            ProcessFilesystemScope::WorkspaceReadWrite,
            ProcessNetworkPolicy::Denied,
            process_environment,
        ),
        LocalShellScope::Host => (
            ProcessSandboxLevel::Guarded,
            ProcessFilesystemScope::None,
            ProcessNetworkPolicy::Host,
            host_process_environment,
        ),
    };
    let mut hasher = Sha256::new();
    hasher.update(b"skein-local-shell-process-v1");
    hasher.update((shell.turn_id.as_str().len() as u64).to_be_bytes());
    hasher.update(shell.turn_id.as_str().as_bytes());
    hasher.update((shell.command.len() as u64).to_be_bytes());
    hasher.update(shell.command.as_bytes());
    hasher.update(match scope {
        LocalShellScope::Workspace => b"workspace".as_slice(),
        LocalShellScope::Host => b"host".as_slice(),
    });
    let granted_references = if scope == LocalShellScope::Workspace {
        references
    } else {
        &[]
    };
    if !granted_references.is_empty() {
        hasher.update(b"references-v1\0");
        hasher.update((granted_references.len() as u64).to_be_bytes());
        for reference in granted_references {
            hash_reference_directory_scope(&mut hasher, reference);
        }
    }
    let intent_digest =
        codepursuit_core::IntentDigest::new(format!("sha256:{:x}", hasher.finalize()))
            .expect("the SHA-256 shell digest is a valid intent digest");
    let intent = ProcessIntent {
        intent_digest,
        argv: vec!["/bin/sh".to_owned(), "-c".to_owned(), shell.command.clone()],
        cwd: None,
        environment,
        stdin: ProcessStdin::Null,
        capture_limit_bytes: MAX_PROCESS_CAPTURE_BYTES,
        timeout: Duration::from_millis(DEFAULT_PROCESS_TIMEOUT_MILLISECONDS),
        requested_network: network,
        requested_filesystem: filesystem,
    };
    let roots = [workspace];
    let sources = codepursuit_platform::ProcessExecutionSources::new(
        &roots,
        granted_references,
        workspace.binding().workspace_id(),
    );
    let execution = match scope {
        LocalShellScope::Workspace => workspace.execute_process_with_sources(
            &intent,
            sandbox,
            cancellation,
            &sources,
            output_callback,
        ),
        LocalShellScope::Host => workspace.execute_process_with_sources(
            &intent,
            sandbox,
            cancellation,
            &sources,
            output_callback,
        ),
    };
    let output = match execution {
        Ok(output) => output,
        Err(error) => {
            let workspace_ids = [workspace.binding().workspace_id().clone()];
            let failure = pre_execution_process_failure(
                error.into(),
                sandbox,
                &workspace_ids,
                workspace.binding().workspace_id(),
                None,
            )?;
            return Ok((failure.outcome, failure.result));
        }
    };
    let (outcome, termination, exit_code) = process_termination(output.termination());
    let stdout = output.stdout().preview(MAX_PROCESS_INLINE_BYTES);
    let stderr = output.stderr().preview(MAX_PROCESS_INLINE_BYTES);
    let result = ToolResult::json(
        serde_json::to_string(&ProcessResult {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            workspace_ids: Some(vec![workspace.binding().workspace_id().as_str().to_owned()]),
            cwd_workspace_id: Some(workspace.binding().workspace_id().as_str().to_owned()),
            cwd: Some(".".to_owned()),
            sandbox: sandbox_label(sandbox),
            filesystem: if scope == LocalShellScope::Host {
                "host"
            } else {
                "workspace_read_write"
            },
            network: if scope == LocalShellScope::Host {
                "host"
            } else {
                "denied"
            },
            mutation_coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE,
            termination,
            exit_code,
            capture_ends: ProcessCaptureEnds::from_output(&output),
            stdout: render_captured_stream(&stdout),
            stdout_truncated: stdout.was_truncated(),
            stdout_omitted_bytes: stdout.omitted_bytes(),
            stderr: render_captured_stream(&stderr),
            stderr_truncated: stderr.was_truncated(),
            stderr_omitted_bytes: stderr.omitted_bytes(),
            stdout_read: None,
            stderr_read: None,
            stdout_artifact_unavailable: stdout.was_truncated(),
            stderr_artifact_unavailable: stderr.was_truncated(),
        })
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok((outcome, result))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackgroundProcessMetadata {
    pub(crate) program: String,
    pub(crate) cwd: Option<String>,
    pub(crate) timeout_ms: u64,
    pub(crate) filesystem_scope: String,
    pub(crate) network_scope: String,
}

pub(crate) fn background_process_metadata(
    intent: &ToolIntent,
) -> Result<Option<BackgroundProcessMetadata>, BuiltinToolError> {
    if !matches!(
        intent.normalized_operation(),
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
    ) {
        return Ok(None);
    }
    let wire: ProcessArgumentsWire = parse_arguments(intent.normalized_arguments())?;
    if !wire.background {
        return Ok(None);
    }
    Ok(Some(BackgroundProcessMetadata {
        program: display_background_command(&wire.argv),
        cwd: wire.cwd,
        timeout_ms: wire.timeout_ms,
        filesystem_scope: wire
            .filesystem_scope
            .unwrap_or_else(|| "workspace".to_owned()),
        network_scope: wire.network_scope.unwrap_or_else(|| "denied".to_owned()),
    }))
}

fn display_background_command(argv: &[String]) -> String {
    let command = argv
        .iter()
        .map(|argument| {
            shlex::try_quote(argument)
                .map(|quoted| quoted.into_owned())
                .unwrap_or_else(|_| format!("{argument:?}"))
        })
        .collect::<Vec<_>>()
        .join(" ");
    if command.len() <= MAX_BACKGROUND_COMMAND_BYTES {
        return command;
    }
    let mut end = MAX_BACKGROUND_COMMAND_BYTES - '…'.len_utf8();
    while !command.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &command[..end])
}

pub(crate) fn background_process_stop_task_id(intent: &ToolIntent) -> Option<String> {
    (intent.normalized_operation() == PROCESS_TASK_STOP_OPERATION)
        .then(|| serde_json::from_str::<TaskStopArgumentsWire>(intent.normalized_arguments()).ok())
        .flatten()
        .map(|arguments| arguments.task_id)
}

pub(crate) fn default_host_process_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
        ("HOME".to_owned(), "/tmp/codepursuit-home".to_owned()),
    ])
}

#[derive(Debug, Clone, Copy)]
pub struct BuiltinToolPlanner<'a> {
    workspace: &'a ManagedWorkspace,
    linked_workspace: Option<&'a ManagedWorkspace>,
    full_access: bool,
    isolated_coding_child: bool,
    references: &'a [ReferenceDirectory],
}

impl<'a> BuiltinToolPlanner<'a> {
    pub fn new(workspace: &'a ManagedWorkspace) -> Self {
        Self {
            workspace,
            linked_workspace: None,
            full_access: false,
            isolated_coding_child: false,
            references: &[],
        }
    }

    pub(crate) fn with_linked_workspace(mut self, workspace: Option<&'a ManagedWorkspace>) -> Self {
        self.linked_workspace = workspace;
        self
    }

    pub(crate) fn with_references(mut self, references: &'a [ReferenceDirectory]) -> Self {
        self.references = references;
        self
    }

    pub(crate) fn with_full_access(mut self, full_access: bool) -> Self {
        self.full_access = full_access;
        self
    }

    pub(crate) fn with_isolated_coding_child(mut self, isolated: bool) -> Self {
        self.isolated_coding_child = isolated;
        self
    }

    pub fn plan_intent(
        &self,
        attempt_id: &ModelAttemptId,
        tool_call_id: ToolCallId,
        operation: &str,
        arguments: &str,
    ) -> Result<ToolIntent, BuiltinToolError> {
        if self.isolated_coding_child {
            return build_isolated_coding_intent(
                self.workspace,
                Some(attempt_id),
                tool_call_id,
                operation,
                arguments,
                self.references,
            )
            .map(|(intent, _)| intent);
        }
        build_intent_with_linked_workspace(
            (self.workspace, self.linked_workspace),
            Some(attempt_id),
            tool_call_id,
            operation,
            arguments,
            self.full_access,
            self.references,
        )
        .map(|(intent, _)| intent)
    }
}

impl ToolPlanner for BuiltinToolPlanner<'_> {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        self.plan_intent(
            call.attempt_id(),
            call.tool_call_id().clone(),
            call.name(),
            call.arguments(),
        )
        .map_err(runtime_planning_error)
    }
}

pub struct BuiltinToolExecutor<'a> {
    workspace: &'a ManagedWorkspace,
    linked_workspace: Option<&'a ManagedWorkspace>,
    isolated_coding_child: bool,
    git_read_cache: Arc<GitReadCache>,
    gitlink_diff_workspace: Option<&'a WorkspaceId>,
    cancellation: ProcessCancellation,
    process_output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    process_environment: BTreeMap<String, String>,
    host_process_environment: BTreeMap<String, String>,
    tool_output_store: Option<ToolOutputStore>,
    workspace_images: WorkspaceImages,
    background_registry: Option<Arc<BackgroundProcessRegistry>>,
    background_task_id: Option<String>,
    references: &'a [ReferenceDirectory],
}

impl<'a> BuiltinToolExecutor<'a> {
    pub fn new(workspace: &'a ManagedWorkspace) -> Self {
        Self {
            workspace,
            linked_workspace: None,
            isolated_coding_child: false,
            git_read_cache: Arc::new(GitReadCache::default()),
            gitlink_diff_workspace: None,
            cancellation: ProcessCancellation::default(),
            process_output: Arc::new(|_| {}),
            process_environment: workspace.process_environment(),
            host_process_environment: default_host_process_environment(),
            tool_output_store: None,
            workspace_images: WorkspaceImages::Disabled,
            background_registry: None,
            background_task_id: None,
            references: &[],
        }
    }

    pub(crate) fn with_cancellation(
        workspace: &'a ManagedWorkspace,
        cancellation: ProcessCancellation,
        process_output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        process_environment: BTreeMap<String, String>,
        host_process_environment: BTreeMap<String, String>,
        tool_output_store: Option<ToolOutputStore>,
        git_read_cache: Arc<GitReadCache>,
    ) -> Self {
        Self {
            workspace,
            linked_workspace: None,
            isolated_coding_child: false,
            git_read_cache,
            gitlink_diff_workspace: None,
            cancellation,
            process_output,
            process_environment,
            host_process_environment,
            tool_output_store,
            workspace_images: WorkspaceImages::Disabled,
            background_registry: None,
            background_task_id: None,
            references: &[],
        }
    }

    pub(crate) fn with_workspace_images(mut self, mode: WorkspaceImages) -> Self {
        self.workspace_images = mode;
        self
    }

    pub(crate) fn with_linked_workspace(mut self, workspace: Option<&'a ManagedWorkspace>) -> Self {
        self.linked_workspace = workspace;
        self
    }

    pub(crate) fn with_isolated_coding_child(mut self, isolated: bool) -> Self {
        self.isolated_coding_child = isolated;
        self
    }

    pub(crate) fn with_gitlink_diff_workspace(
        mut self,
        workspace: Option<&'a WorkspaceId>,
    ) -> Self {
        self.gitlink_diff_workspace = workspace;
        self
    }

    pub(crate) fn with_references(mut self, references: &'a [ReferenceDirectory]) -> Self {
        self.references = references;
        self
    }

    pub(crate) fn with_background_registry(
        mut self,
        registry: Arc<BackgroundProcessRegistry>,
        task_id: Option<String>,
    ) -> Self {
        self.background_registry = Some(registry);
        self.background_task_id = task_id;
        self
    }

    pub fn cancellation(&self) -> ProcessCancellation {
        self.cancellation.clone()
    }

    pub fn execute_intent(
        &self,
        intent: &ToolIntent,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        self.execute_intent_with_attempt(intent, None)
    }

    fn execute_intent_with_attempt(
        &self,
        intent: &ToolIntent,
        attempt_id: Option<&ModelAttemptId>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        if intent.normalized_operation() == MANAGED_MUTATION_OPERATION_NAME_V1 {
            return Err(BuiltinToolError::ManagedEffectRequiresRuntime);
        }
        let (rebuilt, operation) = if self.isolated_coding_child {
            if !isolated_coding_process_scope_is_valid(
                intent,
                self.workspace.binding().workspace_id(),
            ) {
                return Err(BuiltinToolError::IntentMismatch);
            }
            build_isolated_coding_intent(
                self.workspace,
                None,
                intent.tool_call_id().clone(),
                intent.normalized_operation(),
                intent.normalized_arguments(),
                self.references,
            )?
        } else {
            build_intent_with_linked_workspace(
                (self.workspace, self.linked_workspace),
                None,
                intent.tool_call_id().clone(),
                intent.normalized_operation(),
                intent.normalized_arguments(),
                false,
                self.references,
            )?
        };
        if &rebuilt != intent {
            return Err(BuiltinToolError::IntentMismatch);
        }
        match operation {
            BuiltinOperation::Read(arguments) => self.execute_read(arguments),
            BuiltinOperation::List(arguments) => self.execute_list(arguments),
            BuiltinOperation::Glob(arguments) => self.execute_glob(intent, arguments),
            BuiltinOperation::Search(arguments) => self.execute_search(intent, arguments),
            BuiltinOperation::ReferenceRead(reference, arguments) => {
                self.execute_reference_read(reference, arguments)
            }
            BuiltinOperation::ReferenceList(reference, arguments) => {
                self.execute_reference_list(reference, arguments)
            }
            BuiltinOperation::ReferenceGlob(reference, arguments) => {
                self.execute_reference_glob(intent, reference, arguments)
            }
            BuiltinOperation::ReferenceSearch(reference, arguments) => {
                self.execute_reference_search(intent, reference, arguments)
            }
            BuiltinOperation::WebFetch(arguments) => {
                self.execute_web_fetch(intent, arguments, attempt_id)
            }
            BuiltinOperation::WebRead(arguments) => {
                web_source::execute_read(self.tool_output_store.as_ref(), &arguments)
            }
            BuiltinOperation::McpResultRead(arguments) => {
                mcp_result::execute_read(self.tool_output_store.as_ref(), &arguments)
            }
            BuiltinOperation::ProviderOutputRead(arguments) => {
                provider_output::execute_read(self.tool_output_store.as_ref(), &arguments)
            }
            BuiltinOperation::GitStatus(workspace_id) => {
                self.execute_git_status(intent, &workspace_id)
            }
            BuiltinOperation::GitDiff(arguments) => {
                self.execute_git_diff(intent, arguments, attempt_id)
            }
            BuiltinOperation::GitGlob(arguments) => self.execute_git_glob(intent, arguments),
            BuiltinOperation::GitReadFile(arguments) => {
                self.execute_git_read_file(intent, arguments)
            }
            BuiltinOperation::Process(arguments) => {
                self.execute_process(intent, arguments, attempt_id)
            }
            BuiltinOperation::Verification(arguments) => {
                self.execute_verification(intent, arguments, attempt_id, |file| {
                    self.observe_verification_file(file)
                })
            }
            BuiltinOperation::OutputRead(arguments) => self.execute_output_read(arguments),
            BuiltinOperation::TaskStatus(arguments) => self.execute_task_status(arguments),
            BuiltinOperation::TaskOutput(arguments) => self.execute_task_output(arguments),
            BuiltinOperation::TaskStop(arguments) => self.execute_task_stop(arguments),
            BuiltinOperation::TaskWrite(arguments) => self.execute_task_write(arguments),
            BuiltinOperation::TaskResize(arguments) => self.execute_task_resize(arguments),
            BuiltinOperation::TaskPlan => self.execute_task_plan(intent),
            BuiltinOperation::GoalReport => Err(BuiltinToolError::GoalReportRequiresRuntime),
            BuiltinOperation::UserAsk => Err(BuiltinToolError::UserInteractionRequiresRuntime),
            BuiltinOperation::SkillRead => Err(BuiltinToolError::SkillReadRequiresRuntime),
            BuiltinOperation::Managed => Err(BuiltinToolError::ManagedEffectRequiresRuntime),
        }
    }

    fn execute_task_plan(
        &self,
        intent: &ToolIntent,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let result = ToolResult::json(
            intent.normalized_arguments(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_web_fetch(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedWebFetchArguments,
        attempt_id: Option<&ModelAttemptId>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let fetched = crate::web_fetch::fetch(&arguments.url, &self.cancellation);
        web_source::finish_fetch(
            fetched,
            self.tool_output_store.as_ref(),
            attempt_id,
            intent.effect().effect_id(),
            arguments.select.as_deref(),
        )
    }

    fn execute_read(
        &self,
        arguments: NormalizedReadArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let reader = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "workspace.read selected an unbound Workspace".to_owned(),
            )
        })?;
        self.execute_read_from(reader, arguments, None)
    }

    fn execute_reference_read(
        &self,
        reference: ReferenceDirectory,
        arguments: NormalizedReadArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        self.execute_read_from(reference.reader(), arguments, Some(&reference))
    }

    fn execute_read_from(
        &self,
        reader: &ManagedWorkspace,
        arguments: NormalizedReadArguments,
        reference: Option<&ReferenceDirectory>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        if matches!(arguments.range, ReadRange::Metadata) {
            let metadata = match reader.read_file_metadata(&arguments.path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    return match workspace_failure_kind(&error) {
                        Some(kind) => scoped_read_failure(
                            reader.binding().workspace_id(),
                            reference,
                            &arguments.path,
                            kind,
                        ),
                        None => Err(error.into()),
                    };
                }
            };
            let version = reference.map_or_else(
                || metadata.read_version().to_owned(),
                |reference| {
                    reference_content_version(reference, &arguments.path, metadata.read_version())
                },
            );
            if arguments
                .read_version
                .as_deref()
                .is_some_and(|expected| expected != version.as_str())
            {
                return scoped_read_failure(
                    reader.binding().workspace_id(),
                    reference,
                    &arguments.path,
                    "version_changed",
                );
            }
            let details = reference.map_or_else(
                || {
                    format!(
                        "workspace_id: {}\npath: {}\nmetadata_only: true\nread_version: {version}",
                        reader.binding().workspace_id().as_str(),
                        arguments.path.as_str()
                    )
                },
                |reference| {
                    format!(
                        "reference: {}\npath: {}\nmetadata_only: true\ncontent_version: {version}",
                        reference.id(),
                        arguments.path.as_str()
                    )
                },
            );
            let content_version_label = if reference.is_some() {
                "content_version"
            } else {
                "read_version"
            };
            let result = ToolResult::text(
                format!(
                    "{details}\nsize_bytes: {}\npermissions: 0{:03o}\ncontent: not returned or UTF-8 decoded; complete bytes hashed for {content_version_label}",
                    metadata.size_bytes(),
                    metadata.permissions(),
                ),
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )?;
            return Ok(BuiltinToolExecution {
                outcome: EffectOutcome::Applied,
                result,
            });
        }
        let ReadRange::Lines { start, count } = arguments.range else {
            return self.execute_byte_read_from(reader, &arguments, reference);
        };
        let content_budget =
            MAX_WORKSPACE_READ_BYTES.saturating_sub(count * WORKSPACE_READ_LINE_PREFIX_BYTES);
        let loaded = match reader.read_line_window(
            &arguments.path,
            NonZeroUsize::new(start).expect("normalized line_start is non-zero"),
            NonZeroUsize::new(count).expect("normalized line_count is non-zero"),
            content_budget,
        ) {
            Ok(loaded) => loaded,
            Err(error) => {
                return match workspace_failure_kind(&error) {
                    Some(kind) => scoped_read_failure(
                        reader.binding().workspace_id(),
                        reference,
                        &arguments.path,
                        kind,
                    ),
                    None => Err(error.into()),
                };
            }
        };
        let version = scoped_read_version(reference, &arguments.path, loaded.read_version());
        if arguments
            .read_version
            .as_deref()
            .is_some_and(|expected| expected != version.as_str())
        {
            return scoped_read_failure(
                reader.binding().workspace_id(),
                reference,
                &arguments.path,
                "version_changed",
            );
        }
        let mut numbered = String::new();
        let mut incomplete_tail_bytes = 0;
        for (offset, bytes) in loaded.lines().iter().enumerate() {
            let truncated = loaded.final_line_was_truncated() && offset + 1 == loaded.lines().len();
            let text = match std::str::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) if truncated && error.error_len().is_none() => {
                    incomplete_tail_bytes = bytes.len() - error.valid_up_to();
                    std::str::from_utf8(&bytes[..error.valid_up_to()])
                        .expect("valid_up_to identifies a valid UTF-8 prefix")
                }
                Err(_) => {
                    return match reference {
                        Some(reference) => {
                            reference_failure(reference, Some(&arguments.path), "non_utf8")
                        }
                        None => workspace_failure(
                            Some(reader.binding().workspace_id()),
                            Some(&arguments.path),
                            "non_utf8",
                        ),
                    };
                }
            };
            writeln!(numbered, "{}: {text}", loaded.first_line() + offset,)
                .expect("writing to a String cannot fail");
        }
        let continuation = if let Some(raw_offset) = loaded.truncated_at_byte() {
            format!("next_byte: {}", raw_offset - incomplete_tail_bytes as u64)
        } else {
            loaded.next_line().map_or_else(
                || "eof: true".to_owned(),
                |line| format!("next_line: {line}"),
            )
        };
        let details = scoped_read_details(reader, reference, &arguments.path, &version);
        let source_range = if reference.is_none() {
            format!(
                "\nbyte_offset: {}\nreturned_bytes: {}\nsize_bytes: {}",
                loaded.byte_offset(),
                loaded.returned_bytes() - incomplete_tail_bytes as u64,
                loaded.size_bytes(),
            )
        } else {
            String::new()
        };
        let result = ToolResult::text(
            format!(
                "{details}\nline_start: {}\nreturned_lines: {}\nfinal_line_truncated: {}{source_range}\n{continuation}\n\n{numbered}",
                loaded.first_line(),
                loaded.lines().len(),
                loaded.final_line_was_truncated(),
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn workspace_image_result(
        &self,
        arguments: &NormalizedReadArguments,
        loaded: &codepursuit_platform::WorkspaceByteWindow,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        use codepursuit_protocol::ToolImageReference;

        let mut info = serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "workspace_id": arguments.workspace_id.as_str(),
            "path": arguments.path.as_str(),
            "size_bytes": loaded.size_bytes(),
            "read_version": loaded.read_version(),
        });
        fn failure(
            mut value: serde_json::Value,
            error: &str,
            detail: &str,
        ) -> Result<BuiltinToolExecution, BuiltinToolError> {
            value["error"] = error.into();
            value["detail"] = detail.into();
            Ok(BuiltinToolExecution {
                outcome: EffectOutcome::Failed,
                result: ToolResult::json(
                    value.to_string(),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )?,
            })
        }

        let bytes = loaded.bytes();
        if loaded.size_bytes() > bytes.len() as u64 {
            return failure(
                info,
                "image_too_large",
                "Image exceeds 4 MiB. Visual content is unverified. Read a smaller crop or use a local pixel comparison.",
            );
        }
        let Some((media, (width, height))) = crate::input::preview_image_media_type(bytes)
            .and_then(|media| {
                crate::input::encoded_image_size(media, bytes).map(|size| (media, size))
            })
        else {
            return failure(
                info,
                "unsupported_image",
                "No readable PNG, JPEG or WebP header. Visual content is unverified. Convert to PNG or extract the relevant document pages as text.",
            );
        };
        info["media_type"] = media.into();
        info["width"] = width.into();
        info["height"] = height.into();
        if matches!(self.workspace_images, WorkspaceImages::MetadataOnly) {
            info["digest_sha256"] = format!("{:x}", Sha256::digest(bytes)).into();
            return failure(
                info,
                "tool_images_unavailable",
                "The current API or model cannot receive tool images. Visual content is unverified. Use a local pixel comparison or check layout bounds and report what remains unchecked.",
            );
        }
        let Some(store) = &self.tool_output_store else {
            return failure(
                info,
                "image_store_unavailable",
                "The session image store is unavailable. No pixels were attached.",
            );
        };
        let sensitivity = ToolResultSensitivity::Workspace;
        let blob = match store.publish_image(bytes, media, sensitivity) {
            Ok(blob) => blob,
            Err(error) => {
                return failure(
                    info,
                    "image_store_failed",
                    &format!("Could not save the image snapshot. No pixels were attached. {error}"),
                );
            }
        };
        let image = ToolImageReference {
            digest: blob.digest().to_lower_hex(),
            size_bytes: blob.size_bytes(),
            media_type: media.to_owned(),
        };
        info["digest_sha256"] = image.digest.clone().into();
        let result = ToolResult::json(
            info.to_string(),
            sensitivity,
            ToolResultInjectionBoundary::UntrustedExternal,
        )?
        .with_image_references(vec![image])?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_byte_read_from(
        &self,
        reader: &ManagedWorkspace,
        arguments: &NormalizedReadArguments,
        reference: Option<&ReferenceDirectory>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let (offset, count) = match arguments.range {
            ReadRange::Image if matches!(self.workspace_images, WorkspaceImages::Disabled) => {
                return workspace_failure(
                    Some(&arguments.workspace_id),
                    Some(&arguments.path),
                    "image_read_unavailable",
                );
            }
            ReadRange::Image => (0, codepursuit_protocol::MAX_TOOL_IMAGE_BYTES),
            ReadRange::Bytes { offset, count } => (offset, count),
            _ => unreachable!("only byte and image requests use byte windows"),
        };
        let loaded = match reader.read_byte_window(
            &arguments.path,
            offset,
            NonZeroUsize::new(count).expect("normalized byte_count is non-zero"),
        ) {
            Ok(loaded) => loaded,
            Err(error) => {
                return match workspace_failure_kind(&error) {
                    Some(kind) => scoped_read_failure(
                        reader.binding().workspace_id(),
                        reference,
                        &arguments.path,
                        kind,
                    ),
                    None => Err(error.into()),
                };
            }
        };
        let version = scoped_read_version(reference, &arguments.path, loaded.read_version());
        if arguments
            .read_version
            .as_deref()
            .is_some_and(|expected| expected != version.as_str())
        {
            return scoped_read_failure(
                reader.binding().workspace_id(),
                reference,
                &arguments.path,
                "version_changed",
            );
        }
        if matches!(arguments.range, ReadRange::Image) {
            return self.workspace_image_result(arguments, &loaded);
        }
        if offset > loaded.size_bytes() {
            return scoped_read_failure(
                reader.binding().workspace_id(),
                reference,
                &arguments.path,
                "offset_out_of_bounds",
            );
        }
        let bytes = loaded.bytes();
        if offset > 0
            && bytes
                .first()
                .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
        {
            return scoped_read_failure(
                reader.binding().workspace_id(),
                reference,
                &arguments.path,
                "invalid_byte_offset",
            );
        }
        let more_bytes = offset + (bytes.len() as u64) < loaded.size_bytes();
        let content = match std::str::from_utf8(bytes) {
            Ok(content) => content,
            Err(error) if error.error_len().is_none() && more_bytes => {
                std::str::from_utf8(&bytes[..error.valid_up_to()])
                    .expect("valid_up_to identifies a valid UTF-8 prefix")
            }
            Err(_) => {
                return scoped_read_failure(
                    reader.binding().workspace_id(),
                    reference,
                    &arguments.path,
                    "non_utf8",
                );
            }
        };
        let next = offset + content.len() as u64;
        let continuation = if next == loaded.size_bytes() {
            "eof: true".to_owned()
        } else {
            format!("next_byte: {next}")
        };
        let details = scoped_read_details(reader, reference, &arguments.path, &version);
        let result = ToolResult::text(
            format!(
                "{details}\nbyte_offset: {offset}\nreturned_bytes: {}\nsize_bytes: {}\n{continuation}\n\n{content}",
                content.len(),
                loaded.size_bytes(),
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_list(
        &self,
        arguments: NormalizedListArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let reader = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "workspace.list selected an unbound Workspace".to_owned(),
            )
        })?;
        self.execute_list_from(reader, arguments, None)
    }

    fn execute_reference_list(
        &self,
        reference: ReferenceDirectory,
        arguments: NormalizedListArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        self.execute_list_from(reference.reader(), arguments, Some(&reference))
    }

    fn execute_list_from(
        &self,
        reader: &ManagedWorkspace,
        arguments: NormalizedListArguments,
        reference: Option<&ReferenceDirectory>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let failure = |kind: &'static str| match reference {
            Some(reference) => reference_failure(reference, arguments.path.as_ref(), kind),
            None => workspace_failure(
                Some(reader.binding().workspace_id()),
                arguments.path.as_ref(),
                kind,
            ),
        };
        let listing = match reader.list_page(
            arguments.path.as_ref(),
            MAX_WORKSPACE_LIST_ENTRIES,
            arguments
                .cursor
                .as_ref()
                .map(|cursor| OsStr::new(&cursor.after)),
        ) {
            Ok(listing) => listing,
            Err(error) => {
                return match workspace_failure_kind(&error) {
                    Some(kind) => failure(
                        if arguments.cursor.is_some()
                            && matches!(kind, "not_found" | "not_directory" | "changed_during_read")
                        {
                            "version_changed"
                        } else {
                            kind
                        },
                    ),
                    None => Err(error.into()),
                };
            }
        };
        let version = scoped_list_version(reference, listing.listing_version());
        if arguments
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.version != version)
        {
            return failure("version_changed");
        }
        let mut entries = Vec::with_capacity(listing.entries().len());
        for entry in listing.entries() {
            let Some(name) = entry.name().to_str() else {
                return failure("non_utf8_entry");
            };
            let kind = match entry.kind() {
                WorkspaceEntryKind::File => "file",
                WorkspaceEntryKind::Directory => "directory",
                WorkspaceEntryKind::Symlink => "symlink",
                WorkspaceEntryKind::Other => "other",
            };
            entries.push(ListEntryResult { name, kind });
        }
        let available_entries = entries.len();
        let json = loop {
            let truncated = listing.was_truncated() || entries.len() < available_entries;
            let next_cursor = if truncated {
                Some(encode_list_cursor(
                    &version,
                    entries
                        .last()
                        .expect("a truncated page retains an entry")
                        .name,
                )?)
            } else {
                None
            };
            let json = match reference {
                Some(reference) => serde_json::to_string(&ReferenceListResult {
                    schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                    reference: reference.id(),
                    path: arguments
                        .path
                        .as_ref()
                        .map_or(".", WorkspaceRelativePathV1::as_str),
                    entries: &entries,
                    truncated,
                    next_cursor: next_cursor.as_deref(),
                }),
                None => serde_json::to_string(&ListResult {
                    schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                    workspace_id: reader.binding().workspace_id().as_str(),
                    path: arguments.path.as_ref().map(WorkspaceRelativePathV1::as_str),
                    entries: &entries,
                    truncated,
                    next_cursor: next_cursor.as_deref(),
                }),
            }
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            if json.len() <= MAX_TOOL_RESULT_BYTES {
                break json;
            }
            if entries.len() <= 1 {
                return Err(InvalidToolResult::TooLarge {
                    observed: json.len(),
                    maximum: MAX_TOOL_RESULT_BYTES,
                }
                .into());
            }
            let _ = entries.pop();
        };
        let result = ToolResult::json(
            json,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_glob(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedGlobArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let reader = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "workspace.glob selected an unbound Workspace".to_owned(),
            )
        })?;
        let details = format!("workspace_id: {}\n", arguments.workspace_id.as_str());
        self.execute_glob_from(
            reader,
            intent,
            arguments,
            WORKSPACE_GLOB_OPERATION,
            &details,
            None,
        )
    }

    fn execute_reference_glob(
        &self,
        intent: &ToolIntent,
        reference: ReferenceDirectory,
        arguments: NormalizedGlobArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let details = format!(
            "reference: {}\npath: {}\n",
            reference.id(),
            arguments
                .path
                .as_ref()
                .map_or(".", WorkspaceRelativePathV1::as_str),
        );
        self.execute_glob_from(
            reference.reader(),
            intent,
            arguments,
            REFERENCE_GLOB_OPERATION,
            &details,
            Some(&reference),
        )
    }

    fn execute_glob_from(
        &self,
        reader: &ManagedWorkspace,
        _intent: &ToolIntent,
        arguments: NormalizedGlobArguments,
        operation: &'static str,
        details: &str,
        reference: Option<&ReferenceDirectory>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let matcher = compile_glob_matcher(&arguments.pattern)?;
        let base = arguments.path.as_ref().map(|path| Path::new(path.as_str()));
        let mut capture = HeadTailCapture::new(MAX_READ_ONLY_COMMAND_CAPTURE_BYTES);
        let cancellation = self.cancellation.clone();
        let process_output = Arc::clone(&self.process_output);
        let mut should_open = |_path: &Path| false;
        let complete = match reader.visit_discovery_directories(
            arguments.path.as_ref(),
            &mut should_open,
            &mut |path, _file| {
                if cancellation.is_cancelled() {
                    return Ok(false);
                }
                let candidate = discovery_candidate(path, base);
                if matcher.is_match(candidate) {
                    let mut record = discovery_path_text(path).into_owned().into_bytes();
                    record.push(b'\n');
                    capture.push(&record);
                    process_output(ProcessOutputChunk {
                        stream: codepursuit_platform::ProcessOutputStream::Stdout,
                        bytes: record,
                    });
                }
                Ok(true)
            },
        ) {
            Ok(complete) => complete,
            Err(error) => {
                return match workspace_failure_kind(&error) {
                    Some(kind) => match reference {
                        Some(reference) => {
                            reference_failure(reference, arguments.path.as_ref(), kind)
                        }
                        None => workspace_failure(
                            Some(reader.binding().workspace_id()),
                            arguments.path.as_ref(),
                            kind,
                        ),
                    },
                    None => Err(error.into()),
                };
            }
        };
        self.discovery_result(
            operation,
            details,
            capture,
            complete,
            0,
            None,
            "set path or use a narrower glob pattern",
        )
    }

    fn execute_search(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedSearchArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let reader = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "workspace.search selected an unbound Workspace".to_owned(),
            )
        })?;
        let details = format!("workspace_id: {}\n", arguments.workspace_id.as_str());
        self.execute_search_from(
            reader,
            intent,
            arguments,
            WORKSPACE_SEARCH_OPERATION,
            &details,
            None,
        )
    }

    fn execute_reference_search(
        &self,
        intent: &ToolIntent,
        reference: ReferenceDirectory,
        arguments: NormalizedSearchArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let details = format!(
            "reference: {}\npath: {}\n",
            reference.id(),
            arguments
                .path
                .as_ref()
                .map_or(".", WorkspaceRelativePathV1::as_str),
        );
        self.execute_search_from(
            reference.reader(),
            intent,
            arguments,
            REFERENCE_SEARCH_OPERATION,
            &details,
            Some(&reference),
        )
    }

    fn execute_search_from(
        &self,
        reader: &ManagedWorkspace,
        _intent: &ToolIntent,
        arguments: NormalizedSearchArguments,
        operation: &'static str,
        details: &str,
        reference: Option<&ReferenceDirectory>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let matcher = SearchMatcher::new(&arguments.pattern).map_err(|error| {
            BuiltinToolError::InvalidArguments(format!(
                "{operation} pattern is not a valid Rust regular expression: {error}"
            ))
        })?;
        let include = arguments
            .include
            .as_deref()
            .map(compile_glob_matcher)
            .transpose()?;
        let base = arguments.path.as_ref().map(|path| Path::new(path.as_str()));
        let mut capture = HeadTailCapture::new(MAX_READ_ONLY_COMMAND_CAPTURE_BYTES);
        let mut page_capture = arguments
            .page
            .as_ref()
            .map(|page| DiffCapture::new(page.byte_offset, page.byte_count));
        let cancellation = self.cancellation.clone();
        let process_output = Arc::clone(&self.process_output);
        let mut binary_files_skipped = 0usize;
        let mut omissions = SearchScan {
            omissions_only: arguments.omissions_only,
            ..SearchScan::new(page_capture.is_some())
        };
        let locations_only = arguments.locations_only || arguments.omissions_only;
        let mut should_open = |path: &Path| {
            if cancellation.is_cancelled() {
                return false;
            }
            let candidate = discovery_candidate(path, base);
            include
                .as_ref()
                .is_none_or(|matcher| matcher.is_match(candidate))
        };
        let complete = match reader.visit_discovery_files(
            arguments.path.as_ref(),
            &mut should_open,
            &mut |path, file| {
                if cancellation.is_cancelled() {
                    return Ok(false);
                }
                let Some(file) = file else {
                    return Ok(true);
                };
                let first_pending = omissions.long_matches == 0;
                let status = search_discovery_file(
                    path,
                    file,
                    &matcher,
                    &mut |line_number, line| {
                        if let Some(page_capture) = page_capture.as_mut() {
                            page_capture.push(&search_record(
                                path,
                                line_number,
                                line,
                                locations_only,
                            ));
                        } else {
                            emit_search_record(
                                path,
                                line_number,
                                line,
                                locations_only,
                                &mut capture,
                                &process_output,
                            );
                        }
                    },
                    &cancellation,
                    &mut omissions,
                )
                .map_err(search_read_error)?;
                if first_pending
                    && let Some(hit) = &mut omissions.first_long_match
                    && let Some(target) = path
                        .to_str()
                        .and_then(|p| WorkspaceRelativePathV1::new(p).ok())
                    && let Some(version) =
                        reader.discovery_read_version(&target, file, &cancellation)?
                {
                    let key = if reference.is_some() {
                        "content_version"
                    } else {
                        "read_version"
                    };
                    hit[key] = serde_json::Value::String(scoped_read_version(
                        reference, &target, &version,
                    ));
                }
                match status {
                    SearchFileStatus::Text => Ok(true),
                    SearchFileStatus::Binary => {
                        binary_files_skipped += 1;
                        omissions.record_binary(path);
                        Ok(true)
                    }
                    SearchFileStatus::Cancelled => Ok(false),
                }
            },
        ) {
            Ok(complete) => complete,
            Err(error) => {
                let continuing = arguments
                    .page
                    .as_ref()
                    .is_some_and(|page| page.search_version.is_some());
                let kind = search_failure_kind(&error, continuing);
                return match kind {
                    Some(kind) => match reference {
                        Some(reference) => {
                            reference_failure(reference, arguments.path.as_ref(), kind)
                        }
                        None => workspace_failure(
                            Some(reader.binding().workspace_id()),
                            arguments.path.as_ref(),
                            kind,
                        ),
                    },
                    None => Err(error.into()),
                };
            }
        };
        let narrowing_hint = if arguments.omissions_only {
            "use omissions_only=true with byte_offset=0 to page through every skipped line"
        } else if arguments.locations_only {
            "set path or use a narrower include glob or search pattern; use byte_offset=0 to page through all matched results"
        } else {
            "set path or use a narrower include glob or search pattern; use locations_only=true to return matches without line content; use byte_offset=0 to page through all matched results"
        };
        if let Some(page_capture) = page_capture {
            let page = arguments.page.as_ref().expect("page capture has arguments");
            let window = page_capture.finish();
            if !complete || cancellation.is_cancelled() {
                return cancelled_search_page(
                    details,
                    operation,
                    &window,
                    binary_files_skipped,
                    &omissions,
                );
            }
            let version = search_result_version(
                reader, reference, &arguments, operation, &omissions, &window,
            );
            let page_failure = |error| match reference {
                Some(reference) => reference_failure(reference, arguments.path.as_ref(), error),
                None => workspace_failure(
                    Some(reader.binding().workspace_id()),
                    arguments.path.as_ref(),
                    error,
                ),
            };
            if page
                .search_version
                .as_deref()
                .is_some_and(|expected| expected != version)
            {
                return page_failure("version_changed");
            }
            if page.byte_offset > window.size_bytes {
                return page_failure("offset_out_of_bounds");
            }
            if !window.valid_offset {
                return page_failure("invalid_byte_offset");
            }
            let Some(text) = render_search_page(
                details,
                operation,
                &version,
                page.byte_offset,
                &window,
                binary_files_skipped,
                &omissions,
            ) else {
                return page_failure("result_header_too_large");
            };
            let result = ToolResult::text(
                text,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )?;
            return Ok(BuiltinToolExecution {
                outcome: EffectOutcome::Applied,
                result,
            });
        }
        self.discovery_result(
            operation,
            details,
            capture,
            complete,
            binary_files_skipped,
            Some(&omissions),
            narrowing_hint,
        )
    }

    fn execute_git_status(
        &self,
        intent: &ToolIntent,
        workspace_id: &WorkspaceId,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let output = match self.execute_read_only_command(
            intent,
            vec![
                "/usr/bin/git".to_owned(),
                "--no-pager".to_owned(),
                "--no-optional-locks".to_owned(),
                "-c".to_owned(),
                "core.fsmonitor=false".to_owned(),
                "status".to_owned(),
                "--porcelain=v1".to_owned(),
                "--branch".to_owned(),
                "--no-ahead-behind".to_owned(),
                "--untracked-files=normal".to_owned(),
            ],
            None,
            workspace_id,
            None,
        ) {
            Ok(output) => output,
            Err(error) => {
                return self.read_only_execution_failure(Some(workspace_id), None, error);
            }
        };
        self.read_only_result_with_details(
            GIT_STATUS_OPERATION,
            output,
            &format!("workspace_id: {}\n", workspace_id.as_str()),
        )
    }

    fn git_diff_commit_query(
        &self,
        intent: &ToolIntent,
        workspace_id: &WorkspaceId,
        query: Vec<String>,
        resolution: &str,
        ignore_replace: bool,
    ) -> Result<Result<String, BuiltinToolExecution>, BuiltinToolError> {
        let mut argv = vec![
            "/usr/bin/git".to_owned(),
            "--no-pager".to_owned(),
            "--no-optional-locks".to_owned(),
            "--literal-pathspecs".to_owned(),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
        ];
        if ignore_replace {
            argv.push("--no-replace-objects".to_owned());
        }
        argv.extend(query);
        let output = match self.execute_read_only_command(intent, argv, None, workspace_id, None) {
            Ok(output) => output,
            Err(error) => {
                return self
                    .read_only_execution_failure(Some(workspace_id), None, error)
                    .map(Err);
            }
        };
        let (status, count) = match git_commit_query_result(&output, resolution == "merge_base") {
            Ok(commit) => return Ok(Ok(commit.to_owned())),
            Err(GitCommitQueryError::GitFailed) => ("failed", String::new()),
            Err(GitCommitQueryError::IncompleteOutput) => ("incomplete_output", String::new()),
            Err(GitCommitQueryError::InvalidOutput) => ("invalid_output", String::new()),
            Err(GitCommitQueryError::NoCommonAncestor) => ("no_common_ancestor", String::new()),
            Err(GitCommitQueryError::MultipleCommonAncestors(count)) => (
                "multiple_common_ancestors",
                format!("merge_base_count: {count}\n"),
            ),
        };
        let subject = if resolution == "merge_base" {
            "baseline"
        } else {
            resolution
        };
        let details = format!(
            "workspace_id: {}\n{subject}: unresolved\n{resolution}_resolution: {status}\n{count}",
            workspace_id.as_str()
        );
        let mut execution =
            self.read_only_result_with_details(GIT_DIFF_OPERATION, output, &details)?;
        if execution.outcome == EffectOutcome::Applied {
            execution.outcome = EffectOutcome::Failed;
        }
        Ok(Err(execution))
    }

    fn execute_git_diff(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedGitDiffArguments,
        attempt_id: Option<&ModelAttemptId>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        if arguments.snapshot == Some(GitDiffSnapshotMode::Read) {
            return self.read_git_diff_snapshot(&arguments);
        }
        if arguments.snapshot == Some(GitDiffSnapshotMode::Capture) && attempt_id.is_none() {
            return Err(BuiltinToolError::InvalidArguments(
                "git.diff snapshot=capture requires a source attempt context".to_owned(),
            ));
        }
        let fixed_commits = arguments.head.is_some();
        let mut resolved = Vec::new();
        for (revision, label) in [
            (arguments.base.as_deref(), "baseline"),
            (arguments.head.as_deref(), "head"),
        ] {
            let commit = if let Some(revision) = revision {
                match self.git_diff_commit_query(
                    intent,
                    &arguments.workspace_id,
                    vec![
                        "rev-parse".to_owned(),
                        "--verify".to_owned(),
                        "--end-of-options".to_owned(),
                        format!("{revision}^{{commit}}"),
                    ],
                    label,
                    fixed_commits,
                )? {
                    Ok(commit) => Some(commit),
                    Err(execution) => return Ok(execution),
                }
            } else {
                None
            };
            resolved.push(commit);
        }
        let resolved_base = resolved[0].as_deref();
        let resolved_head = resolved[1].as_deref();
        if arguments.snapshot == Some(GitDiffSnapshotMode::Capture)
            && (arguments.base.as_deref() != resolved_base
                || arguments.head.as_deref() != resolved_head)
        {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "snapshot_requires_full_commit",
            );
        }
        let baseline = if arguments.merge_base {
            match self.git_diff_commit_query(
                intent,
                &arguments.workspace_id,
                vec![
                    "merge-base".to_owned(),
                    "--all".to_owned(),
                    "--".to_owned(),
                    resolved_base.expect("merge_base has a base").to_owned(),
                    resolved_head.expect("merge_base has a head").to_owned(),
                ],
                "merge_base",
                fixed_commits,
            )? {
                Ok(commit) => Some(commit),
                Err(execution) => return Ok(execution),
            }
        } else {
            resolved_base
                .or_else(|| resolved_head.map(crate::git_diff::empty_tree_oid))
                .map(str::to_owned)
        };
        let mut argv = vec![
            "/usr/bin/git".to_owned(),
            "--no-pager".to_owned(),
            "--no-optional-locks".to_owned(),
            "--literal-pathspecs".to_owned(),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
        ];
        if fixed_commits {
            argv.push("--no-replace-objects".to_owned());
        }
        if let Some(head) = resolved_head {
            argv.push(format!("--attr-source={head}"));
        }
        argv.extend([
            "diff".to_owned(),
            "--no-color".to_owned(),
            "--no-ext-diff".to_owned(),
            "--no-textconv".to_owned(),
        ]);
        if fixed_commits || self.gitlink_diff_workspace == Some(&arguments.workspace_id) {
            argv.extend([
                "--ignore-submodules=dirty".to_owned(),
                "--submodule=short".to_owned(),
            ]);
        }
        if !fixed_commits && self.gitlink_diff_workspace == Some(&arguments.workspace_id) {
            // Match the per-path additions and deletions selected by local review.
            argv.push("--no-renames".to_owned());
        }
        if arguments.staged {
            argv.push("--cached".to_owned());
        }
        if let Some(baseline) = baseline.as_ref() {
            argv.push(baseline.clone());
        }
        if let Some(head) = resolved_head {
            argv.push(head.to_owned());
        }
        argv.push("--".to_owned());
        if let Some(path) = arguments.path.as_ref() {
            argv.push(path.as_str().to_owned());
        }
        let mut capture = DiffCapture::new(arguments.byte_offset, arguments.byte_count);
        if arguments.snapshot == Some(GitDiffSnapshotMode::Capture) {
            capture = capture.with_snapshot(git_diff_snapshot::MAX_GIT_DIFF_SNAPSHOT_BYTES);
        }
        let capture = Arc::new(Mutex::new(capture));
        let output = match self.execute_read_only_command(
            intent,
            argv,
            None,
            &arguments.workspace_id,
            Some(Arc::clone(&capture)),
        ) {
            Ok(output) => output,
            Err(error) => {
                return self.read_only_execution_failure(
                    Some(&arguments.workspace_id),
                    None,
                    error,
                );
            }
        };
        let details = match (baseline.as_deref(), resolved_head) {
            (Some(baseline), Some(head)) if arguments.merge_base => format!(
                "workspace_id: {}\nbaseline: {baseline}\nhead: {head}\ncomparison: merge_base\nbase_ref_commit: {}\n",
                arguments.workspace_id.as_str(),
                resolved_base.expect("merge_base has a base")
            ),
            (Some(baseline), Some(head)) => format!(
                "workspace_id: {}\nbaseline: {baseline}\nhead: {head}\ncomparison: {}\n",
                arguments.workspace_id.as_str(),
                if resolved_base.is_some() {
                    "exact"
                } else {
                    "empty_tree"
                }
            ),
            (Some(commit), None) => format!(
                "workspace_id: {}\nbaseline: {commit}\nbaseline_scope: resolved commit against current tracked worktree\n",
                arguments.workspace_id.as_str()
            ),
            (None, None) => format!("workspace_id: {}\n", arguments.workspace_id.as_str()),
            (None, Some(_)) => unreachable!("committed comparisons have a tree baseline"),
        };
        let (outcome, _, _) = process_termination(output.termination());
        if outcome != EffectOutcome::Applied {
            return self.read_only_result_with_details(GIT_DIFF_OPERATION, output, &details);
        }
        if !matches!(output.stdout_capture_end(), ProcessCaptureEnd::Eof)
            || !matches!(output.stderr_capture_end(), ProcessCaptureEnd::Eof)
        {
            let mut execution = self.read_only_result_with_details(
                GIT_DIFF_OPERATION,
                output,
                &format!("{details}diff_capture: incomplete_output\n"),
            )?;
            execution.outcome = EffectOutcome::Failed;
            return Ok(execution);
        }
        let (window, captured_text) = Arc::try_unwrap(capture)
            .unwrap_or_else(|_| unreachable!("diff capture has no remaining readers"))
            .into_inner()
            .expect("diff capture lock is not poisoned")
            .finish_with_snapshot();
        let workspace = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .expect("the command already resolved its Workspace");
        let version = git_diff_version(
            workspace,
            &arguments,
            resolved_base,
            resolved_head,
            baseline.as_deref(),
            &window,
        );
        if arguments
            .diff_version
            .as_deref()
            .is_some_and(|expected| expected != version.as_str())
        {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "version_changed",
            );
        }
        if arguments.byte_offset > window.size_bytes {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "offset_out_of_bounds",
            );
        }
        if !window.valid_offset {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "invalid_byte_offset",
            );
        }
        let snapshot_id = captured_text.as_ref().map(|_| {
            git_diff_snapshot_id(
                attempt_id
                    .expect("snapshot capture has an attempt")
                    .as_str(),
                intent.effects()[0].effect_id().as_str(),
            )
        });
        let snapshot_details = if arguments.snapshot == Some(GitDiffSnapshotMode::Capture) {
            if self.cancellation.is_cancelled() {
                return cancelled_git_diff(&arguments);
            }
            let mut details = format!(
                "{details}output_source: current\nsnapshot_available: {}\n",
                captured_text.is_some()
            );
            if let Some(snapshot_id) = &snapshot_id {
                writeln!(details, "snapshot_id: {snapshot_id}")
                    .expect("writing to a string succeeds");
            }
            if let Some(attempt_id) = attempt_id {
                write_git_diff_source(
                    &mut details,
                    attempt_id.as_str(),
                    intent.effects()[0].effect_id().as_str(),
                );
            }
            details
        } else {
            details.clone()
        };
        let Some(text) = render_git_diff_page(
            &snapshot_details,
            &version,
            arguments.byte_offset,
            &window,
            output.stderr(),
        ) else {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "result_header_too_large",
            );
        };
        let result = ToolResult::text(
            text,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        if let (Some(text), Some(attempt_id)) = (captured_text, attempt_id) {
            let snapshot = git_diff_snapshot::GitDiffSnapshot {
                query: git_diff_snapshot::SnapshotQuery::new(workspace.binding(), &arguments),
                id: snapshot_id.expect("captured output has a snapshot ID"),
                source_attempt_id: attempt_id.as_str().to_owned(),
                source_effect_id: intent.effects()[0].effect_id().as_str().to_owned(),
                details,
                version,
                text,
                raw_digest: window.raw_digest,
                utf8_replacements: window.utf8_replacements,
                stderr: output.stderr().clone(),
            };
            if !self
                .git_read_cache
                .diff
                .insert(snapshot, &self.cancellation)
            {
                return cancelled_git_diff(&arguments);
            }
        }
        Ok(BuiltinToolExecution { outcome, result })
    }

    fn read_git_diff_snapshot(
        &self,
        arguments: &NormalizedGitDiffArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let workspace = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .expect("the planner selected a bound Workspace");
        let query = git_diff_snapshot::SnapshotQuery::new(workspace.binding(), arguments);
        let snapshot = match self.git_read_cache.diff.get(
            &query,
            arguments
                .diff_version
                .as_deref()
                .expect("snapshot read has a version"),
            arguments
                .snapshot_id
                .as_deref()
                .expect("snapshot read has an ID"),
            &self.cancellation,
        ) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return workspace_failure(
                    Some(&arguments.workspace_id),
                    arguments.path.as_ref(),
                    "snapshot_unavailable",
                );
            }
            Err(ProcessExecutionError::CancelledBeforeStart) => {
                return cancelled_git_diff(arguments);
            }
            Err(error) => return Err(error.into()),
        };
        let window = DiffWindow::from_snapshot(
            &snapshot.text,
            arguments.byte_offset,
            arguments.byte_count,
            snapshot.raw_digest,
            snapshot.utf8_replacements,
        );
        if arguments.byte_offset > window.size_bytes {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "offset_out_of_bounds",
            );
        }
        if !window.valid_offset {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "invalid_byte_offset",
            );
        }
        let mut details = format!(
            "{}output_source: captured\nsnapshot_id: {}\n",
            snapshot.details, snapshot.id
        );
        write_git_diff_source(
            &mut details,
            &snapshot.source_attempt_id,
            &snapshot.source_effect_id,
        );
        let Some(text) = render_git_diff_page(
            &details,
            &snapshot.version,
            arguments.byte_offset,
            &window,
            &snapshot.stderr,
        ) else {
            return workspace_failure(
                Some(&arguments.workspace_id),
                arguments.path.as_ref(),
                "result_header_too_large",
            );
        };
        if self.cancellation.is_cancelled() {
            return cancelled_git_diff(arguments);
        }
        let result = ToolResult::text(
            text,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn read_only_execution_failure(
        &self,
        workspace_id: Option<&WorkspaceId>,
        path: Option<&WorkspaceRelativePathV1>,
        error: BuiltinToolError,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let BuiltinToolError::Process(ProcessExecutionError::Workspace(workspace_error)) = &error
        else {
            return Err(error);
        };
        match workspace_failure_kind(workspace_error) {
            Some(kind) => workspace_failure(workspace_id, path, kind),
            None => Err(error),
        }
    }

    // Keep provenance and bounded scan statistics explicit for both root kinds.
    #[allow(clippy::too_many_arguments)]
    fn discovery_result(
        &self,
        operation: &'static str,
        details: &str,
        capture: HeadTailCapture,
        complete: bool,
        binary_files_skipped: usize,
        omissions: Option<&SearchScan>,
        narrowing_hint: &'static str,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let capture = capture.finish();
        let cancelled = self.cancellation.is_cancelled() || !complete;
        let outcome = if cancelled {
            EffectOutcome::Cancelled
        } else {
            EffectOutcome::Applied
        };
        let scan_complete =
            !cancelled && omissions.is_none_or(|omissions| omissions.overlong_lines == 0);
        let omission_summary = omissions.map_or_else(String::new, SearchScan::render);
        let narrowing = if capture.was_truncated() {
            format!("\nnarrowing_hint: {narrowing_hint}")
        } else {
            String::new()
        };
        let (stdout, stdout_omitted_bytes) = render_discovery_stream(&capture);
        let result = ToolResult::text(
            format!(
                "{details}operation: {operation}\noperation_access: read_only\nscan_complete: {scan_complete}\n{omission_summary}binary_files_detected: {binary_files_skipped}\noutput_truncated: {}\noutput_omitted_bytes: {}{narrowing}\n\nresults:\n{stdout}",
                capture.was_truncated(),
                stdout_omitted_bytes,
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution { outcome, result })
    }

    fn execute_read_only_command(
        &self,
        intent: &ToolIntent,
        argv: Vec<String>,
        cwd: Option<WorkspaceRelativePathV1>,
        workspace_id: &WorkspaceId,
        capture: Option<Arc<Mutex<DiffCapture>>>,
    ) -> Result<ProcessOutput, BuiltinToolError> {
        let process_output = Arc::clone(&self.process_output);
        self.execute_read_only_command_with_output(intent, argv, cwd, workspace_id, move |chunk| {
            if let Some(capture) = &capture
                && chunk.stream == codepursuit_platform::ProcessOutputStream::Stdout
            {
                capture
                    .lock()
                    .expect("diff capture lock is not poisoned")
                    .push(&chunk.bytes);
            }
            process_output(chunk);
        })
    }

    fn execute_read_only_command_with_output(
        &self,
        intent: &ToolIntent,
        argv: Vec<String>,
        cwd: Option<WorkspaceRelativePathV1>,
        workspace_id: &WorkspaceId,
        output_callback: impl Fn(ProcessOutputChunk) + Send + Sync + 'static,
    ) -> Result<ProcessOutput, BuiltinToolError> {
        let workspace = resolve_workspace(self.workspace, self.linked_workspace, workspace_id)
            .ok_or_else(|| {
                BuiltinToolError::InvalidArguments("Git selected an unbound Workspace".to_owned())
            })?;
        let selected = [workspace];
        let sources = git_sources(&selected, self.workspace, self.linked_workspace)?;
        let registration = git_registration_resource(&sources);
        if intent
            .resources()
            .iter()
            .find(|item| item.starts_with("git_worktree:"))
            != registration.as_ref()
        {
            return Err(BuiltinToolError::IntentMismatch);
        }
        workspace
            .execute_process_with_sources(
                &ProcessIntent {
                    intent_digest: intent.digest().clone(),
                    argv,
                    cwd,
                    environment: BTreeMap::new(),
                    stdin: ProcessStdin::Null,
                    capture_limit_bytes: MAX_READ_ONLY_COMMAND_CAPTURE_BYTES,
                    timeout: Duration::from_secs(30),
                    requested_network: ProcessNetworkPolicy::Denied,
                    requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
                },
                ProcessSandboxLevel::Strong,
                &self.cancellation,
                &sources,
                output_callback,
            )
            .map_err(Into::into)
    }

    fn read_only_result_with_details(
        &self,
        operation: &'static str,
        output: ProcessOutput,
        details: &str,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let (outcome, termination, exit_code) = process_termination(output.termination());
        let result = ToolResult::text(
            format!(
                "{details}operation: {operation}\noperation_access: read_only\ntermination: {termination}\nexit_code: {exit_code:?}\nstdout_capture_end: {}\nstderr_capture_end: {}\nstdout_truncated: {}\nstdout_omitted_bytes: {}\nstderr_truncated: {}\nstderr_omitted_bytes: {}\n\nstdout:\n{}\n\nstderr:\n{}",
                output.stdout_capture_end().as_str(),
                output.stderr_capture_end().as_str(),
                output.stdout().was_truncated(),
                output.stdout().omitted_bytes(),
                output.stderr().was_truncated(),
                output.stderr().omitted_bytes(),
                render_captured_stream(output.stdout()),
                render_captured_stream(output.stderr()),
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution { outcome, result })
    }

    fn execute_process(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedProcessArguments,
        attempt_id: Option<&ModelAttemptId>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        if arguments.background {
            return self.execute_background_process(intent, arguments);
        }
        let host_access = arguments.requests_host_scope();
        let sandbox = if host_access {
            ProcessSandboxLevel::Guarded
        } else {
            ProcessSandboxLevel::Strong
        };
        let output = match self.execute_workspace_process(intent, arguments.clone()) {
            Ok(output) => output,
            Err(error) => {
                return pre_execution_process_failure(
                    error,
                    sandbox,
                    &arguments.workspace_ids,
                    &arguments.cwd_workspace_id,
                    arguments.cwd.as_ref(),
                );
            }
        };
        let (outcome, termination, exit_code) = process_termination(output.termination());
        let stdout = output.stdout().preview(MAX_PROCESS_INLINE_BYTES);
        let stderr = output.stderr().preview(MAX_PROCESS_INLINE_BYTES);
        let (stdout_reference, stdout_artifact_unavailable) =
            self.publish_output_reference(ToolOutputStream::Stdout, output.stdout(), &stdout);
        let (stderr_reference, stderr_artifact_unavailable) =
            self.publish_output_reference(ToolOutputStream::Stderr, output.stderr(), &stderr);
        let output_references = [stdout_reference.clone(), stderr_reference.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let result = ToolResult::json(
            serde_json::to_string(&ProcessResult {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                workspace_ids: Some(
                    arguments
                        .workspace_ids
                        .iter()
                        .map(|id| id.as_str().to_owned())
                        .collect(),
                ),
                cwd_workspace_id: Some(arguments.cwd_workspace_id.as_str().to_owned()),
                cwd: Some(
                    arguments
                        .cwd
                        .as_ref()
                        .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned()),
                ),
                sandbox: sandbox_label(sandbox),
                filesystem: if host_access {
                    "host"
                } else {
                    "workspace_read_write"
                },
                network: if host_access { "host" } else { "denied" },
                mutation_coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE,
                termination,
                exit_code,
                capture_ends: ProcessCaptureEnds::from_output(&output),
                stdout: render_captured_stream(&stdout),
                stdout_truncated: stdout.was_truncated(),
                stdout_omitted_bytes: stdout.omitted_bytes(),
                stderr: render_captured_stream(&stderr),
                stderr_truncated: stderr.was_truncated(),
                stderr_omitted_bytes: stderr.omitted_bytes(),
                stdout_read: attempt_id.and_then(|attempt_id| {
                    stdout_reference.as_ref().map(|reference| {
                        OutputReadHint::new(
                            attempt_id,
                            intent.effects()[0].effect_id().as_str(),
                            reference.stream,
                        )
                    })
                }),
                stderr_read: attempt_id.and_then(|attempt_id| {
                    stderr_reference.as_ref().map(|reference| {
                        OutputReadHint::new(
                            attempt_id,
                            intent.effects()[0].effect_id().as_str(),
                            reference.stream,
                        )
                    })
                }),
                stdout_artifact_unavailable,
                stderr_artifact_unavailable,
            })
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?
        .with_output_references(output_references)?;
        Ok(BuiltinToolExecution { outcome, result })
    }

    fn execute_background_process(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedProcessArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let operation = intent.normalized_operation();
        if arguments.requests_host_scope() {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "background {operation} requires Strong Workspace scope with denied network"
            )));
        }
        let task_id = self.background_task_id.as_deref().ok_or_else(|| {
            BuiltinToolError::InvalidArguments(format!(
                "background {operation} must execute through the Session owner"
            ))
        })?;
        let registry = self.background_registry.as_ref().ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "background process registry is unavailable in this runtime".to_owned(),
            )
        })?;
        let selected_roots = self.selected_workspace_roots(&arguments.workspace_ids)?;
        let sources = codepursuit_platform::ProcessExecutionSources::new(
            &selected_roots,
            self.references,
            &arguments.cwd_workspace_id,
        );
        let preview_port = arguments.preview_port;
        let mut environment = self.process_environment.clone();
        if let Some(port) = preview_port {
            environment.insert("CODEPURSUIT_PREVIEW_PORT".to_owned(), port.to_string());
        }
        if arguments.tty {
            environment.insert("TERM".to_owned(), "dumb".to_owned());
            environment.insert("NO_COLOR".to_owned(), "1".to_owned());
        }
        // Prepare the acknowledgement before spawn. A large Workspace ID can
        // fit the intent while the repeated location overflows a ToolResult.
        let mut start = BackgroundProcessStartResult::new(operation, task_id, &arguments);
        let mut result = start.tool_result()?;
        let baseline_files = if let Some(files) = &arguments.baseline_files {
            let mut bound = Vec::with_capacity(files.len());
            for file in files {
                if self.cancellation.is_cancelled() {
                    return background_process_launch_failure(
                        operation,
                        task_id,
                        "cancelled",
                        "cancelled_before_start",
                        "background process cancellation was observed before spawn",
                        EffectOutcome::Cancelled,
                    );
                }
                let workspace = registry
                    .bound_workspace(&file.workspace_id)
                    .expect("planned verification baseline Workspace remains bound");
                let before = observe_verification_file(&workspace, &file.path);
                bound.push(BoundBaselineFile {
                    workspace,
                    path: file.path.clone(),
                    before,
                });
            }
            Some(bound)
        } else {
            None
        };
        let process_intent = ProcessIntent {
            intent_digest: intent.digest().clone(),
            argv: arguments.argv,
            cwd: arguments.cwd,
            environment,
            stdin: ProcessStdin::Null,
            capture_limit_bytes: MAX_PROCESS_CAPTURE_BYTES,
            timeout: Duration::from_millis(arguments.timeout_ms),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
        };
        let started = std::time::Instant::now();
        if let Err(error) = registry.start(
            task_id,
            &process_intent,
            &self.cancellation,
            preview_port,
            arguments.tty,
            &sources,
            baseline_files,
        ) {
            match error {
                ProcessExecutionError::CancelledBeforeStart => {
                    return background_process_launch_failure(
                        operation,
                        task_id,
                        "cancelled",
                        "cancelled_before_start",
                        "background process cancellation was observed before spawn",
                        EffectOutcome::Cancelled,
                    );
                }
                ProcessExecutionError::BackgroundStartFailed { detail } => {
                    return background_process_launch_failure(
                        operation,
                        task_id,
                        "failed",
                        "start_failed",
                        &detail,
                        EffectOutcome::Failed,
                    );
                }
                error => return Err(error.into()),
            }
        }
        if arguments.yield_ms > 0 {
            // Readiness consumes the initial wait. The supervisor keeps the
            // original execution deadline and owns the child throughout.
            registry.wait_for_completion(
                task_id,
                Duration::from_millis(arguments.yield_ms).saturating_sub(started.elapsed()),
                &self.cancellation,
            );
            let snapshot = registry.snapshot(task_id).ok_or_else(|| {
                ProcessExecutionError::BackgroundStartupFailed {
                    detail: "process handle unavailable during the initial wait".to_owned(),
                }
            })?;
            let (state, exit_code) = task_state(snapshot.termination, snapshot.complete);
            start.state = state;
            let stdout = snapshot.stdout.preview(MAX_PROCESS_INLINE_BYTES);
            let stderr = snapshot.stderr.preview(MAX_PROCESS_INLINE_BYTES);
            start.observation = Some(InitialProcessObservation {
                complete: snapshot.complete,
                exit_code,
                stdout: render_captured_stream(&stdout),
                stdout_omitted_bytes: stdout.omitted_bytes(),
                stderr: render_captured_stream(&stderr),
                stderr_omitted_bytes: stderr.omitted_bytes(),
            });
            result = start.tool_result()?;
        }
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_verification(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedProcessArguments,
        attempt_id: Option<&ModelAttemptId>,
        mut observe: impl FnMut(&NormalizedBaselineFile) -> VerificationFileObservation,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        if arguments.background {
            return self.execute_background_process(intent, arguments);
        }
        let host_access = arguments.requests_host_scope();
        let sandbox = if host_access {
            ProcessSandboxLevel::Guarded
        } else {
            ProcessSandboxLevel::Strong
        };
        let preflight = |error| {
            pre_execution_verification_failure(
                error,
                sandbox,
                &arguments.workspace_ids,
                &arguments.cwd_workspace_id,
                arguments.cwd.as_ref(),
            )
        };
        let files = arguments.baseline_files.as_deref().unwrap_or_default();
        let mut before = Vec::with_capacity(files.len());
        for file in files {
            if self.cancellation.is_cancelled() {
                return preflight(ProcessExecutionError::CancelledBeforeStart.into());
            }
            before.push(observe(file));
        }
        let output = match self.execute_workspace_process(intent, arguments.clone()) {
            Ok(output) => output,
            Err(error) => return preflight(error),
        };
        let (outcome, termination, exit_code) = process_termination(output.termination());
        let conclusion = match output.termination() {
            ProcessTermination::Exited { code: Some(0) } => Some(VerificationConclusion::Passed),
            ProcessTermination::Exited { .. } => Some(VerificationConclusion::Failed),
            ProcessTermination::TimedOut | ProcessTermination::Cancelled => None,
        };
        let file_versions = (!files.is_empty()).then(|| {
            before
                .into_iter()
                .zip(files)
                .map(|(before, file)| VerificationFileVersions {
                    before,
                    after: observe(file),
                })
                .collect()
        });
        let stdout = output.stdout().preview(MAX_PROCESS_INLINE_BYTES);
        let stderr = output.stderr().preview(MAX_PROCESS_INLINE_BYTES);
        let (mut stdout_reference, stdout_artifact_unavailable) =
            self.publish_output_reference(ToolOutputStream::Stdout, output.stdout(), &stdout);
        let (mut stderr_reference, stderr_artifact_unavailable) =
            self.publish_output_reference(ToolOutputStream::Stderr, output.stderr(), &stderr);
        let mut verification = VerificationResult {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            operation: VERIFICATION_RUN_OPERATION,
            basis: "exit_status",
            conclusion,
            workspace_ids: Some(
                arguments
                    .workspace_ids
                    .iter()
                    .map(|id| id.as_str().to_owned())
                    .collect(),
            ),
            cwd_workspace_id: Some(arguments.cwd_workspace_id.as_str().to_owned()),
            cwd: Some(
                arguments
                    .cwd
                    .as_ref()
                    .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned()),
            ),
            sandbox: sandbox_label(sandbox),
            filesystem: if host_access {
                "host"
            } else {
                "workspace_read_write"
            },
            network: if host_access { "host" } else { "denied" },
            mutation_coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE,
            termination,
            exit_code,
            elapsed_ms: Some(output.elapsed_ms()),
            capture_ends: ProcessCaptureEnds::from_output(&output),
            stdout: render_captured_stream(&stdout),
            stdout_truncated: stdout.was_truncated(),
            stdout_omitted_bytes: stdout.omitted_bytes(),
            stderr: render_captured_stream(&stderr),
            stderr_truncated: stderr.was_truncated(),
            stderr_omitted_bytes: stderr.omitted_bytes(),
            stdout_read: attempt_id.and_then(|attempt_id| {
                stdout_reference.as_ref().map(|reference| {
                    OutputReadHint::new(
                        attempt_id,
                        intent.effects()[0].effect_id().as_str(),
                        reference.stream,
                    )
                })
            }),
            stderr_read: attempt_id.and_then(|attempt_id| {
                stderr_reference.as_ref().map(|reference| {
                    OutputReadHint::new(
                        attempt_id,
                        intent.effects()[0].effect_id().as_str(),
                        reference.stream,
                    )
                })
            }),
            stdout_artifact_unavailable,
            stderr_artifact_unavailable,
            file_versions,
            location_omitted: false,
            output_read_hints_omitted: false,
        };
        let mut encoded = serialize_arguments(&verification)?;
        if encoded.len() > MAX_TOOL_RESULT_BYTES {
            // The 4 KiB previews are measured before JSON escaping. If their
            // escaped form and the metadata do not fit, keep progressively smaller
            // head/tail previews and publish the same retained bytes for later reads.
            let mut inline_limit = MAX_PROCESS_INLINE_BYTES.min(
                output
                    .stdout()
                    .bytes()
                    .len()
                    .max(output.stderr().bytes().len()),
            );
            while encoded.len() > MAX_TOOL_RESULT_BYTES && inline_limit > 0 {
                inline_limit /= 2;
                let stdout = output.stdout().preview(inline_limit);
                let stderr = output.stderr().preview(inline_limit);
                if stdout.was_truncated()
                    && stdout_reference.is_none()
                    && !verification.stdout_artifact_unavailable
                {
                    (stdout_reference, verification.stdout_artifact_unavailable) = self
                        .publish_output_reference(
                            ToolOutputStream::Stdout,
                            output.stdout(),
                            &stdout,
                        );
                    verification.stdout_read = attempt_id.and_then(|attempt_id| {
                        stdout_reference.as_ref().map(|reference| {
                            OutputReadHint::new(
                                attempt_id,
                                intent.effects()[0].effect_id().as_str(),
                                reference.stream,
                            )
                        })
                    });
                }
                if stderr.was_truncated()
                    && stderr_reference.is_none()
                    && !verification.stderr_artifact_unavailable
                {
                    (stderr_reference, verification.stderr_artifact_unavailable) = self
                        .publish_output_reference(
                            ToolOutputStream::Stderr,
                            output.stderr(),
                            &stderr,
                        );
                    verification.stderr_read = attempt_id.and_then(|attempt_id| {
                        stderr_reference.as_ref().map(|reference| {
                            OutputReadHint::new(
                                attempt_id,
                                intent.effects()[0].effect_id().as_str(),
                                reference.stream,
                            )
                        })
                    });
                }
                verification.stdout = render_captured_stream(&stdout);
                verification.stdout_truncated = stdout.was_truncated();
                verification.stdout_omitted_bytes = stdout.omitted_bytes();
                verification.stderr = render_captured_stream(&stderr);
                verification.stderr_truncated = stderr.was_truncated();
                verification.stderr_omitted_bytes = stderr.omitted_bytes();
                encoded = serialize_arguments(&verification)?;
            }
            verification.omit_location_if_oversized(&mut encoded)?;
            if encoded.len() > MAX_TOOL_RESULT_BYTES {
                // The references stay attached to the result; attempt/effect IDs are
                // available on its owning ToolView if the inline hints are too large.
                verification.stdout_read = None;
                verification.stderr_read = None;
                verification.output_read_hints_omitted = true;
                encoded = serialize_arguments(&verification)?;
            }
        }
        let output_references = [stdout_reference, stderr_reference]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let result = ToolResult::json(
            encoded,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?
        .with_output_references(output_references)?;
        Ok(BuiltinToolExecution { outcome, result })
    }

    fn observe_verification_file(
        &self,
        file: &NormalizedBaselineFile,
    ) -> VerificationFileObservation {
        let workspace =
            resolve_workspace(self.workspace, self.linked_workspace, &file.workspace_id)
                .expect("planned verification baseline Workspace remains bound");
        observe_verification_file(workspace, &file.path)
    }

    fn execute_output_read(
        &self,
        arguments: NormalizedOutputReadArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let Some(store) = self.tool_output_store.as_ref() else {
            return output_read_failure(
                &arguments,
                "retained process output is unavailable in this runtime",
            );
        };
        let page = match store.read(
            &arguments.attempt_id,
            &arguments.effect_id,
            arguments.stream,
            arguments.offset,
            arguments.max_bytes,
        ) {
            Ok(page) => page,
            Err(error) => return output_read_failure(&arguments, &error.to_string()),
        };
        let page = match output_text::retained(page) {
            Ok(page) => page,
            Err(detail) => return output_read_failure(&arguments, detail),
        };
        let result = ToolResult::json(
            serde_json::to_string(&OutputReadResult::from_page(&arguments, page))
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_task_status(
        &self,
        arguments: NormalizedTaskStatusArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let registry = self.background_registry.as_ref().ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "background process registry is unavailable".to_owned(),
            )
        })?;
        if arguments.wait_ms > 0 {
            registry.wait_for_completion(
                &arguments.task_id,
                Duration::from_millis(arguments.wait_ms),
                &self.cancellation,
            );
        }
        let (
            state,
            ready,
            complete,
            exit_code,
            stdout_truncated,
            stdout_omitted_bytes,
            stderr_truncated,
            stderr_omitted_bytes,
            output_mode,
        ) = if let Some(snapshot) = registry.snapshot(&arguments.task_id) {
            let (state, exit_code) = task_state(snapshot.termination, snapshot.complete);
            (
                state,
                true,
                snapshot.complete,
                exit_code,
                snapshot.stdout.was_truncated(),
                snapshot.stdout.omitted_bytes(),
                snapshot.stderr.was_truncated(),
                snapshot.stderr.omitted_bytes(),
                process_output_mode(snapshot.terminal),
            )
        } else if let Some(task) = registry.durable_task(&arguments.task_id) {
            let exit_code = task.terminal_json.as_deref().and_then(|json| {
                serde_json::from_str::<serde_json::Value>(json)
                    .ok()
                    .and_then(|value| value.get("exit_code").and_then(serde_json::Value::as_i64))
                    .and_then(|code| i32::try_from(code).ok())
            });
            let (stdout_truncated, stdout_omitted_bytes) =
                terminal_stream_metadata(task.terminal_json.as_deref(), "stdout");
            let (stderr_truncated, stderr_omitted_bytes) =
                terminal_stream_metadata(task.terminal_json.as_deref(), "stderr");
            (
                task.state.as_str(),
                task.ready,
                task.state.is_terminal(),
                exit_code,
                stdout_truncated,
                stdout_omitted_bytes,
                stderr_truncated,
                stderr_omitted_bytes,
                terminal_mode_from_json(task.terminal_json.as_deref())
                    .and_then(process_output_mode),
            )
        } else {
            return task_failure(
                PROCESS_TASK_STATUS_OPERATION,
                &arguments.task_id,
                "task_unavailable",
            );
        };
        let result = ToolResult::json(
            serde_json::to_string(&BackgroundProcessStatusResult {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                operation: PROCESS_TASK_STATUS_OPERATION,
                task_id: arguments.task_id,
                state,
                ready,
                complete,
                exit_code,
                stdout_truncated,
                stdout_omitted_bytes,
                stderr_truncated,
                stderr_omitted_bytes,
                output_mode,
            })
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_task_output(
        &self,
        arguments: NormalizedTaskOutputArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let registry = self.background_registry.as_ref().ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "background process registry is unavailable".to_owned(),
            )
        })?;
        let page = match registry.live_output_page(
            &arguments.task_id,
            arguments.stream,
            arguments.offset,
            arguments.max_bytes,
        ) {
            Ok(Some(page)) => page,
            Ok(None) => match registry.read_output(
                &arguments.task_id,
                arguments.stream,
                arguments.offset,
                arguments.max_bytes,
            ) {
                Ok(page) => page,
                Err(error) => {
                    let (kind, detail) = task_output_error(&error);
                    return task_output_failure(&arguments, kind, detail);
                }
            },
            Err(error) => {
                let (kind, detail) = task_output_error(&error);
                return task_output_failure(&arguments, kind, detail);
            }
        };
        let page = match output_text::background(page) {
            Ok(page) => page,
            Err(detail) => {
                return task_output_failure(&arguments, "output_unavailable", detail.to_owned());
            }
        };
        let output_mode = registry
            .terminal_mode(&arguments.task_id)
            .and_then(process_output_mode);
        let result = ToolResult::json(
            serde_json::to_string(&BackgroundProcessOutputResult {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                operation: PROCESS_TASK_OUTPUT_OPERATION,
                task_id: arguments.task_id,
                stream: arguments.stream,
                offset: page.offset,
                stored_bytes: page.stored_bytes,
                head_bytes: page.head_bytes,
                unavailable_bytes: page.unavailable_bytes,
                next_offset: page.next_offset,
                bytes: String::from_utf8_lossy(&page.bytes).into_owned(),
                output_mode,
            })
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_task_stop(
        &self,
        arguments: NormalizedTaskStopArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let registry = self.background_registry.as_ref().ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "background process registry is unavailable".to_owned(),
            )
        })?;
        let (state, exit_code, confirmed_reap, outcome, output_mode) = if registry
            .snapshot(&arguments.task_id)
            .is_some()
        {
            let output_mode = registry
                .terminal_mode(&arguments.task_id)
                .and_then(process_output_mode);
            let output = registry.stop(&arguments.task_id)?;
            let (state, exit_code) = match output.termination() {
                ProcessTermination::Cancelled => ("cancelled", None),
                ProcessTermination::TimedOut => ("timed_out", None),
                ProcessTermination::Exited { code } => ("exited", code),
            };
            (state, exit_code, true, EffectOutcome::Applied, output_mode)
        } else {
            let Some(task) = registry.durable_task(&arguments.task_id) else {
                return task_failure(
                    PROCESS_TASK_STOP_OPERATION,
                    &arguments.task_id,
                    "task_unavailable",
                );
            };
            if task.state == codepursuit_storage::BackgroundProcessTaskState::OutcomeUnknown
                || !task.state.is_terminal()
            {
                return task_stop_failure(
                    &arguments.task_id,
                    task.state.as_str(),
                    "outcome_unknown",
                    "this task has no live supervisor and its outcome cannot be confirmed",
                );
            }
            let exit_code = task.terminal_json.as_deref().and_then(|json| {
                serde_json::from_str::<serde_json::Value>(json)
                    .ok()
                    .and_then(|value| value.get("exit_code").and_then(serde_json::Value::as_i64))
                    .and_then(|code| i32::try_from(code).ok())
            });
            (
                task.state.as_str(),
                exit_code,
                false,
                EffectOutcome::Applied,
                registry
                    .terminal_mode(&arguments.task_id)
                    .and_then(process_output_mode),
            )
        };
        let result = ToolResult::json(
            serde_json::to_string(&BackgroundProcessStopResult {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                operation: PROCESS_TASK_STOP_OPERATION,
                task_id: arguments.task_id,
                state,
                exit_code,
                confirmed_reap,
                output_mode,
            })
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        // The control request itself completed successfully. The target's
        // cancellation/deadline is reported in the result and must not cancel
        // or time out the Turn that asked to stop it.
        Ok(BuiltinToolExecution { outcome, result })
    }

    fn execute_task_write(
        &self,
        arguments: NormalizedTaskWriteArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let Some(registry) = self.background_registry.as_ref() else {
            return task_write_failure(
                &arguments,
                "task_unavailable",
                "background process registry is unavailable in this Session",
                EffectOutcome::Failed,
            );
        };
        match registry.write_stdin(
            &arguments.task_id,
            arguments.chars.as_bytes(),
            &self.cancellation,
        ) {
            Ok(bytes_written) => {
                let result = ToolResult::json(
                    serde_json::to_string(&BackgroundProcessWriteResult {
                        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                        operation: PROCESS_TASK_WRITE_OPERATION,
                        task_id: arguments.task_id,
                        state: "accepted",
                        bytes_written,
                        retry_safe: false,
                        detail: "bytes were accepted by the terminal input stream; this does not confirm that the command consumed or acted on them",
                    })
                    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )?;
                Ok(BuiltinToolExecution {
                    outcome: EffectOutcome::Applied,
                    result,
                })
            }
            Err(crate::background::BackgroundProcessWriteError::TaskUnavailable) => {
                task_write_failure(
                    &arguments,
                    "task_unavailable",
                    "task_id is not present in this Session's background task catalog",
                    EffectOutcome::Failed,
                )
            }
            Err(crate::background::BackgroundProcessWriteError::NotTerminal) => task_write_failure(
                &arguments,
                "not_terminal",
                "the task was started with non-interactive stdin",
                EffectOutcome::Failed,
            ),
            Err(crate::background::BackgroundProcessWriteError::NotLive) => task_write_failure(
                &arguments,
                "task_not_live",
                "the task has no live terminal input stream in this Session",
                EffectOutcome::Failed,
            ),
            Err(crate::background::BackgroundProcessWriteError::Failed { detail }) => {
                task_write_failure(
                    &arguments,
                    "terminal_write_failed",
                    &detail,
                    EffectOutcome::Failed,
                )
            }
            Err(crate::background::BackgroundProcessWriteError::OutcomeUnknown {
                bytes_written,
                detail,
            }) => {
                let result = ToolResult::json(
                    serde_json::json!({
                        "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
                        "operation": PROCESS_TASK_WRITE_OPERATION,
                        "task_id": arguments.task_id,
                        "state": "outcome_unknown",
                        "bytes_written": bytes_written,
                        "retry_safe": false,
                        "error": "terminal_write_outcome_unknown",
                        "detail": format!("terminal input failed after the write began: {detail}"),
                    })
                    .to_string(),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )?;
                Ok(BuiltinToolExecution {
                    outcome: EffectOutcome::OutcomeUnknown,
                    result,
                })
            }
        }
    }

    fn execute_task_resize(
        &self,
        arguments: NormalizedTaskResizeArguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        use crate::background::BackgroundProcessResizeError;

        let Some(registry) = self.background_registry.as_ref() else {
            return task_resize_failure(
                &arguments,
                "task_unavailable",
                "background process registry is unavailable in this Session",
            );
        };
        match registry.resize_terminal(
            &arguments.task_id,
            arguments.rows,
            arguments.cols,
            &self.cancellation,
        ) {
            Ok(()) => {
                let result = ToolResult::json(
                    serde_json::json!({
                        "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
                        "operation": PROCESS_TASK_RESIZE_OPERATION,
                        "task_id": arguments.task_id,
                        "rows": arguments.rows,
                        "cols": arguments.cols,
                        "state": "accepted",
                        "accepted": true,
                        "retry_safe": false,
                        "detail": "the kernel accepted the terminal size; this does not confirm that the command acted on it",
                    })
                    .to_string(),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )?;
                Ok(BuiltinToolExecution {
                    outcome: EffectOutcome::Applied,
                    result,
                })
            }
            Err(BackgroundProcessResizeError::TaskUnavailable) => task_resize_failure(
                &arguments,
                "task_unavailable",
                "task_id is not present in this Session's background task catalog",
            ),
            Err(BackgroundProcessResizeError::NotTerminal) => task_resize_failure(
                &arguments,
                "not_terminal",
                "the task was started without a terminal",
            ),
            Err(BackgroundProcessResizeError::NotLive) => task_resize_failure(
                &arguments,
                "task_not_live",
                "the task has no live terminal in this Session",
            ),
            Err(BackgroundProcessResizeError::Failed { detail }) => {
                task_resize_failure(&arguments, "terminal_resize_failed", &detail)
            }
        }
    }

    fn publish_output_reference(
        &self,
        stream: ToolOutputStream,
        output: &CapturedProcessStream,
        inline: &CapturedProcessStream,
    ) -> (Option<ToolOutputReference>, bool) {
        if !inline.was_truncated() {
            return (None, false);
        }
        let Some(store) = self.tool_output_store.as_ref() else {
            return (None, true);
        };
        match store.publish(
            stream,
            output.bytes(),
            output.head_bytes().len() as u64,
            output.omitted_bytes() as u64,
        ) {
            Ok(reference) => (Some(reference), false),
            Err(_) => (None, true),
        }
    }

    fn execute_workspace_process(
        &self,
        intent: &ToolIntent,
        arguments: NormalizedProcessArguments,
    ) -> Result<ProcessOutput, BuiltinToolError> {
        let host_access = arguments.requests_host_scope();
        let process_output = Arc::clone(&self.process_output);
        let selected_roots = self.selected_workspace_roots(&arguments.workspace_ids)?;
        let references = if host_access { &[] } else { self.references };
        let sources = codepursuit_platform::ProcessExecutionSources::new(
            &selected_roots,
            references,
            &arguments.cwd_workspace_id,
        );
        let process_intent = ProcessIntent {
            intent_digest: intent.digest().clone(),
            argv: arguments.argv,
            cwd: arguments.cwd,
            environment: if host_access {
                self.host_process_environment.clone()
            } else {
                self.process_environment.clone()
            },
            stdin: ProcessStdin::Null,
            capture_limit_bytes: MAX_PROCESS_CAPTURE_BYTES,
            timeout: Duration::from_millis(arguments.timeout_ms),
            requested_network: if host_access {
                ProcessNetworkPolicy::Host
            } else {
                arguments.requested_network
            },
            requested_filesystem: if host_access {
                ProcessFilesystemScope::None
            } else {
                arguments.requested_filesystem
            },
        };
        if host_access {
            self.workspace.execute_process_with_sources(
                &process_intent,
                ProcessSandboxLevel::Guarded,
                &self.cancellation,
                &sources,
                move |chunk| process_output(chunk),
            )
        } else {
            self.workspace.execute_process_with_sources(
                &process_intent,
                ProcessSandboxLevel::Strong,
                &self.cancellation,
                &sources,
                move |chunk| process_output(chunk),
            )
        }
        .map_err(Into::into)
    }

    fn selected_workspace_roots(
        &self,
        selected_ids: &[WorkspaceId],
    ) -> Result<Vec<&ManagedWorkspace>, BuiltinToolError> {
        selected_ids
            .iter()
            .map(|workspace_id| {
                resolve_workspace(self.workspace, self.linked_workspace, workspace_id).ok_or_else(
                    || {
                        BuiltinToolError::InvalidArguments(
                            "process selected an unbound Workspace".to_owned(),
                        )
                    },
                )
            })
            .collect()
    }
}

fn search_read_error(error: io::Error) -> WorkspaceFsError {
    // The scanner already observed the entire excerpt before the positional read.
    if error.kind() == io::ErrorKind::UnexpectedEof {
        return WorkspaceFsError::ExpectedBaseConflict;
    }
    WorkspaceFsError::Io {
        operation: "read Workspace discovery file",
        errno: error.raw_os_error().unwrap_or(-1),
    }
}

fn search_failure_kind(error: &WorkspaceFsError, continuing: bool) -> Option<&'static str> {
    match workspace_failure_kind(error) {
        Some("changed_during_read") => Some("version_changed"),
        Some("not_found" | "not_directory") if continuing => Some("version_changed"),
        kind => kind,
    }
}

fn search_discovery_file(
    path: &Path,
    file: &std::fs::File,
    matcher: &SearchMatcher,
    on_record: &mut impl FnMut(usize, &[u8]),
    cancellation: &ProcessCancellation,
    scan: &mut SearchScan,
) -> io::Result<SearchFileStatus> {
    let mut reader = BufReader::with_capacity(8 * 1024, file);
    if cancellation.is_cancelled() {
        return Ok(SearchFileStatus::Cancelled);
    }
    if reader.fill_buf()?.contains(&0) {
        return Ok(SearchFileStatus::Binary);
    }
    let mut line = Vec::new();
    let mut start = 0u64;
    let mut file_affected = false;
    for line_number in 1.. {
        match read_discovery_line(
            &mut reader,
            &mut line,
            matcher,
            scan.source_digest.is_some(),
            cancellation,
        )? {
            DiscoveryLineStatus::Eof => break,
            DiscoveryLineStatus::Complete { terminated } => {
                if matcher.regex.is_match(&line) {
                    scan.record_match(path, line_number, &line, terminated);
                    if !scan.omissions_only {
                        on_record(line_number, &line);
                    }
                }
                start += line.len() as u64 + u64::from(terminated);
            }
            DiscoveryLineStatus::Long {
                len,
                terminated,
                match_at,
                digest,
            } => {
                if matcher.literal_len.is_none() {
                    scan.record(path, line_number, !file_affected);
                    file_affected = true;
                    if scan.omissions_only {
                        on_record(line_number, &[]);
                    }
                } else if let Some(match_at) = match_at {
                    let hit = LongMatch::read(file, line_number, start, len, match_at)?;
                    scan.record_long_match(path, &hit);
                    if !scan.omissions_only {
                        let mut excerpt =
                            format!("[excerpt at byte {}] ", hit.byte_offset).into_bytes();
                        excerpt.extend_from_slice(&hit.preview);
                        on_record(line_number, &excerpt);
                    }
                }
                if (matcher.literal_len.is_none() || match_at.is_some())
                    && let (Some(source), Some(digest)) = (&mut scan.source_digest, digest)
                {
                    source.update(digest);
                    source.update([u8::from(terminated)]);
                }
                start += len + u64::from(terminated);
            }
            DiscoveryLineStatus::Binary => return Ok(SearchFileStatus::Binary),
            DiscoveryLineStatus::Cancelled => return Ok(SearchFileStatus::Cancelled),
        }
    }
    Ok(SearchFileStatus::Text)
}

fn discovery_candidate<'a>(path: &'a Path, base: Option<&Path>) -> &'a Path {
    match base {
        Some(base) if path == base => path.file_name().map_or(path, Path::new),
        Some(base) => path
            .strip_prefix(base)
            .expect("anchored discovery path is beneath its requested directory"),
        None => path,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchFileStatus {
    Text,
    Binary,
    Cancelled,
}

#[derive(Debug, Default)]
struct SearchScan {
    omissions_only: bool,
    long_matches: usize,
    first_long_match: Option<serde_json::Value>,
    overlong_lines: usize,
    files_affected: usize,
    locations: Vec<String>,
    location_bytes: usize,
    // Paged scans bind every match and every coverage omission, including unlisted ones.
    source_digest: Option<Sha256>,
}

impl SearchScan {
    fn new(track_source: bool) -> Self {
        Self {
            source_digest: track_source.then(Sha256::new),
            ..Self::default()
        }
    }

    fn record(&mut self, path: &Path, line_number: usize, first_in_file: bool) {
        if let Some(hasher) = &mut self.source_digest {
            hasher.update([0]);
            hash_digest_field(hasher, path.as_os_str().as_encoded_bytes());
            hasher.update((line_number as u64).to_be_bytes());
        }
        self.overlong_lines += 1;
        if first_in_file {
            self.files_affected += 1;
        }
        if self.locations.len() < MAX_DISCOVERY_OMITTED_LINES {
            let location = format!(
                "omitted_line: {}:{line_number}\n",
                discovery_path_text(path)
            );
            if location.len() <= MAX_DISCOVERY_OMITTED_LINE_BYTES - self.location_bytes {
                self.location_bytes += location.len();
                self.locations.push(location);
            }
        }
    }

    fn record_match(&mut self, path: &Path, line_number: usize, line: &[u8], terminated: bool) {
        if let Some(hasher) = &mut self.source_digest {
            // Keep the raw line even for locations-only output and lossy UTF-8 rendering.
            hasher.update([1]);
            hash_digest_field(hasher, path.as_os_str().as_encoded_bytes());
            hasher.update((line_number as u64).to_be_bytes());
            hash_digest_field(hasher, line);
            hasher.update([u8::from(terminated)]);
        }
    }

    fn record_long_match(&mut self, path: &Path, hit: &LongMatch) {
        if let Some(source) = &mut self.source_digest {
            source.update([3]);
            hash_digest_field(source, path.as_os_str().as_encoded_bytes());
            source.update((hit.line as u64).to_be_bytes());
            source.update(hit.match_byte.to_be_bytes());
        }
        self.long_matches += 1;
        if self.long_matches == 1 && !self.omissions_only {
            self.first_long_match = Some(serde_json::json!({
                "path": path.to_str(),
                "line": hit.line,
                "match_byte": hit.match_byte,
                "byte_offset": hit.byte_offset,
            }));
        }
    }

    fn record_binary(&mut self, path: &Path) {
        if let Some(hasher) = &mut self.source_digest {
            hasher.update([2]);
            hash_digest_field(hasher, path.as_os_str().as_encoded_bytes());
        }
    }

    fn render(&self) -> String {
        let mut summary = String::new();
        if self.omissions_only {
            summary.push_str("results_kind: omitted_lines\n");
        }
        if let Some(hit) = &self.first_long_match {
            writeln!(
                summary,
                "long_line_matches: {}\nfirst_long_match: {hit}",
                self.long_matches
            )
            .unwrap();
        }
        if self.overlong_lines == 0 {
            return summary;
        }
        let unlisted = self.overlong_lines - self.locations.len();
        if !self.omissions_only {
            summary.push_str("omission_hint: use omissions_only=true with byte_offset=0 to list every skipped line\n");
        }
        writeln!(
            summary,
            "overlong_lines_skipped: {}\noverlong_line_files_affected: {}\nmaximum_line_bytes: {MAX_DISCOVERY_LINE_BYTES}\nomitted_lines_unlisted: {unlisted}",
            self.overlong_lines, self.files_affected,
        ).unwrap();
        for location in &self.locations {
            summary.push_str(location);
        }
        summary
    }
}

fn emit_search_record(
    path: &Path,
    line_number: usize,
    line: &[u8],
    locations_only: bool,
    capture: &mut HeadTailCapture,
    process_output: &Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
) {
    let record = search_record(path, line_number, line, locations_only);
    capture.push(&record);
    process_output(ProcessOutputChunk {
        stream: codepursuit_platform::ProcessOutputStream::Stdout,
        bytes: record,
    });
}

fn search_record(path: &Path, line_number: usize, line: &[u8], locations_only: bool) -> Vec<u8> {
    let path = discovery_path_text(path);
    let content_len = if locations_only { 0 } else { line.len() };
    let mut record = Vec::with_capacity(path.len().saturating_add(content_len).saturating_add(32));
    record.extend_from_slice(path.as_bytes());
    record.push(b':');
    record.extend_from_slice(line_number.to_string().as_bytes());
    if !locations_only {
        record.push(b':');
        record.extend_from_slice(line);
    }
    record.push(b'\n');
    record
}

fn search_result_version(
    reader: &ManagedWorkspace,
    reference: Option<&ReferenceDirectory>,
    arguments: &NormalizedSearchArguments,
    operation: &str,
    omissions: &SearchScan,
    window: &DiffWindow,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"codepursuit-search-version-v1\0");
    hash_digest_field(&mut hasher, operation.as_bytes());
    hash_digest_field(
        &mut hasher,
        reader.binding().workspace_id().as_str().as_bytes(),
    );
    hash_digest_field(&mut hasher, reader.binding().root_identity().as_bytes());
    if let Some(reference) = reference {
        hash_reference_directory_scope(&mut hasher, reference);
    }
    hash_digest_field(
        &mut hasher,
        arguments
            .path
            .as_ref()
            .map_or(".", WorkspaceRelativePathV1::as_str)
            .as_bytes(),
    );
    match arguments.include.as_deref() {
        Some(include) => {
            hasher.update([1]);
            hash_digest_field(&mut hasher, include.as_bytes());
        }
        None => hasher.update([0]),
    }
    hash_digest_field(&mut hasher, arguments.pattern.as_bytes());
    hasher.update([
        u8::from(arguments.locations_only),
        u8::from(arguments.omissions_only),
    ]);
    if let Some(hit) = &omissions.first_long_match {
        hash_digest_field(&mut hasher, hit.to_string().as_bytes());
    }
    let source_digest = omissions
        .source_digest
        .as_ref()
        .expect("paged search tracks matching sources")
        .clone()
        .finalize();
    hash_digest_field(&mut hasher, &source_digest);
    hash_digest_field(&mut hasher, &window.raw_digest);
    format!("sha256:{:x}", hasher.finalize())
}

fn cancelled_search_page(
    details: &str,
    operation: &str,
    window: &DiffWindow,
    binary_files_skipped: usize,
    omissions: &SearchScan,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let omission_summary = omissions.render();
    let result = ToolResult::text(
        format!(
            "{details}operation: {operation}\noperation_access: read_only\nscan_complete: false\n{omission_summary}binary_files_detected: {binary_files_skipped}\noutput_truncated: {}\noutput_omitted_bytes: {}\n\nresults:\n",
            window.size_bytes != 0,
            window.size_bytes,
        ),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Cancelled,
        result,
    })
}

fn render_search_page(
    details: &str,
    operation: &str,
    version: &str,
    offset: u64,
    window: &DiffWindow,
    binary_files_skipped: usize,
    omissions: &SearchScan,
) -> Option<String> {
    let omission_summary = omissions.render();
    let scan_complete = omissions.overlong_lines == 0;
    render_window_within_budget(offset, window, |page| {
        let next = offset + page.len() as u64;
        let omitted = window.size_bytes - page.len() as u64;
        let eof = next == window.size_bytes;
        let continuation = if eof {
            String::new()
        } else {
            format!("\nnext_byte: {next}")
        };
        format!(
            "{details}operation: {operation}\noperation_access: read_only\nscan_complete: {scan_complete}\n{omission_summary}binary_files_detected: {binary_files_skipped}\noutput_truncated: {}\noutput_omitted_bytes: {omitted}\nsearch_version: {version}\nbyte_offset: {offset}\nreturned_bytes: {}\nsize_bytes: {}\neof: {eof}{continuation}\n\nresults:\n{page}",
            omitted != 0,
            page.len(),
            window.size_bytes,
        )
    })
}

pub(crate) fn render_captured_stream(stream: &CapturedProcessStream) -> String {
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

fn write_git_diff_source(details: &mut String, attempt_id: &str, effect_id: &str) {
    let attempt = serde_json::to_string(attempt_id).expect("a string is valid JSON");
    let effect = serde_json::to_string(effect_id).expect("a string is valid JSON");
    writeln!(details, "source_attempt_id: {attempt}").expect("writing to a string succeeds");
    writeln!(details, "source_effect_id: {effect}").expect("writing to a string succeeds");
}

fn git_diff_snapshot_id(attempt_id: &str, effect_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"codepursuit-git-diff-snapshot-v1\0");
    hash_digest_field(&mut hasher, attempt_id.as_bytes());
    hash_digest_field(&mut hasher, effect_id.as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn cancelled_git_diff(
    arguments: &NormalizedGitDiffArguments,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let mut execution = workspace_failure(
        Some(&arguments.workspace_id),
        arguments.path.as_ref(),
        "cancelled",
    )?;
    execution.outcome = EffectOutcome::Cancelled;
    Ok(execution)
}

fn render_git_diff_page(
    details: &str,
    version: &str,
    offset: u64,
    window: &DiffWindow,
    stderr: &CapturedProcessStream,
) -> Option<String> {
    let stderr_text = render_captured_stream(stderr);
    render_window_within_budget(offset, window, |page| {
        let next = offset + page.len() as u64;
        let omitted = window.size_bytes - page.len() as u64;
        let continuation = if next == window.size_bytes {
            "eof: true".to_owned()
        } else {
            format!("next_byte: {next}")
        };
        format!(
            "{details}operation: {GIT_DIFF_OPERATION}\noperation_access: read_only\ntermination: exited\nexit_code: Some(0)\nstdout_capture_end: eof\nstderr_capture_end: eof\nstdout_truncated: {}\nstdout_omitted_bytes: {omitted}\nstderr_truncated: {}\nstderr_omitted_bytes: {}\ndiff_version: {version}\nbyte_offset: {offset}\nreturned_bytes: {}\nsize_bytes: {}\nutf8_replacements: {}\n{continuation}\n\nstdout:\n{page}\n\nstderr:\n{stderr_text}",
            omitted != 0,
            stderr.was_truncated(),
            stderr.omitted_bytes(),
            page.len(),
            window.size_bytes,
            window.utf8_replacements,
        )
    })
}

fn render_window_within_budget(
    offset: u64,
    window: &DiffWindow,
    mut render: impl FnMut(&str) -> String,
) -> Option<String> {
    // Rebuild the caller's metadata whenever the UTF-8 window must shrink.
    let mut page_end = window.text.len();
    loop {
        let page = &window.text[..page_end];
        let text = render(page);
        if text.len() <= MAX_TOOL_RESULT_BYTES {
            return if page.is_empty() && offset < window.size_bytes {
                None
            } else {
                Some(text)
            };
        }
        if page_end == 0 {
            return None;
        }
        page_end = page_end.saturating_sub(text.len() - MAX_TOOL_RESULT_BYTES);
        while !window.text.is_char_boundary(page_end) {
            page_end -= 1;
        }
    }
}

fn discovery_path_text(path: &Path) -> std::borrow::Cow<'_, str> {
    match path.to_str() {
        Some(text) if !text.chars().any(char::is_control) => text.into(),
        _ => format!("{path:?}").into(),
    }
}

fn discovery_glob_pattern(pattern: &str) -> String {
    if pattern.contains('/') {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    }
}

fn compile_glob_matcher(pattern: &str) -> Result<GlobMatcher, BuiltinToolError> {
    GlobBuilder::new(&discovery_glob_pattern(pattern))
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| {
            BuiltinToolError::InvalidArguments(format!(
                "workspace glob pattern is invalid: {error}"
            ))
        })
}

fn validate_search_pattern(pattern: &str) -> Result<(), BuiltinToolError> {
    Regex::new(pattern).map(|_| ()).map_err(|error| {
        BuiltinToolError::InvalidArguments(format!(
            "workspace.search pattern is not a valid Rust regular expression: {error}"
        ))
    })
}

fn invalid_git_glob(pattern: &str) -> bool {
    pattern.is_empty()
        || pattern.contains('\0')
        || pattern.starts_with('/')
        || pattern.split('/').any(|component| component == "..")
}

fn validate_task_id(task_id: &str) -> Result<(), BuiltinToolError> {
    if task_id.is_empty() || task_id.len() > 256 || task_id.contains('\0') {
        return Err(BuiltinToolError::InvalidArguments(
            "process task_id must be 1..256 bytes and contain no NUL".to_owned(),
        ));
    }
    Ok(())
}

fn render_discovery_stream(stream: &CapturedProcessStream) -> (String, usize) {
    if !stream.was_truncated() {
        return (
            String::from_utf8_lossy(stream.bytes()).into_owned(),
            stream.omitted_bytes(),
        );
    }

    let head = stream.head_bytes();
    let tail = stream.tail_bytes();
    let head_end = head
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |offset| offset + 1);
    let tail_start = tail
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(tail.len(), |offset| offset + 1);
    let omitted_bytes = stream.omitted_bytes() + (head.len() - head_end) + tail_start;
    let head = String::from_utf8_lossy(&head[..head_end]);
    let tail = String::from_utf8_lossy(&tail[tail_start..]);
    (
        format!("{head}... {omitted_bytes} bytes omitted ...\n{tail}"),
        omitted_bytes,
    )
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

impl EffectExecutor for BuiltinToolExecutor<'_> {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        let request = dispatch.request();
        let execution = self
            .execute_intent_with_attempt(request.intent(), Some(request.attempt_id()))
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            request.effect().effect_id().clone(),
            execution.outcome,
            execution.result,
        ))
    }

    fn cancel(
        &mut self,
        _request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        self.cancellation.cancel();
        Ok(EffectOutcome::OutcomeUnknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinToolExecution {
    outcome: EffectOutcome,
    result: ToolResult,
}

impl BuiltinToolExecution {
    pub fn outcome(&self) -> EffectOutcome {
        self.outcome
    }

    pub fn result(&self) -> &ToolResult {
        &self.result
    }
}

enum BuiltinOperation {
    Read(NormalizedReadArguments),
    List(NormalizedListArguments),
    Glob(NormalizedGlobArguments),
    Search(NormalizedSearchArguments),
    ReferenceRead(ReferenceDirectory, NormalizedReadArguments),
    ReferenceList(ReferenceDirectory, NormalizedListArguments),
    ReferenceGlob(ReferenceDirectory, NormalizedGlobArguments),
    ReferenceSearch(ReferenceDirectory, NormalizedSearchArguments),
    WebFetch(NormalizedWebFetchArguments),
    WebRead(web_source::Arguments),
    McpResultRead(mcp_result::Arguments),
    ProviderOutputRead(provider_output::Arguments),
    GitStatus(WorkspaceId),
    GitDiff(NormalizedGitDiffArguments),
    GitGlob(git_glob::Arguments),
    GitReadFile(git_read_file::Arguments),
    Process(NormalizedProcessArguments),
    Verification(NormalizedProcessArguments),
    OutputRead(NormalizedOutputReadArguments),
    TaskStatus(NormalizedTaskStatusArguments),
    TaskOutput(NormalizedTaskOutputArguments),
    TaskStop(NormalizedTaskStopArguments),
    TaskWrite(NormalizedTaskWriteArguments),
    TaskResize(NormalizedTaskResizeArguments),
    TaskPlan,
    GoalReport,
    UserAsk,
    SkillRead,
    Managed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedWebFetchArguments {
    url: String,
    select: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillReadArguments {
    name: String,
    relative_path: Option<String>,
    offset: u64,
    read_version: Option<String>,
}

impl SkillReadArguments {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn relative_path(&self) -> Option<&str> {
        self.relative_path.as_deref()
    }

    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }

    pub(crate) fn read_version(&self) -> Option<&str> {
        self.read_version.as_deref()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum WorkspaceImages {
    Disabled,
    MetadataOnly,
    Attach,
}

#[derive(Clone, Copy)]
enum ReadRange {
    Image,
    Metadata,
    Lines { start: usize, count: usize },
    Bytes { offset: u64, count: usize },
}

impl ReadRange {
    fn wire_fields(self) -> (Option<usize>, Option<usize>, Option<u64>, Option<usize>) {
        match self {
            Self::Image | Self::Metadata => (None, None, None, None),
            Self::Lines { start, count } => (Some(start), Some(count), None, None),
            Self::Bytes { offset, count } => (None, None, Some(offset), Some(count)),
        }
    }
}

struct NormalizedReadArguments {
    workspace_id: WorkspaceId,
    path: WorkspaceRelativePathV1,
    range: ReadRange,
    read_version: Option<String>,
}

struct NormalizedListArguments {
    workspace_id: WorkspaceId,
    path: Option<WorkspaceRelativePathV1>,
    cursor: Option<ListCursor>,
}

struct ListCursor {
    version: [u8; 32],
    after: String,
}

struct NormalizedGlobArguments {
    workspace_id: WorkspaceId,
    pattern: String,
    path: Option<WorkspaceRelativePathV1>,
}

struct NormalizedSearchArguments {
    workspace_id: WorkspaceId,
    pattern: String,
    path: Option<WorkspaceRelativePathV1>,
    include: Option<String>,
    locations_only: bool,
    omissions_only: bool,
    page: Option<SearchPageArguments>,
}

struct SearchPageArguments {
    byte_offset: u64,
    byte_count: usize,
    search_version: Option<String>,
}

struct NormalizedGitDiffArguments {
    workspace_id: WorkspaceId,
    staged: bool,
    path: Option<WorkspaceRelativePathV1>,
    base: Option<String>,
    head: Option<String>,
    merge_base: bool,
    byte_offset: u64,
    byte_count: usize,
    diff_version: Option<String>,
    snapshot: Option<GitDiffSnapshotMode>,
    snapshot_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum GitDiffSnapshotMode {
    Capture,
    Read,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedOutputReadArguments {
    attempt_id: ModelAttemptId,
    effect_id: EffectId,
    stream: ToolOutputStream,
    offset: u64,
    max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedProcessArguments {
    argv: Vec<String>,
    workspace_ids: Vec<WorkspaceId>,
    cwd_workspace_id: WorkspaceId,
    cwd: Option<WorkspaceRelativePathV1>,
    timeout_ms: u64,
    requested_filesystem: ProcessFilesystemScope,
    requested_network: ProcessNetworkPolicy,
    background: bool,
    yield_ms: u64,
    tty: bool,
    preview_port: Option<u16>,
    baseline_files: Option<Vec<NormalizedBaselineFile>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedBaselineFile {
    workspace_id: WorkspaceId,
    path: WorkspaceRelativePathV1,
}

impl NormalizedProcessArguments {
    fn requests_host_scope(&self) -> bool {
        self.requested_filesystem == ProcessFilesystemScope::None
            || self.requested_network == ProcessNetworkPolicy::Host
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTaskStatusArguments {
    task_id: String,
    wait_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTaskOutputArguments {
    task_id: String,
    stream: ToolOutputStream,
    offset: u64,
    max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTaskStopArguments {
    task_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTaskWriteArguments {
    task_id: String,
    chars: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTaskResizeArguments {
    task_id: String,
    rows: u16,
    cols: u16,
}

fn sandbox_label(level: ProcessSandboxLevel) -> &'static str {
    match level {
        ProcessSandboxLevel::Strong => "strong",
        ProcessSandboxLevel::Guarded => "guarded",
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReadArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_version: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    metadata_only: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    image: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReferenceReadArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    reference: String,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_version: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    metadata_only: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ListArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReferenceListArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    reference: String,
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GlobArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    pattern: String,
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReferenceGlobArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    reference: String,
    pattern: String,
    path: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProcessArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd_workspace_id: Option<String>,
    cwd: Option<String>,
    #[serde(default = "default_process_timeout_milliseconds")]
    timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filesystem_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_scope: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    background: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    yield_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    tty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview_port: Option<u16>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_baseline_files"
    )]
    baseline_files: Option<Vec<BaselineFileWire>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BaselineFileWire {
    workspace_id: String,
    path: String,
}

fn deserialize_baseline_files<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<BaselineFileWire>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<BaselineFileWire>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskStatusArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    task_id: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    wait_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskOutputArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    task_id: String,
    stream: ToolOutputStream,
    #[serde(default)]
    offset: u64,
    #[serde(default = "default_process_output_read_bytes")]
    max_bytes: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskStopArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    task_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskWriteArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    task_id: String,
    chars: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskResizeArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    task_id: String,
    rows: u16,
    cols: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OutputReadArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    attempt_id: String,
    effect_id: String,
    stream: ToolOutputStream,
    offset: u64,
    max_bytes: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SearchArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    pattern: String,
    path: Option<String>,
    include: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    locations_only: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    omissions_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_version: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReferenceSearchArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    reference: String,
    pattern: String,
    path: Option<String>,
    include: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    locations_only: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    omissions_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_version: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GitStatusArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GitDiffArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    staged: bool,
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    merge_base: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    empty_tree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diff_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<GitDiffSnapshotMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WriteArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_version: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PatchArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    edits: Vec<PatchEditWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    read_version: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MoveArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    source: String,
    destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    read_version: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PatchEditWire {
    old_text: String,
    new_text: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskPlanArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    explanation: Option<String>,
    steps: Vec<TaskPlanStepWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskPlanStepWire {
    description: String,
    status: TaskPlanStepStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TaskPlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UserAskArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    question: String,
    choices: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GoalReportArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    status: GoalReportStatus,
    reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum GoalReportStatus {
    Complete,
    Blocked,
}

pub(crate) struct UserQuestion {
    question: String,
    choices: Option<Vec<String>>,
}

impl UserQuestion {
    pub(crate) fn question(&self) -> &str {
        &self.question
    }

    pub(crate) fn choices(&self) -> Option<&[String]> {
        self.choices.as_deref()
    }
}

#[derive(Serialize)]
struct ListResult<'a> {
    schema_version: u16,
    workspace_id: &'a str,
    path: Option<&'a str>,
    entries: &'a [ListEntryResult<'a>],
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<&'a str>,
}

#[derive(Serialize)]
struct ReferenceListResult<'a> {
    schema_version: u16,
    reference: &'a str,
    path: &'a str,
    entries: &'a [ListEntryResult<'a>],
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<&'a str>,
}

#[derive(Serialize)]
struct WorkspaceFailureResult<'a> {
    schema_version: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
    path: Option<&'a str>,
    error: &'static str,
}

#[derive(Serialize)]
struct ReferenceFailureResult<'a> {
    schema_version: u16,
    reference: &'a str,
    path: &'a str,
    error: &'static str,
}

#[derive(Serialize)]
struct ListEntryResult<'a> {
    name: &'a str,
    kind: &'static str,
}

#[derive(Serialize)]
struct ProcessCaptureEnds {
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout_capture_end: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_capture_end: Option<&'static str>,
}

impl ProcessCaptureEnds {
    fn from_output(output: &ProcessOutput) -> Self {
        Self {
            stdout_capture_end: Some(output.stdout_capture_end().as_str()),
            stderr_capture_end: Some(output.stderr_capture_end().as_str()),
        }
    }

    fn not_started() -> Self {
        Self {
            stdout_capture_end: None,
            stderr_capture_end: None,
        }
    }
}

#[derive(Serialize)]
struct ProcessResult {
    schema_version: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd_workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    sandbox: &'static str,
    filesystem: &'static str,
    network: &'static str,
    mutation_coverage: &'static str,
    termination: &'static str,
    exit_code: Option<i32>,
    #[serde(flatten)]
    capture_ends: ProcessCaptureEnds,
    stdout: String,
    stdout_truncated: bool,
    stdout_omitted_bytes: usize,
    stderr: String,
    stderr_truncated: bool,
    stderr_omitted_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout_read: Option<OutputReadHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_read: Option<OutputReadHint>,
    stdout_artifact_unavailable: bool,
    stderr_artifact_unavailable: bool,
}

#[derive(Serialize)]
struct BackgroundProcessStartResult<'a> {
    schema_version: u16,
    operation: &'a str,
    task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd_workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    state: &'static str,
    ready: bool,
    sandbox: &'static str,
    filesystem: &'static str,
    network: &'static str,
    timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_mode: Option<&'static str>,
    mutation_coverage: &'static str,
    #[serde(skip_serializing_if = "is_false")]
    location_omitted: bool,
    #[serde(flatten)]
    observation: Option<InitialProcessObservation>,
}

#[derive(Serialize)]
struct InitialProcessObservation {
    complete: bool,
    exit_code: Option<i32>,
    stdout: String,
    stdout_omitted_bytes: usize,
    stderr: String,
    stderr_omitted_bytes: usize,
}

impl<'a> BackgroundProcessStartResult<'a> {
    fn new(operation: &'a str, task_id: &str, arguments: &NormalizedProcessArguments) -> Self {
        Self {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            operation,
            task_id: task_id.to_owned(),
            workspace_ids: Some(
                arguments
                    .workspace_ids
                    .iter()
                    .map(|id| id.as_str().to_owned())
                    .collect(),
            ),
            cwd_workspace_id: Some(arguments.cwd_workspace_id.as_str().to_owned()),
            cwd: Some(
                arguments
                    .cwd
                    .as_ref()
                    .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned()),
            ),
            state: "running",
            ready: true,
            sandbox: "strong",
            filesystem: "workspace_read_write",
            network: "denied",
            timeout_ms: arguments.timeout_ms,
            preview_port: arguments.preview_port,
            output_mode: process_output_mode(arguments.tty),
            mutation_coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE,
            location_omitted: false,
            observation: None,
        }
    }

    fn tool_result(&mut self) -> Result<ToolResult, BuiltinToolError> {
        let mut encoded = serialize_arguments(self)?;
        if encoded.len() > MAX_TOOL_RESULT_BYTES {
            self.workspace_ids = None;
            self.cwd_workspace_id = None;
            self.cwd = None;
            self.location_omitted = true;
            encoded = serialize_arguments(self)?;
        }
        ToolResult::json(
            encoded,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .map_err(Into::into)
    }
}

#[derive(Serialize)]
struct BackgroundProcessStatusResult {
    schema_version: u16,
    operation: &'static str,
    task_id: String,
    state: &'static str,
    ready: bool,
    complete: bool,
    exit_code: Option<i32>,
    stdout_truncated: bool,
    stdout_omitted_bytes: usize,
    stderr_truncated: bool,
    stderr_omitted_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_mode: Option<&'static str>,
}

#[derive(Serialize)]
struct BackgroundProcessOutputResult {
    schema_version: u16,
    operation: &'static str,
    task_id: String,
    stream: ToolOutputStream,
    offset: u64,
    stored_bytes: u64,
    head_bytes: u64,
    unavailable_bytes: u64,
    next_offset: Option<u64>,
    bytes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_mode: Option<&'static str>,
}

#[derive(Serialize)]
struct BackgroundProcessStopResult {
    schema_version: u16,
    operation: &'static str,
    task_id: String,
    state: &'static str,
    exit_code: Option<i32>,
    confirmed_reap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_mode: Option<&'static str>,
}

#[derive(Serialize)]
struct BackgroundProcessWriteResult {
    schema_version: u16,
    operation: &'static str,
    task_id: String,
    state: &'static str,
    bytes_written: usize,
    retry_safe: bool,
    detail: &'static str,
}

fn process_output_mode(terminal: bool) -> Option<&'static str> {
    terminal.then_some("combined_terminal")
}

fn task_state(
    termination: Option<ProcessTermination>,
    complete: bool,
) -> (&'static str, Option<i32>) {
    match termination {
        Some(ProcessTermination::Exited { code }) => ("exited", code),
        Some(ProcessTermination::TimedOut) => ("timed_out", None),
        Some(ProcessTermination::Cancelled) => ("cancelled", None),
        None if complete => ("outcome_unknown", None),
        None => ("running", None),
    }
}

fn background_process_launch_failure(
    operation: &str,
    task_id: &str,
    state: &'static str,
    error: &'static str,
    detail: &str,
    outcome: EffectOutcome,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": operation,
            "task_id": task_id,
            "state": state,
            "ready": false,
            "termination": if state == "cancelled" { "cancelled" } else { "not_started" },
            "exit_code": null,
            "sandbox": "strong",
            "filesystem": "workspace_read_write",
            "network": "denied",
            "error": error,
            "detail": detail,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution { outcome, result })
}

fn terminal_stream_metadata(terminal_json: Option<&str>, stream: &str) -> (bool, usize) {
    let Some(value) =
        terminal_json.and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
    else {
        return (false, 0);
    };
    let truncated = value
        .get(format!("{stream}_truncated"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let omitted = value
        .get(format!("{stream}_omitted_bytes"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or(0);
    (truncated, omitted)
}

fn task_output_error(error: &SqliteJournalError) -> (&'static str, String) {
    match error {
        SqliteJournalError::BackgroundTaskNotFound { .. } => {
            ("task_unavailable", error.to_string())
        }
        SqliteJournalError::BackgroundTaskOutputUnavailable { .. }
        | SqliteJournalError::BackgroundTaskOutputNotFound { .. }
        | SqliteJournalError::ToolOutputReferenceInvalid { .. }
        | SqliteJournalError::ToolOutputSensitive
        | SqliteJournalError::Cas { .. }
        | SqliteJournalError::CasStoreNotBound
        | SqliteJournalError::CasStoreIdentityMismatch => ("output_unavailable", error.to_string()),
        SqliteJournalError::ToolOutputRangeOutOfBounds { .. } => {
            ("range_out_of_bounds", error.to_string())
        }
        _ => ("output_unavailable", error.to_string()),
    }
}

fn task_output_failure(
    arguments: &NormalizedTaskOutputArguments,
    error: &'static str,
    detail: String,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": PROCESS_TASK_OUTPUT_OPERATION,
            "task_id": arguments.task_id,
            "stream": arguments.stream,
            "offset": arguments.offset,
            "error": error,
            "detail": detail,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn task_stop_failure(
    task_id: &str,
    state: &str,
    error: &'static str,
    detail: &str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": PROCESS_TASK_STOP_OPERATION,
            "task_id": task_id,
            "state": state,
            "error": error,
            "detail": detail,
            "confirmed_reap": false,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn task_write_failure(
    arguments: &NormalizedTaskWriteArguments,
    error: &'static str,
    detail: &str,
    outcome: EffectOutcome,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": PROCESS_TASK_WRITE_OPERATION,
            "task_id": arguments.task_id,
            "state": "failed",
            "error": error,
            "detail": detail,
            "bytes_written": 0,
            "retry_safe": false,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution { outcome, result })
}

fn task_resize_failure(
    arguments: &NormalizedTaskResizeArguments,
    error: &'static str,
    detail: &str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": PROCESS_TASK_RESIZE_OPERATION,
            "task_id": arguments.task_id,
            "rows": arguments.rows,
            "cols": arguments.cols,
            "state": "failed",
            "accepted": false,
            "error": error,
            "detail": detail,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn task_failure(
    operation: &'static str,
    task_id: &str,
    detail: &'static str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": operation,
            "task_id": task_id,
            "error": detail,
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

#[derive(Serialize)]
struct VerificationResult {
    schema_version: u16,
    operation: &'static str,
    basis: &'static str,
    conclusion: Option<VerificationConclusion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd_workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    sandbox: &'static str,
    filesystem: &'static str,
    network: &'static str,
    mutation_coverage: &'static str,
    termination: &'static str,
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    #[serde(flatten)]
    capture_ends: ProcessCaptureEnds,
    stdout: String,
    stdout_truncated: bool,
    stdout_omitted_bytes: usize,
    stderr: String,
    stderr_truncated: bool,
    stderr_omitted_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout_read: Option<OutputReadHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_read: Option<OutputReadHint>,
    stdout_artifact_unavailable: bool,
    stderr_artifact_unavailable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_versions: Option<Vec<VerificationFileVersions>>,
    #[serde(skip_serializing_if = "is_false")]
    location_omitted: bool,
    #[serde(skip_serializing_if = "is_false")]
    output_read_hints_omitted: bool,
}

impl VerificationResult {
    fn omit_location_if_oversized(&mut self, encoded: &mut String) -> Result<(), BuiltinToolError> {
        if encoded.len() > MAX_TOOL_RESULT_BYTES {
            // The location remains available in the bound normalized intent.
            self.workspace_ids = None;
            self.cwd_workspace_id = None;
            self.cwd = None;
            self.location_omitted = true;
            *encoded = serialize_arguments(self)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct VerificationFileVersions {
    pub(crate) before: VerificationFileObservation,
    pub(crate) after: VerificationFileObservation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum VerificationFileObservation {
    Version { read_version: String },
    Error { error: String },
}

pub(crate) fn observe_verification_file(
    workspace: &ManagedWorkspace,
    path: &WorkspaceRelativePathV1,
) -> VerificationFileObservation {
    match workspace.read_file_metadata(path) {
        Ok(metadata) => VerificationFileObservation::Version {
            read_version: metadata.read_version().to_owned(),
        },
        Err(error) => VerificationFileObservation::Error {
            error: workspace_failure_kind(&error)
                .map_or_else(|| error.to_string(), |kind| format!("{kind}: {error}")),
        },
    }
}

#[derive(Serialize)]
struct OutputReadHint {
    operation: &'static str,
    attempt_id: String,
    effect_id: String,
    stream: ToolOutputStream,
    offset: u64,
    max_bytes: u32,
}

impl OutputReadHint {
    fn new(attempt_id: &ModelAttemptId, effect_id: &str, stream: ToolOutputStream) -> Self {
        Self {
            operation: PROCESS_OUTPUT_READ_OPERATION,
            attempt_id: attempt_id.as_str().to_owned(),
            effect_id: effect_id.to_owned(),
            stream,
            offset: 0,
            max_bytes: DEFAULT_PROCESS_OUTPUT_READ_BYTES,
        }
    }
}

#[derive(Serialize)]
struct OutputReadResult {
    schema_version: u16,
    operation: &'static str,
    attempt_id: String,
    effect_id: String,
    stream: ToolOutputStream,
    offset: u64,
    stored_bytes: u64,
    head_bytes: u64,
    unavailable_bytes: u64,
    next_offset: Option<u64>,
    bytes: String,
}

impl OutputReadResult {
    fn from_page(arguments: &NormalizedOutputReadArguments, page: ToolOutputPage) -> Self {
        Self {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            operation: PROCESS_OUTPUT_READ_OPERATION,
            attempt_id: arguments.attempt_id.as_str().to_owned(),
            effect_id: arguments.effect_id.as_str().to_owned(),
            stream: arguments.stream,
            offset: page.offset,
            stored_bytes: page.stored_bytes,
            head_bytes: page.head_bytes,
            unavailable_bytes: page.unavailable_bytes,
            next_offset: page.next_offset,
            bytes: String::from_utf8_lossy(&page.bytes).into_owned(),
        }
    }
}

#[derive(Serialize)]
struct OutputReadFailure {
    schema_version: u16,
    operation: &'static str,
    attempt_id: String,
    effect_id: String,
    stream: ToolOutputStream,
    offset: u64,
    error: &'static str,
    detail: String,
}

fn output_read_failure(
    arguments: &NormalizedOutputReadArguments,
    detail: &str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::to_string(&OutputReadFailure {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            operation: PROCESS_OUTPUT_READ_OPERATION,
            attempt_id: arguments.attempt_id.as_str().to_owned(),
            effect_id: arguments.effect_id.as_str().to_owned(),
            stream: arguments.stream,
            offset: arguments.offset,
            error: "output_unavailable",
            detail: detail.to_owned(),
        })
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn workspace_failure(
    workspace_id: Option<&codepursuit_protocol::WorkspaceId>,
    path: Option<&WorkspaceRelativePathV1>,
    error: &'static str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::to_string(&WorkspaceFailureResult {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            workspace_id: workspace_id.map(WorkspaceId::as_str),
            path: path.map(WorkspaceRelativePathV1::as_str),
            error,
        })
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn reference_failure(
    reference: &ReferenceDirectory,
    path: Option<&WorkspaceRelativePathV1>,
    error: &'static str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let result = ToolResult::json(
        serde_json::to_string(&ReferenceFailureResult {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            reference: reference.id(),
            path: path.map_or(".", WorkspaceRelativePathV1::as_str),
            error,
        })
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn scoped_read_failure(
    workspace_id: &WorkspaceId,
    reference: Option<&ReferenceDirectory>,
    path: &WorkspaceRelativePathV1,
    error: &'static str,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    match reference {
        Some(reference) => reference_failure(reference, Some(path), error),
        None => workspace_failure(Some(workspace_id), Some(path), error),
    }
}

fn scoped_read_version(
    reference: Option<&ReferenceDirectory>,
    path: &WorkspaceRelativePathV1,
    read_version: &str,
) -> String {
    reference.map_or_else(
        || read_version.to_owned(),
        |reference| reference_content_version(reference, path, read_version),
    )
}

fn scoped_read_details(
    reader: &ManagedWorkspace,
    reference: Option<&ReferenceDirectory>,
    path: &WorkspaceRelativePathV1,
    version: &str,
) -> String {
    reference.map_or_else(
        || {
            format!(
                "workspace_id: {}\npath: {}\nread_version: {version}",
                reader.binding().workspace_id().as_str(),
                path.as_str(),
            )
        },
        |reference| {
            format!(
                "reference: {}\npath: {}\ncontent_version: {version}",
                reference.id(),
                path.as_str(),
            )
        },
    )
}

fn pre_execution_process_failure(
    error: BuiltinToolError,
    sandbox: ProcessSandboxLevel,
    workspace_ids: &[WorkspaceId],
    cwd_workspace_id: &WorkspaceId,
    cwd: Option<&WorkspaceRelativePathV1>,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let BuiltinToolError::Process(ProcessExecutionError::Workspace(workspace_error)) = &error
    else {
        return Err(error);
    };
    if workspace_failure_kind(workspace_error).is_none() {
        return Err(error);
    }
    let result = ToolResult::json(
        serde_json::to_string(&ProcessResult {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            workspace_ids: Some(
                workspace_ids
                    .iter()
                    .map(|workspace_id| workspace_id.as_str().to_owned())
                    .collect(),
            ),
            cwd_workspace_id: Some(cwd_workspace_id.as_str().to_owned()),
            cwd: Some(cwd.map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned())),
            sandbox: sandbox_label(sandbox),
            filesystem: if sandbox == ProcessSandboxLevel::Guarded {
                "host"
            } else {
                "workspace_read_write"
            },
            network: if sandbox == ProcessSandboxLevel::Guarded {
                "host"
            } else {
                "denied"
            },
            mutation_coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE,
            termination: "not_started",
            exit_code: None,
            capture_ends: ProcessCaptureEnds::not_started(),
            stdout: String::new(),
            stdout_truncated: false,
            stdout_omitted_bytes: 0,
            stderr: error.to_string(),
            stderr_truncated: false,
            stderr_omitted_bytes: 0,
            stdout_read: None,
            stderr_read: None,
            stdout_artifact_unavailable: false,
            stderr_artifact_unavailable: false,
        })
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn pre_execution_verification_failure(
    error: BuiltinToolError,
    sandbox: ProcessSandboxLevel,
    workspace_ids: &[WorkspaceId],
    cwd_workspace_id: &WorkspaceId,
    cwd: Option<&WorkspaceRelativePathV1>,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let outcome = match &error {
        BuiltinToolError::Process(ProcessExecutionError::CancelledBeforeStart) => {
            EffectOutcome::Cancelled
        }
        BuiltinToolError::Process(ProcessExecutionError::Workspace(workspace_error))
            if workspace_failure_kind(workspace_error).is_some() =>
        {
            EffectOutcome::Failed
        }
        _ => return Err(error),
    };
    let mut verification = VerificationResult {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        operation: VERIFICATION_RUN_OPERATION,
        basis: "preflight",
        conclusion: None,
        workspace_ids: Some(
            workspace_ids
                .iter()
                .map(|workspace_id| workspace_id.as_str().to_owned())
                .collect(),
        ),
        cwd_workspace_id: Some(cwd_workspace_id.as_str().to_owned()),
        cwd: Some(cwd.map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned())),
        sandbox: sandbox_label(sandbox),
        filesystem: if sandbox == ProcessSandboxLevel::Guarded {
            "host"
        } else {
            "workspace_read_write"
        },
        network: if sandbox == ProcessSandboxLevel::Guarded {
            "host"
        } else {
            "denied"
        },
        mutation_coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE,
        termination: "not_started",
        exit_code: None,
        elapsed_ms: None,
        capture_ends: ProcessCaptureEnds::not_started(),
        stdout: String::new(),
        stdout_truncated: false,
        stdout_omitted_bytes: 0,
        stderr: error.to_string(),
        stderr_truncated: false,
        stderr_omitted_bytes: 0,
        stdout_read: None,
        stderr_read: None,
        stdout_artifact_unavailable: false,
        stderr_artifact_unavailable: false,
        file_versions: None,
        location_omitted: false,
        output_read_hints_omitted: false,
    };
    let mut encoded = serialize_arguments(&verification)?;
    verification.omit_location_if_oversized(&mut encoded)?;
    let result = ToolResult::json(
        encoded,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )?;
    Ok(BuiltinToolExecution { outcome, result })
}

fn workspace_failure_kind(error: &WorkspaceFsError) -> Option<&'static str> {
    match error {
        WorkspaceFsError::Io { errno, .. } => match io::Error::from_raw_os_error(*errno).kind() {
            io::ErrorKind::NotFound => Some("not_found"),
            io::ErrorKind::NotADirectory => Some("not_directory"),
            io::ErrorKind::PermissionDenied => Some("permission_denied"),
            io::ErrorKind::IsADirectory => Some("is_directory"),
            _ => None,
        },
        WorkspaceFsError::UnsafeFileType => Some("not_regular_file"),
        WorkspaceFsError::FileTooLarge => Some("file_too_large"),
        WorkspaceFsError::HardlinkTargetDisallowed => Some("hardlink_disallowed"),
        WorkspaceFsError::UnsafeOwnershipOrPermissions => Some("permission_denied"),
        WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        | WorkspaceFsError::CrossDevice
        | WorkspaceFsError::GitMetadataDisallowed => Some("path_disallowed"),
        WorkspaceFsError::ExpectedBaseConflict => Some("changed_during_read"),
        WorkspaceFsError::UnsupportedPlatform
        | WorkspaceFsError::RequiredPrimitiveUnavailable
        | WorkspaceFsError::WorkspaceBindingMismatch
        | WorkspaceFsError::WorkspaceRootChanged
        | WorkspaceFsError::ParentNamespaceChanged
        | WorkspaceFsError::AuxiliaryNameCollision
        | WorkspaceFsError::ProposedContentCorrupt
        | WorkspaceFsError::AtomicPublicationOutcomeUnknown
        | WorkspaceFsError::DirectoryDurabilityUnknown
        | WorkspaceFsError::RecoveryRequired => None,
    }
}

pub(crate) fn runtime_planning_error(error: BuiltinToolError) -> RuntimePortError {
    let kind = match &error {
        BuiltinToolError::UnsupportedOperation(_)
        | BuiltinToolError::UnsupportedSchema { .. }
        | BuiltinToolError::InvalidArguments(_)
        | BuiltinToolError::ManagedBaseChanged
        | BuiltinToolError::NonUtf8WorkspaceText { .. }
        | BuiltinToolError::NonUtf8DirectoryEntry { .. } => {
            RuntimePortErrorKind::ToolPlanningRejected
        }
        BuiltinToolError::Workspace(error) if workspace_failure_kind(error).is_some() => {
            RuntimePortErrorKind::ToolPlanningRejected
        }
        _ => RuntimePortErrorKind::Other,
    };
    RuntimePortError::with_kind(kind, error.to_string())
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum VerificationConclusion {
    Passed,
    Failed,
}

pub(crate) fn workspace_read_path(
    intent: &ToolIntent,
    expected_workspace_id: &WorkspaceId,
) -> Option<WorkspaceRelativePathV1> {
    if intent.normalized_operation() != WORKSPACE_READ_OPERATION {
        return None;
    }
    let arguments: ReadArgumentsWire = serde_json::from_str(intent.normalized_arguments())
        .expect("recorded workspace.read arguments are canonical");
    let workspace_id = arguments
        .workspace_id
        .as_deref()
        .expect("recorded workspace.read workspace_id is canonical");
    if workspace_id != expected_workspace_id.as_str() {
        return None;
    }
    Some(
        WorkspaceRelativePathV1::new(arguments.path)
            .expect("recorded workspace.read path is canonical"),
    )
}

pub(crate) fn process_requests_host_scope(intent: &ToolIntent) -> bool {
    if !matches!(
        intent.normalized_operation(),
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
    ) {
        return false;
    }
    let arguments: ProcessArgumentsWire = serde_json::from_str(intent.normalized_arguments())
        .expect("recorded process arguments are canonical");
    arguments.filesystem_scope.as_deref() == Some("host")
        || arguments.network_scope.as_deref() == Some("host")
}

pub(crate) fn isolated_coding_process_scope_is_valid(
    intent: &ToolIntent,
    workspace_id: &WorkspaceId,
) -> bool {
    if !matches!(
        intent.normalized_operation(),
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
    ) {
        return true;
    }
    let Ok(arguments) = serde_json::from_str::<ProcessArgumentsWire>(intent.normalized_arguments())
    else {
        return false;
    };
    let selected = arguments.workspace_ids.as_deref();
    let only_child = selected.is_some_and(|ids| ids.len() == 1 && ids[0] == workspace_id.as_str());
    let workspace_resources_match = intent.resources().iter().all(|resource| {
        parse_workspace_resource(resource).is_none_or(|(id, _, _)| id == workspace_id.as_str())
    });
    let scope_resources = intent
        .resources()
        .iter()
        .filter(|resource| resource.starts_with("process_scope:"))
        .collect::<Vec<_>>();
    let root_resources = intent
        .resources()
        .iter()
        .filter(|resource| resource.starts_with("coding_child_root:sha256:"))
        .count();
    intent.principal().kind() == ToolPrincipalKind::Builtin
        && intent.principal().id() == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && intent.principal().workspace_id() == workspace_id
        && intent.egress_destinations().is_empty()
        && arguments.schema_version == BUILTIN_TOOL_SCHEMA_VERSION
        && only_child
        && arguments.cwd_workspace_id.as_deref() == Some(workspace_id.as_str())
        && arguments.filesystem_scope.as_deref() == Some("workspace")
        && arguments.network_scope.as_deref() == Some("denied")
        && !arguments.background
        && !arguments.tty
        && arguments.preview_port.is_none()
        && arguments.baseline_files.as_ref().is_none_or(|files| {
            files
                .iter()
                .all(|file| file.workspace_id == workspace_id.as_str())
        })
        && workspace_resources_match
        && intent
            .resources()
            .contains(&workspace_resource(workspace_id, ".", "read-write"))
        && scope_resources.len() == 1
        && scope_resources[0].as_str() == "process_scope:filesystem=workspace:network=denied"
        && root_resources == 1
}

fn build_isolated_coding_intent(
    workspace: &ManagedWorkspace,
    attempt_id: Option<&ModelAttemptId>,
    tool_call_id: ToolCallId,
    operation: &str,
    arguments: &str,
    references: &[ReferenceDirectory],
) -> Result<(ToolIntent, BuiltinOperation), BuiltinToolError> {
    let isolated_arguments;
    let arguments = if matches!(
        operation,
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
    ) {
        let mut wire: ProcessArgumentsWire = parse_arguments(arguments)?;
        if wire
            .filesystem_scope
            .as_deref()
            .is_some_and(|scope| scope != "workspace")
            || wire
                .network_scope
                .as_deref()
                .is_some_and(|scope| scope != "denied")
        {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} in an isolated coding child requires Workspace filesystem and denied network"
            )));
        }
        if wire.background || wire.yield_ms > 0 || wire.tty || wire.preview_port.is_some() {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} in an isolated coding child must run in the foreground"
            )));
        }
        wire.filesystem_scope = Some("workspace".to_owned());
        wire.network_scope = Some("denied".to_owned());
        isolated_arguments = serialize_arguments(&wire)?;
        isolated_arguments.as_str()
    } else {
        arguments
    };
    let (intent, operation) = build_intent_with_linked_workspace(
        (workspace, None),
        attempt_id,
        tool_call_id,
        operation,
        arguments,
        false,
        references,
    )?;
    if !matches!(
        &operation,
        BuiltinOperation::Process(_) | BuiltinOperation::Verification(_)
    ) {
        return Ok((intent, operation));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"codepursuit-isolated-coding-root-v1\0");
    hash_digest_field(
        &mut hasher,
        workspace.binding().workspace_id().as_str().as_bytes(),
    );
    hash_digest_field(&mut hasher, workspace.binding().root_identity().as_bytes());
    let mut resources = intent.resources().to_vec();
    resources.push(format!("coding_child_root:sha256:{:x}", hasher.finalize()));
    let bound_intent = ToolIntent::new(
        intent.tool_call_id().clone(),
        intent.principal().clone(),
        intent.normalized_operation(),
        intent.normalized_arguments(),
        resources,
        intent.egress_destinations().to_vec(),
        intent.effects().to_vec(),
    )
    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    Ok((bound_intent, operation))
}

fn normalize_read_range(
    operation: &str,
    line_start: Option<usize>,
    line_count: Option<usize>,
    byte_offset: Option<u64>,
    byte_count: Option<usize>,
    metadata_only: bool,
    has_version: bool,
) -> Result<ReadRange, BuiltinToolError> {
    if metadata_only {
        if line_start.is_some()
            || line_count.is_some()
            || byte_offset.is_some()
            || byte_count.is_some()
        {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} metadata_only cannot be combined with line or byte arguments"
            )));
        }
        return Ok(ReadRange::Metadata);
    }
    if let Some(offset) = byte_offset {
        if line_start.is_some() || line_count.is_some() {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} byte_offset cannot be combined with line_start or line_count"
            )));
        }
        let count = byte_count.unwrap_or(MAX_WORKSPACE_BYTE_READ_BYTES);
        if !(4..=MAX_WORKSPACE_BYTE_READ_BYTES).contains(&count) {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} byte_count must be between 4 and {MAX_WORKSPACE_BYTE_READ_BYTES}"
            )));
        }
        if offset > 0 && !has_version {
            let label = if operation == REFERENCE_READ_OPERATION {
                "content_version"
            } else {
                "read_version"
            };
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} {label} is required when continuing from a nonzero byte_offset"
            )));
        }
        return Ok(ReadRange::Bytes { offset, count });
    }
    if byte_count.is_some() {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} byte_count requires byte_offset"
        )));
    }
    let start = line_start.unwrap_or(1);
    let count = line_count.unwrap_or(DEFAULT_WORKSPACE_READ_LINES);
    if start == 0 {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} line_start must be at least 1"
        )));
    }
    if !(1..=MAX_WORKSPACE_READ_LINES).contains(&count) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} line_count must be between 1 and {MAX_WORKSPACE_READ_LINES}"
        )));
    }
    if operation == REFERENCE_READ_OPERATION && start > 1 && !has_version {
        return Err(BuiltinToolError::InvalidArguments(
            "reference.read content_version is required when continuing from a noninitial line"
                .to_owned(),
        ));
    }
    Ok(ReadRange::Lines { start, count })
}

fn build_intent_with_linked_workspace(
    workspaces: (&ManagedWorkspace, Option<&ManagedWorkspace>),
    attempt_id: Option<&ModelAttemptId>,
    tool_call_id: ToolCallId,
    operation: &str,
    arguments: &str,
    full_access: bool,
    references: &[ReferenceDirectory],
) -> Result<(ToolIntent, BuiltinOperation), BuiltinToolError> {
    let (workspace, linked_workspace) = workspaces;
    if matches!(
        operation,
        WORKSPACE_WRITE_OPERATION
            | WORKSPACE_PATCH_OPERATION
            | WORKSPACE_DELETE_OPERATION
            | WORKSPACE_MOVE_OPERATION
    ) {
        let attempt_id = attempt_id.ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "managed Workspace planning requires an attempt ID".to_owned(),
            )
        })?;
        let material = managed_mutation_material_with_linked_workspace(
            workspace,
            linked_workspace,
            attempt_id,
            &tool_call_id,
            operation,
            arguments,
        )?;
        let request = material.into_request(ToolIntentBindingV1::new(
            SessionId::new("builtin-planning-session").expect("fixed SessionId is non-empty"),
            TurnId::new("builtin-planning-turn").expect("fixed TurnId is non-empty"),
            attempt_id.clone(),
            tool_call_id,
            IntentDigest::new("builtin-planning-intent").expect("fixed IntentDigest is non-empty"),
            EffectId::new("builtin-planning-effect").expect("fixed EffectId is non-empty"),
        ))?;
        let intent = managed_intent(workspace.binding().workspace_id().clone(), request.record())?;
        return Ok((intent, BuiltinOperation::Managed));
    }

    let effect_id = builtin_effect_id(&tool_call_id)?;
    let principal = builtin_principal(workspace.binding().workspace_id().clone())?;
    let mut egress_destinations = Vec::new();
    let (normalized_arguments, resources, recovery, parsed) = match operation {
        WORKSPACE_READ_OPERATION => {
            let wire: ReadArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let workspace_id =
                selected_workspace_id(workspace, linked_workspace, wire.workspace_id, operation)?;
            let path = WorkspaceRelativePathV1::new(wire.path)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            validate_read_version(wire.read_version.as_deref())?;
            let range = if wire.image {
                if wire.metadata_only
                    || wire.line_start.is_some()
                    || wire.line_count.is_some()
                    || wire.byte_offset.is_some()
                    || wire.byte_count.is_some()
                {
                    return Err(BuiltinToolError::InvalidArguments(
                        "workspace.read image cannot be combined with metadata_only or line or byte arguments".to_owned(),
                    ));
                }
                ReadRange::Image
            } else {
                normalize_read_range(
                    operation,
                    wire.line_start,
                    wire.line_count,
                    wire.byte_offset,
                    wire.byte_count,
                    wire.metadata_only,
                    wire.read_version.is_some(),
                )?
            };
            let (line_start, line_count, byte_offset, byte_count) = range.wire_fields();
            let normalized = ReadArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                path: path.as_str().to_owned(),
                workspace_id: Some(workspace_id.as_str().to_owned()),
                line_start,
                line_count,
                byte_offset,
                byte_count,
                read_version: wire.read_version.clone(),
                metadata_only: wire.metadata_only,
                image: wire.image,
            };
            (
                serialize_arguments(&normalized)?,
                vec![workspace_resource(&workspace_id, path.as_str(), "read")],
                EffectRecovery::SafeRetry,
                BuiltinOperation::Read(NormalizedReadArguments {
                    workspace_id,
                    path,
                    range,
                    read_version: wire.read_version,
                }),
            )
        }
        WORKSPACE_LIST_OPERATION => {
            let wire: ListArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let cursor = wire.cursor.as_deref().map(decode_list_cursor).transpose()?;
            let workspace_id =
                selected_workspace_id(workspace, linked_workspace, wire.workspace_id, operation)?;
            let path = optional_workspace_path(wire.path)?;
            let normalized = ListArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                path: path.as_ref().map(|path| path.as_str().to_owned()),
                workspace_id: Some(workspace_id.as_str().to_owned()),
                cursor: wire.cursor,
            };
            let resource_path = path
                .as_ref()
                .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned());
            (
                serialize_arguments(&normalized)?,
                vec![workspace_resource(&workspace_id, &resource_path, "list")],
                EffectRecovery::SafeRetry,
                BuiltinOperation::List(NormalizedListArguments {
                    workspace_id,
                    path,
                    cursor,
                }),
            )
        }
        WORKSPACE_GLOB_OPERATION => {
            let wire: GlobArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let workspace_id =
                selected_workspace_id(workspace, linked_workspace, wire.workspace_id, operation)?;
            if invalid_git_glob(&wire.pattern) {
                return Err(BuiltinToolError::InvalidArguments(
                    "workspace.glob pattern must be non-empty, Workspace-relative, and contain no NUL"
                    .to_owned(),
                ));
            }
            compile_glob_matcher(&wire.pattern).map(|_| ())?;
            let path = optional_workspace_path(wire.path)?;
            let normalized = GlobArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                pattern: wire.pattern.clone(),
                path: path.as_ref().map(|path| path.as_str().to_owned()),
                workspace_id: Some(workspace_id.as_str().to_owned()),
            };
            let resource_path = path
                .as_ref()
                .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned());
            (
                serialize_arguments(&normalized)?,
                vec![workspace_resource(&workspace_id, &resource_path, "glob")],
                EffectRecovery::SafeRetry,
                BuiltinOperation::Glob(NormalizedGlobArguments {
                    workspace_id,
                    pattern: wire.pattern,
                    path,
                }),
            )
        }
        WORKSPACE_SEARCH_OPERATION => {
            let wire: SearchArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let workspace_id =
                selected_workspace_id(workspace, linked_workspace, wire.workspace_id, operation)?;
            if wire.pattern.is_empty() || wire.pattern.contains('\0') {
                return Err(BuiltinToolError::InvalidArguments(
                    "workspace.search pattern must be non-empty and contain no NUL".to_owned(),
                ));
            }
            if wire
                .include
                .as_ref()
                .is_some_and(|include| invalid_git_glob(include))
            {
                return Err(BuiltinToolError::InvalidArguments(
                    "workspace.search include must be non-empty, Workspace-relative, and contain no NUL"
                        .to_owned(),
                ));
            }
            validate_search_pattern(&wire.pattern)?;
            if let Some(include) = wire.include.as_deref() {
                compile_glob_matcher(include).map(|_| ())?;
            }
            let path = optional_workspace_path(wire.path)?;
            let normalized = SearchArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                pattern: wire.pattern.clone(),
                path: path.as_ref().map(|path| path.as_str().to_owned()),
                include: wire.include.clone(),
                workspace_id: Some(workspace_id.as_str().to_owned()),
                locations_only: wire.locations_only,
                omissions_only: wire.omissions_only,
                byte_offset: wire.byte_offset,
                byte_count: wire.byte_count,
                search_version: wire.search_version.clone(),
            };
            let resource_path = path
                .as_ref()
                .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned());
            (
                serialize_arguments(&normalized)?,
                vec![workspace_resource(&workspace_id, &resource_path, "search")],
                EffectRecovery::SafeRetry,
                BuiltinOperation::Search(NormalizedSearchArguments {
                    workspace_id,
                    pattern: wire.pattern,
                    path,
                    include: wire.include,
                    locations_only: wire.locations_only,
                    omissions_only: wire.omissions_only,
                    page: normalize_search_page(
                        operation,
                        wire.byte_offset,
                        wire.byte_count,
                        wire.search_version,
                    )?,
                }),
            )
        }
        REFERENCE_READ_OPERATION => {
            let wire: ReferenceReadArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let reference = reference_directory(references, &wire.reference)?;
            let path = WorkspaceRelativePathV1::new(wire.path)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            validate_reference_content_version(wire.content_version.as_deref())?;
            let range = normalize_read_range(
                operation,
                wire.line_start,
                wire.line_count,
                wire.byte_offset,
                wire.byte_count,
                wire.metadata_only,
                wire.content_version.is_some(),
            )?;
            let (line_start, line_count, byte_offset, byte_count) = range.wire_fields();
            let normalized = ReferenceReadArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                reference: wire.reference,
                path: path.as_str().to_owned(),
                line_start,
                line_count,
                byte_offset,
                byte_count,
                content_version: wire.content_version.clone(),
                metadata_only: wire.metadata_only,
            };
            (
                serialize_arguments(&normalized)?,
                vec![reference_resource(reference, Some(path.as_str()), "read")],
                EffectRecovery::SafeRetry,
                BuiltinOperation::ReferenceRead(
                    reference.clone(),
                    NormalizedReadArguments {
                        workspace_id: reference.reader().binding().workspace_id().clone(),
                        path,
                        range,
                        read_version: wire.content_version,
                    },
                ),
            )
        }
        REFERENCE_LIST_OPERATION => {
            let wire: ReferenceListArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let cursor = wire.cursor.as_deref().map(decode_list_cursor).transpose()?;
            let reference = reference_directory(references, &wire.reference)?;
            let path = optional_workspace_path(wire.path)?;
            let normalized = ReferenceListArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                reference: wire.reference,
                path: path.as_ref().map(|path| path.as_str().to_owned()),
                cursor: wire.cursor,
            };
            (
                serialize_arguments(&normalized)?,
                vec![reference_resource(
                    reference,
                    path.as_ref().map(WorkspaceRelativePathV1::as_str),
                    "list",
                )],
                EffectRecovery::SafeRetry,
                BuiltinOperation::ReferenceList(
                    reference.clone(),
                    NormalizedListArguments {
                        workspace_id: reference.reader().binding().workspace_id().clone(),
                        path,
                        cursor,
                    },
                ),
            )
        }
        REFERENCE_GLOB_OPERATION => {
            let wire: ReferenceGlobArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let reference = reference_directory(references, &wire.reference)?;
            if invalid_git_glob(&wire.pattern) {
                return Err(BuiltinToolError::InvalidArguments(
                    "reference.glob pattern must be non-empty, reference-relative, and contain no NUL"
                        .to_owned(),
                ));
            }
            compile_glob_matcher(&wire.pattern).map(|_| ())?;
            let path = optional_workspace_path(wire.path)?;
            let normalized = ReferenceGlobArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                reference: wire.reference,
                pattern: wire.pattern.clone(),
                path: path.as_ref().map(|path| path.as_str().to_owned()),
            };
            (
                serialize_arguments(&normalized)?,
                vec![reference_resource(
                    reference,
                    path.as_ref().map(WorkspaceRelativePathV1::as_str),
                    "glob",
                )],
                EffectRecovery::SafeRetry,
                BuiltinOperation::ReferenceGlob(
                    reference.clone(),
                    NormalizedGlobArguments {
                        workspace_id: reference.reader().binding().workspace_id().clone(),
                        pattern: wire.pattern,
                        path,
                    },
                ),
            )
        }
        REFERENCE_SEARCH_OPERATION => {
            let wire: ReferenceSearchArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let reference = reference_directory(references, &wire.reference)?;
            if wire.pattern.is_empty() || wire.pattern.contains('\0') {
                return Err(BuiltinToolError::InvalidArguments(
                    "reference.search pattern must be non-empty and contain no NUL".to_owned(),
                ));
            }
            if wire
                .include
                .as_ref()
                .is_some_and(|include| invalid_git_glob(include))
            {
                return Err(BuiltinToolError::InvalidArguments(
                    "reference.search include must be non-empty, reference-relative, and contain no NUL"
                        .to_owned(),
                ));
            }
            validate_search_pattern(&wire.pattern)?;
            if let Some(include) = wire.include.as_deref() {
                compile_glob_matcher(include).map(|_| ())?;
            }
            let path = optional_workspace_path(wire.path)?;
            let normalized = ReferenceSearchArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                reference: wire.reference,
                pattern: wire.pattern.clone(),
                path: path.as_ref().map(|path| path.as_str().to_owned()),
                include: wire.include.clone(),
                locations_only: wire.locations_only,
                omissions_only: wire.omissions_only,
                byte_offset: wire.byte_offset,
                byte_count: wire.byte_count,
                search_version: wire.search_version.clone(),
            };
            (
                serialize_arguments(&normalized)?,
                vec![reference_resource(
                    reference,
                    path.as_ref().map(WorkspaceRelativePathV1::as_str),
                    "search",
                )],
                EffectRecovery::SafeRetry,
                BuiltinOperation::ReferenceSearch(
                    reference.clone(),
                    NormalizedSearchArguments {
                        workspace_id: reference.reader().binding().workspace_id().clone(),
                        pattern: wire.pattern,
                        path,
                        include: wire.include,
                        locations_only: wire.locations_only,
                        omissions_only: wire.omissions_only,
                        page: normalize_search_page(
                            operation,
                            wire.byte_offset,
                            wire.byte_count,
                            wire.search_version,
                        )?,
                    },
                ),
            )
        }
        WEB_FETCH_OPERATION => {
            let wire: crate::web_fetch::WebFetchArguments = parse_arguments(arguments)?;
            let (normalized, url) = crate::web_fetch::normalize_arguments(wire)
                .map_err(BuiltinToolError::InvalidArguments)?;
            egress_destinations.push(url.origin.clone());
            (
                serialize_arguments(&normalized)?,
                vec![url.full.clone()],
                EffectRecovery::ManualRecovery,
                BuiltinOperation::WebFetch(NormalizedWebFetchArguments {
                    url: url.full,
                    select: normalized.select,
                }),
            )
        }
        WEB_READ_OPERATION => {
            let (normalized, resources, arguments) = web_source::normalize(arguments)?;
            (
                normalized,
                resources,
                EffectRecovery::SafeRetry,
                BuiltinOperation::WebRead(arguments),
            )
        }
        MCP_RESULT_READ_OPERATION => {
            let (normalized, resources, arguments) = mcp_result::normalize(arguments)?;
            (
                normalized,
                resources,
                EffectRecovery::SafeRetry,
                BuiltinOperation::McpResultRead(arguments),
            )
        }
        PROVIDER_OUTPUT_READ_OPERATION => {
            let (normalized, resources, arguments) = provider_output::normalize(arguments)?;
            (
                normalized,
                resources,
                EffectRecovery::SafeRetry,
                BuiltinOperation::ProviderOutputRead(arguments),
            )
        }
        GIT_STATUS_OPERATION => {
            let wire: GitStatusArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let workspace_id =
                selected_workspace_id(workspace, linked_workspace, wire.workspace_id, operation)?;
            let normalized = GitStatusArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                workspace_id: Some(workspace_id.as_str().to_owned()),
            };
            (
                serialize_arguments(&normalized)?,
                vec![
                    format!(
                        "git:{}:.:status",
                        workspace_id_resource_component(&workspace_id)
                    ),
                    workspace_resource(&workspace_id, ".", "read"),
                ],
                EffectRecovery::SafeRetry,
                BuiltinOperation::GitStatus(workspace_id),
            )
        }
        GIT_GLOB_OPERATION => git_glob::plan(workspace, linked_workspace, arguments)?,
        GIT_READ_FILE_OPERATION => git_read_file::plan(workspace, linked_workspace, arguments)?,
        GIT_DIFF_OPERATION => {
            let wire: GitDiffArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let workspace_id =
                selected_workspace_id(workspace, linked_workspace, wire.workspace_id, operation)?;
            let path = optional_workspace_path(wire.path)?;
            let base = match wire.base {
                Some(base) if base.is_empty() || base.contains('\0') => {
                    return Err(BuiltinToolError::InvalidArguments(
                        "git.diff base must be non-empty and contain no NUL".to_owned(),
                    ));
                }
                base => base,
            };
            if wire.staged && base.is_some() {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff base cannot be combined with staged=true".to_owned(),
                ));
            }
            let head = match wire.head {
                Some(head) if head.is_empty() || head.contains('\0') => {
                    return Err(BuiltinToolError::InvalidArguments(
                        "git.diff head must be non-empty and contain no NUL".to_owned(),
                    ));
                }
                head => head,
            };
            if wire.empty_tree && (head.is_none() || base.is_some() || wire.staged) {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff empty_tree requires head, staged=false, and no base".to_owned(),
                ));
            }
            if head.is_some() && base.is_none() && !wire.empty_tree {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff head requires base or empty_tree=true, and staged=false".to_owned(),
                ));
            }
            if wire.merge_base && (base.is_none() || head.is_none()) {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff merge_base=true requires both base and head".to_owned(),
                ));
            }
            if wire.snapshot.is_some()
                && (wire.staged
                    || !head.as_deref().is_some_and(full_oid)
                    || base.as_deref().is_some_and(|revision| !full_oid(revision)))
            {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff snapshot requires staged=false and full lowercase commit IDs"
                        .to_owned(),
                ));
            }
            if wire.snapshot == Some(GitDiffSnapshotMode::Read) && wire.diff_version.is_none() {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff snapshot=read requires diff_version".to_owned(),
                ));
            }
            match (wire.snapshot, wire.snapshot_id.as_deref()) {
                (Some(GitDiffSnapshotMode::Read), None) => {
                    return Err(BuiltinToolError::InvalidArguments(
                        "git.diff snapshot=read requires snapshot_id".to_owned(),
                    ));
                }
                (Some(GitDiffSnapshotMode::Read), Some(id)) => {
                    let valid = id
                        .strip_prefix("sha256:")
                        .is_some_and(|digest| Sha256Digest::from_lower_hex(digest).is_ok());
                    if !valid {
                        return Err(BuiltinToolError::InvalidArguments(
                            "git.diff snapshot_id must be sha256 followed by 64 lowercase hexadecimal digits".to_owned(),
                        ));
                    }
                }
                (_, Some(_)) => {
                    return Err(BuiltinToolError::InvalidArguments(
                        "git.diff snapshot_id is only valid with snapshot=read".to_owned(),
                    ));
                }
                _ => {}
            }
            if let Some(version) = wire.diff_version.as_deref() {
                let valid = version
                    .strip_prefix("sha256:")
                    .is_some_and(|digest| Sha256Digest::from_lower_hex(digest).is_ok());
                if !valid {
                    return Err(BuiltinToolError::InvalidArguments(
                        "git.diff diff_version must be sha256 followed by 64 lowercase hexadecimal digits".to_owned(),
                    ));
                }
            }
            if wire.byte_offset.unwrap_or(0) > 0 && wire.diff_version.is_none() {
                return Err(BuiltinToolError::InvalidArguments(
                    "git.diff diff_version is required when continuing from a nonzero byte_offset"
                        .to_owned(),
                ));
            }
            if wire
                .byte_count
                .is_some_and(|count| !(4..=MAX_DIFF_PAGE_BYTES).contains(&count))
            {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "git.diff byte_count must be between 4 and {MAX_DIFF_PAGE_BYTES}"
                )));
            }
            let normalized = GitDiffArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                staged: wire.staged,
                path: path.as_ref().map(|path| path.as_str().to_owned()),
                base: base.clone(),
                head: head.clone(),
                merge_base: wire.merge_base,
                empty_tree: wire.empty_tree,
                workspace_id: Some(workspace_id.as_str().to_owned()),
                byte_offset: wire.byte_offset,
                byte_count: wire.byte_count,
                diff_version: wire.diff_version.clone(),
                snapshot: wire.snapshot,
                snapshot_id: wire.snapshot_id.clone(),
            };
            let resource_path = path
                .as_ref()
                .map_or_else(|| ".".to_owned(), |path| path.as_str().to_owned());
            let diff_kind = if wire.empty_tree {
                "empty_tree"
            } else if wire.merge_base {
                "merge_base"
            } else if head.is_some() {
                "commits"
            } else if base.is_some() {
                "baseline"
            } else if wire.staged {
                "staged"
            } else {
                "working"
            };
            (
                serialize_arguments(&normalized)?,
                vec![
                    format!(
                        "git:{}:.:diff:{diff_kind}",
                        workspace_id_resource_component(&workspace_id)
                    ),
                    workspace_resource(&workspace_id, &resource_path, "read"),
                ],
                EffectRecovery::SafeRetry,
                BuiltinOperation::GitDiff(NormalizedGitDiffArguments {
                    workspace_id,
                    staged: wire.staged,
                    path,
                    base,
                    head,
                    merge_base: wire.merge_base,
                    byte_offset: wire.byte_offset.unwrap_or(0),
                    byte_count: wire.byte_count.unwrap_or(MAX_DIFF_PAGE_BYTES),
                    diff_version: wire.diff_version,
                    snapshot: wire.snapshot,
                    snapshot_id: wire.snapshot_id,
                }),
            )
        }
        TASK_PLAN_OPERATION => {
            let normalized = task_plan_arguments(arguments)?;
            (
                serialize_arguments(&normalized)?,
                Vec::new(),
                EffectRecovery::SafeRetry,
                BuiltinOperation::TaskPlan,
            )
        }
        SKILL_READ_OPERATION => {
            let normalized = skill_read_arguments_from_wire(parse_arguments(arguments)?)?;
            let canonical = SkillReadArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                name: normalized.name.clone(),
                relative_path: normalized.relative_path.clone(),
                offset: (normalized.offset > 0).then_some(normalized.offset),
                read_version: normalized.read_version.clone(),
            };
            let resource_path = normalized.relative_path.as_deref().unwrap_or("SKILL.md");
            (
                serialize_arguments(&canonical)?,
                vec![format!("skill:{}:{resource_path}", normalized.name)],
                EffectRecovery::SafeRetry,
                BuiltinOperation::SkillRead,
            )
        }
        GOAL_REPORT_OPERATION => {
            let normalized = goal_report_arguments(arguments)?;
            (
                serialize_arguments(&normalized)?,
                Vec::new(),
                EffectRecovery::SafeRetry,
                BuiltinOperation::GoalReport,
            )
        }
        USER_ASK_OPERATION => {
            let normalized = user_ask_arguments(arguments)?;
            (
                serialize_arguments(&normalized)?,
                Vec::new(),
                EffectRecovery::SafeRetry,
                BuiltinOperation::UserAsk,
            )
        }
        PROCESS_OUTPUT_READ_OPERATION => {
            let wire: OutputReadArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            let attempt_id = ModelAttemptId::new(wire.attempt_id.clone())
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            let effect_id = EffectId::new(wire.effect_id.clone())
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            if wire.max_bytes == 0 || wire.max_bytes > MAX_PROCESS_OUTPUT_READ_BYTES {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{PROCESS_OUTPUT_READ_OPERATION} max_bytes must be between 1 and {MAX_PROCESS_OUTPUT_READ_BYTES}"
                )));
            }
            let normalized = OutputReadArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                attempt_id: attempt_id.as_str().to_owned(),
                effect_id: effect_id.as_str().to_owned(),
                stream: wire.stream,
                offset: wire.offset,
                max_bytes: wire.max_bytes,
            };
            (
                serialize_arguments(&normalized)?,
                vec![format!(
                    "process_output:{}:{}:{}",
                    attempt_id.as_str(),
                    effect_id.as_str(),
                    wire.stream.as_str()
                )],
                EffectRecovery::SafeRetry,
                BuiltinOperation::OutputRead(NormalizedOutputReadArguments {
                    attempt_id,
                    effect_id,
                    stream: wire.stream,
                    offset: wire.offset,
                    max_bytes: wire.max_bytes,
                }),
            )
        }
        PROCESS_TASK_STATUS_OPERATION => {
            let wire: TaskStatusArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_task_id(&wire.task_id)?;
            if wire.wait_ms > MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{PROCESS_TASK_STATUS_OPERATION} wait_ms must be at most {MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS}"
                )));
            }
            let normalized = TaskStatusArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                task_id: wire.task_id.clone(),
                wait_ms: wire.wait_ms,
            };
            (
                serialize_arguments(&normalized)?,
                vec![format!("process_task:{}", wire.task_id)],
                EffectRecovery::SafeRetry,
                BuiltinOperation::TaskStatus(NormalizedTaskStatusArguments {
                    task_id: wire.task_id,
                    wait_ms: wire.wait_ms,
                }),
            )
        }
        PROCESS_TASK_OUTPUT_OPERATION => {
            let wire: TaskOutputArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_task_id(&wire.task_id)?;
            if wire.max_bytes == 0 || wire.max_bytes > MAX_PROCESS_OUTPUT_READ_BYTES {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{PROCESS_TASK_OUTPUT_OPERATION} max_bytes must be between 1 and {MAX_PROCESS_OUTPUT_READ_BYTES}"
                )));
            }
            let normalized = TaskOutputArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                task_id: wire.task_id.clone(),
                stream: wire.stream,
                offset: wire.offset,
                max_bytes: wire.max_bytes,
            };
            (
                serialize_arguments(&normalized)?,
                vec![format!(
                    "process_task:{}:{}",
                    wire.task_id,
                    wire.stream.as_str()
                )],
                EffectRecovery::SafeRetry,
                BuiltinOperation::TaskOutput(NormalizedTaskOutputArguments {
                    task_id: wire.task_id,
                    stream: wire.stream,
                    offset: wire.offset,
                    max_bytes: wire.max_bytes,
                }),
            )
        }
        PROCESS_TASK_STOP_OPERATION => {
            let wire: TaskStopArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_task_id(&wire.task_id)?;
            let normalized = TaskStopArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                task_id: wire.task_id.clone(),
            };
            (
                serialize_arguments(&normalized)?,
                vec![format!("process_task:{}", wire.task_id)],
                EffectRecovery::ManualRecovery,
                BuiltinOperation::TaskStop(NormalizedTaskStopArguments {
                    task_id: wire.task_id,
                }),
            )
        }
        PROCESS_TASK_WRITE_OPERATION => {
            let wire: TaskWriteArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_task_id(&wire.task_id)?;
            if wire.chars.is_empty() {
                return Err(BuiltinToolError::InvalidArguments(
                    "process.task.write chars must not be empty".to_owned(),
                ));
            }
            if wire.chars.len() > MAX_PROCESS_TASK_WRITE_BYTES {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "process.task.write chars must be at most {MAX_PROCESS_TASK_WRITE_BYTES} UTF-8 bytes"
                )));
            }
            let normalized = TaskWriteArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                task_id: wire.task_id.clone(),
                chars: wire.chars.clone(),
            };
            (
                serialize_arguments(&normalized)?,
                vec![format!("process_task:{}:stdin", wire.task_id)],
                EffectRecovery::ManualRecovery,
                BuiltinOperation::TaskWrite(NormalizedTaskWriteArguments {
                    task_id: wire.task_id,
                    chars: wire.chars,
                }),
            )
        }
        PROCESS_TASK_RESIZE_OPERATION => {
            let wire: TaskResizeArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_task_id(&wire.task_id)?;
            if wire.rows == 0 || wire.cols == 0 {
                return Err(BuiltinToolError::InvalidArguments(
                    "process.task.resize rows and cols must be between 1 and 65535".to_owned(),
                ));
            }
            let normalized = TaskResizeArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                task_id: wire.task_id.clone(),
                rows: wire.rows,
                cols: wire.cols,
            };
            (
                serialize_arguments(&normalized)?,
                vec![format!("process_task:{}:terminal_size", wire.task_id)],
                EffectRecovery::ManualRecovery,
                BuiltinOperation::TaskResize(NormalizedTaskResizeArguments {
                    task_id: wire.task_id,
                    rows: wire.rows,
                    cols: wire.cols,
                }),
            )
        }
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION => {
            let mut wire: ProcessArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            if wire.yield_ms > MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{operation} yield_ms must be at most {MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS}"
                )));
            }
            if wire.yield_ms > 0 {
                if wire.timeout_ms == 0 || wire.tty || wire.preview_port.is_some() {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "{operation} yield_ms requires a finite timeout and cannot be combined with tty or preview_port"
                    )));
                }
                // Bind supervision to the approved intent before the only spawn.
                wire.background = true;
            }
            if wire.argv.first().is_none_or(|program| program.is_empty()) {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{operation} argv must contain a non-empty program"
                )));
            }
            let supports_terminal_or_preview =
                wire.background && operation == PROCESS_RUN_OPERATION;
            if wire.tty && !supports_terminal_or_preview {
                return Err(BuiltinToolError::InvalidArguments(
                    "tty requires background=true on process.run".to_owned(),
                ));
            }
            let maximum_timeout_ms = if wire.background {
                MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS
            } else {
                MAX_PROCESS_TIMEOUT_MILLISECONDS
            };
            if (wire.timeout_ms == 0 && !wire.background) || wire.timeout_ms > maximum_timeout_ms {
                let allowed = if wire.background {
                    format!("0 or 1 through {MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS}")
                } else {
                    format!("1 through {MAX_PROCESS_TIMEOUT_MILLISECONDS}")
                };
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{operation} timeout_ms must be {allowed}"
                )));
            }
            if wire.preview_port == Some(0)
                || (wire.preview_port.is_some() && !supports_terminal_or_preview)
            {
                return Err(BuiltinToolError::InvalidArguments(
                    "preview_port requires background process.run and must be nonzero".to_owned(),
                ));
            }
            if wire.tty && wire.preview_port.is_some() {
                return Err(BuiltinToolError::InvalidArguments(
                    "tty process.run cannot be combined with preview_port".to_owned(),
                ));
            }
            let cwd = optional_workspace_path(wire.cwd).map_err(|_| {
                BuiltinToolError::InvalidArguments(format!(
                    "{operation} cwd must be a Workspace-relative directory; omit cwd or use \".\" for the Workspace root"
                ))
            })?;
            let workspace_ids = selected_process_workspace_ids(
                workspace,
                linked_workspace,
                wire.workspace_ids,
                operation,
            )?;
            let cwd_workspace_id = selected_workspace_id(
                workspace,
                linked_workspace,
                wire.cwd_workspace_id,
                operation,
            )?;
            if !workspace_ids.contains(&cwd_workspace_id) {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "{operation} cwd_workspace_id must be one of workspace_ids"
                )));
            }
            let baseline_files = normalize_verification_baseline_files(
                wire.baseline_files,
                &workspace_ids,
                operation,
            )?;
            let explicit_scope = wire.filesystem_scope.is_some() || wire.network_scope.is_some();
            let explicit_workspace_denied = wire.filesystem_scope.as_deref() == Some("workspace")
                && wire.network_scope.as_deref() == Some("denied");
            let (requested_filesystem, filesystem_scope) = match wire.filesystem_scope.as_deref() {
                None | Some("workspace") => (
                    ProcessFilesystemScope::WorkspaceReadWrite,
                    wire.filesystem_scope.clone(),
                ),
                Some("host") => (ProcessFilesystemScope::None, wire.filesystem_scope.clone()),
                Some(other) => {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "{operation} filesystem_scope must be workspace or host, got {other:?}"
                    )));
                }
            };
            let (requested_network, network_scope) = match wire.network_scope.as_deref() {
                None | Some("denied") => (ProcessNetworkPolicy::Denied, wire.network_scope.clone()),
                Some("host") => (ProcessNetworkPolicy::Host, wire.network_scope.clone()),
                Some(other) => {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "{operation} network_scope must be denied or host, got {other:?}"
                    )));
                }
            };
            let effective_host_scope = (full_access && !explicit_scope)
                || requested_filesystem == ProcessFilesystemScope::None
                || requested_network == ProcessNetworkPolicy::Host;
            let (requested_filesystem, filesystem_scope, requested_network, network_scope) =
                if effective_host_scope {
                    (
                        ProcessFilesystemScope::None,
                        Some("host".to_owned()),
                        ProcessNetworkPolicy::Host,
                        Some("host".to_owned()),
                    )
                } else {
                    (
                        requested_filesystem,
                        filesystem_scope,
                        requested_network,
                        network_scope,
                    )
                };
            if wire.background {
                if effective_host_scope {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "background {operation} requires explicit Workspace filesystem and denied network scope"
                    )));
                }
                if full_access && !explicit_workspace_denied {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "full permission mode requires explicit filesystem_scope=workspace and network_scope=denied for background {operation}"
                    )));
                }
            }
            if wire.preview_port.is_some()
                && (effective_host_scope
                    || requested_filesystem != ProcessFilesystemScope::WorkspaceReadWrite
                    || requested_network != ProcessNetworkPolicy::Denied)
            {
                return Err(BuiltinToolError::InvalidArguments(
                    "preview process.run requires Strong Workspace read-write scope with denied network".to_owned(),
                ));
            }
            let normalized = ProcessArgumentsWire {
                schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
                argv: wire.argv.clone(),
                workspace_ids: Some(
                    workspace_ids
                        .iter()
                        .map(|id| id.as_str().to_owned())
                        .collect(),
                ),
                cwd_workspace_id: Some(cwd_workspace_id.as_str().to_owned()),
                cwd: cwd.as_ref().map(|path| path.as_str().to_owned()),
                timeout_ms: wire.timeout_ms,
                filesystem_scope,
                network_scope,
                background: wire.background,
                yield_ms: wire.yield_ms,
                tty: wire.tty,
                preview_port: wire.preview_port,
                baseline_files: baseline_files.as_ref().map(|files| {
                    files
                        .iter()
                        .map(|file| BaselineFileWire {
                            workspace_id: file.workspace_id.as_str().to_owned(),
                            path: file.path.as_str().to_owned(),
                        })
                        .collect()
                }),
            };
            {
                let mut resources = vec![format!("process:{}", wire.argv[0])];
                resources.extend(
                    workspace_ids
                        .iter()
                        .map(|id| workspace_resource(id, ".", "read-write")),
                );
                resources.push(format!(
                    "process_cwd:{}:{}",
                    workspace_id_resource_component(&cwd_workspace_id),
                    cwd.as_ref().map_or(".", WorkspaceRelativePathV1::as_str)
                ));
                if let Some(files) = &baseline_files {
                    resources.extend(files.iter().map(|file| {
                        workspace_resource(&file.workspace_id, file.path.as_str(), "read")
                    }));
                }
                if !effective_host_scope {
                    resources.extend(references.iter().map(|reference| {
                        format!(
                            "reference:{}:{}:/references/{}:read",
                            reference.id(),
                            reference_scope_digest(reference),
                            reference.id(),
                        )
                    }));
                }
                if explicit_scope || effective_host_scope {
                    resources.push(format!(
                        "process_scope:filesystem={}:network={}",
                        if requested_filesystem == ProcessFilesystemScope::None {
                            "host"
                        } else {
                            "workspace"
                        },
                        if requested_network == ProcessNetworkPolicy::Host {
                            "host"
                        } else {
                            "denied"
                        }
                    ));
                }
                if let Some(port) = wire.preview_port {
                    resources.push(format!(
                        "preview_channel:owner_af_unix:fixed_loopback_port={port}"
                    ));
                }
                let arguments = NormalizedProcessArguments {
                    argv: wire.argv,
                    workspace_ids,
                    cwd_workspace_id,
                    cwd,
                    timeout_ms: wire.timeout_ms,
                    requested_filesystem,
                    requested_network,
                    background: wire.background,
                    yield_ms: wire.yield_ms,
                    tty: wire.tty,
                    preview_port: wire.preview_port,
                    baseline_files,
                };
                (
                    serialize_arguments(&normalized)?,
                    resources,
                    EffectRecovery::ManualRecovery,
                    if operation == PROCESS_RUN_OPERATION {
                        BuiltinOperation::Process(arguments)
                    } else {
                        BuiltinOperation::Verification(arguments)
                    },
                )
            }
        }
        other => return Err(BuiltinToolError::UnsupportedOperation(other.to_owned())),
    };
    let mut resources = resources;
    let git_id = match &parsed {
        BuiltinOperation::GitStatus(id) => Some(id),
        BuiltinOperation::GitDiff(args) => Some(&args.workspace_id),
        BuiltinOperation::GitGlob(args) => Some(&args.workspace_id),
        BuiltinOperation::GitReadFile(args) => Some(&args.workspace_id),
        _ => None,
    };
    // A saved page uses the session cache and its original Workspace binding.
    if let Some(id) = git_id
        && !matches!(&parsed, BuiltinOperation::GitDiff(args) if args.snapshot == Some(GitDiffSnapshotMode::Read))
    {
        let selected =
            resolve_workspace(workspace, linked_workspace, id).expect("validated Git workspace");
        let roots = [selected];
        let sources =
            git_sources(&roots, workspace, linked_workspace).map_err(git_planning_error)?;
        resources.extend(git_registration_resource(&sources));
    }
    let toolchain_sandbox_level = match &parsed {
        BuiltinOperation::Process(arguments) | BuiltinOperation::Verification(arguments) => {
            Some(if arguments.requests_host_scope() {
                ProcessSandboxLevel::Guarded
            } else {
                ProcessSandboxLevel::Strong
            })
        }
        _ if git_id.is_some() => Some(ProcessSandboxLevel::Strong),
        _ => None,
    };
    if let Some(sandbox_level) = toolchain_sandbox_level {
        resources.extend(workspace.process_toolchain_resources(sandbox_level));
    }
    let intent = ToolIntent::new(
        tool_call_id,
        principal,
        operation,
        normalized_arguments,
        resources,
        egress_destinations,
        vec![PlannedEffect::new(effect_id, recovery)],
    )
    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    Ok((intent, parsed))
}

fn normalize_verification_baseline_files(
    files: Option<Vec<BaselineFileWire>>,
    selected_roots: &[WorkspaceId],
    operation: &str,
) -> Result<Option<Vec<NormalizedBaselineFile>>, BuiltinToolError> {
    let Some(files) = files else {
        return Ok(None);
    };
    if operation != VERIFICATION_RUN_OPERATION {
        return Err(BuiltinToolError::InvalidArguments(
            "baseline_files is supported only by verification.run".to_owned(),
        ));
    }
    if !(1..=MAX_VERIFICATION_BASELINE_FILES).contains(&files.len()) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "baseline_files must contain 1 through {MAX_VERIFICATION_BASELINE_FILES} files"
        )));
    }
    if serialize_arguments(&files)?.len() > MAX_VERIFICATION_BASELINE_SELECTION_BYTES {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "baseline_files must be at most {MAX_VERIFICATION_BASELINE_SELECTION_BYTES} JSON bytes"
        )));
    }
    let mut normalized = Vec::with_capacity(files.len());
    for file in files {
        let workspace_id = selected_roots
            .iter()
            .find(|id| id.as_str() == file.workspace_id)
            .cloned()
            .ok_or_else(|| {
                BuiltinToolError::InvalidArguments(
                    "baseline_files workspace_id must be one of workspace_ids".to_owned(),
                )
            })?;
        let path = WorkspaceRelativePathV1::new(file.path)
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
        normalized.push(NormalizedBaselineFile { workspace_id, path });
    }
    normalized.sort_by(|left, right| {
        (left.workspace_id.as_str(), left.path.as_str())
            .cmp(&(right.workspace_id.as_str(), right.path.as_str()))
    });
    if normalized.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(BuiltinToolError::InvalidArguments(
            "baseline_files must not contain duplicate workspace_id and path pairs".to_owned(),
        ));
    }
    Ok(Some(normalized))
}

fn selected_workspace_id(
    primary: &ManagedWorkspace,
    linked: Option<&ManagedWorkspace>,
    requested: Option<String>,
    operation: &str,
) -> Result<WorkspaceId, BuiltinToolError> {
    let Some(requested) = requested else {
        return Ok(primary.binding().workspace_id().clone());
    };
    let selected = WorkspaceId::new(requested).map_err(|error| {
        BuiltinToolError::InvalidArguments(format!(
            "{operation} workspace_id must identify a configured writable Workspace: {error}"
        ))
    })?;
    if selected == *primary.binding().workspace_id()
        || linked.is_some_and(|workspace| selected == *workspace.binding().workspace_id())
    {
        Ok(selected)
    } else if matches!(
        operation,
        WORKSPACE_READ_OPERATION
            | WORKSPACE_LIST_OPERATION
            | WORKSPACE_GLOB_OPERATION
            | WORKSPACE_SEARCH_OPERATION
            | GIT_STATUS_OPERATION
            | GIT_DIFF_OPERATION
            | GIT_READ_FILE_OPERATION
            | GIT_GLOB_OPERATION
    ) {
        Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} workspace_id is unavailable. Omit workspace_id to use the primary Workspace."
        )))
    } else {
        Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} workspace_id is not a configured writable Workspace"
        )))
    }
}

fn selected_process_workspace_ids(
    primary: &ManagedWorkspace,
    linked: Option<&ManagedWorkspace>,
    requested: Option<Vec<String>>,
    operation: &str,
) -> Result<Vec<WorkspaceId>, BuiltinToolError> {
    let requested =
        requested.unwrap_or_else(|| vec![primary.binding().workspace_id().as_str().to_owned()]);
    if requested.is_empty() {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} workspace_ids must contain at least one configured writable Workspace"
        )));
    }
    let mut selected = Vec::with_capacity(requested.len());
    for requested_id in requested {
        let id = selected_workspace_id(primary, linked, Some(requested_id), operation)?;
        if selected.contains(&id) {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} workspace_ids must not contain duplicates"
            )));
        }
        selected.push(id);
    }
    Ok(selected)
}

fn git_planning_error(error: ProcessExecutionError) -> BuiltinToolError {
    match error {
        ProcessExecutionError::InvalidWorkspaceSelection { detail } => {
            BuiltinToolError::InvalidArguments(detail)
        }
        ProcessExecutionError::Workspace(error) if workspace_failure_kind(&error).is_some() => {
            BuiltinToolError::InvalidArguments(format!("cannot select this Git worktree: {error}"))
        }
        other => other.into(),
    }
}

fn git_sources<'a>(
    selected: &'a [&'a ManagedWorkspace; 1],
    primary: &ManagedWorkspace,
    linked: Option<&ManagedWorkspace>,
) -> Result<codepursuit_platform::ProcessExecutionSources<'a>, ProcessExecutionError> {
    let peer = if selected[0].binding() == primary.binding() {
        linked
    } else {
        Some(primary)
    };
    codepursuit_platform::ProcessExecutionSources::for_git(selected, peer)
}

fn git_registration_resource(
    sources: &codepursuit_platform::ProcessExecutionSources<'_>,
) -> Option<String> {
    let (id, name) = sources.git_registration()?;
    Some(format!(
        "git_worktree:{}:{}:read",
        workspace_id_resource_component(id),
        utf8_percent_encode(name, WORKSPACE_ID_PERCENT_ENCODE_SET)
    ))
}

fn resolve_workspace<'a>(
    primary: &'a ManagedWorkspace,
    linked: Option<&'a ManagedWorkspace>,
    selected: &WorkspaceId,
) -> Option<&'a ManagedWorkspace> {
    if selected == primary.binding().workspace_id() {
        Some(primary)
    } else {
        linked.filter(|workspace| selected == workspace.binding().workspace_id())
    }
}

pub(crate) fn workspace_id_resource_component(workspace_id: &WorkspaceId) -> String {
    utf8_percent_encode(workspace_id.as_str(), WORKSPACE_ID_PERCENT_ENCODE_SET).to_string()
}

pub(crate) fn workspace_resource(workspace_id: &WorkspaceId, path: &str, access: &str) -> String {
    let encoded_id = workspace_id_resource_component(workspace_id);
    format!("workspace:{encoded_id}:{path}:{access}")
}

pub(crate) fn parse_workspace_resource(resource: &str) -> Option<(String, &str, &str)> {
    let resource = resource.strip_prefix("workspace:")?;
    let (encoded_id, path_and_access) = resource.split_once(':')?;
    let (path, access) = path_and_access.rsplit_once(':')?;
    let workspace_id = percent_decode_str(encoded_id)
        .decode_utf8()
        .ok()?
        .into_owned();
    Some((workspace_id, path, access))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SkillReadArgumentsWire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_version: Option<String>,
}

fn skill_read_arguments_from_wire(
    wire: SkillReadArgumentsWire,
) -> Result<SkillReadArguments, BuiltinToolError> {
    require_schema(wire.schema_version)?;
    if !valid_skill_name(&wire.name) {
        return Err(BuiltinToolError::InvalidArguments(
            "skill.read name must be 1..64 lowercase ASCII letters, digits, and single hyphens, without leading or trailing hyphens".to_owned(),
        ));
    }
    let relative_path = wire
        .relative_path
        .map(|path| {
            WorkspaceRelativePathV1::new(path)
                .map(|path| path.as_str().to_owned())
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
        })
        .transpose()?;
    validate_read_version(wire.read_version.as_deref())?;
    let offset = wire.offset.unwrap_or(0);
    if offset > codepursuit_core::MAX_MANAGED_BLOB_BYTES {
        return Err(BuiltinToolError::InvalidArguments(
            "skill.read offset exceeds the maximum managed resource size".to_owned(),
        ));
    }
    if offset > 0 && wire.read_version.is_none() {
        return Err(BuiltinToolError::InvalidArguments(
            "skill.read read_version is required when continuing from a nonzero offset".to_owned(),
        ));
    }
    Ok(SkillReadArguments {
        name: wire.name,
        relative_path,
        offset,
        read_version: wire.read_version,
    })
}

pub(crate) fn skill_read_arguments(
    intent: &ToolIntent,
) -> Result<SkillReadArguments, BuiltinToolError> {
    if intent.normalized_operation() != SKILL_READ_OPERATION {
        return Err(BuiltinToolError::UnsupportedOperation(
            intent.normalized_operation().to_owned(),
        ));
    }
    let arguments =
        skill_read_arguments_from_wire(parse_arguments(intent.normalized_arguments())?)?;
    let canonical = SkillReadArgumentsWire {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        name: arguments.name.clone(),
        relative_path: arguments.relative_path.clone(),
        offset: (arguments.offset > 0).then_some(arguments.offset),
        read_version: arguments.read_version.clone(),
    };
    if serialize_arguments(&canonical)? != intent.normalized_arguments() {
        return Err(BuiltinToolError::IntentMismatch);
    }
    Ok(arguments)
}

fn task_plan_arguments(arguments: &str) -> Result<TaskPlanArgumentsWire, BuiltinToolError> {
    let wire: TaskPlanArgumentsWire = parse_arguments(arguments)?;
    require_schema(wire.schema_version)?;
    if wire
        .steps
        .iter()
        .any(|step| step.description.trim().is_empty())
    {
        return Err(BuiltinToolError::InvalidArguments(
            "task.plan step descriptions must not be empty".to_owned(),
        ));
    }
    if wire
        .steps
        .iter()
        .filter(|step| step.status == TaskPlanStepStatus::InProgress)
        .count()
        > 1
    {
        return Err(BuiltinToolError::InvalidArguments(
            "task.plan may have at most one in_progress step".to_owned(),
        ));
    }
    Ok(TaskPlanArgumentsWire {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        explanation: wire.explanation,
        steps: wire.steps,
    })
}

fn goal_report_arguments(arguments: &str) -> Result<GoalReportArgumentsWire, BuiltinToolError> {
    let wire: GoalReportArgumentsWire = parse_arguments(arguments)?;
    require_schema(wire.schema_version)?;
    if wire.reason.trim().is_empty() || wire.reason.len() > 8192 {
        return Err(BuiltinToolError::InvalidArguments(
            "agent.goal.report reason must contain 1..8192 UTF-8 bytes".to_owned(),
        ));
    }
    Ok(GoalReportArgumentsWire {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        status: wire.status,
        reason: wire.reason.trim().to_owned(),
    })
}

fn user_ask_arguments(arguments: &str) -> Result<UserAskArgumentsWire, BuiltinToolError> {
    let wire: UserAskArgumentsWire = parse_arguments(arguments)?;
    require_schema(wire.schema_version)?;
    if wire.question.trim().is_empty() {
        return Err(BuiltinToolError::InvalidArguments(
            "user.ask question must not be empty".to_owned(),
        ));
    }
    if wire
        .choices
        .iter()
        .flatten()
        .any(|choice| choice.trim().is_empty())
    {
        return Err(BuiltinToolError::InvalidArguments(
            "user.ask choices must not be empty".to_owned(),
        ));
    }
    Ok(UserAskArgumentsWire {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        question: wire.question,
        choices: wire.choices,
    })
}

pub(crate) fn pending_user_question(intent: &ToolIntent) -> Result<UserQuestion, BuiltinToolError> {
    if intent.normalized_operation() != USER_ASK_OPERATION {
        return Err(BuiltinToolError::UnsupportedOperation(
            intent.normalized_operation().to_owned(),
        ));
    }
    let arguments = user_ask_arguments(intent.normalized_arguments())?;
    if serialize_arguments(&arguments)? != intent.normalized_arguments() {
        return Err(BuiltinToolError::IntentMismatch);
    }
    Ok(UserQuestion {
        question: arguments.question,
        choices: arguments.choices,
    })
}

pub(crate) fn user_answer_result(
    answer: impl Into<String>,
) -> Result<ToolResult, BuiltinToolError> {
    ToolResult::text(
        answer,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .map_err(Into::into)
}

struct ManagedMutationMaterial {
    mutation_id: WorkspaceMutationId,
    relative_target: WorkspaceRelativePathV1,
    move_destination: Option<WorkspaceRelativePathV1>,
    operation: ManagedMutationOperation,
    expected_base: ExpectedWorkspaceBaseV1,
    proposed: Option<MutationBlobInput>,
    backup: Option<MutationBlobInput>,
    workspace_id: WorkspaceId,
}

impl ManagedMutationMaterial {
    fn into_request(
        self,
        binding: ToolIntentBindingV1,
    ) -> Result<PrepareMutationRequest, BuiltinToolError> {
        if let Some(destination) = self.move_destination {
            return PrepareMutationRequest::new_move(
                self.mutation_id,
                self.workspace_id,
                self.relative_target,
                destination,
                self.expected_base,
                self.backup.expect("move material retains source bytes"),
                binding,
            )
            .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()));
        }
        PrepareMutationRequest::new(
            self.mutation_id,
            self.workspace_id,
            self.relative_target,
            self.operation,
            self.expected_base,
            self.proposed,
            self.backup,
            binding,
        )
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
    }
}

#[cfg(test)]
fn managed_mutation_material(
    workspace: &ManagedWorkspace,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: &str,
) -> Result<ManagedMutationMaterial, BuiltinToolError> {
    managed_mutation_material_with_linked_workspace(
        workspace,
        None,
        attempt_id,
        tool_call_id,
        operation,
        arguments,
    )
}

// Only infer endings when splitting a single line. Matching an ending or
// supplying CR in the replacement makes the requested bytes explicit.
fn patch_replacement(text: &str, start: usize, end: usize, replacement: String) -> String {
    if !replacement.contains('\n')
        || replacement.contains('\r')
        || text[start..end].contains(['\r', '\n'])
    {
        return replacement;
    }
    // In mixed files use this line's terminator, or the previous one at EOF.
    let lf = text[end..]
        .find('\n')
        .map(|offset| end + offset)
        .or_else(|| text[..start].rfind('\n'));
    if lf.is_some_and(|index| text[..index].ends_with('\r')) {
        replacement.replace('\n', "\r\n")
    } else {
        replacement
    }
}

fn managed_mutation_material_with_linked_workspace(
    primary_workspace: &ManagedWorkspace,
    linked_workspace: Option<&ManagedWorkspace>,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: &str,
) -> Result<ManagedMutationMaterial, BuiltinToolError> {
    enum Edit {
        Write(String, Option<String>),
        Patch(Vec<PatchEditWire>),
        Delete(String),
        Move(String),
    }

    let selection: serde_json::Value = parse_arguments(arguments)?;
    let workspace_id = selected_workspace_id(
        primary_workspace,
        linked_workspace,
        selection
            .get("workspace_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        operation,
    )?;
    let workspace = resolve_workspace(primary_workspace, linked_workspace, &workspace_id)
        .expect("selected workspace ID resolved from configured roots");
    let (relative_target, move_destination, edit) = match operation {
        WORKSPACE_WRITE_OPERATION => {
            let wire: WriteArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_read_version(wire.read_version.as_deref())?;
            let target = WorkspaceRelativePathV1::new(wire.path)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            (target, None, Edit::Write(wire.content, wire.read_version))
        }
        WORKSPACE_PATCH_OPERATION => {
            let wire: PatchArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            if wire.edits.is_empty() {
                return Err(BuiltinToolError::InvalidArguments(
                    "workspace.patch edits must not be empty".to_owned(),
                ));
            }
            let target = WorkspaceRelativePathV1::new(wire.path)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            (target, None, Edit::Patch(wire.edits))
        }
        WORKSPACE_DELETE_OPERATION => {
            let wire: DeleteArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_read_version(Some(&wire.read_version))?;
            let target = WorkspaceRelativePathV1::new(wire.path)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            (target, None, Edit::Delete(wire.read_version))
        }
        WORKSPACE_MOVE_OPERATION => {
            let wire: MoveArgumentsWire = parse_arguments(arguments)?;
            require_schema(wire.schema_version)?;
            validate_read_version(Some(&wire.read_version))?;
            let source = WorkspaceRelativePathV1::new(wire.source)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            let destination = WorkspaceRelativePathV1::new(wire.destination)
                .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
            if source == destination {
                return Err(BuiltinToolError::InvalidArguments(
                    "workspace.move source and destination must be different paths".to_owned(),
                ));
            }
            (source, Some(destination), Edit::Move(wire.read_version))
        }
        other => return Err(BuiltinToolError::UnsupportedOperation(other.to_owned())),
    };

    let (expected_base, existing) = workspace.snapshot_mutation_base(&relative_target)?;
    match &edit {
        Edit::Write(_, read_version) => match (&expected_base, read_version.as_deref()) {
            (ExpectedWorkspaceBaseV1::Existing { identity, content }, Some(read_version)) => {
                let current_version = WorkspaceLineWindow::read_version_for_snapshot(
                    workspace.binding(),
                    &relative_target,
                    identity,
                    content.digest(),
                );
                if read_version != current_version {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.write target {} changed since read_version was observed; reread the file and pass its current read_version",
                        relative_target.as_str()
                    )));
                }
            }
            (ExpectedWorkspaceBaseV1::Existing { .. }, None) => {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "workspace.write target {} already exists; reread it and pass its read_version to replace it",
                    relative_target.as_str()
                )));
            }
            (ExpectedWorkspaceBaseV1::Absent, Some(_)) => {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "workspace.write target {} is absent; omit read_version when creating it",
                    relative_target.as_str()
                )));
            }
            (ExpectedWorkspaceBaseV1::Absent, None) => {}
        },
        Edit::Delete(read_version) => match (&expected_base, read_version.as_str()) {
            (ExpectedWorkspaceBaseV1::Existing { identity, content }, read_version) => {
                let current_version = WorkspaceLineWindow::read_version_for_snapshot(
                    workspace.binding(),
                    &relative_target,
                    identity,
                    content.digest(),
                );
                if read_version != current_version {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.delete target {} changed since read_version was observed; reread the file and pass its current read_version",
                        relative_target.as_str()
                    )));
                }
            }
            (ExpectedWorkspaceBaseV1::Absent, _) => {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "workspace.delete target {} is absent; reread the file before deleting it",
                    relative_target.as_str()
                )));
            }
        },
        Edit::Move(read_version) => {
            match (&expected_base, read_version.as_str()) {
                (ExpectedWorkspaceBaseV1::Existing { identity, content }, read_version) => {
                    let current_version = WorkspaceLineWindow::read_version_for_snapshot(
                        workspace.binding(),
                        &relative_target,
                        identity,
                        content.digest(),
                    );
                    if read_version != current_version {
                        return Err(BuiltinToolError::InvalidArguments(format!(
                            "workspace.move source {} changed since read_version was observed; reread the source and pass its current read_version",
                            relative_target.as_str()
                        )));
                    }
                }
                (ExpectedWorkspaceBaseV1::Absent, _) => {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.move source {} is absent; reread it before moving",
                        relative_target.as_str()
                    )));
                }
            }
            let destination = move_destination
                .as_ref()
                .expect("move edit has a destination path");
            if !matches!(
                workspace.inspect_expected_base(destination)?,
                ExpectedWorkspaceBaseV1::Absent
            ) {
                return Err(BuiltinToolError::InvalidArguments(format!(
                    "workspace.move destination {} already exists; choose an absent destination",
                    destination.as_str()
                )));
            }
        }
        Edit::Patch(_) => {}
    }
    let proposed_bytes = match edit {
        Edit::Write(content, _) => Some(content.into_bytes()),
        Edit::Patch(edits) => {
            let existing = existing.as_deref().ok_or_else(|| {
                BuiltinToolError::InvalidArguments(format!(
                    "workspace.patch target {} does not exist",
                    relative_target.as_str()
                ))
            })?;
            let text = std::str::from_utf8(existing).map_err(|_| {
                BuiltinToolError::NonUtf8WorkspaceText {
                    path: relative_target.clone(),
                }
            })?;
            let mut replacements = Vec::with_capacity(edits.len());
            for (index, edit) in edits.into_iter().enumerate() {
                if edit.old_text.is_empty() {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.patch edits[{index}].old_text must not be empty"
                    )));
                }
                let Some(start) = text.find(&edit.old_text) else {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.patch target {} edits[{index}].old_text must match exactly once; found 0 matches; read the current file first and use a unique exact text match",
                        relative_target.as_str(),
                    )));
                };
                if text.rfind(&edit.old_text) != Some(start) {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.patch target {} edits[{index}].old_text must match exactly once; found multiple matches; read the current file first and use a unique exact text match",
                        relative_target.as_str()
                    )));
                }
                let end = start + edit.old_text.len();
                replacements.push((start, end, edit.new_text));
            }
            replacements.sort_unstable_by_key(|(start, _, _)| *start);
            for pair in replacements.windows(2) {
                if pair[0].1 > pair[1].0 {
                    return Err(BuiltinToolError::InvalidArguments(format!(
                        "workspace.patch target {} edits overlap; all old_text matches must be non-overlapping in the original file",
                        relative_target.as_str()
                    )));
                }
            }
            let mut proposed = String::with_capacity(text.len());
            let mut cursor = 0;
            for (start, end, new_text) in replacements {
                proposed.push_str(&text[cursor..start]);
                proposed.push_str(&patch_replacement(text, start, end, new_text));
                cursor = end;
            }
            proposed.push_str(&text[cursor..]);
            Some(proposed.into_bytes())
        }
        Edit::Delete(_) | Edit::Move(_) => None,
    };
    let mutation_operation = if move_destination.is_some() {
        ManagedMutationOperation::Move
    } else if proposed_bytes.is_none() {
        ManagedMutationOperation::Delete
    } else if matches!(expected_base, ExpectedWorkspaceBaseV1::Absent) {
        ManagedMutationOperation::Create
    } else {
        ManagedMutationOperation::Replace
    };
    let proposed = proposed_bytes
        .map(|proposed_bytes| {
            MutationBlobInput::new(
                proposed_bytes,
                "text/plain; charset=utf-8",
                CasSensitivity::Workspace,
            )
        })
        .transpose()
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    let backup = existing
        .map(|bytes| {
            MutationBlobInput::new(bytes, "application/octet-stream", CasSensitivity::Workspace)
        })
        .transpose()
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    let mutation_id = WorkspaceMutationId::new(format!(
        "builtin-mutation:{}:{}",
        attempt_id.as_str(),
        tool_call_id.as_str()
    ))
    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    Ok(ManagedMutationMaterial {
        mutation_id,
        relative_target,
        move_destination,
        operation: mutation_operation,
        expected_base,
        proposed,
        backup,
        workspace_id: workspace.binding().workspace_id().clone(),
    })
}

pub(crate) fn managed_intent(
    principal_workspace_id: WorkspaceId,
    record: &codepursuit_core::ManagedMutationRecordV1,
) -> Result<ToolIntent, BuiltinToolError> {
    // A saved approval covers the exact effect ID. New plans use the mutation
    // ID so that another attempt can reuse the provider's call ID.
    let binding = record.tool_intent();
    let effect_id = if binding.effect_id() == &builtin_effect_id(binding.tool_call_id())? {
        binding.effect_id().clone()
    } else {
        EffectId::new(record.mutation_id().as_str()).expect("a mutation ID is nonempty")
    };
    let mutation_workspace_id = record.workspace_id();
    let target = record.relative_target();
    let resources = if let Some(destination) = record.move_destination() {
        vec![
            workspace_resource(
                mutation_workspace_id,
                target.as_str(),
                "managed-move-source",
            ),
            workspace_resource(
                mutation_workspace_id,
                destination.as_str(),
                "managed-move-destination",
            ),
        ]
    } else {
        vec![workspace_resource(
            mutation_workspace_id,
            target.as_str(),
            if record.operation() == ManagedMutationOperation::Delete {
                "managed-delete"
            } else {
                "managed-write"
            },
        )]
    };
    ToolIntent::new(
        record.tool_intent().tool_call_id().clone(),
        builtin_principal(principal_workspace_id)?,
        MANAGED_MUTATION_OPERATION_NAME_V1,
        record.canonical_intent_arguments(),
        resources,
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id,
            EffectRecovery::ManualRecovery,
        )],
    )
    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

fn builtin_effect_id(tool_call_id: &ToolCallId) -> Result<EffectId, BuiltinToolError> {
    EffectId::new(format!("builtin-effect:{}", tool_call_id.as_str()))
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

fn builtin_principal(workspace_id: WorkspaceId) -> Result<ToolPrincipal, BuiltinToolError> {
    ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        BUILTIN_TOOL_PRINCIPAL_ID_V1,
        workspace_id,
    )
    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

#[cfg(test)]
pub(crate) fn managed_mutation_request(
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    proposal: &ToolProposal,
    intent: &ToolIntent,
) -> Result<(WorkspaceMutationId, PrepareMutationRequest), BuiltinToolError> {
    managed_mutation_request_with_workspaces(
        &[workspace],
        session_id,
        turn_id,
        attempt_id,
        proposal,
        intent,
    )
}

pub(crate) fn managed_mutation_request_with_workspaces(
    workspaces: &[&ManagedWorkspace],
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    proposal: &ToolProposal,
    intent: &ToolIntent,
) -> Result<(WorkspaceMutationId, PrepareMutationRequest), BuiltinToolError> {
    let [workspace, linked_workspace @ ..] = workspaces else {
        return Err(BuiltinToolError::InvalidArguments(
            "managed Workspace mutation requires a configured primary Workspace".to_owned(),
        ));
    };
    if linked_workspace.len() > 1 {
        return Err(BuiltinToolError::InvalidArguments(
            "managed Workspace mutation supports at most one linked Workspace".to_owned(),
        ));
    }
    let linked_workspace = linked_workspace.first().copied();
    if proposal.tool_call_id() != intent.tool_call_id() {
        return Err(BuiltinToolError::IntentMismatch);
    }
    let material = managed_mutation_material_with_linked_workspace(
        workspace,
        linked_workspace,
        attempt_id,
        proposal.tool_call_id(),
        proposal.name(),
        proposal.finalized_arguments(),
    )?;
    let mutation_id = material.mutation_id.clone();
    let request = material.into_request(ToolIntentBindingV1::new(
        session_id.clone(),
        turn_id.clone(),
        attempt_id.clone(),
        proposal.tool_call_id().clone(),
        intent.digest().clone(),
        intent.effect().effect_id().clone(),
    ))?;
    let rebuilt = managed_intent(workspace.binding().workspace_id().clone(), request.record())?;
    if &rebuilt != intent {
        if rebuilt.tool_call_id() == intent.tool_call_id()
            && rebuilt.principal() == intent.principal()
            && rebuilt.normalized_operation() == intent.normalized_operation()
            && rebuilt.resources() == intent.resources()
            && rebuilt.egress_destinations() == intent.egress_destinations()
            && rebuilt.effects() == intent.effects()
        {
            return Err(BuiltinToolError::ManagedBaseChanged);
        }
        return Err(BuiltinToolError::IntentMismatch);
    }
    Ok((mutation_id, request))
}

fn parse_arguments<T: for<'de> Deserialize<'de>>(arguments: &str) -> Result<T, BuiltinToolError> {
    serde_json::from_str(arguments)
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

fn scoped_list_version(reference: Option<&ReferenceDirectory>, listing_version: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    match reference {
        Some(reference) => {
            hasher.update(b"skein-reference-list-cursor-v1\0");
            hash_digest_field(&mut hasher, reference_scope_digest(reference).as_bytes());
        }
        None => hasher.update(b"skein-workspace-list-cursor-v1\0"),
    }
    hash_digest_field(&mut hasher, listing_version.as_bytes());
    hasher.finalize().into()
}

fn encode_list_cursor(version: &[u8; 32], after: &str) -> Result<String, BuiltinToolError> {
    let mut bytes = Vec::with_capacity(1 + version.len() + after.len());
    bytes.push(1);
    bytes.extend_from_slice(version);
    bytes.extend_from_slice(after.as_bytes());
    let cursor = URL_SAFE_NO_PAD.encode(bytes);
    if cursor.len() > MAX_LIST_CURSOR_BYTES {
        return Err(BuiltinToolError::InvalidArguments(
            "directory entry exceeds the list cursor size limit".to_owned(),
        ));
    }
    Ok(cursor)
}

fn decode_list_cursor(cursor: &str) -> Result<ListCursor, BuiltinToolError> {
    let invalid = || BuiltinToolError::InvalidArguments("invalid list cursor".to_owned());
    if cursor.len() > MAX_LIST_CURSOR_BYTES {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    if bytes.len() <= 33 || bytes[0] != 1 {
        return Err(invalid());
    }
    let after = std::str::from_utf8(&bytes[33..]).map_err(|_| invalid())?;
    if matches!(after, "." | "..") || after.contains('/') || after.contains('\0') {
        return Err(invalid());
    }
    let mut version = [0; 32];
    version.copy_from_slice(&bytes[1..33]);
    Ok(ListCursor {
        version,
        after: after.to_owned(),
    })
}

fn normalize_search_page(
    operation: &str,
    byte_offset: Option<u64>,
    byte_count: Option<usize>,
    search_version: Option<String>,
) -> Result<Option<SearchPageArguments>, BuiltinToolError> {
    let Some(byte_offset) = byte_offset else {
        if byte_count.is_some() || search_version.is_some() {
            return Err(BuiltinToolError::InvalidArguments(format!(
                "{operation} byte_count and search_version require byte_offset"
            )));
        }
        return Ok(None);
    };
    let byte_count = byte_count.unwrap_or(MAX_DIFF_PAGE_BYTES);
    if !(4..=MAX_DIFF_PAGE_BYTES).contains(&byte_count) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} byte_count must be between 4 and {MAX_DIFF_PAGE_BYTES}"
        )));
    }
    if byte_offset > 0 && search_version.is_none() {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} search_version is required for a nonzero byte_offset"
        )));
    }
    if let Some(version) = &search_version
        && !version
            .strip_prefix("sha256:")
            .is_some_and(|digest| Sha256Digest::from_lower_hex(digest).is_ok())
    {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} search_version must be sha256 followed by 64 lowercase hexadecimal digits"
        )));
    }
    Ok(Some(SearchPageArguments {
        byte_offset,
        byte_count,
        search_version,
    }))
}

fn validate_read_version(value: Option<&str>) -> Result<(), BuiltinToolError> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(digest) = value.strip_prefix("sha256:") else {
        return Err(BuiltinToolError::InvalidArguments(
            "read_version must be sha256 followed by 64 lowercase hexadecimal digits".to_owned(),
        ));
    };
    if Sha256Digest::from_lower_hex(digest).is_err() {
        return Err(BuiltinToolError::InvalidArguments(
            "read_version must be sha256 followed by 64 lowercase hexadecimal digits".to_owned(),
        ));
    }
    Ok(())
}

fn validate_reference_content_version(value: Option<&str>) -> Result<(), BuiltinToolError> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(digest) = value.strip_prefix("reference-sha256:") else {
        return Err(BuiltinToolError::InvalidArguments(
            "content_version must be reference-sha256 followed by 64 lowercase hexadecimal digits"
                .to_owned(),
        ));
    };
    if Sha256Digest::from_lower_hex(digest).is_err() {
        return Err(BuiltinToolError::InvalidArguments(
            "content_version must be reference-sha256 followed by 64 lowercase hexadecimal digits"
                .to_owned(),
        ));
    }
    Ok(())
}

fn reference_directory<'a>(
    references: &'a [ReferenceDirectory],
    id: &str,
) -> Result<&'a ReferenceDirectory, BuiltinToolError> {
    references
        .iter()
        .find(|reference| reference.id() == id)
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments(
                "reference ID is not available in this Session".to_owned(),
            )
        })
}

fn reference_scope_digest(reference: &ReferenceDirectory) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"skein-reference-scope-v1\0");
    hash_digest_field(&mut hasher, reference.id().as_bytes());
    let root_path = reference.root_path().to_string_lossy();
    hash_digest_field(&mut hasher, root_path.as_bytes());
    hash_digest_field(&mut hasher, reference.root_identity().as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn hash_reference_directory_scope(hasher: &mut Sha256, reference: &ReferenceDirectory) {
    hash_digest_field(hasher, reference.id().as_bytes());
    hash_digest_field(hasher, reference_scope_digest(reference).as_bytes());
}

fn hash_digest_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn git_diff_version(
    workspace: &ManagedWorkspace,
    arguments: &NormalizedGitDiffArguments,
    resolved_base: Option<&str>,
    resolved_head: Option<&str>,
    baseline: Option<&str>,
    window: &DiffWindow,
) -> String {
    let mut hasher = diff_query_hasher(
        workspace,
        arguments.path.as_ref().map(WorkspaceRelativePathV1::as_str),
        arguments.staged,
    );
    if resolved_base.is_none() && resolved_head.is_none() {
        return local_patch_version(hasher, &window.raw_digest);
    }
    match resolved_base {
        Some(commit) => {
            hash_digest_field(&mut hasher, &[1]);
            hash_digest_field(&mut hasher, commit.as_bytes());
        }
        None => hash_digest_field(&mut hasher, &[0]),
    }
    if let Some(head) = resolved_head {
        hash_digest_field(&mut hasher, b"committed-comparison");
        hash_digest_field(&mut hasher, head.as_bytes());
        hash_digest_field(&mut hasher, &[u8::from(arguments.merge_base)]);
        hash_digest_field(
            &mut hasher,
            baseline
                .expect("a committed comparison has a baseline")
                .as_bytes(),
        );
    }
    hash_digest_field(&mut hasher, &window.raw_digest);
    format!("sha256:{:x}", hasher.finalize())
}

fn diff_query_hasher(workspace: &ManagedWorkspace, path: Option<&str>, staged: bool) -> Sha256 {
    let mut hasher = Sha256::new();
    hasher.update(b"codepursuit-git-diff-version-v1\0");
    hash_digest_field(
        &mut hasher,
        workspace.binding().workspace_id().as_str().as_bytes(),
    );
    hash_digest_field(&mut hasher, workspace.binding().root_identity().as_bytes());
    hash_digest_field(&mut hasher, path.unwrap_or(".").as_bytes());
    hash_digest_field(&mut hasher, &[u8::from(staged)]);
    hasher
}

fn local_patch_version(mut hasher: Sha256, digest: &[u8]) -> String {
    hash_digest_field(&mut hasher, &[0]);
    hash_digest_field(&mut hasher, digest);
    format!("sha256:{:x}", hasher.finalize())
}

pub(crate) fn review_patch_version(
    workspace: &ManagedWorkspace,
    path: Option<&str>,
    staged: bool,
    bytes: &[u8],
) -> String {
    local_patch_version(
        diff_query_hasher(workspace, path, staged),
        &Sha256::digest(bytes),
    )
}

pub(crate) fn reference_resource(
    reference: &ReferenceDirectory,
    path: Option<&str>,
    access: &str,
) -> String {
    format!(
        "reference:{}:{}:{}:{access}",
        reference.id(),
        reference_scope_digest(reference),
        path.unwrap_or("."),
    )
}

fn reference_content_version(
    reference: &ReferenceDirectory,
    path: &WorkspaceRelativePathV1,
    content_read_version: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"skein-reference-content-version-v1\0");
    hash_digest_field(&mut hasher, reference.id().as_bytes());
    hash_digest_field(&mut hasher, reference_scope_digest(reference).as_bytes());
    hash_digest_field(&mut hasher, path.as_str().as_bytes());
    hash_digest_field(&mut hasher, content_read_version.as_bytes());
    format!("reference-sha256:{:x}", hasher.finalize())
}

fn optional_workspace_path(
    path: Option<String>,
) -> Result<Option<WorkspaceRelativePathV1>, BuiltinToolError> {
    path.filter(|path| path != ".")
        .map(WorkspaceRelativePathV1::new)
        .transpose()
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

fn serialize_arguments(arguments: &impl Serialize) -> Result<String, BuiltinToolError> {
    serde_json::to_string(arguments)
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

fn current_tool_schema() -> u16 {
    BUILTIN_TOOL_SCHEMA_VERSION
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn default_process_output_read_bytes() -> u32 {
    DEFAULT_PROCESS_OUTPUT_READ_BYTES
}

fn default_process_timeout_milliseconds() -> u64 {
    DEFAULT_PROCESS_TIMEOUT_MILLISECONDS
}

fn require_schema(observed: u16) -> Result<(), BuiltinToolError> {
    if observed != BUILTIN_TOOL_SCHEMA_VERSION {
        return Err(BuiltinToolError::UnsupportedSchema { observed });
    }
    Ok(())
}

#[derive(Debug)]
pub enum BuiltinToolError {
    UnsupportedOperation(String),
    UnsupportedSchema {
        observed: u16,
    },
    InvalidArguments(String),
    IntentMismatch,
    ManagedBaseChanged,
    ManagedEffectRequiresRuntime,
    SkillReadRequiresRuntime,
    UserInteractionRequiresRuntime,
    GoalReportRequiresRuntime,
    Workspace(WorkspaceFsError),
    NonUtf8WorkspaceText {
        path: WorkspaceRelativePathV1,
    },
    NonUtf8DirectoryEntry {
        directory: Option<WorkspaceRelativePathV1>,
    },
    Process(ProcessExecutionError),
    Result(InvalidToolResult),
}

impl fmt::Display for BuiltinToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedOperation(operation) => {
                write!(formatter, "unsupported Builtin operation {operation}")
            }
            Self::UnsupportedSchema { observed } => {
                write!(formatter, "unsupported Builtin tool schema {observed}")
            }
            Self::InvalidArguments(message) => {
                write!(formatter, "invalid Builtin tool arguments: {message}")
            }
            Self::IntentMismatch => write!(
                formatter,
                "Builtin ToolIntent does not exactly match its canonical plan"
            ),
            Self::ManagedBaseChanged => write!(
                formatter,
                "managed mutation target changed after its canonical plan"
            ),
            Self::ManagedEffectRequiresRuntime => formatter.write_str(
                "managed Workspace effects must execute through the durable mutation runtime",
            ),
            Self::SkillReadRequiresRuntime => {
                formatter.write_str("skill.read must execute through its authorized Session scope")
            }
            Self::UserInteractionRequiresRuntime => {
                formatter.write_str("user.ask must execute through the Runtime user handoff")
            }
            Self::GoalReportRequiresRuntime => {
                formatter.write_str("agent.goal.report must execute through the Session Goal store")
            }
            Self::Workspace(error) => write!(formatter, "Workspace tool failed: {error}"),
            Self::NonUtf8WorkspaceText { path } => write!(
                formatter,
                "workspace.read only supports UTF-8 text; {} is not UTF-8",
                path.as_str()
            ),
            Self::NonUtf8DirectoryEntry { directory } => match directory {
                Some(directory) => write!(
                    formatter,
                    "workspace.list encountered a non-UTF-8 entry in {}",
                    directory.as_str()
                ),
                None => write!(
                    formatter,
                    "workspace.list encountered a non-UTF-8 entry at the Workspace root"
                ),
            },
            Self::Process(error) => write!(formatter, "process.run failed: {error}"),
            Self::Result(error) => write!(formatter, "Builtin tool result failed: {error}"),
        }
    }
}

impl Error for BuiltinToolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(error) => Some(error),
            Self::Process(error) => Some(error),
            Self::Result(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WorkspaceFsError> for BuiltinToolError {
    fn from(error: WorkspaceFsError) -> Self {
        Self::Workspace(error)
    }
}

impl From<ProcessExecutionError> for BuiltinToolError {
    fn from(error: ProcessExecutionError) -> Self {
        Self::Process(error)
    }
}

impl From<InvalidToolResult> for BuiltinToolError {
    fn from(error: InvalidToolResult) -> Self {
        Self::Result(error)
    }
}

#[cfg(test)]
mod tests {
    mod search_pages;
    use super::*;
    use codepursuit_platform::ProcessOutputStream;

    fn git_worktree_fixture() -> (
        tempfile::TempDir,
        ManagedWorkspace,
        ManagedWorkspace,
        String,
    ) {
        let dir = tempfile::tempdir().unwrap();
        // Checkout supplies the index. Moving only the detached HEAD leaves two distinct diffs.
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir.path())
            .current_dir(dir.path())
            .args([
                "-ec",
                r#"
                umask 077
                git init -q --template= main
                cd main
                git config user.name Fixture
                git config user.email fixture@example.invalid
                revision() {
                    blob=$(echo "$1" | git hash-object -w --stdin)
                    tree=$(printf '100644 blob %s\ttracked.txt\n' "$blob" | git mktree)
                    git commit-tree "$tree" -m "$1"
                }
                base=$(revision base)
                staged=$(revision staged)
                git worktree add -q --detach ../topic "$staged"
                git -C ../topic update-ref --no-deref HEAD "$base"
                echo working > ../topic/tracked.txt
                echo "$staged"
            "#,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let open = |name| {
            ManagedWorkspace::open(dir.path().join(name), WorkspaceId::new(name).unwrap()).unwrap()
        };
        let main = open("main");
        let topic = open("topic");
        let head = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        (dir, main, topic, head)
    }

    #[test]
    fn git_worktree_status_and_both_diffs_follow_the_selected_root() {
        let (dir, main, topic, _) = git_worktree_fixture();
        let index = dir.path().join("main/.git/worktrees/topic/index");
        let before = std::fs::read(&index).unwrap();
        for (primary, linked) in [(&main, &topic), (&topic, &main)] {
            let planner = BuiltinToolPlanner::new(primary).with_linked_workspace(Some(linked));
            let executor = BuiltinToolExecutor::new(primary).with_linked_workspace(Some(linked));
            let query = |operation, args: serde_json::Value| {
                let intent = planner
                    .plan_intent(
                        &ModelAttemptId::new("git-query").unwrap(),
                        ToolCallId::new("query").unwrap(),
                        operation,
                        &args.to_string(),
                    )
                    .unwrap();
                assert!(
                    intent
                        .resources()
                        .iter()
                        .any(|r| r == "git_worktree:main:topic:read")
                );
                let result = executor.execute_intent(&intent).unwrap();
                assert_eq!(result.outcome(), EffectOutcome::Applied, "{result:?}");
                result.result().content().as_str().to_owned()
            };
            let status = query(
                GIT_STATUS_OPERATION,
                serde_json::json!({"workspace_id":"topic"}),
            );
            assert!(status.contains("MM tracked.txt"), "{status}");
            for (staged, expected) in [(true, "-base\n+staged\n"), (false, "-staged\n+working\n")] {
                let diff = query(
                    GIT_DIFF_OPERATION,
                    serde_json::json!({"workspace_id":"topic","staged":staged}),
                );
                assert!(diff.contains(expected), "{diff}");
            }
        }
        assert_eq!(std::fs::read(index).unwrap(), before);
    }

    #[test]
    fn git_worktree_bad_registration_rejects_only_the_query() {
        let (dir, main, topic, _) = git_worktree_fixture();
        let planner = BuiltinToolPlanner::new(&topic).with_linked_workspace(Some(&main));
        let admin = dir.path().join("main/.git/worktrees/topic");
        for (name, missing) in [("commondir", false), ("gitdir", false), ("commondir", true)] {
            let file = admin.join(name);
            let original = std::fs::read(&file).unwrap();
            if missing {
                std::fs::remove_file(&file).unwrap();
            } else {
                std::fs::write(&file, "wrong\n").unwrap();
            }
            let error = planner
                .plan_intent(
                    &ModelAttemptId::new("bad-registration").unwrap(),
                    ToolCallId::new("status").unwrap(),
                    GIT_STATUS_OPERATION,
                    "{}",
                )
                .unwrap_err();
            let error = runtime_planning_error(error);
            assert_eq!(
                error.kind(),
                &RuntimePortErrorKind::ToolPlanningRejected,
                "{error}"
            );
            assert!(error.detail().contains("Git worktree"), "{error}");
            assert!(!error.detail().contains("process.run"), "{error}");
            std::fs::write(file, original).unwrap();
        }
    }

    #[test]
    fn git_worktree_snapshot_read_survives_missing_registration() {
        let (dir, main, topic, head) = git_worktree_fixture();
        let planner = BuiltinToolPlanner::new(&main).with_linked_workspace(Some(&topic));
        let executor = BuiltinToolExecutor::new(&main).with_linked_workspace(Some(&topic));
        let attempt = ModelAttemptId::new("snapshot").unwrap();
        let plan = |call, args: &serde_json::Value| {
            planner
                .plan_intent(
                    &attempt,
                    ToolCallId::new(call).unwrap(),
                    GIT_DIFF_OPERATION,
                    &args.to_string(),
                )
                .unwrap()
        };
        let mut args = serde_json::json!({
            "workspace_id":"topic", "head":head, "staged":false, "empty_tree":true,
            "snapshot":"capture", "byte_count":4
        });
        let captured = executor
            .execute_intent_with_attempt(&plan("capture", &args), Some(&attempt))
            .unwrap();
        let text = captured.result().content().as_str();
        let header = crate::git_diff::DiffPageHeader::parse(text, "topic").expect(text);
        args["snapshot"] = "read".into();
        args["diff_version"] = header.field("diff_version").unwrap().into();
        args["snapshot_id"] = header.field("snapshot_id").unwrap().into();
        args["byte_offset"] = 4.into();
        args["byte_count"] = 1024.into();
        std::fs::remove_file(dir.path().join("main/.git/worktrees/topic/commondir")).unwrap();
        let intent = plan("read", &args);
        assert!(
            !intent
                .resources()
                .iter()
                .any(|r| r.starts_with("git_worktree:"))
        );
        let read = executor.execute_intent(&intent).unwrap();
        let text = read.result().content().as_str();
        assert!(
            text.contains("output_source: captured\n") && text.contains("+staged\n"),
            "{text}"
        );
    }

    #[test]
    fn git_diff_page_shrinks_on_utf8_boundaries_for_expanded_stderr() {
        let stdout = "💩".repeat(13_000);
        let mut capture = DiffCapture::new(0, MAX_DIFF_PAGE_BYTES);
        capture.push(stdout.as_bytes());
        let window = capture.finish();
        assert_eq!(window.text.len(), MAX_DIFF_PAGE_BYTES);
        let mut stderr = HeadTailCapture::new(10 * 1024);
        stderr.push(&vec![0xff; 10 * 1024]);
        let stderr = stderr.finish();
        let result = render_git_diff_page(
            "workspace_id: test\n",
            &format!("sha256:{}", "0".repeat(64)),
            0,
            &window,
            &stderr,
        )
        .unwrap();
        assert!(result.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, streams) = result.split_once("\n\nstdout:\n").unwrap();
        let (page, stderr_text) = streams.rsplit_once("\n\nstderr:\n").unwrap();
        assert!(!page.is_empty() && page.len() < MAX_DIFF_PAGE_BYTES);
        assert!(stdout.starts_with(page));
        assert!(stdout.is_char_boundary(page.len()));
        assert!(stderr_text.contains('�'));
        let value = |name: &str| {
            header
                .lines()
                .find_map(|line| {
                    line.strip_prefix(name)
                        .and_then(|rest| rest.strip_prefix(": "))
                })
                .unwrap()
                .parse::<usize>()
                .unwrap()
        };
        assert_eq!(value("returned_bytes"), page.len());
        assert_eq!(value("next_byte"), page.len());
        assert_eq!(value("stdout_omitted_bytes"), stdout.len() - page.len());
    }

    #[test]
    fn workspace_resource_percent_encodes_root_ids_and_preserves_colon_paths() {
        let workspace_id = WorkspaceId::new("team:app/雪").unwrap();
        let resource = workspace_resource(&workspace_id, "src/file:name.rs", "managed-write");
        assert_eq!(
            resource,
            "workspace:team%3Aapp%2F%E9%9B%AA:src/file:name.rs:managed-write"
        );
        assert_eq!(
            workspace_id_resource_component(&workspace_id),
            "team%3Aapp%2F%E9%9B%AA"
        );
        assert_eq!(
            parse_workspace_resource(&resource),
            Some((
                "team:app/雪".to_owned(),
                "src/file:name.rs",
                "managed-write"
            ))
        );
        assert_eq!(
            workspace_resource(&WorkspaceId::new("safe-id_.~").unwrap(), "path", "read"),
            "workspace:safe-id_.~:path:read"
        );
    }

    #[test]
    fn git_and_process_resources_use_the_canonical_encoded_workspace_id_component() {
        let root = temporary_root("colon-id-resources");
        let primary = ManagedWorkspace::open(&root, WorkspaceId::new("team:app").unwrap()).unwrap();
        let planner = BuiltinToolPlanner::new(&primary);
        let git_status = planner
            .plan_intent(
                &ModelAttemptId::new("colon-id-git-attempt").unwrap(),
                ToolCallId::new("colon-id-git-call").unwrap(),
                GIT_STATUS_OPERATION,
                r#"{"schema_version":1}"#,
            )
            .unwrap();
        assert_eq!(git_status.resources()[0], "git:team%3Aapp:.:status");

        let process = planner
            .plan_intent(
                &ModelAttemptId::new("colon-id-process-attempt").unwrap(),
                ToolCallId::new("colon-id-process-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["team:app"],"cwd_workspace_id":"team:app"}"#,
            )
            .unwrap();
        assert!(
            process
                .resources()
                .contains(&"process_cwd:team%3Aapp:.".to_owned()),
            "{:?}",
            process.resources()
        );
        drop(primary);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_relative_path_keeps_primary_and_linked_root_identity_distinct() {
        let primary_root = temporary_root("same-path-primary");
        let linked_root = temporary_root("same-path-linked");
        std::fs::write(primary_root.join("same.txt"), "primary contents\n").unwrap();
        std::fs::write(linked_root.join("same.txt"), "linked contents\n").unwrap();
        let primary =
            ManagedWorkspace::open(&primary_root, WorkspaceId::new("team:app").unwrap()).unwrap();
        let linked =
            ManagedWorkspace::open(&linked_root, WorkspaceId::new("library").unwrap()).unwrap();

        let primary_intent = BuiltinToolPlanner::new(&primary)
            .with_linked_workspace(Some(&linked))
            .plan_intent(
                &ModelAttemptId::new("same-path-primary-attempt").unwrap(),
                ToolCallId::new("same-path-primary-call").unwrap(),
                WORKSPACE_READ_OPERATION,
                r#"{"path":"same.txt"}"#,
            )
            .unwrap();
        let linked_intent = BuiltinToolPlanner::new(&primary)
            .with_linked_workspace(Some(&linked))
            .plan_intent(
                &ModelAttemptId::new("same-path-linked-attempt").unwrap(),
                ToolCallId::new("same-path-linked-call").unwrap(),
                WORKSPACE_READ_OPERATION,
                r#"{"workspace_id":"library","path":"same.txt"}"#,
            )
            .unwrap();

        assert_eq!(
            primary_intent.principal().workspace_id().as_str(),
            "team:app"
        );
        assert_eq!(
            linked_intent.principal().workspace_id().as_str(),
            "team:app"
        );
        assert_eq!(
            primary_intent.resources(),
            &["workspace:team%3Aapp:same.txt:read".to_owned()]
        );
        assert_eq!(
            linked_intent.resources(),
            &["workspace:library:same.txt:read".to_owned()]
        );
        let primary_execution = BuiltinToolExecutor::new(&primary)
            .with_linked_workspace(Some(&linked))
            .execute_intent(&primary_intent)
            .unwrap();
        let ToolResultContent::Text(primary_text) = primary_execution.result().content() else {
            panic!("workspace.read returns text");
        };
        assert!(primary_text.contains("primary contents"));
        let primary_read_version = primary_text
            .lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .unwrap();
        let linked_execution = BuiltinToolExecutor::new(&primary)
            .with_linked_workspace(Some(&linked))
            .execute_intent(&linked_intent)
            .unwrap();
        let ToolResultContent::Text(linked_text) = linked_execution.result().content() else {
            panic!("workspace.read returns text");
        };
        assert!(linked_text.contains("linked contents"));

        let cross_root_intent = BuiltinToolPlanner::new(&primary)
            .with_linked_workspace(Some(&linked))
            .plan_intent(
                &ModelAttemptId::new("same-path-cross-root-attempt").unwrap(),
                ToolCallId::new("same-path-cross-root-call").unwrap(),
                WORKSPACE_READ_OPERATION,
                &serde_json::json!({
                    "workspace_id": "library",
                    "path": "same.txt",
                    "read_version": primary_read_version,
                })
                .to_string(),
            )
            .unwrap();
        let cross_root_execution = BuiltinToolExecutor::new(&primary)
            .with_linked_workspace(Some(&linked))
            .execute_intent(&cross_root_intent)
            .unwrap();
        assert_eq!(cross_root_execution.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(cross_root_error) = cross_root_execution.result().content()
        else {
            panic!("cross-root read version mismatch returns a scoped failure");
        };
        let cross_root_error: serde_json::Value = serde_json::from_str(cross_root_error).unwrap();
        assert_eq!(cross_root_error["workspace_id"], "library");
        assert_eq!(cross_root_error["error"], "version_changed");

        let linked_version = linked_text
            .lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .unwrap();
        for (version, succeeds) in [(linked_version, true), (primary_read_version, false)] {
            let page = BuiltinToolPlanner::new(&primary)
                .with_linked_workspace(Some(&linked))
                .plan_intent(
                    &ModelAttemptId::new("linked-byte-attempt").unwrap(),
                    ToolCallId::new("linked-byte-call").unwrap(),
                    WORKSPACE_READ_OPERATION,
                    &serde_json::json!({
                        "workspace_id":"library", "path":"same.txt",
                        "byte_offset":7, "read_version":version,
                    })
                    .to_string(),
                )
                .unwrap();
            assert_eq!(
                page.resources(),
                &["workspace:library:same.txt:read".to_owned()]
            );
            let page = BuiltinToolExecutor::new(&primary)
                .with_linked_workspace(Some(&linked))
                .execute_intent(&page)
                .unwrap();
            if succeeds {
                let ToolResultContent::Text(text) = page.result().content() else {
                    panic!("linked byte page returns text");
                };
                assert_eq!(text.split_once("\n\n").unwrap().1, "contents\n");
            } else {
                assert_eq!(page.outcome(), EffectOutcome::Failed);
                let ToolResultContent::Json(error) = page.result().content() else {
                    panic!("cross-workspace byte page returns a scoped failure");
                };
                let error: serde_json::Value = serde_json::from_str(error).unwrap();
                assert_eq!(error["error"], "version_changed");
            }
        }

        std::fs::remove_dir_all(primary_root).unwrap();
        std::fs::remove_dir_all(linked_root).unwrap();
    }

    #[test]
    fn native_search_cancellation_stops_within_the_current_file() {
        let path =
            std::env::temp_dir().join(format!("codepursuit-search-cancel-{}", std::process::id()));
        std::fs::write(&path, "needle first\nneedle second\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let cancellation = ProcessCancellation::default();
        let cancel_on_output = cancellation.clone();
        let output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync> =
            Arc::new(move |_| cancel_on_output.cancel());
        let mut capture = HeadTailCapture::new(1024);
        assert_eq!(
            search_discovery_file(
                Path::new("source.txt"),
                &file,
                &SearchMatcher::new("needle").unwrap(),
                &mut |line_number, line| {
                    emit_search_record(
                        Path::new("source.txt"),
                        line_number,
                        line,
                        false,
                        &mut capture,
                        &output,
                    );
                },
                &cancellation,
                &mut SearchScan::default(),
            )
            .unwrap(),
            SearchFileStatus::Cancelled
        );
        assert_eq!(capture.finish().bytes(), b"source.txt:1:needle first\n");

        drop(file);
        std::fs::write(&path, b"needle first \xff \xe7\x95\x8c\nneedle second\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let cancellation = ProcessCancellation::default();
        let mut page_capture = DiffCapture::new(0, 4);
        let mut omissions = SearchScan::new(true);
        let mut matched_lines = Vec::new();
        let status = search_discovery_file(
            Path::new("source.txt"),
            &file,
            &SearchMatcher::new("needle").unwrap(),
            &mut |line_number, line| {
                matched_lines.push(line_number);
                page_capture.push(&search_record(
                    Path::new("source.txt"),
                    line_number,
                    line,
                    false,
                ));
                cancellation.cancel();
            },
            &cancellation,
            &mut omissions,
        )
        .unwrap();
        assert_eq!(status, SearchFileStatus::Cancelled);
        assert_eq!(matched_lines, [1]);

        let window = page_capture.finish();
        let displayed_first = "source.txt:1:needle first � 界\n";
        assert_ne!(
            displayed_first.len(),
            b"source.txt:1:needle first \xff \xe7\x95\x8c\n".len()
        );
        assert_eq!(window.size_bytes, displayed_first.len() as u64);
        assert_eq!(window.text, "sour");
        let result = cancelled_search_page(
            "workspace_id: test\n",
            WORKSPACE_SEARCH_OPERATION,
            &window,
            0,
            &omissions,
        )
        .unwrap();
        assert_eq!(result.outcome(), EffectOutcome::Cancelled);
        let ToolResultContent::Text(text) = result.result().content() else {
            panic!("cancelled search page returns text");
        };
        let (header, body) = text.split_once("\n\nresults:\n").unwrap();
        assert!(body.is_empty());
        assert!(header.lines().any(|line| line == "scan_complete: false"));
        assert!(header.lines().any(|line| line == "output_truncated: true"));
        let expected_omitted = format!("output_omitted_bytes: {}", displayed_first.len());
        assert!(header.lines().any(|line| line == expected_omitted.as_str()));
        for field in ["search_version: ", "next_byte: ", "eof: "] {
            assert!(!header.lines().any(|line| line.starts_with(field)));
        }

        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn draining_an_overlong_line_observes_cancellation_and_read_errors() {
        struct InterruptingReader {
            inner: io::Cursor<Vec<u8>>,
            calls: usize,
            fail: bool,
            cancellation: ProcessCancellation,
        }

        impl io::Read for InterruptingReader {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                io::Read::read(&mut self.inner, bytes)
            }
        }

        impl BufRead for InterruptingReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                self.calls += 1;
                if self.calls == 10 {
                    if self.fail {
                        return Err(io::Error::other("drain failed"));
                    }
                    self.cancellation.cancel();
                }
                let available = self.inner.fill_buf()?;
                Ok(&available[..available.len().min(8 * 1024)])
            }

            fn consume(&mut self, amount: usize) {
                self.inner.consume(amount);
            }
        }

        for fail in [false, true] {
            let cancellation = ProcessCancellation::default();
            let mut reader = InterruptingReader {
                inner: io::Cursor::new(vec![b'x'; MAX_DISCOVERY_LINE_BYTES + 3 * 8 * 1024]),
                calls: 0,
                fail,
                cancellation: cancellation.clone(),
            };
            let mut line = Vec::new();
            let result = read_discovery_line(
                &mut reader,
                &mut line,
                &SearchMatcher::new("needle.*").unwrap(),
                false,
                &cancellation,
            );
            if fail {
                assert_eq!(result.unwrap_err().to_string(), "drain failed");
                assert!(!cancellation.is_cancelled());
            } else {
                assert_eq!(result.unwrap(), DiscoveryLineStatus::Cancelled);
                assert!(cancellation.is_cancelled());
            }
            assert_eq!(reader.calls, 10);
            assert_eq!(line.len(), MAX_DISCOVERY_LINE_BYTES);
            assert!(line.capacity() <= MAX_DISCOVERY_LINE_BYTES);
        }
    }

    #[test]
    fn search_omission_locations_count_escaped_bytes_at_the_limit() {
        let overhead = "omitted_line: ".len() + ":12\n".len() + 4;
        let path_bytes = MAX_DISCOVERY_OMITTED_LINE_BYTES - overhead;
        let component = format!("{}/", "x".repeat(200));
        let prefix = component.repeat(path_bytes / component.len());
        let control_path = format!("{}{}\n", prefix, "x".repeat(path_bytes - prefix.len()));
        let exact_entry = format!("omitted_line: {:?}:12\n", Path::new(&control_path));
        assert_eq!(exact_entry.len(), MAX_DISCOVERY_OMITTED_LINE_BYTES);

        let mut exact = SearchScan::default();
        exact.record(Path::new(&control_path), 12, true);
        exact.record(Path::new("short"), 13, true);
        let summary = exact.render();
        assert!(summary.contains("overlong_lines_skipped: 2\n"));
        assert!(summary.contains("overlong_line_files_affected: 2\n"));
        assert!(summary.contains("omitted_lines_unlisted: 1\n"));
        assert!(summary.contains(&exact_entry));
        assert!(!summary.contains("omitted_line: short:13\n"));
        assert_eq!(exact.location_bytes, MAX_DISCOVERY_OMITTED_LINE_BYTES);

        let mut over = SearchScan::default();
        over.record(Path::new(&format!("x{control_path}")), 12, true);
        over.record(Path::new("short"), 13, true);
        let summary = over.render();
        assert!(summary.contains("overlong_line_files_affected: 2\n"));
        assert!(summary.contains("omitted_lines_unlisted: 1\n"));
        assert!(summary.contains("omitted_line: short:13\n"));
        assert_eq!(over.locations.len(), 1);
    }

    #[test]
    fn search_preserves_previous_matches_and_omissions_when_nul_interrupts_a_long_line() {
        let root = temporary_root("search-long-nul");
        let mut contents = b"needle first\n".to_vec();
        contents.extend_from_slice(&vec![b'x'; MAX_DISCOVERY_LINE_BYTES + 1]);
        contents.extend_from_slice(b"\nneedle middle\n");
        contents.extend_from_slice(&vec![b'x'; MAX_DISCOVERY_LINE_BYTES + 8 * 1024]);
        contents.extend_from_slice(b"\0unfinished\nneedle after\n");
        std::fs::write(root.join("source.rs"), contents).unwrap();
        let workspace = ManagedWorkspace::open(
            &root,
            WorkspaceId::new("search-long-nul-workspace").unwrap(),
        )
        .unwrap();
        let intent = plan_with_references(
            &workspace,
            &[],
            "search-long-nul",
            WORKSPACE_SEARCH_OPERATION,
            r#"{"pattern":"needl[eE]"}"#,
        )
        .unwrap();
        let execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&intent)
            .unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Text(text) = execution.result().content() else {
            panic!("workspace.search returns text");
        };
        assert!(text.contains("scan_complete: false\n"));
        assert!(text.contains("overlong_lines_skipped: 1\n"));
        assert!(text.contains("overlong_line_files_affected: 1\n"));
        assert!(text.contains("omitted_line: source.rs:2\n"));
        assert!(text.contains("binary_files_detected: 1\n"));
        assert!(text.contains("source.rs:1:needle first\n"));
        assert!(text.contains("source.rs:3:needle middle\n"));
        assert!(!text.contains("omitted_line: source.rs:4\n"));
        assert!(!text.contains("needle after"));
        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_shell_process_result_keeps_scope_failure_and_both_streams() {
        let workspace = workspace();
        let shell = LocalShellStartedPayload {
            turn_id: TurnId::new("local-shell-process-result-turn").unwrap(),
            command: "printf 'shell-out-marker\\n'; printf 'shell-err-marker\\n' >&2; exit 7"
                .to_owned(),
            scope: LocalShellScope::Host,
        };
        let (outcome, result) = execute_local_shell_process(
            &workspace,
            &shell,
            &[],
            &ProcessCancellation::default(),
            BTreeMap::new(),
            default_host_process_environment(),
            |_| {},
        )
        .expect("guarded local shell process starts");

        assert_eq!(outcome, EffectOutcome::Failed);
        assert_eq!(result.sensitivity(), ToolResultSensitivity::Workspace);
        assert_eq!(
            result.injection_boundary(),
            ToolResultInjectionBoundary::ToolOutput
        );
        let ToolResultContent::Json(json) = result.content() else {
            panic!("local shell result is process JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["sandbox"], "guarded");
        assert_eq!(value["filesystem"], "host");
        assert_eq!(value["network"], "host");
        assert_eq!(value["termination"], "exited");
        assert_eq!(value["exit_code"], 7);
        assert_eq!(value["stdout_capture_end"], "eof");
        assert_eq!(value["stderr_capture_end"], "eof");
        assert_eq!(value["stdout"], "shell-out-marker\n");
        assert_eq!(value["stderr"], "shell-err-marker\n");
        assert_eq!(value["stdout_omitted_bytes"], 0);
        assert_eq!(value["stderr_omitted_bytes"], 0);
        assert_eq!(value["stdout_artifact_unavailable"], false);
        assert_eq!(value["stderr_artifact_unavailable"], false);
        assert!(value.get("stdout_read").is_none());
        assert!(value.get("stderr_read").is_none());
        assert!(value.get("output_references").is_none());
    }

    #[test]
    fn local_shell_inline_truncation_reports_unavailable_output_artifact() {
        let workspace = workspace();
        let output = "x".repeat(MAX_PROCESS_INLINE_BYTES + 128);
        let command = format!("printf '%s' '{output}'");
        let shell = LocalShellStartedPayload {
            turn_id: TurnId::new("local-shell-process-truncated-turn").unwrap(),
            command,
            scope: LocalShellScope::Host,
        };
        let (outcome, result) = execute_local_shell_process(
            &workspace,
            &shell,
            &[],
            &ProcessCancellation::default(),
            BTreeMap::new(),
            default_host_process_environment(),
            |_| {},
        )
        .expect("guarded local shell process starts");

        assert_eq!(outcome, EffectOutcome::Applied);
        let ToolResultContent::Json(json) = result.content() else {
            panic!("local shell result is process JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["stdout_artifact_unavailable"], true);
        assert!(value["stdout_omitted_bytes"].as_u64().unwrap() > 0);
        assert_eq!(value["stderr_artifact_unavailable"], false);
        assert!(value.get("output_references").is_none());
    }

    #[test]
    fn local_shell_process_cancellation_stops_the_command_after_live_output() {
        let workspace = Arc::new(workspace());
        let shell = LocalShellStartedPayload {
            turn_id: TurnId::new("local-shell-process-cancel-turn").unwrap(),
            command: "printf 'shell-ready-marker\\n'; sleep 2; printf 'shell-late-marker\\n'"
                .to_owned(),
            scope: LocalShellScope::Host,
        };
        let cancellation = ProcessCancellation::default();
        let worker_cancellation = cancellation.clone();
        let worker_workspace = Arc::clone(&workspace);
        let (ready_sender, ready_receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            execute_local_shell_process(
                worker_workspace.as_ref(),
                &shell,
                &[],
                &worker_cancellation,
                BTreeMap::new(),
                default_host_process_environment(),
                move |chunk| {
                    if chunk.stream == ProcessOutputStream::Stdout
                        && String::from_utf8_lossy(&chunk.bytes).contains("shell-ready-marker")
                    {
                        let _ = ready_sender.send(());
                    }
                },
            )
        });
        let observed_ready = ready_receiver.recv_timeout(Duration::from_secs(3)).is_ok();
        cancellation.cancel();
        let result = worker.join().expect("local shell worker does not panic");

        assert!(observed_ready, "the child started and produced live output");
        let (outcome, result) = result.expect("cancelled shell returns a terminal result");
        assert_eq!(outcome, EffectOutcome::Cancelled);
        let ToolResultContent::Json(json) = result.content() else {
            panic!("local shell result is process JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["termination"], "cancelled");
        assert!(
            value["stdout"]
                .as_str()
                .unwrap()
                .contains("shell-ready-marker")
        );
        assert!(
            !value["stdout"]
                .as_str()
                .unwrap()
                .contains("shell-late-marker")
        );
    }
    use codepursuit_protocol::ToolResultContent;

    fn workspace() -> ManagedWorkspace {
        ManagedWorkspace::open(
            std::env::current_dir().expect("test process has a current directory"),
            WorkspaceId::new("interaction-tools-workspace")
                .expect("fixed WorkspaceId is non-empty"),
        )
        .expect("test current directory opens as a managed Workspace")
    }

    fn temporary_root(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-tools-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&root).expect("reference fixture root is unused");
        root
    }

    fn plan_with_references(
        workspace: &ManagedWorkspace,
        references: &[ReferenceDirectory],
        call: &str,
        operation: &str,
        arguments: &str,
    ) -> Result<ToolIntent, BuiltinToolError> {
        BuiltinToolPlanner::new(workspace)
            .with_references(references)
            .plan_intent(
                &ModelAttemptId::new(format!("{call}-attempt"))
                    .expect("test attempt ID is non-empty"),
                ToolCallId::new(format!("{call}-call")).expect("test tool call ID is non-empty"),
                operation,
                arguments,
            )
    }

    fn plan(operation: &str, arguments: &str) -> Result<ToolIntent, BuiltinToolError> {
        BuiltinToolPlanner::new(&workspace()).plan_intent(
            &ModelAttemptId::new("interaction-attempt").expect("fixed ModelAttemptId is non-empty"),
            ToolCallId::new("interaction-call").expect("fixed ToolCallId is non-empty"),
            operation,
            arguments,
        )
    }

    #[test]
    fn list_pages_keep_linked_workspace_and_reference_scopes_separate() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let root = Cleanup(temporary_root("list-scopes"));
        let primary_root = root.0.join("primary");
        let linked_root = root.0.join("linked");
        let first_root = root.0.join("reference-one");
        let second_root = root.0.join("reference-two");
        for path in [&primary_root, &linked_root, &first_root, &second_root] {
            std::fs::create_dir(path).unwrap();
            std::fs::create_dir(path.join("alpha")).unwrap();
            std::fs::create_dir(path.join("beta")).unwrap();
            for index in 0..129 {
                std::fs::write(path.join("alpha").join(format!("{index:03}.txt")), "").unwrap();
            }
        }
        let primary =
            ManagedWorkspace::open(&primary_root, WorkspaceId::new("list-primary").unwrap())
                .unwrap();
        let linked =
            ManagedWorkspace::open(&linked_root, WorkspaceId::new("list-linked").unwrap()).unwrap();
        let references = vec![
            ReferenceDirectory::open("library", &first_root).unwrap(),
            ReferenceDirectory::open("consumer", &second_root).unwrap(),
        ];
        let planner = BuiltinToolPlanner::new(&primary)
            .with_linked_workspace(Some(&linked))
            .with_references(&references);
        let executor = BuiltinToolExecutor::new(&primary)
            .with_linked_workspace(Some(&linked))
            .with_references(&references);
        let plan = |operation: &str, arguments: serde_json::Value| {
            planner
                .plan_intent(
                    &ModelAttemptId::new("list-scopes-attempt").unwrap(),
                    ToolCallId::new("list-scopes-call").unwrap(),
                    operation,
                    &arguments.to_string(),
                )
                .unwrap()
        };
        let invoke = |operation: &str, arguments: serde_json::Value| {
            let execution = executor
                .execute_intent(&plan(operation, arguments))
                .unwrap();
            let ToolResultContent::Json(encoded) = execution.result().content() else {
                panic!("list returns JSON")
            };
            assert!(encoded.len() <= MAX_TOOL_RESULT_BYTES);
            let result: serde_json::Value = serde_json::from_str(encoded).unwrap();
            (execution.outcome(), result)
        };

        let reference_root = plan(
            REFERENCE_LIST_OPERATION,
            serde_json::json!({"reference":"library", "cursor":null}),
        );
        assert_eq!(
            reference_root.normalized_arguments(),
            r#"{"schema_version":1,"reference":"library","path":null}"#
        );
        assert_eq!(
            reference_root.effect().recovery(),
            &EffectRecovery::SafeRetry
        );
        let (outcome, root_page) = invoke(
            REFERENCE_LIST_OPERATION,
            serde_json::json!({"reference":"library"}),
        );
        assert_eq!(outcome, EffectOutcome::Applied);
        assert_eq!(root_page["path"], ".");
        assert_eq!(root_page["truncated"], false);
        assert!(root_page.get("next_cursor").is_none());

        let mut cursors = Vec::new();
        for (operation, mut arguments) in [
            (
                WORKSPACE_LIST_OPERATION,
                serde_json::json!({"path":"alpha"}),
            ),
            (
                WORKSPACE_LIST_OPERATION,
                serde_json::json!({"workspace_id":"list-linked", "path":"alpha"}),
            ),
            (
                REFERENCE_LIST_OPERATION,
                serde_json::json!({"reference":"library", "path":"alpha"}),
            ),
            (
                REFERENCE_LIST_OPERATION,
                serde_json::json!({"reference":"consumer", "path":"alpha"}),
            ),
        ] {
            let (outcome, first) = invoke(operation, arguments.clone());
            assert_eq!(outcome, EffectOutcome::Applied);
            assert_eq!(first["entries"].as_array().unwrap().len(), 128);
            assert_eq!(first["truncated"], true);
            let cursor = first["next_cursor"].as_str().unwrap().to_owned();
            arguments["cursor"] = serde_json::json!(cursor);
            let (outcome, next) = invoke(operation, arguments);
            assert_eq!(outcome, EffectOutcome::Applied);
            assert_eq!(next["entries"].as_array().unwrap().len(), 1);
            assert_eq!(next["entries"][0]["name"], "128.txt");
            assert_eq!(next["truncated"], false);
            assert!(next.get("next_cursor").is_none());
            cursors.push(cursor);
        }

        for (operation, arguments) in [
            (
                WORKSPACE_LIST_OPERATION,
                serde_json::json!({"workspace_id":"list-linked", "path":"alpha", "cursor":cursors[0]}),
            ),
            (
                WORKSPACE_LIST_OPERATION,
                serde_json::json!({"path":"beta", "cursor":cursors[0]}),
            ),
            (
                REFERENCE_LIST_OPERATION,
                serde_json::json!({"reference":"library", "path":"alpha", "cursor":cursors[0]}),
            ),
            (
                WORKSPACE_LIST_OPERATION,
                serde_json::json!({"path":"alpha", "cursor":cursors[2]}),
            ),
            (
                REFERENCE_LIST_OPERATION,
                serde_json::json!({"reference":"consumer", "path":"alpha", "cursor":cursors[2]}),
            ),
            (
                REFERENCE_LIST_OPERATION,
                serde_json::json!({"reference":"library", "path":"beta", "cursor":cursors[2]}),
            ),
        ] {
            let (outcome, result) = invoke(operation, arguments);
            assert_eq!(outcome, EffectOutcome::Failed);
            assert_eq!(result["error"], "version_changed");
        }

        std::fs::rename(
            first_root.join("alpha/000.txt"),
            first_root.join("alpha/new.txt"),
        )
        .unwrap();
        let (outcome, result) = invoke(
            REFERENCE_LIST_OPERATION,
            serde_json::json!({"reference":"library", "path":"alpha", "cursor":cursors[2]}),
        );
        assert_eq!(outcome, EffectOutcome::Failed);
        assert_eq!(result["error"], "version_changed");

        let list = reference_tool_definitions(&["library".to_owned()])
            .into_iter()
            .find(|tool| tool.name() == REFERENCE_LIST_OPERATION)
            .unwrap();
        assert!(list.description().contains("same reference and path"));
        assert_eq!(
            list.input_schema()["properties"]["cursor"]["type"],
            "string"
        );
        assert_eq!(
            list.input_schema()["properties"]["cursor"]["maxLength"],
            MAX_LIST_CURSOR_BYTES
        );
    }

    #[test]
    fn reference_search_continues_after_omission_and_supports_current_line_reads() {
        let workspace_root = temporary_root("reference-search-workspace");
        let reference_root = temporary_root("reference-search-root");
        let mut contents = b"needle before\n".to_vec();
        contents.extend_from_slice(&vec![b'x'; MAX_DISCOVERY_LINE_BYTES]);
        contents.extend_from_slice(b"long-tail\nneedle after\n");
        std::fs::write(reference_root.join("source.txt"), contents).unwrap();
        std::fs::write(reference_root.join("raw.bin"), b"needle raw \xff\n").unwrap();
        std::fs::write(reference_root.join(".hidden.txt"), "needle hidden\n").unwrap();
        std::fs::write(reference_root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(reference_root.join("ignored.txt"), "needle ignored\n").unwrap();
        let workspace = ManagedWorkspace::open(
            &workspace_root,
            WorkspaceId::new("reference-search-workspace").unwrap(),
        )
        .unwrap();
        let references = vec![ReferenceDirectory::open("library", &reference_root).unwrap()];
        let execute = |intent: &ToolIntent| {
            BuiltinToolExecutor::new(&workspace)
                .with_references(&references)
                .execute_intent(intent)
                .unwrap()
        };
        let search = plan_with_references(
            &workspace,
            &references,
            "reference-search-overlong",
            REFERENCE_SEARCH_OPERATION,
            r#"{"reference":"library","pattern":"needl[eE]"}"#,
        )
        .unwrap();
        let result = execute(&search);
        assert_eq!(result.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Text(text) = result.result().content() else {
            panic!("reference.search returns text");
        };
        assert!(text.contains("reference: library\npath: .\n"));
        assert!(text.contains("scan_complete: false\n"));
        assert!(text.contains("overlong_lines_skipped: 1\n"));
        assert!(text.contains("overlong_line_files_affected: 1\n"));
        assert!(text.contains("omitted_line: source.txt:2\n"));
        assert!(text.contains("binary_files_detected: 0\n"));
        assert!(text.contains("source.txt:1:needle before\n"));
        assert!(text.contains("source.txt:3:needle after\n"));
        assert!(text.contains("raw.bin:1:needle raw \u{fffd}\n"));
        assert!(text.contains(".hidden.txt:1:needle hidden\n"));
        assert!(!text.contains("ignored.txt:1:needle ignored"));

        let locations = plan_with_references(
            &workspace,
            &references,
            "reference-search-locations",
            REFERENCE_SEARCH_OPERATION,
            r#"{"reference":"library","path":"source.txt","pattern":"needl[eE]","locations_only":true}"#,
        )
        .unwrap();
        let locations = execute(&locations);
        assert_eq!(locations.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Text(locations_text) = locations.result().content() else {
            panic!("reference.search returns text");
        };
        assert!(locations_text.contains("scan_complete: false\n"));
        assert!(locations_text.contains("omitted_line: source.txt:2\n"));
        assert_eq!(
            locations_text.split_once("\n\nresults:\n").unwrap().1,
            "source.txt:1\nsource.txt:3\n"
        );

        let explicit = plan_with_references(
            &workspace,
            &references,
            "reference-search-ignored-file",
            REFERENCE_SEARCH_OPERATION,
            r#"{"reference":"library","path":"ignored.txt","include":"ignored.txt","pattern":"needle"}"#,
        )
        .unwrap();
        let explicit = execute(&explicit);
        let ToolResultContent::Text(explicit_text) = explicit.result().content() else {
            panic!("reference.search returns text");
        };
        assert!(explicit_text.contains("scan_complete: true\n"));
        assert!(explicit_text.contains("ignored.txt:1:needle ignored\n"));

        let metadata = plan_with_references(
            &workspace,
            &references,
            "reference-search-metadata",
            REFERENCE_READ_OPERATION,
            r#"{"reference":"library","path":"source.txt","metadata_only":true}"#,
        )
        .unwrap();
        let metadata = execute(&metadata);
        let ToolResultContent::Text(metadata_text) = metadata.result().content() else {
            panic!("reference metadata read returns text");
        };
        let version = metadata_text
            .lines()
            .find_map(|line| line.strip_prefix("content_version: "))
            .expect("metadata read returns the current content version");
        let line_read = plan_with_references(
            &workspace,
            &references,
            "reference-search-line-read",
            REFERENCE_READ_OPERATION,
            &serde_json::json!({
                "reference": "library",
                "path": "source.txt",
                "line_start": 2,
                "line_count": 1,
                "content_version": version,
            })
            .to_string(),
        )
        .unwrap();
        let line_read = execute(&line_read);
        let ToolResultContent::Text(line_text) = line_read.result().content() else {
            panic!("reference.read returns text");
        };
        assert!(line_text.contains("final_line_truncated: true\n"));
        assert_eq!(
            line_text
                .lines()
                .find_map(|line| line.strip_prefix("content_version: ")),
            Some(version)
        );
        let next_byte: usize = line_text
            .lines()
            .find_map(|line| line.strip_prefix("next_byte: "))
            .expect("truncated line returns a byte continuation")
            .parse()
            .unwrap();
        let byte_read = plan_with_references(
            &workspace,
            &references,
            "reference-search-byte-read",
            REFERENCE_READ_OPERATION,
            &serde_json::json!({
                "reference": "library",
                "path": "source.txt",
                "byte_offset": next_byte,
                "content_version": version,
            })
            .to_string(),
        )
        .unwrap();
        let byte_read = execute(&byte_read);
        let ToolResultContent::Text(byte_text) = byte_read.result().content() else {
            panic!("reference byte read returns text");
        };
        assert!(byte_text.contains("long-tail\nneedle after\n"));
        assert!(byte_text.contains("eof: true\n"));

        let definitions = reference_tool_definitions(&["library".to_owned()]);
        let description = definitions
            .iter()
            .find(|definition| definition.name() == REFERENCE_SEARCH_OPERATION)
            .unwrap()
            .description();
        assert!(description.contains("Rust bytes regular expression"));
        assert!(description.contains("non-UTF-8 bytes"));
        assert!(description.contains(".gitignore"));
        assert!(description.contains("hidden files"));
        assert!(description.contains("metadata_only=true"));
        assert!(description.contains("line_start"));
        assert!(description.contains("content_version"));
        assert!(description.contains("next_byte"));

        drop(references);
        drop(workspace);
        std::fs::remove_dir_all(workspace_root).unwrap();
        std::fs::remove_dir_all(reference_root).unwrap();
    }

    #[test]
    fn reference_read_tools_keep_root_provenance_and_separate_page_versions() {
        let workspace_root = temporary_root("workspace");
        let first_root = temporary_root("reference-one");
        let second_root = temporary_root("reference-two");
        let content = "shared-marker\nsecond-line\n";
        std::fs::write(workspace_root.join("same.txt"), content).unwrap();
        std::fs::write(first_root.join("same.txt"), content).unwrap();
        std::fs::write(second_root.join("same.txt"), content).unwrap();
        let workspace = ManagedWorkspace::open(
            &workspace_root,
            WorkspaceId::new("reference-tools-workspace").unwrap(),
        )
        .unwrap();
        let references = vec![
            ReferenceDirectory::open("library", &first_root).unwrap(),
            ReferenceDirectory::open("consumer", &second_root).unwrap(),
        ];
        let executor = |intent: &ToolIntent| {
            BuiltinToolExecutor::new(&workspace)
                .with_references(&references)
                .execute_intent(intent)
                .unwrap()
        };

        let read_intent = plan_with_references(
            &workspace,
            &references,
            "reference-read-page-one",
            REFERENCE_READ_OPERATION,
            r#"{"reference":"library","path":"same.txt","line_count":1}"#,
        )
        .unwrap();
        assert_eq!(read_intent.resources().len(), 1);
        assert!(read_intent.resources()[0].contains("reference:library:"));
        assert_eq!(
            read_intent.normalized_arguments(),
            r#"{"schema_version":1,"reference":"library","path":"same.txt","line_start":1,"line_count":1}"#
        );
        let read = executor(&read_intent);
        let ToolResultContent::Text(read_text) = read.result().content() else {
            panic!("reference.read returns text");
        };
        assert!(read_text.contains("reference: library\npath: same.txt\n"));
        assert!(read_text.contains("1: shared-marker"));
        let content_version = read_text
            .lines()
            .find_map(|line| line.strip_prefix("content_version: "))
            .expect("reference.read returns its domain-bound page version");
        assert!(content_version.starts_with("reference-sha256:"));

        let second_page = plan_with_references(
            &workspace,
            &references,
            "reference-read-page-two",
            REFERENCE_READ_OPERATION,
            &serde_json::json!({
                "reference": "library",
                "path": "same.txt",
                "line_start": 2,
                "line_count": 1,
                "content_version": content_version,
            })
            .to_string(),
        )
        .unwrap();
        let second_page = executor(&second_page);
        let ToolResultContent::Text(second_text) = second_page.result().content() else {
            panic!("reference.read returns text");
        };
        assert!(second_text.contains("2: second-line"));

        let other_root = plan_with_references(
            &workspace,
            &references,
            "reference-read-other-root",
            REFERENCE_READ_OPERATION,
            r#"{"reference":"consumer","path":"same.txt","line_count":1}"#,
        )
        .unwrap();
        let other_root = executor(&other_root);
        let ToolResultContent::Text(other_text) = other_root.result().content() else {
            panic!("reference.read returns text");
        };
        let other_content_version = other_text
            .lines()
            .find_map(|line| line.strip_prefix("content_version: "))
            .expect("second reference returns its own content version");
        assert_ne!(content_version, other_content_version);
        let cross_root_page = plan_with_references(
            &workspace,
            &references,
            "reference-read-cross-root-page",
            REFERENCE_READ_OPERATION,
            &serde_json::json!({
                "reference": "library",
                "path": "same.txt",
                "line_start": 2,
                "line_count": 1,
                "content_version": other_content_version,
            })
            .to_string(),
        )
        .unwrap();
        let cross_root_page = executor(&cross_root_page);
        assert_eq!(cross_root_page.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(cross_root_error) = cross_root_page.result().content() else {
            panic!("cross-root pagination mismatch returns a scoped failure");
        };
        let cross_root_error: serde_json::Value = serde_json::from_str(cross_root_error).unwrap();
        assert_eq!(cross_root_error["reference"], "library");
        assert_eq!(cross_root_error["path"], "same.txt");
        assert_eq!(cross_root_error["error"], "version_changed");

        for (version, succeeds) in [(content_version, true), (other_content_version, false)] {
            let page = plan_with_references(
                &workspace,
                &references,
                "reference-read-byte-page",
                REFERENCE_READ_OPERATION,
                &serde_json::json!({
                    "reference":"library", "path":"same.txt",
                    "byte_offset":7, "content_version":version,
                })
                .to_string(),
            )
            .unwrap();
            assert!(page.resources()[0].contains("reference:library:"));
            assert_eq!(page.effect().recovery(), &EffectRecovery::SafeRetry);
            let page = executor(&page);
            if succeeds {
                let ToolResultContent::Text(text) = page.result().content() else {
                    panic!("reference byte page returns text");
                };
                assert_eq!(text.split_once("\n\n").unwrap().1, "marker\nsecond-line\n");
            } else {
                assert_eq!(page.outcome(), EffectOutcome::Failed);
                let ToolResultContent::Json(error) = page.result().content() else {
                    panic!("cross-reference byte page returns a scoped failure");
                };
                let error: serde_json::Value = serde_json::from_str(error).unwrap();
                assert_eq!(error["reference"], "library");
                assert_eq!(error["error"], "version_changed");
            }
        }
        for arguments in [
            serde_json::json!({"reference":"library","path":"same.txt","byte_offset":1}),
            serde_json::json!({"reference":"library","path":"same.txt","byte_count":4}),
            serde_json::json!({"reference":"library","path":"same.txt","byte_offset":0,"line_start":1}),
            serde_json::json!({"reference":"library","path":"same.txt","byte_offset":0,"metadata_only":true}),
        ] {
            assert!(
                plan_with_references(
                    &workspace,
                    &references,
                    "reference-invalid-byte",
                    REFERENCE_READ_OPERATION,
                    &arguments.to_string(),
                )
                .is_err()
            );
        }

        let main_root = plan_with_references(
            &workspace,
            &references,
            "workspace-read-same-name",
            WORKSPACE_READ_OPERATION,
            r#"{"path":"same.txt","line_count":1}"#,
        )
        .unwrap();
        let main_root = executor(&main_root);
        let ToolResultContent::Text(main_text) = main_root.result().content() else {
            panic!("workspace.read returns text");
        };
        let workspace_version = main_text
            .lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .expect("workspace.read retains its mutation version");
        assert!(workspace_version.starts_with("sha256:"));
        assert_ne!(workspace_version, content_version);
        assert_ne!(workspace_version, other_content_version);
        let write_error = plan_with_references(
            &workspace,
            &references,
            "workspace-write-reference-version",
            WORKSPACE_WRITE_OPERATION,
            &serde_json::json!({
                "path": "same.txt",
                "content": "must not write",
                "read_version": content_version,
            })
            .to_string(),
        )
        .expect_err("reference page tokens cannot authorize managed Workspace writes");
        assert!(matches!(write_error, BuiltinToolError::InvalidArguments(_)));

        let list = plan_with_references(
            &workspace,
            &references,
            "reference-list",
            REFERENCE_LIST_OPERATION,
            r#"{"reference":"library"}"#,
        )
        .map(|intent| executor(&intent))
        .unwrap();
        let ToolResultContent::Json(list_json) = list.result().content() else {
            panic!("reference.list returns JSON");
        };
        let list_value: serde_json::Value = serde_json::from_str(list_json).unwrap();
        assert_eq!(list_value["reference"], "library");
        assert_eq!(list_value["path"], ".");
        assert_eq!(list_value["entries"][0]["name"], "same.txt");

        let glob = plan_with_references(
            &workspace,
            &references,
            "reference-glob",
            REFERENCE_GLOB_OPERATION,
            r#"{"reference":"library","pattern":"same.txt"}"#,
        )
        .map(|intent| executor(&intent))
        .unwrap();
        let ToolResultContent::Text(glob_text) = glob.result().content() else {
            panic!("reference.glob returns text");
        };
        assert!(glob_text.contains("reference: library\npath: .\n"));
        assert!(glob_text.contains("results:\nsame.txt\n"));

        let search = plan_with_references(
            &workspace,
            &references,
            "reference-search",
            REFERENCE_SEARCH_OPERATION,
            r#"{"reference":"library","pattern":"shared-marker"}"#,
        )
        .map(|intent| executor(&intent))
        .unwrap();
        let ToolResultContent::Text(search_text) = search.result().content() else {
            panic!("reference.search returns text");
        };
        assert!(search_text.contains("reference: library\npath: .\n"));
        assert!(search_text.contains("same.txt:1:shared-marker"));

        assert!(matches!(
            plan_with_references(
                &workspace,
                &references,
                "reference-unknown-id",
                REFERENCE_LIST_OPERATION,
                r#"{"reference":"missing"}"#,
            ),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            plan_with_references(
                &workspace,
                &references,
                "reference-path-escape",
                REFERENCE_READ_OPERATION,
                r#"{"reference":"library","path":"../outside.txt"}"#,
            ),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
        assert!(reference_tool_definitions(&[]).is_empty());
        let definitions = reference_tool_definitions(&["library".to_owned()]);
        assert_eq!(definitions.len(), 4);
        let schema = definitions[0].input_schema();
        assert_eq!(schema["properties"]["byte_offset"]["minimum"], 0);
        assert_eq!(schema["properties"]["byte_count"]["minimum"], 4);
        assert_eq!(schema["properties"]["byte_count"]["maximum"], 49152);

        std::fs::write(first_root.join("same.txt"), "changed").unwrap();
        let stale = plan_with_references(
            &workspace,
            &references,
            "reference-byte-stale",
            REFERENCE_READ_OPERATION,
            &serde_json::json!({
                "reference":"library", "path":"same.txt", "byte_offset":7,
                "content_version":content_version,
            })
            .to_string(),
        )
        .unwrap();
        let stale = executor(&stale);
        assert_eq!(stale.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(error) = stale.result().content() else {
            panic!("changed reference returns a scoped failure");
        };
        let error: serde_json::Value = serde_json::from_str(error).unwrap();
        assert_eq!(error["error"], "version_changed");

        assert!(!main_text.contains("reference:"));
        drop(references);
        drop(workspace);
        std::fs::remove_dir_all(workspace_root).unwrap();
        std::fs::remove_dir_all(first_root).unwrap();
        std::fs::remove_dir_all(second_root).unwrap();
    }

    fn running_background_task(
        task_id: &str,
        program: &str,
    ) -> codepursuit_storage::BackgroundProcessTask {
        codepursuit_storage::BackgroundProcessTask {
            task_id: task_id.to_owned(),
            turn_id: "turn-test".to_owned(),
            attempt_id: "attempt-test".to_owned(),
            tool_call_id: "call-test".to_owned(),
            effect_id: "effect-test".to_owned(),
            intent_digest: format!("sha256:{}", "0".repeat(64)),
            program: program.to_owned(),
            cwd: None,
            sandbox_level: "strong".to_owned(),
            filesystem_scope: "workspace".to_owned(),
            network_scope: "denied".to_owned(),
            timeout_ms: 5_000,
            state: codepursuit_storage::BackgroundProcessTaskState::Running,
            ready: true,
            terminal_json: None,
            created_at_milliseconds: 0,
            updated_at_milliseconds: 0,
        }
    }

    #[test]
    fn process_task_status_monitor_error_without_termination_is_unknown() {
        // monitor_background_process_with_output marks the snapshot complete
        // when monitoring fails (for example, child.try_wait returns an I/O
        // error), before recording any confirmed termination.
        assert_eq!(task_state(None, true), ("outcome_unknown", None));
    }

    #[test]
    fn process_task_status_wait_is_bounded_canonical_and_safe_retry() {
        let immediate = plan(
            PROCESS_TASK_STATUS_OPERATION,
            r#"{"task_id":"status-task"}"#,
        )
        .unwrap();
        let zero = plan(
            PROCESS_TASK_STATUS_OPERATION,
            r#"{"task_id":"status-task","wait_ms":0}"#,
        )
        .unwrap();
        assert_eq!(
            immediate.normalized_arguments(),
            r#"{"schema_version":1,"task_id":"status-task"}"#
        );
        assert_eq!(immediate, zero);
        assert_eq!(
            immediate.digest().as_str(),
            "sha256:8c0c70663976cc961eddcc34d96a9d4a0b475cdb45f7eda36adebbf479c667f5"
        );

        for wait_ms in [1, 30_000] {
            let waited = plan(
                PROCESS_TASK_STATUS_OPERATION,
                &serde_json::json!({"task_id":"status-task", "wait_ms":wait_ms}).to_string(),
            )
            .unwrap();
            assert_eq!(
                waited.normalized_arguments(),
                format!(r#"{{"schema_version":1,"task_id":"status-task","wait_ms":{wait_ms}}}"#)
            );
            assert_ne!(waited.digest(), immediate.digest());
            assert_eq!(waited.resources(), immediate.resources());
            assert_eq!(
                waited.egress_destinations(),
                immediate.egress_destinations()
            );
            assert_eq!(waited.effect().recovery(), &EffectRecovery::SafeRetry);
        }
        for arguments in [
            r#"{"task_id":"status-task","wait_ms":-1}"#,
            r#"{"task_id":"status-task","wait_ms":30001}"#,
            r#"{"task_id":"status-task","wait_ms":1.5}"#,
            r#"{"task_id":"status-task","wait_ms":null}"#,
            r#"{"task_id":"status-task","wait_ms":"1"}"#,
        ] {
            assert!(matches!(
                plan(PROCESS_TASK_STATUS_OPERATION, arguments),
                Err(BuiltinToolError::InvalidArguments(_))
            ));
        }
    }

    #[test]
    fn process_task_status_wait_returns_for_gate_deadline_and_cancellation() {
        use std::sync::mpsc;
        use std::time::Instant;

        fn json_result(execution: BuiltinToolExecution) -> serde_json::Value {
            assert_eq!(execution.outcome(), EffectOutcome::Applied);
            let ToolResultContent::Json(json) = execution.result().content() else {
                panic!("status returns JSON");
            };
            serde_json::from_str(json).unwrap()
        }

        let root = tempfile::tempdir().unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("status-wait").unwrap()).unwrap(),
        );
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let task_id = "status-gate";
        registry.cache_task(running_background_task(task_id, "/bin/sh"));
        let planner = BuiltinToolPlanner::new(&workspace);
        let intent = |call: &str, operation: &str, arguments: &str| {
            planner
                .plan_intent(
                    &ModelAttemptId::new("status-wait-attempt").unwrap(),
                    ToolCallId::new(call).unwrap(),
                    operation,
                    arguments,
                )
                .unwrap()
        };
        let start = intent(
            "status-start",
            VERIFICATION_RUN_OPERATION,
            r#"{"argv":["/bin/sh","-c","printf x >> starts; while [ ! -f release ]; do /bin/sleep 0.01; done; printf done; exit 7"],"timeout_ms":10000,"background":true}"#,
        );
        let start_executor = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), Some(task_id.to_owned()));
        assert_eq!(
            start_executor.execute_intent(&start).unwrap().outcome(),
            EffectOutcome::Applied
        );
        let executor = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), None);

        let deadline = intent(
            "status-deadline",
            PROCESS_TASK_STATUS_OPERATION,
            r#"{"task_id":"status-gate","wait_ms":120}"#,
        );
        let started = Instant::now();
        let result = json_result(executor.execute_intent(&deadline).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(90));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(result["state"], "running");
        assert_eq!(result["complete"], false);

        // A failed launch acknowledgement can leave a terminal row alongside
        // its live handle until the owner stops and removes that handle.
        let mut unknown = running_background_task(task_id, "/bin/sh");
        unknown.state = codepursuit_storage::BackgroundProcessTaskState::OutcomeUnknown;
        registry.cache_task(unknown);
        let unknown_status = intent(
            "status-unknown-live",
            PROCESS_TASK_STATUS_OPERATION,
            r#"{"task_id":"status-gate","wait_ms":2000}"#,
        );
        let started = Instant::now();
        let result = json_result(executor.execute_intent(&unknown_status).unwrap());
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(result["state"], "running");
        registry.cache_task(running_background_task(task_id, "/bin/sh"));

        let wait = intent(
            "status-cancel",
            PROCESS_TASK_STATUS_OPERATION,
            r#"{"task_id":"status-gate","wait_ms":4000}"#,
        );
        let cancellation = executor.cancellation();
        std::thread::scope(|scope| {
            let (started_sender, started_receiver) = mpsc::sync_channel(1);
            let (result_sender, result_receiver) = mpsc::sync_channel(1);
            let executor = &executor;
            let wait = &wait;
            scope.spawn(move || {
                started_sender.send(()).unwrap();
                result_sender.send(executor.execute_intent(wait)).unwrap();
            });
            started_receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
            assert!(matches!(
                result_receiver.recv_timeout(Duration::from_millis(80)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            cancellation.cancel();
            let result = json_result(
                result_receiver
                    .recv_timeout(Duration::from_secs(1))
                    .expect("cancelled status wait leaves promptly")
                    .unwrap(),
            );
            assert_eq!(result["state"], "running");
            assert_eq!(result["complete"], false);
        });

        let executor = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), None);
        let wait = intent(
            "status-release",
            PROCESS_TASK_STATUS_OPERATION,
            r#"{"task_id":"status-gate","wait_ms":4000}"#,
        );
        std::thread::scope(|scope| {
            let (started_sender, started_receiver) = mpsc::sync_channel(1);
            let (result_sender, result_receiver) = mpsc::sync_channel(1);
            let executor = &executor;
            let wait = &wait;
            scope.spawn(move || {
                started_sender.send(()).unwrap();
                result_sender.send(executor.execute_intent(wait)).unwrap();
            });
            started_receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
            assert!(matches!(
                result_receiver.recv_timeout(Duration::from_millis(80)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            std::fs::write(root.path().join("release"), b"").unwrap();
            let result = json_result(
                result_receiver
                    .recv_timeout(Duration::from_secs(2))
                    .expect("status observes the completed task")
                    .unwrap(),
            );
            assert_eq!(result["state"], "exited");
            assert_eq!(result["complete"], true);
            assert_eq!(result["exit_code"], 7);
        });
        assert_eq!(std::fs::read(root.path().join("starts")).unwrap(), b"x");
        let output = registry.join(task_id).unwrap();
        assert_eq!(output.stdout().bytes(), b"done");
        registry.remove(task_id);
    }

    #[test]
    fn process_task_status_wait_does_not_delay_unavailable_or_settled_tasks() {
        use codepursuit_storage::BackgroundProcessTaskState;
        use std::time::Instant;

        let root = tempfile::tempdir().unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("status-cached").unwrap())
                .unwrap(),
        );
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let mut exited = running_background_task("exited", "/bin/true");
        exited.state = BackgroundProcessTaskState::Exited;
        exited.terminal_json =
            Some(r#"{"exit_code":7,"output_mode":"combined_terminal"}"#.to_owned());
        registry.cache_task(exited);
        let mut unknown = running_background_task("unknown", "/bin/true");
        unknown.state = BackgroundProcessTaskState::OutcomeUnknown;
        registry.cache_task(unknown);
        registry.cache_task(running_background_task("no-handle", "/bin/true"));
        let planner = BuiltinToolPlanner::new(&workspace);
        let executor = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), None);
        for (task_id, expected, outcome) in [
            ("exited", "exited", EffectOutcome::Applied),
            ("unknown", "outcome_unknown", EffectOutcome::Applied),
            ("no-handle", "running", EffectOutcome::Applied),
            ("missing", "task_unavailable", EffectOutcome::Failed),
        ] {
            let intent = planner
                .plan_intent(
                    &ModelAttemptId::new("cached-status-attempt").unwrap(),
                    ToolCallId::new("cached-status-call").unwrap(),
                    PROCESS_TASK_STATUS_OPERATION,
                    &serde_json::json!({"task_id":task_id, "wait_ms":30000}).to_string(),
                )
                .unwrap();
            let started = Instant::now();
            let result = executor.execute_intent(&intent).unwrap();
            assert!(started.elapsed() < Duration::from_secs(1));
            assert_eq!(result.outcome(), outcome);
            let ToolResultContent::Json(json) = result.result().content() else {
                panic!("status returns JSON");
            };
            let json: serde_json::Value = serde_json::from_str(json).unwrap();
            assert_eq!(
                json[if task_id == "missing" {
                    "error"
                } else {
                    "state"
                }],
                expected
            );
            if task_id == "exited" {
                assert_eq!(json["exit_code"], 7);
                assert_eq!(json["output_mode"], "combined_terminal");
            }
        }
    }

    #[test]
    fn skill_read_plan_canonicalizes_relative_resources_as_safe_reads() {
        let intent = plan(
            SKILL_READ_OPERATION,
            r#"{"name":"review","relative_path":"references/checklist.md","offset":49151,"read_version":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}"#,
        )
        .expect("skill.read is planned as a scoped read");

        assert_eq!(intent.normalized_operation(), SKILL_READ_OPERATION);
        assert_eq!(
            intent.normalized_arguments(),
            r#"{"schema_version":1,"name":"review","relative_path":"references/checklist.md","offset":49151,"read_version":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}"#
        );
        assert_eq!(
            intent.resources(),
            &["skill:review:references/checklist.md"]
        );
        assert!(intent.egress_destinations().is_empty());
        assert_eq!(intent.effects()[0].recovery(), &EffectRecovery::SafeRetry);
        let arguments = skill_read_arguments(&intent).expect("normalized args revalidate");
        assert_eq!(arguments.name(), "review");
        assert_eq!(arguments.relative_path(), Some("references/checklist.md"));
        assert_eq!(arguments.offset(), 49151);
        assert_eq!(
            arguments.read_version(),
            Some("sha256:0000000000000000000000000000000000000000000000000000000000000000")
        );

        let default = plan(SKILL_READ_OPERATION, r#"{"name":"review"}"#)
            .expect("omitting relative_path selects the Skill document");
        assert_eq!(
            default.normalized_arguments(),
            r#"{"schema_version":1,"name":"review"}"#
        );
        assert_eq!(default.resources(), &["skill:review:SKILL.md"]);

        assert!(
            plan(
                SKILL_READ_OPERATION,
                r#"{"name":"review","relative_path":"references/checklist.md","offset":1}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn skill_read_rejects_paths_outside_the_skill_directory() {
        for path in [
            "/etc/passwd",
            "../other/SKILL.md",
            "references/../../other.txt",
            "C:\\Users\\private\\notes.txt",
            "C:/Users/private/notes.txt",
            "\\\\server\\share\\notes.txt",
            "references\\notes.txt",
        ] {
            let arguments =
                serde_json::json!({"name": "review", "relative_path": path}).to_string();
            assert!(
                plan(SKILL_READ_OPERATION, &arguments).is_err(),
                "accepted outside Skill path {path:?}"
            );
        }
    }

    #[test]
    fn web_read_plans_local_safe_retry_with_exact_source_and_bounded_pages() {
        let intent = plan(
            WEB_READ_OPERATION,
            r#"{"attempt_id":"source-attempt","effect_id":"source-effect"}"#,
        )
        .unwrap();
        let normalized: serde_json::Value =
            serde_json::from_str(intent.normalized_arguments()).unwrap();
        assert_eq!(normalized["attempt_id"], "source-attempt");
        assert_eq!(normalized["effect_id"], "source-effect");
        assert_eq!(normalized["byte_offset"], 0);
        assert_eq!(normalized["byte_count"], 49_152);
        assert!(intent.egress_destinations().is_empty());
        assert_eq!(intent.effects().len(), 1);
        assert_eq!(intent.effects()[0].recovery(), &EffectRecovery::SafeRetry);

        for arguments in [
            r#"{"attempt_id":"a","effect_id":"b","byte_count":0}"#,
            r#"{"attempt_id":"a","effect_id":"b","byte_count":3}"#,
            r#"{"attempt_id":"a","effect_id":"b","byte_count":49153}"#,
            r#"{"attempt_id":"a","effect_id":"b","byte_offset":-1}"#,
            r#"{"attempt_id":"","effect_id":"b"}"#,
            r#"{"attempt_id":"a","effect_id":"b","unexpected":true}"#,
        ] {
            assert!(plan(WEB_READ_OPERATION, arguments).is_err(), "{arguments}");
        }
        assert!(
            plan(
                WEB_READ_OPERATION,
                r#"{"attempt_id":"a","effect_id":"b","byte_count":4}"#,
            )
            .is_ok()
        );
        let first = plan(
            WEB_READ_OPERATION,
            r#"{"attempt_id":"a:b","effect_id":"c"}"#,
        )
        .unwrap();
        let second = plan(
            WEB_READ_OPERATION,
            r#"{"attempt_id":"a","effect_id":"b:c"}"#,
        )
        .unwrap();
        assert_ne!(first.resources(), second.resources());
    }

    #[test]
    fn web_fetch_intent_binds_canonical_url_origin_and_manual_recovery() {
        let intent = plan(
            "web.fetch",
            r#"{"url":"HTTPS://Example.COM:443/docs?q=rust"}"#,
        )
        .expect("web.fetch URL is canonicalized during planning");
        let canonical = "https://example.com/docs?q=rust";
        assert_eq!(
            intent.normalized_arguments(),
            r#"{"url":"https://example.com/docs?q=rust"}"#
        );
        assert_eq!(intent.resources(), &[canonical.to_owned()]);
        assert_eq!(
            intent.egress_destinations(),
            &["https://example.com".to_owned()]
        );
        assert_eq!(
            intent.effects()[0].recovery(),
            &EffectRecovery::ManualRecovery
        );
    }

    #[test]
    fn web_fetch_select_is_optional_canonical_and_part_of_exact_intent() {
        let default = plan("web.fetch", r#"{"url":"HTTPS://Example.COM:443/docs"}"#)
            .expect("URL-only web.fetch remains valid");
        let selected = plan(
            "web.fetch",
            r#"{"url":"HTTPS://Example.COM:443/docs","select":["Path.parent","Path.resolve"]}"#,
        )
        .expect("web.fetch accepts bounded literal selectors");

        assert_eq!(
            default.normalized_arguments(),
            r#"{"url":"https://example.com/docs"}"#
        );
        assert_eq!(
            selected.normalized_arguments(),
            r#"{"url":"https://example.com/docs","select":["Path.parent","Path.resolve"]}"#
        );
        assert!(crate::web_fetch::is_exact_intent(&default));
        assert!(crate::web_fetch::is_exact_intent(&selected));
        assert_ne!(
            default.normalized_arguments(),
            selected.normalized_arguments(),
            "the selected literals are part of the canonical intent identity"
        );
        assert_eq!(default.resources(), selected.resources());
        assert_eq!(
            default.egress_destinations(),
            selected.egress_destinations()
        );

        let different_selection = plan(
            "web.fetch",
            r#"{"url":"https://example.com/docs","select":["Path.read_text"]}"#,
        )
        .unwrap();
        assert!(crate::web_fetch::is_exact_intent(&different_selection));
        assert_ne!(
            selected.normalized_arguments(),
            different_selection.normalized_arguments(),
            "changing a selector changes the canonical intent"
        );
    }

    #[test]
    fn web_fetch_select_validates_count_nonempty_and_utf8_byte_limit() {
        for select in [
            serde_json::json!([]),
            serde_json::json!([""]),
            serde_json::Value::Array(vec![serde_json::json!("needle"); 9]),
            serde_json::json!(["x".repeat(257)]),
            serde_json::json!(["雪".repeat(86)]),
            serde_json::json!(["first\nsecond"]),
            serde_json::json!(["first\rsecond"]),
            serde_json::Value::Null,
        ] {
            let arguments = serde_json::json!({
                "url": "https://example.com/docs",
                "select": select
            });
            assert!(
                matches!(
                    plan("web.fetch", &arguments.to_string()),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "invalid select value accepted: {arguments}"
            );
        }

        let valid_256_bytes = serde_json::json!({
            "url": "https://example.com/docs",
            "select": ["😀".repeat(64)]
        });
        assert!(plan("web.fetch", &valid_256_bytes.to_string()).is_ok());
    }

    #[test]
    fn web_fetch_planning_rejects_non_http_credentials_fragments_and_invalid_authorities() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/a",
            "https://user@example.com/a",
            "https://example.com/a#fragment",
            "https://example.com:invalid/a",
            "https:///missing-host",
        ] {
            assert!(
                matches!(
                    plan("web.fetch", &serde_json::json!({"url": url}).to_string()),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "URL should be rejected: {url}"
            );
        }
    }

    #[test]
    fn process_scope_is_normalized_before_authorization() {
        let default = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000}"#,
        )
        .expect("default process scope is valid");
        assert_eq!(
            default.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000}"#
        );
        assert!(!process_requests_host_scope(&default));

        let full = BuiltinToolPlanner::new(&workspace())
            .with_full_access(true)
            .plan_intent(
                &ModelAttemptId::new("full-process-attempt").unwrap(),
                ToolCallId::new("full-process-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000}"#,
            )
            .expect("full process scope is valid");
        assert_eq!(
            full.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000,"filesystem_scope":"host","network_scope":"host"}"#
        );
        assert!(process_requests_host_scope(&full));

        let full_workspace = BuiltinToolPlanner::new(&workspace())
            .with_full_access(true)
            .plan_intent(
                &ModelAttemptId::new("full-workspace-process-attempt").unwrap(),
                ToolCallId::new("full-workspace-process-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"filesystem_scope":"workspace","network_scope":"denied"}"#,
            )
            .expect("explicit Strong process scope is valid in full mode");
        assert_eq!(
            full_workspace.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000,"filesystem_scope":"workspace","network_scope":"denied"}"#
        );
        assert!(!process_requests_host_scope(&full_workspace));

        let mixed = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"filesystem_scope":"workspace","network_scope":"host"}"#,
        )
        .expect("mixed process scope is valid");
        assert_eq!(
            mixed.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000,"filesystem_scope":"host","network_scope":"host"}"#
        );
        assert!(
            mixed
                .resources()
                .iter()
                .any(|resource| resource == "process_scope:filesystem=host:network=host")
        );
    }

    #[test]
    fn isolated_coding_full_scope_stays_in_the_actual_child_workspace() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let root = Cleanup(temporary_root("isolated-coding-scope"));
        let child_path = root.0.join("child");
        let parent_path = root.0.join("parent");
        std::fs::create_dir(&child_path).unwrap();
        std::fs::create_dir(&parent_path).unwrap();
        std::fs::write(child_path.join("check.txt"), "child\n").unwrap();
        std::fs::write(parent_path.join("check.txt"), "parent\n").unwrap();
        let child =
            ManagedWorkspace::open(&child_path, WorkspaceId::new("isolated-child").unwrap())
                .unwrap();
        let parent =
            ManagedWorkspace::open(&parent_path, WorkspaceId::new("parent-root").unwrap()).unwrap();
        let planner = BuiltinToolPlanner::new(&child)
            .with_linked_workspace(Some(&parent))
            .with_full_access(true)
            .with_isolated_coding_child(true);
        let attempt = ModelAttemptId::new("isolated-scope-attempt").unwrap();
        let call = ToolCallId::new("isolated-scope-call").unwrap();

        for operation in [PROCESS_RUN_OPERATION, VERIFICATION_RUN_OPERATION] {
            let planned = planner
                .plan_intent(
                    &attempt,
                    call.clone(),
                    operation,
                    r#"{"argv":["/bin/true"]}"#,
                )
                .unwrap();
            let args: serde_json::Value =
                serde_json::from_str(planned.normalized_arguments()).unwrap();
            assert_eq!(args["workspace_ids"], serde_json::json!(["isolated-child"]));
            assert_eq!(args["cwd_workspace_id"], "isolated-child");
            assert_eq!(args["filesystem_scope"], "workspace");
            assert_eq!(args["network_scope"], "denied");
            assert!(planned.egress_destinations().is_empty());
            assert!(isolated_coding_process_scope_is_valid(
                &planned,
                child.binding().workspace_id(),
            ));
            assert!(
                planned
                    .resources()
                    .iter()
                    .any(|resource| resource.starts_with("coding_child_root:sha256:"))
            );

            for invalid in [
                r#"{"argv":["/bin/true"],"filesystem_scope":"host"}"#,
                r#"{"argv":["/bin/true"],"network_scope":"host"}"#,
                r#"{"argv":["/bin/true"],"workspace_ids":["parent-root"]}"#,
                r#"{"argv":["/bin/true"],"cwd_workspace_id":"parent-root"}"#,
                r#"{"argv":["/bin/true"],"background":true}"#,
            ] {
                assert!(
                    planner
                        .plan_intent(&attempt, call.clone(), operation, invalid)
                        .is_err(),
                    "{operation}: {invalid}"
                );
            }
            let foreground = BuiltinToolPlanner::new(&child)
                .with_full_access(true)
                .plan_intent(
                    &attempt,
                    call.clone(),
                    operation,
                    r#"{"argv":["/bin/true"]}"#,
                )
                .unwrap();
            assert!(process_requests_host_scope(&foreground));
            assert!(!isolated_coding_process_scope_is_valid(
                &foreground,
                child.binding().workspace_id(),
            ));
        }
        assert!(planner.plan_intent(
            &attempt, call.clone(), VERIFICATION_RUN_OPERATION,
            r#"{"argv":["/bin/true"],"baseline_files":[{"workspace_id":"parent-root","path":"check.txt"}]}"#,
        ).is_err());
        assert!(
            planner
                .plan_intent(
                    &attempt,
                    call,
                    WORKSPACE_READ_OPERATION,
                    r#"{"workspace_id":"parent-root","path":"check.txt"}"#,
                )
                .is_err()
        );
    }

    #[test]
    fn isolated_coding_execution_rejects_root_and_reference_source_drift() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let root = Cleanup(temporary_root("isolated-coding-sources"));
        for name in ["child", "other-child", "reference", "other-reference"] {
            std::fs::create_dir(root.0.join(name)).unwrap();
        }
        let workspace_id = WorkspaceId::new("isolated-source-child").unwrap();
        let child = ManagedWorkspace::open(root.0.join("child"), workspace_id.clone()).unwrap();
        let other_child = ManagedWorkspace::open(root.0.join("other-child"), workspace_id).unwrap();
        let references = [ReferenceDirectory::open("docs", root.0.join("reference")).unwrap()];
        let other_references =
            [ReferenceDirectory::open("docs", root.0.join("other-reference")).unwrap()];
        let attempt = ModelAttemptId::new("isolated-source-attempt").unwrap();
        let call = ToolCallId::new("isolated-source-call").unwrap();
        let intent = BuiltinToolPlanner::new(&child)
            .with_references(&references)
            .with_isolated_coding_child(true)
            .plan_intent(
                &attempt,
                call.clone(),
                PROCESS_RUN_OPERATION,
                r#"{"argv":["/bin/true"]}"#,
            )
            .unwrap();
        let (rebuilt, _) = build_isolated_coding_intent(
            &child,
            None,
            call,
            PROCESS_RUN_OPERATION,
            intent.normalized_arguments(),
            &references,
        )
        .unwrap();
        assert_eq!(rebuilt, intent);
        let changed_root = BuiltinToolExecutor::new(&other_child)
            .with_references(&references)
            .with_isolated_coding_child(true);
        changed_root.cancellation().cancel();
        assert!(matches!(
            changed_root.execute_intent(&intent),
            Err(BuiltinToolError::IntentMismatch)
        ));
        let changed_reference = BuiltinToolExecutor::new(&child)
            .with_references(&other_references)
            .with_isolated_coding_child(true);
        changed_reference.cancellation().cancel();
        assert!(matches!(
            changed_reference.execute_intent(&intent),
            Err(BuiltinToolError::IntentMismatch)
        ));
    }

    #[test]
    fn host_process_intent_discloses_host_tool_paths_without_cargo_registry_mounts() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-toolchain-scope-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let rust = root.join("rust");
        let node = root.join("node");
        let cargo_registry = root.join("cargo-registry");
        let workspace_root = root.join("workspace");
        for path in [&rust, &node, &cargo_registry, &workspace_root] {
            std::fs::create_dir(path).unwrap();
        }
        let mut workspace = ManagedWorkspace::open(
            &workspace_root,
            WorkspaceId::new("toolchain-scope-workspace").unwrap(),
        )
        .unwrap();
        workspace
            .set_process_toolchains(
                codepursuit_platform::ProcessToolchains::open(
                    Some(&rust),
                    Some(&node),
                    Some(&cargo_registry),
                )
                .unwrap(),
            )
            .unwrap();
        let planner = BuiltinToolPlanner::new(&workspace);
        let strong = planner
            .plan_intent(
                &ModelAttemptId::new("toolchain-strong-attempt").unwrap(),
                ToolCallId::new("toolchain-strong-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["cargo","check"],"timeout_ms":1000}"#,
            )
            .unwrap();
        let host = planner
            .plan_intent(
                &ModelAttemptId::new("toolchain-host-attempt").unwrap(),
                ToolCallId::new("toolchain-host-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["cargo","fetch","--locked"],"timeout_ms":1000,"filesystem_scope":"host","network_scope":"host"}"#,
            )
            .unwrap();

        assert!(strong.resources().iter().any(|resource| {
            resource
                == &format!(
                    "toolchain:rust:{}:read-only:/toolchains/rust",
                    rust.display()
                )
        }));
        assert!(strong.resources().iter().any(|resource| {
            resource
                == &format!(
                    "toolchain:cargo-registry:{}:read-only:/tmp/codepursuit-cargo-home/registry",
                    cargo_registry.display()
                )
        }));
        assert!(host.resources().iter().any(|resource| {
            resource == &format!("toolchain:rust:{}:host-path", rust.display())
        }));
        assert!(host.resources().iter().any(|resource| {
            resource == &format!("toolchain:node:{}:host-path", node.display())
        }));
        assert!(!host.resources().iter().any(|resource| {
            resource.starts_with("toolchain:cargo-registry:")
                || resource.contains(":read-only:/toolchains/")
        }));
        assert!(
            host.resources()
                .iter()
                .any(|resource| { resource == "process_scope:filesystem=host:network=host" })
        );

        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initial_process_wait_binds_supervision_and_the_original_deadline() {
        for operation in [PROCESS_RUN_OPERATION, VERIFICATION_RUN_OPERATION] {
            let foreground = plan(operation, r#"{"argv":["make"]}"#).unwrap();
            assert_eq!(
                foreground,
                plan(operation, r#"{"argv":["make"],"yield_ms":0}"#).unwrap()
            );
            let waited = plan(
                operation,
                r#"{"argv":["make"],"yield_ms":30000,"timeout_ms":45000}"#,
            )
            .unwrap();
            let canonical: serde_json::Value =
                serde_json::from_str(waited.normalized_arguments()).unwrap();
            assert_eq!(canonical["background"], true);
            assert_eq!(canonical["yield_ms"], 30000);
            assert_eq!(
                background_process_metadata(&waited)
                    .unwrap()
                    .unwrap()
                    .timeout_ms,
                45000
            );
            assert_eq!(waited.effect().recovery(), &EffectRecovery::ManualRecovery);
            assert_eq!(
                plan(operation, waited.normalized_arguments()).unwrap(),
                waited
            );
            let immediate = plan(
                operation,
                r#"{"argv":["make"],"background":true,"timeout_ms":45000}"#,
            )
            .unwrap();
            assert_ne!(immediate.digest(), waited.digest());
            for args in [
                r#"{"argv":["make"],"yield_ms":30001}"#,
                r#"{"argv":["make"],"yield_ms":100,"timeout_ms":0}"#,
                r#"{"argv":["make"],"yield_ms":100,"network_scope":"host"}"#,
                r#"{"argv":["make"],"yield_ms":100,"filesystem_scope":"host"}"#,
                r#"{"argv":["make"],"yield_ms":100,"tty":true}"#,
                r#"{"argv":["make"],"yield_ms":100,"preview_port":4173}"#,
            ] {
                assert!(
                    matches!(
                        plan(operation, args),
                        Err(BuiltinToolError::InvalidArguments(_))
                    ),
                    "{args}"
                );
            }
        }
    }

    #[test]
    fn background_verification_planning_preserves_foreground_and_policy() {
        let foreground = plan(
            VERIFICATION_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000}"#,
        )
        .unwrap();
        let explicit_foreground = plan(
            VERIFICATION_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":false}"#,
        )
        .unwrap();
        assert_eq!(
            foreground.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000}"#
        );
        assert_eq!(
            foreground.normalized_arguments(),
            explicit_foreground.normalized_arguments()
        );
        assert_eq!(foreground.digest(), explicit_foreground.digest());
        assert!(background_process_metadata(&foreground).unwrap().is_none());

        for timeout in [None, Some(0), Some(86_400_000)] {
            let mut arguments = serde_json::json!({
                "argv": ["/bin/sh", "-c", "printf verification"],
                "background": true,
            });
            if let Some(timeout) = timeout {
                arguments["timeout_ms"] = timeout.into();
            }
            let intent = plan(VERIFICATION_RUN_OPERATION, &arguments.to_string())
                .expect("explicit background verification is a supported intent");
            assert_eq!(intent.normalized_operation(), VERIFICATION_RUN_OPERATION);
            assert_eq!(
                intent.effects()[0].recovery(),
                &EffectRecovery::ManualRecovery
            );
            let metadata = background_process_metadata(&intent).unwrap().unwrap();
            assert_eq!(metadata.timeout_ms, timeout.unwrap_or(120_000));
            assert_eq!(metadata.filesystem_scope, "workspace");
            assert_eq!(metadata.network_scope, "denied");
            assert!(metadata.program.contains("printf verification"));
            assert!(!process_requests_host_scope(&intent));
        }

        for extra in [
            serde_json::json!({"timeout_ms": 86_400_001_u64}),
            serde_json::json!({"tty": true}),
            serde_json::json!({"preview_port": 4173}),
            serde_json::json!({"filesystem_scope": "host"}),
            serde_json::json!({"network_scope": "host"}),
        ] {
            let mut arguments = serde_json::json!({"argv": ["/bin/true"], "background": true});
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(
                matches!(
                    plan(VERIFICATION_RUN_OPERATION, &arguments.to_string()),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "unexpectedly accepted {arguments}"
            );
        }

        let workspace = workspace();
        let planner = BuiltinToolPlanner::new(&workspace).with_full_access(true);
        for (arguments, allowed) in [
            (r#"{"argv":["/bin/true"],"background":true}"#, false),
            (r#"{"argv":["/bin/true"],"yield_ms":100}"#, false),
            (
                r#"{"argv":["/bin/true"],"yield_ms":100,"filesystem_scope":"workspace"}"#,
                false,
            ),
            (
                r#"{"argv":["/bin/true"],"background":true,"filesystem_scope":"workspace"}"#,
                false,
            ),
            (
                r#"{"argv":["/bin/true"],"background":true,"network_scope":"denied"}"#,
                false,
            ),
            (
                r#"{"argv":["/bin/true"],"background":true,"filesystem_scope":"workspace","network_scope":"denied"}"#,
                true,
            ),
        ] {
            let result = planner.plan_intent(
                &ModelAttemptId::new("full-background-verification-attempt").unwrap(),
                ToolCallId::new("full-background-verification-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                arguments,
            );
            assert_eq!(result.is_ok(), allowed, "{arguments}");
        }
    }

    #[test]
    fn verification_baseline_planning_binds_sorted_selected_files_and_rejects_invalid_inputs() {
        let primary_dir = tempfile::tempdir().unwrap();
        let linked_dir = tempfile::tempdir().unwrap();
        let primary =
            ManagedWorkspace::open(primary_dir.path(), WorkspaceId::new("primary").unwrap())
                .unwrap();
        let linked =
            ManagedWorkspace::open(linked_dir.path(), WorkspaceId::new("linked").unwrap()).unwrap();
        let planner = BuiltinToolPlanner::new(&primary).with_linked_workspace(Some(&linked));
        let attempt = ModelAttemptId::new("baseline-attempt").unwrap();
        let call = ToolCallId::new("baseline-call").unwrap();
        let plan = |operation, value: serde_json::Value| {
            planner.plan_intent(&attempt, call.clone(), operation, &value.to_string())
        };
        let files = serde_json::json!([
            {"workspace_id":"primary", "path":"z.rs"},
            {"workspace_id":"linked", "path":"a.rs"},
            {"workspace_id":"primary", "path":"a.rs"}
        ]);
        let mut arguments = serde_json::json!({
            "argv":["/bin/true"], "workspace_ids":["primary", "linked"],
            "baseline_files":files,
        });
        let first = plan(VERIFICATION_RUN_OPERATION, arguments.clone()).unwrap();
        arguments["baseline_files"]
            .as_array_mut()
            .unwrap()
            .reverse();
        let second = plan(VERIFICATION_RUN_OPERATION, arguments.clone()).unwrap();
        assert_eq!(first.normalized_arguments(), second.normalized_arguments());
        assert_eq!(first.digest(), second.digest());
        let canonical: serde_json::Value =
            serde_json::from_str(first.normalized_arguments()).unwrap();
        assert_eq!(
            canonical["baseline_files"],
            serde_json::json!([
                {"workspace_id":"linked", "path":"a.rs"},
                {"workspace_id":"primary", "path":"a.rs"},
                {"workspace_id":"primary", "path":"z.rs"}
            ])
        );
        for resource in [
            "workspace:linked:a.rs:read",
            "workspace:primary:a.rs:read",
            "workspace:primary:z.rs:read",
        ] {
            assert!(first.resources().iter().any(|actual| actual == resource));
        }
        let second_canonical: serde_json::Value =
            serde_json::from_str(second.normalized_arguments()).unwrap();
        assert_eq!(
            second_canonical["baseline_files"],
            canonical["baseline_files"]
        );
        arguments["baseline_files"][0]["path"] = "different.rs".into();
        assert_ne!(
            first.digest(),
            plan(VERIFICATION_RUN_OPERATION, arguments)
                .unwrap()
                .digest()
        );

        let selected = serde_json::json!([{"workspace_id":"primary", "path":"file.rs"}]);
        let background = plan(
            VERIFICATION_RUN_OPERATION,
            serde_json::json!({
                "argv":["/bin/true"], "background":true, "baseline_files":selected,
            }),
        )
        .expect("background verification can declare a file baseline");
        let background_canonical: serde_json::Value =
            serde_json::from_str(background.normalized_arguments()).unwrap();
        assert_eq!(background_canonical["baseline_files"], selected);
        assert!(background_process_metadata(&background).unwrap().is_some());
        for (operation, extra) in [
            (
                PROCESS_RUN_OPERATION,
                serde_json::json!({"baseline_files":selected}),
            ),
            (
                PROCESS_RUN_OPERATION,
                serde_json::json!({"baseline_files":null}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":null}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":[]}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":[{"workspace_id":"linked", "path":"file.rs"}]}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":[{"workspace_id":"primary", "path":"../file.rs"}]}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":[{"workspace_id":"primary", "path":"file.rs"},{"workspace_id":"primary", "path":"file.rs"}]}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":vec![serde_json::json!({"workspace_id":"primary", "path":"x"}); 9]}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({"baseline_files":[{"workspace_id":"primary", "path":"\u{1}".repeat(1400)}]}),
            ),
        ] {
            let mut arguments = serde_json::json!({"argv":["/bin/true"]});
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(
                matches!(
                    plan(operation, arguments.clone()),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "unexpectedly accepted {operation}: {arguments}"
            );
        }
    }

    #[test]
    fn verification_timeout_records_supervised_elapsed_ms() {
        let root = tempfile::tempdir().unwrap();
        let workspace =
            ManagedWorkspace::open(root.path(), WorkspaceId::new("primary").unwrap()).unwrap();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("timeout-attempt").unwrap(),
                ToolCallId::new("timeout-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/sleep","5"],"timeout_ms":50,"filesystem_scope":"host","network_scope":"host"}"#,
            )
            .unwrap();
        let execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&intent)
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(execution.result().content().as_str()).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::TimedOut);
        assert_eq!(result["termination"], "timed_out");
        assert!(result["elapsed_ms"].as_u64().is_some_and(|ms| ms >= 50));
    }

    #[test]
    fn verification_without_baseline_keeps_exit_and_elapsed_ms_when_location_overflows() {
        let root = tempfile::tempdir().unwrap();
        // The ID appears twice in the result, leaving only eight bytes for elapsed_ms.
        let workspace =
            ManagedWorkspace::open(root.path(), WorkspaceId::new("x".repeat(32_460)).unwrap())
                .unwrap();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("location-attempt").unwrap(),
                ToolCallId::new("location-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/true"],"filesystem_scope":"host","network_scope":"host"}"#,
            )
            .unwrap();
        let execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&intent)
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(execution.result().content().as_str()).unwrap();
        assert_eq!(result["conclusion"], "passed");
        assert_eq!(result["exit_code"], 0);
        assert!(result["elapsed_ms"].is_u64());
        assert_eq!(result["location_omitted"], true);
    }

    #[test]
    fn verification_baseline_records_root_bound_versions_and_errors_with_exit() {
        let primary_dir = tempfile::tempdir().unwrap();
        let linked_dir = tempfile::tempdir().unwrap();
        for (root, path, contents) in [
            (primary_dir.path(), "source", "old"),
            (primary_dir.path(), "gone", "old"),
            (primary_dir.path(), "stable", "same"),
            (linked_dir.path(), "stable", "same"),
        ] {
            std::fs::write(root.join(path), contents).unwrap();
        }
        let primary =
            ManagedWorkspace::open(primary_dir.path(), WorkspaceId::new("primary").unwrap())
                .unwrap();
        let linked =
            ManagedWorkspace::open(linked_dir.path(), WorkspaceId::new("linked").unwrap()).unwrap();
        let path = |value| WorkspaceRelativePathV1::new(value).unwrap();
        let before_source = primary
            .read_file_metadata(&path("source"))
            .unwrap()
            .read_version()
            .to_owned();
        let before_primary = primary
            .read_file_metadata(&path("stable"))
            .unwrap()
            .read_version()
            .to_owned();
        let before_linked = linked
            .read_file_metadata(&path("stable"))
            .unwrap()
            .read_version()
            .to_owned();
        assert_ne!(before_primary, before_linked);
        let attempt = ModelAttemptId::new("baseline-execution-attempt").unwrap();
        let intent = BuiltinToolPlanner::new(&primary)
            .with_linked_workspace(Some(&linked))
            .plan_intent(
                &attempt,
                ToolCallId::new("baseline-execution-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &serde_json::json!({
                    "argv":["/bin/sh", "-c", "printf changed > source; rm gone; printf created > created; exit 7"],
                    "workspace_ids":["primary", "linked"],
                    "filesystem_scope":"host", "network_scope":"host",
                    "baseline_files":[
                        {"workspace_id":"primary", "path":"source"},
                        {"workspace_id":"primary", "path":"gone"},
                        {"workspace_id":"primary", "path":"created"},
                        {"workspace_id":"primary", "path":"stable"},
                        {"workspace_id":"linked", "path":"stable"}
                    ]
                }).to_string(),
            )
            .unwrap();
        let execution = BuiltinToolExecutor::new(&primary)
            .with_linked_workspace(Some(&linked))
            .execute_intent_with_attempt(&intent, Some(&attempt))
            .unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Failed);
        let result: serde_json::Value =
            serde_json::from_str(execution.result().content().as_str()).unwrap();
        assert_eq!(result["termination"], "exited");
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["conclusion"], "failed");
        let versions = result["file_versions"].as_array().unwrap();
        assert_eq!(versions.len(), 5);
        assert_eq!(versions[0]["before"]["read_version"], before_linked);
        assert_eq!(versions[0]["after"]["read_version"], before_linked);
        assert!(
            versions[1]["before"]["error"]
                .as_str()
                .unwrap()
                .contains("not_found")
        );
        assert!(versions[1]["after"]["read_version"].as_str().is_some());
        assert!(
            versions[2]["after"]["error"]
                .as_str()
                .unwrap()
                .contains("not_found")
        );
        assert_eq!(versions[3]["before"]["read_version"], before_source);
        assert_eq!(
            versions[3]["after"]["read_version"],
            primary
                .read_file_metadata(&path("source"))
                .unwrap()
                .read_version()
        );
        assert_ne!(
            versions[3]["before"]["read_version"],
            versions[3]["after"]["read_version"]
        );
        assert_eq!(versions[4]["before"]["read_version"], before_primary);
        assert_eq!(versions[4]["after"]["read_version"], before_primary);
    }

    #[test]
    fn verification_baseline_overflow_retains_output_and_exit() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let cwd = (0..11)
            .map(|_| "\u{1}".repeat(200))
            .chain(std::iter::once("\u{1}".repeat(169)))
            .collect::<Vec<_>>()
            .join("/");
        std::fs::create_dir_all(root.join(&cwd)).unwrap();
        for index in 0..8 {
            std::fs::write(root.join(format!("file-{index}")), b"baseline").unwrap();
        }
        let workspace =
            ManagedWorkspace::open(&root, WorkspaceId::new("primary").unwrap()).unwrap();
        let mut journal = codepursuit_storage::SqliteRuntimeJournal::create(
            fixture.path().join("result.db"),
            SessionId::new("baseline-budget-session").unwrap(),
        )
        .unwrap();
        let cas_root = fixture.path().join("result.cas");
        journal.bind_cas_root(&cas_root).unwrap();
        let output_store = journal.tool_output_store(&cas_root).unwrap();
        let executor = BuiltinToolExecutor::with_cancellation(
            &workspace,
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            workspace.process_environment(),
            default_host_process_environment(),
            Some(output_store),
            Arc::new(GitReadCache::default()),
        );
        let attempt = ModelAttemptId::new("baseline-budget-attempt").unwrap();
        let planner = BuiltinToolPlanner::new(&workspace);
        let mut arguments = serde_json::json!({
            "argv":["/usr/bin/python3", "-c", "import os; os.write(1,b'\\x01'*4096); os.write(2,b'\\x01'*4096); raise SystemExit(7)"],
            "cwd":cwd, "filesystem_scope":"host", "network_scope":"host",
        });
        let old = planner
            .plan_intent(
                &attempt,
                ToolCallId::new("old-budget").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        let old = executor
            .execute_intent_with_attempt(&old, Some(&attempt))
            .unwrap();
        let old_json = old.result().content().as_str();
        assert!(old_json.len() <= MAX_TOOL_RESULT_BYTES);
        let mut overflow: serde_json::Value = serde_json::from_str(old_json).unwrap();
        let token = format!("sha256:{}", "0".repeat(64));
        overflow["file_versions"] = serde_json::json!(vec![
            serde_json::json!({"before":{"read_version":token}, "after":{"read_version":token}});
            8
        ]);
        assert!(serde_json::to_string(&overflow).unwrap().len() > MAX_TOOL_RESULT_BYTES);

        arguments["baseline_files"] = serde_json::json!((0..8)
            .map(|index| serde_json::json!({"workspace_id":"primary", "path":format!("file-{index}")}))
            .collect::<Vec<_>>());
        let intent = planner
            .plan_intent(
                &attempt,
                ToolCallId::new("new-budget").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        let execution = executor
            .execute_intent_with_attempt(&intent, Some(&attempt))
            .unwrap();
        let encoded = execution.result().content().as_str();
        assert!(encoded.len() <= MAX_TOOL_RESULT_BYTES);
        let value: serde_json::Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Failed);
        assert_eq!(value["conclusion"], "failed");
        assert_eq!(value["exit_code"], 7);
        assert!(value["elapsed_ms"].is_u64());
        assert_eq!(value["file_versions"].as_array().unwrap().len(), 8);
        for stream in ["stdout", "stderr"] {
            assert_eq!(value[format!("{stream}_truncated")], true);
            assert!(value[format!("{stream}_omitted_bytes")].as_u64().unwrap() > 0);
            assert_eq!(value[format!("{stream}_capture_end")], "eof");
            assert_eq!(value[format!("{stream}_artifact_unavailable")], false);
            assert_eq!(
                value[format!("{stream}_read")]["attempt_id"],
                attempt.as_str()
            );
        }
        let references = execution.result().output_references();
        assert_eq!(references.len(), 2);
        assert!(references.iter().all(|reference| reference.stored_bytes == 4096 && reference.unavailable_bytes == 0));
    }

    #[test]
    fn verification_baseline_cancelled_before_start_records_interrupted_effect() {
        use crate::product_tools::ProductEffectExecutor;
        use crate::{
            BuiltinToolPolicy, SessionApproval, SessionRuntime, WorkspaceInstructionPolicy,
        };
        use codepursuit_core::{
            AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderEvent,
            ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTerminal,
            ProviderTransportOptionsFingerprint, RuntimeStep, TurnTerminalState,
        };
        use codepursuit_protocol::{CanonicalToolOutcome, CommandId};
        use codepursuit_storage::SessionDescriptor;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("observed"), b"baseline").unwrap();
        let target = ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-target").unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        );
        let mut runtime = SessionRuntime::create(
            fixture.path().join("session.db"),
            &root,
            SessionId::new("baseline-session").unwrap(),
            WorkspaceId::new("primary").unwrap(),
            &SessionDescriptor::new(target, "{}").unwrap(),
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("baseline-start").unwrap(),
                TurnId::new("baseline-turn").unwrap(),
                "Run the verification.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("expected the first provider dispatch");
        };
        let call = ToolCallId::new("baseline-call").unwrap();
        let events = vec![
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                name: VERIFICATION_RUN_OPERATION.to_owned(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                arguments: serde_json::json!({
                    "argv":["/bin/sh", "-c", "printf ran > marker"],
                    "baseline_files":[{"workspace_id":"primary","path":"observed"}]
                })
                .to_string(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![call.clone()],
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        let RuntimeStep::EffectDispatch(dispatch) = runtime
            .complete_provider_step(attempt_id.clone(), Ok(events))
            .unwrap()
        else {
            panic!("expected an approved verification effect");
        };
        let digest = dispatch.request().intent().digest().clone();
        let effect_id = dispatch.request().effect().effect_id().clone();
        runtime
            .request_interrupt_step(CommandId::new("baseline-interrupt").unwrap())
            .unwrap();
        let cancellation = ProcessCancellation::default();
        cancellation.cancel();
        let workspace = runtime.workspace_handle();
        let completion = ProductEffectExecutor::new(
            &workspace,
            None,
            None,
            None,
            None,
            cancellation,
            Arc::new(|_| {}),
            runtime.process_environment(),
            runtime.host_process_environment(),
            None,
            runtime.git_read_cache_handle(),
        )
        .execute(*dispatch);
        assert!(!root.join("marker").try_exists().unwrap());
        runtime
            .complete_effect_step(attempt_id, call, digest, effect_id.clone(), completion)
            .expect("a confirmed pre-start cancellation must settle the effect");
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Interrupted));
        let Some(CanonicalToolOutcome::Effect(effect)) =
            turn.attempts()[0].tool_calls()[0].committed_outcome()
        else {
            panic!("expected a committed verification result");
        };
        assert_eq!(effect.effect_id, effect_id);
        assert_eq!(effect.outcome, EffectOutcome::Cancelled);
        let result: serde_json::Value =
            serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
        assert_eq!(result["basis"], "preflight");
        assert_eq!(result["termination"], "not_started");
        assert_eq!(result.get("exit_code"), Some(&serde_json::Value::Null));
        assert_eq!(result.get("conclusion"), Some(&serde_json::Value::Null));
        assert!(
            result["stderr"]
                .as_str()
                .unwrap()
                .contains("cancelled before start")
        );
        for absent in [
            "elapsed_ms",
            "file_versions",
            "stdout_capture_end",
            "stderr_capture_end",
        ] {
            assert!(result.get(absent).is_none(), "unexpected {absent}");
        }
    }

    #[test]
    fn verification_baseline_preflight_failure_does_not_claim_process_result() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("observed"), b"data").unwrap();
        let workspace =
            ManagedWorkspace::open(root.path(), WorkspaceId::new("primary").unwrap()).unwrap();
        let attempt = ModelAttemptId::new("baseline-preflight-attempt").unwrap();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &attempt,
                ToolCallId::new("baseline-preflight-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &serde_json::json!({
                    "argv":["/bin/sh", "-c", "printf ran > marker"],
                    "cwd":"missing-directory",
                    "filesystem_scope":"host", "network_scope":"host",
                    "baseline_files":[{"workspace_id":"primary", "path":"observed"}]
                })
                .to_string(),
            )
            .unwrap();
        let execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&intent)
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(execution.result().content().as_str()).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Failed);
        assert_eq!(result["basis"], "preflight");
        assert_eq!(result["termination"], "not_started");
        assert_eq!(result["exit_code"], serde_json::Value::Null);
        assert_eq!(result["conclusion"], serde_json::Value::Null);
        assert!(result.get("elapsed_ms").is_none());
        assert!(result.get("file_versions").is_none());
        assert!(!root.path().join("marker").exists());
    }

    #[test]
    fn verification_baseline_prelaunch_cancel_preserves_result_with_long_root() {
        let primary_dir = tempfile::tempdir().unwrap();
        let linked_dir = tempfile::tempdir().unwrap();
        let primary_id = "x".repeat(32_550);
        let primary = ManagedWorkspace::open(
            primary_dir.path(),
            WorkspaceId::new(primary_id.clone()).unwrap(),
        )
        .unwrap();
        let linked =
            ManagedWorkspace::open(linked_dir.path(), WorkspaceId::new("linked").unwrap()).unwrap();
        std::fs::write(linked_dir.path().join("observed"), b"baseline").unwrap();
        let (intent, operation) = build_intent_with_linked_workspace(
            (&primary, Some(&linked)),
            None,
            ToolCallId::new("cancel-long-root").unwrap(),
            VERIFICATION_RUN_OPERATION,
            &serde_json::json!({
                "argv":["/bin/sh", "-c", "printf ran > marker"],
                "workspace_ids":[primary_id, "linked"],
                "baseline_files":[{"workspace_id":"linked", "path":"observed"}]
            })
            .to_string(),
            false,
            &[],
        )
        .expect("the selected roots and normalized arguments fit the intent");
        assert!(intent.normalized_arguments().len() <= 64 * 1024);
        let BuiltinOperation::Verification(arguments) = operation else {
            panic!("expected foreground verification");
        };
        let executor = BuiltinToolExecutor::new(&primary).with_linked_workspace(Some(&linked));
        let execution = executor.execute_verification(&intent, arguments, None, |file| {
            let observation = executor.observe_verification_file(file);
            executor.cancellation.cancel();
            observation
        });
        assert!(!primary_dir.path().join("marker").try_exists().unwrap());
        let execution = execution.expect("the platform confirmed cancellation before start");
        assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
        let encoded = execution.result().content().as_str();
        assert!(encoded.len() <= MAX_TOOL_RESULT_BYTES);
        let result: serde_json::Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(result["basis"], "preflight");
        assert_eq!(result["termination"], "not_started");
        assert_eq!(result["location_omitted"], true);
        for absent in ["workspace_ids", "cwd_workspace_id", "cwd", "file_versions"] {
            assert!(result.get(absent).is_none(), "unexpected {absent}");
        }
    }

    #[test]
    fn verification_baseline_prelaunch_cancel_stops_before_next_file() {
        let root = tempfile::tempdir().unwrap();
        let workspace =
            ManagedWorkspace::open(root.path(), WorkspaceId::new("primary").unwrap()).unwrap();
        for path in ["first", "second"] {
            std::fs::write(root.path().join(path), b"baseline").unwrap();
        }
        let (intent, operation) = build_intent_with_linked_workspace(
            (&workspace, None),
            None,
            ToolCallId::new("cancel-between-files").unwrap(),
            VERIFICATION_RUN_OPERATION,
            &serde_json::json!({
                "argv":["/bin/sh", "-c", "printf ran > marker"],
                "baseline_files":[
                    {"workspace_id":"primary", "path":"first"},
                    {"workspace_id":"primary", "path":"second"}
                ]
            })
            .to_string(),
            false,
            &[],
        )
        .unwrap();
        let BuiltinOperation::Verification(arguments) = operation else {
            panic!("expected foreground verification");
        };
        let executor = BuiltinToolExecutor::new(&workspace);
        let mut reads = Vec::new();
        let execution = executor
            .execute_verification(&intent, arguments, None, |file| {
                let observation = executor.observe_verification_file(file);
                reads.push(file.path.as_str().to_owned());
                if reads.len() == 1 {
                    executor.cancellation.cancel();
                }
                observation
            })
            .unwrap();
        assert_eq!(reads, ["first"]);
        assert!(!root.path().join("marker").try_exists().unwrap());
        assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
        let result: serde_json::Value =
            serde_json::from_str(execution.result().content().as_str()).unwrap();
        assert_eq!(result["termination"], "not_started");
        assert!(result.get("file_versions").is_none());
    }

    #[test]
    fn verification_baseline_overflow_keeps_exit_when_location_alone_is_large() {
        let primary_dir = tempfile::tempdir().unwrap();
        let linked_dir = tempfile::tempdir().unwrap();
        let primary_id = "x".repeat(31_689);
        let primary = ManagedWorkspace::open(
            primary_dir.path(),
            WorkspaceId::new(primary_id.clone()).unwrap(),
        )
        .unwrap();
        let linked =
            ManagedWorkspace::open(linked_dir.path(), WorkspaceId::new("linked").unwrap()).unwrap();
        for index in 0..8 {
            std::fs::write(linked_dir.path().join(format!("f{index}")), b"baseline").unwrap();
        }
        let attempt = ModelAttemptId::new("baseline-location-attempt").unwrap();
        let planner = BuiltinToolPlanner::new(&primary).with_linked_workspace(Some(&linked));
        let executor = BuiltinToolExecutor::new(&primary).with_linked_workspace(Some(&linked));
        let mut arguments = serde_json::json!({
            "argv":["/bin/true"], "workspace_ids":[primary_id, "linked"],
            "filesystem_scope":"host", "network_scope":"host"
        });
        let old = planner
            .plan_intent(
                &attempt,
                ToolCallId::new("old-location").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        let old = executor.execute_intent(&old).unwrap();
        let mut overflow: serde_json::Value =
            serde_json::from_str(old.result().content().as_str()).unwrap();
        let token = format!("sha256:{}", "0".repeat(64));
        overflow["file_versions"] = serde_json::json!(vec![
            serde_json::json!({"before":{"read_version":token}, "after":{"read_version":token}});
            8
        ]);
        assert!(serde_json::to_string(&overflow).unwrap().len() > MAX_TOOL_RESULT_BYTES);
        arguments["baseline_files"] =
            serde_json::json!((0..8)
            .map(|index| serde_json::json!({"workspace_id":"linked", "path":format!("f{index}")}))
            .collect::<Vec<_>>());
        let intent = planner
            .plan_intent(
                &attempt,
                ToolCallId::new("new-location").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        let execution = executor.execute_intent(&intent).unwrap();
        let result: serde_json::Value =
            serde_json::from_str(execution.result().content().as_str()).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Applied);
        assert_eq!(result["conclusion"], "passed");
        assert_eq!(result["exit_code"], 0);
        assert!(result["elapsed_ms"].is_u64());
        assert_eq!(result["location_omitted"], true);
        assert_eq!(result["file_versions"].as_array().unwrap().len(), 8);
        assert!(execution.result().content().as_str().len() <= MAX_TOOL_RESULT_BYTES);
    }

    #[test]
    fn background_verification_prepares_a_bounded_start_for_large_workspace_ids() {
        let primary_dir = tempfile::tempdir().unwrap();
        let linked_dir = tempfile::tempdir().unwrap();
        let primary_id = "x".repeat(32_600);
        let primary = ManagedWorkspace::open(
            primary_dir.path(),
            WorkspaceId::new(primary_id.clone()).unwrap(),
        )
        .unwrap();
        let linked =
            ManagedWorkspace::open(linked_dir.path(), WorkspaceId::new("linked").unwrap()).unwrap();
        let attempt = ModelAttemptId::new("background-budget-attempt").unwrap();
        let call = ToolCallId::new("background-budget-call").unwrap();
        let planner = BuiltinToolPlanner::new(&primary).with_linked_workspace(Some(&linked));
        let intent = planner
            .plan_intent(
                &attempt,
                call.clone(),
                VERIFICATION_RUN_OPERATION,
                &serde_json::json!({
                    "argv":["/bin/true"], "workspace_ids":[primary_id, "linked"],
                    "background":true, "baseline_files":[{"workspace_id":"linked", "path":"f"}]
                })
                .to_string(),
            )
            .expect("the real planner accepts the bounded normalized intent");
        assert!(intent.normalized_arguments().len() <= 64 * 1024);
        let (rebuilt, operation) = build_intent_with_linked_workspace(
            (&primary, Some(&linked)),
            None,
            call,
            VERIFICATION_RUN_OPERATION,
            intent.normalized_arguments(),
            false,
            &[],
        )
        .unwrap();
        assert_eq!(rebuilt, intent);
        let BuiltinOperation::Verification(arguments) = operation else {
            panic!("expected background verification");
        };
        let task_id = "task-18a0000000000000-1";
        let mut start =
            BackgroundProcessStartResult::new(VERIFICATION_RUN_OPERATION, task_id, &arguments);
        assert!(serialize_arguments(&start).unwrap().len() > MAX_TOOL_RESULT_BYTES);
        let result = start.tool_result().unwrap();
        let encoded = result.content().as_str();
        assert!(encoded.len() <= MAX_TOOL_RESULT_BYTES);
        let result: serde_json::Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(result["task_id"], task_id);
        assert_eq!(result["operation"], VERIFICATION_RUN_OPERATION);
        assert_eq!(result["location_omitted"], true);
        assert_eq!(result["sandbox"], "strong");
        assert_eq!(result["filesystem"], "workspace_read_write");
        assert_eq!(result["network"], "denied");
        for field in ["workspace_ids", "cwd_workspace_id", "cwd"] {
            assert!(result.get(field).is_none(), "unexpected field {field}");
        }
    }

    #[test]
    fn background_verification_observes_bound_files_on_fast_exit() {
        let primary_dir = tempfile::tempdir().unwrap();
        let linked_dir = tempfile::tempdir().unwrap();
        std::fs::write(primary_dir.path().join("tracked"), b"before").unwrap();
        std::fs::write(linked_dir.path().join("tracked"), b"linked").unwrap();
        let primary = Arc::new(
            ManagedWorkspace::open(primary_dir.path(), WorkspaceId::new("primary").unwrap())
                .unwrap(),
        );
        let linked = Arc::new(
            ManagedWorkspace::open(linked_dir.path(), WorkspaceId::new("linked").unwrap()).unwrap(),
        );
        let path = WorkspaceRelativePathV1::new("tracked").unwrap();
        let primary_before = observe_verification_file(&primary, &path);
        let linked_before = observe_verification_file(&linked, &path);
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&primary),
            Some(Arc::clone(&linked)),
            None,
        ));
        let task_id = "fast-baseline";
        let intent = BuiltinToolPlanner::new(&primary)
            .with_linked_workspace(Some(&linked))
            .plan_intent(
                &ModelAttemptId::new("fast-baseline-attempt").unwrap(),
                ToolCallId::new("fast-baseline-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &serde_json::json!({
                    "argv":["/bin/sh", "-c", "printf after > tracked"],
                    "workspace_ids":["primary", "linked"], "background":true,
                    "baseline_files":[
                        {"workspace_id":"primary", "path":"tracked"},
                        {"workspace_id":"linked", "path":"tracked"},
                        {"workspace_id":"primary", "path":"missing"}
                    ]
                })
                .to_string(),
            )
            .unwrap();
        let started = BuiltinToolExecutor::new(&primary)
            .with_linked_workspace(Some(&linked))
            .with_background_registry(Arc::clone(&registry), Some(task_id.to_owned()))
            .execute_intent(&intent)
            .unwrap();
        assert_eq!(started.outcome(), EffectOutcome::Applied);
        let output = registry.join(task_id).unwrap();
        assert_eq!(
            output.termination(),
            ProcessTermination::Exited { code: Some(0) }
        );
        let versions = registry.file_versions(task_id).unwrap();
        assert_eq!(versions.len(), 3);
        assert_eq!(versions[0].before, linked_before);
        assert_eq!(versions[0].after, linked_before);
        assert!(matches!(
            &versions[1].before,
            VerificationFileObservation::Error { .. }
        ));
        assert!(matches!(
            &versions[1].after,
            VerificationFileObservation::Error { .. }
        ));
        assert_eq!(versions[2].before, primary_before);
        assert_eq!(
            versions[2].after,
            observe_verification_file(&primary, &path)
        );
        assert_ne!(versions[2].after, primary_before);
        assert_eq!(registry.file_versions(task_id), Some(versions));
        registry.remove(task_id);
        assert!(registry.file_versions(task_id).is_none());
    }

    #[test]
    fn background_verification_stop_keeps_the_confirmed_file_observations() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("tracked"), b"before").unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("primary").unwrap()).unwrap(),
        );
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let task_id = "stopped-baseline";
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("stopped-baseline-attempt").unwrap(),
                ToolCallId::new("stopped-baseline-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/sleep","30"],"background":true,"timeout_ms":5000,"baseline_files":[{"workspace_id":"primary","path":"tracked"}]}"#,
            )
            .unwrap();
        let started = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), Some(task_id.to_owned()))
            .execute_intent(&intent)
            .unwrap();
        assert_eq!(started.outcome(), EffectOutcome::Applied);
        let output = registry.stop(task_id).unwrap();
        assert_eq!(output.termination(), ProcessTermination::Cancelled);
        let versions = registry.file_versions(task_id).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].before, versions[0].after);
        assert_eq!(
            registry.join(task_id).unwrap().termination(),
            ProcessTermination::Cancelled
        );
        assert_eq!(registry.file_versions(task_id), Some(versions));
        registry.remove(task_id);
    }

    #[test]
    fn background_verification_cancelled_before_spawn_has_no_terminal_observations() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("tracked"), b"before").unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("primary").unwrap()).unwrap(),
        );
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let task_id = "cancelled-before-baseline";
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("cancelled-before-attempt").unwrap(),
                ToolCallId::new("cancelled-before-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/sh","-c","printf ran > marker"],"background":true,"baseline_files":[{"workspace_id":"primary","path":"tracked"}]}"#,
            )
            .unwrap();
        let executor = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), Some(task_id.to_owned()));
        executor.cancellation().cancel();
        let result = executor.execute_intent(&intent).unwrap();
        assert_eq!(result.outcome(), EffectOutcome::Cancelled);
        assert!(!root.path().join("marker").exists());
        assert!(registry.snapshot(task_id).is_none());
        assert!(registry.file_versions(task_id).is_none());
    }

    #[test]
    fn background_verification_uses_the_supervisor_and_preserves_launch_failures() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("working directory")).unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(
                root.path(),
                WorkspaceId::new("verification-workspace").unwrap(),
            )
            .unwrap(),
        );
        let planner = BuiltinToolPlanner::new(workspace.as_ref());
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let task_id = "verification-task";
        let executor = BuiltinToolExecutor::new(workspace.as_ref())
            .with_background_registry(Arc::clone(&registry), Some(task_id.to_owned()));
        let start = planner
            .plan_intent(
                &ModelAttemptId::new("verification-start-attempt").unwrap(),
                ToolCallId::new("verification-start-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &serde_json::json!({
                    "argv": ["/bin/sh", "-c", "while [ ! -f release ]; do /bin/sleep 0.01; done; printf 'check failed'; exit 7"],
                    "cwd": "working directory",
                    "timeout_ms": 15_000,
                    "background": true
                })
                .to_string(),
            )
            .unwrap();
        let started = executor.execute_intent(&start).unwrap();
        std::fs::write(root.path().join("working directory/release"), b"").unwrap();
        assert_eq!(started.outcome(), EffectOutcome::Applied);
        let output = registry.join(task_id).unwrap();
        registry.remove(task_id);
        assert_eq!(
            output.termination(),
            ProcessTermination::Exited { code: Some(7) }
        );
        assert_eq!(output.stdout().bytes(), b"check failed");
        let ToolResultContent::Json(json) = started.result().content() else {
            panic!("background verification start returns JSON");
        };
        let result: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(result["operation"], VERIFICATION_RUN_OPERATION);
        assert_eq!(result["task_id"], task_id);
        assert_eq!(result["state"], "running");
        assert_eq!(result["ready"], true);
        assert_eq!(
            result["workspace_ids"],
            serde_json::json!(["verification-workspace"])
        );
        assert_eq!(result["cwd_workspace_id"], "verification-workspace");
        assert_eq!(result["cwd"], "working directory");
        assert_eq!(result["sandbox"], "strong");
        assert_eq!(result["filesystem"], "workspace_read_write");
        assert_eq!(result["network"], "denied");
        assert_eq!(result["timeout_ms"], 15_000);
        for absent in [
            "basis",
            "conclusion",
            "termination",
            "exit_code",
            "preview_port",
            "output_mode",
        ] {
            assert!(
                result.get(absent).is_none(),
                "unexpected start field: {absent}"
            );
        }

        let failed_id = "verification-start-failed";
        let failed_executor = BuiltinToolExecutor::new(workspace.as_ref())
            .with_background_registry(Arc::clone(&registry), Some(failed_id.to_owned()));
        let failed_intent = planner
            .plan_intent(
                &ModelAttemptId::new("verification-failed-attempt").unwrap(),
                ToolCallId::new("verification-failed-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/true"],"cwd":"missing-directory","background":true,"baseline_files":[{"workspace_id":"verification-workspace","path":"observed"}]}"#,
            )
            .unwrap();
        let failed = failed_executor.execute_intent(&failed_intent).unwrap();
        assert_eq!(failed.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(json) = failed.result().content() else {
            panic!("background verification start failure returns JSON");
        };
        let failed: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(failed["operation"], VERIFICATION_RUN_OPERATION);
        assert_eq!(failed["task_id"], failed_id);
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["ready"], false);
        assert_eq!(failed["termination"], "not_started");
        assert_eq!(failed["exit_code"], serde_json::Value::Null);
        assert_eq!(failed["error"], "start_failed");
        assert!(failed.get("conclusion").is_none());
        assert!(registry.snapshot(failed_id).is_none());
        assert!(registry.file_versions(failed_id).is_none());
    }

    #[test]
    fn background_verification_records_a_short_check_that_writes_then_exits() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("short-check").unwrap()).unwrap(),
        );
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let task_id = "short-verification-task";
        let start = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("short-attempt").unwrap(),
                ToolCallId::new("short-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["/bin/sh","-c","printf ran > marker && printf checked && printf diagnostic >&2 && exit 7"],"background":true}"#,
            )
            .unwrap();
        let executor = BuiltinToolExecutor::new(&workspace)
            .with_background_registry(Arc::clone(&registry), Some(task_id.to_owned()));
        match executor.execute_intent(&start) {
            Ok(started) if started.outcome() == EffectOutcome::Applied => {}
            result => panic!(
                "short check launch returned {result:?}; marker read: {:?}",
                std::fs::read_to_string(root.path().join("marker"))
            ),
        }
        let output = registry.join(task_id).unwrap();
        registry.remove(task_id);
        assert_eq!(std::fs::read(root.path().join("marker")).unwrap(), b"ran");
        assert_eq!(output.stdout().bytes(), b"checked");
        assert_eq!(output.stderr().bytes(), b"diagnostic");
        assert_eq!(
            output.termination(),
            ProcessTermination::Exited { code: Some(7) }
        );
    }

    #[test]
    fn background_process_planning_keeps_workspace_scope_and_rejects_unsafe_modes() {
        let omitted_timeout = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"background":true}"#,
        )
        .expect("omitted background timeout keeps the 120-second default");
        assert!(
            omitted_timeout
                .normalized_arguments()
                .contains("\"timeout_ms\":120000")
        );
        let background = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true}"#,
        )
        .expect("background process uses the default Strong Workspace scope");
        assert_eq!(
            background.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/true"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000,"background":true}"#
        );
        assert!(!process_requests_host_scope(&background));
        let background_metadata = background_process_metadata(&background)
            .unwrap()
            .expect("background intent has task metadata");
        assert_eq!(background_metadata.program, "/bin/true");

        let terminal = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/cat"],"timeout_ms":1000,"background":true,"tty":true}"#,
        )
        .expect("tty mode is a canonical Strong background process intent");
        assert_eq!(
            terminal.normalized_arguments(),
            r#"{"schema_version":1,"argv":["/bin/cat"],"workspace_ids":["interaction-tools-workspace"],"cwd_workspace_id":"interaction-tools-workspace","cwd":null,"timeout_ms":1000,"background":true,"tty":true}"#
        );
        assert_eq!(
            terminal.effects()[0].recovery(),
            &EffectRecovery::ManualRecovery
        );

        let no_deadline = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":0,"background":true}"#,
        )
        .expect("zero is an explicit no-automatic-deadline background intent");
        assert!(
            no_deadline
                .normalized_arguments()
                .contains("\"timeout_ms\":0")
        );
        assert_eq!(
            background_process_metadata(&no_deadline)
                .unwrap()
                .unwrap()
                .timeout_ms,
            0
        );

        let maximum_lifetime = plan(
            PROCESS_RUN_OPERATION,
            &format!(
                r#"{{"schema_version":1,"argv":["/bin/true"],"timeout_ms":{MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS},"background":true}}"#
            ),
        )
        .expect("background timeout upper bound remains in normalized intent");
        assert!(maximum_lifetime.normalized_arguments().contains(&format!(
            "\"timeout_ms\":{MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS}"
        )));
        let background_with_args = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/sh","-c","printf watcher output"],"timeout_ms":1000,"background":true}"#,
        )
        .expect("background argv remains canonical");
        let command = background_process_metadata(&background_with_args)
            .unwrap()
            .expect("background argv has task metadata")
            .program;
        assert!(command.starts_with("/bin/sh -c "), "{command}");
        assert!(command.contains("printf watcher output"), "{command}");
        assert_eq!(
            background.effects()[0].recovery(),
            &EffectRecovery::ManualRecovery
        );

        for (operation, arguments) in [
            (
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":0}"#,
            ),
            (
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":600001}"#,
            ),
            (
                VERIFICATION_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":0}"#,
            ),
            (
                VERIFICATION_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":600001}"#,
            ),
            (
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":86400001,"background":true}"#,
            ),
            (
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"tty":true}"#,
            ),
            (
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"tty":true,"preview_port":4173}"#,
            ),
            (
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"tty":true,"filesystem_scope":"host"}"#,
            ),
            (
                VERIFICATION_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"tty":true}"#,
            ),
        ] {
            assert!(matches!(
                plan(operation, arguments),
                Err(BuiltinToolError::InvalidArguments(_))
            ));
        }
        assert!(matches!(
            BuiltinToolPlanner::new(&workspace())
                .with_full_access(true)
                .plan_intent(
                    &ModelAttemptId::new("full-background-attempt").unwrap(),
                    ToolCallId::new("full-background-call").unwrap(),
                    PROCESS_RUN_OPERATION,
                    r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true}"#,
                ),
            Err(BuiltinToolError::InvalidArguments(message))
                if message.contains("explicit Workspace")
        ));
        assert!(matches!(
            plan(
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"filesystem_scope":"host"}"#,
            ),
            Err(BuiltinToolError::InvalidArguments(message))
                if message.contains("explicit Workspace")
        ));
    }

    #[test]
    fn process_task_write_is_bounded_exact_and_requires_user_recovery() {
        let intent = plan(
            PROCESS_TASK_WRITE_OPERATION,
            r#"{"schema_version":1,"task_id":"terminal-task","chars":"yes\n"}"#,
        )
        .expect("nonempty UTF-8 terminal input is canonical");
        assert_eq!(
            intent.normalized_arguments(),
            r#"{"schema_version":1,"task_id":"terminal-task","chars":"yes\n"}"#
        );
        assert_eq!(intent.resources(), &["process_task:terminal-task:stdin"]);
        assert_eq!(
            intent.effects()[0].recovery(),
            &EffectRecovery::ManualRecovery
        );

        assert!(matches!(
            plan(
                PROCESS_TASK_WRITE_OPERATION,
                r#"{"schema_version":1,"task_id":"terminal-task","chars":""}"#,
            ),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
        let oversized = serde_json::json!({
            "schema_version": 1,
            "task_id": "terminal-task",
            "chars": "x".repeat(MAX_PROCESS_TASK_WRITE_BYTES + 1),
        })
        .to_string();
        assert!(matches!(
            plan(PROCESS_TASK_WRITE_OPERATION, &oversized),
            Err(BuiltinToolError::InvalidArguments(message))
                if message.contains("UTF-8 bytes")
        ));
    }

    #[test]
    fn process_task_resize_validates_dimensions_and_requires_manual_recovery() {
        for (rows, cols) in [(1, 65535), (40, 120), (65535, 1)] {
            let arguments = serde_json::json!({
                "task_id": "terminal-task",
                "rows": rows,
                "cols": cols,
            })
            .to_string();
            let intent = plan(PROCESS_TASK_RESIZE_OPERATION, &arguments)
                .expect("valid terminal dimensions are canonical");
            assert_eq!(
                intent.normalized_arguments(),
                format!(
                    r#"{{"schema_version":1,"task_id":"terminal-task","rows":{rows},"cols":{cols}}}"#
                )
            );
            assert_eq!(
                intent.resources(),
                &["process_task:terminal-task:terminal_size"]
            );
            assert_eq!(
                intent.effects()[0].recovery(),
                &EffectRecovery::ManualRecovery
            );
            assert!(intent.egress_destinations().is_empty());
        }

        for arguments in [
            r#"{"task_id":"terminal-task","rows":0,"cols":80}"#,
            r#"{"task_id":"terminal-task","rows":24,"cols":0}"#,
            r#"{"task_id":"terminal-task","rows":65536,"cols":80}"#,
            r#"{"task_id":"terminal-task","rows":24,"cols":65536}"#,
            r#"{"task_id":"terminal-task","rows":-1,"cols":80}"#,
            r#"{"task_id":"terminal-task","rows":24.5,"cols":80}"#,
            r#"{"task_id":"terminal-task","rows":24}"#,
            r#"{"task_id":"","rows":24,"cols":80}"#,
            r#"{"task_id":"terminal-task","rows":24,"cols":80,"extra":1}"#,
        ] {
            assert!(
                matches!(
                    plan(PROCESS_TASK_RESIZE_OPERATION, arguments),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "invalid resize arguments must fail: {arguments}"
            );
        }
        assert!(matches!(
            plan(
                PROCESS_TASK_RESIZE_OPERATION,
                r#"{"schema_version":2,"task_id":"terminal-task","rows":24,"cols":80}"#,
            ),
            Err(BuiltinToolError::UnsupportedSchema { observed: 2 })
        ));
    }

    #[test]
    fn terminal_process_write_is_session_bound_and_pipe_tasks_reject_input() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-interactive-process-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).expect("interactive process test root is unused");
        let workspace = Arc::new(
            ManagedWorkspace::open(
                &root,
                WorkspaceId::new("interactive-process-workspace").unwrap(),
            )
            .expect("interactive process test Workspace opens"),
        );
        let planner = BuiltinToolPlanner::new(workspace.as_ref());
        let registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        let terminal_task_id = "terminal-integration-task";
        registry.cache_task(running_background_task(terminal_task_id, "/bin/sh -c read"));
        let executor = BuiltinToolExecutor::new(workspace.as_ref())
            .with_background_registry(Arc::clone(&registry), Some(terminal_task_id.to_owned()));

        let start = planner
            .plan_intent(
                &ModelAttemptId::new("interactive-start-attempt").unwrap(),
                ToolCallId::new("interactive-start-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/sh","-c","printf 'term=%s no_color=%s\\n' \"$TERM\" \"$NO_COLOR\"; IFS= read -r line; printf 'size:'; /usr/bin/stty size; printf 'received:%s\\n' \"$line\""],"timeout_ms":5000,"background":true,"tty":true}"#,
            )
            .expect("Strong tty process.run intent is canonical");
        let started = executor
            .execute_intent(&start)
            .expect("owner-style tty launch should use the terminal process path");
        assert_eq!(started.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Json(start_json) = started.result().content() else {
            panic!("background process start returns JSON");
        };
        let start_result: serde_json::Value = serde_json::from_str(start_json).unwrap();
        assert_eq!(start_result["output_mode"], "combined_terminal");

        // Another Session may possess a same-named catalog row in a corruption or collision
        // scenario, but without the live owner handle it must not gain access to the PTY.
        let foreign_registry = Arc::new(BackgroundProcessRegistry::new(
            Arc::clone(&workspace),
            None,
            None,
        ));
        foreign_registry.cache_task(running_background_task(terminal_task_id, "/bin/sh -c read"));
        let foreign_executor = BuiltinToolExecutor::new(workspace.as_ref())
            .with_background_registry(Arc::clone(&foreign_registry), None);
        let write = planner
            .plan_intent(
                &ModelAttemptId::new("interactive-write-attempt").unwrap(),
                ToolCallId::new("interactive-write-call").unwrap(),
                PROCESS_TASK_WRITE_OPERATION,
                r#"{"schema_version":1,"task_id":"terminal-integration-task","chars":"answer\n"}"#,
            )
            .expect("bounded terminal write intent is canonical");
        let foreign_write = foreign_executor
            .execute_intent(&write)
            .expect("foreign task lookup returns a product failure result");
        assert_eq!(foreign_write.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(foreign_json) = foreign_write.result().content() else {
            panic!("task write failure returns JSON");
        };
        let foreign_result: serde_json::Value = serde_json::from_str(foreign_json).unwrap();
        assert_eq!(foreign_result["error"], "task_not_live");

        let resize = planner
            .plan_intent(
                &ModelAttemptId::new("interactive-resize-attempt").unwrap(),
                ToolCallId::new("interactive-resize-call").unwrap(),
                PROCESS_TASK_RESIZE_OPERATION,
                r#"{"task_id":"terminal-integration-task","rows":40,"cols":120}"#,
            )
            .expect("terminal resize intent is canonical");
        let foreign_resize = foreign_executor.execute_intent(&resize).unwrap();
        assert_eq!(foreign_resize.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(foreign_json) = foreign_resize.result().content() else {
            panic!("foreign task resize returns JSON");
        };
        let foreign_result: serde_json::Value = serde_json::from_str(foreign_json).unwrap();
        assert_eq!(foreign_result["operation"], PROCESS_TASK_RESIZE_OPERATION);
        assert_eq!(foreign_result["error"], "task_not_live");
        assert_eq!(foreign_result["accepted"], false);

        let missing = planner
            .plan_intent(
                &ModelAttemptId::new("missing-resize-attempt").unwrap(),
                ToolCallId::new("missing-resize-call").unwrap(),
                PROCESS_TASK_RESIZE_OPERATION,
                r#"{"task_id":"unknown-task","rows":40,"cols":120}"#,
            )
            .unwrap();
        let missing_result = executor.execute_intent(&missing).unwrap();
        assert_eq!(missing_result.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(missing_json) = missing_result.result().content() else {
            panic!("missing task resize returns JSON");
        };
        let missing_result: serde_json::Value = serde_json::from_str(missing_json).unwrap();
        assert_eq!(missing_result["error"], "task_unavailable");

        let cancelled_executor = BuiltinToolExecutor::new(workspace.as_ref())
            .with_background_registry(Arc::clone(&registry), None);
        cancelled_executor.cancellation().cancel();
        let cancelled_resize = cancelled_executor.execute_intent(&resize).unwrap();
        assert_eq!(cancelled_resize.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(cancelled_json) = cancelled_resize.result().content() else {
            panic!("cancelled task resize returns JSON");
        };
        let cancelled_result: serde_json::Value = serde_json::from_str(cancelled_json).unwrap();
        assert_eq!(cancelled_result["error"], "terminal_resize_failed");
        assert!(
            cancelled_result["detail"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );

        let resized = executor.execute_intent(&resize).unwrap();
        assert_eq!(resized.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Json(resize_json) = resized.result().content() else {
            panic!("task resize success returns JSON");
        };
        let resize_result: serde_json::Value = serde_json::from_str(resize_json).unwrap();
        assert_eq!(resize_result["task_id"], terminal_task_id);
        assert_eq!(resize_result["rows"], 40);
        assert_eq!(resize_result["cols"], 120);
        assert_eq!(resize_result["state"], "accepted");
        assert_eq!(resize_result["accepted"], true);
        assert!(
            resize_result["detail"]
                .as_str()
                .unwrap()
                .contains("kernel accepted")
        );

        let cancelled_write = planner
            .plan_intent(
                &ModelAttemptId::new("interactive-cancelled-write-attempt").unwrap(),
                ToolCallId::new("interactive-cancelled-write-call").unwrap(),
                PROCESS_TASK_WRITE_OPERATION,
                r#"{"schema_version":1,"task_id":"terminal-integration-task","chars":"not-delivered\\n"}"#,
            )
            .expect("cancelled input intent remains canonical");
        let cancelled = cancelled_executor
            .execute_intent(&cancelled_write)
            .expect("a pre-write cancellation is an ordinary tool failure");
        assert_eq!(cancelled.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(cancelled_json) = cancelled.result().content() else {
            panic!("cancelled task write returns JSON");
        };
        let cancelled_result: serde_json::Value = serde_json::from_str(cancelled_json).unwrap();
        assert_eq!(cancelled_result["state"], "failed");
        assert_eq!(cancelled_result["bytes_written"], 0);
        assert_eq!(cancelled_result["error"], "terminal_write_failed");

        let written = executor
            .execute_intent(&write)
            .expect("same-session terminal write is executable");
        assert_eq!(written.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Json(write_json) = written.result().content() else {
            panic!("task write success returns JSON");
        };
        let write_result: serde_json::Value = serde_json::from_str(write_json).unwrap();
        assert_eq!(write_result["state"], "accepted");
        assert_eq!(write_result["bytes_written"], 7);
        assert_eq!(write_result["retry_safe"], false);

        let output = registry
            .join(terminal_task_id)
            .expect("the child reads input and exits");
        assert_eq!(
            output.termination(),
            ProcessTermination::Exited { code: Some(0) }
        );
        assert!(
            output
                .stdout()
                .bytes()
                .windows(b"received:answer".len())
                .any(|window| window == b"received:answer"),
            "PTY output is retained on the combined stdout stream: {:?}",
            String::from_utf8_lossy(output.stdout().bytes())
        );
        assert!(
            output
                .stdout()
                .bytes()
                .windows(b"term=dumb no_color=1".len())
                .any(|window| window == b"term=dumb no_color=1")
        );
        assert!(
            output
                .stdout()
                .bytes()
                .windows(b"size:40 120".len())
                .any(|window| window == b"size:40 120")
        );
        assert!(
            !output
                .stdout()
                .bytes()
                .windows(b"not-delivered".len())
                .any(|window| window == b"not-delivered")
        );
        assert!(output.stderr().bytes().is_empty());
        assert!(registry.snapshot(terminal_task_id).unwrap().terminal);
        let stopped_resize = executor.execute_intent(&resize).unwrap();
        assert_eq!(stopped_resize.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(stopped_json) = stopped_resize.result().content() else {
            panic!("settled task resize returns JSON");
        };
        let stopped_result: serde_json::Value = serde_json::from_str(stopped_json).unwrap();
        assert_eq!(stopped_result["error"], "task_not_live");
        registry.remove(terminal_task_id);

        let pipe_task_id = "pipe-integration-task";
        registry.cache_task(running_background_task(pipe_task_id, "/bin/sleep 5"));
        let pipe_executor = BuiltinToolExecutor::new(workspace.as_ref())
            .with_background_registry(Arc::clone(&registry), Some(pipe_task_id.to_owned()));
        let pipe_start = planner
            .plan_intent(
                &ModelAttemptId::new("pipe-start-attempt").unwrap(),
                ToolCallId::new("pipe-start-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/sleep","5"],"timeout_ms":5000,"background":true}"#,
            )
            .expect("default pipe background process intent is canonical");
        let started_pipe = pipe_executor
            .execute_intent(&pipe_start)
            .expect("default pipe process starts without a PTY");
        let ToolResultContent::Json(pipe_start_json) = started_pipe.result().content() else {
            panic!("background process start returns JSON");
        };
        let pipe_start_result: serde_json::Value = serde_json::from_str(pipe_start_json).unwrap();
        assert!(pipe_start_result.get("output_mode").is_none());

        let pipe_write = planner
            .plan_intent(
                &ModelAttemptId::new("pipe-write-attempt").unwrap(),
                ToolCallId::new("pipe-write-call").unwrap(),
                PROCESS_TASK_WRITE_OPERATION,
                r#"{"schema_version":1,"task_id":"pipe-integration-task","chars":"no"}"#,
            )
            .expect("task write input is syntactically valid");
        let pipe_result = pipe_executor
            .execute_intent(&pipe_write)
            .expect("pipe input rejection is an ordinary tool failure");
        assert_eq!(pipe_result.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(pipe_json) = pipe_result.result().content() else {
            panic!("pipe write failure returns JSON");
        };
        let pipe_result: serde_json::Value = serde_json::from_str(pipe_json).unwrap();
        assert_eq!(pipe_result["error"], "not_terminal");
        let pipe_resize = planner
            .plan_intent(
                &ModelAttemptId::new("pipe-resize-attempt").unwrap(),
                ToolCallId::new("pipe-resize-call").unwrap(),
                PROCESS_TASK_RESIZE_OPERATION,
                r#"{"task_id":"pipe-integration-task","rows":40,"cols":120}"#,
            )
            .unwrap();
        let pipe_resize = pipe_executor.execute_intent(&pipe_resize).unwrap();
        assert_eq!(pipe_resize.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(pipe_json) = pipe_resize.result().content() else {
            panic!("pipe resize failure returns JSON");
        };
        let pipe_result: serde_json::Value = serde_json::from_str(pipe_json).unwrap();
        assert_eq!(pipe_result["error"], "not_terminal");
        registry.stop(pipe_task_id).unwrap();
        registry.remove(pipe_task_id);

        drop(foreign_registry);
        drop(registry);
        drop(workspace);
        std::fs::remove_dir_all(root).expect("interactive process test root is removable");
    }

    #[test]
    fn preview_process_port_is_explicit_approval_bound_and_strong_only() {
        let preview = plan(
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"preview_port":4173}"#,
        )
        .expect("configured preview is a Strong background process intent");
        assert!(
            preview
                .normalized_arguments()
                .contains("\"preview_port\":4173")
        );
        assert!(
            preview.resources().iter().any(
                |resource| resource == "preview_channel:owner_af_unix:fixed_loopback_port=4173"
            )
        );
        assert_eq!(
            preview.effects()[0].recovery(),
            &EffectRecovery::ManualRecovery
        );

        for arguments in [
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"preview_port":4173}"#,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"preview_port":0}"#,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"preview_port":4173,"filesystem_scope":"host"}"#,
            r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000,"background":true,"preview_port":4173,"network_scope":"host"}"#,
        ] {
            assert!(matches!(
                plan(PROCESS_RUN_OPERATION, arguments),
                Err(BuiltinToolError::InvalidArguments(_))
            ));
        }
    }

    #[test]
    fn process_output_read_is_bounded_and_safe_retry() {
        let intent = plan(
            PROCESS_OUTPUT_READ_OPERATION,
            r#"{"schema_version":1,"attempt_id":"interaction-attempt","effect_id":"process-effect","stream":"stdout","offset":4096,"max_bytes":8192}"#,
        )
        .expect("retained output read plan is canonical");
        assert_eq!(
            intent.normalized_arguments(),
            r#"{"schema_version":1,"attempt_id":"interaction-attempt","effect_id":"process-effect","stream":"stdout","offset":4096,"max_bytes":8192}"#
        );
        assert_eq!(intent.effects()[0].recovery(), &EffectRecovery::SafeRetry);
        assert_eq!(
            intent.resources(),
            &["process_output:interaction-attempt:process-effect:stdout".to_owned()]
        );

        let unavailable = BuiltinToolExecutor::new(&workspace())
            .execute_intent(&intent)
            .expect("missing storage is a settled output read failure");
        assert_eq!(unavailable.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(json) = unavailable.result().content() else {
            panic!("output read failures are JSON");
        };
        let json: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(json["error"], "output_unavailable");
        assert_eq!(json["attempt_id"], "interaction-attempt");
        assert_eq!(json["offset"], 4096);

        assert!(matches!(
            plan(
                PROCESS_OUTPUT_READ_OPERATION,
                r#"{"schema_version":1,"attempt_id":"interaction-attempt","effect_id":"process-effect","stream":"stdout","offset":0,"max_bytes":8193}"#,
            ),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
    }

    #[test]
    fn process_and_verification_execute_their_real_strong_and_guarded_scopes() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-tools-sandbox-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).expect("sandbox test root is unused");
        let workspace = ManagedWorkspace::open(
            &root,
            WorkspaceId::new("sandbox-execution-workspace").expect("fixed WorkspaceId"),
        )
        .expect("sandbox test root opens as a managed Workspace");
        let planner = BuiltinToolPlanner::new(&workspace);
        let strong = planner
            .plan_intent(
                &ModelAttemptId::new("sandbox-strong-attempt").unwrap(),
                ToolCallId::new("sandbox-strong-call").unwrap(),
                PROCESS_RUN_OPERATION,
                r#"{"schema_version":1,"argv":["/bin/sh","-c","printf strong > strong.txt"],"timeout_ms":2000}"#,
            )
            .expect("strong process plan is canonical");
        let strong_execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&strong)
            .expect("Strong process execution must be available for this regression");
        assert_eq!(strong_execution.outcome(), EffectOutcome::Applied);
        assert_eq!(std::fs::read(root.join("strong.txt")).unwrap(), b"strong");
        let ToolResultContent::Json(strong_result) = strong_execution.result().content() else {
            panic!("process.run returns bounded JSON");
        };
        let strong_result: serde_json::Value = serde_json::from_str(strong_result).unwrap();
        assert_eq!(strong_result["sandbox"], "strong");
        assert_eq!(strong_result["filesystem"], "workspace_read_write");
        assert_eq!(strong_result["network"], "denied");

        let host_path = std::env::temp_dir().join(format!(
            "codepursuit-tools-guarded-output-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let host_arguments = serde_json::json!({
            "schema_version": 1,
            "argv": [
                "/bin/sh",
                "-c",
                format!("printf guarded > {}", host_path.display())
            ],
            "timeout_ms": 2000,
            "filesystem_scope": "host",
            "network_scope": "host"
        })
        .to_string();
        let guarded = planner
            .plan_intent(
                &ModelAttemptId::new("sandbox-guarded-attempt").unwrap(),
                ToolCallId::new("sandbox-guarded-call").unwrap(),
                VERIFICATION_RUN_OPERATION,
                &host_arguments,
            )
            .expect("guarded verification plan is canonical");
        let guarded_execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&guarded)
            .expect("Guarded verification execution must be available");
        assert_eq!(guarded_execution.outcome(), EffectOutcome::Applied);
        assert_eq!(std::fs::read(&host_path).unwrap(), b"guarded");
        let ToolResultContent::Json(guarded_result) = guarded_execution.result().content() else {
            panic!("verification.run returns bounded JSON");
        };
        let guarded_result: serde_json::Value = serde_json::from_str(guarded_result).unwrap();
        assert_eq!(guarded_result["sandbox"], "guarded");
        assert_eq!(guarded_result["filesystem"], "host");
        assert_eq!(guarded_result["network"], "host");

        drop(workspace);
        std::fs::remove_file(host_path).expect("guarded output is removable");
        std::fs::remove_dir_all(root).expect("sandbox test root is removable");
    }

    #[test]
    fn workspace_patch_validates_one_snapshot_before_building_the_proposed_file() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-tools-patch-batch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).expect("patch batch test root is unused");
        std::fs::write(root.join("patch.txt"), "alpha\nmiddle beta\nomega\n")
            .expect("patch batch fixture exists");
        let workspace = ManagedWorkspace::open(
            &root,
            WorkspaceId::new("patch-batch-workspace").expect("fixed WorkspaceId"),
        )
        .expect("patch batch test root opens as a managed Workspace");
        let attempt = ModelAttemptId::new("patch-batch-attempt").expect("fixed ModelAttemptId");
        let tool_call = ToolCallId::new("patch-batch-call").expect("fixed ToolCallId");
        let arguments = r#"{"schema_version":1,"path":"patch.txt","edits":[{"old_text":"alpha","new_text":"beta"},{"old_text":"beta","new_text":"BETA"}]}"#;

        let material = managed_mutation_material(
            &workspace,
            &attempt,
            &tool_call,
            WORKSPACE_PATCH_OPERATION,
            arguments,
        )
        .expect("non-overlapping edits share one original snapshot");
        assert_eq!(
            material.proposed.as_ref().unwrap().bytes(),
            b"beta\nmiddle BETA\nomega\n"
        );

        drop(workspace);
        std::fs::remove_dir_all(root).expect("patch batch test root is removable");
    }

    #[test]
    fn managed_mutation_request_reports_base_changed_after_external_edit() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-tools-managed-base-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).expect("managed-base test root is unused");
        let workspace = ManagedWorkspace::open(
            &root,
            WorkspaceId::new("managed-base-workspace").expect("fixed WorkspaceId is non-empty"),
        )
        .expect("managed-base test root opens as a managed Workspace");
        let session_id = SessionId::new("managed-base-session").expect("fixed SessionId");
        let turn_id = TurnId::new("managed-base-turn").expect("fixed TurnId");

        std::fs::write(root.join("write.txt"), "before\n").expect("write fixture exists");
        let write_attempt = ModelAttemptId::new("managed-base-write-attempt")
            .expect("fixed ModelAttemptId is non-empty");
        let write_call =
            ToolCallId::new("managed-base-write-call").expect("fixed ToolCallId is non-empty");
        let planner = BuiltinToolPlanner::new(&workspace);
        let read_intent = planner
            .plan_intent(
                &ModelAttemptId::new("managed-base-read-attempt").unwrap(),
                ToolCallId::new("managed-base-read-call").unwrap(),
                WORKSPACE_READ_OPERATION,
                r#"{"schema_version":1,"path":"write.txt"}"#,
            )
            .expect("workspace.read is canonical");
        let read = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&read_intent)
            .expect("workspace.read executes");
        let codepursuit_protocol::ToolResultContent::Text(read_text) = read.result().content()
        else {
            panic!("workspace.read returns text");
        };
        let read_version = read_text
            .lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .expect("workspace.read returns its observed version");
        let write_arguments = serde_json::json!({
            "schema_version": 1,
            "path": "write.txt",
            "content": "replacement\n",
            "read_version": read_version,
        })
        .to_string();
        let write_intent = planner
            .plan_intent(
                &write_attempt,
                write_call.clone(),
                WORKSPACE_WRITE_OPERATION,
                &write_arguments,
            )
            .expect("write plan is canonical");
        let write_proposal =
            ToolProposal::new(write_call, WORKSPACE_WRITE_OPERATION, write_arguments)
                .expect("write proposal is valid");

        let changed_resources = ToolIntent::new(
            write_intent.tool_call_id().clone(),
            write_intent.principal().clone(),
            write_intent.normalized_operation(),
            write_intent.normalized_arguments(),
            vec!["workspace:bait-switch:other.txt:managed-write".to_owned()],
            write_intent.egress_destinations().to_vec(),
            write_intent.effects().to_vec(),
        )
        .expect("resource-mismatched managed intent is structurally valid");
        assert!(matches!(
            managed_mutation_request(
                &workspace,
                &session_id,
                &turn_id,
                &write_attempt,
                &write_proposal,
                &changed_resources,
            ),
            Err(BuiltinToolError::IntentMismatch)
        ));

        let changed_call =
            ToolCallId::new("managed-base-other-call").expect("fixed ToolCallId is non-empty");
        let changed_identity = ToolIntent::new(
            changed_call,
            write_intent.principal().clone(),
            write_intent.normalized_operation(),
            write_intent.normalized_arguments(),
            write_intent.resources().to_vec(),
            write_intent.egress_destinations().to_vec(),
            write_intent.effects().to_vec(),
        )
        .expect("identity-mismatched managed intent is structurally valid");
        assert!(matches!(
            managed_mutation_request(
                &workspace,
                &session_id,
                &turn_id,
                &write_attempt,
                &write_proposal,
                &changed_identity,
            ),
            Err(BuiltinToolError::IntentMismatch)
        ));

        std::fs::write(root.join("write.txt"), "changed by user\n")
            .expect("external write changes the planned base");
        assert!(matches!(
            managed_mutation_request(
                &workspace,
                &session_id,
                &turn_id,
                &write_attempt,
                &write_proposal,
                &write_intent,
            ),
            Err(BuiltinToolError::InvalidArguments(message)) if message.contains("reread")
        ));

        std::fs::write(root.join("patch.txt"), "before marker\n").expect("patch fixture exists");
        let patch_attempt = ModelAttemptId::new("managed-base-patch-attempt")
            .expect("fixed ModelAttemptId is non-empty");
        let patch_call =
            ToolCallId::new("managed-base-patch-call").expect("fixed ToolCallId is non-empty");
        let patch_arguments = r#"{"schema_version":1,"path":"patch.txt","edits":[{"old_text":"before","new_text":"after"}]}"#;
        let patch_intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &patch_attempt,
                patch_call.clone(),
                WORKSPACE_PATCH_OPERATION,
                patch_arguments,
            )
            .expect("patch plan is canonical");
        let patch_proposal =
            ToolProposal::new(patch_call, WORKSPACE_PATCH_OPERATION, patch_arguments)
                .expect("patch proposal is valid");
        std::fs::write(root.join("patch.txt"), "changed before marker\n")
            .expect("external write preserves one patch match and changes the base");
        assert!(matches!(
            managed_mutation_request(
                &workspace,
                &session_id,
                &turn_id,
                &patch_attempt,
                &patch_proposal,
                &patch_intent,
            ),
            Err(BuiltinToolError::ManagedBaseChanged)
        ));

        drop(workspace);
        std::fs::remove_dir_all(root).expect("managed-base test root is removable");
    }

    #[test]
    fn workspace_image_read_is_explicit_and_excludes_text_windows() {
        let plain = plan(WORKSPACE_READ_OPERATION, r#"{"path":"actual.png"}"#).unwrap();
        let off = plan(
            WORKSPACE_READ_OPERATION,
            r#"{"path":"actual.png","image":false}"#,
        )
        .unwrap();
        assert_eq!(plain, off);
        let image = plan(
            WORKSPACE_READ_OPERATION,
            r#"{"path":"actual.png","image":true}"#,
        )
        .unwrap();
        assert_ne!(image.digest(), plain.digest());
        assert_eq!(image.resources(), plain.resources());
        let normalized: serde_json::Value =
            serde_json::from_str(image.normalized_arguments()).unwrap();
        assert_eq!(normalized["image"], true);
        assert!(normalized.get("line_start").is_none());
        for (field, value) in [
            ("line_start", serde_json::json!(1)),
            ("line_count", serde_json::json!(1)),
            ("byte_offset", serde_json::json!(0)),
            ("byte_count", serde_json::json!(4)),
            ("metadata_only", serde_json::json!(true)),
        ] {
            let mut args = serde_json::json!({"path":"actual.png","image":true});
            args[field] = value;
            assert!(
                matches!(
                    plan(WORKSPACE_READ_OPERATION, &args.to_string()),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "{field}"
            );
        }
    }

    #[test]
    fn workspace_read_normalizes_and_bounds_its_line_window() {
        let default = plan(
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"src/lib.rs"}"#,
        )
        .unwrap();
        assert_eq!(
            default.normalized_arguments(),
            r#"{"schema_version":1,"path":"src/lib.rs","workspace_id":"interaction-tools-workspace","line_start":1,"line_count":200}"#
        );

        let selected = plan(
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"src/lib.rs","workspace_id":"interaction-tools-workspace","line_start":41,"line_count":80}"#,
        )
        .unwrap();
        assert_eq!(
            selected.normalized_arguments(),
            r#"{"schema_version":1,"path":"src/lib.rs","workspace_id":"interaction-tools-workspace","line_start":41,"line_count":80}"#
        );

        for arguments in [
            r#"{"schema_version":1,"path":"src/lib.rs","line_start":0}"#,
            r#"{"schema_version":1,"path":"src/lib.rs","line_count":0}"#,
            r#"{"schema_version":1,"path":"src/lib.rs","line_count":2001}"#,
        ] {
            assert!(matches!(
                plan(WORKSPACE_READ_OPERATION, arguments),
                Err(BuiltinToolError::InvalidArguments(_))
            ));
        }
    }

    #[test]
    fn task_plan_is_canonical_safe_retry_data() {
        let workspace = workspace();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("plan-attempt")
                    .expect("fixed ModelAttemptId is non-empty"),
                ToolCallId::new("plan-call").expect("fixed ToolCallId is non-empty"),
                TASK_PLAN_OPERATION,
                r#"{"steps":[{"status":"completed","description":"inspect"},{"description":"implement","status":"in_progress"}],"schema_version":1}"#,
            )
            .expect("valid task.plan arguments are planned");

        assert_eq!(
            intent.normalized_arguments(),
            r#"{"schema_version":1,"explanation":null,"steps":[{"description":"inspect","status":"completed"},{"description":"implement","status":"in_progress"}]}"#
        );
        assert!(intent.resources().is_empty());
        assert!(intent.egress_destinations().is_empty());
        assert_eq!(intent.effect().recovery(), &EffectRecovery::SafeRetry);

        let execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&intent)
            .expect("task.plan executes as local data");
        assert_eq!(execution.outcome(), EffectOutcome::Applied);
        assert_eq!(
            execution.result().sensitivity(),
            ToolResultSensitivity::Workspace
        );
        assert_eq!(
            execution.result().content(),
            &ToolResultContent::Json(intent.normalized_arguments().to_owned())
        );
    }

    #[test]
    fn task_plan_rejects_multiple_active_steps() {
        let error = plan(
            TASK_PLAN_OPERATION,
            r#"{"schema_version":1,"steps":[{"description":"one","status":"in_progress"},{"description":"two","status":"in_progress"}]}"#,
        )
        .expect_err("only one plan step may be in progress");
        assert!(matches!(error, BuiltinToolError::InvalidArguments(_)));
    }

    #[test]
    fn user_ask_plans_without_capabilities_and_requires_runtime_handoff() {
        let workspace = workspace();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("ask-attempt").expect("fixed ModelAttemptId is non-empty"),
                ToolCallId::new("ask-call").expect("fixed ToolCallId is non-empty"),
                USER_ASK_OPERATION,
                r#"{"choices":["keep","replace"],"question":"Which approach?","schema_version":1}"#,
            )
            .expect("valid user.ask arguments are planned");

        assert_eq!(
            intent.normalized_arguments(),
            r#"{"schema_version":1,"question":"Which approach?","choices":["keep","replace"]}"#
        );
        assert!(intent.resources().is_empty());
        assert!(intent.egress_destinations().is_empty());
        assert_eq!(intent.effect().recovery(), &EffectRecovery::SafeRetry);

        let question = pending_user_question(&intent).expect("canonical question is available");
        assert_eq!(question.question(), "Which approach?");
        assert_eq!(
            question.choices(),
            Some(["keep".to_owned(), "replace".to_owned()].as_slice())
        );
        assert!(matches!(
            BuiltinToolExecutor::new(&workspace).execute_intent(&intent),
            Err(BuiltinToolError::UserInteractionRequiresRuntime)
        ));

        let answer = user_answer_result("keep").expect("user answer is a valid ToolResult");
        assert_eq!(answer.sensitivity(), ToolResultSensitivity::Workspace);
        assert_eq!(
            answer.injection_boundary(),
            ToolResultInjectionBoundary::ToolOutput
        );
        assert_eq!(
            answer.content(),
            &ToolResultContent::Text("keep".to_owned())
        );
    }

    #[test]
    fn background_terminal_metadata_and_failure_operations_are_specific() {
        assert_eq!(
            terminal_stream_metadata(
                Some(
                    r#"{"stdout_truncated":true,"stdout_omitted_bytes":192,"stderr_truncated":false,"stderr_omitted_bytes":0}"#,
                ),
                "stdout",
            ),
            (true, 192)
        );
        assert_eq!(
            terminal_stream_metadata(Some(r#"{"stdout_truncated":false}"#), "stderr"),
            (false, 0)
        );

        let output = task_output_failure(
            &NormalizedTaskOutputArguments {
                task_id: "task-output".to_owned(),
                stream: ToolOutputStream::Stdout,
                offset: 64,
                max_bytes: 64,
            },
            "range_out_of_bounds",
            "offset exceeds retained bytes".to_owned(),
        )
        .unwrap();
        assert_eq!(output.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(json) = output.result().content() else {
            panic!("task output failure is JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["operation"], PROCESS_TASK_OUTPUT_OPERATION);
        assert_eq!(value["error"], "range_out_of_bounds");

        let stop = task_stop_failure(
            "task-unknown",
            "outcome_unknown",
            "outcome_unknown",
            "no supervisor",
        )
        .unwrap();
        let ToolResultContent::Json(json) = stop.result().content() else {
            panic!("task stop failure is JSON");
        };
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(value["operation"], PROCESS_TASK_STOP_OPERATION);
        assert_eq!(value["confirmed_reap"], false);
    }
}
