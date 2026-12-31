#[path = "support/scripted_tools.rs"]
#[allow(dead_code)] // These tests use the scripted Provider without its CLI helper.
mod scripted_tools;

use codepursuit::{
    BuiltinToolError, BuiltinToolExecutor, BuiltinToolPlanner, CancellableProviderPort, CliOptions,
    DispatchCancellation, PROCESS_RUN_OPERATION, Product, ProductConfig, RunExit, SessionApproval,
    SessionRuntime, VERIFICATION_RUN_OPERATION, WORKSPACE_LIST_OPERATION,
    WorkspaceInstructionPolicy, serve_cli,
};
use codepursuit_core::{
    AccountProfileIdentity, CasSensitivity, ContextFragmentContent, ContextFragmentKind,
    InputAttachment, InputAttachmentPath, InputAttachmentSelection, ProviderApiSurfaceV1,
    ProviderCancellationOutcome, ProviderDiagnostic, ProviderDiagnosticDisposition,
    ProviderEndpointV1, ProviderEvent, ProviderFailureClass, ProviderKind, ProviderModelIdentity,
    ProviderPort, ProviderRequest, ProviderTargetV1, ProviderTerminal,
    ProviderTransportOptionsFingerprint, RuntimePortError, SafeProviderError, SemanticLedgerEntry,
    TurnTerminalState,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation, ProcessExecutionError};
use codepursuit_protocol::ProviderLiveSignal;
use codepursuit_protocol::{
    AssistantItemId, EffectOutcome, ModelAttemptId, SessionId, ToolCallId, WorkspaceId,
};
use codepursuit_storage::{
    FollowUpQueueKind, InputAttempt, MutationBlobInput, RecoveredInput, RecoveredInputState,
    RecoveryEditSnapshot, SessionDescriptor, SessionInputDraft, SqliteRuntimeJournal,
};
use codepursuit_testkit::{
    FixtureProvider, FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest,
};
use scripted_tools::ScriptedProvider;
use std::io::{BufReader, Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-cli-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Clone, Default)]
struct NoopCancellation;

impl DispatchCancellation for NoopCancellation {
    fn cancel(&self) {}
}

struct CliFixtureProvider(FixtureProvider, Vec<ProviderRequest>);

impl CliFixtureProvider {
    fn new(exchanges: Vec<FixtureProviderExchange>) -> Self {
        Self(FixtureProvider::new(exchanges), Vec::new())
    }

    fn fail_once_on(&mut self, request: FixtureProviderRequest) {
        self.0.fail_once_on(request);
    }
}

impl ProviderPort for CliFixtureProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        self.1.push(request.clone());
        ProviderPort::send(&mut self.0, request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        ProviderPort::cancel(&mut self.0, attempt_id)
    }
}

impl CancellableProviderPort for CliFixtureProvider {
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

    fn select_model(
        &mut self,
        _model: ProviderModelIdentity,
        _effort: Option<codepursuit_providers::NativeReasoningEffort>,
        _anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
        _gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }
}

struct LiveCliFixtureProvider {
    inner: FixtureProvider,
    signals: Vec<ProviderLiveSignal>,
    first_signal_ack: Option<Receiver<()>>,
}

impl ProviderPort for LiveCliFixtureProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        ProviderPort::send(&mut self.inner, request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        ProviderPort::cancel(&mut self.inner, attempt_id)
    }
}

impl CancellableProviderPort for LiveCliFixtureProvider {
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

    fn send_with_live(
        &mut self,
        request: ProviderRequest,
        emit: &mut dyn FnMut(ProviderLiveSignal),
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        for signal in std::mem::take(&mut self.signals) {
            emit(signal);
            if let Some(ack) = self.first_signal_ack.take() {
                ack.recv_timeout(Duration::from_secs(5))
                    .expect("the first live signal was rendered");
            }
        }
        self.send(request)
    }
}

struct FirstOutputWriter {
    bytes: Vec<u8>,
    first_flush_ack: Option<SyncSender<()>>,
}

impl FirstOutputWriter {
    fn new(first_flush_ack: SyncSender<()>) -> Self {
        Self {
            bytes: Vec::new(),
            first_flush_ack: Some(first_flush_ack),
        }
    }
}

impl Write for FirstOutputWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.bytes == b"Agent > durable"
            && let Some(ack) = self.first_flush_ack.take()
        {
            ack.send(()).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

struct RuntimeFixture {
    _directory: TestDirectory,
    runtime: SessionRuntime,
    session_id: SessionId,
}

struct CatalogGatedInput {
    first: Cursor<Vec<u8>>,
    second: Cursor<Vec<u8>>,
    models_loaded: Option<Receiver<()>>,
}

impl CatalogGatedInput {
    fn new(
        first: impl Into<Vec<u8>>,
        second: impl Into<Vec<u8>>,
        models_loaded: Receiver<()>,
    ) -> Self {
        Self {
            first: Cursor::new(first.into()),
            second: Cursor::new(second.into()),
            models_loaded: Some(models_loaded),
        }
    }
}

impl Read for CatalogGatedInput {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.first.position() < self.first.get_ref().len() as u64 {
            return self.first.read(buffer);
        }
        if let Some(models_loaded) = self.models_loaded.take() {
            models_loaded
                .recv()
                .map_err(|_| std::io::Error::other("model discovery ended before input release"))?;
        }
        self.second.read(buffer)
    }
}

fn runtime_fixture(label: &str, approval: SessionApproval) -> RuntimeFixture {
    runtime_fixture_with_target(label, approval, target())
}

fn runtime_fixture_with_target(
    label: &str,
    approval: SessionApproval,
    target: ProviderTargetV1,
) -> RuntimeFixture {
    let directory = TestDirectory::new(label);
    std::fs::write(directory.path().join("note.txt"), "hello from workspace\n").unwrap();
    let session_id = SessionId::new(format!("cli-{label}-session")).unwrap();
    let workspace_id = WorkspaceId::new(format!("cli-{label}-workspace")).unwrap();
    let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
    let runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        directory.path(),
        session_id.clone(),
        workspace_id,
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        approval,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    RuntimeFixture {
        _directory: directory,
        runtime,
        session_id,
    }
}

fn coding_runtime_fixture(label: &str) -> Option<RuntimeFixture> {
    coding_runtime_fixture_with_approval(label, SessionApproval::AllowOnce)
}

fn coding_runtime_fixture_with_approval(
    label: &str,
    approval: SessionApproval,
) -> Option<RuntimeFixture> {
    let directory = TestDirectory::new(label);
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let session_id = SessionId::new(format!("cli-{label}-session")).unwrap();
    let workspace_id = WorkspaceId::new(format!("cli-{label}-workspace")).unwrap();
    let workspace = ManagedWorkspace::open(directory.path(), workspace_id.clone()).unwrap();
    let intent = BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &ModelAttemptId::new(format!("cli-{label}-preflight-attempt")).unwrap(),
            ToolCallId::new(format!("cli-{label}-preflight-call")).unwrap(),
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
        )
        .unwrap();
    match BuiltinToolExecutor::new(&workspace).execute_intent(&intent) {
        Ok(execution) => assert_eq!(execution.outcome(), EffectOutcome::Applied),
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong CLI process enforcement");
            return None;
        }
        Err(error) => panic!("Strong CLI process preflight failed unexpectedly: {error}"),
    }
    drop(workspace);

    let descriptor = SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap();
    let runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        directory.path(),
        session_id.clone(),
        workspace_id,
        &descriptor,
        codepursuit::BuiltinToolPolicy::Coding,
        approval,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    Some(RuntimeFixture {
        _directory: directory,
        runtime,
        session_id,
    })
}

fn target() -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination-v1")
            .unwrap(),
        AccountProfileIdentity::profile("fixture-profile").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport-v1").unwrap(),
    )
}

fn anthropic_target() -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new("anthropic").unwrap(),
        ProviderEndpointV1::new(
            "https://anthropic.fixture.invalid",
            "/v1/messages",
            "anthropic-fixture-destination-v1",
        )
        .unwrap(),
        AccountProfileIdentity::profile("anthropic-fixture-profile").unwrap(),
        ProviderApiSurfaceV1::new("messages", "v1").unwrap(),
        ProviderModelIdentity::new("claude-fixture-current").unwrap(),
        ProviderTransportOptionsFingerprint::new("anthropic-fixture-transport-v1").unwrap(),
    )
}

fn attempt(session_id: &SessionId, index: u64) -> ModelAttemptId {
    ModelAttemptId::new(format!("{}:runtime:0:attempt:{index}", session_id.as_str())).unwrap()
}

fn final_exchange(
    request: FixtureProviderRequest,
    attempt_id: &ModelAttemptId,
    text: &str,
) -> FixtureProviderExchange {
    let assistant_item_id =
        AssistantItemId::new(format!("{}-assistant", attempt_id.as_str())).unwrap();
    FixtureProviderExchange {
        expected_request: request,
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: text.to_owned(),
            },
            FixtureProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: Vec::new(),
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

fn tool_exchange(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: &str,
) -> FixtureProviderExchange {
    tool_exchange_for(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        attempt_id,
        tool_call_id,
        operation,
        arguments,
    )
}

fn tool_exchange_with_assistant(
    attempt_id: &ModelAttemptId,
    assistant_text: &str,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: &str,
) -> FixtureProviderExchange {
    let assistant_item_id =
        AssistantItemId::new(format!("{}-assistant", attempt_id.as_str())).unwrap();
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: assistant_text.to_owned(),
            },
            FixtureProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: operation.to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: vec![tool_call_id.clone()],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

fn tool_exchange_for(
    expected_request: FixtureProviderRequest,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: &str,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request,
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: operation.to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id.clone()],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

fn failed_exchange(attempt_id: &ModelAttemptId) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::failed(
                    SafeProviderError::new(
                        ProviderFailureClass::Authentication,
                        "credential_rejected",
                        "the configured credential was rejected",
                    )
                    .unwrap(),
                ),
            },
        ],
    }
}

fn cancelled_exchange(attempt_id: &ModelAttemptId) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::provider_confirmed_cancelled(),
            },
        ],
    }
}

fn options(prompt: Option<&str>, interactive: bool, json: bool, approval: bool) -> CliOptions {
    CliOptions {
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
        interactive,
        input_echoes_to_diagnostics: false,
        json,
        interactive_approval: approval,
        local_config_display: None,
    }
}

const A121_PROJECT_SKILL: &str =
    "---\nname: review\ndescription: Review project files.\n---\nA121 PROJECT SKILL BODY\n";
const A121_PERSONAL_SKILL: &str =
    "---\nname: review\ndescription: Review personal files.\n---\nA121 PERSONAL SKILL BODY\n";
const A121_READ_CONTENT: &str = "A121 PREVIOUS WORKSPACE READ\n";
const A121_SKILL_CALL: &str = "a121-skill-call";
const A121_READ_CALL: &str = "a121-prior-read-call";

#[derive(Clone, Copy)]
enum A121SkillMutation {
    Frontmatter,
    InvalidUtf8,
    Directory,
    MissingDocument,
}

impl A121SkillMutation {
    fn apply(self, path: &Path) {
        match self {
            Self::Frontmatter => std::fs::write(path, b"not YAML frontmatter\n").unwrap(),
            Self::InvalidUtf8 => std::fs::write(path, [0xff, 0xfe]).unwrap(),
            Self::Directory => {
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            Self::MissingDocument => std::fs::remove_file(path).unwrap(),
        }
    }

    fn error(self) -> &'static str {
        match self {
            Self::Frontmatter => "YAML frontmatter must start with ---",
            Self::InvalidUtf8 => "is not valid UTF-8",
            Self::Directory => "Workspace access failed: Workspace target is not a regular file",
            Self::MissingDocument => "Skill \"review\" was not found",
        }
    }

    fn repair(self, path: &Path) {
        if matches!(self, Self::Directory) {
            std::fs::remove_dir(path).unwrap();
        }
        std::fs::write(path, A121_PROJECT_SKILL).unwrap();
    }
}

struct A121Provider {
    skill_path: PathBuf,
    mutation: Option<A121SkillMutation>,
    prior_read: bool,
    requests: Vec<ProviderRequest>,
    first_request_processed: bool,
}

impl ProviderPort for A121Provider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        self.requests.push(request);
        if !self.first_request_processed {
            self.first_request_processed = true;
            if let Some(mutation) = self.mutation {
                mutation.apply(&self.skill_path);
            }
            let mut calls = Vec::new();
            if self.prior_read {
                calls.push((
                    ToolCallId::new(A121_READ_CALL).unwrap(),
                    codepursuit::WORKSPACE_READ_OPERATION.to_owned(),
                    serde_json::json!({"schema_version": 1, "path": "note.txt"}),
                ));
            }
            calls.push((
                ToolCallId::new(A121_SKILL_CALL).unwrap(),
                "skill.read".to_owned(),
                serde_json::json!({"schema_version": 1, "name": "review"}),
            ));
            Ok(scripted_tools::tool_batch_events(&attempt_id, calls))
        } else {
            Ok(scripted_tools::text_response_events(
                &attempt_id,
                AssistantItemId::new(format!("a121-answer-{}", self.requests.len())).unwrap(),
                "A121 fixed Provider response".to_owned(),
            ))
        }
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for A121Provider {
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

// Isolate the personal Skill root without changing process-wide environment in parallel tests.
fn a121_isolated(test_name: &str, case: impl FnOnce()) {
    if std::env::var_os("CODEPURSUIT_A121_CHILD").is_some() {
        case();
        return;
    }

    let directory = TestDirectory::new("a121-xdg");
    let xdg = directory.path().join("xdg");
    std::fs::create_dir(&xdg).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test_name, "--exact", "--nocapture"])
        .env("XDG_CONFIG_HOME", &xdg)
        .env("CODEPURSUIT_A121_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated {test_name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn a121_tool_call<'a>(
    turn: &'a codepursuit_core::TurnState,
    id: &str,
) -> &'a codepursuit_core::ToolCallState {
    turn.attempts()[0]
        .tool_calls()
        .iter()
        .find(|call| call.tool_call_id().as_str() == id)
        .expect("the proposed tool call must be present")
}

fn a121_assert_effect(
    call: &codepursuit_core::ToolCallState,
    outcome: EffectOutcome,
    expected: &str,
) {
    assert_eq!(
        call.authorization(),
        Some(codepursuit_core::AuthorizationDecision::Allowed)
    );
    assert_eq!(call.effects().len(), 1);
    assert_eq!(
        call.effects()[0].phase(),
        codepursuit_core::ToolEffectPhase::OutcomeRecorded(outcome)
    );
    let Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect)) = call.committed_outcome()
    else {
        panic!("the Skill or workspace read must have a committed effect outcome");
    };
    assert_eq!(effect.outcome, outcome);
    assert_eq!(&effect.effect_id, call.effects()[0].effect_id());
    assert_eq!(effect.result.as_ref(), call.effects()[0].result());
    let content = effect.result.as_ref().unwrap().content().as_str();
    assert!(content.contains(expected), "{content}");
    assert!(!content.contains("A121 PERSONAL SKILL BODY"), "{content}");
}

fn a121_case(mutation: Option<A121SkillMutation>, prior_read: bool, instruction_policy: &str) {
    let directory = TestDirectory::new("a121-product");
    let workspace = directory.path().join("workspace");
    let skill_dir = workspace.join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_path = skill_dir.join("SKILL.md");
    std::fs::write(&skill_path, A121_PROJECT_SKILL).unwrap();
    std::fs::write(workspace.join("note.txt"), A121_READ_CONTENT).unwrap();

    let personal_dir = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap())
        .join("codepursuit/skills/review");
    std::fs::create_dir_all(&personal_dir).unwrap();
    std::fs::write(personal_dir.join("SKILL.md"), A121_PERSONAL_SKILL).unwrap();

    let database = directory.path().join("runtime.db");
    let session = SessionId::new("a121-session").unwrap();
    let mut config = serde_json::json!({
        "schema_version": 2,
        "database_path": &database,
        "workspace_root": &workspace,
        "workspace_id": "a121-workspace",
        "session_id": session.as_str(),
        "provider": {
            "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "synthetic", "account_profile": "synthetic",
            "api_revision": "2026-10-22", "model": "scripted-no-model-inference",
            "transport_options_fingerprint": "synthetic", "api_surface": "chat_completions"
        },
        "builtin_policy": "read_only", "approval_policy": "allow_once",
        "instruction_policy": "personal", "egress": {"expires_at_unix_ms": u64::MAX}
    });
    let personal = ProductConfig::from_json(&config.to_string())
        .unwrap()
        .load_skill("review")
        .unwrap();
    assert_eq!(personal.text, A121_PERSONAL_SKILL);
    config["instruction_policy"] = instruction_policy.into();
    let config = config.to_string();
    let mut product = Product::open_or_create(
        ProductConfig::from_json(&config).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = A121Provider {
        skill_path: skill_path.clone(),
        mutation,
        prior_read,
        requests: Vec::new(),
        first_request_processed: false,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("Read the review Skill"), false, false, true),
    )
    .unwrap();
    let output = String::from_utf8(output).unwrap();
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(provider.first_request_processed, "{diagnostics}");
    assert!(matches!(
        provider.requests[0],
        ProviderRequest::Start { .. }
    ));
    assert!(!output.contains("A121 PERSONAL SKILL BODY"), "{output}");
    assert!(
        !diagnostics.contains("A121 PERSONAL SKILL BODY"),
        "{diagnostics}"
    );
    assert!(!format!("{:?}", provider.requests).contains("A121 PERSONAL SKILL BODY"));

    let turn = product
        .parts_mut()
        .0
        .projection()
        .current_turn()
        .expect("the Provider request belongs to a Turn")
        .clone();

    assert_eq!(exit, RunExit::Success, "{diagnostics}");
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(turn.attempts().len(), 2);
    assert!(turn.attempts().iter().all(|attempt| {
        attempt.outcome() == Some(codepursuit_core::ModelAttemptOutcome::Completed)
    }));
    assert_eq!(provider.requests.len(), 2, "{diagnostics}");
    let ProviderRequest::Continue { context, .. } = &provider.requests[1] else {
        panic!("the second model request must receive the completed tool batch");
    };
    let skill = a121_tool_call(&turn, A121_SKILL_CALL);
    assert!(skill.intent().is_some());
    if prior_read {
        a121_assert_effect(
            a121_tool_call(&turn, A121_READ_CALL),
            EffectOutcome::Applied,
            A121_READ_CONTENT.trim(),
        );
    }
    if instruction_policy == "disabled" {
        assert_eq!(
            skill.authorization(),
            Some(codepursuit_core::AuthorizationDecision::Denied)
        );
        assert!(skill.effects().is_empty());
        assert!(matches!(
            skill.committed_outcome(),
            Some(codepursuit_protocol::CanonicalToolOutcome::NotExecuted(outcome))
                if outcome.reason == codepursuit_protocol::ToolNotExecutedReason::AuthorizationDenied
        ));
    } else if let Some(mutation) = mutation {
        a121_assert_effect(skill, EffectOutcome::Failed, mutation.error());
        assert!(diagnostics.contains("review"), "{diagnostics}");
        assert!(diagnostics.contains(mutation.error()), "{diagnostics}");
        let error = skill.effects()[0].result().unwrap().content().as_str();
        assert!(error.contains("review"), "{error}");
        if matches!(
            mutation,
            A121SkillMutation::Frontmatter | A121SkillMutation::InvalidUtf8
        ) {
            assert!(
                diagnostics.contains(".agents/skills/review/SKILL.md"),
                "{diagnostics}"
            );
        }
    } else {
        a121_assert_effect(skill, EffectOutcome::Applied, "A121 PROJECT SKILL BODY");
    }
    for call in turn.attempts()[0].tool_calls() {
        let outcomes = context
            .fragments()
            .iter()
            .filter_map(|fragment| match fragment.content() {
                ContextFragmentContent::ToolOutcome {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    outcome,
                    ..
                } if turn_id == turn.id()
                    && attempt_id == turn.attempts()[0].id()
                    && tool_call_id == call.tool_call_id() =>
                {
                    Some(outcome)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes, vec![call.committed_outcome().unwrap()]);
    }
    drop(product);

    let ledger = {
        let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
        for call in turn.attempts()[0].tool_calls() {
            let trace = journal
                .records()
                .iter()
                .flat_map(|record| record.events())
                .filter_map(|record| match record.event() {
                    codepursuit_core::ReducerEvent::ToolEffectExecutionStarted {
                        attempt_id,
                        tool_call_id,
                        effect_id,
                        ..
                    } if attempt_id == turn.attempts()[0].id()
                        && tool_call_id == call.tool_call_id() =>
                    {
                        Some((effect_id.clone(), None))
                    }
                    codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                        attempt_id,
                        tool_call_id,
                        effect_id,
                        outcome,
                        ..
                    } if attempt_id == turn.attempts()[0].id()
                        && tool_call_id == call.tool_call_id() =>
                    {
                        Some((effect_id.clone(), Some(*outcome)))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            if let Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect)) =
                call.committed_outcome()
            {
                assert_eq!(
                    trace,
                    vec![
                        (effect.effect_id.clone(), None),
                        (effect.effect_id.clone(), Some(effect.outcome))
                    ]
                );
            } else {
                assert!(trace.is_empty(), "a policy denial must not start an effect");
            }
        }
        journal.ledger().to_vec()
    };
    let mut reopened = Product::open_existing(
        ProductConfig::from_json(&config).unwrap(),
        session.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    assert_eq!(
        reopened.parts_mut().0.projection().current_turn(),
        Some(&turn)
    );
    let mut quiet = ScriptedProvider::default();
    let mut reopened_output = Vec::new();
    let mut reopened_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            reopened.parts_mut().0,
            &mut quiet,
            Cursor::new(b"/exit\n".to_vec()),
            &mut reopened_output,
            &mut reopened_diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(quiet.requests.is_empty());
    assert_eq!(
        reopened.parts_mut().0.projection().current_turn(),
        Some(&turn)
    );
    assert!(!String::from_utf8_lossy(&reopened_output).contains("A121 PERSONAL SKILL BODY"));
    assert!(!String::from_utf8_lossy(&reopened_diagnostics).contains("A121 PERSONAL SKILL BODY"));

    if let Some(mutation) = mutation {
        mutation.repair(&skill_path);
        let mut retry = ScriptedProvider {
            calls: [("skill.read", serde_json::json!({"name": "review"}))].into(),
            ..Default::default()
        };
        let mut retry_diagnostics = Vec::new();
        assert_eq!(
            serve_cli(
                reopened.parts_mut().0,
                &mut retry,
                Cursor::new(Vec::<u8>::new()),
                &mut Vec::new(),
                &mut retry_diagnostics,
                options(Some("Read the repaired review Skill"), false, false, true),
            )
            .unwrap(),
            RunExit::Success,
            "{}",
            String::from_utf8_lossy(&retry_diagnostics)
        );
        assert_eq!(retry.requests.len(), 2);
        assert!(matches!(retry.requests[0], ProviderRequest::Start { .. }));
        let retried_turn = reopened.parts_mut().0.projection().current_turn().unwrap();
        assert_ne!(retried_turn.id(), turn.id());
        assert_eq!(retried_turn.terminal(), Some(TurnTerminalState::Committed));
        a121_assert_effect(
            a121_tool_call(retried_turn, "call-1"),
            EffectOutcome::Applied,
            "A121 PROJECT SKILL BODY",
        );
        let outcomes = scripted_tools::outcome_texts(&retry);
        assert!(outcomes.iter().any(|(outcome, text)| {
            *outcome == EffectOutcome::Applied && text.contains("A121 PROJECT SKILL BODY")
        }));
        assert!(
            outcomes
                .iter()
                .all(|(_, text)| !text.contains("A121 PERSONAL SKILL BODY"))
        );
    }
    drop(reopened);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session).unwrap();
    assert!(journal.ledger().starts_with(&ledger));
}

#[test]
fn a121_invalid_frontmatter_reports_error_and_does_not_fall_back() {
    a121_isolated(
        "a121_invalid_frontmatter_reports_error_and_does_not_fall_back",
        || {
            a121_case(Some(A121SkillMutation::Frontmatter), false, "agents");
        },
    );
}

#[test]
fn a121_invalid_utf8_reports_error() {
    a121_isolated("a121_invalid_utf8_reports_error", || {
        a121_case(Some(A121SkillMutation::InvalidUtf8), false, "agents");
    });
}

#[test]
fn a121_directory_in_place_of_skill_document_reports_workspace_error() {
    a121_isolated(
        "a121_directory_in_place_of_skill_document_reports_workspace_error",
        || {
            a121_case(Some(A121SkillMutation::Directory), false, "agents");
        },
    );
}

#[test]
fn a121_prior_workspace_read_survives_skill_load_failure() {
    a121_isolated(
        "a121_prior_workspace_read_survives_skill_load_failure",
        || {
            a121_case(Some(A121SkillMutation::Frontmatter), true, "agents");
        },
    );
}

#[test]
fn a121_valid_workspace_skill_is_read() {
    a121_isolated("a121_valid_workspace_skill_is_read", || {
        a121_case(None, false, "agents");
    });
}

#[test]
fn a121_missing_project_skill_document_does_not_fall_back() {
    a121_isolated(
        "a121_missing_project_skill_document_does_not_fall_back",
        || {
            a121_case(Some(A121SkillMutation::MissingDocument), false, "agents");
        },
    );
}

#[test]
fn a121_disabled_skill_without_explicit_selection_is_denied() {
    a121_isolated(
        "a121_disabled_skill_without_explicit_selection_is_denied",
        || {
            a121_case(None, false, "disabled");
        },
    );
}

fn a023_prompt_is_accepted_after_reopen(interactive: bool, json: bool) {
    const FIRST_PROMPT: &str = "A02.3 first request";
    const SECOND_PROMPT: &str = "A02.3 unique request after reopen";
    const FIRST_REPLY: &str = "A02.3 first reply";
    const SECOND_REPLY: &str = "A02.3 second reply";

    let directory = TestDirectory::new("a023-single-request");
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let database = directory.path().join("session.db");
    let session = SessionId::new("a023-single-request-session").unwrap();
    let config = serde_json::json!({
        "schema_version": 2,
        "database_path": &database,
        "workspace_root": &workspace,
        "workspace_id": "a023-single-request-workspace",
        "session_id": session.as_str(),
        "provider": {
            "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "synthetic", "account_profile": "synthetic",
            "api_revision": "2026-10-22", "model": "scripted-no-model-inference",
            "transport_options_fingerprint": "synthetic", "api_surface": "chat_completions"
        },
        "builtin_policy": "read_only", "approval_policy": "allow_once",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    })
    .to_string();
    let mut product = Product::open_or_create(
        ProductConfig::from_json(&config).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        final_text: Some(FIRST_REPLY),
        ..Default::default()
    };
    let mut first_output = Vec::new();
    let mut first_diagnostics = Vec::new();
    let first_result = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut first_output,
        &mut first_diagnostics,
        options(Some(FIRST_PROMPT), false, false, true),
    )
    .map_err(|error| error.to_string());
    let first_request_count = provider.requests.len();
    let first_session = product.parts_mut().0.projection().session_id().clone();
    let first_turn = product
        .parts_mut()
        .0
        .projection()
        .current_turn()
        .map(|turn| (turn.id().clone(), turn.terminal()));
    drop(product);

    let first_ledger = {
        let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
        journal.ledger().to_vec()
    };
    provider.final_text = Some(SECOND_REPLY);
    let mut reopened = Product::open_existing(
        ProductConfig::from_json(&config).unwrap(),
        session.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let reopened_session = reopened.parts_mut().0.projection().session_id().clone();
    let mut second_output = Vec::new();
    let mut second_diagnostics = Vec::new();
    let second_result = serve_cli(
        reopened.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut second_output,
        &mut second_diagnostics,
        options(Some(SECOND_PROMPT), interactive, json, true),
    )
    .map_err(|error| error.to_string());
    let second_turn = reopened
        .parts_mut()
        .0
        .projection()
        .current_turn()
        .map(|turn| (turn.id().clone(), turn.terminal()));
    drop(reopened);
    let ledger = {
        let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
        journal.ledger().to_vec()
    };

    assert_eq!(
        first_result,
        Ok(RunExit::Success),
        "first CLI diagnostics: {}",
        String::from_utf8_lossy(&first_diagnostics)
    );
    assert_eq!(first_request_count, 1, "first Provider request count");
    assert!(matches!(
        provider.requests[0],
        ProviderRequest::Start { .. }
    ));
    assert!(String::from_utf8_lossy(&first_output).contains(FIRST_REPLY));
    let (first_turn_id, first_terminal) = first_turn.as_ref().expect("first Turn exists");
    assert_eq!(*first_terminal, Some(TurnTerminalState::Committed));
    assert_eq!(
        first_ledger
            .iter()
            .filter(|entry| matches!(
                entry,
                SemanticLedgerEntry::UserInputAccepted { turn_id, input, .. }
                    if turn_id == first_turn_id && input == FIRST_PROMPT
            ))
            .count(),
        1
    );
    assert_eq!(first_session, session);
    assert_eq!(reopened_session, session);
    assert_eq!(
        second_result,
        Ok(RunExit::Success),
        "reopened CLI diagnostics: {}",
        String::from_utf8_lossy(&second_diagnostics)
    );
    assert_eq!(
        provider.requests.len(),
        first_request_count + 1,
        "reopened CLI must send exactly one new Provider request; diagnostics: {}",
        String::from_utf8_lossy(&second_diagnostics)
    );
    let ProviderRequest::Start {
        attempt_id,
        context,
        ..
    } = &provider.requests[first_request_count]
    else {
        panic!("the reopened prompt must start a Provider request");
    };
    assert_eq!(
        context
            .fragments()
            .iter()
            .filter(|fragment| {
                fragment.kind() == ContextFragmentKind::UserInput
                    && matches!(
                        fragment.content(),
                        ContextFragmentContent::Text(text)
                            | ContextFragmentContent::UserInput { text, .. }
                            if text == SECOND_PROMPT
                    )
            })
            .count(),
        1,
        "the Provider request must contain the new prompt once"
    );
    let (second_turn_id, second_terminal) = second_turn.as_ref().expect("second Turn exists");
    assert_ne!(second_turn_id, first_turn_id);
    assert_eq!(*second_terminal, Some(TurnTerminalState::Committed));
    assert!(!first_ledger.iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::UserInputAccepted { input, .. } if input == SECOND_PROMPT
    )));
    let added_ledger = ledger
        .strip_prefix(first_ledger.as_slice())
        .expect("reopening must retain the first Turn's ledger");
    let accepted_turns: Vec<_> = added_ledger
        .iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::UserInputAccepted { turn_id, input, .. }
                if input == SECOND_PROMPT =>
            {
                Some(turn_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(accepted_turns, [second_turn_id]);
    assert!(added_ledger.iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id, attempt_id: committed_attempt, text, ..
        } if turn_id == second_turn_id && committed_attempt == attempt_id && text == SECOND_REPLY
    )));
    assert!(String::from_utf8_lossy(&second_output).contains(SECOND_REPLY));
    if json {
        let view: serde_json::Value = serde_json::from_slice(&second_output).unwrap();
        assert_eq!(view["schema_version"], 2);
        assert_eq!(view["session_id"], session.as_str());
        assert_eq!(view["runtime"]["turn"]["turn_id"], second_turn_id.as_str());
        assert_eq!(view["runtime"]["turn"]["state"], "committed");
        assert!(view["items"].as_array().unwrap().iter().any(|item| {
            item["content"]["kind"] == "assistant"
                && item["content"]["value"]["text"] == SECOND_REPLY
                && item["content"]["value"]["turn_id"] == second_turn_id.as_str()
                && item["content"]["value"]["attempt_id"] == attempt_id.as_str()
        }));
    }
}

#[test]
fn a023_interactive_prompt_is_accepted_after_reopen() {
    a023_prompt_is_accepted_after_reopen(true, false);
}

#[test]
fn a023_noninteractive_prompt_is_accepted_after_reopen() {
    a023_prompt_is_accepted_after_reopen(false, false);
}

#[test]
fn a023_json_prompt_is_accepted_after_reopen() {
    a023_prompt_is_accepted_after_reopen(false, true);
}

#[test]
fn direct_cli_one_turn_rejects_prompt_over_text_limit_before_dispatch() {
    let mut fixture = runtime_fixture("one-turn-prompt-boundary", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let oversized = "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES + 1);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let error = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some(&oversized), false, false, false),
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("64 KiB"));
    assert!(provider.1.is_empty());
    assert_eq!(fixture.runtime.cursor().0, 0);
}

