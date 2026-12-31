//! Exercise one-shot CLI shutdown through the public Provider and inspect interfaces.
#![cfg(target_os = "linux")]

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ANSWER: &str = "Background task launched.";
const LIMIT: Duration = Duration::from_secs(15);
const WAIT_FOR_RELEASE: &str = "touch started; while [ ! -f release ]; do sleep 0.05; done";

enum Terminal {
    Exited(i32),
    Cancelled,
    TimedOut,
}

#[test]
fn slow_check_yields_once_and_keeps_its_task_through_exit_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("check.sh"),
        format!("echo launch >> starts\n{WAIT_FOR_RELEASE}\necho finished\nexit 7"),
    )
    .unwrap();
    let peer = provider(root);
    let mut run = start(root);
    let launch = run.request(&peer, root, 1);
    let started = Instant::now();
    launch.call(
        "verification_run",
        &json!({
            "argv":["/bin/sh","check.sh"], "yield_ms":300, "timeout_ms":10_000,
            "filesystem_scope":"workspace", "network_scope":"denied",
            "baseline_files":[{"workspace_id":"local", "path":"check.sh"}]
        }),
    );
    let reply = run.request(&peer, root, 2);
    let id = reply.task_id();
    let initial = reply.result();
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(initial["state"], "running");
    assert_eq!(initial["complete"], false);
    assert_eq!(initial["timeout_ms"], 10_000);
    assert!(initial["exit_code"].is_null());
    assert!(initial.get("conclusion").is_none());
    wait_for("check to block on the gate", || {
        workspace.join("started").exists().then_some(())
    });
    assert_eq!(task(&inspect(root), &id)["state"], "running");
    fs::write(workspace.join("release"), "").unwrap();
    reply.call("process_task_status", &json!({"task_id":id,"wait_ms":5000}));
    let status = run.request(&peer, root, 3);
    assert_eq!(status.result()["exit_code"], 7);
    status.call(
        "process_task_output",
        &json!({"task_id":id,"stream":"stdout","offset":0}),
    );
    let output = run.request(&peer, root, 4);
    assert_eq!(output.result()["bytes"], "finished\n");
    output.respond(json!({"content":ANSWER}), "stop");
    let (view, _) = finish(run, root, 3);
    let terminal = assert_terminal(task(&view, &id), Terminal::Exited(7));
    let file = &terminal["file_versions"][0];
    assert!(file["before"]["read_version"].is_string());
    assert_eq!(file["before"], file["after"]);
    assert_eq!(view["background_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(workspace.join("starts")).unwrap(),
        "launch\n"
    );
}

#[test]
fn ctrl_c_during_initial_wait_preserves_cancellation_and_output_after_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let peer = provider(root);
    let mut run = start(root);
    run.request(&peer, root, 1).call(
        "process_run",
        &json!({
            "argv":["/bin/sh","-c",format!("echo waiting; {WAIT_FOR_RELEASE}")],
            "yield_ms":30_000, "timeout_ms":60_000,
            "filesystem_scope":"workspace", "network_scope":"denied"
        }),
    );
    wait_for("supervised command to start", || {
        workspace.join("started").exists().then_some(())
    });
    let live = inspect(root);
    let pending = &live["background_tasks"][0];
    let id = pending["task_id"].as_str().unwrap();
    assert_eq!(pending["state"], "starting");
    kill_process(Pid::from_child(&run.0), Signal::INT).unwrap();
    let status = wait_for("interrupt during launch", || run.0.try_wait().unwrap());
    let stderr = fs::read_to_string(root.join("stderr")).unwrap();
    assert_eq!(status.code(), Some(130), "{stderr}");
    let reopened = inspect(root);
    let stopped = task(&reopened, id);
    let terminal = assert_terminal(stopped, Terminal::Cancelled);
    assert_eq!(stopped["ready"], true);
    assert_eq!(terminal["stdout_retained_bytes"], "waiting\n".len());
}

