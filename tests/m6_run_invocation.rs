//! A refused one-shot request must not publish the preceding turn as its own result.
use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FIRST: &str = "first invocation prompt";
const ANSWER_A: &str = "answer-only-for-A";
const ANSWER_B: &str = "answer-only-for-B";
const ANSWER_C: &str = "answer-only-for-C";
const OVER_LIMIT: usize = 64 * 1024 + 1;
const PARTS: [&str; 5] = [
    "part-0.txt",
    "part-1.txt",
    "part-2.txt",
    "part-3.txt",
    "part-4.txt",
];
const PARTS_PROMPT: &str = "summarize the parts";
const PART_CONTENT: &str = "third-input-attachment-only";
const CONFLICT_INPUT: &str = "private-B-conflict";

#[test]
fn missing_attachment_path_keeps_the_error_and_example_on_one_terminal_screen() {
    let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["run", "--attach"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("run --attach requires a file path"));
    assert!(error.lines().count() < 24);
    assert!(error.lines().all(|line| line.len() <= 80), "{error}");
    assert!(error.contains("codepursuit run --attach README.md"));
    assert!(error.contains("codepursuit run --help"));
}

#[test]
fn pending_question_rejects_new_input_without_returning_the_old_turn() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let listener = provider(root);
    let question = "Choose a colour?";
    let (a, _) = run(
        root,
        &listener,
        &["private-A-question"],
        None,
        Reply::Ask(question),
        1,
    );
    assert_eq!(a.status.code(), Some(4), "{a:?}");
    let view: Value = serde_json::from_slice(&a.stdout).unwrap();
    assert_eq!(
        view["runtime"]["turn"]["pending_interaction"]["question"],
        question
    );

    let b = run_without_dispatch(root, &listener, &["private-B-next"], None);
    let after = inspect(root);
    assert_eq!(after["runtime"], view["runtime"]);
    assert_eq!(after["items"], view["items"]);
    assert_eq!(assert_rejection(&b, 4)["code"], "session.action_required");
}

fn reject_missing_attachment(root: &Path, listener: &TcpListener, input: &str) {
    let output = run_without_dispatch(root, listener, &["--attach", "missing.txt", input], None);
    assert_eq!(
        assert_rejection(&output, 3)["code"],
        "session.attachment_rejected"
    );
}

#[test]
fn full_recovery_capacity_returns_a_rejection_for_the_unreserved_input() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let listener = provider(root);
    for i in 0..codepursuit_storage::MAX_RECOVERED_INPUTS {
        reject_missing_attachment(root, &listener, &format!("private-A-recovery-{i}"));
    }
    let input = "private-B-not-reserved";
    let b = run_without_dispatch(root, &listener, &[input], None);
    assert_eq!(
        assert_rejection(&b, 3)["code"],
        "session.input_recovery_limit"
    );
    assert_private_inputs_absent(&b, &[input]);
}

#[test]
fn revision_conflict_keeps_previous_and_current_recovered_input_private() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let listener = provider(root);
    let previous = "private-A-recovery";
    reject_missing_attachment(root, &listener, previous);
    inject_revision_conflict(root);
    let b = run_without_dispatch(root, &listener, &[CONFLICT_INPUT], None);
    assert_eq!(assert_rejection(&b, 3)["code"], "session.revision_conflict");
    assert_private_inputs_absent(&b, &[previous, CONFLICT_INPUT]);
}

fn assert_private_inputs_absent(output: &Output, inputs: &[&str]) {
    for (name, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        let text = String::from_utf8_lossy(bytes);
        for &input in inputs {
            assert!(!text.contains(input), "{name} leaked {input}");
        }
    }
}

#[test]
fn missing_attachment_between_two_successful_runs() {
    let output = between_successes(
        &["--attach", "missing.txt", "read the attachment"],
        None,
        |_| {},
    );
    let problem = assert_rejection(&output, 3);
    assert_eq!(problem["code"], "session.attachment_rejected");
    assert!(message(&problem).contains("missing.txt"), "{problem}");
}