#[test]
fn cli_long_single_line_preserves_eight_mib_without_dispatch() {
    let mut fixture = runtime_fixture("long-material-line", SessionApproval::Deny);
    let prefix = "开头🙂 ";
    let suffix = "\t\r";
    let text = format!(
        "{prefix}{}{suffix}",
        "x".repeat(codepursuit_core::MAX_INPUT_MATERIAL_BYTES - prefix.len() - suffix.len())
    );
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("{text}\n/material\n/exit\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Saved material"), "{diagnostics}");
    assert!(
        diagnostics.contains("Selected material: 0 bytes"),
        "{diagnostics}"
    );

    let root = fixture._directory.path();
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), fixture.session_id.clone())
            .unwrap();
    let materials = journal.input_materials().unwrap();
    assert_eq!(materials.len(), 1);
    assert_eq!(
        journal
            .read_cas_blob(root.join("runtime.db.cas"), &materials[0].source_blob)
            .unwrap(),
        text.as_bytes()
    );
    assert!(
        journal
            .input_draft()
            .unwrap()
            .is_none_or(|draft| draft.attachments.is_empty())
    );
}

#[test]
fn cli_import_select_reopen_and_send_only_explicit_ranges() {
    let label = "material-import-reopen";
    let mut fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let source = "甲 SELECT_A\r\nlocal ONLY_UNSELECTED marker\n末 SELECT_B 继续\n";
    std::fs::write(root.join("material log.txt"), source).unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/material add 'material log.txt'\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), fixture.session_id.clone())
            .unwrap();
    let materials = journal.input_materials().unwrap();
    assert_eq!(materials.len(), 1);
    let id = materials[0].material_id.clone();
    drop(journal);

    let second_start = source.find("SELECT_B").unwrap();
    let second_end = second_start + "SELECT_B".len();
    let commands = format!(
        "/material show {id}\n/material select {id} 1:1\n/material select {id} none\n/material select {id} 1:1\n/material select {id} bytes:{second_start}:{second_end}\n/material\n/exit\n"
    );
    diagnostics.clear();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(commands.into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Selected material: 0 bytes"),
        "{diagnostics}"
    );
    let first_end = "甲 SELECT_A\r\n".len();
    let first_label = format!("[bytes 0..{first_end}]");
    let second_label = format!("[bytes {second_start}..{second_end}]");
    let listing = diagnostics.rsplit_once("Materials:").unwrap().1;
    assert!(
        listing.find(&first_label).unwrap() < listing.find(&second_label).unwrap(),
        "{listing}"
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), fixture.session_id.clone())
            .unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    assert_eq!(draft.attachments.len(), 2);
    assert_eq!(
        draft.attachments[0].material_source().unwrap().1,
        0..first_end
    );
    assert_eq!(
        draft.attachments[1].material_source().unwrap().1,
        second_start..second_end
    );
    drop(journal);

    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut reopen_output = Vec::new();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/material\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut reopen_output,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let reopen_output = String::from_utf8(reopen_output).unwrap();
    assert!(
        reopen_output.contains(&first_label) && reopen_output.contains(&second_label),
        "{reopen_output}"
    );

    let attempt_id = attempt(&session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "done",
    )]);
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"Summarize the selected excerpts\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    let context = match &provider.1[0] {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    let attachments = context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::UserInput { attachments, .. } => Some(attachments),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        attachments
            .iter()
            .map(|part| part.bytes().to_vec())
            .collect::<Vec<_>>(),
        vec!["甲 SELECT_A\r\n".as_bytes().to_vec(), b"SELECT_B".to_vec()]
    );
    assert!(
        attachments
            .iter()
            .all(|part| !String::from_utf8_lossy(part.bytes()).contains("ONLY_UNSELECTED"))
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), session_id).unwrap();
    assert_eq!(journal.input_materials().unwrap().len(), 1);
}

#[test]
fn cli_reopened_material_fragments_replace_remove_and_keep_queued_capture() {
    let label = "material-fragment-edit";
    let mut fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let source = "A1\nA2\nB1\nB2\nC1\nC2\n";
    std::fs::write(root.join("source.txt"), source).unwrap();
    std::fs::write(root.join("other.txt"), "X\n").unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/material add source.txt\n/material add other.txt\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    let cas_root = root.join("runtime.db.cas");
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), fixture.session_id.clone())
            .unwrap();
    let materials = journal.input_materials().unwrap();
    let id = materials
        .iter()
        .find(|material| {
            journal
                .read_cas_blob(&cas_root, &material.source_blob)
                .unwrap()
                == source.as_bytes()
        })
        .unwrap()
        .material_id
        .clone();
    let other_id = materials
        .iter()
        .find(|material| material.material_id != id)
        .unwrap()
        .material_id
        .clone();
    drop(journal);

    let commands = format!(
        "/material select {id} 1:2\n/material select {other_id} 1:1\n/material select {id} 5:6\n/exit\n"
    );
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(commands.into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let mut journal =
        SqliteRuntimeJournal::open(root.join("runtime.db"), session_id.clone()).unwrap();
    let initial = journal.input_draft().unwrap().unwrap();
    assert_eq!(initial.attachments.len(), 3);
    let queued_selection = initial.attachments[0].clone();
    let queued_blob = MutationBlobInput::new(
        b"A1\nA2\n".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let captured = InputAttachment::new(
        queued_selection.path().clone(),
        queued_blob.reference().clone(),
    )
    .unwrap();
    journal
        .check_follow_up_queue_admission(
            "previously queued",
            std::slice::from_ref(&queued_selection),
            std::slice::from_ref(&captured),
        )
        .unwrap();
    journal
        .publish_input_attachment(&cas_root, &queued_blob)
        .unwrap();
    let queued = journal
        .enqueue_follow_up(
            "previously queued".to_owned(),
            vec![queued_selection.clone()],
            vec![captured],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut diagnostics = Vec::new();
    let commands = format!(
        "/material replace {} 1 3:4\n/material\n/exit\n",
        &id[..id.len() - 2]
    );
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(commands.into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    let listing = String::from_utf8(diagnostics).unwrap();
    let first = format!("#1 material:{id}#1 [bytes 6..12]");
    let middle = format!("#1 material:{other_id}#1 [bytes 0..2]");
    let last = format!("#2 material:{id}#1 [bytes 12..18]");
    let listing = listing.rsplit_once("Materials:").unwrap().1;
    assert!(listing.find(&first).unwrap() < listing.find(&middle).unwrap());
    assert!(listing.find(&middle).unwrap() < listing.find(&last).unwrap());
    drop(runtime);
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), session_id.clone()).unwrap();
    let replaced = journal.input_draft().unwrap().unwrap();
    assert!(replaced.version > initial.version);
    assert_eq!(replaced.attachments.len(), 3);
    assert_eq!(replaced.attachments[0].material_source().unwrap().1, 6..12);
    assert_eq!(replaced.attachments[1], initial.attachments[1]);
    assert_eq!(replaced.attachments[2], initial.attachments[2]);
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(format!("/material unselect {id} 2\n/exit\n").into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    drop(runtime);
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), session_id.clone()).unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    assert_eq!(draft.attachments, replaced.attachments[..2]);
    let queued_after = journal
        .follow_up_queue_entry(&queued.queue_id)
        .unwrap()
        .unwrap();
    assert_eq!(queued_after.attachments, vec![queued_selection]);
    assert_eq!(
        journal
            .read_cas_blob(&cas_root, queued_after.captured_attachments[0].blob())
            .unwrap(),
        b"A1\nA2\n"
    );
    assert_eq!(
        journal
            .read_cas_blob(
                &cas_root,
                &materials
                    .iter()
                    .find(|m| m.material_id == id)
                    .unwrap()
                    .source_blob
            )
            .unwrap(),
        source.as_bytes()
    );
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let attempt_id = attempt(&session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "done",
    )]);
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"Use the edited material\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    let context = match &provider.1[0] {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => panic!("expected a compiled context"),
    };
    let attachments = context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::UserInput { attachments, .. } => Some(attachments),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        attachments
            .iter()
            .map(|part| part.bytes().to_vec())
            .collect::<Vec<_>>(),
        vec![b"B1\nB2\n".to_vec(), b"X\n".to_vec()]
    );
}

#[test]
fn cli_oversized_recovery_edit_preserves_the_original_edit_and_saves_material() {
    let label = "material-recovery-edit";
    let fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let item = RecoveredInput {
        recovery_id: "recovery-material".to_owned(),
        version: 0,
        input: "original recovered text".to_owned(),
        attachments: Vec::new(),
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Enqueue {
            queue_id: "recovery-material-queue".to_owned(),
        },
        reason: Some("fixture rejection".to_owned()),
    };
    let mut journal =
        SqliteRuntimeJournal::open(root.join("runtime.db"), session_id.clone()).unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 1,
                input: "original composer".to_owned(),
                attachments: Vec::new(),
            },
            &[item],
        )
        .unwrap();
    drop(journal);
    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let text = format!(
        "恢复{}\t",
        "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES)
    );
    let input = format!("/draft edit recovery-material\n{text}\n/draft save\n/exit\n");
    let mut provider = CliFixtureProvider::new(Vec::new());
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(input.into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), session_id).unwrap();
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "original composer"
    );
    assert_eq!(
        journal.recovered_inputs().unwrap()[0].input,
        "original recovered text"
    );
    let material = journal.input_materials().unwrap().pop().unwrap();
    assert_eq!(
        journal
            .read_cas_blob(root.join("runtime.db.cas"), &material.source_blob)
            .unwrap(),
        text.as_bytes()
    );
}

