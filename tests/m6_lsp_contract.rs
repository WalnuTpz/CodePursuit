#[path = "support/cli_approval.rs"]
mod cli_approval;
#[path = "support/scripted_tools.rs"]
mod scripted_tools;
use codepursuit::{
    CancellableProviderPort, CliOptions, Product, ProductConfig, ProductViewContent, RunExit,
    RuntimeCommand, SessionRuntime, encode_command_jsonl, encode_local_approval_command_jsonl,
    serve_cli, serve_headless, serve_headless_with_local_approvals,
};
use codepursuit_core::{
    AuthorizationDecision, ContextFragmentContent, IntentDigest, ProviderCancellationOutcome,
    ProviderEvent, ProviderPort, ProviderRequest, RuntimePortError, ToolCallState, ToolEffectPhase,
    ToolPrincipalKind, WorkspaceRelativePathV1,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{
    ApprovalDecision, CanonicalToolOutcome, CommandId, EffectOutcome, ModelAttemptId, SessionId,
    ToolNotExecutedReason, TurnId, WorkspaceId,
};
use scripted_tools::{ScriptedProvider, outcome_texts, run};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEST_KEY: &str = "CODEPURSUIT_LSP_CONTRACT_TEST_KEY";
const SERVER: &str = include_str!("support/lsp_fixture.py");

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-product-lsp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        fs::create_dir(fixture.0.join("workspace")).unwrap();
        fs::write(fixture.0.join("workspace/server.py"), SERVER).unwrap();
        fs::write(
            fixture.0.join("workspace/main.py"),
            "from lib import answer\nprint(answer())\n",
        )
        .unwrap();
        fs::write(
            fixture.0.join("workspace/lib.py"),
            "def answer():\n    return 42\n",
        )
        .unwrap();
        fixture
    }
    fn config(&self, servers: Value, approval: &str) -> ProductConfig {
        self.config_with_rust_toolchain(servers, approval, None)
    }

    fn config_with_rust_toolchain(
        &self,
        servers: Value,
        approval: &str,
        rust: Option<&Path>,
    ) -> ProductConfig {
        ProductConfig::from_json(&json!({
            "schema_version":2, "database_path":self.0.join("session.db"), "workspace_root":self.0.join("workspace"),
            "session_id":"lsp-product-session", "workspace_id":"lsp-product-workspace",
            "provider":{"kind":"anthropic", "origin":"https://provider.invalid", "base_path":"/v1", "destination_fingerprint":"fixture", "api_revision":"fixture", "model":"fixture", "transport_options_fingerprint":"fixture", "credential_env":TEST_KEY},
            "builtin_policy":"read_only", "approval_policy":approval, "instruction_policy":"disabled",
            "process_toolchains":rust.map(|path| json!({"rust":path})),
            "lsp_servers":servers, "egress":{"expires_at_unix_ms":u64::MAX}
        }).to_string()).unwrap()
    }

    fn read_version(&self, path: &str) -> String {
        let workspace = ManagedWorkspace::open(
            self.0.join("workspace"),
            WorkspaceId::new("lsp-product-workspace").unwrap(),
        )
        .unwrap();
        workspace
            .read_file_metadata(&WorkspaceRelativePathV1::new(path).unwrap())
            .unwrap()
            .read_version()
            .to_owned()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn servers() -> Value {
    json!([{"id":"python", "command":["python3", "-u", "server.py"], "language_id":"python"}])
}
fn position(read_version: &str) -> Value {
    json!({"path":"main.py", "line":1, "character":8, "read_version":read_version})
}
fn child(test: &str) -> bool {
    if std::env::var(TEST_KEY).as_deref() == Ok("local-fixture-only") {
        return true;
    }
    let result = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(TEST_KEY, "local-fixture-only")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    false
}

struct ChildTempRoot(PathBuf);

impl Drop for ChildTempRoot {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn child_with_temp_root(test: &str) -> bool {
    if std::env::var(TEST_KEY).as_deref() == Ok("local-fixture-only") {
        return true;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "codepursuit-lsp-child-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).unwrap();
    let root = ChildTempRoot(root);
    let result = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(TEST_KEY, "local-fixture-only")
        .env("TMPDIR", &root.0)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stdout}\n{stderr}");
    print!("{stdout}");
    eprint!("{stderr}");
    false
}

struct BoundedChild(Child);

impl Drop for BoundedChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn child_with_bounded_temp_root(test: &str) -> bool {
    if std::env::var(TEST_KEY).as_deref() == Ok("local-fixture-only") {
        return true;
    }

    let root = tempfile::tempdir().unwrap();
    let output_path = root.path().join("child-output");
    let output = fs::File::create(&output_path).unwrap();
    let mut child = BoundedChild(
        Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture"])
            .env(TEST_KEY, "local-fixture-only")
            .env("TMPDIR", root.path())
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(75);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.0.kill().expect("kill timed-out LSP test child");
            child.0.wait().expect("reap timed-out LSP test child");
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(child);
    let output = fs::read(&output_path).unwrap();
    root.close().expect("remove LSP test child fixture");
    let output = String::from_utf8_lossy(&output);
    let status = status.unwrap_or_else(|| panic!("LSP test child timed out after 75s:\n{output}"));
    assert!(status.success(), "LSP test child failed:\n{output}");
    print!("{output}");
    false
}

#[derive(Default)]
struct DirectoryRecordingProvider {
    scripted: ScriptedProvider,
    directories_at_send: Vec<Vec<String>>,
}

impl ProviderPort for DirectoryRecordingProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.directories_at_send.push(
            self.scripted
                .tool_directory
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect(),
        );
        self.scripted.send(request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.scripted.cancel(attempt_id)
    }
}

impl CancellableProviderPort for DirectoryRecordingProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.scripted.set_tool_directory(tools)
    }
}

fn set_cli_plan_mode<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    command: &str,
) -> (RunExit, String) {
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(format!("{command}\n/plan status\n/exit\n").into_bytes()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    (exit, String::from_utf8(diagnostics).unwrap())
}

fn enter_plan_if_requested(
    runtime: &mut SessionRuntime,
    provider: &mut ScriptedProvider,
    plan: bool,
) {
    if plan {
        let (exit, diagnostics) = set_cli_plan_mode(runtime, provider, "/plan on");
        assert_eq!(exit, RunExit::Success, "{diagnostics}");
        assert!(
            diagnostics.contains("Collaboration mode: plan"),
            "{diagnostics}"
        );
    }
}

#[derive(Debug)]
struct DefinitionObservation {
    exit: RunExit,
    directories: Vec<Vec<String>>,
    call: Option<ToolCallState>,
    provider_outcomes: Vec<CanonicalToolOutcome>,
    output: String,
    diagnostics: String,
}

fn observe_definition(
    runtime: &mut SessionRuntime,
    provider: &mut DirectoryRecordingProvider,
    query: &Value,
) -> DefinitionObservation {
    let first_request = provider.scripted.requests.len();
    provider
        .scripted
        .calls
        .push_back(("lsp.python.definition", query.clone()));
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: Some("locate the definition of answer".to_owned()),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    let call = runtime
        .projection()
        .current_turn()
        .and_then(|turn| {
            turn.attempts()
                .iter()
                .flat_map(|attempt| attempt.tool_calls())
                .find(|call| call.proposal().name() == "lsp.python.definition")
        })
        .cloned();
    let provider_outcomes = provider.scripted.requests[first_request..]
        .iter()
        .flat_map(|request| match request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context.fragments().iter()
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        })
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                tool_call_id,
                outcome,
                ..
            } if call
                .as_ref()
                .is_some_and(|call| call.tool_call_id() == tool_call_id) =>
            {
                Some(outcome.clone())
            }
            _ => None,
        })
        .collect();
    DefinitionObservation {
        exit,
        directories: provider.directories_at_send[first_request..].to_vec(),
        call,
        provider_outcomes,
        output: String::from_utf8(output).unwrap(),
        diagnostics: String::from_utf8(diagnostics).unwrap(),
    }
}