#[test]
fn invalid_skill_name_rejects_the_prompt_before_dispatch() {
    let output = between_successes(&["/skill ../bogus summarize"], None, |_| {});
    let problem = assert_rejection(&output, 3);
    assert_eq!(problem["code"], "session.skill_rejected");
    assert!(message(&problem).contains("../bogus"), "{problem}");
}

#[test]
fn oversized_text_attachment_is_rejected_before_dispatch() {
    let output = between_successes(
        &["--attach", "large.txt", "read the attachment"],
        None,
        |root| {
            fs::write(root.join("workspace/large.txt"), vec![b'x'; OVER_LIMIT]).unwrap();
        },
    );
    let problem = assert_rejection(&output, 3);
    assert_eq!(problem["code"], "session.attachment_rejected");
    assert!(
        message(&problem).contains("large.txt") && message(&problem).contains("65536"),
        "{problem}"
    );
}

fn write_parts(root: &Path) {
    // Each attachment is valid, but together they exceed the context budget.
    for path in PARTS {
        let mut bytes = PART_CONTENT.as_bytes().to_vec();
        bytes.resize(60_000, b'x');
        fs::write(root.join("workspace").join(path), bytes).unwrap();
    }
}

fn parts_args() -> Vec<&'static str> {
    PARTS
        .into_iter()
        .flat_map(|path| ["--attach", path])
        .chain([PARTS_PROMPT])
        .collect()
}

#[test]
fn oversized_context_with_only_one_prior_turn_cannot_dispatch_compaction() {
    let output = between_successes(&parts_args(), None, write_parts);
    let problem = assert_rejection(&output, 3);
    assert_eq!(problem["code"], "session.compaction_failed");
    assert!(
        message(&problem).contains("no stable older Turn"),
        "{problem}"
    );
}

#[test]
fn oversized_third_input_dispatches_only_compaction_and_preserves_both_turns() {
    let problem = oversized_third_input(Reply::Text("summary-of-A"), 1, |_| {});
    assert_eq!(problem["code"], "session.context_limit");
}

#[test]
fn http_400_during_automatic_compaction_still_counts_as_dispatch() {
    let problem = oversized_third_input(Reply::BadRequest, 1, |_| {});
    assert_eq!(problem["code"], "session.compaction_failed");
    assert!(message(&problem).contains("HTTP 400"), "{problem}");
}

#[test]
fn automatic_compaction_over_the_summary_token_limit_is_not_dispatched() {
    let problem = oversized_third_input(Reply::Text("unexpected-dispatch"), 0, |root| {
        let path = root.join("config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["provider"]["model_limits"] = json!({"fixture": {"input_tokens": 1024}});
        fs::write(path, config.to_string()).unwrap();
    });
    assert_eq!(problem["code"], "session.context_token_limit");
    // Summary requests use the full ceiling. A normal turn would report 922.
    assert!(message(&problem).contains("threshold is 1024"), "{problem}");
}

fn oversized_third_input(
    reply: Reply<'_>,
    expected_calls: usize,
    prepare: impl FnOnce(&Path),
) -> Value {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let listener = provider(root);
    let (a, _) = run(root, &listener, &[FIRST], None, Reply::Text(ANSWER_A), 1);
    let a = successful_view(&a, ANSWER_A);
    let (b, _) = run(
        root,
        &listener,
        &["second invocation prompt"],
        None,
        Reply::Text(ANSWER_B),
        1,
    );
    let b = successful_view(&b, ANSWER_B);
    assert_ne!(
        a["runtime"]["turn"]["turn_id"],
        b["runtime"]["turn"]["turn_id"]
    );
    let before = inspect(root);
    assert_eq!(before["runtime"]["turn"], b["runtime"]["turn"]);
    assert_answer(&before, &a["runtime"]["turn"]["turn_id"], ANSWER_A);
    assert_answer(&before, &b["runtime"]["turn"]["turn_id"], ANSWER_B);

    write_parts(root);
    prepare(root);
    let (output, requests) = run(root, &listener, &parts_args(), None, reply, expected_calls);
    for request in &requests {
        assert!(request.contains("compact continuation summary"));
        assert!(request.contains(FIRST) && request.contains(ANSWER_A));
        for input in PARTS.into_iter().chain([PARTS_PROMPT, PART_CONTENT]) {
            assert!(!request.contains(input), "compaction included {input}");
        }
    }

    // Recording a compaction result may advance the revision without creating a new turn.
    let after = inspect(root);
    assert_eq!(after["runtime"]["turn"], before["runtime"]["turn"]);
    assert_eq!(after["items"], before["items"]);
    assert_rejection_with_dispatch(&output, 3, !requests.is_empty())
}

fn inject_revision_conflict(root: &Path) {
    // Change the revision inside B's acceptance transaction. Its optimistic
    // update fails and rolls back both the ledger entry and the injected change.
    Connection::open(root.join("session.db"))
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER advance_revision AFTER INSERT ON semantic_ledger
                 WHEN EXISTS (SELECT 1 FROM recovered_inputs
                              WHERE session_id = NEW.session_id AND input = '{CONFLICT_INPUT}'
                                AND json_extract(submission_json, '$.state') = 'pending')
                 BEGIN
                   UPDATE runtime_projection SET revision = revision + 1
                   WHERE session_id = NEW.session_id;
                 END;",
        ))
        .unwrap();
}

