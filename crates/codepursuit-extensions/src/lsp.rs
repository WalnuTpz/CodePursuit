mod feedback;

use crate::WorkspaceTrust;
use codepursuit_core::{
    EffectCancellationRequest, EffectDispatch, EffectExecutor, EffectRecovery, IntentDigest,
    PlannedEffect, RuntimePortError, ToolHandlerReturn, ToolIntent, ToolPrincipal,
    ToolPrincipalKind, WorkspaceRelativePathV1,
};
use codepursuit_platform::{
    MAX_PROCESS_STDIN_BYTES, ManagedWorkspace, ProcessCancellation, ProcessExecutionError,
    ProcessFilesystemScope, ProcessIntent, ProcessNetworkPolicy, ProcessSandboxLevel,
    ProcessSession, ProcessStdin, ProcessTermination, WorkspaceByteWindow, WorkspaceFsError,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, MAX_TOOL_RESULT_BYTES, ToolCallId, ToolResult,
    ToolResultInjectionBoundary, ToolResultSensitivity,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The current stable LSP feature baseline used by the extension.
pub const LSP_PROTOCOL_VERSION: &str = "3.17";
/// Raw document bound. The serialized didOpen frame must also fit the process stdin bound.
pub const LSP_DOCUMENT_MAX_BYTES: usize = MAX_PROCESS_STDIN_BYTES;
pub const LSP_OUTPUT_MAX_BYTES: usize = MAX_TOOL_RESULT_BYTES;
pub const LSP_MISSING_SERVER_REMEDIATION: &str = "Install the configured language server, then retry; CodePursuit never installs toolchains automatically.";
const LSP_INVOCATION_SCHEMA_VERSION: u16 = 2;
const WORKSPACE_URI_ROOT: &str = "file:///workspace";
const LSP_HEADER_MAX_BYTES: usize = 8 * 1024;
const LSP_CANCELLATION_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
const LSP_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LspCapabilities {
    pub definition: bool,
    pub references: bool,
    pub diagnostics: bool,
    /// Can open a document and wait for a versioned notification. Publication is optional.
    pub wait_diagnostics: bool,
    pub rename: bool,
    pub hover: bool,
}

/// The condition that makes an initialized server ready for queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspReadiness {
    #[default]
    Initialize,
    ServerStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspQueryKind {
    Diagnostics,
    WaitDiagnostics,
    Rename,
    Definition,
    References,
    Hover,
}

impl LspQueryKind {
    fn operation(self) -> &'static str {
        match self {
            Self::Diagnostics => "lsp.diagnostics.v1",
            Self::WaitDiagnostics => "lsp.wait_diagnostics.v1",
            Self::Rename => "lsp.rename.v1",
            Self::Definition => "lsp.definition.v1",
            Self::References => "lsp.references.v1",
            Self::Hover => "lsp.hover.v1",
        }
    }

    fn method(self) -> &'static str {
        match self {
            Self::Diagnostics => "textDocument/diagnostic",
            Self::WaitDiagnostics => unreachable!("diagnostic notifications have no request"),
            Self::Rename => "textDocument/rename",
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
            Self::Hover => "textDocument/hover",
        }
    }

    fn is_supported_by(self, capabilities: LspCapabilities) -> bool {
        match self {
            Self::Diagnostics => capabilities.diagnostics,
            Self::WaitDiagnostics => capabilities.wait_diagnostics,
            Self::Rename => capabilities.rename,
            Self::Definition => capabilities.definition,
            Self::References => capabilities.references,
            Self::Hover => capabilities.hover,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LspPosition {
    line: u32,
    character: u32,
}

impl LspPosition {
    pub fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDocument {
    path: WorkspaceRelativePathV1,
    language_id: String,
    version: i32,
    read_version: String,
    text: String,
}

impl LspDocument {
    /// Capture a confined Workspace file and the version of the same observed bytes.
    pub fn capture(
        workspace: &ManagedWorkspace,
        path: WorkspaceRelativePathV1,
        language_id: impl Into<String>,
        version: i32,
    ) -> Result<Self, LspError> {
        let language_id = language_id.into();
        if language_id.trim().is_empty() {
            return Err(LspError::InvalidConfiguration(
                "LSP document language ID must not be empty",
            ));
        }
        let snapshot = read_document(workspace, &path)?;
        let text = std::str::from_utf8(snapshot.bytes())
            .map_err(|_| LspError::DocumentNotUtf8)?
            .to_owned();
        let document = Self {
            path,
            language_id,
            version,
            read_version: snapshot.read_version().to_owned(),
            text,
        };
        let uri = workspace_uri(&document.path);
        json_frame(&did_open_notification(&document, &uri))?;
        Ok(document)
    }

    /// Text captured from the same confined file observation as the read version.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Version of the confined file observation from which the text was captured.
    pub fn read_version(&self) -> &str {
        &self.read_version
    }
}

fn read_document(
    workspace: &ManagedWorkspace,
    path: &WorkspaceRelativePathV1,
) -> Result<WorkspaceByteWindow, LspError> {
    let snapshot = workspace
        .read_byte_window(
            path,
            0,
            NonZeroUsize::new(LSP_DOCUMENT_MAX_BYTES).expect("LSP document bound is nonzero"),
        )
        .map_err(LspError::DocumentRead)?;
    if snapshot.size_bytes() > LSP_DOCUMENT_MAX_BYTES as u64 {
        return Err(LspError::DocumentTooLarge {
            observed: usize::try_from(snapshot.size_bytes()).unwrap_or(usize::MAX),
            maximum: LSP_DOCUMENT_MAX_BYTES,
        });
    }
    Ok(snapshot)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspQuery {
    kind: LspQueryKind,
    document: LspDocument,
    position: Option<LspPosition>,
    new_name: Option<String>,
}

impl LspQuery {
    fn new(kind: LspQueryKind, document: LspDocument, position: Option<LspPosition>) -> Self {
        Self {
            kind,
            document,
            position,
            new_name: None,
        }
    }

    pub fn diagnostics(document: LspDocument) -> Self {
        Self::new(LspQueryKind::Diagnostics, document, None)
    }

    pub fn wait_diagnostics(document: LspDocument) -> Self {
        Self::new(LspQueryKind::WaitDiagnostics, document, None)
    }

    pub fn definition(document: LspDocument, position: LspPosition) -> Self {
        Self::new(LspQueryKind::Definition, document, Some(position))
    }

    pub fn references(document: LspDocument, position: LspPosition) -> Self {
        Self::new(LspQueryKind::References, document, Some(position))
    }

    pub fn hover(document: LspDocument, position: LspPosition) -> Self {
        Self::new(LspQueryKind::Hover, document, Some(position))
    }

    /// Ask for a WorkspaceEdit preview. The server never applies edits.
    pub fn rename(document: LspDocument, position: LspPosition, new_name: String) -> Self {
        Self {
            new_name: Some(new_name),
            ..Self::new(LspQueryKind::Rename, document, Some(position))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspServer {
    id: String,
    argv: Vec<String>,
    sandbox_level: ProcessSandboxLevel,
    timeout: Duration,
    output_limit_bytes: usize,
    readiness: LspReadiness,
}

impl LspServer {
    pub fn new(
        id: impl Into<String>,
        argv: Vec<String>,
        sandbox_level: ProcessSandboxLevel,
        timeout: Duration,
        output_limit_bytes: usize,
    ) -> Result<Self, LspError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(LspError::InvalidConfiguration(
                "LSP server ID must not be empty",
            ));
        }
        if argv.is_empty() {
            return Err(LspError::InvalidConfiguration(
                "LSP server argv must not be empty",
            ));
        }
        if output_limit_bytes == 0 || output_limit_bytes > LSP_OUTPUT_MAX_BYTES {
            return Err(LspError::InvalidConfiguration(
                "LSP output bound must be between 1 and 65536 bytes",
            ));
        }
        Ok(Self {
            id,
            argv,
            sandbox_level,
            timeout,
            output_limit_bytes,
            readiness: LspReadiness::default(),
        })
    }

    pub fn with_readiness(mut self, readiness: LspReadiness) -> Self {
        self.readiness = readiness;
        self
    }

    pub fn plan(
        &self,
        workspace: &ManagedWorkspace,
        trust: WorkspaceTrust,
        tool_call_id: ToolCallId,
        effect_id: EffectId,
        query: &LspQuery,
    ) -> Result<ToolIntent, LspError> {
        if let Some(position) = query.position {
            validate_positions(query.document.text(), &mut [position])
                .map_err(|reason| LspError::InvalidIntent(reason.to_owned()))?;
        }
        let wire = LspInvocationWire {
            schema_version: LSP_INVOCATION_SCHEMA_VERSION,
            query: query.kind,
            document: LspDocumentWire::from(&query.document),
            position: query.position,
            new_name: query.new_name.clone(),
        };
        self.canonical_intent(workspace, trust, tool_call_id, effect_id, &wire)
            .map(|(intent, _)| intent)
    }

    fn canonical_intent(
        &self,
        workspace: &ManagedWorkspace,
        trust: WorkspaceTrust,
        tool_call_id: ToolCallId,
        effect_id: EffectId,
        wire: &LspInvocationWire,
    ) -> Result<(ToolIntent, WorkspaceRelativePathV1), LspError> {
        if trust == WorkspaceTrust::Untrusted {
            return Err(LspError::UntrustedWorkspace);
        }
        let expects_position = !matches!(
            wire.query,
            LspQueryKind::Diagnostics | LspQueryKind::WaitDiagnostics
        );
        if wire.query == LspQueryKind::Rename {
            if wire
                .new_name
                .as_deref()
                .is_none_or(|name| name.trim().is_empty() || name.contains(char::is_control))
            {
                return Err(LspError::InvalidIntent(
                    "rename needs a nonempty new_name without control characters".into(),
                ));
            }
        } else if wire.new_name.is_some() {
            return Err(LspError::IntentMismatch);
        }
        if wire.schema_version != LSP_INVOCATION_SCHEMA_VERSION
            || expects_position != wire.position.is_some()
            || wire.document.language_id.trim().is_empty()
            || wire.document.size_bytes > LSP_DOCUMENT_MAX_BYTES as u64
        {
            return Err(LspError::IntentMismatch);
        }
        let path = WorkspaceRelativePathV1::new(wire.document.path.clone())
            .map_err(|error| LspError::InvalidIntent(error.to_string()))?;
        let arguments = serde_json::to_string(wire)
            .map_err(|error| LspError::InvalidIntent(error.to_string()))?;
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::Lsp,
            self.id.clone(),
            workspace.binding().workspace_id().clone(),
        )
        .map_err(|error| LspError::InvalidIntent(error.to_string()))?;
        let intent = ToolIntent::new(
            tool_call_id,
            principal,
            wire.query.operation(),
            arguments,
            vec![format!("workspace:{}", path.as_str())],
            Vec::new(),
            vec![PlannedEffect::new(effect_id, EffectRecovery::SafeRetry)],
        )
        .map_err(|error| LspError::InvalidIntent(error.to_string()))?;
        Ok((intent, path))
    }

    /// Validate an intent against this configured server and workspace authority.
    pub fn validate_intent(
        &self,
        workspace: &ManagedWorkspace,
        trust: WorkspaceTrust,
        intent: &ToolIntent,
    ) -> Result<(), LspError> {
        self.validated_intent(workspace, trust, intent).map(|_| ())
    }

    fn validated_intent(
        &self,
        workspace: &ManagedWorkspace,
        trust: WorkspaceTrust,
        intent: &ToolIntent,
    ) -> Result<ValidatedLspInvocation, LspError> {
        if trust == WorkspaceTrust::Untrusted {
            return Err(LspError::UntrustedWorkspace);
        }
        let wire: LspInvocationWire = serde_json::from_str(intent.normalized_arguments())
            .map_err(|error| LspError::InvalidIntent(error.to_string()))?;
        let (expected, path) = self.canonical_intent(
            workspace,
            trust,
            intent.tool_call_id().clone(),
            intent.effect().effect_id().clone(),
            &wire,
        )?;
        if expected != *intent {
            return Err(LspError::IntentMismatch);
        }
        Ok(ValidatedLspInvocation {
            query: wire.query,
            document: wire.document,
            path,
            position: wire.position,
            new_name: wire.new_name,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LspInvocationWire {
    schema_version: u16,
    query: LspQueryKind,
    document: LspDocumentWire,
    position: Option<LspPosition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LspDocumentWire {
    path: String,
    language_id: String,
    version: i32,
    read_version: String,
    size_bytes: u64,
}

impl From<&LspDocument> for LspDocumentWire {
    fn from(document: &LspDocument) -> Self {
        Self {
            path: document.path.as_str().to_owned(),
            language_id: document.language_id.clone(),
            version: document.version,
            read_version: document.read_version.clone(),
            size_bytes: document.text.len() as u64,
        }
    }
}

struct ValidatedLspInvocation {
    query: LspQueryKind,
    document: LspDocumentWire,
    path: WorkspaceRelativePathV1,
    position: Option<LspPosition>,
    new_name: Option<String>,
}

pub struct LspEffectExecutor {
    workspace: Arc<ManagedWorkspace>,
    server: Arc<LspServer>,
    trust: WorkspaceTrust,
    cancellation: ProcessCancellation,
    process: Option<ProcessSession>,
    closed: bool,
    capabilities: Option<LspCapabilities>,
    startup_status: Option<String>,
    open_close: bool,
    last_open_version: i32,
    next_request_id: u64,
    pending_request: Option<u64>,
}

impl LspEffectExecutor {
    pub fn new(
        workspace: Arc<ManagedWorkspace>,
        server: Arc<LspServer>,
        trust: WorkspaceTrust,
    ) -> Self {
        Self {
            workspace,
            server,
            trust,
            cancellation: ProcessCancellation::default(),
            process: None,
            closed: false,
            capabilities: None,
            startup_status: None,
            open_close: false,
            last_open_version: 0,
            next_request_id: 1,
            pending_request: None,
        }
    }

    pub fn initialize(&mut self, timeout: Duration) -> Result<LspCapabilities, LspError> {
        if self.closed {
            return Err(LspError::SessionClosed);
        }
        if self.capabilities.is_some() || self.process.is_some() {
            return Err(LspError::AlreadyInitialized);
        }
        if self.cancellation.is_cancelled() {
            self.closed = true;
            return Err(LspError::Cancelled);
        }

        let deadline = deadline_after(timeout);
        let request_id = self.allocate_request_id()?;
        let intent_digest = IntentDigest::new(format!("lsp-initialize:{}", self.server.id))
            .map_err(|error| LspError::InvalidIntent(error.to_string()))?;
        let intent = ProcessIntent {
            intent_digest,
            argv: self.server.argv.clone(),
            cwd: None,
            environment: self.workspace.process_environment(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: self.server.output_limit_bytes,
            timeout,
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
        };
        let process = self
            .workspace
            .start_process_session_with_extended_tmpfs(
                &intent,
                self.server.sandbox_level,
                &self.cancellation,
            )
            .map_err(|error| {
                self.closed = true;
                map_process_error(error, &self.server.argv[0])
            })?;
        self.process = Some(process);

        let result = (|| {
            let initialize = initialize_request(request_id, self.server.readiness);
            self.write_current(&initialize, deadline)?;
            self.pending_request = Some(request_id);
            let mut budget = FrameBudget::new(self.server.output_limit_bytes);
            let cancellation = self.cancellation.clone();
            let response =
                self.await_response_with_budget(request_id, deadline, &cancellation, &mut budget)?;
            self.pending_request = None;
            let (capabilities, open_close) = parse_initialize_result(&response)?;
            self.write_current(&initialized_notification(), deadline)?;
            if self.server.readiness == LspReadiness::ServerStatus {
                self.await_server_status(deadline, &cancellation, &mut budget)?;
            }
            Ok::<_, LspError>((capabilities, open_close))
        })();

        match result {
            Ok((capabilities, open_close)) => {
                self.capabilities = Some(capabilities);
                self.open_close = open_close;
                Ok(capabilities)
            }
            Err(error) => {
                if matches!(error, LspError::Cancelled | LspError::TimedOut)
                    && self.pending_request.is_some()
                {
                    self.send_cancel_request();
                }
                self.terminate_session();
                Err(error)
            }
        }
    }

    /// The latest server status observed while waiting for startup readiness.
    pub fn startup_status(&self) -> Option<&str> {
        self.startup_status.as_deref()
    }

    /// Bind the current owner dispatch's cancellation handle. This does not reopen a closed
    /// session or replay a request.
    pub fn set_cancellation(&mut self, cancellation: ProcessCancellation) {
        self.cancellation = cancellation;
    }

    pub fn execute_intent(&mut self, intent: &ToolIntent) -> Result<ToolResult, LspError> {
        let invocation = self
            .server
            .validated_intent(&self.workspace, self.trust, intent)?;
        if self.capabilities.is_none() || self.process.is_none() {
            return Err(if self.closed {
                LspError::SessionClosed
            } else {
                LspError::NotInitialized
            });
        }
        let capabilities = self
            .capabilities
            .expect("initialized LSP executor has capabilities");
        if !invocation.query.is_supported_by(capabilities) {
            return Err(LspError::UnsupportedQuery(invocation.query));
        }
        if self.cancellation.is_cancelled() {
            return Err(LspError::Cancelled);
        }

        let snapshot = read_document(&self.workspace, &invocation.path)?;
        if snapshot.read_version() != invocation.document.read_version.as_str() {
            return Err(LspError::DocumentChanged);
        }
        if snapshot.size_bytes() != invocation.document.size_bytes {
            return Err(LspError::IntentMismatch);
        }
        let text = std::str::from_utf8(snapshot.bytes())
            .map_err(|_| LspError::DocumentNotUtf8)?
            .to_owned();
        let document = LspDocument {
            path: invocation.path.clone(),
            language_id: invocation.document.language_id.clone(),
            // A reopened URI can still receive the previous didOpen's publications.
            version: invocation.document.version.max(
                self.last_open_version
                    .checked_add(1)
                    .ok_or(LspError::RequestIdExhausted)?,
            ),
            read_version: invocation.document.read_version.clone(),
            text,
        };
        let document_uri = workspace_uri(&invocation.path);
        let open_frame = json_frame(&did_open_notification(&document, &document_uri))?;
        let request_id = self.allocate_request_id()?;
        let deadline = deadline_after(self.server.timeout);
        let result = (|| {
            if self.open_close {
                self.last_open_version = document.version;
                let cancellation = self.cancellation.clone();
                let command = self.server.argv[0].clone();
                write_frame(
                    self.process_mut()?,
                    &open_frame,
                    deadline,
                    &cancellation,
                    &command,
                )?;
            }
            let response = if invocation.query == LspQueryKind::WaitDiagnostics {
                self.await_diagnostics(&document_uri, document.version, deadline)
            } else {
                self.write_current(
                    &query_request(request_id, &invocation, &document_uri),
                    deadline,
                )?;
                self.pending_request = Some(request_id);
                self.await_response(request_id, deadline)
            };
            if !matches!(
                response,
                Ok(_) | Err(LspError::ServerError { .. } | LspError::DiagnosticsUnavailable)
            ) {
                return response;
            }
            self.pending_request = None;
            if self.open_close {
                self.write_current(&did_close_notification(&document_uri), deadline)?;
            }
            let response = response?;
            validate_query_result(
                invocation.query,
                &response,
                &document_uri,
                self.open_close.then_some(document.version),
                document.text(),
            )?;
            Ok(response)
        })();

        match result {
            Ok(response) => {
                if read_document(&self.workspace, &invocation.path)?.read_version()
                    != invocation.document.read_version.as_str()
                {
                    return Err(LspError::DocumentChanged);
                }
                normalized_result(
                    invocation.query,
                    invocation.position,
                    response,
                    &invocation.document,
                    self.open_close,
                )
            }
            // A correlated error completes this request, not the connection. Document close
            // above must succeed before a later independent query can reuse the server.
            Err(error @ (LspError::ServerError { .. } | LspError::DiagnosticsUnavailable)) => {
                Err(error)
            }
            Err(error) => {
                if matches!(error, LspError::Cancelled | LspError::TimedOut)
                    && self.pending_request.is_some()
                {
                    self.send_cancel_request();
                }
                self.terminate_session();
                Err(error)
            }
        }
    }

    /// Gracefully close an initialized server. A failed or uninitialized server is terminated
    /// directly; cleanup is always bounded. Dropping an executor performs this same best-effort
    /// protocol close and may wait up to the bounded cleanup timeout.
    pub fn close(&mut self) -> Result<(), LspError> {
        if self.closed {
            return Ok(());
        }
        let result = if self.capabilities.is_some() && self.process.is_some() {
            self.graceful_close()
        } else {
            Ok(())
        };
        let cleanup = self.close_process();
        self.closed = true;
        self.capabilities = None;
        self.open_close = false;
        self.pending_request = None;
        result.and(cleanup)
    }

    fn graceful_close(&mut self) -> Result<(), LspError> {
        let request_id = self.allocate_request_id()?;
        let timeout = if self.server.timeout.is_zero() {
            LSP_CLOSE_TIMEOUT
        } else {
            std::cmp::min(self.server.timeout, LSP_CLOSE_TIMEOUT)
        };
        let deadline = deadline_after(timeout);
        let result = (|| {
            self.write_default(&shutdown_request(request_id), deadline)?;
            self.pending_request = Some(request_id);
            let cleanup_cancellation = ProcessCancellation::default();
            let _ =
                self.await_response_with_cancellation(request_id, deadline, &cleanup_cancellation)?;
            self.pending_request = None;
            // The shutdown response is the protocol barrier. Give the terminal notification its
            // own short write budget so a response arriving at the edge of the read deadline is
            // still followed by `exit`.
            self.write_default(&exit_notification(), deadline_after(timeout))?;
            Ok::<_, LspError>(())
        })();
        self.pending_request = None;
        result
    }

    fn await_response(&mut self, expected_id: u64, deadline: Instant) -> Result<Value, LspError> {
        let cancellation = self.cancellation.clone();
        let mut budget = FrameBudget::query(self.server.output_limit_bytes);
        self.await_response_with_budget(expected_id, deadline, &cancellation, &mut budget)
    }

    fn await_response_with_cancellation(
        &mut self,
        expected_id: u64,
        deadline: Instant,
        cancellation: &ProcessCancellation,
    ) -> Result<Value, LspError> {
        let mut budget = FrameBudget::new(self.server.output_limit_bytes);
        self.await_response_with_budget(expected_id, deadline, cancellation, &mut budget)
    }

    fn await_response_with_budget(
        &mut self,
        expected_id: u64,
        deadline: Instant,
        cancellation: &ProcessCancellation,
        budget: &mut FrameBudget,
    ) -> Result<Value, LspError> {
        loop {
            match self.next_message(deadline, cancellation, budget)? {
                IncomingMessage::Response { id, result, error } => {
                    if id != json!(expected_id) {
                        return Err(LspError::InvalidResponse(
                            "LSP response id does not match the pending request".to_owned(),
                        ));
                    }
                    if let Some(error) = error {
                        return Err(parse_server_error(&error)?);
                    }
                    return Ok(result.expect("classified response has a result"));
                }
                // Push diagnostics and other notifications are not query results.
                IncomingMessage::Notification { .. } => {}
                IncomingMessage::Request { .. } => unreachable!("server requests are handled"),
            }
        }
    }

    fn await_server_status(
        &mut self,
        deadline: Instant,
        cancellation: &ProcessCancellation,
        budget: &mut FrameBudget,
    ) -> Result<(), LspError> {
        loop {
            match self.next_message(deadline, cancellation, budget)? {
                IncomingMessage::Notification { method, params }
                    if method == "experimental/serverStatus" =>
                {
                    let status: ServerStatusParams =
                        serde_json::from_value(params.unwrap_or(Value::Null)).map_err(|error| {
                            LspError::InvalidResponse(format!(
                                "invalid experimental/serverStatus params: {error}"
                            ))
                        })?;
                    let health = match status.health {
                        ServerHealth::Ok => "ok",
                        ServerHealth::Warning => "warning",
                        ServerHealth::Error => "error",
                    };
                    self.startup_status = Some(match status.message {
                        Some(message) => format!("health: {health}, message: {message}"),
                        None => format!("health: {health}"),
                    });
                    if status.quiescent {
                        return Ok(());
                    }
                }
                IncomingMessage::Notification { .. } => {}
                IncomingMessage::Response { .. } => {
                    return Err(LspError::InvalidResponse(
                        "unexpected LSP response while waiting for server status".to_owned(),
                    ));
                }
                IncomingMessage::Request { .. } => unreachable!("server requests are handled"),
            }
        }
    }

    fn next_message(
        &mut self,
        deadline: Instant,
        cancellation: &ProcessCancellation,
        budget: &mut FrameBudget,
    ) -> Result<IncomingMessage, LspError> {
        let command = self.server.argv[0].clone();
        let process = self.process_mut()?;
        loop {
            let (message, size) = read_frame(process, deadline, cancellation, budget, &command)?;
            let message = classify_message(message)?;
            budget.consume(&message, size)?;
            match message {
                IncomingMessage::Request { id, method } => {
                    let response = unsupported_server_request(&id, &method);
                    write_json(process, &response, deadline, cancellation, &command)?;
                }
                message => return Ok(message),
            }
        }
    }

    fn process_mut(&mut self) -> Result<&mut ProcessSession, LspError> {
        self.process.as_mut().ok_or(if self.closed {
            LspError::SessionClosed
        } else {
            LspError::NotInitialized
        })
    }

    fn write_current(&mut self, message: &Value, deadline: Instant) -> Result<(), LspError> {
        let cancellation = self.cancellation.clone();
        let command = self.server.argv[0].clone();
        write_json(
            self.process_mut()?,
            message,
            deadline,
            &cancellation,
            &command,
        )
    }

    fn write_default(&mut self, message: &Value, deadline: Instant) -> Result<(), LspError> {
        let command = self.server.argv[0].clone();
        write_json(
            self.process_mut()?,
            message,
            deadline,
            &ProcessCancellation::default(),
            &command,
        )
    }

    fn allocate_request_id(&mut self) -> Result<u64, LspError> {
        let request_id = self.next_request_id;
        self.next_request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or(LspError::RequestIdExhausted)?;
        Ok(request_id)
    }

    fn send_cancel_request(&mut self) {
        let Some(request_id) = self.pending_request else {
            return;
        };
        let deadline = deadline_after(LSP_CANCELLATION_WRITE_TIMEOUT);
        let command = self.server.argv[0].clone();
        if let Ok(process) = self.process_mut() {
            let _ = write_json(
                process,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancelRequest",
                    "params": {"id": request_id},
                }),
                deadline,
                &ProcessCancellation::default(),
                &command,
            );
        }
    }

    fn terminate_session(&mut self) {
        let _ = self.close_process();
        self.closed = true;
        self.capabilities = None;
        self.open_close = false;
        self.pending_request = None;
    }

    fn close_process(&mut self) -> Result<(), LspError> {
        let Some(mut process) = self.process.take() else {
            return Ok(());
        };
        process
            .close()
            .map_err(|error| map_process_error(error, &self.server.argv[0]))
    }
}

impl EffectExecutor for LspEffectExecutor {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        let request = dispatch.request();
        let execution = self
            .execute_intent(request.intent())
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            request.effect().effect_id().clone(),
            EffectOutcome::Applied,
            execution,
        ))
    }

    fn cancel(
        &mut self,
        request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        self.server
            .validate_intent(&self.workspace, self.trust, request.intent())
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.cancellation.cancel();
        if self.process.is_some() {
            self.send_cancel_request();
            self.close_process()
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
        }
        self.closed = true;
        self.capabilities = None;
        self.open_close = false;
        self.pending_request = None;
        Ok(EffectOutcome::Cancelled)
    }
}

impl Drop for LspEffectExecutor {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn initialize_request(request_id: u64, readiness: LspReadiness) -> Value {
    let mut request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "initialize",
        "params": {
            "processId": Value::Null,
            "clientInfo": {"name": "codepursuit", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": WORKSPACE_URI_ROOT,
            "capabilities": {
                "workspace": {"applyEdit": false},
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false},
                    "diagnostic": {"dynamicRegistration": false},
                    "publishDiagnostics": {"versionSupport": true},
                    "rename": {"dynamicRegistration": false},
                    "hover": {
                        "dynamicRegistration": false,
                        "contentFormat": ["markdown", "plaintext"]
                    }
                },
                "general": {"positionEncodings": ["utf-16"]}
            }
        }
    });
    if readiness == LspReadiness::ServerStatus {
        request["params"]["capabilities"]["experimental"] =
            json!({"serverStatusNotification": true});
    }
    request
}

fn initialized_notification() -> Value {
    json!({"jsonrpc": "2.0", "method": "initialized", "params": {}})
}

fn did_open_notification(document: &LspDocument, document_uri: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {"textDocument": {
            "uri": document_uri,
            "languageId": document.language_id,
            "version": document.version,
            "text": document.text,
        }}
    })
}

fn query_request(
    request_id: u64,
    invocation: &ValidatedLspInvocation,
    document_uri: &str,
) -> Value {
    let params = match invocation.query {
        LspQueryKind::WaitDiagnostics => unreachable!("waiting needs no request"),
        LspQueryKind::Rename => json!({
            "textDocument": {"uri": document_uri},
            "position": invocation.position,
            "newName": invocation.new_name,
        }),
        LspQueryKind::Diagnostics => json!({"textDocument": {"uri": document_uri}}),
        LspQueryKind::Definition => json!({
            "textDocument": {"uri": document_uri},
            "position": invocation.position.expect("definition has a position")
        }),
        LspQueryKind::Hover => json!({
            "textDocument": {"uri": document_uri},
            "position": invocation.position.expect("hover has a position")
        }),
        LspQueryKind::References => json!({
            "textDocument": {"uri": document_uri},
            "position": invocation.position.expect("references has a position"),
            "context": {"includeDeclaration": true}
        }),
    };
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": invocation.query.method(),
        "params": params,
    })
}