#[test]
fn cli_material_delete_saves_the_cleared_selection_before_removing_the_row() {
    let mut fixture = runtime_fixture("material-delete-order", SessionApproval::Deny);
    let root = fixture._directory.path();
    let database = root.join("runtime.db");
    std::fs::write(root.join("source.txt"), "selected\nlocal\n").unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/material add source.txt\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    let id = journal.input_materials().unwrap()[0].material_id.clone();
    drop(journal);
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/material select {id} 1:1\n/exit\n").into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();

    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_material_snapshot BEFORE INSERT ON session_input_drafts BEGIN SELECT RAISE(ABORT, 'forced snapshot failure'); END;").unwrap();
    drop(connection);
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/material delete {id}\n/exit --without-saving\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    let snapshot_diagnostics = String::from_utf8_lossy(&diagnostics);
    assert!(
        snapshot_diagnostics.contains("forced snapshot failure"),
        "{snapshot_diagnostics}"
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    assert_eq!(journal.input_materials().unwrap().len(), 1);
    assert_eq!(journal.input_draft().unwrap().unwrap().attachments.len(), 1);
    drop(journal);

    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch("DROP TRIGGER fail_material_snapshot; CREATE TRIGGER fail_material_delete BEFORE DELETE ON session_input_materials BEGIN SELECT RAISE(ABORT, 'forced delete failure'); END;").unwrap();
    drop(connection);
    diagnostics.clear();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/material delete {id}\n/exit\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    let delete_diagnostics = String::from_utf8_lossy(&diagnostics);
    assert!(
        delete_diagnostics.contains("forced delete failure"),
        "{delete_diagnostics}"
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    assert_eq!(journal.input_materials().unwrap().len(), 1);
    assert!(
        journal
            .input_draft()
            .unwrap()
            .is_none_or(|draft| draft.attachments.is_empty())
    );
    drop(journal);

    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch("DROP TRIGGER fail_material_delete;")
        .unwrap();
    drop(connection);
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/material delete {id}\n/exit\n").into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    assert!(journal.input_materials().unwrap().is_empty());
}

#[test]
fn cli_material_save_failure_keeps_identity_and_exposes_all_text_on_eof() {
    let mut fixture = runtime_fixture("material-save-failure", SessionApproval::Deny);
    let root = fixture._directory.path();
    let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_material_save BEFORE INSERT ON session_input_materials BEGIN SELECT RAISE(ABORT, 'forced material failure'); END;").unwrap();
    drop(connection);

    let first = format!(
        "first🙂{}\t\r",
        "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES)
    );
    let second = format!(
        "second{}",
        "y".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES)
    );
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    let error = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("{first}\n{second}\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("forced material failure"),
        "{error}"
    );
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    let id = diagnostics
        .split("Material ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .expect("failed candidate ID is displayed")
        .to_owned();
    let recovered = diagnostics
        .split("Unsaved material as a JSON string:\n")
        .skip(1)
        .map(|remainder| serde_json::from_str::<String>(remainder.lines().next().unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(recovered, vec![second, first.clone()]);

    let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
    connection
        .execute_batch("DROP TRIGGER fail_material_save;")
        .unwrap();
    drop(connection);
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/exit\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    let journal =
        SqliteRuntimeJournal::open_read_only(root.join("runtime.db"), fixture.session_id.clone())
            .unwrap();
    let materials = journal.input_materials().unwrap();
    assert_eq!(materials.len(), 1);
    assert_eq!(materials[0].material_id, id);
    assert_eq!(
        journal
            .read_cas_blob(root.join("runtime.db.cas"), &materials[0].source_blob)
            .unwrap(),
        first.as_bytes()
    );
}

#[test]
fn cli_shows_full_pending_material_when_the_material_list_is_unreadable() {
    let mut fixture = runtime_fixture("pending-material-list-error", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_material_save BEFORE INSERT ON session_input_materials BEGIN SELECT RAISE(ABORT, 'forced material failure'); END;").unwrap();
    drop(connection);

    let text = format!(
        "original🙂{}\r\t\u{85}",
        "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES)
    );
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("{text}\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap_err();
    let first_diagnostics = String::from_utf8(diagnostics).unwrap();
    let id = first_diagnostics
        .split("Material ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();

    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch("DROP TABLE session_input_materials;")
        .unwrap();
    drop(connection);

    let mut diagnostics = Vec::new();
    let error = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/material show {id}\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("session_input_materials"),
        "{error}"
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains(&format!("Pending material {id}:")),
        "{diagnostics}"
    );
    let recovered = diagnostics
        .split("Unsaved material as a JSON string:\n")
        .skip(1)
        .map(|remainder| serde_json::from_str::<String>(remainder.lines().next().unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(recovered, vec![text.clone(), text]);
    assert!(provider.1.is_empty());
}

#[test]
fn one_turn_interactive_material_failure_preserves_candidate_and_saved_composer() {
    struct MaterialFailureDiagnostics {
        bytes: Vec<u8>,
        ready: Option<std::sync::mpsc::Sender<()>>,
        repair_database: Option<PathBuf>,
    }

    impl Write for MaterialFailureDiagnostics {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self
                .bytes
                .windows(b"save failed".len())
                .any(|part| part == b"save failed")
                && let Some(ready) = self.ready.take()
            {
                if let Some(database) = self.repair_database.take() {
                    let connection =
                        rusqlite::Connection::open(database).map_err(std::io::Error::other)?;
                    connection
                        .execute_batch("DROP TRIGGER fail_material_save;")
                        .map_err(std::io::Error::other)?;
                }
                ready.send(()).map_err(std::io::Error::other)?;
            }
            Ok(())
        }
    }

    for repair_before_close in [false, true] {
        let label = if repair_before_close {
            "one-turn-material-repaired"
        } else {
            "one-turn-material-failed"
        };
        let mut fixture = runtime_fixture(label, SessionApproval::Deny);
        let root = fixture._directory.path();
        let database = root.join("runtime.db");
        let mut journal =
            SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
        let original_attachment =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("note.txt").unwrap());
        journal
            .save_input_draft(
                "existing composer".to_owned(),
                vec![original_attachment.clone()],
            )
            .unwrap();
        let original = journal.input_draft().unwrap().unwrap();
        drop(journal);
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_material_save BEFORE INSERT ON session_input_materials BEGIN SELECT RAISE(ABORT, 'forced one-turn material failure'); END;").unwrap();
        drop(connection);

        let text = format!(
            "one-turn🙂{}\t\r",
            "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES)
        );
        let attempt_id = attempt(&fixture.session_id, 1);
        let (ready, received) = mpsc::channel();
        let mut provider = GatedCliProvider {
            inner: CliFixtureProvider::new(vec![final_exchange(
                FixtureProviderRequest::Start {
                    attempt_id: attempt_id.clone(),
                },
                &attempt_id,
                "one-turn completed",
            )]),
            ready: Some(received),
        };
        let mut diagnostics = MaterialFailureDiagnostics {
            bytes: Vec::new(),
            ready: Some(ready),
            repair_database: repair_before_close.then(|| database.clone()),
        };
        let result = serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(format!("{text}\n").into_bytes()),
            &mut Vec::new(),
            &mut diagnostics,
            options(Some("one-turn request"), true, false, false),
        );
        assert_eq!(provider.inner.1.len(), 1);
        let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
        let id = diagnostics
            .split("Material ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned();
        if repair_before_close {
            assert_eq!(result.unwrap(), RunExit::Success);
        } else {
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("forced one-turn material failure"),
                "{error}"
            );
            let json = diagnostics
                .split("Unsaved material as a JSON string:\n")
                .nth(1)
                .expect("the failed one-turn exposes its pending material")
                .lines()
                .next()
                .unwrap();
            assert_eq!(serde_json::from_str::<String>(json).unwrap(), text);
        }

        let journal =
            SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
        assert_eq!(journal.input_draft().unwrap(), Some(original.clone()));
        drop(journal);
        if !repair_before_close {
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection
                .execute_batch("DROP TRIGGER fail_material_save;")
                .unwrap();
            drop(connection);
            let mut provider = CliFixtureProvider::new(Vec::new());
            serve_cli(
                &mut fixture.runtime,
                &mut provider,
                Cursor::new(b"/exit\n".to_vec()),
                &mut Vec::new(),
                &mut Vec::new(),
                options(None, true, false, false),
            )
            .unwrap();
            assert!(provider.1.is_empty());
        }
        let journal =
            SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
        let materials = journal.input_materials().unwrap();
        assert_eq!(materials.len(), 1);
        assert_eq!(materials[0].material_id, id);
        assert_eq!(
            journal
                .read_cas_blob(root.join("runtime.db.cas"), &materials[0].source_blob)
                .unwrap(),
            text.as_bytes()
        );
        assert_eq!(journal.input_draft().unwrap(), Some(original));
    }
}

#[test]
fn cli_oversized_commands_and_shell_lines_do_not_become_material() {
    let mut fixture = runtime_fixture("material-roles", SessionApproval::Deny);
    let padding = "x".repeat(codepursuit::MAX_INTERFACE_JSONL_BYTES + 1);
    let input = format!("/{padding}\n!{padding}\n/exit\n");
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(input.into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(
        diagnostics
            .matches("command or response exceeds 128 KiB")
            .count(),
        2,
        "{diagnostics}"
    );
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    assert!(journal.input_materials().unwrap().is_empty());
}

struct PromptDiagnostics {
    bytes: Vec<u8>,
    marker: &'static [u8],
    ready: Option<SyncSender<()>>,
}
impl Write for PromptDiagnostics {
    fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(input)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if self
            .bytes
            .windows(self.marker.len())
            .any(|window| window == self.marker)
            && let Some(ready) = self.ready.take()
        {
            ready.send(()).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

#[test]
fn cli_oversized_question_and_approval_responses_do_not_become_material() {
    for (label, approval, operation, arguments, marker) in [
        (
            "material-role-question",
            SessionApproval::Deny,
            codepursuit::USER_ASK_OPERATION,
            r#"{"schema_version":1,"question":"Continue?"}"#,
            b"Answer >".as_slice(),
        ),
        (
            "material-role-approval",
            SessionApproval::RequireResponse,
            codepursuit::WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"note.txt"}"#,
            b"Type /approval to decide".as_slice(),
        ),
    ] {
        let mut fixture = runtime_fixture(label, approval);
        let attempt_id = attempt(&fixture.session_id, 1);
        let mut provider = CliFixtureProvider::new(vec![tool_exchange(
            &attempt_id,
            &ToolCallId::new(label).unwrap(),
            operation,
            arguments,
        )]);
        let (ready, answer_prompt) = mpsc::sync_channel(1);
        let input = AnswerAfterQuestionInput {
            initial: Cursor::new(b"start task\n".to_vec()),
            answer: Cursor::new(
                format!(
                    "{}\n",
                    "x".repeat(codepursuit::MAX_INTERFACE_JSONL_BYTES + 1)
                )
                .into_bytes(),
            ),
            answer_prompt,
            answer_released: false,
        };
        let mut diagnostics = PromptDiagnostics {
            bytes: Vec::new(),
            marker,
            ready: Some(ready),
        };
        let exit = serve_cli(
            &mut fixture.runtime,
            &mut provider,
            BufReader::new(input),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, true),
        )
        .unwrap();
        assert_eq!(exit, RunExit::ActionRequired);
        assert!(
            String::from_utf8_lossy(&diagnostics.bytes)
                .contains("command or response exceeds 128 KiB")
        );
        assert_eq!(provider.1.len(), 1);
        let journal = SqliteRuntimeJournal::open_read_only(
            fixture._directory.path().join("runtime.db"),
            fixture.session_id.clone(),
        )
        .unwrap();
        assert!(journal.input_materials().unwrap().is_empty());
    }
}

fn agent_instruction_text(request: &ProviderRequest) -> &str {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context
        .fragments()
        .iter()
        .find_map(|fragment| {
            (fragment.kind() == ContextFragmentKind::AgentInstruction).then(|| {
                match fragment.content() {
                    ContextFragmentContent::Text(text) => text.as_str(),
                    _ => panic!("agent instruction must be text"),
                }
            })
        })
        .expect("Provider request must include the agent instruction")
}

#[test]
fn cli_new_and_resume_keep_saved_history_and_unsent_attachments_separate() {
    let mut fixture = runtime_fixture("switch-tasks", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let input = format!(
        "/attach note.txt\n/new\n/attach\n/resume missing-session\n/resume {}\n/attach\n/exit\n",
        fixture.session_id.as_str()
    );
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(input),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert_eq!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    assert_eq!(fixture.runtime.product_view().ledger_entries, 0);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("missing-session"), "{diagnostics}");
    assert!(diagnostics.contains("note.txt"), "{diagnostics}");
    let sessions = codepursuit_storage::SqliteRuntimeJournal::list_sessions(
        fixture._directory.path().join("runtime.db"),
    )
    .unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|session| session.lineage().is_none()));
}

#[test]
fn cli_current_fork_inherits_history_and_keeps_parent_draft_separate() {
    let mut fixture = runtime_fixture("current-fork", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let parent_attempt = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: parent_attempt.clone(),
        },
        &parent_attempt,
        "original answer",
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("original request"), false, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let parent_ledger = fixture.runtime.product_view().ledger_entries;
    let mut parent = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    let attachment = InputAttachmentPath::new("note.txt").unwrap().into();
    parent
        .save_input_draft("parent unsent".to_owned(), vec![attachment])
        .unwrap();
    parent
        .enqueue_follow_up(
            "parent queued".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(parent);
    std::fs::write(
        fixture._directory.path().join("note.txt"),
        "current dirty bytes\n",
    )
    .unwrap();

    let mut no_requests = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut no_requests,
            Cursor::new("/fork\n/exit\n"),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let child_id = fixture.runtime.projection().session_id().clone();
    assert_ne!(child_id, fixture.session_id);
    assert!(no_requests.0.transcript().is_empty());
    assert_eq!(fixture.runtime.product_view().ledger_entries, parent_ledger);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains(&format!(
            "Parent {}; child {}",
            fixture.session_id.as_str(),
            child_id.as_str()
        )),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("history inherited"), "{diagnostics}");
    assert!(diagnostics.contains("no rollback"), "{diagnostics}");
    let parent =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    let child = SqliteRuntimeJournal::open_read_only(&database, child_id.clone()).unwrap();
    assert_eq!(child.ledger(), parent.ledger());
    assert_eq!(child.session_descriptor(), parent.session_descriptor());
    assert!(child.input_draft().unwrap().is_none());
    assert!(child.follow_up_queue().unwrap().is_empty());
    let parent_draft = parent.input_draft().unwrap().unwrap();
    assert_eq!(parent_draft.input, "parent unsent");
    assert_eq!(parent_draft.attachments[0].as_str(), "note.txt");
    assert_eq!(parent.follow_up_queue().unwrap().len(), 1);
    drop((parent, child));

    let child_attempt = attempt(&child_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: child_attempt.clone(),
        },
        &child_attempt,
        "child answer",
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("child continuation"), false, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let child_ledger = fixture.runtime.product_view().ledger_entries;
    assert!(child_ledger > parent_ledger);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut no_requests,
            Cursor::new(format!("/resume {}\n/exit\n", fixture.session_id.as_str())),
            &mut Vec::new(),
            &mut Vec::new(),
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    assert_eq!(fixture.runtime.product_view().ledger_entries, parent_ledger);
    assert!(no_requests.0.transcript().is_empty());
    let child = SqliteRuntimeJournal::open_read_only(&database, child_id).unwrap();
    assert_eq!(child.ledger().len(), child_ledger);
    assert_eq!(
        std::fs::read_to_string(fixture._directory.path().join("note.txt")).unwrap(),
        "current dirty bytes\n"
    );
}

#[test]
fn cli_request_fork_refills_the_selected_full_input_and_can_send_one_replacement() {
    // stdout and diagnostics share a terminal in the interactive CLI.
    struct Terminal(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut fixture = runtime_fixture("request-fork", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let old_input = format!(
        "Original multiline user request\n!this is user text\n/fork --from\n{}\n旧请求末尾",
        "full input remains editable ".repeat(12)
    );
    for (index, input) in ["earlier independent request", old_input.as_str()]
        .into_iter()
        .enumerate()
    {
        let attempt_id = attempt(&fixture.session_id, index as u64 + 1);
        let mut provider = CliFixtureProvider::new(vec![final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            &attempt_id,
            &format!("answer {}", index + 1),
        )]);
        let mut request_options = options(Some(input), false, false, false);
        if index == 1 {
            request_options.attachments = vec![InputAttachmentPath::new("note.txt").unwrap()];
        }
        assert_eq!(
            serve_cli(
                &mut fixture.runtime,
                &mut provider,
                Cursor::new(Vec::<u8>::new()),
                &mut Vec::new(),
                &mut Vec::new(),
                request_options
            )
            .unwrap(),
            RunExit::Success
        );
    }
    let mut parent = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    let requests = parent.fork_requests();
    assert_eq!(requests.len(), 2);
    let prefix = parent.ledger()[..requests[1].ledger_index].to_vec();
    let full_parent = parent.ledger().to_vec();
    parent
        .save_input_draft(
            "parent retained input".to_owned(),
            vec![InputAttachmentPath::new("note.txt").unwrap().into()],
        )
        .unwrap();
    drop(parent);
    std::fs::write(
        fixture._directory.path().join("note.txt"),
        "current file after both requests\n",
    )
    .unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let terminal = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut output = Terminal(std::rc::Rc::clone(&terminal));
    let mut diagnostics = Terminal(std::rc::Rc::clone(&terminal));
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new("/fork --from\n/fork --from 0\n/fork --from 99\n/fork --from 2\n/exit\n"),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    let child_id = fixture.runtime.projection().session_id().clone();
    assert_ne!(child_id, fixture.session_id);
    assert!(provider.0.transcript().is_empty());
    let child = SqliteRuntimeJournal::open_read_only(&database, child_id.clone()).unwrap();
    assert_eq!(child.ledger(), prefix);
    let draft = child.input_draft().unwrap().unwrap();
    assert_eq!(draft.input, old_input);
    assert_eq!(
        draft.attachments,
        vec![InputAttachmentPath::new("note.txt").unwrap().into()]
    );
    drop(child);
    let diagnostics = String::from_utf8(terminal.borrow().clone()).unwrap();
    let history = diagnostics.rfind("Agent > answer 1").unwrap();
    let notice = diagnostics.find("Fork before request:").unwrap();
    let restored = notice + diagnostics[notice..].find("Restored unsent input").unwrap();
    let restored_body = notice + diagnostics[notice..].find(&old_input).unwrap();
    let prompt = notice + diagnostics[notice..].find("You > ").unwrap();
    assert!(
        history < notice && notice < restored && restored < restored_body && restored_body < prompt,
        "inherited history must precede the fork notice and full draft, then the prompt: {diagnostics}"
    );
    assert!(
        diagnostics.contains("1. 0 attachment(s) · earlier independent request"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("2. 1 attachment(s)"), "{diagnostics}");
    assert!(
        diagnostics.contains("Use /fork --from N to confirm"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("history before the selected request inherited")
            || diagnostics.contains("History before the selected request inherited"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Draft restored; not sent"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains(&old_input),
        "the restored body must not be truncated: {diagnostics}"
    );
    assert!(
        diagnostics.contains("cli.invalid_fork_request"),
        "{diagnostics}"
    );
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(format!("/resume {}\n/exit\n", fixture.session_id.as_str())),
            &mut Vec::new(),
            &mut Vec::new(),
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    let parent =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    assert_eq!(parent.ledger(), full_parent);
    assert_eq!(
        parent.input_draft().unwrap().unwrap().input,
        "parent retained input"
    );
    drop(parent);
    assert!(provider.0.transcript().is_empty());
    let child_attempt = attempt(&child_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: child_attempt.clone(),
        },
        &child_attempt,
        "one edited response",
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(format!(
                "/resume {}\nEdited request from the old draft\n",
                child_id.as_str()
            )),
            &mut Vec::new(),
            &mut Vec::new(),
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(provider.0.transcript().len(), 1);
    let context = match &provider.1[0] {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    let context_text = context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text)
            | ContextFragmentContent::AssistantMessage { text, .. }
            | ContextFragmentContent::UserInput { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        context_text.contains("earlier independent request"),
        "{context_text}"
    );
    assert!(context_text.contains("answer 1"), "{context_text}");
    assert!(
        context_text.contains("Edited request from the old draft"),
        "{context_text}"
    );
    assert!(!context_text.contains("旧请求末尾"), "{context_text}");
    assert!(!context_text.contains("answer 2"), "{context_text}");
    let child = SqliteRuntimeJournal::open_read_only(&database, child_id).unwrap();
    let codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
        input, attachments, ..
    } = &child.ledger()[prefix.len()]
    else {
        panic!("the child must append the user's edited request")
    };
    assert_eq!(input, "Edited request from the old draft");
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        child
            .read_cas_blob(
                fixture._directory.path().join("runtime.db.cas"),
                attachments[0].blob()
            )
            .unwrap(),
        b"current file after both requests\n"
    );
}

#[test]
fn cli_request_fork_listing_and_invalid_selection_leave_an_empty_history_unchanged() {
    let mut fixture = runtime_fixture("request-fork-no-input", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_draft(
            "original unsent".to_owned(),
            vec![InputAttachmentPath::new("note.txt").unwrap().into()],
        )
        .unwrap();
    drop(journal);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new("/fork --from\n/fork --from 1\n/exit\n"),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    assert!(provider.0.transcript().is_empty());
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        1
    );
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    assert_eq!(draft.input, "original unsent");
    assert_eq!(draft.attachments[0].as_str(), "note.txt");
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("No user requests to select")
    );
}

#[test]
fn cli_current_fork_rejects_arguments_and_accepts_empty_or_failed_sessions() {
    let mut fixture = runtime_fixture("current-fork-syntax", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new("/fork a prompt\n/fork --from\n/fork\t--all\n/fork\n/exit\n"),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.0.transcript().is_empty());
    assert_ne!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    assert_eq!(fixture.runtime.product_view().ledger_entries, 0);
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(fixture._directory.path().join("runtime.db"))
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        String::from_utf8(diagnostics)
            .unwrap()
            .matches("cli.invalid_fork_command")
            .count(),
        2
    );

    let failed_session = fixture.runtime.projection().session_id().clone();
    let mut failed_provider =
        CliFixtureProvider::new(vec![failed_exchange(&attempt(&failed_session, 1))]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut failed_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(
                Some("request with a known Provider failure"),
                false,
                false,
                false
            ),
        )
        .unwrap(),
        RunExit::Failed
    );
    assert_eq!(
        fixture
            .runtime
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    let failed_history = fixture.runtime.product_view().ledger_entries;
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new("/fork\n/exit\n"),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert_ne!(fixture.runtime.projection().session_id(), &failed_session);
    assert_eq!(
        fixture.runtime.product_view().ledger_entries,
        failed_history
    );
    assert!(fixture.runtime.projection().current_turn().is_none());
    assert!(provider.0.transcript().is_empty());
}

#[test]
fn cli_current_fork_stops_before_child_creation_when_parent_draft_save_fails() {
    let mut fixture = runtime_fixture("current-fork-draft-failure", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let mut parent = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    parent
        .save_input_draft("retain original draft".to_owned(), Vec::new())
        .unwrap();
    drop(parent);
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_fork_draft BEFORE INSERT ON session_input_drafts BEGIN SELECT RAISE(ABORT, 'parent draft unavailable'); END;").unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new("/fork\n/exit --without-saving\n"),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    assert!(provider.0.transcript().is_empty());
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone())
            .unwrap()
            .input_draft()
            .unwrap()
            .unwrap()
            .input,
        "retain original draft"
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("input_draft.save_failed")
    );
}

#[test]
fn cli_current_fork_reports_created_child_when_workspace_context_cannot_load() {
    let directory = TestDirectory::new("current-fork-enter-failure");
    let database = directory.path().join("runtime.db");
    let parent_id = SessionId::new("fork-enter-failure-parent").unwrap();
    let descriptor = SessionDescriptor::new(target(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        parent_id.clone(),
        WorkspaceId::new("fork-enter-failure-workspace").unwrap(),
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    std::fs::write(directory.path().join("AGENTS.md"), [0xff]).unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new("/fork\n/exit\n"),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(runtime.projection().session_id(), &parent_id);
    let sessions = SqliteRuntimeJournal::list_sessions(&database).unwrap();
    assert_eq!(sessions.len(), 2);
    let child_id = sessions
        .iter()
        .find(|session| session.session_id() != &parent_id)
        .unwrap()
        .session_id()
        .clone();
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("session.fork_transition_failed"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains(&format!("created child Session {}", child_id.as_str())),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("current Session is still active"),
        "{diagnostics}"
    );
    std::fs::remove_file(directory.path().join("AGENTS.md")).unwrap();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(format!("/resume {}\n/exit\n", child_id.as_str())),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(runtime.projection().session_id(), &child_id);
    assert!(provider.0.transcript().is_empty());
}

#[test]
fn cli_model_and_effort_changes_prompt_before_status_and_next_input() {
    let base = target();
    let native = ProviderTargetV1::new(
        ProviderKind::new("deepseek").unwrap(),
        base.endpoint().clone(),
        base.account_profile().clone(),
        ProviderApiSurfaceV1::new("chat_completions", "fixture").unwrap(),
        ProviderModelIdentity::new("deepseek-v4-pro").unwrap(),
        base.transport_options_fingerprint().clone(),
    );
    let mut fixture =
        runtime_fixture_with_target("settings-reprompt", SessionApproval::Deny, native);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let input = Cursor::new(b"/model deepseek-v4-flash\n/effort high\n/status\n/exit\n".to_vec());

    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            input,
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );

    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(diagnostics.matches("You > ").count(), 4, "{diagnostics}");
    assert!(
        diagnostics.contains("Model settings saved: deepseek/deepseek-v4-flash · effort: default"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Model settings saved: deepseek/deepseek-v4-flash · effort: high"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("model=deepseek/deepseek-v4-flash source=saved Session settings"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("native_reasoning_effort=high source=saved Session settings"),
        "{diagnostics}"
    );
}

#[test]
fn cli_failed_rewind_preview_clears_the_previous_apply_binding() {
    let mut fixture = runtime_fixture("rewind-preview-binding", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            b"/checkpoint\n/rewind\n/rewind --to missing-checkpoint\n/rewind --apply\n/exit\n",
        ),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);

    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Rewind preview (dry-run only)"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("rewind.preview_required"),
        "{diagnostics}"
    );
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(fixture._directory.path().join("runtime.db"))
            .unwrap()
            .len(),
        1,
        "a failed replacement preview must not leave /rewind --apply armed"
    );
}

#[test]
fn cli_model_and_effort_selection_is_durable_and_follows_resumed_conversation() {
    // Release follow-up input only after the owner has displayed the menu.
    // Provider return precedes ModelsDone and can race an /exit cancellation.
    struct MenuDiagnostics {
        bytes: Vec<u8>,
        rendered: Option<SyncSender<()>>,
        marker: &'static [u8],
    }
    impl Write for MenuDiagnostics {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self
                .bytes
                .windows(self.marker.len())
                .any(|s| s == self.marker)
                && let Some(rendered) = self.rendered.take()
            {
                rendered.send(()).map_err(std::io::Error::other)?;
            }
            Ok(())
        }
    }
    struct SelectionProvider {
        settings: Vec<(String, Option<codepursuit_providers::NativeReasoningEffort>)>,
        requests: Vec<ProviderRequest>,
        models: Vec<codepursuit_providers::AvailableModel>,
    }
    impl ProviderPort for SelectionProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            let assistant_item_id =
                AssistantItemId::new(format!("{}-assistant", attempt_id.as_str())).unwrap();
            self.requests.push(request);
            Ok(vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    fragment: "configured".to_owned(),
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: Vec::new(),
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::completed(),
                },
            ])
        }
        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("idle settings commands must not cancel a completion");
        }
    }
    impl CancellableProviderPort for SelectionProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> NoopCancellation {
            NoopCancellation
        }
        fn set_tool_directory(
            &mut self,
            _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
        fn list_models(
            &mut self,
        ) -> Result<Vec<codepursuit_providers::AvailableModel>, RuntimePortError> {
            Ok(self.models.clone())
        }
        fn select_model(
            &mut self,
            model: ProviderModelIdentity,
            effort: Option<codepursuit_providers::NativeReasoningEffort>,
            _anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
            _gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
        ) -> Result<(), RuntimePortError> {
            self.settings.push((model.as_str().to_owned(), effort));
            Ok(())
        }
    }
    let base = target();
    let native = ProviderTargetV1::new(
        ProviderKind::new("deepseek").unwrap(),
        base.endpoint().clone(),
        base.account_profile().clone(),
        ProviderApiSurfaceV1::new("chat_completions", "fixture").unwrap(),
        ProviderModelIdentity::new("deepseek-v4-flash").unwrap(),
        base.transport_options_fingerprint().clone(),
    );
    let mut fixture =
        runtime_fixture_with_target("model-settings", SessionApproval::Deny, native.clone());
    let (models_loaded, model_list_done) = mpsc::sync_channel(0);
    let mut provider = SelectionProvider {
        settings: Vec::new(),
        requests: Vec::new(),
        models: vec![
            codepursuit_providers::AvailableModel {
                id: "deepseek-v4-flash".to_owned(),
                name: Some("Flash".to_owned()),
                context_tokens: Some(128_000),
                input_tokens: Some(96_000),
                output_tokens: Some(32_000),
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            },
            codepursuit_providers::AvailableModel {
                id: "deepseek-v4-pro".to_owned(),
                name: Some("Pro".to_owned()),
                context_tokens: Some(256_000),
                input_tokens: Some(224_000),
                output_tokens: Some(32_000),
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            },
        ],
    };
    let mut output = Vec::new();
    let mut diagnostics = MenuDiagnostics {
        bytes: Vec::new(),
        rendered: Some(models_loaded),
        marker: b"Use /model MODEL_ID to select a model.",
    };
    let input = format!(
        "/effort low\n/model deepseek-v4-pro\n/effort future-level\n/model deepseek-v4-pro\n/attach note.txt\n/new\n/model deepseek-v4-pro\n/model deepseek-v4-flash\n/effort future-level\n/model deepseek-v4-flash\n/resume {}\n/attach\n/effort\n/exit\n",
        fixture.session_id.as_str()
    );
    let input = BufReader::new(CatalogGatedInput::new(
        b"/model\n".to_vec(),
        input,
        model_list_done,
    ));
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            input,
            &mut output,
            &mut diagnostics,
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(output.is_empty());
    assert!(
        provider.settings.iter().any(|setting| {
            setting
                == &(
                    "deepseek-v4-pro".to_owned(),
                    Some(codepursuit_providers::NativeReasoningEffort::new("low").unwrap()),
                )
        }),
        "{:?}",
        provider.settings
    );
    assert!(
        provider.settings.iter().any(|setting| {
            setting
                == &(
                    "deepseek-v4-pro".to_owned(),
                    Some(
                        codepursuit_providers::NativeReasoningEffort::new("future-level").unwrap(),
                    ),
                )
        }),
        "same-model selection must preserve the unlisted token: {:?}",
        provider.settings
    );
    assert!(
        provider
            .settings
            .iter()
            .any(|setting| { setting == &("deepseek-v4-flash".to_owned(), None) }),
        "different-model selection must clear the unconfirmed token: {:?}",
        provider.settings
    );
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(diagnostics.contains("future-level"), "{diagnostics}");
    assert!(
        diagnostics.contains(
            "previous native effort was cleared because support for the selected model is unconfirmed"
        ),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("deepseek/deepseek-v4-pro · effort: low"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("note.txt"), "{diagnostics}");
    let database = fixture._directory.path().join("runtime.db");
    let workspace_id = WorkspaceId::new("cli-model-settings-workspace").unwrap();
    drop(fixture.runtime);
    let descriptor = SessionDescriptor::new(native, r#"{"schema_version":1}"#).unwrap();
    let mut reopened = SessionRuntime::open(
        &database,
        fixture._directory.path(),
        fixture.session_id.clone(),
        workspace_id,
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(reopened.projection().session_id(), &fixture.session_id);
    let journal =
        codepursuit_storage::SqliteRuntimeJournal::open_read_only(database, fixture.session_id)
            .unwrap();
    assert_eq!(
        journal
            .session_descriptor()
            .unwrap()
            .provider_target()
            .model()
            .as_str(),
        "deepseek-v4-pro"
    );
    assert_eq!(
        journal.session_descriptor().unwrap().reasoning_effort(),
        Some("future-level")
    );
    assert_eq!(
        journal
            .session_descriptor()
            .unwrap()
            .model_limits()
            .map(|limits| (
                limits.context_tokens(),
                limits.input_tokens(),
                limits.output_tokens(),
            )),
        Some((Some(256_000), Some(224_000), Some(32_000)))
    );

    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut reopened,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(
                Some("inspect the current model configuration"),
                false,
                false,
                false,
            ),
        )
        .unwrap(),
        RunExit::Success
    );
    let request = provider
        .requests
        .last()
        .expect("Provider request was generated");
    let instruction = agent_instruction_text(request);
    assert!(
        instruction.contains(
            "Configured Session model settings (local configuration; server model weights are not verified):"
        )
            && instruction.contains(r#""provider_kind":"deepseek""#)
            && instruction.contains(r#""model":"deepseek-v4-pro""#)
            && instruction.contains(r#""native_reasoning_effort":"future-level""#)
            && instruction.contains(
                "A null native_reasoning_effort means no explicit native override; do not invent a default.",
            )
            && !instruction.contains("fixture.invalid")
            && !instruction.contains("fixture-profile"),
        "{instruction}"
    );

    let mut default_fixture = runtime_fixture("model-settings-default", SessionApproval::Deny);
    let mut default_provider = SelectionProvider {
        settings: Vec::new(),
        requests: Vec::new(),
        models: Vec::new(),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut default_fixture.runtime,
            &mut default_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(
                Some("inspect the default model configuration"),
                false,
                false,
                false,
            ),
        )
        .unwrap(),
        RunExit::Success
    );
    let request = default_provider
        .requests
        .last()
        .expect("Provider request was generated");
    let instruction = agent_instruction_text(request);
    assert!(
        instruction.contains(r#""provider_kind":"fixture""#)
            && instruction.contains(r#""model":"fixture-model""#)
            && instruction.contains(r#""native_reasoning_effort":null"#)
            && instruction.contains(
                "A null native_reasoning_effort means no explicit native override; do not invent a default.",
            ),
        "{instruction}"
    );

    let anthropic_target = anthropic_target();
    let mut anthropic_fixture = runtime_fixture_with_target(
        "anthropic-reported-effort",
        SessionApproval::Deny,
        anthropic_target,
    );
    let (anthropic_models_loaded, anthropic_model_list_done) = mpsc::sync_channel(0);
    let mut anthropic_provider = SelectionProvider {
        settings: Vec::new(),
        requests: Vec::new(),
        models: vec![codepursuit_providers::AvailableModel {
            id: "claude-fixture-current".to_owned(),
            name: Some("Claude Fixture".to_owned()),
            context_tokens: Some(200_000),
            input_tokens: Some(190_000),
            output_tokens: Some(8_192),
            effort_tokens: vec!["high".to_owned(), "future-level".to_owned()],
            anthropic_thinking_adaptive: None,
            anthropic_thinking_enabled: None,
            anthropic_image_input_supported: None,
        }],
    };
    let mut output = Vec::new();
    let mut diagnostics = MenuDiagnostics {
        bytes: Vec::new(),
        rendered: Some(anthropic_models_loaded),
        marker: b"Reasoning effort",
    };
    let input = BufReader::new(CatalogGatedInput::new(
        b"/effort\n".to_vec(),
        b"/exit\n".to_vec(),
        anthropic_model_list_done,
    ));
    assert_eq!(
        serve_cli(
            &mut anthropic_fixture.runtime,
            &mut anthropic_provider,
            input,
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(diagnostics.contains("Reasoning effort"), "{diagnostics}");
    assert!(diagnostics.contains("future-level"), "{diagnostics}");
    assert!(diagnostics.contains("high"), "{diagnostics}");
}

#[test]
fn cli_anthropic_thinking_selection_reaches_provider_and_reopens() {
    struct ThinkingMenuDiagnostics {
        bytes: Vec<u8>,
        thinking_menu_rendered: Option<SyncSender<()>>,
        model_list_rendered: Option<SyncSender<()>>,
    }

    impl Write for ThinkingMenuDiagnostics {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let thinking_marker = b"Reported model support:";
            if self
                .bytes
                .windows(thinking_marker.len())
                .any(|value| value == thinking_marker)
                && let Some(rendered) = self.thinking_menu_rendered.take()
            {
                rendered.send(()).map_err(std::io::Error::other)?;
            }
            let model_list_marker = b"Use /model MODEL_ID to select a model.";
            if self
                .bytes
                .windows(model_list_marker.len())
                .any(|value| value == model_list_marker)
                && let Some(rendered) = self.model_list_rendered.take()
            {
                rendered.send(()).map_err(std::io::Error::other)?;
            }
            Ok(())
        }
    }

    struct ThinkingSelectionProvider {
        adapter: Box<dyn codepursuit_providers::NativeProviderAdapter>,
        requests: Vec<serde_json::Value>,
        selections: Vec<Option<codepursuit_providers::AnthropicThinking>>,
        models: Vec<codepursuit_providers::AvailableModel>,
        list_calls: usize,
    }

    impl ProviderPort for ThinkingSelectionProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
            let encoded = self.adapter.encode_request(&request, None).unwrap();
            self.requests
                .push(serde_json::from_slice(encoded.test_body()).unwrap());
            Ok(scripted_tools::text_response_events(
                request.attempt_id(),
                AssistantItemId::new(format!("thinking-answer-{}", self.requests.len())).unwrap(),
                "done".to_owned(),
            ))
        }

        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("thinking settings must not cancel a completion");
        }
    }

    impl CancellableProviderPort for ThinkingSelectionProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.adapter
                .set_tool_directory(tools)
                .map_err(|error| RuntimePortError::new(error.to_string()))
        }

        fn list_models(
            &mut self,
        ) -> Result<Vec<codepursuit_providers::AvailableModel>, RuntimePortError> {
            self.list_calls += 1;
            let mut models = self.models.clone();
            if self.list_calls == 1 {
                models[0].anthropic_thinking_enabled = Some(true);
                models[0].anthropic_image_input_supported = Some(true);
            }
            Ok(models)
        }

        fn select_model(
            &mut self,
            model: ProviderModelIdentity,
            effort: Option<codepursuit_providers::NativeReasoningEffort>,
            anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
            gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
        ) -> Result<(), RuntimePortError> {
            self.selections.push(anthropic_thinking.clone());
            self.adapter
                .select_model(model, effort, anthropic_thinking, gemini_thinking)
                .map_err(|error| RuntimePortError::new(error.to_string()))
        }
    }

    let target = ProviderTargetV1::new(
        ProviderKind::new("anthropic").unwrap(),
        ProviderEndpointV1::new(
            "https://anthropic.invalid",
            "/v1",
            "anthropic-destination-v1",
        )
        .unwrap(),
        AccountProfileIdentity::profile("anthropic-profile").unwrap(),
        ProviderApiSurfaceV1::new("messages", "v1").unwrap(),
        ProviderModelIdentity::new("claude-test").unwrap(),
        ProviderTransportOptionsFingerprint::new("anthropic-transport-v1").unwrap(),
    );
    let mut fixture = runtime_fixture_with_target(
        "anthropic-thinking-cli-selection",
        SessionApproval::Deny,
        target.clone(),
    );
    let mut provider = ThinkingSelectionProvider {
        adapter: Box::new(codepursuit_providers::AnthropicMessagesAdapter::new(target).unwrap()),
        requests: Vec::new(),
        selections: Vec::new(),
        models: vec![codepursuit_providers::AvailableModel {
            id: "claude-test".to_owned(),
            name: Some("Claude Test".to_owned()),
            context_tokens: None,
            input_tokens: None,
            output_tokens: None,
            effort_tokens: Vec::new(),
            anthropic_thinking_adaptive: Some(true),
            anthropic_thinking_enabled: Some(false),
            anthropic_image_input_supported: Some(false),
        }],
        list_calls: 0,
    };
    let mut output = Vec::new();
    let (thinking_menu_rendered, thinking_menu_rendered_rx) = mpsc::sync_channel(0);
    let (model_list_rendered, model_list_rendered_rx) = mpsc::sync_channel(0);
    let mut diagnostics = ThinkingMenuDiagnostics {
        bytes: Vec::new(),
        thinking_menu_rendered: Some(thinking_menu_rendered),
        model_list_rendered: Some(model_list_rendered),
    };
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            BufReader::new(
                CatalogGatedInput::new(b"/thinking\n", b"", thinking_menu_rendered_rx).chain(
                    CatalogGatedInput::new(
                        b"/status\n/model\n",
                        b"/attach notes.md\n/attach\n/status\n/thinking enabled 4096\n/thinking\n/detach notes.md\n/exit\n",
                        model_list_rendered_rx,
                    ),
                ),
            ),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(
        provider.requests.is_empty(),
        "settings must not dispatch a completion"
    );
    assert_eq!(
        provider.selections,
        vec![Some(codepursuit_providers::AnthropicThinking::Enabled {
            budget_tokens: 4096,
        })]
    );
    assert_eq!(
        provider.list_calls, 2,
        "bare /thinking fetches once, /model refreshes, and later /thinking reuses the observation"
    );
    // Keep the withdrawn capability in memory until the first request has been encoded.
    for input in ["Check the explicit override\n", "/new\n/exit\n"] {
        assert_eq!(
            serve_cli(
                &mut fixture.runtime,
                &mut provider,
                Cursor::new(input),
                &mut output,
                &mut diagnostics,
                options(None, true, false, false),
            )
            .unwrap(),
            RunExit::Success
        );
    }
    assert_eq!(provider.requests.len(), 1);
    assert_eq!(provider.requests[0]["thinking"]["type"], "enabled");
    assert_eq!(provider.requests[0]["thinking"]["budget_tokens"], 4096);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(
        diagnostics.lines().any(
            |line| line.contains("enabled 4096 (reported not supported)")
                && line.contains("They may increase costs. Reset with /thinking default.")
        ),
        "{diagnostics}"
    );
    let (initial, diagnostics) = diagnostics
        .split_once("Available models from this API")
        .unwrap();
    assert!(
        initial.contains("adaptive: reported supported; enabled: reported supported")
            && initial.contains("Model images: reported supported"),
        "both capabilities were reported before the refresh: {initial}"
    );
    assert!(
        diagnostics.contains("adaptive: reported supported; enabled: reported not supported"),
        "the bare /thinking menu must show provider-reported mode support: {diagnostics}"
    );
    assert!(
        diagnostics.contains("Model images: reported unsupported"),
        "the current Anthropic /model result and /status report image support: {diagnostics}"
    );
    assert!(
        diagnostics.contains("/model to refresh or change model"),
        "false support remains advisory with a model-selection suggestion: {diagnostics}"
    );
    assert!(
        diagnostics.contains("Attachments in draft:\n1. notes.md\n")
            && diagnostics
                .split("Attachments in draft:\n")
                .nth(1)
                .is_some_and(|summary| summary
                    .split("[session]")
                    .next()
                    .unwrap()
                    .contains("Model images: reported unsupported")),
        "the CLI attachment summary keeps the draft path and current model-property line: {diagnostics}"
    );
    assert!(
        diagnostics
            .split_once("[session]")
            .is_some_and(|(_, status)| status.contains("Model images: reported unsupported")),
        "CLI /status reports the current exact model observation: {diagnostics}"
    );
    assert!(
        diagnostics.contains(
            "enabled 4096 (reported not supported); use /thinking default, /model to refresh, or choose another model"
        ),
        "an explicitly selected unsupported mode stays saved with actionable guidance: {diagnostics}"
    );
    assert!(
        diagnostics.contains("enabled 4096 (unknown)"),
        "a new Session keeps the setting while dropping the runtime-local observation: {diagnostics}"
    );
    let new_session_id = fixture.runtime.projection().session_id().clone();
    assert_ne!(new_session_id, fixture.session_id);

    let database = fixture._directory.path().join("runtime.db");
    let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
        &database,
        fixture.session_id.clone(),
    )
    .unwrap();
    let selection = journal
        .session_descriptor()
        .unwrap()
        .anthropic_thinking()
        .cloned();
    assert_eq!(
        selection.map(|value| (value.mode().to_owned(), value.budget_tokens())),
        Some(("enabled".to_owned(), Some(4096)))
    );
    let new_journal =
        codepursuit_storage::SqliteRuntimeJournal::open_read_only(&database, new_session_id)
            .unwrap();
    assert_eq!(
        new_journal
            .session_descriptor()
            .unwrap()
            .anthropic_thinking()
            .map(|value| (value.mode().to_owned(), value.budget_tokens())),
        Some(("enabled".to_owned(), Some(4096)))
    );
    drop(journal);
    drop(new_journal);

    // Clear the new session's setting so only a real restore can supply the budget.
    let input = format!(
        "/thinking default\n/resume {}\n/status\nCheck the restored settings\n",
        fixture.session_id.as_str()
    );
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(input),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    let (_, resumed) = diagnostics
        .split_once(&format!("Session: {}\n", fixture.session_id.as_str()))
        .unwrap();
    assert!(
        resumed.contains("enabled 4096 (unknown)")
            && resumed.contains("They may increase costs. Reset with /thinking default.")
            && resumed.contains("Model images: unknown; /model to refresh"),
        "{resumed}"
    );
    assert_eq!(provider.list_calls, 2);
    assert_eq!(
        &provider.selections[1..],
        &[None, provider.selections[0].clone()]
    );
    assert_eq!(provider.requests.len(), 2);
    let body = &provider.requests[1];
    assert_eq!(body["model"], "claude-test");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 4096);

    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new("/thinking default\nCheck the native default\n"),
            &mut output,
            &mut Vec::new(),
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(provider.list_calls, 2);
    assert_eq!(provider.requests.len(), 3);
    assert_eq!(provider.requests[2]["model"], "claude-test");
    assert!(provider.requests[2].get("thinking").is_none());
}

#[test]
fn cli_gemini_thinking_selection_reaches_provider_and_reopens_new_session() {
    struct ThinkingSelectionProvider {
        selections: Vec<Option<codepursuit_providers::GeminiThinking>>,
    }

    impl ProviderPort for ThinkingSelectionProvider {
        fn send(
            &mut self,
            _: ProviderRequest,
        ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
            panic!("thinking settings must not dispatch a completion");
        }

        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("thinking settings must not cancel a completion");
        }
    }

    impl CancellableProviderPort for ThinkingSelectionProvider {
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

        fn select_model(
            &mut self,
            _: ProviderModelIdentity,
            _: Option<codepursuit_providers::NativeReasoningEffort>,
            _: Option<codepursuit_providers::AnthropicThinking>,
            gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
        ) -> Result<(), RuntimePortError> {
            self.selections.push(gemini_thinking);
            Ok(())
        }
    }

    let target = ProviderTargetV1::new(
        ProviderKind::new("gemini").unwrap(),
        ProviderEndpointV1::new(
            "https://generativelanguage.invalid",
            "/v1beta",
            "gemini-destination-v1",
        )
        .unwrap(),
        AccountProfileIdentity::profile("gemini-profile").unwrap(),
        ProviderApiSurfaceV1::new("generate_content", "v1").unwrap(),
        ProviderModelIdentity::new("gemini-test").unwrap(),
        ProviderTransportOptionsFingerprint::new("gemini-transport-v1").unwrap(),
    );
    let mut fixture = runtime_fixture_with_target(
        "gemini-thinking-cli-selection",
        SessionApproval::Deny,
        target,
    );
    let mut provider = ThinkingSelectionProvider {
        selections: Vec::new(),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new("/thinking level future_level\n/thinking\n/new\n/thinking\n/exit\n"),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(
        provider.selections,
        vec![Some(
            codepursuit_providers::GeminiThinking::level("future_level").unwrap()
        )]
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("level future_level"),
        "the /thinking status must show the selected Gemini level"
    );
    let new_session_id = fixture.runtime.projection().session_id().clone();
    assert_ne!(new_session_id, fixture.session_id);

    let database = fixture._directory.path().join("runtime.db");
    drop(fixture.runtime);
    let journal =
        codepursuit_storage::SqliteRuntimeJournal::open_read_only(&database, fixture.session_id)
            .unwrap();
    assert_eq!(
        journal
            .session_descriptor()
            .unwrap()
            .gemini_thinking()
            .and_then(|value| value.level_value().map(str::to_owned)),
        Some("future_level".to_owned())
    );
    let new_journal =
        codepursuit_storage::SqliteRuntimeJournal::open_read_only(&database, new_session_id)
            .unwrap();
    assert_eq!(
        new_journal
            .session_descriptor()
            .unwrap()
            .gemini_thinking()
            .and_then(|value| value.level_value().map(str::to_owned)),
        Some("future_level".to_owned())
    );
}

#[test]
fn cli_gemini_thinking_selection_rolls_back_a_nonempty_value_after_budget_failure() {
    struct RollbackProvider {
        current: Option<codepursuit_providers::GeminiThinking>,
        selections: Vec<Option<codepursuit_providers::GeminiThinking>>,
    }

    impl ProviderPort for RollbackProvider {
        fn send(
            &mut self,
            _: ProviderRequest,
        ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
            panic!("thinking settings must not dispatch a completion");
        }

        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("thinking settings must not cancel a completion");
        }
    }

    impl CancellableProviderPort for RollbackProvider {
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

        fn select_model(
            &mut self,
            _: ProviderModelIdentity,
            _: Option<codepursuit_providers::NativeReasoningEffort>,
            _: Option<codepursuit_providers::AnthropicThinking>,
            gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
        ) -> Result<(), RuntimePortError> {
            self.current = gemini_thinking.clone();
            self.selections.push(gemini_thinking);
            Ok(())
        }

        fn context_budget_consumer(
            &self,
            _: Option<codepursuit_core::ModelContextLimits>,
        ) -> Result<
            Option<std::sync::Arc<dyn codepursuit_core::ContextBudgetConsumer>>,
            RuntimePortError,
        > {
            if self
                .current
                .as_ref()
                .is_some_and(|value| value.budget_tokens() == Some(0))
            {
                return Err(RuntimePortError::new(
                    "Gemini budget consumer rejected selection",
                ));
            }
            Ok(None)
        }
    }

    let directory = TestDirectory::new("gemini-thinking-rollback");
    let session_id = SessionId::new("cli-gemini-thinking-rollback-session").unwrap();
    let workspace_id = WorkspaceId::new("cli-gemini-thinking-rollback-workspace").unwrap();
    let target = ProviderTargetV1::new(
        ProviderKind::new("gemini").unwrap(),
        ProviderEndpointV1::new(
            "https://generativelanguage.invalid",
            "/v1beta",
            "gemini-rollback-destination-v1",
        )
        .unwrap(),
        AccountProfileIdentity::profile("gemini-rollback-profile").unwrap(),
        ProviderApiSurfaceV1::new("generate_content", "v1").unwrap(),
        ProviderModelIdentity::new("gemini-rollback-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("gemini-rollback-transport-v1").unwrap(),
    );
    let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#)
        .unwrap()
        .with_gemini_thinking(Some(
            codepursuit_storage::GeminiThinkingSelection::level("old_level").unwrap(),
        ));
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        directory.path(),
        session_id.clone(),
        workspace_id,
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = RollbackProvider {
        current: Some(codepursuit_providers::GeminiThinking::level("old_level").unwrap()),
        selections: Vec::new(),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new("/thinking budget 0\n/thinking\n/exit\n"),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(
        provider.selections,
        vec![
            Some(codepursuit_providers::GeminiThinking::budget(0).unwrap()),
            Some(codepursuit_providers::GeminiThinking::level("old_level").unwrap()),
        ]
    );
    assert_eq!(
        provider.current,
        Some(codepursuit_providers::GeminiThinking::level("old_level").unwrap())
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("Gemini budget consumer rejected selection")
    );
    drop(runtime);
    let journal =
        SqliteRuntimeJournal::open_read_only(directory.path().join("runtime.db"), session_id)
            .unwrap();
    assert_eq!(
        journal
            .session_descriptor()
            .unwrap()
            .gemini_thinking()
            .and_then(|value| value.level_value().map(str::to_owned)),
        Some("old_level".to_owned())
    );
}

#[test]
fn cli_surfaces_diagnostic_from_planning_rejected_attempt_before_immediate_continuation() {
    let mut fixture = runtime_fixture("diagnostic-planning-rejection", SessionApproval::Deny);
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new("diagnostic-planning-rejection-call").unwrap();
    let diagnostic = ProviderDiagnostic::new(
        "anthropic.input_transformations.prefix_binding_mismatch",
        ProviderDiagnosticDisposition::Informational,
    )
    .unwrap();
    let mut first_exchange = tool_exchange(
        &first_attempt,
        &tool_call_id,
        WORKSPACE_LIST_OPERATION,
        r#"{"schema_version":0}"#,
    );
    first_exchange.events.insert(
        0,
        ProviderEvent::DiagnosticObserved {
            attempt_id: first_attempt.clone(),
            diagnostic,
        },
    );
    let mut provider = CliFixtureProvider::new(vec![
        first_exchange,
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "continued after the rejected Tool proposal",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("inspect the workspace"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(
        diagnostics
            .matches("Anthropic service dropped preserved thinking blocks")
            .count(),
        1,
        "the R1 observation must survive the immediate R2 dispatch: {diagnostics}"
    );
    assert!(
        fixture
            .runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolProposalRejected { attempt_id, .. }
                        if attempt_id == &first_attempt
                )
            },),
        "the fixture must reach the real planning-rejection boundary"
    );
    assert!(
        !fixture
            .runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolEffectPrepared { .. }
                        | codepursuit_core::ReducerEvent::ToolEffectExecutionStarted { .. }
                        | codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded { .. }
                        | codepursuit_core::ReducerEvent::ToolOutcomeCommitted { .. }
                )
            }),
        "a planning rejection must not dispatch or execute a local effect"
    );
    assert!(
        fixture
            .runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .len()
            >= 2
    );
    let database = fixture._directory.path().join("runtime.db");
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    let reopened_view = codepursuit::ProductView::from_journal(&journal);
    assert_eq!(
        reopened_view
            .current_turn_attempt_diagnostics()
            .iter()
            .map(|(attempt_id, _)| attempt_id)
            .collect::<Vec<_>>(),
        vec![&first_attempt],
        "the bounded inspection projection must retain the R1 observation after reopen"
    );
}

struct GatedCliProvider {
    inner: CliFixtureProvider,
    ready: Option<std::sync::mpsc::Receiver<()>>,
}

