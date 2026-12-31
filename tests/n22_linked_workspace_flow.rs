#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use codepursuit::{
    BuiltinToolError, BuiltinToolExecutor, BuiltinToolPlanner, CancellableProviderPort, CliOptions,
    InstructionStatus, PROCESS_RUN_OPERATION, Product, ProductConfig, RunExit, SessionRuntime,
    VERIFICATION_RUN_OPERATION, WORKSPACE_PATCH_OPERATION, WORKSPACE_READ_OPERATION, serve_cli,
};
use codepursuit_core::{
    ContextFragmentContent, ContextFragmentKind, ProviderCancellationOutcome, ProviderEvent,
    ProviderPort, ProviderRequest, ReducerEvent, RuntimePortError, TurnTerminalState,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation, ProcessExecutionError};
use codepursuit_protocol::{
    AssistantItemId, CanonicalToolOutcome, EffectOutcome, ModelAttemptId, SessionId, ToolCallId,
    WorkspaceId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use scripted_tools::{
    ScriptedProvider, outcome_texts, run, text_response_events, tool_batch_events,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, PartialEq, Eq)]
struct DurableSessionSnapshot {
    revision: i64,
    last_event_sequence: i64,
    workspace_bindings: Vec<(String, i64, Vec<u8>)>,
    events: Vec<(i64, String, String)>,
}

fn durable_session_snapshot(database: &Path) -> DurableSessionSnapshot {
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let (revision, last_event_sequence) = connection
        .query_row(
            "SELECT revision, last_event_sequence FROM runtime_projection WHERE session_id = ?1",
            [SESSION],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let workspace_bindings = connection
        .prepare(
            "SELECT workspace_id, identity_schema_version, root_identity
             FROM workspace_root_bindings WHERE session_id = ?1 ORDER BY workspace_id",
        )
        .unwrap()
        .query_map([SESSION], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let events = connection
        .prepare(
            "SELECT sequence, event_id, payload_json
             FROM execution_events WHERE session_id = ?1 ORDER BY sequence",
        )
        .unwrap()
        .query_map([SESSION], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    DurableSessionSnapshot {
        revision,
        last_event_sequence,
        workspace_bindings,
        events,
    }
}

const PRIMARY_ID: &str = "n22-flow-primary";
const LINKED_ID: &str = "n22-flow-linked";
const SESSION: &str = "n22-linked-flow-session";
const KEY: &str = "CODEPURSUIT_N22_LINKED_FLOW_TEST_KEY";
const CHILD: &str = "CODEPURSUIT_N22_LINKED_FLOW_TEST_CHILD";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-n22-linked-flow-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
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

fn git(root: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=CodePursuit Tests",
            "-c",
            "user.email=tests@localhost",
        ])
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn configuration(
    directory: &TestDirectory,
    primary: &Path,
    linked: &Path,
    session: &SessionId,
) -> (PathBuf, String) {
    let config_path = directory.path().join("config.json");
    let config_text = json!({
        "schema_version": 2,
        "database_path": directory.path().join("session.db"),
        "workspace_root": primary,
        "workspace_id": PRIMARY_ID,
        "linked_workspace": {"workspace_id": LINKED_ID, "root": linked},
        "session_id": session.as_str(),
        "provider": {
            "kind": "openai", "origin": "https://provider.invalid", "base_path": "/v1",
            "destination_fingerprint": "n22-flow-fixture-v1", "account_profile": "n22-flow-fixture",
            "api_revision": "2026-08-24", "model": "n22-flow-fixed-provider",
            "transport_options_fingerprint": "n22-flow-transport-v1", "credential_env": KEY
        },
        "builtin_policy": "coding",
        "approval_policy": "ask",
        "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": u64::MAX}
    })
    .to_string();
    std::fs::write(&config_path, &config_text).unwrap();
    (config_path, config_text)
}

fn strong_process_available(root: &Path, workspace_id: WorkspaceId) -> bool {
    let workspace = ManagedWorkspace::open(root, workspace_id).unwrap();
    let planner = BuiltinToolPlanner::new(&workspace);
    let intent = planner
        .plan_intent(
            &codepursuit_protocol::ModelAttemptId::new("n22-linked-flow-strong-preflight").unwrap(),
            codepursuit_protocol::ToolCallId::new("n22-linked-flow-strong-preflight").unwrap(),
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
        )
        .unwrap();
    match BuiltinToolExecutor::new(&workspace).execute_intent(&intent) {
        Ok(execution) => execution.outcome() == EffectOutcome::Applied,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable)) => false,
        Err(error) => panic!("Strong process.run preflight failed unexpectedly: {error}"),
    }
}

fn changes_history(config_path: &Path, workspace_id: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["changes", "--config"])
        .arg(config_path)
        .args([
            "--history",
            "--workspace",
            workspace_id,
            "--path",
            "same.txt",
            "--json",
            SESSION,
        ])
        .env_remove(KEY)
        .output()
        .unwrap()
}

fn changes_json(config_path: &Path, workspace_id: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["changes", "--config"])
        .arg(config_path)
        .args(["--workspace", workspace_id, "--json", SESSION])
        .env_remove(KEY)
        .output()
        .unwrap()
}

fn changes_text(config_path: &Path, workspace_id: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["changes", "--config"])
        .arg(config_path)
        .args(["--workspace", workspace_id, SESSION])
        .env_remove(KEY)
        .output()
        .unwrap()
}