fn did_close_notification(document_uri: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": {"textDocument": {"uri": document_uri}}
    })
}

fn shutdown_request(request_id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": request_id, "method": "shutdown", "params": Value::Null})
}

fn exit_notification() -> Value {
    json!({"jsonrpc": "2.0", "method": "exit", "params": Value::Null})
}

fn normalized_result(
    query: LspQueryKind,
    position: Option<LspPosition>,
    query_result: Value,
    document: &LspDocumentWire,
    open_close: bool,
) -> Result<ToolResult, LspError> {
    let content = serde_json::to_string(&json!({
        "protocol": LSP_PROTOCOL_VERSION,
        "query": query,
        "position": position,
        "result": query_result,
        "document": {
            "path": document.path,
            "read_version": document.read_version,
            "size_bytes": document.size_bytes,
        },
        "document_sync": if open_close { "did_open" } else { "server_managed" },
    }))
    .map_err(|error| LspError::InvalidResponse(error.to_string()))?;
    ToolResult::json(
        content,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .map_err(|error| LspError::InvalidResponse(error.to_string()))
}

fn parse_initialize_result(response: &Value) -> Result<(LspCapabilities, bool), LspError> {
    let result = response.as_object().ok_or_else(|| {
        LspError::InvalidResponse("initialize result is not an object".to_owned())
    })?;
    let capabilities = result
        .get("capabilities")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            LspError::InvalidResponse("initialize capabilities are not an object".to_owned())
        })?;
    if let Some(position_encoding) = capabilities.get("positionEncoding") {
        let encoding = position_encoding.as_str().ok_or_else(|| {
            LspError::InvalidResponse("LSP positionEncoding is not a string".to_owned())
        })?;
        if encoding != "utf-16" {
            return Err(LspError::UnsupportedPositionEncoding(encoding.to_owned()));
        }
    }
    let open_close = parse_open_close(capabilities)?;
    let diagnostics = provider_capability(capabilities, "diagnosticProvider")?;
    Ok((
        LspCapabilities {
            definition: provider_capability(capabilities, "definitionProvider")?,
            references: provider_capability(capabilities, "referencesProvider")?,
            diagnostics,
            wait_diagnostics: open_close && !diagnostics,
            rename: provider_capability(capabilities, "renameProvider")?,
            hover: provider_capability(capabilities, "hoverProvider")?,
        },
        open_close,
    ))
}

