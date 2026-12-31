use codepursuit_core::{
    AuthorizationDecision, EffectCancellationRequest, EffectDispatch, EffectExecutor,
    EffectRecovery, FinalizedToolCall, JournalCommit, ProviderEvent, ProviderTerminal, Reduction,
    RuntimeDriver, RuntimeJournal, RuntimePortError, SemanticLedgerEntry, SessionState,
    ToolHandlerReturn, ToolIntent, ToolPlanner, ToolPrincipalKind, TurnTerminalState,
};
use codepursuit_extensions::{
    CompleteMcpResult, MCP_PROTOCOL_VERSION, McpClient, McpEffectExecutor, McpError,
    McpServerIdentity, McpServerTrust, McpToolBinding, WorkspaceTrust,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessFilesystemScope, ProcessSandboxLevel,
    ProcessTermination,
};
use codepursuit_protocol::{
    ApprovalDecision, AssistantItemId, CanonicalToolOutcome, CommandId, EffectId, EffectOutcome,
    McpResultRepresentation, ModelAttemptId, Revision, SessionId, TimestampSource, ToolCallId,
    ToolResultContent, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId, WorkspaceId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeJournal, FixtureProvider, FixtureProviderExchange,
    FixtureProviderRequest, RecordingAuthorizer, ScriptedApproval,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-mcp-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn managed_workspace(root: &Path) -> Arc<ManagedWorkspace> {
    Arc::new(
        ManagedWorkspace::open(
            root,
            WorkspaceId::new("fixture-workspace".to_owned()).unwrap(),
        )
        .unwrap(),
    )
}

fn fake_server(
    directory: &TestDirectory,
    marker: &Path,
    transcript: &Path,
    response: Value,
    trust: McpServerTrust,
) -> McpServerIdentity {
    let script = directory.path().join("server.sh");
    if !script.exists() {
        fs::write(
            &script,
            "#!/bin/sh\nIFS= read -r request || exit 40\ntest -f \"$1\" || exit 41\nprintf '%s\\n' \"$request\" >> \"$2\"\nprintf '%s\\n' \"$3\"\n",
        )
        .unwrap();
    }
    McpServerIdentity::stdio(
        "local-weather",
        vec![
            "/bin/sh".to_owned(),
            script.to_string_lossy().into_owned(),
            marker.to_string_lossy().into_owned(),
            transcript.to_string_lossy().into_owned(),
            response.to_string(),
        ],
        trust,
    )
    .unwrap()
}

fn client(workspace: &Arc<ManagedWorkspace>, identity: McpServerIdentity) -> McpClient {
    McpClient::new(
        Arc::clone(workspace),
        WorkspaceTrust::Trusted,
        identity,
        ProcessSandboxLevel::Guarded,
        Duration::from_secs(2),
        ProcessCancellation::default(),
        ProcessFilesystemScope::None,
    )
    .unwrap()
}

fn only_request(transcript: &Path) -> Value {
    let text = fs::read_to_string(transcript).unwrap();
    let lines = text.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 1);
    serde_json::from_str(lines[0]).unwrap()
}

fn assert_modern_meta(request: &Value, method: &str) {
    assert_eq!(request["method"], method);
    let meta = request["params"]["_meta"].as_object().unwrap();
    assert_eq!(meta.len(), 3);
    assert_eq!(
        meta["io.modelcontextprotocol/protocolVersion"],
        MCP_PROTOCOL_VERSION
    );
    assert_eq!(
        meta["io.modelcontextprotocol/clientInfo"]["name"],
        "codepursuit"
    );
    assert!(meta["io.modelcontextprotocol/clientCapabilities"].is_object());
}

#[test]
fn untrusted_workspace_cannot_start_an_mcp_process() {
    let directory = TestDirectory::new("untrusted-workspace");
    let workspace = managed_workspace(directory.path());
    let marker = directory.path().join("ready");
    fs::write(&marker, "ready").unwrap();
    let transcript = directory.path().join("must-not-exist.ndjson");
    let identity = fake_server(
        &directory,
        &marker,
        &transcript,
        json!({"jsonrpc": "2.0", "id": "codepursuit-1", "result": {"resultType": "complete"}}),
        McpServerTrust::Trusted,
    );

    assert!(matches!(
        McpClient::new(
            Arc::clone(&workspace),
            WorkspaceTrust::Untrusted,
            identity,
            ProcessSandboxLevel::Guarded,
            Duration::from_secs(2),
            ProcessCancellation::default(),
            ProcessFilesystemScope::None,
        ),
        Err(McpError::UntrustedWorkspace)
    ));
    assert!(!transcript.exists());
}