#[test]
fn cli_can_cancel_model_discovery_and_keep_using_the_same_session() {
    struct CancelList(SyncSender<()>);
    impl DispatchCancellation for CancelList {
        fn cancel(&self) {
            let _ = self.0.try_send(());
        }
    }
    struct DiscoveryProvider {
        cancelled: Receiver<()>,
        cancel: SyncSender<()>,
        calls: usize,
    }
    impl ProviderPort for DiscoveryProvider {
        fn send(
            &mut self,
            _: ProviderRequest,
        ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
            panic!("model discovery must not generate a completion")
        }
        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("model discovery must not cancel a coding attempt")
        }
    }
    impl CancellableProviderPort for DiscoveryProvider {
        type Cancellation = CancelList;
        fn prepare_dispatch(&mut self) -> CancelList {
            CancelList(self.cancel.clone())
        }
        fn set_tool_directory(
            &mut self,
            _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
        fn list_models(
            &mut self,
        ) -> Result<Vec<codepursuit_providers::AvailableModel>, RuntimePortError> {
            self.calls += 1;
            self.cancelled
                .recv_timeout(Duration::from_secs(2))
                .expect("owner must cancel discovery");
            Err(RuntimePortError::new("discovery cancelled"))
        }
    }
    let mut fixture = runtime_fixture("cancel-model-list", SessionApproval::Deny);
    let before = fixture.runtime.product_view();
    let (cancel, cancelled) = mpsc::sync_channel(1);
    let mut provider = DiscoveryProvider {
        cancelled,
        cancel,
        calls: 0,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new("/model\n/interrupt\n/exit\n"),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(provider.calls, 1);
    assert_eq!(fixture.runtime.product_view(), before);
    assert!(!String::from_utf8_lossy(&diagnostics).contains("no active Turn"));
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new("/status\n/exit\n"),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(
        fixture.runtime.projection().session_id(),
        &fixture.session_id
    );
    assert_eq!(fixture.runtime.product_view(), before);
}

impl ProviderPort for GatedCliProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        if let Some(ready) = self.ready.take() {
            ready.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        self.inner.send(request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt_id)
    }
}

impl CancellableProviderPort for GatedCliProvider {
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

#[test]
fn cli_status_shows_unsettled_then_missing_usage_across_reopen() {
    struct ObservedGatedProvider {
        gated: GatedCliProvider,
        entered: Option<mpsc::Sender<()>>,
    }

    impl ProviderPort for ObservedGatedProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
            if let Some(entered) = self.entered.take() {
                entered
                    .send(())
                    .map_err(|_| RuntimePortError::new("CLI input gate closed"))?;
            }
            self.gated.send(request)
        }

        fn cancel(
            &mut self,
            attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            self.gated.cancel(attempt_id)
        }
    }

    impl CancellableProviderPort for ObservedGatedProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.gated.set_tool_directory(tools)
        }
    }

    struct ScreenWriter {
        bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        release: Option<mpsc::Sender<()>>,
    }

    impl Write for ScreenWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.bytes.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let status_complete = self
                .bytes
                .lock()
                .unwrap()
                .windows(b"Usage snapshot: this /status request".len())
                .any(|part| part == b"Usage snapshot: this /status request");
            if status_complete && let Some(release) = self.release.take() {
                release.send(()).map_err(std::io::Error::other)?;
            }
            Ok(())
        }
    }

    let label = "usage-wait-status";
    let mut fixture = runtime_fixture(label, SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let (release, received) = mpsc::channel();
    let (entered, entered_rx) = mpsc::channel();
    let mut provider = ObservedGatedProvider {
        gated: GatedCliProvider {
            inner: CliFixtureProvider::new(vec![final_exchange(
                FixtureProviderRequest::Start {
                    attempt_id: attempt_id.clone(),
                },
                &attempt_id,
                "Completed without a usage report.",
            )]),
            ready: Some(received),
        },
        entered: Some(entered),
    };
    let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut output = ScreenWriter {
        bytes: std::sync::Arc::clone(&bytes),
        release: None,
    };
    let mut diagnostics = ScreenWriter {
        bytes: std::sync::Arc::clone(&bytes),
        release: Some(release),
    };
    let first_exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        BufReader::new(AnswerAfterQuestionInput {
            initial: Cursor::new(b"Check the request usage.\n".to_vec()),
            answer: Cursor::new(b"/status\n".to_vec()),
            answer_prompt: entered_rx,
            answer_released: false,
        }),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    );
    let waiting_screen = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    println!("=== CLI waiting through completion ===\n{waiting_screen}");
    assert_eq!(first_exit.unwrap(), RunExit::Success);
    assert_eq!(provider.gated.inner.1.len(), 1);
    assert!(waiting_screen.contains("turn=active"), "{waiting_screen}");
    assert!(
        waiting_screen.contains("latest_request_usage no usage recorded"),
        "{waiting_screen}"
    );
    assert!(
        waiting_screen.contains("Unsettled attempts: 1"),
        "{waiting_screen}"
    );
    assert!(
        waiting_screen.contains("No-usage attempts: 0"),
        "{waiting_screen}"
    );
    assert!(
        waiting_screen.contains("Not sent attempts: 0"),
        "{waiting_screen}"
    );

    let terminal_start = bytes.lock().unwrap().len();
    let terminal_exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/status\n/exit\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    );
    let terminal_screen =
        String::from_utf8(bytes.lock().unwrap()[terminal_start..].to_vec()).unwrap();
    println!("=== CLI status after completion ===\n{terminal_screen}");
    assert_eq!(terminal_exit.unwrap(), RunExit::Success);
    assert!(
        terminal_screen.contains("outcome=completed"),
        "{terminal_screen}"
    );
    assert!(
        terminal_screen.contains("Unsettled attempts: 0"),
        "{terminal_screen}"
    );
    assert!(
        terminal_screen.contains("No-usage attempts: 1"),
        "{terminal_screen}"
    );
    assert!(
        terminal_screen.contains("latest_request_usage no usage recorded"),
        "{terminal_screen}"
    );

    let RuntimeFixture {
        _directory: directory,
        runtime,
        session_id,
    } = fixture;
    drop(runtime);
    let mut reopened = reopen_cli_input_fixture(directory.path(), label, &session_id);
    let reopen_start = bytes.lock().unwrap().len();
    let reopen_exit = serve_cli(
        &mut reopened,
        &mut provider,
        Cursor::new(b"/status\n/exit\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    );
    let reopened_screen =
        String::from_utf8(bytes.lock().unwrap()[reopen_start..].to_vec()).unwrap();
    println!("=== CLI status after reopen ===\n{reopened_screen}");
    assert_eq!(reopen_exit.unwrap(), RunExit::Success);
    assert!(
        reopened_screen.contains("outcome=completed"),
        "{reopened_screen}"
    );
    assert!(
        reopened_screen.contains("Unsettled attempts: 0"),
        "{reopened_screen}"
    );
    assert!(
        reopened_screen.contains("No-usage attempts: 1"),
        "{reopened_screen}"
    );
    assert!(
        reopened_screen.contains("latest_request_usage no usage recorded"),
        "{reopened_screen}"
    );
    assert_eq!(provider.gated.inner.1.len(), 1);
}

struct InputProcessedDiagnostics {
    bytes: Vec<u8>,
    ready: Option<std::sync::mpsc::Sender<()>>,
    paused: Option<std::sync::mpsc::Sender<()>>,
}

struct AnswerAfterQuestionInput {
    initial: Cursor<Vec<u8>>,
    answer: Cursor<Vec<u8>>,
    answer_prompt: Receiver<()>,
    answer_released: bool,
}

impl Read for AnswerAfterQuestionInput {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.initial.position() < self.initial.get_ref().len() as u64 {
            return self.initial.read(buffer);
        }
        if !self.answer_released {
            self.answer_prompt
                .recv_timeout(Duration::from_secs(5))
                .map_err(std::io::Error::other)?;
            self.answer_released = true;
        }
        self.answer.read(buffer)
    }
}

struct QuestionPromptDiagnostics {
    bytes: Vec<u8>,
    answer_ready: Option<SyncSender<()>>,
}

impl Write for QuestionPromptDiagnostics {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self
            .bytes
            .windows(b"Answer >".len())
            .any(|s| s == b"Answer >")
            && let Some(ready) = self.answer_ready.take()
        {
            ready.send(()).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

impl Write for InputProcessedDiagnostics {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // `/status` follows the submitted lines: release the Provider only once
        // the CLI owner has processed them, without a timing-dependent sleep.
        if self
            .bytes
            .windows(b"[session]".len())
            .any(|s| s == b"[session]")
            && let Some(ready) = self.ready.take()
        {
            ready.send(()).unwrap();
        }
        if self
            .bytes
            .windows(b"Queued follow-up".len())
            .any(|s| s == b"Queued follow-up")
            && let Some(paused) = self.paused.take()
        {
            paused.send(()).unwrap();
        }
        Ok(())
    }
}

struct RepairInstructionsDiagnostics {
    bytes: Vec<u8>,
    instruction_path: PathBuf,
    ready: Option<SyncSender<()>>,
}

impl Write for RepairInstructionsDiagnostics {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self
            .bytes
            .windows(b"not valid UTF-8".len())
            .any(|window| window == b"not valid UTF-8")
            && let Some(ready) = self.ready.take()
        {
            std::fs::write(&self.instruction_path, "Use the repaired instructions.\n")?;
            ready.send(()).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

#[test]
fn interactive_cli_drains_followups_with_their_own_attachments_before_eof() {
    let mut fixture = runtime_fixture("followups", SessionApproval::Deny);
    let (ready, received) = std::sync::mpsc::channel();
    let mut provider = GatedCliProvider {
        inner: CliFixtureProvider::new(
            (1..=3)
                .map(|index| {
                    let id = attempt(&fixture.session_id, index);
                    final_exchange(
                        FixtureProviderRequest::Start {
                            attempt_id: id.clone(),
                        },
                        &id,
                        "done",
                    )
                })
                .collect(),
        ),
        ready: Some(received),
    };
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: None,
    };
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            b"first task\n/new\n/fork\n/resume missing-task\n/attach note.txt\nread the note next\nthen summarize\n/status\n".to_vec(),
        ),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    let users = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            codepursuit::ProductViewContent::User {
                text, attachments, ..
            } => Some((text, attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        users
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>(),
        ["first task", "read the note next", "then summarize"]
    );
    assert!(users[0].1.is_empty());
    assert_eq!(users[1].1[0].path, "note.txt");
    assert!(users[2].1.is_empty());
    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(diagnostics.contains("Queued follow-up 2"), "{diagnostics}");
    assert!(
        diagnostics.matches("interface.command_in_progress").count() == 3,
        "{diagnostics}"
    );
    assert_eq!(
        codepursuit_storage::SqliteRuntimeJournal::list_sessions(
            fixture._directory.path().join("runtime.db")
        )
        .unwrap()
        .len(),
        1
    );
}

#[test]
fn cli_queued_input_is_not_an_answer_or_an_approval_to_a_later_question() {
    for (label, approval, operation, arguments) in [
        (
            "queue-approval",
            SessionApproval::RequireResponse,
            codepursuit::WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"note.txt"}"#,
        ),
        (
            "queue-question",
            SessionApproval::Deny,
            codepursuit::USER_ASK_OPERATION,
            r#"{"schema_version":1,"question":"Continue?"}"#,
        ),
    ] {
        let mut fixture = runtime_fixture(label, approval);
        let (ready, received) = std::sync::mpsc::channel();
        let mut provider = GatedCliProvider {
            inner: CliFixtureProvider::new(vec![tool_exchange(
                &attempt(&fixture.session_id, 1),
                &ToolCallId::new(label).unwrap(),
                operation,
                arguments,
            )]),
            ready: Some(received),
        };
        let mut diagnostics = InputProcessedDiagnostics {
            bytes: Vec::new(),
            ready: Some(ready),
            paused: None,
        };
        let exit = serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"first task\nallow\n/status\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, true),
        )
        .unwrap();
        assert_eq!(exit, RunExit::ActionRequired);
        let view = fixture.runtime.product_view();
        let turn = view.runtime.turn.unwrap();
        assert!(!turn.pending_approvals.is_empty() || turn.pending_interaction.is_some());
        assert_eq!(
            view.items
                .iter()
                .filter(|i| matches!(i.content, codepursuit::ProductViewContent::User { .. }))
                .count(),
            1
        );
        let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
        assert!(
            diagnostics.contains("Pending follow-ups: 1 saved in the Session, 0 unsaved, 0 with an unconfirmed save outcome."),
            "{diagnostics}"
        );
        assert!(
            diagnostics.lines().any(|line| {
                line.starts_with("  1. queue-") && line.ends_with(" [follow-up] [saved] allow")
            }),
            "{diagnostics}"
        );
    }
}

#[test]
fn cli_unknown_slash_text_is_preserved_as_a_pending_question_answer() {
    let mut fixture = runtime_fixture("slash-question-answer", SessionApproval::Deny);
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &ToolCallId::new("slash-question-answer").unwrap(),
            codepursuit::USER_ASK_OPERATION,
            r#"{"schema_version":1,"question":"Which path should I inspect?"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "I will inspect that path.",
        ),
    ]);
    let (answer_ready, answer_prompt) = mpsc::sync_channel(1);
    let input = AnswerAfterQuestionInput {
        initial: Cursor::new(b"inspect the workspace\n".to_vec()),
        answer: Cursor::new(b"/ch\n".to_vec()),
        answer_prompt,
        answer_released: false,
    };
    let mut output = Vec::new();
    let mut diagnostics = QuestionPromptDiagnostics {
        bytes: Vec::new(),
        answer_ready: Some(answer_ready),
    };

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        BufReader::new(input),
        &mut output,
        &mut diagnostics,
        options(None, true, false, true),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(
        !diagnostics.contains("cli.unknown_command"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Agent asks: Which path should I inspect?"));
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("I will inspect that path."),
        "the slash-prefixed answer reached the follow-up Provider response"
    );
}

#[test]
fn cli_queued_attachment_uses_the_admission_snapshot_after_source_changes() {
    let mut fixture = runtime_fixture("queue-snapshot", SessionApproval::Deny);
    let (ready, received) = std::sync::mpsc::channel();
    let (paused, pause_received) = std::sync::mpsc::channel();
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: Some(paused),
    };
    let mut provider = GatedCliProvider {
        inner: CliFixtureProvider::new(
            (1..=3)
                .map(|index| {
                    let id = attempt(&fixture.session_id, index);
                    final_exchange(
                        FixtureProviderRequest::Start {
                            attempt_id: id.clone(),
                        },
                        &id,
                        "done",
                    )
                })
                .collect(),
        ),
        ready: Some(received),
    };
    let (input, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    input
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let source_file = fixture._directory.path().join("queued file.txt");
    let admitted_bytes = b"captured at queue admission\n";
    std::fs::write(&source_file, admitted_bytes).unwrap();
    let source_path = source_file.to_str().unwrap().to_owned();
    let source_for_edit = source_file.clone();
    let user = std::thread::spawn(move || {
        writer
            .write_all(
                format!(
                    "first task\n/attach {source_path}\nread the captured file\nthen summarize\n"
                )
                .as_bytes(),
            )
            .unwrap();
        pause_received
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        std::fs::write(
            source_for_edit,
            b"changed after the queue row was admitted\n",
        )
        .unwrap();
        writer.write_all(b"/status\n").unwrap();
    });
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        std::io::BufReader::new(input),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    user.join().unwrap();
    assert_eq!(exit, RunExit::Success);
    let users = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            codepursuit::ProductViewContent::User {
                text, attachments, ..
            } => Some((text, attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        users
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>(),
        ["first task", "read the captured file", "then summarize"]
    );
    assert_eq!(users[1].1[0].path, source_file.to_str().unwrap());
    assert_eq!(users[1].1[0].size_bytes, admitted_bytes.len() as u64);
    assert!(users[2].1.is_empty());
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(
        !diagnostics.contains("session.attachment_rejected"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Queued follow-up 1"), "{diagnostics}");
    assert!(
        !diagnostics.contains("Pending follow-ups:"),
        "{diagnostics}"
    );
}

#[test]
fn cli_reopen_keeps_captured_queue_paused_without_sending() {
    let fixture = runtime_fixture("queue-reopen-paused", SessionApproval::Deny);
    let session_id = fixture.session_id.clone();
    let database = fixture._directory.path().join("runtime.db");
    let workspace_root = fixture._directory.path().to_path_buf();
    drop(fixture.runtime);

    let source = InputAttachmentPath::new("note.txt").unwrap();
    let selection = InputAttachmentSelection::whole_file(source.clone());
    let bytes = b"pinned across reopen\n";
    let blob =
        MutationBlobInput::new(bytes.to_vec(), "text/plain", CasSensitivity::Workspace).unwrap();
    let captured = InputAttachment::new(source, blob.reference().clone()).unwrap();
    let cas_root = workspace_root.join("runtime.db.cas");
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal
        .check_follow_up_queue_admission(
            "resume this only after an explicit command",
            std::slice::from_ref(&selection),
            std::slice::from_ref(&captured),
        )
        .unwrap();
    journal.publish_input_attachment(&cas_root, &blob).unwrap();
    let queued = journal
        .enqueue_follow_up(
            "resume this only after an explicit command".to_owned(),
            vec![selection],
            vec![captured],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);

    let descriptor = SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap();
    let mut reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("cli-queue-reopen-paused-workspace").unwrap(),
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    assert_eq!(
        serve_cli(
            &mut reopened,
            &mut provider,
            Cursor::new(b"/status\n/queue\n/exit\n".to_vec()),
            &mut output,
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(provider.0.transcript().is_empty());
    assert!(reopened.projection().current_turn().is_none());
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("Follow-ups: 1 (paused)")
    );
    drop(reopened);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(journal.follow_up_queue().unwrap(), vec![queued]);
}

#[test]
fn cli_queued_start_failure_pauses_before_reading_the_next_input() {
    let label = "queue-start-failure-pauses";
    let fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let database = root.join("runtime.db");
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let descriptor = SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap();
    let mut runtime = SessionRuntime::open(
        &database,
        root,
        session_id.clone(),
        WorkspaceId::new(format!("cli-{label}-workspace")).unwrap(),
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    let first_attempt = attempt(&session_id, 1);
    let mut initial_provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: first_attempt.clone(),
        },
        &first_attempt,
        "initial turn completed",
    )]);
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut initial_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("complete the first turn"), false, false, false),
        )
        .unwrap(),
        RunExit::Success
    );

    let source = InputAttachmentPath::new("note.txt").unwrap();
    let selection = InputAttachmentSelection::whole_file(source.clone());
    let blob = MutationBlobInput::new(
        b"queued snapshot before failed start\n".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let captured = InputAttachment::new(source, blob.reference().clone()).unwrap();
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let cas_root = root.join("runtime.db.cas");
    journal.bind_cas_root(&cas_root).unwrap();
    journal.publish_input_attachment(&cas_root, &blob).unwrap();
    let queued = journal
        .enqueue_follow_up(
            "preserve this queued request".to_owned(),
            vec![selection],
            vec![captured],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);

    let instructions = root.join("AGENTS.md");
    std::fs::write(&instructions, [0xff]).unwrap();
    let (ready, receiver) = mpsc::sync_channel(1);
    let input = AnswerAfterQuestionInput {
        initial: Cursor::new(b"/queue send\n".to_vec()),
        answer: Cursor::new(b"/exit\n".to_vec()),
        answer_prompt: receiver,
        answer_released: false,
    };
    let mut diagnostics = RepairInstructionsDiagnostics {
        bytes: Vec::new(),
        instruction_path: instructions,
        ready: Some(ready),
    };
    let second_attempt = attempt(&session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: second_attempt.clone(),
        },
        &second_attempt,
        "unexpected automatic retry",
    )]);
    serve_cli(
        &mut runtime,
        &mut provider,
        BufReader::new(input),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(
        provider.1.is_empty(),
        "the failed queue item must not retry before /exit"
    );
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(diagnostics.contains("not valid UTF-8"), "{diagnostics}");
    assert!(diagnostics.contains("paused"), "{diagnostics}");
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(journal.follow_up_queue().unwrap(), vec![queued]);
}

#[test]
fn cli_failure_and_explicit_interrupt_leave_followups_unsent() {
    for (label, input, expected_exit) in [
        (
            "queue-failure",
            "first task\nnext task\n/status\n",
            RunExit::Failed,
        ),
        (
            "queue-interrupt",
            "first task\nnext task\n/interrupt\n/status\n",
            RunExit::Interrupted,
        ),
    ] {
        let mut fixture = runtime_fixture(label, SessionApproval::Deny);
        let id = attempt(&fixture.session_id, 1);
        let exchange = if expected_exit == RunExit::Failed {
            failed_exchange(&id)
        } else {
            cancelled_exchange(&id)
        };
        let (ready, received) = std::sync::mpsc::channel();
        let mut provider = GatedCliProvider {
            inner: CliFixtureProvider::new(vec![exchange]),
            ready: Some(received),
        };
        let mut diagnostics = InputProcessedDiagnostics {
            bytes: Vec::new(),
            ready: Some(ready),
            paused: None,
        };
        let exit = serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(input.as_bytes().to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap();
        assert_eq!(exit, expected_exit);
        let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
        assert!(diagnostics.contains("Follow-ups paused."), "{diagnostics}");
        assert!(
            diagnostics.lines().any(|line| {
                line.starts_with("  1. queue-") && line.ends_with(" [follow-up] [saved] next task")
            }),
            "{diagnostics}"
        );
    }
}

#[test]
fn cli_queue_can_be_cleared_before_explicit_exit() {
    let mut fixture = runtime_fixture("queue-clear", SessionApproval::Deny);
    let id = attempt(&fixture.session_id, 1);
    let (ready, received) = std::sync::mpsc::channel();
    let mut provider = GatedCliProvider {
        inner: CliFixtureProvider::new(vec![cancelled_exchange(&id)]),
        ready: Some(received),
    };
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: None,
    };
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            b"first task\n/attach note.txt\nnext task\n/queue\n/queue clear\n/exit\n/status\n"
                .to_vec(),
        ),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Interrupted);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(
        diagnostics.lines().any(|line| {
            line.starts_with("  1. queue-") && line.ends_with(" [follow-up] [saved] next task")
        }),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("attachment: note.txt"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Discarded 1 queued follow-ups."),
        "{diagnostics}"
    );
    assert!(
        !diagnostics.contains("Pending follow-ups:"),
        "{diagnostics}"
    );
}

#[test]
fn cli_accepts_followups_while_explicit_compaction_is_running() {
    for stop in [false, true] {
        let mut fixture = runtime_fixture("queue-compaction", SessionApproval::Deny);
        for index in 1..=2 {
            let id = attempt(&fixture.session_id, index);
            let mut seed = CliFixtureProvider::new(vec![final_exchange(
                FixtureProviderRequest::Start {
                    attempt_id: id.clone(),
                },
                &id,
                "finished",
            )]);
            assert_eq!(
                serve_cli(
                    &mut fixture.runtime,
                    &mut seed,
                    Cursor::new(Vec::<u8>::new()),
                    &mut Vec::new(),
                    &mut Vec::new(),
                    options(Some(&format!("task {index}")), false, false, false)
                )
                .unwrap(),
                RunExit::Success
            );
        }
        let (ready, received) = std::sync::mpsc::channel();
        let mut provider = GatedCliProvider {
            inner: CliFixtureProvider::new(
                (3..=4)
                    .map(|index| {
                        let id = attempt(&fixture.session_id, index);
                        final_exchange(
                            FixtureProviderRequest::Start {
                                attempt_id: id.clone(),
                            },
                            &id,
                            "prior work is complete",
                        )
                    })
                    .collect(),
            ),
            ready: Some(received),
        };
        let mut diagnostics = InputProcessedDiagnostics {
            bytes: Vec::new(),
            ready: Some(ready),
            paused: None,
        };
        let exit = serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(if stop {
                b"/compact\nfollow up after compaction\n/exit\n/status\n".to_vec()
            } else {
                b"/compact\nfollow up after compaction\n/status\n".to_vec()
            }),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap();
        assert_eq!(
            exit,
            if stop {
                RunExit::Interrupted
            } else {
                RunExit::Success
            }
        );
        assert_eq!(
            fixture.runtime.projection().context_epoch().0,
            u64::from(!stop)
        );
        assert_eq!(fixture.runtime.product_view().items.iter().any(|item| {
        matches!(&item.content, codepursuit::ProductViewContent::User { text, .. } if text == "follow up after compaction")
    }), !stop);
        let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
        assert!(diagnostics.contains("Queued follow-up 1"), "{diagnostics}");
        assert!(
            !diagnostics.contains("command_in_progress"),
            "{diagnostics}"
        );
    }
}

#[test]
fn rejected_cli_input_can_be_resent_after_fixing_attachments() {
    let mut fixture = runtime_fixture("rejected-input", SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/attach missing.txt\nPlease inspect the existing implementation\n/new\n/retry\n/resume {}\n/exit\n", fixture.session_id.as_str()).into_bytes()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    ).unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Input was not accepted; see /draft list"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("No unaccepted input to resend"),
        "{diagnostics}"
    );
    let database = fixture._directory.path().join("runtime.db");
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(
        recovered[0].input,
        "Please inspect the existing implementation"
    );
    assert_eq!(recovered[0].attachments[0].path().as_str(), "missing.txt");
    let recovery_id = recovered[0].recovery_id.clone();
    drop(journal);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "continued with the original question",
    )]);
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/draft edit {recovery_id}\n/detach missing.txt\n/draft save\n/draft send {recovery_id}\n").into_bytes()),
        &mut output,
        &mut Vec::new(),
        options(None, true, false, false),
    ).unwrap();
    let users = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            codepursuit::ProductViewContent::User {
                text, attachments, ..
            } => Some((text, attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].0, "Please inspect the existing implementation");
    assert!(users[0].1.is_empty());
    assert!(!diagnostics.contains("Queued follow-up"), "{diagnostics}");
    assert!(
        !diagnostics.contains("Unsent input (not saved)"),
        "{diagnostics}"
    );
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id,
    )
    .unwrap();
    assert!(journal.input_draft().unwrap().is_none());
    assert!(journal.recovered_inputs().unwrap().is_empty());
}

#[test]
fn eof_after_rejected_cli_input_reports_failure_and_keeps_text_visible() {
    let mut fixture = runtime_fixture("rejected-eof", SessionApproval::Deny);
    std::fs::write(
        fixture._directory.path().join("retained.txt"),
        "retained attachment\n",
    )
    .unwrap();
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut initial_provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "first request completed",
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut initial_provider,
            Cursor::new(vec![]),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("first request"), false, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/attach retained.txt\n/attach missing.txt\nKeep this question\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Failed);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Input was not accepted; see /draft list"),
        "{diagnostics}"
    );
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id,
    )
    .unwrap();
    assert!(journal.input_draft().unwrap().is_none());
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].input, "Keep this question");
    assert_eq!(
        recovered[0]
            .attachments
            .iter()
            .map(InputAttachmentSelection::display_label)
            .collect::<Vec<_>>(),
        vec!["retained.txt", "missing.txt"]
    );
}

#[test]
fn cli_one_turn_missing_initial_attachment_is_retained_after_reservation() {
    let mut fixture = runtime_fixture("one-turn-missing-initial-attachment", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    let mut cli_options = options(Some("Inspect the missing attachment"), false, false, false);
    cli_options
        .attachments
        .push(InputAttachmentPath::new("missing.txt").unwrap());

    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            cli_options,
        )
        .unwrap(),
        RunExit::Failed
    );

    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Input was not accepted; see /draft list for recovered"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("attachment: missing.txt"),
        "{diagnostics}"
    );
    assert!(
        !diagnostics.contains("Unsent attachments (not saved)"),
        "{diagnostics}"
    );
    assert_eq!(fixture.runtime.product_view().ledger_entries, 0);
    assert!(provider.1.is_empty());
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].input, "Inspect the missing attachment");
    assert_eq!(recovered[0].attachments[0].path().as_str(), "missing.txt");
}

#[test]
fn cli_restores_retained_input_without_sending_and_can_clear_it() {
    let mut fixture = runtime_fixture("input-draft-restore", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let attachment =
        InputAttachmentSelection::whole_file(InputAttachmentPath::new("note.txt").unwrap());
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_draft(
            "Keep this unsent question".to_owned(),
            vec![attachment.clone()],
        )
        .unwrap();
    drop(journal);

    let cursor = fixture.runtime.cursor();
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("nothing was sent"), "{diagnostics}");
    assert!(
        diagnostics.contains("Keep this unsent question"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("attachment: note.txt"),
        "{diagnostics}"
    );
    assert_eq!(
        fixture.runtime.cursor(),
        cursor,
        "restore must not append a Turn"
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    let restored = journal.input_draft().unwrap().unwrap();
    assert_eq!(restored.input, "Keep this unsent question");
    assert_eq!(restored.attachments, vec![attachment]);
    drop(journal);

    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/draft clear\n/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("nothing was sent")
    );
    assert_eq!(fixture.runtime.cursor(), cursor);
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    assert!(journal.input_draft().unwrap().is_none());
}

fn fail_reservation_commit(database: &Path) {
    let connection = rusqlite::Connection::open(database).unwrap();
    connection.execute_batch(
        "CREATE TABLE reservation_parent(id INTEGER PRIMARY KEY);
         CREATE TABLE reservation_child(id INTEGER REFERENCES reservation_parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER fail_reservation AFTER INSERT ON recovered_inputs
         WHEN NEW.input = 'reservation-original'
         BEGIN INSERT INTO reservation_child VALUES (1); END;"
    ).unwrap();
}

#[test]
fn cli_cancels_unconfirmed_composer_without_sending_and_preserves_current_version() {
    for (label, lines, expected_input, version_increase) in [
        (
            "reservation-cancel-original",
            "reservation-original\n/draft cancel\n/exit\n",
            "reservation-original",
            1,
        ),
        (
            "reservation-cancel-newer",
            "reservation-original\nnewer composer\n/draft cancel\n/exit\n",
            "newer composer",
            2,
        ),
    ] {
        let mut fixture = runtime_fixture(label, SessionApproval::Deny);
        let database = fixture._directory.path().join("runtime.db");
        let mut journal =
            SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
        journal
            .save_input_draft("earlier composer".to_owned(), Vec::new())
            .unwrap();
        let saved_version = journal.input_draft().unwrap().unwrap().version;
        drop(journal);
        fail_reservation_commit(&database);

        let mut provider = CliFixtureProvider::new(Vec::new());
        let mut diagnostics = Vec::new();
        assert_eq!(
            serve_cli(
                &mut fixture.runtime,
                &mut provider,
                Cursor::new(lines.as_bytes().to_vec()),
                &mut Vec::new(),
                &mut diagnostics,
                options(None, true, false, false),
            )
            .unwrap(),
            RunExit::Success
        );
        assert!(provider.1.is_empty());
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("Input reservation is unconfirmed"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("Cancelled the unconfirmed reservation"),
            "{diagnostics}"
        );
        let journal =
            SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
        let draft = journal.input_draft().unwrap().unwrap();
        assert_eq!(draft.input, expected_input);
        assert_eq!(draft.version, saved_version + version_increase);
        assert!(journal.recovered_inputs().unwrap().is_empty());
    }
}

#[test]
fn cli_unconfirmed_standalone_guidance_does_not_block_independent_composer_save() {
    let mut fixture = runtime_fixture("reservation-guidance-independent", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_draft("independent composer".to_owned(), Vec::new())
        .unwrap();
    drop(journal);
    fail_reservation_commit(&database);

    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            b"/steer reservation-original\n/attach note.txt\n/draft save\n/draft cancel\n/exit\n"
                .to_vec(),
        ),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Input reservation is unconfirmed"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Saved ordinary composer"),
        "{diagnostics}"
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    assert_eq!(draft.input, "independent composer");
    assert_eq!(
        draft.attachments,
        vec![InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("note.txt").unwrap()
        )]
    );
    assert!(journal.follow_up_queue().unwrap().is_empty());
}