fn assert_definition_applied(observation: &DefinitionObservation, query: &Value) {
    assert_eq!(
        observation.exit,
        RunExit::Success,
        "{}\n{}",
        observation.output,
        observation.diagnostics
    );
    let call = observation.call.as_ref().expect("definition was proposed");
    assert_eq!(
        serde_json::from_str::<Value>(call.proposal().finalized_arguments()).unwrap(),
        *query
    );
    let intent = call.intent().expect("definition has a canonical intent");
    assert_eq!(intent.principal().kind(), ToolPrincipalKind::Lsp);
    assert_eq!(intent.principal().id(), "python");
    assert_eq!(intent.normalized_operation(), "lsp.definition.v1");
    assert_eq!(intent.resources(), &["workspace:main.py".to_owned()]);
    assert!(intent.egress_destinations().is_empty());
    let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(arguments["document"]["read_version"], query["read_version"]);
    assert_eq!(call.authorization(), Some(AuthorizationDecision::Allowed));
    assert_eq!(
        call.approval().and_then(|approval| approval.decision()),
        Some(ApprovalDecision::AllowOnce)
    );
    assert_eq!(call.effects().len(), 1);
    assert_eq!(
        call.effects()[0].phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
    );
    let Some(CanonicalToolOutcome::Effect(effect)) = call.committed_outcome() else {
        panic!("definition must commit an effect: {observation:?}");
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    assert_eq!(&effect.effect_id, call.effects()[0].effect_id());
    assert_eq!(effect.result.as_ref(), call.effects()[0].result());
    assert_eq!(observation.provider_outcomes.len(), 1);
    assert_eq!(
        observation.provider_outcomes.first(),
        call.committed_outcome()
    );
    let result: Value =
        serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
    assert_eq!(result["query"], "definition");
    assert_eq!(result["document"]["path"], "main.py");
    assert_eq!(result["document"]["read_version"], query["read_version"]);
    assert_eq!(result["position"], json!({"line":1, "character":8}));
    assert_eq!(
        result["result"],
        json!([{
            "uri":"file:///workspace/lib.py",
            "range":{"start":{"line":0,"character":4},"end":{"line":0,"character":10}}
        }])
    );
}

fn observed_lsp_calls(runtime: &SessionRuntime, provider: &ScriptedProvider) -> Vec<ToolCallState> {
    let calls: Vec<_> = runtime
        .projection()
        .current_turn()
        .unwrap()
        .attempts()
        .iter()
        .flat_map(|attempt| attempt.tool_calls())
        .filter(|call| {
            matches!(
                call.proposal().name(),
                "lsp.python.definition" | "lsp.python.references"
            )
        })
        .cloned()
        .collect();
    let context = match provider.requests.last().unwrap() {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    for call in &calls {
        let observed = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                ContextFragmentContent::ToolOutcome {
                    tool_call_id,
                    outcome,
                    ..
                } if tool_call_id == call.tool_call_id() => Some(outcome),
                _ => None,
            });
        assert_eq!(observed, call.committed_outcome(), "{call:?}");
        assert!(
            observed.is_some(),
            "the provider must receive the outcome: {call:?}"
        );
    }
    calls
}

fn assert_lsp_version_rejected(
    call: &ToolCallState,
    operation: &str,
    query: &Value,
    missing: bool,
) {
    assert_eq!(call.proposal().name(), operation);
    assert_eq!(
        serde_json::from_str::<Value>(call.proposal().finalized_arguments()).unwrap(),
        *query
    );
    assert!(call.intent().is_none(), "{call:?}");
    assert!(call.effects().is_empty(), "{call:?}");
    let Some(CanonicalToolOutcome::NotExecuted(outcome)) = call.committed_outcome() else {
        panic!("expected a planning rejection: {call:?}");
    };
    let ToolNotExecutedReason::ProposalRejected { message } = &outcome.reason else {
        panic!("expected a proposal rejection: {call:?}");
    };
    let message = message.to_lowercase();
    assert!(message.contains("read_version"), "{message}");
    if missing {
        assert!(
            message.contains("require") || message.contains("missing"),
            "{message}"
        );
    } else {
        assert!(
            message.contains("match") || message.contains("changed"),
            "{message}"
        );
    }
}

fn assert_versioned_lsp_applied(
    call: &ToolCallState,
    operation: &str,
    query: &Value,
    version: &str,
    location: &Value,
) {
    assert_eq!(call.proposal().name(), operation);
    assert_eq!(
        serde_json::from_str::<Value>(call.proposal().finalized_arguments()).unwrap(),
        *query
    );
    let intent = call.intent().expect("query has a canonical intent");
    let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(arguments["document"]["read_version"], version);
    assert_eq!(call.effects().len(), 1, "{call:?}");
    let Some(CanonicalToolOutcome::Effect(effect)) = call.committed_outcome() else {
        panic!("expected an applied query: {call:?}");
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied, "{call:?}");
    let result: Value = serde_json::from_str(effect.result.as_ref().unwrap().content().as_str())
        .expect("LSP query returns JSON");
    assert_eq!(result["document"]["read_version"], version);
    assert_eq!(result["position"], json!({"line":1, "character":7}));
    assert_eq!(&result["result"][0], location);
}

#[test]
fn lsp_definition_is_available_and_applied_in_plan_and_build_after_cli_mode_switch() {
    const TEST: &str =
        "lsp_definition_is_available_and_applied_in_plan_and_build_after_cli_mode_switch";
    if !child_with_temp_root(TEST) {
        return;
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("workspace/main.py"),
        "from lib import answer\nprint((answer()))\n",
    )
    .unwrap();
    let read_version = fixture.read_version("main.py");
    let mut configured = servers();
    configured[0]["command"]
        .as_array_mut()
        .unwrap()
        .push(json!("--checked-cross-module"));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = DirectoryRecordingProvider::default();
    let query = position(&read_version);
    let runtime = product.parts_mut().0;

    let plan_switch = set_cli_plan_mode(runtime, &mut provider, "/plan on");
    let plan = observe_definition(runtime, &mut provider, &query);
    let build_switch = set_cli_plan_mode(runtime, &mut provider, "/plan off");
    let build = observe_definition(runtime, &mut provider, &query);

    eprintln!("Plan switch: {plan_switch:?}\nPlan observation: {plan:?}");
    eprintln!("Build switch: {build_switch:?}\nBuild observation: {build:?}");

    assert_eq!(plan_switch.0, RunExit::Success);
    assert!(plan_switch.1.contains("Collaboration mode: plan"));
    assert_eq!(build_switch.0, RunExit::Success);
    assert!(build_switch.1.contains("Collaboration mode: build"));
    assert!(!build.directories.is_empty(), "{build:?}");
    assert!(
        build
            .directories
            .iter()
            .all(|directory| directory.iter().any(|name| name == "lsp.python.definition")),
        "{build:?}"
    );
    assert_definition_applied(&build, &query);

    let plan_call = plan.call.as_ref().expect("Plan definition was proposed");
    assert_eq!(plan.provider_outcomes.len(), 1, "{plan:?}");
    assert_eq!(
        plan.provider_outcomes.first(),
        plan_call.committed_outcome(),
        "{plan:?}"
    );
    if let Some(CanonicalToolOutcome::NotExecuted(outcome)) = plan_call.committed_outcome() {
        assert_eq!(
            plan_call.authorization(),
            Some(AuthorizationDecision::Denied)
        );
        assert_eq!(outcome.reason, ToolNotExecutedReason::AuthorizationDenied);
        assert!(plan_call.effects().is_empty());
    }

    assert!(!plan.directories.is_empty(), "{plan:?}");
    assert!(
        plan.directories
            .iter()
            .all(|directory| directory.iter().any(|name| name == "lsp.python.definition")),
        "{plan:?}"
    );
    assert_definition_applied(&plan, &query);

    for (mode, observation) in [("plan", &plan), ("build", &build)] {
        for directory in &observation.directories {
            let mut names: Vec<_> = directory
                .iter()
                .filter_map(|name| name.strip_prefix("lsp.python."))
                .collect();
            names.sort_unstable();
            assert_eq!(
                names,
                ["definition", "diagnostics", "hover", "references"],
                "{mode}"
            );
        }
    }
}