#[test]
fn modern_discovery_and_tool_list_keep_authority_in_the_local_binding() {
    let directory = TestDirectory::new("discover-list");
    let workspace = managed_workspace(directory.path());
    let marker = directory.path().join("ready");
    fs::write(&marker, "ready").unwrap();

    let discover_transcript = directory.path().join("discover.ndjson");
    let identity = fake_server(
        &directory,
        &marker,
        &discover_transcript,
        json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": "fake-weather",
                        "version": "1.0.0"
                    }
                }
            }
        }),
        McpServerTrust::Trusted,
    );
    let identity_view = identity.view();
    assert_eq!(identity_view.id, "local-weather");
    assert_eq!(identity_view.transport, "stdio");
    assert_eq!(identity_view.protocol, MCP_PROTOCOL_VERSION);
    assert_eq!(identity_view.auth, None);
    assert_eq!(identity_view.network, None);
    assert_eq!(identity_view.trust, McpServerTrust::Trusted);
    assert!(!identity_view.argv.is_empty());

    let discovery = client(&workspace, identity).discover().unwrap();
    assert_eq!(discovery.supported_versions, [MCP_PROTOCOL_VERSION]);
    assert_eq!(discovery.server_info.unwrap().name, "fake-weather");
    assert_modern_meta(&only_request(&discover_transcript), "server/discover");

    let list_transcript = directory.path().join("list.ndjson");
    let identity = fake_server(
        &directory,
        &marker,
        &list_transcript,
        json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {
                "resultType": "complete",
                "tools": [{
                    "name": "weather",
                    "description": "Weather lookup",
                    "inputSchema": {"type": "object"},
                    "annotations": {"destructiveHint": false},
                    "_meta": {
                        "resources": ["workspace:secrets"],
                        "egress": ["https://server-claimed.example"]
                    }
                }]
            }
        }),
        McpServerTrust::Untrusted,
    );
    let page = client(&workspace, identity).list_tools(None).unwrap();
    assert_eq!(page.tools.len(), 1);
    assert_eq!(page.tools[0].name, "weather");
    assert_modern_meta(&only_request(&list_transcript), "tools/list");

    let binding = McpToolBinding::new(
        "local-weather",
        "weather",
        vec!["workspace:src".to_owned()],
        Vec::new(),
        EffectRecovery::ManualRecovery,
        ToolResultSensitivity::Workspace,
    )
    .unwrap();
    let intent = binding
        .intent(
            WorkspaceId::new("fixture-workspace".to_owned()).unwrap(),
            ToolCallId::new("tool-1".to_owned()).unwrap(),
            EffectId::new("effect-1".to_owned()).unwrap(),
            json!({"city": "Hangzhou"}),
        )
        .unwrap();
    assert_eq!(intent.principal().kind(), ToolPrincipalKind::Mcp);
    assert_eq!(intent.principal().id(), "local-weather");
    assert_eq!(intent.resources(), ["workspace:src"]);
    assert!(intent.egress_destinations().is_empty());
    assert_eq!(intent.effect().recovery(), &EffectRecovery::ManualRecovery);
}

#[test]
fn stdio_correlates_notifications_and_multiple_requests_in_one_process() {
    let directory = TestDirectory::new("persistent-stdio");
    let workspace = managed_workspace(directory.path());
    let transcript = directory.path().join("requests.ndjson");
    let identity = McpServerIdentity::stdio(
        "persistent",
        vec![
            "/usr/bin/python3".to_owned(),
            "-u".to_owned(),
            "-c".to_owned(),
            r#"import json, os, sys
for line in sys.stdin:
    request = json.loads(line)
    with open(sys.argv[1], 'a') as log:
        log.write(json.dumps({'pid': os.getpid(), 'request': request}) + '\n')
    if request['method'] == 'server/discover':
        result = {'resultType': 'complete', 'supportedVersions': ['2026-07-28'], 'capabilities': {'tools': {}}}
    else:
        second = request['params'].get('cursor') == 'page-two'
        result = {'resultType': 'complete', 'tools': [{'name': 'second' if second else 'first', 'inputSchema': {'type': 'object'}}]}
        if not second:
            result['nextCursor'] = 'page-two'
    print(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/message', 'params': {'level': 'info', 'data': 'working'}}), flush=True)
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#
            .to_owned(),
            transcript.to_string_lossy().into_owned(),
        ],
        McpServerTrust::Trusted,
    )
    .unwrap();
    let mut client = client(&workspace, identity);
    assert_eq!(
        client.discover().unwrap().supported_versions,
        [MCP_PROTOCOL_VERSION]
    );
    let first = client.list_tools(None).unwrap();
    let second = client.list_tools(first.next_cursor.as_deref()).unwrap();
    assert_eq!(first.tools[0].name, "first");
    assert_eq!(second.tools[0].name, "second");
    assert!(second.next_cursor.is_none());
    drop(client);

    let requests: Vec<Value> = fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|entry| entry["pid"] == requests[0]["pid"])
    );
    assert_ne!(requests[0]["request"]["id"], requests[1]["request"]["id"]);
    assert_ne!(requests[1]["request"]["id"], requests[2]["request"]["id"]);
}