#[test]
fn short_process_returns_both_streams_and_nonzero_exit_in_the_first_observation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("workspace")).unwrap();
    let peer = provider(root);
    let mut run = start(root);
    run.request(&peer, root, 1).call(
        "process_run",
        &json!({
            "argv":["/bin/sh","-c","echo early; echo diagnostic >&2; exit 9"],
            "yield_ms":5000, "filesystem_scope":"workspace", "network_scope":"denied"
        }),
    );
    let reply = run.request(&peer, root, 2);
    let id = reply.task_id();
    let result = reply.result();
    assert_eq!(result["state"], "exited");
    assert_eq!(result["complete"], true);
    assert_eq!(result["exit_code"], 9);
    assert_eq!(result["stdout"], "early\n");
    assert_eq!(result["stderr"], "diagnostic\n");
    reply.respond(json!({"content":ANSWER}), "stop");
    let (view, _) = finish(run, root, 0);
    assert_terminal(task(&view, &id), Terminal::Exited(9));
}

#[test]
fn plain_run_reports_the_exit_code_when_a_process_finishes_before_yielding() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("workspace")).unwrap();
    let peer = provider(root);
    let mut run = start_with(root, &mut cli(root, "run"));
    run.request(&peer, root, 1).call(
        "process_run",
        &json!({
            "argv":["/bin/sh","-c","exit 9"],
            "yield_ms":5000, "filesystem_scope":"workspace", "network_scope":"denied"
        }),
    );
    let reply = run.request(&peer, root, 2);
    let id = reply.task_id();
    reply.respond(json!({"content":ANSWER}), "stop");
    let status = wait_for("run to exit", || run.0.try_wait().unwrap());
    let stderr = fs::read_to_string(root.join("stderr")).unwrap();
    assert!(status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!("background task {id} · exit 9")),
        "{stderr}"
    );
}

#[test]
fn terminal_reads_size_and_eof_then_replays_the_combined_stream() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("workspace")).unwrap();
    let peer = provider(root);
    let mut run = start(root);
    run.request(&peer, root, 1).call(
        "process_run",
        &json!({
            "argv":["/bin/sh","-c",
                "read word && echo got-$word && stty size || exit 1; read next && exit 2; echo end >&2; exit 7"],
            "background":true, "tty":true, "timeout_ms":15_000,
            "filesystem_scope":"workspace", "network_scope":"denied"
        }),
    );
    let reply = run.request(&peer, root, 2);
    let id = reply.task_id();
    reply.call(
        "process_task_resize",
        &json!({"task_id":id,"cols":116,"rows":39}),
    );
    let resized = run.request(&peer, root, 3);
    assert_eq!(resized.result()["accepted"], true);
    resized.call(
        "process_task_write",
        &json!({"task_id":id,"chars":"apple\n\u{4}"}),
    );
    let written = run.request(&peer, root, 4);
    assert_eq!(written.result()["bytes_written"], 7);
    written.call("process_task_status", &json!({"task_id":id,"wait_ms":5000}));
    let status = run.request(&peer, root, 5);
    assert_eq!(status.result()["exit_code"], 7);
    status.call(
        "process_task_output",
        &json!({"task_id":id,"stream":"stdout"}),
    );
    let replay = run.request(&peer, root, 6);
    let page = replay.result();
    assert_eq!(page["offset"], 0);
    assert_eq!(page["output_mode"], "combined_terminal");
    let text = page["bytes"].as_str().unwrap().replace("\r\n", "\n");
    assert!(text.ends_with("got-apple\n39 116\nend\n"), "{text:?}");
    replay.respond(json!({"content":ANSWER}), "stop");
    let (view, _) = finish(run, root, 0);
    assert_terminal(task(&view, &id), Terminal::Exited(7));
}

#[test]
fn final_answer_waits_for_the_six_second_check_and_reports_exit_seven() {
    check(Case::Failure, 3, Terminal::Exited(7));
}

