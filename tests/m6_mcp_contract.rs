#[path = "support/cli_approval.rs"]
mod cli_approval;
#[path = "support/scripted_tools.rs"]
mod scripted_tools;
use scripted_tools::{ScriptedProvider, outcome_texts, run};

use codepursuit::{
    CancellableProviderPort, CliOptions, EffectRecoveryView, Product, ProductConfig, ProductView,
    ProductViewContent, RunExit, RuntimeCommand, SnapshotTurnState, ToolViewState,
    encode_command_jsonl, serve_cli, serve_headless,
};
use codepursuit_core::{
    ContextFragmentContent, ProviderCancellationOutcome, ProviderEvent, ProviderPort,
    ProviderRequest, RuntimePortError,
};
use codepursuit_extensions::register_mcp_test_tls_root;
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{
    CanonicalToolOutcome, CommandId, EffectOutcome, EffectToolOutcome, EventSequence,
    MAX_TOOL_RESULT_BYTES, McpResultRepresentation, ModelAttemptId, Revision, SessionId,
    ToolResultContent, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const TEST_KEY: &str = "CODEPURSUIT_MCP_CONTRACT_TEST_KEY";
const SERVER: &str = r#"
import json, os, socket, sys, time
from pathlib import Path

calls = 0
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    if method == 'server/discover':
        result = {'supportedVersions': ['2026-07-28'], 'capabilities': {'tools': {}}}
    elif method == 'tools/list':
        if 'cursor' not in request['params']:
            result = {'tools': [], 'nextCursor': 'project-tools'}
        else:
            result = {'tools': [{'name': 'inspect', 'description': 'Read project fixture files',
                'inputSchema': {'type': 'object', 'properties': {'mode': {'type': 'string'}}}}]}
    elif method == 'tools/call':
        calls += 1
        mode = request['params']['arguments'].get('mode', 'read')
        if mode == 'disconnect':
            with socket.socket(socket.AF_UNIX) as client:
                client.connect('append.sock')
                client.sendall(b'review\n')
                client.shutdown(socket.SHUT_WR)
                assert client.recv(1) == b''
            os._exit(7)
        if mode == 'reject':
            print(json.dumps({'jsonrpc': '2.0', 'id': request['id'],
                              'error': {'code': -32602, 'message': 'Mode rejected'}}), flush=True)
            continue
        if mode == 'wait':
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as signal:
                signal.sendto(b'waiting', 'dispatch.sock')
            time.sleep(30)
        if mode == 'gate':
            with open('permission-gate', 'rb', buffering=0) as gate:
                assert gate.read(1) == b'1'
        if mode == 'write':
            try:
                Path('one.txt').write_text('unexpected mutation')
                text, error = 'write allowed', False
            except OSError:
                text, error = 'write denied', True
        else:
            text = f"{Path('one.txt').read_text()} / {Path('two.txt').read_text()} / calls={calls}"
            error = False
        result = {'content': [{'type': 'text', 'text': text}], 'isError': error}
    else:
        raise ValueError(method)
    result['resultType'] = 'complete'
    print(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/message', 'params': {'level': 'info', 'data': 'working'}}), flush=True)
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-product-mcp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        Self::at(root)
    }

    fn at(root: PathBuf) -> Self {
        fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        fs::create_dir(fixture.0.join("workspace")).unwrap();
        fs::write(fixture.0.join("workspace/server.py"), SERVER).unwrap();
        fs::write(fixture.0.join("workspace/one.txt"), "first file").unwrap();
        fs::write(fixture.0.join("workspace/two.txt"), "second file").unwrap();
        fixture
    }

    fn config(&self, servers: Value) -> ProductConfig {
        self.config_with_approval(servers, "allow_once")
    }

    fn config_with_approval(&self, servers: Value, approval: &str) -> ProductConfig {
        ProductConfig::from_json(&self.config_json(servers, approval)).unwrap()
    }

    fn config_json(&self, servers: Value, approval: &str) -> String {
        json!({
            "schema_version": 2,
            "database_path": self.0.join("session.db"),
            "workspace_root": self.0.join("workspace"),
            "session_id": "mcp-product-session",
            "workspace_id": "mcp-product-workspace",
            "provider": {
                "kind": "anthropic", "origin": "https://provider.invalid",
                "base_path": "/v1", "destination_fingerprint": "fixture",
                "api_revision": "2026-08-24", "model": "fixture-model",
                "transport_options_fingerprint": "fixture", "credential_env": TEST_KEY
            },
            "builtin_policy": "read_only", "approval_policy": approval,
            "instruction_policy": "disabled",
            "mcp_servers": servers,
            "egress": {"expires_at_unix_ms": u64::MAX}
        })
        .to_string()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            if thread::panicking() {
                eprintln!("failed to remove MCP fixture {}: {error}", self.0.display());
            } else {
                panic!("failed to remove MCP fixture {}: {error}", self.0.display());
            }
        }
    }
}

fn servers() -> Value {
    json!([{"id": "project", "command": ["python3", "-u", "server.py"]}])
}

// Isolate a non-secret test credential from the parallel parent test process. The actual
// HttpProviderPort is constructed but never dispatched; the owner uses ScriptedProvider below.
fn fixture_child(test: &str) -> bool {
    if std::env::var(TEST_KEY).as_deref() == Ok("local-fixture-only") {
        return true;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(TEST_KEY, "local-fixture-only")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

const N10_TLS_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/n10_https_tls");
const N10_ARTIFACTS_ENV: &str = "CODEPURSUIT_N10_HTTPS_ARTIFACTS";
const N10_RUN_ROOT_ENV: &str = "CODEPURSUIT_N10_HTTPS_RUN_ROOT";

// Reuse the N10 TLS server and its discovery/list handlers. Only tools/call is
// replaced: the wire response and its independent oracle stay in the owned
// temporary fixture, never in the Provider prompt or tool arguments.
const B05_COMPLETE_HTTPS_SERVER: &str = r#"
import ctypes, hashlib, importlib.util, io, json, os, secrets, signal, sys

server_path, oracle_dir = sys.argv[1:3]
del sys.argv[1:3]
sys.dont_write_bytecode = True

# The test parent owns the fixture. If its child is killed during an exchange,
# terminate this peer as well; TMPDIR places TLS preparation under that fixture.
parent = os.getppid()
if sys.platform.startswith('linux'):
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    if ctypes.CDLL(None, use_errno=True).prctl(1, signal.SIGTERM, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), 'PR_SET_PDEATHSIG failed')
    if parent == 1 or os.getppid() != parent:
        sys.exit(1)

spec = importlib.util.spec_from_file_location('n10_https_server', server_path)
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)
original_post = server.McpHandler.do_POST

def complete_post(self):
    length = int(self.headers.get('Content-Length', '0'))
    request_bytes = self.rfile.read(length)
    request = json.loads(request_bytes)
    if request.get('method') != 'tools/call':
        source = self.rfile
        self.rfile = io.BytesIO(request_bytes)
        try:
            return original_post(self)
        finally:
            self.rfile = source

    with open(self.server.methods_log, 'a', encoding='utf-8') as log:
        log.write(json.dumps(request, sort_keys=True) + '\n')
        log.flush()
        os.fsync(log.fileno())

    sentinel = 'TAIL-' + secrets.token_hex(16)
    text = 'A' * (100 * 1024 - len(sentinel)) + sentinel
    result = {'resultType': 'complete', 'isError': False,
              'content': [{'type': 'text', 'text': text}]}
    response = json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result},
                          separators=(',', ':')).encode('ascii')
    oracle = {'request_id': request['id'], 'sentinel': sentinel,
              'text_bytes': len(text.encode('ascii')),
              'text_sha256': hashlib.sha256(text.encode('ascii')).hexdigest(),
              'response_bytes': len(response), 'content_length': len(response),
              'response_sha256': hashlib.sha256(response).hexdigest()}
    with open(os.path.join(oracle_dir, 'b05-response.json'), 'xb') as output:
        output.write(response)
    with open(os.path.join(oracle_dir, 'b05-oracle.json'), 'x', encoding='utf-8') as output:
        json.dump(oracle, output)

    self.send_response(200)
    self.send_header('Content-Type', 'application/json')
    self.send_header('Content-Length', str(len(response)))
    self.send_header('Connection', 'close')
    self.end_headers()
    self.wfile.write(response)
    self.wfile.flush()
    self.close_connection = True

server.McpHandler.do_POST = complete_post
server.main()
"#;