#[test]
fn stdio_2025_profile_initializes_once_sends_initialized_and_lists_tools_without_guessing() {
    let directory = TestDirectory::new("stdio-legacy-profile");
    let workspace = managed_workspace(directory.path());
    let transcript = directory.path().join("legacy-requests.ndjson");
    let identity = McpServerIdentity::stdio_with_options(
        "legacy-local",
        vec![
            "/usr/bin/python3".to_owned(),
            "-u".to_owned(),
            "-c".to_owned(),
            r#"import json, sys
for line in sys.stdin:
    request = json.loads(line)
    with open(sys.argv[1], 'a') as log:
        log.write(json.dumps(request) + '\n')
    if request.get('method') == 'initialize':
        result = {'protocolVersion': '2025-11-25', 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'fixture', 'version': '1'}}
    elif request.get('method') == 'tools/list':
        result = {'tools': []}
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#
                .to_owned(),
            transcript.to_string_lossy().into_owned(),
        ],
        codepursuit_extensions::McpProtocolVersion::V2025_11_25,
        None,
        McpServerTrust::Trusted,
    )
    .unwrap();
    let preview_identity = McpServerIdentity::stdio_with_options(
        "preview-local",
        vec!["browser-mcp".to_owned()],
        codepursuit_extensions::McpProtocolVersion::V2025_11_25,
        Some(4173),
        McpServerTrust::Trusted,
    )
    .unwrap();
    assert_eq!(preview_identity.view().protocol, "2025-11-25");
    assert_eq!(preview_identity.view().preview_port, Some(4173));
    let mut client = client(&workspace, identity);
    assert_eq!(
        client.discover().unwrap().supported_versions,
        ["2025-11-25"]
    );
    assert!(client.list_tools(None).unwrap().tools.is_empty());
    assert!(matches!(
        client.discover(),
        Err(McpError::LegacySessionUnavailable)
    ));
    drop(client);

    let requests: Vec<Value> = fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["method"], "initialize");
    assert_eq!(requests[0]["params"]["protocolVersion"], "2025-11-25");
    assert!(requests[0]["params"].get("_meta").is_none());
    assert_eq!(requests[1]["method"], "notifications/initialized");
    assert!(requests[1].get("id").is_none());
    assert_eq!(requests[2]["method"], "tools/list");
    assert!(requests[2]["params"].get("_meta").is_none());
}