#[test]
fn lsp_initializes_after_writing_over_64_mib_of_scratch_and_resolves_definition() {
    const TEST: &str =
        "lsp_initializes_after_writing_over_64_mib_of_scratch_and_resolves_definition";
    const INITIALIZE: &str = "request = read()\nassert request['method'] == 'initialize'\n";
    const SCRATCH_INITIALIZE: &str = r#"request = read()
assert request['method'] == 'initialize'
try:
    scratch_path = Path('/tmp/lsp-scratch.bin')
    chunk = b'\xa5' * (1024 * 1024)
    with scratch_path.open('wb') as scratch:
        for _ in range(80):
            written = scratch.write(chunk)
            assert written == len(chunk)
    scratch_stat = scratch_path.stat()
    assert scratch_stat.st_size == 80 * 1024 * 1024
    assert scratch_stat.st_blocks * 512 >= scratch_stat.st_size
except (OSError, AssertionError) as error:
    write({'jsonrpc':'2.0', 'id':request['id'], 'error':{
        'code':-32001, 'message':f'scratch initialization failed: {error}'}})
    sys.stdin.buffer.read(1)
    sys.exit(1)
"#;

    if !child_with_bounded_temp_root(TEST) {
        return;
    }
    assert_eq!(SERVER.matches(INITIALIZE).count(), 1);
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("workspace/server.py"),
        SERVER.replacen(INITIALIZE, SCRATCH_INITIALIZE, 1),
    )
    .unwrap();
    fs::write(
        fixture.0.join("workspace/main.py"),
        "from lib import answer\nprint((answer()))\n",
    )
    .unwrap();
    let mut configured = servers();
    configured[0]["command"]
        .as_array_mut()
        .unwrap()
        .push(json!("--checked-cross-module"));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = DirectoryRecordingProvider::default();
    let mut status = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(b"/lsp\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut status,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(provider.scripted.requests.is_empty());
    let status = String::from_utf8(status).unwrap();
    if status.contains("Strong bubblewrap enforcement is unavailable")
        && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none()
    {
        eprintln!("SKIP: {status}");
        return;
    }
    assert!(
        !status.contains("lsp.server_unavailable"),
        "LSP initialization failed after the scratch write:\n{status}"
    );
    assert!(
        status.contains("lsp.python.definition"),
        "definition unavailable after scratch initialization:\n{status}"
    );

    provider.scripted.calls.push_back((
        "workspace.read",
        json!({"schema_version":1, "path":"main.py"}),
    ));
    let mut read_diagnostics = Vec::new();
    let read_exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut read_diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: Some("read the source before navigation".to_owned()),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    let read_diagnostics = String::from_utf8(read_diagnostics).unwrap();
    assert_eq!(read_exit, RunExit::Success, "{read_diagnostics}");
    let reads = outcome_texts(&provider.scripted);
    assert_eq!(reads.len(), 1, "{reads:?}; {read_diagnostics}");
    assert_eq!(reads[0].0, EffectOutcome::Applied, "{reads:?}");
    assert!(
        reads[0]
            .1
            .contains("1: from lib import answer\n2: print((answer()))"),
        "{reads:?}"
    );
    let read_version = reads[0]
        .1
        .lines()
        .find_map(|line| line.strip_prefix("read_version: "))
        .expect("workspace.read returns its observed file version")
        .to_owned();
    let query = position(&read_version);
    let observation = observe_definition(product.parts_mut().0, &mut provider, &query);
    assert_definition_applied(&observation, &query);
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/lib.py")).unwrap(),
        "def answer():\n    return 42\n"
    );
    eprintln!("LSP initialized after writing 80 MiB of scratch and resolved definition");
}

#[test]
fn lsp_queries_use_readonly_workspace_and_survive_product_reopen() {
    if !child_with_temp_root("lsp_queries_use_readonly_workspace_and_survive_product_reopen") {
        return;
    }
    for plan in [false, true] {
        exercise_lsp_queries_and_reopen(plan);
    }
}

fn exercise_lsp_queries_and_reopen(plan: bool) {
    let fixture = Fixture::new();
    let read_version = fixture.read_version("main.py");
    let mut product = Product::open_or_create(
        fixture.config(servers(), "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("lsp.python.definition", position(&read_version)),
            ("lsp.python.references", position(&read_version)),
            ("lsp.python.diagnostics", json!({"path":"main.py"})),
            (
                "workspace.read",
                json!({"schema_version":1, "path":"lib.py"}),
            ),
        ]),
        ..Default::default()
    };
    let (runtime, _, _) = product.parts_mut();
    enter_plan_if_requested(runtime, &mut provider, plan);
    let turn_id = TurnId::new("lsp-headless-turn").unwrap();
    let command = encode_command_jsonl(
        SessionId::new("lsp-product-session").unwrap(),
        Some(turn_id.clone()),
        runtime.cursor(),
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("lsp-start").unwrap(),
            expected_revision: runtime.projection().revision(),
            turn_id,
            input: "inspect cross-file definitions and diagnostics".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    let mut output = Vec::new();
    serve_headless(
        runtime,
        &mut provider,
        Cursor::new(command.into_bytes()),
        &mut output,
    )
    .unwrap();
    let recorded_effects = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["payload"]["event"]["kind"] == "EffectOutcomeRecorded")
        .count();
    assert_eq!(recorded_effects, 4);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 4, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .all(|(outcome, _)| *outcome == EffectOutcome::Applied),
        "{outcomes:?}"
    );
    assert!(outcomes[0].1.contains("file:///workspace/lib.py"));
    assert!(outcomes[1].1.contains("file:///workspace/lib.py"));
    assert!(outcomes[2].1.contains("示例诊断"));
    assert!(outcomes[3].1.contains("def answer"));
    let cursor = runtime.cursor();
    let before = serde_json::to_value(runtime.product_view()).unwrap();
    drop(product);
    let mut product = Product::open_existing(
        fixture.config(servers(), "allow_once"),
        SessionId::new("lsp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    assert_eq!(runtime.cursor(), cursor);
    assert_eq!(
        serde_json::to_value(runtime.product_view()).unwrap()["items"],
        before["items"]
    );
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/lib.py")).unwrap(),
        "def answer():\n    return 42\n"
    );
}