#[test]
fn slow_success_finishes_after_the_answer() {
    check(Case::Success, 0, Terminal::Exited(0));
}

#[test]
fn successful_rerun_of_the_same_check_in_one_turn_supersedes_failure() {
    check(Case::Rerun, 0, Terminal::Exited(0));
}

#[test]
fn ctrl_c_during_the_wait_cancels_the_check_and_preserves_the_answer() {
    check(Case::Interrupt, 130, Terminal::Cancelled);
}

#[test]
fn ctrl_c_stop_requested_write_failure_reports_storage_error_and_cancelled_task() {
    check(Case::StopWriteFailure, 3, Terminal::Cancelled);
}

#[test]
fn automatic_cleanup_stop_write_failure_preserves_final_json() {
    check(Case::CleanupWriteFailure, 3, Terminal::Cancelled);
}

#[test]
fn background_verification_deadline_reports_timed_out_without_exit_code() {
    check(Case::Timeout, 3, Terminal::TimedOut);
}

#[test]
fn tty_one_shot_wait_does_not_submit_a_second_request() {
    use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("check.sh"),
        format!("{WAIT_FOR_RELEASE}\nsleep 1; exit 7"),
    )
    .unwrap();
    let peer = provider(root);
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let mut master = File::from(openpt(flags).unwrap());
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let slave = ioctl_tiocgptpeer(&master, flags).unwrap();
    let mut run = start_with(root, cli(root, "run").stdin(slave));
    run.request(&peer, root, 1)
        .call("verification_run", &background_command(30_000));
    let reply = run.request(&peer, root, 2);
    let id = reply.task_id();
    reply.respond(json!({"content": ANSWER}), "stop");
    wait_for("verification wait notice", || {
        fs::read_to_string(root.join("stderr"))
            .unwrap()
            .contains("Waiting for background verification")
            .then_some(())
    });
    let committed = wait_for_answer(root, &id);
    writeln!(master, "Please start a second task.").unwrap();
    fs::write(workspace.join("release"), "").unwrap();

    // Answer an unexpected request so the CLI can still reap the original check.
    let mut extra = None;
    let status = wait_for("one-shot run to exit", || {
        match peer.accept() {
            Ok((socket, _)) => {
                let request = Request::read(socket, 3);
                let messages = request.body["messages"].as_array().unwrap();
                extra = Some(messages.last().unwrap().clone());
                request.respond(json!({"content": "Unexpected second answer."}), "stop");
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}"),
        }
        run.0.try_wait().unwrap()
    });
    let stdout = fs::read_to_string(root.join("stdout")).unwrap();
    let stderr = fs::read_to_string(root.join("stderr")).unwrap();
    let reopened = inspect(root);
    assert!(
        extra.is_none(),
        "unexpected Provider request {extra:?} with {status} and stdout {stdout}"
    );
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert_eq!(stdout.trim(), ANSWER);
    assert_eq!(
        reopened["runtime"]["turn"]["turn_id"],
        committed["runtime"]["turn"]["turn_id"]
    );
    assert_eq!(reopened["runtime"]["turn"]["state"], "committed");
    assert_terminal(task(&reopened, &id), Terminal::Exited(7));
}

#[test]
fn verification_without_a_deadline_returns_action_required() {
    check(Case::NoDeadline, 4, Terminal::Cancelled);
}

#[test]
fn ready_process_is_stopped_on_exit_without_waiting_for_its_deadline() {
    check(Case::Service, 0, Terminal::Cancelled);
}

#[test]
fn external_edit_without_a_baseline_leaves_the_current_file_unverified() {
    let root = numbers_workspace();
    let peer = provider(root.path());
    let comparison = check_numbers(root.path(), &peer, Input::Undeclared);
    assert_eq!(comparison["status"], "no_baseline");
}

