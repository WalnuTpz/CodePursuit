//! Regression for a first turn that fits until its final text is saved.
#![cfg(target_os = "linux")]

use codepursuit_core::ReducerEvent;
use codepursuit_protocol::SessionId;
use codepursuit_storage::SqliteRuntimeJournal;
use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const GOAL: &str = "核对日志差额，保留未处理的退款 TX-35";
const FOLLOW_UP: &str = "简短追加";
const READS: usize = 20;
const SUMMARY: &str = "Earlier log entries checked.";
const SHORT: &str = "已读。";
const DONE: &str = "接续已完成";
type Messages = Vec<Value>;

#[test]
fn long_first_turn_auto_compacts_after_reopen() {
    let session = Session::new();
    let first = session.first_turn(&"A".repeat(53_000));
    let (next, requests) = session.run(FOLLOW_UP, reply);
    assert_eq!(requests.len(), 2, "expected one summary and one follow-up");
    check_split(&first, &next, &requests[0], &requests[1], FOLLOW_UP);
    session.check_reopened(&first, FOLLOW_UP);
    session.check_original_evidence(&first);
}

#[test]
fn long_first_turn_manual_compaction_survives_reopen() {
    let session = Session::new();
    let first = session.first_turn(&"A".repeat(53_000));
    let summary = session.compact();
    let compacted = session.inspect();
    assert_eq!(compacted["runtime"]["context_epoch"], 1);
    assert_eq!(compacted["runtime"]["turn"], first["runtime"]["turn"]);

    let (next, requests) = session.run(FOLLOW_UP, reply);
    assert_eq!(requests.len(), 1, "manual summary must be reusable");
    check_split(&first, &next, &summary, &requests[0], FOLLOW_UP);
    session.check_reopened(&first, FOLLOW_UP);
}

#[test]
fn short_answer_allows_short_follow_up_before_manual_compaction() {
    let session = Session::new();
    let first = session.first_turn(SHORT);
    let (next, requests) = session.run(FOLLOW_UP, reply);
    assert_eq!(next["runtime"]["context_epoch"], 0);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].last().unwrap()["content"], FOLLOW_UP);

    let summary = session.compact();
    assert!(summary.iter().any(|m| m["content"] == SHORT));
    assert!(!summary.iter().any(|m| m["content"] == FOLLOW_UP));
    session.check_reopened(&first, FOLLOW_UP);
    session.check_original_evidence(&first);
}

#[test]
fn short_answer_with_large_follow_up_auto_compacts() {
    let session = Session::new();
    let first = session.first_turn(SHORT);
    let prompt = "B".repeat(60_400);
    let (next, requests) = session.run(&prompt, reply);
    assert_eq!(requests.len(), 2);
    check_split(&first, &next, &requests[0], &requests[1], &prompt);
    session.check_reopened(&first, &prompt);
}

#[test]
fn short_history_does_not_block_a_long_turn_or_a_large_pending_input() {
    let long = "A".repeat(53_000);
    let large = "B".repeat(60_400);
    for (answer, prompt) in [(long.as_str(), FOLLOW_UP), (SHORT, large.as_str())] {
        let session = Session::new();
        let (seed, _) = session.run("previous question", reply);
        let first = session.log_turn(answer, seed["items"].as_array().unwrap().len());
        let (next, requests) = session.run(prompt, reply);
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .iter()
                .any(|m| m["content"] == "previous question")
        );
        check_split(&first, &next, &requests[0], &requests[1], prompt);
        session.check_reopened(&first, prompt);
    }
}

#[test]
fn manual_compaction_keeps_the_whole_latest_turn_when_it_fits() {
    let session = Session::new();
    let (seed, _) = session.run("previous question", reply);
    let count = seed["items"].as_array().unwrap().len();
    let first = session.log_turn(SHORT, count);
    let summary = session.compact();
    assert!(summary.iter().any(|m| m["content"] == "previous question"));
    assert!(!summary.iter().any(|m| m["content"] == GOAL));
    let (_, requests) = session.run(FOLLOW_UP, reply);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].iter().any(|m| m["content"] == GOAL));
    check_read_pairs(
        &requests[0],
        &first["items"].as_array().unwrap()[count + 1..=count + READS],
    );
    session.check_reopened(&first, FOLLOW_UP);
}