#[test]
fn lsp_definition_does_not_navigate_stale_workspace_read_position() {
    if !child_with_temp_root("lsp_definition_does_not_navigate_stale_workspace_read_position") {
        return;
    }
    let fixture = Fixture::new();
    let workspace = fixture.0.join("workspace");
    fs::write(
        workspace.join("lib.py"),
        "def answer():\n    return 42\n\ndef other():\n    return 84\n",
    )
    .unwrap();
    let other_file_version = fixture.read_version("lib.py");
    let mut configured = servers();
    configured[0]["command"]
        .as_array_mut()
        .unwrap()
        .push(json!("--checked-cross-module"));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([(
            "workspace.read",
            json!({"schema_version":1, "path":"main.py"}),
        )]),
        ..Default::default()
    };
    run(product.parts_mut().0, &mut provider);
    let reads = outcome_texts(&provider);
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0].0, EffectOutcome::Applied, "{reads:?}");
    let original_read = reads[0].1.clone();
    assert!(
        original_read.contains("1: from lib import answer\n2: print(answer())"),
        "{original_read}"
    );
    let original_version = original_read
        .lines()
        .find_map(|line| line.strip_prefix("read_version: "))
        .expect("workspace.read returns its observed file version")
        .to_owned();
    assert_ne!(original_version, other_file_version);
    let missing = json!({"path":"main.py", "line":1, "character":7});
    let wrong_file =
        json!({"path":"main.py", "line":1, "character":7, "read_version":other_file_version});
    let original =
        json!({"path":"main.py", "line":1, "character":7, "read_version":original_version});

    let first_request = provider.requests.len();
    provider.calls.extend([
        ("lsp.python.definition", missing.clone()),
        ("lsp.python.references", missing.clone()),
        ("lsp.python.definition", wrong_file.clone()),
        ("lsp.python.references", wrong_file.clone()),
        ("lsp.python.definition", original.clone()),
        ("lsp.python.references", original.clone()),
    ]);
    run(product.parts_mut().0, &mut provider);
    let context = match &provider.requests[first_request] {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    assert!(
        context
            .fragments()
            .iter()
            .any(|fragment| match fragment.content() {
                ContextFragmentContent::ToolOutcome {
                    outcome: CanonicalToolOutcome::Effect(effect),
                    ..
                } =>
                    effect.outcome == EffectOutcome::Applied
                        && effect.result.as_ref().is_some_and(|result| {
                            result.content().as_str() == original_read.as_str()
                        }),
                _ => false,
            }),
        "the provider must see the original workspace.read"
    );
    let calls = observed_lsp_calls(product.parts_mut().0, &provider);
    assert_eq!(calls.len(), 6, "{calls:?}");
    for (call, operation) in calls[..2]
        .iter()
        .zip(["lsp.python.definition", "lsp.python.references"])
    {
        assert_lsp_version_rejected(call, operation, &missing, true);
    }
    for (call, operation) in calls[2..4]
        .iter()
        .zip(["lsp.python.definition", "lsp.python.references"])
    {
        assert_lsp_version_rejected(call, operation, &wrong_file, false);
    }
    let answer_location = json!({
        "uri":"file:///workspace/lib.py",
        "range":{"start":{"line":0,"character":4},"end":{"line":0,"character":10}}
    });
    for (call, operation) in calls[4..]
        .iter()
        .zip(["lsp.python.definition", "lsp.python.references"])
    {
        assert_versioned_lsp_applied(
            call,
            operation,
            &original,
            &original_version,
            &answer_location,
        );
    }

    fs::write(
        workspace.join("main.py"),
        "from lib import other\nprint(other())\n",
    )
    .unwrap();
    provider.calls.extend([
        ("lsp.python.definition", original.clone()),
        ("lsp.python.references", original.clone()),
        (
            "workspace.read",
            json!({"schema_version":1, "path":"main.py"}),
        ),
    ]);
    run(product.parts_mut().0, &mut provider);
    let calls = observed_lsp_calls(product.parts_mut().0, &provider);
    assert_eq!(calls.len(), 2, "{calls:?}");
    for (call, operation) in calls
        .iter()
        .zip(["lsp.python.definition", "lsp.python.references"])
    {
        assert_lsp_version_rejected(call, operation, &original, false);
    }
    let reads = outcome_texts(&provider);
    let (read_outcome, current_read) = reads
        .iter()
        .find(|(_, text)| text.contains("1: from lib import other\n2: print(other())"))
        .expect("the new workspace.read has an effect");
    assert_eq!(*read_outcome, EffectOutcome::Applied, "{reads:?}");
    assert!(
        current_read.contains("1: from lib import other\n2: print(other())"),
        "{current_read}"
    );
    let current_version = current_read
        .lines()
        .find_map(|line| line.strip_prefix("read_version: "))
        .expect("workspace.read returns the current file version")
        .to_owned();
    assert_ne!(current_version, original_version);
    let current =
        json!({"path":"main.py", "line":1, "character":7, "read_version":current_version});
    provider.calls.extend([
        ("lsp.python.definition", current.clone()),
        ("lsp.python.references", current.clone()),
    ]);
    run(product.parts_mut().0, &mut provider);
    let calls = observed_lsp_calls(product.parts_mut().0, &provider);
    assert_eq!(calls.len(), 2, "{calls:?}");
    let other_location = json!({
        "uri":"file:///workspace/lib.py",
        "range":{"start":{"line":3,"character":4},"end":{"line":3,"character":9}}
    });
    for (call, operation) in calls
        .iter()
        .zip(["lsp.python.definition", "lsp.python.references"])
    {
        assert_versioned_lsp_applied(call, operation, &current, &current_version, &other_location);
    }
}

#[test]
fn lsp_definition_and_references_accept_large_unicode_python_documents() {
    if !child("lsp_definition_and_references_accept_large_unicode_python_documents") {
        return;
    }
    let fixture = Fixture::new();
    let workspace = fixture.0.join("workspace");
    fs::write(
        workspace.join("small.py"),
        "from lib import answer\nprint('😀', answer())\n",
    )
    .unwrap();
    fs::write(
        workspace.join("lib.py"),
        "# 跨模块定义\n\ndef answer():\n    return 42\n",
    )
    .unwrap();
    let padding_lines = 3_600;
    let source = format!(
        "from lib import answer\n{}print('😀', answer())\n",
        "padding = '示例😀'\n".repeat(padding_lines)
    );
    assert!(source.len() > 64 * 1024 && source.len() < 100 * 1024);
    let source_size = source.len();
    fs::write(workspace.join("main.py"), source).unwrap();
    let main_version = fixture.read_version("main.py");
    let small_version = fixture.read_version("small.py");

    let mut configured = servers();
    configured[0]["command"]
        .as_array_mut()
        .unwrap()
        .push(json!("--checked-cross-module"));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let query = json!({"path":"main.py", "line":padding_lines + 1, "character":13, "read_version":main_version});
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            (
                "lsp.python.definition",
                json!({"path":"small.py", "line":1, "character":13, "read_version":small_version}),
            ),
            ("lsp.python.definition", query.clone()),
            ("lsp.python.references", query),
        ]),
        ..Default::default()
    };
    let (_, diagnostics) = run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    let view = serde_json::to_string(&product.parts_mut().0.product_view()).unwrap();
    assert!(
        !outcomes.is_empty(),
        "small-file LSP preflight produced no outcome: {view}; {diagnostics}"
    );
    assert_eq!(
        outcomes[0].0,
        EffectOutcome::Applied,
        "small-file LSP preflight failed: {outcomes:?}; {view}; {diagnostics}"
    );
    let definition_location = json!({
        "uri":"file:///workspace/lib.py",
        "range":{"start":{"line":2,"character":4},"end":{"line":2,"character":10}}
    });
    let preflight: Value = serde_json::from_str(&outcomes[0].1).unwrap();
    assert_eq!(preflight["query"], "definition");
    assert_eq!(preflight["document"]["read_version"], small_version);
    assert_eq!(preflight["result"], json!([definition_location.clone()]));
    assert_eq!(
        outcomes.len(),
        3,
        "small-file LSP preflight succeeded; expected both large-file results: {outcomes:?}; {view}; {diagnostics}"
    );
    assert_eq!(
        outcomes[1].0,
        EffectOutcome::Applied,
        "{outcomes:?}; {view}"
    );
    assert_eq!(
        outcomes[2].0,
        EffectOutcome::Applied,
        "{outcomes:?}; {view}"
    );
    let definition: Value = serde_json::from_str(&outcomes[1].1).unwrap();
    assert_eq!(definition["query"], "definition");
    assert_eq!(definition["result"], json!([definition_location.clone()]));
    assert_eq!(definition["document"]["path"], "main.py");
    assert_eq!(definition["document"]["size_bytes"], source_size);
    assert_eq!(definition["document"]["read_version"], main_version);
    assert_eq!(definition["document_sync"], "did_open");
    assert_eq!(
        definition["position"],
        json!({"line":padding_lines + 1,"character":13})
    );
    let references: Value = serde_json::from_str(&outcomes[2].1).unwrap();
    assert_eq!(references["query"], "references");
    assert_eq!(references["document"], definition["document"]);
    assert_eq!(references["document_sync"], "did_open");
    assert_eq!(references["position"], definition["position"]);
    assert_eq!(
        references["result"],
        json!([
            definition_location,
            {"uri":"file:///workspace/main.py", "range":{
                "start":{"line":0,"character":16},"end":{"line":0,"character":22}
            }},
            {"uri":"file:///workspace/main.py", "range":{
                "start":{"line":padding_lines + 1,"character":12},
                "end":{"line":padding_lines + 1,"character":18}
            }}
        ])
    );
}

#[test]
fn disconnected_lsp_returns_a_failure_and_builtin_work_continues() {
    if !child("disconnected_lsp_returns_a_failure_and_builtin_work_continues") {
        return;
    }
    let fixture = Fixture::new();
    let read_version = fixture.read_version("main.py");
    let mut configured = servers();
    configured[0]["command"]
        .as_array_mut()
        .unwrap()
        .push(json!("--disconnect"));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("lsp.python.definition", position(&read_version)),
            (
                "workspace.read",
                json!({"schema_version":1,"path":"lib.py"}),
            ),
        ]),
        ..Default::default()
    };
    run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes[0].0, EffectOutcome::Failed, "{outcomes:?}");
    assert_eq!(outcomes[1].0, EffectOutcome::Applied);
}