#[test]
fn external_edit_needs_a_new_check_of_the_repaired_version() {
    let workspace = numbers_workspace();
    let root = workspace.path();
    let peer = provider(root);
    let old = check_numbers(root, &peer, Input::Declared);
    let old = &old["files"][0];
    assert_eq!(old["before_vs_after"], "different");
    // A match with the end of the check alone would accept the broken file.
    assert_eq!(old["current_vs_after"], "same");

    fs::write(root.join("workspace/numbers"), "1 4\n").unwrap();
    let comparison = document(root, "changes", &["--check-files"]);
    let repaired = &comparison["comparison"]["files"][0];
    assert_ne!(repaired["current"], old["current"]);
    assert_eq!(repaired["current_vs_after"], "different");
    let rerun = check_numbers(root, &peer, Input::Repaired);
    let rerun = &rerun["files"][0];
    assert_eq!(rerun["before_vs_after"], "same");
    assert_eq!(rerun["current_vs_after"], "same");
    assert_eq!(rerun["current"], repaired["current"]);
}

fn numbers_workspace() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("numbers"), "2 3\n").unwrap();
    fs::write(
        workspace.join("check.sh"),
        r#"set -eu
read a b < numbers
echo "$a $b" > observed
touch loaded
while [ ! -e release ]; do sleep 0.02; done
test "$((a+b))" -eq 5
"#,
    )
    .unwrap();
    for args in [["init", "--quiet"], ["add", "numbers"]] {
        let output = Command::new("git")
            .env_clear()
            .env("HOME", root.path())
            .current_dir(&workspace)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    root
}

#[derive(PartialEq, Eq)]
enum Input {
    Undeclared,
    Declared,
    Repaired,
}

fn check_numbers(root: &Path, peer: &TcpListener, input: Input) -> Value {
    let workspace = root.join("workspace");
    let mut launch = background_command(30_000);
    if input != Input::Undeclared {
        launch["baseline_files"] = json!([{"workspace_id": "local", "path": "numbers"}]);
    }
    let (n, expected) = if input == Input::Repaired {
        fs::remove_file(workspace.join("loaded")).unwrap();
        fs::remove_file(workspace.join("release")).unwrap();
        (3, "1 4\n")
    } else {
        (1, "2 3\n")
    };
    let mut run = start(root);
    run.request(peer, root, n).call("verification_run", &launch);
    let reply = run.request(peer, root, n + 1);
    let id = reply.task_id();
    wait_for("check to read numbers", || {
        workspace.join("loaded").exists().then_some(())
    });
    assert_eq!(
        fs::read_to_string(workspace.join("observed")).unwrap(),
        expected
    );
    reply.respond(json!({"content": ANSWER}), "stop");
    wait_for_answer(root, &id);
    if input != Input::Repaired {
        fs::write(workspace.join("numbers"), "2 4\n").unwrap();
    }
    fs::write(workspace.join("release"), "").unwrap();
    let (view, stderr) = finish(run, root, 0);
    let terminal = assert_terminal(task(&view, &id), Terminal::Exited(0));
    assert!(
        stderr.contains("exit status only") && stderr.contains("exit 0"),
        "{stderr}"
    );

    let changes = document(root, "changes", &[]);
    let record = changes["verifications"].as_array().unwrap().last().unwrap();
    assert_eq!(record["turn_id"], view["runtime"]["turn"]["turn_id"]);
    assert_eq!(record["background"]["task_id"], id);
    assert_eq!(record["exit_code"], 0);
    assert!(terminal["elapsed_ms"].is_u64());
    assert_eq!(record["elapsed_ms"], terminal["elapsed_ms"]);
    assert_eq!(record["conclusion"], "passed");
    let mut checked = document(root, "changes", &["--check-files"]);
    assert_eq!(checked["verification"], *record);
    let comparison = checked["comparison"].take();
    if input == Input::Undeclared {
        assert!(stderr.contains("No file versions recorded"), "{stderr}");
        assert!(terminal.get("file_versions").is_none());
        assert!(record.get("file_baseline").is_none());
        return comparison;
    }
    if input == Input::Declared {
        assert!(
            stderr.contains("numbers in local changed during this check"),
            "{stderr}"
        );
    }
    let file = &record["file_baseline"]["files"][0];
    assert_eq!(file["path"], "numbers");
    let versions = &terminal["file_versions"][0];
    for stage in ["before", "after"] {
        assert!(file[stage]["read_version"].is_string());
        assert_eq!(file[stage], versions[stage]);
    }
    assert_eq!(file["before"] == file["after"], input == Input::Repaired);
    assert_eq!(comparison["status"], "compared");
    let current = &comparison["files"][0];
    assert_eq!(current["path"], "numbers");
    assert_eq!(current["current"], file["after"]);
    comparison
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Failure,
    Success,
    Rerun,
    Interrupt,
    StopWriteFailure,
    CleanupWriteFailure,
    Timeout,
    NoDeadline,
    Service,
}