#[test]
fn cli_restoring_reordered_initial_attachments_advances_the_composer_version() {
    let mut fixture = runtime_fixture("draft-attachment-order", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let first = InputAttachmentPath::new("first.txt").unwrap();
    let second = InputAttachmentPath::new("second.txt").unwrap();
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_draft(
            "retained input".to_owned(),
            vec![
                InputAttachmentSelection::whole_file(first.clone()),
                InputAttachmentSelection::whole_file(second.clone()),
            ],
        )
        .unwrap();
    let previous_version = journal.input_draft().unwrap().unwrap().version;
    drop(journal);
    let mut cli_options = options(None, true, false, false);
    cli_options.attachments = vec![second.clone(), first.clone()];
    let mut provider = CliFixtureProvider::new(Vec::new());
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/exit\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        cli_options,
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    assert!(draft.version > previous_version);
    assert_eq!(draft.input, "retained input");
    assert_eq!(
        draft.attachments,
        vec![
            InputAttachmentSelection::whole_file(second),
            InputAttachmentSelection::whole_file(first),
        ]
    );
}

fn reopen_cli_input_fixture(root: &Path, label: &str, session_id: &SessionId) -> SessionRuntime {
    let descriptor = SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap();
    SessionRuntime::open(
        root.join("runtime.db"),
        root,
        session_id.clone(),
        WorkspaceId::new(format!("cli-{label}-workspace")).unwrap(),
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap()
}

fn cli_recovery_copy_fixture(
    label: &str,
    saved_edit: Option<&str>,
) -> (TestDirectory, SessionId, RecoveredInput) {
    let RuntimeFixture {
        _directory: directory,
        runtime,
        session_id,
    } = runtime_fixture(label, SessionApproval::Deny);
    drop(runtime);
    let original = RecoveredInput {
        recovery_id: "cli-recovery-copy".to_owned(),
        version: 0,
        input: "original recovered input".to_owned(),
        attachments: Vec::new(),
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Enqueue {
            queue_id: "cli-recovery-copy-attempt".to_owned(),
        },
        reason: Some("fixture rejection".to_owned()),
    };
    let mut journal =
        SqliteRuntimeJournal::open(directory.path().join("runtime.db"), session_id.clone())
            .unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 1,
                input: "ordinary composer".to_owned(),
                attachments: Vec::new(),
            },
            std::slice::from_ref(&original),
        )
        .unwrap();
    if let Some(input) = saved_edit {
        journal
            .save_recovery_edit(
                &original,
                &RecoveryEditSnapshot {
                    recovery_id: original.recovery_id.clone(),
                    base_version: original.version,
                    edit_version: 1,
                    input: input.to_owned(),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
    }
    drop(journal);
    (directory, session_id, original)
}

struct RecoverySaveFailureDiagnostics {
    bytes: Vec<u8>,
    database: PathBuf,
    session_id: SessionId,
    failure_snapshot: Option<(
        Vec<RecoveredInput>,
        Option<RecoveryEditSnapshot>,
        Option<SessionInputDraft>,
    )>,
}

impl Write for RecoverySaveFailureDiagnostics {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.failure_snapshot.is_none()
            && self
                .bytes
                .windows(b"The edit remains open.".len())
                .any(|bytes| bytes == b"The edit remains open.")
        {
            let journal =
                SqliteRuntimeJournal::open_read_only(&self.database, self.session_id.clone())
                    .map_err(std::io::Error::other)?;
            self.failure_snapshot = Some((
                journal.recovered_inputs().map_err(std::io::Error::other)?,
                journal.recovery_edit().map_err(std::io::Error::other)?,
                journal.input_draft().map_err(std::io::Error::other)?,
            ));
        }
        Ok(())
    }
}

#[test]
fn cli_one_turn_refuses_recovery_with_saved_edit_before_attachment_capture() {
    let label = "one-turn-recovery-copy";
    let (directory, session_id, mut original) = cli_recovery_copy_fixture(label, None);
    let database = directory.path().join("runtime.db");
    let missing =
        InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
    original.attachments = vec![missing];
    let copy = RecoveryEditSnapshot {
        recovery_id: original.recovery_id.clone(),
        base_version: original.version,
        edit_version: 1,
        input: "protected recovery edit".to_owned(),
        attachments: vec![InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("note.txt").unwrap(),
        )],
    };
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let composer = journal.input_draft().unwrap().unwrap();
    assert!(
        journal
            .delete_recovered_input(&original.recovery_id, original.version)
            .unwrap()
    );
    journal
        .save_input_snapshot(&composer, std::slice::from_ref(&original))
        .unwrap();
    journal.save_recovery_edit(&original, &copy).unwrap();
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(directory.path(), label, &session_id);
    let attempt_id = attempt(&session_id, 1);
    let (ready, received) = mpsc::channel();
    let mut provider = GatedCliProvider {
        inner: CliFixtureProvider::new(vec![final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            &attempt_id,
            "one-turn completed",
        )]),
        ready: Some(received),
    };
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: None,
    };
    let exit = serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/draft send cli-recovery-copy\n/status\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(Some("independent one-turn request"), true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Failed);
    assert_eq!(provider.inner.1.len(), 1);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    let error = diagnostics.to_ascii_lowercase();
    assert!(
        error.contains("save") && error.contains("cancel"),
        "{diagnostics}"
    );
    assert!(
        !diagnostics.contains("was not queued; see /draft list"),
        "{diagnostics}"
    );

    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original.clone()]);
    assert_eq!(journal.recovery_edit().unwrap(), Some(copy));
    assert!(journal.follow_up_queue().unwrap().is_empty());
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
    drop(journal);

    let mut retry_provider = CliFixtureProvider::new(Vec::new());
    let mut retry_diagnostics = Vec::new();
    serve_cli(
        &mut runtime,
        &mut retry_provider,
        Cursor::new(b"/draft cancel\n/exit --without-saving\n".to_vec()),
        &mut Vec::new(),
        &mut retry_diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(retry_provider.1.is_empty());
    let retry_diagnostics = String::from_utf8(retry_diagnostics).unwrap();
    assert!(
        retry_diagnostics.contains("Cancelled editing recovered cli-recovery-copy"),
        "{retry_diagnostics}"
    );
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original]);
    assert!(journal.recovery_edit().unwrap().is_none());
}

struct InputAfterRecoveryCopySaved {
    initial: Cursor<Vec<u8>>,
    remaining: Cursor<Vec<u8>>,
    database: PathBuf,
    session_id: SessionId,
    expected_input: String,
    expected_version: i64,
    observed: bool,
}

impl Read for InputAfterRecoveryCopySaved {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.initial.position() < self.initial.get_ref().len() as u64 {
            return self.initial.read(buffer);
        }
        if !self.observed {
            let connection = rusqlite::Connection::open_with_flags(
                &self.database,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(std::io::Error::other)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let saved = connection.query_row(
                    "SELECT input, edit_version FROM session_recovery_edits WHERE session_id = ?1",
                    [self.session_id.as_str()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                );
                match saved {
                    Ok((input, version))
                        if input == self.expected_input && version >= self.expected_version =>
                    {
                        self.observed = true;
                        break;
                    }
                    Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => {}
                    Err(error) => return Err(std::io::Error::other(error)),
                }
                if Instant::now() >= deadline {
                    return Err(std::io::Error::other("recovery copy was not saved"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.remaining.read(buffer)
    }
}

#[test]
fn cli_without_saving_keeps_autosaved_recovery_copy_for_reopen_and_cancel() {
    let label = "recovery-copy-without-saving";
    let (directory, session_id, original) = cli_recovery_copy_fixture(label, None);
    let database = directory.path().join("runtime.db");
    let mut runtime = reopen_cli_input_fixture(directory.path(), label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let input = InputAfterRecoveryCopySaved {
        initial: Cursor::new(
            b"/draft edit cli-recovery-copy\nretained edited input\n/attach note.txt\n".to_vec(),
        ),
        remaining: Cursor::new(b"/exit --without-saving\n".to_vec()),
        database: database.clone(),
        session_id: session_id.clone(),
        expected_input: "retained edited input".to_owned(),
        expected_version: 2,
        observed: false,
    };
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut runtime,
        &mut provider,
        BufReader::new(input),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    drop(runtime);

    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original.clone()]);
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "ordinary composer"
    );
    let copy = journal.recovery_edit().unwrap().unwrap();
    assert_eq!(copy.input, "retained edited input");
    assert_eq!(copy.edit_version, 2);
    assert_eq!(copy.attachments[0].path().as_str(), "note.txt");
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(directory.path(), label, &session_id);
    diagnostics.clear();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/draft cancel\n/exit --without-saving\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Restored recovery edit"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("retained edited input"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("attachment: note.txt"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Cancelled editing recovered"),
        "{diagnostics}"
    );
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert!(journal.recovery_edit().unwrap().is_none());
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original]);
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "ordinary composer"
    );
}

#[test]
fn cli_recovery_cancel_failure_keeps_the_saved_copy_and_the_editor() {
    let label = "recovery-copy-cancel-failure";
    let (directory, session_id, original) =
        cli_recovery_copy_fixture(label, Some("previously saved edit"));
    let database = directory.path().join("runtime.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER cli_cancel_failure BEFORE DELETE ON session_recovery_edits
             BEGIN SELECT RAISE(ABORT, 'forced recovery cancel failure'); END;",
        )
        .unwrap();
    drop(connection);
    let mut runtime = reopen_cli_input_fixture(directory.path(), label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(
            b"/draft cancel\nnewer input stays in editor\n/exit --without-saving\n".to_vec(),
        ),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("forced recovery cancel failure"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("The edit remains open"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("text updated"), "{diagnostics}");
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original]);
    let copy = journal.recovery_edit().unwrap().unwrap();
    assert_eq!(copy.input, "previously saved edit");
    assert_eq!(copy.edit_version, 1);
}

#[test]
fn cli_recovery_merge_unknown_keeps_later_edit_until_explicit_save() {
    let label = "recovery-copy-merge-unknown";
    let (directory, session_id, original) = cli_recovery_copy_fixture(label, Some("first edit"));
    let database = directory.path().join("runtime.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE cli_merge_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE cli_merge_child(parent_id INTEGER REFERENCES cli_merge_parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER cli_merge_unknown AFTER UPDATE OF version ON recovered_inputs
             WHEN NEW.input = 'first edit'
             BEGIN INSERT INTO cli_merge_child(parent_id) VALUES (1); END;",
        )
        .unwrap();
    drop(connection);
    let mut runtime = reopen_cli_input_fixture(directory.path(), label, &session_id);
    let cursor = runtime.cursor();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = RecoverySaveFailureDiagnostics {
        bytes: Vec::new(),
        database: database.clone(),
        session_id: session_id.clone(),
        failure_snapshot: None,
    };
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(
            b"/draft save\nnewer edit after unknown\n/draft save\n/exit --without-saving\n"
                .to_vec(),
        ),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    assert_eq!(runtime.cursor(), cursor);
    let (before_retry, saved_copy, composer) = diagnostics
        .failure_snapshot
        .take()
        .expect("the failed merge must leave its editor open");
    assert_eq!(before_retry, vec![original.clone()]);
    assert_eq!(
        saved_copy,
        Some(RecoveryEditSnapshot {
            recovery_id: original.recovery_id.clone(),
            base_version: original.version,
            edit_version: 1,
            input: "first edit".to_owned(),
            attachments: Vec::new(),
        })
    );
    assert_eq!(
        composer,
        Some(SessionInputDraft {
            version: 1,
            input: "ordinary composer".to_owned(),
            attachments: Vec::new(),
        })
    );
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(diagnostics.contains("outcome is unknown"), "{diagnostics}");
    assert!(
        diagnostics.contains("FOREIGN KEY constraint failed"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("The edit remains open"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Saved recovered"), "{diagnostics}");
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].recovery_id, original.recovery_id);
    assert_eq!(recovered[0].version, original.version + 1);
    assert_eq!(recovered[0].input, "newer edit after unknown");
    assert_eq!(recovered[0].attempt, original.attempt);
    assert_eq!(recovered[0].attachments, original.attachments);
    assert_eq!(recovered[0].state, original.state);
    assert_eq!(recovered[0].reason, original.reason);
    assert!(journal.recovery_edit().unwrap().is_none());
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "ordinary composer"
    );
}

#[test]
fn cli_recovers_rejected_guidance_and_edits_it_without_changing_the_composer() {
    let label = "recovery-separate-composer";
    let fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let database = root.join("runtime.db");
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let original_attachment =
        InputAttachmentSelection::whole_file(InputAttachmentPath::new("new-composer.txt").unwrap());
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 1,
                input: "NEW_COMPOSER_MARKER".to_owned(),
                attachments: Vec::new(),
            },
            &[],
        )
        .unwrap();
    for index in 0..64 {
        journal
            .enqueue_follow_up(
                format!("existing queued input {index}"),
                Vec::new(),
                Vec::new(),
                FollowUpQueueKind::FollowUp,
            )
            .unwrap();
    }
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(b"/steer OLD_UNSAVED_GUIDANCE_MARKER\n/attach new-composer.txt\n/draft list\n/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(provider.1.is_empty());
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, RecoveredInputState::Rejected);
    assert_eq!(recovered[0].input, "OLD_UNSAVED_GUIDANCE_MARKER");
    assert_eq!(journal.follow_up_queue().unwrap().len(), 64);
    let recovery_id = recovered[0].recovery_id.clone();
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    let commands = format!(
        "/draft list\n/draft edit {recovery_id}\n!touch should-not-exist\n/attach old.txt\n/draft save\n/draft edit {recovery_id}\ndiscarded replacement\n/detach old.txt\n/draft cancel\n/draft list\n/exit\n"
    );
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(commands.into_bytes()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(provider.1.is_empty());
    assert!(!root.join("should-not-exist").exists());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Editing recovered"), "{diagnostics}");
    assert!(
        diagnostics.contains("Returned to the original composer"),
        "{diagnostics}"
    );
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    let composer = journal.input_draft().unwrap().unwrap();
    assert_eq!(composer.input, "NEW_COMPOSER_MARKER");
    assert_eq!(composer.attachments, vec![original_attachment.clone()]);
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].input, "!touch should-not-exist");
    assert_eq!(recovered[0].attachments[0].path().as_str(), "old.txt");
    assert_eq!(journal.follow_up_queue().unwrap().len(), 64);
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let commands = format!(
        "/draft edit {recovery_id}\nunsaved edit at switch\n/detach old.txt\n/attach note.txt\n/new\n/resume {}\n/exit\n",
        session_id.as_str()
    );
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(commands.into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    let composer = journal.input_draft().unwrap().unwrap();
    assert_eq!(composer.input, "NEW_COMPOSER_MARKER");
    assert_eq!(composer.attachments, vec![original_attachment.clone()]);
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered[0].input, "unsaved edit at switch");
    assert_eq!(recovered[0].attachments[0].path().as_str(), "note.txt");
    assert_eq!(journal.follow_up_queue().unwrap().len(), 64);
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(
            format!("/draft edit {recovery_id}\nunsaved edit at close\n/exit\n").into_bytes(),
        ),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert_eq!(
        journal.recovered_inputs().unwrap()[0].input,
        "unsaved edit at close"
    );
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "NEW_COMPOSER_MARKER"
    );
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let attempt_id = attempt(&session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "recovered input completed",
    )]);
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(format!("/draft send {recovery_id}\n").into_bytes()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(provider.1.len(), 1);
    assert!(runtime.product_view().items.iter().any(|item| {
        matches!(&item.content, codepursuit::ProductViewContent::User { text, .. } if text == "unsaved edit at close")
    }));
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    let composer = journal.input_draft().unwrap().unwrap();
    assert_eq!(composer.input, "NEW_COMPOSER_MARKER");
    assert_eq!(composer.attachments, vec![original_attachment]);
    assert!(journal.recovered_inputs().unwrap().is_empty());
    assert_eq!(journal.follow_up_queue().unwrap().len(), 64);
}

#[test]
fn cli_unknown_recovery_requires_a_check_before_change_or_send() {
    let label = "recovery-unknown";
    let fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let database = root.join("runtime.db");
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let original_input = format!("unknown original input {} visible tail", "long ".repeat(40));
    let item = RecoveredInput {
        recovery_id: "unknown-input".to_owned(),
        version: 0,
        input: original_input.clone(),
        attachments: vec![InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("note.txt").unwrap(),
        )],
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Unknown,
        attempt: InputAttempt::Enqueue {
            queue_id: "unknown-queue-id".to_owned(),
        },
        reason: Some("queue acknowledgement unavailable".to_owned()),
    };
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 1,
                input: "preserved composer".to_owned(),
                attachments: Vec::new(),
            },
            &[item],
        )
        .unwrap();
    drop(journal);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = Vec::new();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/draft list\n/draft show unknown-in\n/draft edit unknown-input\n/draft delete unknown-input\n/draft send unknown-input\n/draft check unknown-input\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    ).unwrap();
    assert!(provider.1.is_empty());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("unknown; check before sending"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains(&original_input), "{diagnostics}");
    assert!(
        diagnostics.contains("attachment: note.txt"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("original attempt: enqueue · queue unknown-queue-id"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Only rejected inputs can be edited"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Only rejected inputs can be deleted"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Only rejected inputs can be sent"),
        "{diagnostics}"
    );
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "preserved composer"
    );
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].input, original_input);
    assert_eq!(recovered[0].attachments[0].path().as_str(), "note.txt");
    assert_eq!(recovered[0].state, RecoveredInputState::Rejected);
}

#[test]
fn cli_failed_recovery_edit_save_keeps_the_editor_for_normal_close() {
    let label = "recovery-edit-save-failure";
    let fixture = runtime_fixture(label, SessionApproval::Deny);
    let root = fixture._directory.path();
    let database = root.join("runtime.db");
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let item = RecoveredInput {
        recovery_id: "failed-edit".to_owned(),
        version: 0,
        input: "original recovery".to_owned(),
        attachments: Vec::new(),
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Enqueue {
            queue_id: "failed-edit-attempt".to_owned(),
        },
        reason: Some("original rejection".to_owned()),
    };
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 1,
                input: "original composer".to_owned(),
                attachments: Vec::new(),
            },
            std::slice::from_ref(&item),
        )
        .unwrap();
    drop(journal);
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER fail_recovery_edit BEFORE UPDATE OF version ON recovered_inputs WHEN NEW.input = 'first replacement' BEGIN SELECT RAISE(ABORT, 'forced recovery edit failure'); END;",
    ).unwrap();
    drop(connection);

    let mut runtime = reopen_cli_input_fixture(root, label, &session_id);
    let cursor = runtime.cursor();
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut diagnostics = RecoverySaveFailureDiagnostics {
        bytes: Vec::new(),
        database: database.clone(),
        session_id: session_id.clone(),
        failure_snapshot: None,
    };
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/draft edit failed-edit\nfirst replacement\n/draft save\n!touch not-a-command\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    ).unwrap();
    assert!(provider.1.is_empty());
    assert_eq!(runtime.cursor(), cursor);
    assert!(!root.join("not-a-command").exists());
    let (before_close, copy, composer) = diagnostics
        .failure_snapshot
        .take()
        .expect("the failed merge must leave its editor open");
    assert_eq!(before_close, vec![item.clone()]);
    assert_eq!(
        composer,
        Some(SessionInputDraft {
            version: 1,
            input: "original composer".to_owned(),
            attachments: Vec::new(),
        })
    );
    if let Some(copy) = copy {
        assert_eq!(copy.recovery_id, item.recovery_id);
        assert_eq!(copy.base_version, item.version);
        assert_eq!(copy.edit_version, 1);
        assert_eq!(copy.input, "first replacement");
        assert!(copy.attachments.is_empty());
    }
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(
        diagnostics.contains("Could not save recovered failed-edit"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("The edit remains open"),
        "{diagnostics}"
    );
    drop(runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "original composer"
    );
    let recovered = journal.recovered_inputs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].recovery_id, item.recovery_id);
    assert_eq!(recovered[0].version, item.version + 1);
    assert_eq!(recovered[0].input, "!touch not-a-command");
    assert_eq!(recovered[0].attempt, item.attempt);
    assert_eq!(recovered[0].state, item.state);
    assert_eq!(recovered[0].reason, item.reason);
    assert_eq!(recovered[0].attachments, item.attachments);
    assert!(journal.recovery_edit().unwrap().is_none());
}

#[test]
fn cli_one_turn_prompt_preserves_an_existing_interactive_composer() {
    let mut fixture = runtime_fixture("one-turn-retained-composer", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let original_attachment =
        InputAttachmentSelection::whole_file(InputAttachmentPath::new("note.txt").unwrap());
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_draft(
            "previous interactive input".to_owned(),
            vec![original_attachment.clone()],
        )
        .unwrap();
    drop(journal);
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "one-turn reply",
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("independent one-turn request"), false, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    assert_eq!(draft.input, "previous interactive input");
    assert_eq!(draft.attachments, vec![original_attachment]);
}

#[test]
fn cli_queued_standalone_guidance_does_not_consume_the_saved_composer() {
    let mut fixture = runtime_fixture("standalone-steer-composer", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_draft("existing saved composer".to_owned(), Vec::new())
        .unwrap();
    drop(journal);
    let mut provider = CliFixtureProvider::new(Vec::new());
    serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/steer independent guidance\n/exit --without-saving\n".to_vec()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(None, true, false, false),
    )
    .unwrap();
    assert!(provider.1.is_empty());
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "existing saved composer"
    );
    assert_eq!(journal.follow_up_queue().unwrap().len(), 1);
}

#[test]
fn cli_keeps_rejected_input_after_save_failure_and_explicitly_closes_without_saving() {
    let mut fixture = runtime_fixture("input-draft-save-error", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_input_draft_insert
             BEFORE INSERT ON session_input_drafts
             BEGIN SELECT RAISE(ABORT, 'forced input-draft save failure'); END;",
        )
        .unwrap();
    drop(connection);

    let cursor = fixture.runtime.cursor();
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(
                b"/attach missing.txt\nKeep this question\n/exit\n/exit --without-saving\n"
                    .to_vec(),
            ),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Could not submit retained input:")
            && diagnostics.contains("forced input-draft save failure"),
        "the reservation must report the actual storage failure: {diagnostics}"
    );
    assert!(
        diagnostics.contains("Could not save the unsent input draft"),
        "the first exit must show the real storage failure: {diagnostics}"
    );
    assert!(
        diagnostics.contains("Unsent input (not saved):\nKeep this question\n")
            && diagnostics.contains("Unsent attachments (not saved):\n  attachment: missing.txt"),
        "the retained input must survive the failed save and explicit close: {diagnostics}"
    );
    assert!(
        diagnostics
            .contains("Closing without saving; a previously saved Session draft may remain."),
        "the no-save path must explain that an earlier draft could remain: {diagnostics}"
    );
    assert!(provider.1.is_empty());
    assert_eq!(fixture.runtime.cursor(), cursor);
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    assert!(journal.input_draft().unwrap().is_none());
    assert!(journal.recovered_inputs().unwrap().is_empty());
    assert!(journal.follow_up_queue().unwrap().is_empty());
}

#[test]
fn cli_eof_save_failure_reports_input_without_claiming_retry_is_available() {
    let mut fixture = runtime_fixture("input-draft-eof-save-error", SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_input_draft_insert
             BEFORE INSERT ON session_input_drafts
             BEGIN SELECT RAISE(ABORT, 'forced input-draft save failure'); END;",
        )
        .unwrap();
    drop(connection);

    let cursor = fixture.runtime.cursor();
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    let error = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/attach missing.txt\nKeep this EOF question\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .expect_err("EOF save failure must be reported after owner cleanup");
    assert!(
        error
            .to_string()
            .contains("Could not save the unsent input draft")
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Could not submit retained input:")
            && diagnostics.contains("forced input-draft save failure"),
        "the reservation must report the actual storage failure: {diagnostics}"
    );
    assert!(
        diagnostics.contains(
            "Input has ended or the owner is stopping, so an interactive retry is unavailable"
        ),
        "EOF remediation must not claim the CLI can still be used: {diagnostics}"
    );
    assert!(
        diagnostics.contains(
            "Unsent input at owner cleanup (no new request was accepted):\nKeep this EOF question\n"
        ),
        "the cleanup report must include held text after a save failure: {diagnostics}"
    );
    assert!(
        diagnostics.contains("attachment: missing.txt"),
        "{diagnostics}"
    );
    assert!(provider.1.is_empty());
    assert_eq!(fixture.runtime.cursor(), cursor);
    let journal = SqliteRuntimeJournal::open_read_only(&database, fixture.session_id).unwrap();
    assert!(journal.input_draft().unwrap().is_none());
    assert!(journal.recovered_inputs().unwrap().is_empty());
    assert!(journal.follow_up_queue().unwrap().is_empty());
}

fn input_draft_read_error_fixture(
    label: &str,
    recovered_count: usize,
) -> (RuntimeFixture, SqliteRuntimeJournal) {
    let mut fixture = runtime_fixture(label, SessionApproval::Deny);
    let database = fixture._directory.path().join("runtime.db");
    let recovered = (0..recovered_count)
        .map(|index| RecoveredInput {
            recovery_id: format!("read-error-{index}"),
            version: 0,
            input: format!("Original recovered input {index}"),
            attachments: vec![InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("note.txt").unwrap(),
            )],
            captured_attachments: Vec::new(),
            state: RecoveredInputState::Rejected,
            attempt: InputAttempt::Enqueue {
                queue_id: format!("read-error-attempt-{index}"),
            },
            reason: Some("original rejection".to_owned()),
        })
        .collect::<Vec<_>>();
    let mut journal = SqliteRuntimeJournal::open(&database, fixture.session_id.clone()).unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 1,
                input: "Keep the real row".to_owned(),
                attachments: Vec::new(),
            },
            &recovered,
        )
        .unwrap();
    drop(journal);
    drop(fixture.runtime);
    fixture.runtime =
        reopen_cli_input_fixture(fixture._directory.path(), label, &fixture.session_id);
    // Keep an observer opened before corruption so the tests can compare the
    // complete recovery collection after the CLI uses its existing Runtime.
    let journal =
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()).unwrap();

    // Malformed attachment metadata causes the production draft reader to fail
    // while leaving a real row that an empty save could delete.
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute(
            "UPDATE session_input_drafts SET attachments_json = ?1 WHERE session_id = ?2",
            rusqlite::params!["not-json", fixture.session_id.as_str()],
        )
        .unwrap();
    drop(connection);
    assert!(matches!(
        journal.input_draft(),
        Err(codepursuit_storage::SqliteJournalError::Codec { .. })
    ));
    // New opens validate the saved draft's material references before the
    // adapter starts, while the already-open Runtime still observes the read failure.
    assert!(matches!(
        SqliteRuntimeJournal::open_read_only(&database, fixture.session_id.clone()),
        Err(codepursuit_storage::SqliteJournalError::Codec { .. })
    ));
    (fixture, journal)
}

fn assert_unreadable_cli_draft_unchanged(fixture: &RuntimeFixture) {
    let database = fixture._directory.path().join("runtime.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    let row = connection
        .query_row(
            "SELECT version, input, attachments_json FROM session_input_drafts WHERE session_id = ?1",
            [fixture.session_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (1, "Keep the real row".to_owned(), "not-json".to_owned())
    );
}

#[test]
fn cli_does_not_delete_a_draft_when_restoration_fails() {
    let (mut fixture, _journal) = input_draft_read_error_fixture("input-draft-read-error", 0);

    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("Could not restore this Session's unsent input draft"),
        "the failed read must be visible"
    );
    assert!(provider.1.is_empty());
    assert_unreadable_cli_draft_unchanged(&fixture);
}

#[test]
fn cli_unsubmitted_close_keeps_edit_when_composer_restoration_fails() {
    let (mut fixture, journal) = input_draft_read_error_fixture("unsubmitted-close-read-error", 64);
    let original_recovered = journal.recovered_inputs().unwrap();
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/steer initial candidate\n/exit\nreplacement after failed close\n/draft list\n/draft cancel\n/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Could not save the unsent input draft"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("original composer could not be restored"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Unsubmitted guidance updated"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("replacement after failed close"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Cancelled unsubmitted guidance"),
        "{diagnostics}"
    );
    assert!(provider.1.is_empty());
    assert_unreadable_cli_draft_unchanged(&fixture);
    assert_eq!(journal.recovered_inputs().unwrap(), original_recovered);
}

#[test]
fn cli_unsubmitted_eof_reports_full_text_when_composer_restoration_fails() {
    let (mut fixture, journal) = input_draft_read_error_fixture("unsubmitted-eof-read-error", 64);
    let original_recovered = journal.recovered_inputs().unwrap();
    let text = format!(
        "Keep the complete candidate: {} END_MARKER",
        "正文".repeat(100)
    );
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    let error = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(format!("/steer {text}\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("original composer could not be restored"),
        "{error}"
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains(&format!("Unsubmitted guidance (not saved):\n{text}\n")),
        "{diagnostics}"
    );
    assert!(provider.1.is_empty());
    assert_unreadable_cli_draft_unchanged(&fixture);
    assert_eq!(journal.recovered_inputs().unwrap(), original_recovered);
}

#[test]
fn cli_recovery_edit_close_keeps_edit_when_composer_restoration_fails() {
    let (mut fixture, journal) =
        input_draft_read_error_fixture("recovery-edit-close-read-error", 1);
    let original_recovered = journal.recovered_inputs().unwrap();
    let mut provider = CliFixtureProvider::new(vec![]);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/draft edit read-error-0\nreplacement before close\n/exit\nreplacement after close\n/draft cancel\n/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Could not save the unsent input draft"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("original composer could not be restored"),
        "{diagnostics}"
    );
    assert_eq!(
        diagnostics
            .matches("Editing recovered read-error-0: text updated")
            .count(),
        2,
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Cancelled editing recovered read-error-0"),
        "{diagnostics}"
    );
    assert!(provider.1.is_empty());
    assert_unreadable_cli_draft_unchanged(&fixture);
    assert_eq!(journal.recovered_inputs().unwrap(), original_recovered);
}

#[test]
fn interactive_cli_lists_skills_and_recovers_from_an_invalid_selection() {
    const TEST: &str = "interactive_cli_lists_skills_and_recovers_from_an_invalid_selection";
    if std::env::var("CODEPURSUIT_TEST_XDG_ISOLATED").as_deref() != Ok("yes") {
        let directory = TestDirectory::new("skill-input-xdg");
        let xdg = directory.path().join("xdg");
        std::fs::create_dir_all(&xdg).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([TEST, "--exact", "--nocapture"])
            .env("XDG_CONFIG_HOME", &xdg)
            .env("CODEPURSUIT_TEST_XDG_ISOLATED", "yes")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let mut fixture = runtime_fixture("skill-input", SessionApproval::Deny);
    let skill_dir = fixture._directory.path().join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    const SKILL: &str = "---\nname: review\ndescription: Review the current code.\n---\nRead files and report findings.\n";
    std::fs::write(skill_dir.join("SKILL.md"), SKILL).unwrap();
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "skill reviewed",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            b"/status\n/skills\n/skill missing inspect\n/skill review inspect the current code\n"
                .to_vec(),
        ),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Automatic rules and Skill metadata:"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Rule order: Personal baseline"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Skills (instruction_policy=disabled)"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("automatic loading: off"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("source: Workspace"), "{diagnostics}");
    assert!(
        diagnostics.contains("Review the current code."),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("session.skill_rejected"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains(".agents/skills/review/SKILL.md"),
        "{diagnostics}"
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("skill reviewed")
    );
    let users = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            codepursuit::ProductViewContent::User {
                text, attachments, ..
            } => Some((text, attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].0, "/skill review inspect the current code");
    assert_eq!(users[0].1.len(), 1);
    assert_eq!(users[0].1[0].size_bytes, SKILL.len() as u64);
}

#[test]
fn standalone_skill_commands_show_personal_and_workspace_sources_and_policy() {
    let directory = TestDirectory::new("personal-skill-list");
    let workspace = directory.path().join("workspace");
    let xdg = directory.path().join("xdg");
    let config_path = directory.path().join("config.json");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();

    let initialized = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["init", "--config"])
        .arg(&config_path)
        .arg("--workspace")
        .arg(&workspace)
        .args(["--provider", "deepseek", "--model", "fixture-model"])
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["instruction_policy"] = "personal".into();
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let personal_root = xdg.join("codepursuit");
    let personal_rules = personal_root.join("AGENTS.md");
    std::fs::create_dir_all(personal_root.join("skills/review")).unwrap();
    std::fs::write(&personal_rules, "Prefer concise local tests.\n").unwrap();
    std::fs::write(
        personal_root.join("skills/review/SKILL.md"),
        "---\nname: review\ndescription: Personal review workflow.\n---\nPERSONAL SKILL BODY\n",
    )
    .unwrap();
    std::fs::create_dir_all(personal_root.join("skills/personal-only")).unwrap();
    std::fs::write(
        personal_root.join("skills/personal-only/SKILL.md"),
        "---\nname: personal-only\ndescription: Personal only workflow.\n---\nPERSONAL ONLY BODY\n",
    )
    .unwrap();
    std::fs::create_dir_all(personal_root.join("skills/broken")).unwrap();
    std::fs::write(
        personal_root.join("skills/broken/SKILL.md"),
        "---\nname: broken\ndescription: Personal fallback must stay hidden.\n---\nPERSONAL FALLBACK BODY\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".agents/skills/review")).unwrap();
    std::fs::write(
        workspace.join(".agents/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Workspace review workflow.\n---\nWORKSPACE SKILL BODY\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".agents/skills/project-only")).unwrap();
    std::fs::write(
        workspace.join(".agents/skills/project-only/SKILL.md"),
        "---\nname: project-only\ndescription: Project only workflow.\n---\nPROJECT ONLY BODY\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".agents/skills/broken")).unwrap();
    std::fs::write(
        workspace.join(".agents/skills/broken/SKILL.md"),
        "not a valid Skill document\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".agents/skills/invalid-only")).unwrap();
    std::fs::write(
        workspace.join(".agents/skills/invalid-only/SKILL.md"),
        "also not a valid Skill document\n",
    )
    .unwrap();

    let listed = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["skills", "list", "--config"])
        .arg(&config_path)
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let listed_text = String::from_utf8(listed.stdout).unwrap();
    assert!(
        listed_text.contains("instruction_policy=personal"),
        "{listed_text}"
    );
    assert!(
        listed_text.contains("Personal Skills only under this policy"),
        "{listed_text}"
    );
    assert!(listed_text.contains("Personal"), "{listed_text}");
    assert!(listed_text.contains("personal-only"), "{listed_text}");
    assert!(!listed_text.contains("project-only"), "{listed_text}");
    assert!(listed_text.contains("automatic: enabled"), "{listed_text}");
    assert!(!listed_text.contains("Catalog issues:"), "{listed_text}");
    assert!(
        !listed_text.contains("PERSONAL SKILL BODY"),
        "{listed_text}"
    );

    let listed_json = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["skills", "list", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        listed_json.status.success(),
        "{}",
        String::from_utf8_lossy(&listed_json.stderr)
    );
    let listed_json: serde_json::Value = serde_json::from_slice(&listed_json.stdout).unwrap();
    assert_eq!(listed_json["instruction_policy"], "personal");
    assert_eq!(
        listed_json["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skill| skill["name"] == "personal-only")
            .unwrap()["automatic_enabled"],
        true
    );
    assert!(
        !listed_json["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill["name"] == "project-only")
    );
    assert!(
        listed_json["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|skill| skill["source"] == "personal")
    );

    let shown = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["skills", "show", "--config"])
        .arg(&config_path)
        .args(["--json", "review"])
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["descriptor"]["source"], "personal");
    assert!(
        shown["text"]
            .as_str()
            .unwrap()
            .contains("PERSONAL SKILL BODY")
    );
    assert!(
        !shown["text"]
            .as_str()
            .unwrap()
            .contains("WORKSPACE SKILL BODY")
    );

    config["instruction_policy"] = "disabled".into();
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let disabled_list = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["skills", "list", "--config"])
        .arg(&config_path)
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        disabled_list.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled_list.stderr)
    );
    let disabled_list = String::from_utf8(disabled_list.stdout).unwrap();
    assert!(
        disabled_list.contains("instruction_policy=disabled"),
        "{disabled_list}"
    );
    assert!(disabled_list.contains("project-only"), "{disabled_list}");
    assert!(
        disabled_list.contains("Workspace Skills take priority"),
        "{disabled_list}"
    );
    assert!(
        disabled_list.contains("automatic: disabled by instruction_policy"),
        "{disabled_list}"
    );
    assert!(
        disabled_list.contains("Invalid Workspace definitions"),
        "{disabled_list}"
    );
    assert!(disabled_list.contains("broken:"), "{disabled_list}");
    assert!(disabled_list.contains("invalid-only:"), "{disabled_list}");

    let disabled_show = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["skills", "show", "--config"])
        .arg(&config_path)
        .args(["--json", "review"])
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        disabled_show.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled_show.stderr)
    );
    let disabled_show: serde_json::Value = serde_json::from_slice(&disabled_show.stdout).unwrap();
    assert_eq!(disabled_show["descriptor"]["source"], "workspace");
    assert!(
        disabled_show["text"]
            .as_str()
            .unwrap()
            .contains("WORKSPACE SKILL BODY")
    );

    config["instruction_policy"] = "agents".into();
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let agents_list = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["skills", "list", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        agents_list.status.success(),
        "{}",
        String::from_utf8_lossy(&agents_list.stderr)
    );
    let agents_list: serde_json::Value = serde_json::from_slice(&agents_list.stdout).unwrap();
    assert_eq!(agents_list["instruction_policy"], "agents");
    assert!(
        agents_list["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|skill| skill["automatic_enabled"].as_bool().unwrap_or(false))
    );

    let config_status = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["config", "show", "--config"])
        .arg(&config_path)
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(config_status.status.success());
    let config_status = String::from_utf8(config_status.stdout).unwrap();
    assert!(
        config_status.contains("Rule and Skill loading status:"),
        "{config_status}"
    );
    assert!(
        config_status.contains("Personal AGENTS.md"),
        "{config_status}"
    );
    assert!(
        config_status.contains(&personal_rules.display().to_string()),
        "{config_status}"
    );
}

