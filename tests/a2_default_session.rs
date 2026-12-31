//! Exercise the real startup paths against one local, counted Chat Completions endpoint.
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_codepursuit");

#[test]
fn first_new_then_exit_leaves_one_default_session_for_doctor_and_run() {
    let project = Project::create();
    let original = fs::read(&project.config).unwrap();
    let before = project.doctor("session.open", "warning");
    assert!(before.contains("will create"), "{before}");
    assert!(!project.database.exists());

    let startup = project.new_cli();
    let catalog = project.sessions();
    assert_eq!(catalog["configured_session_id"], "trial");
    assert_eq!(catalog["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["sessions"][0]["session_id"], "trial", "{startup}");
    assert_eq!(catalog["sessions"][0]["revision"], 0);
    assert_eq!(
        next_command(&startup),
        [
            "codepursuit",
            "run",
            "--config",
            project.config.to_str().unwrap()
        ]
    );
    project.doctor("session.open", "pass");
    assert_eq!(project.sessions(), catalog);
    project.run_default();
    assert_eq!(fs::read(&project.config).unwrap(), original);
}

#[test]
fn first_run_and_headless_keep_the_default_when_new_adds_a_session() {
    for first in ["run", "headless"] {
        let project = Project::create();
        if first == "run" {
            project.run_default();
        } else {
            project.invoke(&["headless"], 0, 0);
        }
        let startup = project.new_cli();
        let catalog = project.sessions();
        let sessions = catalog["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        let other = sessions
            .iter()
            .find(|s| s["session_id"] != "trial")
            .unwrap();
        assert_eq!(
            next_command(&startup),
            [
                "codepursuit",
                "resume",
                "--config",
                project.config.to_str().unwrap(),
                other["session_id"].as_str().unwrap()
            ]
        );
        project.doctor("session.open", "pass");
        project.run_default();
    }
}

#[test]
fn deleting_the_last_session_does_not_make_the_database_new_again() {
    let project = Project::create();
    project.invoke(&["headless"], 0, 0);
    let preview = project.json(&["sessions", "delete", "--preview", "trial"]);
    let token = preview["scope_token"].as_str().unwrap();
    let applied = project.json(&[
        "sessions",
        "delete",
        "--apply",
        "--confirm-scope",
        token,
        "trial",
    ]);
    assert_eq!(applied["configured_default_deleted"], true);
    assert_eq!(project.sessions()["sessions"], json!([]));
    project.assert_unavailable("Session trial does not exist");
    project.new_cli();
    let remaining = project.sessions();
    assert_eq!(remaining["sessions"].as_array().unwrap().len(), 1);
    assert_ne!(remaining["sessions"][0]["session_id"], "trial");
    project.assert_unavailable("Session trial does not exist");
    assert_eq!(project.sessions(), remaining);
}

#[test]
fn replaced_workspace_is_reported_and_the_request_is_not_sent() {
    let project = Project::create();
    project.invoke(&["headless"], 0, 0);
    let workspace = project.root.path().join("workspace");
    fs::rename(&workspace, project.root.path().join("original")).unwrap();
    fs::create_dir(workspace).unwrap();
    project.doctor("session.workspace_root", "fail");
    let refused = project.invoke(&["run", "--json", "test"], 3, 0);
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(
        error.contains("Workspace root identity does not match"),
        "{error}"
    );
    assert_eq!(project.sessions()["sessions"][0]["revision"], 0);
}

#[test]
fn changed_provider_target_does_not_start_a_different_session() {
    let project = Project::create();
    project.invoke(&["headless"], 0, 0);
    let before = project.sessions();
    let mut config: Value = serde_json::from_slice(&fs::read(&project.config).unwrap()).unwrap();
    config["provider"]["base_path"] = json!("/v2");
    fs::write(&project.config, config.to_string()).unwrap();
    project.doctor("session.provider_target", "fail");
    let refused = project.invoke(&["run", "--json", "test"], 3, 0);
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(
        error.contains("Session descriptor is already bound"),
        "{error}"
    );
    assert_eq!(project.sessions(), before);
}

#[test]
fn a_corrupt_database_is_never_reinitialized() {
    let project = Project::create();
    let broken = b"broken database!".repeat(300);
    fs::write(&project.database, &broken).unwrap();
    project.assert_unavailable("file is not a database");
    project.invoke(&["new", "--cli"], 3, 0);
    assert_eq!(fs::read(&project.database).unwrap(), broken);
}

fn next_command(startup: &str) -> Vec<String> {
    let line = startup
        .lines()
        .find(|line| line.starts_with("New Session:"))
        .unwrap();
    shlex::split(line.split('`').nth(1).unwrap()).unwrap()
}

struct Project {
    root: TempDir,
    config: PathBuf,
    database: PathBuf,
    endpoint: TcpListener,
}

impl Project {
    fn create() -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("project's config.json");
        let database = root.path().join("session.db");
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
        endpoint.set_nonblocking(true).unwrap();
        let document = json!({
            "schema_version": 2, "database_path": database, "session_id": "trial",
            "workspace_root": workspace, "workspace_id": "local",
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": format!("http://{}", endpoint.local_addr().unwrap()), "base_path": "/v1",
                "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
                "model": "fixture", "transport_options_fingerprint": "local-test"
            },
            "builtin_policy": "read_only", "approval_policy": "deny", "instruction_policy": "disabled",
            "egress": {"expires_at_unix_ms": u64::MAX}
        });
        fs::write(&config, document.to_string()).unwrap();
        Self {
            root,
            config,
            database,
            endpoint,
        }
    }

    fn new_cli(&self) -> String {
        let output = self.invoke(&["new", "--cli"], 0, 0);
        let startup = String::from_utf8(output.stderr).unwrap();
        assert!(startup.contains("You > "), "{startup}");
        startup
    }

    fn run_default(&self) {
        let output = self.invoke(&["run", "--json", "test"], 0, 1);
        let view: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(view["session_id"], "trial");
        assert_eq!(view["runtime"]["turn"]["state"], "committed");
    }

    fn assert_unavailable(&self, reason: &str) {
        let message = self.doctor("session.open", "fail");
        assert!(message.contains(reason), "{message}");
        let output = self.invoke(&["run", "--json", "test"], 3, 0);
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(reason), "{error}");
    }

    fn doctor(&self, code: &str, status: &str) -> String {
        let output = self.invoke(
            &["doctor", "--json"],
            if status == "fail" { 4 } else { 0 },
            0,
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let check = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["code"] == code)
            .unwrap();
        assert_eq!(check["status"], status, "{report}");
        check["message"].as_str().unwrap().to_owned()
    }

    fn sessions(&self) -> Value {
        self.json(&["sessions", "list"])
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.invoke(&[args, &["--json"]].concat(), 0, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn invoke(&self, args: &[&str], exit: i32, calls: usize) -> Output {
        let mut command = if args[0] == "new" {
            // Only stdin has to be a terminal. Keep diagnostics and JSON separate.
            let mut python = Command::new("python3");
            python.args([
                "-c",
                r#"
import os, pty, subprocess, sys
master, slave = pty.openpty()
os.write(master, b"/exit\n")
sys.exit(subprocess.run(sys.argv[1:], stdin=slave, timeout=15).returncode)
"#,
                BIN,
            ]);
            python
        } else {
            Command::new(BIN)
        };
        command
            .current_dir(self.root.path().join("workspace"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.path())
            .args(args);
        if args[0] != "headless" {
            command.arg("--config");
        }
        command.arg(&self.config);
        thread::scope(|scope| {
            let client = scope.spawn(|| command.output().unwrap());
            let mut requests = 0;
            loop {
                match self.endpoint.accept() {
                    Ok((socket, _)) => {
                        requests += 1;
                        reply(socket);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if client.is_finished() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            let output = client.join().unwrap();
            assert_eq!(requests, calls, "{args:?}: {output:?}");
            assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
            output
        })
    }
}

fn reply(mut socket: TcpStream) {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut length = None;
    for line in reader
        .by_ref()
        .lines()
        .map(Result::unwrap)
        .take_while(|l| !l.is_empty())
    {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<u64>().unwrap());
        }
    }
    std::io::copy(&mut reader.take(length.unwrap()), &mut std::io::sink()).unwrap();
    let body = r#"data: {"id":"a2","model":"fixture","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}

data: {"id":"a2","model":"fixture","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}