#[test]
fn n22_product_linked_workspaces_read_write_execute_reopen_and_keep_history_by_root() {
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "n22_product_linked_workspaces_read_write_execute_reopen_and_keep_history_by_root",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(KEY, "synthetic-n22-linked-workspace-key-no-network")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return;
    }

    let directory = TestDirectory::new();
    let primary = directory.path().join("primary");
    let linked = directory.path().join("linked");
    std::fs::create_dir(&primary).unwrap();
    std::fs::create_dir(&linked).unwrap();
    for (root, initial) in [
        (&primary, "PRIMARY_BASE_CONTENT\n"),
        (&linked, "LINKED_BASE_CONTENT\n"),
    ] {
        git(root, &["init", "--quiet"]);
        std::fs::create_dir(root.join("work")).unwrap();
        std::fs::write(root.join("same.txt"), initial).unwrap();
        git(root, &["add", "same.txt"]);
        git(
            root,
            &["commit", "--quiet", "-m", "N22 linked workspace fixture"],
        );
    }
    if !strong_process_available(&primary, WorkspaceId::new(PRIMARY_ID).unwrap()) {
        assert!(
            std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none(),
            "N22 linked-workspace acceptance requires actual Strong enforcement"
        );
        eprintln!("SKIP: N22 linked-workspace flow requires Strong enforcement");
        return;
    }

    let session = SessionId::new(SESSION).unwrap();
    let (config_path, config_text) = configuration(&directory, &primary, &linked, &session);
    let mut product = Product::open_or_create(
        ProductConfig::from_json(&config_text).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let process_script = format!(
        "set -eu; test \"$(pwd)\" = \"/workspaces/{LINKED_ID}/work\"; test \"$(/usr/bin/cat /workspace/same.txt)\" = \"PRIMARY_MANAGED_CONTENT\"; test \"$(/usr/bin/cat /workspaces/{LINKED_ID}/same.txt)\" = \"LINKED_MANAGED_CONTENT\"; printf 'N22_STRONG_TWO_ROOT_CWD=%s\\n' \"$(pwd)\""
    );
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            (
                WORKSPACE_READ_OPERATION,
                json!({"schema_version":1,"workspace_id":PRIMARY_ID,"path":"same.txt"}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"schema_version":1,"workspace_id":LINKED_ID,"path":"same.txt"}),
            ),
            (
                WORKSPACE_PATCH_OPERATION,
                json!({
                    "schema_version":1,
                    "workspace_id":PRIMARY_ID,
                    "path":"same.txt",
                    "edits":[{"old_text":"PRIMARY_BASE_CONTENT\n","new_text":"PRIMARY_MANAGED_CONTENT\n"}]
                }),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                json!({
                    "schema_version":1,
                    "argv":["/bin/true"],
                    "workspace_ids":[PRIMARY_ID,LINKED_ID],
                    "cwd_workspace_id":PRIMARY_ID,
                    "cwd":null,
                    "timeout_ms":5000
                }),
            ),
            (
                WORKSPACE_PATCH_OPERATION,
                json!({
                    "schema_version":1,
                    "workspace_id":LINKED_ID,
                    "path":"same.txt",
                    "edits":[{"old_text":"LINKED_BASE_CONTENT\n","new_text":"LINKED_MANAGED_CONTENT\n"}]
                }),
            ),
            (
                PROCESS_RUN_OPERATION,
                json!({
                    "schema_version":1,
                    "argv":["/bin/sh","-c",process_script],
                    "workspace_ids":[PRIMARY_ID,LINKED_ID],
                    "cwd_workspace_id":LINKED_ID,
                    "cwd":"work",
                    "filesystem_scope":"workspace",
                    "network_scope":"denied",
                    "timeout_ms":5000
                }),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                json!({
                    "schema_version":1,
                    "argv":["/bin/true"],
                    "workspace_ids":[PRIMARY_ID,LINKED_ID],
                    "cwd_workspace_id":LINKED_ID,
                    "cwd":"work",
                    "timeout_ms":5000
                }),
            ),
        ]),
        ..Default::default()
    };
    let (runtime, _, _) = product.parts_mut();
    let (output, diagnostics) = run(runtime, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert!(
        outcomes
            .iter()
            .filter(|(outcome, _)| *outcome == EffectOutcome::Applied)
            .count()
            >= 3,
        "{outcomes:?}\n{diagnostics}"
    );
    assert!(output.contains("local task complete"), "{output}");
    assert!(
        diagnostics.contains("n22-flow-primary:same.txt"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("n22-flow-linked:same.txt"),
        "{diagnostics}"
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(codepursuit_core::TurnTerminalState::Committed)
    );
    assert!(
        outcomes
            .iter()
            .any(|(_, text)| text.contains("PRIMARY_BASE_CONTENT")),
        "{outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|(_, text)| text.contains("LINKED_BASE_CONTENT")),
        "{outcomes:?}"
    );
    assert_eq!(
        std::fs::read_to_string(primary.join("same.txt")).unwrap(),
        "PRIMARY_MANAGED_CONTENT\n"
    );
    assert_eq!(
        std::fs::read_to_string(linked.join("same.txt")).unwrap(),
        "LINKED_MANAGED_CONTENT\n"
    );
    let process_result: Value = outcomes
        .iter()
        .find_map(|(_, text)| {
            let result: Value = serde_json::from_str(text).ok()?;
            result["stdout"]
                .as_str()?
                .starts_with("N22_STRONG_TWO_ROOT_CWD=")
                .then_some(result)
        })
        .expect("process result identifies selected workspace roots");
    assert_eq!(process_result["sandbox"], "strong");
    assert_eq!(process_result["filesystem"], "workspace_read_write");
    assert_eq!(process_result["network"], "denied");
    assert_eq!(process_result["exit_code"], 0);
    assert_eq!(
        process_result["workspace_ids"],
        json!([PRIMARY_ID, LINKED_ID])
    );
    assert_eq!(process_result["cwd_workspace_id"], LINKED_ID);
    assert_eq!(process_result["cwd"], "work");
    assert!(
        process_result["stdout"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "N22_STRONG_TWO_ROOT_CWD=/workspaces/{LINKED_ID}/work"
            ))
    );
    let revision = runtime.projection().revision();
    assert_eq!(runtime.projection().managed_mutations().len(), 2);
    drop(product);

    // Model the host updating a linked file between process exit and reopening
    // the same Session; the reopened production Workspace read must observe it.
    std::fs::write(linked.join("same.txt"), "LINKED_HOST_UPDATE_AFTER_CLOSE\n").unwrap();
    let mut reopened = Product::open_existing(
        ProductConfig::from_json(&config_text).unwrap(),
        session.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = reopened.parts_mut();
    assert_eq!(runtime.projection().revision(), revision);
    let mut next_provider = ScriptedProvider {
        calls: VecDeque::from([(
            WORKSPACE_READ_OPERATION,
            json!({"schema_version":1,"workspace_id":LINKED_ID,"path":"same.txt"}),
        )]),
        ..Default::default()
    };
    let (output, diagnostics) = run(runtime, &mut next_provider);
    let outcomes = outcome_texts(&next_provider);
    assert!(output.contains("local task complete"), "{output}");
    assert!(
        outcomes.iter().any(|(outcome, text)| {
            *outcome == EffectOutcome::Applied && text.contains("LINKED_HOST_UPDATE_AFTER_CLOSE")
        }),
        "{outcomes:?}\n{diagnostics}"
    );
    drop(reopened);

    // A missing linked root must reject Product reopen without changing the
    // durable binding, event log, or projection cursor. Read-only export and
    // managed history remain available from the Session's local data.
    let database = directory.path().join("session.db");
    let before_missing = durable_session_snapshot(&database);
    assert_eq!(before_missing.workspace_bindings.len(), 2);
    assert_eq!(
        before_missing
            .workspace_bindings
            .iter()
            .map(|(workspace_id, _, _)| workspace_id.as_str())
            .collect::<Vec<_>>(),
        vec![LINKED_ID, PRIMARY_ID]
    );
    let offline_linked = directory.path().join("offline-linked");
    std::fs::rename(&linked, &offline_linked).unwrap();
    let reopen_error = match Product::open_existing(
        ProductConfig::from_json(&config_text).unwrap(),
        session.clone(),
        ProcessCancellation::default(),
        |_| {},
    ) {
        Ok(_) => panic!("Product reopen must fail while its configured linked root is absent"),
        Err(error) => error,
    };
    assert!(
        reopen_error.code() == "product.session",
        "a missing linked root should fail during Product Session open: {reopen_error}"
    );
    let after_missing = durable_session_snapshot(&database);
    assert_eq!(after_missing, before_missing);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
    assert_eq!(
        journal.projection().revision().0 as i64,
        before_missing.revision
    );
    assert_eq!(
        journal.last_event_sequence().0 as i64,
        before_missing.last_event_sequence
    );
    let primary_workspace =
        ManagedWorkspace::open(&primary, WorkspaceId::new(PRIMARY_ID).unwrap()).unwrap();
    journal
        .verify_workspace_root_binding(primary_workspace.binding())
        .expect("the failed linked reopen must not downgrade the primary root binding");
    drop(journal);

    let export = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args([
            "export",
            "--config",
            config_path.to_str().unwrap(),
            "--json",
            session.as_str(),
        ])
        .env_remove(KEY)
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "offline export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let exported: Value = serde_json::from_slice(&export.stdout).unwrap();
    assert_eq!(exported["session_id"], SESSION);
    assert!(
        exported
            .to_string()
            .contains("LINKED_HOST_UPDATE_AFTER_CLOSE")
    );
    let linked_history = changes_history(&config_path, LINKED_ID);
    assert!(
        linked_history.status.success(),
        "offline linked history failed: {}",
        String::from_utf8_lossy(&linked_history.stderr)
    );
    let linked_history: Value = serde_json::from_slice(&linked_history.stdout).unwrap();
    assert_eq!(linked_history["workspace_id"], LINKED_ID);
    assert_eq!(linked_history["managed_history"][0]["path"], "same.txt");
    assert!(
        linked_history["managed_history"][0]["patch"]["text"]
            .as_str()
            .unwrap()
            .contains("LINKED_MANAGED_CONTENT")
    );

    std::fs::rename(&offline_linked, &linked).unwrap();
    let mut restored = Product::open_existing(
        ProductConfig::from_json(&config_text).unwrap(),
        session.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = restored.parts_mut();
    assert_eq!(
        runtime.projection().revision().0 as i64,
        before_missing.revision
    );
    let mut continued_provider = ScriptedProvider {
        calls: VecDeque::from([(
            WORKSPACE_READ_OPERATION,
            json!({"schema_version":1,"workspace_id":LINKED_ID,"path":"same.txt"}),
        )]),
        ..Default::default()
    };
    let (output, diagnostics) = run(runtime, &mut continued_provider);
    assert!(
        output.contains("local task complete"),
        "{output}\n{diagnostics}"
    );
    assert!(
        outcome_texts(&continued_provider)
            .iter()
            .any(|(outcome, text)| {
                *outcome == EffectOutcome::Applied
                    && text.contains("LINKED_HOST_UPDATE_AFTER_CLOSE")
            }),
        "restored linked root should continue the same Session: {:?}",
        outcome_texts(&continued_provider)
    );
    drop(restored);

    for (workspace_id, expected_content) in [
        (PRIMARY_ID, "PRIMARY_MANAGED_CONTENT"),
        (LINKED_ID, "LINKED_MANAGED_CONTENT"),
    ] {
        let output = changes_history(&config_path, workspace_id);
        assert!(
            output.status.success(),
            "history for {workspace_id} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let history: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(history["workspace_id"], workspace_id);
        let verifications = history["verifications"].as_array().unwrap();
        assert_eq!(verifications.len(), 2, "{history}");
        assert_eq!(verifications[0]["command"], verifications[1]["command"]);
        assert_eq!(
            verifications[0]["workspace_ids"],
            json!([PRIMARY_ID, LINKED_ID])
        );
        assert_eq!(verifications[0]["cwd_workspace_id"], PRIMARY_ID);
        assert_eq!(verifications[0]["cwd"], ".");
        assert_eq!(
            verifications[1]["workspace_ids"],
            json!([PRIMARY_ID, LINKED_ID])
        );
        assert_eq!(verifications[1]["cwd_workspace_id"], LINKED_ID);
        assert_eq!(verifications[1]["cwd"], "work");
        let later_edit = &verifications[0]["subsequent_edit"];
        assert_eq!(later_edit["workspace_id"], LINKED_ID);
        assert_eq!(later_edit["path"], "same.txt");
        if workspace_id == LINKED_ID {
            assert_eq!(
                later_edit["tool_call_id"],
                history["managed_history"][0]["tool_call_id"]
            );
        }
        assert!(verifications[1].get("subsequent_edit").is_none());
        let entries = history["managed_history"].as_array().unwrap();
        assert_eq!(
            entries.len(),
            1,
            "history crossed Workspace roots: {history}"
        );
        assert_eq!(entries[0]["workspace_id"], workspace_id);
        assert_eq!(entries[0]["path"], "same.txt");
        assert!(
            entries[0]["patch"]["text"]
                .as_str()
                .unwrap()
                .contains(expected_content)
        );
    }
    let output = changes_json(&config_path, PRIMARY_ID);
    assert!(
        output.status.success(),
        "changes JSON failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let changes: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        changes["verifications"][0]["workspace_ids"],
        json!([PRIMARY_ID, LINKED_ID])
    );
    assert_eq!(changes["verifications"][0]["cwd_workspace_id"], PRIMARY_ID);
    assert_eq!(changes["verifications"][0]["cwd"], ".");
    assert_eq!(changes["verifications"][1]["cwd_workspace_id"], LINKED_ID);
    assert_eq!(changes["verifications"][1]["cwd"], "work");

    let output = changes_text(&config_path, PRIMARY_ID);
    assert!(
        output.status.success(),
        "changes text failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let changes = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        changes
            .matches("visible roots=[n22-flow-primary,n22-flow-linked]")
            .count(),
        2,
        "{changes}"
    );
    assert!(
        changes.contains("cwd_workspace_id=n22-flow-primary cwd=."),
        "{changes}"
    );
    assert!(
        changes.contains("cwd_workspace_id=n22-flow-linked cwd=work"),
        "{changes}"
    );
    println!(
        "N22 linked workspace tool integration: fixed-provider Product turn, two managed roots, actual Strong multi-root execution, same-session host update on reopen, root-filtered history, and verification location projections passed; this is not real-model evidence"
    );
}

const A03_PRIMARY_ROOT: &str = "A03_PRIMARY_ROOT_BASELINE";
const A03_LINKED_ROOT: &str = "A03_LINKED_ROOT_BASELINE";
const A03_PRIMARY_AGENTS: &str = "A03_PRIMARY_NESTED_AGENTS";
const A03_LINKED_AGENTS: &str = "A03_LINKED_NESTED_AGENTS";
const A03_PRIMARY_CLAUDE: &str = "A03_PRIMARY_NESTED_CLAUDE";
const A03_LINKED_CLAUDE: &str = "A03_LINKED_NESTED_CLAUDE";
const A03_PRIMARY_CONTENT: &str = "ordinary primary file content";
const A03_LINKED_CONTENT: &str = "ordinary linked file content";

#[derive(Clone, Copy, Debug)]
enum A03Proposal {
    DefaultPrimary,
    ExplicitPrimary,
    Linked,
    Parallel,
}

#[derive(Default)]
struct A03BatchProvider {
    requests: Vec<ProviderRequest>,
}

impl ProviderPort for A03BatchProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        let first = self.requests.is_empty();
        self.requests.push(request);
        if first {
            Ok(tool_batch_events(
                &attempt_id,
                vec![
                    (
                        ToolCallId::new("a03-primary").unwrap(),
                        WORKSPACE_READ_OPERATION.to_owned(),
                        json!({"schema_version": 1, "workspace_id": PRIMARY_ID, "path": "src/file.txt"}),
                    ),
                    (
                        ToolCallId::new("a03-linked").unwrap(),
                        WORKSPACE_READ_OPERATION.to_owned(),
                        json!({"schema_version": 1, "workspace_id": LINKED_ID, "path": "src/file.txt"}),
                    ),
                ],
            ))
        } else {
            Ok(text_response_events(
                &attempt_id,
                AssistantItemId::new("a03-batch-answer").unwrap(),
                "local task complete".to_owned(),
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

impl CancellableProviderPort for A03BatchProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        _: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }
}

#[derive(Debug)]
struct A03CliObservation {
    result: Result<RunExit, String>,
    output: String,
    diagnostics: String,
}

enum A03CliInput<'a> {
    InitialPrompt(&'a str),
    Message(&'a str),
    Status,
}

fn a03_cli<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: A03CliInput<'_>,
) -> A03CliObservation {
    let (prompt, interactive, input) = match input {
        A03CliInput::InitialPrompt(prompt) => (Some(prompt.to_owned()), false, Vec::new()),
        // Closing stdin after the line lets the CLI drain the accepted Turn;
        // sending /exit while the Provider is active would interrupt it.
        A03CliInput::Message(prompt) => (None, true, format!("{prompt}\n").into_bytes()),
        A03CliInput::Status => (None, true, b"/status\n/exit\n".to_vec()),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let result = serve_cli(
        runtime,
        provider,
        Cursor::new(input),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt,
            attachments: Vec::new(),
            interactive,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .map_err(|error| error.to_string());
    A03CliObservation {
        result,
        output: String::from_utf8_lossy(&output).into_owned(),
        diagnostics: String::from_utf8_lossy(&diagnostics).into_owned(),
    }
}

fn a03_events(runtime: &SessionRuntime) -> Vec<ReducerEvent> {
    runtime
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .map(|record| record.event().clone())
        .collect()
}

fn a03_turn(runtime: &SessionRuntime) -> Option<(String, Option<TurnTerminalState>)> {
    runtime
        .projection()
        .current_turn()
        .map(|turn| (turn.id().as_str().to_owned(), turn.terminal()))
}

struct A03Observation {
    policy: &'static str,
    primary: PathBuf,
    linked: PathBuf,
    initial_cli: A03CliObservation,
    initial_requests: Vec<ProviderRequest>,
    initial_turn: Option<(String, Option<TurnTerminalState>)>,
    initial_status: InstructionStatus,
    after_read_status: InstructionStatus,
    status_cli: A03CliObservation,
    status_requests: usize,
    next_cli: A03CliObservation,
    next_requests: Vec<ProviderRequest>,
    next_turn: Option<(String, Option<TurnTerminalState>)>,
    next_status: InstructionStatus,
    initial_events: Vec<ReducerEvent>,
    reopened_status: InstructionStatus,
    reopened_cli: A03CliObservation,
    reopened_requests: Vec<ProviderRequest>,
    reopened_turn: Option<(String, Option<TurnTerminalState>)>,
    reopened_after_turn_status: InstructionStatus,
    reopened_events: Vec<ReducerEvent>,
    reopened_session: SessionId,
}

// Gather the entire scenario before asserting so a failing rule assertion still
// observes the next Turn and reopen. TestDirectory cleans the DB and roots on
// normal return or panic, after Product's owner and journal have been dropped.
fn a03_observe(
    proposal: A03Proposal,
    policy: &'static str,
    primary_file_exists: bool,
) -> A03Observation {
    let directory = TestDirectory::new();
    let primary = directory.path().join("primary");
    let linked = directory.path().join("linked");
    for (root, root_marker, agents, claude) in [
        (
            &primary,
            A03_PRIMARY_ROOT,
            A03_PRIMARY_AGENTS,
            A03_PRIMARY_CLAUDE,
        ),
        (
            &linked,
            A03_LINKED_ROOT,
            A03_LINKED_AGENTS,
            A03_LINKED_CLAUDE,
        ),
    ] {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("AGENTS.md"), format!("Follow {root_marker}.\n")).unwrap();
        std::fs::write(root.join("src/AGENTS.md"), format!("Follow {agents}.\n")).unwrap();
        std::fs::write(root.join("src/CLAUDE.md"), format!("Follow {claude}.\n")).unwrap();
    }
    if primary_file_exists {
        std::fs::write(primary.join("src/file.txt"), A03_PRIMARY_CONTENT).unwrap();
    }
    std::fs::write(linked.join("src/file.txt"), A03_LINKED_CONTENT).unwrap();
    let session = SessionId::new("a03-rule-root-session").unwrap();
    let config = json!({
        "schema_version": 2,
        "database_path": directory.path().join("session.db"),
        "workspace_root": primary,
        "workspace_id": PRIMARY_ID,
        "linked_workspace": {"workspace_id": LINKED_ID, "root": linked},
        "session_id": session.as_str(),
        "provider": {
            "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "synthetic", "account_profile": "synthetic",
            "api_revision": "2026-10-22", "model": "scripted-no-model-inference",
            "transport_options_fingerprint": "synthetic", "api_surface": "chat_completions"
        },
        "builtin_policy": "read_only", "approval_policy": "allow_once",
        "instruction_policy": policy, "egress": {"expires_at_unix_ms": u64::MAX}
    })
    .to_string();
    let mut product = Product::open_or_create(
        ProductConfig::from_json(&config).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let runtime = product.parts_mut().0;
    let initial_status = runtime.instruction_status();
    let (initial_cli, initial_requests) = match proposal {
        A03Proposal::Parallel => {
            let mut provider = A03BatchProvider::default();
            let result = a03_cli(
                runtime,
                &mut provider,
                A03CliInput::InitialPrompt("inspect the project file"),
            );
            (result, provider.requests)
        }
        _ => {
            let arguments = match proposal {
                A03Proposal::DefaultPrimary => json!({"schema_version": 1, "path": "src/file.txt"}),
                A03Proposal::ExplicitPrimary => {
                    json!({"schema_version": 1, "workspace_id": PRIMARY_ID, "path": "src/file.txt"})
                }
                A03Proposal::Linked => {
                    json!({"schema_version": 1, "workspace_id": LINKED_ID, "path": "src/file.txt"})
                }
                A03Proposal::Parallel => unreachable!(),
            };
            let mut provider = ScriptedProvider {
                calls: VecDeque::from([(WORKSPACE_READ_OPERATION, arguments)]),
                ..Default::default()
            };
            let result = a03_cli(
                runtime,
                &mut provider,
                A03CliInput::InitialPrompt("inspect the project file"),
            );
            (result, provider.requests)
        }
    };
    let initial_turn = a03_turn(runtime);
    let after_read_status = runtime.instruction_status();
    let initial_events = a03_events(runtime);
    let mut status_provider = ScriptedProvider::default();
    let status_cli = a03_cli(runtime, &mut status_provider, A03CliInput::Status);
    let status_requests = status_provider.requests.len();
    let mut next_provider = ScriptedProvider::default();
    let next_cli = a03_cli(
        runtime,
        &mut next_provider,
        A03CliInput::Message("continue without reading"),
    );
    let next_turn = a03_turn(runtime);
    let next_status = runtime.instruction_status();
    drop(product);

    let mut reopened = Product::open_existing(
        ProductConfig::from_json(&config).unwrap(),
        session,
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let runtime = reopened.parts_mut().0;
    let reopened_session = runtime.projection().session_id().clone();
    let reopened_status = runtime.instruction_status();
    let mut reopened_provider = ScriptedProvider::default();
    let reopened_cli = a03_cli(
        runtime,
        &mut reopened_provider,
        A03CliInput::Message("continue after reopen"),
    );
    let reopened_turn = a03_turn(runtime);
    let reopened_after_turn_status = runtime.instruction_status();
    let reopened_events = a03_events(runtime);
    drop(reopened);

    A03Observation {
        policy,
        primary,
        linked,
        initial_cli,
        initial_requests,
        initial_turn,
        initial_status,
        after_read_status,
        status_cli,
        status_requests,
        next_cli,
        next_requests: next_provider.requests,
        next_turn,
        next_status,
        initial_events,
        reopened_status,
        reopened_cli,
        reopened_requests: reopened_provider.requests,
        reopened_turn,
        reopened_after_turn_status,
        reopened_events,
        reopened_session,
    }
}

fn a03_context(request: &ProviderRequest) -> &codepursuit_core::CompiledContext {
    match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    }
}

fn a03_attempt(request: &ProviderRequest) -> &ModelAttemptId {
    request.attempt_id()
}

fn a03_intent<'a>(
    events: &'a [ReducerEvent],
    attempt: &ModelAttemptId,
    call: &str,
) -> &'a codepursuit_core::ToolIntent {
    let intents: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ReducerEvent::ToolIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
            } if attempt_id == attempt && tool_call_id.as_str() == call => Some(intent),
            _ => None,
        })
        .collect();
    assert_eq!(intents.len(), 1, "missing or duplicate intent for {call}");
    intents[0]
}

fn a03_assert_read(
    observation: &A03Observation,
    events: &[ReducerEvent],
    call: &str,
    workspace_id: &str,
    expected: EffectOutcome,
    content: Option<&str>,
) {
    let attempt = a03_attempt(&observation.initial_requests[0]);
    let intent = a03_intent(events, attempt, call);
    let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(intent.normalized_operation(), WORKSPACE_READ_OPERATION);
    assert_eq!(arguments["workspace_id"], workspace_id);
    assert_eq!(arguments["path"], "src/file.txt");
    assert_eq!(intent.principal().workspace_id().as_str(), PRIMARY_ID);
    assert_eq!(
        intent.resources(),
        &[format!("workspace:{workspace_id}:src/file.txt:read")]
    );

    let committed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ReducerEvent::ToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome,
            } if attempt_id == attempt && tool_call_id.as_str() == call => {
                Some((intent_digest, outcome))
            }
            _ => None,
        })
        .collect();
    assert_eq!(committed.len(), 1, "missing committed outcome for {call}");
    assert_eq!(committed[0].0, intent.digest());
    let CanonicalToolOutcome::Effect(effect) = committed[0].1 else {
        panic!("expected effect outcome for {call}: {:?}", committed[0].1);
    };
    assert_eq!(effect.effect_id, *intent.effect().effect_id());
    assert_eq!(effect.outcome, expected);
    let result = effect.result.as_ref().expect("read returned a result");
    let text = result.content().as_str();
    if let Some(content) = content {
        assert!(
            text.contains(&format!("workspace_id: {workspace_id}\n")),
            "{text}"
        );
        assert!(text.contains("path: src/file.txt\n"), "{text}");
        assert!(text.contains(content), "{text}");
        let other_content = if workspace_id == PRIMARY_ID {
            A03_LINKED_CONTENT
        } else {
            A03_PRIMARY_CONTENT
        };
        assert!(!text.contains(other_content), "{text}");
    } else {
        let failure: Value = serde_json::from_str(text).unwrap();
        assert_eq!(failure["workspace_id"], workspace_id);
        assert_eq!(failure["path"], "src/file.txt");
        assert_eq!(failure["error"], "not_found");
    }

    let recorded: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
                outcome,
                result,
            } if attempt_id == attempt && tool_call_id.as_str() == call => {
                Some((intent_digest, effect_id, outcome, result))
            }
            _ => None,
        })
        .collect();
    assert_eq!(recorded.len(), 1, "missing recorded effect for {call}");
    assert_eq!(recorded[0].0, intent.digest());
    assert_eq!(recorded[0].1, &effect.effect_id);
    assert_eq!(*recorded[0].2, expected);
    assert_eq!(recorded[0].3, &effect.result);

    let forwarded: Vec<_> = a03_context(&observation.initial_requests[1])
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } if attempt_id == attempt && tool_call_id.as_str() == call => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(
        forwarded,
        vec![committed[0].1],
        "provider outcome for {call}"
    );
}