#[test]
fn seventy_five_turns_keep_the_normal_compaction_path() {
    let session = Session::new();
    let mut prompts = Vec::new();
    let mut compacted_at = None;
    for turn in 1..=75 {
        let prompt: String = (0..100)
            .map(|line| format!("order={turn:02}{line:03} payment=paid difference=0.00\n"))
            .collect();
        let (view, requests) = session.run(&prompt, |_, messages| {
            if is_summary(messages) {
                text(SUMMARY)
            } else {
                text(SHORT)
            }
        });
        let task = requests.last().unwrap();
        assert_eq!(task.last().unwrap()["content"], prompt);
        if requests.len() == 2 {
            assert!(compacted_at.replace(turn).is_none());
            assert!(is_summary(&requests[0]));
            assert!(requests[0].iter().any(|m| m["content"] == prompts[0]));
            assert!(!requests[0].iter().any(|m| m["content"] == prompt));
            assert!(
                task.iter()
                    .any(|m| m["content"] == *prompts.last().unwrap())
            );
            assert!(!task.iter().any(|m| m["content"] == prompts[0]));
            eprintln!("automatic summary on turn {turn}");
        } else {
            assert_eq!(requests.len(), 1);
        }
        assert_eq!(
            view["runtime"]["context_epoch"],
            u64::from(compacted_at.is_some())
        );
        if compacted_at.is_some() {
            assert!(task.iter().any(|m| m["content"] == SUMMARY));
        }
        prompts.push(prompt);
    }
    let reopened = session.inspect();
    assert_eq!(reopened["runtime"]["context_epoch"], 1);
    let items = reopened["items"].as_array().unwrap();
    let mut history = items
        .iter()
        .map(|i| &i["content"])
        .filter(|c| c["kind"] != "context_summary");
    for prompt in prompts {
        assert_eq!(history.next().unwrap()["value"]["text"], prompt);
        assert_eq!(history.next().unwrap()["value"]["text"], SHORT);
    }
    assert!(history.next().is_none());
}

fn check_split(first: &Value, next: &Value, summary: &[Value], task: &[Value], prompt: &str) {
    assert!(is_summary(summary));
    assert!(
        summary
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == GOAL)
    );
    assert!(!summary.iter().any(|m| m["content"] == prompt));
    assert_eq!(task.last().unwrap()["content"], prompt);
    assert_eq!(task.iter().filter(|m| m["content"] == prompt).count(), 1);
    assert!(task.iter().any(|m| m["content"] == SUMMARY));
    let items = first["items"].as_array().unwrap();
    let items = &items[items.len() - (READS + 2)..];
    let answer = &items.last().unwrap()["content"]["value"]["text"];
    assert!(!summary.iter().any(|m| m["content"] == *answer));
    assert_eq!(
        task.iter()
            .filter(|m| m["role"] == "assistant" && m["content"] == *answer)
            .count(),
        1
    );

    // A read and its exact result must be on the same side of the boundary.
    let split = summary.iter().filter(|m| m["role"] == "tool").count();
    assert!((1..READS).contains(&split), "summary covered {split} reads");
    check_read_pairs(summary, &items[1..=split]);
    check_read_pairs(task, &items[split + 1..=READS]);
    let saved = next["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["content"]["kind"] == "context_summary")
        .unwrap();
    assert_eq!(
        saved["content"]["value"]["covered_ledger_entries"],
        items[split + 1]["ledger_index"]
    );
}

fn check_read_pairs(messages: &[Value], reads: &[Value]) {
    let mut wire = messages
        .iter()
        .filter(|m| m["tool_calls"].is_array() || m["role"] == "tool");
    for item in reads {
        let read = &item["content"]["value"];
        let call = wire.next().expect("missing read request");
        let result = wire.next().expect("missing read result");
        assert_eq!(call["role"], "assistant");
        let calls = call["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "workspace_read");
        assert_eq!(calls[0]["id"], read["tool_call_id"]);
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], read["tool_call_id"]);
        let outcome: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
        assert!(
            outcome == read["outcome"],
            "changed result for {}",
            read["tool_call_id"]
        );
    }
    assert!(wire.next().is_none(), "extra read or tool result");
}

struct Session {
    root: tempfile::TempDir,
    peer: TcpListener,
}

