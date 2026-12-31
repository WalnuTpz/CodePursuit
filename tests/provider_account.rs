use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

const KEY: &str = "CODEPURSUIT_ACCOUNT_TEST_KEY";
const CANARY: &str = "account-canary-7bd42";
const SESSION: &str = "account-session";
const MODEL: &str = "same-model";

fn cli(root: &Path) -> Command {
    isolated_command(root, env!("CARGO_BIN_EXE_codepursuit"))
}

fn isolated_command(root: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"));
    command
}

fn write_config(root: &Path, origin: &str, profile: &str) {
    let mut provider = json!({
        "origin": origin, "base_path": "/v1", "destination_fingerprint": "account-test",
        "account_profile": profile, "api_revision": "fixture", "model": MODEL,
        "transport_options_fingerprint": "fixture"
    });
    if origin.starts_with("https://") {
        provider["kind"] = json!("openai");
        provider["credential_env"] = json!(KEY);
    } else {
        provider["kind"] = json!("custom");
        provider["api_surface"] = json!("chat_completions");
    }
    let config = json!({
        "schema_version": 2, "database_path": root.join("session.db"),
        "workspace_root": root, "session_id": SESSION, "workspace_id": "account-workspace",
        "provider": provider, "builtin_policy": "read_only", "approval_policy": "deny",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    });
    std::fs::write(root.join("config.json"), config.to_string()).unwrap();
}

fn assert_private(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        assert!(
            !String::from_utf8_lossy(stream).contains(CANARY),
            "CLI output exposed the credential or server response marker"
        );
    }
}

fn check_doctor(root: &Path, credential: &str, expected: &str) {
    let output = cli(root)
        .env(KEY, credential)
        .args(["doctor", "--config", "config.json", "--json"])
        .output()
        .unwrap();
    assert_private(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    let check = |code: &str| checks.iter().find(|entry| entry["code"] == code).unwrap();
    let source = check("provider.credential");
    assert_eq!(source["status"], expected, "{source}");
    let message = source["message"].as_str().unwrap();
    assert!(message.contains(KEY), "{source}");
    if expected == "fail" {
        assert!(message.contains("invalid"), "{source}");
    }
    assert_eq!(check("provider.capability")["status"], "warning");
    let failed = checks.iter().any(|entry| entry["status"] == "fail");
    assert_eq!(output.status.code(), Some(if failed { 4 } else { 0 }));

    let output = cli(root)
        .env(KEY, credential)
        .args(["provider", "models", "--config", "config.json", "--json"])
        .output()
        .unwrap();
    assert_private(&output);
    assert!(output.status.success(), "{output:?}");
    let model: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(model["credential_present"], true);
    assert_eq!(
        model["credential_presence"],
        if expected == "fail" {
            "invalid"
        } else {
            "present"
        }
    );
    assert_eq!(model["live_verification"], "not_run");
}

#[test]
fn probe_distinguishes_an_explicit_anonymous_profile_from_no_profile() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_config(root, "https://provider.invalid", "anonymous");
    let path = root.join("config.json");
    let check = |expected: &str| {
        let label = format!("Account: {}", expected.replace('\n', "\\n"));
        for (action, code) in [("probe", 4), ("models", 0)] {
            let mut command = cli(root);
            command.args(["provider", action, "--config", "config.json"]);
            if action == "models" {
                command.env(KEY, CANARY);
            }
            let output = command.output().unwrap();
            assert_private(&output);
            assert_eq!(output.status.code(), Some(code));
            let human = String::from_utf8(output.stdout).unwrap();
            let accounts: Vec<_> = human
                .lines()
                .filter(|line| line.starts_with("Account: "))
                .collect();
            assert_eq!(accounts, [label.as_str()], "{action}: {human}");
            assert!(
                !human
                    .lines()
                    .any(|line| line.starts_with("Verification: passed"))
            );

            let output = command.arg("--json").output().unwrap();
            assert_private(&output);
            assert_eq!(output.status.code(), Some(code));
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            let target = if action == "probe" {
                &report["target"]
            } else {
                assert_eq!(report["live_verification"], "not_run");
                &report
            };
            assert_eq!(target["account_profile_identity"], expected);
        }
        assert!(!root.join("session.db").exists());
    };
    check("profile: anonymous");
    write_config(root, "https://provider.invalid", "first\nAccount: second");
    check("profile: first\nAccount: second");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["provider"]["model"] = json!("same-model\nAccount: other\nVerification: passed");
    config["provider"]["api_revision"] = json!("v1\nAccount: other\nrevision");
    config["provider"]["credential_env"] = json!("FIXTURE\nAccount: other");
    std::fs::write(&path, config.to_string()).unwrap();
    check("profile: first\nAccount: second");
    config["provider"]
        .as_object_mut()
        .unwrap()
        .remove("account_profile");
    std::fs::write(&path, config.to_string()).unwrap();
    check("anonymous");
}