#[test]
fn revision_conflict_rolls_back_the_new_turn_before_dispatch() {
    let output = between_successes(&[CONFLICT_INPUT], None, inject_revision_conflict);
    let problem = assert_rejection(&output, 3);
    assert_eq!(problem["cause_class"], "conflict");
    assert!(
        message(&problem).to_lowercase().contains("revision"),
        "{problem}"
    );
}

#[test]
fn unconfirmed_input_settlement_reports_unknown_outcome_and_recovery_steps() {
    let output = between_successes(&["stale reservation"], None, |root| {
        // This version change survives the failed submission. The owner cannot
        // save a rejection against the old version during settlement either.
        Connection::open(root.join("session.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER advance_reservation AFTER INSERT ON recovered_inputs
                 WHEN NEW.input = 'stale reservation'
                 BEGIN
                   UPDATE recovered_inputs SET version = NEW.version + 1
                   WHERE session_id = NEW.session_id AND recovery_id = NEW.recovery_id;
                 END;",
            )
            .unwrap();
    });
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let problem = &result["problem"];
    assert_eq!(
        result,
        json!({
            "kind": "run.outcome_unknown", "schema_version": 1, "session_id": "invocation",
            "turn_id": null, "turn_created": null, "provider_dispatched": null,
            "problem": problem,
        })
    );
    assert_eq!(problem["code"], "session.input_outcome_unknown");
    assert_eq!(problem["cause_class"], "recovery");
    assert!(
        message(problem).contains("input version conflict"),
        "{problem}"
    );
    let remediation = problem["remediation"].as_str().unwrap().to_lowercase();
    assert!(
        remediation.contains("inspect") && remediation.contains("recovered input"),
        "{problem}"
    );
}

#[test]
fn positional_prompt_over_64_kib_reports_the_limit() {
    let output = between_successes(&["--", &"x".repeat(OVER_LIMIT)], None, |_| {});
    assert_prompt_limit(&output);
}

#[test]
fn piped_prompt_over_64_kib_reports_the_limit() {
    let output = between_successes(&[], Some(&vec![b'x'; OVER_LIMIT]), |_| {});
    assert_prompt_limit(&output);
}

fn assert_prompt_limit(output: &Output) {
    let problem = assert_rejection(output, 2);
    assert!(message(&problem).contains("64 KiB"), "{problem}");
}

fn message(problem: &Value) -> &str {
    problem["message"].as_str().unwrap()
}

fn assert_rejection(output: &Output, status: i32) -> Value {
    assert_rejection_with_dispatch(output, status, false)
}

fn assert_rejection_with_dispatch(
    output: &Output,
    status: i32,
    provider_dispatched: bool,
) -> Value {
    assert_eq!(output.status.code(), Some(status), "{output:?}");
    let result: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"));
    let session = if status == 2 && result["session_id"].is_null() {
        Value::Null
    } else {
        json!("invocation")
    };
    let problem = &result["problem"];
    assert_eq!(
        result,
        json!({
            "kind": "run.rejected", "schema_version": 1, "session_id": session,
            "turn_id": null, "turn_created": false, "provider_dispatched": provider_dispatched,
            "problem": problem,
        })
    );
    for key in ["code", "message", "cause_class", "remediation"] {
        assert!(
            problem[key].as_str().is_some_and(|s| !s.trim().is_empty()),
            "missing {key}: {problem}"
        );
    }
    problem.clone()
}

fn between_successes(args: &[&str], stdin: Option<&[u8]>, prepare: impl FnOnce(&Path)) -> Output {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let listener = provider(root);
    let (a, _) = run(root, &listener, &[FIRST], None, Reply::Text(ANSWER_A), 1);
    let a = successful_view(&a, ANSWER_A);
    let before = inspect(root);
    assert_eq!(before["runtime"]["turn"], a["runtime"]["turn"]);
    prepare(root);
    let b = run_without_dispatch(root, &listener, args, stdin);
    let after = inspect(root);
    assert_eq!(after["runtime"], before["runtime"]);
    assert_eq!(after["items"], before["items"]);

    let (c, _) = run(
        root,
        &listener,
        &["next invocation prompt"],
        None,
        Reply::Text(ANSWER_C),
        1,
    );
    let c = successful_view(&c, ANSWER_C);
    assert_ne!(
        a["runtime"]["turn"]["turn_id"],
        c["runtime"]["turn"]["turn_id"]
    );
    let history = inspect(root);
    assert_answer(&history, &a["runtime"]["turn"]["turn_id"], ANSWER_A);
    assert_answer(&history, &c["runtime"]["turn"]["turn_id"], ANSWER_C);
    let result = String::from_utf8_lossy(&b.stdout);
    for previous in [
        a["runtime"]["turn"]["turn_id"].as_str().unwrap(),
        a["current_attempt"]["attempt_id"].as_str().unwrap(),
        FIRST,
        ANSWER_A,
    ] {
        assert!(
            !result.contains(previous),
            "rejected run returned {previous}: {result}"
        );
    }
    b
}

enum Reply<'a> {
    Text(&'a str),
    TextAfter(&'a str, &'a dyn Fn()),
    Ask(&'a str),
    BadRequest,
}

fn run_without_dispatch(
    root: &Path,
    listener: &TcpListener,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Output {
    let (output, _) = run(
        root,
        listener,
        args,
        stdin,
        Reply::Text("unexpected-dispatch"),
        0,
    );
    assert!(!output.status.success(), "{output:?}");
    output
}

fn run(
    root: &Path,
    listener: &TcpListener,
    args: &[&str],
    stdin: Option<&[u8]>,
    reply: Reply<'_>,
    expected_calls: usize,
) -> (Output, Vec<String>) {
    let mut command = cli(root, "run");
    command.args(args);
    thread::scope(|scope| {
        let client = scope.spawn(move || {
            if let Some(input) = stdin {
                let mut child = command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child.stdin.take().unwrap().write_all(input).unwrap();
                child.wait_with_output().unwrap()
            } else {
                command.output().unwrap()
            }
        });
        let mut requests = Vec::new();
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    requests.push(respond(socket, &reply));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if client.is_finished() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        }
        let output = client.join().unwrap();
        assert_eq!(requests.len(), expected_calls, "{output:?}");
        (output, requests)
    })
}

fn cli(root: &Path, command: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
    cmd.current_dir(root.join("workspace"))
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", root)
        .env("TMPDIR", root)
        .arg(command)
        .arg("--config")
        .arg(root.join("config.json"))
        .arg("--json");
    cmd
}

fn inspect(root: &Path) -> Value {
    let output = cli(root, "inspect").arg("invocation").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn successful_view(output: &Output, answer: &str) -> Value {
    assert!(output.status.success(), "{output:?}");
    let view: Value = serde_json::from_slice(&output.stdout).unwrap();
    let turn = &view["runtime"]["turn"];
    assert_eq!(turn["state"], "committed");
    assert_answer(&view, &turn["turn_id"], answer);
    view
}

fn assert_answer(view: &Value, turn: &Value, answer: &str) {
    assert!(
        view["items"].as_array().unwrap().iter().any(|item| {
            let content = &item["content"];
            content["kind"] == "assistant"
                && content["value"]["turn_id"] == *turn
                && content["value"]["text"] == answer
        }),
        "missing {answer} for {turn}: {view}"
    );
}

fn provider(root: &Path) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::create_dir(root.join("workspace")).unwrap();
    let config = json!({
        "schema_version": 2, "database_path": root.join("session.db"),
        "workspace_root": root.join("workspace"), "workspace_id": "local", "session_id": "invocation",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": format!("http://{}", listener.local_addr().unwrap()), "base_path": "/v1",
            "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
            "model": "fixture", "transport_options_fingerprint": "local-test"
        },
        "builtin_policy": "read_only", "approval_policy": "deny", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() + 60000}
    });
    fs::write(root.join("config.json"), config.to_string()).unwrap();
    listener
}

