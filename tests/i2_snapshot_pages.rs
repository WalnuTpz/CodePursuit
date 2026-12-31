//! Reconnect a real Headless client after a history larger than one JSONL frame.
#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use codepursuit::{
    BackgroundTaskSnapshot, INTERFACE_PROTOCOL_V1, InterfaceEnvelope, MAX_INTERFACE_JSONL_BYTES,
    Product, ProductConfig, ProductView, VERIFICATION_RUN_OPERATION,
};
use codepursuit_platform::ProcessCancellation;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const SESSION: &str = "snapshot-pages";
const TASKS: usize = 32;

fn open(config: &str) -> Product {
    Product::open_or_create(
        ProductConfig::from_json(config).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap()
}

fn completed_checks(config: &str) -> (ProductView, Vec<u64>) {
    let mut product = open(config);
    let runtime = product.parts_mut().0;
    let mut provider = scripted_tools::ScriptedProvider::default();
    for i in 1..=TASKS {
        let script = format!("pass #{i:02}{}", "x".repeat(3878));
        provider.calls.push_back((
            VERIFICATION_RUN_OPERATION,
            json!({
                "argv": ["python3", "-B", "-c", script], "timeout_ms": 10_000,
                "filesystem_scope": "workspace", "network_scope": "denied", "background": true
            }),
        ));
        let (_, diagnostics) = scripted_tools::run(runtime, &mut provider);
        assert_eq!(provider.requests.len(), i * 2, "{diagnostics}");
        let tasks = runtime.product_view().background_tasks;
        assert_eq!(tasks.len(), i, "{diagnostics}");
        assert!(
            tasks.iter().all(|task| task.state == "exited"),
            "{diagnostics}"
        );
    }
    let view = runtime.product_view();
    for task in &view.background_tasks {
        let terminal: Value = serde_json::from_str(task.terminal_json.as_ref().unwrap()).unwrap();
        assert_eq!(terminal["exit_code"], 0, "{terminal}");
    }
    eprintln!(
        "completed={} cursor={} provider_requests={}",
        view.background_tasks.len(),
        view.cursor.0,
        provider.requests.len()
    );
    let sequences = runtime
        .records()
        .iter()
        .flat_map(|record| record.events())
        .filter_map(|event| event.durable_event_envelope())
        .map(|event| event.sequence.0)
        .collect();
    (view, sequences)
}

struct Client {
    child: Child,
    output: BufReader<UnixStream>,
    max_bytes: usize,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Client {
    fn connect(root: &Path) -> Self {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .current_dir(root.join("workspace"))
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .arg("headless")
            .arg(root.join("config.json"))
            .args(["--session", SESSION])
            .stdin(Stdio::piped())
            .stdout(OwnedFd::from(writer))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            child,
            output: BufReader::new(reader),
            max_bytes: 0,
        }
    }

    fn send(&mut self, kind: &str, cursor: u64, turn_id: Value, payload: Value) {
        let command = json!({
            "protocol": INTERFACE_PROTOCOL_V1, "kind": kind, "required": true,
            "session_id": SESSION, "turn_id": turn_id, "sequence": null, "cursor": cursor,
            "payload": payload
        });
        writeln!(self.child.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    fn frame(&mut self) -> Option<InterfaceEnvelope> {
        let mut line = String::new();
        let bytes = self
            .output
            .by_ref()
            .take(MAX_INTERFACE_JSONL_BYTES as u64 + 1)
            .read_line(&mut line)
            .unwrap();
        if bytes == 0 {
            return None;
        }
        assert!(line.ends_with('\n') && bytes <= MAX_INTERFACE_JSONL_BYTES);
        self.max_bytes = self.max_bytes.max(bytes);
        let frame: InterfaceEnvelope = serde_json::from_str(&line).unwrap();
        assert_eq!(frame.protocol, INTERFACE_PROTOCOL_V1);
        assert_eq!(frame.session_id.as_str(), SESSION);
        assert!(frame.required);
        Some(frame)
    }

    fn read_tasks(&mut self, snapshot: &InterfaceEnvelope, before: &ProductView) -> usize {
        assert_eq!(snapshot.cursor, before.cursor);
        assert_eq!(snapshot.payload["revision"], before.runtime.revision.0);
        assert!(snapshot.payload.get("background_tasks").is_none());
        let history = &snapshot.payload["background_task_history"];
        assert_eq!(history["total"], TASKS);
        assert_eq!(history["active"], json!([]));
        let mut item = history["item"].clone();
        assert_eq!(item["kind"], "background_tasks");
        assert_eq!(item["start"], 0);
        assert!(!item["snapshot_id"].as_str().unwrap().is_empty());

        let mut tasks = Vec::new();
        let mut reads = 0;
        while tasks.len() < TASKS {
            let mut group = String::new();
            loop {
                reads += 1;
                let command_id = format!("read-{reads}");
                self.send(
                    "command.read_item",
                    snapshot.cursor.0,
                    json!(snapshot.turn_id),
                    json!({
                        "command_id": command_id, "item": item, "offset": group.len(), "limit": 8192
                    }),
                );
                let reply = self.frame().expect("task page");
                assert_eq!(reply.kind, "item.read", "{:?}", reply.payload);
                assert_eq!(reply.cursor, snapshot.cursor);
                assert_eq!(reply.turn_id, snapshot.turn_id);
                assert!(reply.sequence.is_none());
                let page = reply.payload;
                assert_eq!(page["command_id"], command_id);
                assert_eq!(page["item"], item);
                assert_eq!(page["offset"], group.len());
                let content = page["content"].as_str().unwrap();
                assert!((1..=8192).contains(&content.len()));
                group.push_str(content);
                assert!(group.len() <= 16 * 1024);
                assert_eq!(page["next_offset"], group.len());
                if page["done"].as_bool().unwrap() {
                    break;
                }
            }
            let batch: Vec<BackgroundTaskSnapshot> = serde_json::from_str(&group).unwrap();
            assert!(!batch.is_empty());
            tasks.extend(batch);
            item["start"] = json!(tasks.len());
        }
        assert_eq!(tasks.len(), TASKS);
        let bytes = serde_json::to_vec(&tasks).unwrap().len();
        assert!(bytes > MAX_INTERFACE_JSONL_BYTES);
        eprintln!("history tasks={} serialized_bytes={bytes}", tasks.len());
        for (task, original) in tasks.iter().zip(&before.background_tasks) {
            assert_eq!(task.task_id, original.task_id);
            assert_eq!(task.kind, "process");
            assert_eq!(task.state, "exited");
            assert_eq!(task.ready, original.ready);
            assert_eq!(task.program, original.program);
            assert_eq!(task.cwd, original.cwd);
            assert_eq!(task.timeout_ms, original.timeout_ms);
            assert_eq!(task.terminal_json, original.terminal_json);
        }
        reads
    }
}

fn reconnect(root: &Path, cursor: u64, before: &ProductView, expected: &[u64]) -> bool {
    let mut client = Client::connect(root);
    let id = format!("observe-{cursor}");
    client.send(
        "command.observe",
        cursor,
        Value::Null,
        json!({"command_id": id}),
    );
    assert_eq!(client.frame().unwrap().kind, "invocation.disclosure");
    let ack = client.frame().unwrap();
    assert_eq!(ack.kind, "command.ack");
    assert_eq!(ack.payload["command_id"], id);
    let mut events = Vec::new();
    let mut reads = 0;
    while let Some(frame) = client.frame() {
        match frame.kind.as_str() {
            "event.durable" | "event.durable_reference" => {
                assert_eq!(frame.sequence, Some(frame.cursor));
                events.push(frame.cursor.0);
            }
            "snapshot" => {
                reads = client.read_tasks(&frame, before);
                drop(client.child.stdin.take());
                assert!(
                    client.frame().is_none(),
                    "unexpected frame after the last page"
                );
                break;
            }
            other => panic!("unexpected {other}: {:?}", frame.payload),
        }
    }
    let status = client.child.wait().unwrap();
    let mut stderr = String::new();
    client
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    eprintln!(
        "observe cursor={cursor} {status} replayed={} page_reads={reads} max_bytes={} stderr={}",
        events.len(),
        client.max_bytes,
        stderr.trim()
    );
    // Private records share the sequence counter, so public events can have gaps.
    assert_eq!(events, expected);
    status.success() && reads > 1
}

#[test]
fn completed_checks_can_be_read_from_both_reconnect_cursors_without_redispatch() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("workspace")).unwrap();
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    peer.set_nonblocking(true).unwrap();
    let config = json!({
        "schema_version": 2, "database_path": root.join("session.db"),
        "workspace_root": root.join("workspace"), "workspace_id": "local", "session_id": SESSION,
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": format!("http://{}", peer.local_addr().unwrap()), "base_path": "/v1",
            "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
            "model": "fixture", "transport_options_fingerprint": "local-test"
        },
        "builtin_policy": "coding", "approval_policy": "full", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": u64::MAX}
    })
    .to_string();
    fs::write(root.join("config.json"), &config).unwrap();
    let (before, sequences) = completed_checks(&config);
    let latest = before.cursor.0;
    assert_eq!(MAX_INTERFACE_JSONL_BYTES, 128 * 1024);
    let results = [
        reconnect(root, latest, &before, &[]),
        reconnect(root, 0, &before, &sequences),
    ];
    assert_eq!(peer.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    let after = open(&config).parts_mut().0.product_view();
    assert_eq!(before.cursor, after.cursor);
    assert_eq!(before.runtime.revision, after.runtime.revision);
    assert_eq!(before.background_tasks, after.background_tasks);
    eprintln!(
        "reopened cursor={} revision={} tasks={} provider_connections=0",
        after.cursor.0,
        after.runtime.revision.0,
        after.background_tasks.len()
    );
    assert_eq!(results, [true, true]);
}