impl Session {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let peer = TcpListener::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        let config = json!({
            "schema_version": 2, "database_path": root.path().join("session.db"),
            "workspace_root": workspace, "workspace_id": "local", "session_id": "e1",
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": format!("http://{}", peer.local_addr().unwrap()), "base_path": "/v1",
                "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
                "model": "fixture", "transport_options_fingerprint": "local-test"
            },
            "builtin_policy": "read_only", "approval_policy": "auto", "instruction_policy": "disabled",
            "egress": {"expires_at_unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() + 600_000}
        });
        fs::write(root.path().join("config.json"), config.to_string()).unwrap();
        Self { root, peer }
    }

    fn first_turn(&self, answer: &str) -> Value {
        self.log_turn(answer, 0)
    }

    fn log_turn(&self, answer: &str, previous_items: usize) -> Value {
        let log = format!("{}\n", "X".repeat(10_000));
        let path = self.root.path().join("workspace/billing.log");
        fs::write(&path, &log).unwrap();
        let (first, requests) = self.run(GOAL, |index, _| {
            if index < READS {
                tool(
                    &format!("read-{}", index + 1),
                    "workspace_read",
                    json!({"path":"billing.log"}),
                )
            } else {
                text(answer)
            }
        });
        assert_eq!(requests.len(), READS + 1);
        assert_eq!(first["runtime"]["context_epoch"], 0);
        let items = &first["items"].as_array().unwrap()[previous_items..];
        assert_eq!(items.len(), READS + 2);
        assert_eq!(items[0]["content"]["value"]["text"], GOAL);
        check_read_pairs(&requests[READS], &items[1..=READS]);
        for (n, item) in items[1..=READS].iter().enumerate() {
            let read = &item["content"]["value"];
            assert_eq!(read["turn_id"], first["runtime"]["turn"]["turn_id"]);
            assert_eq!(read["tool_call_id"], format!("read-{}", n + 1));
            assert_eq!(read["operation"], "workspace.read");
            assert_eq!(read["state"], "succeeded");
            let result = &read["outcome"]["payload"]["result"]["content"]["value"];
            assert!(result.as_str().unwrap().ends_with(&log));
        }
        let last = &items.last().unwrap()["content"];
        assert_eq!(last["kind"], "assistant");
        assert!(last["value"]["text"] == answer);
        assert_eq!(
            last["value"]["turn_id"],
            first["runtime"]["turn"]["turn_id"]
        );
        fs::write(path, "replacement log\n").unwrap();
        first
    }

    fn check_reopened(&self, first: &Value, prompt: &str) {
        let reopened = self.inspect();
        let items = reopened["items"].as_array().unwrap();
        let original = first["items"].as_array().unwrap();
        assert!(
            items.starts_with(original),
            "original history changed on reopen"
        );
        assert_eq!(reopened["runtime"]["context_epoch"], 1);
        let turn = &reopened["runtime"]["turn"];
        assert_ne!(turn["turn_id"], first["runtime"]["turn"]["turn_id"]);
        let tail = &items[original.len()..];
        assert_eq!(tail.len(), 3);
        let mut messages = tail
            .iter()
            .map(|i| &i["content"])
            .filter(|c| c["kind"] != "context_summary");
        for (kind, body) in [("user", prompt), ("assistant", DONE)] {
            let message = messages.next().unwrap();
            assert_eq!(message["kind"], kind);
            assert_eq!(message["value"]["turn_id"], turn["turn_id"]);
            assert!(message["value"]["text"] == body);
        }
        assert!(messages.next().is_none());

        let journal = SqliteRuntimeJournal::open_read_only(
            self.root.path().join("session.db"),
            SessionId::new("e1").unwrap(),
        )
        .unwrap();
        let starts: Vec<_> = journal
            .records()
            .iter()
            .flat_map(|r| r.events())
            .filter_map(|event| match event.event() {
                ReducerEvent::ToolEffectExecutionStarted { tool_call_id, .. } => {
                    Some(tool_call_id.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            (1..=READS).map(|n| format!("read-{n}")).collect::<Vec<_>>()
        );
    }

    fn check_original_evidence(&self, first: &Value) {
        // The source file has changed. Look up the first observation and the
        // user request before the second read, then page through the saved text.
        let before = &first["items"][2]["ledger_index"];
        let mut record = String::new();
        let mut source = Value::Null;
        let (_, requests) = self.run("取回首次读取时的日志", |n, messages| {
            if n == 0 {
                return tool("sources", "history_list", json!({"before":before}));
            }
            let result = messages.last().unwrap();
            assert_eq!(result["role"], "tool");
            let effect: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
            let payload = &effect["payload"];
            assert_eq!(payload["outcome"], "Applied", "{effect}");
            let page: Value =
                serde_json::from_str(payload["result"]["content"]["value"].as_str().unwrap())
                    .unwrap();
            if n == 1 {
                source = page["entries"][0].clone();
                assert_eq!(source["tool_call_id"], "read-1");
                assert_eq!(page["entries"][1]["preview"], GOAL);
            } else {
                assert_eq!(page["offset"], record.len());
                record.push_str(page["text"].as_str().unwrap());
                if page["eof"] == true {
                    return text(DONE);
                }
                assert_eq!(page["next_offset"], record.len());
            }
            tool(
                &format!("page-{n}"),
                "history_read",
                json!({
                    "source_id":source["source_id"], "ledger_index":source["ledger_index"],
                    "offset":record.len(), "max_bytes":8192
                }),
            )
        });
        assert_eq!(requests.len(), 4);
        let original: Value = serde_json::from_str(&record).unwrap();
        let stored = &first["items"][1]["content"]["value"]["outcome"]["payload"]["result"];
        assert!(
            original["result"] == *stored,
            "first log observation changed"
        );
    }

    fn cli(&self, verb: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        cmd.current_dir(self.root.path().join("workspace"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.path())
            .env("TMPDIR", self.root.path())
            .arg(verb)
            .arg("--config")
            .arg(self.root.path().join("config.json"));
        cmd
    }

    fn inspect(&self) -> Value {
        let out = self.cli("inspect").args(["--json", "e1"]).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn run(
        &self,
        prompt: &str,
        respond: impl FnMut(usize, &[Value]) -> Value,
    ) -> (Value, Vec<Messages>) {
        let (output, requests) =
            self.drive(self.cli("run").args(["--json", "--", prompt]), respond);
        let view: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(view["runtime"]["turn"]["state"], "committed");
        (view, requests)
    }

    fn compact(&self) -> Messages {
        // Piped stdin would submit /compact as user text. EOF lets the command finish.
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let mut master = File::from(openpt(flags).unwrap());
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = ioctl_tiocgptpeer(&master, flags).unwrap();
        master.write_all(b"/compact\n\x04").unwrap();
        let (output, mut requests) = self.drive(self.cli("resume").arg("e1").stdin(slave), reply);
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            requests.len(),
            1,
            "manual compaction: {}",
            diagnostics
                .lines()
                .filter(|line| line.contains("compact"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let summary = requests.pop().unwrap();
        assert!(is_summary(&summary));
        summary
    }

    fn drive(
        &self,
        cmd: &mut Command,
        mut respond: impl FnMut(usize, &[Value]) -> Value,
    ) -> (Output, Vec<Messages>) {
        thread::scope(|scope| {
            let child = scope.spawn(|| cmd.output().unwrap());
            let mut requests = Vec::new();
            loop {
                match self.peer.accept() {
                    Ok((mut socket, _)) => {
                        let messages = request_messages(&socket);
                        let delta = respond(requests.len(), &messages);
                        requests.push(messages);
                        send(&mut socket, requests.len(), delta);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if child.is_finished() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(3));
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            let output = child.join().unwrap();
            assert!(
                output.status.success(),
                "{} after {} requests: {}",
                output.status,
                requests.len(),
                String::from_utf8_lossy(&output.stderr)
            );
            (output, requests)
        })
    }
}

fn request_messages(socket: &TcpStream) -> Messages {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut length = None;
    for line in reader
        .by_ref()
        .lines()
        .map(Result::unwrap)
        .take_while(|l| !l.is_empty())
    {
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    let mut request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["stream"], true);
    serde_json::from_value(request["messages"].take()).unwrap()
}

fn send(socket: &mut TcpStream, number: usize, delta: Value) {
    let finish = if delta["tool_calls"].is_array() {
        "tool_calls"
    } else {
        "stop"
    };
    let frame = |delta: Value, reason: Value| {
        json!({
            "id": format!("response-{number}"), "model": "fixture",
            "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]
        })
    };
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        frame(delta, Value::Null),
        frame(json!({}), json!(finish))
    );
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

fn is_summary(messages: &[Value]) -> bool {
    messages.last().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains("compact continuation summary")
}

fn reply(_: usize, messages: &[Value]) -> Value {
    text(if is_summary(messages) { SUMMARY } else { DONE })
}

fn text(body: &str) -> Value {
    json!({"role":"assistant", "content":body})
}

fn tool(id: &str, name: &str, args: Value) -> Value {
    json!({"role":"assistant", "tool_calls":[{
        "id":id, "index":0, "type":"function",
        "function":{"name":name, "arguments":args.to_string()}
    }]})
}