fn a03_assert_parallel_events(observation: &A03Observation) {
    let attempt = a03_attempt(&observation.initial_requests[0]);
    let started: Vec<_> = observation
        .initial_events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            ReducerEvent::ToolEffectExecutionStarted {
                attempt_id,
                tool_call_id,
                ..
            } if attempt_id == attempt
                && matches!(tool_call_id.as_str(), "a03-primary" | "a03-linked") =>
            {
                Some((index, tool_call_id.as_str()))
            }
            _ => None,
        })
        .collect();
    let outcomes: Vec<_> = observation
        .initial_events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                tool_call_id,
                ..
            } if attempt_id == attempt
                && matches!(tool_call_id.as_str(), "a03-primary" | "a03-linked") =>
            {
                Some(index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(started.len(), 2, "{started:?}");
    assert!(started.iter().any(|(_, call)| *call == "a03-primary"));
    assert!(started.iter().any(|(_, call)| *call == "a03-linked"));
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert!(
        started.iter().all(|(index, _)| *index < outcomes[0]),
        "{started:?} {outcomes:?}"
    );
}

fn a03_assert_rules(request: &ProviderRequest, policy: &str, nested_active: bool) {
    let project_texts: Vec<_> = a03_context(request)
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::ProjectInstruction)
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let contains = |marker: &str| project_texts.iter().any(|text| text.contains(marker));
    let markers = [
        (A03_PRIMARY_ROOT, contains(A03_PRIMARY_ROOT)),
        (A03_LINKED_ROOT, contains(A03_LINKED_ROOT)),
        (A03_PRIMARY_AGENTS, contains(A03_PRIMARY_AGENTS)),
        (A03_LINKED_AGENTS, contains(A03_LINKED_AGENTS)),
        (A03_PRIMARY_CLAUDE, contains(A03_PRIMARY_CLAUDE)),
        (A03_LINKED_CLAUDE, contains(A03_LINKED_CLAUDE)),
    ];
    assert!(contains(A03_PRIMARY_ROOT), "project markers: {markers:?}");
    assert!(!contains(A03_LINKED_ROOT), "project markers: {markers:?}");
    assert_eq!(
        contains(A03_PRIMARY_AGENTS),
        nested_active,
        "project markers: {markers:?}"
    );
    assert!(!contains(A03_LINKED_AGENTS), "project markers: {markers:?}");
    assert_eq!(
        contains(A03_PRIMARY_CLAUDE),
        nested_active && policy == "agents_and_claude",
        "project markers: {markers:?}"
    );
    assert!(!contains(A03_LINKED_CLAUDE), "project markers: {markers:?}");
}