fn provider_capability(
    capabilities: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<bool, LspError> {
    match capabilities.get(name) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Object(_)) => Ok(true),
        Some(_) => Err(LspError::InvalidResponse(format!(
            "LSP {name} capability has an invalid shape"
        ))),
    }
}

fn parse_open_close(capabilities: &serde_json::Map<String, Value>) -> Result<bool, LspError> {
    let Some(sync) = capabilities.get("textDocumentSync") else {
        return Ok(false);
    };
    match sync {
        // The numeric form is the backwards-compatible TextDocumentSyncKind. A non-zero
        // synchronization kind includes the open/full-snapshot and close lifecycle; only None
        // means that this client must not send document synchronization notifications. The
        // newer object form below is the only form that exposes an explicit openClose switch.
        Value::Number(value) => match value.as_u64() {
            Some(0) => Ok(false),
            Some(1 | 2) => Ok(true),
            _ => Err(LspError::InvalidResponse(
                "LSP textDocumentSync kind is invalid".to_owned(),
            )),
        },
        Value::Object(options) => match options.get("openClose") {
            None => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(LspError::InvalidResponse(
                "LSP textDocumentSync.openClose is not a boolean".to_owned(),
            )),
        },
        _ => Err(LspError::InvalidResponse(
            "LSP textDocumentSync has an invalid shape".to_owned(),
        )),
    }
}

