use codepursuit_core::{
    EffectExecutor, EffectRecovery, ToolIntent, ToolPrincipalKind, WorkspaceRelativePathV1,
};
use codepursuit_extensions::{
    AfterEditHook, HOOK_OPERATION, HOOK_READ_RESOURCE, HookEffectExecutor, HookError,
    LSP_MISSING_SERVER_REMEDIATION, LspDocument, LspEffectExecutor, LspError, LspPosition,
    LspQuery, LspQueryKind, LspReadiness, LspServer, WorkspaceTrust,
};
use codepursuit_platform::{
    MAX_PROCESS_STDIN_BYTES, ManagedWorkspace, ProcessCancellation, ProcessSandboxLevel,
    ProcessToolchains,
};
use codepursuit_protocol::{
    EffectId, ModelAttemptId, SessionId, ToolCallId, ToolResultInjectionBoundary,
    ToolResultSensitivity, TurnId, WorkspaceId,
};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

const PYTHON: &str = "/usr/bin/python3";

const HOOK_SUCCESS: &str = r#"
import json
import os
import sys

event = json.load(sys.stdin)
if event["event"] != "after_edit":
    raise SystemExit(10)
if "provider_request" in event or "transcript" in event:
    raise SystemExit(11)
if os.environ.get("HOME") != "/tmp/codepursuit-home":
    raise SystemExit(12)
try:
    open("hook-write.txt", "w").write("must not persist")
except OSError:
    pass
else:
    raise SystemExit(13)
print("hook stdout")
print("hook stderr", file=sys.stderr)
"#;

const HOOK_FAILURE: &str = r#"
import sys
print("failure stdout")
print("failure stderr", file=sys.stderr)
sys.exit(9)
"#;

const HOOK_TIMEOUT: &str = r#"
import time
time.sleep(10)
"#;

const HOOK_CANCEL: &str = r#"
import time
print("hook ready", flush=True)
time.sleep(10)
"#;

const FAKE_LSP: &str = r#"
import json
import socket
import sys
from pathlib import Path

def read_line():
    data = bytearray()
    while True:
        byte = sys.stdin.buffer.read(1)
        if not byte:
            raise SystemExit(20)
        data.extend(byte)
        if byte == b"\n":
            return bytes(data)

def read_message():
    header = bytearray()
    while True:
        line = read_line()
        if not line.endswith(b"\r\n"):
            raise SystemExit(21)
        header.extend(line)
        if line == b"\r\n":
            break
    length = None
    for line in bytes(header).decode("ascii").split("\r\n"):
        if not line:
            continue
        name, value = line.split(":", 1)
        if name.lower() == "content-length":
            length = int(value.strip())
    if length is None:
        raise SystemExit(22)
    body = bytearray()
    while len(body) < length:
        chunk = sys.stdin.buffer.read(length - len(body))
        if not chunk:
            raise SystemExit(23)
        body.extend(chunk)
    return json.loads(bytes(body))

def emit(message):
    body = json.dumps(message, separators=(",", ":"), ensure_ascii=False).encode()
    sys.stdout.buffer.write(
        f"Content-Length: {len(body)}\r\n\r\n".encode() + body
    )
    sys.stdout.buffer.flush()

mode = sys.argv[1]
initialize = read_message()
if initialize.get("method") != "initialize":
    raise SystemExit(24)
experimental = initialize["params"]["capabilities"].get("experimental")
if mode.startswith("status-"):
    if experimental != {"serverStatusNotification": True}:
        raise SystemExit(36)
elif mode == "readiness-default" and experimental is not None:
    raise SystemExit(37)
if mode == "hover":
    hover_client = initialize["params"]["capabilities"]["textDocument"].get("hover")
    if hover_client != {"dynamicRegistration": False, "contentFormat": ["markdown", "plaintext"]}:
        raise SystemExit(43)
all_capabilities = {
    "definitionProvider": True,
    "referencesProvider": True,
    "diagnosticProvider": {"interFileDependencies": False, "workspaceDiagnostics": False},
    "textDocumentSync": {"openClose": mode != "no-open-close", "change": 1},
}
if mode == "numeric-sync":
    all_capabilities["textDocumentSync"] = 1
if mode == "gating":
    all_capabilities["definitionProvider"] = False
if mode == "push-only":
    del all_capabilities["diagnosticProvider"]
if mode.startswith("hover"):
    all_capabilities["hoverProvider"] = {"workDoneProgress": False}
emit({"jsonrpc": "2.0", "id": initialize["id"], "result": {"capabilities": all_capabilities}})

initialized = read_message()
if initialized.get("method") != "initialized":
    raise SystemExit(25)