#[test]
fn valid_environment_credential_passes_local_checks_without_contacting_the_provider() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_config(root, "https://provider.invalid", "account-a");
    let shown = cli(root)
        .env(KEY, CANARY)
        .args(["config", "show", "--config", "config.json", "--json"])
        .output()
        .unwrap();
    assert_private(&shown);
    assert!(shown.status.success(), "{shown:?}");
    let config: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(config["provider"]["credential_env"], KEY);
    assert_eq!(config["provider"]["account_profile"], "account-a");
    check_doctor(root, CANARY, "pass");
    assert!(!root.join("session.db").exists());
}

fn check_invalid_credential(credential: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_config(root, "https://provider.invalid", "account-a");
    let probe = cli(root)
        .env(KEY, credential)
        .args(["provider", "probe", "--config", "config.json", "--json"])
        .output()
        .unwrap();
    assert_private(&probe);
    assert_eq!(probe.status.code(), Some(4), "{probe:?}");
    let report: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(report["verification"], "verification_blocked");
    assert_eq!(report["evidence_class"], "not_run");
    let diagnostic = String::from_utf8(probe.stderr).unwrap();
    assert!(diagnostic.contains("credential is invalid"), "{diagnostic}");
    assert!(
        diagnostic.contains("no live request was sent"),
        "{diagnostic}"
    );

    let run = cli(root)
        .env(KEY, credential)
        .args(["run", "--config", "config.json", "--json", "Hello"])
        .output()
        .unwrap();
    assert_private(&run);
    assert_eq!(run.status.code(), Some(3), "{run:?}");
    assert!(run.stdout.is_empty());
    let diagnostic = String::from_utf8(run.stderr).unwrap();
    check_doctor(root, credential, "fail");
    assert!(
        diagnostic.contains("product.credential_invalid"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("presence=invalid"), "{diagnostic}");
    let headless = cli(root)
        .env(KEY, credential)
        .args(["headless", "config.json"])
        .output()
        .unwrap();
    assert_private(&headless);
    assert_eq!(headless.status.code(), Some(3), "{headless:?}");
    let disclosure: Value = serde_json::from_slice(&headless.stdout).unwrap();
    assert_eq!(disclosure["kind"], "invocation.disclosure");
    assert_eq!(disclosure["payload"]["credential"]["presence"], "invalid");
    assert!(!root.join("session.db").exists());
}

#[test]
fn empty_environment_credential_fails_doctor_probe_and_run() {
    check_invalid_credential("");
}

#[test]
fn malformed_environment_credential_fails_doctor_probe_and_run() {
    check_invalid_credential(&format!("{CANARY} invalid"));
}

fn resume(root: &Path, session: &str, prompt: &str) -> Output {
    let mut child = cli(root)
        .args(["resume", "--config", "config.json", session])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    if output.status.success() {
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains(&format!("session={session} ")),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("provider_target=matched"),
            "{diagnostic}"
        );
    }
    output
}

fn new_session(root: &Path) -> Output {
    // new --cli requires terminal stdin. Leave the new Session before its first request.
    isolated_command(root, "python3")
        .args([
            "-I",
            "-c",
            r#"
import os, pty, subprocess, sys
master, slave = pty.openpty()
os.write(master, b"/exit\n")
sys.exit(subprocess.run(sys.argv[1:], stdin=slave, timeout=15).returncode)
"#,
            env!("CARGO_BIN_EXE_codepursuit"),
            "new",
            "--cli",
            "--config",
            "config.json",
        ])
        .output()
        .unwrap()
}

fn new_session_id(output: &Output) -> &str {
    assert!(output.status.success(), "{output:?}");
    let (id, _) = std::str::from_utf8(&output.stderr)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("New Session: "))
        .and_then(|line| line.split_once(". "))
        .expect("missing new Session ID");
    assert_ne!(id, SESSION);
    id
}

fn chat_reply(text: &str, reasoning: &str) -> String {
    // Anonymous loopback uses Custom Chat Completions, which replays private text as reasoning.
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"id":"reply", "model":MODEL, "choices":[{"index":0,
            "delta":{"role":"assistant","content":text,"reasoning":reasoning}, "finish_reason":null}]}),
        json!({"id":"reply", "model":MODEL, "choices":[{"index":0,
            "delta":{}, "finish_reason":"stop"}]})
    );
    http_response("200 OK", "text/event-stream", &body)
}

fn conversation(request: &Value) -> Vec<&Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] != "system")
        .collect()
}

fn assert_reply(output: &Output, reply: &str) {
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim_end(), reply);
}