fn check(case: Case, expected_status: i32, expected_terminal: Terminal) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let script = match case {
        Case::Failure => "touch started && sleep 6 && exit 7",
        Case::Rerun => {
            &format!("if [ ! -f failed ]; then touch failed && exit 7; fi\n{WAIT_FOR_RELEASE}")
        }
        _ => WAIT_FOR_RELEASE,
    };
    fs::write(workspace.join("check.sh"), script).unwrap();
    let peer = provider(root.path());
    let mut run = start(root.path());
    let timeout_ms = match case {
        Case::NoDeadline | Case::CleanupWriteFailure => 0,
        Case::Timeout => 3_000,
        _ => 30_000,
    };
    let name = if case == Case::Service {
        "process_run"
    } else {
        "verification_run"
    };
    let launch = background_command(timeout_ms);
    let mut request = |n| run.request(&peer, root.path(), n);
    request(1).call(name, &launch);
    let mut reply = request(2);
    let first = reply.task_id();
    let id = if case == Case::Rerun {
        reply.call(
            "process_task_status",
            &json!({"task_id": first, "wait_ms": 5000}),
        );
        let status_request = request(3);
        let status = status_request.result();
        assert_eq!(status["task_id"], first);
        assert_eq!(status["state"], "exited");
        assert_eq!(status["exit_code"], 7);
        status_request.call(name, &launch);
        reply = request(4);
        let second = reply.task_id();
        assert_ne!(second, first);
        second
    } else {
        first.clone()
    };
    wait_for("script startup", || {
        workspace.join("started").exists().then_some(())
    });
    // Hold the final Provider response until the shutdown fault is armed.
    let mut fault = (case == Case::CleanupWriteFailure).then(|| fail_stop_requested(root.path()));
    reply.respond(json!({"content": ANSWER}), "stop");
    drop(peer);

    // Observe the durable answer before releasing or interrupting the live check.
    if matches!(
        case,
        Case::Success | Case::Rerun | Case::Interrupt | Case::StopWriteFailure | Case::Timeout
    ) {
        wait_for_answer(root.path(), &id);
    }
    if case == Case::StopWriteFailure {
        fault = Some(fail_stop_requested(root.path()));
    }
    match case {
        Case::Interrupt | Case::StopWriteFailure => {
            kill_process(Pid::from_child(&run.0), Signal::INT).unwrap()
        }
        Case::Success | Case::Rerun => fs::write(workspace.join("release"), "").unwrap(),
        _ => {}
    }
    if let Some(db) = fault {
        wait_for_cancelled_task(db, &id);
    }

    let (view, stderr) = finish(run, root.path(), expected_status);
    if case == Case::StopWriteFailure {
        assert!(
            stderr.lines().any(|line| {
                serde_json::from_str::<Value>(line)
                    .is_ok_and(|problem| problem["code"] == "session.storage_error")
            }),
            "{stderr}"
        );
    }
    if case == Case::Timeout {
        assert!(stderr.contains("state=timed_out"), "{stderr}");
    }
    let latest = task(&view, &id);
    assert_eq!(latest["ready"], true);
    assert_eq!(latest["timeout_ms"], timeout_ms);
    let terminal = assert_terminal(latest, expected_terminal);
    if case == Case::Failure {
        assert!(
            terminal["elapsed_ms"].as_u64().is_some_and(|ms| ms >= 6000),
            "{terminal}"
        );
    }
    if case == Case::Rerun {
        assert_terminal(task(&view, &first), Terminal::Exited(7));
    }
}