#[derive(Deserialize)]
struct ServerStatusParams {
    health: ServerHealth,
    quiescent: bool,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ServerHealth {
    Ok,
    Warning,
    Error,
}

#[derive(Debug)]
enum IncomingMessage {
    Response {
        id: Value,
        result: Option<Value>,
        error: Option<Value>,
    },
    Request {
        id: Value,
        method: String,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
}

fn classify_message(message: Value) -> Result<IncomingMessage, LspError> {
    let object = message.as_object().ok_or_else(|| {
        LspError::InvalidResponse("LSP JSON-RPC message is not an object".to_owned())
    })?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(LspError::InvalidResponse(
            "LSP message has no jsonrpc 2.0 marker".to_owned(),
        ));
    }
    if let Some(method) = object.get("method") {
        let method = method
            .as_str()
            .ok_or_else(|| LspError::InvalidResponse("LSP method is not a string".to_owned()))?;
        if method.is_empty() || object.contains_key("result") || object.contains_key("error") {
            return Err(LspError::InvalidResponse(
                "LSP request or notification envelope is malformed".to_owned(),
            ));
        }
        if let Some(id) = object.get("id") {
            return Ok(IncomingMessage::Request {
                id: rpc_id(id)?,
                method: method.to_owned(),
            });
        }
        return Ok(IncomingMessage::Notification {
            method: method.to_owned(),
            params: object.get("params").cloned(),
        });
    }