#[test]
fn ordinary_lsp_query_error_keeps_the_connection_usable() {
    if !child("ordinary_lsp_query_error_keeps_the_connection_usable") {
        return;
    }
    let fixture = Fixture::new();
    let read_version = fixture.read_version("main.py");
    let mut configured = servers();
    configured[0]["command"]
        .as_array_mut()
        .unwrap()
        .push(json!("--error-once"));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("lsp.python.definition", position(&read_version)),
            ("lsp.python.definition", position(&read_version)),
        ]),
        ..Default::default()
    };
    run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].0, EffectOutcome::Failed, "{outcomes:?}");
    assert!(outcomes[0].1.contains("analysis failed"));
    assert_eq!(outcomes[1].0, EffectOutcome::Applied, "{outcomes:?}");
}

#[test]
fn lsp_catalog_and_missing_server_are_visible_without_a_model_request() {
    if !child("lsp_catalog_and_missing_server_are_visible_without_a_model_request") {
        return;
    }
    let fixture = Fixture::new();
    let mut configured = servers();
    configured
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"missing", "command":["/bin/no-such-lsp"], "language_id":"python"}));
    let mut product = Product::open_or_create(
        fixture.config(configured, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider::default();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(b"/lsp\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,

            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(provider.requests.is_empty());
    let text = String::from_utf8(diagnostics).unwrap();
    assert!(
        text.contains("lsp.python.definition")
            && text.contains("missing")
            && text.contains("UTF-16"),
        "{text}"
    );
    assert!(!text.contains("startup status:"), "{text}");
}

#[test]
fn lsp_planning_rejects_bad_positions_then_accepts_a_correction() {
    if !child("lsp_planning_rejects_bad_positions_then_accepts_a_correction") {
        return;
    }
    let fixture = Fixture::new();
    let read_version = fixture.read_version("main.py");
    let mut product = Product::open_or_create(
        fixture.config(servers(), "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            (
                "lsp.python.definition",
                json!({"path":"main.py", "line":500, "character":0, "read_version":read_version}),
            ),
            ("lsp.python.definition", position(&read_version)),
        ]),
        ..Default::default()
    };
    run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(
        outcomes.len(),
        1,
        "rejected arguments must not invent an effect: {outcomes:?}"
    );
    assert_eq!(outcomes[0].0, EffectOutcome::Applied);
    assert!(
        serde_json::to_string(&product.parts_mut().0.product_view())
            .unwrap()
            .contains("outside the document")
    );
}

#[test]
fn lsp_planning_rejects_the_middle_of_a_utf16_surrogate_pair() {
    if !child("lsp_planning_rejects_the_middle_of_a_utf16_surrogate_pair") {
        return;
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("workspace/main.py"),
        "from lib import answer\nprint('😀', answer())\n",
    )
    .unwrap();
    let read_version = fixture.read_version("main.py");
    let mut product = Product::open_or_create(
        fixture.config(servers(), "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            (
                "lsp.python.definition",
                json!({"path":"main.py", "line":1, "character":8, "read_version":read_version}),
            ),
            (
                "lsp.python.definition",
                json!({"path":"main.py", "line":1, "character":7, "read_version":read_version}),
            ),
            (
                "lsp.python.definition",
                json!({"path":"main.py", "line":1, "character":9, "read_version":read_version}),
            ),
            (
                "lsp.python.definition",
                json!({"path":"main.py", "line":1, "character":13, "read_version":read_version}),
            ),
        ]),
        ..Default::default()
    };
    let (_, diagnostics) = run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 3, "{outcomes:?}; {diagnostics}");
    assert!(
        outcomes
            .iter()
            .all(|(outcome, _)| *outcome == EffectOutcome::Applied),
        "{outcomes:?}; {diagnostics}"
    );
    let view = serde_json::to_string(&product.parts_mut().0.product_view()).unwrap();
    assert!(view.contains("inside a UTF-16 surrogate pair"), "{view}");
}

struct MutateAfterApproval {
    target: PathBuf,
    delete: bool,
    mutated: bool,
    pending: Vec<u8>,
}

