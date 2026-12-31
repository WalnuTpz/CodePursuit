#[path = "support/cli_approval.rs"]
mod cli_approval;
#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use codepursuit::{
    CancellableProviderPort, CliOptions, Product, ProductConfig, ProductViewContent, RunExit,
    RuntimeCommand, ToolPrincipalKindView, ToolView, encode_command_jsonl, serve_cli,
    serve_headless,
};
use codepursuit_core::{
    ContextFragmentContent, ProviderCancellationOutcome, ProviderEvent, ProviderPort,
    ProviderRequest, RuntimePortError,
};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{
    AssistantItemId, CanonicalToolOutcome, CommandId, EffectOutcome, EventSequence, ModelAttemptId,
    Revision, SessionId, ToolCallId, ToolResultContent, TurnId,
};
use scripted_tools::{
    ScriptedProvider, outcome_texts, run, text_response_events, tool_batch_events,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEST_KEY: &str = "CODEPURSUIT_HOOK_CONTRACT_TEST_KEY";
const CHECK: &str = r#"import json, os, sys
from pathlib import Path
event = json.load(sys.stdin)
assert event['event'] == 'after_edit'
assert event['changed_paths'] == json.loads(sys.argv[1])
assert 'CODEPURSUIT_HOOK_CONTRACT_TEST_KEY' not in os.environ
assert 'provider_request' not in event
try:
    Path('hook-write.txt').write_text('not allowed')
except OSError:
    pass
else:
    raise AssertionError('workspace must be read only')
content = Path('answer.py').read_text()
if 'return 42' not in content:
    print('answer.py:2: expected return 42', file=sys.stderr)
    sys.exit(1)
print('project check passed')
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-hooks-product-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("workspace")).unwrap();
        fs::write(root.join("workspace/check.py"), CHECK).unwrap();
        Self(root)
    }

    fn config(&self, command: Value, timeout_ms: u64, approval: &str) -> ProductConfig {
        self.config_with_checks(
            vec![json!({"id":"project-check", "command":command, "timeout_ms":timeout_ms})],
            approval,
        )
    }

    fn config_with_checks(&self, checks: Vec<Value>, approval: &str) -> ProductConfig {
        ProductConfig::from_json(&json!({
            "schema_version":2,
            "database_path":self.0.join("session.db"),
            "workspace_root":self.0.join("workspace"),
            "session_id":"hooks-session", "workspace_id":"hooks-workspace",
            "provider":{"kind":"anthropic", "origin":"https://provider.invalid",
                "base_path":"/v1", "destination_fingerprint":"fixture", "api_revision":"fixture",
                "model":"fixture", "transport_options_fingerprint":"fixture", "credential_env":TEST_KEY},
            "builtin_policy":"coding", "approval_policy":approval, "instruction_policy":"disabled",
            "after_edit":checks,
            "egress":{"expires_at_unix_ms":u64::MAX}
        }).to_string()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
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

fn request_attempt_id(request: &ProviderRequest) -> ModelAttemptId {
    request.attempt_id().clone()
}

fn observed_read_version(request: &ProviderRequest, target: &str) -> String {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    for fragment in context.fragments() {
        let ContextFragmentContent::ToolOutcome {
            outcome: CanonicalToolOutcome::Effect(effect),
            ..
        } = fragment.content()
        else {
            continue;
        };
        let Some(result) = effect.result.as_ref() else {
            continue;
        };
        let ToolResultContent::Text(text) = result.content() else {
            continue;
        };
        let path = text.lines().find_map(|line| line.strip_prefix("path: "));
        if path != Some(target) {
            continue;
        }
        if let Some(version) = text
            .lines()
            .find_map(|line| line.strip_prefix("read_version: "))
        {
            return version.to_owned();
        }
    }
    panic!("provider continuation must contain the successful read_version for {target}");
}

#[derive(Default)]
struct MultiMutationProvider {
    requests: Vec<ProviderRequest>,
    tool_directory: Vec<codepursuit_providers::ProviderToolDefinition>,
}

impl ProviderPort for MultiMutationProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let request_number = self.requests.len();
        let attempt_id = request_attempt_id(&request);
        let calls: Vec<(&str, Value)> = match request_number {
            0 => vec![
                (
                    codepursuit::WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"source.txt"}),
                ),
                (
                    codepursuit::WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"deleted.txt"}),
                ),
            ],
            1 => {
                let source_version = observed_read_version(&request, "source.txt");
                let deleted_version = observed_read_version(&request, "deleted.txt");
                vec![
                    (
                        codepursuit::WORKSPACE_WRITE_OPERATION,
                        json!({"schema_version":1,"path":"answer.py","content":"def answer():\n    return 42\n"}),
                    ),
                    (
                        codepursuit::WORKSPACE_PATCH_OPERATION,
                        json!({"schema_version":1,"path":"patch_target.py","edits":[{"old_text":"return 0","new_text":"return 42"}]}),
                    ),
                    (
                        codepursuit::WORKSPACE_MOVE_OPERATION,
                        json!({"schema_version":1,"source":"source.txt","destination":"moved.txt","read_version":source_version}),
                    ),
                    (
                        codepursuit::WORKSPACE_DELETE_OPERATION,
                        json!({"schema_version":1,"path":"deleted.txt","read_version":deleted_version}),
                    ),
                    (
                        codepursuit::WORKSPACE_WRITE_OPERATION,
                        json!({"schema_version":1,"path":"failed.txt","content":"must not appear in changed_paths\n","read_version":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}),
                    ),
                ]
            }
            _ => Vec::new(),
        };
        let calls: Vec<_> = calls
            .into_iter()
            .enumerate()
            .map(|(index, (name, arguments))| {
                (
                    ToolCallId::new(format!("multi-{request_number}-{index}")).unwrap(),
                    name.to_owned(),
                    arguments,
                )
            })
            .collect();
        self.requests.push(request);
        if calls.is_empty() {
            let assistant_item_id =
                AssistantItemId::new(format!("multi-mutation-answer-{request_number}")).unwrap();
            return Ok(text_response_events(
                &attempt_id,
                assistant_item_id,
                "Checks complete".to_owned(),
            ));
        }
        Ok(tool_batch_events(&attempt_id, calls))
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for MultiMutationProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.tool_directory = tools;
        Ok(())
    }
}