fn fail_stop_requested(root: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(root.join("session.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_stop_requested BEFORE UPDATE OF state ON background_process_tasks
         WHEN NEW.state = 'stop_requested'
         BEGIN SELECT RAISE(ABORT, 'injected stop_requested failure'); END;",
    )
    .unwrap();
    db
}

fn wait_for_cancelled_task(db: rusqlite::Connection, id: &str) {
    // Distinguish failure to stop the child from a CLI stuck after durable cancellation.
    wait_for("cancelled task after stop_requested failed", || {
        let state: String = db
            .query_row(
                "SELECT state FROM background_process_tasks WHERE task_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        (state == "cancelled").then_some(())
    });
    db.execute_batch("DROP TRIGGER fail_stop_requested")
        .unwrap();
}

fn background_command(timeout_ms: u64) -> Value {
    json!({
        "argv": ["/bin/sh", "check.sh"], "background": true, "timeout_ms": timeout_ms,
        "filesystem_scope": "workspace", "network_scope": "denied"
    })
}

fn wait_for_answer(root: &Path, id: &str) -> Value {
    let committed = wait_for("committed answer", || {
        let view = inspect(root);
        (view["runtime"]["turn"]["state"] == "committed").then_some(view)
    });
    assert_eq!(task(&committed, id)["state"], "running");
    committed
}

fn finish(mut run: Run, root: &Path, expected_status: i32) -> (Value, String) {
    let status = wait_for("run to exit", || run.0.try_wait().unwrap());
    let stdout = fs::read_to_string(root.join("stdout")).unwrap();
    let stderr = fs::read_to_string(root.join("stderr")).unwrap();
    let live: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{status}, stdout {stdout:?}: {e}\n{stderr}"));
    let reopened = inspect(root);
    assert_eq!(
        status.code(),
        Some(expected_status),
        "{stderr}\nrun {:?}\ninspect {:?}",
        live["background_tasks"],
        reopened["background_tasks"]
    );
    assert_eq!(
        live["runtime"]["turn"]["turn_id"],
        reopened["runtime"]["turn"]["turn_id"]
    );
    for view in [&live, &reopened] {
        let turn = &view["runtime"]["turn"];
        assert_eq!(turn["state"], "committed");
        assert!(view["items"].as_array().unwrap().iter().any(|item| {
            let content = &item["content"];
            content["kind"] == "assistant"
                && content["value"]["turn_id"] == turn["turn_id"]
                && content["value"]["text"] == ANSWER
        }));
    }
    for entry in live["background_tasks"].as_array().unwrap() {
        assert_eq!(entry, task(&reopened, entry["task_id"].as_str().unwrap()));
    }
    (live, stderr)
}

fn task<'a>(view: &'a Value, id: &str) -> &'a Value {
    view["background_tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["task_id"] == id)
        .unwrap_or_else(|| panic!("missing task {id} in {view}"))
}

fn assert_terminal(task: &Value, expected: Terminal) -> Value {
    let (state, exit_code) = match expected {
        Terminal::Exited(code) => ("exited", Some(code)),
        Terminal::Cancelled => ("cancelled", None),
        Terminal::TimedOut => ("timed_out", None),
    };
    assert_eq!(task["state"], state, "{task}");
    let terminal: Value = serde_json::from_str(task["terminal_json"].as_str().unwrap()).unwrap();
    assert_eq!(terminal["state"], state);
    assert_eq!(terminal["exit_code"], json!(exit_code));
    terminal
}

fn provider(root: &Path) -> TcpListener {
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    peer.set_nonblocking(true).unwrap();
    let config = json!({
        "schema_version": 2, "database_path": root.join("session.db"),
        "workspace_root": root.join("workspace"), "workspace_id": "local", "session_id": "verification",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": format!("http://{}", peer.local_addr().unwrap()), "base_path": "/v1",
            "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
            "model": "fixture", "transport_options_fingerprint": "local-test"
        },
        "builtin_policy": "coding", "approval_policy": "full", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() + 60000}
    });
    fs::write(root.join("config.json"), config.to_string()).unwrap();
    peer
}