fn respond(mut socket: TcpStream, reply: &Reply<'_>) -> String {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut length = None;
    for line in reader
        .by_ref()
        .lines()
        .map(Result::unwrap)
        .take_while(|s| !s.is_empty())
    {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<u64>().unwrap());
        }
    }
    let mut raw = String::new();
    reader
        .take(length.unwrap())
        .read_to_string(&mut raw)
        .unwrap();
    let request: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(request["stream"], true);
    let (id, delta, finish) = match *reply {
        Reply::BadRequest => {
            let body = r#"{"error":{"message":"fixture refused the summary","type":"invalid_request_error"}}"#;
            write!(socket, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            return raw;
        }
        Reply::Text(text) | Reply::TextAfter(text, _) => {
            if let Reply::TextAfter(_, before_reply) = reply {
                before_reply();
            }
            (text, json!({"role":"assistant","content":text}), "stop")
        }
        Reply::Ask(question) => {
            let args = json!({"question":question,"choices":["red","blue"]});
            let delta = json!({"role":"assistant","tool_calls":[{
                "id":"ask-1","index":0,"type":"function",
                "function":{"name":"user_ask","arguments":args.to_string()}
            }]});
            ("question", delta, "tool_calls")
        }
    };
    let frame = |delta: Value, finish: Value| {
        json!({
            "id": id, "model": request["model"],
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
        })
    };
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        frame(delta, Value::Null),
        frame(json!({}), json!(finish))
    );
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    raw
}