#[derive(Default)]
struct RepeatedEditProvider {
    requests: Vec<ProviderRequest>,
    tool_directory: Vec<codepursuit_providers::ProviderToolDefinition>,
}

impl ProviderPort for RepeatedEditProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let request_number = self.requests.len();
        let attempt_id = request_attempt_id(&request);
        self.requests.push(request);
        let arguments = if request_number == 0 {
            json!({"schema_version":1,"path":"answer.py","content":"value = 0\n"})
        } else {
            json!({
                "schema_version":1,
                "path":"answer.py",
                "edits":[{
                    "old_text":format!("value = {}\n", request_number - 1),
                    "new_text":format!("value = {request_number}\n")
                }]
            })
        };
        Ok(tool_batch_events(
            &attempt_id,
            vec![(
                ToolCallId::new(format!("repeat-{request_number}")).unwrap(),
                if request_number == 0 {
                    codepursuit::WORKSPACE_WRITE_OPERATION.to_owned()
                } else {
                    codepursuit::WORKSPACE_PATCH_OPERATION.to_owned()
                },
                arguments,
            )],
        ))
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for RepeatedEditProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.tool_directory = tools;
        Ok(())
    }
}

fn context_text(request: &ProviderRequest) -> String {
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
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn hooks(view: &codepursuit::ProductView) -> Vec<&ToolView> {
    view.items
        .iter()
        .filter_map(|item| match &item.content {
            ProductViewContent::Tool(tool)
                if tool.principal_kind == ToolPrincipalKindView::Hook =>
            {
                Some(tool.as_ref())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn edits_run_checks_show_diagnostics_and_reopen_without_rerunning_checks() {
    if !child("edits_run_checks_show_diagnostics_and_reopen_without_rerunning_checks") {
        return;
    }
    let fixture = Fixture::new();
    let command = json!(["python3", "check.py", "[\"answer.py\"]"]);
    let mut product = Product::open_or_create(
        fixture.config(command.clone(), 5000, "interactive"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            (
                codepursuit::WORKSPACE_WRITE_OPERATION,
                json!({"schema_version":1,"path":"answer.py","content":"def answer():\n    return 0\n"}),
            ),
            (
                codepursuit::WORKSPACE_PATCH_OPERATION,
                json!({"schema_version":1,"path":"answer.py","edits":[
                    {"old_text":"def answer():","new_text":"def answer() -> int:"},
                    {"old_text":"return 0","new_text":"return 42"}
                ]}),
            ),
            (
                codepursuit::WORKSPACE_READ_OPERATION,
                json!({"schema_version":1,"path":"answer.py"}),
            ),
        ]),
        ..Default::default()
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    // Wait for the actual edit approval before submitting its response.
    let parked = serve_cli(
        runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Implement answer and run project checks".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,

            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(parked, RunExit::ActionRequired);
    let (result, diagnostics) = cli_approval::approve(runtime, &mut provider, "", "allow edits");
    assert_eq!(result, RunExit::Success, "{diagnostics}");
    assert!(
        provider
            .tool_directory
            .iter()
            .any(|tool| tool.name() == "agent.coding")
    );
    assert_eq!(provider.requests.len(), 4);
    assert!(
        context_text(&provider.requests[1]).contains("answer.py:2: expected return 42"),
        "{}",
        context_text(&provider.requests[1])
    );
    assert!(
        context_text(&provider.requests[2]).contains("project check passed"),
        "{}",
        context_text(&provider.requests[2])
    );
    assert!(diagnostics.contains("expected return 42"), "{diagnostics}");
    assert!(
        diagnostics.contains("project check passed"),
        "{diagnostics}"
    );
    let view = runtime.product_view();
    let checks = hooks(&view);
    assert_eq!(
        checks.len(),
        2,
        "reads and Hook results must not schedule checks"
    );
    let outcomes: Vec<_> = checks
        .iter()
        .map(|tool| match tool.outcome.as_ref().unwrap() {
            CanonicalToolOutcome::Effect(effect) => effect.outcome,
            other => panic!("unexpected Hook outcome {other:?}"),
        })
        .collect();
    assert_eq!(outcomes, [EffectOutcome::Failed, EffectOutcome::Applied]);
    let verification = codepursuit::recorded_verifications(&view);
    assert_eq!(verification.len(), 2);
    assert_eq!(verification[0].conclusion, "failed");
    assert_eq!(verification[1].conclusion, "passed");
    assert_eq!(verification[1].command, "python3 check.py [\"answer.py\"]");
    assert!(!fixture.0.join("workspace/hook-write.txt").exists());
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/answer.py")).unwrap(),
        "def answer() -> int:\n    return 42\n"
    );
    assert!(
        outcome_texts(&provider)
            .iter()
            .any(|(outcome, _)| *outcome == EffectOutcome::Applied)
    );
    drop(product);

    let mut product = Product::open_existing(
        fixture.config(command, 5000, "interactive"),
        SessionId::new("hooks-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider::default();
    run(runtime, &mut provider);
    assert_eq!(provider.requests.len(), 1);
    let view = runtime.product_view();
    assert_eq!(hooks(&view).len(), 2);
}

#[test]
fn after_edit_paths_cover_one_write_patch_move_delete_batch() {
    if !child("after_edit_paths_cover_one_write_patch_move_delete_batch") {
        return;
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("workspace/patch_target.py"),
        "def patched():\n    return 0\n",
    )
    .unwrap();
    fs::write(fixture.0.join("workspace/source.txt"), "move this file\n").unwrap();
    fs::write(
        fixture.0.join("workspace/deleted.txt"),
        "delete this file\n",
    )
    .unwrap();
    let expected_paths = json!([
        "answer.py",
        "deleted.txt",
        "moved.txt",
        "patch_target.py",
        "source.txt"
    ])
    .to_string();
    let command = json!(["python3", "check.py", expected_paths]);
    let mut product = Product::open_or_create(
        fixture.config(command, 5000, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = MultiMutationProvider::default();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let result = serve_cli(
        runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("apply one mixed edit batch and run the project check".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    let output = String::from_utf8(output).unwrap();
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(result, RunExit::Success, "{output}\n{diagnostics}");
    assert_eq!(provider.requests.len(), 3);
    let view = runtime.product_view();
    let checks = hooks(&view);
    assert_eq!(checks.len(), 1);
    assert!(matches!(
        checks[0].outcome,
        Some(CanonicalToolOutcome::Effect(ref effect)) if effect.outcome == EffectOutcome::Applied
    ));
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/answer.py")).unwrap(),
        "def answer():\n    return 42\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/patch_target.py")).unwrap(),
        "def patched():\n    return 42\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/moved.txt")).unwrap(),
        "move this file\n"
    );
    assert!(!fixture.0.join("workspace/source.txt").exists());
    assert!(!fixture.0.join("workspace/deleted.txt").exists());
    assert!(!fixture.0.join("workspace/failed.txt").exists());
    assert!(
        diagnostics.contains("project check passed"),
        "{diagnostics}"
    );
}

#[test]
fn hook_start_failure_is_visible_and_preserves_the_completed_edit() {
    if !child("hook_start_failure_is_visible_and_preserves_the_completed_edit") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config(json!(["/missing-check-binary"]), 5000, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([(
            codepursuit::WORKSPACE_WRITE_OPERATION,
            json!({"schema_version":1,"path":"answer.py","content":"saved edit\n"}),
        )]),
        ..Default::default()
    };
    run(runtime, &mut provider);
    assert_eq!(provider.requests.len(), 2);
    let view = runtime.product_view();
    let checks = hooks(&view);
    let hook = checks[0];
    assert!(
        matches!(hook.outcome, Some(CanonicalToolOutcome::Effect(ref effect)) if effect.outcome == EffectOutcome::Failed)
    );
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/answer.py")).unwrap(),
        "saved edit\n"
    );
    assert!(context_text(&provider.requests[1]).contains("missing-check-binary"));
}

#[test]
fn interrupt_settles_the_hook_without_dispatching_another_model_request() {
    if !child("interrupt_settles_the_hook_without_dispatching_another_model_request") {
        return;
    }
    let fixture = Fixture::new();
    let command = json!(["python3", "-c", "import time; time.sleep(30)"]);
    let mut product = Product::open_or_create(
        fixture.config(command, 60000, "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([(
            codepursuit::WORKSPACE_WRITE_OPERATION,
            json!({"schema_version":1,"path":"answer.py","content":"saved before interrupt\n"}),
        )]),
        ..Default::default()
    };
    let session_id = SessionId::new("hooks-session").unwrap();
    let turn_id = TurnId::new("hook-interrupt-turn").unwrap();
    let start = encode_command_jsonl(
        session_id.clone(),
        Some(turn_id.clone()),
        runtime.cursor(),
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("start").unwrap(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: "edit then check".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    let (input, mut commands) = UnixStream::pair().unwrap();
    let (mut output, events) = UnixStream::pair().unwrap();
    events
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let controller = std::thread::spawn(move || {
        commands.write_all(start.as_bytes()).unwrap();
        let mut started_effects = 0;
        let mut sent = false;
        let mut interrupted = false;
        let mut observed_states = Vec::new();
        for line in BufReader::new(events).lines() {
            let event: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if event["kind"] == "snapshot" {
                observed_states.push(event["payload"]["turn"]["state"].clone());
            }
            if event["payload"]["event"]["kind"] == "EffectExecutionStarted" {
                started_effects += 1;
            }
            if !sent
                && started_effects == 2
                && event["kind"] == "snapshot"
                && event["payload"]["turn"]["state"] == "active"
            {
                let interrupt = encode_command_jsonl(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    EventSequence(event["cursor"].as_u64().unwrap()),
                    &RuntimeCommand::Interrupt {
                        command_id: CommandId::new("interrupt").unwrap(),
                        expected_revision: Revision(event["payload"]["revision"].as_u64().unwrap()),
                    },
                )
                .unwrap();
                commands.write_all(interrupt.as_bytes()).unwrap();
                sent = true;
            }
            if event["kind"] == "command.ack" && event["payload"]["command_id"] == "interrupt" {
                commands.shutdown(std::net::Shutdown::Write).unwrap();
            }
            interrupted |=
                event["kind"] == "snapshot" && event["payload"]["turn"]["state"] == "interrupted";
        }
        assert!(
            sent && interrupted,
            "sent={sent}, interrupted={interrupted}, states={observed_states:?}"
        );
    });
    let started = Instant::now();
    let result = serve_headless(runtime, &mut provider, BufReader::new(input), &mut output);
    drop(output);
    let controller_result = controller.join();
    if controller_result.is_err() {
        let view = runtime.product_view();
        let outcomes: Vec<_> = hooks(&view).iter().map(|hook| &hook.outcome).collect();
        panic!("Hook interrupt controller failed; serve={result:?}; outcomes={outcomes:?}");
    }
    result.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(provider.requests.len(), 1);
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/answer.py")).unwrap(),
        "saved before interrupt\n"
    );
    let view = runtime.product_view();
    let checks = hooks(&view);
    assert!(
        matches!(checks[0].outcome, Some(CanonicalToolOutcome::Effect(ref effect)) if effect.outcome == EffectOutcome::Cancelled),
        "expected cancelled Hook outcome, got {:?}",
        checks[0].outcome
    );
}

#[test]
fn feedback_limit_waits_for_all_checks_resets_on_pass_and_persists_across_reopen() {
    if !child("feedback_limit_waits_for_all_checks_resets_on_pass_and_persists_across_reopen") {
        return;
    }
    let fixture = Fixture::new();
    let first_check = r#"import json, pathlib, sys
event = json.load(sys.stdin)
assert event['event'] == 'after_edit'
value = int(pathlib.Path('answer.py').read_text().split('=')[1])
if value != 4:
    print(f'check failed at value {value}', file=sys.stderr)
    sys.exit(1)
print('reset checkpoint passed')
"#;
    let second_check = r#"import json, sys
event = json.load(sys.stdin)
assert event['event'] == 'after_edit'
print('second configured check settled')
"#;
    let checks = vec![
        json!({"id":"first-check", "command":["python3","-c",first_check], "timeout_ms":5000}),
        json!({"id":"second-check", "command":["python3","-c",second_check], "timeout_ms":5000}),
    ];
    let mut product = Product::open_or_create(
        fixture.config_with_checks(checks.clone(), "allow_once"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = RepeatedEditProvider::default();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let result = serve_cli(
        runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("make successive edits and run configured checks".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(result, RunExit::Failed);
    assert_eq!(provider.requests.len(), 21);
    assert_eq!(hooks(&runtime.product_view()).len(), 42);
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/answer.py")).unwrap(),
        "value = 20\n"
    );
    let expected_reason = codepursuit_protocol::TurnFailureReason::ToolFeedbackLimit { limit: 16 };
    assert_eq!(
        runtime
            .projection()
            .current_turn()
            .and_then(|turn| turn.failure_reason()),
        Some(expected_reason)
    );
    let outcomes: Vec<_> = hooks(&runtime.product_view())
        .into_iter()
        .map(|hook| match hook.outcome.as_ref().unwrap() {
            CanonicalToolOutcome::Effect(effect) => effect.outcome,
            other => panic!("unexpected Hook outcome {other:?}"),
        })
        .collect();
    assert_eq!(outcomes.len(), 42);
    assert_eq!(
        &outcomes[outcomes.len() - 2..],
        &[EffectOutcome::Failed, EffectOutcome::Applied]
    );
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(
        diagnostics.contains("tool feedback limit after 16 consecutive failed after-edit batches"),
        "{diagnostics}"
    );
    drop(product);

    let mut product = Product::open_existing(
        fixture.config_with_checks(checks, "allow_once"),
        SessionId::new("hooks-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let view = runtime.product_view();
    assert_eq!(
        view.runtime.current_turn_failure_reason,
        Some(expected_reason)
    );
    assert_eq!(hooks(&view).len(), 42, "reopen must not rerun old checks");
    let mut provider = ScriptedProvider::default();
    let (output, diagnostics) = run(runtime, &mut provider);
    assert_eq!(provider.requests.len(), 1);
    assert!(matches!(
        provider.requests[0],
        ProviderRequest::Start { .. }
    ));
    assert_eq!(
        runtime
            .projection()
            .current_turn()
            .unwrap()
            .failure_reason(),
        None
    );
    assert_eq!(hooks(&runtime.product_view()).len(), 42);
    assert!(!output.is_empty() || !diagnostics.is_empty());
}