    let id = object
        .get("id")
        .ok_or_else(|| LspError::InvalidResponse("LSP response has no id".to_owned()))?;
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");
    if has_result == has_error {
        return Err(LspError::InvalidResponse(
            "LSP response must contain exactly one result or error".to_owned(),
        ));
    }
    Ok(IncomingMessage::Response {
        id: rpc_id(id)?,
        result: object.get("result").cloned(),
        error: object.get("error").cloned(),
    })
}

fn rpc_id(value: &Value) -> Result<Value, LspError> {
    if value.is_string() || value.is_number() {
        Ok(value.clone())
    } else {
        Err(LspError::InvalidResponse(
            "LSP JSON-RPC id is not a string or number".to_owned(),
        ))
    }
}

fn parse_server_error(error: &Value) -> Result<LspError, LspError> {
    let object = error
        .as_object()
        .ok_or_else(|| LspError::InvalidResponse("LSP error is not an object".to_owned()))?;
    let code = object
        .get("code")
        .and_then(Value::as_i64)
        .ok_or_else(|| LspError::InvalidResponse("LSP error code is not an integer".to_owned()))?;
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| LspError::InvalidResponse("LSP error message is not a string".to_owned()))?;
    Ok(LspError::ServerError {
        code,
        message: message.to_owned(),
    })
}

fn unsupported_server_request(id: &Value, method: &str) -> Value {
    if method == "workspace/applyEdit" {
        json!({"jsonrpc": "2.0", "id": id, "result": {"applied": false}})
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not supported"}
        })
    }
}

fn validate_query_result(
    query: LspQueryKind,
    result: &Value,
    uri: &str,
    version: Option<i32>,
    text: &str,
) -> Result<(), LspError> {
    match query {
        LspQueryKind::Definition => validate_definition_result(result)?,
        LspQueryKind::References => {
            for location in value_as_items(result) {
                let uri = required_uri(location, "uri")?;
                validate_workspace_uri(uri)?;
            }
        }
        LspQueryKind::Diagnostics | LspQueryKind::WaitDiagnostics => {
            validate_diagnostic_report(result)?
        }
        LspQueryKind::Rename => feedback::validate_rename(result, uri, version, text)?,
        LspQueryKind::Hover => validate_hover_result(result)?,
    }
    Ok(())
}