def emit_status(params):
    emit({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": params})

if mode == "readiness-default":
    # Unsolicited, malformed extension data must be ignored in the default mode.
    emit_status({"quiescent": "not a boolean"})
elif mode.startswith("status-invalid-"):
    params = {"health": "ok", "quiescent": True, "message": None}
    if mode == "status-invalid-health":
        params["health"] = 7
    elif mode == "status-invalid-quiescent":
        params["quiescent"] = "true"
    elif mode == "status-invalid-message":
        params["message"] = ["not a string"]
    else:
        params = []
    emit_status(params)
    read_message()
    raise SystemExit(38)
elif mode == "status-budget":
    emit_status({"health": "ok", "quiescent": True, "padding": "x" * 250})
    read_message()
    raise SystemExit(39)
elif mode.startswith("status-"):
    emit_status({"health": "warning", "quiescent": False, "message": "loading workspace"})
    emit({
        "jsonrpc": "2.0", "id": "startup-edit", "method": "workspace/applyEdit",
        "params": {"edit": {"changes": {}}},
    })
    answer = read_message()
    if answer.get("id") != "startup-edit" or answer.get("result", {}).get("applied") is not False:
        raise SystemExit(40)
    emit({
        "jsonrpc": "2.0", "id": "startup-config", "method": "workspace/configuration",
        "params": {"items": []},
    })
    answer = read_message()
    if answer.get("id") != "startup-config" or answer.get("error", {}).get("code") != -32601:
        raise SystemExit(41)
    if mode == "status-cancel":
        signal = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        signal.connect("readiness.sock")
        signal.close()
    if mode in ("status-cancel", "status-timeout"):
        read_message()
        raise SystemExit(42)
    health = mode.removeprefix("status-")
    emit_status({"health": health, "quiescent": True, "message": health + " diagnostic"})

range_value = {
    "start": {"line": 0, "character": 0},
    "end": {"line": 0, "character": 1},
}
open_uris = []
opened_texts = set()
hover_index = 0
while True:
    message = read_message()
    method = message.get("method")
    if method == "textDocument/didOpen":
        if mode == "no-open-close":
            raise SystemExit(32)
        if mode == "compact-near-limit":
            if open_uris or message["params"]["textDocument"]["text"] != "a\n" * 556:
                raise SystemExit(35)
        if mode == "strict-source-change":
            text = message["params"]["textDocument"]["text"]
            if open_uris or text in opened_texts or text != Path("src/main.rs").read_text():
                raise SystemExit(33)
            opened_texts.add(text)
        if mode == "frame-limit" and message["params"]["textDocument"]["text"] != Path("src/main.rs").read_text():
            raise SystemExit(34)
        open_uris.append(message["params"]["textDocument"]["uri"])
    elif method in [
        "textDocument/diagnostic",
        "textDocument/definition",
        "textDocument/references",
        "textDocument/hover",
    ]:
        uri = message["params"]["textDocument"]["uri"]
        if mode == "numeric-sync" and not open_uris:
            raise SystemExit(31)
        if mode == "apply":
            emit({
                "jsonrpc": "2.0", "id": "server-edit", "method": "workspace/applyEdit",
                "params": {"edit": {"changes": {}}},
            })
            answer = read_message()
            if answer.get("id") != "server-edit" or answer.get("result", {}).get("applied") is not False:
                raise SystemExit(26)
        if mode == "unsupported-request":
            emit({
                "jsonrpc": "2.0", "id": "server-config", "method": "workspace/configuration",
                "params": {"items": []},
            })
            answer = read_message()
            if answer.get("id") != "server-config" or answer.get("error", {}).get("code") != -32601:
                raise SystemExit(27)
        if mode == "oversized":
            result = {"kind": "full", "items": [{"message": "x" * 10000}]}
        elif mode == "compact-near-limit" and method == "textDocument/references":
            result = [
                {"uri": uri, "range": {
                    "start": {"line": line, "character": 0},
                    "end": {"line": line, "character": 1},
                }}
                for line in range(556)
            ]
        elif mode == "unchanged":
            result = {"kind": "unchanged", "resultId": "not-requested"}
        elif method == "textDocument/diagnostic":
            result = {"kind": "full", "items": [{
                "range": range_value,
                "severity": 2,
                "message": "示例诊断😀" if mode == "unicode" else "fake diagnostic",
            }]}
        elif method == "textDocument/definition":
            if mode == "invalid-definition":
                result = [{"unexpected": True}]
            else:
                result = [{
                    "uri": "file:///workspace/../escape.rs" if mode == "outside" else uri,
                    "range": range_value,
                }]
        elif method == "textDocument/hover":
            if not mode.startswith("hover") or open_uris != [uri] or message["params"] != {
                "textDocument": {"uri": "file:///workspace/src/main.rs"},
                "position": {"line": 0, "character": 3 + hover_index},
            }:
                raise SystemExit(44)
            if mode in ("hover-push", "hover-flood"):
                for i in range(2 if mode == "hover-push" else 8):
                    emit({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                          "params": {"uri": uri, "diagnostics": [{
                              "range": range_value, "message": "x" * (33 * 1024),
                          }]}})
            hover_index += 1
            if hover_index == 5:
                emit({"jsonrpc": "2.0", "id": message["id"], "error": {
                    "code": -32001, "message": "hover failed"
                }})
                continue
            results = [
                {"contents": {"kind": "markdown", "value": "**类型** 😀 [link](https://example.invalid/)"},
                 "range": range_value, "extra": "kept"},
                {"contents": "plain 😀"},
                {"contents": {"language": "rust", "value": "fn f() -> i32"}},
                {"contents": ["text", {"language": "rust", "value": "i32"}]},
                None,
            ]
            result = results[hover_index - 1 if hover_index < 5 else hover_index - 2]
        else:
            result = [{"uri": uri, "range": range_value}]
        if mode == "cross-file-push":
            emit({
                "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///workspace/src/lib.py",
                    "diagnostics": [{"message": "background diagnostic"}],
                },
            })
        if mode != "compact-near-limit":
            emit({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": "query complete"}})
        response_id = message["id"] + 100 if mode == "bad-id" else message["id"]
        emit({"jsonrpc": "2.0", "id": response_id, "result": result})
    elif method == "textDocument/didClose":
        if not open_uris or open_uris.pop() != message["params"]["textDocument"]["uri"]:
            raise SystemExit(28)
    elif method == "shutdown":
        emit({"jsonrpc": "2.0", "id": message["id"], "result": None})
        exit_message = read_message()
        if exit_message.get("method") != "exit":
            raise SystemExit(29)
        raise SystemExit(0)
    else:
        raise SystemExit(30)
"#;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-hooks-lsp-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.path().join(name), contents).unwrap();
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn path(value: &str) -> WorkspaceRelativePathV1 {
    WorkspaceRelativePathV1::new(value).unwrap()
}

fn workspace(root: &Path, label: &str) -> ManagedWorkspace {
    ManagedWorkspace::open(
        root,
        WorkspaceId::new(format!("workspace-{label}")).unwrap(),
    )
    .unwrap()
}

fn call_id(label: &str) -> ToolCallId {
    ToolCallId::new(format!("call-{label}")).unwrap()
}

fn effect_id(label: &str) -> EffectId {
    EffectId::new(format!("effect-{label}")).unwrap()
}

fn assert_effect_executor(_executor: &impl EffectExecutor) {}

fn hook(root: &TestDirectory, script: &str, timeout: Duration) -> AfterEditHook {
    AfterEditHook::new(
        format!("hook-{script}"),
        vec![PYTHON.to_owned(), script.to_owned()],
        None,
        timeout,
    )
    .unwrap_or_else(|error| panic!("Hook config under {}: {error}", root.path().display()))
}

fn session_id(label: &str) -> SessionId {
    SessionId::new(format!("session-{label}")).unwrap()
}

fn turn_id(label: &str) -> TurnId {
    TurnId::new(format!("turn-{label}")).unwrap()
}

fn attempt_id(label: &str) -> ModelAttemptId {
    ModelAttemptId::new(format!("attempt-{label}")).unwrap()
}

fn hook_intent(hook: &AfterEditHook, workspace: &ManagedWorkspace, label: &str) -> ToolIntent {
    hook.plan(
        workspace,
        WorkspaceTrust::Trusted,
        call_id(label),
        effect_id(label),
        &session_id(label),
        &turn_id(label),
        &attempt_id(label),
        Some(vec![path("src/main.rs")]),
    )
    .unwrap()
}

fn hook_executor<'a>(
    workspace: &'a ManagedWorkspace,
    hook: &'a AfterEditHook,
    cancellation: ProcessCancellation,
) -> HookEffectExecutor<'a> {
    HookEffectExecutor::new(
        workspace,
        hook,
        WorkspaceTrust::Trusted,
        cancellation,
        Arc::new(|_| {}),
    )
}

fn lsp_workspace(root: &TestDirectory, label: &str) -> Arc<ManagedWorkspace> {
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.path().join("src/é.rs"),
        "fn main() { let message = \"😀\"; }\n",
    )
    .unwrap();
    Arc::new(workspace(root.path(), label))
}

