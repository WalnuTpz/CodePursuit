use codepursuit::{
    CurrentProviderRetry, InterfaceEnvelope, RuntimeCommand, RuntimeSnapshot, SnapshotTurnState,
    encode_command_jsonl,
};
use codepursuit_protocol::{CommandId, EventSequence, Revision, SessionId, TurnId};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SESSION: &str = "limit-session";

#[test]
fn insufficient_quota_never_retries_even_with_retry_after() {
    let view = run("insufficient_quota", 1, SnapshotTurnState::Failed);
    let failed = &view["current_attempt"];
    assert_failure(failed, "quota_or_billing");
    assert!(failed.get("retry_at_unix_ms").is_none());
}

#[test]
fn temporary_rate_limit_retries_once_and_keeps_both_attempts() {
    let view = run("rate_limit_exceeded", 1, SnapshotTurnState::Committed);
    let success = &view["current_attempt"];
    assert_eq!(success["outcome"], "completed");
    assert_ne!(
        success["attempt_id"],
        view["previous_provider_retries"][0]["attempt_id"]
    );
    let usage = success["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["source"], "provider_reported");
    assert_eq!(usage[0]["finality"], "final");
    assert_eq!(usage[0]["input_tokens"], 11);
    assert_eq!(usage[0]["output_tokens"], 3);
    assert_eq!(usage[0]["total_tokens"], 14);
}

#[test]
fn interrupt_during_rate_limit_wait_preserves_failure_without_inventing_usage() {
    run("rate_limit_exceeded", 20, SnapshotTurnState::Interrupted);
}

fn assert_failure(attempt: &Value, class: &str) {
    assert_eq!(attempt["outcome"], "failed");
    assert_eq!(attempt["terminal_cause"]["class"], class, "{attempt}");
    assert_eq!(attempt["usage"], json!([]));
}

struct Client(Child);

impl Drop for Client {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn rate_limit_beyond_wait_limit_shows_cause_and_time_in_one_shot_cli() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = fixture(root);
    let mut child = Client(
        Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .current_dir(root)
            .args(["run", "--config", "config.json", "Reply with ready"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut requests = Vec::new();
    let status = serve(
        &mut child,
        &listener,
        &mut requests,
        "rate_limit_exceeded",
        180,
    );
    assert!(!status.success());
    let mut diagnostics = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut diagnostics)
        .unwrap();
    assert_eq!(requests.len(), 1);
    for expected in ["30-second wait limit", "rate_limit", "GMT", "UTC"] {
        assert!(
            diagnostics.contains(expected),
            "{expected} missing from {diagnostics}"
        );
    }
}

fn fixture(root: &Path) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = json!({
        "schema_version": 2, "database_path": root.join("session.db"),
        "workspace_root": root, "session_id": SESSION, "workspace_id": "limit-workspace",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": format!("http://{}", listener.local_addr().unwrap()), "base_path": "/v1",
            "destination_fingerprint": "loopback", "api_revision": "fixture",
            "model": "loopback-model", "transport_options_fingerprint": "loopback"
        },
        "builtin_policy": "read_only", "approval_policy": "deny",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    });
    std::fs::write(root.join("config.json"), config.to_string()).unwrap();
    listener
}

fn serve(
    child: &mut Client,
    listener: &TcpListener,
    requests: &mut Vec<SystemTime>,
    code: &str,
    delay: u64,
) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "client timed out after {} requests",
            requests.len()
        );
        match listener.accept() {
            Ok((socket, _)) => {
                requests.push(SystemTime::now());
                reply(socket, code, delay, requests.len() == 1);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.0.try_wait().unwrap() {
                    return status;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("loopback accept failed: {error}"),
        }
    }
}