#[test]
fn failed_answer_write_after_dispatch_keeps_old_recovered_input_private() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let listener = provider(root);
    reject_missing_attachment(root, &listener, "PRIVATE_A");

    // B's input has already been accepted when the server receives its request.
    let reject_answer = || {
        let db = Connection::open(root.join("session.db")).unwrap();
        assert!(
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM recovered_inputs WHERE input = 'PRIVATE_A')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        );
        db.execute_batch(
            "CREATE TRIGGER fail_answer BEFORE INSERT ON semantic_ledger
             BEGIN SELECT RAISE(ABORT, 'fixture answer insert failed'); END;",
        )
        .unwrap();
    };
    let (b, requests) = run(
        root,
        &listener,
        &["normal B"],
        None,
        Reply::TextAfter(ANSWER_B, &reject_answer),
        1,
    );
    assert!(requests[0].contains("normal B"));
    assert!(b.status.code().is_some_and(|code| code != 0), "{b:?}");
    assert_private_inputs_absent(&b, &["PRIVATE_A"]);
}

#[test]
fn failed_stdin_material_save_rejects_input_before_dispatch() {
    let output = between_successes(
        &["--attach-stdin", "explain the log"],
        Some(b"original material\r\n"),
        |root| {
            Connection::open(root.join("session.db"))
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER fail_stdin_material BEFORE INSERT ON session_input_materials
                     BEGIN SELECT RAISE(ABORT, 'fixture stdin insert failed'); END;",
                )
                .unwrap();
        },
    );
    let problem = assert_rejection(&output, 3);
    assert_eq!(problem["code"], "cli.material_save_failed");
    assert_private_inputs_absent(&output, &["original material"]);
}