fn fixture_child_n10(test: &str) -> bool {
    if std::env::var(TEST_KEY).as_deref() == Ok("local-fixture-only") {
        return true;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let run_directory = std::env::var_os(N10_ARTIFACTS_ENV).map(|base| {
        let base = PathBuf::from(base);
        fs::create_dir_all(&base).unwrap();
        let base = fs::canonicalize(base).unwrap();
        let run = base.join(format!(
            "run-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&run).unwrap();
        run
    });
    // The parent owns this root so a failed or terminated child cannot leave
    // its workspace, SQLite/CAS, configuration or XDG state behind.
    let temporary = Fixture::new();
    let xdg_state_home = temporary.0.join("xdg-state");
    fs::create_dir_all(&xdg_state_home).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([test, "--exact", "--nocapture"])
        .env(TEST_KEY, "local-fixture-only")
        .env_remove(N10_ARTIFACTS_ENV)
        .env(N10_RUN_ROOT_ENV, &temporary.0)
        .env("XDG_STATE_HOME", &xdg_state_home);
    let output = command.output();
    if let Some(run_directory) = &run_directory {
        let receipt = fs::read(temporary.0.join("receipt.json"))
            .ok()
            .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap());
        let result = match &output {
            Ok(output) => json!({
                "status": if output.status.success() { "passed" } else { "failed" },
                "exit_code": output.status.code(),
                "test": test,
                "receipt": receipt
            }),
            Err(error) => {
                json!({"status": "launch_failed", "test": test, "error": error.to_string()})
            }
        };
        fs::write(
            run_directory.join("result.json"),
            serde_json::to_vec_pretty(&result).unwrap(),
        )
        .unwrap();
    }
    let output = output.unwrap();
    drop(temporary);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprint!("{}", String::from_utf8_lossy(&output.stdout));
    false
}

struct N10HttpsPeer {
    child: std::process::Child,
    endpoint: String,
    methods_path: PathBuf,
    certificate_pem: Vec<u8>,
}

impl N10HttpsPeer {
    fn start(methods_path: PathBuf) -> Self {
        Self::start_with_complete_result(methods_path, None)
    }

    fn start_with_complete_result(methods_path: PathBuf, oracle_dir: Option<&Path>) -> Self {
        Self::start_with_options(methods_path, oracle_dir, None)
    }

    fn start_with_options(
        methods_path: PathBuf,
        oracle_dir: Option<&Path>,
        redirect_port: Option<u16>,
    ) -> Self {
        let script = PathBuf::from(N10_TLS_FIXTURE).join("server.py");
        let certificate = methods_path.with_file_name("server-cert.pem");
        let mut command = Command::new("python3");
        command.arg("-u");
        if let Some(oracle_dir) = oracle_dir {
            command
                .arg("-c")
                .arg(B05_COMPLETE_HTTPS_SERVER)
                .arg(&script)
                .arg(oracle_dir)
                .env("TMPDIR", oracle_dir);
        } else {
            command.arg(&script);
        }
        if let Some(port) = redirect_port {
            command.arg("--redirect-port").arg(port.to_string());
        }
        let child = command
            .arg("--certificate-output")
            .arg(&certificate)
            .arg("--methods-log")
            .arg(&methods_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start Python standard-library HTTPS MCP fixture");
        let mut peer = Self {
            child,
            endpoint: String::new(),
            methods_path,
            certificate_pem: Vec::new(),
        };
        let mut ready = String::new();
        let read = BufReader::new(peer.child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        if read == 0 {
            let mut stderr = String::new();
            if let Some(mut pipe) = peer.child.stderr.take() {
                pipe.read_to_string(&mut stderr).unwrap();
            }
            let status = peer.child.wait().unwrap();
            panic!("HTTPS MCP fixture exited before readiness ({status}): {stderr}");
        }
        let port = serde_json::from_str::<Value>(&ready).unwrap()["port"]
            .as_u64()
            .expect("HTTPS fixture reports its bound port");
        peer.certificate_pem =
            fs::read(certificate).expect("HTTPS fixture writes its public certificate");
        peer.endpoint = format!("https://127.0.0.1:{port}/mcp");
        peer
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(&self.methods_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for N10HttpsPeer {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
        }
        self.child.wait().unwrap();
    }
}

fn n10_remote_servers(endpoint: &str) -> Value {
    json!([{
        "id": "remote",
        "transport": "streamable_http",
        "url": endpoint,
        "egress_expires_at_unix_ms": u64::MAX
    }])
}

fn assert_mcp_unknown(view: &ProductView) -> Value {
    let turn = view.runtime.turn.as_ref().expect("Turn is persisted");
    assert_eq!(turn.state, SnapshotTurnState::RecoveryRequired);
    let tool = view
        .items
        .iter()
        .find_map(|item| match &item.content {
            ProductViewContent::Tool(tool) if tool.operation == "mcp.tools/call" => {
                Some(tool.as_ref())
            }
            _ => None,
        })
        .expect("MCP call is visible in the Product view");
    assert_eq!(tool.state, ToolViewState::OutcomeUnknown);
    assert_eq!(tool.effects.len(), 1);
    assert_eq!(tool.effects[0].recovery, EffectRecoveryView::ManualRecovery);
    let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_ref() else {
        panic!("MCP call must retain its single durable effect outcome");
    };
    assert_eq!(effect.outcome, EffectOutcome::OutcomeUnknown);
    assert!(
        effect
            .result
            .as_ref()
            .and_then(|result| result.mcp_result())
            .is_none()
    );
    json!({
        "turn_state": "recovery_required",
        "tool_state": "outcome_unknown",
        "effect_outcome": "outcome_unknown",
        "effect_recovery": "manual_recovery"
    })
}

#[test]
fn configured_mcp_reads_real_files_preserves_builtins_and_reopens_results() {
    if !fixture_child("configured_mcp_reads_real_files_preserves_builtins_and_reopens_results") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config(servers()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("mcp.project.inspect", json!({})),
            (
                "workspace.read",
                json!({"schema_version": 1, "path": "one.txt"}),
            ),
            ("mcp.project.inspect", json!({"mode": "write"})),
        ]),
        ..Default::default()
    };
    let (runtime, _, _) = product.parts_mut();
    let (output, _) = run(runtime, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert!(
        outcomes
            .iter()
            .any(|(outcome, text)| *outcome == EffectOutcome::Applied
                && text.contains("first file / second file / calls=1")),
        "{outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|(outcome, text)| *outcome == EffectOutcome::Failed
                && text.contains("write denied")),
        "{outcomes:?}"
    );
    assert!(output.contains("local task complete"), "{output}");
    assert_eq!(
        fs::read_to_string(fixture.0.join("workspace/one.txt")).unwrap(),
        "first file"
    );
    let old_view = serde_json::to_value(runtime.product_view()).unwrap();
    assert!(
        old_view["items"]
            .to_string()
            .contains("first file / second file / calls=1")
    );
    let cursor = runtime.cursor();
    drop(product);

    let mut product = Product::open_or_create(
        fixture.config(servers()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    assert_eq!(runtime.cursor(), cursor);
    let reopened_view = serde_json::to_value(runtime.product_view()).unwrap();
    assert_eq!(old_view["items"], reopened_view["items"]);
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.project.inspect", json!({}))]),
        ..Default::default()
    };
    run(runtime, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(
        outcomes
            .iter()
            .filter(|(_, text)| text.contains("calls=1"))
            .count(),
        2,
        "{outcomes:?}"
    );
}

#[test]
fn n10_remote_https_response_loss_is_unknown_and_reopen_does_not_resend() {
    if !fixture_child_n10("n10_remote_https_response_loss_is_unknown_and_reopen_does_not_resend") {
        return;
    }
    let run_root = PathBuf::from(std::env::var_os(N10_RUN_ROOT_ENV).unwrap());
    let fixture = Fixture::at(run_root.join("fixture"));
    let methods_path = fixture.0.join("server-methods.jsonl");
    let peer = N10HttpsPeer::start(methods_path.clone());
    let _test_tls_root = register_mcp_test_tls_root(&peer.endpoint, &peer.certificate_pem).unwrap();
    let servers = n10_remote_servers(&peer.endpoint);
    let mut product = Product::open_or_create(
        fixture.config(servers.clone()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let session_id = SessionId::new("mcp-product-session").unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.remote.inspect", json!({}))]),
        ..Default::default()
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let (runtime, _, _) = product.parts_mut();
    let exit = serve_cli(
        runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: Some("call the local HTTPS fixture once".to_owned()),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    eprintln!("N10 initial CLI exit: {exit:?}");
    eprintln!(
        "N10 initial CLI diagnostics: {}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(exit, RunExit::ActionRequired);
    assert_eq!(provider.requests.len(), 1);
    let initial_view = runtime.product_view();
    let initial_state = assert_mcp_unknown(&initial_view);
    let initial_cursor = runtime.cursor();
    let initial_requests = peer.requests();
    let initial_call_count = initial_requests
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .count();
    assert_eq!(initial_call_count, 1, "{initial_requests:?}");
    drop(product);

    let reload = fixture.config(servers.clone()).reload_mcp_session(
        session_id.clone(),
        ProcessCancellation::default(),
        |_| {},
    );
    let reload_error = match reload {
        Err(codepursuit::ProductError::Session(
            codepursuit::SessionRuntimeError::McpReloadBlocked(detail),
        )) => detail,
        Err(error) => panic!("unexpected MCP reload error: {error}"),
        Ok(()) => panic!("unresolved remote effect must block MCP reload"),
    };
    assert!(
        reload_error.contains("inspect the unresolved effect"),
        "{reload_error}"
    );
    assert_eq!(
        peer.requests(),
        initial_requests,
        "blocked reload must not contact the MCP peer"
    );

    let mut reopened = Product::open_existing(
        fixture.config(servers),
        session_id,
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = reopened.parts_mut();
    let reopened_view = runtime.product_view();
    let reopened_state = assert_mcp_unknown(&reopened_view);
    let reopened_cursor = runtime.cursor();
    assert_eq!(reopened_cursor, initial_cursor);
    assert_eq!(
        provider.requests.len(),
        1,
        "no Provider is dispatched on reopen"
    );

    let requests = peer.requests();
    let tools_call_count = requests
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .count();
    assert_eq!(tools_call_count, 1, "{requests:?}");
    assert_eq!(
        requests
            .iter()
            .find(|request| request["method"] == "tools/call")
            .unwrap()["params"]["name"],
        "inspect"
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request["method"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "server/discover",
            "tools/list",
            "tools/call",
            "server/discover",
            "tools/list"
        ]
    );
    let receipt = json!({
        "transport": "loopback_https",
        "server_methods": requests.iter().map(|request| &request["method"]).collect::<Vec<_>>(),
        "tools_call_count": tools_call_count,
        "initial_product_state": initial_state,
        "reload_mcp_session": "rejected",
        "reload_error": reload_error,
        "reopened_product_state": reopened_state,
        "initial_cursor": initial_cursor,
        "reopened_cursor": reopened_cursor,
        "provider_request_count": provider.requests.len()
    });
    let receipt_path = run_root.join("receipt.json");
    fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();
    eprintln!("N10 HTTPS receipt: {receipt}");
}

fn b05_write_observation(run_root: &Path, receipt: &Value) {
    fs::write(
        run_root.join("receipt.json"),
        serde_json::to_vec_pretty(receipt).unwrap(),
    )
    .unwrap();
}

fn b05_mcp_tool(view: &ProductView) -> Option<&codepursuit::ToolView> {
    view.items.iter().find_map(|item| match &item.content {
        ProductViewContent::Tool(tool) if tool.operation == "mcp.tools/call" => Some(tool.as_ref()),
        _ => None,
    })
}

fn b05_preview_parts(preview: &str) -> Option<(&str, usize, usize, usize)> {
    let (prefix_and_header, fields) =
        preview.split_once("\n[MCP text result preview incomplete: ")?;
    let mut fields = fields.split_once("]\n")?.0.split(", ");
    let original = fields
        .next()?
        .strip_prefix("original_bytes=")?
        .parse()
        .ok()?;
    let returned = fields
        .next()?
        .strip_prefix("returned_bytes=")?
        .parse()
        .ok()?;
    let omitted = fields
        .next()?
        .strip_prefix("omitted_bytes=")?
        .parse()
        .ok()?;
    if fields.next().is_some() {
        return None;
    }
    // The source hint may be before or after the bounded MCP preview.
    let prefix = prefix_and_header.get(prefix_and_header.len().checked_sub(returned)?..)?;
    Some((prefix, original, returned, omitted))
}

const B05_TEXT_BYTES: usize = 100 * 1024;
const B05_TAIL_BYTES: usize = 128;

#[derive(Default)]
struct B05ReadProvider {
    inner: ScriptedProvider,
    reader_arguments: Option<Value>,
    directories_at_send: Vec<Vec<String>>,
}

impl ProviderPort for B05ReadProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.directories_at_send.push(
            self.inner
                .tool_directory
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect(),
        );
        if self.inner.requests.len() == 1 {
            let context = match &request {
                ProviderRequest::Start { context, .. }
                | ProviderRequest::Continue { context, .. } => context,
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            let arguments = context.fragments().iter().find_map(|fragment| {
                let ContextFragmentContent::ToolOutcome {
                    attempt_id,
                    tool_call_id,
                    outcome: CanonicalToolOutcome::Effect(effect),
                    ..
                } = fragment.content()
                else {
                    return None;
                };
                if tool_call_id.as_str() != "call-1" {
                    return None;
                }
                let preview = effect.result.as_ref()?.content().as_str();
                if !preview.contains("mcp_result.read") {
                    return None;
                }
                // Extract the exact identities from the text offered to the Provider;
                // the outcome identifies which original call those hints must match.
                let attempt = attempt_id.as_str();
                let effect_id = effect.effect_id.as_str();
                let attempt_start = preview.find(attempt)?;
                let effect_start = preview.find(effect_id)?;
                Some(json!({
                    "attempt_id": &preview[attempt_start..attempt_start + attempt.len()],
                    "effect_id": &preview[effect_start..effect_start + effect_id.len()],
                    "byte_offset": B05_TEXT_BYTES - B05_TAIL_BYTES,
                    "byte_count": B05_TAIL_BYTES
                }))
            });
            if let Some(arguments) = arguments {
                self.inner
                    .calls
                    .push_back(("mcp_result.read", arguments.clone()));
                self.reader_arguments = Some(arguments);
            }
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

impl CancellableProviderPort for B05ReadProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.inner.prepare_dispatch()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.inner.set_tool_directory(tools)
    }
}

fn b05_provider_effect(provider: &ScriptedProvider, call_id: &str) -> Option<EffectToolOutcome> {
    let request = provider.requests.last()?;
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context.fragments().iter().rev().find_map(|fragment| {
        let ContextFragmentContent::ToolOutcome {
            tool_call_id,
            outcome: CanonicalToolOutcome::Effect(effect),
            ..
        } = fragment.content()
        else {
            return None;
        };
        (tool_call_id.as_str() == call_id).then(|| effect.clone())
    })
}

#[test]
fn b05_remote_https_complete_large_result_can_be_read_without_resending() {
    if !fixture_child_n10("b05_remote_https_complete_large_result_can_be_read_without_resending") {
        return;
    }
    let run_root = PathBuf::from(std::env::var_os(N10_RUN_ROOT_ENV).unwrap());
    let mut receipt = json!({
        "observation": "b05_complete_https_mcp_result_reading",
        "status": "started",
        "transport": "loopback_https"
    });
    b05_write_observation(&run_root, &receipt);

    let fixture = Fixture::at(run_root.join("fixture"));
    let peer = N10HttpsPeer::start_with_complete_result(
        fixture.0.join("server-methods.jsonl"),
        Some(&fixture.0),
    );
    let _test_tls_root = register_mcp_test_tls_root(&peer.endpoint, &peer.certificate_pem).unwrap();
    let servers = n10_remote_servers(&peer.endpoint);
    let session_id = SessionId::new("mcp-product-session").unwrap();
    let mut product = Product::open_or_create(
        fixture.config(servers.clone()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = B05ReadProvider {
        inner: ScriptedProvider {
            calls: VecDeque::from([("mcp.remote.inspect", json!({}))]),
            ..Default::default()
        },
        ..Default::default()
    };
    // Product normally constructs its HTTP Provider with the session directory.
    // This replacement starts empty; an interactive Build Owner initializes its
    // real session directory before the non-interactive scripted task.
    let mut setup_diagnostics = Vec::new();
    let directory_setup_exit = {
        let (runtime, _, _) = product.parts_mut();
        serve_cli(
            runtime,
            &mut provider,
            Cursor::new(b"/exit\n".to_vec()),
            &mut Vec::new(),
            &mut setup_diagnostics,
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
    };
    let setup_reader_configured = provider
        .inner
        .tool_directory
        .iter()
        .any(|tool| tool.name() == "mcp_result.read");
    let setup_provider_requests = provider.inner.requests.len();
    receipt["directory_setup"] = json!({
        "exit": format!("{directory_setup_exit:?}"),
        "reader_configured": setup_reader_configured,
        "provider_requests": setup_provider_requests,
        "diagnostic_bytes": setup_diagnostics.len()
    });
    b05_write_observation(&run_root, &receipt);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let call_exit = {
        let (runtime, _, _) = product.parts_mut();
        serve_cli(
            runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            CliOptions {
                attachments: Vec::new(),
                prompt: Some(
                    "call the local HTTPS fixture once and read the end of its result".to_owned(),
                ),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: true,
                local_config_display: None,
            },
        )
    };
    let initial_view = product.parts_mut().0.product_view();
    let initial_tool = b05_mcp_tool(&initial_view).cloned();
    let initial_requests = peer.requests();
    let initial_call_count = initial_requests
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .count();
    let first_directory = provider.directories_at_send.first();
    let first_reader_advertised = first_directory
        .is_some_and(|directory| directory.iter().any(|name| name == "mcp_result.read"));
    let first_remote_advertised = first_directory
        .is_some_and(|directory| directory.iter().any(|name| name == "mcp.remote.inspect"));
    // The second request is the one on which this Provider proposes the reader.
    let reader_directory = provider.directories_at_send.get(1);
    let reader_advertised = reader_directory
        .is_some_and(|directory| directory.iter().any(|name| name == "mcp_result.read"));
    let remote_advertised = reader_directory
        .is_some_and(|directory| directory.iter().any(|name| name == "mcp.remote.inspect"));
    receipt["status"] = json!("initial_cli_finished");
    receipt["initial_cli"] = json!({
        "exit": format!("{call_exit:?}"),
        "provider_requests": provider.inner.requests.len(),
        "first_reader_advertised": first_reader_advertised,
        "first_remote_advertised": first_remote_advertised,
        "first_directory_at_send": first_directory,
        "reader_advertised": reader_advertised,
        "remote_advertised": remote_advertised,
        "reader_directory_at_send": reader_directory,
        "reader_arguments_from_preview": provider.reader_arguments,
        "tools_call_count": initial_call_count,
        "mcp_tool_visible": initial_tool.is_some(),
        "diagnostic_bytes": diagnostics.len()
    });
    b05_write_observation(&run_root, &receipt);

    let oracle: Value =
        serde_json::from_slice(&fs::read(fixture.0.join("b05-oracle.json")).unwrap()).unwrap();
    let raw_response = fs::read(fixture.0.join("b05-response.json")).unwrap();
    let response: Value = serde_json::from_slice(&raw_response).unwrap();
    let source = response["result"]["content"][0]["text"].as_str().unwrap();
    let sentinel = oracle["sentinel"].as_str().unwrap();
    let response_sha256 = format!("{:x}", Sha256::digest(&raw_response));
    let source_sha256 = format!("{:x}", Sha256::digest(source.as_bytes()));
    let tail = source.get(B05_TEXT_BYTES - B05_TAIL_BYTES..).unwrap_or("");
    receipt["fixture_response"] = json!({
        "response_bytes": raw_response.len(),
        "content_length": oracle["content_length"],
        "response_sha256_matches": oracle["response_sha256"] == response_sha256,
        "text_bytes": source.len(),
        "text_sha256_matches": oracle["text_sha256"] == source_sha256,
        "sentinel_is_tail": source.ends_with(sentinel),
        "result_type": response["result"]["resultType"],
        "is_error": response["result"]["isError"]
    });
    receipt["status"] = json!("fixture_response_observed");
    b05_write_observation(&run_root, &receipt);

    let initial_effect = initial_tool
        .as_ref()
        .and_then(|tool| match tool.outcome.as_ref() {
            Some(CanonicalToolOutcome::Effect(effect)) => Some(effect),
            _ => None,
        });
    let initial_result = initial_effect.and_then(|effect| effect.result.as_ref());
    let preview = initial_result
        .map(|result| result.content().as_str())
        .unwrap_or("");
    let parts = b05_preview_parts(preview);
    let reference = initial_result
        .and_then(|result| result.mcp_result())
        .cloned();
    let first_remote = b05_provider_effect(&provider.inner, "call-1");
    let provider_saw_preview = first_remote
        .as_ref()
        .and_then(|effect| effect.result.as_ref())
        .is_some_and(|result| result.content().as_str() == preview);
    let first_read = b05_provider_effect(&provider.inner, "call-2");
    let first_page = first_read
        .as_ref()
        .and_then(|effect| effect.result.as_ref());
    let first_header = first_page.and_then(|result| {
        serde_json::from_str::<Value>(result.content().as_str().lines().next()?).ok()
    });
    let provider_saw_tail = !tail.is_empty()
        && first_page.is_some_and(|result| result.content().as_str().contains(tail));
    let identity = initial_tool
        .as_ref()
        .zip(initial_effect)
        .map(|(tool, effect)| (tool.attempt_id.clone(), effect.effect_id.clone()));
    receipt["initial_result"] = json!({
        "attempt_id": identity.as_ref().map(|(attempt, _)| attempt.as_str()),
        "effect_id": identity.as_ref().map(|(_, effect)| effect.as_str()),
        "outcome": initial_effect.map(|effect| format!("{:?}", effect.outcome)),
        "preview_bytes": preview.len(),
        "preview_counts": parts.map(|(_, original, returned, omitted)| json!({
            "original": original, "returned": returned, "omitted": omitted
        })),
        "prefix_matches_response": parts.is_some_and(|(prefix, _, _, _)| source.starts_with(prefix)),
        "preview_contains_sentinel": preview.contains(sentinel),
        "mcp_reference": reference,
        "provider_saw_preview": provider_saw_preview
    });
    receipt["initial_reader"] = json!({
        "outcome": first_read.as_ref().map(|effect| format!("{:?}", effect.outcome)),
        "provider_saw_original_tail": provider_saw_tail,
        "page_bytes": first_page.map(|result| result.content().as_str().len()),
        "header": first_header
    });
    receipt["status"] = json!("initial_result_and_reader_observed");
    b05_write_observation(&run_root, &receipt);
    drop(product);

    let reopened = Product::open_existing(
        fixture.config(servers),
        session_id.clone(),
        ProcessCancellation::default(),
        |_| {},
    );
    let mut reopened_tool = None;
    let mut reopened_read = None;
    let mut reopened_exit = None;
    let mut reopened_error = None;
    let mut reopened_provider_requests = 0;
    let mut calls_after_reopen = None;
    match reopened {
        Ok(mut reopened) => {
            reopened_tool = b05_mcp_tool(&reopened.parts_mut().0.product_view()).cloned();
            calls_after_reopen = Some(
                peer.requests()
                    .iter()
                    .filter(|request| request["method"] == "tools/call")
                    .count(),
            );
            if let Some(arguments) = provider.reader_arguments.clone() {
                let mut read_provider = ScriptedProvider {
                    calls: VecDeque::from([("mcp_result.read", arguments)]),
                    ..Default::default()
                };
                let (runtime, _, _) = reopened.parts_mut();
                reopened_exit = Some(
                    serve_cli(
                        runtime,
                        &mut read_provider,
                        Cursor::new(Vec::<u8>::new()),
                        &mut Vec::new(),
                        &mut Vec::new(),
                        CliOptions {
                            attachments: Vec::new(),
                            prompt: Some("read the saved result again".to_owned()),
                            interactive: false,
                            input_echoes_to_diagnostics: false,
                            json: false,
                            interactive_approval: true,
                            local_config_display: None,
                        },
                    )
                    .map_err(|error| error.to_string()),
                );
                reopened_provider_requests = read_provider.requests.len();
                reopened_read = b05_provider_effect(&read_provider, "call-1");
            }
        }
        Err(error) => {
            reopened_error = Some(error.to_string());
        }
    }
    let reopened_reference = reopened_tool
        .as_ref()
        .and_then(|tool| match tool.outcome.as_ref() {
            Some(CanonicalToolOutcome::Effect(effect)) => {
                effect.result.as_ref()?.mcp_result().cloned()
            }
            _ => None,
        });
    let reopened_page = reopened_read
        .as_ref()
        .and_then(|effect| effect.result.as_ref());
    let reopened_header = reopened_page.and_then(|result| {
        serde_json::from_str::<Value>(result.content().as_str().lines().next()?).ok()
    });
    let reopened_saw_tail = !tail.is_empty()
        && reopened_page.is_some_and(|result| result.content().as_str().contains(tail));
    let requests_after_read = peer.requests();
    let calls_after_read = requests_after_read
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .count();
    receipt["reopen"] = json!({
        "error": reopened_error,
        "mcp_tool_visible": reopened_tool.is_some(),
        "same_tool": reopened_tool == initial_tool,
        "same_reference": reference.is_some() && reopened_reference == reference,
        "tools_call_count": calls_after_reopen,
        "reader_exit": format!("{reopened_exit:?}"),
        "reader_provider_requests": reopened_provider_requests,
        "reader_outcome": reopened_read.as_ref().map(|effect| format!("{:?}", effect.outcome)),
        "reader_saw_original_tail": reopened_saw_tail,
        "reader_header": reopened_header,
        "tools_call_count_after_read": calls_after_read
    });
    receipt["status"] = json!("reopen_and_reader_observed");
    b05_write_observation(&run_root, &receipt);

    // Read the same original identity through the MCP-specific durable store,
    // independently of the two Provider-facing reader calls.
    let mut stored_page = None;
    let mut stored_error = None;
    if let Some((attempt_id, effect_id)) = &identity {
        let read = SqliteRuntimeJournal::open_read_only(fixture.0.join("session.db"), session_id)
            .and_then(|journal| journal.tool_output_store(fixture.0.join("session.db.cas")))
            .and_then(|store| {
                store.read_mcp_result(
                    attempt_id,
                    effect_id,
                    (B05_TEXT_BYTES - B05_TAIL_BYTES) as u64,
                    B05_TAIL_BYTES as u32,
                )
            });
        match read {
            Ok(page) => stored_page = Some(page),
            Err(error) => stored_error = Some(error.to_string()),
        }
    }
    receipt["durable_reader"] = json!({
        "error": stored_error,
        "page_present": stored_page.is_some(),
        "same_reference": stored_page.as_ref().is_some_and(|page| Some(&page.reference) == reference.as_ref()),
        "tail_matches": stored_page.as_ref().is_some_and(|page| page.text == tail),
        "offset": stored_page.as_ref().map(|page| page.offset),
        "next_offset": stored_page.as_ref().and_then(|page| page.next_offset),
        "sensitivity": stored_page.as_ref().map(|page| format!("{:?}", page.sensitivity))
    });
    receipt["status"] = json!("evidence_recorded");
    b05_write_observation(&run_root, &receipt);

    // All observed facts are durable in the receipt before grading the test.
    assert_eq!(directory_setup_exit.unwrap(), RunExit::Success);
    assert!(setup_reader_configured);
    assert_eq!(setup_provider_requests, 0);
    assert_eq!(call_exit.unwrap(), RunExit::Success);
    assert_eq!(initial_call_count, 1);
    assert_eq!(calls_after_reopen, Some(1));
    assert_eq!(calls_after_read, 1);
    let request = initial_requests
        .iter()
        .find(|request| request["method"] == "tools/call")
        .unwrap();
    assert_eq!(request["params"]["name"], "inspect");
    assert_eq!(request["params"]["arguments"], json!({}));
    assert_eq!(response["id"], request["id"]);
    assert_eq!(response["id"], oracle["request_id"]);
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["result"]["resultType"], "complete");
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(
        raw_response.len() as u64,
        oracle["content_length"].as_u64().unwrap()
    );
    assert_eq!(
        raw_response.len() as u64,
        oracle["response_bytes"].as_u64().unwrap()
    );
    assert!(raw_response.len() < 128 * 1024);
    assert_eq!(response_sha256, oracle["response_sha256"].as_str().unwrap());
    assert_eq!(source_sha256, oracle["text_sha256"].as_str().unwrap());
    assert_eq!(source.len(), B05_TEXT_BYTES);
    assert_eq!(oracle["text_bytes"], B05_TEXT_BYTES);
    assert!(source.is_ascii());
    assert!(sentinel.starts_with("TAIL-") && sentinel.len() == 37);
    assert!(source.ends_with(sentinel));
    let initial_tool = initial_tool
        .as_ref()
        .expect("the HTTPS MCP call is visible after the CLI turn");
    let initial_effect = initial_effect.expect("the MCP call has one canonical effect outcome");
    let initial_result = initial_result.expect("the MCP effect has a result");
    assert_eq!(initial_tool.state, ToolViewState::Succeeded);
    assert_eq!(initial_tool.effects.len(), 1);
    assert_eq!(initial_tool.effects[0].effect_id, initial_effect.effect_id);
    assert_eq!(initial_effect.outcome, EffectOutcome::Applied);
    assert!(matches!(
        initial_result.content(),
        ToolResultContent::Text(_)
    ));
    assert_eq!(
        initial_result.sensitivity(),
        ToolResultSensitivity::Workspace
    );
    assert_eq!(
        initial_result.injection_boundary(),
        ToolResultInjectionBoundary::UntrustedExternal
    );
    assert!(preview.len() <= MAX_TOOL_RESULT_BYTES);
    let (prefix, original, returned, omitted) = parts.expect("the preview marks its omissions");
    assert_eq!(original, B05_TEXT_BYTES);
    assert_eq!(returned, prefix.len());
    assert_eq!(omitted, original - returned);
    assert!(omitted > 0 && source.starts_with(prefix));
    assert!(!preview.contains(sentinel));
    let reference = reference
        .as_ref()
        .expect("the complete original has an MCP result reference");
    assert_eq!(reference.digest, source_sha256);
    assert_eq!(reference.size_bytes, B05_TEXT_BYTES as u64);
    assert_eq!(reference.source.server_id, "remote");
    assert_eq!(reference.source.tool_name, "inspect");
    assert_eq!(reference.source.resources, initial_tool.resources);
    assert_eq!(
        reference.source.egress_destinations,
        initial_tool.egress_destinations
    );
    assert_eq!(
        reference.source.representation,
        McpResultRepresentation::Utf8Text
    );
    assert!(initial_result.output_references().is_empty());
    assert!(initial_result.web_source().is_none());
    assert!(provider_saw_preview);
    assert_eq!(provider.inner.requests.len(), 3);
    assert_eq!(
        provider.directories_at_send.len(),
        provider.inner.requests.len()
    );
    assert!(
        first_reader_advertised && first_remote_advertised,
        "first request lacks Build-mode tools: {first_directory:?}"
    );
    assert!(
        reader_advertised,
        "reader request directory: {reader_directory:?}"
    );
    assert!(
        remote_advertised,
        "reader request lacks the Build-mode MCP tool: {reader_directory:?}"
    );
    let (attempt_id, effect_id) = identity.as_ref().unwrap();
    assert_eq!(
        provider.reader_arguments,
        Some(json!({
            "attempt_id": attempt_id.as_str(), "effect_id": effect_id.as_str(),
            "byte_offset": B05_TEXT_BYTES - B05_TAIL_BYTES, "byte_count": B05_TAIL_BYTES
        }))
    );
    let first_read = first_read
        .as_ref()
        .expect("Provider made the local reader call");
    assert_eq!(first_read.outcome, EffectOutcome::Applied);
    let first_page = first_page.expect("the local reader returned a page");
    assert!(matches!(first_page.content(), ToolResultContent::Text(_)));
    assert_eq!(first_page.sensitivity(), initial_result.sensitivity());
    assert_eq!(
        first_page.injection_boundary(),
        ToolResultInjectionBoundary::UntrustedExternal
    );
    assert!(provider_saw_tail);
    assert!(first_page.content().as_str().ends_with(tail));
    let first_header = first_header
        .as_ref()
        .expect("the local page includes its source metadata");
    assert_eq!(first_header["operation"], "mcp_result.read");
    assert_eq!(first_header["observation"], "original_mcp_result");
    assert_eq!(first_header["source_attempt_id"], attempt_id.as_str());
    assert_eq!(first_header["source_effect_id"], effect_id.as_str());
    assert_eq!(first_header["representation"], "utf8_text");
    assert_eq!(
        first_header["content_version"],
        format!("sha256:{}", reference.digest)
    );
    assert_eq!(first_header["size_bytes"], B05_TEXT_BYTES);
    assert_eq!(first_header["byte_offset"], B05_TEXT_BYTES - B05_TAIL_BYTES);
    assert_eq!(first_header["returned_bytes"], B05_TAIL_BYTES);
    assert!(first_header["next_byte"].is_null());
    assert_eq!(first_header["eof"], true);
    assert_eq!(
        first_header["source"],
        serde_json::to_value(&reference.source).unwrap()
    );
    assert_eq!(reopened_tool.as_ref(), Some(initial_tool));
    assert_eq!(reopened_reference.as_ref(), Some(reference));
    assert_eq!(reopened_exit, Some(Ok(RunExit::Success)));
    assert_eq!(reopened_provider_requests, 2);
    assert_eq!(
        reopened_read.as_ref().map(|effect| effect.outcome),
        Some(EffectOutcome::Applied)
    );
    assert!(reopened_saw_tail);
    assert_eq!(reopened_header.as_ref(), Some(first_header));
    let page = stored_page
        .as_ref()
        .expect("the original MCP result is indexed after reopen");
    assert_eq!(&page.reference, reference);
    assert_eq!(page.sensitivity, initial_result.sensitivity());
    assert_eq!(page.offset, (B05_TEXT_BYTES - B05_TAIL_BYTES) as u64);
    assert_eq!(page.next_offset, None);
    assert_eq!(page.text, tail);
    receipt["status"] = json!("same_call_read_verified");
    b05_write_observation(&run_root, &receipt);
}

#[test]
fn unavailable_optional_mcp_does_not_disable_a_builtin_turn() {
    if !fixture_child("unavailable_optional_mcp_does_not_disable_a_builtin_turn") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config(json!([
            {"id": "missing", "command": ["/bin/this-mcp-does-not-exist"]}
        ])),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([(
            "workspace.read",
            json!({"schema_version": 1, "path": "one.txt"}),
        )]),
        ..Default::default()
    };
    let (_, diagnostics) = run(runtime, &mut provider);
    assert!(
        diagnostics.contains("mcp.server_unavailable"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("missing"), "{diagnostics}");
    assert!(
        outcome_texts(&provider).iter().any(
            |(outcome, text)| *outcome == EffectOutcome::Applied && text.contains("first file")
        )
    );
}

#[test]
fn mcp_approval_survives_reopen_and_runs_the_approved_call_once() {
    if !fixture_child("mcp_approval_survives_reopen_and_runs_the_approved_call_once") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config_with_approval(servers(), "interactive"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.project.inspect", json!({}))]),
        ..Default::default()
    };
    let exit = serve_cli(
        runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            attachments: Vec::new(),
            prompt: Some("inspect project files".to_owned()),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,

            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    assert_eq!(provider.requests.len(), 1);
    let paused = serde_json::to_value(runtime.product_view()).unwrap();
    assert_eq!(
        paused["runtime"]["turn"]["pending_approvals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!paused["items"].to_string().contains("calls=1"));
    drop(product);

    let mut product = Product::open_existing(
        fixture.config_with_approval(servers(), "interactive"),
        SessionId::new("mcp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider::default();
    let (exit, diagnostics) = cli_approval::approve(runtime, &mut provider, "", "allow");
    assert_eq!(exit, RunExit::Success, "{diagnostics}");
    assert!(diagnostics.contains("Approval required"), "{diagnostics}");
    assert!(diagnostics.contains("mcp.project.inspect"), "{diagnostics}");
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].0, EffectOutcome::Applied);
    assert!(outcomes[0].1.contains("first file / second file / calls=1"));
}

fn permission_cli(
    runtime: &mut codepursuit::SessionRuntime,
    provider: &mut ScriptedProvider,
    prompt: Option<&str>,
    input: &str,
) -> (RunExit, String) {
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let input_lines = match prompt {
        Some(prompt) => format!("{prompt}\n{input}"),
        None => input.to_owned(),
    };
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(input_lines.into_bytes()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: !input.is_empty(),
            local_config_display: None,
        },
    )
    .unwrap();
    (exit, String::from_utf8(diagnostics).unwrap())
}

#[test]
fn b6_mcp_grant_expires_while_waiting_for_cli_approval() {
    if !fixture_child_n10("b6_mcp_grant_expires_while_waiting_for_cli_approval") {
        return;
    }
    let root = PathBuf::from(std::env::var_os(N10_RUN_ROOT_ENV).unwrap());
    let fixture = Fixture::at(root.join("fixture"));
    let peer = N10HttpsPeer::start(fixture.0.join("methods.jsonl"));
    let _tls = register_mcp_test_tls_root(&peer.endpoint, &peer.certificate_pem).unwrap();
    let now = || {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
    };
    let deadline = now() + Duration::from_secs(2);
    let mut servers = n10_remote_servers(&peer.endpoint);
    servers[0]["egress_expires_at_unix_ms"] = json!(deadline.as_millis() as u64);
    let mut product = Product::open_or_create(
        fixture.config_with_approval(servers, "ask"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.remote.inspect", json!({}))]),
        ..Default::default()
    };
    let (exit, screen) = permission_cli(
        runtime,
        &mut provider,
        Some("Inspect the local HTTPS fixture."),
        "",
    );
    assert_eq!(exit, RunExit::ActionRequired, "{screen}");
    let pending = runtime.product_view();
    let approval = b05_mcp_tool(&pending).unwrap().approval.as_ref().unwrap();
    assert!(approval.decision.is_none());
    let remaining = deadline
        .checked_sub(now())
        .expect("approval must be pending before expiry");
    let discovery = peer.requests();
    assert_eq!(
        discovery
            .iter()
            .map(|q| q["method"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["server/discover", "tools/list"]
    );
    thread::sleep(remaining);
    assert!(now() >= deadline);
    let (exit, screen) = cli_approval::approve(runtime, &mut provider, "", "allow");
    assert_eq!(exit, RunExit::Success, "{screen}");
    assert_eq!(provider.requests.len(), 2);
    let completed = runtime.product_view();
    let resolved = b05_mcp_tool(&completed).unwrap().approval.as_ref().unwrap();
    assert_eq!(resolved.approval_id, approval.approval_id);
    assert_eq!(
        resolved.decision,
        Some(codepursuit_protocol::ApprovalDecision::AllowOnce)
    );
    assert_eq!(peer.requests(), discovery);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0].0, EffectOutcome::Failed);
    assert!(outcomes[0].1.contains("expired"), "{outcomes:?}");
    let receipt = json!({"case":"expired_while_pending","pending_before_deadline_ms":remaining.as_millis() as u64,
        "approval":"AllowOnce","same_approval":true,"methods":["server/discover","tools/list"],
        "tools_call":0,"effect":"Failed","provider_requests":provider.requests.len()});
    b05_write_observation(&root, &receipt);
    println!("B6 {receipt}");
}

#[test]
fn b6_mcp_redirect_never_contacts_the_second_listener_or_replays_the_call() {
    if !fixture_child_n10("b6_mcp_redirect_never_contacts_the_second_listener_or_replays_the_call")
    {
        return;
    }
    let root = PathBuf::from(std::env::var_os(N10_RUN_ROOT_ENV).unwrap());
    let fixture = Fixture::at(root.join("fixture"));
    // A queued TCP connection would already count, even if the TLS handshake later failed.
    let destination = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    destination.set_nonblocking(true).unwrap();
    let port = destination.local_addr().unwrap().port();
    let peer = N10HttpsPeer::start_with_options(fixture.0.join("methods.jsonl"), None, Some(port));
    let _tls = register_mcp_test_tls_root(&peer.endpoint, &peer.certificate_pem).unwrap();
    let config = || fixture.config_with_approval(n10_remote_servers(&peer.endpoint), "ask");
    let mut product =
        Product::open_or_create(config(), ProcessCancellation::default(), |_| {}).unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.remote.inspect", json!({}))]),
        ..Default::default()
    };
    let (exit, screen) = permission_cli(
        runtime,
        &mut provider,
        Some("Inspect the original HTTPS fixture."),
        "",
    );
    assert_eq!(exit, RunExit::ActionRequired, "{screen}");
    assert_eq!(peer.requests().len(), 2);
    let (exit, screen) = cli_approval::approve(runtime, &mut provider, "", "allow");
    assert_eq!(exit, RunExit::ActionRequired, "{screen}");
    assert_eq!(provider.requests.len(), 1);
    let initial = assert_mcp_unknown(&runtime.product_view());
    assert_eq!(
        fs::read_to_string(fixture.0.join("methods.jsonl.redirect")).unwrap(),
        format!("307 https://127.0.0.1:{port}/moved")
    );
    drop(product);
    let mut reopened = Product::open_existing(
        config(),
        SessionId::new("mcp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let restored = assert_mcp_unknown(&reopened.parts_mut().0.product_view());
    assert_eq!(restored, initial);
    let requests = peer.requests();
    let methods = requests
        .iter()
        .map(|q| q["method"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        [
            "server/discover",
            "tools/list",
            "tools/call",
            "server/discover",
            "tools/list"
        ]
    );
    assert_eq!(requests[2]["params"]["name"], "inspect");
    assert_eq!(requests[2]["params"]["arguments"], json!({}));
    assert_eq!(
        destination.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let receipt = json!({"case":"redirect","status":307,"methods":methods,"target_tcp_connections":0,
        "tools_call":1,"state":initial,"reopened":restored,"provider_requests":provider.requests.len()});
    b05_write_observation(&root, &receipt);
    println!("B6 {receipt}");
}

#[test]
fn n24_real_stdio_permission_matches_exact_calls_across_turns_but_not_reopen() {
    if !fixture_child("n24_real_stdio_permission_matches_exact_calls_across_turns_but_not_reopen") {
        return;
    }
    let fixture = Fixture::new();
    let config = || fixture.config_with_approval(servers(), "ask");
    let mut product =
        Product::open_or_create(config(), ProcessCancellation::default(), |_| {}).unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("mcp.project.inspect", json!({})),
            ("mcp.project.inspect", json!({})),
            ("mcp.project.inspect", json!({"mode": "read"})),
        ]),
        ..Default::default()
    };
    assert_eq!(
        permission_cli(runtime, &mut provider, Some("inspect repeatedly"), "").0,
        RunExit::ActionRequired
    );
    assert!(runtime.product_view().permission_rules.is_empty());
    let (exit, diagnostics) = cli_approval::approve(runtime, &mut provider, "", "allow repeat");
    assert_eq!(exit, RunExit::ActionRequired, "{diagnostics}");
    assert_eq!(provider.requests.len(), 3);
    let rules = runtime.product_view().permission_rules;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].lifetime, "current_open_session");
    assert!(rules[0].egress_destinations.is_empty());
    assert!(rules[0].arguments.contains("inspect"));
    // Equivalent server behavior with different normalized arguments still asks.
    assert_eq!(
        runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_approvals
            .len(),
        1
    );
    assert_eq!(
        cli_approval::approve(runtime, &mut provider, "", "allow").0,
        RunExit::Success
    );
    provider.calls.push_back(("mcp.project.inspect", json!({})));
    assert_eq!(
        permission_cli(runtime, &mut provider, Some("inspect in a later Turn"), "").0,
        RunExit::Success
    );
    let view = runtime.product_view();
    let tools = view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            codepursuit::ProductViewContent::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tools.len(), 4);
    let mut approvals = std::collections::HashSet::new();
    let mut calls = std::collections::HashSet::new();
    let mut effects = std::collections::HashSet::new();
    for (index, tool) in tools.iter().enumerate() {
        assert_eq!(tool.state, codepursuit::ToolViewState::Succeeded);
        let approval = tool.approval.as_ref().unwrap();
        assert_eq!(
            approval.decision,
            Some(codepursuit_protocol::ApprovalDecision::AllowOnce)
        );
        assert!(approvals.insert(approval.approval_id.clone()));
        assert!(calls.insert(tool.tool_call_id.clone()));
        assert!(effects.insert(tool.effects[0].effect_id.clone()));
        assert_eq!(
            approval.permission_rule_id.as_deref(),
            (index != 2).then_some("R1")
        );
    }
    assert!(
        outcome_texts(&provider)
            .last()
            .unwrap()
            .1
            .contains("calls=4")
    );
    drop(product);

    let mut reopened = Product::open_existing(
        config(),
        SessionId::new("mcp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = reopened.parts_mut();
    assert!(runtime.product_view().permission_rules.is_empty());
    for item in runtime.product_view().items {
        if let codepursuit::ProductViewContent::Tool(tool) = item.content {
            assert!(tool.approval.unwrap().permission_rule_id.is_none());
        }
    }
    provider.calls.push_back(("mcp.project.inspect", json!({})));
    assert_eq!(
        permission_cli(runtime, &mut provider, Some("inspect after reopen"), "").0,
        RunExit::ActionRequired
    );
}

#[test]
fn n24_cli_lists_and_revokes_rules_while_another_exact_call_is_pending() {
    if !fixture_child("n24_cli_lists_and_revokes_rules_while_another_exact_call_is_pending") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config_with_approval(servers(), "ask"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.project.inspect", json!({}))]),
        ..Default::default()
    };
    assert_eq!(
        permission_cli(runtime, &mut provider, Some("inspect"), "").0,
        RunExit::ActionRequired
    );
    assert_eq!(
        cli_approval::approve(runtime, &mut provider, "", "allow repeat").0,
        RunExit::Success
    );
    provider
        .calls
        .push_back(("mcp.project.inspect", json!({"mode": "read"})));
    assert_eq!(
        permission_cli(runtime, &mut provider, Some("different arguments"), "").0,
        RunExit::ActionRequired
    );
    let request_count = provider.requests.len();
    let (exit, diagnostics) = cli_approval::approve(
        runtime,
        &mut provider,
        "/permissions rules\n/permissions revoke R1\n",
        "allow",
    );
    assert_eq!(exit, RunExit::Success, "{diagnostics}");
    assert!(diagnostics.contains("R1"), "{diagnostics}");
    assert!(diagnostics.contains("inspect"), "{diagnostics}");
    // Listing and revoking are local commands, but each must restore the
    // pending decision prompt before the user can choose the next input.
    assert_eq!(
        diagnostics
            .matches("Approval waiting. Type /approval")
            .count(),
        3,
        "{diagnostics}"
    );
    assert!(runtime.product_view().permission_rules.is_empty());
    // The two local control commands do not become new model requests.
    assert_eq!(provider.requests.len(), request_count + 1);
    provider.calls.push_back(("mcp.project.inspect", json!({})));
    assert_eq!(
        permission_cli(
            runtime,
            &mut provider,
            Some("original arguments after revoke"),
            ""
        )
        .0,
        RunExit::ActionRequired
    );
    assert_eq!(
        cli_approval::approve(runtime, &mut provider, "", "allow repeat").0,
        RunExit::Success
    );
    assert_eq!(runtime.product_view().permission_rules[0].id, "R2");
    let request_count = provider.requests.len();
    let (_, diagnostics) = permission_cli(
        runtime,
        &mut provider,
        None,
        "/permissions rules\n/permissions revoke all\n",
    );
    // Reopened CLI output also renders historical `You >` labels. Inspect
    // only the output after these two local commands, not the history.
    let (_, after_list) = diagnostics
        .split_once("Active exact-call permission rules")
        .unwrap();
    let (after_list, after_revoke) = after_list.split_once("Revoked all").unwrap();
    assert_eq!(after_list.matches("You > ").count(), 1, "{diagnostics}");
    assert_eq!(after_revoke.matches("You > ").count(), 1, "{diagnostics}");
    assert_eq!(provider.requests.len(), request_count);
    assert!(
        runtime.product_view().permission_rules.is_empty(),
        "{diagnostics}"
    );
}

#[test]
fn n24_active_cli_revoke_ack_precedes_actual_mcp_gate_release_and_next_approval() {
    if !fixture_child(
        "n24_active_cli_revoke_ack_precedes_actual_mcp_gate_release_and_next_approval",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let gate_path = fixture.0.join("workspace/permission-gate");
    assert!(
        Command::new("mkfifo")
            .arg(&gate_path)
            .status()
            .unwrap()
            .success()
    );
    // Linux O_RDWR opens the FIFO without waiting for its peer. The real MCP
    // worker can read only after the controller observes the owner's revoke ack.
    let mut gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate_path)
        .unwrap();
    let mut product = Product::open_or_create(
        fixture.config_with_approval(servers(), "ask"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("mcp.project.inspect", json!({"mode": "gate"})),
            ("mcp.project.inspect", json!({"mode": "gate"})),
        ]),
        ..Default::default()
    };
    assert_eq!(
        permission_cli(runtime, &mut provider, Some("two gated calls"), "").0,
        RunExit::ActionRequired
    );
    let (reader, mut writer) = UnixStream::pair().unwrap();
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let controller = thread::spawn(move || {
        writeln!(writer, "/approval").unwrap();
        let mut transcript = String::new();
        let mut answered = false;
        let mut released = false;
        let mut closed = false;
        while let Ok(bytes) = receiver.recv_timeout(Duration::from_secs(5)) {
            transcript.push_str(std::str::from_utf8(&bytes).unwrap());
            if !answered && let Some(code) = cli_approval::approval_code(&transcript) {
                writeln!(writer, "/{code} allow repeat\n/permissions revoke R1").unwrap();
                answered = true;
            }
            if !released && transcript.contains("Revoked permission rule R1") {
                gate.write_all(b"1").unwrap();
                released = true;
            }
            if released && !closed && transcript.matches("Approval required").count() == 2 {
                writer.shutdown(std::net::Shutdown::Write).unwrap();
                closed = true;
            }
        }
        assert!(released && closed, "{transcript}");
        transcript
    });
    let mut diagnostics = FlushedOutput {
        bytes: Vec::new(),
        sender,
    };
    let exit = serve_cli(
        runtime,
        &mut provider,
        BufReader::new(reader),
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
    drop(diagnostics);
    let transcript = controller.join().unwrap();
    assert_eq!(exit, RunExit::ActionRequired, "{transcript}");
    assert!(!transcript.contains("You > "), "{transcript}");
    assert_eq!(
        transcript.matches("Approval required").count(),
        2,
        "{transcript}"
    );
    assert!(runtime.product_view().permission_rules.is_empty());
    assert_eq!(provider.requests.len(), 2);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].0, EffectOutcome::Applied);
    assert!(outcomes[0].1.contains("calls=1"));
    assert_eq!(
        runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_approvals
            .len(),
        1
    );
}

#[test]
fn mcp_catalog_shows_loaded_tools_and_failures_without_starting_a_turn() {
    if !fixture_child("mcp_catalog_shows_loaded_tools_and_failures_without_starting_a_turn") {
        return;
    }
    let fixture = Fixture::new();
    let mut configured_servers = servers();
    configured_servers.as_array_mut().unwrap().push(json!({
        "id": "missing", "command": ["/bin/this-mcp-does-not-exist"]
    }));
    let mut product = Product::open_or_create(
        fixture.config(configured_servers),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider::default();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        &mut provider,
        Cursor::new(b"/mcp\n/exit\n".to_vec()),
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
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert!(diagnostics.contains("mcp.project.inspect"), "{diagnostics}");
    assert!(
        diagnostics.contains("MCP server \"missing\": MCP stdio process terminated"),
        "{diagnostics}"
    );
    assert!(provider.requests.is_empty());
    assert!(runtime.product_view().items.is_empty());
}

#[test]
fn disconnected_stdio_call_after_append_requires_manual_recovery_without_replay() {
    if !fixture_child(
        "disconnected_stdio_call_after_append_requires_manual_recovery_without_replay",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let workspace = fs::File::open(fixture.0.join("workspace")).unwrap();
    let socket = workspace_socket(&workspace, "append.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let log = fixture.0.join("reviews");
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(&log)
        .unwrap();
    // The service accepts duplicates and closes without a receipt only after fsync.
    let service = thread::spawn(move || {
        for connection in listener.incoming() {
            let mut client = connection.unwrap();
            let mut request = Vec::new();
            client.read_to_end(&mut request).unwrap();
            if request.is_empty() {
                break;
            }
            file.write_all(&request).unwrap();
            file.sync_all().unwrap();
        }
    });

    let config = || fixture.config_with_approval(servers(), "ask");
    let mut product =
        Product::open_or_create(config(), ProcessCancellation::default(), |_| {}).unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("mcp.project.inspect", json!({"mode": "disconnect"}))]),
        ..Default::default()
    };
    let (exit, screen) = permission_cli(runtime, &mut provider, Some("Append one review"), "");
    assert_eq!(exit, RunExit::ActionRequired, "{screen}");
    assert!(fs::read(&log).unwrap().is_empty());
    let (exit, screen) = cli_approval::approve(runtime, &mut provider, "", "allow");
    assert_eq!(fs::read(&log).unwrap(), b"review\n");
    assert_eq!(exit, RunExit::ActionRequired, "{screen}");
    assert!(screen.contains("recovery: manual_recovery"), "{screen}");
    assert_eq!(provider.requests.len(), 1);
    assert_mcp_unknown(&runtime.product_view());
    let cursor = runtime.cursor();
    drop(product);

    let mut reopened = Product::open_existing(
        config(),
        SessionId::new("mcp-product-session").unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = reopened.parts_mut();
    assert_eq!(runtime.cursor(), cursor);
    assert_mcp_unknown(&runtime.product_view());
    drop(reopened);
    drop(UnixStream::connect(socket).unwrap());
    service.join().unwrap();
    assert_eq!(fs::read(&log).unwrap(), b"review\n");
}

// Use a short Linux path even when the test runner sets a long TMPDIR.
fn workspace_socket(workspace: &fs::File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{name}", workspace.as_raw_fd()))
}

#[test]
fn confirmed_stdio_rpc_error_keeps_the_turn_usable() {
    if !fixture_child("confirmed_stdio_rpc_error_keeps_the_turn_usable") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config(servers()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("mcp.project.inspect", json!({"mode": "reject"})),
            (
                "workspace.read",
                json!({"schema_version": 1, "path": "one.txt"}),
            ),
        ]),
        ..Default::default()
    };
    run(runtime, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert!(
        outcomes
            .iter()
            .any(|(outcome, text)| *outcome == EffectOutcome::Failed
                && text.contains("Mode rejected")),
        "{outcomes:?}"
    );
    assert!(
        outcomes.iter().any(
            |(outcome, text)| *outcome == EffectOutcome::Applied && text.contains("first file")
        ),
        "{outcomes:?}"
    );
}

#[test]
fn oversized_normalized_mcp_arguments_are_returned_for_same_turn_correction() {
    if !fixture_child("oversized_normalized_mcp_arguments_are_returned_for_same_turn_correction") {
        return;
    }
    let fixture = Fixture::new();
    let mut product = Product::open_or_create(
        fixture.config(servers()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            // Valid Provider arguments; adding the MCP envelope exceeds the intent's 64 KiB bound.
            (
                "mcp.project.inspect",
                json!({"note": "x".repeat(64 * 1024 - 20)}),
            ),
            ("mcp.project.inspect", json!({})),
        ]),
        ..Default::default()
    };
    run(runtime, &mut provider);
    let outcomes = outcome_texts(&provider);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].0, EffectOutcome::Applied);
    assert!(outcomes[0].1.contains("calls=1"));
}

#[test]
fn cancelled_discovery_does_not_start_the_next_mcp_server() {
    if !fixture_child("cancelled_discovery_does_not_start_the_next_mcp_server") {
        return;
    }
    let fixture = Fixture::new();
    let config = fixture.config(json!([
        {"id": "first", "command": ["python3", "server.py"]},
        {"id": "next", "command": ["python3", "server.py"]}
    ]));
    let cancellation = ProcessCancellation::default();
    let mut started = Vec::new();
    let result = Product::open_or_create(config, cancellation.clone(), |server| {
        started.push(server.to_owned());
        cancellation.cancel();
    });
    assert!(matches!(
        result,
        Err(codepursuit::ProductError::StartupCancelled)
    ));
    assert_eq!(started, ["MCP server first"]);
}

#[test]
fn cli_startup_reports_the_server_and_ctrl_c_cancels_before_a_model_turn() {
    let fixture = Fixture::new();
    let config_path = fixture.0.join("config.json");
    fs::write(
        &config_path,
        fixture.config_json(
            json!([
                {"id": "slow", "command": ["python3", "-c", "import time; time.sleep(30)"]},
                {"id": "next", "command": ["python3", "-c", "import time; time.sleep(30)"]}
            ]),
            "interactive",
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["headless", config_path.to_str().unwrap()])
        .env(TEST_KEY, "local-fixture-only")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut diagnostics = BufReader::new(child.stderr.take().unwrap());
    let mut first_line = String::new();
    diagnostics.read_line(&mut first_line).unwrap();
    assert!(
        first_line.contains("loading MCP server slow"),
        "{first_line}"
    );
    let started = Instant::now();
    // Both discoveries run concurrently. Interrupt the owner with both pending.
    let mut second_line = String::new();
    diagnostics.read_line(&mut second_line).unwrap();
    assert!(
        second_line.contains("loading MCP server next"),
        "{second_line}"
    );
    assert!(
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() >= Duration::from_secs(3) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("startup did not respond to Ctrl+C within 3 seconds");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(130));
    let mut remaining = String::new();
    diagnostics.read_to_string(&mut remaining).unwrap();
    assert!(
        remaining.contains("product.startup_cancelled"),
        "{remaining}"
    );
    assert!(
        !remaining.contains("loading MCP server next"),
        "{remaining}"
    );
    // Maintenance can reopen the durable Session without waiting for either MCP server.
    let started = Instant::now();
    let config = ProductConfig::from_json(&fs::read_to_string(config_path).unwrap()).unwrap();
    let runtime = config
        .open_existing_session(config.session_id().clone())
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(runtime.product_view().items.is_empty());
}

struct FlushedOutput {
    bytes: Vec<u8>,
    sender: Sender<Vec<u8>>,
}

impl Write for FlushedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sender.send(std::mem::take(&mut self.bytes)).unwrap();
        Ok(())
    }
}

#[test]
fn headless_interrupt_stops_an_mcp_effect_without_waiting_for_the_server_timeout() {
    if !fixture_child(
        "headless_interrupt_stops_an_mcp_effect_without_waiting_for_the_server_timeout",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let workspace = fs::File::open(fixture.0.join("workspace")).unwrap();
    let dispatched = UnixDatagram::bind(workspace_socket(&workspace, "dispatch.sock")).unwrap();
    dispatched
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut product = Product::open_or_create(
        fixture.config(servers()),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([
            ("mcp.project.inspect", json!({})),
            ("mcp.project.inspect", json!({"mode": "wait"})),
        ]),
        ..Default::default()
    };
    let session_id = SessionId::new("mcp-product-session").unwrap();
    let turn_id = TurnId::new("mcp-interrupt-turn").unwrap();
    let start = encode_command_jsonl(
        session_id.clone(),
        Some(turn_id.clone()),
        runtime.cursor(),
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("mcp-start").unwrap(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: "inspect then wait".to_owned(),
            attachments: Vec::new(),
        },
    )
    .unwrap();
    let (reader, mut writer) = UnixStream::pair().unwrap();
    let (sender, receiver) = mpsc::channel();
    let controller = thread::spawn(move || {
        writer.write_all(start.as_bytes()).unwrap();
        let mut events = Vec::<Value>::new();
        let mut interrupted = false;
        let mut input_closed = false;
        loop {
            let bytes: Vec<u8> = match receiver.recv_timeout(Duration::from_secs(3)) {
                Ok(bytes) => bytes,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(error) => panic!("MCP owner stopped responding: {error}"),
            };
            events.extend(
                std::str::from_utf8(&bytes)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap()),
            );
            if !interrupted
                && events
                    .iter()
                    .filter(|event| event["payload"]["event"]["kind"] == "EffectExecutionStarted")
                    .count()
                    == 2
                && let Some(snapshot) = events.iter().rev().find(|event| {
                    event["kind"] == "snapshot" && event["payload"]["turn"]["state"] == "active"
                })
            {
                // ExecutionStarted is persisted before the first request byte is written.
                let mut signal = [0; 7];
                assert_eq!(dispatched.recv(&mut signal).unwrap(), signal.len());
                assert_eq!(&signal, b"waiting");
                let command = encode_command_jsonl(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    EventSequence(snapshot["cursor"].as_u64().unwrap()),
                    &RuntimeCommand::Interrupt {
                        command_id: CommandId::new("mcp-interrupt").unwrap(),
                        expected_revision: Revision(
                            snapshot["payload"]["revision"].as_u64().unwrap(),
                        ),
                    },
                )
                .unwrap();
                writer.write_all(command.as_bytes()).unwrap();
                interrupted = true;
            }
            if !input_closed
                && events.iter().any(|event| {
                    event["kind"] == "command.ack"
                        && event["payload"]["command_id"] == "mcp-interrupt"
                })
            {
                writer.shutdown(std::net::Shutdown::Write).unwrap();
                input_closed = true;
            }
        }
        assert!(interrupted && input_closed);
        assert!(
            events.iter().any(|event| event["kind"] == "snapshot"
                && event["payload"]["turn"]["state"] == "recovery_required"),
            "{events:?}"
        );
        assert!(
            events.iter().any(
                |event| event["payload"]["event"]["kind"] == "EffectOutcomeRecorded"
                    && event["payload"]["event"]["payload"]["outcome"] == "OutcomeUnknown"
            ),
            "{events:?}"
        );
    });
    let mut output = FlushedOutput {
        bytes: Vec::new(),
        sender,
    };
    let started = Instant::now();
    let result = serve_headless(runtime, &mut provider, BufReader::new(reader), &mut output);
    drop(output);
    controller.join().unwrap();
    result.unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(provider.requests.len(), 2);
}