fn start(root: &Path) -> Run {
    start_with(root, cli(root, "run").arg("--json"))
}

fn start_with(root: &Path, cmd: &mut Command) -> Run {
    Run(cmd
        .args(["--", "Start the background task."])
        .stdout(File::create(root.join("stdout")).unwrap())
        .stderr(File::create(root.join("stderr")).unwrap())
        .spawn()
        .unwrap())
}

fn cli(root: &Path, command: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
    cmd.current_dir(root.join("workspace"))
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", root)
        .env("TMPDIR", root)
        .stdin(Stdio::null())
        .arg(command)
        .arg("--config")
        .arg(root.join("config.json"));
    cmd
}

fn inspect(root: &Path) -> Value {
    document(root, "inspect", &[])
}

fn document(root: &Path, command: &str, flags: &[&str]) -> Value {
    let output = cli(root, command)
        .arg("--json")
        .args(flags)
        .arg("verification")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

struct Run(Child);

impl Drop for Run {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl Run {
    fn request(&mut self, peer: &TcpListener, root: &Path, n: u32) -> Request {
        let socket = wait_for("Provider request", || match peer.accept() {
            Ok((socket, _)) => Some(socket),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = self.0.try_wait().unwrap() {
                    panic!(
                        "run exited {status} before request {n}: {}",
                        fs::read_to_string(root.join("stderr")).unwrap()
                    );
                }
                None
            }
            Err(e) => panic!("{e}"),
        });
        Request::read(socket, n)
    }
}

struct Request {
    socket: TcpStream,
    body: Value,
    n: u32,
}

impl Request {
    fn read(socket: TcpStream, n: u32) -> Self {
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        let mut reader = BufReader::new(socket);
        let mut length = None;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                length = Some(v.trim().parse::<u64>().unwrap());
            }
        }
        let body: Value = serde_json::from_reader(reader.by_ref().take(length.unwrap())).unwrap();
        assert_eq!(body["stream"], true);
        Request {
            socket: reader.into_inner(),
            body,
            n,
        }
    }

    fn task_id(&self) -> String {
        let launch = self.result();
        assert_eq!(launch["ready"], true, "{launch}");
        launch["task_id"].as_str().unwrap().to_owned()
    }

    fn result(&self) -> Value {
        let message = self.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap();
        let effect: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(effect["payload"]["outcome"], "Applied", "{effect}");
        serde_json::from_str(
            effect["payload"]["result"]["content"]["value"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }

    fn call(self, name: &str, args: &Value) {
        assert!(
            self.body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        );
        let id = format!("call-{}", self.n);
        self.respond(
            json!({"tool_calls": [{
                "id": id, "type": "function", "index": 0,
                "function": {"name": name, "arguments": args.to_string()}
            }]}),
            "tool_calls",
        );
    }

    fn respond(mut self, mut delta: Value, reason: &str) {
        delta["role"] = json!("assistant");
        let frame = |delta: Value, finish: Value| {
            json!({
                "id": format!("response-{}", self.n), "model": self.body["model"],
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
            })
        };
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            frame(delta, Value::Null),
            frame(json!({}), json!(reason))
        );
        write!(self.socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }
}