#[test]
fn interactive_cli_attaches_paths_before_sending_and_renders_metadata() {
    let mut fixture = runtime_fixture("attachments", SessionApproval::Deny);
    let external_directory = TestDirectory::new("attachments-external");
    let external_file = external_directory.path().join("external attachment.txt");
    std::fs::write(&external_file, "attachment text\n").unwrap();
    let external_path = external_file.to_str().unwrap();
    let selected_path = if std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap()
        .to_lowercase()
        .contains("microsoft")
    {
        let translated = Command::new("wslpath")
            .args(["-w", external_path])
            .output()
            .unwrap();
        assert!(translated.status.success());
        String::from_utf8(translated.stdout)
            .unwrap()
            .trim_end_matches('\n')
            .to_owned()
    } else {
        external_path.to_owned()
    };
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "attachment received",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            format!("/attach ../outside\n/attach '{external_path}\n/attach '{selected_path}'\n/attach\nread this\n")
                .into_bytes(),
        ),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("cli.invalid_attachment_path"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Attachments in draft:"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains(external_path), "{diagnostics}");
    assert!(
        diagnostics.contains(&format!("attachment: {external_path} · text/plain ·")),
        "{diagnostics}"
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("attachment received")
    );
    let user = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .find_map(|item| match item.content {
            codepursuit::ProductViewContent::User { attachments, .. } => Some(attachments),
            _ => None,
        })
        .expect("the submitted prompt is a durable User item");
    assert_eq!(user.len(), 1);
    assert_eq!(user[0].path, external_path);
    assert_eq!(user[0].media_type, "text/plain");
    assert_eq!(user[0].size_bytes, 16);
    assert_eq!(user[0].digest_sha256.len(), 64);
}

#[test]
fn human_and_json_run_render_the_same_durable_assistant_view() {
    let mut human = runtime_fixture("human", SessionApproval::Deny);
    let attempt_id = attempt(&human.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "finished from fixture",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut human.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("finish it"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "finished from fixture\n"
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("You > finish it")
    );

    let mut json = runtime_fixture("json", SessionApproval::Deny);
    let attempt_id = attempt(&json.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "finished from fixture",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut json.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("finish it"), false, true, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(diagnostics.is_empty());
    let view: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(view["schema_version"], 2);
    assert_eq!(view["runtime"]["turn"]["state"], "committed");
    assert!(view["items"].as_array().unwrap().iter().any(|item| {
        item["content"]["kind"] == "assistant"
            && item["content"]["value"]["text"] == "finished from fixture"
    }));
}

#[test]
fn human_cli_makes_control_bytes_visible_while_json_keeps_raw_text() {
    const USER_TEXT: &str = "user \x1b[31mred\rinjected\nnext\tcolumn";
    const ASSISTANT_TEXT: &str = "assistant \x1b[32mgreen\rinjected\nnext\tcolumn";

    let mut human = runtime_fixture("control-text-human", SessionApproval::Deny);
    let attempt_id = attempt(&human.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        ASSISTANT_TEXT,
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut human.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some(USER_TEXT), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let output = String::from_utf8(output).unwrap();
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(output.contains("assistant \\u{001B}[32mgreen\\rinjected\nnext\tcolumn\n"));
    assert!(diagnostics.contains("You > user \\u{001B}[31mred\\rinjected\nnext\tcolumn\n"));
    assert!(!output.contains('\x1b'));
    assert!(!output.contains('\r'));
    assert!(!diagnostics.contains('\x1b'));
    assert!(!diagnostics.contains('\r'));

    let mut json = runtime_fixture("control-text-json", SessionApproval::Deny);
    let attempt_id = attempt(&json.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        ASSISTANT_TEXT,
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut json.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some(USER_TEXT), false, true, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(diagnostics.is_empty());
    let view: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert!(view["items"].as_array().unwrap().iter().any(|item| {
        item["content"]["kind"] == "user" && item["content"]["value"]["text"] == USER_TEXT
    }));
    assert!(view["items"].as_array().unwrap().iter().any(|item| {
        item["content"]["kind"] == "assistant" && item["content"]["value"]["text"] == ASSISTANT_TEXT
    }));
}

fn render_coding_tool(
    label: &str,
    operation: &str,
    arguments: &str,
) -> Option<(String, serde_json::Value)> {
    let mut fixture = coding_runtime_fixture(label)?;
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new(format!("{label}-tool")).unwrap();
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(&first_attempt, &tool_call_id, operation, arguments),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "tool complete",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("run the tool"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    Some((
        String::from_utf8(diagnostics).unwrap(),
        serde_json::to_value(fixture.runtime.product_view()).unwrap(),
    ))
}

#[test]
fn human_cli_labels_root_workspace_list_without_its_scope_resource() {
    let mut fixture = runtime_fixture("root-list-label", SessionApproval::AllowOnce);
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new("root-list-label-tool").unwrap();
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            WORKSPACE_LIST_OPERATION,
            r#"{"schema_version":1,"path":null}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "listed the workspace",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("list the workspace"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("[ok] List · ."), "{diagnostics}");
    assert!(!diagnostics.contains("workspace:.:list"), "{diagnostics}");
}

#[test]
fn human_cli_keeps_verification_output_concise_and_shows_failure_diagnostics() {
    let Some((passed, json_view)) = render_coding_tool(
        "verification-pass",
        VERIFICATION_RUN_OPERATION,
        r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
    ) else {
        return;
    };
    assert!(passed.contains("[ok] Verify · /bin/true"));
    assert!(passed.contains("verification conclusion: passed"));
    for detail in [
        "command argv:",
        "cwd:",
        "timeout_ms:",
        "basis:",
        "exit_code:",
        "execution:",
        "mutation coverage:",
        "historical command conclusion",
    ] {
        assert!(
            !passed.contains(detail),
            "unexpected routine detail {detail:?}: {passed}"
        );
    }
    assert!(json_view.get("verifications").is_none());
    assert!(json_view["items"].as_array().unwrap().iter().any(|item| {
        item["content"]["kind"] == "tool"
            && item["content"]["value"]["operation"] == VERIFICATION_RUN_OPERATION
    }));

    let Some((failed, _)) = render_coding_tool(
        "verification-fail",
        VERIFICATION_RUN_OPERATION,
        r#"{"schema_version":1,"argv":["/bin/sh","-c","i=0; while [ $i -lt 1000 ]; do echo filler >&2; i=$((i+1)); done; echo 'diagnostic detail: value 41 differs from 42' >&2; echo 'context: row 7' >&2; echo 'Ran 23 tests' >&2; echo >&2; echo 'FAILED (failures=1)' >&2; exit 1"],"cwd":null,"timeout_ms":2000}"#,
    ) else {
        return;
    };
    assert!(failed.contains("[failed] Verify"), "{failed}");
    assert!(
        failed.contains("verification conclusion: failed (exit 1)"),
        "{failed}"
    );
    assert!(
        failed.contains("stderr: diagnostic detail: value 41 differs from 42"),
        "{failed}"
    );
    assert!(failed.contains("stderr: …"), "{failed}");
    assert!(!failed.contains("basis:"), "{failed}");

    let Some((process, _)) = render_coding_tool(
        "ordinary-process",
        PROCESS_RUN_OPERATION,
        r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
    ) else {
        return;
    };
    assert!(process.contains("[ok] Run · /bin/true"));
    assert!(!process.contains("verification conclusion"));
    assert!(!process.contains("historical command conclusion"));
}

struct ChangesInput {
    input: Cursor<Vec<u8>>,
    displayed: std::sync::mpsc::Receiver<()>,
}

impl Read for ChangesInput {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.input.read(buffer)?;
        if read == 0 {
            self.displayed
                .recv_timeout(Duration::from_secs(10))
                .expect("change output must be displayed before closing the terminal input");
        }
        Ok(read)
    }
}

struct ChangesDiagnostics {
    bytes: Vec<u8>,
    displayed: Option<std::sync::mpsc::Sender<()>>,
}

impl Write for ChangesDiagnostics {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self
            .bytes
            .windows(b"Omitted bytes: 0\n".len())
            .any(|text| text == b"Omitted bytes: 0\n")
            && let Some(displayed) = self.displayed.take()
        {
            displayed.send(()).unwrap();
        }
        Ok(())
    }
}

#[test]
fn interactive_changes_reads_real_scope_and_historical_verification_without_a_new_turn() {
    let Some(mut fixture) = coding_runtime_fixture("changes-interactive") else {
        return;
    };
    let root = fixture._directory.path();
    std::fs::write(root.join("note.txt"), "base\n").unwrap();
    let git = |arguments: &[&str]| {
        let status = Command::new("/usr/bin/git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "--literal-pathspecs",
                "-c",
                "user.name=CodePursuit Tests",
                "-c",
                "user.email=tests@localhost",
            ])
            .args(arguments)
            .status()
            .unwrap();
        assert!(status.success(), "git command failed: {arguments:?}");
    };
    git(&["init", "--quiet"]);
    git(&["add", "note.txt"]);
    git(&["commit", "--quiet", "-m", "base"]);

    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new("changes-verification-call").unwrap();
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            VERIFICATION_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "verification complete",
        ),
    ]);
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(Some("run verification"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);

    std::fs::write(root.join("note.txt"), "working\n").unwrap();
    let before_cursor = fixture.runtime.cursor();
    let before_revision = fixture.runtime.projection().revision();
    let before_items = fixture.runtime.product_view().items;
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let (displayed_sender, displayed_receiver) = std::sync::mpsc::channel();
    let mut diagnostics = ChangesDiagnostics {
        bytes: Vec::new(),
        displayed: Some(displayed_sender),
    };
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        std::io::BufReader::new(ChangesInput {
            input: Cursor::new(b"/changes --path note.txt\n".to_vec()),
            displayed: displayed_receiver,
        }),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert_eq!(fixture.runtime.cursor(), before_cursor);
    assert_eq!(fixture.runtime.projection().revision(), before_revision);
    assert_eq!(fixture.runtime.product_view().items, before_items);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(
        diagnostics.contains("Scope: worktree (unstaged + untracked)"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("M\tnote.txt"), "{diagnostics}");
    assert!(diagnostics.contains("Path: note.txt"), "{diagnostics}");
    assert!(diagnostics.contains("-base\n+working"), "{diagnostics}");
    assert!(
        diagnostics.contains("Verification history:"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("passed · /bin/true · exit 0"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Recorded results; rerun checks after editing files."),
        "{diagnostics}"
    );
    let after_patch = diagnostics.split_once("Omitted bytes: 0\n").unwrap().1;
    assert!(
        after_patch.contains("You > "),
        "the input prompt must return after the background report: {diagnostics}"
    );
}

#[test]
fn interactive_managed_history_reads_all_records_for_a_deleted_path_without_a_new_turn() {
    let Some(mut fixture) = coding_runtime_fixture("changes-managed-history") else {
        return;
    };
    let path = "history.txt";
    std::fs::write(
        fixture._directory.path().join("move-source.txt"),
        "preserved by move\n",
    )
    .unwrap();
    let mut exchanges = Vec::new();
    for index in 1..=25 {
        let attempt_id = attempt(&fixture.session_id, index);
        let tool_call_id = ToolCallId::new(format!("history-write-{index}")).unwrap();
        let (operation, arguments) = if index == 1 {
            (
                codepursuit::WORKSPACE_WRITE_OPERATION,
                serde_json::json!({
                    "schema_version": 1,
                    "path": path,
                    "content": format!("version {index:02}\n"),
                })
                .to_string(),
            )
        } else {
            (
                codepursuit::WORKSPACE_PATCH_OPERATION,
                serde_json::json!({
                    "schema_version": 1,
                    "path": path,
                    "edits": [{
                        "old_text": format!("version {:02}\n", index - 1),
                        "new_text": format!("version {index:02}\n"),
                    }],
                })
                .to_string(),
            )
        };
        if index == 1 {
            exchanges.push(tool_exchange(
                &attempt_id,
                &tool_call_id,
                operation,
                &arguments,
            ));
        } else {
            exchanges.push(tool_exchange_for(
                FixtureProviderRequest::Continue {
                    attempt_id: attempt_id.clone(),
                },
                &attempt_id,
                &tool_call_id,
                operation,
                &arguments,
            ));
        }
    }
    let workspace = ManagedWorkspace::open(
        fixture._directory.path(),
        WorkspaceId::new("cli-changes-managed-history-workspace").unwrap(),
    )
    .unwrap();
    let source = codepursuit_core::WorkspaceRelativePathV1::new("move-source.txt").unwrap();
    let version = match workspace.inspect_expected_base(&source).unwrap() {
        codepursuit_core::ExpectedWorkspaceBaseV1::Existing { identity, content } => {
            codepursuit_platform::WorkspaceLineWindow::read_version_for_snapshot(
                workspace.binding(),
                &source,
                &identity,
                content.digest(),
            )
        }
        codepursuit_core::ExpectedWorkspaceBaseV1::Absent => panic!("fixture source exists"),
    };
    drop(workspace);
    let move_attempt = attempt(&fixture.session_id, 26);
    let move_call = ToolCallId::new("history-move-source").unwrap();
    let move_arguments = serde_json::json!({
        "schema_version": 1,
        "source": "move-source.txt",
        "destination": "move-destination.txt",
        "read_version": version,
    })
    .to_string();
    exchanges.push(tool_exchange_for(
        FixtureProviderRequest::Continue {
            attempt_id: move_attempt.clone(),
        },
        &move_attempt,
        &move_call,
        codepursuit::WORKSPACE_MOVE_OPERATION,
        &move_arguments,
    ));
    let final_attempt = attempt(&fixture.session_id, 27);
    exchanges.push(final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: final_attempt.clone(),
        },
        &final_attempt,
        "recorded all managed edits",
    ));
    let mut provider = CliFixtureProvider::new(exchanges);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("write this file 25 times"), false, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(fixture.runtime.projection().managed_mutations().len(), 26);

    std::fs::remove_file(fixture._directory.path().join(path)).unwrap();
    let before_cursor = fixture.runtime.cursor();
    let before_revision = fixture.runtime.projection().revision();
    let before_items = fixture.runtime.product_view().items;
    let requests_before = provider.1.len();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/changes --history --path history.txt\n/exit\n".to_vec()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );

    assert_eq!(fixture.runtime.cursor(), before_cursor);
    assert_eq!(fixture.runtime.projection().revision(), before_revision);
    assert_eq!(fixture.runtime.product_view().items, before_items);
    assert_eq!(provider.1.len(), requests_before);
    assert!(!fixture._directory.path().join(path).exists());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("Record 1/25 · create history.txt"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Record 25/25 · replace history.txt"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("+version 25"), "{diagnostics}");
    assert!(diagnostics.contains("status: finalized"), "{diagnostics}");
    assert!(
        diagnostics
            .contains("Verification history (recorded results; rerun checks after editing files):"),
        "{diagnostics}"
    );

    let database_path = fixture._directory.path().join("runtime.db");
    let config_path = fixture._directory.path().join("history-config.json");
    std::fs::write(
        &config_path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 2,
            "database_path": database_path,
            "workspace_root": fixture._directory.path().join("missing-workspace"),
            "session_id": fixture.session_id,
            "workspace_id": "cli-changes-managed-history-workspace",
            "provider": {
                "kind": "openai",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "binary-read-destination-v1",
                "account_profile": "binary-read-profile",
                "api_revision": "2026-08-24",
                "model": "binary-read-model",
                "transport_options_fingerprint": "binary-read-transport-v1",
                "credential_env": "CODEPURSUIT_HISTORY_TEST_CREDENTIAL_MUST_NOT_BE_READ"
            },
            "builtin_policy": "read_only",
            "approval_policy": "deny",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        }))
        .unwrap(),
    )
    .unwrap();
    drop(fixture.runtime);
    let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["changes", "--config"])
        .arg(&config_path)
        .args(["--history", "--path", "move-destination.txt", "--json"])
        .env_remove("CODEPURSUIT_HISTORY_TEST_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "standalone history command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        [
            "managed_history",
            "path",
            "session_id",
            "verifications",
            "workspace_id",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    assert_eq!(json["path"], "move-destination.txt");
    assert_eq!(json["session_id"], fixture.session_id.as_str());
    assert_eq!(
        json["workspace_id"],
        "cli-changes-managed-history-workspace"
    );
    assert!(json["verifications"].as_array().unwrap().is_empty());
    let history = json["managed_history"].as_array().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0]["workspace_id"],
        "cli-changes-managed-history-workspace"
    );
    assert_eq!(history[0]["path"], "move-source.txt");
    assert_eq!(history[0]["destination"], "move-destination.txt");
    assert_eq!(history[0]["operation"], "move");
    assert_eq!(history[0]["status"], "finalized");
    assert_eq!(
        history[0]["patch"]["text"],
        "atomic rename; file content and mode are preserved\n"
    );
}

#[test]
fn one_turn_slash_prompt_is_sent_to_the_model_instead_of_parsed_as_a_repl_command() {
    let mut fixture = runtime_fixture("slash-prompt", SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "slash prompt received",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let mut cli_options = options(Some("/help"), true, false, false);
    // Exercise the Prompt source offline while carrying a synthetic echo flag;
    // CliInput::Prompt was not typed through terminal line editing.
    cli_options.input_echoes_to_diagnostics = true;

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        cli_options,
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("slash prompt received")
    );
    assert!(fixture.runtime.product_view().items.iter().any(|item| {
        matches!(
            &item.content,
            codepursuit::ProductViewContent::User { text, .. } if text == "/help"
        )
    }));
}

#[test]
fn repl_status_is_observable_and_eof_reports_a_pending_user_action() {
    let mut status = runtime_fixture("status", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut status.runtime,
        &mut provider,
        Cursor::new(b"/status\n/exit\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("[session] revision=0 cursor=0 turn=idle")
    );

    let mut pending = runtime_fixture("question-eof", SessionApproval::Deny);
    let first_attempt = attempt(&pending.session_id, 1);
    let tool_call_id = ToolCallId::new("question-eof-call").unwrap();
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        codepursuit::USER_ASK_OPERATION,
        r#"{"schema_version":1,"question":"Continue?"}"#,
    )]);
    let seed_exit = serve_cli(
        &mut pending.runtime,
        &mut seed_provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(Some("question-eof input"), false, false, false),
    )
    .unwrap();
    assert_eq!(seed_exit, RunExit::ActionRequired);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut pending.runtime,
        &mut provider,
        Cursor::new(b"/tools\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Agent asks: Continue?"));
    assert!(diagnostics.contains("Current Turn Tools:"));
    assert!(diagnostics.contains("[question] Question"));
    assert!(diagnostics.contains("cli.action_required"));
}

#[test]
fn repl_ignored_lines_restore_the_user_prompt() {
    let mut fixture = runtime_fixture("prompt-after-ignore", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/help\n\n/not-a-command\n/exit\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Commands: /new  /rename [NAME | --clear]  /resume [SESSION_ID]"));
    assert!(diagnostics.contains("/compact [focus]"));
    assert!(diagnostics.contains("cli.unknown_command"));
    assert_eq!(diagnostics.matches("You > ").count(), 4);
}

#[test]
fn repl_status_renders_once_without_sticking_to_following_input() {
    let mut fixture = runtime_fixture("status-once", SessionApproval::Deny);
    let mut provider = CliFixtureProvider::new(Vec::new());
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/status\n\n/exit\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(diagnostics.matches("[session] revision=").count(), 1);
    assert_eq!(diagnostics.matches("You > ").count(), 3);
}

struct EchoingDiagnostics {
    bytes: Vec<u8>,
    line: Option<&'static str>,
}

impl EchoingDiagnostics {
    fn with_line(line: &'static str) -> Self {
        Self {
            bytes: Vec::new(),
            line: Some(line),
        }
    }
}

impl Write for EchoingDiagnostics {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        if self.line.is_some() && self.bytes.ends_with(b"You > ") {
            let line = self.line.take().unwrap();
            self.bytes.extend_from_slice(line.as_bytes());
            self.bytes.push(b'\n');
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn repl_does_not_repeat_directly_echoed_user_body_and_keeps_attachment_metadata() {
    let mut fixture = runtime_fixture("tty-echo-user-body", SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let second_attempt_id = attempt(&fixture.session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![
        final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            &attempt_id,
            "done once",
        ),
        final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: second_attempt_id.clone(),
            },
            &second_attempt_id,
            "done twice",
        ),
    ]);
    let mut output = Vec::new();
    // Models the terminal driver appending typed input after the CLI prompt.
    let mut diagnostics = EchoingDiagnostics::with_line("natural task");
    let mut cli_options = options(None, true, false, false);
    cli_options.input_echoes_to_diagnostics = true;
    cli_options.attachments = vec![InputAttachmentPath::new("note.txt").unwrap()];

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"natural task\n".to_vec()),
        &mut output,
        &mut diagnostics,
        cli_options,
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    let diagnostics = String::from_utf8(diagnostics.bytes).unwrap();
    assert_eq!(
        diagnostics
            .lines()
            .filter(|line| *line == "You > natural task")
            .count(),
        1,
        "the terminal's accepted line should not be printed again by ProductView rendering: {diagnostics:?}"
    );
    assert!(diagnostics.contains("  attachment: note.txt"));
    assert_eq!(
        fixture
            .runtime
            .product_view()
            .items
            .iter()
            .filter(|item| matches!(item.content, codepursuit::ProductViewContent::User { .. }))
            .count(),
        1
    );

    let mut reopened_diagnostics = Vec::new();
    let mut reopened_options = options(None, true, false, false);
    reopened_options.attachments = vec![InputAttachmentPath::new("note.txt").unwrap()];
    let reopened_exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"natural task\n".to_vec()),
        &mut Vec::new(),
        &mut reopened_diagnostics,
        reopened_options,
    )
    .unwrap();
    assert_eq!(reopened_exit, RunExit::Success);
    let reopened_diagnostics = String::from_utf8(reopened_diagnostics).unwrap();
    assert_eq!(
        reopened_diagnostics.matches("natural task").count(),
        2,
        "history and an identical new task from a non-echo source should each be visible once: {reopened_diagnostics:?}"
    );
    assert_eq!(
        reopened_diagnostics
            .matches("  attachment: note.txt")
            .count(),
        2
    );
    let users = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            codepursuit::ProductViewContent::User { text, .. } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(users, ["natural task", "natural task"]);
}

#[test]
fn interactive_cli_streams_live_text_once_and_keeps_failed_output_visible() {
    let mut fixture = runtime_fixture("live-activity", SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let (first_flush_ack, first_signal_ack) = mpsc::sync_channel(0);
    let mut provider = LiveCliFixtureProvider {
        inner: FixtureProvider::new(vec![final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            &attempt_id,
            "durable answer",
        )]),
        signals: vec![
            ProviderLiveSignal::new(
                attempt_id.clone(),
                "durable".to_owned(),
                String::new(),
                Vec::new(),
            ),
            ProviderLiveSignal::new(
                attempt_id,
                "durable answer".to_owned(),
                String::new(),
                Vec::new(),
            ),
        ],
        first_signal_ack: Some(first_signal_ack),
    };
    let mut output = FirstOutputWriter::new(first_flush_ack);
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"work slowly\n".to_vec()),
        &mut output,
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();

    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(
        String::from_utf8(output.bytes).unwrap(),
        "Agent > durable answer\n"
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(diagnostics.matches("Working").count(), 1, "{diagnostics}");
    assert!(!diagnostics.contains("Working ·"), "{diagnostics}");
    assert!(!diagnostics.contains("responding"), "{diagnostics}");

    let mut failed = runtime_fixture("live-incomplete", SessionApproval::Deny);
    let failed_attempt = attempt(&failed.session_id, 1);
    let mut failed_provider = LiveCliFixtureProvider {
        inner: FixtureProvider::new(vec![FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: failed_attempt.clone(),
            },
            events: vec![
                FixtureProviderEvent::TransportEnded {
                    attempt_id: failed_attempt.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: failed_attempt.clone(),
                    terminal: ProviderTerminal::incomplete("output limit").unwrap(),
                },
            ],
        }]),
        signals: vec![ProviderLiveSignal::new(
            failed_attempt,
            "unfinished answer".to_owned(),
            String::new(),
            Vec::new(),
        )],
        first_signal_ack: None,
    };
    let mut failed_output = Vec::new();
    let mut failed_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut failed.runtime,
            &mut failed_provider,
            Cursor::new(b"work until the limit\n".to_vec()),
            &mut failed_output,
            &mut failed_diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Failed
    );
    assert_eq!(
        String::from_utf8(failed_output).unwrap(),
        "Agent > unfinished answer\n[unfinished; not saved]\n"
    );
    let failed_diagnostics = String::from_utf8(failed_diagnostics).unwrap();
    assert!(failed_diagnostics.contains("cause=incomplete: output limit"));
}

#[test]
fn single_turn_human_cli_emits_only_the_committed_final_answer() {
    let mut fixture = runtime_fixture("noninteractive-final-only", SessionApproval::Deny);
    let first_attempt = attempt(&fixture.session_id, 1);
    let final_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new("noninteractive-final-tool").unwrap();
    let mut provider = LiveCliFixtureProvider {
        inner: FixtureProvider::new(vec![
            tool_exchange_with_assistant(
                &first_attempt,
                "accepted intermediate",
                &tool_call_id,
                codepursuit::WORKSPACE_READ_OPERATION,
                r#"{"schema_version":1,"path":"note.txt"}"#,
            ),
            final_exchange(
                FixtureProviderRequest::Continue {
                    attempt_id: final_attempt.clone(),
                },
                &final_attempt,
                "committed final answer",
            ),
        ]),
        signals: vec![ProviderLiveSignal::new(
            first_attempt,
            "interim provider text".to_owned(),
            String::new(),
            Vec::new(),
        )],
        first_signal_ack: None,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("read then answer"), true, false, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "committed final answer\n"
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Working"), "{diagnostics}");
    assert!(diagnostics.contains("Read · note.txt"), "{diagnostics}");
    assert!(
        diagnostics.contains("accepted intermediate"),
        "{diagnostics}"
    );
    assert!(
        !diagnostics.contains("committed final answer"),
        "{diagnostics}"
    );
    assert!(
        !diagnostics.contains("interim provider text"),
        "{diagnostics}"
    );
}

#[test]
fn single_turn_human_cli_routes_only_explicit_commentary_to_diagnostics() {
    const FIRST: &str = "Checking the test report.";
    const ANSWER: &str = r#"{"status":"pass","failed":0}"#;
    for commentary in [true, false] {
        for json in [false, true] {
            let mut fixture = runtime_fixture("same-attempt-commentary", SessionApproval::Deny);
            let attempt_id = attempt(&fixture.session_id, 1);
            let first = AssistantItemId::new("first").unwrap();
            let answer = AssistantItemId::new("answer").unwrap();
            let mut events = Vec::new();
            for (id, text) in [(&first, FIRST), (&answer, ANSWER)] {
                events.extend([
                    FixtureProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: id.clone(),
                    },
                    FixtureProviderEvent::AssistantTextDelta {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: id.clone(),
                        fragment: text.to_owned(),
                    },
                ]);
            }
            events.extend([
                if commentary {
                    FixtureProviderEvent::AssistantCommentaryFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: first.clone(),
                    }
                } else {
                    FixtureProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: first.clone(),
                    }
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: answer.clone(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: vec![first, answer],
                    tool_call_ids: Vec::new(),
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::completed(),
                },
            ]);
            let mut provider = CliFixtureProvider::new(vec![FixtureProviderExchange {
                expected_request: FixtureProviderRequest::Start { attempt_id },
                events,
            }]);
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let exit = serve_cli(
                &mut fixture.runtime,
                &mut provider,
                Cursor::new(Vec::<u8>::new()),
                &mut output,
                &mut diagnostics,
                options(Some("report test results"), false, json, false),
            )
            .unwrap();
            assert_eq!(exit, RunExit::Success);
            if json {
                assert!(diagnostics.is_empty());
                let view: serde_json::Value = serde_json::from_slice(&output).unwrap();
                let messages = view["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| &item["content"])
                    .filter(|content| content["kind"] == "assistant")
                    .map(|content| content["value"]["text"].as_str().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(messages, [FIRST, ANSWER]);
            } else {
                let expected = if commentary {
                    format!("{ANSWER}\n")
                } else {
                    format!("{FIRST}\n{ANSWER}\n")
                };
                assert_eq!(String::from_utf8(output).unwrap(), expected);
                let diagnostics = String::from_utf8(diagnostics).unwrap();
                assert_eq!(
                    diagnostics.matches(FIRST).count(),
                    usize::from(commentary),
                    "{diagnostics}"
                );
                assert!(!diagnostics.contains(ANSWER), "{diagnostics}");
            }
        }
    }
}

#[test]
fn single_turn_human_cli_does_not_emit_preview_after_failure() {
    let mut fixture = runtime_fixture("single-turn-live-failure", SessionApproval::Deny);
    let failed_attempt = attempt(&fixture.session_id, 1);
    let mut provider = LiveCliFixtureProvider {
        inner: FixtureProvider::new(vec![FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: failed_attempt.clone(),
            },
            events: vec![
                FixtureProviderEvent::TransportEnded {
                    attempt_id: failed_attempt.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: failed_attempt.clone(),
                    terminal: ProviderTerminal::incomplete("output limit").unwrap(),
                },
            ],
        }]),
        signals: vec![ProviderLiveSignal::new(
            failed_attempt,
            "unfinished answer".to_owned(),
            String::new(),
            Vec::new(),
        )],
        first_signal_ack: None,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("work until the limit"), true, false, false),
        )
        .unwrap(),
        RunExit::Failed
    );
    assert!(output.is_empty(), "{}", String::from_utf8_lossy(&output));
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("cause=incomplete: output limit"));
    assert!(!diagnostics.contains("[unfinished; not saved]"));
    assert!(!diagnostics.contains("unfinished answer"));
}