fn a03_assert_status(
    observation: &A03Observation,
    status: &InstructionStatus,
    nested_active: bool,
) {
    assert_eq!(status.policy, observation.policy);
    let source = |path: &str| {
        status
            .sources
            .iter()
            .filter(|source| source.model_source == path)
            .collect::<Vec<_>>()
    };
    let root = source("AGENTS.md");
    assert_eq!(root.len(), 1, "{status:?}");
    assert_eq!(root[0].local_path, observation.primary.join("AGENTS.md"));
    assert_eq!(root[0].scope, "Workspace root and descendants");
    assert!(root[0].enabled && root[0].issue.is_none(), "{status:?}");
    for (path, expected) in [
        ("src/AGENTS.md", nested_active),
        (
            "src/CLAUDE.md",
            nested_active && observation.policy == "agents_and_claude",
        ),
    ] {
        let entries = source(path);
        assert_eq!(entries.len(), if expected { 1 } else { 0 }, "{status:?}");
        if let Some(entry) = entries.first() {
            assert_eq!(entry.local_path, observation.primary.join(path));
            assert_eq!(entry.scope, "Workspace subdirectory and descendants");
            assert!(entry.enabled && entry.issue.is_none(), "{status:?}");
        }
    }
    assert!(
        status
            .sources
            .iter()
            .all(|source| !source.local_path.starts_with(&observation.linked)),
        "{status:?}"
    );
}