fn document(workspace: &ManagedWorkspace) -> LspDocument {
    LspDocument::capture(workspace, path("src/main.rs"), "rust", 1).unwrap()
}

fn unicode_document(workspace: &ManagedWorkspace) -> LspDocument {
    LspDocument::capture(workspace, path("src/é.rs"), "rust", 7).unwrap()
}

fn lsp_server(mode: &str, output_limit: usize) -> LspServer {
    LspServer::new(
        format!("fake-lsp-{mode}"),
        vec![PYTHON.to_owned(), "fake_lsp.py".to_owned(), mode.to_owned()],
        ProcessSandboxLevel::Guarded,
        Duration::from_secs(2),
        output_limit,
    )
    .unwrap()
}

fn assert_lsp_definition_works(
    workspace: &ManagedWorkspace,
    server: &LspServer,
    executor: &mut LspEffectExecutor,
    label: &str,
) {
    let intent = server
        .plan(
            workspace,
            WorkspaceTrust::Trusted,
            call_id(label),
            effect_id(label),
            &LspQuery::definition(document(workspace), LspPosition::new(0, 3)),
        )
        .unwrap();
    let result = executor.execute_intent(&intent).unwrap();
    let value: Value = serde_json::from_str(result.content().as_str()).unwrap();
    assert!(!value["result"].as_array().unwrap().is_empty());
}