#[test]
fn json_cli_keeps_live_activity_out_of_the_canonical_json_stream() {
    let mut fixture = runtime_fixture("json-live-activity", SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = LiveCliFixtureProvider {
        inner: FixtureProvider::new(vec![final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            &attempt_id,
            "json answer",
        )]),
        signals: vec![ProviderLiveSignal::new(
            attempt_id,
            "uncommitted json answer".to_owned(),
            String::new(),
            Vec::new(),
        )],
        first_signal_ack: None,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("work slowly"), false, true, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Success);
    assert!(diagnostics.is_empty());
    let view: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert!(view["items"].as_array().unwrap().iter().any(|item| {
        item["content"]["kind"] == "assistant" && item["content"]["value"]["text"] == "json answer"
    }));
    assert!(
        !output
            .windows("uncommitted json answer".len())
            .any(|window| { window == b"uncommitted json answer" })
    );
}

#[test]
fn human_cli_keeps_committed_process_output_after_live_activity() {
    let Some((diagnostics, _)) = render_coding_tool(
        "process-live-activity",
        PROCESS_RUN_OPERATION,
        r#"{"schema_version":1,"argv":["/bin/printf","live process output"],"cwd":null,"timeout_ms":2000}"#,
    ) else {
        return;
    };

    assert!(
        diagnostics.contains(r#"[ok] Run · /bin/printf "live process output""#),
        "{diagnostics}"
    );
    assert!(
        !diagnostics.contains("stdout:"),
        "successful process output stays collapsed: {diagnostics}"
    );
    assert!(diagnostics.contains("exit 0"), "{diagnostics}");
}

#[test]
fn human_cli_keeps_successful_process_status_compact_and_inspects_output_on_demand() {
    let Some(mut fixture) = coding_runtime_fixture("process-tools") else {
        return;
    };
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new("process-tools-tool").unwrap();
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/sh","-c","printf 'line-01\nline-02\nline-03\nline-04\nline-05\nline-06\nline-07\nline-08\nline-09\nline-10\nline-11\nline-12\n'; printf '%6000s' ''; printf '%s%b' middle- 'diagnostic\\033[31m\\n'; printf '%6000s' ''"],"cwd":null,"timeout_ms":2000}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "tool complete",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("run process"), false, false, false),
        )
        .unwrap(),
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains(r#"[ok] Run · /bin/sh -c "printf 'line-01\nline-02\n"#),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("exit 0"), "{diagnostics}");
    assert!(
        !diagnostics.contains("stdout:"),
        "successful process output should remain collapsed: {diagnostics}"
    );
    let before_revision = fixture.runtime.projection().revision();
    let before_cursor = fixture.runtime.cursor();
    let before_ledger_entries = fixture.runtime.product_view().ledger_entries;
    let turn_id = fixture
        .runtime
        .projection()
        .current_turn()
        .unwrap()
        .id()
        .clone();

    let mut inspect_provider = CliFixtureProvider::new(Vec::new());
    let mut inspect_output = Vec::new();
    let mut inspect_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut inspect_provider,
            Cursor::new(b"/tools\n/tools 1\n/tools 1 stdout 6080\n/exit\n".to_vec()),
            &mut inspect_output,
            &mut inspect_diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let inspect_diagnostics = String::from_utf8(inspect_diagnostics).unwrap();
    assert!(
        inspect_diagnostics.contains("Current Turn Tools:"),
        "{inspect_diagnostics}"
    );
    assert!(
        inspect_diagnostics.contains(&format!("turn: {}", turn_id.as_str())),
        "{inspect_diagnostics}"
    );
    assert!(
        inspect_diagnostics.contains(r#"1. [ok] Run · /bin/sh -c "printf 'line-01\nline-02\n"#),
        "{inspect_diagnostics}"
    );
    assert!(
        inspect_diagnostics.contains("Tool 1 details:"),
        "{inspect_diagnostics}"
    );
    assert!(
        inspect_diagnostics.contains("stdout: line-01"),
        "{inspect_diagnostics}"
    );
    assert!(
        inspect_diagnostics.contains("stdout: line-12"),
        "{inspect_diagnostics}"
    );
    assert!(
        inspect_diagnostics.contains("middle-diagnostic\\u{001B}[31m"),
        "the retained page must include the middle diagnostic and escape controls: {inspect_diagnostics}"
    );
    assert!(!inspect_diagnostics.contains('\u{001b}'));
    assert!(inspect_diagnostics.contains("Next: /tools 1 stdout 10176"));
    assert!(inspect_diagnostics.contains("bytes not shown; retained output available"));
    assert!(!inspect_diagnostics.contains("bytes not captured"));
    assert_eq!(fixture.runtime.projection().revision(), before_revision);
    assert_eq!(fixture.runtime.cursor(), before_cursor);
    assert_eq!(
        fixture.runtime.product_view().ledger_entries,
        before_ledger_entries
    );
}

#[test]
fn human_cli_compacts_same_turn_plan_progress_and_keeps_full_tool_details_available() {
    const STEPS: [&str; 5] = [
        "Inspect the existing bookmark library",
        "Implement tag filtering",
        "Add focused regression tests",
        "Update the README",
        "Run the test suite",
    ];
    fn plan_arguments(statuses: [&str; 5]) -> String {
        serde_json::json!({
            "schema_version": 1,
            "explanation": "Track the implementation",
            "steps": STEPS
                .iter()
                .zip(statuses)
                .map(|(description, status)| {
                    serde_json::json!({
                        "description": description,
                        "status": status,
                    })
                })
                .collect::<Vec<_>>(),
        })
        .to_string()
    }

    let mut fixture = runtime_fixture("plan-progress", SessionApproval::Deny);
    let statuses = [
        ["pending", "pending", "pending", "pending", "pending"],
        ["completed", "in_progress", "pending", "pending", "pending"],
        [
            "completed",
            "completed",
            "completed",
            "completed",
            "in_progress",
        ],
        [
            "completed",
            "completed",
            "completed",
            "completed",
            "completed",
        ],
    ];
    let mut exchanges = Vec::new();
    for (index, statuses) in statuses.into_iter().enumerate() {
        let attempt_id = attempt(&fixture.session_id, index as u64 + 1);
        let expected_request = if index == 0 {
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            }
        } else {
            FixtureProviderRequest::Continue {
                attempt_id: attempt_id.clone(),
            }
        };
        exchanges.push(tool_exchange_for(
            expected_request,
            &attempt_id,
            &ToolCallId::new(format!("plan-progress-call-{}", index + 1)).unwrap(),
            codepursuit::TASK_PLAN_OPERATION,
            &plan_arguments(statuses),
        ));
    }
    let final_attempt = attempt(&fixture.session_id, 5);
    exchanges.push(final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: final_attempt.clone(),
        },
        &final_attempt,
        "implementation complete",
    ));
    let mut provider = CliFixtureProvider::new(exchanges);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("track this implementation"), false, false, false),
        )
        .unwrap(),
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("[ok] Plan · 0/5 steps"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("  [pending] Run the test suite"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("[ok] Plan · 1/5 steps"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("  [in_progress] Implement tag filtering"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("[ok] Plan · 4/5 steps"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("  [in_progress] Run the test suite"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("[ok] Plan · 5/5 steps"),
        "{diagnostics}"
    );
    let rendered_step_lines = diagnostics
        .lines()
        .filter(|line| line.starts_with("  ["))
        .count();
    assert_eq!(rendered_step_lines, 12, "{diagnostics}");

    let mut inspect_provider = CliFixtureProvider::new(Vec::new());
    let mut inspect_output = Vec::new();
    let mut inspect_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut inspect_provider,
            Cursor::new(b"/tools\n/tools 4\n/exit\n".to_vec()),
            &mut inspect_output,
            &mut inspect_diagnostics,
            options(None, true, false, false),
        )
        .unwrap(),
        RunExit::Success
    );
    let inspect_diagnostics = String::from_utf8(inspect_diagnostics).unwrap();
    let details = inspect_diagnostics
        .split("Tool 4 details:")
        .nth(1)
        .expect("the fourth plan Tool has an on-demand detail view");
    for step in STEPS {
        assert!(details.contains(step), "{inspect_diagnostics}");
    }
    assert!(
        details.contains("  [completed] Run the test suite"),
        "{details}"
    );
}

#[test]
fn human_cli_compacts_activity_across_multiple_tools_and_attempts() {
    let Some(mut fixture) = coding_runtime_fixture("multi-tool-activity") else {
        return;
    };
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let final_attempt = attempt(&fixture.session_id, 3);
    let first_tool = ToolCallId::new("multi-tool-first").unwrap();
    let second_tool = ToolCallId::new("multi-tool-second").unwrap();
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &first_tool,
            codepursuit::WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"note.txt","content":"first\n"}"#,
        ),
        tool_exchange_for(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            &second_tool,
            codepursuit::WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"second.txt","content":"second\n"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: final_attempt.clone(),
            },
            &final_attempt,
            "both tools complete",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("write both files"), false, false, false),
        )
        .unwrap(),
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("[ok] Edit · cli-multi-tool-activity-workspace:note.txt"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("[ok] Edit · cli-multi-tool-activity-workspace:second.txt"),
        "{diagnostics}"
    );
    assert_eq!(diagnostics.matches("Working").count(), 1, "{diagnostics}");
    assert!(!diagnostics.contains("Working ·"), "{diagnostics}");
}

#[test]
fn cli_response_replay_capacity_failure_survives_reopen_without_redispatch() {
    use codepursuit_core::{
        ModelAttemptOutcome, ProviderUsage, ResponseRejection, UsageFinality, UsageSource,
    };
    let label = "response-replay-capacity";
    let RuntimeFixture {
        _directory: directory,
        mut runtime,
        session_id,
    } = runtime_fixture(label, SessionApproval::Deny);
    let database = directory.path().join("runtime.db");
    let workspace_root = directory.path().to_path_buf();
    let workspace_id = WorkspaceId::new(format!("cli-{label}-workspace")).unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap();
    let attempt_id = attempt(&session_id, 1);
    let mut events = Vec::new();
    let mut assistant_item_ids = Vec::new();
    for index in 0..5 {
        let assistant_item_id = AssistantItemId::new(format!("capacity-item-{index}")).unwrap();
        events.extend([
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: "x".repeat(60_000),
            },
            FixtureProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
        ]);
        assistant_item_ids.push(assistant_item_id);
    }
    events.extend([
        FixtureProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids,
            tool_call_ids: Vec::new(),
        },
        FixtureProviderEvent::UsageObserved {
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
        FixtureProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        FixtureProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]);
    let mut provider = CliFixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("Complete the task"), false, false, false),
    )
    .unwrap();
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    eprintln!("CLI after local response rejection:\n{diagnostics}");
    assert_eq!(exit, RunExit::Failed, "{diagnostics}");
    assert_eq!(provider.1.len(), 1);
    assert!(output.is_empty());
    assert!(diagnostics.contains("turn=failed"), "{diagnostics}");
    assert!(diagnostics.contains("outcome=completed"), "{diagnostics}");
    assert!(
        diagnostics.contains("Local response replay capacity exceeded"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("300000 bytes (limit 262144 bytes"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("public response text plus native carrier"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("send a new message"), "{diagnostics}");
    assert!(diagnostics.contains("not executed"), "{diagnostics}");
    assert!(
        diagnostics.contains("source=provider-reported finality=final"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("input_tokens=4 output_tokens=2 total_tokens=6"),
        "{diagnostics}"
    );

    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
    let attempt = runtime.projection().current_attempt().unwrap();
    assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Completed));
    assert!(attempt.transport_ended());
    assert_eq!(
        attempt.response_rejection(),
        Some(ResponseRejection::ReplayCapacityExceeded {
            actual_bytes: 300_000,
            limit_bytes: 262_144,
        })
    );
    assert_eq!(attempt.usage().len(), 1);
    assert_eq!(attempt.usage()[0].total_tokens(), Some(6));
    assert!(attempt.assistant_items().is_empty());
    assert!(attempt.tool_calls().is_empty());
    drop(runtime);

    let mut reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let reopened_attempt = reopened.projection().current_attempt().unwrap();
    assert_eq!(
        reopened_attempt.outcome(),
        Some(ModelAttemptOutcome::Completed)
    );
    assert_eq!(
        reopened_attempt.response_rejection(),
        Some(ResponseRejection::ReplayCapacityExceeded {
            actual_bytes: 300_000,
            limit_bytes: 262_144,
        })
    );
    assert_eq!(reopened_attempt.usage()[0].total_tokens(), Some(6));
    let mut quiet = CliFixtureProvider::new(Vec::new());
    let mut reopened_output = Vec::new();
    let mut reopened_diagnostics = Vec::new();
    let reopened_exit = serve_cli(
        &mut reopened,
        &mut quiet,
        Cursor::new(b"/status\n/exit\n".to_vec()),
        &mut reopened_output,
        &mut reopened_diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    let reopened_diagnostics = String::from_utf8(reopened_diagnostics).unwrap();
    eprintln!("CLI status after reopen:\n{reopened_diagnostics}");
    assert_eq!(reopened_exit, RunExit::Success, "{reopened_diagnostics}");
    assert!(quiet.1.is_empty());
    assert!(
        reopened_diagnostics.contains("turn=failed"),
        "{reopened_diagnostics}"
    );
    assert!(
        reopened_diagnostics.contains("outcome=completed"),
        "{reopened_diagnostics}"
    );
    assert!(
        reopened_diagnostics.contains("300000 bytes (limit 262144 bytes"),
        "{reopened_diagnostics}"
    );
    assert!(
        reopened_diagnostics.contains("input_tokens=4 output_tokens=2 total_tokens=6"),
        "{reopened_diagnostics}"
    );
    assert!(!String::from_utf8_lossy(&reopened_output).contains(&"x".repeat(64)));
    drop(reopened);

    let config_path = directory.path().join("config.json");
    std::fs::write(
        &config_path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 2,
            "database_path": &database,
            "workspace_root": &workspace_root,
            "session_id": session_id.as_str(),
            "workspace_id": format!("cli-{label}-workspace"),
            "provider": {
                "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "synthetic", "account_profile": "synthetic",
                "api_revision": "2026-10-22", "model": "scripted-no-model-inference",
                "transport_options_fingerprint": "synthetic", "api_surface": "chat_completions"
            },
            "builtin_policy": "read_only", "approval_policy": "deny",
            "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
        }))
        .unwrap(),
    )
    .unwrap();
    let show = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["sessions", "show", "--config"])
        .arg(&config_path)
        .arg(session_id.as_str())
        .output()
        .unwrap();
    let markdown = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["export", "--config"])
        .arg(&config_path)
        .args(["--markdown", session_id.as_str()])
        .output()
        .unwrap();
    for (operation, output, turn, outcome) in [
        (
            "sessions show",
            show,
            " (Failed)\n",
            "Provider request outcome: Completed",
        ),
        (
            "Markdown export",
            markdown,
            "**Current turn:** Failed",
            "provider request outcome Completed",
        ),
    ] {
        assert!(
            output.status.success(),
            "{operation}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(turn), "{operation}: {text}");
        assert!(text.contains(attempt_id.as_str()), "{operation}: {text}");
        assert!(text.contains(outcome), "{operation}: {text}");
        assert!(
            text.contains(
                "Local response replay capacity exceeded: 300000 bytes (limit 262144 bytes"
            ),
            "{operation}: {text}"
        );
        assert!(
            text.contains("public response text plus native carrier"),
            "{operation}: {text}"
        );
        assert!(
            text.contains("Ask for a shorter response or split the task"),
            "{operation}: {text}"
        );
        assert!(text.contains("not executed"), "{operation}: {text}");
        assert!(
            !text.contains(&"x".repeat(64)),
            "{operation}: rejected response leaked"
        );
        eprintln!("{operation} after reopen:\n{text}");
    }
}

#[test]
fn json_view_preserves_the_safe_provider_failure_class() {
    let mut fixture = runtime_fixture("provider-failure", SessionApproval::Deny);
    let attempt_id = attempt(&fixture.session_id, 1);
    let mut provider = CliFixtureProvider::new(vec![failed_exchange(&attempt_id)]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("authenticate"), false, true, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Failed);
    assert!(diagnostics.is_empty());
    let view: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(view["current_attempt"]["terminal_cause"]["kind"], "failure");
    assert_eq!(
        view["current_attempt"]["terminal_cause"]["class"],
        "authentication"
    );
    assert_eq!(
        view["current_attempt"]["terminal_cause"]["code"],
        "credential_rejected"
    );

    // A failed request stays inspectable and accepts another explicit message.
    let mut quiet = CliFixtureProvider::new(Vec::new());
    let mut human_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut quiet,
            Cursor::new(b"/exit\n".to_vec()),
            &mut Vec::new(),
            &mut human_diagnostics,
            options(None, true, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    let human_diagnostics = String::from_utf8(human_diagnostics).unwrap();
    assert!(human_diagnostics.contains("the configured credential was rejected"));
    assert!(human_diagnostics.contains("restart and resume this saved Session"));
    let next_attempt = attempt(&fixture.session_id, 2);
    let mut continued = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: next_attempt.clone(),
        },
        &next_attempt,
        "continued after failure",
    )]);
    let mut answer = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut continued,
            Cursor::new(Vec::<u8>::new()),
            &mut answer,
            &mut Vec::new(),
            options(Some("continue the task"), false, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(
        String::from_utf8(answer)
            .unwrap()
            .contains("continued after failure")
    );
}

#[test]
fn interactive_cli_answers_a_durable_user_question() {
    let mut fixture = runtime_fixture("question", SessionApproval::Deny);
    let first_attempt = attempt(&fixture.session_id, 1);
    let tool_call_id = ToolCallId::new("question-call").unwrap();
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        codepursuit::USER_ASK_OPERATION,
        r#"{"schema_version":1,"question":"Which color?","choices":["blue","green"]}"#,
    )]);
    let seed_exit = serve_cli(
        &mut fixture.runtime,
        &mut seed_provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(Some("question input"), false, false, false),
    )
    .unwrap();
    assert_eq!(seed_exit, RunExit::ActionRequired);

    let continuation = attempt(&fixture.session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: continuation.clone(),
        },
        &continuation,
        "blue selected",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"blue\n".to_vec()),
        &mut output,
        &mut diagnostics,
        {
            let mut options = options(None, true, false, false);
            options.attachments = vec![InputAttachmentPath::new("note.txt").unwrap()];
            options
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(String::from_utf8(output).unwrap().contains("blue selected"));
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Agent asks: Which color?"));
    assert!(diagnostics.contains("1. blue"));
    assert!(diagnostics.contains("Draft attachments stay queued for your next question."));
}

fn serve_with_approval(
    runtime: &mut SessionRuntime,
    provider: &mut impl CancellableProviderPort,
    before: &str,
    reply: &str,
    output: &mut Vec<u8>,
    diagnostics: &mut dyn Write,
) -> std::io::Result<RunExit> {
    struct ApprovalInput {
        line: Cursor<Vec<u8>>,
        next: Receiver<Vec<u8>>,
    }
    impl Read for ApprovalInput {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.line.position() == self.line.get_ref().len() as u64 {
                match self.next.recv_timeout(Duration::from_secs(10)) {
                    Ok(line) => self.line = Cursor::new(line),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
                    Err(error) => return Err(std::io::Error::other(error)),
                }
            }
            self.line.read(buf)
        }
    }

    struct ApprovalWriter<'a> {
        input: Option<mpsc::Sender<Vec<u8>>>,
        diagnostics: &'a mut dyn Write,
        pending: Vec<u8>,
        reply: &'a str,
        entered: bool,
    }
    impl Write for ApprovalWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.diagnostics.write_all(buf)?;
            self.pending.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.diagnostics.flush()?;
            let text = String::from_utf8_lossy(&self.pending);
            if !self.entered && text.contains("Type /approval to decide") {
                self.input
                    .as_ref()
                    .unwrap()
                    .send(b"/approval\n".to_vec())
                    .unwrap();
                self.entered = true;
            } else if self.input.is_some()
                && let Some((_, choices)) = text.rsplit_once("Approval code: ")
            {
                let code = choices.lines().next().unwrap();
                assert_eq!(code.len(), 6);
                assert!(code.bytes().all(|b| b.is_ascii_digit()));
                assert!(choices.contains(&format!("/{code} allow ")));
                assert!(choices.contains(&format!("/{code} deny ")));
                assert!(choices.contains("/approval cancel"));
                let line = format!("/{code} {}", self.reply.replace("{code}", code));
                self.input.take().unwrap().send(line.into_bytes()).unwrap();
            }
            self.pending.clear();
            Ok(())
        }
    }
    let (input, next) = mpsc::channel();
    let reader = ApprovalInput {
        line: Cursor::new(before.as_bytes().to_vec()),
        next,
    };
    let mut writer = ApprovalWriter {
        input: Some(input),
        diagnostics,
        pending: Vec::new(),
        reply,
        entered: false,
    };
    let exit = serve_cli(
        runtime,
        provider,
        BufReader::new(reader),
        output,
        &mut writer,
        options(None, true, false, true),
    )?;
    assert!(writer.entered && writer.input.is_none());
    Ok(exit)
}

fn read_approval_provider(session_id: &SessionId) -> CliFixtureProvider {
    let continuation = attempt(session_id, 2);
    CliFixtureProvider::new(vec![
        tool_exchange(
            &attempt(session_id, 1),
            &ToolCallId::new("approval-read").unwrap(),
            codepursuit::WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"note.txt"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: continuation.clone(),
            },
            &continuation,
            "declined",
        ),
    ])
}

#[test]
fn cli_approval_with_an_empty_queue_drains_work_entered_after_allow() {
    let mut fixture = runtime_fixture("late-follow-up", SessionApproval::RequireResponse);
    let mut first = read_approval_provider(&fixture.session_id);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut first,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("read a note"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired
    );
    let continuation = attempt(&fixture.session_id, 2);
    let follow_up = attempt(&fixture.session_id, 3);
    let (ready, received) = mpsc::channel();
    let mut provider = GatedCliProvider {
        inner: CliFixtureProvider::new(vec![
            final_exchange(
                FixtureProviderRequest::Continue {
                    attempt_id: continuation.clone(),
                },
                &continuation,
                "read complete",
            ),
            final_exchange(
                FixtureProviderRequest::Start {
                    attempt_id: follow_up.clone(),
                },
                &follow_up,
                "next task complete",
            ),
        ]),
        ready: Some(received),
    };
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: None,
    };
    let mut output = Vec::new();
    // Hold the continuation until the owner has queued the next task and handled /status.
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut provider,
        "",
        "allow\nnext task\n/status\n",
        &mut output,
        &mut diagnostics,
    )
    .unwrap();
    let text = String::from_utf8(diagnostics.bytes).unwrap();
    assert!(text.contains("Queued follow-up"), "{text}");
    assert_eq!(provider.inner.1.len(), 2, "{text}");
    assert_eq!(exit, RunExit::Success, "{text}");
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("next task complete")
    );
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    assert!(journal.follow_up_queue().unwrap().is_empty());
}

#[test]
fn cli_approval_keeps_the_previous_whole_line_paused_after_a_real_decision() {
    let mut fixture = runtime_fixture("early-line", SessionApproval::RequireResponse);
    let (ready, received) = mpsc::channel();
    let mut provider = GatedCliProvider {
        inner: read_approval_provider(&fixture.session_id),
        ready: Some(received),
    };
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: None,
    };
    let mut output = Vec::new();
    // Release the first provider response only after /status. The preceding
    // line has already been admitted as a follow-up by that point.
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut provider,
        "task\nallow\n/status\n",
        "deny\n",
        &mut output,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(exit, RunExit::Failed, "EOF with unsent input");
    assert_eq!(provider.inner.1.len(), 2);
    assert!(String::from_utf8_lossy(&output).contains("declined"));
    assert!(String::from_utf8_lossy(&diagnostics.bytes).contains("Follow-ups paused"));
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    let queue = journal.follow_up_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].input, "allow");
}

#[test]
fn one_turn_cli_approval_preserves_early_input_and_the_existing_session_draft() {
    let mut fixture = runtime_fixture("one-turn-approval", SessionApproval::RequireResponse);
    let mut journal = SqliteRuntimeJournal::open(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    journal
        .save_input_draft("previous draft".to_owned(), Vec::new())
        .unwrap();
    let earlier = journal.input_draft().unwrap().unwrap();
    let (ready, received) = mpsc::channel();
    let mut provider = GatedCliProvider {
        inner: read_approval_provider(&fixture.session_id),
        ready: Some(received),
    };
    let mut diagnostics = InputProcessedDiagnostics {
        bytes: Vec::new(),
        ready: Some(ready),
        paused: None,
    };
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"allow\n/status\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(Some("read"), true, false, true),
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    assert_eq!(provider.inner.1.len(), 1);
    assert_eq!(journal.input_draft().unwrap().unwrap(), earlier);
    let queue = journal.follow_up_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].input, "allow");
    assert!(String::from_utf8_lossy(&diagnostics.bytes).contains("paused queue"));
}

#[test]
fn cli_approval_does_not_consume_a_line_started_before_display() {
    let mut fixture = runtime_fixture("split-approval", SessionApproval::RequireResponse);
    let mut provider = read_approval_provider(&fixture.session_id);
    let (ready, answer_prompt) = mpsc::sync_channel(1);
    let input = AnswerAfterQuestionInput {
        // The first read contains the start of the next line. Complete it only
        // after the owner flushes the approval to the diagnostics stream.
        initial: Cursor::new(b"first task\nallo".to_vec()),
        answer: Cursor::new(b"w\n".to_vec()),
        answer_prompt,
        answer_released: false,
    };
    let mut diagnostics = PromptDiagnostics {
        bytes: Vec::new(),
        marker: b"Approval required",
        ready: Some(ready),
    };
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        BufReader::new(input),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, true),
    )
    .unwrap();
    assert_eq!(provider.1.len(), 1, "the split line authorized a read");
    assert_eq!(exit, RunExit::ActionRequired);
    assert_eq!(
        fixture
            .runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_approvals
            .len(),
        1
    );
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    assert_eq!(journal.input_draft().unwrap().unwrap().input, "allow");
    assert!(journal.follow_up_queue().unwrap().is_empty());
}

#[test]
fn cli_approval_keeps_pasted_decisions_as_a_draft_even_after_the_focus_command() {
    let mut fixture = runtime_fixture("pasted-approval", SessionApproval::RequireResponse);
    let mut provider = read_approval_provider(&fixture.session_id);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("read"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired
    );
    let original = fixture
        .runtime
        .product_view()
        .runtime
        .turn
        .unwrap()
        .pending_approvals;
    let mut diagnostics = Vec::new();
    let external_exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(b"/approval\nallow\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(external_exit, RunExit::ActionRequired);
    assert_eq!(provider.1.len(), 1);
    assert!(String::from_utf8_lossy(&diagnostics).contains("external channel"));
    assert!(!String::from_utf8_lossy(&diagnostics).contains("Approval code: "));
    diagnostics.clear();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(
            "/approval\nallow\nallow edits\nallow repeat\ndeny: 暂停\n"
                .as_bytes()
                .to_vec(),
        ),
        &mut Vec::new(),
        &mut diagnostics,
        options(None, true, false, true),
    )
    .unwrap();
    assert_eq!(provider.1.len(), 1, "pasted input reached the provider");
    assert_eq!(exit, RunExit::ActionRequired);
    assert_eq!(
        fixture
            .runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_approvals,
        original
    );
    assert!(String::from_utf8_lossy(&diagnostics).contains("Approval code: "));
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "allow\nallow edits\nallow repeat\ndeny: 暂停"
    );
    assert!(journal.follow_up_queue().unwrap().is_empty());
}

#[test]
fn interactive_approval_displays_and_resumes_the_immutable_intent() {
    let mut fixture = runtime_fixture("approval", SessionApproval::RequireResponse);
    let first_attempt = attempt(&fixture.session_id, 1);
    let tool_call_id = ToolCallId::new("approval-call").unwrap();
    let arguments = r#"{"schema_version":1,"path":"note.txt"}"#;
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        codepursuit::WORKSPACE_READ_OPERATION,
        arguments,
    )]);
    let seed_exit = serve_cli(
        &mut fixture.runtime,
        &mut seed_provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(Some("approval input"), false, false, false),
    )
    .unwrap();
    assert_eq!(seed_exit, RunExit::ActionRequired);

    let continuation = attempt(&fixture.session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: continuation.clone(),
        },
        &continuation,
        "read approved",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let mut review_log = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(b"/approval\n/approval cancel\n/tools\n/approval\n"),
            &mut Vec::new(),
            &mut review_log,
            options(None, true, false, true),
        )
        .unwrap(),
        RunExit::ActionRequired
    );
    assert!(provider.1.is_empty());
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut provider,
        "/tools\n",
        "allow\n",
        &mut output,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(String::from_utf8(output).unwrap().contains("read approved"));
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("Approval required"));
    assert!(diagnostics.contains("Current Turn Tools:"));
    assert!(diagnostics.contains("[approval] Read · note.txt"));
    assert!(diagnostics.contains("action: Read · note.txt"));
    assert!(diagnostics.contains("risk: read/data access within declared resources"));
    assert!(
        diagnostics.contains("workspace scope: workspace:cli-approval-workspace:note.txt:read")
    );
    assert!(diagnostics.contains("Workspace ID: cli-approval-workspace"));
    assert!(diagnostics.contains("egress destinations: none"));
    assert!(diagnostics.contains("recovery: safe_retry"));
    assert!(diagnostics.contains("grant scope: allow once for this exact immutable intent"));
    assert!(!diagnostics.contains("digest:"));
    assert!(!diagnostics.contains("path/command arguments:"));
    let log = String::from_utf8(review_log).unwrap();
    assert_eq!(log.matches("Approval required").count(), 1);
    assert!(log.contains("Approval still pending"), "{log}");
    let initial = log.split_once("Approval waiting.").unwrap().0;
    let details = initial.split_once("Approval required\n").unwrap().1;
    assert!(details.contains("action: Read · note.txt"));
    assert!(details.contains("grant scope: allow once"));
    let reviews = log.split("Approval code: ").collect::<Vec<_>>();
    assert_eq!(reviews.len(), 3, "{log}");
    for review in &reviews[..2] {
        assert!(
            review.ends_with(details),
            "missing read details before choice: {review}"
        );
    }
}

