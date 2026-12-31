use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const MARKER: &str = "privateRoute7e9c";
const DESTINATION: &str = "private-destination-label";
const SESSION: &str = "route-privacy-session";

fn assert_private(output: &std::process::Output, command: &str) {
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(
            !text.contains(MARKER) && !text.contains(DESTINATION),
            "{command} leaked endpoint data"
        );
    }
}

#[test]
fn diagnostics_identify_the_same_endpoint_without_disclosing_private_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    let origin = "https://provider.invalid";
    let mut document = json!({
        "schema_version": 2,
        "database_path": dir.path().join("session.db"),
        "workspace_root": dir.path(),
        "session_id": SESSION,
        "workspace_id": "route-privacy-workspace",
        "provider": {
            "kind": "openai", "origin": origin, "base_path": format!("/{MARKER}"),
            "destination_fingerprint": DESTINATION, "api_revision": "fixture",
            "model": "fixture", "transport_options_fingerprint": "fixture",
            "credential_env": "CODEPURSUIT_MISSING_ROUTE_TEST_KEY"
        },
        "builtin_policy": "read_only", "approval_policy": "deny",
        "instruction_policy": "disabled", "egress": { "expires_at_unix_ms": u64::MAX }
    });
    let invoke = |args: &[&str], code: i32| {
        let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .current_dir(dir.path())
            .env_remove("CODEPURSUIT_MISSING_ROUTE_TEST_KEY")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert_private(&output, &args.join(" "));
        let text = format!(
            "{}{}",
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap()
        );
        assert!(text.contains(origin), "{args:?}: {text}");
        text
    };
    let models = || {
        let result = invoke(
            &["provider", "models", "--config", "config.json", "--json"],
            0,
        );
        let value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(value["base_path"], "<redacted>");
        value["destination_fingerprint"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    std::fs::write(&config, document.to_string()).unwrap();
    let id = models();
    assert!(id.starts_with("endpoint-"));
    for (args, code) in [
        (&["provider", "models", "--config", "config.json"][..], 0),
        (&["provider", "probe", "--config", "config.json"], 4),
        (
            &["provider", "probe", "--config", "config.json", "--json"],
            4,
        ),
        (&["run", "--config", "config.json", "hello"], 3),
        (&["run", "--config", "config.json", "--json", "hello"], 3),
        (&["headless", "config.json"], 3),
        (&["doctor", "--config", "config.json"], 4),
        (&["doctor", "--config", "config.json", "--json"], 4),
    ] {
        assert!(invoke(args, code).contains(&id), "{args:?}");
    }
    document["provider"]["base_path"] = json!("/another-route");
    std::fs::write(&config, document.to_string()).unwrap();
    assert_ne!(models(), id);
    assert!(!dir.path().join("session.db").exists());
}

#[test]
fn doctor_separates_provider_and_mcp_deadlines_without_contacting_either() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let config = dir.path().join("config.json");
    let document = json!({
        "schema_version": 2, "database_path": dir.path().join("session.db"),
        "workspace_root": dir.path(), "session_id": SESSION, "workspace_id": "doctor-workspace",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": format!("http://{addr}"), "base_path": format!("/{MARKER}"),
            "destination_fingerprint": DESTINATION, "api_revision": "fixture",
            "model": "fixture", "transport_options_fingerprint": "local"
        },
        "builtin_policy": "coding", "approval_policy": "ask", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": 4_102_444_800_000_u64},
        "mcp_servers": [
            {"id":"library", "transport":"streamable_http", "url":format!("https://{addr}/{MARKER}"),
             "egress_expires_at_unix_ms":1},
            {"id":"browser", "command":["python3", MARKER], "preview_port":6060}
        ]
    });
    std::fs::write(&config, document.to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .current_dir(dir.path())
        .args(["doctor", "--config", "config.json", "--json"])
        .output()
        .unwrap();
    assert_private(&result, "doctor");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let check = |code: &str, status: &str, details: &[&str]| {
        let row = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["code"] == code)
            .unwrap_or_else(|| panic!("missing {code}"));
        assert_eq!(row["status"], status, "{row}");
        for &detail in details {
            assert!(row["message"].as_str().unwrap().contains(detail), "{row}");
        }
    };
    check(
        "provider.endpoint",
        "pass",
        &["No proxy", "codepursuit inspect"],
    );
    check(
        "provider.egress",
        "pass",
        &["2100-01-01", "attachments", "command output"],
    );
    check(
        "mcp.egress",
        "warning",
        &[
            "library",
            &format!("https://{addr}"),
            "1970-01-01",
            "/mcp reload",
        ],
    );
    check("mcp.stdio", "pass", &["browser", "127.0.0.1:6060"]);
    let remote_id = |report: &Value| {
        let row = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["code"] == "mcp.egress")
            .unwrap();
        let message = row["message"].as_str().unwrap();
        assert!(message.contains("tool arguments"));
        message
            .split_once("(endpoint-")
            .unwrap()
            .1
            .split_once(')')
            .unwrap()
            .0
            .to_owned()
    };
    let initial = remote_id(&report);
    let diagnose = |doc: &Value| {
        std::fs::write(&config, doc.to_string()).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .current_dir(dir.path())
            .args(["doctor", "--config", "config.json", "--json"])
            .output()
            .unwrap();
        assert_private(&result, "doctor");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        remote_id(&serde_json::from_slice(&result.stdout).unwrap())
    };
    let mut changed = document;
    changed["mcp_servers"][0]["egress_expires_at_unix_ms"] = json!(4_102_444_800_000_u64);
    assert_eq!(diagnose(&changed), initial);
    changed["mcp_servers"][0]["url"] = json!(format!("https://{addr}/{MARKER}/other"));
    assert_ne!(diagnose(&changed), initial);
}