impl Write for MutateAfterApproval {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let approved = serde_json::from_slice::<Value>(&line)
                .is_ok_and(|event| event["payload"]["event"]["kind"] == "ApprovalResolved");
            if approved && !self.mutated {
                if self.delete {
                    fs::remove_file(&self.target)?;
                } else {
                    fs::write(
                        &self.target,
                        "from lib import answer\nprint(answer() + 1)\n",
                    )?;
                }
                self.mutated = true;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn request_pending_definition(
    runtime: &mut SessionRuntime,
    provider: &mut ScriptedProvider,
    path: &str,
    read_version: &str,
) {
    provider.calls.push_back((
        "lsp.python.definition",
        json!({"path":path, "line":1, "character":8, "read_version":read_version}),
    ));
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            attachments: Vec::new(),
            prompt: Some("locate the definition".to_owned()),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    assert_definition_pending(runtime);
}

fn assert_definition_pending(runtime: &SessionRuntime) {
    let call = runtime
        .projection()
        .current_turn()
        .unwrap()
        .attempts()
        .iter()
        .flat_map(|attempt| attempt.tool_calls())
        .find(|call| call.proposal().name() == "lsp.python.definition")
        .expect("definition was proposed");
    assert_eq!(call.authorization(), Some(AuthorizationDecision::Allowed));
    assert_eq!(
        call.approval()
            .expect("definition requires approval")
            .decision(),
        None
    );
    assert!(call.effects().is_empty());
    assert!(call.committed_outcome().is_none());
}

fn lsp_outcomes(runtime: &mut SessionRuntime) -> Vec<(EffectOutcome, String)> {
    runtime
        .product_view()
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ProductViewContent::Tool(tool) if tool.operation == "lsp.definition.v1" => {
                match &tool.outcome {
                    Some(CanonicalToolOutcome::Effect(effect)) => Some((
                        effect.outcome,
                        effect.result.as_ref()?.content().as_str().to_owned(),
                    )),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

#[test]
fn lsp_approved_changed_or_deleted_document_fails_without_closing_the_server() {
    if !child_with_temp_root(
        "lsp_approved_changed_or_deleted_document_fails_without_closing_the_server",
    ) {
        return;
    }
    for plan in [false, true] {
        exercise_lsp_changed_or_deleted_document(plan);
    }
}

fn exercise_lsp_changed_or_deleted_document(plan: bool) {
    for delete in [false, true] {
        let fixture = Fixture::new();
        fs::write(
            fixture.0.join("workspace/small.py"),
            "from lib import answer\nprint(answer())\n",
        )
        .unwrap();
        let main_version = fixture.read_version("main.py");
        let small_version = fixture.read_version("small.py");
        let mut product = Product::open_or_create(
            fixture.config(servers(), "interactive"),
            ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
        let runtime = product.parts_mut().0;
        let mut provider = ScriptedProvider::default();
        enter_plan_if_requested(runtime, &mut provider, plan);
        request_pending_definition(runtime, &mut provider, "main.py", &main_version);

        let view = runtime.product_view();
        let tool = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                ProductViewContent::Tool(tool) if tool.operation == "lsp.definition.v1" => {
                    Some(tool)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(tool.resources, ["workspace:main.py"]);
        assert!(tool.egress_destinations.is_empty());
        let arguments: Value = serde_json::from_str(&tool.arguments).unwrap();
        assert!(arguments["document"].get("text").is_none());
        assert_eq!(arguments["document"]["path"], "main.py");
        assert_eq!(arguments["document"]["size_bytes"], 39);
        assert_eq!(arguments["document"]["read_version"], main_version);

        let turn = view.runtime.turn.as_ref().unwrap();
        let approval = &turn.pending_approvals[0];
        let command = RuntimeCommand::Approval {
            command_id: CommandId::new("lsp-allow-before-source-change").unwrap(),
            expected_revision: runtime.projection().revision(),
            approval_id: approval.approval_id.clone(),
            intent_digest: IntentDigest::new(approval.intent_digest.clone()).unwrap(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        };
        let encoded = encode_local_approval_command_jsonl(
            SessionId::new("lsp-product-session").unwrap(),
            turn.turn_id.clone(),
            runtime.cursor(),
            &command,
        )
        .unwrap();
        let mut writer = MutateAfterApproval {
            target: fixture.0.join("workspace/main.py"),
            delete,
            mutated: false,
            pending: Vec::new(),
        };
        serve_headless_with_local_approvals(
            runtime,
            &mut provider,
            Cursor::new(encoded.into_bytes()),
            &mut writer,
        )
        .unwrap();
        assert!(
            writer.mutated,
            "source must change after the approval is recorded"
        );
        let outcomes = lsp_outcomes(runtime);
        assert_eq!(outcomes.len(), 1, "delete={delete}; {outcomes:?}");
        assert_eq!(
            outcomes[0].0,
            EffectOutcome::Failed,
            "delete={delete}; {outcomes:?}"
        );
        let reason = outcomes[0].1.to_lowercase();
        if delete {
            assert!(
                reason.contains("errno 2")
                    || reason.contains("not found")
                    || reason.contains("missing"),
                "{reason}"
            );
        } else {
            assert!(
                reason.contains("version")
                    || reason.contains("changed")
                    || reason.contains("expected base"),
                "{reason}"
            );
        }

        request_pending_definition(runtime, &mut provider, "small.py", &small_version);
        let (exit, diagnostics) = cli_approval::approve(runtime, &mut provider, "", "allow");
        assert_eq!(exit, RunExit::Success, "{diagnostics}");
        let outcomes = lsp_outcomes(runtime);
        assert_eq!(outcomes.len(), 2, "delete={delete}; {outcomes:?}");
        assert_eq!(
            outcomes[1].0,
            EffectOutcome::Applied,
            "delete={delete}; {outcomes:?}"
        );
        let result: Value = serde_json::from_str(&outcomes[1].1).unwrap();
        assert_eq!(result["result"][0]["uri"], "file:///workspace/lib.py");
    }
}

#[test]
fn lsp_approval_reopen_executes_the_pending_query_once() {
    if !child_with_temp_root("lsp_approval_reopen_executes_the_pending_query_once") {
        return;
    }
    for plan in [false, true] {
        exercise_lsp_approval_reopen(plan);
    }
}

fn exercise_lsp_approval_reopen(plan: bool) {
    let fixture = Fixture::new();
    let read_version = fixture.read_version("main.py");
    let mut product = Product::open_or_create(
        fixture.config(servers(), "interactive"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider::default();
    let runtime = product.parts_mut().0;
    enter_plan_if_requested(runtime, &mut provider, plan);
    request_pending_definition(runtime, &mut provider, "main.py", &read_version);
    let pending_view = product.parts_mut().0.product_view();
    let pending_approvals = pending_view
        .runtime
        .turn
        .as_ref()
        .unwrap()
        .pending_approvals
        .clone();
    assert_eq!(pending_approvals.len(), 1);
    let pending_arguments = pending_view
        .items
        .iter()
        .find_map(|item| match &item.content {
            ProductViewContent::Tool(tool) if tool.operation == "lsp.definition.v1" => {
                Some(tool.arguments.clone())
            }
            _ => None,
        })
        .unwrap();
    let pending_document: Value = serde_json::from_str(&pending_arguments).unwrap();
    assert!(pending_document["document"].get("text").is_none());
    assert_eq!(pending_document["document"]["read_version"], read_version);
    drop(product);
    let mut product = Product::open_existing(
        fixture.config(servers(), "interactive"),
        SessionId::new("lsp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let reopened_view = product.parts_mut().0.product_view();
    assert_eq!(
        reopened_view
            .runtime
            .turn
            .as_ref()
            .unwrap()
            .pending_approvals,
        pending_approvals
    );
    assert_definition_pending(product.parts_mut().0);
    let reopened_arguments = reopened_view
        .items
        .iter()
        .find_map(|item| match &item.content {
            ProductViewContent::Tool(tool) if tool.operation == "lsp.definition.v1" => {
                Some(&tool.arguments)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(reopened_arguments, &pending_arguments);
    let mut provider = ScriptedProvider::default();
    let (exit, diagnostics) =
        cli_approval::approve(product.parts_mut().0, &mut provider, "", "allow");
    assert_eq!(exit, RunExit::Success, "{diagnostics}");
    let mode = if plan { "plan" } else { "build" };
    assert!(
        diagnostics.contains(&format!("Collaboration mode: {mode}")),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("action: Definition · workspace:main.py"));
    assert!(diagnostics.contains("main.py"));
    assert!(!diagnostics.contains("from lib import answer"));
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].0, EffectOutcome::Applied);
    let result: Value = serde_json::from_str(&outcomes[0].1).unwrap();
    for field in ["path", "read_version", "size_bytes"] {
        assert_eq!(
            result["document"][field],
            pending_document["document"][field]
        );
    }
    assert_eq!(result["document_sync"], "did_open");
    assert_eq!(result["position"], json!({"line":1,"character":8}));
    let runtime = product.parts_mut().0;
    let call = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(call.authorization(), Some(AuthorizationDecision::Allowed));
    assert_eq!(
        call.approval().and_then(|approval| approval.decision()),
        Some(ApprovalDecision::AllowOnce)
    );
    assert_eq!(call.effects().len(), 1);
    assert_eq!(
        call.effects()[0].phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
    );
    let cursor = runtime.cursor();
    drop(product);
    let mut product = Product::open_existing(
        fixture.config(servers(), "interactive"),
        SessionId::new("lsp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let runtime = product.parts_mut().0;
    assert_eq!(runtime.cursor(), cursor);
    assert_eq!(lsp_outcomes(runtime), outcomes);
}

#[test]
fn installed_jedi_resolves_cross_file_queries_after_a_disk_edit() {
    let Some(bundle) = std::env::var_os("CODEPURSUIT_TEST_JEDI_BUNDLE") else {
        eprintln!(
            "skipping installed Jedi: set CODEPURSUIT_TEST_JEDI_BUNDLE to its dependency directory"
        );
        return;
    };
    if !child("installed_jedi_resolves_cross_file_queries_after_a_disk_edit") {
        return;
    }
    let fixture = Fixture::new();
    // The explicit installed bundle is copied only into this disposable Workspace.
    // Invoke its normal entry point without modifying its server or transport.
    assert!(
        Command::new("cp")
            .arg("-a")
            .arg(bundle)
            .arg(fixture.0.join("workspace/jedi-libs"))
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        fixture.0.join("workspace/main.py"),
        "from lib import answer\nprint('😀', answer())\n",
    )
    .unwrap();
    let read_version = fixture.read_version("main.py");
    let query_position =
        json!({"path":"main.py", "line":1, "character":13, "read_version":read_version});
    let configured = json!([{"id":"python", "language_id":"python", "command":[
        "python3", "-c", "import sys; sys.path.insert(0, 'jedi-libs'); from jedi_language_server.cli import cli; cli()"
    ]}]);
    let mut product = Product::open_or_create(
        fixture.config(configured.clone(), "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("lsp.python.definition", query_position.clone()),
            ("lsp.python.references", query_position.clone()),
        ]),
        ..Default::default()
    };
    let (_, diagnostics) = run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 2, "{outcomes:?}; {diagnostics}");
    assert!(
        outcomes
            .iter()
            .all(|(outcome, _)| *outcome == EffectOutcome::Applied),
        "{outcomes:?}"
    );
    let definition: Value = serde_json::from_str(&outcomes[0].1).unwrap();
    assert_eq!(definition["result"][0]["uri"], "file:///workspace/lib.py");
    assert_eq!(definition["result"][0]["range"]["start"]["line"], 0);
    assert!(
        outcomes[1].1.contains("file:///workspace/main.py"),
        "{outcomes:?}"
    );
    fs::write(
        fixture.0.join("workspace/lib.py"),
        "# moved definition\n\ndef answer():\n    return 84\n",
    )
    .unwrap();
    provider
        .calls
        .push_back(("lsp.python.definition", query_position));
    run(product.parts_mut().0, &mut provider);
    let outcomes = outcome_texts(&provider);
    let latest = outcomes.last().unwrap();
    assert_eq!(latest.0, EffectOutcome::Applied, "{outcomes:?}");
    let definition: Value = serde_json::from_str(&latest.1).unwrap();
    assert_eq!(definition["result"][0]["uri"], "file:///workspace/lib.py");
    assert_eq!(definition["result"][0]["range"]["start"]["line"], 2);
    let cursor = product.parts_mut().0.cursor();
    drop(product);
    let mut product = Product::open_existing(
        fixture.config(configured, "allow_once"),
        SessionId::new("lsp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    assert_eq!(product.parts_mut().0.cursor(), cursor);
}

fn rust_analyzer_toolchain_root() -> Option<PathBuf> {
    let Some(root) = std::env::var_os("CODEPURSUIT_TEST_RUST_ANALYZER_TOOLCHAIN_ROOT") else {
        let hint = "set CODEPURSUIT_TEST_RUST_ANALYZER_TOOLCHAIN_ROOT to a Rust toolchain with rust-analyzer and rust-src";
        if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_some() {
            panic!("CODEPURSUIT_REQUIRE_STRONG_SANDBOX is set. Please {hint}");
        }
        eprintln!("SKIP: {hint}");
        return None;
    };
    let root = PathBuf::from(root);
    assert!(
        root.is_absolute(),
        "Rust toolchain root must be absolute: {root:?}"
    );
    let server = root.join("bin/rust-analyzer");
    assert!(server.is_file(), "rust-analyzer is missing: {server:?}");
    let rust_source = root.join("lib/rustlib/src/rust/library/std/src/lib.rs");
    assert!(
        rust_source.is_file(),
        "rust-src is missing: {rust_source:?}"
    );
    Some(root)
}

#[test]
fn installed_rust_analyzer_resolves_cross_module_unicode_positions() {
    const TEST_NAME: &str = "installed_rust_analyzer_resolves_cross_module_unicode_positions";
    const MAIN: &str = concat!(
        "use rust_lsp_probe::pricing::quote_cents;\n",
        "fn main() {\n",
        "    let _one = (\"中文\", quote_cents(10));\n",
        "    let _two = (\"😀\", quote_cents(10));\n",
        "}\n",
    );
    const PRICING: &str = "pub fn quote_cents(units: u32) -> u32 {\n    units * 235\n}\n";

    fn token_range(source: &str, marker: &str) -> Value {
        let (line_number, line) = source
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(marker))
            .expect("fixture contains the marked source line");
        let token = "quote_cents";
        let byte_start = line.find(token).expect("marked line contains the token");
        let start = line[..byte_start].encode_utf16().count();
        let end = start + token.encode_utf16().count();
        json!({"start":{"line":line_number,"character":start},
               "end":{"line":line_number,"character":end}})
    }

    fn contains_location(result: &Value, expected: &Value) -> bool {
        let matches = |location: &Value| {
            (location.get("uri") == expected.get("uri")
                && location.get("range") == expected.get("range"))
                || (location.get("targetUri") == expected.get("uri")
                    && location.get("targetSelectionRange") == expected.get("range"))
        };
        match result {
            Value::Array(locations) => locations.iter().any(matches),
            Value::Object(_) => matches(result),
            _ => false,
        }
    }

    let Some(root) = rust_analyzer_toolchain_root() else {
        return;
    };
    if !child_with_temp_root(TEST_NAME) {
        return;
    }

    let fixture = Fixture::new();
    let workspace = fixture.0.join("workspace");
    fs::create_dir(workspace.join("src")).unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"rust_lsp_probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        workspace.join("Cargo.lock"),
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"rust_lsp_probe\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(workspace.join("src/lib.rs"), "pub mod pricing;\n").unwrap();
    fs::write(workspace.join("src/pricing.rs"), PRICING).unwrap();
    fs::write(workspace.join("src/main.rs"), MAIN).unwrap();

    let servers = json!([{
        "id":"rust", "language_id":"rust", "readiness":"server_status", "command":[
            "/usr/bin/env", "CARGO_TARGET_DIR=/tmp/codepursuit-ra-target",
            "/toolchains/rust/bin/rust-analyzer"
        ]
    }]);
    let mut product = Product::open_or_create(
        fixture.config_with_rust_toolchain(servers, "allow_once", Some(&root)),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider::default();
    let mut status = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(b"/lsp\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut status,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(provider.requests.is_empty());
    let status = String::from_utf8(status).unwrap();
    if status.contains("Strong bubblewrap enforcement is unavailable")
        && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none()
    {
        eprintln!("SKIP: {status}");
        return;
    }
    assert!(
        status.contains("lsp.rust.definition") && status.contains("lsp.rust.references"),
        "rust-analyzer capabilities unavailable: {status}"
    );
    assert!(status.contains("  startup status: "), "{status}");

    provider.calls.push_back((
        "workspace.read",
        json!({"schema_version":1, "path":"src/main.rs"}),
    ));
    let (_, read_diagnostics) = run(product.parts_mut().0, &mut provider);
    let reads = outcome_texts(&provider);
    assert_eq!(reads.len(), 1, "{reads:?}; {read_diagnostics}; {status}");
    assert_eq!(reads[0].0, EffectOutcome::Applied, "{reads:?}");
    for (line_number, line) in MAIN.lines().enumerate() {
        assert!(
            reads[0].1.contains(&format!("{}: {line}", line_number + 1)),
            "workspace.read did not return the fixture source: {reads:?}"
        );
    }
    let read_version = reads[0]
        .1
        .lines()
        .find_map(|line| line.strip_prefix("read_version: "))
        .expect("workspace.read returns its observed file version")
        .to_owned();

    let definition_range = token_range(PRICING, "pub fn");
    let bmp_range = token_range(MAIN, "\"中文\"");
    let non_bmp_range = token_range(MAIN, "\"😀\"");
    assert_eq!(
        bmp_range["start"]["character"], non_bmp_range["start"]["character"],
        "both prefixes occupy the same number of UTF-16 units"
    );
    let query = |range: &Value| {
        json!({
            "path":"src/main.rs",
            "line":range["start"]["line"],
            "character":range["start"]["character"].as_u64().unwrap() + 1,
            "read_version":&read_version
        })
    };
    let bmp_query = query(&bmp_range);
    let non_bmp_query = query(&non_bmp_range);
    let requests = [
        ("lsp.rust.definition", bmp_query.clone()),
        ("lsp.rust.definition", non_bmp_query.clone()),
        ("lsp.rust.references", bmp_query),
        ("lsp.rust.references", non_bmp_query),
    ];
    let expected_definition = json!({
        "uri":"file:///workspace/src/pricing.rs", "range":definition_range
    });
    let expected_bmp = json!({"uri":"file:///workspace/src/main.rs", "range":bmp_range});
    let expected_non_bmp = json!({"uri":"file:///workspace/src/main.rs", "range":non_bmp_range});
    let mut observations = Vec::with_capacity(requests.len());
    for (operation, request) in &requests {
        provider.calls.push_back((*operation, request.clone()));
        let (_, diagnostics) = run(product.parts_mut().0, &mut provider);
        let runtime = product.parts_mut().0;
        let view = serde_json::to_string(&runtime.product_view()).unwrap();
        let calls: Vec<_> = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .filter(|call| call.proposal().name().starts_with("lsp.rust."))
            .cloned()
            .collect();
        observations.push((calls, view, diagnostics));
    }
    for ((operation, request), (calls, view, diagnostics)) in requests.iter().zip(&observations) {
        assert_eq!(
            calls.len(),
            1,
            "{calls:?}; {view}; {diagnostics}; {status}; observations={observations:?}"
        );
        let call = &calls[0];
        assert_eq!(call.proposal().name(), *operation);
        assert_eq!(
            serde_json::from_str::<Value>(call.proposal().finalized_arguments()).unwrap(),
            *request
        );
        let intent = call.intent().unwrap_or_else(|| {
            panic!("query has no intent: {call:?}; {view}; {diagnostics}; {status}")
        });
        assert_eq!(intent.principal().kind(), ToolPrincipalKind::Lsp);
        assert_eq!(intent.principal().id(), "rust");
        assert!(intent.egress_destinations().is_empty());
        let Some(CanonicalToolOutcome::Effect(effect)) = call.committed_outcome() else {
            panic!("query has no effect: {call:?}; {view}; {diagnostics}; {status}");
        };
        assert_eq!(
            effect.outcome,
            EffectOutcome::Applied,
            "{call:?}; {view}; {diagnostics}; {status}"
        );
        let body: Value = serde_json::from_str(
            effect
                .result
                .as_ref()
                .unwrap_or_else(|| {
                    panic!("query has no result: {call:?}; {view}; {diagnostics}; {status}")
                })
                .content()
                .as_str(),
        )
        .unwrap();
        assert_eq!(body["document"]["path"], "src/main.rs");
        assert_eq!(body["document"]["read_version"], read_version);
        assert_eq!(body["document"]["size_bytes"], MAIN.len());
        assert_eq!(body["position"]["line"], request["line"]);
        assert_eq!(body["position"]["character"], request["character"]);
        assert_eq!(body["document_sync"], "did_open");
        if operation.ends_with(".definition") {
            assert_eq!(body["query"], "definition");
            assert!(
                contains_location(&body["result"], &expected_definition),
                "definition does not match source: {body}; {status}; observations={observations:?}"
            );
        } else {
            assert_eq!(body["query"], "references");
            for expected in [&expected_definition, &expected_bmp, &expected_non_bmp] {
                assert!(
                    contains_location(&body["result"], expected),
                    "reference does not match source {expected}: {body}; {status}; observations={observations:?}"
                );
            }
        }
    }
}

#[test]
fn installed_rust_analyzer_hover_tracks_inferred_type_and_read_version() {
    const TEST_NAME: &str = "installed_rust_analyzer_hover_tracks_inferred_type_and_read_version";
    const MAIN: &str = concat!(
        "use rust_lsp_probe::pricing::quote;\n",
        "fn main() {\n",
        "    let _emoji = \"😀\"; let inferred = quote(2350_u16);\n",
        "    let _ = inferred;\n",
        "}\n",
    );
    const PRICING: &str = concat!(
        "pub struct Quote<T>(pub T);\n",
        "pub fn quote<T>(value: T) -> Quote<T> { Quote(value) }\n",
    );

    fn read_source(
        runtime: &mut SessionRuntime,
        provider: &mut ScriptedProvider,
        source: &str,
    ) -> String {
        provider.calls.push_back((
            "workspace.read",
            json!({"schema_version":1, "path":"src/main.rs"}),
        ));
        let (_, diagnostics) = run(runtime, provider);
        let reads = outcome_texts(provider);
        let (outcome, read) = reads
            .iter()
            .rev()
            .find(|(_, text)| text.contains(source.lines().nth(2).unwrap()))
            .unwrap_or_else(|| {
                panic!("workspace.read did not return the source: {reads:?}; {diagnostics}")
            });
        assert_eq!(*outcome, EffectOutcome::Applied, "{reads:?}; {diagnostics}");
        read.lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .expect("workspace.read returns its observed file version")
            .to_owned()
    }

    fn hover(
        runtime: &mut SessionRuntime,
        provider: &mut ScriptedProvider,
        query: &Value,
    ) -> ToolCallState {
        provider.calls.push_back(("lsp.rust.hover", query.clone()));
        let (_, diagnostics) = run(runtime, provider);
        let calls: Vec<_> = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .filter(|call| call.proposal().name() == "lsp.rust.hover")
            .cloned()
            .collect();
        assert_eq!(calls.len(), 1, "{calls:?}; {diagnostics}");
        let call = calls.into_iter().next().unwrap();
        let context = match provider.requests.last().unwrap() {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("expected a compiled context request")
            }
        };
        assert!(context.fragments().iter().any(|fragment| matches!(
            fragment.content(),
            ContextFragmentContent::ToolOutcome { tool_call_id, outcome, .. }
                if tool_call_id == call.tool_call_id() && Some(outcome) == call.committed_outcome()
        )), "provider did not receive the hover outcome: {call:?}");
        call
    }

    fn assert_hover(call: &ToolCallState, query: &Value, source: &str, expected_type: &str) {
        assert_eq!(
            serde_json::from_str::<Value>(call.proposal().finalized_arguments()).unwrap(),
            *query
        );
        let intent = call.intent().expect("hover has a canonical intent");
        assert_eq!(intent.principal().kind(), ToolPrincipalKind::Lsp);
        assert_eq!(intent.principal().id(), "rust");
        assert_eq!(intent.normalized_operation(), "lsp.hover.v1");
        assert_eq!(intent.resources(), &["workspace:src/main.rs".to_owned()]);
        assert!(intent.egress_destinations().is_empty());
        let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
        assert_eq!(arguments["document"]["read_version"], query["read_version"]);
        assert_eq!(call.authorization(), Some(AuthorizationDecision::Allowed));
        assert_eq!(call.effects().len(), 1);
        assert_eq!(
            call.effects()[0].phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );
        let Some(CanonicalToolOutcome::Effect(effect)) = call.committed_outcome() else {
            panic!("hover must commit an effect: {call:?}");
        };
        assert_eq!(effect.outcome, EffectOutcome::Applied);
        assert_eq!(&effect.effect_id, call.effects()[0].effect_id());
        let result = effect.result.as_ref().expect("hover returns a result");
        assert_eq!(
            result.sensitivity(),
            codepursuit_protocol::ToolResultSensitivity::Workspace
        );
        assert_eq!(
            result.injection_boundary(),
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal
        );
        let body: Value = serde_json::from_str(result.content().as_str()).unwrap();
        assert_eq!(body["query"], "hover");
        assert_eq!(body["document"]["path"], "src/main.rs");
        assert_eq!(body["document"]["read_version"], query["read_version"]);
        assert_eq!(body["document"]["size_bytes"], source.len());
        assert_eq!(
            body["position"],
            json!({"line":query["line"], "character":query["character"]})
        );
        assert_eq!(body["document_sync"], "did_open");
        let contents = serde_json::to_string(&body["result"]["contents"]).unwrap();
        assert!(contents.contains(expected_type), "actual hover: {body}");
        assert!(
            !source.contains(expected_type),
            "the inferred type must not occur in the queried source"
        );
    }

    let Some(root) = rust_analyzer_toolchain_root() else {
        return;
    };
    if !child_with_temp_root(TEST_NAME) {
        return;
    }

    let fixture = Fixture::new();
    let workspace = fixture.0.join("workspace");
    fs::create_dir(workspace.join("src")).unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"rust_lsp_probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(workspace.join("Cargo.lock"), "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"rust_lsp_probe\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(workspace.join("src/lib.rs"), "pub mod pricing;\n").unwrap();
    fs::write(workspace.join("src/pricing.rs"), PRICING).unwrap();
    fs::write(workspace.join("src/main.rs"), MAIN).unwrap();
    let servers = json!([{
        "id":"rust", "language_id":"rust", "readiness":"server_status", "command":[
            "/usr/bin/env", "CARGO_TARGET_DIR=/tmp/codepursuit-ra-target", "/toolchains/rust/bin/rust-analyzer"
        ]
    }]);
    let mut product = Product::open_or_create(
        fixture.config_with_rust_toolchain(servers, "allow_once", Some(&root)),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider::default();
    let mut status = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(b"/lsp\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut status,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(provider.requests.is_empty());
    let status = String::from_utf8(status).unwrap();
    if status.contains("Strong bubblewrap enforcement is unavailable")
        && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none()
    {
        eprintln!("SKIP: {status}");
        return;
    }
    assert!(
        status.contains("lsp.rust.hover") && status.contains("  startup status: "),
        "{status}"
    );

    let (line, source_line) = MAIN
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("let inferred"))
        .unwrap();
    let byte_offset = source_line.find("inferred").unwrap();
    let character = source_line[..byte_offset].encode_utf16().count() + 1;
    let original_version = read_source(product.parts_mut().0, &mut provider, MAIN);
    let original_query = json!({"path":"src/main.rs", "line":line, "character":character, "read_version":original_version});
    let original = hover(product.parts_mut().0, &mut provider, &original_query);
    assert_hover(&original, &original_query, MAIN, "Quote<u16>");

    let changed = MAIN.replace("2350_u16", "2350_u32");
    fs::write(workspace.join("src/main.rs"), &changed).unwrap();
    let stale = hover(product.parts_mut().0, &mut provider, &original_query);
    assert_lsp_version_rejected(&stale, "lsp.rust.hover", &original_query, false);
    let current_version = read_source(product.parts_mut().0, &mut provider, &changed);
    assert_ne!(original_query["read_version"], current_version);
    let current_query = json!({"path":"src/main.rs", "line":line, "character":character, "read_version":current_version});
    let current = hover(product.parts_mut().0, &mut provider, &current_query);
    assert_hover(&current, &current_query, &changed, "Quote<u32>");
}