#[test]
fn interactive_cli_deny_note_is_bound_to_the_same_approval_after_reopen() {
    let mut fixture = runtime_fixture("approval-note", SessionApproval::RequireResponse);
    let first_attempt = attempt(&fixture.session_id, 1);
    let tool_call_id = ToolCallId::new("approval-note-call").unwrap();
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        codepursuit::WORKSPACE_READ_OPERATION,
        r#"{"schema_version":1,"path":"note.txt"}"#,
    )]);
    let seed_exit = serve_cli(
        &mut fixture.runtime,
        &mut seed_provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        options(Some("approval note input"), false, false, false),
    )
    .unwrap();
    assert_eq!(seed_exit, RunExit::ActionRequired);

    let note = "Please add a regression test for this path before retrying.";
    let continuation = attempt(&fixture.session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: continuation.clone(),
        },
        &continuation,
        "I will add the missing regression test.",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut provider,
        "/tools\n",
        &format!("deny: {note}\n/tools 1\n"),
        &mut output,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("missing regression test")
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("deny: <text>"), "{diagnostics}");
    assert!(diagnostics.contains("rejection note:"), "{diagnostics}");
    assert!(diagnostics.contains(note), "{diagnostics}");

    let database = fixture._directory.path().join("runtime.db");
    let session_id = fixture.session_id.clone();
    drop(fixture.runtime);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    let view = codepursuit::ProductView::from_journal(&journal);
    let approval = view.items.iter().find_map(|item| {
        let codepursuit::ProductViewContent::Tool(tool) = &item.content else {
            return None;
        };
        (tool.tool_call_id == tool_call_id)
            .then_some(tool.approval.as_ref())
            .flatten()
    });
    let approval = approval.expect("denied Tool keeps its approval projection after reopen");
    assert_eq!(
        approval.decision,
        Some(codepursuit_protocol::ApprovalDecision::Deny)
    );
    assert_eq!(approval.rejection_note.as_deref(), Some(note));
}

#[test]
fn interactive_cli_allows_managed_edits_for_the_current_turn() {
    let Some(mut fixture) =
        coding_runtime_fixture_with_approval("allow-edits", SessionApproval::Interactive)
    else {
        return;
    };
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let final_attempt = attempt(&fixture.session_id, 3);
    let first_tool = ToolCallId::new("allow-edits-first").unwrap();
    let second_tool = ToolCallId::new("allow-edits-second").unwrap();
    let first_arguments = r#"{"schema_version":1,"path":"note.txt","content":"first edit\n"}"#;
    let second_arguments = r#"{"schema_version":1,"path":"note.txt","edits":[{"old_text":"first edit\n","new_text":"second edit\n"}]}"#;
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &first_tool,
        codepursuit::WORKSPACE_WRITE_OPERATION,
        first_arguments,
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut seed_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("edit the note"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired
    );

    let mut continuation_provider = CliFixtureProvider::new(vec![
        tool_exchange_for(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            &second_tool,
            codepursuit::WORKSPACE_PATCH_OPERATION,
            second_arguments,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: final_attempt.clone(),
            },
            &final_attempt,
            "both edits completed",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut continuation_provider,
        "",
        "allow edits\n",
        &mut output,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert_eq!(
        std::fs::read_to_string(fixture._directory.path().join("note.txt")).unwrap(),
        "second edit\n"
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("allow edits"));
    assert!(diagnostics.contains("workspace file creation, editing, deletion, and moves"));
    assert!(diagnostics.contains("file: note.txt"));
    assert!(diagnostics.contains("change: write file"));
    assert!(diagnostics.contains("first edit"));
    let focused = diagnostics
        .rsplit_once("Type /approval to decide")
        .unwrap()
        .1
        .split_once("Approval code: ")
        .unwrap()
        .0;
    assert!(focused.contains("file: note.txt"), "{focused}");
    assert!(focused.contains("first edit"), "{focused}");
    assert!(
        focused.contains("Each command still needs approval"),
        "{focused}"
    );
    assert!(!diagnostics.contains("skein-managed-mutation-intent-v1"));
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("both edits completed")
    );
}

#[test]
fn managed_approval_preview_uses_the_current_attempt_when_call_ids_repeat() {
    let Some(mut fixture) =
        coding_runtime_fixture_with_approval("edit-preview", SessionApproval::Interactive)
    else {
        return;
    };
    let first = attempt(&fixture.session_id, 1);
    let second = attempt(&fixture.session_id, 2);
    let call = ToolCallId::new("reused-edit").unwrap();
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first,
            &call,
            codepursuit::WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"first.txt","content":"FIRST PREVIEW"}"#,
        ),
        tool_exchange_for(
            FixtureProviderRequest::Continue {
                attempt_id: second.clone(),
            },
            &second,
            &call,
            codepursuit::WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"second.txt","content":"CURRENT PREVIEW"}"#,
        ),
    ]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("write two files"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired,
    );
    assert_eq!(
        serve_with_approval(
            &mut fixture.runtime,
            &mut provider,
            "allow edits\n",
            "allow\n/{code} allow\n",
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap(),
        RunExit::ActionRequired,
    );
    assert_eq!(provider.1.len(), 2);
    assert_eq!(
        std::fs::read_to_string(fixture._directory.path().join("first.txt")).unwrap(),
        "FIRST PREVIEW"
    );
    assert!(!fixture._directory.path().join("second.txt").exists());
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    assert_eq!(journal.input_draft().unwrap().unwrap().input, "allow edits");
    assert!(journal.follow_up_queue().unwrap().is_empty());
    drop(journal);
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, true),
        )
        .unwrap(),
        RunExit::ActionRequired,
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("file: second.txt"), "{diagnostics}");
    assert!(diagnostics.contains("CURRENT PREVIEW"), "{diagnostics}");
    assert!(!diagnostics.contains("FIRST PREVIEW"), "{diagnostics}");

    let third = attempt(&fixture.session_id, 3);
    let mut completion = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: third.clone(),
        },
        &third,
        "both files written",
    )]);
    let mut diagnostics = Vec::new();
    let mut output = Vec::new();
    assert_eq!(
        serve_with_approval(
            &mut fixture.runtime,
            &mut completion,
            "",
            "allow\n",
            &mut output,
            &mut diagnostics,
        )
        .unwrap(),
        // EOF reports the restored unsent draft even when the Turn committed.
        RunExit::Failed,
        "{}\n{}",
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(completion.1.len(), 1);
    assert!(String::from_utf8_lossy(&output).contains("both files written"));
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture._directory.path().join("runtime.db"),
        fixture.session_id.clone(),
    )
    .unwrap();
    let turn = journal.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(journal.input_draft().unwrap().unwrap().input, "allow edits");
    assert!(journal.follow_up_queue().unwrap().is_empty());
    for (file, expected) in [
        ("first.txt", "FIRST PREVIEW"),
        ("second.txt", "CURRENT PREVIEW"),
    ] {
        assert_eq!(
            std::fs::read_to_string(fixture._directory.path().join(file)).unwrap(),
            expected
        );
    }
}

#[test]
fn managed_patch_approval_preview_shows_all_edits_before_one_commit() {
    let Some(mut fixture) =
        coding_runtime_fixture_with_approval("patch-preview", SessionApproval::Interactive)
    else {
        return;
    };
    let path = fixture._directory.path().join("note.txt");
    std::fs::write(&path, "alpha\nbeta\n").unwrap();
    let first_attempt = attempt(&fixture.session_id, 1);
    let first_tool = ToolCallId::new("patch-preview-call").unwrap();
    let patch_arguments = r#"{"schema_version":1,"path":"note.txt","edits":[{"old_text":"alpha","new_text":"beta"},{"old_text":"beta","new_text":"BETA"}]}"#;
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &first_tool,
        codepursuit::WORKSPACE_PATCH_OPERATION,
        patch_arguments,
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut seed_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("apply the patch"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired
    );

    let before = std::fs::read(&path).unwrap();
    let mut preview_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut CliFixtureProvider::new(Vec::new()),
            Cursor::new(b"\n".to_vec()),
            &mut Vec::new(),
            &mut preview_diagnostics,
            options(None, true, false, true),
        )
        .unwrap(),
        RunExit::ActionRequired
    );
    let preview_diagnostics = String::from_utf8(preview_diagnostics).unwrap();
    assert!(
        preview_diagnostics.contains("file: note.txt"),
        "{preview_diagnostics}"
    );
    assert!(
        preview_diagnostics.contains("change: replace exact text (2 edits)"),
        "{preview_diagnostics}"
    );
    assert!(
        preview_diagnostics.contains("edit 1 replace this exact text"),
        "{preview_diagnostics}"
    );
    assert!(
        preview_diagnostics.contains("edit 2 replace this exact text"),
        "{preview_diagnostics}"
    );
    assert!(
        preview_diagnostics.contains("alpha"),
        "{preview_diagnostics}"
    );
    assert!(
        preview_diagnostics.contains("BETA"),
        "{preview_diagnostics}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let second_attempt = attempt(&fixture.session_id, 2);
    let mut approve_provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: second_attempt.clone(),
        },
        &second_attempt,
        "patch approved",
    )]);
    let mut output = Vec::new();
    assert_eq!(
        serve_with_approval(
            &mut fixture.runtime,
            &mut approve_provider,
            "",
            "allow\n",
            &mut output,
            &mut Vec::new(),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"beta\nBETA\n");
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("patch approved")
    );
}

#[test]
fn managed_move_approval_preview_shows_both_paths_before_atomic_commit() {
    let Some(mut fixture) =
        coding_runtime_fixture_with_approval("move-preview", SessionApproval::Interactive)
    else {
        return;
    };
    let root = fixture._directory.path();
    std::fs::write(root.join("note.txt"), "hello from workspace\n").unwrap();
    let workspace = ManagedWorkspace::open(
        root,
        WorkspaceId::new("cli-move-preview-workspace").unwrap(),
    )
    .unwrap();
    let source = codepursuit_core::WorkspaceRelativePathV1::new("note.txt").unwrap();
    let expected = workspace.inspect_expected_base(&source).unwrap();
    let version = match expected {
        codepursuit_core::ExpectedWorkspaceBaseV1::Existing { identity, content } => {
            codepursuit_platform::WorkspaceLineWindow::read_version_for_snapshot(
                workspace.binding(),
                &source,
                &identity,
                content.digest(),
            )
        }
        codepursuit_core::ExpectedWorkspaceBaseV1::Absent => panic!("fixture source exists"),
    };
    let first_attempt = attempt(&fixture.session_id, 1);
    let move_tool = ToolCallId::new("move-preview-call").unwrap();
    let arguments = serde_json::json!({
        "schema_version": 1,
        "source": "note.txt",
        "destination": "moved.txt",
        "read_version": version,
    })
    .to_string();
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &move_tool,
        codepursuit::WORKSPACE_MOVE_OPERATION,
        &arguments,
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut seed_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("move note.txt to moved.txt"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired
    );

    let mut preview_diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut CliFixtureProvider::new(Vec::new()),
            Cursor::new(b"\n".to_vec()),
            &mut Vec::new(),
            &mut preview_diagnostics,
            options(None, true, false, true),
        )
        .unwrap(),
        RunExit::ActionRequired
    );
    let preview = String::from_utf8(preview_diagnostics).unwrap();
    assert!(preview.contains("source: note.txt"), "{preview}");
    assert!(preview.contains("destination: moved.txt"), "{preview}");
    assert!(
        preview.contains("atomic no-overwrite file move"),
        "{preview}"
    );
    assert!(root.join("note.txt").exists());
    assert!(!root.join("moved.txt").exists());

    let second_attempt = attempt(&fixture.session_id, 2);
    let mut approve_provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: second_attempt.clone(),
        },
        &second_attempt,
        "move approved",
    )]);
    let mut output = Vec::new();
    assert_eq!(
        serve_with_approval(
            &mut fixture.runtime,
            &mut approve_provider,
            "",
            "allow\n",
            &mut output,
            &mut Vec::new(),
        )
        .unwrap(),
        RunExit::Success
    );
    assert!(!root.join("note.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("moved.txt")).unwrap(),
        "hello from workspace\n"
    );
    assert!(String::from_utf8(output).unwrap().contains("move approved"));
}

#[test]
fn turn_edit_grant_does_not_auto_allow_process_commands() {
    let Some(mut fixture) =
        coding_runtime_fixture_with_approval("allow-edits-process", SessionApproval::Interactive)
    else {
        return;
    };
    let first_attempt = attempt(&fixture.session_id, 1);
    let process_attempt = attempt(&fixture.session_id, 2);
    let final_attempt = attempt(&fixture.session_id, 3);
    let first_tool = ToolCallId::new("allow-edits-process-write").unwrap();
    let process_tool = ToolCallId::new("allow-edits-process-run").unwrap();
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &first_tool,
        codepursuit::WORKSPACE_WRITE_OPERATION,
        r#"{"schema_version":1,"path":"note.txt","content":"before process\n"}"#,
    )]);
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut seed_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("edit then run"), false, false, false),
        )
        .unwrap(),
        RunExit::ActionRequired
    );
    let mut process_provider = CliFixtureProvider::new(vec![
        tool_exchange_for(
            FixtureProviderRequest::Continue {
                attempt_id: process_attempt.clone(),
            },
            &process_attempt,
            &process_tool,
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: final_attempt.clone(),
            },
            &final_attempt,
            "process approved",
        ),
    ]);
    let mut diagnostics = Vec::new();
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut process_provider,
        "",
        "allow edits\n",
        &mut Vec::new(),
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    let view = fixture.runtime.product_view();
    assert_eq!(
        view.runtime.turn.as_ref().unwrap().pending_approvals[0].tool_call_id,
        process_tool,
    );
    assert!(view.items.iter().any(|item| matches!(
        &item.content,
        codepursuit::ProductViewContent::Tool(tool)
            if tool.tool_call_id == process_tool
                && tool.state == codepursuit::ToolViewState::ApprovalPending
                && tool.outcome.is_none()
    )));
    diagnostics.clear();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut process_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            options(None, true, false, true),
        )
        .unwrap(),
        RunExit::ActionRequired,
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("action: Run · /bin/true"));
    assert!(diagnostics.contains(r#""argv":["/bin/true"]"#));
    assert!(diagnostics.contains("Type /approval to decide"));
    assert!(!diagnostics.contains("Approval code: "));
    assert!(!diagnostics.contains("`allow edits`"));

    let mut diagnostics = Vec::new();
    let mut output = Vec::new();
    let exit = serve_with_approval(
        &mut fixture.runtime,
        &mut process_provider,
        "",
        "allow\n",
        &mut output,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("process approved")
    );
    assert!(String::from_utf8(diagnostics).unwrap().contains("Working"));
}

#[test]
fn json_run_exits_with_action_required_instead_of_waiting_for_approval() {
    let mut fixture = runtime_fixture("blocked", SessionApproval::RequireResponse);
    let first_attempt = attempt(&fixture.session_id, 1);
    let tool_call_id = ToolCallId::new("blocked-call").unwrap();
    let mut seed_provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        codepursuit::WORKSPACE_READ_OPERATION,
        r#"{"schema_version":1,"path":"note.txt"}"#,
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut seed_provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("blocked input"), false, true, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    assert!(diagnostics.is_empty());
    let view: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        view["runtime"]["turn"]["pending_approvals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn invalid_nested_instructions_preserve_the_read_and_allow_repair_in_place() {
    let fixture = runtime_fixture("bad-instructions", SessionApproval::AllowOnce);
    let directory = fixture._directory;
    let session_id = fixture.session_id;
    drop(fixture.runtime);
    std::fs::create_dir(directory.path().join("src")).unwrap();
    std::fs::write(directory.path().join("src/note.txt"), "the read succeeded").unwrap();
    std::fs::write(directory.path().join("src/AGENTS.md"), [0xff]).unwrap();
    let mut runtime = SessionRuntime::open(
        directory.path().join("runtime.db"),
        directory.path(),
        session_id.clone(),
        WorkspaceId::new("cli-bad-instructions-workspace").unwrap(),
        &SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap(),
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    let mut provider = CliFixtureProvider::new(vec![tool_exchange(
        &attempt(&session_id, 1),
        &ToolCallId::new("nested-read").unwrap(),
        codepursuit::WORKSPACE_READ_OPERATION,
        r#"{"schema_version":1,"path":"src/note.txt"}"#,
    )]);
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        options(Some("read src/note.txt"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Failed);
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(
        turn.terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    let tool = &turn.attempts()[0].tool_calls()[0];
    assert_eq!(
        tool.effects()[0].phase(),
        codepursuit_core::ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
    );
    assert!(tool.committed_outcome().is_some());
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("session.instructions_rejected"));
    assert!(diagnostics.contains("src/AGENTS.md"), "{diagnostics}");
    assert!(diagnostics.contains("not valid UTF-8"), "{diagnostics}");

    // A new message must not continue with stale instructions while the file is invalid.
    let revision = runtime.projection().revision();
    let mut quiet = CliFixtureProvider::new(vec![]);
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut quiet,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("try again"), false, false, false)
        )
        .unwrap(),
        RunExit::Failed
    );
    assert_eq!(runtime.projection().revision(), revision);
    std::fs::write(
        directory.path().join("src/AGENTS.md"),
        "Use the repaired instructions.",
    )
    .unwrap();
    let next_attempt = attempt(&session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: next_attempt.clone(),
        },
        &next_attempt,
        "continued after the file was repaired",
    )]);
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut Vec::new(),
            options(Some("try again"), false, false, false)
        )
        .unwrap(),
        RunExit::Success
    );
}

#[test]
fn failed_automatic_compaction_preserves_tool_results_and_fails_cleanly() {
    let mut fixture = runtime_fixture("context-limit", SessionApproval::AllowOnce);
    std::fs::write(
        fixture._directory.path().join("large.txt"),
        "x".repeat(59 * 1024),
    )
    .unwrap();
    let exchanges = (1..=5)
        .map(|index| {
            let attempt_id = attempt(&fixture.session_id, index);
            let mut exchange = tool_exchange(
                &attempt_id,
                &ToolCallId::new(format!("read-{index}")).unwrap(),
                codepursuit::WORKSPACE_READ_OPERATION,
                r#"{"schema_version":1,"path":"large.txt"}"#,
            );
            if index > 1 {
                exchange.expected_request = FixtureProviderRequest::Continue { attempt_id };
            }
            exchange
        })
        .collect();
    let mut provider = CliFixtureProvider::new(exchanges);
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        options(Some("read repeatedly"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Failed);
    assert_eq!(
        fixture
            .runtime
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    let tools = fixture
        .runtime
        .product_view()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            codepursuit::ProductViewContent::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tools.len(), 5);
    assert!(
        tools
            .iter()
            .all(|tool| tool.state == codepursuit::ToolViewState::Succeeded)
    );
    assert!(
        String::from_utf8(diagnostics)
            .unwrap()
            .contains("session.compaction_failed")
    );
    assert_eq!(fixture.runtime.projection().context_epoch().0, 0);
}

#[test]
fn rejected_tool_arguments_are_reported_and_corrected_without_restarting_the_turn() {
    let mut fixture = runtime_fixture("rejected-tool", SessionApproval::AllowOnce);
    let first_attempt = attempt(&fixture.session_id, 1);
    let correction_attempt = attempt(&fixture.session_id, 2);
    let final_attempt = attempt(&fixture.session_id, 3);
    let mut correction = tool_exchange(
        &correction_attempt,
        &ToolCallId::new("corrected-tool-call").unwrap(),
        codepursuit::WORKSPACE_LIST_OPERATION,
        r#"{"schema_version":1,"path":"."}"#,
    );
    correction.expected_request = FixtureProviderRequest::Continue {
        attempt_id: correction_attempt,
    };
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &ToolCallId::new("rejected-tool-call").unwrap(),
            codepursuit::WORKSPACE_LIST_OPERATION,
            r#"{"schema_version":1,"path":42}"#,
        ),
        correction,
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: final_attempt.clone(),
            },
            &final_attempt,
            "Listed the workspace.",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("list the workspace"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert_eq!(
        fixture
            .runtime
            .product_view()
            .runtime
            .turn
            .as_ref()
            .unwrap()
            .state,
        codepursuit::SnapshotTurnState::Committed
    );
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Listed the workspace."));
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("not executed"));
    assert!(diagnostics.contains("invalid type: integer"));
    assert!(!diagnostics.contains("session.tool_planning_rejected"));
    assert!(!diagnostics.contains("session.runtime_error"));

    // Reopen the same durable Session. No reset or repair is needed.
    let revision = fixture.runtime.projection().revision().0;
    let directory = fixture._directory;
    drop(fixture.runtime);
    let mut reopened = SessionRuntime::open(
        directory.path().join("runtime.db"),
        directory.path(),
        fixture.session_id.clone(),
        WorkspaceId::new("cli-rejected-tool-workspace").unwrap(),
        &SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap(),
        codepursuit::BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut details = Vec::new();
    let exit = serve_cli(
        &mut reopened,
        &mut CliFixtureProvider::new(Vec::new()),
        Cursor::new(b"/tools\n/tools 1\n/tools 1 stderr 0\n/tools 2\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut details,
        options(None, true, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let details = String::from_utf8(details).unwrap();
    assert!(
        details.contains("1. [not executed] workspace.list"),
        "{details}"
    );
    let (_, first) = details.split_once("Tool 1 details:").unwrap();
    let (first, second) = first.split_once("Tool 2 details:").unwrap();
    assert!(first.contains("invalid type: integer"), "{first}");
    assert!(first.contains("Tool 1 did not run"), "{first}");
    assert!(second.contains("[ok] List"), "{second}");
    assert_eq!(reopened.projection().revision().0, revision);

    let next_attempt = ModelAttemptId::new(format!(
        "{}:runtime:{revision}:attempt:1",
        fixture.session_id.as_str()
    ))
    .unwrap();
    let mut provider = CliFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: next_attempt.clone(),
        },
        &next_attempt,
        "the Session can continue",
    )]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut reopened,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("try again"), false, false, false),
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("the Session can continue")
    );
}

#[test]
fn missing_read_result_is_delivered_to_the_model_and_the_turn_continues() {
    let mut fixture = runtime_fixture("missing-read", SessionApproval::AllowOnce);
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let mut provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &ToolCallId::new("missing-read-call").unwrap(),
            codepursuit::WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"missing.txt"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "the file does not exist",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("read missing.txt"), false, false, false),
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let view = serde_json::to_value(fixture.runtime.product_view()).unwrap();
    assert_eq!(view["runtime"]["turn"]["state"], "committed");
    assert!(view.to_string().contains("not_found"));
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("the file does not exist")
    );
}

#[test]
fn provider_failure_lists_completed_tools_and_explicit_follow_up() {
    let mut fixture = runtime_fixture("recovery-summary", SessionApproval::AllowOnce);
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_call_id = ToolCallId::new("recovery-summary-tool").unwrap();
    let mut provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        codepursuit::WORKSPACE_READ_OPERATION,
        r#"{"schema_version":1,"path":"note.txt"}"#,
    )]);
    provider.fail_once_on(FixtureProviderRequest::Continue {
        attempt_id: second_attempt,
    });
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("read the note"), false, false, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Failed);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("current Turn Tool settlement"));
    assert!(
        diagnostics.contains("tool=recovery-summary-tool operation=workspace.read state=completed")
    );
    assert!(diagnostics.contains("Provider request ended without a confirmed response"));
    assert!(diagnostics.contains("Send a follow-up to continue in this Session"));
    assert!(diagnostics.contains("not retried automatically"));
    assert!(!diagnostics.contains("requires an explicit recovery decision"));
}

#[test]
fn failed_terminal_keeps_the_most_recent_tools_in_its_bounded_summary() {
    let mut fixture = runtime_fixture("recent-recovery-summary", SessionApproval::AllowOnce);
    let first_attempt = attempt(&fixture.session_id, 1);
    let second_attempt = attempt(&fixture.session_id, 2);
    let tool_ids = (0..25)
        .map(|index| ToolCallId::new(format!("recent-summary-tool-{index:02}")).unwrap())
        .collect::<Vec<_>>();
    let mut events = Vec::new();
    for tool_call_id in &tool_ids {
        events.push(FixtureProviderEvent::ToolCallStarted {
            attempt_id: first_attempt.clone(),
            tool_call_id: tool_call_id.clone(),
            name: codepursuit::WORKSPACE_READ_OPERATION.to_owned(),
        });
        events.push(FixtureProviderEvent::ToolArgumentsDelta {
            attempt_id: first_attempt.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: r#"{"schema_version":1,"path":"note.txt"}"#.to_owned(),
        });
        events.push(FixtureProviderEvent::ToolCallFinalized {
            attempt_id: first_attempt.clone(),
            tool_call_id: tool_call_id.clone(),
            arguments: r#"{"schema_version":1,"path":"note.txt"}"#.to_owned(),
        });
    }
    events.extend([
        FixtureProviderEvent::AssistantProposalAccepted {
            attempt_id: first_attempt.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: tool_ids,
        },
        FixtureProviderEvent::TransportEnded {
            attempt_id: first_attempt.clone(),
        },
        FixtureProviderEvent::Terminal {
            attempt_id: first_attempt.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]);
    let mut provider = CliFixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: first_attempt,
        },
        events,
    }]);
    provider.fail_once_on(FixtureProviderRequest::Continue {
        attempt_id: second_attempt,
    });
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();

    let exit = serve_cli(
        &mut fixture.runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(Some("read repeatedly"), false, false, false),
    )
    .unwrap();

    assert_eq!(exit, RunExit::Failed);
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(!diagnostics.contains("tool=recent-summary-tool-00 "));
    assert!(diagnostics.contains("tool=recent-summary-tool-24 "));
    assert!(diagnostics.contains("1 earlier Tool(s) omitted"));
}

#[test]
fn cli_reopens_after_provider_failure_without_replaying_a_managed_write() {
    let label = "reopen-provider-failure";
    let Some(mut fixture) = coding_runtime_fixture(label) else {
        return;
    };
    let database = fixture._directory.path().join("runtime.db");
    let workspace_root = fixture._directory.path().to_path_buf();
    let session_id = fixture.session_id.clone();
    let workspace_id = WorkspaceId::new(format!("cli-{label}-workspace")).unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"schema_version":1}"#).unwrap();
    let first_attempt = attempt(&session_id, 1);
    let failed_attempt = attempt(&session_id, 2);
    let write_call = ToolCallId::new("reopen-provider-write").unwrap();
    let mut provider = CliFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &write_call,
        codepursuit::WORKSPACE_WRITE_OPERATION,
        r#"{"schema_version":1,"path":"created.txt","content":"first\n"}"#,
    )]);
    provider.fail_once_on(FixtureProviderRequest::Continue {
        attempt_id: failed_attempt,
    });
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut fixture.runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            options(Some("create created.txt"), false, false, false),
        )
        .unwrap(),
        RunExit::Failed
    );
    assert_eq!(
        std::fs::read(workspace_root.join("created.txt")).unwrap(),
        b"first\n"
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics
            .contains("Last confirmed edit was cli-reopen-provider-failure-workspace:created.txt"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Check the file or /changes"));
    assert!(diagnostics.contains("may still be billed"));
    let failed_view = fixture.runtime.product_view();
    assert_eq!(
        failed_view
            .items
            .iter()
            .filter(|item| matches!(
                &item.content,
                codepursuit::ProductViewContent::Tool(tool) if tool.tool_call_id == write_call
            ))
            .count(),
        1
    );
    assert_eq!(fixture.runtime.projection().managed_mutations().len(), 1);
    let old_mutation_id = fixture.runtime.projection().managed_mutations()[0]
        .mutation_id()
        .clone();
    assert_eq!(
        fixture
            .runtime
            .projection()
            .managed_mutation_phase(&old_mutation_id),
        Some(codepursuit_core::ManagedMutationPhase::Finalized)
    );
    let failed_attempt_state = fixture.runtime.projection().current_attempt().unwrap();
    assert_eq!(
        failed_attempt_state.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert!(matches!(
        failed_attempt_state
            .terminal_detail()
            .and_then(|detail| detail.cause()),
        Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
            if reason.as_str() == "Provider request ended without a confirmed response"
    ));
    assert_eq!(
        provider.0.transcript(),
        &[FixtureProviderRequest::Start {
            attempt_id: first_attempt,
        }]
    );
    let failed_ledger_entries = failed_view.ledger_entries;
    drop(fixture.runtime);

    let mut reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        codepursuit::BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(
        reopened.projection().current_turn().unwrap().terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    let reopened_attempt_state = reopened.projection().current_attempt().unwrap();
    assert_eq!(
        reopened_attempt_state.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert!(matches!(
        reopened_attempt_state
            .terminal_detail()
            .and_then(|detail| detail.cause()),
        Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
            if reason.as_str() == "Provider request ended without a confirmed response"
    ));
    assert_eq!(
        reopened.product_view().ledger_entries,
        failed_ledger_entries
    );
    assert_eq!(
        std::fs::read(workspace_root.join("created.txt")).unwrap(),
        b"first\n"
    );

    let generation = reopened.projection().revision().0;
    let resumed_attempt = ModelAttemptId::new(format!(
        "{}:runtime:{generation}:attempt:1",
        session_id.as_str()
    ))
    .unwrap();
    let after_read_attempt = ModelAttemptId::new(format!(
        "{}:runtime:{generation}:attempt:2",
        session_id.as_str()
    ))
    .unwrap();
    let after_write_attempt = ModelAttemptId::new(format!(
        "{}:runtime:{generation}:attempt:3",
        session_id.as_str()
    ))
    .unwrap();
    let read_call = ToolCallId::new("reopen-provider-read").unwrap();
    let remaining_write_call = ToolCallId::new("reopen-provider-remaining-write").unwrap();
    let mut resumed_provider = CliFixtureProvider::new(vec![
        tool_exchange(
            &resumed_attempt,
            &read_call,
            codepursuit::WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"created.txt"}"#,
        ),
        tool_exchange_for(
            FixtureProviderRequest::Continue {
                attempt_id: after_read_attempt.clone(),
            },
            &after_read_attempt,
            &remaining_write_call,
            codepursuit::WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"remaining.txt","content":"second\n"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: after_write_attempt.clone(),
            },
            &after_write_attempt,
            "read the saved file and wrote the remaining file",
        ),
    ]);
    let mut output = Vec::new();
    assert_eq!(
        serve_cli(
            &mut reopened,
            &mut resumed_provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut Vec::new(),
            options(
                Some("read created.txt and write remaining.txt"),
                false,
                false,
                false
            ),
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(
        std::fs::read(workspace_root.join("created.txt")).unwrap(),
        b"first\n"
    );
    assert_eq!(
        std::fs::read(workspace_root.join("remaining.txt")).unwrap(),
        b"second\n"
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("read the saved file")
    );
    assert_eq!(
        resumed_provider.0.transcript(),
        &[
            FixtureProviderRequest::Start {
                attempt_id: resumed_attempt,
            },
            FixtureProviderRequest::Continue {
                attempt_id: after_read_attempt,
            },
            FixtureProviderRequest::Continue {
                attempt_id: after_write_attempt,
            },
        ]
    );
    let view = reopened.product_view();
    assert_eq!(
        view.items
            .iter()
            .filter(|item| matches!(
                &item.content,
                codepursuit::ProductViewContent::Tool(tool) if tool.tool_call_id == write_call
            ))
            .count(),
        1
    );
    let tools = view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            codepursuit::ProductViewContent::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        tools
            .iter()
            .filter(|tool| tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1)
            .count(),
        2
    );
    let read = tools
        .iter()
        .find(|tool| tool.tool_call_id == read_call)
        .expect("the resumed turn must read the previously written file");
    assert!(matches!(
        read.outcome.as_ref(),
        Some(codepursuit_protocol::CanonicalToolOutcome::Effect(effect))
            if effect.outcome == EffectOutcome::Applied
                && effect
                    .result
                    .as_ref()
                    .is_some_and(|result| result.content().as_str().contains("first"))
    ));
    assert_eq!(reopened.projection().managed_mutations().len(), 2);
}