fn validate_hover_result(result: &Value) -> Result<(), LspError> {
    if result.is_null() {
        return Ok(());
    }
    let hover = result
        .as_object()
        .ok_or_else(|| LspError::InvalidResponse("hover result is not an object".to_owned()))?;
    let contents = hover
        .get("contents")
        .ok_or_else(|| LspError::InvalidResponse("hover contents are missing".to_owned()))?;
    let valid_contents = match contents {
        Value::Array(items) => items.iter().all(is_marked_string),
        Value::Object(object) => {
            let markup = matches!(
                object.get("kind").and_then(Value::as_str),
                Some("markdown" | "plaintext")
            ) && object.get("value").is_some_and(Value::is_string);
            markup || is_marked_string(contents)
        }
        _ => is_marked_string(contents),
    };
    if !valid_contents {
        return Err(LspError::InvalidResponse(
            "hover contents have an invalid shape".to_owned(),
        ));
    }
    if let Some(range) = hover.get("range") {
        validate_range(range, "hover range")?;
    }
    Ok(())
}

fn is_marked_string(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Object(object) => {
            object.get("language").is_some_and(Value::is_string)
                && object.get("value").is_some_and(Value::is_string)
        }
        _ => false,
    }
}

fn validate_definition_result(result: &Value) -> Result<(), LspError> {
    let mut item_kind = None;
    for location in value_as_items(result) {
        let object = location.as_object().ok_or_else(|| {
            LspError::InvalidResponse("definition item is not an object".to_owned())
        })?;
        let is_link = match (object.contains_key("uri"), object.contains_key("targetUri")) {
            (true, false) => false,
            (false, true) => true,
            _ => {
                return Err(LspError::InvalidResponse(
                    "definition item is neither a Location nor a LocationLink".to_owned(),
                ));
            }
        };
        if item_kind.is_some_and(|kind| kind != is_link) {
            return Err(LspError::InvalidResponse(
                "definition response mixes Location and LocationLink items".to_owned(),
            ));
        }
        item_kind = Some(is_link);
        if is_link {
            validate_workspace_uri(required_uri(location, "targetUri")?)?;
            let target_range =
                require_object_field(object, "targetRange", "LocationLink targetRange")?;
            validate_range(target_range, "LocationLink targetRange")?;
            let target_selection_range = require_object_field(
                object,
                "targetSelectionRange",
                "LocationLink targetSelectionRange",
            )?;
            validate_range(target_selection_range, "LocationLink targetSelectionRange")?;
            if let Some(origin) = object.get("originSelectionRange") {
                validate_range(origin, "LocationLink originSelectionRange")?;
            }
        } else {
            validate_workspace_uri(required_uri(location, "uri")?)?;
            let range = require_object_field(object, "range", "Location range")?;
            validate_range(range, "Location range")?;
        }
    }
    Ok(())
}

fn require_object_field<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    label: &str,
) -> Result<&'a Value, LspError> {
    let value = object
        .get(field)
        .ok_or_else(|| LspError::InvalidResponse(format!("{label} is missing")))?;
    if !value.is_object() {
        return Err(LspError::InvalidResponse(format!(
            "{label} is not an object"
        )));
    }
    Ok(value)
}

fn validate_range(value: &Value, label: &str) -> Result<[LspPosition; 2], LspError> {
    let position = |endpoint: &str| -> Result<LspPosition, LspError> {
        let coordinate = |key: &str| {
            value[endpoint][key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| {
                    LspError::InvalidResponse(format!(
                        "{label} {endpoint}.{key} must be an unsigned 32-bit integer"
                    ))
                })
        };
        Ok(LspPosition::new(
            coordinate("line")?,
            coordinate("character")?,
        ))
    };
    let start = position("start")?;
    let end = position("end")?;
    if (start.line, start.character) > (end.line, end.character) {
        return Err(LspError::InvalidResponse(format!(
            "{label} ends before it starts"
        )));
    }
    Ok([start, end])
}

// Visit a snapshot once even when the server sends edits in reverse order.
fn validate_positions(text: &str, positions: &mut [LspPosition]) -> Result<(), &'static str> {
    positions.sort_unstable_by_key(|p| (p.line, p.character));
    let mut pending = positions.iter().peekable();
    for (line, content) in text.split('\n').enumerate() {
        let mut chars = content.trim_end_matches('\r').chars();
        let mut boundary = 0;
        while let Some(position) = pending.next_if(|p| p.line as usize == line) {
            while boundary < position.character {
                let ch = chars.next().ok_or(
                    "character is outside the line. LSP characters are zero-based UTF-16 code units",
                )?;
                boundary += ch.len_utf16() as u32;
            }
            if boundary != position.character {
                return Err("character is inside a UTF-16 surrogate pair");
            }
        }
        if pending.peek().is_none() {
            return Ok(());
        }
    }
    Err("line is outside the document. LSP lines are zero-based")
}

fn validate_diagnostic_report(result: &Value) -> Result<(), LspError> {
    let object = result.as_object().ok_or_else(|| {
        LspError::InvalidResponse("diagnostic result is not an object".to_owned())
    })?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| LspError::InvalidResponse("diagnostic result kind is missing".to_owned()))?;
    match kind {
        "full" => {
            let items = object
                .get("items")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    LspError::InvalidResponse("full diagnostic result has no items".to_owned())
                })?;
            for item in items {
                validate_diagnostic(item)?;
            }
        }
        "unchanged" => {
            return Err(LspError::InvalidResponse(
                "unchanged diagnostics require a previous result ID".to_owned(),
            ));
        }
        _ => {
            return Err(LspError::InvalidResponse(
                "diagnostic result kind is unsupported".to_owned(),
            ));
        }
    }
    if let Some(related) = object.get("relatedDocuments") {
        let related = related.as_object().ok_or_else(|| {
            LspError::InvalidResponse("related diagnostic documents are not an object".to_owned())
        })?;
        for (uri, report) in related {
            validate_workspace_uri(uri)?;
            validate_diagnostic_report(report)?;
        }
    }
    Ok(())
}

fn validate_diagnostic(value: &Value) -> Result<(), LspError> {
    let object = value
        .as_object()
        .ok_or_else(|| LspError::InvalidResponse("diagnostic is not an object".to_owned()))?;
    if !value["message"].is_string() {
        return Err(LspError::InvalidResponse(
            "diagnostic message must be a string".to_owned(),
        ));
    }
    validate_range(&value["range"], "diagnostic range")?;
    if let Some(related) = object.get("relatedInformation") {
        let related = related.as_array().ok_or_else(|| {
            LspError::InvalidResponse("diagnostic relatedInformation is not an array".to_owned())
        })?;
        for information in related {
            let location = information.get("location").ok_or_else(|| {
                LspError::InvalidResponse("diagnostic location is missing".to_owned())
            })?;
            validate_location_uri(location)?;
        }
    }
    Ok(())
}

fn optional_uri<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, LspError> {
    let Some(object) = value.as_object() else {
        return Err(LspError::InvalidResponse(
            "LSP location is not an object".to_owned(),
        ));
    };
    match object.get(key) {
        None => Ok(None),
        Some(value) => value.as_str().map(Some).ok_or_else(|| {
            LspError::InvalidResponse(format!("LSP location {key} is not a string"))
        }),
    }
}

fn required_uri<'a>(value: &'a Value, key: &str) -> Result<&'a str, LspError> {
    optional_uri(value, key)?
        .ok_or_else(|| LspError::InvalidResponse(format!("LSP location {key} is missing")))
}

fn validate_location_uri(location: &Value) -> Result<(), LspError> {
    let uri = required_uri(location, "uri")?;
    validate_workspace_uri(uri).map(|_| ())
}

fn value_as_items(value: &Value) -> &[Value] {
    match value {
        Value::Array(items) => items,
        Value::Null => &[],
        item => std::slice::from_ref(item),
    }
}