#[test]
fn lsp_default_readiness_does_not_subscribe_or_process_server_status() {
    let directory = TestDirectory::new("lsp-readiness-default");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-readiness-default");
    let server = Arc::new(lsp_server("readiness-default", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );

    executor.initialize(Duration::from_secs(2)).unwrap();
    assert_eq!(executor.startup_status(), None);
    assert_lsp_definition_works(&workspace, &server, &mut executor, "readiness-default");
    assert_eq!(executor.startup_status(), None);
    executor.close().unwrap();
}

#[test]
fn lsp_server_status_waits_for_quiescence_and_retains_health() {
    for health in ["ok", "warning", "error"] {
        let mode = format!("status-{health}");
        let directory = TestDirectory::new(&mode);
        directory.write("fake_lsp.py", FAKE_LSP);
        let workspace = lsp_workspace(&directory, &mode);
        let server = Arc::new(lsp_server(&mode, 4096).with_readiness(LspReadiness::ServerStatus));
        let mut executor = LspEffectExecutor::new(
            Arc::clone(&workspace),
            Arc::clone(&server),
            WorkspaceTrust::Trusted,
        );

        executor.initialize(Duration::from_secs(2)).unwrap();
        let expected_status = format!("health: {health}, message: {health} diagnostic");
        assert_eq!(executor.startup_status(), Some(expected_status.as_str()));
        assert_lsp_definition_works(&workspace, &server, &mut executor, &mode);
        executor.close().unwrap();
    }
}

#[test]
fn lsp_server_status_timeout_preserves_latest_status_and_closes_session() {
    let directory = TestDirectory::new("lsp-readiness-timeout");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-readiness-timeout");
    let server =
        Arc::new(lsp_server("status-timeout", 4096).with_readiness(LspReadiness::ServerStatus));
    let mut executor = LspEffectExecutor::new(workspace, server, WorkspaceTrust::Trusted);

    assert!(matches!(
        executor.initialize(Duration::from_secs(2)),
        Err(LspError::TimedOut)
    ));
    assert_eq!(
        executor.startup_status(),
        Some("health: warning, message: loading workspace")
    );
    assert!(matches!(
        executor.initialize(Duration::from_secs(1)),
        Err(LspError::SessionClosed)
    ));
}

#[test]
fn lsp_server_status_cancellation_closes_waiting_session() {
    let directory = TestDirectory::new("lsp-readiness-cancel");
    directory.write("fake_lsp.py", FAKE_LSP);
    let socket_path = directory.path().join("readiness.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let workspace = lsp_workspace(&directory, "lsp-readiness-cancel");
    let server =
        Arc::new(lsp_server("status-cancel", 4096).with_readiness(LspReadiness::ServerStatus));
    let mut executor = LspEffectExecutor::new(workspace, server, WorkspaceTrust::Trusted);
    let cancellation = ProcessCancellation::default();
    executor.set_cancellation(cancellation.clone());

    let (signal_sender, signal_receiver) = mpsc::channel();
    let listener_thread = thread::spawn(move || {
        let signal = listener.accept().map(|_| ());
        let _ = signal_sender.send(signal);
    });
    let worker = thread::spawn(move || {
        let result = executor.initialize(Duration::from_secs(10));
        (executor, result)
    });
    let signal = signal_receiver.recv_timeout(Duration::from_secs(5));
    cancellation.cancel();
    if signal.is_err() {
        let _ = UnixStream::connect(&socket_path);
    }
    listener_thread.join().unwrap();
    let (mut executor, result) = worker.join().unwrap();

    signal.unwrap().unwrap();
    assert!(matches!(result, Err(LspError::Cancelled)));
    assert_eq!(
        executor.startup_status(),
        Some("health: warning, message: loading workspace")
    );
    assert!(matches!(
        executor.initialize(Duration::from_secs(1)),
        Err(LspError::SessionClosed)
    ));
}

#[test]
fn lsp_server_status_rejects_invalid_params() {
    for mode in [
        "status-invalid-health",
        "status-invalid-quiescent",
        "status-invalid-message",
        "status-invalid-params",
    ] {
        let directory = TestDirectory::new(mode);
        directory.write("fake_lsp.py", FAKE_LSP);
        let workspace = lsp_workspace(&directory, mode);
        let server = Arc::new(lsp_server(mode, 4096).with_readiness(LspReadiness::ServerStatus));
        let mut executor = LspEffectExecutor::new(workspace, server, WorkspaceTrust::Trusted);

        assert!(matches!(
            executor.initialize(Duration::from_secs(2)),
            Err(LspError::InvalidResponse(message))
                if message.contains("experimental/serverStatus params")
        ));
        assert_eq!(executor.startup_status(), None);
        assert!(matches!(
            executor.initialize(Duration::from_secs(1)),
            Err(LspError::SessionClosed)
        ));
    }
}

#[test]
fn lsp_server_status_shares_initialize_frame_budget() {
    let directory = TestDirectory::new("lsp-readiness-budget");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-readiness-budget");
    let server =
        Arc::new(lsp_server("status-budget", 512).with_readiness(LspReadiness::ServerStatus));
    let mut executor = LspEffectExecutor::new(workspace, server, WorkspaceTrust::Trusted);

    assert!(matches!(
        executor.initialize(Duration::from_secs(2)),
        Err(LspError::OutputTooLarge { maximum: 512 })
    ));
    assert!(matches!(
        executor.initialize(Duration::from_secs(1)),
        Err(LspError::SessionClosed)
    ));
}

#[test]
fn hook_plans_canonical_read_only_intent_and_strips_secret_environment() {
    let directory = TestDirectory::new("hook-success");
    directory.write("hook_success.py", HOOK_SUCCESS);
    let workspace = workspace(directory.path(), "hook-success");
    let hook = hook(&directory, "hook_success.py", Duration::from_secs(2));
    let intent = hook_intent(&hook, &workspace, "hook-success");

    assert_eq!(intent.principal().kind(), ToolPrincipalKind::Hook);
    assert_eq!(intent.normalized_operation(), HOOK_OPERATION);
    assert_eq!(intent.resources(), [HOOK_READ_RESOURCE]);
    assert!(intent.egress_destinations().is_empty());
    assert_eq!(intent.effect().recovery(), &EffectRecovery::ManualRecovery);
    assert!(hook.authorizes(&workspace, &intent));

    let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(arguments["event"], "after_edit");
    assert_eq!(arguments["schema_version"], 1);
    assert_eq!(arguments["changed_paths"], json!(["src/main.rs"]));
    assert_eq!(arguments["command"], json!([PYTHON, "hook_success.py"]));
    assert_eq!(arguments["cwd"], Value::Null);
    assert_eq!(arguments["timeout_ms"], 2000);
    assert!(arguments.get("provider_request").is_none());
    assert!(arguments.get("transcript").is_none());

    let executor = hook_executor(&workspace, &hook, ProcessCancellation::default());
    let execution = executor.execute_intent(&intent).unwrap();
    assert_eq!(
        execution.outcome(),
        codepursuit_protocol::EffectOutcome::Applied
    );
    assert_eq!(
        execution.result().sensitivity(),
        ToolResultSensitivity::Workspace
    );
    assert_eq!(
        execution.result().injection_boundary(),
        ToolResultInjectionBoundary::UntrustedExternal
    );
    let result: Value = serde_json::from_str(execution.result().content().as_str()).unwrap();
    assert_eq!(result["operation"], HOOK_OPERATION);
    assert_eq!(result["sandbox"], "strong");
    assert_eq!(result["filesystem"], "workspace_read_only");
    assert_eq!(result["termination"], "exited");
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stdout_capture_end"], "eof");
    assert_eq!(result["stderr_capture_end"], "eof");
    assert_eq!(result["stdout"], "hook stdout\n");
    assert_eq!(result["stderr"], "hook stderr\n");
    assert!(!directory.path().join("hook-write.txt").exists());

    let changed_scope = ToolIntent::new(
        intent.tool_call_id().clone(),
        intent.principal().clone(),
        intent.normalized_operation(),
        intent.normalized_arguments(),
        intent.resources().to_vec(),
        vec!["unexpected.example".to_owned()],
        intent.effects().to_vec(),
    )
    .unwrap();
    assert!(!hook.authorizes(&workspace, &changed_scope));
    assert!(matches!(
        executor.execute_intent(&changed_scope),
        Err(HookError::IntentMismatch)
    ));

    let changed_paths_arguments = intent
        .normalized_arguments()
        .replace("src/main.rs", "src/other.rs");
    let changed_paths_intent = ToolIntent::new(
        intent.tool_call_id().clone(),
        intent.principal().clone(),
        intent.normalized_operation(),
        changed_paths_arguments,
        intent.resources().to_vec(),
        intent.egress_destinations().to_vec(),
        intent.effects().to_vec(),
    )
    .unwrap();
    assert_ne!(intent.digest(), changed_paths_intent.digest());

    let noncanonical_arguments = intent
        .normalized_arguments()
        .replace("src/main.rs", "src/../main.rs");
    let noncanonical_paths_intent = ToolIntent::new(
        intent.tool_call_id().clone(),
        intent.principal().clone(),
        intent.normalized_operation(),
        noncanonical_arguments,
        intent.resources().to_vec(),
        intent.egress_destinations().to_vec(),
        intent.effects().to_vec(),
    )
    .unwrap();
    assert!(!hook.authorizes(&workspace, &noncanonical_paths_intent));

    let unsorted_arguments = intent.normalized_arguments().replace(
        "\"changed_paths\":[\"src/main.rs\"]",
        "\"changed_paths\":[\"src/z.rs\",\"src/a.rs\"]",
    );
    let unsorted_paths_intent = ToolIntent::new(
        intent.tool_call_id().clone(),
        intent.principal().clone(),
        intent.normalized_operation(),
        unsorted_arguments,
        intent.resources().to_vec(),
        intent.egress_destinations().to_vec(),
        intent.effects().to_vec(),
    )
    .unwrap();
    assert!(!hook.authorizes(&workspace, &unsorted_paths_intent));
}

#[test]
fn hook_path_list_over_limit_becomes_null_without_partial_paths() {
    let directory = TestDirectory::new("hook-path-list-over-limit");
    let workspace = workspace(directory.path(), "hook-path-list-over-limit");
    let hook = hook(&directory, "unused.py", Duration::from_secs(2));
    let mut paths: Vec<_> = (0..24)
        .map(|index| path(&format!("{}-{index}", "x".repeat(3500))))
        .collect();
    paths.sort_unstable();
    let intent = hook
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("hook-path-list-over-limit"),
            effect_id("hook-path-list-over-limit"),
            &session_id("hook-path-list-over-limit"),
            &turn_id("hook-path-list-over-limit"),
            &attempt_id("hook-path-list-over-limit"),
            Some(paths),
        )
        .unwrap();
    let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(arguments["changed_paths"], Value::Null);
    assert!(intent.normalized_arguments().len() <= codepursuit_extensions::HOOK_INPUT_MAX_BYTES);
    assert!(hook.authorizes(&workspace, &intent));
}

#[test]
fn hook_uses_the_explicit_toolchain_environment() {
    let directory = TestDirectory::new("hook-toolchain-workspace");
    let toolchain = TestDirectory::new("hook-toolchain");
    fs::create_dir(toolchain.path().join("bin")).unwrap();
    let checker = toolchain.path().join("bin/codepursuit-project-check");
    fs::write(
        &checker,
        b"#!/bin/sh\nprintf 'configured toolchain check\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&checker, fs::Permissions::from_mode(0o755)).unwrap();
    let mut workspace = workspace(directory.path(), "hook-toolchain");
    workspace
        .set_process_toolchains(
            ProcessToolchains::open(None, Some(toolchain.path()), None).unwrap(),
        )
        .unwrap();
    let hook = AfterEditHook::new(
        "check".to_owned(),
        vec!["codepursuit-project-check".to_owned()],
        None,
        Duration::from_secs(2),
    )
    .unwrap();
    let intent = hook_intent(&hook, &workspace, "configured-toolchain");
    assert!(
        intent
            .resources()
            .iter()
            .any(|resource| resource.starts_with("toolchain:node:"))
    );
    let result = hook_executor(&workspace, &hook, ProcessCancellation::default())
        .execute_intent(&intent)
        .unwrap();
    assert_eq!(
        result.outcome(),
        codepursuit_protocol::EffectOutcome::Applied,
        "{:?}",
        result.result()
    );
    assert!(
        result
            .result()
            .content()
            .as_str()
            .contains("configured toolchain check")
    );
}

#[test]
fn hook_missing_cwd_is_reported_as_known_startup_failure() {
    let directory = TestDirectory::new("hook-missing-cwd");
    let workspace = workspace(directory.path(), "hook-missing-cwd");
    let hook = AfterEditHook::new(
        "hook-missing-cwd".to_owned(),
        vec!["/usr/bin/true".to_owned()],
        Some(path("missing-hook-cwd")),
        Duration::from_secs(2),
    )
    .unwrap();
    let intent = hook_intent(&hook, &workspace, "hook-missing-cwd");
    let execution = hook_executor(&workspace, &hook, ProcessCancellation::default())
        .execute_intent(&intent)
        .unwrap();
    assert_eq!(
        execution.outcome(),
        codepursuit_protocol::EffectOutcome::Failed
    );
    let result: Value = serde_json::from_str(execution.result().content().as_str()).unwrap();
    assert_eq!(
        result,
        json!({
            "schema_version": 1,
            "operation": HOOK_OPERATION,
            "termination": "error",
            "exit_code": null,
            "stdout": "",
            "stdout_truncated": false,
            "stdout_omitted_bytes": 0,
            "stderr": "Workspace process path: open Workspace directory failed with errno 2",
            "stderr_truncated": false,
            "stderr_omitted_bytes": 0,
        })
    );
}

#[test]
fn hook_nonzero_and_timeout_are_visible_with_diagnostics() {
    let directory = TestDirectory::new("hook-fail-closed");
    directory.write("hook_failure.py", HOOK_FAILURE);
    directory.write("hook_timeout.py", HOOK_TIMEOUT);
    let workspace = workspace(directory.path(), "hook-fail-closed");

    let failed = hook(&directory, "hook_failure.py", Duration::from_secs(2));
    let failed_intent = hook_intent(&failed, &workspace, "hook-failure");
    let failure = hook_executor(&workspace, &failed, ProcessCancellation::default())
        .execute_intent(&failed_intent)
        .unwrap();
    assert_eq!(
        failure.outcome(),
        codepursuit_protocol::EffectOutcome::Failed
    );
    let failure_result: Value = serde_json::from_str(failure.result().content().as_str()).unwrap();
    assert_eq!(failure_result["termination"], "exited");
    assert_eq!(failure_result["exit_code"], 9);
    assert_eq!(failure_result["stdout"], "failure stdout\n");
    assert_eq!(failure_result["stderr"], "failure stderr\n");

    let timed = hook(&directory, "hook_timeout.py", Duration::from_millis(500));
    let timed_intent = hook_intent(&timed, &workspace, "hook-timeout");
    let timeout = hook_executor(&workspace, &timed, ProcessCancellation::default())
        .execute_intent(&timed_intent)
        .unwrap();
    assert_eq!(
        timeout.outcome(),
        codepursuit_protocol::EffectOutcome::TimedOut
    );
    let timeout_result: Value = serde_json::from_str(timeout.result().content().as_str()).unwrap();
    assert_eq!(timeout_result["termination"], "timed_out");
    assert_eq!(timeout_result["exit_code"], Value::Null);
}

#[test]
fn hook_cancelled_before_start_has_no_capture_end() {
    let directory = TestDirectory::new("hook-cancel-before-start");
    directory.write("hook_success.py", HOOK_SUCCESS);
    let workspace = workspace(directory.path(), "hook-cancel-before-start");
    let hook = hook(&directory, "hook_success.py", Duration::from_secs(2));
    let intent = hook_intent(&hook, &workspace, "hook-cancel-before-start");
    let cancellation = ProcessCancellation::default();
    cancellation.cancel();
    let result = hook_executor(&workspace, &hook, cancellation)
        .execute_intent(&intent)
        .unwrap();
    let value: Value = serde_json::from_str(result.result().content().as_str()).unwrap();
    assert_eq!(value["termination"], "cancelled");
    assert!(value.get("stdout_capture_end").is_none());
    assert!(value.get("stderr_capture_end").is_none());
}

#[test]
fn hook_process_cancellation_is_reported_only_after_process_termination() {
    let directory = TestDirectory::new("hook-cancel");
    directory.write("hook_cancel.py", HOOK_CANCEL);
    let workspace = workspace(directory.path(), "hook-cancel");
    let hook = hook(&directory, "hook_cancel.py", Duration::from_secs(5));
    let intent = hook_intent(&hook, &workspace, "hook-cancel");
    let cancellation = ProcessCancellation::default();
    let on_output = cancellation.clone();
    let cancelled = HookEffectExecutor::new(
        &workspace,
        &hook,
        WorkspaceTrust::Trusted,
        cancellation,
        Arc::new(move |chunk| {
            // Application stdout proves the Hook is running; wall-clock delay
            // does not prove the sandbox has finished starting under load.
            if chunk.stream == codepursuit_platform::ProcessOutputStream::Stdout {
                on_output.cancel();
            }
        }),
    )
    .execute_intent(&intent)
    .unwrap();
    assert_eq!(
        cancelled.outcome(),
        codepursuit_protocol::EffectOutcome::Cancelled,
        "{}",
        cancelled.result().content().as_str()
    );
    let result: Value = serde_json::from_str(cancelled.result().content().as_str()).unwrap();
    assert_eq!(result["termination"], "cancelled");
    assert_eq!(result["exit_code"], Value::Null);
    assert_eq!(result["stdout"], "hook ready\n");
}

#[test]
fn lsp_persistent_session_supports_the_three_read_only_queries() {
    let directory = TestDirectory::new("lsp-queries");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-queries");
    let server = Arc::new(lsp_server("normal", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    assert_eq!(
        executor.initialize(Duration::from_secs(2)).unwrap(),
        codepursuit_extensions::LspCapabilities {
            definition: true,
            references: true,
            diagnostics: true,
            wait_diagnostics: false,
            rename: false,
            hover: false,
        }
    );
    assert_effect_executor(&executor);
    let queries = [
        (
            LspQueryKind::Diagnostics,
            LspQuery::diagnostics(document(&workspace)),
        ),
        (
            LspQueryKind::Definition,
            LspQuery::definition(document(&workspace), LspPosition::new(0, 3)),
        ),
        (
            LspQueryKind::References,
            LspQuery::references(document(&workspace), LspPosition::new(0, 3)),
        ),
    ];

    for (index, (expected_query, query)) in queries.iter().enumerate() {
        let intent = server
            .plan(
                &workspace,
                WorkspaceTrust::Trusted,
                call_id(&format!("lsp-{index}")),
                effect_id(&format!("lsp-{index}")),
                query,
            )
            .unwrap();
        assert_eq!(intent.principal().kind(), ToolPrincipalKind::Lsp);
        assert!(intent.egress_destinations().is_empty());
        let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
        assert_eq!(arguments["schema_version"], 2);
        assert_eq!(arguments["document"]["path"], "src/main.rs");
        assert_eq!(arguments["document"]["size_bytes"], 13);
        assert!(arguments["document"].get("text").is_none());
        assert!(
            !arguments["document"]["read_version"]
                .as_str()
                .unwrap()
                .is_empty()
        );

        let execution = executor.execute_intent(&intent).unwrap();
        assert_eq!(
            execution.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        let result: Value = serde_json::from_str(execution.content().as_str()).unwrap();
        assert_eq!(
            result["query"],
            serde_json::to_value(expected_query).unwrap()
        );
        assert_eq!(result["protocol"], "3.17");
        assert_eq!(result["document"]["path"], "src/main.rs");
        assert_eq!(result["document"]["size_bytes"], 13);
        assert_eq!(
            result["document"]["read_version"],
            arguments["document"]["read_version"]
        );
        assert_eq!(result["document_sync"], "did_open");
        assert!(!result["result"].is_null());
    }
    executor.close().unwrap();
}

#[test]
fn lsp_hover_has_room_for_diagnostics_but_rejects_a_flood() {
    for mode in ["hover-push", "hover-flood"] {
        let directory = TestDirectory::new(mode);
        directory.write("fake_lsp.py", FAKE_LSP);
        let workspace = lsp_workspace(&directory, mode);
        let server = Arc::new(lsp_server(mode, 65536));
        let mut executor =
            LspEffectExecutor::new(workspace.clone(), server.clone(), WorkspaceTrust::Trusted);
        assert!(executor.initialize(Duration::from_secs(2)).unwrap().hover);
        let intent = server
            .plan(
                &workspace,
                WorkspaceTrust::Trusted,
                call_id(mode),
                effect_id(mode),
                &LspQuery::hover(document(&workspace), LspPosition::new(0, 3)),
            )
            .unwrap();
        let result = executor.execute_intent(&intent);
        if mode == "hover-push" {
            let value: Value = serde_json::from_str(result.unwrap().content().as_str()).unwrap();
            assert!(
                value["result"]["contents"]["value"]
                    .as_str()
                    .unwrap()
                    .contains("类型")
            );
            assert_lsp_definition_works(&workspace, &server, &mut executor, "after-hover");
            executor.close().unwrap();
        } else {
            assert!(matches!(result, Err(LspError::OutputTooLarge { .. })));
            assert!(matches!(
                executor.execute_intent(&intent),
                Err(LspError::SessionClosed)
            ));
        }
    }
}

#[test]
fn lsp_hover_preserves_protocol_results_and_distinguishes_server_errors() {
    let directory = TestDirectory::new("lsp-hover");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-hover");
    let server = Arc::new(lsp_server("hover", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    assert!(executor.initialize(Duration::from_secs(2)).unwrap().hover);

    let stale = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-hover-stale"),
            effect_id("lsp-hover-stale"),
            &LspQuery::hover(document(&workspace), LspPosition::new(0, 3)),
        )
        .unwrap();
    fs::write(
        directory.path().join("src/main.rs"),
        "fn main() { let _ = 42; }\n",
    )
    .unwrap();
    assert!(matches!(
        executor.execute_intent(&stale),
        Err(LspError::DocumentChanged)
    ));

    let document = document(&workspace);
    let read_version = document.read_version().to_owned();
    let cases = [
        (
            3,
            Some(json!({
                "contents": {"kind": "markdown", "value": "**类型** 😀 [link](https://example.invalid/)"},
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 1}
                },
                "extra": "kept"
            })),
        ),
        (4, Some(json!({"contents": "plain 😀"}))),
        (
            5,
            Some(json!({"contents": {"language": "rust", "value": "fn f() -> i32"}})),
        ),
        (
            6,
            Some(json!({"contents": ["text", {"language": "rust", "value": "i32"}]})),
        ),
        (7, None),
        (8, Some(Value::Null)),
    ];
    for (character, expected) in cases {
        let label = format!("lsp-hover-{character}");
        let intent = server
            .plan(
                &workspace,
                WorkspaceTrust::Trusted,
                call_id(&label),
                effect_id(&label),
                &LspQuery::hover(document.clone(), LspPosition::new(0, character)),
            )
            .unwrap();
        assert_eq!(intent.normalized_operation(), "lsp.hover.v1");
        assert_eq!(intent.principal().kind(), ToolPrincipalKind::Lsp);
        assert!(intent.egress_destinations().is_empty());
        let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
        assert_eq!(arguments["schema_version"], 2);
        assert_eq!(arguments["query"], "hover");
        assert_eq!(
            arguments["position"],
            json!({"line": 0, "character": character})
        );
        assert_eq!(arguments["document"]["read_version"], read_version);

        match expected {
            Some(expected) => {
                let output = executor.execute_intent(&intent).unwrap();
                assert_eq!(output.sensitivity(), ToolResultSensitivity::Workspace);
                assert_eq!(
                    output.injection_boundary(),
                    ToolResultInjectionBoundary::UntrustedExternal
                );
                let result: Value = serde_json::from_str(output.content().as_str()).unwrap();
                assert_eq!(result["protocol"], "3.17");
                assert_eq!(result["query"], "hover");
                assert_eq!(result["position"], arguments["position"]);
                assert_eq!(result["document"]["path"], "src/main.rs");
                assert_eq!(result["document"]["read_version"], read_version);
                assert_eq!(result["document_sync"], "did_open");
                assert_eq!(result["result"], expected);
            }
            None => assert!(matches!(
                executor.execute_intent(&intent),
                Err(LspError::ServerError { code: -32001, .. })
            )),
        }
    }
    executor.close().unwrap();
}

#[test]
fn lsp_local_result_limit_keeps_completed_connection_usable() {
    let directory = TestDirectory::new("lsp-local-result-limit");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-local-result-limit");
    fs::write(directory.path().join("src/main.rs"), "a\n".repeat(556)).unwrap();
    let server = Arc::new(lsp_server(
        "compact-near-limit",
        codepursuit_protocol::MAX_TOOL_RESULT_BYTES,
    ));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let position = LspPosition::new(0, 0);
    let references = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-near-limit-references"),
            effect_id("lsp-near-limit-references"),
            &LspQuery::references(document(&workspace), position),
        )
        .unwrap();
    let error = executor.execute_intent(&references).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Tool result is 65643 bytes; maximum is 65536"),
        "expected a local result-size failure after a valid response: {error}"
    );

    let definition = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-after-result-limit"),
            effect_id("lsp-after-result-limit"),
            &LspQuery::definition(document(&workspace), position),
        )
        .unwrap();
    let execution = executor
        .execute_intent(&definition)
        .expect("a local result-size failure must not close the completed LSP connection");
    let result: Value = serde_json::from_str(execution.content().as_str()).unwrap();
    assert_eq!(result["query"], "definition");
    assert_eq!(result["result"][0]["uri"], "file:///workspace/src/main.rs");
    executor.close().unwrap();
}

#[test]
fn lsp_numeric_sync_kind_uses_open_and_close_snapshot_lifecycle() {
    let directory = TestDirectory::new("lsp-numeric-sync");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-numeric-sync");
    let server = Arc::new(lsp_server("numeric-sync", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    let capabilities = executor.initialize(Duration::from_secs(2)).unwrap();
    assert!(capabilities.diagnostics);
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-numeric-sync"),
            effect_id("lsp-numeric-sync"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    assert!(executor.execute_intent(&intent).is_ok());
    executor.close().unwrap();
}

#[test]
fn lsp_changed_and_deleted_sources_fail_before_sending_and_keep_server_usable() {
    let directory = TestDirectory::new("lsp-source-change");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-source-change");
    let server = Arc::new(lsp_server("strict-source-change", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let plan = |label: &str| {
        server
            .plan(
                &workspace,
                WorkspaceTrust::Trusted,
                call_id(label),
                effect_id(label),
                &LspQuery::diagnostics(document(&workspace)),
            )
            .unwrap()
    };

    let stale = plan("lsp-stale-source");
    fs::write(directory.path().join("src/main.rs"), "fn updated() {}\n").unwrap();
    assert!(
        server
            .validate_intent(&workspace, WorkspaceTrust::Trusted, &stale)
            .is_ok()
    );
    assert!(matches!(
        executor.execute_intent(&stale),
        Err(LspError::DocumentChanged)
    ));
    assert!(executor.execute_intent(&plan("lsp-after-change")).is_ok());

    let deleted = plan("lsp-deleted-source");
    fs::remove_file(directory.path().join("src/main.rs")).unwrap();
    assert!(
        server
            .validate_intent(&workspace, WorkspaceTrust::Trusted, &deleted)
            .is_ok()
    );
    assert!(matches!(
        executor.execute_intent(&deleted),
        Err(LspError::DocumentRead(_))
    ));
    fs::write(directory.path().join("src/main.rs"), "fn restored() {}\n").unwrap();
    assert!(executor.execute_intent(&plan("lsp-after-delete")).is_ok());
    executor.close().unwrap();
}

#[test]
fn lsp_server_managed_documents_report_sync_without_sending_did_open() {
    let directory = TestDirectory::new("lsp-server-managed");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-server-managed");
    let server = Arc::new(lsp_server("no-open-close", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-server-managed"),
            effect_id("lsp-server-managed"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    let execution = executor.execute_intent(&intent).unwrap();
    let result: Value = serde_json::from_str(execution.content().as_str()).unwrap();
    let arguments: Value = serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(result["document_sync"], "server_managed");
    assert_eq!(result["document"]["path"], "src/main.rs");
    assert_eq!(
        result["document"]["read_version"].as_str().unwrap(),
        arguments["document"]["read_version"].as_str().unwrap()
    );
    fs::write(directory.path().join("src/main.rs"), "fn changed() {}\n").unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::DocumentChanged)
    ));
    let fresh = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-server-managed-fresh"),
            effect_id("lsp-server-managed-fresh"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    assert!(executor.execute_intent(&fresh).is_ok());
    executor.close().unwrap();
}

#[test]
fn lsp_capture_checks_the_complete_frame_and_json_escaping() {
    let directory = TestDirectory::new("lsp-frame-bound");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-frame-bound");
    let source = directory.path().join("src/main.rs");
    let empty_did_open = json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": {"textDocument": {
            "uri": "file:///workspace/src/main.rs", "languageId": "rust", "version": 1,
            "text": ""
        }}
    });
    let empty_body_len = serde_json::to_vec(&empty_did_open).unwrap().len();
    let maximum_body = MAX_PROCESS_STDIN_BYTES - "Content-Length: 1048549\r\n\r\n".len();
    let maximum_text = maximum_body - empty_body_len;
    fs::write(&source, "x".repeat(maximum_text)).unwrap();
    let captured = document(&workspace);
    assert_eq!(captured.text().len(), maximum_text);

    let server = Arc::new(lsp_server("frame-limit", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-frame-limit"),
            effect_id("lsp-frame-limit"),
            &LspQuery::diagnostics(captured),
        )
        .unwrap();
    assert!(intent.normalized_arguments().len() < 64 * 1024);
    assert!(executor.execute_intent(&intent).is_ok());
    executor.close().unwrap();

    fs::write(&source, "x".repeat(maximum_text + 1)).unwrap();
    assert!(matches!(
        LspDocument::capture(&workspace, path("src/main.rs"), "rust", 1),
        Err(LspError::InputTooLarge { observed, maximum })
            if observed == MAX_PROCESS_STDIN_BYTES + 1 && maximum == MAX_PROCESS_STDIN_BYTES
    ));
    fs::write(&source, "\"".repeat(600_000)).unwrap();
    assert!(matches!(
        LspDocument::capture(&workspace, path("src/main.rs"), "rust", 1),
        Err(LspError::InputTooLarge { .. })
    ));
    fs::write(&source, "x".repeat(MAX_PROCESS_STDIN_BYTES + 1)).unwrap();
    assert!(matches!(
        LspDocument::capture(&workspace, path("src/main.rs"), "rust", 1),
        Err(LspError::DocumentTooLarge { .. })
    ));
}

#[test]
fn lsp_ignores_cross_file_push_diagnostics_when_using_pull_results() {
    let directory = TestDirectory::new("lsp-cross-file-push");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-cross-file-push");
    let server = Arc::new(lsp_server("cross-file-push", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-cross-file-push"),
            effect_id("lsp-cross-file-push"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    assert!(executor.execute_intent(&intent).is_ok());
    executor.close().unwrap();
}

#[test]
fn lsp_rejects_unchanged_pull_diagnostics_without_a_previous_result_id() {
    let directory = TestDirectory::new("lsp-unchanged");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-unchanged");
    let server = Arc::new(lsp_server("unchanged", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-unchanged"),
            effect_id("lsp-unchanged"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::InvalidResponse(_))
    ));
}

#[test]
fn lsp_definition_result_must_be_a_location_or_location_link() {
    let directory = TestDirectory::new("lsp-invalid-definition");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-invalid-definition");
    let server = Arc::new(lsp_server("invalid-definition", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-invalid-definition"),
            effect_id("lsp-invalid-definition"),
            &LspQuery::definition(document(&workspace), LspPosition::new(0, 3)),
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::InvalidResponse(_))
    ));
}

#[test]
fn lsp_framing_preserves_adjacent_unicode_frames_and_rejects_wrong_ids() {
    let directory = TestDirectory::new("lsp-unicode");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-unicode");
    let server = Arc::new(lsp_server("unicode", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-unicode"),
            effect_id("lsp-unicode"),
            &LspQuery::diagnostics(unicode_document(&workspace)),
        )
        .unwrap();
    let execution = executor.execute_intent(&intent).unwrap();
    assert!(execution.content().as_str().contains("示例诊断😀"));
    executor.close().unwrap();

    let server = Arc::new(lsp_server("bad-id", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-bad-id"),
            effect_id("lsp-bad-id"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::InvalidResponse(_))
    ));
}

#[test]
fn missing_lsp_binary_reports_install_remediation_without_installing() {
    let directory = TestDirectory::new("lsp-missing");
    let workspace = lsp_workspace(&directory, "lsp-missing");
    let server = Arc::new(
        LspServer::new(
            "missing",
            vec!["/definitely/not/a/language-server".to_owned()],
            ProcessSandboxLevel::Guarded,
            Duration::from_secs(1),
            4096,
        )
        .unwrap(),
    );

    let mut executor = LspEffectExecutor::new(workspace, server, WorkspaceTrust::Trusted);
    let error = executor.initialize(Duration::from_secs(1)).unwrap_err();
    assert!(matches!(error, LspError::MissingServer { .. }));
    assert_eq!(error.remediation(), Some(LSP_MISSING_SERVER_REMEDIATION));
}

#[test]
fn lsp_capability_gating_is_explicit_and_push_only_diagnostics_are_not_claimed() {
    let directory = TestDirectory::new("lsp-capabilities");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-capabilities");

    let server = Arc::new(lsp_server("gating", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    let capabilities = executor.initialize(Duration::from_secs(2)).unwrap();
    assert!(!capabilities.definition);
    assert!(!capabilities.hover);
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-gated"),
            effect_id("lsp-gated"),
            &LspQuery::definition(document(&workspace), LspPosition::new(0, 3)),
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::UnsupportedQuery(LspQueryKind::Definition))
    ));
    let hover = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-hover-gated"),
            effect_id("lsp-hover-gated"),
            &LspQuery::hover(document(&workspace), LspPosition::new(0, 3)),
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&hover),
        Err(LspError::UnsupportedQuery(LspQueryKind::Hover))
    ));
    executor.close().unwrap();

    let server = Arc::new(lsp_server("push-only", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    let capabilities = executor.initialize(Duration::from_secs(2)).unwrap();
    assert!(!capabilities.diagnostics);
    assert!(capabilities.wait_diagnostics);
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-push-only"),
            effect_id("lsp-push-only"),
            &LspQuery::diagnostics(document(&workspace)),
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::UnsupportedQuery(LspQueryKind::Diagnostics))
    ));
    executor.close().unwrap();
}

#[test]
fn lsp_handles_server_requests_and_keeps_workspace_uri_confinement() {
    let directory = TestDirectory::new("lsp-rejections");
    directory.write("fake_lsp.py", FAKE_LSP);
    let workspace = lsp_workspace(&directory, "lsp-rejections");
    let query = LspQuery::definition(document(&workspace), LspPosition::new(0, 3));

    let server = Arc::new(lsp_server("apply", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-apply"),
            effect_id("lsp-apply"),
            &query,
        )
        .unwrap();
    assert!(executor.execute_intent(&intent).is_ok());
    executor.close().unwrap();

    let server = Arc::new(lsp_server("unsupported-request", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-unsupported-request"),
            effect_id("lsp-unsupported-request"),
            &query,
        )
        .unwrap();
    assert!(executor.execute_intent(&intent).is_ok());
    executor.close().unwrap();

    let server = Arc::new(lsp_server("outside", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-outside"),
            effect_id("lsp-outside"),
            &query,
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::OutOfScopeUri(_))
    ));

    let server = Arc::new(lsp_server("oversized", 4096));
    let mut executor = LspEffectExecutor::new(
        Arc::clone(&workspace),
        Arc::clone(&server),
        WorkspaceTrust::Trusted,
    );
    executor.initialize(Duration::from_secs(2)).unwrap();
    let intent = server
        .plan(
            &workspace,
            WorkspaceTrust::Trusted,
            call_id("lsp-oversized"),
            effect_id("lsp-oversized"),
            &query,
        )
        .unwrap();
    assert!(matches!(
        executor.execute_intent(&intent),
        Err(LspError::OutputTooLarge { maximum: 4096 })
    ));
}