fn a03_assert_capture(observation: &A03Observation) {
    for (stage, cli, count, expected) in [
        (
            "initial",
            &observation.initial_cli,
            observation.initial_requests.len(),
            2,
        ),
        (
            "status",
            &observation.status_cli,
            observation.status_requests,
            0,
        ),
        (
            "next Turn",
            &observation.next_cli,
            observation.next_requests.len(),
            1,
        ),
        (
            "reopened",
            &observation.reopened_cli,
            observation.reopened_requests.len(),
            1,
        ),
    ] {
        assert_eq!(cli.result, Ok(RunExit::Success), "{stage} CLI");
        assert_eq!(
            count, expected,
            "{stage} Provider request count; CLI result: {:?}",
            cli.result
        );
    }
    assert!(
        observation
            .initial_cli
            .output
            .contains("local task complete")
    );
}

fn a03_assert_scenario(observation: &A03Observation, nested_active: bool) {
    assert!(matches!(
        observation.initial_requests[0],
        ProviderRequest::Start { .. }
    ));
    assert!(matches!(
        observation.next_requests[0],
        ProviderRequest::Start { .. }
    ));
    assert!(matches!(
        observation.reopened_requests[0],
        ProviderRequest::Start { .. }
    ));
    let turns = [
        &observation.initial_turn,
        &observation.next_turn,
        &observation.reopened_turn,
    ];
    for turn in turns {
        assert_eq!(
            turn.as_ref().map(|turn| turn.1),
            Some(Some(TurnTerminalState::Committed))
        );
    }
    assert_ne!(
        observation.initial_turn.as_ref().unwrap().0,
        observation.next_turn.as_ref().unwrap().0
    );
    assert_ne!(
        observation.next_turn.as_ref().unwrap().0,
        observation.reopened_turn.as_ref().unwrap().0
    );
    assert_eq!(
        observation.reopened_session.as_str(),
        "a03-rule-root-session"
    );

    a03_assert_rules(&observation.initial_requests[0], observation.policy, false);
    for request in [
        &observation.initial_requests[1],
        &observation.next_requests[0],
        &observation.reopened_requests[0],
    ] {
        a03_assert_rules(request, observation.policy, nested_active);
    }
    a03_assert_status(observation, &observation.initial_status, false);
    for status in [
        &observation.after_read_status,
        &observation.next_status,
        &observation.reopened_status,
        &observation.reopened_after_turn_status,
    ] {
        a03_assert_status(observation, status, nested_active);
    }
    let cli = &observation.status_cli.diagnostics;
    let root_line = format!(
        "Rule source: Workspace AGENTS.md · scope Workspace root and descendants · automatic loading permitted by policy · {}",
        observation.primary.join("AGENTS.md").display()
    );
    let nested_line = format!(
        "Rule source: Workspace src/AGENTS.md · scope Workspace subdirectory and descendants · automatic loading permitted by policy · {}",
        observation.primary.join("src/AGENTS.md").display()
    );
    assert!(cli.contains(&root_line), "{cli}");
    assert_eq!(cli.contains(&nested_line), nested_active, "{cli}");
    assert!(
        !cli.contains(
            &observation
                .linked
                .join("src/AGENTS.md")
                .display()
                .to_string()
        ),
        "{cli}"
    );
}