fn validate_workspace_uri(uri: &str) -> Result<WorkspaceRelativePathV1, LspError> {
    if uri.contains('?') || uri.contains('#') {
        return Err(LspError::OutOfScopeUri(uri.to_owned()));
    }
    let prefix = format!("{WORKSPACE_URI_ROOT}/");
    let Some(encoded_path) = uri.strip_prefix(&prefix) else {
        return Err(LspError::OutOfScopeUri(uri.to_owned()));
    };
    let bytes = encoded_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some(pair) = bytes.get(index + 1..index + 3) else {
                return Err(LspError::OutOfScopeUri(uri.to_owned()));
            };
            let Some(high) = hex_value(pair[0]) else {
                return Err(LspError::OutOfScopeUri(uri.to_owned()));
            };
            let Some(low) = hex_value(pair[1]) else {
                return Err(LspError::OutOfScopeUri(uri.to_owned()));
            };
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let decoded =
        String::from_utf8(decoded).map_err(|_| LspError::OutOfScopeUri(uri.to_owned()))?;
    WorkspaceRelativePathV1::new(decoded).map_err(|_| LspError::OutOfScopeUri(uri.to_owned()))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn workspace_uri(path: &WorkspaceRelativePathV1) -> String {
    let mut uri = String::from(WORKSPACE_URI_ROOT);
    uri.push('/');
    for byte in path.as_str().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    uri
}

fn deadline_after(timeout: Duration) -> Instant {
    Instant::now() + timeout
}

fn remaining(deadline: Instant) -> Result<Duration, LspError> {
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        Err(LspError::TimedOut)
    } else {
        Ok(duration)
    }
}

fn write_json(
    process: &mut ProcessSession,
    message: &Value,
    deadline: Instant,
    cancellation: &ProcessCancellation,
    command: &str,
) -> Result<(), LspError> {
    let frame = json_frame(message)?;
    write_frame(process, &frame, deadline, cancellation, command)
}

fn json_frame(message: &Value) -> Result<Vec<u8>, LspError> {
    let body =
        serde_json::to_vec(message).map_err(|error| LspError::InvalidIntent(error.to_string()))?;
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(&body);
    if frame.len() > MAX_PROCESS_STDIN_BYTES {
        return Err(LspError::InputTooLarge {
            observed: frame.len(),
            maximum: MAX_PROCESS_STDIN_BYTES,
        });
    }
    Ok(frame)
}

fn write_frame(
    process: &mut ProcessSession,
    frame: &[u8],
    deadline: Instant,
    cancellation: &ProcessCancellation,
    command: &str,
) -> Result<(), LspError> {
    let timeout = remaining(deadline)?;
    process
        .write(frame, timeout, cancellation)
        .map_err(|error| map_process_error(error, command))
}

struct FrameBudget {
    maximum: usize,
    remaining: usize,
    notifications: Option<usize>,
    publication_deadline: Option<Instant>,
}

impl FrameBudget {
    fn new(maximum: usize) -> Self {
        Self {
            maximum,
            remaining: maximum,
            notifications: None,
            publication_deadline: None,
        }
    }

    // Account for notifications separately from the response to a query.
    // Initialization (including readiness) and shutdown still have one shared allowance.
    fn query(maximum: usize) -> Self {
        Self {
            notifications: Some(2 * maximum),
            ..Self::new(maximum)
        }
    }

    fn frame_limit(&self) -> usize {
        self.maximum
            .min(self.remaining.max(self.notifications.unwrap_or_default()))
    }

    fn consume(&mut self, message: &IncomingMessage, size: usize) -> Result<(), LspError> {
        let (remaining, maximum) = match (message, &mut self.notifications) {
            (IncomingMessage::Notification { .. }, Some(bytes)) => (bytes, 2 * self.maximum),
            _ => (&mut self.remaining, self.maximum),
        };
        *remaining = remaining
            .checked_sub(size)
            .ok_or(LspError::OutputTooLarge { maximum })?;
        Ok(())
    }
}

fn read_frame(
    process: &mut ProcessSession,
    deadline: Instant,
    cancellation: &ProcessCancellation,
    budget: &FrameBudget,
    command: &str,
) -> Result<(Value, usize), LspError> {
    let mut header = Vec::new();
    loop {
        // read_line retains a partial first line. Once any header has been consumed,
        // only the full transport deadline can interrupt a frame.
        let waiting = budget.publication_deadline.filter(|_| header.is_empty());
        let timeout = match waiting {
            Some(until) => remaining(until).map_err(|_| LspError::DiagnosticsUnavailable)?,
            None => remaining(deadline)?,
        };
        let line = process
            .read_line(LSP_HEADER_MAX_BYTES, timeout, cancellation)
            .map_err(|error| match error {
                ProcessExecutionError::SessionTerminated(ProcessTermination::TimedOut)
                    if waiting.is_some() =>
                {
                    LspError::DiagnosticsUnavailable
                }
                ProcessExecutionError::SessionFrameTooLarge { .. } => LspError::HeaderTooLarge {
                    maximum: LSP_HEADER_MAX_BYTES,
                },
                other => map_process_error(other, command),
            })?;
        if !line.ends_with(b"\r\n") {
            return Err(LspError::InvalidResponse(
                "LSP header line is not CRLF terminated".to_owned(),
            ));
        }
        header.extend_from_slice(&line);
        if header.len() > LSP_HEADER_MAX_BYTES {
            return Err(LspError::HeaderTooLarge {
                maximum: LSP_HEADER_MAX_BYTES,
            });
        }
        if line == b"\r\n" {
            break;
        }
    }
    let header_text = std::str::from_utf8(&header)
        .map_err(|_| LspError::InvalidResponse("LSP header is not UTF-8".to_owned()))?;
    let content_length = parse_content_length(header_text)?;
    // The envelope kind is unknown until parsing. Reject a frame that cannot
    // fit either allowance before asking the process reader for its body.
    let size = header.len().saturating_add(content_length);
    if size > budget.frame_limit() {
        return Err(LspError::OutputTooLarge {
            maximum: budget.maximum,
        });
    }
    let body = process
        .read_exact(content_length, remaining(deadline)?, cancellation)
        .map_err(|error| map_process_error(error, command))?;
    let message = serde_json::from_slice(&body)
        .map_err(|error| LspError::InvalidResponse(error.to_string()))?;
    Ok((message, size))
}

fn parse_content_length(header: &str) -> Result<usize, LspError> {
    let mut content_length = None;
    for line in header.split("\r\n") {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            LspError::InvalidResponse("LSP header line has no field separator".to_owned())
        })?;
        if name.trim().is_empty() {
            return Err(LspError::InvalidResponse(
                "LSP header field name is empty".to_owned(),
            ));
        }
        if name.eq_ignore_ascii_case("Content-Length") {
            if content_length.is_some() {
                return Err(LspError::InvalidResponse(
                    "LSP header has duplicate Content-Length".to_owned(),
                ));
            }
            content_length = Some(value.trim().parse::<usize>().map_err(|_| {
                LspError::InvalidResponse("LSP Content-Length is not a number".to_owned())
            })?);
        }
    }
    content_length.ok_or_else(|| LspError::InvalidResponse("missing Content-Length".to_owned()))
}