fn run(code: &str, delay: u64, expected: SnapshotTurnState) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = fixture(root);
    let mut requests = Vec::new();
    let (state, waiting) = thread::scope(|scope| {
        let mut child = Client(
            Command::new(env!("CARGO_BIN_EXE_codepursuit"))
                .current_dir(root)
                .args(["headless", "config.json"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let input = child.0.stdin.take().unwrap();
        let output = child.0.stdout.take().unwrap();
        let controller =
            scope.spawn(move || drive(input, output, expected == SnapshotTurnState::Interrupted));
        let status = serve(&mut child, &listener, &mut requests, code, delay);
        assert!(status.success(), "{status}");
        controller.join().unwrap()
    });
    let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .current_dir(root)
        .args(["inspect", "--config", "config.json", "--json", SESSION])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let view: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        state, expected,
        "reopened attempt: {}",
        view["current_attempt"]
    );
    assert_eq!(view["runtime"]["turn"]["state"], json!(expected));
    assert!(view["runtime"].get("current_provider_retry").is_none());
    let retried = expected == SnapshotTurnState::Committed;
    assert_eq!(requests.len(), if retried { 2 } else { 1 });
    let failed = if retried {
        let previous = view["previous_provider_retries"].as_array().unwrap();
        assert_eq!(previous.len(), 1);
        &previous[0]
    } else {
        assert!(view.get("previous_provider_retries").is_none());
        &view["current_attempt"]
    };
    if expected == SnapshotTurnState::Failed {
        assert!(waiting.is_none());
    } else {
        let retry = waiting.expect("Headless must expose the wait before retrying");
        assert_failure(failed, "rate_limit");
        assert_eq!(failed["attempt_id"], retry.attempt_id.as_str());
        assert_eq!(failed["terminal_cause"], json!(retry.terminal_cause));
        assert_eq!(failed["retry_at_unix_ms"], retry.retry_at_unix_ms);
        let limit = UNIX_EPOCH
            + Duration::from_millis(failed["retry_not_before_unix_ms"].as_u64().unwrap());
        let planned = UNIX_EPOCH + Duration::from_millis(retry.retry_at_unix_ms);
        assert!(limit >= requests[0] + Duration::from_secs(delay));
        assert!(planned >= limit);
        if retried {
            assert!(
                requests[1] >= planned,
                "second request preceded the advertised retry time"
            );
        } else {
            assert!(
                SystemTime::now() < planned,
                "interrupt did not end the wait early"
            );
        }
    }
    view
}

fn drive(
    mut input: ChildStdin,
    output: ChildStdout,
    interrupt: bool,
) -> (SnapshotTurnState, Option<CurrentProviderRetry>) {
    let turn = TurnId::new("limit-turn").unwrap();
    let send = |input: &mut ChildStdin, cursor, command| {
        let line = encode_command_jsonl(
            SessionId::new(SESSION).unwrap(),
            Some(turn.clone()),
            cursor,
            &command,
        )
        .unwrap();
        input.write_all(line.as_bytes()).unwrap();
    };
    send(
        &mut input,
        EventSequence(0),
        RuntimeCommand::StartTurn {
            command_id: CommandId::new("start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "Reply with ready".to_owned(),
            attachments: vec![],
        },
    );
    let mut waiting = None;
    let mut lines = BufReader::new(output).lines();
    let terminal = loop {
        let line = lines
            .next()
            .expect("Headless closed before the turn settled");
        let event: InterfaceEnvelope = serde_json::from_str(&line.unwrap()).unwrap();
        assert_ne!(event.kind, "problem", "{}", event.payload);
        if event.kind != "snapshot" {
            continue;
        }
        let snapshot: RuntimeSnapshot = serde_json::from_value(event.payload).unwrap();
        let state = snapshot.turn.unwrap().state;
        if waiting.is_none()
            && let Some(retry) = snapshot.current_provider_retry
        {
            assert_eq!(state, SnapshotTurnState::Active);
            waiting = Some(retry);
            if interrupt {
                send(
                    &mut input,
                    event.cursor,
                    RuntimeCommand::Interrupt {
                        command_id: CommandId::new("interrupt").unwrap(),
                        expected_revision: snapshot.revision,
                    },
                );
            }
        }
        if matches!(
            state,
            SnapshotTurnState::Committed
                | SnapshotTurnState::Failed
                | SnapshotTurnState::Interrupted
        ) {
            break state;
        }
    };
    drop(input);
    for line in lines {
        line.unwrap();
    }
    (terminal, waiting)
}

fn reply(mut socket: TcpStream, code: &str, delay: u64, first: bool) {
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut lines = (&mut reader).lines().map(Result::unwrap);
    assert_eq!(lines.next().unwrap(), "POST /v1/chat/completions HTTP/1.1");
    let mut length = None;
    for header in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = header.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    reader.read_exact(&mut vec![0; length.unwrap()]).unwrap();
    let (status, headers, body) = if first {
        (
            "429 Too Many Requests",
            format!("Content-Type: application/json\r\nRetry-After: {delay}"),
            json!({"error": {"code": code, "message": "request declined"}}).to_string(),
        )
    } else {
        let reply = json!({
            "id": "reply", "model": "loopback-model",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "ready"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}
        });
        (
            "200 OK",
            "Content-Type: text/event-stream".to_owned(),
            format!("data: {reply}\n\ndata: [DONE]\n\n"),
        )
    };
    write!(
        socket,
        "HTTP/1.1 {status}\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}