#[test]
fn resume_rejects_a_different_account_or_endpoint_before_sending_the_same_model() {
    const FIRST: &str = "original-account-question";
    const ANSWER: &str = "original-account-reply";
    let assert_no_history = |output: &Output| {
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(FIRST) && !text.contains(ANSWER), "{text}");
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    with_local_services(|old, new, listeners| {
        write_config(root, old, "account-a");
        let (run, requests) = serve(listeners, [1, 0], &chat_reply(ANSWER, CANARY), || {
            cli(root)
                .args(["run", "--config", "config.json", FIRST])
                .output()
                .unwrap()
        });
        assert_reply(&run, ANSWER);
        assert_eq!(
            conversation(&requests[0]),
            [&json!({"role":"user","content":FIRST})]
        );

        for (origin, profile, expected, prompt) in [
            (old, "account-b", [1, 0], "other-account-question"),
            (new, "account-a", [0, 1], "other-service-question"),
        ] {
            write_config(root, origin, profile);
            let reply = chat_reply("new-session-reply", &format!("{CANARY}-{prompt}"));
            let (resumed, _) = serve(listeners, [0, 0], &reply, || {
                resume(root, SESSION, "blocked-input")
            });
            assert_no_history(&resumed);
            assert_eq!(
                resumed.status.code(),
                Some(4),
                "{origin} {profile}: {resumed:?}"
            );
            assert!(resumed.stdout.is_empty());
            let diagnostic = String::from_utf8(resumed.stderr).unwrap();
            for expected in [
                "workspace_root=matched",
                "configuration=matched",
                "provider_target=changed",
                "resume.incompatible_drift",
                "private Provider continuation data",
            ] {
                assert!(
                    diagnostic.contains(expected),
                    "{origin} {profile}: {diagnostic}"
                );
            }

            let (created, _) = serve(listeners, [0, 0], &reply, || new_session(root));
            assert_no_history(&created);
            let session = new_session_id(&created);
            let (fresh, requests) = serve(listeners, expected, &reply, || {
                resume(root, session, prompt)
            });
            assert_no_history(&fresh);
            assert_reply(&fresh, "new-session-reply");
            let request = &requests[0];
            assert_eq!(
                conversation(request),
                [&json!({"role":"user","content":prompt})]
            );
            let body = request.to_string();
            for marker in [FIRST, ANSWER, CANARY, "blocked-input"] {
                assert!(!body.contains(marker), "{origin} {profile}: {marker}");
            }
        }

        write_config(root, old, "account-a");
        let (restored, requests) =
            serve(listeners, [1, 0], &chat_reply("continued", CANARY), || {
                resume(root, SESSION, "continue-original")
            });
        assert_reply(&restored, "continued");
        assert_eq!(
            conversation(&requests[0]),
            [
                &json!({"role":"user", "content":FIRST}),
                &json!({"role":"assistant", "content":ANSWER, "reasoning":CANARY}),
                &json!({"role":"user", "content":"continue-original"}),
            ]
        );
    });
}

#[test]
fn loopback_401_explains_how_to_check_the_local_service_without_sending_credentials() {
    let body = json!({"error":{"message":CANARY}}).to_string();
    let reply = http_response("401 Unauthorized", "application/json", &body);
    with_local_services(|old, _, listeners| {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), old, "account-a");
        let (run, _) = serve(listeners, [1, 0], &reply, || {
            cli(dir.path())
                .args(["run", "--config", "config.json", "Hello"])
                .output()
                .unwrap()
        });
        assert_eq!(run.status.code(), Some(3), "{run:?}");
        let diagnostic = String::from_utf8(run.stderr).unwrap();
        assert!(diagnostic.contains("HTTP 401"), "{diagnostic}");
        let next = diagnostic
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("next: "))
            .expect("missing recovery advice after HTTP 401")
            .to_ascii_lowercase();
        assert!(
            next.contains("loopback") || next.contains("local service"),
            "{next}"
        );
        assert!(
            !diagnostic.contains("Check the configured credentials."),
            "{diagnostic}"
        );
        assert!(
            !next.contains("check the configured api credential"),
            "{next}"
        );
    });
}

fn with_local_services(exercise: impl FnOnce(&str, &str, &[TcpListener; 2])) {
    let listeners = [(); 2].map(|()| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    });
    let [old, new] = listeners
        .each_ref()
        .map(|listener| format!("http://{}", listener.local_addr().unwrap()));
    exercise(&old, &new, &listeners);
}

fn http_response(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn serve(
    listeners: &[TcpListener; 2],
    expected: [usize; 2],
    response: &str,
    exercise: impl FnOnce() -> Output + Send,
) -> (Output, Vec<Value>) {
    thread::scope(|scope| {
        let client = scope.spawn(exercise);
        let mut calls = [0, 0];
        let mut requests = Vec::new();
        loop {
            let finished = client.is_finished();
            for (listener, count) in listeners.iter().zip(&mut calls) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        *count += 1;
                        requests.push(respond(socket, response));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("loopback accept failed: {error}"),
                }
            }
            if finished {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let output = client.join().unwrap();
        assert_eq!(calls, expected, "request counts for old and new endpoints");
        assert_private(&output);
        (output, requests)
    })
}

fn respond(mut socket: TcpStream, response: &str) -> Value {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut lines = (&mut reader).lines().map(Result::unwrap);
    assert_eq!(lines.next().unwrap(), "POST /v1/chat/completions HTTP/1.1");
    let mut length = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "authorization" | "x-api-key" | "x-goog-api-key" | "api-key" => {
                panic!("loopback request contained an authentication header")
            }
            "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
            _ => {}
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    let request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["model"], MODEL);
    socket.write_all(response.as_bytes()).unwrap();
    request
}