#[test]
fn a03_rule_discovery_default_and_explicit_primary_keep_root_identity() {
    let observations: Vec<_> = ["agents", "agents_and_claude"]
        .into_iter()
        .flat_map(|policy| {
            [A03Proposal::DefaultPrimary, A03Proposal::ExplicitPrimary]
                .map(|proposal| a03_observe(proposal, policy, true))
        })
        .collect();
    for observation in &observations {
        a03_assert_capture(observation);
        a03_assert_read(
            observation,
            &observation.initial_events,
            "call-1",
            PRIMARY_ID,
            EffectOutcome::Applied,
            Some(A03_PRIMARY_CONTENT),
        );
        a03_assert_read(
            observation,
            &observation.reopened_events,
            "call-1",
            PRIMARY_ID,
            EffectOutcome::Applied,
            Some(A03_PRIMARY_CONTENT),
        );
        a03_assert_scenario(observation, true);
    }
    for pair in observations.chunks_exact(2) {
        let first = a03_intent(
            &pair[0].initial_events,
            a03_attempt(&pair[0].initial_requests[0]),
            "call-1",
        );
        let explicit = a03_intent(
            &pair[1].initial_events,
            a03_attempt(&pair[1].initial_requests[0]),
            "call-1",
        );
        assert_eq!(
            first.normalized_arguments(),
            explicit.normalized_arguments()
        );
        assert_eq!(first.resources(), explicit.resources());
    }
}