#[test]
fn successful_run_keeps_the_route_private_after_reopen() {
    let chunk = |delta: serde_json::Value, finish_reason: Option<&str>| {
        json!({
            "id": "reply", "model": "loopback-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
        })
    };
    let reply = chunk(
        json!({"role": "assistant", "content": "route confirmed"}),
        None,
    );
    let stop = chunk(json!({}), Some("stop"));
    let body = format!("data: {reply}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
    check_run("200 OK", "text/event-stream", &body, 0, "route confirmed");
}

#[test]
fn failed_run_keeps_the_http_status_without_the_echoed_route() {
    let body = json!({"error": {"message": format!("No route /{MARKER}/v1/chat/completions")}});
    check_run(
        "404 Not Found",
        "application/json",
        &body.to_string(),
        3,
        "HTTP 404",
    );
}

fn check_run(status: &str, content_type: &str, body: &str, exit: i32, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let config = dir.path().join("config.json");
    let document = json!({
        "schema_version": 2,
        "database_path": dir.path().join("session.db"),
        "workspace_root": dir.path(),
        "session_id": SESSION,
        "workspace_id": "route-privacy-workspace",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": origin, "base_path": format!("/{MARKER}/v1"),
            "destination_fingerprint": DESTINATION,
            "api_revision": "fixture", "model": "loopback-model",
            "transport_options_fingerprint": "loopback-transport"
        },
        "builtin_policy": "read_only", "approval_policy": "deny",
        "instruction_policy": "disabled", "egress": { "expires_at_unix_ms": u64::MAX }
    });
    std::fs::write(&config, document.to_string()).unwrap();
    let invoke = |command: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .current_dir(dir.path())
            .args([command, "--config"])
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let server = thread::spawn(move || serve_once(listener, &response));
    let run = invoke("run", &["--json", "Confirm the connection"]);
    assert_eq!(
        server.join().unwrap(),
        format!("POST /{MARKER}/v1/chat/completions HTTP/1.1")
    );
    assert_eq!(run.status.code(), Some(exit), "{run:?}");
    assert_private(&run, "run");
    let diagnostics = String::from_utf8(run.stderr).unwrap();
    assert!(diagnostics.contains("route=direct"), "{diagnostics}");
    assert!(
        diagnostics.contains(&origin) && diagnostics.contains("loopback-model"),
        "{diagnostics}"
    );
    let result = String::from_utf8(run.stdout).unwrap();
    assert!(result.contains(expected), "{result}");

    for (command, args) in [
        ("inspect", &[SESSION][..]),
        ("inspect", &["--json", SESSION][..]),
        ("export", &["--json", SESSION][..]),
        ("export", &["--markdown", SESSION][..]),
    ] {
        let output = invoke(command, args);
        assert!(output.status.success(), "{command} {args:?}: {output:?}");
        assert_private(&output, command);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains(SESSION) && text.contains(expected),
            "{command} {args:?}: {text}"
        );
    }
    if exit == 0 {
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let mut changed = document;
        changed["provider"]["origin"] = json!(format!("http://{}", other.local_addr().unwrap()));
        std::fs::write(&config, changed.to_string()).unwrap();
        let blocked = invoke("run", &["--json", "Continue"]);
        assert_private(&blocked, "changed connection");
        assert!(!blocked.status.success());
        let message = String::from_utf8(blocked.stderr).unwrap();
        assert!(
            message.contains("Restore the original Provider connection"),
            "{message}"
        );
        assert!(
            message.contains("codepursuit new --config CONFIG"),
            "{message}"
        );
        assert_eq!(
            other.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

fn serve_once(listener: TcpListener, response: &str) -> String {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no loopback request received");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("loopback accept failed: {error}"),
        }
    };
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut lines = (&mut reader).lines().map(Result::unwrap);
    let request = lines.next().unwrap();
    let mut length = None;
    for header in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = header.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    reader.read_exact(&mut vec![0; length.unwrap()]).unwrap();
    socket.write_all(response.as_bytes()).unwrap();
    request
}