fn map_process_error(error: ProcessExecutionError, command: &str) -> LspError {
    match error {
        ProcessExecutionError::Io { source, .. }
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            LspError::MissingServer {
                command: command.to_owned(),
            }
        }
        ProcessExecutionError::CancelledBeforeStart
        | ProcessExecutionError::SessionTerminated(ProcessTermination::Cancelled) => {
            LspError::Cancelled
        }
        ProcessExecutionError::SessionTerminated(ProcessTermination::TimedOut) => {
            LspError::TimedOut
        }
        ProcessExecutionError::SessionTerminated(ProcessTermination::Exited {
            code: Some(127),
        }) => LspError::MissingServer {
            command: command.to_owned(),
        },
        ProcessExecutionError::SessionTerminated(ProcessTermination::Exited { code }) => {
            LspError::NonZeroExit { code }
        }
        other => LspError::Process(other),
    }
}

#[derive(Debug)]
pub enum LspError {
    InvalidConfiguration(&'static str),
    UntrustedWorkspace,
    DocumentRead(WorkspaceFsError),
    DocumentNotUtf8,
    DocumentChanged,
    DiagnosticsUnavailable,
    DocumentTooLarge { observed: usize, maximum: usize },
    InputTooLarge { observed: usize, maximum: usize },
    InvalidIntent(String),
    IntentMismatch,
    MissingServer { command: String },
    Process(ProcessExecutionError),
    NonZeroExit { code: Option<i32> },
    TimedOut,
    Cancelled,
    OutputTooLarge { maximum: usize },
    HeaderTooLarge { maximum: usize },
    InvalidResponse(String),
    ServerError { code: i64, message: String },
    UnsupportedQuery(LspQueryKind),
    UnsupportedPositionEncoding(String),
    RequestIdExhausted,
    AlreadyInitialized,
    NotInitialized,
    SessionClosed,
    OutOfScopeUri(String),
}

impl LspError {
    pub fn remediation(&self) -> Option<&'static str> {
        matches!(self, Self::MissingServer { .. }).then_some(LSP_MISSING_SERVER_REMEDIATION)
    }
}

impl fmt::Display for LspError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(message) => write!(formatter, "invalid LSP: {message}"),
            Self::UntrustedWorkspace => write!(formatter, "LSP requires a trusted Workspace"),
            Self::DocumentRead(error) => write!(formatter, "LSP document read failed: {error}"),
            Self::DocumentNotUtf8 => formatter.write_str("LSP requires a UTF-8 text document"),
            Self::DiagnosticsUnavailable => formatter.write_str(
                "No versioned diagnostics arrived for this file. Run the project check to verify the change.",
            ),
            Self::DocumentChanged => formatter.write_str(
                "LSP document changed since planning; read it again and submit a new query",
            ),
            Self::DocumentTooLarge { observed, maximum } => write!(
                formatter,
                "LSP document is {observed} bytes; maximum is {maximum}"
            ),
            Self::InputTooLarge { observed, maximum } => write!(
                formatter,
                "LSP request frame is {observed} bytes; maximum is {maximum}"
            ),
            Self::InvalidIntent(message) => write!(formatter, "invalid LSP intent: {message}"),
            Self::IntentMismatch => write!(formatter, "ToolIntent does not match this LSP server"),
            Self::MissingServer { command } => write!(
                formatter,
                "configured LSP server {command} was not found. {LSP_MISSING_SERVER_REMEDIATION}"
            ),
            Self::Process(error) => write!(formatter, "LSP process failed: {error}"),
            Self::NonZeroExit { code } => {
                write!(
                    formatter,
                    "LSP server exited unsuccessfully with code {code:?}"
                )
            }
            Self::TimedOut => write!(formatter, "LSP request timed out"),
            Self::Cancelled => write!(formatter, "LSP request was cancelled"),
            Self::OutputTooLarge { maximum } => {
                write!(formatter, "LSP output exceeds the {maximum}-byte bound")
            }
            Self::HeaderTooLarge { maximum } => {
                write!(formatter, "LSP header exceeds the {maximum}-byte bound")
            }
            Self::InvalidResponse(message) => write!(formatter, "invalid LSP response: {message}"),
            Self::ServerError { code, message } => {
                write!(formatter, "LSP server error {code}: {message}")
            }
            Self::UnsupportedQuery(query) => {
                write!(formatter, "LSP query {query:?} is unsupported")
            }
            Self::UnsupportedPositionEncoding(encoding) => write!(
                formatter,
                "LSP server selected unsupported position encoding {encoding:?}; only UTF-16 is advertised"
            ),
            Self::RequestIdExhausted => write!(formatter, "LSP request id space is exhausted"),
            Self::AlreadyInitialized => write!(formatter, "LSP server is already initialized"),
            Self::NotInitialized => write!(formatter, "LSP server has not been initialized"),
            Self::SessionClosed => write!(formatter, "LSP session is closed"),
            Self::OutOfScopeUri(uri) => write!(formatter, "LSP returned out-of-scope URI {uri}"),
        }
    }
}

impl Error for LspError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::DocumentRead(error) => Some(error),
            Self::Process(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod hover_tests {
    use super::*;

    #[test]
    fn hover_provider_accepts_boolean_or_options() {
        for (provider, expected) in [
            (json!(true), true),
            (json!({"workDoneProgress": true}), true),
            (json!(false), false),
        ] {
            let response = json!({"capabilities": {"hoverProvider": provider}});
            let (capabilities, _) = parse_initialize_result(&response).unwrap();
            assert_eq!(capabilities.hover, expected);
        }
        let (capabilities, _) = parse_initialize_result(&json!({"capabilities": {}})).unwrap();
        assert!(!capabilities.hover);
        for provider in [Value::Null, json!("true"), json!([])] {
            let response = json!({"capabilities": {"hoverProvider": provider}});
            assert!(matches!(
                parse_initialize_result(&response),
                Err(LspError::InvalidResponse(_))
            ));
        }
    }

    #[test]
    fn hover_contents_accept_the_protocol_union_and_optional_range() {
        let valid = [
            Value::Null,
            json!({"contents": "signature"}),
            json!({"contents": {"language": "rust", "value": "fn f()"}}),
            json!({"contents": ["text", {"language": "rust", "value": "i32"}]}),
            json!({"contents": []}),
            json!({"contents": {"kind": "plaintext", "value": "plain"}}),
            json!({
                "contents": {"kind": "markdown", "value": "**类型** 😀"},
                "range": {
                    "start": {"line": 0, "character": 2},
                    "end": {"line": 0, "character": 5}
                }
            }),
        ];
        for result in valid {
            assert!(
                validate_query_result(
                    LspQueryKind::Hover,
                    &result,
                    "file:///workspace/main.rs",
                    None,
                    ""
                )
                .is_ok(),
                "valid hover result rejected: {result}"
            );
        }
    }

    #[test]
    fn hover_contents_reject_invalid_shapes_and_ranges() {
        let invalid = [
            json!("not a hover object"),
            json!([]),
            json!({}),
            json!({"contents": null}),
            json!({"contents": 1}),
            json!({"contents": {"kind": "html", "value": "x"}}),
            json!({"contents": {"kind": "markdown", "value": 1}}),
            json!({"contents": {"language": 1, "value": "x"}}),
            json!({"contents": {"language": "rust"}}),
            json!({"contents": ["ok", {"kind": "markdown", "value": "x"}]}),
            json!({"contents": ["ok", null]}),
            json!({"contents": "x", "range": null}),
            json!({"contents": "x", "range": {"start": {"line": 0, "character": 0}}}),
            json!({
                "contents": "x",
                "range": {
                    "start": {"line": -1, "character": 0},
                    "end": {"line": 0, "character": 1}
                }
            }),
        ];
        for result in invalid {
            assert!(
                matches!(
                    validate_query_result(
                        LspQueryKind::Hover,
                        &result,
                        "file:///workspace/main.rs",
                        None,
                        ""
                    ),
                    Err(LspError::InvalidResponse(_))
                ),
                "invalid hover result accepted: {result}"
            );
        }
    }
}