#[test]
fn a03_linked_read_keeps_primary_rules_inactive_across_turns_and_reopen() {
    let observations: Vec<_> = ["agents", "agents_and_claude"]
        .into_iter()
        .map(|policy| a03_observe(A03Proposal::Linked, policy, true))
        .collect();
    for observation in &observations {
        a03_assert_capture(observation);
        a03_assert_read(
            observation,
            &observation.initial_events,
            "call-1",
            LINKED_ID,
            EffectOutcome::Applied,
            Some(A03_LINKED_CONTENT),
        );
        a03_assert_read(
            observation,
            &observation.reopened_events,
            "call-1",
            LINKED_ID,
            EffectOutcome::Applied,
            Some(A03_LINKED_CONTENT),
        );
        a03_assert_scenario(observation, false);
    }
}

#[test]
fn a03_parallel_linked_success_primary_failure_keeps_primary_rules_inactive() {
    let observation = a03_observe(A03Proposal::Parallel, "agents", false);
    a03_assert_capture(&observation);
    a03_assert_parallel_events(&observation);
    for events in [&observation.initial_events, &observation.reopened_events] {
        a03_assert_read(
            &observation,
            events,
            "a03-primary",
            PRIMARY_ID,
            EffectOutcome::Failed,
            None,
        );
        a03_assert_read(
            &observation,
            events,
            "a03-linked",
            LINKED_ID,
            EffectOutcome::Applied,
            Some(A03_LINKED_CONTENT),
        );
    }
    a03_assert_scenario(&observation, false);
}

#[test]
fn a03_parallel_primary_success_activates_only_primary_rules() {
    let observation = a03_observe(A03Proposal::Parallel, "agents", true);
    a03_assert_capture(&observation);
    a03_assert_parallel_events(&observation);
    for events in [&observation.initial_events, &observation.reopened_events] {
        a03_assert_read(
            &observation,
            events,
            "a03-primary",
            PRIMARY_ID,
            EffectOutcome::Applied,
            Some(A03_PRIMARY_CONTENT),
        );
        a03_assert_read(
            &observation,
            events,
            "a03-linked",
            LINKED_ID,
            EffectOutcome::Applied,
            Some(A03_LINKED_CONTENT),
        );
    }
    a03_assert_scenario(&observation, true);
}