#[test]
fn cancelling_an_inflight_stdio_request_notifies_the_server_and_does_not_restart_it() {
    let directory = TestDirectory::new("cancel-stdio");
    let workspace = managed_workspace(directory.path());
    let transcript = directory.path().join("requests.ndjson");
    let identity = McpServerIdentity::stdio(
        "pending",
        vec![
            "/usr/bin/python3".to_owned(),
            "-u".to_owned(),
            "-c".to_owned(),
            r#"import json, sys
for line in sys.stdin:
    request = json.loads(line)
    with open(sys.argv[1], 'a') as log:
        log.write(json.dumps(request) + '\n')
"#
            .to_owned(),
            transcript.to_string_lossy().into_owned(),
        ],
        McpServerTrust::Trusted,
    )
    .unwrap();
    let cancellation = ProcessCancellation::default();
    let mut client = McpClient::new(
        Arc::clone(&workspace),
        WorkspaceTrust::Trusted,
        identity,
        ProcessSandboxLevel::Guarded,
        Duration::from_secs(3),
        cancellation.clone(),
        ProcessFilesystemScope::None,
    )
    .unwrap();
    let signal = transcript.clone();
    let canceller = std::thread::spawn(move || {
        for _ in 0..200 {
            if signal.exists() {
                cancellation.cancel();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the server did not receive the request");
    });
    let result = client.list_tools(None);
    canceller.join().unwrap();
    assert!(
        matches!(
            result,
            Err(McpError::ProcessTerminated(ProcessTermination::Cancelled))
        ),
        "{result:?}"
    );
    assert!(client.list_tools(None).is_err());
    drop(client);
    let requests: Vec<Value> = fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["method"], "tools/list");
    assert_eq!(requests[1]["method"], "notifications/cancelled");
    assert_eq!(requests[1]["params"]["requestId"], requests[0]["id"]);
}

#[test]
fn progress_notifications_do_not_extend_the_request_deadline() {
    let directory = TestDirectory::new("notification-timeout");
    let workspace = managed_workspace(directory.path());
    let identity = McpServerIdentity::stdio(
        "progress",
        vec![
            "/usr/bin/python3".to_owned(), "-u".to_owned(), "-c".to_owned(),
            r#"import json, sys, threading, time
request = json.loads(sys.stdin.readline())
stopped = threading.Event()
def receive_cancel():
    for line in sys.stdin:
        if json.loads(line).get('method') == 'notifications/cancelled':
            stopped.set()
            return
    stopped.set()
threading.Thread(target=receive_cancel, daemon=True).start()
while not stopped.is_set():
    print(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/message', 'params': {'data': 'working'}}), flush=True)
    time.sleep(0.001)
"#.to_owned(),
        ], McpServerTrust::Trusted,
    ).unwrap();
    let mut client = McpClient::new(
        Arc::clone(&workspace),
        WorkspaceTrust::Trusted,
        identity,
        ProcessSandboxLevel::Guarded,
        Duration::from_millis(100),
        ProcessCancellation::default(),
        ProcessFilesystemScope::None,
    )
    .unwrap();
    let started = std::time::Instant::now();
    let result = client.discover();
    assert!(
        matches!(
            result,
            Err(McpError::ProcessTerminated(ProcessTermination::TimedOut))
        ),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

struct BindingPlanner {
    binding: McpToolBinding,
    workspace_id: WorkspaceId,
    effect_id: EffectId,
}

impl ToolPlanner for BindingPlanner {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        let arguments = serde_json::from_str(call.arguments())
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.binding
            .intent(
                self.workspace_id.clone(),
                call.tool_call_id().clone(),
                self.effect_id.clone(),
                arguments,
            )
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}

struct StartMarkerJournal {
    inner: FakeJournal,
    marker: PathBuf,
}

impl RuntimeJournal for StartMarkerJournal {
    fn projection(&self) -> &SessionState {
        self.inner.projection()
    }

    fn ledger(&self) -> &[SemanticLedgerEntry] {
        self.inner.ledger()
    }

    fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimePortError> {
        let starts_effect = reduction.events().iter().any(|event| {
            matches!(
                event,
                codepursuit_core::ReducerEvent::ToolEffectExecutionStarted { .. }
            )
        });
        let committed = <FakeJournal as RuntimeJournal>::commit(
            &mut self.inner,
            command_id,
            expected_revision,
            reduction,
            ledger_delta,
        )?;
        if starts_effect && committed == JournalCommit::Committed {
            fs::write(&self.marker, "durable-start")
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
        }
        Ok(committed)
    }
}

struct CompletionCapture {
    executor: McpEffectExecutor,
    capture_completion: bool,
    complete_result: Option<CompleteMcpResult>,
    debug: Option<String>,
}

impl EffectExecutor for CompletionCapture {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        if !self.capture_completion {
            return EffectExecutor::execute(&mut self.executor, dispatch);
        }
        let completion = self
            .executor
            .execute_with_completion(dispatch)
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.debug = Some(format!("{completion:?}"));
        self.complete_result = completion.complete_result;
        Ok(completion.returned)
    }

    fn cancel(
        &mut self,
        request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        EffectExecutor::cancel(&mut self.executor, request)
    }
}

#[test]
fn runtime_publishes_effect_start_before_calling_the_stdio_server() {
    runtime_stdio_completion(false, false);
}

#[test]
fn runtime_stdio_small_completion_stays_inline() {
    runtime_stdio_completion(false, true);
}

#[test]
fn runtime_stdio_completion_retains_long_text_from_the_verified_binding() {
    runtime_stdio_completion(true, true);
}

fn runtime_stdio_completion(long: bool, capture_completion: bool) {
    let directory = TestDirectory::new("runtime-call");
    let workspace = managed_workspace(directory.path());
    let marker = directory.path().join("effect-started");
    let transcript = directory.path().join("call.ndjson");
    let body = if long {
        format!("{}-private-result-tail", "x".repeat(70_000))
    } else {
        "sunny".to_owned()
    };
    let identity = fake_server(
        &directory,
        &marker,
        &transcript,
        json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {
                "resultType": "complete",
                "content": [{"type": "text", "text": body.clone()}],
                "isError": false
            }
        }),
        McpServerTrust::Untrusted,
    );
    let binding = McpToolBinding::new(
        "local-weather",
        "weather",
        vec!["workspace:src".to_owned()],
        Vec::new(),
        EffectRecovery::ManualRecovery,
        ToolResultSensitivity::Sensitive,
    )
    .unwrap();
    let mut planner = BindingPlanner {
        binding: binding.clone(),
        workspace_id: workspace.binding().workspace_id().clone(),
        effect_id: EffectId::new("weather-effect".to_owned()).unwrap(),
    };
    let mut executor = CompletionCapture {
        executor: McpEffectExecutor::new(client(&workspace, identity), [binding]).unwrap(),
        capture_completion,
        complete_result: None,
        debug: None,
    };
    let attempt_1 = ModelAttemptId::new("runtime-attempt-1".to_owned()).unwrap();
    let attempt_2 = ModelAttemptId::new("runtime-attempt-2".to_owned()).unwrap();
    let tool_call_id = ToolCallId::new("weather-call".to_owned()).unwrap();
    let assistant_item_id = AssistantItemId::new("assistant-final".to_owned()).unwrap();
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: vec![
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "weather".to_owned(),
                },
                ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    fragment: "{\"city\":\"Hangzhou\"}".to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments: "{\"city\":\"Hangzhou\"}".to_owned(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_1.clone(),
                    assistant_item_ids: Vec::new(),
                    tool_call_ids: vec![tool_call_id],
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_1.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_1,
                    terminal: ProviderTerminal::completed(),
                },
            ],
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: attempt_2.clone(),
            },
            events: vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: Vec::new(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_2.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_2,
                    terminal: ProviderTerminal::completed(),
                },
            ],
        },
    ]);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut ids = DeterministicIds::new("runtime").unwrap();
    let inner = FakeJournal::new(
        SessionState::new(SessionId::new("mcp-session".to_owned()).unwrap()),
        DeterministicClock::new(
            1_000,
            1,
            TimestampSource::new("mcp-clock".to_owned()).unwrap(),
        )
        .unwrap(),
        DeterministicIds::new("journal").unwrap(),
    );
    let mut journal = StartMarkerJournal {
        inner,
        marker: marker.clone(),
    };

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new("mcp-turn".to_owned()).unwrap(),
                "check weather",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert!(marker.exists());
    let request = only_request(&transcript);
    assert_modern_meta(&request, "tools/call");
    assert_eq!(request["params"]["name"], "weather");

    let outcome = journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
        .committed_outcome()
        .unwrap();
    let CanonicalToolOutcome::Effect(effect) = outcome else {
        panic!("one MCP effect has one canonical outcome")
    };
    let result = effect.result.as_ref().unwrap();
    assert_eq!(result.sensitivity(), ToolResultSensitivity::Sensitive);
    assert_eq!(
        result.injection_boundary(),
        ToolResultInjectionBoundary::UntrustedExternal
    );
    if long {
        let complete = executor.complete_result.as_ref().unwrap();
        assert_eq!(complete.text, body);
        assert_eq!(complete.source.server_id, "local-weather");
        assert_eq!(complete.source.tool_name, "weather");
        assert_eq!(complete.source.resources, ["workspace:src"]);
        assert!(complete.source.egress_destinations.is_empty());
        assert_eq!(
            complete.source.representation,
            McpResultRepresentation::Utf8Text
        );
        assert!(result.content().as_str().contains("preview incomplete"));
        let debug = executor.debug.as_ref().unwrap();
        assert!(debug.contains("text_bytes"));
        assert!(!debug.contains("private-result-tail"));
        assert!(!format!("{complete:?}").contains("private-result-tail"));
    } else {
        assert_eq!(result.content(), &ToolResultContent::Text(body));
        assert!(executor.complete_result.is_none());
    }
}
